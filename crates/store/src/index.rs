//! Pair undo is independent of page splits, catalog visibility and slot reuse.
//! WAL tag 3 removes a pair, 4 restores it, 6 removes a run of pairs, given
//! as the tree stores them. PageRedo 43 carries the same inverse across
//! restart until the quiescent startup checkpoint.
use crate::{codec::Input, corrupt, decode_row, encode_row, Shared, State, Tid};
use crate::run::{build, Built};
use btree::{Btree, BtreeOp, Column, Leaf, NewPages, Spec, LEAF};
use storage::{BufferPool, Page};
use std::sync::Arc;
use types::{SqlError, Type, Value};
use wal::{Kind, PageFrame, Record};

pub(super) fn append(db: &Shared, s: &mut State, rel: u32, page_no: u32, op: &BtreeOp)
    -> Result<u64, SqlError> {
    let mut payload = Vec::new();
    op.encode(&mut payload);
    let kind = Kind::PageRedo { rel, page_no, payload };
    let end = db.wal.append(&Record::new(0, 0, kind))?;
    s.dirty.entry((rel, page_no)).or_insert(end);
    Ok(end)
}

/// Made leaves of a tree that is still to be filled.
pub(crate) type ReadyLeaves = std::collections::VecDeque<(u32, Built)>;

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

pub(crate) fn leaf(rel: u32, leaf: &Leaf<'_>) -> Built {
    let image = leaf.page()?;
    let frame = PageFrame::new(rel, leaf.block(), LEAF, image.as_slice())?;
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
        all.extend(build(self.helpers, rel, leaves.get(all.len()..).unwrap_or_default(), leaf));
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
        bytes.push(c.desc as u8 | ((c.nulls_first as u8) << 1));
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
        let flags = input.byte()?;
        if flags > 3 { return Err(corrupt()); }
        columns.push(Column { ty, desc: flags & 1 != 0, nulls_first: flags & 2 != 0 });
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
