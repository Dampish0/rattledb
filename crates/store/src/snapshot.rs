//! Optional bridge for the single installer. A root owns every heap and every
//! index at one complete decision, in leaves that are in memory or in the
//! scratch file (leaves.rs). No live buffer pins occur in a reader. A reader
//! cannot chase a relocated TID into another generation.
use super::*;
use btree::{Bound, Direction, Spec};
use crate::bytes::{Bytes, Key};
use crate::fills::Over;
use crate::live::Live;
use crate::leaves::{Builder, Cache, Entry, Home, Meter, Pages, PairEntry, RowEntry};
use crate::scratch::Scratch;
use crate::shelf::Shelf;
use std::sync::atomic::{AtomicUsize, Ordering};
use types::Value;

#[path = "by_key.rs"]
mod by_key;
pub use by_key::{Found, Seen, Sight};
#[path = "first.rs"]
mod first;
pub use first::{First, Made, Piece, Reader};
#[path = "follow.rs"]
mod follow;

pub type TransactionId = u64;
pub type CommandId = u64;
pub type Csn = u64;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct RowId {
    pub incarnation: u32,
    pub generation: u64,
    pub slot: u64,
}

fn exhausted() -> SqlError { SqlError::new("54000", "snapshot identity exhausted".to_string()) }
/// Whether what a private meter counts, and all of them together, still fit.
pub(crate) fn room(meter: &Meter, limit: usize) -> Result<(),SqlError> {
    if meter.live() > limit { return Err(full()); }
    if limit != usize::MAX {
        if let Some(pool) = &meter.parent {
            if pool.live() > pool.cap { return Err(full()); }
        }
    }
    Ok(())
}

pub(crate) fn full() -> SqlError { SqlError::new("53200", "snapshot budget exhausted".to_string()) }

#[derive(Clone)]
struct Index {
    /// Shared, as each commit copies the list of the indexes.
    spec: Arc<Spec>,
    pairs: Pages<PairEntry>,
}

/// The installer records logical edits separately from physical undo.
/// A move is one edit even if the heap logged two before-images.
#[derive(Clone)]
pub enum Edit {
    Row(u32, Option<Tid>, Option<(Tid,Arc<Vec<u8>>)>),
    Pair(u32, Vec<u8>, Tid, bool),
    /// New versions of many rows, whose places stay, and what the indexes lose
    /// and get if it changes keys. Only private sets hold this.
    Renew(u32, Arc<crate::Renewal>),
    /// Many rows go, with their entries in all indexes. Only private sets hold this.
    Erase(u32, Arc<crate::Erasure>),
    /// All rows of a heap that has just been cleared. Only private sets hold this.
    Block(u32, Arc<crate::Block>),
    /// Many new rows of a heap, with the pairs of all its indexes. Only
    /// private sets hold this.
    Bulk(u32, Arc<crate::Bulk>),
    /// A new empty heap, or a new empty index. Only private sets hold this
    /// and the two below: the installer's image reads the store instead.
    Create(u32),
    /// A new index with all its entries, in order.
    Fill(u32, Arc<Spec>, Arc<crate::leaves::Keys>),
    Drop(u32),
    /// All rows of a heap go at once: it has a new empty file.
    Clear(u32),
    /// These entries, in order, in place of all that an index had.
    Refill(u32, Arc<crate::leaves::Keys>),
    /// Many new rows of a heap at once, with the pairs of its indexes, or many
    /// new pairs of this index. Only the installer's journal holds this.
    Load(u32, Box<crate::leaves::Fresh>),
    /// All rows of a heap in a new file, most of them where they were. Only the
    /// installer's journal holds this.
    Relay(u32, Box<crate::leaves::Relaid>),
    /// New values of one column for many rows of a heap, which stay as they are.
    Filled(u32, Arc<crate::fills::Fill>),
    /// A catalog entry's value before and after.
    Define(u32, Option<Arc<Vec<u8>>>, Option<Arc<Vec<u8>>>),
}

impl Edit {
    /// How many edits of single rows and entries this stands for.
    pub(crate) fn count(&self) -> usize {
        match self {
            Edit::Fill(_,_,keys) | Edit::Refill(_,keys) => keys.len(),
            Edit::Renew(_,new) => new.edits(),
            Edit::Erase(_,gone) => gone.edits(),
            Edit::Block(_,new) => new.count(),
            Edit::Bulk(_,new) => new.edits(),
            _ => 1,
        }
    }

    pub(crate) fn relation(&self) -> u32 {
        match self { Edit::Row(r,..) | Edit::Pair(r,..) | Edit::Renew(r,_) | Edit::Erase(r,_) | Edit::Block(r,_) | Edit::Bulk(r,_) | Edit::Create(r) | Edit::Fill(r,..) | Edit::Drop(r) | Edit::Clear(r) | Edit::Refill(r,_)
            | Edit::Load(r,_) | Edit::Relay(r,_) | Edit::Filled(r,_) | Edit::Define(r,..) => *r }
    }
}

/// Rows and index entries that leave an image together.
#[derive(Default)]
struct Gone {
    rows: BTreeMap<u32,Vec<Tid>>,
    pairs: BTreeMap<u32,Vec<(Key,Tid)>>,
}

/// Fewer edits than this go into an image one by one.
const FEW: usize = 32;
/// The most that wait to go in together, since they are all in memory twice.
const TOGETHER: usize = 16_384;

/// Catalog entries by key.
pub(crate) type Definitions = BTreeMap<u32,Arc<Vec<u8>>>;

#[derive(Default)]
pub(crate) struct Journal {
    pub command: CommandId,
    pub edits: Vec<(CommandId,Edit)>,
    pub limit: usize,
    bytes: usize,
    overflow: bool,
}

impl Journal {
    pub fn push(&mut self, edit: Edit) {
        if self.limit == 0 || self.overflow { return; }
        let bytes = match &edit {
            Edit::Row(_,_,Some((_,v))) => v.len(),
            Edit::Pair(_,v,..) => v.len(),
            // What they say is in the image only.
            _ => 0,
        };
        self.bytes = self.bytes.saturating_add(96).saturating_add(bytes);
        if self.bytes > self.limit { self.overflow = true; return; }
        self.edits.push((self.command,edit));
    }

    /// Push new rows of a heap or new pairs of an index that are cut into
    /// leaves. They count as if each had been pushed: `count` of them with
    /// `bytes` in all.
    pub fn load(&mut self, rel: u32, fresh: crate::leaves::Fresh, count: usize, bytes: usize) {
        if self.limit == 0 || self.overflow { return; }
        let bytes = count.saturating_mul(96).saturating_add(bytes);
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > self.limit { self.overflow = true; return; }
        self.edits.push((self.command,Edit::Load(rel,Box::new(fresh))));
    }

    pub fn mark(&self) -> (usize,usize,bool) { (self.edits.len(),self.bytes,self.overflow) }
    pub fn overflowed(&self) -> bool { self.overflow }

    pub fn rewind(&mut self, mark: (usize,usize,bool)) {
        self.edits.truncate(mark.0);
        self.bytes = mark.1;
        self.overflow = mark.2;
    }
}

pub struct ChangeBatch {
    pub xid: TransactionId,
    pub csn: Csn,
    pub end: u64,
    pub schema: u64,
    pub reset: bool,
    count: usize,
}

impl ChangeBatch {
    /// How many rows, index entries and definitions the commits changed. The
    /// changes themselves are in the image, and nothing keeps them beside it:
    /// after a load they would take more than its rows do.
    pub fn count(&self) -> usize { self.count }
}

#[derive(Clone)]
struct Image {
    /// So many more threads may help with the next edits. An image that others
    /// can see has none.
    helpers: usize,
    generation: u64,
    /// The last number given to a row or to a version of one.
    next: u64,
    /// `next` when the image was published: later versions are not in it.
    cut: u64,
    rows: Shelf<Pages<RowEntry>>,
    indexes: Shelf<Index>,
    sizes: Shelf<i64>,
    /// The physical file that each committed relation was read from.
    files: Shelf<u32>,
    /// The relations that changed since the image was published or copied
    /// from one that was, or that it lacks, with how many twigs each had. A
    /// commit looks at these only, not at all that the database has.
    touched: BTreeMap<u32,usize>,
    /// The twigs of all relations, as many as there were before that.
    listed: usize,
    /// The catalog entries of this database and the cluster's.
    catalog: Arc<Definitions>,
    /// Logical size of the complete image, shared leaves included.
    bytes: usize,
    home: Home,
    /// Pool of all private write sets forked from this lineage.
    private: Arc<Meter>,
    /// The database doesn't fit: this reads the store, and `rows` and `indexes`
    /// have nothing (crate::live).
    live: Option<Live>,
}

impl Image {
    fn empty(budget: &Budget, csn: Csn) -> Image {
        Image { rows: Shelf::default(), indexes: Shelf::default(), sizes: Shelf::default(), files: Shelf::default(), touched: BTreeMap::new(), listed: 0, catalog: Arc::default(),
            generation: csn, next: 0, cut: 0, bytes: 0,
            home: Home { meter: budget.meter.clone(), cache: Some(budget.cache.clone()) }, private: budget.private.clone(), live: None, helpers: 0 }
    }

