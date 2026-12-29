//! Pair undo is independent of page splits, catalog visibility and slot reuse.
//! WAL tag 3 removes a pair, 4 restores it, 6 removes a run of pairs, given
//! as the tree stores them. PageRedo 43 carries the same inverse across
//! restart until the quiescent startup checkpoint.
use crate::{codec::Input, corrupt, decode_row, encode_row, Shared, State, Tid};
use crate::images::Target;
use crate::run::{build, Built};
use btree::{Btree, BtreeOp, Column, Leaf, NewPages, Spec, LEAF};
use storage::{BufferPool, Page};
use std::sync::{Arc, Mutex};
use types::{SqlError, Type, Value};
use wal::{Kind, PageFrame, Record};

pub(super) fn append(db: &Shared, s: &mut State, rel: u32, page_no: u32, op: &BtreeOp)
    -> Result<u64, SqlError> {
    let end = log(db, rel, page_no, op)?;
    s.dirty.entry((rel, page_no)).or_insert(end);
    Ok(end)
}

/// The part of `append` that needs no lock on the state.
fn log(db: &Shared, rel: u32, page_no: u32, op: &BtreeOp) -> Result<u64, SqlError> {
    let mut payload = Vec::new();
    op.encode(&mut payload);
    if op.is_image() { db.shorten(&mut payload); }
    db.wal.append(&Record::new(0, 0, Kind::PageRedo { rel, page_no, payload }))
}

/// The pages that several threads changed, each with the end of its record.
/// Whoever has them do it holds the state, and takes these in afterwards: a
/// checkpoint can't look at it before.
#[derive(Default)]
struct Dirty(Mutex<Vec<((u32, u32), u64)>>);

impl Dirty {
    fn append(&self, db: &Shared, rel: u32, n: u32, op: &BtreeOp) -> Result<u64, SqlError> {
        let end = log(db, rel, n, op)?;
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(((rel, n), end));
        Ok(end)
    }

    fn settle(self, s: &mut State) {
        for (page, end) in self.0.into_inner().unwrap_or_else(|e| e.into_inner()) {
            let first = s.dirty.entry(page).or_insert(end);
            *first = end.min(*first);
        }
    }
}

/// Add pairs in rising order to an index, with up to `helpers` more threads.
/// False if one of them can't be there (`Btree::insert_run`).
pub(crate) fn put_pairs(db: &Shared, s: &mut State, tree: &Btree, pairs: &[btree::NewPair], helpers: usize) -> Result<bool, SqlError> {
    if helpers == 0 { return tree.insert_run(pairs, &mut |r, n, op| append(db, s, r, n, op)); }
    let dirty = Dirty::default();
    let done = tree.insert_run_by(pairs, helpers, &|r, n, op| dirty.append(db, r, n, op));
    dirty.settle(s);
    done
}

/// Take pairs out of an index in the same way. Returns how many were there.
pub(crate) fn take_pairs(db: &Shared, s: &mut State, tree: &Btree, keys: &[&[u8]], helpers: usize) -> Result<usize, SqlError> {
    if helpers == 0 { return tree.delete_run(keys, &mut |r, n, op| append(db, s, r, n, op)); }
    let dirty = Dirty::default();
    let done = tree.delete_run_by(keys, helpers, &|r, n, op| dirty.append(db, r, n, op));
    dirty.settle(s);
    done
}

/// Made leaves of a tree that is still to be filled.
pub(crate) type ReadyLeaves = std::collections::VecDeque<(u32, Built)>;

/// The leaves of an index that is written as a whole with many new pairs, made
/// before anybody had a lock.
pub(crate) struct Ahead {
    /// The first block that the file had not, and the pairs that were there.
    pub first: u32,
    pub old: Vec<btree::NewPair>,
    pub leaves: Vec<btree::Made>,
    /// The record of each of them.
    pub frames: Vec<PageFrame>,
}

/// Logs leaves whose records are made, and the pages above them.
pub(crate) struct Logging<'a> {
    pub building: Building<'a>,
    pub frames: std::vec::IntoIter<PageFrame>,
}

