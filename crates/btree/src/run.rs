//! Many pairs at once, in order: every leaf is read and written once,
//! however many of them it gets or loses. Where a leaf gets or loses only a
//! few, they are changed in the page itself, as single pairs are. As long as
//! no leaf has to be divided, several threads can do this together.

use std::cmp::Ordering;
use storage::{page, PAGE_SIZE};
use types::SqlError;
use crate::{internal, key, Append, Btree, BtreeOp, Tid};
use crate::node::{Item, Meta, Node, CAPACITY};
use crate::raw::{Fork, Raw};
use crate::scan::after;

/// Taking a leaf apart costs as much as about so many single changes.
const FEW: usize = 8;

/// A pair as a leaf stores it.
pub struct NewPair {
    key: Vec<u8>,
    /// No other pair may have its logical key.
    alone: bool,
}

impl NewPair {
    pub fn new(encoded: Vec<u8>, tid: Tid, alone: bool) -> NewPair {
        NewPair { key: key::physical(encoded, tid), alone }
    }

    /// The same for a key that is used elsewhere too.
    pub fn copied(encoded: &[u8], tid: Tid, alone: bool) -> NewPair {
        let mut key = Vec::with_capacity(encoded.len().saturating_add(6));
        key.extend_from_slice(encoded);
        NewPair::new(key, tid, alone)
    }

    pub fn bytes(&self) -> &[u8] { &self.key }

    /// A pair as an index has it.
    pub(crate) fn stored(key: Vec<u8>) -> NewPair { NewPair { key, alone: false } }

    /// A pair of a `Strip`.
    pub fn of(pair: &[u8], alone: bool) -> NewPair { NewPair { key: pair.to_vec(), alone } }

    /// The same pair for a row that is somewhere else.
    pub fn moved(mut self, tid: Tid) -> NewPair {
        self.key.truncate(self.key.len().saturating_sub(6));
        NewPair::new(self.key, tid, self.alone)
    }

    /// Whether no other pair may have its logical key.
    pub(crate) fn alone(&self) -> bool { self.alone }

    /// The encoded key and the row's address again.
    pub fn parts(&self) -> Result<(&[u8], Tid), SqlError> { key::unpack(&self.key) }
}

/// A leaf and the separators around it, if there are any.
struct Place {
    block: u32,
    leaf: Node,
    low: Option<Vec<u8>>,
    high: Option<Vec<u8>>,
}

/// The logical part of a stored key.
fn logical(key: &[u8]) -> &[u8] {
    key.get(..key.len().saturating_sub(6)).unwrap_or_default()
}

/// The room that these pairs take in a leaf.
fn length(part: &[&NewPair]) -> usize { part.iter().fold(0usize, |n, p| n.saturating_add(p.key.len()).saturating_add(2)) }

/// So many pairs are worth another thread. It takes about as long to start as
/// it does for some dozens of them.
const SHARE: usize = 256;

/// `Append` for several threads. They ask for different pages.
pub type Appends<'a> = dyn Fn(u32, u32, &BtreeOp) -> Result<u64, SqlError> + Sync + 'a;

/// What became of the pairs for one leaf.
enum Put {
    Done,
    /// One of them can't be there.
    Clash,
    /// The leaf has no room for them, or one beside it has a say in this too.
    /// Nothing has been changed.
    Later,
}

/// The pairs that `lay` left, or None if one of them all can't be there.
type Left<'a> = Option<Vec<&'a NewPair>>;

/// The way of a run from leaf to leaf. Each inner page above them is read
/// once, so that the leaves are all that a long run asks the pool for. Nobody
/// changes the inner pages meanwhile, and no split may be half done.
#[derive(Default)]
struct Route {
    /// The page above the leaves, and the separators around that, if any.
    fork: Option<Fork>,
    low: Option<Vec<u8>>,
    high: Option<Vec<u8>>,
}

/// A leaf by its block, and the separators around it.
struct Stop<'a> { block: u32, low: Option<&'a [u8]>, high: Option<&'a [u8]> }

