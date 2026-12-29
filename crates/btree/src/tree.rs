//! Shared structure latch for coupled descents. Only structural changes,
//! uniqueness checks and verification require exclusive access.

use std::sync::{Arc, RwLock};
use storage::{page, BufferPool, Page, WriteGuard};
use types::{SqlError, Value};
use crate::{corrupt, internal, invalid, key, BtreeOp, Spec, Tid};
use crate::node::{self, Divide, Item, Meta, Node, Plan, Split, CAPACITY, MAX_HEIGHT, MAX_KEY};
use crate::raw::{self, Leaf, Place, Raw};

/// Return the strictly increasing, nonzero WAL end LSN. Never reenter the pool.
pub type Append<'a> = dyn FnMut(u32, u32, &BtreeOp) -> Result<u64, SqlError> + 'a;

#[derive(Debug, PartialEq)]
pub enum InsertResult {
    Inserted,
    AlreadyPresent,
    Conflict(Vec<Tid>),
}

/// A bound covers every physical key sharing this leading tuple.
#[derive(Clone, Copy)]
pub enum Bound<'a> {
    Unbounded,
    Included(&'a [Value]),
    Excluded(&'a [Value]),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Direction {
    Forward,
    Backward,
}

/// One shared Arc<Btree> per live index. The latch also protects the checkpoint horizon.
pub struct Btree {
    pub(crate) pool: Arc<BufferPool>,
    pub(crate) rel: u32,
    pub(crate) spec: Spec,
    pub(crate) structure: RwLock<u64>,
    /// What the metapage has to say about `spec`.
    signature: Vec<u8>,
}

impl Btree {
    /// Create a file or adopt a freshly allocated empty relation. Defer WAL
    /// initialization until initialize, the first insertion or bulk build.
    pub fn create(pool: Arc<BufferPool>, rel: u32, spec: Spec) -> Result<Btree, SqlError> {
        let signature = spec.signature()?;
        match pool.files().num_pages(rel) {
            Ok(0) => {}
            Err(e) if e.code == "42P01" => pool.files().create(rel)?,
            Err(e) => return Err(e),
            _ => return Err(invalid("index relation is not empty")),
        }
        Ok(Btree { pool, rel, spec, structure: RwLock::new(0), signature })
    }

    /// Open after redo. A pending split is readable even without an append callback.
    pub fn open(pool: Arc<BufferPool>, rel: u32, spec: Spec) -> Result<Btree, SqlError> {
        let signature = spec.signature()?;
        pool.files().open_relation(rel)?;
        let tree = Btree { pool, rel, spec, structure: RwLock::new(0), signature };
        tree.meta()?;
        Ok(tree)
    }

    /// The store logs ordering metadata so restart undo needs no engine catalog.
    pub fn specification(&self) -> &Spec {
        &self.spec
    }

    /// Mirror BufferPool::set_redo_lsn at startup and each checkpoint.
    pub fn set_redo_lsn(&self, lsn: u64) -> Result<(), SqlError> {
        *self.structure.write().map_err(|_| internal())? = lsn;
        Ok(())
    }

    pub(crate) fn meta(&self) -> Result<Meta, SqlError> {
        if self.pool.files().num_pages(self.rel)? > 0 {
            let g = self.pool.pin_read(self.rel, 0)?;
            let p = g.page()?;
            if !p.iter().all(|b| *b == 0) {
                let m = Meta::read(p)?;
                if m.signature != self.signature || m.lsn == 0 {
                    return Err(corrupt());
                }
                return Ok(m);
            }
        }
        Ok(Meta { root: 0, height: 0, signature: self.signature.clone(), pending: None, free: 0, lsn: 0 })
    }

    /// The structural edit that this page still waits for.
    pub(crate) fn outstanding(&self, meta: &Meta, n: u32, p: &Page) -> Option<BtreeOp> {
        if page::lsn(p) < meta.lsn { meta.pending.as_ref().and_then(|s| s.step(n)) } else { None }
    }

    /// Apply outstanding structural edits in the reader's private copy.
    pub(crate) fn view(&self, meta: &Meta, n: u32, p: &Page) -> Result<Node, SqlError> {
        let mut node = Node::read(p)?;
        if let Some(op) = self.outstanding(meta, n, p) {
            op.edit(&mut node)?;
        }
        Ok(node)
    }

    /// The same for a scan's copy of a leaf.
    pub(crate) fn leaf(&self, meta: &Meta, n: u32, p: &Page) -> Result<Leaf, SqlError> {
        if self.outstanding(meta, n, p).is_some() { Leaf::of(&self.view(meta, n, p)?) } else { Leaf::read(p) }
    }

    pub(crate) fn read(&self, meta: &Meta, n: u32) -> Result<Node, SqlError> {
        let g = self.pool.pin_read(self.rel, n)?;
        self.view(meta, n, g.page()?)
    }

    /// The leaf of the first key >= probe, or of the last key < probe for
    /// reverse scans. Whoever has the structure, shared or not, may go down:
    /// the pages above the leaves stay as they are meanwhile, and none becomes
    /// free. So each is given back before the next one is wanted. That one may
    /// have to come from the disk, and nobody else should wait for it.
    pub(crate) fn descend(&self, meta: &Meta, probe: Option<&[u8]>, reverse: bool)
        -> Result<(u32, WriteGuard<'_>), SqlError> {
        let mut n = meta.root;
        for level in (1..meta.height).rev() {
            let guard = self.pool.pin_read(self.rel, n)?;
            let child = self.below(meta, n, guard.page()?, level, probe, reverse)?;
            drop(guard);
            if child == 0 || child == n {
                return Err(corrupt());
            }
            n = child;
        }
        Ok((n, self.pool.pin_write(self.rel, n)?))
    }

    /// `below` for the page `n`, which is kept for no longer than that.
    pub(crate) fn beneath(&self, meta: &Meta, n: u32, level: u8, probe: &[u8]) -> Result<u32, SqlError> {
        let guard = self.pool.pin_read(self.rel, n)?;
        self.below(meta, n, guard.page()?, level, Some(probe), false)
    }

    /// The child of an inner page that leads to the probe.
    fn below(&self, meta: &Meta, n: u32, p: &Page, level: u8, probe: Option<&[u8]>, reverse: bool)
        -> Result<u32, SqlError> {
        if self.outstanding(meta, n, p).is_some() {
            let node = self.view(meta, n, p)?;
            if node.level != level {
                return Err(corrupt());
            }
            let slot = node.items.iter().take_while(|i| match probe {
                None => reverse,
                Some(k) if reverse => i.key.as_slice() < k,
                Some(k) => i.key.as_slice() <= k,
            }).count();
            return node.child(slot);
        }
        let raw = Raw::read(p)?;
        if raw.head.level != level {
            return Err(corrupt());
        }
        if probe.is_none() && !reverse {
            return Ok(raw.head.first);
        }
        Ok(raw.find(probe, !reverse)?.child)
    }

    /// Stage privately, append, then publish the stamped image before unpin.
    pub(crate) fn publish(&self, n: u32, g: &mut WriteGuard<'_>, op: BtreeOp, mut data: Box<Page>,
        horizon: u64, append: &mut Append<'_>) -> Result<u64, SqlError> {
        let old = page::lsn(g.page()?);
        let record = if old <= horizon && !op.is_image() {
            BtreeOp::FullImage(data.clone())
        } else {
            op
        };
        let lsn = append(self.rel, n, &record)?;
        if lsn <= old || lsn <= horizon {
            return Err(SqlError::new("XX000", "WAL position did not advance".to_string()));
        }
        page::set_lsn(&mut data, lsn);
        g.page_mut()?.copy_from_slice(data.as_slice());
        Ok(lsn)
    }

    pub(crate) fn write(&self, n: u32, op: BtreeOp, horizon: u64, append: &mut Append<'_>)
        -> Result<u64, SqlError> {
        let mut g = self.pool.pin_write(self.rel, n)?;
        let data = op.stage(g.page()?)?;
        self.publish(n, &mut g, op, data, horizon, append)
    }

    pub(crate) fn allocate(&self) -> Result<u32, SqlError> {
        self.pool.files().extend(self.rel)
    }

    /// A block for a new page: the first free one, or one at the end. A
    /// crash before the caller writes to it leaves it in no list and in no
    /// tree. Handing it out twice would be worse.
    pub(crate) fn take(&self, meta: &mut Meta, horizon: u64, append: &mut Append<'_>) -> Result<u32, SqlError> {
        let n = meta.free;
        if n == 0 {
            return self.allocate();
        }
        let next = {
            let g = self.pool.pin_read(self.rel, n)?;
            node::next_free(g.page()?)?
        };
        if next == n {
            return Err(corrupt());
        }
        meta.lsn = self.write(0, BtreeOp::SetFree { free: next }, horizon, append)?;
        meta.free = next;
        Ok(n)
    }

    pub(crate) fn reserve_meta(&self) -> Result<(), SqlError> {
        if self.pool.files().num_pages(self.rel)? == 0 && self.allocate()? != 0 {
            return Err(internal());
        }
        Ok(())
    }

    /// Materialize an empty tree or finish an interrupted split.
    pub fn initialize(&self, append: &mut Append<'_>) -> Result<(), SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        self.ready(*lock, append)?;
        Ok(())
    }

    pub(crate) fn ready(&self, horizon: u64, append: &mut Append<'_>) -> Result<Meta, SqlError> {
        let mut meta = self.meta()?;
        if meta.root == 0 {
            self.reserve_meta()?;
            meta.root = self.allocate()?;
            meta.height = 1;
            let leaf = Node::empty(0, 0);
            self.write(meta.root, BtreeOp::InitLeaf(leaf.image()?), horizon, append)?;
            meta.lsn = self.write(0, BtreeOp::InitMeta(meta.image()?), horizon, append)?;
        }
        self.complete(&mut meta, horizon, append)?;
        Ok(meta)
    }

    /// Each target is touched exactly once after the plan's record. Its page LSN
    /// tells us whether that step survived, including during repeated crashes.
    pub(crate) fn complete(&self, meta: &mut Meta, horizon: u64, append: &mut Append<'_>)
        -> Result<(), SqlError> {
        if let Some(plan) = &meta.pending {
            let (targets, end) = plan.targets(meta);
            for n in targets {
                if n != 0 {
                    let mut g = self.pool.pin_write(self.rel, n)?;
                    if page::lsn(g.page()?) < meta.lsn {
                        let op = plan.step(n).ok_or_else(corrupt)?;
                        let data = op.stage(g.page()?)?;
                        self.publish(n, &mut g, op, data, horizon, append)?;
                    }
                }
            }
            let free = match plan {
                Plan::Split(_) => meta.free,
                Plan::Unlink(u) => u.leaf,
            };
            meta.lsn = self.write(0, end, horizon, append)?;
            meta.pending = None;
            meta.free = free;
        }
        Ok(())
    }

    /// Split existing entries only. Before BeginSplit all newly written pages
    /// are unreachable. Afterwards the plan suffices to reconstruct every edit.
    fn split(&self, meta: &mut Meta, n: u32, node: &Node, place: Divide<'_>, parent: (u32, u16),
        horizon: u64, append: &mut Append<'_>) -> Result<(), SqlError> {
        let (keep, separator, other) = node.split(n, place)?;
        if parent.0 == 0 && meta.height >= MAX_HEIGHT {
            return Err(SqlError::new("54000", "btree height limit exceeded".to_string()));
        }
        let right = self.take(meta, horizon, append)?;
        self.write(right, BtreeOp::SplitRight(other.image()?), horizon, append)?;
        if parent.0 == 0 {
            let mut root = Node::empty(meta.height, n);
            root.insert(0, Item { key: separator.clone(), child: right })?;
            let top = self.take(meta, horizon, append)?;
            meta.root = top;
            meta.height += 1;
            self.write(meta.root, BtreeOp::InitInner(root.image()?), horizon, append)?;
        }
        meta.pending = Some(Plan::Split(Split {
            left: n, right, next: node.right, parent: parent.0, slot: parent.1,
            keep: keep as u16, separator,
        }));
        meta.lsn = self.write(0, BtreeOp::BeginSplit(meta.image()?), horizon, append)?;
        self.complete(meta, horizon, append)
    }

    /// `publish` of a leaf with one more key, or without the one that was
    /// found. That is done in the page itself, after the log has it: nothing
    /// is wrong with a page that was searched.
    pub(crate) fn publish_key(&self, n: u32, g: &mut WriteGuard<'_>, place: &Place, key: Option<&[u8]>,
        horizon: u64, append: &mut Append<'_>) -> Result<(), SqlError> {
        let slot = place.slot as u16;
        let op = match key {
            Some(key) => BtreeOp::Insert { slot, key: key.to_vec(), child: 0 },
            None => BtreeOp::Delete { slot },
        };
        let old = page::lsn(g.page()?);
        if old <= horizon {
            let leaf = Raw::leaf(g.page()?)?;
            let data = match key { Some(key) => leaf.with(place, key)?, None => leaf.without(place)? };
            return self.publish(n, g, op, data, horizon, append).map(|_| ());
        }
        let lsn = append(self.rel, n, &op)?;
        if lsn <= old { return Err(SqlError::new("XX000", "WAL position did not advance".to_string())); }
        let p = g.page_mut()?;
        match key { Some(key) => raw::put_at(p, place, key)?, None => raw::take_at(p, place)? }
        page::set_lsn(p, lsn);
        Ok(())
    }

    /// Try a single-leaf edit. None asks the caller to restart exclusively,
    /// also if another pair may have the encoded key `lone`, which has to be
    /// the only one of its kind.
    fn try_insert(&self, meta: &Meta, key: &[u8], lone: Option<&[u8]>, horizon: u64, append: &mut Append<'_>)
        -> Result<Option<InsertResult>, SqlError> {
        if meta.root == 0 || meta.pending.is_some() {
            return Ok(None);
        }
        let (n, mut g) = self.descend(meta, Some(key), false)?;
        let leaf = Raw::leaf(g.page()?)?;
        let place = leaf.find(Some(key), false)?;
        if place.found() {
            return Ok(Some(InsertResult::AlreadyPresent));
        }
        if !leaf.fits(key) {
            return Ok(None);
        }
        if let Some(prefix) = lone {
            if !leaf.lone(&place, prefix)? { return Ok(None); }
        }
        self.publish_key(n, &mut g, &place, Some(key), horizon, append)?;
        Ok(Some(InsertResult::Inserted))
    }

    /// With exclusive structural access, split unsafe nodes on the way down.
    /// Each parent has room for even a maximum-size separator. No ancestor
    /// needs to remain pinned, even when the path is deeper than the pool.
    /// `many` says that more keys will follow right after this one.
    pub(crate) fn make_room(&self, meta: &mut Meta, key: &[u8], many: bool, horizon: u64, append: &mut Append<'_>)
        -> Result<(), SqlError> { self.room_down_to(0, meta, key, many, horizon, append) }

    /// The same for the inner pages alone.
    pub(crate) fn make_room_above(&self, meta: &mut Meta, key: &[u8], horizon: u64, append: &mut Append<'_>)
        -> Result<(), SqlError> { self.room_down_to(1, meta, key, true, horizon, append) }

    fn room_down_to(&self, floor: u8, meta: &mut Meta, key: &[u8], many: bool, horizon: u64, append: &mut Append<'_>)
        -> Result<(), SqlError> {
        let mut n = meta.root;
        let mut parent = (0, 0);
        for level in (0..meta.height).rev() {
            let mut node = self.read(meta, n)?;
            if node.level != level {
                return Err(corrupt());
            }
            let need = if level == 0 { key.len() + 2 } else { MAX_KEY + 6 };
            if node.used() + need > CAPACITY {
                let place = if level == 0 { divide(&node, key, many) } else { Divide::Middle };
                self.split(meta, n, &node, place, parent, horizon, append)?;
                if level == 0 {
                    return Ok(());
                }
                let up = if parent.0 == 0 { meta.root } else { parent.0 };
                let updated = self.read(meta, up)?;
                let slot = updated.items.iter().take_while(|i| i.key.as_slice() <= key).count();
                n = updated.child(slot)?;
                node = self.read(meta, n)?;
                if node.level != level || node.used() + need > CAPACITY {
                    return Err(corrupt());
                }
            }
            if level == floor {
                return Ok(());
            }
            let slot = node.items.iter().take_while(|i| i.key.as_slice() <= key).count();
            parent = (n, slot as u16);
            n = node.child(slot)?;
        }
        Err(corrupt())
    }

    /// Report every matching physical version for the caller's visibility check.
    pub fn insert(&self, values: &[Value], tid: Tid, append: &mut Append<'_>)
        -> Result<InsertResult, SqlError> {
        self.add(values, tid, false, append)
    }

    /// Bypass the uniqueness probe after caller-side locking and visibility checks.
    pub fn force(&self, values: &[Value], tid: Tid, append: &mut Append<'_>)
        -> Result<InsertResult, SqlError> {
        self.add(values, tid, true, append)
    }

    fn add(&self, values: &[Value], tid: Tid, force: bool, append: &mut Append<'_>)
        -> Result<InsertResult, SqlError> {
        let logical = self.spec.key(values)?;
        let size = logical.len();
        let key = key::physical(logical, tid);
        let check = self.spec.unique && !force && !values.iter().any(|v| v.is_null());
        {
            // Nearly always the leaf itself shows that a unique key is new.
            let lone = if check { key.get(..size) } else { None };
            let lock = self.structure.read().map_err(|_| internal())?;
            match self.try_insert(&self.meta()?, &key, lone, *lock, append)? {
                // The pair itself is a conflict too, which the scan below reports.
                Some(InsertResult::AlreadyPresent) if check => {}
                Some(result) => return Ok(result),
                None => {}
            }
        }
        let lock = self.structure.write().map_err(|_| internal())?;
        let mut meta = self.ready(*lock, append)?;
        if check {
            let tids = self.matches(&meta, values)?;
            if !tids.is_empty() {
                return Ok(InsertResult::Conflict(tids));
            }
        }
        if let Some(result) = self.try_insert(&meta, &key, None, *lock, append)? {
            return Ok(result);
        }
        self.make_room(&mut meta, &key, false, *lock, append)?;
        self.try_insert(&meta, &key, None, *lock, append)?.ok_or_else(internal)
    }

    /// Remove one physical pair. A missing pair is a successful no-op.
    pub fn delete(&self, values: &[Value], tid: Tid, append: &mut Append<'_>)
        -> Result<bool, SqlError> {
        let key = key::physical(self.spec.key(values)?, tid);
        loop {
            let lock = self.structure.read().map_err(|_| internal())?;
            let meta = self.meta()?;
            if meta.root == 0 {
                return Ok(false);
            }
            if meta.pending.is_some() {
                drop(lock);
                self.initialize(append)?;
                continue;
            }
            let (n, mut g) = self.descend(&meta, Some(&key), false)?;
            let leaf = Raw::leaf(g.page()?)?;
            let place = leaf.find(Some(&key), false)?;
            if !place.found() {
                return Ok(false);
            }
            self.publish_key(n, &mut g, &place, None, *lock, append)?;
            return Ok(true);
        }
    }
}

/// Where to divide a full leaf that `key` belongs in.
fn divide<'a>(leaf: &Node, key: &'a [u8], many: bool) -> Divide<'a> {
    if leaf.items.last().map_or(false, |i| i.key.as_slice() < key) && (many || leaf.right == 0) { return Divide::Rising; }
    // The right side gets the key, so it must be the smaller one.
    let below = leaf.items.iter().take_while(|i| i.key.as_slice() < key).fold(0usize, |n, i| n.saturating_add(i.size()));
    if many && below >= leaf.used() / 2 { Divide::Before(key) } else { Divide::Middle }
}