    /// Compare complete physical order at the same installer boundary.
    /// No SQL, volatile expression or policy is evaluated a second time.
    fn check(&self, state: &State, space: u32) -> Result<(),SqlError> {
        let phys = |rel: &u32| state.names.phys(space,*rel).ok_or_else(corrupt);
        for (rel,pages) in self.rows.each() {
            let file = phys(&rel)?;
            // A sequence moves on without a commit, and is never read here.
            if state.counters.contains_key(&file) { continue; }
            let mut rows = pages.cursor();
            let fills = state.fills(file);
            let mut over = Over::new(&fills);
            crate::spill::scan(&**state.heaps.get(&file).ok_or_else(corrupt)?, |tid,row| {
                let made = over.row(tid,row)?;
                let row = made.as_deref().unwrap_or(row);
                let (t,(_,_,bytes)) = rows.next()?.ok_or_else(corrupt)?;
                if t != tid || bytes.as_slice() != row { return Err(corrupt()); }
                Ok(())
            })?;
            if rows.next()?.is_some() { return Err(corrupt()); }
        }
        for (rel,index) in self.indexes.each() {
            let mut pairs = index.pairs.cursor();
            state.trees.get(&phys(&rel)?).ok_or_else(corrupt)?.range_isolated(
                Bound::Unbounded,Bound::Unbounded,Direction::Forward,|key,tid| {
                    let ((k,t),_) = pairs.next()?.ok_or_else(corrupt)?;
                    if k.as_slice() != key || t != tid { return Err(corrupt()); }
                    Ok(true)
                })?;
            if pairs.next()?.is_some() { return Err(corrupt()); }
        }
        Ok(())
    }

    /// Grow the logical size. The limit applies to the image's meter:
    /// for a published image the shared meter, which already holds the
    /// published root and every pinned one; for a private image only that
    /// transaction's own copies, and then the private pool is capped too.
    /// `usize::MAX` means unlimited (a REPEATABLE READ private set).
    /// A published image makes room first by forgetting cold leaves, in the
    /// end those that this very commit made.
    fn charge(&mut self, n: usize, limit: usize) -> Result<(),SqlError> {
        self.bytes = self.bytes.checked_add(n).ok_or_else(full)?;
        if let Some(cache) = self.home.cache.clone() {
            if cache.trim() { return Ok(()); }
            self.publish();
            return if cache.trim() { Ok(()) } else { Err(full()) };
        }
        room(&self.home.meter,limit)
    }

    /// Let the leaves that this image made leave memory.
    fn publish(&mut self) {
        let Some(cache) = &self.home.cache else { return; };
        for rel in self.touched.keys() {
            if let Some(pages) = self.rows.get_mut(rel) { pages.publish(cache); }
            if let Some(index) = self.indexes.get_mut(rel) { index.pairs.publish(cache); }
        }
    }

    /// The twigs of a relation.
    fn twigs(&self, rel: u32) -> usize {
        self.rows.get(&rel).map_or(0, |p| p.len()).saturating_add(self.indexes.get(&rel).map_or(0, |i| i.pairs.len()))
    }

    /// `rel` is about to change.
    fn touch(&mut self, rel: u32) {
        if self.touched.contains_key(&rel) { return; }
        let twigs = self.twigs(rel);
        self.touched.insert(rel,twigs);
    }

    /// These relations change with this edit, which a snapshot that reads the
    /// store needs no more of.
    fn touch_all(&mut self, edit: &Edit) {
        match edit {
            Edit::Define(..) => return,
            Edit::Load(_,fresh) => for (index,_) in &fresh.pairs { self.touch(*index); },
            Edit::Erase(_,gone) => for index in gone.indexes() { self.touch(index); },
            _ => {}
        }
        self.touch(edit.relation());
    }

    fn number(&mut self) -> Result<u64,SqlError> {
        self.next = self.next.checked_add(1).ok_or_else(exhausted)?;
        Ok(self.next)
    }

    fn apply(&mut self, edit: &Edit, limit: usize) -> Result<(),SqlError> {
        if let Some(live) = &mut self.live {
            if !live.stage(edit,&mut self.next,&self.home.meter)? { return Err(full()); }
            return self.charge(0,limit);
        }
        if !matches!(edit,Edit::Define(..)) { self.touch(edit.relation()); }
        match edit {
            // A new version in the old one's place changes its leaf once.
            Edit::Row(rel,Some(tid),Some((to,bytes))) if tid == to => {
                // It gets the number of the old one there.
                let row = (*tid,(0,self.number()?,Bytes::whole(bytes.clone())));
                let weight = row.weight();
                let old = self.rows.get_mut(rel).ok_or_else(corrupt)?.renew(tid,row,&self.home)?;
                self.bytes = self.bytes.checked_sub(old.weight()).ok_or_else(corrupt)?;
                self.charge(weight,limit)?;
            }
            Edit::Row(rel,old,new) => {
                let id = if let Some(tid) = old {
                    let row = self.rows.get_mut(rel).ok_or_else(corrupt)?
                        .change(tid,None,&self.home)?.ok_or_else(corrupt)?;
                    self.bytes = self.bytes.checked_sub(row.weight()).ok_or_else(corrupt)?;
                    row.1.0
                } else {
                    self.number()?
                };
                if let Some((tid,bytes)) = new {
                    let row = (*tid,(id,self.number()?,Bytes::whole(bytes.clone())));
                    let weight = row.weight();
                    let old = self.rows.get_mut(rel).ok_or_else(corrupt)?.change(tid,Some(row),&self.home)?;
                    if old.is_some() { return Err(corrupt()); }
                    self.charge(weight,limit)?;
                }
            }
            Edit::Renew(rel,new) => {
                let first = self.number()?;
                self.next = u64::try_from(new.count()).ok().and_then(|n| self.next.checked_add(n)).ok_or_else(exhausted)?;
                let (old,weight) = self.rows.get_mut(rel).ok_or_else(corrupt)?.renew_all(new.parts(),first,self.next,&self.home)?;
                self.bytes = self.bytes.checked_sub(old).ok_or_else(corrupt)?;
                self.charge(weight,limit)?;
                if let Some(turned) = new.turned() { self.turn(turned,limit)?; }
            }
            Edit::Erase(rel,gone) => self.erase(*rel,gone,limit)?,
            Edit::Bulk(rel,new) => self.lay(*rel,&mut new.fresh(),limit)?,
            Edit::Block(rel,new) => {
                let mut parts = new.parts().to_vec();
                for part in &mut parts {
                    for row in Arc::make_mut(&mut part.items) {
                        row.1.0 = self.number()?;
                        row.1.1 = self.number()?;
                    }
                }
                let weight = self.rows.get_mut(rel).ok_or_else(corrupt)?.lay(&parts,self.next,&self.home,self.helpers)?;
                self.charge(weight,limit)?;
            }
            Edit::Pair(rel,key,tid,add) => {
                let index = self.indexes.get_mut(rel).ok_or_else(corrupt)?;
                let pair: PairEntry = ((Key::of(key),*tid),());
                let weight = pair.weight();
                if index.pairs.change(&pair.0,add.then(|| pair.clone()),&self.home)?.is_some() == *add {
                    return Err(corrupt());
                }
                if *add { self.charge(weight,limit)?; }
                else { self.bytes = self.bytes.checked_sub(weight).ok_or_else(corrupt)?; }
            }
            Edit::Create(rel) => {
                if self.sizes.insert(*rel,0).is_some() { return Err(corrupt()); }
                self.rows.insert(*rel,Pages::default());
                self.charge(512,limit)?;
            }
            Edit::Fill(rel,spec,keys) => {
                if self.sizes.insert(*rel,0).is_some() { return Err(corrupt()); }
                let pairs = keys.pages(&self.home)?;
                let size = pairs.bytes().saturating_add(512);
                self.indexes.insert(*rel,Index { spec: spec.clone(), pairs });
                self.charge(size,limit)?;
            }
            Edit::Drop(rel) => self.remove(*rel),
            Edit::Clear(rel) => {
                let rows = std::mem::take(self.rows.get_mut(rel).ok_or_else(corrupt)?);
                self.bytes = self.bytes.saturating_sub(rows.bytes());
                self.sizes.insert(*rel,0);
            }
            Edit::Refill(rel,keys) => {
                let pairs = keys.pages(&self.home)?;
                let size = pairs.bytes();
                let index = self.indexes.get_mut(rel).ok_or_else(corrupt)?;
                let old = std::mem::replace(&mut index.pairs,pairs);
                self.bytes = self.bytes.saturating_sub(old.bytes());
                self.sizes.insert(*rel,0);
                self.charge(size,limit)?;
            }
            Edit::Filled(rel,fill) => {
                let version = self.number()?;
                let (old,weight) = self.rows.get_mut(rel).ok_or_else(corrupt)?.fill(fill,version,&self.home)?;
                self.bytes = self.bytes.checked_sub(old).ok_or_else(corrupt)?;
                self.charge(weight,limit)?;
            }
            Edit::Define(key,before,after) => {
                let entries = Arc::make_mut(&mut self.catalog);
                let found = match after {
                    Some(value) => entries.insert(*key,value.clone()),
                    None => entries.remove(key),
                };
                if found != *before { return Err(locks::changed()); }
            }
            // They take `lay` and `relay`.
            Edit::Load(..) | Edit::Relay(..) => return Err(corrupt()),
        }
        Ok(())
    }

