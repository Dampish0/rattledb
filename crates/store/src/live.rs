//! Snapshots of a database that no image in memory holds. They read the store
//! itself while it changes. Whoever changes it says first what was there, and
//! this is kept for as long as a snapshot may need it (`Space`). A snapshot
//! (`Live`) reads the store, then looks whether something was kept for what it
//! has read, and if so takes that instead.
//!
//! Each published snapshot has the next number. A change belongs to the first
//! one that will show it, so a snapshot sees what was there before the first
//! change with a later number than its own.
//!
//! A row's identity is the place where it was first (`pack`). It keeps that
//! when it moves, and a row that comes to a place whose name may still be in
//! use gets one that no other has had.
//!
//! All of this is in memory, and bounded (`Space::shed`). A snapshot that
//! can't be read any more says so with 53200, as one that is out of room does,
//! and the statement runs again under the installer lease.
use super::*;
use btree::{Btree, Direction, Spec};
use crate::bytes::Bytes;
use crate::fills::{Fills, Over};
use crate::leaves::Meter;
use crate::recovery::Before;
use crate::shelf::Shelf;
use crate::snapshot::{full, Edit, Fate};
use crate::spill::{is_long, is_part, join, Tuples};
use crate::txn::Undo;
use std::collections::VecDeque;
use std::ops::Bound as To;
use storage::Page;

/// Identities from here on aren't places.
const NAMED: u64 = 1 << 62;
/// The pairs that a scan takes at first, and the most it takes at once.
const FEW: usize = 16;
const MANY: usize = 1024;
/// What an entry takes beside its bytes, with the note that it can go.
const ENTRY: usize = 160;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// The identity of a row that was never anywhere but at `tid`.
fn pack(tid: Tid) -> u64 { u64::from(tid.0) << 16 | u64::from(tid.1) }

fn unpack(slot: u64) -> Option<Tid> {
    let block = u32::try_from(slot >> 16).ok()?;
    Some((block, u16::try_from(slot & 0xffff).ok()?))
}

/// The tuple that a row's place had before change `tag`, and whose it was.
struct Was {
    tag: u64,
    slot: u64,
    bytes: Option<Arc<Vec<u8>>>,
}

/// What a file held before. All lists are in the order of the changes.
#[derive(Default)]
struct Past {
    /// The file is gone, or about to be.
    dead: bool,
    rows: BTreeMap<Tid, Vec<Was>>,
    /// Pages that had only so many slots.
    tails: BTreeMap<u32, Vec<(u64, u16)>>,
    /// Whether an index had a pair.
    pairs: BTreeMap<Vec<u8>, Vec<(u64, bool)>>,
    /// Rows whose identity isn't the place where they are now.
    names: BTreeMap<Tid, u64>,
    /// Where the rows with these identities came to, one place after the other.
    moves: BTreeMap<u64, Vec<(u64, Tid)>>,
}

impl Past {
    /// The identity of the row that is at `tid` now.
    fn slot(&self, tid: Tid) -> u64 { self.names.get(&tid).copied().unwrap_or(pack(tid)) }

    /// What was at `tid` for snapshot `at`: the row's identity and tuple, or
    /// none. The outer None if that is what is there now.
    fn was(&self, tid: Tid, at: u64) -> Option<Option<(u64, Arc<Vec<u8>>)>> {
        let row = self.rows.get(&tid).and_then(|all| all.iter().find(|w| w.tag > at));
        let tail = self.tails.get(&tid.0).and_then(|all| all.iter().find(|t| t.0 > at && t.1 <= tid.1));
        match (row, tail) {
            (Some(row), None) => Some(row.bytes.clone().map(|b| (row.slot, b))),
            (Some(row), Some(tail)) if row.tag <= tail.0 => Some(row.bytes.clone().map(|b| (row.slot, b))),
            (_, Some(_)) => Some(None),
            (None, None) => None,
        }
    }

    /// Whether anyone may know a row by the name that a new one at `tid` would
    /// have.
    fn known(&self, tid: Tid) -> bool {
        self.rows.contains_key(&tid) || self.names.contains_key(&tid) || self.moves.contains_key(&pack(tid))
    }

    /// Whether what is at `tid` changed after `from` and up to `to`.
    fn changed(&self, tid: Tid, from: u64, to: u64) -> bool {
        self.rows.get(&tid).map_or(false, |all| all.iter().any(|w| w.tag > from && w.tag <= to))
            || self.tails.get(&tid.0).map_or(false, |all| all.iter().any(|t| t.0 > from && t.0 <= to && t.1 <= tid.1))
    }

    /// Whether an index that hasn't this key any more had it for snapshot `at`.
    fn had(&self, key: &[u8], at: u64) -> bool {
        let to = btree::after(key.to_vec()).map_or(To::Unbounded, To::Excluded);
        self.pairs.range((To::Included(key.to_vec()), to))
            .any(|(_, all)| all.iter().find(|p| p.0 > at).map_or(false, |p| p.1))
    }

    /// Where the row with this identity is for snapshot `at`, if it exists.
    fn place(&self, slot: u64, at: u64) -> Option<Tid> {
        let moved = self.moves.get(&slot).and_then(|all| all.iter().rev().find(|m| m.0 <= at));
        match moved {
            Some(m) => Some(m.1),
            None if slot < NAMED => unpack(slot),
            None => None,
        }
    }

