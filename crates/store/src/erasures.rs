//! Many rows of one table that go at once, as a DELETE of a large part of it
//! takes them away. A private set holds them as one edit that knows only their
//! addresses: the image drops the rows and the entries of all indexes that lead
//! to them, each leaf once and on several threads. A row for itself takes an
//! edit, a change and a lock, and so does each of its keys, which used to be
//! nearly all of what a long DELETE cost.
use super::*;
use crate::leaves::{Home, PairEntry, Pages, RowEntry, Thinned};
use crate::private::{synthetic, Change};
use crate::run::Moved;
use btree::NewPair;
use locks::{Claim, Resource, Scope};
use types::Value;

/// The keys of one row: each index with the values that it has for it.
type KeysOf = Vec<(u32, Vec<Value>)>;

/// A set of addresses that answers fast, whatever order it is asked in.
pub(crate) struct Marks {
    /// Where the words of each page begin, and at last where they end.
    starts: Vec<u32>,
    /// A bit for each slot.
    words: Vec<u64>,
}

impl Marks {
    /// `tids` are in rising order.
    pub(crate) fn of(tids: &[Tid]) -> Result<Marks, SqlError> {
        let pages = tids.last().map_or(0, |t| t.0 as usize).saturating_add(2);
        let mut marks = Marks { starts: Vec::with_capacity(pages), words: Vec::new() };
        let mut rest = tids;
        while let Some(first) = rest.first() {
            let count = rest.iter().take_while(|t| t.0 == first.0).count();
            let (page, next) = rest.split_at_checked(count).ok_or_else(corrupt)?;
            rest = next;
            let start = marks.words.len();
            let here = u32::try_from(start).map_err(|_| corrupt())?;
            // Pages without any begin where this one does.
            while marks.starts.len() <= first.0 as usize { marks.starts.push(here); }
            let slots = page.last().map_or(0, |t| usize::from(t.1));
            marks.words.resize(start.saturating_add(slots / 64).saturating_add(1), 0);
            for tid in page {
                let at = start.saturating_add(usize::from(tid.1) / 64);
                if let Some(word) = marks.words.get_mut(at) { *word |= 1u64.checked_shl(u32::from(tid.1) % 64).unwrap_or(0); }
            }
        }
        marks.starts.push(u32::try_from(marks.words.len()).map_err(|_| corrupt())?);
        Ok(marks)
    }

    pub(crate) fn has(&self, tid: Tid) -> bool {
        let page = tid.0 as usize;
        let (Some(start), Some(end)) = (self.starts.get(page), self.starts.get(page.saturating_add(1))) else { return false; };
        let at = (*start as usize).saturating_add(usize::from(tid.1) / 64);
        if at >= *end as usize { return false; }
        self.words.get(at).map_or(false, |w| w.checked_shr(u32::from(tid.1) % 64).unwrap_or(0) & 1 != 0)
    }

    fn held(&self) -> usize { self.starts.len().saturating_mul(4).saturating_add(self.words.len().saturating_mul(8)) }
}

/// An index of the table, and which columns of a row its key consists of, each
/// with the value for rows that were stored before the table had the column.
pub type Keyed = (u32, Vec<(usize, Value)>);

/// The rows, and the image that still has them.
pub struct Erasure {
    rel: u32,
    tids: Vec<Tid>,
    marks: Marks,
    before: SnapshotGuard,
    keys: Vec<Keyed>,
    /// How many threads may help.
    helpers: usize,
}

/// What a thread leaves of its part of the table and of each index.
type Share = (Thinned<RowEntry>, Vec<Thinned<PairEntry>>);

impl Erasure {
    pub(crate) fn count(&self) -> usize { self.tids.len() }

    /// How many edits of single rows and entries it stands for.
    pub(crate) fn edits(&self) -> usize { self.count().saturating_mul(self.keys.len().saturating_add(1)) }

    /// About what it takes in memory.
    pub(crate) fn held(&self) -> usize { self.count().saturating_mul(std::mem::size_of::<Tid>()).saturating_add(self.marks.held()) }

    pub(crate) fn tids(&self) -> &[Tid] { &self.tids }

    pub(crate) fn has(&self, tid: Tid) -> bool { self.marks.has(tid) }

    pub(crate) fn indexes(&self) -> impl Iterator<Item = u32> + '_ { self.keys.iter().map(|k| k.0) }