    /// Have the new entries of rows that got other keys instead of the old ones.
    fn turn(&mut self, turned: &crate::turns::Turned, limit: usize) -> Result<(),SqlError> {
        let mut fresh = turned.new.fresh();
        for gone in &turned.gone {
            self.touch(gone.index);
            // Many a leaf loses some and gets others, and is made once.
            if gone.few() && self.indexes.get(&gone.index).map_or(false,|x| x.pairs.len() != 0) {
                let mut come = Vec::with_capacity(gone.rows.count());
                fresh.pairs.retain(|(index,parts)| {
                    if *index != gone.index { return true; }
                    for p in parts { come.extend_from_slice(&p.items); }
                    false
                });
                let weight = come.iter().fold(0usize, |n,e: &PairEntry| n.saturating_add(e.weight()));
                let pairs = &mut self.indexes.get_mut(&gone.index).ok_or_else(corrupt)?.pairs;
                let old = pairs.swap(&gone.keys()?,&come,&self.home,self.helpers)?;
                self.bytes = self.bytes.checked_sub(old).ok_or_else(corrupt)?;
                self.charge(weight,limit)?;
                continue;
            }
            let pairs = &mut self.indexes.get_mut(&gone.index).ok_or_else(corrupt)?.pairs;
            let weight = if gone.few() || self.home.cache.is_some() { pairs.cut(&gone.keys()?,&self.home,self.helpers)? } else {
                let left = gone.rows.thin_pairs(pairs,&self.home)?;
                let (mut count,mut weight) = (0usize,0usize);
                for part in &left {
                    count = count.saturating_add(part.count);
                    weight = weight.saturating_add(part.weight);
                }
                if count != gone.rows.count() { return Err(corrupt()); }
                pairs.rejoin(left,&self.home)?;
                weight
            };
            self.bytes = self.bytes.checked_sub(weight).ok_or_else(corrupt)?;
        }
        self.lay(turned.new.rel,&mut fresh,limit)
    }

    /// Drop these rows, and what leads to them from the indexes.
    fn erase(&mut self, rel: u32, gone: &crate::Erasure, limit: usize) -> Result<(),SqlError> {
        for index in gone.indexes() { self.touch(index); }
        let mut pairs = Vec::new();
        for index in gone.indexes() { pairs.push(&self.indexes.get(&index).ok_or_else(corrupt)?.pairs); }
        let mut rows = Vec::new();
        let mut entries: Vec<Vec<_>> = pairs.iter().map(|_| Vec::new()).collect();
        for (some,others) in gone.thin(self.rows.get(&rel).ok_or_else(corrupt)?,&pairs,&self.home)? {
            rows.push(some);
            for (all,left) in entries.iter_mut().zip(others) { all.push(left); }
        }
        drop(pairs);
        let (mut count,mut weight) = (0usize,0usize);
        for part in &rows {
            count = count.saturating_add(part.count);
            weight = weight.saturating_add(part.weight);
        }
        // Each row was there, and each index had it once.
        if count != gone.count() { return Err(corrupt()); }
        self.rows.get_mut(&rel).ok_or_else(corrupt)?.rejoin(rows,&self.home)?;
        for (index,parts) in gone.indexes().zip(entries) {
            let mut count = 0usize;
            for part in &parts {
                count = count.saturating_add(part.count);
                weight = weight.saturating_add(part.weight);
            }
            if count != gone.count() { return Err(corrupt()); }
            self.indexes.get_mut(&index).ok_or_else(corrupt)?.pairs.rejoin(parts,&self.home)?;
        }
        self.bytes = self.bytes.checked_sub(weight).ok_or_else(corrupt)?;
        self.charge(0,limit)
    }

    /// Take in new rows with their pairs, as `apply_all` does with `known`.
    fn lay(&mut self, rel: u32, fresh: &mut crate::leaves::Fresh, limit: usize) -> Result<(),SqlError> {
        self.touch(rel);
        if !fresh.rows.is_empty() && self.sizes.contains_key(&rel) {
            for part in &mut fresh.rows {
                for row in Arc::make_mut(&mut part.items) {
                    row.1.0 = self.number()?;
                    row.1.1 = self.number()?;
                }
            }
            let weight = self.rows.get_mut(&rel).ok_or_else(corrupt)?.lay(&fresh.rows,self.next,&self.home,self.helpers)?;
            self.charge(weight,limit)?;
        }
        for (index,parts) in &fresh.pairs {
            self.touch(*index);
            if !self.sizes.contains_key(index) { continue; }
            let weight = self.indexes.get_mut(index).ok_or_else(corrupt)?.pairs.lay(parts,0,&self.home,self.helpers)?;
            self.charge(weight,limit)?;
        }
        Ok(())
    }

    /// Take in a heap's new file. Whoever holds an older image or waits for a
    /// row finds each one by the identity that it had.
    fn relay(&mut self, rel: u32, new: &mut crate::leaves::Relaid, limit: usize) -> Result<(),SqlError> {
        self.touch(rel);
        if !self.sizes.contains_key(&rel) { return Ok(()); }
        for part in &mut new.rows {
            for row in Arc::make_mut(&mut part.items) {
                if row.1.1 != 0 { continue; }
                if row.1.0 == 0 { row.1.0 = self.number()?; }
                row.1.1 = self.number()?;
            }
        }
        let mut pages = Pages::default();
        let mut weight = pages.lay(&new.rows,self.next,&self.home,self.helpers)?;
        for (tid,row) in &new.late {
            if let Some(row) = row { weight = weight.saturating_add(row.weight()); }
            if let Some(old) = pages.change(tid,row.clone(),&self.home)? { weight = weight.saturating_sub(old.weight()); }
        }
        let old = std::mem::replace(self.rows.get_mut(&rel).ok_or_else(corrupt)?,pages);
        self.bytes = self.bytes.saturating_sub(old.bytes());
        self.charge(weight,limit)
    }

    /// Apply edits, additions together and removals together: a leaf that gets
    /// or loses many of them is copied once. With `known`, those of relations
    /// that the image doesn't have are left out: it reads them from the store
    /// afterwards. A new index that was filled at once needn't be read.
    fn apply_all(&mut self, edits: &[(CommandId,Edit)], limit: usize, known: bool) -> Result<(),SqlError> {
        if edits.len() < FEW || self.live.is_some() {
            for (_,edit) in edits {
                if !known || matches!(edit,Edit::Fill(..) | Edit::Bulk(..)) || self.sizes.contains_key(&edit.relation()) { self.apply(edit,limit)?; }
                else { self.touch(edit.relation()); }
            }
            return Ok(());
        }
        let mut rows: BTreeMap<u32,Vec<RowEntry>> = BTreeMap::new();
        let mut pairs: BTreeMap<u32,Vec<PairEntry>> = BTreeMap::new();
        let mut gone = Gone::default();
        for part in edits.chunks(TOGETHER) {
            for (_,edit) in part {
                let rel = edit.relation();
                if known && !matches!(edit,Edit::Fill(..) | Edit::Bulk(..)) && !self.sizes.contains_key(&rel) { self.touch(rel); continue; }
                match edit {
                    Edit::Row(_,Some(tid),None) => {
                        self.add(&mut rows,&mut pairs,limit)?;
                        gone.rows.entry(rel).or_default().push(*tid);
                        continue;
                    }
                    Edit::Pair(_,key,tid,false) => {
                        self.add(&mut rows,&mut pairs,limit)?;
                        gone.pairs.entry(rel).or_default().push((Key::of(key),*tid));
                        continue;
                    }
                    _ => self.take(&mut gone)?,
                }
                match edit {
                    Edit::Row(_,None,Some((tid,bytes))) => {
                        let id = self.number()?;
                        rows.entry(rel).or_default().push((*tid,(id,self.number()?,Bytes::whole(bytes.clone()))));
                    }
                    Edit::Pair(_,key,tid,true) => pairs.entry(rel).or_default().push(((Key::of(key),*tid),())),
                    _ => {
                        self.add(&mut rows,&mut pairs,limit)?;
                        self.apply(edit,limit)?;
                    }
                }
            }
            self.add(&mut rows,&mut pairs,limit)?;
            self.take(&mut gone)?;
        }
        Ok(())
    }

    /// `apply_all` with `known` for edits with loads among them.
    fn apply_loads(&mut self, edits: &mut [(CommandId,Edit)], limit: usize) -> Result<(),SqlError> {
        let mut edits = edits;
        while let Some(n) = edits.iter().position(|(_,e)| matches!(e,Edit::Load(..) | Edit::Relay(..))) {
            let (some,rest) = edits.split_at_mut_checked(n).ok_or_else(corrupt)?;
            self.apply_all(some,limit,true)?;
            let Some(((_,load),rest)) = rest.split_first_mut() else { return Err(corrupt()); };
            match load {
                Edit::Load(rel,fresh) => self.lay(*rel,fresh,limit)?,
                Edit::Relay(rel,new) => self.relay(*rel,new,limit)?,
                _ => return Err(corrupt()),
            }
            edits = rest;
        }
        self.apply_all(edits,limit,true)
    }

    /// Take out what `gone` holds.
    fn take(&mut self, gone: &mut Gone) -> Result<(),SqlError> {
        for (rel,mut tids) in std::mem::take(&mut gone.rows) {
            tids.sort_unstable();
            self.touch(rel);
            let weight = self.rows.get_mut(&rel).ok_or_else(corrupt)?.cut(&tids,&self.home,self.helpers)?;
            self.bytes = self.bytes.checked_sub(weight).ok_or_else(corrupt)?;
        }
        for (rel,mut keys) in std::mem::take(&mut gone.pairs) {
            keys.sort_unstable();
            self.touch(rel);
            let weight = self.indexes.get_mut(&rel).ok_or_else(corrupt)?.pairs.cut(&keys,&self.home,self.helpers)?;
            self.bytes = self.bytes.checked_sub(weight).ok_or_else(corrupt)?;
        }
        Ok(())
    }