impl Route {
    /// The leaf where `key` belongs, which isn't below the last one.
    fn lead(&mut self, tree: &Btree, meta: &Meta, key: &[u8]) -> Result<Stop<'_>, SqlError> {
        if self.fork.is_none() || self.high.as_ref().map_or(false, |h| key >= h.as_slice()) { self.descend(tree, meta, key)?; }
        let Some(fork) = &self.fork else { return Ok(Stop { block: meta.root, low: None, high: None }); };
        let n = fork.upto(key);
        let low = n.checked_sub(1).and_then(|n| fork.key(n)).or(self.low.as_deref());
        Ok(Stop { block: fork.child(n)?, low, high: fork.key(n).or(self.high.as_deref()) })
    }

    fn descend(&mut self, tree: &Btree, meta: &Meta, key: &[u8]) -> Result<(), SqlError> {
        *self = Route::default();
        let mut block = meta.root;
        for level in (1..meta.height).rev() {
            let guard = tree.pool.pin_read(tree.rel, block)?;
            let fork = Fork::read(guard.page()?, level)?;
            drop(guard);
            if level == 1 {
                self.fork = Some(fork);
                break;
            }
            let n = fork.upto(key);
            if let Some(k) = n.checked_sub(1).and_then(|n| fork.key(n)) { self.low = Some(k.to_vec()); }
            if let Some(k) = fork.key(n) { self.high = Some(k.to_vec()); }
            let child = fork.child(n)?;
            if child == block { return Err(crate::corrupt()); }
            block = child;
        }
        Ok(())
    }
}

/// How many of these keys belong before `high`, but one at least.
fn before(keys: &[&[u8]], high: Option<&[u8]>) -> usize {
    let Some(high) = high else { return keys.len(); };
    keys.iter().take_while(|k| **k < high).count().max(1)
}