impl NewPages for Logging<'_> {
    fn append(&mut self, rel: u32, n: u32, op: &BtreeOp) -> Result<u64, SqlError> { self.building.append(rel, n, op) }

    fn leaves(&mut self, rel: u32, leaves: &[Leaf<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError> { self.building.leaves(rel, leaves) }

    fn made(&mut self, rel: u32, block: u32) -> Result<u64, SqlError> {
        let frame = self.frames.next().ok_or_else(corrupt)?;
        self.building.log(rel, block, &frame)
    }
}

/// Logs the pages of a new index.
pub(super) struct Building<'a> {
    pub db: &'a Shared,
    pub state: &'a mut State,
    /// How many threads may help.
    pub helpers: usize,
    /// Leaves that were made before, in their order, each with its block.
    pub ready: ReadyLeaves,
    /// Says now and then whether to go on.
    pub check: &'a mut dyn FnMut() -> Result<(), SqlError>,
}

pub(crate) fn leaf(to: Target, leaf: &Leaf<'_>) -> Built {
    let image = leaf.page()?;
    let frame = to.frame(leaf.block(), LEAF, &image)?;
    Ok((image, frame))
}

impl Building<'_> {
    /// Log a page. Returns where its record ends.
    pub(crate) fn log(&mut self, rel: u32, block: u32, frame: &PageFrame) -> Result<u64, SqlError> {
        let end = self.db.wal.append_page(frame)?;
        self.state.dirty.entry((rel, block)).or_insert(end);
        Ok(end)
    }
}

impl NewPages for Building<'_> {
    fn append(&mut self, rel: u32, n: u32, op: &BtreeOp) -> Result<u64, SqlError> {
        (self.check)()?;
        append(self.db, self.state, rel, n, op)
    }

    fn leaves(&mut self, rel: u32, leaves: &[Leaf<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError> {
        (self.check)()?;
        let mut pages = Vec::with_capacity(leaves.len());
        let mut all = Vec::with_capacity(leaves.len());
        for new in leaves {
            // Another session's pairs may have come between them.
            let fits = match self.ready.front() {
                Some((block, Ok((image, _)))) => *block == new.block() && new.is(image),
                _ => false,
            };
            if !fits { break; }
            all.extend(self.ready.pop_front().map(|(_, made)| made));
        }
        all.extend(build(self.db.making(self.helpers), rel, leaves.get(all.len()..).unwrap_or_default(), leaf));
        for (new, made) in leaves.iter().zip(all) {
            let (image, frame) = made?;
            let end = self.log(rel, new.block(), &frame)?;
            pages.push((image, end));
        }
        Ok(pages)
    }
}

pub(super) fn open(db: &Shared, s: &mut State, rel: u32, spec: Spec) -> Result<Arc<Btree>, SqlError> {
    if let Some(tree) = s.trees.get(&rel) {
        let old = tree.specification();
        if old.unique != spec.unique || old.columns != spec.columns { return Err(corrupt()); }
        return Ok(tree.clone());
    }
    let tree = Arc::new(Btree::open(db.pool.clone(), rel, spec)?);
    tree.set_redo_lsn(s.horizon)?;
    s.trees.insert(rel, tree.clone());
    Ok(tree)
}

pub(super) fn pair(rel: u32, spec: &Spec, key: &[Value], tid: Tid, restore: bool)
    -> Result<Vec<u8>, SqlError> {
    spec.key(key)?;
    let mut bytes = vec![if restore { 4 } else { 3 }];
    bytes.extend_from_slice(&rel.to_le_bytes());
    bytes.extend_from_slice(&tid.0.to_le_bytes());
    bytes.extend_from_slice(&tid.1.to_le_bytes());
    put_spec(&mut bytes, spec);
    bytes.extend_from_slice(&encode_row(key)?);
    Ok(bytes)
}

fn put_spec(bytes: &mut Vec<u8>, spec: &Spec) {
    bytes.push(spec.unique as u8);
    bytes.push(spec.columns.len() as u8);
    for c in &spec.columns {
        bytes.extend_from_slice(&c.ty.oid().to_le_bytes());
        bytes.push(c.form());
    }
}

fn get_spec(input: &mut Input<'_>, rel: u32) -> Result<Spec, SqlError> {
    let unique = input.byte()?;
    let count = input.byte()?;
    if unique > 1 || count == 0 || count > 32 { return Err(corrupt()); }
    let mut columns = Vec::new();
    for _ in 0..count {
        // Any other OID is a user's type: an enum, a composite or a range.
        let oid = input.word()?;
        let ty = Type::scalar(oid).or_else(|| Type::extended(oid)).unwrap_or(Type::Named(oid));
        columns.push(Column::formed(ty, input.byte()?).ok_or_else(corrupt)?);
    }
    Ok(Spec { name: rel.to_string(), unique: unique != 0, columns })
}

/// How to take back a run of new pairs.
pub(super) fn run<'a, I>(rel: u32, spec: &Spec, keys: I) -> Result<Vec<u8>, SqlError>
where I: Iterator<Item = &'a [u8]> {
    let mut bytes = vec![6];
    bytes.extend_from_slice(&rel.to_le_bytes());
    put_spec(&mut bytes, spec);
    for key in keys {
        bytes.extend_from_slice(&u16::try_from(key.len()).map_err(|_| corrupt())?.to_le_bytes());
        bytes.extend_from_slice(key);
    }
    Ok(bytes)
}

