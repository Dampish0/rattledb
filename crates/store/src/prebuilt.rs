//! The pages of a large load, made before it takes the installer lease. Other
//! sessions can commit meanwhile. Under the lease the pages are only logged
//! and handed over. What they say about where they will be is a guess: if
//! others have added pages to the table by then, the parts that depend on it
//! are made again.
use super::*;
use crate::images::{Making, Target};
use crate::leaves::{cut, Fresh, Pair as Entry, Row};
use crate::private::Change;
use crate::renewing::{Files, Place, Renewed};
use crate::run::{build, built, run_at, Moved, Pair, Records, Sorted, Together};
use btree::NewPair;
use storage::{ops, Page, PageOp, Part, RunLog};
use types::Value;
use wal::PageFrame;

/// Fewer new rows than this are quick to install as they are.
pub(crate) const LEAST: usize = 1000;
/// The most bytes of rows that are held as pages, too, during COMMIT.
const MOST: usize = 64 << 20;
/// How many pages go in under one hold of the state lock.
pub(crate) const PAGES: usize = 128;
/// How many pages are looked at to learn their room.
const LOOKS: usize = 4096;

pub(crate) type Made = (Box<Page>, PageFrame);

/// The loads of a private set, by where they start in its log, and the files
/// that it gives to tables and indexes in place of theirs.
#[derive(Default)]
pub(crate) struct Prebuilt {
    loads: BTreeMap<usize, Load>,
    pub(crate) renewed: Renewed,
    /// New files with changed rows.
    pub(crate) files: crate::relay::Files,
}

/// New rows of one table, as `run_at` finds them.
pub(crate) struct Load {
    end: usize,
    rel: u32,
    phys: u32,
    xmin: u32,
    names: Vec<Tid>,
    rows: Vec<Arc<Vec<u8>>>,
    /// Where the rows go if the first new page gets the number `first`.
    tids: Vec<Tid>,
    first: u32,
    /// How many rows each page has.
    counts: Vec<usize>,
    pages: Vec<Made>,
    indexes: Vec<Entries>,
    /// The same rows and pairs for the image.
    fresh: Fresh,
}

/// The pairs that an index gets, in its order.
struct Entries {
    index: u32,
    phys: u32,
    pairs: Sorted,
    leaves: crate::index::ReadyLeaves,
}

impl Load {
    /// Where its rows go if the guess is right.
    fn run(&self) -> Together { Together { rel: self.rel, names: self.names.clone(), tids: self.tids.clone() } }
}

impl Prebuilt {
    /// Whether nothing is left of it.
    #[cfg(test)]
    pub(crate) fn spent(&self) -> bool { self.loads.is_empty() && self.renewed.spent() && self.files.spent() }

    /// The load that goes from `start` to `end`.
    pub(crate) fn take(&mut self, start: usize, end: usize) -> Option<Load> {
        self.loads.remove(&start).filter(|load| load.end == end)
    }
}

/// Where a load of `size` bytes would start, once the pages not yet known are
/// looked at. A writer may need every buffer but the one that a look takes, so
/// they take turns.
pub(crate) fn tail(db: &Shared, phys: u32, table: &Heap, size: usize) -> Result<Option<u32>, SqlError> {
    for _ in 0..LOOKS {
        let turn = db.lock()?;
        if !turn.heaps.contains_key(&phys) { return Ok(None); }
        if !table.survey()? { break; }
    }
    table.tail(size)
}

impl Txn {
    /// Make the pages for the loads in this private set. Whatever stands in
    /// the way is left to the install, which can do without.
    pub fn prebuild(&mut self, store: &Store, helpers: usize) {
        self.prebuilt = None;
        if !self.private.enabled || self.edit_count() < LEAST { return; }
        // Together with the set, the pages stay within the budget. That leaves
        // them a quarter of it at least.
        let limit = self.journal.limit;
        let taken = self.private.meter.as_ref().map_or(0, |m| m.live());
        let with = Making { helpers, packs: self.packs };
        let files = self.relay(store, with, limit.saturating_sub(taken).clamp(limit / 4, limit / 2)).unwrap_or_default();
        let mut made = self.loads(store, with, &files).unwrap_or_default();
        made.files = files;
        self.prebuilt = Some(made);
    }

    /// Have what `prebuild` and `Store::warm` made for `from`.
    pub fn take_prebuilt(&mut self, from: &mut Txn) {
        self.prebuilt = from.prebuilt.take();
        self.images = std::mem::take(&mut from.images);
    }

