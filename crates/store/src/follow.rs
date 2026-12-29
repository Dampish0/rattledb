//! How an image follows the log on a standby: the rows of each page that the
//! log changed are compared with those that the image has, and the entries that
//! it names are there afterwards or not. Where nothing differs, nothing is
//! copied. The caller holds the installer lease, so that no log is repeated
//! meanwhile, and the store is between two transactions.
use super::*;
use crate::leaves::Cursor;
use crate::touched::{Repeated, Seen};

/// The pages whose changes are applied together.
const TOGETHER: usize = 64;

/// A row of a page: whole, or the head of one that goes on elsewhere.
type Found = (Tid,Vec<u8>,bool);

impl First {
    /// Go on from what `prior` shows. None if that can't be read any more.
    pub fn after(prior: &SnapshotGuard, budget: &Budget) -> Option<First> {
        if budget.limit() == 0 || budget.cache.failed() { return None; }
        Some(First { image: prior.0.image.clone(), budget: budget.clone() })
    }

    /// Take in what the log has changed since. A relation that it can't tell
    /// of is left out, and has to be read once more.
    pub fn repeat(&mut self, store: &Store, changes: &Repeated) -> Result<(),SqlError> {
        for (rel,(file,seen)) in &changes.relations {
            if self.image.files.get(rel) != Some(file) { self.image.forget(*rel); continue; }
            match seen {
                Seen::Pages(pages) => {
                    let mut pages: Vec<u32> = pages.iter().copied().collect();
                    pages.sort_unstable();
                    for some in pages.chunks(TOGETHER) { self.pages(store,*rel,*file,some)?; }
                }
                Seen::Pairs(pairs) => {
                    let mut pairs: Vec<(&(Vec<u8>,Tid),bool)> = pairs.iter().map(|(pair,there)| (pair,*there)).collect();
                    pairs.sort_unstable();
                    self.pairs(*rel,&pairs)?;
                }
                Seen::All => self.image.forget(*rel),
            }
        }
        Ok(())
    }

    /// Leave out the relations that have another file by now, or none.
    pub fn renew(&mut self, store: &Store) -> Result<(),SqlError> {
        let s = store.inner.lock()?;
        for rel in self.image.files.keys() {
            if s.names.phys(store.space(),rel) != self.image.files.get(&rel).copied() { self.image.forget(rel); }
        }
        Ok(())
    }

    /// The next image `csn`, for log that defined nothing. If it lacks a
    /// relation it comes back as it is, for `finish`.
    pub fn next(mut self, store: &Store, csn: Csn, schema: u64) -> Result<Result<SnapshotGuard,First>,SqlError> {
        let db = &store.inner;
        let s = db.lock()?;
        if !self.image.measure(db,&s,store.space())? { return Ok(Err(self)); }
        // It holds the commits of many transactions, and none of this server.
        let changes = ChangeBatch { xid: 0, csn, end: 0, schema, reset: true, count: 0 };
        Ok(Ok(SnapshotGuard(Arc::new(Root::new(self.image,changes,&self.budget,db,&s,store.space())?))))
    }

    /// Have the rows of these pages, which rise, as they are.
    fn pages(&mut self, store: &Store, rel: u32, file: u32, blocks: &[u32]) -> Result<(),SqlError> {
        let pool = &store.inner.pool;
        let heap = store.inner.lock()?.heaps.get(&file).ok_or_else(corrupt)?.clone();
        let count = pool.files().num_pages(file)?;
        let (mut gone,mut come) = (Vec::new(),Vec::new());
        {
            let Some(rows) = self.image.rows.get(&rel) else { return Err(corrupt()); };
            for &block in blocks {
                let mut old = rows.cursor_from(&(block,0))?;
                let mut before = within(&mut old,block)?;
                let found = if block < count { read(pool,file,block)? } else { Vec::new() };
                for (tid,mut row,long) in found {
                    if long { row = crate::spill::get(&heap,tid)?.ok_or_else(corrupt)?; }
                    while before.as_ref().map_or(false,|e| e.0 < tid) {
                        if let Some(e) = before { gone.push((0,Edit::Row(rel,Some(e.0),None))); }
                        before = within(&mut old,block)?;
                    }
                    let same = before.as_ref().filter(|e| e.0 == tid).map(|e| e.1.2.as_slice() == row.as_slice());
                    if same.is_some() { before = within(&mut old,block)?; }
                    if same == Some(true) { continue; }
                    come.push((0,Edit::Row(rel,same.map(|_| tid),Some((tid,Arc::new(row))))));
                }
                while let Some(e) = before {
                    gone.push((0,Edit::Row(rel,Some(e.0),None)));
                    before = within(&mut old,block)?;
                }
            }
        }
        gone.append(&mut come);
        self.image.apply_all(&gone,self.budget.limit(),true)
    }

    /// Have these entries, which rise, or not have them.
    fn pairs(&mut self, rel: u32, pairs: &[(&(Vec<u8>,Tid),bool)]) -> Result<(),SqlError> {
        let (mut gone,mut come) = (Vec::new(),Vec::new());
        {
            let Some(index) = self.image.indexes.get(&rel) else { return Err(corrupt()); };
            for ((key,tid),there) in pairs {
                if index.pairs.get(&(Key::of(key),*tid))?.is_some() == *there { continue; }
                let edit = (0,Edit::Pair(rel,key.clone(),*tid,*there));
                if *there { come.push(edit); } else { gone.push(edit); }
            }
        }
        gone.append(&mut come);
        self.image.apply_all(&gone,self.budget.limit(),true)
    }
}

/// The next row of that page.
fn within(rows: &mut Cursor<'_,RowEntry>, block: u32) -> Result<Option<RowEntry>,SqlError> {
    Ok(rows.next()?.filter(|e| e.0.0 == block))
}

/// The rows that a page has now.
fn read(pool: &storage::BufferPool, file: u32, block: u32) -> Result<Vec<Found>,SqlError> {
    let guard = pool.pin_read(file,block)?;
    let page = guard.page()?;
    let mut found = Vec::new();
    // One that was never written is empty.
    if page.iter().all(|b| *b == 0) || storage::page::header(page)?.page_type != storage::page::HEAP { return Ok(found); }
    storage::heap_page::visit(page,|slot,tuple| {
        if crate::spill::is_part(tuple) { return Ok(()); }
        let long = crate::spill::is_long(tuple);
        found.push(((block,slot),if long { Vec::new() } else { tuple.to_vec() },long));
        Ok(())
    })?;
    Ok(found)
}