    /// The places of a page that were other than they are now, and from which
    /// slot on it had nothing.
    fn page(&self, block: u32, at: u64) -> (BTreeMap<u16, Put>, u32) {
        let mut puts = BTreeMap::new();
        if !self.rows.is_empty() {
            for tid in self.rows.range((block, 0)..=(block, u16::MAX)).map(|r| *r.0) {
                if let Some(was) = self.was(tid, at) { puts.insert(tid.1, Put::Tuple(was.map(|w| w.1))); }
            }
        }
        let tail = self.tails.get(&block).and_then(|all| all.iter().filter(|t| t.0 > at).map(|t| u32::from(t.1)).min());
        (puts, tail.unwrap_or(u32::MAX))
    }
}

/// What a scan gives for a place instead of what is there.
enum Put {
    /// This tuple of the file, or none.
    Tuple(Option<Arc<Vec<u8>>>),
    /// This row, or none.
    Row(Option<Arc<Vec<u8>>>),
}

/// A file that snapshots read.
struct Rel {
    heap: Option<Arc<Heap>>,
    tree: Option<Arc<Btree>>,
    /// How often changes were taken back. What was read while that happened
    /// may be a change of which nothing is known any more.
    epoch: AtomicU64,
    past: Mutex<Past>,
}

impl Rel {
    fn epoch(&self) -> u64 { self.epoch.load(Ordering::Acquire) }
}

/// Something that was kept, to be forgotten or taken back.
struct Act {
    tag: u64,
    /// The transaction that made the change, and its place among the steps of that.
    xid: u64,
    depth: usize,
    size: usize,
    rel: Arc<Rel>,
    what: What,
}

enum What {
    Row(Tid),
    Tail(u32),
    Pair(Vec<u8>),
    /// A place got another name than it had.
    Name(Tid, Option<u64>),
    /// The row with this identity left a place, or came to its first.
    Move(u64, Option<Tid>),
}

struct Acts {
    /// The number of the next snapshot.
    tag: u64,
    /// The last identity that was given to a row beside those that are places.
    named: u64,
    /// The most bytes to keep.
    cap: usize,
    size: usize,
    files: BTreeMap<u32, Arc<Rel>>,
    all: VecDeque<Act>,
    /// Nothing is kept any more, and no snapshot can be read.
    over: bool,
}

/// What the live snapshots of one database share.
pub(crate) struct Space {
    /// Snapshots before this one can't be read any more.
    barrier: AtomicU64,
    /// How many hold each snapshot that someone has.
    pins: Mutex<BTreeMap<u64, usize>>,
    acts: Mutex<Acts>,
    meter: Arc<Meter>,
    /// The size of the smallest database that an image had no room for since.
    small: AtomicU64,
}

impl Drop for Space {
    fn drop(&mut self) {
        let size = lock(&self.acts).size;
        self.meter.sub(size);
    }
}

/// Keeps what one snapshot may need.
struct Pin {
    space: Arc<Space>,
    at: u64,
}

impl Drop for Pin {
    fn drop(&mut self) {
        let mut pins = lock(&self.space.pins);
        let left = pins.get(&self.at).copied().unwrap_or(0).saturating_sub(1);
        if left == 0 { pins.remove(&self.at); } else { pins.insert(self.at, left); }
    }
}

impl Space {
    fn new(meter: Arc<Meter>) -> Space {
        Space {
            barrier: AtomicU64::new(0),
            pins: Mutex::new(BTreeMap::new()),
            acts: Mutex::new(Acts { tag: 1, named: NAMED, cap: 0, size: 0, files: BTreeMap::new(), all: VecDeque::new(), over: false }),
            meter,
            small: AtomicU64::new(u64::MAX),
        }
    }

    /// Whether a database that has only `size` bytes by now may have room in an
    /// image again. It is only asked if this is so little.
    pub(crate) fn is_small(&self, size: u64) -> bool { self.small.fetch_min(size, Ordering::AcqRel) > size }

    /// Keep what a step of transaction `xid` is about to change, the one with
    /// `depth` others before it.
    pub(crate) fn tell(&self, xid: u64, depth: usize, undo: &Undo) -> Result<(), SqlError> {
        let mut acts = lock(&self.acts);
        if acts.over { return Ok(()); }
        let before = acts.size;
        match undo {
            Undo::Heap(b) => acts.tuple(xid, depth, b),
            Undo::Pair(bytes) => acts.pairs(xid, depth, bytes)?,
            Undo::Pairs(bytes, _) => acts.pairs(xid, depth, bytes)?,
        }
        self.grown(&mut acts, before);
        Ok(())
    }

    /// The last step moved a row of `phys`.
    pub(crate) fn moved(&self, xid: u64, depth: usize, phys: u32, from: Tid, to: Tid) {
        let mut acts = lock(&self.acts);
        let Some(rel) = acts.files.get(&phys).cloned() else { return; };
        let before = acts.size;
        {
            let mut past = lock(&rel.past);
            let slot = past.slot(from);
            let old = past.names.insert(to, slot);
            let tag = acts.tag;
            past.moves.entry(slot).or_default().push((tag, to));
            acts.add(xid, depth, ENTRY, &rel, What::Name(to, old));
            acts.add(xid, depth, ENTRY, &rel, What::Move(slot, Some(from)));
        }
        self.grown(&mut acts, before);
    }

    /// The steps of `xid` from `depth` on have been undone in the store.
    pub(crate) fn undone(&self, xid: u64, depth: usize) {
        let mut acts = lock(&self.acts);
        let before = acts.size;
        while acts.all.back().map_or(false, |a| a.xid == xid && a.depth >= depth) {
            let Some(act) = acts.all.pop_back() else { break; };
            acts.size = acts.size.saturating_sub(act.size);
            let mut past = lock(&act.rel.past);
            act.rel.epoch.fetch_add(1, Ordering::AcqRel);
            past.revert(&act);
        }
        self.meter.sub(before.saturating_sub(acts.size));
    }

