//! A run of neighbouring leaves, copied for another thread to take apart. One
//! that wants every pair of a large index gets them so, some leaves at a time,
//! and others may change the tree between two of these copies: each says from
//! which key to which it reaches, and the next begins at that key.

use std::sync::Arc;
use storage::Copied;
use types::SqlError;
use crate::{corrupt, key, Btree, Tid};
use crate::node::Meta;

/// Leaves with all pairs from the key `low` up to `high`, or up to the end of
/// the index.
pub struct Part {
    tree: Arc<Btree>,
    meta: Meta,
    low: Vec<u8>,
    high: Option<Vec<u8>>,
    leaves: Vec<Copied>,
}

impl Part {
    /// Copy up to `most` leaves, beginning with the one where the stored key
    /// `low` belongs; the empty key is the start of the index. None if the
    /// index has no pages yet. The caller holds the store writer reservation.
    pub fn read(tree: &Arc<Btree>, low: Vec<u8>, most: usize) -> Result<Option<Part>, SqlError> {
        let meta = tree.meta()?;
        if meta.root == 0 { return Ok(None); }
        let mut at = meta.root;
        let mut high: Option<Vec<u8>> = None;
        let mut order = vec![at];
        for level in (1..meta.height).rev() {
            let node = tree.read(&meta, at)?;
            if node.level != level { return Err(corrupt()); }
            let from = node.items.iter().take_while(|i| i.key.as_slice() <= low.as_slice()).count();
            // The parents of the leaves name them in order.
            let count = if level == 1 { node.items.len().saturating_add(1).saturating_sub(from).min(most.max(1)) } else { 1 };
            order.clear();
            for slot in from..from.saturating_add(count) {
                let child = node.child(slot)?;
                if child == 0 || child == at { return Err(corrupt()); }
                order.push(child);
            }
            // What is left of an item is below its key.
            if let Some(item) = node.items.get(from.saturating_add(count).saturating_sub(1)) { high = Some(item.key.clone()); }
            at = *order.first().ok_or_else(corrupt)?;
        }
        let mut leaves = Vec::new();
        let mut rest = order.as_slice();
        while let Some(first) = rest.first() {
            let mut count = 0u32;
            for n in rest {
                if first.checked_add(count) != Some(*n) { break; }
                count = count.saturating_add(1);
            }
            leaves.push(tree.pool.copied(tree.rel, *first, count)?);
            // At least the first one is part of the run.
            rest = rest.get(count.max(1) as usize..).ok_or_else(corrupt)?;
        }
        Ok(Some(Part { tree: tree.clone(), meta, low, high, leaves }))
    }

    /// Where the next part begins. None if this is the last one.
    pub fn next(&self) -> Option<Vec<u8>> {
        self.high.clone()
    }

    /// How many bytes the leaves take.
    pub fn size(&self) -> usize {
        self.leaves.iter().map(|l| l.size()).sum()
    }

    /// Visit the pairs in index order.
    pub fn pairs<F>(&self, mut visit: F) -> Result<(), SqlError>
    where F: FnMut(&[u8], Tid) -> Result<(), SqlError> {
        // The leaf before, and the one that it names as the next.
        let mut before: Option<(u32, u32)> = None;
        for run in &self.leaves {
            run.each(true, |n, page| {
                let leaf = self.tree.leaf(&self.meta, n, page)?;
                if before.map_or(false, |(last, next)| next != n || leaf.left != last) { return Err(corrupt()); }
                before = Some((n, leaf.right));
                for slot in leaf.below(&self.low)?..leaf.len() {
                    let key = leaf.key(slot)?;
                    if self.high.as_ref().map_or(false, |high| key >= high.as_slice()) { return Err(corrupt()); }
                    let (key, tid) = key::unpack(key)?;
                    visit(key, tid)?;
                }
                Ok(())
            })?;
        }
        // The last leaf of the index has none behind it.
        if self.high.is_none() && before.map_or(true, |(_, next)| next != 0) { return Err(corrupt()); }
        Ok(())
    }
}
