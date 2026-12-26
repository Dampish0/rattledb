//! Write a new tree from the leaves up. Publish the metapage last.

use storage::{page, Page};
use types::{SqlError, Value};
use crate::{internal, invalid, key, node, BtreeOp, Btree, NewPair, Tid};
use crate::node::{separator, Item, Node, CAPACITY, MAX_HEIGHT};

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
    pairs: &'a [(&'a [u8], Tid)],
}

impl Leaf<'_> {
    pub fn block(&self) -> u32 { self.block }

    /// The page. Needs nothing but the pairs, so any thread can make it.
    pub fn page(&self) -> Result<Box<Page>, SqlError> { node::leaf(self.left, self.right, self.pairs) }

    fn edge(&self) -> Result<Edge, SqlError> {
        let end = |pair: Option<&(&[u8], Tid)>| pair.map(|(k, tid)| key::physical(k.to_vec(), *tid)).unwrap_or_default();
        Ok(Edge { block: self.block, low: end(self.pairs.first()), high: end(self.pairs.last()) })
    }
}

/// Logs the pages of a tree that is built from the leaves up.
pub trait NewPages {
    /// Like `Append`, for the pages above the leaves.
    fn append(&mut self, rel: u32, n: u32, op: &BtreeOp) -> Result<u64, SqlError>;

    /// Makes the leaves, logs each as an `InitLeaf` in their order, and
    /// returns the pages with the ends of their records.
    fn leaves(&mut self, rel: u32, leaves: &[Leaf<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError>;
}

/// Where a leaf ends among the pairs that wait to be written.
struct Cut {
    block: u32,
    left: u32,
    right: u32,
    end: usize,
}

impl Btree {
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

    /// Whether no pair has been added since the index was made.
    pub fn is_new(&self) -> Result<bool, SqlError> {
        let meta = self.meta()?;
        Ok(meta.root == 0 || meta.height == 1 && meta.pending.is_none() && self.read(&meta, meta.root)?.items.is_empty())
    }

    /// Fill an index that `is_new` with pairs in rising order. Each page is
    /// written once, and none can be reached before the last.
    pub fn fill(&self, pairs: &[NewPair], pages: &mut dyn NewPages) -> Result<(), SqlError> {
        let mut all = Vec::with_capacity(pairs.len());
        for p in pairs {
            let (key, tid) = p.parts()?;
            all.push((key, tid, p.alone()));
        }
        self.load(all.into_iter(), None, pages)
    }

    fn load<'a, I>(&self, entries: I, fillfactor: Option<u8>, pages: &mut dyn NewPages) -> Result<(), SqlError>
    where I: Iterator<Item = (&'a [u8], Tid, bool)> {
        let factor = fillfactor.unwrap_or(90);
        if factor < 10 || factor > 100 {
            return Err(invalid("btree fillfactor must be between 10 and 100"));
        }
        let lock = self.structure.write().map_err(|_| internal())?;
        let mut meta = self.meta()?;
        if meta.root != 0 && (meta.height != 1 || meta.pending.is_some()
            || !self.read(&meta, meta.root)?.items.is_empty()) {
            return Err(invalid("bulk build requires an empty index"));
        }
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
                    self.store_leaves(&pairs, &cuts, *lock, pages, &mut level)?;
                    pairs.clear();
                    cuts.clear();
                }
            }
            used = used.saturating_add(size);
            pairs.push((k, tid));
        }
        cuts.push(Cut { block, left, right: 0, end: pairs.len() });
        self.store_leaves(&pairs, &cuts, *lock, pages, &mut level)?;
        meta.height = 1;
        let mut append = |r: u32, n: u32, op: &BtreeOp| pages.append(r, n, op);
        while level.len() > 1 {
            if meta.height >= MAX_HEIGHT {
                return Err(SqlError::new("54000", "btree height limit exceeded".to_string()));
            }
            level = self.parents(level, meta.height, *lock, &mut append)?;
            meta.height += 1;
        }
        meta.root = level.first().ok_or_else(internal)?.block;
        self.write(0, BtreeOp::InitMeta(meta.image()?), *lock, &mut append)?;
        Ok(())
    }

    /// Log the leaves that `cuts` makes of `pairs`, then put them into the pool.
    fn store_leaves(&self, pairs: &[(&[u8], Tid)], cuts: &[Cut], horizon: u64, pages: &mut dyn NewPages, level: &mut Vec<Edge>)
        -> Result<(), SqlError> {
        let mut leaves = Vec::with_capacity(cuts.len());
        let mut from = 0;
        for cut in cuts {
            leaves.push(Leaf { block: cut.block, left: cut.left, right: cut.right, pairs: pairs.get(from..cut.end).ok_or_else(internal)? });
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