    /// The file is about to go. No snapshot can read it from now on.
    pub(crate) fn part_with(&self, phys: u32) {
        let file = lock(&self.acts).files.remove(&phys);
        // What was kept of it goes when its turn comes.
        if let Some(rel) = file { lock(&rel.past).dead = true; }
    }

    /// Give all snapshots up.
    pub(crate) fn close(&self) {
        let mut acts = lock(&self.acts);
        self.give_up(&mut acts);
    }

    fn give_up(&self, acts: &mut Acts) {
        self.barrier.store(u64::MAX, Ordering::Release);
        acts.over = true;
        for rel in acts.files.values() { *lock(&rel.past) = Past { dead: true, ..Past::default() }; }
        acts.files.clear();
        acts.all.clear();
        self.meter.sub(acts.size);
        acts.size = 0;
    }

    /// Account for what was added, and make room if it is too much.
    fn grown(&self, acts: &mut Acts, before: usize) {
        self.meter.add(acts.size.saturating_sub(before));
        if acts.size > acts.cap { self.shed(acts); }
    }

    /// Give up the snapshots before the newest one, and that too if there is
    /// still too much.
    fn shed(&self, acts: &mut Acts) {
        let newest = acts.tag.saturating_sub(1);
        self.barrier.fetch_max(newest, Ordering::AcqRel);
        self.prune(acts, newest);
        if acts.size > acts.cap { self.give_up(acts); }
    }

    /// Forget what no snapshot from `oldest` on needs.
    fn prune(&self, acts: &mut Acts, oldest: u64) {
        let before = acts.size;
        while acts.all.front().map_or(false, |a| a.tag <= oldest) {
            let Some(act) = acts.all.pop_front() else { break; };
            let freed = lock(&act.rel.past).forget(&act, oldest);
            acts.size = acts.size.saturating_sub(freed);
        }
        self.meter.sub(before.saturating_sub(acts.size));
    }

    /// The next snapshot, which shows the store as it is. The caller keeps
    /// others from changing it.
    fn publish(self: &Arc<Self>, limit: usize) -> (u64, Arc<Pin>) {
        let mut acts = lock(&self.acts);
        acts.cap = (limit / 4).max(1 << 20);
        let at = acts.tag;
        acts.tag = at.saturating_add(1);
        let oldest = {
            let mut pins = lock(&self.pins);
            let held = pins.get(&at).copied().unwrap_or(0);
            pins.insert(at, held.saturating_add(1));
            pins.first_key_value().map_or(at, |p| *p.0)
        };
        let oldest = oldest.max(self.barrier.load(Ordering::Acquire).min(at));
        self.prune(&mut acts, oldest);
        (at, Arc::new(Pin { space: self.clone(), at }))
    }
}

impl Acts {
    fn add(&mut self, xid: u64, depth: usize, size: usize, rel: &Arc<Rel>, what: What) {
        self.size = self.size.saturating_add(size);
        self.all.push_back(Act { tag: self.tag, xid, depth, size, rel: rel.clone(), what });
    }

    fn tuple(&mut self, xid: u64, depth: usize, b: &Before) {
        let Some(rel) = self.files.get(&b.rel).cloned() else { return; };
        let mut past = lock(&rel.past);
        if let Some(used) = b.used() {
            let (block, slots) = (b.tid.0, b.slots());
            // Those that the page may get now without a word about each.
            let (from, to) = ((block, slots), (block, u16::MAX));
            let mut again: BTreeSet<Tid> = BTreeSet::new();
            again.extend(past.rows.range(from..=to).map(|r| *r.0));
            again.extend(past.names.range(from..=to).map(|r| *r.0));
            again.extend(past.moves.range(pack(from)..=pack(to)).filter_map(|m| unpack(*m.0)));
            for slot in used { if past.known((block, *slot)) { again.insert((block, *slot)); } }
            for tid in again { self.rename(&mut past, &rel, xid, depth, tid); }
            for slot in used { self.keep(&mut past, &rel, xid, depth, (block, *slot), None); }
            let tag = self.tag;
            let all = past.tails.entry(block).or_default();
            if !all.iter().any(|t| t.0 == tag && t.1 <= slots) {
                all.push((tag, slots));
                self.add(xid, depth, ENTRY, &rel, What::Tail(block));
            }
            return;
        }
        if b.row().is_none() && past.known(b.tid) { self.rename(&mut past, &rel, xid, depth, b.tid); }
        self.keep(&mut past, &rel, xid, depth, b.tid, b.row());
    }

    /// Keep the tuple at `tid`, unless the next snapshot sees another change
    /// before this one.
    fn keep(&mut self, past: &mut Past, rel: &Arc<Rel>, xid: u64, depth: usize, tid: Tid, tuple: Option<&[u8]>) {
        let tag = self.tag;
        if past.rows.get(&tid).and_then(|all| all.last()).map_or(false, |w| w.tag == tag) { return; }
        if past.tails.get(&tid.0).map_or(false, |all| all.iter().any(|t| t.0 == tag && t.1 <= tid.1)) { return; }
        let was = Was { tag, slot: past.slot(tid), bytes: tuple.map(|t| Arc::new(t.to_vec())) };
        past.rows.entry(tid).or_default().push(was);
        self.add(xid, depth, tuple.map_or(0, |t| t.len()).saturating_add(ENTRY), rel, What::Row(tid));
    }

