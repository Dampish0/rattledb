//! Pairs that come behind all others, as a load brings them whose keys rise.
//! The leaves for them are made once, full, and get into the tree together:
//! until the one split record that brings them in, nothing that can be
//! reached knows of them.

use storage::page;
use types::SqlError;
use crate::{corrupt, internal, Btree, BtreeOp};
use crate::bulk::{Leaf, NewPages};
use crate::node::{self, separator, Item, Meta, Node, Plan, Split, CAPACITY, MAX_HEIGHT};
use crate::raw::Raw;

/// How full new pages get, as in `bulk_build`.
const FULL: usize = CAPACITY / 10 * 9;
/// How many leaves are made and logged before they go into the pool.
const TOGETHER: usize = 512;
/// What a stored key has behind its logical part.
const ADDRESS: usize = 6;

/// Pairs in rising order, one behind the other as a leaf stores them: the
/// length of what follows in two bytes, the encoded key, and the address,
/// whose bytes are in the order of the index.
#[derive(Clone, Copy)]
pub struct Strip<'a> {
    bytes: &'a [u8],
    /// Where each begins.
    starts: &'a [u32],
}

impl<'a> Strip<'a> {
    pub fn new(bytes: &'a [u8], starts: &'a [u32]) -> Strip<'a> { Strip { bytes, starts } }

    pub fn len(&self) -> usize { self.starts.len() }
    pub fn is_empty(&self) -> bool { self.starts.is_empty() }

    /// Where the `n`th begins, or the last one ends.
    fn start(&self, n: usize) -> usize { self.starts.get(n).map_or(self.bytes.len(), |at| *at as usize) }

    fn part(&self, from: usize, to: usize) -> Result<&'a [u8], SqlError> {
        self.bytes.get(self.start(from)..self.start(to)).ok_or_else(internal)
    }

    /// The `n`th pair as a key of the tree.
    pub fn pair(&self, n: usize) -> Result<&'a [u8], SqlError> {
        self.part(n, n.saturating_add(1))?.get(2..).filter(|key| key.len() > ADDRESS).ok_or_else(internal)
    }

    /// The encoded key of the `n`th pair.
    pub fn key(&self, n: usize) -> Result<&'a [u8], SqlError> { Ok(logical(self.pair(n)?)) }

    /// How many from the `from`th on fit into so many bytes.
    fn fitting(&self, from: usize, room: usize) -> usize {
        let end = self.start(from).saturating_add(room);
        let rest = self.starts.get(from..).unwrap_or_default();
        // Each ends where the next one begins.
        let ends = rest.partition_point(|at| *at as usize <= end);
        if self.bytes.len() <= end { rest.len() } else { ends.saturating_sub(1) }
    }
}

fn logical(key: &[u8]) -> &[u8] { key.get(..key.len().saturating_sub(ADDRESS)).unwrap_or_default() }

/// The way to the last leaf.
struct Edge {
    /// The inner pages from the root down.
    inner: Vec<u32>,
    leaf: u32,
}

/// The new pages above the leaves, before anything leads to them.
struct Spine {
    root: u32,
    height: u8,
    /// The page that still misses the first new leaf, and its place there.
    parent: u32,
    slot: u16,
}

impl Btree {
    fn edge(&self, meta: &Meta) -> Result<Edge, SqlError> {
        let mut inner = Vec::new();
        let mut n = meta.root;
        for level in (1..meta.height).rev() {
            let g = self.pool.pin_read(self.rel, n)?;
            let raw = Raw::read(g.page()?)?;
            if raw.head.level != level { return Err(corrupt()); }
            let child = raw.find(None, false)?.child;
            if child == 0 || child == n { return Err(corrupt()); }
            inner.push(n);
            n = child;
        }
        Ok(Edge { inner, leaf: n })
    }