    /// Whether one of the rows has this key in a unique index.
    pub(crate) fn has_key(&self, index: u32, key: &[u8]) -> Result<bool, SqlError> {
        Ok(self.before.key_tid(index, key)?.map_or(false, |tid| self.has(tid)))
    }

    /// The keys that an index has for the rows.
    pub(crate) fn keys_in(&self, index: u32) -> Result<Vec<Vec<u8>>, SqlError> {
        let mut all = Vec::with_capacity(self.count());
        self.before.entries(index).ok_or_else(corrupt)?.scan(|((key, tid), _)| {
            if self.has(*tid) { all.push(key.as_slice().to_vec()); }
            Ok(true)
        })?;
        Ok(all)
    }

    /// The entries of the rows in an index, in its order.
    pub(crate) fn entries_in(&self, index: u32) -> Result<Vec<(crate::bytes::Key, Tid)>, SqlError> {
        let mut all = Vec::with_capacity(self.count());
        self.before.entries(index).ok_or_else(corrupt)?.scan(|(pair, _)| {
            if self.has(pair.1) { all.push(pair.clone()); }
            Ok(true)
        })?;
        Ok(all)
    }

    /// How the first of its indexes orders keys.
    pub(crate) fn spec_of_first(&self) -> Result<Arc<btree::Spec>, SqlError> {
        self.keys.first().and_then(|k| self.before.spec_held(k.0)).ok_or_else(corrupt)
    }

    /// `visit` gets each row with its keys, in the order of the addresses.
    pub(crate) fn each(&self, visit: &mut dyn FnMut(Tid, KeysOf) -> Result<(), SqlError>) -> Result<(), SqlError> {
        let mut keep = vec![false; self.keys.iter().flat_map(|k| &k.1).map(|c| c.0).max().map_or(0, |n| n.saturating_add(1))];
        for (column, _) in self.keys.iter().flat_map(|k| &k.1) { if let Some(k) = keep.get_mut(*column) { *k = true; } }
        let pages = self.before.pages(self.rel).ok_or_else(corrupt)?;
        if self.count().saturating_mul(crate::turns::SHARE) < pages.count() {
            let mut finder = pages.finder();
            for tid in &self.tids {
                let row = finder.seek(tid)?.ok_or_else(corrupt)?;
                visit(*tid, self.keys_of(row.1.2.as_slice(), &keep)?)?;
            }
            return Ok(());
        }
        pages.scan(|(tid, (_, _, bytes))| {
            if self.has(*tid) { visit(*tid, self.keys_of(bytes.as_slice(), &keep)?)?; }
            Ok(true)
        })
    }

    /// The keys of a stored row, of which these columns are needed.
    fn keys_of(&self, row: &[u8], keep: &[bool]) -> Result<KeysOf, SqlError> {
        let mut all = Vec::with_capacity(self.keys.len());
        if self.keys.is_empty() { return Ok(all); }
        let row = codec::decode_wanted(row, keep)?;
        for (index, columns) in &self.keys {
            all.push((*index, columns.iter().map(|(n, missing)| row.get(*n).unwrap_or(missing).clone()).collect()));
        }
        Ok(all)
    }

    /// The same as a change of each row and of each entry.
    pub(crate) fn singly(&self) -> Result<Vec<Change>, SqlError> {
        let mut all = Vec::with_capacity(self.edits());
        self.each(&mut |tid, keys| {
            for (index, key) in keys { all.push(Change::Pair(self.rel, index, tid, Arc::new(key), false)); }
            all.push(Change::Row(self.rel, tid, false, None));
            Ok(())
        })?;
        Ok(all)
    }

    /// What is left of these rows and of the entries of each index.
    pub(crate) fn thin(&self, rows: &Pages<RowEntry>, pairs: &[&Pages<PairEntry>], home: &Home) -> Result<Vec<Share>, SqlError> {
        let of = self.helpers.saturating_add(1);
        let work = |part: usize| -> Result<Share, SqlError> {
            let mut left = Vec::with_capacity(pairs.len());
            for pages in pairs { left.push(pages.thinned(&self.marks, part, of, home)?); }
            Ok((rows.thinned(&self.marks, part, of, home)?, left))
        };
        let work = &work;
        let mut done = Vec::with_capacity(of);
        std::thread::scope(|s| {
            let mut started = Vec::new();
            for part in 1..of { started.push((part, std::thread::Builder::new().spawn_scoped(s, move || work(part)).ok())); }
            done.push(work(0));
            for (part, thread) in started {
                // What a thread that can't be had leaves out is done here.
                done.push(match thread.and_then(|t| t.join().ok()) { Some(share) => share, None => work(part) });
            }
        });
        let mut all = Vec::with_capacity(of);
        for share in done { all.push(share?); }
        Ok(all)
    }

