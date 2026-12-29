//! A table of which COMMIT changes a large share gets a new file, and so does
//! each index that gets other entries. To change so many rows one by one takes
//! long, and every other commit of the cluster waits for the installer lease
//! meanwhile. The pages are made before that. Under the lease they are only
//! logged and handed over, as those of TRUNCATE or VACUUM FULL are.
//!
//! Others go on using the table until then. So a row that this transaction
//! hasn't changed keeps its address: private sets and locks of others name it
//! by that. A row that it has changed stays where it was too, if its page has
//! room; otherwise it goes to a page that nobody has rows on, as do the rows
//! that are new. What others commit in the meantime is put into the pages that
//! it concerns once the lease is there (`meet`). If it doesn't fit, the files
//! are of no use, and are either made again or done without.
//!
//! If an UPDATE changes the keys of a smaller share, its rows go into their
//! pages one by one, but an index of which much changes gets a new file.
use super::*;
use crate::images::{Making, Target};
use crate::leafing::Leaves;
use crate::leaves::{cut, Cut, Keys, PairEntry, Relaid, RowEntry};
use crate::prebuilt::{Made, LEAST, PAGES};
use crate::private::{synthetic, Change};
use crate::run::{build, Built};
use btree::NewPair;
use storage::{heap_page, ops};

/// A table gets a new file if one of so many rows changes.
const SHARE: usize = 8;
/// An index gets one, without its table, if one of so many entries changes.
/// They are all over it, mostly, so that every leaf would change several times,
/// and the log of that would be as long as the new file.
const TURNS: usize = 32;
/// So many of the changes of others are put into finished pages, or one for so
/// many rows of the table.
const LATE: usize = 4096;
const FEW: usize = 32;
/// How many pages are made before it is asked again whether to go on.
const TOGETHER: usize = 1024;
/// Pages that stay empty before those behind the end, for the rows that others
/// add meanwhile, and one more for so many pages of the table.
const GAP: u32 = 64;
const GAPS: u32 = 256;
/// What stays free on a page whose rows don't all fit, for those of others.
const SPARE: usize = 512;
/// What a finished page takes, with its record.
const HELD: usize = 2 * storage::PAGE_SIZE + 64;

/// What versions have in common that a private set gave.
const PRIVATE: u64 = 1 << 63;

/// The files that are ready.
#[derive(Default)]
pub(crate) struct Files { tables: Vec<Table>, turned: Vec<Turning> }

/// New files for some indexes of a table that keeps its own.
struct Turning {
    heap: u32,
    xmin: u32,
    seen: SnapshotGuard,
    indexes: Vec<Index>,
}

impl Turning {
    /// `Table::follow`. What others do to the table doesn't matter: no row of
    /// theirs moves one of this transaction.
    fn follow(&mut self, now: &SnapshotGuard) -> Result<bool, SqlError> {
        if !now.related(&self.seen) { return Ok(false); }
        let Some(rows) = self.seen.pages(self.heap) else { return Ok(false); };
        let most = LATE.max(rows.count() / FEW);
        for index in &mut self.indexes { if !index.follow(&self.seen, now, most)? { return Ok(false); } }
        self.seen = now.clone();
        Ok(true)
    }
}

impl Index {
    /// Note what others have committed between these two.
    fn follow(&mut self, seen: &SnapshotGuard, now: &SnapshotGuard, most: usize) -> Result<bool, SqlError> {
        let (Some(old), Some(new)) = (seen.entries(self.rel), now.entries(self.rel)) else { return Ok(false); };
        let Some(turned) = old.turned(new, most)? else { return Ok(false); };
        for (before, after) in turned {
            self.gone.extend(before);
            self.come.extend(after);
        }
        Ok(true)
    }
}

struct Table {
    rel: u32,
    file: u32,
    /// Whether the log gets its pages packed.
    packs: bool,
    xmin: u32,
    /// The commits that the files hold.
    seen: SnapshotGuard,
    pages: Vec<Made>,
    rows: Relaid,
    indexes: Vec<Index>,
}

struct Index {
    rel: u32,
    file: u32,
    keys: Arc<Keys>,
    leaves: Leaves,
    /// Entries that others took out or put in since.
    gone: Vec<PairEntry>,
    come: Vec<PairEntry>,
}

/// What a private set does to one table.
struct Changed {
    rel: u32,
    rows: usize,
    /// Its indexes, and whether their entries change.
    indexes: Vec<(u32, bool)>,
}