    fn loads(&self, db: &Store, with: Making, done: &crate::relay::Files) -> Result<Prebuilt, SqlError> {
        let (log, edits) = (&self.private.log, &self.private.edits);
        let mut found = Prebuilt::default();
        // Where the next load of a table starts, and the indexes with entries.
        let mut ends: BTreeMap<u32, u32> = BTreeMap::new();
        let mut filled = BTreeSet::new();
        let mut left = MOST;
        let mut files = Files::new(self.journal.limit);
        let mut n = 0usize;
        while let Some(change) = log.get(n) {
            if done.covers(change) { n = n.saturating_add(1); continue; }
            files.follow(self, db, with, n, change, &mut found.renewed)?;
            if let Change::Block(rel, new) = change { if let Some(phys) = files.file(*rel) { ends.insert(phys, new.pages()); } }
            let (count, end) = run_at(log, edits, n, usize::MAX);
            let place = if let Change::Row(rel, ..) = change { files.place(*rel, count >= LEAST) } else { Place::Unknown };
            if count >= LEAST && place != Place::Unknown {
                let part = (log.get(n..end).ok_or_else(corrupt)?, edits.get(n..end).ok_or_else(corrupt)?);
                let left = if place == Place::Old { &mut left } else { &mut files.left };
                if let Some(load) = self.load(db, with, end, part, place, &mut ends, &mut filled, left)? {
                    files.note(load.run());
                    found.loads.insert(n, load);
                } else { files.forget(change); }
            }
            n = end;
        }
        Ok(found)
    }

