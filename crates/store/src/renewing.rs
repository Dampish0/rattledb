//! New files that a private set gives to tables and indexes in place of
//! theirs. All pages are made before the installer lease, for a file number
//! that is taken ahead: nobody else gets it, and if the transaction fails it
//! is one that was left out. Under the lease the pages are only logged and
//! handed over. What isn't as it was foreseen is made again.
use super::*;
use crate::index::ReadyLeaves;
use crate::leaves::Keys;
use crate::prebuilt::LEAST;
use crate::private::{placed, Change};
use crate::run::{build, Moved, Together};
use btree::{Bound, Direction};

/// Files that are ready, by where the log asks for them.
#[derive(Default)]
pub(crate) struct Renewed {
    heaps: BTreeMap<usize, u32>,
    indexes: BTreeMap<usize, Index>,
    /// How many rows are where they were expected since a heap was cleared.
    arrived: BTreeMap<u32, usize>,
}

struct Index {
    phys: u32,
    /// How many rows its heap has got by then.
    rows: usize,
    keys: Arc<Keys>,
    leaves: ReadyLeaves,
}

impl Renewed {
    #[cfg(test)]
    pub(crate) fn spent(&self) -> bool { self.heaps.is_empty() && self.indexes.is_empty() }

    /// So many rows are where they belong in a heap that has got its file here.
    pub(crate) fn laid(&mut self, heap: u32, rows: usize) {
        if let Some(all) = self.arrived.get_mut(&heap) { *all = all.saturating_add(rows); }
    }

    /// `rows` more rows of a heap are where they were expected.
    pub(crate) fn arrived(&mut self, heap: u32, rows: usize) {
        let all = self.arrived.entry(heap).or_default();
        *all = all.saturating_add(rows);
    }
}

/// Where a load goes.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Place {
    /// Into the file that its table has.
    Old,
    /// Into this new one.
    New(u32),
    /// Into a new one, with rows that no page was made for.
    Unknown,
}

/// The new files up to some place in the log.
pub(crate) struct Files {
    heaps: BTreeMap<u32, File>,
    /// Tables whose rows have changed.
    touched: BTreeSet<u32>,
    /// How many more bytes may be held as pages, too.
    pub left: usize,
}

struct File {
    phys: u32,
    rows: usize,
    /// None once a row went in that no page was made for.
    moved: Option<Moved>,
}

impl Files {
    /// `limit` is the budget of the images. What a page holds is there twice
    /// until the commit is over. A private set may have a quarter of the
    /// budget and is charged more for a row or a key than is counted here, so
    /// all of it fits: a part that didn't would hold up every other commit.
    pub(crate) fn new(limit: usize) -> Files { Files { heaps: BTreeMap::new(), touched: BTreeSet::new(), left: limit / 4 } }