    /// A new row comes to `tid`: it gets a name that no other had.
    fn rename(&mut self, past: &mut Past, rel: &Arc<Rel>, xid: u64, depth: usize, tid: Tid) {
        self.named = self.named.saturating_add(1);
        let (slot, tag) = (self.named, self.tag);
        let old = past.names.insert(tid, slot);
        past.moves.insert(slot, vec![(tag, tid)]);
        self.add(xid, depth, ENTRY, rel, What::Name(tid, old));
        self.add(xid, depth, ENTRY, rel, What::Move(slot, None));
    }

    fn pairs(&mut self, xid: u64, depth: usize, undo: &[u8]) -> Result<(), SqlError> {
        let Some(rel) = self.files.get(&crate::index::relation(undo)?).cloned() else { return Ok(()); };
        let (pairs, added) = crate::index::entries(undo)?;
        let mut past = lock(&rel.past);
        for (key, tid) in pairs {
            let pair = btree::packed(key, tid);
            let tag = self.tag;
            let all = past.pairs.entry(pair.clone()).or_default();
            if all.last().map_or(false, |p| p.0 == tag) { continue; }
            all.push((tag, !added));
            self.add(xid, depth, pair.len().saturating_mul(2).saturating_add(ENTRY), &rel, What::Pair(pair));
        }
        Ok(())
    }
}

impl Past {
    /// Take back what the last change added.
    fn revert(&mut self, act: &Act) {
        match &act.what {
            What::Row(tid) => {
                let left = self.rows.get_mut(tid).map_or(0, |all| { all.pop(); all.len() });
                if left == 0 { self.rows.remove(tid); }
            }
            What::Tail(block) => {
                let left = self.tails.get_mut(block).map_or(0, |all| { all.pop(); all.len() });
                if left == 0 { self.tails.remove(block); }
            }
            What::Pair(pair) => {
                let left = self.pairs.get_mut(pair).map_or(0, |all| { all.pop(); all.len() });
                if left == 0 { self.pairs.remove(pair); }
            }
            What::Name(tid, Some(old)) => { self.names.insert(*tid, *old); }
            What::Name(tid, None) => { self.names.remove(tid); }
            What::Move(slot, _) => {
                let left = self.moves.get_mut(slot).map_or(0, |all| { all.pop(); all.len() });
                if left == 0 { self.moves.remove(slot); }
            }
        }
    }

    /// Forget what no snapshot from `oldest` on needs of this. How many bytes
    /// that frees: names stay for as long as someone may ask for them.
    fn forget(&mut self, act: &Act, oldest: u64) -> usize {
        match &act.what {
            What::Row(tid) => {
                let left = self.rows.get_mut(tid).map_or(0, |all| { all.retain(|w| w.tag > oldest); all.len() });
                if left == 0 { self.rows.remove(tid); }
            }
            What::Tail(block) => {
                let left = self.tails.get_mut(block).map_or(0, |all| { all.retain(|t| t.0 > oldest); all.len() });
                if left == 0 { self.tails.remove(block); }
            }
            What::Pair(pair) => {
                let left = self.pairs.get_mut(pair).map_or(0, |all| { all.retain(|p| p.0 > oldest); all.len() });
                if left == 0 { self.pairs.remove(pair); }
            }
            What::Name(tid, old) => {
                // The place's first name counts for as long as it has any.
                let freed = if old.is_some() { ENTRY } else { 0 };
                // The row that had that name is gone if this was its last place.
                let old = old.unwrap_or(pack(*tid));
                let last = self.moves.get(&old).and_then(|all| all.last()).map(|m| m.1);
                if last != Some(*tid) || self.names.get(tid) == Some(&old) { return freed; }
                let count = self.moves.remove(&old).map_or(0, |all| all.len());
                return count.saturating_mul(ENTRY).saturating_add(freed);
            }
            What::Move(slot, from) => {
                let Some(all) = self.moves.get_mut(slot) else { return 0; };
                let passed = all.iter().filter(|m| m.0 <= oldest).count().saturating_sub(1);
                all.drain(..passed.min(all.len()));
                let last = all.last().map(|m| m.1);
                let freed = passed.saturating_mul(ENTRY);
                let Some(from) = from else { return freed; };
                // Nobody looks for it where it was before.
                if last == Some(*from) || self.names.get(from) != Some(slot) { return freed; }
                self.names.remove(from);
                return freed.saturating_add(ENTRY);
            }
        }
        act.size
    }
}

/// A relation of a snapshot.
#[derive(Clone)]
pub(crate) struct Seat {
    rel: Arc<Rel>,
    spec: Option<Arc<Spec>>,
    fills: Fills,
}

/// Edits of the transaction that has the snapshot. Rows with their marks.
type OwnRows = BTreeMap<Tid, Option<(u64, u64, Arc<Vec<u8>>)>>;
type OwnPairs = BTreeMap<Vec<u8>, bool>;

/// Bytes that a meter counts for as long as someone has them.
struct Weight {
    meter: Arc<Meter>,
    bytes: usize,
}