    fn add(&mut self, rows: &mut BTreeMap<u32,Vec<RowEntry>>, pairs: &mut BTreeMap<u32,Vec<PairEntry>>, limit: usize) -> Result<(),SqlError> {
        for (rel,mut new) in std::mem::take(rows) {
            new.sort_by(|a,b| a.0.cmp(&b.0));
            let weight = new.iter().fold(0usize, |n,e| n.saturating_add(e.weight()));
            self.touch(rel);
            self.rows.get_mut(&rel).ok_or_else(corrupt)?.merge(new,&self.home,self.helpers)?;
            self.charge(weight,limit)?;
        }
        for (rel,mut new) in std::mem::take(pairs) {
            new.sort_by(|a,b| a.0.cmp(&b.0));
            let weight = new.iter().fold(0usize, |n,e| n.saturating_add(e.weight()));
            self.touch(rel);
            self.indexes.get_mut(&rel).ok_or_else(corrupt)?.pairs.merge(new,&self.home,self.helpers)?;
            self.charge(weight,limit)?;
        }
        Ok(())
    }

    /// Whether `rel` is here exactly what it is in `other`.
    fn holds(&self, other: &Image, rel: u32) -> bool {
        self.sizes.get(&rel) == other.sizes.get(&rel) && self.files.get(&rel) == other.files.get(&rel)
            && match (self.rows.get(&rel),other.rows.get(&rel)) {
                (Some(a),Some(b)) => a.same(b),
                (None,None) => true,
                _ => false,
            }
            && match (self.indexes.get(&rel),other.indexes.get(&rel)) {
                (Some(a),Some(b)) => a.pairs.same(&b.pairs),
                (None,None) => true,
                _ => false,
            }
    }

    /// Take from `own` what it changed since it was `base`, without making
    /// each edit again. Where others have changed the same relation, their
    /// changes go into its pages instead. That is right only if they are no
    /// more than `most` and nobody changed the same row: otherwise the answer
    /// is no, and this image is of no use any more.
    fn adopt(&mut self, base: &Image, own: &Image, most: usize) -> Result<bool,SqlError> {
        if self.generation != base.generation { return Ok(false); }
        if let (Some(live),Some(edits)) = (&mut self.live,&own.live) {
            if !live.adopt(edits,&self.home.meter) { return Ok(false); }
            self.next = self.next.max(own.next);
            return Ok(true);
        }
        let defined = !Arc::ptr_eq(&own.catalog,&base.catalog);
        if defined && !Arc::ptr_eq(&self.catalog,&base.catalog) { return Ok(false); }
        let mut apart = BTreeSet::new();
        own.sizes.apart(&base.sizes,&mut apart);
        own.files.apart(&base.files,&mut apart);
        own.rows.apart(&base.rows,&mut apart);
        own.indexes.apart(&base.indexes,&mut apart);
        let mut edited = Vec::new();
        for rel in apart {
            if own.holds(base,rel) { continue; }
            if self.holds(base,rel) { edited.push(rel); }
            else if !self.blend(base,own,rel,most)? { return Ok(false); }
        }
        for rel in edited {
            self.touch(rel);
            carry(&mut self.rows,&own.rows,rel);
            carry(&mut self.indexes,&own.indexes,rel);
            carry(&mut self.sizes,&own.sizes,rel);
            carry(&mut self.files,&own.files,rel);
        }
        if defined { self.catalog = own.catalog.clone(); }
        self.bytes = self.bytes.saturating_add(own.bytes).saturating_sub(base.bytes);
        // The next row or version gets a number that none of these has.
        self.next = self.next.max(own.next);
        Ok(true)
    }

