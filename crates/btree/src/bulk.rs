//! Write a new tree from the leaves up. Publish the metapage last.

use storage::{page, Page};
use types::{SqlError, Value};
use crate::{internal, invalid, key, node, BtreeOp, Btree, NewPair, Tid};
use crate::raw::Raw;
use crate::node::{separator, Item, Meta, Node, CAPACITY, MAX_HEIGHT};

/// How many leaves are made and logged before they go into the pool.
const TOGETHER: usize = 512;

/// Extreme physical keys suffice to compute shortest separators at every level.
struct Edge {
    block: u32,
    low: Vec<u8>,
    high: Vec<u8>,
}

/// A leaf of a new tree that is still to be made.
pub struct Leaf<'a> {
    block: u32,
    left: u32,
    right: u32,
    body: Body<'a>,
}

/// What a new leaf gets.
enum Body<'a> {
    Pairs(&'a [(&'a [u8], Tid)]),
    /// So many pairs, as it stores them.
    Stored(usize, &'a [u8]),
}

impl<'a> Leaf<'a> {
    /// One with these pairs, between the leaves `left` and `right`.
    pub fn of(block: u32, (left, right): (u32, u32), pairs: &'a [(&'a [u8], Tid)]) -> Leaf<'a> {
        Leaf { block, left, right, body: Body::Pairs(pairs) }
    }

    pub(crate) fn stored(block: u32, (left, right): (u32, u32), count: usize, entries: &'a [u8]) -> Leaf<'a> {
        Leaf { block, left, right, body: Body::Stored(count, entries) }
    }
}

impl Leaf<'_> {
    pub fn block(&self) -> u32 { self.block }

    /// The page. Needs nothing but the pairs, so any thread can make it.
    pub fn page(&self) -> Result<Box<Page>, SqlError> {
        match self.body {
            Body::Pairs(pairs) => node::leaf(self.left, self.right, pairs),
            Body::Stored(count, entries) => node::stored(self.left, self.right, count, entries),
        }
    }

    /// The same with what a tree has to know of it.
    pub fn made(&self) -> Result<Made, SqlError> { Ok(Made { edge: self.edge()?, page: self.page()? }) }

    /// Whether this is the page.
    pub fn is(&self, page: &Page) -> bool {
        let Body::Pairs(pairs) = self.body else { return false; };
        Raw::leaf(page).map_or(false, |raw| raw.holds(self.left, self.right, pairs))
    }

    fn edge(&self) -> Result<Edge, SqlError> {
        let Body::Pairs(pairs) = self.body else { return Err(internal()); };
        let end = |pair: Option<&(&[u8], Tid)>| pair.map(|(k, tid)| key::physical(k.to_vec(), *tid)).unwrap_or_default();
        Ok(Edge { block: self.block, low: end(pairs.first()), high: end(pairs.last()) })
    }
}

/// Logs the pages of a tree that is built from the leaves up.
pub trait NewPages {
    /// Like `Append`, for the pages above the leaves.
    fn append(&mut self, rel: u32, n: u32, op: &BtreeOp) -> Result<u64, SqlError>;