    /// Look at the next change, and get ready for it if it asks for a file.
    pub(crate) fn follow(&mut self, tx: &Txn, db: &Store, helpers: usize, n: usize, change: &Change, found: &mut Renewed)
        -> Result<(), SqlError> {
        match change {
            Change::Clear(rel) => {
                // One that the transaction made has no file to replace yet.
                let mut s = db.inner.lock()?;
                if tx.created(*rel) || s.names.phys(db.space, *rel).is_none() { return Ok(()); }
                let phys = spaces::allocate(&mut s)?;
                found.heaps.insert(n, phys);
                self.heaps.insert(*rel, File { phys, rows: 0, moved: Some(Moved::default()) });
            }
            Change::Refill(heap, index, keys) if self.fits(*heap, keys) => {
                let phys = {
                    let mut s = db.inner.lock()?;
                    if s.names.phys(db.space, *index).is_none() { return Ok(()); }
                    spaces::allocate(&mut s)?
                };
                found.indexes.insert(n, self.index(helpers, *heap, phys, keys));
            }
            // The file of a new relation has its OID as its number.
            Change::Fill(heap, index, _, keys) if self.fits(*heap, keys) => {
                found.indexes.insert(n, self.index(helpers, *heap, *index, keys));
            }
            // They are where the entries say, in whichever file.
            Change::Block(rel, new) => match self.heaps.get_mut(rel) {
                Some(file) => file.rows = file.rows.saturating_add(new.count()),
                None => { self.touched.remove(rel); }
            },
            Change::Row(rel, _, insert, _) => {
                self.touched.insert(*rel);
                // It changes one row.
                if !*insert { self.lose(*rel); }
            }
            Change::Rewrite(rel, ..) | Change::Renew(rel, _) | Change::Drop(rel) => {
                self.touched.insert(*rel);
                self.lose(*rel);
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether to make the pages of an index with these keys: it's known where
    /// the rows of its heap will be, and there is room, which it then has.
    fn fits(&mut self, heap: u32, keys: &Keys) -> bool {
        let known = match self.heaps.get(&heap) { Some(file) => file.moved.is_some(), None => !self.touched.contains(&heap) };
        if !known || keys.len() < LEAST { return false; }
        let size = keys.bytes().saturating_add(keys.len().saturating_mul(16));
        let Some(left) = self.left.checked_sub(size) else { return false; };
        self.left = left;
        true
    }

    fn index(&self, helpers: usize, heap: u32, phys: u32, keys: &Arc<Keys>) -> Index {
        let (rows, keys) = match self.heaps.get(&heap) {
            Some(File { rows, moved: Some(moved), .. }) => (*rows, placed(moved, heap, keys)),
            _ => (0, keys.clone()),
        };
        let pairs: Vec<(&[u8], Tid)> = keys.iter().collect();
        // The first block has what the tree knows about itself.
        let outline = btree::outline(&pairs, 1);
        let made = build(helpers, phys, &outline, crate::index::leaf);
        let leaves: ReadyLeaves = outline.iter().map(|l| l.block()).zip(made).collect();
        drop(outline);
        drop(pairs);
        Index { phys, rows, keys, leaves }
    }

    fn lose(&mut self, rel: u32) {
        if let Some(file) = self.heaps.get_mut(&rel) { file.moved = None; }
    }

    /// Where new rows of the table go; `made` says whether as whole pages.
    pub(crate) fn place(&mut self, rel: u32, made: bool) -> Place {
        if !made { self.lose(rel); }
        match self.heaps.get(&rel) {
            None => Place::Old,
            Some(File { phys, moved: Some(_), .. }) => Place::New(*phys),
            Some(_) => Place::Unknown,
        }
    }

    /// The new file of a table, if one was taken for it.
    pub(crate) fn file(&self, rel: u32) -> Option<u32> { self.heaps.get(&rel).map(|file| file.phys) }

    /// Pages were made for these rows.
    pub(crate) fn note(&mut self, run: Together) {
        let Some(file) = self.heaps.get_mut(&run.rel) else { return; };
        file.rows = file.rows.saturating_add(run.tids.len());
        if let Some(moved) = &mut file.moved { moved.runs.push(run); }
    }

    /// No pages were made for the rows that begin here.
    pub(crate) fn forget(&mut self, change: &Change) { if let Change::Row(rel, ..) = change { self.lose(*rel); } }
}

impl Txn {
    /// Do the change at `n` of the log with what is ready for it. False, with
    /// nothing done, if there is nothing or it doesn't fit.
    pub(crate) fn apply_renewed(&mut self, n: usize, change: &Change) -> Result<bool, SqlError> {
        let Some(ready) = self.prebuilt.as_mut().map(|p| &mut p.renewed) else { return Ok(false); };
        match change {
            Change::Clear(rel) => {
                let Some(phys) = ready.heaps.remove(&n) else { return Ok(false); };
                ready.arrived.insert(*rel, 0);
                self.clear_into(*rel, Some(phys))?;
            }
            Change::Refill(heap, index, _) => {
                let Some(new) = ready.indexes.remove(&n) else { return Ok(false); };
                if ready.arrived.get(heap).copied().unwrap_or(0) != new.rows { return Ok(false); }
                self.refill_into(*index, new.keys, Some(new.phys), new.leaves, || Ok(()))?;
            }
            Change::Fill(heap, index, spec, _) => {
                let Some(new) = ready.indexes.remove(&n) else { return Ok(false); };
                if ready.arrived.get(heap).copied().unwrap_or(0) != new.rows { return Ok(false); }
                self.create_reserved(*index)?;
                self.load_index(*index, (**spec).clone(), new.keys, new.leaves, || Ok(()))?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// `rewrite_relation` for a private set that has nothing else, and that
    /// has the table to itself. The rows keep their bytes, and so `xmin`.
    pub fn rewrite_privately<F>(&mut self, rel: u32, indexes: &[u32], mut check: F) -> Result<(), SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        if !self.private.enabled || !self.private.log.is_empty() || !self.renews(rel) {
            self.deny();
            return Err(SqlError::new("XX000", "cannot rewrite a relation with private changes".to_string()));
        }
        let (mut old, mut rows): (Vec<Tid>, Vec<Arc<Vec<u8>>>) = (Vec::new(), Vec::new());
        let mut trees = Vec::with_capacity(indexes.len());
        {
            let view = self.sight(rel)?.ok_or_else(corrupt)?;
            view.visit(rel, |tid, bytes| {
                check()?;
                old.push(tid);
                rows.push(Arc::new(bytes.to_vec()));
                Ok(true)
            })?;
            for index in indexes {
                let mut keys: Vec<(Vec<u8>, Tid)> = Vec::with_capacity(old.len());
                view.range(*index, Bound::Unbounded, Bound::Unbounded, Direction::Forward, |key, tid| {
                    check()?;
                    keys.push((key.to_vec(), tid));
                    Ok(true)
                })?;
                trees.push((*index, keys));
            }
        }
        self.private.withheld = true;
        let done = self.write_anew(rel, old, rows, trees, check);
        self.private.withheld = false;
        if done.is_err() { self.private.kept.remove(&rel); }
        done
    }

    /// Put these rows and index entries in place of what the table has.
    fn write_anew<F>(&mut self, rel: u32, old: Vec<Tid>, rows: Vec<Arc<Vec<u8>>>, trees: Vec<(u32, Vec<(Vec<u8>, Tid)>)>, mut check: F)
        -> Result<(), SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        self.append_private(Edit::Clear(rel), Change::Clear(rel))?;
        self.private.kept.insert(rel);
        // The new names rise as the old addresses do, so that entries keep
        // their order.
        let mut new: Vec<Tid> = Vec::with_capacity(old.len());
        let mut left = rows.into_iter();
        loop {
            check()?;
            let some: Vec<Arc<Vec<u8>>> = left.by_ref().take(TOGETHER).collect();
            if some.is_empty() { break; }
            new.extend(self.insert_bytes(rel, some)?);
        }
        for (index, mut keys) in trees {
            for (_, tid) in keys.iter_mut() {
                *tid = old.binary_search(tid).ok().and_then(|n| new.get(n)).copied()
                    .ok_or_else(|| SqlError::new("XX002", "an index has an entry without a row".to_string()))?;
            }
            self.refill_index(rel, index, keys, &mut check)?;
        }
        self.fitting()
    }
}

/// Rows that go into the set at once.
const TOGETHER: usize = 4096;
