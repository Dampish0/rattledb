//! The index pairs of a slab, made with it. A leaf of an index stores a pair
//! as the undo record of a run does, so one buffer is that record and the
//! leaves' entries. Only the numbers of the pages are filled in when the slab
//! goes in.
use super::*;
use crate::index::Building;
use crate::bytes::Key;
use crate::leaves::{cut, Cut, Fresh, Loose, PairEntry};
use crate::txn::{KeySource, Step};
use btree::{NewPair, Spec, Strip};
use wal::Record;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicBool, Ordering};

/// How many bytes one undo record may take, well below a record's limit. In
/// tests a slab has several.
const MOST: usize = if cfg!(test) { 1 << 14 } else { 1 << 20 };

/// The encoded keys of new rows for one index, one after the other.
#[derive(Default, Clone)]
pub struct FlatKeys {
    bytes: Vec<u8>,
    /// Where each ends.
    ends: Vec<usize>,
    /// Whether each must be the only one of its kind.
    alone: Vec<bool>,
}

impl FlatKeys {
    /// Add a row's key. After an error they are of no more use.
    pub fn add(&mut self, spec: &Spec, key: &[types::Value], alone: bool) -> Result<(), SqlError> {
        self.bytes = spec.key_onto(std::mem::take(&mut self.bytes), key)?;
        self.ends.push(self.bytes.len());
        self.alone.push(alone);
        Ok(())
    }

    /// Add the keys after these.
    pub fn append(&mut self, next: FlatKeys) {
        if self.ends.is_empty() { *self = next; return; }
        let from = self.bytes.len();
        self.bytes.extend_from_slice(&next.bytes);
        self.ends.extend(next.ends.iter().map(|end| end.saturating_add(from)));
        self.alone.extend(next.alone);
    }

    /// The keys, each with whether it must be the only one of its kind.
    pub fn each(&self) -> impl Iterator<Item=(&[u8], bool)> + '_ {
        let mut from = 0usize;
        self.ends.iter().zip(&self.alone).map(move |(&end, &alone)| {
            let at = std::mem::replace(&mut from, end);
            (self.bytes.get(at..end).unwrap_or(&[]), alone)
        })
    }
}

/// How an index wants pairs.
pub(crate) struct Order {
    pub(super) index: u32,
    phys: u32,
    pub(super) spec: Spec,
    columns: Arc<Vec<usize>>,
    /// Whether they come in no order, so that they wait to be sorted
    /// together: see `held.rs`.
    pub(super) loose: AtomicBool,
    pub(super) random: RandomState,
}

/// Pairs that one undo record has.
pub(crate) struct Part {
    /// Its payload, with pages numbered from zero.
    pub(super) undo: Vec<u8>,
    /// Where each pair begins in it.
    pub(super) starts: Vec<u32>,
}

/// New pairs in the order of their index.
pub(crate) struct Pairs {
    pub(super) index: u32,
    pub(super) phys: u32,
    pub(super) columns: Arc<Vec<usize>>,
    pub(super) parts: Vec<Part>,
    /// None if they are loose.
    leaves: Vec<Cut<PairEntry>>,
    /// Whether some must be the only ones of their kind, and which of all
    /// needn't.
    pub(super) single: bool,
    common: Vec<usize>,
    /// For loose ones, the hash of each key that must be the only one.
    marks: Option<Vec<u64>>,
    /// Whether they can all be in the index.
    distinct: bool,
    pub(super) count: usize,
    pub(super) size: usize,
}

/// An entry that is one already.
pub(super) struct Whole(pub(super) PairEntry);

impl Loose for Whole {
    type Entry = PairEntry;
    fn entry(self) -> PairEntry { self.0 }
}

impl Order {
    pub(crate) fn new(index: u32, phys: u32, spec: Spec, columns: Vec<usize>) -> Order {
        Order { index, phys, spec, columns: Arc::new(columns), loose: AtomicBool::new(false), random: RandomState::new() }
    }

    fn mark(&self, key: &[u8]) -> u64 { self.random.hash_one(key) }