/// Relation, address, whether the edit added the pair, and the key.
pub(super) type PairEdit = (u32, Tid, bool, Vec<Value>);

/// Read back an undo payload that `pair` wrote.
pub(super) fn parse_pair(bytes: &[u8]) -> Result<PairEdit, SqlError> {
    let mut input = Input(bytes);
    let added = match input.byte()? { 3 => true, 4 => false, _ => return Err(corrupt()) };
    let rel = input.word()?;
    let tid = (input.word()?, input.short()?);
    input.byte()?;
    for _ in 0..input.byte()? {
        input.word()?;
        input.byte()?;
    }
    Ok((rel, tid, added, decode_row(input.0)?))
}

pub(super) fn relation(bytes: &[u8]) -> Result<u32, SqlError> {
    let mut input = Input(bytes);
    if !matches!(input.byte()?, 3 | 4 | 6) { return Err(corrupt()); }
    let rel = input.word()?;
    if rel < crate::FIRST_REL { return Err(corrupt()); }
    Ok(rel)
}

/// The index of a run of new pairs, and the addresses in it.
pub(super) fn addresses(bytes: &[u8]) -> Result<(u32, Vec<Tid>), SqlError> {
    let mut input = Input(bytes);
    if input.byte()? != 6 { return Err(corrupt()); }
    let rel = input.word()?;
    get_spec(&mut input, rel)?;
    let mut tids = Vec::new();
    while !input.0.is_empty() {
        let n = usize::from(input.short()?);
        let key = input.take(n)?;
        let mut address = Input(key.get(n.saturating_sub(6)..).ok_or_else(corrupt)?);
        tids.push((address.word()?.swap_bytes(), address.short()?.swap_bytes()));
    }
    Ok((rel, tids))
}

/// The entries, each with its address, that an undo payload is about, and
/// whether the edit added them.
pub(super) fn entries(bytes: &[u8]) -> Result<(Vec<(Vec<u8>, Tid)>, bool), SqlError> {
    let mut input = Input(bytes);
    let tag = input.byte()?;
    let rel = input.word()?;
    if tag != 6 {
        let added = match tag { 3 => true, 4 => false, _ => return Err(corrupt()) };
        let tid = (input.word()?, input.short()?);
        let spec = get_spec(&mut input, rel)?;
        return Ok((vec![(spec.key(&decode_row(input.0)?)?, tid)], added));
    }
    get_spec(&mut input, rel)?;
    let mut entries = Vec::new();
    while !input.0.is_empty() {
        let n = usize::from(input.short()?);
        let (key, address) = input.take(n)?.split_at_checked(n.saturating_sub(6)).ok_or_else(corrupt)?;
        let mut address = Input(address);
        entries.push((key.to_vec(), (address.word()?.swap_bytes(), address.short()?.swap_bytes())));
    }
    Ok((entries, true))
}

/// The order of the index that an undo payload is about.
fn specification(bytes: &[u8], rel: u32) -> Result<Spec, SqlError> {
    let mut input = Input(bytes);
    let tag = input.byte()?;
    input.word()?;
    if tag != 6 {
        input.word()?;
        input.short()?;
    }
    get_spec(&mut input, rel)
}