impl Weight {
    fn add(&mut self, bytes: usize) {
        self.meter.add(bytes);
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

impl Clone for Weight {
    fn clone(&self) -> Weight {
        self.meter.add(self.bytes);
        Weight { meter: self.meter.clone(), bytes: self.bytes }
    }
}

impl Drop for Weight {
    fn drop(&mut self) { self.meter.sub(self.bytes); }
}

#[derive(Clone)]
struct Own {
    rows: BTreeMap<u32, Arc<OwnRows>>,
    pairs: BTreeMap<u32, Arc<OwnPairs>>,
    weight: Weight,
}

/// A row as a snapshot has it: its identity's slot, the number of the version,
/// which is 0 for all that are committed, and its bytes.
pub(crate) type Row = (u64, u64, Bytes);

/// A snapshot. See the start of this file.
#[derive(Clone)]
pub(crate) struct Live {
    space: Arc<Space>,
    at: u64,
    _pin: Arc<Pin>,
    seats: Shelf<Seat>,
    own: Option<Own>,
    /// Someone has found that it can't be read any more.
    lost: Arc<AtomicBool>,
}

/// The tuples of a file as a snapshot has them.
struct Then<'a> { live: &'a Live, rel: &'a Rel }

impl Tuples for Then<'_> {
    fn tuple(&self, tid: Tid) -> Result<Option<Vec<u8>>, SqlError> {
        Ok(self.live.tuple(self.rel, tid)?.map(|t| Arc::unwrap_or_clone(t.1)))
    }
}

/// A scan that goes on until its reader has enough.
struct Reading<'a> {
    seat: &'a Seat,
    own: Option<&'a OwnRows>,
    over: Over<'a>,
    visit: &'a mut dyn FnMut(Tid, &[u8]) -> Result<bool, SqlError>,
}

impl Live {
    /// The first snapshot of a database, still without relations.
    pub(crate) fn first(meter: Arc<Meter>, limit: usize) -> Live {
        let space = Arc::new(Space::new(meter));
        let (at, pin) = space.publish(limit);
        Live { space, at, _pin: pin, seats: Shelf::default(), own: None, lost: Arc::default() }
    }

    /// What the changes are told to.
    pub(crate) fn space(&self) -> &Arc<Space> { &self.space }

    /// Whether the next snapshot can go on from this one, which has to be the
    /// last one of `space`.
    pub(crate) fn follows(&self, space: Option<&Arc<Space>>) -> bool {
        space.map_or(false, |s| Arc::ptr_eq(s, &self.space)) && self.own.is_none() && !lock(&self.space.acts).over
    }

    /// Show the store as it is now.
    pub(crate) fn advance(&mut self, limit: usize) {
        let (at, pin) = self.space.publish(limit);
        self.at = at;
        self._pin = pin;
        self.lost = Arc::default();
    }

    /// Whether both are snapshots of the same time and know the same rows.
    pub(crate) fn beside(&self, other: &Live) -> bool { Arc::ptr_eq(&self.space, &other.space) }

    /// Whether someone has tried to read it when that wasn't possible any more.
    pub(crate) fn has_failed(&self) -> bool { self.lost.load(Ordering::Acquire) }

    /// Whether it can't be read any more, as far as is known.
    pub(crate) fn is_lost(&self) -> bool {
        self.at < self.space.barrier.load(Ordering::Acquire) || self.lost.load(Ordering::Acquire)
    }

    fn gone(&self) -> SqlError {
        self.lost.store(true, Ordering::Release);
        full()
    }

    /// Have relation `rel`, which `heap` or `tree` holds in file `phys`.
    pub(crate) fn place(&mut self, rel: u32, phys: u32, heap: &Arc<Heap>, tree: Option<&Arc<Btree>>, fills: Fills) {
        let file = {
            let mut acts = lock(&self.space.acts);
            acts.files.entry(phys).or_insert_with(|| Arc::new(Rel {
                heap: if tree.is_none() { Some(heap.clone()) } else { None },
                tree: tree.cloned(),
                epoch: AtomicU64::new(0),
                past: Mutex::default(),
            })).clone()
        };
        let spec = tree.map(|t| Arc::new(t.specification().clone()));
        self.seats.insert(rel, Seat { rel: file, spec, fills });
    }

    /// Know these fills of a table.
    pub(crate) fn filled(&mut self, rel: u32, fills: Fills) {
        if self.seats.get(&rel).map_or(true, |seat| Arc::ptr_eq(&seat.fills, &fills)) { return; }
        if let Some(seat) = self.seats.get_mut(&rel) { seat.fills = fills; }
    }

    pub(crate) fn remove(&mut self, rel: u32) { self.seats.remove(&rel); }

    pub(crate) fn has_table(&self, rel: u32) -> bool { self.seats.get(&rel).map_or(false, |s| s.spec.is_none()) }

    pub(crate) fn spec(&self, index: u32) -> Option<&Arc<Spec>> { self.seats.get(&index)?.spec.as_ref() }

    pub(crate) fn tree(&self, index: u32) -> Option<&Arc<Btree>> { self.seats.get(&index)?.rel.tree.as_ref() }

    fn table(&self, rel: u32) -> Result<(&Seat, &Arc<Heap>), SqlError> {
        let seat = self.seats.get(&rel).ok_or_else(corrupt)?;
        Ok((seat, seat.rel.heap.as_ref().ok_or_else(corrupt)?))
    }

    fn index(&self, rel: u32) -> Result<(&Rel, &Arc<Btree>), SqlError> {
        let seat = self.seats.get(&rel).ok_or_else(corrupt)?;
        Ok((&seat.rel, seat.rel.tree.as_ref().ok_or_else(corrupt)?))
    }

    fn own_rows(&self, rel: u32) -> Option<&OwnRows> { self.own.as_ref()?.rows.get(&rel).map(|r| &**r) }

    fn own_pairs(&self, rel: u32) -> Option<&OwnPairs> { self.own.as_ref()?.pairs.get(&rel).map(|r| &**r) }