    /// The hashes of those that must be the only ones of their kind.
    pub(super) fn marks(&self, pairs: &Pairs) -> Result<Vec<u64>, SqlError> {
        if let Some(marks) = &pairs.marks { return Ok(marks.clone()); }
        let mut marks = Vec::with_capacity(if pairs.single { pairs.count } else { 0 });
        if pairs.single { for key in pairs.alone()? { marks.push(self.mark(key)); } }
        Ok(marks)
    }

    /// The pairs of rows with these keys, which are at these `places`.
    pub(crate) fn pairs(&self, keys: &FlatKeys, places: &[Tid]) -> Result<Pairs, SqlError> {
        let mut all: Vec<(&[u8], Tid, bool)> = Vec::with_capacity(places.len());
        for ((key, alone), place) in keys.each().zip(places) { all.push((key, *place, alone)); }
        if all.len() != places.len() || keys.ends.len() != places.len() { return Err(corrupt()); }
        // Most data comes in the order of a key, and places rise.
        if !all.is_sorted_by(|a, b| a.0 <= b.0) { all.sort_by(|a, b| a.0.cmp(b.0)); }
        let distinct = !all.windows(2).any(|w| matches!(w, [a, b] if a.0 == b.0 && (a.2 || b.2)));
        let empty = crate::index::run(self.phys, &self.spec, std::iter::empty())?;
        let loose = self.loose.load(Ordering::Relaxed);
        let mut marks = Vec::new();
        let mut parts = Vec::new();
        let mut part = Part { undo: empty.clone(), starts: Vec::new() };
        part.undo.reserve(keys.bytes.len().saturating_add(all.len().saturating_mul(8)).min(MOST));
        let mut entries = Vec::with_capacity(if loose { 0 } else { all.len() });
        let mut common = Vec::new();
        for (n, (key, tid, alone)) in all.iter().enumerate() {
            if !part.starts.is_empty() && part.undo.len().saturating_add(key.len()).saturating_add(8) > MOST {
                parts.push(std::mem::replace(&mut part, Part { undo: empty.clone(), starts: Vec::new() }));
            }
            part.starts.push(u32::try_from(part.undo.len()).map_err(|_| corrupt())?);
            let len = u16::try_from(key.len().saturating_add(6)).map_err(|_| corrupt())?;
            part.undo.extend_from_slice(&len.to_le_bytes());
            part.undo.extend_from_slice(key);
            part.undo.extend_from_slice(&tid.0.to_be_bytes());
            part.undo.extend_from_slice(&tid.1.to_be_bytes());
            if !loose { entries.push(Whole(((Key::of(key), *tid), ()))); }
            if !alone { common.push(n); } else if loose { marks.push(self.mark(key)); }
        }
        if !part.starts.is_empty() { parts.push(part); }
        let single = common.len() < all.len();
        if !single { common = Vec::new(); }
        Ok(Pairs { index: self.index, phys: self.phys, columns: self.columns.clone(), parts, leaves: cut(entries), single, common, distinct,
            marks: if loose { Some(marks) } else { None },
            count: all.len(), size: keys.bytes.len() })
    }
}

impl Pairs {
    /// The keys that must be the only ones of their kind.
    fn alone(&self) -> Result<Vec<&[u8]>, SqlError> {
        let mut keys = Vec::with_capacity(self.count);
        let mut common = self.common.iter().peekable();
        let mut at = 0usize;
        for part in &self.parts {
            for n in 0..part.starts.len() {
                if common.next_if(|c| **c == at).is_none() { keys.push(part.strip().key(n)?); }
                at = at.saturating_add(1);
            }
        }
        Ok(keys)
    }

    /// The first key, if there are any.
    pub(super) fn first(&self) -> Result<Option<&[u8]>, SqlError> {
        match self.parts.first() { Some(part) => Ok(Some(part.strip().key(0)?)), None => Ok(None) }
    }
}

impl Part {
    pub(super) fn strip(&self) -> Strip<'_> { Strip::new(&self.undo, &self.starts) }