impl Changed {
    fn index(&mut self, rel: u32, edited: bool) {
        match self.indexes.iter_mut().find(|i| i.0 == rel) {
            Some(i) => i.1 |= edited,
            None => self.indexes.push((rel, edited)),
        }
    }
}

/// The entry of `rel`. Mostly it is the one asked for last.
fn entry<'a>(all: &'a mut Vec<Changed>, last: &mut usize, rel: u32) -> Option<&'a mut Changed> {
    if all.get(*last).map_or(true, |c| c.rel != rel) {
        *last = match all.iter().position(|c| c.rel == rel) {
            Some(n) => n,
            None => {
                all.push(Changed { rel, rows: 0, indexes: Vec::new() });
                all.len().saturating_sub(1)
            }
        };
    }
    all.get_mut(*last)
}

fn placed(to: Target, job: &(u32, Vec<(u16, &[u8])>)) -> Built {
    let image = heap_page::laid(&job.1)?;
    let frame = to.frame(job.0, ops::IMAGE, &image)?;
    Ok((image, frame))
}

/// What a page has to say of its rows.
fn tuples(n: u32, rows: &[RowEntry]) -> (u32, Vec<(u16, &[u8])>) {
    (n, rows.iter().map(|(tid, (_, _, bytes))| (tid.1, bytes.as_slice())).collect())
}

fn slots(tid: Tid) -> usize { usize::from(tid.1).saturating_add(1) }

/// Whether these rows, in the order of their slots, fit on a page.
fn fit(rows: &[RowEntry]) -> bool {
    let bytes = rows.iter().fold(0usize, |n, e| n.saturating_add(e.1.2.len()));
    heap_page::holds(rows.last().map_or(0, |e| slots(e.0)), bytes)
}

/// The rows of a table by page, and those that have no place yet.
#[derive(Default)]
struct Layout {
    pages: Vec<Vec<RowEntry>>,
    homeless: Vec<RowEntry>,
    /// Where rows went that aren't where they were, in the order of the first.
    moved: Vec<(Tid, Tid)>,
}

impl Layout {
    /// Take the rows that were on one page. Those of this transaction get no
    /// more than `most` lines and bytes together with the others. False if that
    /// can't be.
    fn page(&mut self, n: usize, rows: Vec<RowEntry>, most: (usize, usize)) -> bool {
        let theirs = rows.iter().filter(|e| e.1.1 != 0);
        let (mut lines, mut bytes) = theirs.fold((0usize, 0usize), |(l, b), e| (l.max(slots(e.0)), b.saturating_add(e.1.2.len())));
        if !heap_page::holds(lines, bytes) { return false; }
        let (all, size) = rows.iter().filter(|e| !synthetic(e.0)).fold((0usize, 0usize), |(l, b), e| (l.max(slots(e.0)), b.saturating_add(e.1.2.len())));
        let spare = if bytes == 0 || heap_page::holds(all, size) { 0 } else { SPARE };
        let mut here = Vec::with_capacity(rows.len());
        for row in rows {
            if row.1.1 == 0 {
                let (l, b) = (lines.max(slots(row.0)), bytes.saturating_add(row.1.2.len()));
                if synthetic(row.0) || l > most.0 || b > most.1 || !heap_page::holds(l, b.saturating_add(spare)) { self.homeless.push(row); continue; }
                (lines, bytes) = (l, b);
            }
            here.push(row);
        }
        if here.is_empty() { return true; }
        while self.pages.len() < n { self.pages.push(Vec::new()); }
        self.pages.push(here);
        self.pages.len() == n.saturating_add(1)
    }