    /// Put the edits of `own` and what this image has since `base` together
    /// in one relation that both have changed.
    fn blend(&mut self, base: &Image, own: &Image, rel: u32, most: usize) -> Result<bool,SqlError> {
        let (size,file) = (base.sizes.get(&rel),base.files.get(&rel));
        if size.is_none() || own.sizes.get(&rel) != size || own.files.get(&rel) != file
            || !self.sizes.contains_key(&rel) || self.files.get(&rel) != file { return Ok(false); }
        self.touch(rel);
        match (base.rows.get(&rel),own.rows.get(&rel),self.rows.get_mut(&rel)) {
            (Some(base),Some(own),Some(new)) => {
                let mut pages = own.clone();
                if !pages.blend(base,new,most,&self.home)? { return Ok(false); }
                *new = pages;
            }
            (None,None,None) => {}
            _ => return Ok(false),
        }
        match (base.indexes.get(&rel),own.indexes.get(&rel),self.indexes.get_mut(&rel)) {
            (Some(base),Some(own),Some(new)) => {
                let mut pages = own.pairs.clone();
                if !pages.blend(&base.pairs,&new.pairs,most,&self.home)? { return Ok(false); }
                new.pairs = pages;
            }
            (None,None,None) => {}
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Note where a relation is and how much space it takes. False if it
    /// wasn't here before.
    fn locate(&mut self, rel: u32, phys: u32, size: i64) -> bool {
        if self.files.get(&rel) != Some(&phys) { self.files.insert(rel,phys); }
        match self.sizes.get(&rel) {
            Some(old) if *old == size => true,
            _ => self.sizes.insert(rel,size).is_some(),
        }
    }

    fn remove(&mut self, rel: u32) {
        self.touch(rel);
        self.sizes.remove(&rel);
        self.files.remove(&rel);
        if let Some(live) = &mut self.live { live.remove(rel); return; }
        if let Some(rows) = self.rows.remove(&rel) {
            self.bytes = self.bytes.saturating_sub(rows.bytes());
        }
        if let Some(index) = self.indexes.remove(&rel) {
            self.bytes = self.bytes.saturating_sub(index.pairs.bytes());
        }
        self.bytes = self.bytes.saturating_sub(512);
    }

    /// What each root has for itself. Leaves and twigs are charged once
    /// however many roots share them.
    fn directory(&self) -> usize {
        // It shares the lists of its relations with the one before.
        if self.live.is_some() { return 4096; }
        self.all_twigs().saturating_mul(16).saturating_add(self.sizes.len().saturating_mul(512))
    }

    fn all_twigs(&self) -> usize {
        self.touched.iter().fold(self.listed, |n,(rel,old)| n.saturating_sub(*old).saturating_add(self.twigs(*rel)))
    }

    /// Note how large the files of the relations are that changed. False if
    /// one of them has another file, or none, so that all have to be looked at.
    fn measure(&mut self, db: &Shared, s: &State, space: u32) -> Result<bool,SqlError> {
        for rel in self.touched.keys() {
            let Some(phys) = s.names.phys(space,*rel) else { return Ok(false); };
            if self.files.get(rel) != Some(&phys) { return Ok(false); }
            let size = i64::from(s.pages(db.pool.files(),phys)?).saturating_mul(8192);
            if self.sizes.get(rel) != Some(&size) { self.sizes.insert(*rel,size); }
        }
        Ok(true)
    }
}

/// Make the entry of `rel` in `to` the one in `from`.
fn carry<T: Clone>(to: &mut Shelf<T>, from: &Shelf<T>, rel: u32) {
    match from.get(&rel) {
        Some(v) => { to.insert(rel,v.clone()); }
        None => { to.remove(&rel); }
    }
}

/// A root is retained exactly while it is published or borrowed. The
/// meter charges each leaf and twig once, plus every root's own maps,
/// so retention stays bounded even when every connected
/// client pins a different cut.
#[derive(Clone)]
pub struct Budget {
    /// The cluster-wide limit.
    total: usize,
    /// This budget's current share of `total`.
    share: Arc<AtomicUsize>,
    meter: Arc<Meter>,
    private: Arc<Meter>,
    cache: Arc<Cache>,
    shadow: bool,
}

impl Budget {
    /// Private write sets draw on a separate pool of the same size, so a
    /// large writer can neither disable the published image nor exhaust
    /// the reader budget.
    pub fn new(limit: usize) -> Self {
        // A hard cap on the images of all databases together: an image
        // charge fails once the cluster meter passes it, whatever the
        // database's own share (see docs/databases.md).
        let meter = Arc::new(Meter::new(limit,None));
        let private = Arc::new(Meter::new(limit,None));
        Self::over(limit,meter,private,None,None,std::env::var("RATTLEDB_SNAPSHOT_CHECK").is_ok())
    }

    fn over(total: usize, meter: Arc<Meter>, private: Arc<Meter>, scratch: Option<Arc<Scratch>>, strips: Option<Arc<Scratch>>, shadow: bool) -> Self {
        let share = Arc::new(AtomicUsize::new(total));
        let cache = Arc::new(Cache::new(meter.clone(),share.clone(),scratch).stowing(strips));
        Self { total, share, meter, private, cache, shadow }
    }

    /// Compare every image with the store.
    #[cfg(test)]
    pub(crate) fn shadowed(mut self) -> Self { self.shadow = true; self }

    /// Let images outgrow the budget: what isn't in use goes to a file at
    /// `path`, which takes at most `cap` bytes. Packed columns have a file
    /// beside it, for an eighth of that.
    pub fn with_scratch(self, path: &str, cap: u64) -> Result<Self,SqlError> {
        let scratch = Arc::new(Scratch::open(path,cap)?);
        let strips = Arc::new(Scratch::open(&format!("{}_columns",path),cap / 8)?);
        Ok(Self::over(self.total,self.meter,self.private,Some(scratch),Some(strips),self.shadow))
    }

    /// Whether images may outgrow the budget.
    pub fn spills(&self) -> bool { self.cache.scratch.is_some() }

    /// The bytes that the scratch files take.
    pub fn spilled(&self) -> u64 { self.cache.scratch.as_ref().map_or(0, |s| s.size()).saturating_add(self.cache.stowed()) }

    /// Bring this database's images within its share now. False if that
    /// takes giving one up.
    pub fn trim(&self) -> bool { self.cache.trim() }

    /// Whether an image of a database with `bytes` of files is hopeless.
    /// Finding out by building it would read them all.
    fn hopeless(&self, bytes: u64) -> bool {
        self.cache.scratch.as_ref().map_or(false, |s| bytes > s.cap().saturating_add(u64::try_from(self.limit()).unwrap_or(u64::MAX)))
    }

    /// A database's budget: its own meter, whose parent is this one's,
    /// so the cluster meter still sees every root. Private write sets
    /// share the cluster pool.
    pub fn space(&self) -> Self {
        let meter = Arc::new(Meter::new(0,Some(self.meter.clone())));
        Self::over(self.total,meter,self.private.clone(),self.cache.scratch.clone(),self.cache.stow(),self.shadow)
    }
    /// Cap this database's images at `total / parts`.
    pub fn divide(&self, parts: usize) {
        self.share.store(self.total / parts.max(1), Ordering::Relaxed);
    }
    /// Cap this database's images at `bytes`, at most the cluster limit.
    pub fn set_share(&self, bytes: usize) {
        self.share.store(bytes.min(self.total), Ordering::Relaxed);
    }
    /// The cluster-wide limit, whatever this budget's share.
    pub fn total(&self) -> usize { self.total }
    /// Bytes currently held by private write sets.
    pub fn private_live(&self) -> usize { self.private.live() }
    pub fn peak(&self) -> usize { self.meter.peak() }
    pub fn limit(&self) -> usize { self.share.load(Ordering::Relaxed) }
    /// Bytes currently held by published and pinned roots.
    pub fn live(&self) -> usize { self.meter.live() }
}

struct Root {
    image: Image,
    /// Unshared memory: the directory.
    charge: usize,
    logical: usize,
    changes: ChangeBatch,
    /// Which transactions ran when it was published.
    moment: crate::running::Moment,
    /// It says when it was made and nothing else (crate::hollow).
    hollow: bool,
}

impl Root {
    /// The finished image with what is known of the commit.
    fn new(mut image: Image, changes: ChangeBatch, budget: &Budget, db: &Shared, s: &State, space: u32) -> Result<Root,SqlError> {
        image.publish();
        image.cut = image.next;
        image.listed = image.all_twigs();
        image.touched.clear();
        if budget.shadow { image.check(s,space)?; }
        let charge = image.directory();
        let logical = image.bytes;
        let moment = crate::running::Moment::of(db,s,changes.xid,space);
        // From here the root's drop returns its own charge.
        budget.meter.add(charge);
        let root = Root { image, charge, logical, changes, moment, hollow: false };
        // The directory counts against the cluster cap too.
        if !budget.cache.trim() && root.image.live.is_none() { return Err(full()); }
        budget.meter.note_peak();
        Ok(root)
    }
}

impl Drop for Root {
    fn drop(&mut self) { self.image.home.meter.sub(self.charge); }
}

/// What became of a row in a newer image.
pub(crate) enum Fate {
    /// It is the same version in the same place.
    Same,
    /// It is this version now, at this address.
    Newer(Tid,Bytes),
    Gone,
}

#[derive(Clone)]
pub struct SnapshotGuard(Arc<Root>);

impl SnapshotGuard {
    /// The snapshot of commit `csn` without any content (crate::hollow).
    /// The log has it up to `end`, if that may not be on disk yet.
    pub(crate) fn hollow(budget: &Budget, csn: Csn, schema: u64, end: u64, moment: crate::running::Moment) -> SnapshotGuard {
        let changes = ChangeBatch { xid: 0, csn, end, schema, reset: false, count: 0 };
        SnapshotGuard(Arc::new(Root { image: Image::empty(budget,csn), charge: 0, logical: 0, changes, moment, hollow: true }))
    }
    pub(crate) fn is_hollow(&self) -> bool { self.0.hollow }
    pub fn changes(&self) -> &ChangeBatch { &self.0.changes }
    pub(crate) fn moment(&self) -> &crate::running::Moment { &self.0.moment }
    /// Logical size, counting leaves shared with other roots.
    pub fn bytes(&self) -> usize { self.0.logical }
    /// The physical file behind `rel` when this image read it.
    pub(crate) fn file(&self, rel: u32) -> Option<u32> { self.0.image.files.get(&rel).copied() }
    /// Whether it has the rows of `rel`.
    pub(crate) fn has_table(&self, rel: u32) -> bool {
        self.live().map_or_else(|| self.0.image.rows.get(&rel).is_some(),|live| live.has_table(rel))
    }

    /// The snapshot, if it reads the store itself.
    fn live(&self) -> Option<&Live> { self.0.image.live.as_ref() }

    /// Whether this reads the store itself, as the database is too large for
    /// an image in memory.
    pub fn is_live(&self) -> bool { self.live().is_some() }

    /// Whether a read of it has failed since it is lost.
    pub(crate) fn has_failed(&self) -> bool { self.live().map_or(false,Live::has_failed) }

    /// Whether it can't be read any more, as far as is known.
    pub fn is_lost(&self) -> bool { self.live().map_or(false,Live::is_lost) }

    pub fn row_id(&self, rel: u32, tid: Tid) -> Result<Option<RowId>,SqlError> {
        if let Some(live) = self.live() {
            if !live.has_table(rel) { return Ok(None); }
            return Ok(live.mark(rel,tid)?.map(|m| self.identity(rel,m.0)));
        }
        let Some(rows) = self.0.image.rows.get(&rel) else { return Ok(None); };
        Ok(rows.get(&tid)?.map(|r| self.identity(rel,r.1.0)))
    }

    /// The identity of the row of `rel` with this slot. All rows of a relation
    /// have the rest of it in common, so the image has it only once.
    pub(crate) fn identity(&self, rel: u32, slot: u64) -> RowId {
        RowId { incarnation: rel, generation: self.0.image.generation, slot }
    }

    /// The addresses of the rows of `rel` whose identities, as (generation,
    /// slot), are in `wanted`, each with the value given there.
    pub(crate) fn places(&self, rel: u32, wanted: &BTreeMap<(u64,u64),u8>) -> Result<Vec<(Tid,u8)>,SqlError> {
        let mut found = Vec::new();
        let generation = self.0.image.generation;
        if let Some(live) = self.live() {
            if !live.has_table(rel) { return Ok(found); }
            for ((g,slot),m) in wanted {
                if *g != generation { continue; }
                if let Some((tid,_)) = live.find(rel,*slot)? { found.push((tid,*m)); }
            }
            return Ok(found);
        }
        let Some(rows) = self.0.image.rows.get(&rel) else { return Ok(found); };
        rows.scan(|(tid,row)| {
            if let Some(m) = wanted.get(&(generation,row.0)) { found.push((*tid,*m)); }
            Ok(found.len() < wanted.len())
        })?;
        Ok(found)
    }

    /// The encoded keys under which `index` holds the rows at `tids`.
    pub(crate) fn keys_of(&self, index: u32, tids: &BTreeSet<Tid>) -> Result<Vec<(Tid,Vec<u8>)>,SqlError> {
        let mut found = Vec::new();
        if let Some(live) = self.live() {
            if live.spec(index).is_none() || tids.is_empty() { return Ok(found); }
            live.range(index,Vec::new(),None,false,&mut |key,tid| {
                if tids.contains(&tid) { found.push((tid,key.to_vec())); }
                Ok(true)
            })?;
            return Ok(found);
        }
        let Some(index) = self.0.image.indexes.get(&index) else { return Ok(found); };
        index.pairs.scan(|((key,tid),_)| {
            if tids.contains(tid) { found.push((*tid,key.as_slice().to_vec())); }
            Ok(true)
        })?;
        Ok(found)
    }

    /// The address that `index` holds under the encoded key.
    pub(crate) fn key_tid(&self, index: u32, key: &[u8]) -> Result<Option<Tid>,SqlError> {
        if let Some(live) = self.live() {
            return if live.spec(index).is_none() { Ok(None) } else { live.sought(index,key,true) };
        }
        let Some(index) = self.0.image.indexes.get(&index) else { return Ok(None); };
        let mut found = None;
        index.pairs.walk(Some(&(Key::of(key),(0,0))),false,|((k,tid),_)| {
            if k.as_slice() < key { return Ok(true); }
            if k.as_slice() == key { found = Some(*tid); }
            Ok(false)
        })?;
        Ok(found)
    }

    /// Whether an index has none of `keys`, which are in order. New keys
    /// mostly lie between two old ones or after them all, so one look goes
    /// for many.
    pub(crate) fn lacks(&self, index: u32, keys: &[&[u8]]) -> Result<bool,SqlError> {
        if let Some(live) = self.live() {
            return if live.spec(index).is_none() { Ok(true) } else { live.lacks(index,keys) };
        }
        let Some(index) = self.0.image.indexes.get(&index) else { return Ok(true); };
        let mut left = keys;
        while let Some(first) = left.first() {
            let mut before = left.len();
            let mut found = false;
            index.pairs.walk(Some(&(Key::of(first),(0,0))),false,|((k,_),_)| {
                let k = k.as_slice();
                if k < *first { return Ok(true); }
                before = left.partition_point(|key| *key < k);
                found = left.get(before).map_or(false,|key| *key == k);
                Ok(false)
            })?;
            if found { return Ok(false); }
            left = left.get(before.max(1)..).unwrap_or_default();
        }
        Ok(true)
    }

    /// A new meter for one transaction's private write set.
    pub(crate) fn private_meter(&self) -> Arc<Meter> {
        Arc::new(Meter::new(0,Some(self.0.image.private.clone())))
    }

    /// A private directory shares leaves with its base until first edit.
    /// Its directory and every leaf it copies are charged to `meter`.
    pub(crate) fn fork(&self,meter:&Arc<Meter>) -> Result<Self,SqlError> {
        let mut image = self.0.image.clone();
        image.home = Home { meter: meter.clone(), cache: None };
        // Its rows and versions share no number with a published one.
        image.next |= 1 << 63;
        let charge = image.directory();
        let prior = self.changes();
        let changes = ChangeBatch { xid:0, csn:prior.csn, end:prior.end, schema:prior.schema,
            reset:false, count:0 };
        image.home.meter.add(charge);
        Ok(Self(Arc::new(Root { image,charge,logical:self.bytes(),changes,moment:self.moment().clone(),hollow:self.0.hollow })))
    }

    /// No other guard or reader shares this root, so it can be staged.
    pub(crate) fn unique(&mut self) -> bool { Arc::get_mut(&mut self.0).is_some() }

    pub(crate) fn stage(&mut self,edit:&Edit,limit:usize) -> Result<(),SqlError> {
        Arc::get_mut(&mut self.0).ok_or_else(corrupt)?.image.apply(edit,limit)
    }

    pub(crate) fn stage_all(&mut self,edits:&[(CommandId,Edit)],limit:usize) -> Result<(),SqlError> {
        Arc::get_mut(&mut self.0).ok_or_else(corrupt)?.image.apply_all(edits,limit,false)
    }

    /// Take over what `own`, a fork of `base` with edits, changed. See `Image::adopt`.
    pub(crate) fn follow_up(&mut self,base:&Self,own:&Self,most:usize) -> Result<bool,SqlError> {
        Arc::get_mut(&mut self.0).ok_or_else(corrupt)?.image.adopt(&base.0.image,&own.0.image,most)
    }

    pub(crate) fn encoded_key(&self,rel:u32,key:&[Value]) -> Result<Vec<u8>,SqlError> {
        self.spec(rel)?.key(key)
    }

    /// An index as the store has it, if this snapshot reads the store itself.
    /// The caller holds a lock on its table.
    pub(crate) fn tree(&self, index: u32) -> Option<&Arc<btree::Btree>> { self.live()?.tree(index) }

    /// The order of an index.
    fn spec(&self, index: u32) -> Result<&Spec,SqlError> {
        if let Some(live) = self.live() { return live.spec(index).map(|s| &**s).ok_or_else(corrupt); }
        self.0.image.indexes.get(&index).map(|i| &*i.spec).ok_or_else(corrupt)
    }

    /// Whether rows have the same identities in both roots. They get new
    /// ones when an image is built from the store.
    pub(crate) fn related(&self, other: &Self) -> bool { self.0.image.generation == other.0.image.generation }

    /// The slot of the identity of the row at `tid`, and the number of its version.
    pub(crate) fn mark(&self, rel: u32, tid: Tid) -> Result<Option<(u64,u64)>,SqlError> {
        if let Some(live) = self.live() { return if live.has_table(rel) { live.mark(rel,tid) } else { Ok(None) }; }
        let Some(rows) = self.0.image.rows.get(&rel) else { return Ok(None); };
        Ok(rows.get(&tid)?.map(|r| (r.1.0,r.1.1)))
    }

    /// What became of the row that `prior` has at `tid` and that had the `mark`
    /// `old` there. Every version has its own number, even one that a no-op
    /// UPDATE made. A move keeps the slot.
    pub(crate) fn pursue(&self, prior:&Self,rel:u32,tid:Tid,old:(u64,u64)) -> Result<Fate,SqlError> {
        // No row of one has its identity in the other.
        if !self.related(prior) { return Ok(Fate::Gone); }
        if Arc::ptr_eq(&self.0,&prior.0) { return Ok(Fate::Same); }
        if let (Some(live),Some(then)) = (self.live(),prior.live()) {
            if !live.has_table(rel) { return Err(locks::stale()); }
            return if live.beside(then) { live.pursue(then,rel,tid,old.0) } else { Ok(Fate::Gone) };
        }
        let before = prior.0.image.rows.get(&rel).ok_or_else(corrupt)?;
        let rows = self.0.image.rows.get(&rel).ok_or_else(locks::stale)?;
        if rows.same(before) { return Ok(Fate::Same); }
        let of = |(at,(slot,version,bytes)): &RowEntry| {
            if *at != tid || *slot != old.0 { return None; }
            Some(if *version == old.1 { Fate::Same } else { Fate::Newer(tid,bytes.clone()) })
        };
        if let Some(fate) = rows.glance(&tid,true,&of) { return Ok(fate); }
        if let Some(now) = rows.get(&tid)? { if let Some(fate) = of(&now) { return Ok(fate); } }
        // It moved after `prior`, so its version is a later one.
        let mut found = Fate::Gone;
        rows.since(prior.0.image.cut,|(t,(slot,_,bytes))| {
            if *slot != old.0 { return Ok(true); }
            found = Fate::Newer(*t,bytes.clone());
            Ok(false)
        })?;
        Ok(found)
    }

    /// `pursue` for a row that hasn't been looked at: where it is now, and
    /// whether as another version. A move keeps the ID.
    pub(crate) fn follow(&self, prior:&Self,rel:u32,tid:Tid) -> Result<Option<(Tid,bool)>,SqlError> {
        // No row of one has its identity in the other.
        if !self.related(prior) { return Ok(None); }
        let old = prior.mark(rel,tid)?.ok_or_else(corrupt)?;
        Ok(match self.pursue(prior,rel,tid,old)? {
            Fate::Same => Some((tid,false)),
            Fate::Newer(t,_) => Some((t,true)),
            Fate::Gone => None,
        })
    }

    /// Whether `other` holds exactly this root's version of the row at `tid`.
    pub(crate) fn same_version(&self, other:&Self, rel:u32, tid:Tid) -> Result<bool,SqlError> {
        if let (Some(live),Some(then)) = (self.live(),other.live()) {
            return if live.has_table(rel) && then.has_table(rel) { live.same_version(then,rel,tid) } else { Ok(false) };
        }
        let of = |root: &Self| match root.0.image.rows.get(&rel) { Some(p) => p.get(&tid), None => Ok(None) };
        Ok(match (of(self)?,of(other)?) {
            (Some((_,a)),Some((_,b))) => self.related(other) && a.0 == b.0 && a.1 == b.1,
            _ => false,
        })
    }

    /// The candidate is never shared before force. Filling the exclusive
    /// end needs no allocation and cannot partially install a relation.
    pub fn seal(&mut self, end: u64) -> Result<(),SqlError> {
        Arc::get_mut(&mut self.0).ok_or_else(offline)?.changes.end = end;
        Ok(())
    }

    pub(crate) fn size(&self, rel: u32) -> Result<i64,SqlError> {
        self.0.image.sizes.get(&rel).copied().ok_or_else(corrupt)
    }

    pub(crate) fn get(&self, rel: u32, tid: Tid, keep: &[bool]) -> Result<Option<Vec<Value>>,SqlError> {
        if let Some(live) = self.live() {
            return live.row(rel,tid)?.map(|r| crate::codec::decode_wanted(r.2.as_slice(),keep)).transpose();
        }
        // The leaf at hand is enough, so that nobody else has to count a holder of the row.
        match self.finder(rel)?.seek(&tid)? {
            Some((_,(_,_,bytes))) => crate::codec::decode_wanted(bytes.as_slice(),keep).map(Some),
            None => Ok(None),
        }
    }

    /// A row as it is stored.
    pub(crate) fn stored(&self, rel: u32, tid: Tid) -> Result<Option<crate::bytes::Bytes>,SqlError> {
        if let Some(live) = self.live() { return Ok(live.row(rel,tid)?.map(|r| r.2)); }
        Ok(self.finder(rel)?.seek(&tid)?.map(|found| found.1.2.clone()))
    }

    pub(crate) fn finder(&self, rel: u32) -> Result<crate::leaves::Finder<'_,RowEntry>,SqlError> {
        Ok(self.0.image.rows.get(&rel).ok_or_else(corrupt)?.finder())
    }

    pub(crate) fn stamp(&self, rel: u32, tid: Tid) -> Result<u32,SqlError> {
        if let Some(live) = self.live() {
            return live.row(rel,tid)?.map_or(Ok(crate::codec::FROZEN_XID), |r| crate::codec::stamp(r.2.as_slice()));
        }
        match self.finder(rel)?.seek(&tid)? {
            Some((_,(_,_,bytes))) => crate::codec::stamp(bytes.as_slice()),
            None => Ok(crate::codec::FROZEN_XID),
        }
    }

    /// Sequence heaps are read through crate::sequence, never the image.
    pub(crate) fn visit<F>(&self, rel: u32, mut visit: F) -> Result<(),SqlError>
    where F: FnMut(Tid,&[u8]) -> Result<bool,SqlError> {
        if let Some(live) = self.live() { return live.visit(rel,0,None,&mut visit); }
        self.0.image.rows.get(&rel).ok_or_else(corrupt)?.scan(|(tid,(_,_,bytes))| visit(*tid,bytes.as_slice()))
    }

    /// `visit` for one part of the rows. See [`crate::leaves::Pages::scan_part`].
    pub(crate) fn visit_part<F>(&self, rel: u32, part: usize, of: usize, mut visit: F) -> Result<(),SqlError>
    where F: FnMut(Tid,&[u8]) -> Result<bool,SqlError> {
        if let Some(live) = self.live() {
            // All parts have to agree on where one ends.
            let blocks = u64::try_from(self.size(rel)? / 8192).unwrap_or(0);
            let of = u64::try_from(of.max(1)).unwrap_or(u64::MAX);
            let part = u64::try_from(part).unwrap_or(u64::MAX);
            let start = |n: u64| u32::try_from(blocks.saturating_mul(n) / of.max(1)).unwrap_or(u32::MAX);
            let to = part.checked_add(1).filter(|n| *n < of).map(start);
            return live.visit(rel,start(part),to,&mut visit);
        }
        self.0.image.rows.get(&rel).ok_or_else(corrupt)?.scan_part(part,of,|(tid,(_,_,bytes))| visit(*tid,bytes.as_slice()))
    }

    /// The leaves with the rows of one part. See [`crate::leaves::Pages::runs`].
    pub(crate) fn runs<F>(&self, rel: u32, part: usize, of: usize, wanted: &[usize], haste: crate::leaves::Haste, whole: &mut dyn FnMut(&crate::leaves::Whole) -> Result<bool,SqlError>, visit: F)
        -> Result<(),SqlError> where F: FnMut(crate::leaves::Run) -> Result<bool,SqlError> {
        self.0.image.rows.get(&rel).ok_or_else(corrupt)?.runs(part,of,wanted,haste,whole,visit)
    }

    /// No version of a row that was committed up to this image is later.
    pub(crate) fn cut(&self) -> u64 { self.0.image.cut }

    pub(crate) fn pages(&self, rel: u32) -> Option<&crate::leaves::Pages<crate::leaves::RowEntry>> { self.0.image.rows.get(&rel) }

    pub(crate) fn spec_held(&self, index: u32) -> Option<Arc<Spec>> { self.0.image.indexes.get(&index).map(|i| i.spec.clone()) }

    pub(crate) fn entries(&self, index: u32) -> Option<&Pages<PairEntry>> { self.0.image.indexes.get(&index).map(|i| &i.pairs) }

    /// In how many leaves the rows of the relation are.
    pub fn leaf_count(&self, rel: u32) -> usize { self.0.image.rows.get(&rel).map_or(0, |r| r.leaf_count()) }

    /// How many rows the relation has.
    pub(crate) fn about(&self, rel: u32) -> Option<usize> { self.0.image.rows.get(&rel).map(|r| r.count()) }

    pub(crate) fn range_pred(&self, rel: u32, lo: Bound, hi: Bound) -> Result<crate::ssi::RangePred,SqlError> {
        let spec = self.spec(rel)?;
        let edge = |b: Bound| -> Result<Option<Vec<u8>>,SqlError> {
            match b {
                Bound::Unbounded => Ok(None),
                Bound::Included(v) | Bound::Excluded(v) => Ok(Some(btree::encode(&spec.columns,v)?)),
            }
        };
        let lo_inc = !matches!(lo, Bound::Excluded(_));
        let hi_inc = !matches!(hi, Bound::Excluded(_));
        Ok(crate::ssi::RangePred { low: edge(lo)?, lo_inc, high: edge(hi)?, hi_inc })
    }

    pub(crate) fn range<F>(&self, rel: u32, lo: Bound, hi: Bound, dir: Direction, mut visit: F)
        -> Result<(),SqlError> where F: FnMut(&[u8],Tid) -> Result<bool,SqlError> {
        if let Some(live) = self.live() {
            let Some((from,to)) = btree::interval(&self.spec(rel)?.columns,lo,hi)? else { return Ok(()); };
            return live.range(rel,from,to,dir == Direction::Backward,&mut visit);
        }
        let index = self.0.image.indexes.get(&rel).ok_or_else(corrupt)?;
        let pred = self.range_pred(rel, lo, hi)?;
        let backward = dir == Direction::Backward;
        let from = pred.low.as_ref().map(|a| (Key::of(a),(0,0)));
        index.pairs.walk(from.as_ref(),backward,|((k,tid),_)| {
            let k = k.as_slice();
            if let Some(a) = &pred.low {
                if k < a.as_slice() || (!pred.lo_inc && k.starts_with(a)) { return Ok(!backward); }
            }
            if let Some(b) = &pred.high {
                if k >= b.as_slice() && (!k.starts_with(b) || !pred.hi_inc) { return Ok(backward); }
            }
            visit(k,*tid)
        })
    }
}

impl SnapshotGuard {
    /// Whether the relation existed when this root was taken.
    pub fn has_relation(&self, rel: u32) -> bool { self.0.image.sizes.contains_key(&rel) }

