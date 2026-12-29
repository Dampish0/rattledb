//! The leaves of an index that gets all its pairs at once.
//!
//! The keys lie in the parts of an image's leaves ([`Keys`]). Where each leaf
//! of the tree ends is found by one pass over their lengths. Then any thread
//! can make any leaf, before anybody has a lock. The tree logs them in their
//! order and takes them as they are.
use crate::{corrupt, images};
use crate::images::{Making, Target};
use crate::index::Building;
use crate::leaves::Keys;
use crate::run::build;
use btree::{BtreeOp, Filling, Laid, Leaf, MadeLeaves, NewPages, LEAF};
use std::collections::VecDeque;
use storage::Page;
use types::SqlError;
use wal::PageFrame;

/// How many leaves are made and logged before the caller is asked whether to
/// go on, and before they are given to the pool.
const TOGETHER: usize = 512;
/// How many are logged before the log goes to its file. So its buffer stays
/// small and is used again.
const WRITTEN: usize = 100;

/// A leaf that is still to be made: its block, its neighbours, and its pairs,
/// which start at one of a part and go on in the next parts.
#[derive(Clone, Copy)]
pub(crate) struct Stretch {
    block: u32,
    left: u32,
    right: u32,
    part: usize,
    at: usize,
    count: usize,
}

/// The leaves of a tree of these pairs that has the blocks from the second on,
/// as the first one has what the tree knows about itself. They are what
/// `btree::outline` gives.
fn outlined(keys: &Keys) -> Vec<Stretch> {
    let mut leaves = Vec::new();
    let mut filling = Filling::default();
    let mut now = Stretch { block: 1, left: 0, right: 0, part: 0, at: 0, count: 0 };
    for (part, items) in keys.lengths().enumerate() {
        let size = items.len();
        let mut at = 0usize;
        while at < size {
            let (len, run) = items.run(at);
            let more = filling.take(len, run);
            now.count = now.count.saturating_add(more);
            at = at.saturating_add(more);
            if more == run { continue; }
            // There is another pair, and it needs another leaf.
            let next = now.block.saturating_add(1);
            now.right = next;
            leaves.push(now);
            now = Stretch { block: next, left: now.block, right: 0, part, at, count: 0 };
            filling = Filling::default();
        }
    }
    leaves.push(now);
    leaves
}

/// Made leaves of a tree that is still to be filled, in their order, each with
/// its block: the records of their pages, which have the pages in them.
pub(crate) type Leaves = VecDeque<(u32, Made)>;

type Made = Result<PageFrame, SqlError>;

struct Job<'a> { keys: &'a Keys, leaf: Stretch }

fn make(to: Target, job: &Job<'_>) -> Made {
    let Stretch { block, left, right, part, at, count } = job.leaf;
    let pairs = job.keys.stretch(part, at, count);
    let page = Leaf::of(block, (left, right), &pairs).page()?;
    to.frame(block, LEAF, &page)
}

fn made(with: Making, file: u32, keys: &Keys, leaves: &[Stretch]) -> Vec<Made> {
    let jobs: Vec<Job<'_>> = leaves.iter().map(|&leaf| Job { keys, leaf }).collect();
    build(with, file, &jobs, make)
}

/// All leaves of an index in the new file `file`, made beforehand.
pub(crate) fn ready(with: Making, file: u32, keys: &Keys) -> Leaves {
    let leaves = outlined(keys);
    leaves.iter().map(|l| l.block).zip(made(with, file, keys, &leaves)).collect()
}

/// Gives a new tree its leaves: those that are ready, and others made here.
pub(crate) struct Rising<'a> {
    building: Building<'a>,
    keys: &'a Keys,
    ready: Leaves,
    left: std::vec::IntoIter<Stretch>,
}

impl<'a> Rising<'a> {
    pub(crate) fn new(keys: &'a Keys, ready: Leaves, building: Building<'a>) -> Rising<'a> {
        Rising { building, keys, ready, left: outlined(keys).into_iter() }
    }
}

impl NewPages for Rising<'_> {
    fn append(&mut self, rel: u32, n: u32, op: &BtreeOp) -> Result<u64, SqlError> { self.building.append(rel, n, op) }

    fn leaves(&mut self, rel: u32, leaves: &[Leaf<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError> { self.building.leaves(rel, leaves) }
}

impl MadeLeaves for Rising<'_> {
    fn next(&mut self, rel: u32, put: &mut dyn FnMut(&Laid<'_>) -> Result<(), SqlError>) -> Result<bool, SqlError> {
        (self.building.check)()?;
        let some: Vec<Stretch> = self.left.by_ref().take(TOGETHER).collect();
        let mut all = Vec::with_capacity(some.len());
        for leaf in &some {
            if self.ready.front().map_or(true, |(block, _)| *block != leaf.block) { break; }
            all.extend(self.ready.pop_front().map(|(_, made)| made));
        }
        all.extend(made(self.building.db.making(self.building.helpers), rel, self.keys, some.get(all.len()..).unwrap_or_default()));
        let mut room = Vec::new();
        for (n, (leaf, made)) in some.iter().zip(all).enumerate() {
            let frame = made?;
            let page = images::page(&frame, &mut room)?;
            let ends = self.keys.ends(leaf.part, leaf.at, leaf.count);
            // Only a tree without pairs has a leaf without them.
            if ends.is_none() && leaf.count > 0 { return Err(corrupt()); }
            let end = self.building.log(rel, leaf.block, &frame)?;
            if n % WRITTEN == WRITTEN - 1 { self.building.db.wal.write_out(end)?; }
            put(&Laid { block: leaf.block, right: leaf.right, ends, page, end })?;
        }
        Ok(!some.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tid;

    /// Each leaf has the pairs, the block and the neighbours that it gets when
    /// the tree divides them itself.
    #[test]
    fn leaves_as_the_tree_makes_them() {
        let key = |n: u32, len: usize| { let mut k = n.to_be_bytes().to_vec(); k.resize(len.max(4), 7); k };
        for (count, len) in [(0u32, 5usize), (1, 5), (566, 5), (567, 5), (568, 5), (20_000, 5), (9000, 17), (3000, 400), (50, 2600), (9000, 0)] {
            let keys: Vec<(Vec<u8>, Tid)> = (0..count).map(|n| {
                (key(n, if len == 0 { [5, 40, 9, 1200, 5, 5][n as usize % 6] } else { len }), (n, 1))
            }).collect();
            let pairs: Vec<(&[u8], Tid)> = keys.iter().map(|(k, t)| (k.as_slice(), *t)).collect();
            let whole = btree::outline(&pairs, 1);
            for with in [Making::default(), Making { helpers: 2, packs: false }, Making { helpers: 2, packs: true }] {
                let made = ready(with, 9, &Keys::new(keys.clone()));
                assert!(made.len() == whole.len(), "{} {}", count, len);
                for (leaf, (block, made)) in whole.iter().zip(&made) {
                    assert!(leaf.block() == *block && matches!((leaf.page(), made), (Ok(a), Ok(b)) if images::page(b, &mut Vec::new()).ok() == Some(&*a)));
                }
            }
        }
    }
}
