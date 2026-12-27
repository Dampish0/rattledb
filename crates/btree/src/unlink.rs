//! Give the leaves that deletions emptied back to the index. Only VACUUM
//! asks for it. See docs/btree.md "Pages used again".

use types::SqlError;
use crate::{corrupt, internal, Append, Btree, BtreeOp};
use crate::node::{Head, Meta, Node, Plan, Unlink};

/// What one step of a sweep did.
pub struct Swept {
    /// Leaves freed.
    pub freed: u32,
    /// The step ended at its limit: the same key gives the rest.
    pub more: bool,
    /// Where to go on otherwise, None at the end of the index.
    pub next: Option<Vec<u8>>,
}

/// What `Btree::emptied` saw.
pub struct Look {
    pub found: bool,
    /// The slot where to look on below the same inner page.
    pub more: Option<usize>,
    /// As in `Swept`.
    pub next: Option<Vec<u8>>,
}

/// How many leaves one look at an index reads.
const LOOKED: usize = 32;

/// An inner page right above the leaves.
struct Above {
    block: u32,
    node: Node,
    /// A key of the next such page.
    next: Option<Vec<u8>>,
}

impl Btree {
    /// The inner page above the leaves for the key `from`, or the first one.
    /// None if the root is a leaf.
    fn above(&self, meta: &Meta, from: Option<&[u8]>) -> Result<Option<Above>, SqlError> {
        let mut block = meta.root;
        let mut next = None;
        for level in (1..meta.height).rev() {
            let node = self.read(meta, block)?;
            if node.level != level {
                return Err(corrupt());
            }
            if level == 1 {
                return Ok(Some(Above { block, node, next }));
            }
            let slot = from.map_or(0, |k| node.items.iter().take_while(|i| i.key.as_slice() <= k).count());
            if let Some(item) = node.items.get(slot) {
                next = Some(item.key.clone());
            }
            block = node.child(slot)?;
        }
        Ok(None)
    }

    /// Whether a leaf has no entries, of which nothing else is read.
    fn vacant(&self, meta: &Meta, block: u32) -> Result<bool, SqlError> {
        let guard = self.pool.pin_read(self.rel, block)?;
        let page = guard.page()?;
        let (level, count) = if self.outstanding(meta, block, page).is_some() {
            let node = self.view(meta, block, page)?;
            (node.level, node.items.len())
        } else {
            let head = Head::read(page)?.0;
            (head.level, head.count)
        };
        if level == 0 { Ok(count == 0) } else { Err(corrupt()) }
    }

    /// Whether `sweep` would find something below the inner page for `from`,
    /// in some of its leaves from `slot` on. It only reads, so others can
    /// write to the index between two looks, and both can have changed when it
    /// returns.
    pub fn emptied(&self, from: Option<&[u8]>, slot: usize) -> Result<Look, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        let meta = self.meta()?;
        let none = Look { found: false, more: None, next: None };
        if meta.root == 0 {
            return Ok(none);
        }
        let Some(above) = self.above(&meta, from)? else { return Ok(none); };
        let end = slot.saturating_add(LOOKED);
        for item in above.node.items.iter().skip(slot).take(LOOKED) {
            if self.vacant(&meta, item.child)? {
                return Ok(Look { found: true, more: None, next: above.next });
            }
        }
        let more = if end < above.node.items.len() { Some(end) } else { None };
        Ok(Look { found: false, more, next: above.next })
    }

    /// Free the empty leaves below one inner page, but no more than `most` of
    /// them: the first page, or the one for the key `from`, which an earlier
    /// step gave. An index with millions of rows takes many steps, and between
    /// them others can write to it. A page keeps its first child even when
    /// that is empty.
    pub fn sweep(&self, from: Option<&[u8]>, most: u32, append: &mut Append<'_>) -> Result<Swept, SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let mut meta = self.ready(*lock, append)?;
        let Some(above) = self.above(&meta, from)? else { return Ok(Swept { freed: 0, more: false, next: None }); };
        let Above { block: parent, mut node, next } = above;
        let mut freed = 0u32;
        for slot in (1..=node.items.len()).rev() {
            let block = node.child(slot)?;
            if !self.vacant(&meta, block)? {
                continue;
            }
            if freed >= most {
                return Ok(Swept { freed, more: true, next });
            }
            let leaf = self.read(&meta, block)?;
            let before = slot.checked_sub(1).ok_or_else(corrupt)?;
            let left = node.child(before)?;
            if leaf.left != left {
                return Err(corrupt());
            }
            let slot = u16::try_from(before).map_err(|_| corrupt())?;
            let plan = Unlink { leaf: block, left, right: leaf.right, parent, slot, free: meta.free };
            self.unlink(&mut meta, plan, *lock, append)?;
            node.items.remove(before);
            freed = freed.saturating_add(1);
        }
        Ok(Swept { freed, more: false, next })
    }

    /// The plan suffices to reconstruct every edit, as for a split.
    fn unlink(&self, meta: &mut Meta, plan: Unlink, horizon: u64, append: &mut Append<'_>)
        -> Result<(), SqlError> {
        meta.pending = Some(Plan::Unlink(plan));
        meta.lsn = self.write(0, BtreeOp::BeginUnlink(meta.image()?), horizon, append)?;
        self.complete(meta, horizon, append)
    }
}