    fn load(&self, db: &Store, with: Making, end: usize, (log, edits): (&[Change], &[(CommandId, Edit)]), place: Place,
        ends: &mut BTreeMap<u32, u32>, filled: &mut BTreeSet<u32>, left: &mut usize) -> Result<Option<Load>, SqlError> {
        let Some(Change::Row(rel, ..)) = log.first() else { return Ok(None); };
        let rel = *rel;
        // The number of its fill isn't known in the store yet.
        if self.private.filled.contains(&rel) { return Ok(None); }
        let size = log.iter().fold(0usize, |n, c| if let Change::Row(_, _, _, Some(b)) = c { n.saturating_add(b.len()) } else { n });
        let Some(rest) = left.checked_sub(size) else { return Ok(None); };
        let (phys, first) = if let Place::New(phys) = place { (phys, ends.get(&phys).copied().unwrap_or(0)) } else {
            // A table that this transaction made has no file yet.
            let (phys, table) = {
                let s = db.inner.lock()?;
                let Some(phys) = s.names.phys(db.space, rel) else { return Ok(None); };
                (phys, crate::txn::heap(&s, phys)?)
            };
            match ends.get(&phys) { Some(n) => (phys, *n), None => match tail(&db.inner, phys, &table, size)? { Some(n) => (phys, n), None => return Ok(None) } }
        };
        let xmin = self.row_xid()?;
        let number = db.inner.lock()?.last_fill(phys);
        let (mut names, mut rows) = (Vec::new(), Vec::new());
        for change in log {
            let Change::Row(_, name, _, Some(bytes)) = change else { continue; };
            names.push(*name);
            rows.push(codec::numbered(&if self.private.kept.contains(&rel) { bytes.clone() } else { codec::restamp(bytes, xmin)? }, number)?);
        }
        let refs: Vec<&[u8]> = rows.iter().map(|r| r.as_slice()).collect();
        let mut work: Vec<(u32, Part<'_>)> = Vec::new();
        let (mut counts, mut tids) = (Vec::new(), Vec::with_capacity(rows.len()));
        let mut n = first;
        let mut rows_left = refs.as_slice();
        while !rows_left.is_empty() {
            let count = storage::heap_page::fitting(rows_left);
            let (part, others) = rows_left.split_at_checked(count).filter(|p| !p.0.is_empty()).ok_or_else(corrupt)?;
            for slot in 0..count { tids.push((n, u16::try_from(slot).map_err(|_| corrupt())?)); }
            work.push((n, part));
            counts.push(count);
            rows_left = others;
            n = n.checked_add(1).ok_or_else(corrupt)?;
        }
        let mut pages = Vec::with_capacity(work.len());
        for made in build(with, phys, &work, built) { pages.push(made?); }
        ends.insert(phys, n);
        *left = rest;
        let mut keys: BTreeMap<u32, Vec<(&Vec<u8>, Tid, &Arc<Vec<Value>>)>> = BTreeMap::new();
        for (change, (_, edit)) in log.iter().zip(edits) {
            if let (Change::Pair(_, index, name, key, true), Edit::Pair(_, bytes, ..)) = (change, edit) {
                keys.entry(*index).or_default().push((bytes, *name, key));
            }
        }
        let run = Together { rel, names, tids };
        let mut indexes = Vec::with_capacity(keys.len());
        let mut fresh = Fresh { rows: Vec::new(), pairs: Vec::with_capacity(keys.len()) };
        for (index, keys) in keys {
            let entries = self.entries_ahead(db, with, &run, index, keys, filled)?;
            let mut pairs: Vec<Entry> = Vec::with_capacity(entries.pairs.pairs().len());
            for pair in entries.pairs.pairs() {
                let (key, tid) = pair.parts()?;
                pairs.push(((key.to_vec(), tid), ()));
            }
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            fresh.pairs.push((index, cut(pairs)));
            indexes.push(entries);
        }
        let mut new: Vec<Row> = Vec::with_capacity(rows.len());
        for (tid, row) in run.tids.iter().zip(&rows) { new.push((*tid, (0, 0, row.clone()))); }
        fresh.rows = cut(new);
        Ok(Some(Load { end, rel, phys, xmin, names: run.names, rows, tids: run.tids, first, counts, pages, indexes, fresh }))
    }

    fn entries_ahead(&self, db: &Store, with: Making, run: &Together, index: u32,
        keys: Vec<(&Vec<u8>, Tid, &Arc<Vec<Value>>)>, filled: &mut BTreeSet<u32>) -> Result<Entries, SqlError> {
        let (phys, tree, block) = {
            let s = db.inner.lock()?;
            let phys = s.names.phys(db.space, index).ok_or_else(corrupt)?;
            let tree = s.trees.get(&phys).ok_or_else(corrupt)?;
            (phys, tree.clone(), tree.room_to_fill(keys.len() / crate::run::FEW)?)
        };
        let unique = tree.specification().unique;
        let mut pairs: Vec<Pair> = Vec::with_capacity(keys.len());
        for (bytes, name, values) in keys {
            let tid = run.find(name).ok_or_else(corrupt)?;
            pairs.push((NewPair::copied(bytes, tid, unique && !values.iter().any(|v| v.is_null())), tid, values.clone()));
        }
        pairs.sort_by(|a, b| a.0.bytes().cmp(b.0.bytes()));
        let pairs = Sorted::new(phys, tree.specification(), pairs)?;
        let mut leaves = crate::index::ReadyLeaves::new();
        if let (true, Some((block, old))) = (filled.insert(phys), block) {
            let parts = merge_ahead(&old, pairs.pairs())?;
            let outline = btree::outline(&parts, block);
            let made = build(with, phys, &outline, crate::index::leaf);
            leaves.extend(outline.iter().map(|l| l.block()).zip(made));
        }
        Ok(Entries { index, phys, pairs, leaves })
    }

    /// Put a prebuilt load into the store. False, with nothing done, if it
    /// doesn't fit what is there now.
    pub(crate) fn apply_load(&mut self, moved: &mut Moved, mut load: Load) -> Result<bool, SqlError> {
        let db = self.shared()?;
        if load.xmin != self.row_xid()? { return Ok(false); }
        let table = {
            let s = db.lock()?;
            if self.resolve(&s, load.rel)? != load.phys { return Ok(false); }
            for e in &load.indexes { if self.resolve(&s, e.index)? != e.phys { return Ok(false); } }
            crate::txn::heap(&s, load.phys)?
        };
        let refs: Vec<&[u8]> = load.rows.iter().map(|r| r.as_slice()).collect();
        let mut parts: Vec<Part<'_>> = Vec::with_capacity(load.counts.len());
        let mut left = refs.as_slice();
        for count in &load.counts {
            let (part, rest) = left.split_at_checked(*count).ok_or_else(corrupt)?;
            parts.push(part);
            left = rest;
        }
        let mut tids: Vec<Tid> = Vec::with_capacity(load.rows.len());
        let mut pages = load.pages.into_iter();
        let mut guess = load.first;
        for some in parts.chunks(PAGES) {
            let mut s = db.lock()?;
            let records = Records { tx: self, db: &db, state: &mut s, phys: load.phys, logged: false };
            let mut log = Laid { records, pages: &mut pages, guess };
            let result = table.append_run(some, &mut log);
            let logged = log.records.logged;
            s.active = Some((self.xid, self.last));
            if result.is_err() && logged { self.failed = true; }
            let new = result?;
            tids.extend(new);
            guess = guess.saturating_add(u32::try_from(some.len()).unwrap_or(u32::MAX));
        }
        if tids.len() != load.names.len() { return Err(corrupt()); }
        let same = tids == load.tids;
        // The addresses still rise as the guessed ones did.
        // Mostly all pages are the same number of pages further on.
        let shift = match (load.tids.first(), tids.first()) {
            (Some(a), Some(b)) => b.0.wrapping_sub(a.0),
            _ => 0,
        };
        let even = load.tids.iter().zip(&tids).all(|(a, b)| a.0.wrapping_add(shift) == b.0 && a.1 == b.1);
        let find = |tid: Tid| {
            if even { return Ok((tid.0.wrapping_add(shift), tid.1)); }
            load.tids.binary_search(&tid).ok().and_then(|n| tids.get(n)).copied().ok_or_else(corrupt)
        };
        if !same {
            for part in &mut load.fresh.rows {
                for row in Arc::make_mut(&mut part.items) { row.0 = find(row.0)?; }
            }
            for part in load.fresh.pairs.iter_mut().flat_map(|p| p.1.iter_mut()) {
                for pair in Arc::make_mut(&mut part.items) { pair.0.1 = find(pair.0.1)?; }
            }
        }
        for Entries { index, pairs, leaves, .. } in load.indexes {
            let (pairs, leaves) = if same { (pairs, leaves) } else {
                let mut new = Vec::with_capacity(pairs.pairs().len());
                for (pair, tid, values) in pairs.apart() {
                    let to = find(tid)?;
                    new.push((pair.moved(to), to, values));
                }
                let (phys, tree) = self.tree(index)?;
                (Sorted::new(phys, tree.specification(), new)?, Default::default())
            };
            if !self.pair_sorted(index, pairs, leaves, false)? { return Err(corrupt()); }
        }
        if let (true, Some(p)) = (same, self.prebuilt.as_mut()) { p.renewed.arrived(load.rel, tids.len()); }
        if self.journal.limit != 0 { self.journal.push(Edit::Load(load.rel, Box::new(load.fresh))); }
        moved.runs.push(Together { rel: load.rel, names: load.names, tids });
        Ok(true)
    }
}

/// The pairs of an index with those that it gets.
fn merge_ahead<'a>(old: &'a [NewPair], new: &'a [NewPair]) -> Result<Vec<(&'a [u8], Tid)>, SqlError> {
    let mut all = Vec::with_capacity(old.len().saturating_add(new.len()));
    let mut before = old.iter().peekable();
    for p in new {
        while let Some(o) = before.next_if(|o| o.bytes() < p.bytes()) { all.push(o.parts()?); }
        all.push(p.parts()?);
    }
    for o in before { all.push(o.parts()?); }
    Ok(all)
}

