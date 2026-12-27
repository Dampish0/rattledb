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
    index: u32,
    phys: u32,
    spec: Spec,
    columns: Arc<Vec<usize>>,
}

/// Pairs that one undo record has.
struct Part {
    /// Its payload, with pages numbered from zero.
    undo: Vec<u8>,
    /// Where each pair begins in it.
    starts: Vec<u32>,
}

/// New pairs in the order of their index.
pub(crate) struct Pairs {
    index: u32,
    phys: u32,
    columns: Arc<Vec<usize>>,
    parts: Vec<Part>,
    leaves: Vec<Cut<PairEntry>>,
    /// Whether some must be the only ones of their kind, and which of all
    /// needn't.
    single: bool,
    common: Vec<usize>,
    /// Whether they can all be in the index.
    distinct: bool,
    count: usize,
    size: usize,
}

/// An entry that is one already.
struct Whole(PairEntry);

impl Loose for Whole {
    type Entry = PairEntry;
    fn entry(self) -> PairEntry { self.0 }
}

impl Order {
    pub(crate) fn new(index: u32, phys: u32, spec: Spec, columns: Vec<usize>) -> Order {
        Order { index, phys, spec, columns: Arc::new(columns) }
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
        let mut parts = Vec::new();
        let mut part = Part { undo: empty.clone(), starts: Vec::new() };
        part.undo.reserve(keys.bytes.len().saturating_add(all.len().saturating_mul(8)).min(MOST));
        let mut entries = Vec::with_capacity(all.len());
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
            entries.push(Whole(((Key::of(key), *tid), ())));
            if !alone { common.push(n); }
        }
        if !part.starts.is_empty() { parts.push(part); }
        let single = common.len() < all.len();
        if !single { common = Vec::new(); }
        Ok(Pairs { index: self.index, phys: self.phys, columns: self.columns.clone(), parts, leaves: cut(entries), single, common, distinct,
            count: all.len(), size: keys.bytes.len() })
    }
}

impl Part {
    fn strip(&self) -> Strip<'_> { Strip::new(&self.undo, &self.starts) }

    /// Give each page its number.
    fn renumber(&mut self, places: &[u32]) -> Result<(), SqlError> {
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
    /// Whether the index can have these pairs.
    pub(crate) fn pairs_fit(&self, pairs: &Pairs) -> Result<bool, SqlError> {
        if !pairs.distinct { return Ok(false); }
        if !pairs.single { return Ok(true); }
        let (phys, tree) = self.tree(pairs.index)?;
        if phys != pairs.phys { return Err(corrupt()); }
        let Some(first) = pairs.parts.first() else { return Ok(true); };
        if tree.ends_before(first.strip().key(0)?)? { return Ok(true); }
        let mut keys = Vec::with_capacity(pairs.count);
        let mut common = pairs.common.iter().peekable();
        let mut at = 0usize;
        for part in &pairs.parts {
            for n in 0..part.starts.len() {
                if common.next_if(|c| **c == at).is_none() { keys.push(part.strip().key(n)?); }
                at = at.saturating_add(1);
            }
        }
        tree.lacks(&keys)
    }

    /// Add pairs that fit, whose rows went to pages with the numbers `places`.
    pub(crate) fn append_pairs(&mut self, places: &[u32], pairs: Pairs) -> Result<(), SqlError> {
        let Pairs { index, phys, columns, parts, mut leaves, single, common, count, size, .. } = pairs;
        let (now, tree) = self.tree(index)?;
        if now != phys { return Err(corrupt()); }
        let db = self.shared()?;
        let mut common = common.into_iter().peekable();
        let mut at = 0usize;
        for mut part in parts {
            part.renumber(places)?;
            let Part { undo, starts } = part;
            let undo = Arc::new(undo);
            let mut s = db.lock()?;
            let prev = self.last;
            let (start, end) = db.wal.append_at(&Record::new(self.xid, prev, wal::Kind::Logical { payload: undo.to_vec() }))?;
            self.last = end;
            self.steps.push(Step::pairs(start, prev, undo.clone(), KeySource::Rows(columns.clone())));
            s.active = Some((self.xid, self.last));
            let strip = Strip::new(&undo, &starts);
            let mut building = Building { db: &db, state: &mut s, helpers: 0, ready: Default::default(), check: &mut || Ok(()) };
            if tree.extend(strip, &mut building)? {
                at = at.saturating_add(strip.len());
                continue;
            }
            // They go among others.
            let mut new = Vec::with_capacity(strip.len());
            for n in 0..strip.len() {
                let alone = single && common.next_if(|c| *c <= at).is_none();
                new.push(NewPair::of(strip.pair(n)?, alone));
                at = at.saturating_add(1);
            }
            if !tree.insert_run(&new, &mut |r, n, op| crate::index::append(&db, &mut s, r, n, op))? { return Err(corrupt()); }
        }
        if self.journal.limit == 0 || self.journal.overflowed() { return Ok(()); }
        for pair in leaves.iter_mut().flat_map(|part| Arc::make_mut(&mut part.items)) {
            pair.0.1.0 = *places.get(pair.0.1.0 as usize).ok_or_else(corrupt)?;
        }
        self.journal.load(index, Fresh { rows: Vec::new(), pairs: vec![(index, leaves)] }, count, size);
        Ok(())
    }
}