    /// Give each page its number.
    pub(super) fn renumber(&mut self, places: &[u32]) -> Result<(), SqlError> {
        let end = self.undo.len();
        let ends = self.starts.iter().skip(1).map(|at| *at as usize).chain(std::iter::once(end));
        for end in ends {
            let at = self.undo.get_mut(end.saturating_sub(6)..end).and_then(|b| b.first_chunk_mut::<4>()).ok_or_else(corrupt)?;
            *at = places.get(u32::from_be_bytes(*at) as usize).ok_or_else(corrupt)?.to_be_bytes();
        }
        Ok(())
    }
}

impl Txn {
    /// Whether the index can have these pairs beside its own and those that
    /// wait.
    pub(crate) fn pairs_fit(&self, order: &Order, pairs: &Pairs) -> Result<bool, SqlError> {
        if !pairs.distinct { return Ok(false); }
        if !pairs.single { return Ok(true); }
        let held = self.held.iter().find(|h| h.index == pairs.index);
        if let Some(held) = held {
            if held.seen.any(&order.marks(pairs)?) { return Ok(false); }
            if held.alone { return Ok(true); }
        }
        let (phys, tree) = self.bare_tree(pairs.index)?;
        if phys != pairs.phys { return Err(corrupt()); }
        let Some(first) = pairs.first()? else { return Ok(true); };
        if tree.ends_before(first)? { return Ok(true); }
        tree.lacks(&pairs.alone()?)
    }

    /// Add pairs that fit, whose rows went to pages with the numbers `places`.
    pub(crate) fn append_pairs(&mut self, places: &[u32], pairs: Pairs) -> Result<(), SqlError> {
        let Pairs { index, phys, columns, parts, mut leaves, common, single, count, size, .. } = pairs;
        let (now, tree) = self.bare_tree(index)?;
        if now != phys { return Err(corrupt()); }
        let db = self.shared()?;
        let mut common = common.into_iter().peekable();
        let mut at = 0usize;
        for mut part in parts {
            part.renumber(places)?;
            let mut alone = Vec::with_capacity(part.starts.len());
            for _ in 0..part.starts.len() {
                alone.push(single && common.next_if(|c| *c == at).is_none());
                at = at.saturating_add(1);
            }
            self.append_part(&db, &tree, part, &columns, &alone)?;
        }
        if self.journal.limit == 0 || self.journal.overflowed() { return Ok(()); }
        for pair in leaves.iter_mut().flat_map(|part| Arc::make_mut(&mut part.items)) {
            pair.0.1.0 = *places.get(pair.0.1.0 as usize).ok_or_else(corrupt)?;
        }
        self.journal.load(index, Fresh { rows: Vec::new(), pairs: vec![(index, leaves)] }, count, size);
        Ok(())
    }

    /// Log and add the pairs of one undo record, which have their addresses.
    /// `alone` says which still have to be found the only ones of their kind.
    pub(super) fn append_part(&mut self, db: &Arc<Shared>, tree: &btree::Btree, part: Part, columns: &Arc<Vec<usize>>, alone: &[bool])
        -> Result<(), SqlError> {
        let Part { undo, starts } = part;
        let undo = Arc::new(undo);
        let mut s = db.lock()?;
        let prev = self.last;
        let (start, end) = db.wal.append_at(&Record::new(self.xid, prev, wal::Kind::Logical { payload: undo.to_vec() }))?;
        self.last = end;
        self.steps.push(Step::pairs(start, prev, undo.clone(), KeySource::Rows(columns.clone())));
        self.told(&s)?;
        s.active = Some((self.xid, self.last));
        let strip = Strip::new(&undo, &starts);
        let mut building = Building { db, state: &mut s, helpers: 0, ready: Default::default(), check: &mut || Ok(()) };
        if tree.extend(strip, &mut building)? { return Ok(()); }
        // They go among others.
        let mut new = Vec::with_capacity(strip.len());
        for n in 0..strip.len() { new.push(NewPair::of(strip.pair(n)?, alone.get(n).copied().unwrap_or(false))); }
        if !tree.insert_run(&new, &mut |r, n, op| crate::index::append(db, &mut s, r, n, op))? { return Err(corrupt()); }
        Ok(())
    }
}
