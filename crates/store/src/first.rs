//! The first image of a database, for which every row and every index entry
//! is read. A `Reader` copies pages, as `Piece`s, any number of threads make
//! leaves of them, and a `First` puts those together in their order.
//!
//! The reader needs the installer lease while it copies, but may give it back
//! after any piece. What is committed until the end has to come to `follow`
//! then, all of it and in order. Each such change says what becomes of one
//! address or of one index entry. A piece that was copied later shows it
//! already, and applying it again leaves the same; one that was copied earlier
//! gets it now. So whenever a piece was copied, the end is what the store has.
//! A relation that was made, emptied or filled as a whole meanwhile is left
//! out, and read once more.
use super::*;
use crate::fills::{Fills, Over};
use crate::leaves::Reach;
use std::collections::VecDeque;

/// The pages of a heap in one piece.
const PAGES: u32 = 128;
/// The leaves of an index in one piece. They may lie anywhere in the file.
const LEAVES: usize = 64;
/// The numbers that the rows of a page have for themselves: one for each slot.
const SLOTS: u64 = 1 << 16;

/// What was copied of a relation.
pub struct Piece {
    rel: u32,
    home: Home,
    generation: u64,
    what: Raw,
}

enum Raw {
    /// It begins, with the file it has and the order of its keys.
    Begin(u32,Option<Spec>,Reach),
    /// Pages from this one on, the rows in them that go on elsewhere, what
    /// the numbers of the rows count from, and the fills of the table.
    Rows(storage::Copied,u32,Vec<(Tid,Vec<u8>)>,u64,Fills),
    Pairs(btree::Part),
    /// It has got another file or a fill since the piece before, or is gone.
    Gone,
}

/// The leaves of a piece.
pub struct Made {
    rel: u32,
    what: Leaves,
}

enum Leaves {
    Begin(u32,Option<Spec>,Reach),
    /// With the highest number given to a row.
    Rows(Pages<RowEntry>,u64),
    Pairs(Pages<PairEntry>),
    Gone,
}

impl Piece {
    /// What it holds in memory.
    pub fn size(&self) -> usize {
        match &self.what { Raw::Rows(pages,..) => pages.size(), Raw::Pairs(part) => part.size(), _ => 0 }
    }

    /// Make its leaves. That needs no lease, and fails with 53200 if there is
    /// no room for them.
    pub fn make(self) -> Result<Made,SqlError> {
        let Piece { rel, home, generation, what } = self;
        let what = match what {
            Raw::Begin(phys,spec,reach) => Leaves::Begin(phys,spec,reach),
            Raw::Gone => Leaves::Gone,
            Raw::Pairs(part) => {
                let mut pairs = Builder::new();
                part.pairs(|key,tid| pairs.add(((Key::of(key),tid),()),&home))?;
                Leaves::Pairs(pairs.finish(&home)?)
            }
            Raw::Rows(pages,first,long,base,fills) => {
                let mut over = Over::new(&fills);
                let mut rows = Builder::new();
                let mut long = long.into_iter();
                let mut last = base;
                pages.each(true,|n,page| {
                    if storage::page::header(page)?.page_type != storage::page::HEAP { return Ok(()); }
                    let start = base.saturating_add(u64::from(n.saturating_sub(first)).saturating_mul(SLOTS));
                    storage::heap_page::visit(page,|slot,tuple| {
                        if crate::spill::is_part(tuple) { return Ok(()); }
                        let whole;
                        let row = if crate::spill::is_long(tuple) {
                            whole = long.next().filter(|(tid,_)| *tid == (n,slot)).ok_or_else(corrupt)?.1;
                            whole.as_slice()
                        } else { tuple };
                        last = start.saturating_add(u64::from(slot)).saturating_add(1);
                        let made = over.row((n,slot),row)?;
                        rows.add_row((n,slot),last,last,made.as_deref().unwrap_or(row),&home)
                    })
                })?;
                Leaves::Rows(rows.finish(&home)?,last)
            }
        };
        Ok(Made { rel, what })
    }
}

/// Where a relation goes on.
enum Next {
    Page(u32),
    Key(Vec<u8>),
}

/// Copies relations one after the other.
pub struct Reader {
    store: Store,
    home: Home,
    generation: u64,
    todo: VecDeque<u32>,
    /// The relation at hand, with its file and the number of its last fill.
    at: Option<(u32,u32,u32,Next)>,
    /// Numbers for rows count from here.
    next: u64,
}

