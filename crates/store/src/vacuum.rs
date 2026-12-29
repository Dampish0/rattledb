//! `VACUUM`: learn a heap's free space, free empty index pages, or write a table and its indexes
//! again into new files. The first two run beside writers: only to free pages does it take the
//! writer's place, for a few pages at a time. A rewrite is a drop and a create of relations that
//! keep their OIDs, made of records that exist: rollback, recovery, standbys
//! and backups treat it like any other change of relations. See
//! docs/store.md "VACUUM".

use std::collections::BTreeMap;
use std::sync::Arc;
use btree::{Bound, Direction};
use storage::{apply, heap_page, page, Page, PageOp};
use types::SqlError;
use wal::Record;
use crate::txn::{heap, missing};
use crate::{corrupt, recovery, spaces, spill, Edit, Shared, State, Store, Tid, Txn};

/// Fills the pages of a new heap one after another, in memory. A page is
/// logged once, whole and redo only: rollback drops the file.
struct Packer {
    rel: u32,
    n: u32,
    page: Box<Page>,
    filled: bool,
}

impl Packer {
    fn new(rel: u32) -> Packer {
        let mut p = Box::new([0; page::PAGE_SIZE]);
        heap_page::init(&mut p);
        Packer { rel, n: 0, page: p, filled: false }
    }

    fn insert(&mut self, db: &Shared, s: &mut State, tuple: &[u8]) -> Result<Tid, SqlError> {
        if let Some(slot) = heap_page::insert(&mut self.page, tuple)? {
            self.filled = true;
            return Ok((self.n, slot));
        }
        self.flush(db, s)?;
        self.n = self.n.checked_add(1).ok_or_else(corrupt)?;
        heap_page::init(&mut self.page);
        let slot = heap_page::insert(&mut self.page, tuple)?.ok_or_else(corrupt)?;
        self.filled = true;
        Ok((self.n, slot))
    }

    fn flush(&mut self, db: &Shared, s: &mut State) -> Result<(), SqlError> {
        if !self.filled { return Ok(()); }
        let files = db.pool.files();
        while files.num_pages(self.rel)? <= self.n { files.extend(self.rel)?; }
        let mut pin = db.pool.pin_write(self.rel, self.n)?;
        let op = PageOp::FullImage(self.page.clone());
        let end = db.wal.append(&Record::new(0, 0, recovery::page_record(self.rel, self.n, &op)))?;
        s.dirty.entry((self.rel, self.n)).or_insert(end);
        apply(pin.page_mut()?, &op, end)?;
        self.filled = false;
        Ok(())
    }
}

/// How many index pages one step frees. Other sessions' commits wait for it.
const STEP: u32 = 32;

/// Pages of an index that `Store::sweep_index` can free: those below the
/// inner page for this key, or below the first one.
pub struct Emptied {
    pub index: u32,
    from: Option<Vec<u8>>,
}

impl Store {
    /// Free some of the pages that `Txn::emptied` found, in a transaction of
    /// its own that changes no row and no snapshot. Returns whether to come
    /// again for more. An index that is gone by now has none. The caller has
    /// the writer's place, so scans that take no latch cannot meet a page on
    /// its way out.
    pub fn sweep_index(&self, place: &Emptied) -> Result<bool, SqlError> {
        let mut tx = self.begin()?;
        let more = tx.sweep_step(place.index, place.from.as_deref()).map(|s| s.map_or(false, |s| s.more));
        match more {
            Ok(more) => tx.commit().map(|_| more),
            Err(e) => {
                tx.abort()?;
                Err(e)
            }
        }
    }
}