    pub(crate) fn definitions(&self) -> &Definitions { &self.0.image.catalog }

    /// The catalog entries that `older` doesn't have, or has differently.
    pub(crate) fn newer_definitions<'a>(&'a self, older: &'a Self) -> impl Iterator<Item = (u32,&'a [u8])> + 'a {
        let same = Arc::ptr_eq(&self.0.image.catalog, &older.0.image.catalog);
        self.definitions().iter().filter(move |_| !same)
            .filter(move |(key,bytes)| older.definitions().get(key).map_or(true, |old| !Arc::ptr_eq(old,bytes) && old != *bytes))
            .map(|(key,bytes)| (*key,bytes.as_slice()))
    }

    /// Whether catalog entry `key` is the same in both roots.
    pub(crate) fn same_definition(&self, other: &Self, key: u32) -> bool {
        self.definitions().get(&key) == other.definitions().get(&key)
    }

    /// One tuple of this root, as `Txn::get` reads a reader's.
    pub fn read_row(&self, rel: u32, tid: Tid) -> Result<Option<Vec<Value>>,SqlError> { self.get(rel,tid,&[]) }

    /// One index range of this root, as `Txn::range` reads a reader's.
    pub fn read_range<F>(&self, rel: u32, lo: Bound, hi: Bound, dir: Direction, visit: F) -> Result<(),SqlError>
    where F: FnMut(&[u8],Tid) -> Result<bool,SqlError> {
        self.range(rel,lo,hi,dir,visit)
    }
}