impl Btree {
    /// Put pairs into the leaves that have room for them, and return the
    /// others. The caller has the structure to itself, but may have others do
    /// the same for leaves of their own.
    fn lay<'a>(&self, meta: &Meta, pairs: &[&'a NewPair], horizon: u64, append: &mut Append<'_>) -> Result<Left<'a>, SqlError> {
        let mut route = Route::default();
        let mut late = Vec::new();
        let mut left = pairs;
        while let Some(first) = left.first() {
            let stop = route.lead(self, meta, &first.key)?;
            let count = left.iter().take_while(|p| stop.high.map_or(true, |h| p.key.as_slice() < h)).count().max(1);
            let (part, rest) = left.split_at_checked(count).ok_or_else(internal)?;
            left = rest;
            let put = if part.len() < FEW { self.put_few(stop.block, part, horizon, append)? } else {
                let leaf = self.read(meta, stop.block)?;
                let place = Place { block: stop.block, leaf, low: stop.low.map(<[u8]>::to_vec), high: stop.high.map(<[u8]>::to_vec) };
                if place.leaf.level != 0 { return Err(crate::corrupt()); }
                if length(part).saturating_add(place.leaf.used()) > CAPACITY { Put::Later } else { self.weave(meta, place, part, false, horizon, append)? }
            };
            match put {
                Put::Done => {}
                Put::Clash => return Ok(None),
                Put::Later => late.extend_from_slice(part),
            }
        }
        Ok(Some(late))
    }

    /// Put a few pairs into a leaf, in the page itself.
    fn put_few(&self, block: u32, part: &[&NewPair], horizon: u64, append: &mut Append<'_>) -> Result<Put, SqlError> {
        let mut g = self.pool.pin_write(self.rel, block)?;
        let leaf = Raw::leaf(g.page()?)?;
        if length(part).saturating_add(leaf.used()) > CAPACITY { return Ok(Put::Later); }
        let starts = leaf.starts()?;
        let mut places = Vec::with_capacity(part.len());
        let mut last: Option<&NewPair> = None;
        for p in part {
            let place = leaf.search(&starts, Some(&p.key), false)?;
            if place.found() || last.map_or(false, |l| l.key >= p.key || p.alone && logical(&l.key) == logical(&p.key)) { return Ok(Put::Clash); }
            if p.alone && !leaf.lone(&place, logical(&p.key))? { return Ok(Put::Later); }
            places.push(place);
            last = Some(p);
        }
        // From the end, so that no place moves before its turn.
        for (p, place) in part.iter().zip(&places).rev() { self.publish_key(block, &mut g, place, Some(&p.key), horizon, append)?; }
        Ok(Put::Done)
    }

    /// Put many pairs into a leaf that has room for them. If `sure`, all
    /// pairs before these are in the index, and nobody else adds any.
    fn weave(&self, meta: &Meta, mut at: Place, part: &[&NewPair], sure: bool, horizon: u64, append: &mut Append<'_>) -> Result<Put, SqlError> {
        let mut items: Vec<Item> = Vec::with_capacity(at.leaf.items.len().saturating_add(part.len()));
        let mut old = std::mem::take(&mut at.leaf.items).into_iter().peekable();
        let mut ops = Vec::new();
        let single = part.iter().fold(0usize, |n, p| n.saturating_add(p.key.len()).saturating_add(48)) < PAGE_SIZE;
        for p in part {
            while let Some(i) = old.peek() {
                if i.key >= p.key { break; }
                items.extend(old.next());
            }
            if items.last().map_or(false, |i| i.key >= p.key) || old.peek().map_or(false, |i| i.key == p.key) { return Ok(Put::Clash); }
            if p.alone {
                let key = logical(&p.key);
                if items.last().map_or(false, |i| logical(&i.key) == key) || old.peek().map_or(false, |i| logical(&i.key) == key) {
                    return Ok(Put::Clash);
                }
                // Others with this key can be in the next leaf only if a
                // separator is among them.
                let outside = at.low.as_ref().map_or(false, |l| l.as_slice() > key)
                    || at.high.as_ref().map_or(false, |h| after(key.to_vec()).map_or(true, |a| a > *h));
                if outside && !sure { return Ok(Put::Later); }
                if outside && self.holds(meta, key)? { return Ok(Put::Clash); }
            }
            if single { ops.push(BtreeOp::Insert { slot: items.len() as u16, key: p.key.clone(), child: 0 }); }
            items.push(Item { key: p.key.clone(), child: 0 });
        }
        items.extend(old);
        at.leaf.items = items;
        self.replace(at.block, &at.leaf, ops, horizon, append)?;
        Ok(Put::Done)
    }

    /// The leaf where `key` belongs. The caller has the structure to itself.
    fn place(&self, meta: &Meta, key: &[u8]) -> Result<Place, SqlError> {
        let mut block = meta.root;
        let mut low = None;
        let mut high = None;
        for level in (0..meta.height).rev() {
            let node = self.read(meta, block)?;
            if node.level != level { return Err(crate::corrupt()); }
            if level == 0 { return Ok(Place { block, leaf: node, low, high }); }
            let slot = node.items.iter().take_while(|i| i.key.as_slice() <= key).count();
            if let Some(i) = slot.checked_sub(1).and_then(|n| node.items.get(n)) { low = Some(i.key.clone()); }
            if let Some(i) = node.items.get(slot) { high = Some(i.key.clone()); }
            let child = node.child(slot)?;
            if child == 0 || child == block { return Err(crate::corrupt()); }
            block = child;
        }
        Err(crate::corrupt())
    }

    /// Put a changed leaf in place, logged as `ops` or as a whole page,
    /// whichever is shorter. No `ops` ask for the page.
    fn replace(&self, block: u32, leaf: &Node, ops: Vec<BtreeOp>, horizon: u64, append: &mut Append<'_>)
        -> Result<(), SqlError> {
        let mut data = leaf.image()?;
        let mut g = self.pool.pin_write(self.rel, block)?;
        let mut last = page::lsn(g.page()?);
        let size = ops.iter().fold(0usize, |n, op| {
            n.saturating_add(if let BtreeOp::Insert { key, .. } = op { key.len() } else { 0 }).saturating_add(48)
        });
        if ops.is_empty() || last <= horizon || size >= PAGE_SIZE {
            self.publish(block, &mut g, BtreeOp::FullImage(data.clone()), data, horizon, append)?;
            return Ok(());
        }
        for op in &ops {
            let lsn = append(self.rel, block, op)?;
            if lsn <= last {
                return Err(SqlError::new("XX000", "WAL position did not advance".to_string()));
            }
            last = lsn;
        }
        page::set_lsn(&mut data, last);
        g.page_mut()?.copy_from_slice(data.as_slice());
        Ok(())
    }

    /// Add pairs in rising order. False if one of them is there already or
    /// its key may not be there twice; any of the others can be in by then.
    pub fn insert_run(&self, pairs: &[NewPair], append: &mut Append<'_>) -> Result<bool, SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let mut meta = self.ready(*lock, append)?;
        let all: Vec<&NewPair> = pairs.iter().collect();
        let Some(late) = self.lay(&meta, &all, *lock, append)? else { return Ok(false); };
        self.squeeze(&mut meta, &late, *lock, append)
    }

    /// The same with up to `helpers` more threads. Most pairs of a run go into
    /// a leaf that has room for them, and each thread has leaves of its own.
    pub fn insert_run_by(&self, pairs: &[NewPair], helpers: usize, append: &Appends<'_>) -> Result<bool, SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let horizon = *lock;
        let mut own = |r: u32, n: u32, op: &BtreeOp| append(r, n, op);
        let mut meta = self.ready(horizon, &mut own)?;
        let all: Vec<&NewPair> = pairs.iter().collect();
        let keys: Vec<&[u8]> = pairs.iter().map(|p| p.bytes()).collect();
        let mut parts = Vec::new();
        let mut left = all.as_slice();
        for count in self.shares(&meta, &keys, helpers)? {
            let (part, rest) = left.split_at_checked(count).ok_or_else(internal)?;
            left = rest;
            parts.push(part);
        }
        let mut made: Vec<Option<Result<Left<'_>, SqlError>>> = parts.iter().map(|_| None).collect();
        let shared = &meta;
        std::thread::scope(|s| {
            for (part, slot) in parts.iter().zip(&mut made).skip(1) {
                // What a thread that can't be had leaves out is done below.
                let _ = std::thread::Builder::new().spawn_scoped(s, move || {
                    *slot = Some(self.lay(shared, part, horizon, &mut |r, n, op| append(r, n, op)));
                });
            }
        });
        let mut late = Vec::new();
        for (part, slot) in parts.iter().zip(made) {
            let laid = match slot { Some(laid) => laid, None => self.lay(&meta, part, horizon, &mut own) };
            let Some(some) = laid? else { return Ok(false); };
            late.extend(some);
        }
        self.squeeze(&mut meta, &late, horizon, &mut own)
    }

    /// Divide keys in rising order among threads, so that no two of them get
    /// keys of the same leaf: how many each has.
    fn shares(&self, meta: &Meta, keys: &[&[u8]], helpers: usize) -> Result<Vec<usize>, SqlError> {
        let of = helpers.min(keys.len() / SHARE).saturating_add(1);
        let size = keys.len().div_ceil(of).max(1);
        let mut route = Route::default();
        let mut shares = Vec::with_capacity(of);
        let mut left = keys;
        for _ in 1..of {
            let Some(key) = left.get(size) else { break; };
            let stop = route.lead(self, meta, key)?;
            // The leaf in the middle goes to the next one, unless all are in it.
            let mut count = stop.low.map_or(0, |low| left.partition_point(|k| *k < low));
            if count == 0 { count = before(left, stop.high); }
            shares.push(count);
            left = left.get(count..).ok_or_else(internal)?;
        }
        if !left.is_empty() { shares.push(left.len()); }
        Ok(shares)
    }

    /// Add the pairs for which a leaf has to be divided first, or two of them
    /// looked at.
    fn squeeze(&self, meta: &mut Meta, pairs: &[&NewPair], horizon: u64, append: &mut Append<'_>) -> Result<bool, SqlError> {
        let mut left = pairs;
        let mut roomy = false;
        while let Some(first) = left.first() {
            let at = self.place(meta, &first.key)?;
            let mut size = at.leaf.used();
            let mut count = 0usize;
            for p in left {
                size = size.saturating_add(p.key.len()).saturating_add(2);
                if size > CAPACITY || at.high.as_ref().map_or(false, |h| p.key >= *h) { break; }
                count = count.saturating_add(1);
            }
            if count == 0 {
                if roomy { return Err(internal()); }
                self.make_room(meta, &first.key, true, horizon, append)?;
                roomy = true;
                continue;
            }
            roomy = false;
            let (part, rest) = left.split_at_checked(count).ok_or_else(internal)?;
            left = rest;
            if !matches!(self.weave(meta, at, part, true, horizon, append)?, Put::Done) { return Ok(false); }
        }
        Ok(true)
    }

    /// Remove stored keys, given in rising order. Those missing are left out.
    /// Returns how many there were.
    pub fn delete_run(&self, keys: &[&[u8]], append: &mut Append<'_>) -> Result<usize, SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let mut meta = self.meta()?;
        if meta.root == 0 { return Ok(0); }
        self.complete(&mut meta, *lock, append)?;
        self.pull(&meta, keys, *lock, append)
    }

    /// The same with up to `helpers` more threads.
    pub fn delete_run_by(&self, keys: &[&[u8]], helpers: usize, append: &Appends<'_>) -> Result<usize, SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let horizon = *lock;
        let mut own = |r: u32, n: u32, op: &BtreeOp| append(r, n, op);
        let mut meta = self.meta()?;
        if meta.root == 0 { return Ok(0); }
        self.complete(&mut meta, horizon, &mut own)?;
        let mut parts = Vec::new();
        let mut left = keys;
        for count in self.shares(&meta, keys, helpers)? {
            let (part, rest) = left.split_at_checked(count).ok_or_else(internal)?;
            left = rest;
            parts.push(part);
        }
        let mut made: Vec<Option<Result<usize, SqlError>>> = parts.iter().map(|_| None).collect();
        let shared = &meta;
        std::thread::scope(|s| {
            for (part, slot) in parts.iter().zip(&mut made).skip(1) {
                let _ = std::thread::Builder::new().spawn_scoped(s, move || {
                    *slot = Some(self.pull(shared, part, horizon, &mut |r, n, op| append(r, n, op)));
                });
            }
        });
        let mut gone = 0usize;
        for (part, slot) in parts.iter().zip(made) {
            let pulled = match slot { Some(pulled) => pulled, None => self.pull(&meta, part, horizon, &mut own) };
            gone = gone.saturating_add(pulled?);
        }
        Ok(gone)
    }

    /// Take keys out of their leaves, as `lay` puts pairs in.
    fn pull(&self, meta: &Meta, keys: &[&[u8]], horizon: u64, append: &mut Append<'_>) -> Result<usize, SqlError> {
        let mut route = Route::default();
        let mut gone = 0usize;
        let mut left = keys;
        while let Some(first) = left.first() {
            let stop = route.lead(self, meta, first)?;
            let (part, rest) = left.split_at_checked(before(left, stop.high)).ok_or_else(internal)?;
            left = rest;
            let found = if part.len() < FEW { self.take_few(stop.block, part, horizon, append)? }
                else { self.take_many(meta, stop.block, part, horizon, append)? };
            gone = gone.saturating_add(found);
        }
        Ok(gone)
    }

    /// Take a few keys out of a leaf, in the page itself.
    fn take_few(&self, block: u32, part: &[&[u8]], horizon: u64, append: &mut Append<'_>) -> Result<usize, SqlError> {
        let mut g = self.pool.pin_write(self.rel, block)?;
        let leaf = Raw::leaf(g.page()?)?;
        let starts = leaf.starts()?;
        let mut places: Vec<crate::raw::Place> = Vec::with_capacity(part.len());
        for key in part {
            let place = leaf.search(&starts, Some(key), false)?;
            if place.found() && places.last().map_or(true, |l| l.slot < place.slot) { places.push(place); }
        }
        for place in places.iter().rev() { self.publish_key(block, &mut g, place, None, horizon, append)?; }
        Ok(places.len())
    }

    /// Take many keys out of a leaf.
    fn take_many(&self, meta: &Meta, block: u32, part: &[&[u8]], horizon: u64, append: &mut Append<'_>) -> Result<usize, SqlError> {
        let mut leaf = self.read(meta, block)?;
        if leaf.level != 0 { return Err(crate::corrupt()); }
        let mut doomed = part.iter().peekable();
        let mut slots = Vec::new();
        let mut items = Vec::with_capacity(leaf.items.len());
        for (slot, item) in std::mem::take(&mut leaf.items).into_iter().enumerate() {
            let mut found = false;
            while let Some(k) = doomed.peek() {
                match item.key.as_slice().cmp(**k) {
                    Ordering::Less => break,
                    Ordering::Equal => found = true,
                    Ordering::Greater => {}
                }
                doomed.next();
            }
            if found { slots.push(slot as u16); } else { items.push(item); }
        }
        if slots.is_empty() { return Ok(0); }
        leaf.items = items;
        // From the end, so that no slot moves before its turn.
        let ops = slots.iter().rev().map(|slot| BtreeOp::Delete { slot: *slot }).collect();
        self.replace(block, &leaf, ops, horizon, append)?;
        Ok(slots.len())
    }
}