impl Reader {
    /// The next piece, or None at the end. The caller holds the installer
    /// lease, and no transaction has changed the store without a commit.
    pub fn read(&mut self) -> Result<Option<Piece>,SqlError> {
        let space = self.store.space();
        loop {
            let Some((rel,phys,fill,next)) = self.at.take() else {
                let Some(rel) = self.todo.pop_front() else { return Ok(None); };
                let s = self.store.inner.lock()?;
                let Some(phys) = s.names.phys(space,rel) else { continue; };
                let spec = s.trees.get(&phys).map(|tree| tree.specification().clone());
                let reach = Reach::of(&s.fills(phys));
                self.at = Some((rel,phys,reach.last,if spec.is_some() { Next::Key(Vec::new()) } else { Next::Page(0) }));
                return Ok(Some(self.piece(rel,Raw::Begin(phys,spec,reach))));
            };
            let s = self.store.inner.lock()?;
            if s.names.phys(space,rel) != Some(phys) || s.last_fill(phys) != fill { return Ok(Some(self.piece(rel,Raw::Gone))); }
            match next {
                Next::Page(first) => {
                    let heap = s.heaps.get(&phys).ok_or_else(corrupt)?.clone();
                    let fills = s.fills(phys);
                    drop(s);
                    let pool = &self.store.inner.pool;
                    let count = pool.files().num_pages(phys)?.saturating_sub(first).min(PAGES);
                    if count == 0 { continue; }
                    let pages = pool.copied(phys,first,count)?;
                    let mut long = Vec::new();
                    pages.each(false,|n,page| {
                        if storage::page::header(page)?.page_type != storage::page::HEAP { return Ok(()); }
                        storage::heap_page::visit(page,|slot,tuple| {
                            if crate::spill::is_long(tuple) {
                                long.push(((n,slot),crate::spill::get(&heap,(n,slot))?.ok_or_else(corrupt)?));
                            }
                            Ok(())
                        })
                    })?;
                    self.at = Some((rel,phys,fill,Next::Page(first.saturating_add(count))));
                    let base = self.next;
                    self.next = base.checked_add(u64::from(count).saturating_mul(SLOTS)).ok_or_else(exhausted)?;
                    return Ok(Some(self.piece(rel,Raw::Rows(pages,first,long,base,fills))));
                }
                Next::Key(low) => {
                    let tree = s.trees.get(&phys).ok_or_else(corrupt)?.clone();
                    drop(s);
                    let Some(part) = btree::Part::read(&tree,low,LEAVES)? else { continue; };
                    self.at = part.next().map(|key| (rel,phys,fill,Next::Key(key)));
                    return Ok(Some(self.piece(rel,Raw::Pairs(part))));
                }
            }
        }
    }

    fn piece(&self, rel: u32, what: Raw) -> Piece {
        Piece { rel, home: self.home.clone(), generation: self.generation, what }
    }
}

/// An image that isn't complete yet.
pub struct First {
    pub(super) image: Image,
    pub(super) budget: Budget,
}

impl First {
    /// Begin with nothing. No other image of the database has the number
    /// `csn`. None if there won't be room for it.
    pub fn new(store: &Store, budget: &Budget, csn: Csn) -> Result<Option<First>,SqlError> {
        if budget.limit() == 0 || budget.hopeless(store.volume()?) { return Ok(None); }
        // What failed before this has nothing to do with it.
        budget.cache.failed();
        let image = Image { rows: Shelf::default(), indexes: Shelf::default(), sizes: Shelf::default(), files: Shelf::default(), touched: BTreeMap::new(), listed: 0, catalog: Arc::default(),
            generation: csn, next: 0, cut: 0, bytes: 0,
            home: Home { meter: budget.meter.clone(), cache: Some(budget.cache.clone()) }, private: budget.private.clone(), live: None, helpers: 0 };
        Ok(Some(First { image, budget: budget.clone() }))
    }

    /// The relations that it doesn't have, and the size of their files.
    fn missing(&self, store: &Store) -> Result<(VecDeque<u32>,u64),SqlError> {
        let s = store.inner.lock()?;
        let (mut todo,mut size) = (VecDeque::new(),0u64);
        for (rel,phys) in s.names.space(store.space()) {
            if self.image.sizes.contains_key(&rel) { continue; }
            todo.push_back(rel);
            size = size.saturating_add(bytes(&store.inner,&s,phys)?);
        }
        Ok((todo,size))
    }

    /// The size of the files that are still to be read.
    pub fn left(&self, store: &Store) -> Result<u64,SqlError> { Ok(self.missing(store)?.1) }

    /// Reads what it doesn't have.
    pub fn reader(&self, store: &Store) -> Result<Reader,SqlError> {
        Ok(Reader { store: store.clone(), home: self.image.home.clone(), generation: self.image.generation,
            todo: self.missing(store)?.0, at: None, next: self.image.next })
    }

    /// Put the leaves of the next piece behind those before.
    pub fn take(&mut self, made: Made) -> Result<(),SqlError> {
        let Made { rel, what } = made;
        let image = &mut self.image;
        image.touch(rel);
        let size = match what {
            Leaves::Begin(phys,spec,reach) => {
                if image.sizes.insert(rel,0).is_some() { return Err(corrupt()); }
                image.files.insert(rel,phys);
                match spec {
                    Some(spec) => { image.indexes.insert(rel,Index { spec: Arc::new(spec), pairs: Pages::default() }); }
                    None => {
                        let mut rows = Pages::default();
                        rows.reaches(reach);
                        image.rows.insert(rel,rows);
                    }
                }
                512
            }
            Leaves::Rows(rows,last) => {
                image.next = image.next.max(last);
                let size = rows.bytes();
                image.rows.get_mut(&rel).ok_or_else(corrupt)?.join(rows)?;
                size
            }
            Leaves::Pairs(pairs) => {
                let size = pairs.bytes();
                image.indexes.get_mut(&rel).ok_or_else(corrupt)?.pairs.join(pairs)?;
                size
            }
            Leaves::Gone => { image.remove(rel); 0 }
        };
        image.charge(size,self.budget.limit())
    }