/// Logs pages that are made already.
struct Laid<'a, 'b> {
    records: Records<'a>,
    pages: &'b mut std::vec::IntoIter<Made>,
    /// The number for which the next of them was made.
    guess: u32,
}

impl RunLog for Laid<'_, '_> {
    fn filled(&mut self, _n: u32, _slots: u16, _used: &[u16], _op: &PageOp) -> Result<u64, SqlError> { Err(corrupt()) }

    fn added(&mut self, first: u32, parts: &[Part<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError> {
        let mut made: Vec<Made> = self.pages.by_ref().take(parts.len()).collect();
        if first != self.guess {
            let work: Vec<(u32, Box<Page>)> = (first..).zip(made.into_iter().map(|m| m.0)).collect();
            made = Vec::with_capacity(work.len());
            let with = self.records.db.making(self.records.tx.helpers);
            for again in build(with, self.records.phys, &work, framed) { made.push(again?); }
        }
        let mut pages = Vec::with_capacity(made.len());
        for (n, (image, frame)) in (first..).zip(made) {
            let end = self.records.page(n, &frame)?;
            pages.push((image, end));
        }
        Ok(pages)
    }
}

fn framed(to: Target, job: &(u32, Box<Page>)) -> Result<Made, SqlError> {
    Ok((job.1.clone(), to.frame(job.0, ops::IMAGE, &job.1)?))
}