    /// Makes the leaves, logs each as an `InitLeaf` in their order, and
    /// returns the pages with the ends of their records.
    fn leaves(&mut self, rel: u32, leaves: &[Leaf<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError>;

    /// Logs the next leaf of those that `refill` gets, which has this block.
    /// Returns where its record ends.
    fn made(&mut self, _rel: u32, _block: u32) -> Result<u64, SqlError> { Err(internal()) }
}

/// A leaf that `outline` gave and its page, which `refill` puts into a tree.
pub struct Made {
    edge: Edge,
    page: Box<Page>,
}

impl Made {
    pub fn block(&self) -> u32 { self.edge.block }

    pub fn page(&self) -> &Page { &self.page }

    pub fn into_page(self) -> Box<Page> { self.page }
}

/// A leaf of a new tree that was made elsewhere and is in the log.
pub struct Laid<'a> {
    pub block: u32,
    /// The next leaf, or 0.
    pub right: u32,
    /// Its first and its last pair. None if it is empty, and so the only one.
    pub ends: Option<((&'a [u8], Tid), (&'a [u8], Tid))>,
    /// Without the end of its record, which follows.
    pub page: &'a Page,
    pub end: u64,
}

/// Gives a new tree leaves whose pairs only the giver has.
pub trait MadeLeaves: NewPages {
    /// Logs some more leaves of the file and gives each to `put`. They have
    /// the blocks from 1 on, in their order. False if there were none left.
    fn next(&mut self, rel: u32, put: &mut dyn FnMut(&Laid<'_>) -> Result<(), SqlError>) -> Result<bool, SqlError>;
}

/// Says where a leaf ends, as `build` divides pairs that it gets in order.
#[derive(Default)]
pub struct Filling { used: usize }

impl Filling {
    /// How many of the next `count` pairs, whose keys all have `len` bytes,
    /// still go into the leaf. Those it takes. It takes one if it is empty.
    pub fn take(&mut self, len: usize, count: usize) -> usize {
        // The address and the length take eight bytes.
        let size = len.saturating_add(8);
        let room = (CAPACITY * 90 / 100).saturating_sub(self.used) / size;
        let some = count.min(if self.used == 0 { room.max(1) } else { room });
        self.used = self.used.saturating_add(some.saturating_mul(size));
        some
    }
}

/// Where a leaf ends among the pairs that wait to be written.
struct Cut {
    block: u32,
    left: u32,
    right: u32,
    end: usize,
}

/// Whether pairs rise and none has a key that another one may not have.
pub fn distinct(pairs: &[NewPair]) -> Result<bool, SqlError> {
    let mut last: Option<&NewPair> = None;
    for p in pairs {
        if let Some(l) = last {
            if l.bytes() >= p.bytes() { return Ok(false); }
            if (l.alone() || p.alone()) && l.parts()?.0 == p.parts()?.0 { return Ok(false); }
        }
        last = Some(p);
    }
    Ok(true)
}

/// The pairs of a small tree and many new `distinct` ones as one list. None
/// if a pair is in both or a key is there twice that must not be.
pub fn merged<'a>(old: &'a [NewPair], new: &'a [NewPair]) -> Result<Option<Vec<(&'a [u8], Tid)>>, SqlError> {
    let mut all: Vec<(&[u8], Tid)> = Vec::with_capacity(old.len().saturating_add(new.len()));
    let mut rest = new;
    for o in old {
        let (before, behind) = rest.split_at_checked(rest.partition_point(|p| p.bytes() < o.bytes())).ok_or_else(internal)?;
        for p in before { all.push(p.parts()?); }
        rest = behind;
        // Equal keys are side by side.
        let pair = o.parts()?;
        for p in [before.last(), behind.first()].into_iter().flatten() {
            if p.bytes() == o.bytes() || p.alone() && p.parts()?.0 == pair.0 { return Ok(None); }
        }
        all.push(pair);
    }
    for p in rest { all.push(p.parts()?); }
    Ok(Some(all))
}

/// The leaves that `fill` makes of these pairs if it gets the blocks from
/// `first` on.
pub fn outline<'a>(pairs: &'a [(&'a [u8], Tid)], first: u32) -> Vec<Leaf<'a>> {
    let target = CAPACITY * 90 / 100;
    let mut leaves = Vec::new();
    let (mut block, mut left) = (first, 0);
    let (mut from, mut used) = (0usize, 0usize);
    for (n, (k, _)) in pairs.iter().enumerate() {
        let size = k.len().saturating_add(8);
        if used > 0 && used.saturating_add(size) > target {
            let right = block.saturating_add(1);
            leaves.push(Leaf::of(block, (left, right), pairs.get(from..n).unwrap_or_default()));
            (left, block) = (block, right);
            (from, used) = (n, 0);
        }
        used = used.saturating_add(size);
    }
    leaves.push(Leaf::of(block, (left, 0), pairs.get(from..).unwrap_or_default()));
    leaves
}

impl Btree {
    /// The first block that `fill` would take and the pairs that are there
    /// already. None if there are more than `most` of them, or more levels
    /// than two, or free pages, which only `insert_run` uses.
    pub fn room_to_fill(&self, most: usize) -> Result<Option<(u32, Vec<NewPair>)>, SqlError> {
        let first = self.pool.files().num_pages(self.rel)?.max(1);
        Ok(self.contents(&self.meta()?, most)?.map(|(old, _)| (first, old)))
    }

    /// All pairs of a small tree, in order, and its blocks.
    fn contents(&self, meta: &Meta, most: usize) -> Result<Option<(Vec<NewPair>, Vec<u32>)>, SqlError> {
        if meta.height > 2 || meta.pending.is_some() || meta.free != 0 { return Ok(None); }
        let mut pairs = Vec::new();
        let mut blocks = Vec::new();
        if meta.root == 0 { return Ok(Some((pairs, blocks))); }
        blocks.push(meta.root);
        let mut leaves = vec![meta.root];
        if meta.height == 2 {
            let root = self.read(meta, meta.root)?;
            leaves.clear();
            for slot in 0..=root.items.len() { leaves.push(root.child(slot)?); }
            blocks.extend(leaves.iter().copied());
        }
        for block in leaves {
            let leaf = self.read(meta, block)?;
            if leaf.level != 0 { return Err(crate::corrupt()); }
            for item in leaf.items { pairs.push(NewPair::stored(item.key)); }
            if pairs.len() > most { return Ok(None); }
        }
        Ok(Some((pairs, blocks)))
    }

    /// Build an empty index from entries sorted by encoded key then TID.
    /// The leaf fillfactor defaults to 90. Inner pages use a 70% target.
    pub fn bulk_build(&self, entries: &[(Vec<Value>, Tid)], fillfactor: Option<u8>,
        pages: &mut dyn NewPages) -> Result<(), SqlError> {
        let mut encoded = Vec::with_capacity(entries.len());
        for (values, tid) in entries {
            // Only a key without NULL can clash with another.
            encoded.push((self.spec.key(values)?, *tid, !values.iter().any(|v| v.is_null())));
        }
        self.load(encoded.iter().map(|(k, tid, alone)| (k.as_slice(), *tid, *alone)), fillfactor, pages)
    }

    /// The same from keys as `range` gives them, for a rewrite that moves
    /// the rows of an index that exists, or for a new one whose keys the
    /// caller has compared. So equal keys are accepted.
    pub fn rebuild<'a, I>(&self, entries: I, pages: &mut dyn NewPages) -> Result<(), SqlError>
    where I: Iterator<Item = (&'a [u8], Tid)> {
        self.load(entries.map(|(key, tid)| (key, tid, false)), None, pages)
    }

    /// Add `distinct` pairs to an index that has `room_to_fill` for
    /// `most`: a new tree takes the place of the old one, whose blocks become
    /// free. Each page is written once, and none can be reached before the
    /// last. False if a pair can't be added; then nothing has changed.
    pub fn fill(&self, pairs: &[NewPair], most: usize, pages: &mut dyn NewPages) -> Result<bool, SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let Some((old, blocks)) = self.contents(&self.meta()?, most)? else {
            return Err(invalid("the index has too many entries to be filled"));
        };
        let Some(all) = merged(&old, pairs)? else { return Ok(false); };
        self.build(*lock, all.into_iter().map(|(k, tid)| (k, tid, false)), None, pages)?;
        self.give_up(&blocks, *lock, pages)?;
        Ok(true)
    }

    /// `fill` with the leaves that `outline` gave for what `room_to_fill` said,
    /// the first block and the pairs that were there, `merged` with the new
    /// ones. Whoever holds the tree then has only the pages to log. False, with
    /// nothing changed, if the tree isn't the same any more.
    pub fn refill(&self, first: u32, there: &[NewPair], leaves: &mut Vec<Made>, pages: &mut dyn NewPages) -> Result<bool, SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let meta = self.meta()?;
        if leaves.is_empty() || self.pool.files().num_pages(self.rel)?.max(1) != first { return Ok(false); }
        let Some((old, blocks)) = self.contents(&meta, there.len())? else { return Ok(false); };
        if old.len() != there.len() || old.iter().zip(there).any(|(a, b)| a.bytes() != b.bytes()) { return Ok(false); }
        self.reserve_meta()?;
        let mut level: Vec<Edge> = Vec::with_capacity(leaves.len());
        for Made { edge, mut page } in leaves.drain(..) {
            if self.allocate()? != edge.block { return Err(internal()); }
            if level.last().map_or(false, |last| last.high >= edge.low) {
                return Err(invalid("bulk input must be strictly sorted by key and TID"));
            }
            let end = pages.made(self.rel, edge.block)?;
            if end <= *lock { return Err(SqlError::new("XX000", "WAL position did not advance".to_string())); }
            page::set_lsn(&mut page, end);
            self.pool.put_new(self.rel, edge.block, page)?;
            level.push(edge);
        }
        self.crown(level, meta, *lock, &mut |r: u32, n: u32, op: &BtreeOp| pages.append(r, n, op))?;
        self.give_up(&blocks, *lock, pages)?;
        Ok(true)
    }

    /// Make the blocks of the former tree free. A crash in here loses them
    /// until the index is rebuilt.
    fn give_up(&self, blocks: &[u32], horizon: u64, pages: &mut dyn NewPages) -> Result<(), SqlError> {
        let mut free = 0;
        let mut append = |r: u32, n: u32, op: &BtreeOp| pages.append(r, n, op);
        for block in blocks {
            self.write(*block, BtreeOp::FullImage(node::free_page(free)?), horizon, &mut append)?;
            free = *block;
        }
        if !blocks.is_empty() { self.write(0, BtreeOp::SetFree { free }, horizon, &mut append)?; }
        Ok(())
    }

    /// Give a tree that never had a page the leaves that `pages` makes. They
    /// are the ones that `rebuild` would make of the same pairs.
    pub fn raise(&self, pages: &mut dyn MadeLeaves) -> Result<(), SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let meta = self.meta()?;
        if meta.root != 0 || meta.free != 0 || meta.pending.is_some() { return Err(invalid("bulk build requires an empty index")); }
        self.reserve_meta()?;
        let mut level: Vec<Edge> = Vec::new();
        let mut block = self.allocate()?;
        let mut put = |leaf: &Laid<'_>| {
            if leaf.block != block || block == 0 { return Err(internal()); }
            if leaf.end <= *lock { return Err(SqlError::new("XX000", "WAL position did not advance".to_string())); }
            let side = |(k, tid): (&[u8], Tid)| key::physical(k.to_vec(), tid);
            let (low, high) = leaf.ends.map(|(a, b)| (side(a), side(b))).unwrap_or_default();
            if level.last().map_or(false, |last| last.high >= low) {
                return Err(invalid("bulk input must be strictly sorted by key and TID"));
            }
            self.pool.put_logged(self.rel, leaf.block, leaf.page, leaf.end)?;
            level.push(Edge { block: leaf.block, low, high });
            // None comes behind one without a neighbour.
            block = if leaf.right == 0 { 0 } else { self.allocate()? };
            if block == leaf.right { Ok(()) } else { Err(internal()) }
        };
        while pages.next(self.rel, &mut put)? {}
        if block != 0 { return Err(internal()); }
        self.crown(level, meta, *lock, &mut |r: u32, n: u32, op: &BtreeOp| pages.append(r, n, op))
    }