    /// What is kept of a file, if this snapshot can still be read.
    fn past<'a>(&self, rel: &'a Rel) -> Result<MutexGuard<'a, Past>, SqlError> {
        let past = lock(&rel.past);
        if past.dead || self.at < self.space.barrier.load(Ordering::Acquire) { return Err(self.gone()); }
        Ok(past)
    }

    /// The tuple at `tid`, and the identity of the row that has it.
    fn tuple(&self, rel: &Rel, tid: Tid) -> Result<Option<(u64, Arc<Vec<u8>>)>, SqlError> {
        let heap = rel.heap.as_ref().ok_or_else(corrupt)?;
        loop {
            let epoch = rel.epoch();
            let read = heap.get(tid);
            let past = self.past(rel)?;
            if let Some(was) = past.was(tid, self.at) { return Ok(was); }
            if rel.epoch() != epoch { continue; }
            let slot = past.slot(tid);
            drop(past);
            return Ok(read?.map(|bytes| (slot, Arc::new(bytes))));
        }
    }

    /// The row at `tid`.
    pub(crate) fn row(&self, rel: u32, tid: Tid) -> Result<Option<Row>, SqlError> {
        if let Some(own) = self.own_rows(rel).and_then(|own| own.get(&tid)) {
            return Ok(own.as_ref().map(|(slot, version, bytes)| (*slot, *version, Bytes::whole(bytes.clone()))));
        }
        // Only new rows of the transaction have such places.
        if crate::private::synthetic(tid) { return Ok(None); }
        let (seat, _) = self.table(rel)?;
        let Some((slot, tuple)) = self.tuple(&seat.rel, tid)? else { return Ok(None); };
        if is_part(&tuple) { return Ok(None); }
        let whole = if is_long(&tuple) { Arc::new(join(&Then { live: self, rel: &seat.rel }, &tuple)?) } else { tuple };
        let made = if seat.fills.is_empty() { None } else { Over::new(&seat.fills).row(tid, &whole)? };
        Ok(Some((slot, 0, Bytes::whole(made.map_or(whole, Arc::new)))))
    }

    /// The slot of the identity of the row at `tid`, and the number of its version.
    pub(crate) fn mark(&self, rel: u32, tid: Tid) -> Result<Option<(u64, u64)>, SqlError> {
        if let Some(own) = self.own_rows(rel).and_then(|own| own.get(&tid)) {
            return Ok(own.as_ref().map(|(slot, version, _)| (*slot, *version)));
        }
        if crate::private::synthetic(tid) { return Ok(None); }
        let (seat, _) = self.table(rel)?;
        Ok(self.tuple(&seat.rel, tid)?.filter(|t| !is_part(&t.1)).map(|t| (t.0, 0)))
    }

    /// Where the row with this identity is.
    pub(crate) fn find(&self, rel: u32, slot: u64) -> Result<Option<(Tid, Row)>, SqlError> {
        if let Some(own) = self.own_rows(rel) {
            for (tid, row) in own {
                if let Some((s, version, bytes)) = row {
                    if *s == slot { return Ok(Some((*tid, (*s, *version, Bytes::whole(bytes.clone()))))); }
                }
            }
        }
        let (seat, _) = self.table(rel)?;
        let place = self.past(&seat.rel)?.place(slot, self.at);
        let Some(tid) = place else { return Ok(None); };
        Ok(self.row(rel, tid)?.filter(|row| row.0 == slot).map(|row| (tid, row)))
    }

    /// Whether the row at `tid` is the same one in the same version for
    /// `other`. It is there in one of them.
    fn alike(&self, other: &Live, rel: u32, tid: Tid) -> Result<bool, SqlError> {
        let of = |live: &Live| live.own_rows(rel).and_then(|own| own.get(&tid)).map(|own| own.as_ref().map(|o| (o.0, o.1)));
        match (of(self), of(other)) {
            (None, None) => {}
            (a, b) => return Ok(a == b),
        }
        if self.at == other.at { return Ok(true); }
        let (seat, _) = self.table(rel)?;
        let past = self.past(&seat.rel)?;
        Ok(!past.changed(tid, self.at.min(other.at), self.at.max(other.at)))
    }

    /// What became of the row that `prior` has at `tid` with the slot `slot`.
    pub(crate) fn pursue(&self, prior: &Live, rel: u32, tid: Tid, slot: u64) -> Result<Fate, SqlError> {
        if self.alike(prior, rel, tid)? { return Ok(Fate::Same); }
        Ok(match self.find(rel, slot)? {
            Some((at, row)) => Fate::Newer(at, row.2),
            None => Fate::Gone,
        })
    }

    /// Whether `other` has this snapshot's version of the row at `tid`.
    pub(crate) fn same_version(&self, other: &Live, rel: u32, tid: Tid) -> Result<bool, SqlError> {
        Ok(self.beside(other) && self.alike(other, rel, tid)? && self.mark(rel, tid)?.is_some())
    }

    /// Visit the rows of the blocks from `from` on and before `to`.
    pub(crate) fn visit(&self, rel: u32, from: u32, to: Option<u32>, visit: &mut dyn FnMut(Tid, &[u8]) -> Result<bool, SqlError>)
        -> Result<(), SqlError> {
        let (seat, heap) = self.table(rel)?;
        let epoch = seat.rel.epoch();
        let count = match heap.pages() {
            Ok(n) => n,
            Err(e) => { drop(self.past(&seat.rel)?); return Err(e); }
        };
        let end = to.map_or(count, |to| to.min(count));
        let mut reading = Reading { seat, own: self.own_rows(rel), over: Over::new(&seat.fills), visit };
        let mut enough = false;
        if from == 0 && to.is_none() {
            let done = heap.each_page(count, &mut |n, page| {
                if self.page(&mut reading, n, Some((page, epoch)))? { return Ok(()); }
                enough = true;
                Err(full())
            });
            if enough { return Ok(()); }
            match done {
                Ok(true) => return self.behind(&mut reading, count, None),
                Ok(false) => {}
                Err(e) => { drop(self.past(&seat.rel)?); return Err(e); }
            }
        }
        for n in from..end {
            if !self.page(&mut reading, n, None)? { return Ok(()); }
        }
        self.behind(&mut reading, end.max(from), to)
    }

    /// Visit rows on pages that the file doesn't have: new ones of the
    /// transaction, and some that it had.
    fn behind(&self, reading: &mut Reading<'_>, from: u32, to: Option<u32>) -> Result<(), SqlError> {
        let mut next = Some(from);
        while let Some(n) = next {
            let own = reading.own.and_then(|own| own.range((n, 0)..).next()).map(|r| r.0.0);
            let had = self.past(&reading.seat.rel)?.rows.range((n, 0)..).next().map(|r| r.0.0);
            let Some(block) = [own, had].into_iter().flatten().min() else { return Ok(()); };
            if to.map_or(false, |to| block >= to) || !self.page(reading, block, None)? { return Ok(()); }
            next = block.checked_add(1);
        }
        Ok(())
    }

    /// Visit the rows of one page, `given` as it was at some time after the
    /// file had that epoch. False if the reader has enough.
    fn page(&self, reading: &mut Reading<'_>, n: u32, given: Option<(&Page, u64)>) -> Result<bool, SqlError> {
        let Reading { seat, own, over, visit } = reading;
        let rel = &*seat.rel;
        let heap = rel.heap.as_ref().ok_or_else(corrupt)?;
        let mut given = given;
        let mut read = None;
        let (mut puts, end) = loop {
            let epoch = match given {
                Some((_, epoch)) => epoch,
                None => {
                    let epoch = rel.epoch();
                    read = match heap.page(n) {
                        Ok(page) => page,
                        Err(e) => { drop(self.past(rel)?); return Err(e); }
                    };
                    epoch
                }
            };
            let past = self.past(rel)?;
            if rel.epoch() == epoch { break past.page(n, self.at); }
            given = None;
        };
        let page = match given { Some((page, _)) => Some(page), None => read.as_deref() };
        if let Some(own) = own {
            for (tid, row) in own.range((n, 0)..=(n, u16::MAX)) {
                puts.insert(tid.1, Put::Row(row.as_ref().map(|r| r.2.clone())));
            }
        }
        let mut puts = puts.into_iter().peekable();
        let mut tuple = |slot: u16, tuple: &[u8], own: bool| -> Result<bool, SqlError> {
            // It has what fills gave the row that it replaces.
            if own { return visit((n, slot), tuple); }
            if is_part(tuple) { return Ok(true); }
            let whole = if is_long(tuple) { Some(join(&Then { live: self, rel }, tuple)?) } else { None };
            let row = whole.as_deref().unwrap_or(tuple);
            let made = over.row((n, slot), row)?;
            visit((n, slot), made.as_deref().unwrap_or(row))
        };
        // The rows that aren't there, one after the other between the others.
        let mut enough = false;
        if let Some(page) = page {
            if storage::page::header(page)?.page_type == storage::page::HEAP {
                storage::heap_page::visit(page, |slot, bytes| {
                    while !enough {
                        let Some((at, put)) = puts.next_if(|p| p.0 <= slot) else { break; };
                        let more = match &put {
                            Put::Tuple(Some(bytes)) => tuple(at, bytes, false)?,
                            Put::Row(Some(bytes)) => tuple(at, bytes, true)?,
                            _ => true,
                        };
                        enough = !more;
                        if at == slot { return Ok(()); }
                    }
                    if !enough && u32::from(slot) < end { enough = !tuple(slot, bytes, false)?; }
                    Ok(())
                })?;
            }
        }
        for (at, put) in puts {
            if enough { break; }
            let more = match &put {
                Put::Tuple(Some(bytes)) => tuple(at, bytes, false)?,
                Put::Row(Some(bytes)) => tuple(at, bytes, true)?,
                _ => true,
            };
            enough = !more;
        }
        Ok(!enough)
    }

    /// Up to about `most` pairs from `lo` on and before `hi`, or from the other
    /// end, in the order in which they are read, and how far they go: None if
    /// these are all.
    fn stretch(&self, index: u32, lo: &[u8], hi: Option<&[u8]>, backward: bool, most: usize) -> Result<(Vec<Vec<u8>>, Option<Vec<u8>>), SqlError> {
        if hi.map_or(false, |hi| hi <= lo) { return Ok((Vec::new(), None)); }
        let (rel, tree) = self.index(index)?;
        let direction = if backward { Direction::Backward } else { Direction::Forward };
        loop {
            let epoch = rel.epoch();
            let read = tree.batch(lo, hi, direction, most);
            let past = self.past(rel)?;
            if rel.epoch() != epoch { continue; }
            let (pairs, all) = read?;
            let last = if all { None } else { pairs.last().cloned() };
            let own = self.own_pairs(index).filter(|own| !own.is_empty());
            if past.pairs.is_empty() && own.is_none() { return Ok((pairs, last)); }
            // The part that has been read.
            let from = if backward { last.as_deref().unwrap_or(lo) } else { lo }.to_vec();
            let to = match (&last, hi) {
                (Some(last), _) if !backward => To::Included(last.clone()),
                (_, Some(hi)) => To::Excluded(hi.to_vec()),
                (_, None) => To::Unbounded,
            };
            let span = (To::Included(from), to);
            let mut others: Vec<(Vec<u8>, bool)> = Vec::new();
            for (pair, all) in past.pairs.range(span.clone()) {
                if let Some(was) = all.iter().find(|p| p.0 > self.at) { others.push((pair.clone(), was.1)); }
            }
            drop(past);
            if let Some(own) = own {
                for (pair, there) in own.range(span) { others.push((pair.clone(), *there)); }
            }
            if others.is_empty() { return Ok((pairs, last)); }
            let mut pairs: BTreeSet<Vec<u8>> = pairs.into_iter().collect();
            for (pair, there) in others { if there { pairs.insert(pair); } else { pairs.remove(&pair); } }
            let pairs = if backward { pairs.into_iter().rev().collect() } else { pairs.into_iter().collect() };
            return Ok((pairs, last));
        }
    }

    /// Visit the pairs from `lo` on and before `hi`.
    pub(crate) fn range(&self, index: u32, lo: Vec<u8>, hi: Option<Vec<u8>>, backward: bool, visit: &mut dyn FnMut(&[u8], Tid) -> Result<bool, SqlError>)
        -> Result<(), SqlError> {
        let (mut lo, mut hi) = (lo, hi);
        let mut most = FEW;
        loop {
            let (pairs, last) = self.stretch(index, &lo, hi.as_deref(), backward, most)?;
            for pair in &pairs {
                let (key, tid) = btree::unpacked(pair)?;
                if !visit(key, tid)? { return Ok(()); }
            }
            let Some(mut last) = last else { return Ok(()); };
            if backward { hi = Some(last); } else { last.push(0); lo = last; }
            most = most.saturating_mul(2).min(MANY);
        }
    }

    /// The address that `index` holds first among the keys that begin with
    /// this one, or under exactly this one.
    pub(crate) fn sought(&self, index: u32, key: &[u8], exactly: bool) -> Result<Option<Tid>, SqlError> {
        let mut found = None;
        self.range(index, key.to_vec(), btree::after(key.to_vec()), false, &mut |k, tid| {
            if !exactly || k == key { found = Some(tid); }
            Ok(exactly && k < key)
        })?;
        Ok(found)
    }

    /// Whether an index has none of `keys`, which are in order.
    pub(crate) fn lacks(&self, index: u32, keys: &[&[u8]]) -> Result<bool, SqlError> {
        let (rel, tree) = self.index(index)?;
        if self.own_pairs(index).map_or(true, |own| own.is_empty()) {
            let epoch = rel.epoch();
            let lacks = tree.lacks(keys);
            let past = self.past(rel)?;
            if rel.epoch() == epoch {
                if past.pairs.is_empty() { return lacks; }
                // Without those that have gone since.
                if lacks? { return Ok(!keys.iter().any(|key| past.had(*key, self.at))); }
            }
        }
        for key in keys {
            if self.sought(index, *key, true)?.is_some() { return Ok(false); }
        }
        Ok(true)
    }

    /// Have an edit of the transaction. `next` is the last number that a row
    /// or a version of it got. False if it is one that this can't hold.
    pub(crate) fn stage(&mut self, edit: &Edit, next: &mut u64, meter: &Arc<Meter>) -> Result<bool, SqlError> {
        let (rel, slot) = match edit {
            Edit::Row(rel, Some(tid), _) => (*rel, self.slot(*rel, *tid)?),
            Edit::Row(rel, None, _) => {
                *next = next.saturating_add(1);
                (*rel, *next)
            }
            Edit::Pair(rel, ..) => (*rel, 0),
            _ => return Ok(false),
        };
        let own = self.own.get_or_insert_with(|| Own { rows: BTreeMap::new(), pairs: BTreeMap::new(), weight: Weight { meter: meter.clone(), bytes: 0 } });
        match edit {
            Edit::Row(_, old, new) => {
                let rows = Arc::make_mut(own.rows.entry(rel).or_default());
                if let Some(tid) = old { rows.insert(*tid, None); }
                own.weight.add(ENTRY);
                if let Some((tid, bytes)) = new {
                    *next = next.saturating_add(1);
                    rows.insert(*tid, Some((slot, *next, bytes.clone())));
                    own.weight.add(bytes.len());
                }
            }
            Edit::Pair(_, key, tid, add) => {
                let pair = btree::packed(key.clone(), *tid);
                own.weight.add(pair.len().saturating_add(ENTRY));
                Arc::make_mut(own.pairs.entry(rel).or_default()).insert(pair, *add);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The identity of the row that is known to be at `tid`.
    fn slot(&self, rel: u32, tid: Tid) -> Result<u64, SqlError> {
        if let Some(Some(own)) = self.own_rows(rel).and_then(|own| own.get(&tid)) { return Ok(own.0); }
        let (seat, _) = self.table(rel)?;
        let past = self.past(&seat.rel)?;
        Ok(match past.was(tid, self.at) { Some(Some(was)) => was.0, _ => past.slot(tid) })
    }

    /// Take over the edits of `own`, a snapshot of the same transaction.
    /// Others have changed none of its rows since. False if it can't.
    pub(crate) fn adopt(&mut self, own: &Live, meter: &Arc<Meter>) -> bool {
        if !self.beside(own) || self.own.is_some() { return false; }
        self.own = own.own.clone();
        if let Some(own) = &mut self.own {
            let mut weight = Weight { meter: meter.clone(), bytes: 0 };
            weight.add(own.weight.bytes);
            own.weight = weight;
        }
        true
    }
}