    /// Give the others a place: first on pages of the `reach` that the table
    /// has on which nobody knows a row, so they weren't in `old` either. A
    /// cursor of another session may still go by an address there. The lowest
    /// of those pages may be where the next rows of others go.
    fn house(&mut self, reach: u32, old: Option<&crate::leaves::Pages<RowEntry>>) -> Result<(), SqlError> {
        if self.homeless.is_empty() { return Ok(()); }
        let mut known = vec![false; usize::try_from(reach).map_err(|_| corrupt())?];
        if let Some(old) = old {
            old.scan(|e| {
                if let Some(k) = usize::try_from(e.0.0).ok().and_then(|n| known.get_mut(n)) { *k = true; }
                Ok(true)
            })?;
        }
        let end = usize::try_from(reach).map_err(|_| corrupt())?;
        while self.pages.len() < end { self.pages.push(Vec::new()); }
        let vacant: Vec<usize> = self.pages.iter().enumerate().filter(|(n, p)| p.is_empty() && !known.get(*n).copied().unwrap_or(false)).map(|(n, _)| n).collect();
        let mut vacant = vacant.iter().skip((vacant.len() / 16).min(64));
        let mut to: Option<usize> = None;
        let (mut lines, mut bytes) = (0usize, 0usize);
        for mut row in std::mem::take(&mut self.homeless) {
            let len = row.1.2.len();
            if to.is_none() || !heap_page::holds(lines.saturating_add(1), bytes.saturating_add(len)) {
                (lines, bytes) = (0, 0);
                to = Some(match vacant.next() {
                    Some(n) => *n,
                    None => {
                        if self.pages.len() <= end {
                            for _ in 0..GAP.saturating_add(reach / GAPS) { self.pages.push(Vec::new()); }
                        }
                        self.pages.push(Vec::new());
                        self.pages.len().saturating_sub(1)
                    }
                });
            }
            let n = to.ok_or_else(corrupt)?;
            let tid = (u32::try_from(n).map_err(|_| corrupt())?, u16::try_from(lines).map_err(|_| corrupt())?);
            self.moved.push((row.0, tid));
            row.0 = tid;
            lines = lines.saturating_add(1);
            bytes = bytes.saturating_add(len);
            self.pages.get_mut(n).ok_or_else(corrupt)?.push(row);
        }
        while self.pages.last().map_or(false, |p| p.is_empty()) { self.pages.pop(); }
        Ok(())
    }
}

/// The rows of a page, among all of them in leaves.
fn rows_on(leaves: &[Cut<RowEntry>], n: u32) -> Vec<RowEntry> {
    let from = leaves.partition_point(|l| l.items.last().map_or(true, |e| e.0.0 < n));
    let mut found = Vec::new();
    for leaf in leaves.get(from..).unwrap_or_default() {
        if leaf.items.first().map_or(true, |e| e.0.0 > n) { break; }
        found.extend(leaf.items.iter().filter(|e| e.0.0 == n).cloned());
    }
    found
}

impl Table {
    fn to(&self) -> Target { Target { file: self.file, packs: self.packs } }

    /// Put in what others have committed since. False if that doesn't go.
    fn follow(&mut self, now: &SnapshotGuard) -> Result<bool, SqlError> {
        if !now.related(&self.seen) { return Ok(false); }
        let (Some(old), Some(new)) = (self.seen.pages(self.rel), now.pages(self.rel)) else { return Ok(false); };
        let most = LATE.max(old.count() / FEW);
        let Some(turned) = old.turned(new, most)? else { return Ok(false); };
        let mut pages: BTreeMap<u32, Vec<RowEntry>> = BTreeMap::new();
        for (before, after) in turned {
            let Some(tid) = before.as_ref().or(after.as_ref()).map(|e| e.0) else { continue; };
            let here = match pages.entry(tid.0) {
                std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
                std::collections::btree_map::Entry::Vacant(v) => v.insert(rows_on(&self.rows.rows, tid.0)),
            };
            let at = here.binary_search_by(|e| e.0.cmp(&tid));
            // It must be there just as the others knew it.
            let place = match (&before, at) {
                (Some(b), Ok(n)) if here.get(n).map_or(false, |e| e.1.1 == b.1.1) => { here.remove(n); n }
                (None, Err(n)) => n,
                _ => return Ok(false),
            };
            if let Some(row) = &after { here.insert(place, row.clone()); }
            self.rows.late.push((tid, after));
        }
        for (n, rows) in &pages {
            if rows.iter().any(|e| e.1.2.len() > heap_page::MAX_TUPLE_SIZE) || !fit(rows) { return Ok(false); }
            let at = usize::try_from(*n).map_err(|_| corrupt())?;
            // Pages that others have added.
            while self.pages.len() <= at {
                let next = u32::try_from(self.pages.len()).map_err(|_| corrupt())?;
                self.pages.push(placed(self.to(), &(next, Vec::new()))?);
            }
            *self.pages.get_mut(at).ok_or_else(corrupt)? = placed(self.to(), &tuples(*n, rows))?;
        }
        for index in &mut self.indexes {
            if !index.follow(&self.seen, now, most)? { return Ok(false); }
        }
        Ok(true)
    }
}