    fn load<'a, I>(&self, entries: I, fillfactor: Option<u8>, pages: &mut dyn NewPages) -> Result<(), SqlError>
    where I: Iterator<Item = (&'a [u8], Tid, bool)> {
        let factor = fillfactor.unwrap_or(90);
        if factor < 10 || factor > 100 {
            return Err(invalid("btree fillfactor must be between 10 and 100"));
        }
        let lock = self.structure.write().map_err(|_| internal())?;
        let meta = self.meta()?;
        if meta.root != 0 && (meta.height != 1 || meta.pending.is_some()
            || !self.read(&meta, meta.root)?.items.is_empty()) {
            return Err(invalid("bulk build requires an empty index"));
        }
        self.build(*lock, entries, fillfactor, pages)
    }

    /// Write a tree of these entries in place of what there is.
    fn build<'a, I>(&self, horizon: u64, entries: I, fillfactor: Option<u8>, pages: &mut dyn NewPages) -> Result<(), SqlError>
    where I: Iterator<Item = (&'a [u8], Tid, bool)> {
        let factor = fillfactor.unwrap_or(90);
        let meta = self.meta()?;
        self.reserve_meta()?;
        let target = CAPACITY * factor as usize / 100;
        let mut level = Vec::new();
        let mut block = self.allocate()?;
        let mut left = 0;
        let mut used = 0usize;
        let mut pairs: Vec<(&[u8], Tid)> = Vec::new();
        let mut cuts: Vec<Cut> = Vec::new();
        for (k, tid, alone) in entries {
            // The last pair is there unless its leaf has just been stored.
            if let Some((before, _)) = pairs.last() {
                if self.spec.unique && alone && *before == k {
                    return Err(SqlError::new("23505", format!(
                        "could not create unique index \"{}\"", self.spec.name)));
                }
            }
            // The address and the length take eight bytes.
            let size = k.len().saturating_add(8);
            if used > 0 && used.saturating_add(size) > target {
                if pairs.last().map_or(false, |last| *last >= (k, tid)) {
                    return Err(invalid("bulk input must be strictly sorted by key and TID"));
                }
                let next = self.allocate()?;
                cuts.push(Cut { block, left, right: next, end: pairs.len() });
                left = block;
                block = next;
                used = 0;
                if cuts.len() >= TOGETHER {
                    self.store_leaves(&pairs, &cuts, horizon, pages, &mut level)?;
                    pairs.clear();
                    cuts.clear();
                }
            }
            used = used.saturating_add(size);
            pairs.push((k, tid));
        }
        cuts.push(Cut { block, left, right: 0, end: pairs.len() });
        self.store_leaves(&pairs, &cuts, horizon, pages, &mut level)?;
        self.crown(level, meta, horizon, &mut |r: u32, n: u32, op: &BtreeOp| pages.append(r, n, op))
    }