impl Txn {
    /// Build while holding the installer lease. Existing memberships are
    /// updated logically, and an index that was built from its keys takes
    /// those. A newly created heap needs a complete scan. A drop removes the
    /// whole incarnation.
    pub fn prepare_image(&mut self, prior: Option<&SnapshotGuard>, budget: &Budget, csn: Csn, schema: u64)
        -> Result<Option<SnapshotGuard>,SqlError> {
        if budget.limit() == 0 { return Ok(None); }
        if let Some(root) = prior.filter(|root| root.is_live()) {
            if self.may_fit(root,budget) {
                match self.prepare_inner(None,budget,csn,schema) {
                    // It may have taken some of the changes.
                    Err(e) if e.code == "53200" => self.journal.overflow = true,
                    done => return done.map(Some),
                }
            }
            let next = self.prepare_live(Some(root),budget,csn,schema)?;
            if next.is_none() { self.abandon_live()?; }
            return Ok(next);
        }
        // A list of changes that isn't complete only matters to an image that
        // takes them.
        if self.journal.overflow && (prior.is_some() || !self.may_go_live()) { return Ok(None); }
        // What can't be read back is read from the store again.
        let prior = if budget.cache.failed() { None } else { prior };
        match if self.journal.overflow { Err(full()) } else { self.prepare_inner(prior,budget,csn,schema) } {
            Err(e) if e.code == "53200" && self.may_go_live() => self.prepare_live(None,budget,csn,schema),
            Err(e) if e.code == "53200" => Ok(None),
            r => r.map(Some),
        }
    }

    /// Whether to try for an image again, as the database is much smaller now.
    fn may_fit(&self, root: &SnapshotGuard, budget: &Budget) -> bool {
        let Some(live) = root.live().filter(|_| self.local_write && self.sole_writer() && !self.journal.overflow) else { return false; };
        let (Some(db),half) = (self.owner.as_ref(),budget.limit() / 2) else { return false; };
        let Ok(s) = db.lock() else { return false; };
        let mut size = 0u64;
        for (_,phys) in s.names.space(self.space()) {
            let Ok(pages) = s.pages(db.pool.files(),phys) else { return false; };
            size = size.saturating_add(u64::from(pages).saturating_mul(8192));
        }
        u64::try_from(half).map_or(false,|half| size <= half) && live.space().is_small(size)
    }

    /// Whether a snapshot that reads the store can be the first one. Nobody may
    /// have private changes that go by the row identities of an earlier one.
    fn may_go_live(&self) -> bool { self.sole_writer() }

    /// The first snapshot that reads the store, for a caller who knows that no
    /// session has private changes in this database.
    pub fn prepare_first_live(&mut self, budget: &Budget, csn: Csn, schema: u64) -> Result<Option<SnapshotGuard>,SqlError> {
        if budget.limit() == 0 { return Ok(None); }
        self.prepare_live(None,budget,csn,schema)
    }

    /// No snapshot of the database can be read from now on, and none goes on
    /// from what they share.
    fn abandon_live(&self) -> Result<(),SqlError> {
        let db = self.owner.as_ref().ok_or_else(offline)?;
        let mut s = db.lock()?;
        if let Some(live) = s.lives.remove(&self.space()).and_then(|live| live.upgrade()) { live.close(); }
        Ok(())
    }