    /// Whether it never had a pair, or lost them all with its pages.
    pub fn is_empty(&self) -> Result<bool, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        let meta = self.meta()?;
        if meta.root == 0 { return Ok(true); }
        if meta.pending.is_some() || meta.height != 1 { return Ok(false); }
        let g = self.pool.pin_read(self.rel, meta.root)?;
        Ok(Raw::leaf(g.page()?)?.head.count == 0)
    }

    /// Whether this encoded key comes behind all that the index has.
    pub fn ends_before(&self, key: &[u8]) -> Result<bool, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        let meta = self.meta()?;
        if meta.root == 0 { return Ok(true); }
        if meta.pending.is_some() { return Ok(false); }
        let edge = self.edge(&meta)?;
        let g = self.pool.pin_read(self.rel, edge.leaf)?;
        let raw = Raw::leaf(g.page()?)?;
        Ok(match raw.last()? { Some(last) => logical(last) < key, None => raw.head.left == 0 })
    }

    /// Add pairs that come behind all others. False, with nothing done, if
    /// they don't, or if the last leaf is empty and those before it aren't.
    /// A key that is there already comes behind itself by its address, but
    /// not in a unique index, which has to look at it.
    pub fn extend(&self, strip: Strip<'_>, pages: &mut dyn NewPages) -> Result<bool, SqlError> {
        if strip.is_empty() { return Ok(true); }
        let (first, pair) = (strip.key(0)?, strip.pair(0)?);
        let lock = self.structure.write().map_err(|_| internal())?;
        let horizon = *lock;
        let mut meta = self.ready(horizon, &mut |r, n, op| pages.append(r, n, op))?;
        // Each split makes room for one of two reasons.
        for _ in 0..3 {
            let edge = self.edge(&meta)?;
            let mut g = self.pool.pin_write(self.rel, edge.leaf)?;
            let raw = Raw::leaf(g.page()?)?;
            if raw.head.right != 0 { return Err(corrupt()); }
            match raw.last()? {
                Some(last) if last < pair && (!self.spec.unique || logical(last) != first) => {}
                None if raw.head.left == 0 => {}
                _ => return Ok(false),
            }
            let used = raw.used();
            let mut count = strip.fitting(0, FULL.saturating_sub(used));
            if count == strip.len() {
                let data = raw.longer(count, strip.part(0, count)?)?;
                self.publish(edge.leaf, &mut g, BtreeOp::FullImage(data.clone()), data, horizon, &mut |r, n, op| pages.append(r, n, op))?;
                return Ok(true);
            }
            // The split takes the last pair of the leaf away, so that has to
            // be the first of the next one.
            while count > 0 && used.saturating_add(strip.start(count.saturating_add(1))).saturating_sub(strip.start(0)) > CAPACITY {
                count = count.saturating_sub(1);
            }
            let more = count.saturating_add(1);
            let kept = raw.head.count.saturating_add(count);
            let data = if kept == 0 || used.saturating_add(strip.part(0, more)?.len()) > CAPACITY { None }
                else { Some(raw.longer(more, strip.part(0, more)?)?) };
            let Some(data) = data else {
                drop(g);
                self.make_room(&mut meta, strip.pair(0)?, true, horizon, &mut |r, n, op| pages.append(r, n, op))?;
                continue;
            };
            let before = if count > 0 { strip.pair(count.saturating_sub(1))? } else { raw.last()?.ok_or_else(internal)? };
            let key = separator(before, strip.pair(count)?)?;
            if let Some(parent) = edge.inner.last() {
                let roomy = Raw::read(self.pool.pin_read(self.rel, *parent)?.page()?)?.used()
                    .saturating_add(key.len()).saturating_add(6) <= CAPACITY;
                if !roomy {
                    drop(g);
                    self.make_room_above(&mut meta, strip.pair(0)?, horizon, &mut |r, n, op| pages.append(r, n, op))?;
                    continue;
                }
            }
            self.publish(edge.leaf, &mut g, BtreeOp::FullImage(data.clone()), data, horizon, &mut |r, n, op| pages.append(r, n, op))?;
            drop(g);
            self.hang(&mut meta, &edge, (kept, key), (strip, count), horizon, pages)?;
            return Ok(true);
        }
        Err(internal())
    }

    /// Bring in leaves with the pairs from the `from`th on behind the last
    /// one, which keeps its first `kept` pairs. The next one is there twice
    /// until then.
    fn hang(&self, meta: &mut Meta, edge: &Edge, (kept, key): (usize, Vec<u8>), (strip, from): (Strip<'_>, usize),
        horizon: u64, pages: &mut dyn NewPages) -> Result<(), SqlError> {
        let mut cuts = vec![from];
        let mut at = from;
        while at < strip.len() {
            at = at.saturating_add(strip.fitting(at, FULL).max(1));
            cuts.push(at);
        }
        let count = u32::try_from(cuts.len().saturating_sub(1)).map_err(|_| internal())?;
        let first = self.pool.files().extend_by(self.rel, count)?;
        let end = first.checked_add(count).ok_or_else(internal)?;
        let mut leaves = Vec::with_capacity(cuts.len());
        let mut more = Vec::with_capacity(cuts.len());
        let mut left = edge.leaf;
        for (block, ends) in (first..end).zip(cuts.windows(2)) {
            let [from, to] = ends else { return Err(internal()); };
            let next = block.saturating_add(1);
            let right = if next < end { next } else { 0 };
            leaves.push(Leaf::stored(block, (left, right), to.saturating_sub(*from), strip.part(*from, *to)?));
            if block != first {
                let before = strip.pair(from.saturating_sub(1))?;
                more.push(Item { key: separator(before, strip.pair(*from)?)?, child: block });
            }
            left = block;
        }
        for some in leaves.chunks(TOGETHER) {
            let made = pages.leaves(self.rel, some)?;
            if made.len() != some.len() { return Err(internal()); }
            for ((mut image, lsn), leaf) in made.into_iter().zip(some) {
                if lsn <= horizon { return Err(SqlError::new("XX000", "WAL position did not advance".to_string())); }
                page::set_lsn(&mut image, lsn);
                self.pool.put_new(self.rel, leaf.block(), image)?;
            }
        }
        let mut append = |r: u32, n: u32, op: &BtreeOp| pages.append(r, n, op);
        let spine = self.spine(meta, edge, key.len().saturating_add(6), more, horizon, &mut append)?;
        meta.root = spine.root;
        meta.height = spine.height;
        meta.pending = Some(Plan::Split(Split {
            left: edge.leaf, right: first, next: 0, parent: spine.parent, slot: spine.slot,
            keep: u16::try_from(kept).map_err(|_| internal())?, separator: key,
        }));
        meta.lsn = self.write(0, BtreeOp::BeginSplit(meta.image()?), horizon, &mut append)?;
        self.complete(meta, horizon, &mut append)?;
        // A crash in here loses these blocks until the index is rebuilt.
        for block in &edge.inner {
            self.write(*block, BtreeOp::FullImage(node::free_page(meta.free)?), horizon, &mut append)?;
            meta.free = *block;
        }
        if !edge.inner.is_empty() { meta.lsn = self.write(0, BtreeOp::SetFree { free: meta.free }, horizon, &mut append)?; }
        Ok(())
    }

    /// New pages in place of those that lead to the last leaf, and what else
    /// it takes for `more` leaves behind it. The lowest keeps `room` for the
    /// one that is still missing.
    fn spine(&self, meta: &mut Meta, edge: &Edge, room: usize, more: Vec<Item>, horizon: u64, append: &mut crate::Append<'_>)
        -> Result<Spine, SqlError> {
        let mut old = edge.inner.iter().rev();
        // The page below that has a new place, or the last leaf.
        let mut below = edge.leaf;
        let mut up = more;
        let mut lowest = None;
        let mut level = 1u8;
        loop {
            if level >= MAX_HEIGHT { return Err(SqlError::new("54000", "btree height limit exceeded".to_string())); }
            let mut node = match old.next() { Some(block) => self.read(meta, *block)?, None => Node::empty(level, below) };
            if node.level != level { return Err(corrupt()); }
            match node.items.last_mut() { Some(last) => last.child = below, None => node.first = below }
            let slot = node.items.len();
            let mut used = node.used().saturating_add(if level == 1 { room } else { 0 });
            let mut nodes = Vec::new();
            let mut above = Vec::new();
            for item in std::mem::take(&mut up) {
                if used.saturating_add(item.size()) > FULL {
                    nodes.push(std::mem::replace(&mut node, Node::empty(level, item.child)));
                    above.push(item.key);
                    used = 0;
                } else {
                    used = used.saturating_add(item.size());
                    node.items.push(item);
                }
            }
            nodes.push(node);
            let mut blocks = Vec::with_capacity(nodes.len());
            for node in &nodes {
                let block = self.take(meta, horizon, append)?;
                self.write(block, BtreeOp::InitInner(node.image()?), horizon, append)?;
                blocks.push(block);
            }
            below = *blocks.first().ok_or_else(internal)?;
            let (parent, slot) = *lowest.get_or_insert((below, u16::try_from(slot).map_err(|_| internal())?));
            for (key, child) in above.into_iter().zip(blocks.into_iter().skip(1)) { up.push(Item { key, child }); }
            level = level.saturating_add(1);
            if up.is_empty() && level >= meta.height { return Ok(Spine { root: below, height: level, parent, slot }); }
        }
    }
}