    /// Take in what a transaction changed that has committed since the reader
    /// began, or since the last call. All pieces of the reader come first. False if the changes don't tell. Then
    /// this is of no use any more.
    pub fn follow(&mut self, changes: Changes) -> Result<bool,SqlError> {
        if changes.lost { return Ok(false); }
        for (_,edit) in changes.edits {
            match edit {
                Edit::Row(rel,old,new) => self.row(rel,old,new)?,
                Edit::Pair(rel,key,tid,add) => self.pair(rel,((Key::of(&key),tid),()),add)?,
                // The entries are read when all else is there.
                Edit::Define(..) => {}
                Edit::Load(rel,fresh) => {
                    self.image.forget(rel);
                    for (index,_) in &fresh.pairs { self.image.forget(*index); }
                }
                Edit::Bulk(rel,new) => {
                    self.image.forget(rel);
                    for keys in &new.keys { self.image.forget(keys.index); }
                }
                Edit::Renew(rel,_) | Edit::Erase(rel,_) | Edit::Block(rel,_) | Edit::Create(rel) | Edit::Fill(rel,..) | Edit::Drop(rel) | Edit::Clear(rel) | Edit::Refill(rel,_) | Edit::Relay(rel,_) | Edit::Filled(rel,_) => self.image.forget(rel),
            }
        }
        Ok(true)
    }

    /// Have a row at its new address and nowhere else.
    fn row(&mut self, rel: u32, old: Option<Tid>, new: Option<(Tid,Arc<Vec<u8>>)>) -> Result<(),SqlError> {
        let image = &mut self.image;
        let fresh = image.number()?;
        let version = image.number()?;
        image.touch(rel);
        let Some(rows) = image.rows.get_mut(&rel) else { return Ok(()); };
        let mut id = None;
        if let Some(tid) = old {
            if let Some(row) = rows.get(&tid)? {
                rows.change(&tid,None,&image.home)?;
                image.bytes = image.bytes.saturating_sub(row.weight());
                id = Some(row.1.0);
            }
        }
        let Some((tid,bytes)) = new else { return Ok(()); };
        // A row of another transaction may have been there first.
        let there = rows.get(&tid)?;
        let id = id.or(there.as_ref().map(|row| row.1.0)).unwrap_or(fresh);
        let row: RowEntry = (tid,(id,version,Bytes::whole(bytes)));
        let weight = row.weight();
        rows.change(&tid,Some(row),&image.home)?;
        image.bytes = image.bytes.saturating_sub(there.map_or(0,|row| row.weight()));
        image.charge(weight,self.budget.limit())
    }

    /// Have or not have an index entry.
    fn pair(&mut self, rel: u32, pair: PairEntry, add: bool) -> Result<(),SqlError> {
        let image = &mut self.image;
        image.touch(rel);
        let Some(index) = image.indexes.get_mut(&rel) else { return Ok(()); };
        if index.pairs.get(&pair.0)?.is_some() == add { return Ok(()); }
        let weight = pair.weight();
        let key = pair.0.clone();
        index.pairs.change(&key,add.then_some(pair),&image.home)?;
        if add { return image.charge(weight,self.budget.limit()); }
        image.bytes = image.bytes.saturating_sub(weight);
        Ok(())
    }

    /// As an image to go on from with `Txn::prepare_image`, which reads the
    /// relations that are still missing, the definitions and the sizes. The
    /// caller holds the installer lease, and `follow` has had every commit.
    pub fn finish(mut self, store: &Store) -> Result<SnapshotGuard,SqlError> {
        self.renew(store)?;
        let First { image, budget } = self;
        let db = &store.inner;
        let s = db.lock()?;
        // No commit has this version, so nothing of it is kept.
        let changes = ChangeBatch { xid: 0, csn: 0, end: 0, schema: u64::MAX, reset: true, count: 0 };
        Ok(SnapshotGuard(Arc::new(Root::new(image,changes,&budget,db,&s,store.space())?)))
    }
}

impl Image {
    /// Leave a relation out if it is there.
    pub(super) fn forget(&mut self, rel: u32) {
        if self.sizes.contains_key(&rel) { self.remove(rel); }
    }
}

impl Changes {
    /// About what the list takes in memory.
    pub fn size(&self) -> usize { self.bytes }
}

fn bytes(db: &Shared, s: &State, phys: u32) -> Result<u64,SqlError> {
    Ok(u64::from(s.pages(db.pool.files(),phys)?).saturating_mul(8192))
}

impl Store {
    /// The size of the files of this database's relations.
    pub fn volume(&self) -> Result<u64,SqlError> {
        let s = self.inner.lock()?;
        let mut size = 0u64;
        for (_,phys) in s.names.space(self.space()) { size = size.saturating_add(bytes(&self.inner,&s,phys)?); }
        Ok(size)
    }
}