    /// `prepare_image` for a database that no image in memory can hold: the
    /// snapshot reads the store itself. None if `prior` isn't the last one, or
    /// a standby's log changes the store.
    fn prepare_live(&mut self, prior: Option<&SnapshotGuard>, budget: &Budget, csn: Csn, schema: u64)
        -> Result<Option<SnapshotGuard>,SqlError> {
        let db = self.owner.as_ref().ok_or_else(offline)?;
        let limit = budget.limit();
        let space = self.space();
        let mut s = db.lock()?;
        if s.replica { return Ok(None); }
        let mut image = match prior {
            Some(root) => root.0.image.clone(),
            None => Image::empty(budget,csn),
        };
        if let Some(live) = image.live.as_mut() {
            if !live.follows(s.live(space).as_ref()) { return Ok(None); }
        } else {
            let live = Live::first(image.home.meter.clone(),limit);
            if let Some(old) = s.lives.insert(space,Arc::downgrade(live.space())).and_then(|old| old.upgrade()) { old.close(); }
            image.live = Some(live);
        }
        let reset = prior.map_or(true, |r| r.changes().schema != schema);
        let mut defined = reset || self.local_write || self.shared_write || self.journal.overflow || self.journal.limit == 0;
        for (_,edit) in &self.journal.edits { image.touch_all(edit); }
        defined = defined || !image.measure(db,&s,space)?;
        if defined {
            for rel in image.sizes.keys() {
                if s.names.phys(space,rel).is_none() { image.remove(rel); }
            }
            image.catalog = Arc::new(crate::spaces::definitions(&s,space)?);
            for (rel,phys) in s.names.space(space) {
                let heap = s.heaps.get(&phys).ok_or_else(corrupt)?;
                let size = i64::from(s.pages(db.pool.files(),phys)?).saturating_mul(8192);
                let had = image.files.get(&rel) == Some(&phys);
                image.locate(rel,phys,size);
                let fills = s.fills(phys);
                let live = image.live.as_mut().ok_or_else(corrupt)?;
                if had { live.filled(rel,fills); } else { live.place(rel,phys,heap,s.trees.get(&phys),fills); }
            }
        } else if !s.fills.is_empty() {
            for rel in image.touched.keys() {
                let phys = s.names.phys(space,*rel).ok_or_else(corrupt)?;
                if let Some(live) = image.live.as_mut() { live.filled(*rel,s.fills(phys)); }
            }
        }
        if let Some(live) = image.live.as_mut().filter(|_| prior.is_some()) { live.advance(limit); }
        let changes = ChangeBatch { xid: self.xid, csn, end: 0, schema, reset, count: self.journal.edits.len() };
        let root = Root::new(image,changes,budget,db,&s,space)?;
        drop(s);
        self.journal.edits = Vec::new();
        Ok(Some(SnapshotGuard(Arc::new(root))))
    }

    fn prepare_inner(&mut self, prior: Option<&SnapshotGuard>, budget: &Budget, csn: Csn, schema: u64)
        -> Result<SnapshotGuard,SqlError> {
        let db = self.owner.as_ref().ok_or_else(offline)?;
        let limit = budget.limit();
        let space = self.space();
        let s = db.lock()?;
        let live = |rel: &u32| s.names.phys(space,*rel).is_some();
        let mut image = match prior {
            Some(root) => root.0.image.clone(),
            None => Image::empty(budget,csn),
        };
        if prior.is_none() {
            let mut size = 0u64;
            for (_,phys) in s.names.space(space) { size = size.saturating_add(u64::from(s.pages(db.pool.files(),phys)?).saturating_mul(8192)); }
            if budget.hopeless(size) { return Err(full()); }
        }
        let reset = prior.map_or(true, |r| r.changes().schema != schema);
        // With new or other relations, all have to be looked at.
        let defined = reset || self.local_write || self.shared_write;
        if defined {
            for rel in image.sizes.keys() {
                if !live(&rel) { image.remove(rel); }
            }
            image.catalog = Arc::new(crate::spaces::definitions(&s,space)?);
        }
        image.helpers = self.helpers;
        image.apply_loads(&mut self.journal.edits,limit)?;
        image.helpers = 0;
        // An index may have been built and dropped again.
        for (_,edit) in &self.journal.edits {
            if matches!(edit,Edit::Fill(..)) && !live(&edit.relation()) { image.remove(edit.relation()); }
        }
        let known = !defined && image.measure(db,&s,space)?;
        for (rel,phys) in s.names.space(space) {
            if known { break; }
            let h = s.heaps.get(&phys).ok_or_else(corrupt)?;
            let size = i64::from(s.pages(db.pool.files(),phys)?).saturating_mul(8192);
            if image.locate(rel,phys,size) { continue; }
            image.touch(rel);
            image.charge(512,limit)?;
            if let Some(tree) = s.trees.get(&phys) {
                let spec = Arc::new(tree.specification().clone());
                let mut pairs = Builder::new();
                tree.range_isolated(Bound::Unbounded,Bound::Unbounded,Direction::Forward,|key,tid| {
                    pairs.add(((Key::of(key),tid),()),&image.home)?;
                    Ok(true)
                })?;
                let pairs = pairs.finish(&image.home)?;
                image.bytes = image.bytes.checked_add(pairs.bytes()).ok_or_else(full)?;
                image.indexes.insert(rel,Index { spec, pairs });
            } else {
                let mut rows = Builder::new();
                let fills = s.fills(phys);
                let mut over = Over::new(&fills);
                crate::spill::scan(h, |tid,row| {
                    let made = over.row(tid,row)?;
                    let slot = image.number()?;
                    rows.add_row(tid,slot,slot,made.as_deref().unwrap_or(row),&image.home)
                })?;
                let mut rows = rows.finish(&image.home)?;
                rows.reaches(crate::leaves::Reach::of(&fills));
                image.bytes = image.bytes.checked_add(rows.bytes()).ok_or_else(full)?;
                image.rows.insert(rel,rows);
            }
        }
        let changes = ChangeBatch { xid: self.xid, csn, end: 0, schema, reset, count: self.journal.edits.len() };
        let root = Root::new(image,changes,budget,db,&s,space)?;
        // Others needn't wait while the changes of a load go.
        drop(s);
        self.journal.edits = Vec::new();
        Ok(SnapshotGuard(Arc::new(root)))
    }
}

/// What a transaction changed in rows and indexes, for the image that will
/// show its commit.
pub struct Changes {
    edits: Vec<(CommandId,Edit)>,
    bytes: usize,
    /// Whether that is all it changed.
    whole: bool,
    /// Whether it changed more rows than it could list.
    lost: bool,
}

impl Txn {
    /// Take the changes along before the commit ends this transaction.
    pub fn take_changes(&mut self) -> Changes {
        let whole = !self.journal.overflow && !self.local_write && !self.shared_write;
        let lost = self.journal.overflow || self.journal.limit == 0;
        Changes { edits: std::mem::take(&mut self.journal.edits), bytes: self.journal.bytes, whole, lost }
    }
}

/// An image in the making that shows several commits at once. What all of them
/// share, such as a leaf that each one adds a row to, is copied only once.
/// Definitions can't change in it.
pub struct Draft {
    image: Image,
    budget: Budget,
    /// How many changes it has taken in.
    count: usize,
}

impl Draft {
    /// Begin with what `prior` shows, if that can be read.
    pub fn new(prior: &SnapshotGuard, budget: &Budget) -> Option<Draft> {
        if budget.limit() == 0 || budget.cache.failed() && !prior.is_live() { return None; }
        Some(Draft { image: prior.0.image.clone(), budget: budget.clone(), count: 0 })
    }

    /// Take in the changes of the next commit. If this fails, the draft is of
    /// no use any more.
    pub fn add(&mut self, mut changes: Changes) -> Result<(),SqlError> {
        if !changes.whole || changes.edits.iter().any(|(_,e)| !self.image.sizes.contains_key(&e.relation())) { return Err(corrupt()); }
        if self.image.live.is_some() {
            for (_,edit) in &changes.edits { self.image.touch_all(edit); }
        } else {
            self.image.apply_loads(&mut changes.edits,self.budget.limit())?;
        }
        self.count = self.count.saturating_add(changes.edits.len());
        Ok(())
    }

    /// The image as of commit `csn` of transaction `xid`, the last one added,
    /// whose record ends at `end`. The caller holds the installer lease, and
    /// the store has these commits and no others that `prior` hadn't.
    pub fn finish(self, store: &Store, xid: TransactionId, csn: Csn, schema: u64, end: u64) -> Result<SnapshotGuard,SqlError> {
        let Draft { mut image, budget, count } = self;
        let db = &store.inner;
        let s = db.lock()?;
        // None of them defined anything, so each relation has the file it had.
        if !image.measure(db,&s,store.space())? { return Err(corrupt()); }
        if let Some(live) = &mut image.live {
            // Someone else has begun anew, or there was no room for what it needs.
            if !live.follows(s.live(store.space()).as_ref()) { return Err(full()); }
            for rel in image.touched.keys() {
                live.filled(*rel,s.fills(s.names.phys(store.space(),*rel).ok_or_else(corrupt)?));
            }
            live.advance(budget.limit());
        }
        let changes = ChangeBatch { xid, csn, end, schema, reset: false, count };
        Ok(SnapshotGuard(Arc::new(Root::new(image,changes,&budget,db,&s,store.space())?)))
    }
}