impl Files {
    pub(crate) fn has(&self, rel: u32) -> bool { self.tables.iter().any(|t| t.rel == rel) }

    /// Whether the files have this change.
    pub(crate) fn covers(&self, change: &Change) -> bool { heap_of(change).map_or(false, |rel| self.has(rel)) }

    #[cfg(test)]
    pub(crate) fn spent(&self) -> bool { self.tables.is_empty() && self.turned.is_empty() }
}

/// The table that a change of rows or entries is about.
pub(crate) fn heap_of(change: &Change) -> Option<u32> {
    match change {
        Change::Row(rel, ..) | Change::Rewrite(rel, ..) | Change::Renew(rel, _) | Change::Erase(rel, _) | Change::Bulk(rel, _) | Change::Pair(rel, ..) => Some(*rel),
        _ => None,
    }
}

/// The file of one index, for rows that are where `moved` says.
fn relay_index(store: &Store, with: Making, whole: &SnapshotGuard, rel: u32, moved: &[(Tid, Tid)], left: &AtomicUsize)
    -> Result<Option<Index>, SqlError> {
    let Some(entries) = whole.entries(rel) else { return Ok(None); };
    let to = |tid: Tid| moved.binary_search_by(|m| m.0.cmp(&tid)).ok().and_then(|n| moved.get(n)).map(|m| m.1);
    let keys = Arc::new(Keys::relocated(entries, &to)?);
    let size = keys.bytes().saturating_add(keys.len().saturating_mul(16)).saturating_mul(2);
    if left.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(size)).is_err() { return Ok(None); }
    let file = {
        let mut s = store.inner.lock()?;
        if s.names.phys(store.space, rel).is_none() { return Ok(None); }
        spaces::allocate(&mut s)?
    };
    let leaves = crate::leafing::ready(with, file, &keys);
    Ok(Some(Index { rel, file, keys, leaves, gone: Vec::new(), come: Vec::new() }))
}