    /// Write the levels above these leaves, and last where the root is.
    fn crown(&self, mut level: Vec<Edge>, mut meta: Meta, horizon: u64, append: &mut crate::Append<'_>) -> Result<(), SqlError> {
        meta.height = 1;
        while level.len() > 1 {
            if meta.height >= MAX_HEIGHT {
                return Err(SqlError::new("54000", "btree height limit exceeded".to_string()));
            }
            level = self.parents(level, meta.height, horizon, append)?;
            meta.height += 1;
        }
        meta.root = level.first().ok_or_else(internal)?.block;
        self.write(0, BtreeOp::InitMeta(meta.image()?), horizon, append)?;
        Ok(())
    }

    /// Log the leaves that `cuts` makes of `pairs`, then put them into the pool.
    fn store_leaves(&self, pairs: &[(&[u8], Tid)], cuts: &[Cut], horizon: u64, pages: &mut dyn NewPages, level: &mut Vec<Edge>)
        -> Result<(), SqlError> {
        let mut leaves = Vec::with_capacity(cuts.len());
        let mut from = 0;
        for cut in cuts {
            leaves.push(Leaf::of(cut.block, (cut.left, cut.right), pairs.get(from..cut.end).ok_or_else(internal)?));
            from = cut.end;
        }
        let made = pages.leaves(self.rel, &leaves)?;
        if made.len() != leaves.len() { return Err(internal()); }
        for ((mut image, lsn), leaf) in made.into_iter().zip(&leaves) {
            if lsn <= horizon { return Err(SqlError::new("XX000", "WAL position did not advance".to_string())); }
            page::set_lsn(&mut image, lsn);
            self.pool.put_new(self.rel, leaf.block, image)?;
            level.push(leaf.edge()?);
        }
        Ok(())
    }

    fn parents(&self, children: Vec<Edge>, level: u8, horizon: u64, append: &mut crate::Append<'_>)
        -> Result<Vec<Edge>, SqlError> {
        let mut parents = Vec::new();
        let mut iter = children.into_iter();
        let mut edge = iter.next().ok_or_else(internal)?;
        let mut node = Node::empty(level, edge.block);
        let mut used = 0;
        for child in iter {
            let item = Item { key: separator(&edge.high, &child.low)?, child: child.block };
            if used + item.size() > CAPACITY * 70 / 100 {
                edge.block = self.allocate()?;
                self.write(edge.block, BtreeOp::InitInner(node.image()?), horizon, append)?;
                parents.push(edge);
                edge = child;
                node = Node::empty(level, edge.block);
                used = 0;
            } else {
                used += item.size();
                node.items.push(item);
                edge.high = child.high;
            }
        }
        edge.block = self.allocate()?;
        self.write(edge.block, BtreeOp::InitInner(node.image()?), horizon, append)?;
        parents.push(edge);
        Ok(parents)
    }
}