    /// What is left of one index.
    pub(crate) fn thin_pairs(&self, pairs: &Pages<PairEntry>, home: &Home) -> Result<Vec<Thinned<PairEntry>>, SqlError> {
        let of = self.helpers.saturating_add(1);
        let work: Vec<usize> = (0..of).collect();
        let mut all = Vec::with_capacity(of);
        let jobs: Vec<Thinning<'_>> = work.into_iter().map(|part| Thinning { pairs, marks: &self.marks, part, of, home }).collect();
        for share in crate::run::divided(self.helpers, 1, 0, &jobs, thinned) { all.push(share?); }
        Ok(all)
    }
}

struct Thinning<'a> { pairs: &'a Pages<PairEntry>, marks: &'a Marks, part: usize, of: usize, home: &'a Home }

fn thinned(_: u32, job: &Thinning<'_>) -> Result<Thinned<PairEntry>, SqlError> { job.pairs.thinned(job.marks, job.part, job.of, job.home) }

/// How often a claim starts anew with fewer rows, when others have some.
const TRIES: usize = 8;

/// Rows of one table that a transaction wants to lock, in the order of their
/// addresses.
pub struct Wanted { rel: u32, generation: u64, slots: Vec<u64> }

/// The slots of the identities that `view` has for the marked rows, in the
/// order of their addresses.
fn slots_of(view: &SnapshotGuard, rel: u32, marks: &Marks, count: usize) -> Result<Vec<u64>, SqlError> {
    let mut slots = Vec::with_capacity(count);
    view.pages(rel).ok_or_else(corrupt)?.scan(|(tid, (slot, _, _))| {
        if marks.has(*tid) { slots.push(*slot); }
        Ok(true)
    })?;
    if slots.len() != count { return Err(corrupt()); }
    Ok(slots)
}

impl Txn {
    /// Whether `erase_rows` takes rows of this table.
    pub fn takes_erasure(&self, rel: u32) -> bool { self.takes_renewal(rel) }

    /// What `claim_rows` has to know of these rows of the view, which are in
    /// rising order. None if nobody else can lock any.
    pub fn wanted(&self, rel: u32, tids: &[Tid]) -> Result<Option<Wanted>, SqlError> {
        let (Some(_), Some(view)) = (&self.locks, self.sight(rel)?) else { return Ok(None); };
        if tids.is_empty() || view.is_live() || self.temp.contains(rel) || self.alone(rel) { return Ok(None); }
        let slots = slots_of(view, rel, &Marks::of(tids)?, tids.len())?;
        Ok(Some(Wanted { rel, generation: view.identity(rel, 0).generation, slots }))
    }

    /// Lock them from the `from`th on, up to the first that somebody else has
    /// or awaits: its place, or the end, like `lock_free_rows`, but all at
    /// once. None if they have to be locked one by one.
    pub fn claim_rows(&self, rows: &Wanted, from: usize) -> Result<Option<usize>, SqlError> {
        let Some(l) = &self.locks else { return Ok(None); };
        self.assign_xid()?;
        let mut until = rows.slots.len();
        for _ in 0..TRIES {
            let some = rows.slots.get(from..until).ok_or_else(corrupt)?;
            if some.is_empty() { return Ok(Some(until)); }
            let mut slots = some.to_vec();
            // Mostly they are, since a load numbers its rows one by one.
            let sorted = slots.is_sorted();
            if !sorted { slots.sort_unstable(); }
            match l.claim(Scope::Rows { rel: rows.rel, generation: rows.generation, slots }, BTreeSet::new()) {
                Claim::Done => return Ok(Some(until)),
                Claim::Busy(all) => {
                    let busy: BTreeSet<u64> = all.iter().filter_map(|r| if let Resource::Row(_, _, slot) = r { Some(*slot) } else { None }).collect();
                    let first = if sorted { busy.first().and_then(|slot| some.binary_search(slot).ok()) } else { some.iter().position(|slot| busy.contains(slot)) };
                    until = from.saturating_add(first.ok_or_else(corrupt)?);
                }
                Claim::Singly => break,
            }
        }
        Ok(None)
    }

    /// Lock the keys that the rows have in these unique indexes, all at once,
    /// unless somebody else has one: `lock_key` waits for that. It has `had`
    /// already.
    pub fn claim_keys(&self, gone: &Arc<Erasure>, indexes: &[u32], had: &BTreeSet<Resource>) -> Result<Claim, SqlError> {
        let indexes: Vec<u32> = indexes.iter().copied().filter(|i| self.reserves(*i)).collect();
        let Some(l) = self.locks.as_ref().filter(|_| !indexes.is_empty()) else { return Ok(Claim::Done); };
        self.assign_xid()?;
        Ok(l.claim(Scope::Keys { indexes, gone: gone.clone() }, had.clone()))
    }

    /// The locks of all those keys, one by one.
    pub fn keys_apart(&self, gone: &Erasure, indexes: &[u32]) -> Result<Vec<Resource>, SqlError> {
        let mut all = Vec::new();
        for index in indexes {
            if !self.reserves(*index) { continue; }
            for key in gone.keys_in(*index)? { all.push(Resource::Key(*index, Arc::new(key))); }
        }
        Ok(all)
    }

    /// These rows of a table, in rising order, for `erase_rows`. `keys` names
    /// all of its indexes.
    pub fn erasure(&self, rel: u32, tids: Vec<Tid>, keys: Vec<Keyed>, helpers: usize) -> Result<Arc<Erasure>, SqlError> {
        if tids.last().map_or(false, |t| synthetic(*t)) { return Err(corrupt()); }
        let before = self.apart()?.ok_or_else(corrupt)?;
        Ok(Arc::new(Erasure { rel, marks: Marks::of(&tids)?, tids, before, keys, helpers }))
    }

    /// Delete the rows, which are locked, with their entries in the indexes.
    pub fn erase_rows(&mut self, gone: Arc<Erasure>) -> Result<usize, SqlError> {
        let count = gone.count();
        if count == 0 { return Ok(0); }
        let rel = gone.rel;
        self.append_many(vec![(Edit::Erase(rel, gone.clone()), Change::Erase(rel, gone.clone()))])?;
        self.note_erasure(rel, gone);
        Ok(count)
    }

    /// Take the rows out of the store page by page, for a table that doesn't
    /// get a new file.
    pub(crate) fn apply_erasure(&mut self, moved: &Moved, rel: u32, gone: &Erasure) -> Result<(), SqlError> {
        let mut rows = Vec::with_capacity(gone.count());
        let mut pairs: BTreeMap<u32, Vec<(NewPair, Tid, Arc<Vec<Value>>)>> = BTreeMap::new();
        let mut specs = BTreeMap::new();
        for index in gone.indexes() { specs.insert(index, self.tree(index)?.1.specification().clone()); }
        gone.each(&mut |name, keys| {
            let tid = moved.find(rel, name).unwrap_or(name);
            for (index, key) in keys {
                let bytes = specs.get(&index).ok_or_else(corrupt)?.key(&key)?;
                pairs.entry(index).or_default().push((NewPair::copied(&bytes, tid, false), tid, Arc::new(key)));
            }
            rows.push(tid);
            Ok(())
        })?;
        for (index, mut gone) in pairs { self.unpair_all(index, &mut gone)?; }
        self.delete_run(rel, &mut rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_know_their_rows() {
        let tids: Vec<Tid> = (0..5000u32).flat_map(|n| (0..(n % 7) as u16).map(move |s| (n * 3, s * 41))).collect();
        let Ok(marks) = Marks::of(&tids) else { panic!("no marks"); };
        for page in 0..15_010u32 {
            for slot in 0..300u16 { assert!(marks.has((page, slot)) == tids.binary_search(&(page, slot)).is_ok()); }
        }
        let Ok(none) = Marks::of(&[]) else { panic!("no marks"); };
        assert!(!none.has((0, 0)) && !none.has((1, 0)) && !none.has((u32::MAX, u16::MAX)));
    }
}