/// Index files for these relations, as many at a time as there are threads.
/// None if one of them can't be.
fn relay_indexes(store: &Store, with: Making, whole: &SnapshotGuard, rels: &[u32], moved: &[(Tid, Tid)], left: &AtomicUsize)
    -> Result<Option<Vec<Index>>, SqlError> {
    let threads = with.helpers.saturating_add(1).min(rels.len()).max(1);
    let each = Making { helpers: (with.helpers.saturating_add(1) / threads).saturating_sub(1), ..with };
    let work = |rels: &[u32]| {
        let mut made = Vec::with_capacity(rels.len());
        for rel in rels {
            match relay_index(store, each, whole, *rel, moved, left) {
                Ok(Some(index)) => made.push(index),
                Ok(None) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Ok(Some(made))
    };
    let mut done: Vec<Result<Option<Vec<Index>>, SqlError>> = Vec::with_capacity(threads);
    std::thread::scope(|s| {
        let mut shares = rels.chunks(rels.len().div_ceil(threads).max(1));
        let own = shares.next();
        let mut started = Vec::new();
        for share in shares { started.push((share, std::thread::Builder::new().spawn_scoped(s, move || work(share)).ok())); }
        if let Some(own) = own { done.push(work(own)); }
        for (share, thread) in started {
            // What a thread that can't be had leaves out is done here.
            done.push(match thread.and_then(|t| t.join().ok()) { Some(made) => made, None => work(share) });
        }
    });
    let mut all = Vec::with_capacity(rels.len());
    for made in done { match made? { Some(some) => all.extend(some), None => return Ok(None) } }
    Ok(Some(all))
}

impl Txn {
    /// The tables that this set changes enough to give them a new file. What
    /// has got one already, or will be gone, isn't among them.
    fn changed(&self) -> Vec<Changed> {
        let mut all: Vec<Changed> = Vec::new();
        let mut last = 0usize;
        let mut other = BTreeSet::new();
        for change in &self.private.log {
            match change {
                Change::Row(rel, tid, ..) => if let Some(c) = entry(&mut all, &mut last, *rel) {
                    if !synthetic(*tid) { c.rows = c.rows.saturating_add(1); }
                },
                Change::Rewrite(rel, _, _, keys) => if let Some(c) = entry(&mut all, &mut last, *rel) {
                    c.rows = c.rows.saturating_add(1);
                    for (index, _) in keys { c.index(*index, false); }
                },
                Change::Renew(rel, new) => if let Some(c) = entry(&mut all, &mut last, *rel) {
                    c.rows = c.rows.saturating_add(new.count());
                    for index in new.indexes() { c.index(index, false); }
                    for index in new.turned_indexes() { c.index(index, true); }
                },
                Change::Erase(rel, gone) => if let Some(c) = entry(&mut all, &mut last, *rel) {
                    c.rows = c.rows.saturating_add(gone.count());
                    for index in gone.indexes() { c.index(index, true); }
                },
                Change::Pair(rel, index, ..) => if let Some(c) = entry(&mut all, &mut last, *rel) { c.index(*index, true); },
                Change::Bulk(rel, new) => if let Some(c) = entry(&mut all, &mut last, *rel) {
                    for keys in &new.keys { c.index(keys.index, true); }
                },
                Change::Create(rel) | Change::Drop(rel) | Change::Clear(rel) | Change::Block(rel,_) | Change::Filled(rel,_) => { other.insert(*rel); }
                Change::Fill(heap, index, ..) | Change::Refill(heap, index, _) => { other.insert(*heap); other.insert(*index); }
                Change::Define(..) => {}
            }
        }
        all.retain(|c| c.rows >= LEAST && !other.contains(&c.rel) && c.indexes.iter().all(|i| !other.contains(&i.0)));
        all
    }

    /// Make the new files for this private set. `limit` is how many bytes of
    /// pages may be held.
    pub(crate) fn relay(&mut self, store: &Store, with: Making, limit: usize) -> Result<Files, SqlError> {
        let mut found = Files::default();
        let changed = self.changed();
        if changed.is_empty() || !self.alone_in_view() { return Ok(found); }
        let Some(root) = (match &self.locks { Some(l) => l.latest()?, None => None }) else { return Ok(found); };
        // What follows looks at an image with all edits. A set that is late
        // needn't have one for nothing.
        if !changed.iter().any(|c| c.rows.saturating_mul(TURNS) >= root.about(c.rel).unwrap_or(usize::MAX)) { return Ok(found); }
        self.settle()?;
        let whole = self.carried(root.clone())?;
        let mut left = limit;
        for c in changed {
            if c.rows.saturating_mul(SHARE) < root.about(c.rel).unwrap_or(usize::MAX) {
                if let Some(turned) = self.relay_turned(store, with, &root, &whole, c.rel, &mut left)? { found.turned.push(turned); }
                continue;
            }
            if let Some(table) = self.relay_table(store, with, &root, &whole, &c, &mut left)? { found.tables.push(table); }
        }
        Ok(found)
    }

    /// New files for the indexes of a table in which an UPDATE changes many
    /// keys. It must be all that the set does to the table. The files say that
    /// its rows stay where they are; for one that doesn't, `apply_renewal`
    /// changes the entry.
    fn relay_turned(&self, store: &Store, with: Making, root: &SnapshotGuard, whole: &SnapshotGuard, rel: u32, left: &mut usize)
        -> Result<Option<Turning>, SqlError> {
        let mut here = self.private.log.iter().filter(|c| heap_of(c) == Some(rel));
        let (Some(Change::Renew(_, new)), None) = (here.next(), here.next()) else { return Ok(None); };
        let Some(turned) = new.turned() else { return Ok(None); };
        let least = LEAST.max(root.about(rel).unwrap_or(usize::MAX) / TURNS);
        let rels: Vec<u32> = turned.gone.iter().filter(|g| g.rows.count() >= least).map(|g| g.index).collect();
        if rels.is_empty() { return Ok(None); }
        self.go_on()?;
        let budget = AtomicUsize::new(*left);
        let Some(indexes) = relay_indexes(store, with, whole, &rels, &[], &budget)? else { return Ok(None); };
        *left = budget.into_inner();
        Ok(Some(Turning { heap: rel, xmin: self.row_xid()?, seen: root.clone(), indexes }))
    }

    /// Whether COMMIT gives a table a new file for what is in the set so far.
    pub(crate) fn relays(&self) -> bool {
        let Ok(view) = self.view() else { return false; };
        self.changed().iter().any(|c| c.rows.saturating_mul(SHARE) >= view.about(c.rel).unwrap_or(usize::MAX))
    }

    fn go_on(&self) -> Result<(), SqlError> {
        match self.locks.as_ref().and_then(|l| l.check.as_ref()) { Some(c) => c.check(), None => Ok(()) }
    }

    fn relay_table(&self, store: &Store, with: Making, root: &SnapshotGuard, whole: &SnapshotGuard, c: &Changed, left: &mut usize)
        -> Result<Option<Table>, SqlError> {
        let db = &store.inner;
        let Some(rows) = whole.pages(c.rel) else { return Ok(None); };
        let (file, reach) = {
            let mut s = db.lock()?;
            let Some(phys) = s.names.phys(store.space, c.rel) else { return Ok(None); };
            (spaces::allocate(&mut s)?, db.pool.files().num_pages(phys)?)
        };
        // The next rows of others go to the last page. What was free there
        // stays free.
        let end = reach.saturating_sub(1);
        let mut full = (0usize, 0usize);
        if let Some(old) = root.pages(c.rel) {
            old.walk(Some(&(end, 0)), false, |e| {
                full = (full.0.max(slots(e.0)), full.1.saturating_add(e.1.2.len()));
                Ok(e.0.0 == end)
            })?;
        }
        let mut layout = Layout::default();
        let mut page: Vec<RowEntry> = Vec::new();
        let mut cursor = rows.cursor();
        let mut n = 0u32;
        loop {
            let mut next = cursor.next()?;
            if let Some(row) = &mut next {
                // Longer ones are in several tuples, of which images say nothing.
                if row.1.2.len() > heap_page::MAX_TUPLE_SIZE { return Ok(None); }
                if row.1.0 & PRIVATE != 0 { row.1.0 = 0; }
                if row.1.1 & PRIVATE != 0 { row.1.1 = 0; }
            }
            if next.as_ref().map_or(true, |row| row.0.0 != n) {
                if !layout.page(usize::try_from(n).map_err(|_| corrupt())?, std::mem::take(&mut page), if n == end { full } else { (usize::MAX, usize::MAX) }) { return Ok(None); }
                if layout.pages.len() % TOGETHER == 0 { self.go_on()?; }
            }
            let Some(row) = next else { break; };
            n = row.0.0;
            page.push(row);
        }
        layout.house(reach, root.pages(c.rel))?;
        let size = layout.pages.len().saturating_mul(HELD);
        let Some(rest) = left.checked_sub(size) else { return Ok(None); };
        *left = rest;
        let mut made: Vec<Made> = Vec::with_capacity(layout.pages.len());
        let mut leaves = Vec::new();
        let mut pages = layout.pages.into_iter();
        let mut n = 0u32;
        loop {
            self.go_on()?;
            let some: Vec<Vec<RowEntry>> = pages.by_ref().take(TOGETHER).collect();
            if some.is_empty() { break; }
            let jobs: Vec<(u32, Vec<(u16, &[u8])>)> = (n..).zip(&some).map(|(n, rows)| tuples(n, rows)).collect();
            for page in build(with, file, &jobs, placed) { made.push(page?); }
            n = n.checked_add(u32::try_from(some.len()).map_err(|_| corrupt())?).ok_or_else(corrupt)?;
            drop(jobs);
            leaves.extend(cut(some.into_iter().flatten().collect::<Vec<RowEntry>>()));
        }
        let moved = layout.moved;
        self.go_on()?;
        let rels: Vec<u32> = c.indexes.iter().filter(|i| i.1 || !moved.is_empty()).map(|i| i.0).collect();
        let budget = AtomicUsize::new(*left);
        let Some(indexes) = relay_indexes(store, with, whole, &rels, &moved, &budget)? else { return Ok(None); };
        *left = budget.into_inner();
        let rows = Relaid { rows: leaves, late: Vec::new() };
        Ok(Some(Table { rel: c.rel, file, packs: with.packs, xmin: self.row_xid()?, seen: root.clone(), pages: made, rows, indexes }))
    }

    /// Bring the files that `prebuild` made up to the newest commit. The caller
    /// has the installer lease. False if some of them are of no use any more:
    /// `prebuild` can make them again without the lease, or the changes go in
    /// one by one.
    pub fn meet(&mut self, root: Option<&SnapshotGuard>) -> bool {
        let Some(ready) = self.prebuilt.as_mut().map(|p| &mut p.files) else { return true; };
        let before = ready.tables.len().saturating_add(ready.turned.len());
        ready.tables.retain_mut(|table| matches!(root.map(|r| table.follow(r)), Some(Ok(true))));
        ready.turned.retain_mut(|turned| matches!(root.map(|r| turned.follow(r)), Some(Ok(true))));
        ready.tables.len().saturating_add(ready.turned.len()) == before
    }

    /// Give the tables their new files, and say which got one, and which
    /// indexes got one without their table.
    pub(crate) fn lay_files(&mut self) -> Result<(Vec<u32>, BTreeSet<u32>), SqlError> {
        let Some(ready) = self.prebuilt.as_mut().map(|p| std::mem::take(&mut p.files)) else { return Ok(Default::default()); };
        let xmin = self.row_xid()?;
        let mut done = Vec::with_capacity(ready.tables.len());
        for table in ready.tables {
            if table.xmin != xmin { continue; }
            done.push(table.rel);
            self.lay_file(table)?;
        }
        let mut indexes = BTreeSet::new();
        for turned in ready.turned.into_iter().filter(|t| t.xmin == xmin) {
            for index in turned.indexes {
                indexes.insert(index.rel);
                self.lay_index(index)?;
            }
        }
        Ok((done, indexes))
    }

    fn lay_file(&mut self, table: Table) -> Result<(), SqlError> {
        let Table { rel, file, pages, rows, indexes, .. } = table;
        let db = self.shared()?;
        let heap = {
            let mut s = db.lock()?;
            let old = self.replace_with(&db, &mut s, rel, file)?;
            db.same_places(&s, old, file)?;
            crate::txn::heap(&s, file)?
        };
        let mut pages = pages.into_iter();
        let mut n = 0u32;
        loop {
            let some: Vec<Made> = pages.by_ref().take(PAGES).collect();
            if some.is_empty() { break; }
            let count = some.len();
            let mut s = db.lock()?;
            let mut some = Some(some);
            // To take the file back is enough, so no page says how.
            heap.append_made(count, &mut |first| {
                if first != n { return Err(corrupt()); }
                let mut logged = Vec::with_capacity(count);
                for (n, (image, frame)) in (first..).zip(some.take().ok_or_else(corrupt)?) {
                    let end = db.wal.append_page(&frame)?;
                    s.dirty.entry((file, n)).or_insert(end);
                    logged.push((image, end));
                }
                Ok(logged)
            })?;
            n = n.checked_add(u32::try_from(count).map_err(|_| corrupt())?).ok_or_else(corrupt)?;
        }
        self.journal.push(Edit::Relay(rel, Box::new(rows)));
        for index in indexes { self.lay_index(index)?; }
        Ok(())
    }

    fn lay_index(&mut self, index: Index) -> Result<(), SqlError> {
        let Index { rel, file, keys, leaves, gone, come } = index;
        self.refill_into(rel, keys, Some(file), leaves, || Ok(()))?;
        if gone.is_empty() && come.is_empty() { return Ok(()); }
        let db = self.shared()?;
        let (_, tree) = self.tree(rel)?;
        let sorted = |pairs: &[PairEntry]| {
            let mut all: Vec<NewPair> = pairs.iter().map(|((key, tid), ())| NewPair::copied(key.as_slice(), *tid, false)).collect();
            all.sort_by(|a, b| a.bytes().cmp(b.bytes()));
            all
        };
        let (old, new) = (sorted(&gone), sorted(&come));
        let mut s = db.lock()?;
        let old: Vec<&[u8]> = old.iter().map(|p| p.bytes()).collect();
        if crate::index::take_pairs(&db, &mut s, &tree, &old, self.helpers)? != gone.len()
            || !crate::index::put_pairs(&db, &mut s, &tree, &new, self.helpers)? { return Err(corrupt()); }
        for (all, add) in [(gone, false), (come, true)] {
            for ((key, tid), ()) in all { self.journal.push(Edit::Pair(rel, key.as_slice().to_vec(), tid, add)); }
        }
        Ok(())
    }
}

impl Shared {
    /// The rows in file `new` have the addresses that they had in `old`, but
    /// for those that a transaction changed, which may move at any time.
    fn same_places(&self, s: &State, old: u32, new: u32) -> Result<(), SqlError> {
        let mut origins = self.origins.lock().map_err(|_| offline())?;
        let origin = origins.get(&old).copied().unwrap_or(old);
        origins.retain(|file, _| s.heaps.contains_key(file));
        origins.insert(new, origin);
        Ok(())
    }

    /// The file whose addresses `file` still has.
    pub(crate) fn origin(&self, file: u32) -> u32 {
        self.origins.lock().map_or(file, |all| all.get(&file).copied().unwrap_or(file))
    }
}