impl Txn {
    /// Look at every page of a table that isn't known, so that inserts find
    /// all its room. Writes nothing, and others can write meanwhile.
    pub fn survey_relation<F>(&self, rel: u32, mut check: F) -> Result<(), SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        if self.temp.contains(rel) { return Ok(()); }
        let db = self.cluster()?;
        let found = {
            let s = db.lock()?;
            self.stored_as(&s, rel).and_then(|phys| s.heaps.get(&phys).cloned().map(|heap| (phys, heap)))
        };
        // Without one it was dropped or rewritten after this snapshot.
        let Some((phys, heap)) = found else { return Ok(()); };
        loop {
            check()?;
            // A writer may need every buffer but the one that this takes, so
            // they take turns.
            let turn = db.lock()?;
            // TRUNCATE and others can put a new file in its place at any time.
            if !turn.heaps.contains_key(&phys) || !heap.survey()? { return Ok(()); }
        }
    }

    /// The file behind `rel` as this transaction knows it.
    fn stored_as(&self, s: &State, rel: u32) -> Option<u32> {
        match &self.snapshot {
            Some(_) => self.filled()?.file(rel),
            None => self.resolve(s, rel).ok(),
        }
    }

    /// Where deletions left pages of an index empty, for `Store::sweep_index`.
    /// Writes nothing, and others can write meanwhile.
    pub fn emptied<F>(&self, rel: u32, mut check: F) -> Result<Vec<Emptied>, SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        let mut found = Vec::new();
        if self.temp.contains(rel) { return Ok(found); }
        let db = self.cluster()?;
        let tree = {
            let s = db.lock()?;
            self.stored_as(&s, rel).and_then(|phys| s.trees.get(&phys).cloned().map(|tree| (phys, tree)))
        };
        let Some((phys, tree)) = tree else { return Ok(found); };
        let mut from: Option<Vec<u8>> = None;
        let mut slot = 0;
        loop {
            check()?;
            let look = {
                // See `survey_relation`.
                let turn = db.lock()?;
                if !turn.trees.contains_key(&phys) { return Ok(Vec::new()); }
                tree.emptied(from.as_deref(), slot)?
            };
            if let (false, Some(more)) = (look.found, look.more) {
                slot = more;
                continue;
            }
            if look.found { found.push(Emptied { index: rel, from }); }
            if look.next.is_none() { return Ok(found); }
            from = look.next;
            slot = 0;
        }
    }

    /// Free some of the empty pages below one inner page. None if the index
    /// is gone.
    fn sweep_step(&mut self, rel: u32, from: Option<&[u8]>) -> Result<Option<btree::Swept>, SqlError> {
        let db = self.shared()?;
        let mut s = db.lock()?;
        let Ok(phys) = self.resolve(&s, rel) else { return Ok(None); };
        let Some(tree) = s.trees.get(&phys).cloned() else { return Ok(None); };
        tree.sweep(from, STEP, &mut |r, n, op| crate::index::append(&db, &mut s, r, n, op)).map(Some)
    }

    /// Free the pages of an index that deletions left empty, for its next page
    /// splits. The store's lock is given up after each inner page. Returns how
    /// many went. The caller excludes every other writer, so scans that take
    /// no latch cannot meet a page on its way out.
    pub fn sweep_index<F>(&mut self, rel: u32, mut check: F) -> Result<u32, SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        if self.temp.contains(rel) { return Ok(0); }
        // The statement runs again as a writer.
        if self.snapshot.is_some() { return Ok(0); }
        let mut freed = 0u32;
        let mut from: Option<Vec<u8>> = None;
        loop {
            check()?;
            let step = self.sweep_step(rel, from.as_deref())?.ok_or_else(missing)?;
            freed = freed.saturating_add(step.freed);
            if step.more { continue; }
            if step.next.is_none() { return Ok(freed); }
            from = step.next;
        }
    }

    /// Give an OID an empty file in place of the one it has, which goes when
    /// the transaction commits. Returns the old and the new physical number.
    pub(crate) fn replace_file(&mut self, db: &Shared, s: &mut State, rel: u32) -> Result<(u32, u32), SqlError> {
        let new = spaces::allocate(s)?;
        Ok((self.replace_with(db, s, rel, new)?, new))
    }

    /// The same with a number that `allocate` gave before. Returns the old one.
    pub(crate) fn replace_with(&mut self, db: &Shared, s: &mut State, rel: u32, new: u32) -> Result<u32, SqlError> {
        let old = self.resolve(s, rel)?;
        self.unregister(db, s, old)?;
        self.register(db, s, new, self.space, rel)?;
        Ok(old)
    }

    /// Write a table's rows, packed and with their bytes unchanged (so with
    /// their `xmin`), into a new file, and build its indexes again from their
    /// own keys with the rows' new addresses. `indexes` must be all of them.
    /// The caller excludes every other writer of the table.
    pub fn rewrite_relation<F>(&mut self, rel: u32, indexes: &[(u32, btree::Spec)], mut check: F)
        -> Result<(), SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        if self.temp.contains(rel) { return Ok(()); }
        if self.private.definitions || self.pending() {
            self.deny();
            return Err(SqlError::new("XX000", "cannot rewrite a relation with private changes".to_string()));
        }
        let db = self.shared()?;
        let mut s = db.lock()?;
        // Rows move in the order of their addresses and each takes a later
        // address than the one before, so index entries keep their order.
        let phys = self.resolve(&s, rel)?;
        let old = heap(&s, phys)?;
        // They go with the old file, so the rows get what these have for them.
        let fills = s.fills(phys);
        let mut over = crate::fills::Over::new(&fills);
        let (_, target) = self.replace_file(&db, &mut s, rel)?;
        // The published image names rows by address. Dropping the relation
        // from it makes the commit read the new files.
        self.journal.push(Edit::Drop(rel));
        let mut packer = Packer::new(target);
        let mut moved = BTreeMap::new();
        spill::scan(&old, |tid, row| {
            check()?;
            let made = over.row(tid, row)?;
            let row = made.as_deref().unwrap_or(row);
            let first = spill::pack(row, |part| packer.insert(&db, &mut s, part))?;
            moved.insert(tid, packer.insert(&db, &mut s, &first)?);
            Ok(())
        })?;
        packer.flush(&db, &mut s)?;
        for (index, spec) in indexes {
            check()?;
            let phys = self.resolve(&s, *index)?;
            let tree = crate::index::open(&db, &mut s, phys, spec.clone())?;
            let mut entries = Vec::new();
            tree.range_isolated(Bound::Unbounded, Bound::Unbounded, Direction::Forward, |key, tid| {
                check()?;
                let to = moved.get(&tid).copied().ok_or_else(|| {
                    SqlError::new("XX002", format!("index \"{}\" has an entry without a row", spec.name))
                })?;
                entries.push((key.to_vec(), to));
                Ok(true)
            })?;
            let (_, target) = self.replace_file(&db, &mut s, *index)?;
            self.journal.push(Edit::Drop(*index));
            let tree = Arc::new(btree::Btree::create(db.pool.clone(), target, spec.clone())?);
            tree.set_redo_lsn(s.horizon)?;
            tree.rebuild(entries.iter().map(|(key, tid): &(Vec<u8>, Tid)| (key.as_slice(), *tid)),
                &mut crate::index::Building { db: &db, state: &mut s, helpers: 0, ready: Default::default(), check: &mut check })?;
            if s.trees.insert(target, tree).is_some() { return Err(missing()); }
        }
        Ok(())
    }

    /// The physical file behind `rel` as this transaction reads it. It changes
    /// when the rows are rewritten, so an address is only good beside the file
    /// it was read from. A new file whose rows have kept their addresses counts
    /// as the old one. Asking does not take a snapshot reader off its path.
    pub fn relation_file(&self, rel: u32) -> Option<u32> {
        if self.snapshot.is_some() {
            // The file of a table that is written anew comes with COMMIT.
            if let Some(n) = self.private.remade.get(&rel) { return u32::MAX.checked_sub(u32::try_from(*n).ok()?); }
            let file = self.filled()?.file(rel)?;
            return Some(self.sequencer.as_ref().map_or(file, |q| q.shared().origin(file)));
        }
        let db = self.owner.as_ref()?;
        let file = {
            let s = db.lock().ok()?;
            self.resolve(&s, rel).ok()?
        };
        Some(db.origin(file))
    }
}