pub(super) fn inverse(db: &Shared, s: &mut State, bytes: &[u8]) -> Result<(), SqlError> {
    let mut input = Input(bytes);
    let tag = input.byte()?;
    let rel = input.word()?;
    if tag == 6 {
        let spec = get_spec(&mut input, rel)?;
        let mut keys = Vec::new();
        while !input.0.is_empty() {
            let n = usize::from(input.short()?);
            keys.push(input.take(n)?);
        }
        let tree = open(db, s, rel, spec)?;
        return tree.delete_run(&keys, &mut |r, n, op| append(db, s, r, n, op)).map(|_| ());
    }
    let restore = tag == 4;
    let tid = (input.word()?, input.short()?);
    let spec = get_spec(&mut input, rel)?;
    let key = decode_row(input.0)?;
    let tree = open(db, s, rel, spec)?;
    let mut log = |r, n, op: &BtreeOp| append(db, s, r, n, op);
    if restore {
        tree.force(&key, tid, &mut log)?;
    } else {
        tree.delete(&key, tid, &mut log)?;
    }
    Ok(())
}

/// The WAL handler allows one redo record per CLR. Finish these logical
/// records with the regular writer so even split completion is WAL logged.
/// Repeating the entire inverse sequence sets each pair to the same state.
///
/// A page that leaves a pool needs the log on disk up to its last change. In a
/// small pool that is one of the changes just made, so nearly every one would
/// wait for a sync. With enough frames a sync covers many.
pub(super) fn restore(db: &Shared, inverses: Vec<Vec<u8>>) -> Result<(), SqlError> {
    let mut s = db.lock()?;
    let pool = if db.pool.frames() >= crate::RESTORED { db.pool.clone() } else {
        // The store's own pool has no page of an index yet.
        let files = db.pool.files().clone();
        let own = BufferPool::new(files, crate::RESTORED, Arc::new(crate::Barrier(db.wal.clone(), db.gate.clone())))?;
        own.set_redo_lsn(s.horizon);
        Arc::new(own)
    };
    for bytes in inverses {
        let rel = relation(&bytes)?;
        if !s.heaps.contains_key(&rel) { continue; }
        if !s.trees.contains_key(&rel) {
            let tree = Btree::open(pool.clone(), rel, specification(&bytes, rel)?)?;
            tree.set_redo_lsn(s.horizon)?;
            s.trees.insert(rel, Arc::new(tree));
        }
        inverse(db, &mut s, &bytes)?;
    }
    pool.flush_all()?;
    // Reopen with catalog names for diagnostics.
    s.trees.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The description of an index in an undo record comes back as it was, and
    /// damaged bytes are an error or another description, never a panic.
    #[test]
    fn descriptions_of_indexes() {
        let mut columns = Vec::new();
        for (ty, forms) in [(Type::Date, 8u8), (Type::Int4, 4), (Type::Timestamptz, 8), (Type::Interval, 4), (Type::Named(70000), 4)] {
            columns.extend((0..forms).filter_map(|form| Column::formed(ty, form)));
        }
        assert!(columns.len() == 28);
        let spec = Spec { name: "77".to_string(), unique: true, columns };
        let mut good = Vec::new();
        put_spec(&mut good, &spec);
        assert!(get_spec(&mut Input(&good), 77).ok() == Some(spec));
        let mut seed = 99u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n.max(1)
        };
        let mut refused = 0;
        for _ in 0..20_000 {
            let mut bad = good.clone();
            for _ in 0..=next(3) { let at = next(bad.len()); if let Some(b) = bad.get_mut(at) { *b ^= next(256) as u8; } }
            if next(4) == 0 { bad.truncate(next(good.len())); }
            let mut input = Input(&bad);
            match get_spec(&mut input, 77) {
                Ok(spec) => {
                    let mut again = Vec::new();
                    put_spec(&mut again, &spec);
                    assert!(bad.starts_with(&again));
                }
                Err(e) => { refused += 1; assert!(e.code == "XX001"); }
            }
        }
        assert!(refused > 1000);
    }
}
