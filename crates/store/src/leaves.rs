//! The sorted, shared leaves of a snapshot image, and the memory they take.
//!
//! A published leaf never changes: a writer copies it first. So what it holds
//! can be in memory, in the scratch file or in both, and a root that is over
//! its budget only has to forget the leaves that nobody has read lately.
use crate::bytes::{block, Bytes, Key, CHUNK, LONG, OWNER};
use crate::scratch::{Place, Scratch};
use crate::{corrupt, SqlError, Tid};
use crate::codec::Input;
use columns::Column;
use std::cmp::Ordering as Order;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
mod filled;
use filled::{Filled, Piece};
mod strips;
pub(crate) use strips::{Haste, Run};
pub use strips::{Hints, Whole};
use strips::{Lists, Rack, Slot, Strips, STRIPS};

fn full() -> SqlError { SqlError::new("53200", "snapshot budget exhausted".to_string()) }
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_,T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// The same for the only one who has it.
fn inside<T>(m: &mut Mutex<T>) -> &mut T {
    match m.get_mut() { Ok(x) => x, Err(e) => e.into_inner() }
}

/// A leaf is split beyond this many entries or bytes.
pub(crate) const ENTRIES: usize = 128;
const BYTES: usize = 256 * 1024;
/// A leaf notes this many changes beside its entries before it copies them.
const NOTES: usize = 16;
/// With so many, they go in their places if that takes no copy.
const SOME: usize = 8;
/// Nor do the entries that such changes replaced keep more than this in memory.
const STALE: usize = 16 * 1024;
/// What a leaf takes when its entries are in the scratch file only, with its
/// places in the twig and in the ring of the cache.
pub(crate) const SHELL: usize = 336;

/// Memory held by all live roots. A leaf is charged once however many
/// roots share it: when it is built, copied or read back, and released on
/// its last drop or when its entries leave memory. Pinned old roots
/// therefore cost only the leaves they no longer share with newer ones.
///
/// A private write set has its own meter, so it never consumes the reader
/// budget. Its parent is the pool shared by all private sets; `cap`
/// bounds that pool.
pub(crate) struct Meter {
    live: AtomicUsize,
    peak: Mutex<usize>,
    pub(crate) parent: Option<Arc<Meter>>,
    pub(crate) cap: usize,
}

impl Meter {
    pub(crate) fn new(cap: usize, parent: Option<Arc<Meter>>) -> Meter {
        Meter { live: AtomicUsize::new(0), peak: Mutex::new(0), parent, cap }
    }

    pub(crate) fn add(&self, n: usize) {
        self.live.fetch_add(n, Ordering::Relaxed);
        if let Some(p) = &self.parent { p.add(n); }
    }
    pub(crate) fn sub(&self, n: usize) {
        self.live.fetch_sub(n, Ordering::Relaxed);
        if let Some(p) = &self.parent { p.sub(n); }
    }
    /// The bytes in use, and an eighth for the allocator: its pages are never
    /// quite full, and those that become empty stay for reuse.
    pub(crate) fn live(&self) -> usize {
        let bytes = self.live.load(Ordering::Relaxed);
        bytes.saturating_add(bytes / 8)
    }
    pub(crate) fn peak(&self) -> usize { *lock(&self.peak) }
    pub(crate) fn note_peak(&self) {
        let live = self.live();
        let mut peak = lock(&self.peak);
        *peak = (*peak).max(live);
        drop(peak);
        if let Some(p) = &self.parent { p.note_peak(); }
    }
}

/// One entry of a leaf.
pub(crate) trait Entry: Clone + Send + Sync {
    type Key: Ord + Clone + Send + Sync;
    fn key(&self) -> &Self::Key;
    /// About what it takes in a packed leaf. It depends on nothing but the
    /// entry, so that an image can add it and take it away again. What a leaf
    /// is charged is measured (`measure`).
    fn weight(&self) -> usize;
    /// The number of the change that made it, 0 where nobody asks.
    fn version(&self) -> u64;
    /// Go on as what `old` was, whose place it takes: a row keeps its number.
    fn succeed(&mut self, _old: &Self) {}
    /// Take this number for its version.
    fn number(&mut self, _version: u64) {}
    /// What it has in a buffer.
    fn bytes(&self) -> Option<&Bytes>;
    /// A number that never falls from one key to a later one.
    fn head(key: &Self::Key) -> u64;
    /// About where the key with the head `x` is among `n` entries, if the last
    /// one has the head `hi` and the one before the first has `lo`.
    fn guess(lo: u64, hi: u64, n: usize, x: u64) -> usize;
    /// Where the row is that it stands for.
    fn address(&self) -> Tid;
    /// Have the same bytes in another buffer.
    fn put(&mut self, bytes: Bytes);
    fn write(&self, out: &mut Vec<u8>);
    /// Read what `write` wrote. `from` is at the end of `all`.
    fn read(from: &mut Input, all: &Arc<Vec<u8>>) -> Result<Self,SqlError>;
    fn hold(leaf: &Arc<Leaf<Self>>) -> Held;
    /// The entries of a leaf after fills (leaves/filled.rs). Only rows have any.
    fn fill(_items: &[Self], _pieces: &[Piece]) -> Result<Vec<Self>,SqlError> { Err(corrupt()) }
}

/// An entry as a load brings it, with an allocation of its own.
pub(crate) trait Loose {
    type Entry: Entry;
    fn entry(self) -> Self::Entry;
}

/// The slot of a row's identity, the number of the change that made this
/// version of it, and its encoded values. The rest of the identity is the same
/// for all rows of a relation in an image (`SnapshotGuard::identity`), so none has it.
pub(crate) type Row = (Tid,(u64,u64,Arc<Vec<u8>>));
pub(crate) type Pair = ((Vec<u8>,Tid),());
/// The same as leaves have them.
pub(crate) type RowEntry = (Tid,(u64,u64,Bytes));
pub(crate) type PairEntry = ((Key,Tid),());

impl Loose for Row {
    type Entry = RowEntry;
    fn entry(self) -> RowEntry {
        let (tid,(slot,version,bytes)) = self;
        (tid,(slot,version,Bytes::whole(bytes)))
    }
}

impl Loose for Pair {
    type Entry = PairEntry;
    fn entry(self) -> PairEntry { ((Key::of(&self.0.0),self.0.1),()) }
}

impl Loose for RowEntry {
    type Entry = RowEntry;
    fn entry(self) -> RowEntry { self }
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn put_tid(out: &mut Vec<u8>, tid: Tid) {
    out.extend_from_slice(&tid.0.to_le_bytes());
    out.extend_from_slice(&tid.1.to_le_bytes());
}

/// The next bytes of `from`, which is at the end of `all`, and where they are.
fn take_bytes<'a>(from: &mut Input<'a>, all: &[u8]) -> Result<(usize,&'a [u8]),SqlError> {
    let len = usize::try_from(from.long()?).map_err(|_| corrupt())?;
    let at = all.len().checked_sub(from.0.len()).ok_or_else(corrupt)?;
    Ok((at,from.take(len)?))
}

fn take_tid(from: &mut Input) -> Result<Tid,SqlError> { Ok((from.word()?,from.short()?)) }

impl Entry for RowEntry {
    type Key = Tid;
    fn key(&self) -> &Tid { &self.0 }
    fn weight(&self) -> usize { self.1.2.len().saturating_add(48) }
    fn version(&self) -> u64 { self.1.1 }
    fn succeed(&mut self, old: &RowEntry) { self.1.0 = old.1.0; }
    fn number(&mut self, version: u64) { self.1.1 = version; }
    fn bytes(&self) -> Option<&Bytes> { Some(&self.1.2) }
    #[inline]
    fn head(key: &Tid) -> u64 { u64::from(key.0) << 16 | u64::from(key.1) }
    /// The rows of a table that was loaded fill page after page, each with as
    /// many as the others.
    #[inline]
    fn guess(lo: u64, hi: u64, n: usize, x: u64) -> usize {
        let (first,slot) = (lo >> 16,lo & 0xffff);
        let pages = (hi >> 16).saturating_sub(first);
        let each = (n as u64).saturating_add(slot).saturating_sub(hi & 0xffff).checked_div(pages).unwrap_or(0);
        let place = (x >> 16).saturating_sub(first).saturating_mul(each).saturating_add(x & 0xffff);
        place.saturating_sub(slot).saturating_sub(1) as usize
    }
    fn address(&self) -> Tid { self.0 }
    fn put(&mut self, bytes: Bytes) { self.1.2 = bytes; }
    fn write(&self, out: &mut Vec<u8>) {
        let (slot,version,bytes) = &self.1;
        put_tid(out,self.0);
        out.extend_from_slice(&slot.to_le_bytes());
        out.extend_from_slice(&version.to_le_bytes());
        put_bytes(out,bytes.as_slice());
    }
    fn read(from: &mut Input, all: &Arc<Vec<u8>>) -> Result<RowEntry,SqlError> {
        let tid = take_tid(from)?;
        let (slot,version) = (from.long()?,from.long()?);
        let (at,bytes) = take_bytes(from,all)?;
        Ok((tid,(slot,version,Bytes::part(all.clone(),at,bytes.len()))))
    }
    fn hold(leaf: &Arc<Leaf<RowEntry>>) -> Held { Held::Rows(Arc::downgrade(leaf)) }
    fn fill(items: &[RowEntry], pieces: &[Piece]) -> Result<Vec<RowEntry>,SqlError> { filled::put_together(items,pieces) }
}

impl Entry for PairEntry {
    type Key = (Key,Tid);
    fn key(&self) -> &(Key,Tid) { &self.0 }
    fn weight(&self) -> usize { self.0.0.bytes().map_or(0,|b| b.len()).saturating_add(36) }
    fn version(&self) -> u64 { 0 }
    fn bytes(&self) -> Option<&Bytes> { self.0.0.bytes() }
    #[inline]
    fn head(key: &(Key,Tid)) -> u64 { key.0.head() }
    #[inline]
    fn guess(lo: u64, hi: u64, n: usize, x: u64) -> usize { between(lo,hi,n,x).saturating_sub(1) }
    fn address(&self) -> Tid { self.0.1 }
    fn put(&mut self, bytes: Bytes) { self.0.0 = Key::There(bytes); }
    fn write(&self, out: &mut Vec<u8>) {
        put_bytes(out,self.0.0.as_slice());
        put_tid(out,self.0.1);
    }
    fn read(from: &mut Input, all: &Arc<Vec<u8>>) -> Result<PairEntry,SqlError> {
        let (_,key) = take_bytes(from,all)?;
        let key = Key::of(key);
        Ok(((key,take_tid(from)?),()))
    }
    fn hold(leaf: &Arc<Leaf<PairEntry>>) -> Held { Held::Pairs(Arc::downgrade(leaf)) }
}

/// What entries take in memory, and how much of that `pack` would save.
fn measure<T: Entry>(items: &Vec<T>) -> (usize,usize) {
    let size = std::mem::size_of::<T>();
    let room = block(items.capacity().saturating_mul(size));
    let mut held = room.saturating_add(OWNER);
    let mut spare = room.saturating_sub(block(items.len().saturating_mul(size)));
    // Those that share a buffer are neighbors.
    let mut last: Option<&Arc<Vec<u8>>> = None;
    for e in items {
        let Some(bytes) = e.bytes() else { continue; };
        let len = bytes.len();
        if let Some(of) = bytes.shared() {
            if !last.is_some_and(|l| Arc::ptr_eq(l,of)) {
                let takes = block(of.capacity());
                held = held.saturating_add(takes).saturating_add(OWNER);
                spare = spare.saturating_add(of.len());
                last = Some(of);
            }
            spare = spare.saturating_sub(len);
        } else {
            let own = bytes.own();
            held = held.saturating_add(own);
            let least = if len > LONG { block(len).saturating_add(OWNER) } else { len };
            spare = spare.saturating_add(own.saturating_sub(least));
        }
    }
    (held,spare)
}

/// Put short bytes one after the other into few buffers, and give up what the
/// vector has beyond `room` more entries.
fn pack<T: Entry>(items: &mut Vec<T>, room: usize) {
    // `shrink_to_fit` may leave them in the block that they have.
    if vector(items) > block(items.len().saturating_add(room).saturating_mul(std::mem::size_of::<T>())) {
        let mut exact = Vec::with_capacity(items.len());
        exact.append(items);
        *items = exact;
    }
    // Take the bytes out first: then the buffers that they were in are free to
    // take them again, unless others hold them too.
    let mut size = 0usize;
    for e in items.iter() {
        let len = e.bytes().map_or(0,|b| b.len());
        if len <= LONG { size = size.saturating_add(len); }
    }
    let mut all: Vec<u8> = Vec::with_capacity(size);
    let mut old: Vec<Arc<Vec<u8>>> = Vec::new();
    let none = Arc::new(Vec::new());
    for e in items.iter_mut() {
        let Some(b) = e.bytes() else { continue; };
        let len = b.len();
        if len > LONG {
            if b.shared().is_some() || b.own() > block(len).saturating_add(OWNER) {
                let own = Bytes::whole(Arc::new(b.as_slice().to_vec()));
                e.put(own);
            }
            continue;
        }
        all.extend_from_slice(b.as_slice());
        // Those that share a buffer are neighbors.
        if let Some(of) = b.shared() {
            if !old.last().is_some_and(|o| Arc::ptr_eq(o,of)) { old.push(of.clone()); }
        }
        e.put(Bytes::part(none.clone(),0,len));
    }
    spread(items,&all,&none,&mut old);
}

/// Give the short bytes of these entries, which lie one after the other in
/// `all`, buffers that neighbors share. `old` has some that may be free.
fn spread<T: Entry>(items: &mut [T], all: &[u8], none: &Arc<Vec<u8>>, old: &mut Vec<Arc<Vec<u8>>>) {
    let mut left = all;
    let mut rest = items;
    loop {
        let (mut count,mut size) = (0usize,0usize);
        for e in rest.iter() {
            let len = e.bytes().map_or(0,|b| b.len());
            if len <= LONG {
                if size.saturating_add(len) > CHUNK { break; }
                size = size.saturating_add(len);
            }
            count = count.saturating_add(1);
        }
        let Some((some,more)) = std::mem::take(&mut rest).split_at_mut_checked(count) else { return; };
        if some.is_empty() { return; }
        rest = more;
        let Some((these,others)) = left.split_at_checked(size) else { return; };
        left = others;
        let of = if size == 0 { none.clone() } else { refill(old,these) };
        let mut from = 0usize;
        for e in some {
            let len = match e.bytes() { Some(b) if b.len() <= LONG => b.len(), _ => continue };
            e.put(Bytes::part(of.clone(),from,len));
            from = from.saturating_add(len);
        }
    }
}

/// `bytes` in a buffer of `old` that nobody else holds and that is about as
/// large, or in a new one. A leaf that is changed again and again so keeps its
/// memory: new blocks each time would leave the old ones as holes between
/// those of other leaves, where nothing else fits.
fn refill(old: &mut Vec<Arc<Vec<u8>>>, bytes: &[u8]) -> Arc<Vec<u8>> {
    let takes = block(bytes.len());
    for of in old.iter_mut() {
        let has = block(of.capacity());
        if of.capacity() < bytes.len() || has.saturating_sub(takes) > has / 8 { continue; }
        let Some(buffer) = Arc::get_mut(of) else { continue; };
        buffer.clear();
        buffer.extend_from_slice(bytes);
        return of.clone();
    }
    // All of the block, so that they fit again when they get a little longer.
    let mut new = Vec::with_capacity(takes);
    new.extend_from_slice(bytes);
    Arc::new(new)
}

/// Pack entries if that saves an eighth or more. Returns what they take.
fn tidy<T: Entry>(items: &mut Vec<T>) -> usize {
    let (held,spare) = measure(items);
    if spare <= held / 8 { return held; }
    pack(items,0);
    measure(items).0
}

/// The same for entries that stay in their vector. They go into the buffers
/// that they were in, so it is worth it for less.
fn tidy_here<T: Entry>(items: &mut Vec<T>) -> usize {
    let (held,spare) = measure(items);
    if spare <= held / 16 { return held; }
    pack(items,NOTES);
    measure(items).0
}

/// What an entry takes beside a shared buffer.
fn own<T: Entry>(e: &T) -> usize { e.bytes().map_or(0,|b| b.own()) }

/// What the buffer of a vector takes.
fn vector<T>(v: &Vec<T>) -> usize { block(v.capacity().saturating_mul(std::mem::size_of::<T>())) }

/// A published leaf with its entries in memory, without keeping it alive.
pub(crate) enum Held {
    Rows(Weak<Leaf<RowEntry>>),
    Pairs(Weak<Leaf<PairEntry>>),
}

/// What became of a leaf whose turn it was. `Full`: the file has no room for it.
enum Turn { Out, Stays, Full }

impl Held {
    fn alive(&self) -> bool {
        match self { Held::Rows(l) => l.strong_count() != 0, Held::Pairs(l) => l.strong_count() != 0 }
    }
    fn turn(&self, scratch: Option<&Scratch>) -> Turn {
        match self {
            Held::Rows(l) => l.upgrade().map_or(Turn::Out, |l| l.turn(scratch)),
            Held::Pairs(l) => l.upgrade().map_or(Turn::Out, |l| l.turn(scratch)),
        }
    }
}

#[derive(Default)]
struct Ring {
    held: VecDeque<Held>,
    /// Look for the dead ones at this length.
    sweep: usize,
}

/// The published leaves of one database, and which of them to forget.
pub(crate) struct Cache {
    pub(crate) meter: Arc<Meter>,
    pub(crate) share: Arc<AtomicUsize>,
    pub(crate) scratch: Option<Arc<Scratch>>,
    ring: Mutex<Ring>,
    broken: AtomicBool,
    /// The strips have a share of their own.
    rack: Rack,
}

impl Cache {
    pub(crate) fn new(meter: Arc<Meter>, share: Arc<AtomicUsize>, scratch: Option<Arc<Scratch>>) -> Cache {
        Cache { meter, share, scratch, ring: Mutex::default(), broken: AtomicBool::new(false), rack: Rack::default() }
    }

    /// Strips go to this file and not to the one of the leaves, which has to
    /// have room for an image.
    pub(crate) fn stowing(mut self, file: Option<Arc<Scratch>>) -> Cache { self.rack.file = file; self }

    pub(crate) fn stow(&self) -> Option<Arc<Scratch>> { self.rack.file.clone() }

    /// The bytes that this file takes.
    pub(crate) fn stowed(&self) -> u64 { self.rack.file.as_ref().map_or(0, |s| s.size()) }

    /// Whether a leaf could not be read back since the last time this was
    /// asked. The image that needs it has to be built again.
    pub(crate) fn failed(&self) -> bool { self.broken.swap(false,Ordering::Relaxed) }

    /// Whether fewer than `spare` bytes are left.
    fn over(&self, spare: usize) -> bool {
        self.meter.live().saturating_add(spare) > self.share.load(Ordering::Relaxed)
            || self.meter.parent.as_ref().map_or(false, |p| p.live().saturating_add(spare) > p.cap)
    }

    fn enter(&self, leaf: Held) {
        // Without a scratch file nothing ever leaves.
        if self.scratch.is_none() { return; }
        let mut ring = lock(&self.ring);
        ring.held.push_back(leaf);
        if ring.held.len() > ring.sweep {
            ring.held.retain(|l| l.alive());
            ring.sweep = ring.held.len().saturating_mul(2).saturating_add(1024);
        }
    }

    /// Forget leaves that nobody has read lately until the budget has some
    /// room again. False if it is still exceeded.
    pub(crate) fn trim(&self) -> bool {
        if !self.over(0) { return true; }
        if self.scratch.is_none() { return false; }
        // Strips that take more than their share go before any leaf.
        self.rack.cut(self.share.load(Ordering::Relaxed) / STRIPS);
        // Once it is full, only leaves that it already holds can go, and a
        // reader doesn't look through all of them each time.
        let mut scratch = self.scratch.as_deref();
        let spare = self.share.load(Ordering::Relaxed) / 32;
        // Twice around: the first time takes the marks of recent use away.
        let mut left = lock(&self.ring).held.len().saturating_mul(2);
        while left > 0 && self.over(spare) {
            left = left.saturating_sub(1);
            let Some(leaf) = lock(&self.ring).held.pop_front() else { break; };
            match leaf.turn(scratch) {
                Turn::Out => {}
                Turn::Stays => lock(&self.ring).held.push_back(leaf),
                Turn::Full => { scratch = None; left = left.min(4096); lock(&self.ring).held.push_back(leaf); }
            }
        }
        // An image is worth more than all of them.
        if self.over(0) { self.rack.cut(0); }
        !self.over(0)
    }
}

/// Whose leaves an image makes: `cache` is None for a private write set,
/// whose leaves stay in memory.
#[derive(Clone)]
pub(crate) struct Home {
    pub(crate) meter: Arc<Meter>,
    pub(crate) cache: Option<Arc<Cache>>,
}

struct Body<T: Entry> {
    /// The entries, without the changes in `notes`.
    items: Option<Arc<Vec<T>>>,
    /// Changes since the entries were copied, by rising key: what is under it
    /// now, if anything. So a change of one row copies a few entries and not
    /// all of them, which leaves alone what other threads count references
    /// to. Whoever wants all entries puts the notes in their places. There
    /// are none while the entries are out of memory.
    notes: Vec<Note<T>>,
    /// What the entries weigh that the notes replace.
    stale: usize,
    /// What entries and notes take in memory, 0 when they aren't there.
    held: usize,
    place: Option<Place>,
    /// What the entries are to be made from, until somebody reads them. They
    /// are neither in memory nor in the file then.
    filled: Option<Arc<Filled<T>>>,
    /// Columns that were made from the entries, by number. None for one that
    /// no array holds. They go when the entries go.
    columns: Vec<(usize,Made)>,
    /// What the columns weigh.
    extra: usize,
}

type Note<T> = (<T as Entry>::Key,Option<T>);

fn note_key<T: Entry>(note: &Note<T>) -> &T::Key { &note.0 }

pub(crate) type Made = Option<Arc<Column>>;

/// How many entries there are after the changes in `notes`.
fn grown<T: Entry>(items: &[T], notes: &[Note<T>]) -> usize {
    let mut len = items.len();
    for (key,value) in notes {
        match (items.binary_search_by(|e| e.key().cmp(key)),value) {
            (Ok(_),None) => len = len.saturating_sub(1),
            (Err(_),Some(_)) => len = len.saturating_add(1),
            _ => {}
        }
    }
    len
}

/// Make the changes in `notes` in the vector, as long as it has room for them.
fn place<T: Entry>(items: &mut Vec<T>, notes: Vec<Note<T>>) {
    if grown(items,&notes) > items.capacity() {
        *items = noted(items,notes);
        return;
    }
    for (key,value) in notes {
        match (items.binary_search_by(|e| e.key().cmp(&key)),value) {
            (Ok(n),Some(v)) => if let Some(e) = items.get_mut(n) { *e = v; },
            (Ok(n),None) if n < items.len() => { items.remove(n); }
            (Err(n),Some(v)) if n <= items.len() => items.insert(n,v),
            _ => {}
        }
    }
}

/// `items` after the changes in `notes`.
fn noted<T: Entry>(items: &[T], notes: Vec<Note<T>>) -> Vec<T> {
    // Room for just as many, so that the vector takes the place of one like it.
    // A leaf that grows has room for more.
    let len = grown(items,&notes);
    let mut all = Vec::with_capacity(if len > items.len() { len.saturating_add(NOTES) } else { len });
    let mut rest = items;
    for (key,value) in notes {
        let (n,there) = match rest.binary_search_by(|e| e.key().cmp(&key)) { Ok(n) => (n,1), Err(n) => (n,0) };
        all.extend_from_slice(rest.get(..n).unwrap_or(&[]));
        rest = rest.get(n.saturating_add(there)..).unwrap_or(&[]);
        if let Some(e) = value { all.push(e); }
    }
    all.extend_from_slice(rest);
    all
}

impl<T: Entry> Body<T> {
    /// Put the notes in their places: in the vector itself if nobody else
    /// holds it, in a copy otherwise.
    fn settle(&mut self, meter: &Meter) {
        if self.notes.is_empty() { return; }
        let notes = std::mem::take(&mut self.notes);
        self.stale = 0;
        let Some(mut items) = self.items.take() else { return; };
        let held = match Arc::get_mut(&mut items) {
            Some(all) => {
                place(all,notes);
                tidy_here(all)
            }
            None => {
                let mut all = noted(&items,notes);
                let held = tidy(&mut all);
                items = Arc::new(all);
                held
            }
        };
        self.items = Some(items);
        self.charge(meter,held);
    }

    /// Settle if there are some notes and nobody else holds the entries. Later
    /// somebody may, and then it takes a copy.
    fn ripen(&mut self, meter: &Meter) {
        if self.notes.len() < SOME && self.stale <= STALE / 2 { return; }
        if self.items.as_mut().is_some_and(|v| Arc::get_mut(v).is_some()) { self.settle(meter); }
    }

    /// Have the meter count `held` bytes for the entries.
    fn charge(&mut self, meter: &Meter, held: usize) {
        if held > self.held { meter.add(held.saturating_sub(self.held)); }
        if held < self.held { meter.sub(self.held.saturating_sub(held)); }
        self.held = held;
    }
}

/// Where `x` lies between `lo` and `hi`, of `n` equal steps.
#[inline]
fn between(lo: u64, hi: u64, n: usize, x: u64) -> usize {
    let (part,whole) = (x.saturating_sub(lo) as f64,hi.saturating_sub(lo).max(1) as f64);
    (part / whole * n as f64) as usize
}

/// The first of `heads` that isn't below `x`, searched from `guess` on.
fn first_from(heads: &[u64], x: u64, guess: usize) -> usize {
    let (mut low,mut high) = (0usize,heads.len());
    let (mut at,mut step) = (guess,1usize);
    while low < high {
        let mid = if at >= low && at < high { at } else { low.midpoint(high) };
        let Some(head) = heads.get(mid) else { break; };
        if *head < x {
            low = mid.saturating_add(1);
            at = mid.saturating_add(step);
        } else {
            high = mid;
            at = mid.wrapping_sub(step);
        }
        step = step.saturating_mul(4);
    }
    low
}

/// The place of the first entry that doesn't come before `key`, searched from
/// `guess` on. `x` is the key's head.
fn entry_from<T: Entry>(items: &[T], key: &T::Key, x: u64, guess: usize) -> usize {
    let (mut low,mut high) = (0usize,items.len());
    let (mut at,mut step) = (guess,1usize);
    while low < high {
        let mid = if at >= low && at < high { at } else { low.midpoint(high) };
        let Some(e) = items.get(mid) else { break; };
        let head = T::head(e.key());
        if head < x || head == x && e.key().cmp(key) == Order::Less {
            low = mid.saturating_add(1);
            at = mid.saturating_add(step);
        } else {
            high = mid;
            at = mid.wrapping_sub(step);
        }
        step = step.saturating_mul(4);
    }
    low
}

/// What the notes of a leaf say about a key.
enum Noted<'a,T> {
    /// This is under it now, if anything.
    Here(Option<&'a T>),
    Elsewhere,
    Unsure,
}

/// `x` is the head of `key`. Without `exact`, `key` is only where to begin.
fn note_at<'a,T: Entry>(notes: &'a [Note<T>], key: &T::Key, x: u64, exact: bool) -> Noted<'a,T> {
    if notes.is_empty() { return Noted::Elsewhere; }
    match notes.binary_search_by_key(&key,note_key::<T>) {
        Ok(n) => match notes.get(n) { Some(note) => Noted::Here(note.1.as_ref()), None => Noted::Unsure },
        Err(_) if exact => Noted::Elsewhere,
        // It may be about an entry that `key` is the beginning of.
        Err(n) => match notes.get(n) { Some(note) if T::head(&note.0) == x => Noted::Unsure, _ => Noted::Elsewhere },
    }
}

/// Where a key most likely is, for a reader that looks for several.
pub(crate) enum Spot<T: Entry> {
    /// Here.
    One(T),
    /// Among these if anywhere, about at this place. The number is the key's head.
    Among(Arc<Vec<T>>,u64,usize),
    Unsure,
}

impl<T: Entry> Spot<T> {
    /// The first entry that doesn't come before `key`, which the spot is for.
    pub(crate) fn find(&self, key: &T::Key) -> Option<&T> {
        match self {
            Spot::One(e) => Some(e),
            Spot::Among(items,x,guess) => items.get(entry_from(items,key,*x,*guess)),
            Spot::Unsure => None,
        }
    }
}

/// Where to look for an entry.
enum Look<T> {
    /// This is the answer.
    One(Option<T>),
    All(Arc<Vec<T>>),
}

pub(crate) struct Leaf<T: Entry> {
    last: T::Key,
    /// No entry has a later version.
    newest: u64,
    /// The number of entries, and what they weigh.
    len: usize,
    bytes: usize,
    home: Home,
    entered: AtomicBool,
    used: AtomicBool,
    body: Mutex<Body<T>>,
}

impl<T: Entry> Drop for Leaf<T> {
    fn drop(&mut self) {
        let body = inside(&mut self.body);
        self.home.meter.sub(body.held.saturating_add(body.extra).saturating_add(SHELL));
        let scratch = self.home.cache.as_ref().and_then(|c| c.scratch.as_ref());
        if let (Some(place),Some(scratch)) = (body.place,scratch) { scratch.free(place); }
    }
}

impl<T: Entry> Leaf<T> {
    fn new(mut items: Vec<T>, newest: u64, home: &Home) -> Result<Leaf<T>,SqlError> {
        let held = tidy(&mut items);
        Leaf::tidied(Arc::new(items),held,newest,home)
    }

    /// The same for entries that others may hold too, and that take `held` bytes.
    fn tidied(items: Arc<Vec<T>>, held: usize, newest: u64, home: &Home) -> Result<Leaf<T>,SqlError> {
        let mut bytes = 0usize;
        for e in items.iter() { bytes = bytes.checked_add(e.weight()).ok_or_else(corrupt)?; }
        Leaf::weighed(items,bytes,held,newest,home)
    }

    /// The same if somebody has added up what they weigh.
    fn weighed(items: Arc<Vec<T>>, bytes: usize, held: usize, newest: u64, home: &Home) -> Result<Leaf<T>,SqlError> {
        let last = items.last().ok_or_else(corrupt)?.key().clone();
        home.meter.add(held.saturating_add(SHELL));
        Ok(Leaf { last, newest, len: items.len(), bytes, home: home.clone(), entered: AtomicBool::new(false), used: AtomicBool::new(true),
            body: Mutex::new(Body { items: Some(items), notes: Vec::new(), stale: 0, held, place: None, filled: None, columns: Vec::new(), extra: 0 }) })
    }

    /// Where `key` is, which has the head `x`. The leaf before and this one end
    /// with the heads in `ends`.
    fn spot(&self, key: &T::Key, x: u64, ends: (u64,u64), exact: bool) -> Spot<T> {
        if !self.used.load(Ordering::Relaxed) { self.used.store(true,Ordering::Relaxed); }
        let body = lock(&self.body);
        let Some(items) = &body.items else { return Spot::Unsure; };
        match note_at(&body.notes,key,x,exact) {
            Noted::Here(Some(e)) => Spot::One(e.clone()),
            Noted::Here(None) | Noted::Unsure => Spot::Unsure,
            Noted::Elsewhere => Spot::Among(items.clone(),x,T::guess(ends.0,ends.1,items.len(),x)),
        }
    }

    /// A copy to change. It shares the entries until it has too many notes,
    /// but is charged as if it didn't.
    fn follow(this: &Arc<Self>, home: &Home) -> Result<Leaf<T>,SqlError> {
        let mut body = lock(&this.body);
        // The copy and its own copies share the entries from here on.
        body.ripen(&this.home.meter);
        let shared = body.items.as_ref().map(|items| {
            let notes = body.notes.clone();
            let held = body.held.saturating_sub(vector(&body.notes)).saturating_add(vector(&notes));
            (items.clone(),notes,body.stale,held)
        });
        drop(body);
        let (items,notes,stale,held) = match shared {
            Some(all) => all,
            None => {
                let items = Leaf::load(this,false)?;
                let held = measure(&items).0;
                (items,Vec::new(),0,held)
            }
        };
        home.meter.add(held.saturating_add(SHELL));
        Ok(Leaf { last: this.last.clone(), newest: this.newest, len: this.len, bytes: this.bytes, home: home.clone(),
            entered: AtomicBool::new(false), used: AtomicBool::new(true),
            body: Mutex::new(Body { items: Some(items), notes, stale, held, place: None, filled: None, columns: Vec::new(), extra: 0 }) })
    }

    /// Where the entry under `key` is found, without placing the notes: a leaf
    /// that is changed again and again is copied for none of its readers.
    fn look(this: &Arc<Self>, key: &T::Key) -> Result<Look<T>,SqlError> {
        let body = lock(&this.body);
        if !body.notes.is_empty() {
            if !this.used.load(Ordering::Relaxed) { this.used.store(true,Ordering::Relaxed); }
            if let Ok(n) = body.notes.binary_search_by(|e| e.0.cmp(key)) {
                return Ok(Look::One(body.notes.get(n).and_then(|e| e.1.clone())));
            }
            // Without the notes, the entries are no use to the caller.
            let Some(items) = body.items.clone() else { return Err(corrupt()); };
            drop(body);
            let Ok(n) = items.binary_search_by(|e| e.key().cmp(key)) else { return Ok(Look::One(None)); };
            return Ok(Look::One(items.get(n).cloned()));
        }
        drop(body);
        Ok(Look::All(Leaf::load(this,false)?))
    }

    /// Replace, add or take away the entry under `key`. Returns the one before,
    /// and whether the last key is another one now. With `heir` the new entry
    /// goes on as the one before (`Entry::succeed`).
    fn edit(&mut self, key: &T::Key, value: Option<T>, heir: bool) -> Result<(Option<T>,bool),SqlError> {
        // One from another leaf would keep that one's buffer.
        let mut value = value;
        if let Some(e) = &mut value {
            let far = e.bytes().filter(|b| b.shared().is_some()).cloned();
            if let Some(b) = far { e.put(b.alone()); }
        }
        let (gain,version) = value.as_ref().map_or((0,0), |e| (e.weight(),e.version()));
        let come_own = value.as_ref().map_or(0,own);
        let (come,behind) = (value.is_some(),*key > self.last);
        let ends = !come && *key == self.last;
        let body = inside(&mut self.body);
        if let Some(filled) = body.filled.take() {
            let (items,held) = filled.rows()?;
            body.items = Some(Arc::new(items));
            body.charge(&self.home.meter,held);
        }
        let sole = body.items.as_mut().is_some_and(|v| Arc::get_mut(v).is_some());
        // What the vector took before and takes afterwards, and what is freed.
        let (before,after,freed);
        let old = if sole || ends || body.notes.len() >= NOTES || body.stale > STALE {
            body.settle(&self.home.meter);
            let items = body.items.as_mut().ok_or_else(corrupt)?;
            before = vector(items);
            let items = Arc::make_mut(items);
            let old = match (items.binary_search_by(|e| e.key().cmp(key)),value) {
                (Ok(n),Some(mut v)) => {
                    let place = items.get_mut(n).ok_or_else(corrupt)?;
                    if heir { v.succeed(place); }
                    Some(std::mem::replace(place,v))
                }
                (Ok(n),None) if n < items.len() => Some(items.remove(n)),
                (Err(n),Some(v)) if n <= items.len() => { items.insert(n,v); None }
                _ => return Err(corrupt()),
            };
            after = vector(items);
            // Its bytes in a shared buffer stay until the leaf is packed.
            freed = old.as_ref().map_or(0,own);
            old
        } else {
            let items = body.items.as_ref().ok_or_else(corrupt)?;
            before = vector(&body.notes);
            // The entries keep what a note replaces.
            let mut gone = 0usize;
            let below = match items.binary_search_by(|e| e.key().cmp(key)) { Ok(n) => items.get(n), Err(_) => None };
            let old = match body.notes.binary_search_by(|e| e.0.cmp(key)) {
                Ok(n) => {
                    let note = body.notes.get_mut(n).ok_or_else(corrupt)?;
                    if let (true,Some(new),Some(old)) = (heir,&mut value,&note.1) { new.succeed(old); }
                    let old = std::mem::replace(&mut note.1,value);
                    gone = old.as_ref().map_or(0,own);
                    if !come && old.is_none() { return Err(corrupt()); }
                    if !come && below.is_none() && n < body.notes.len() { body.notes.remove(n); }
                    old
                }
                Err(n) => {
                    let old = below.cloned();
                    if let (true,Some(new),Some(old)) = (heir,&mut value,&old) { new.succeed(old); }
                    if !come && old.is_none() { return Err(corrupt()); }
                    // The next copy wouldn't have room for more either.
                    body.notes.reserve_exact(1);
                    if n > body.notes.len() { return Err(corrupt()); }
                    body.notes.insert(n,(key.clone(),value));
                    old
                }
            };
            after = vector(&body.notes);
            freed = gone;
            old
        };
        let held = body.held.saturating_add(after).saturating_add(come_own).saturating_sub(before).saturating_sub(freed);
        body.charge(&self.home.meter,held);
        let loss = old.as_ref().map_or(0, |e| e.weight());
        if !body.notes.is_empty() { body.stale = body.stale.saturating_add(loss); }
        let end = if ends { body.items.as_ref().and_then(|v| v.last()).map(|e| e.key().clone()) } else { None };
        self.bytes = self.bytes.checked_add(gain).and_then(|n| n.checked_sub(loss)).ok_or_else(corrupt)?;
        self.newest = self.newest.max(version);
        if come && old.is_none() { self.len = self.len.saturating_add(1); }
        if !come { self.len = self.len.saturating_sub(1); }
        if behind { self.last = key.clone(); }
        if let Some(end) = end { self.last = end; }
        Ok((old,behind || ends))
    }

    /// The entries. A scan leaves no mark of use, so that one pass over a
    /// large table doesn't push out what others read again and again.
    pub(crate) fn load(this: &Arc<Self>, scan: bool) -> Result<Arc<Vec<T>>,SqlError> {
        if !scan && !this.used.load(Ordering::Relaxed) { this.used.store(true,Ordering::Relaxed); }
        let mut body = lock(&this.body);
        body.settle(&this.home.meter);
        if let Some(items) = &body.items { return Ok(items.clone()); }
        let cache = this.home.cache.as_ref();
        let filled = body.filled.clone();
        let (items,held) = match &filled {
            Some(f) => {
                let (items,held) = f.rows()?;
                // A private set has no file for them, so one pass over a large
                // table leaves none there.
                if scan && cache.is_none() { return Ok(Arc::new(items)); }
                (items,held)
            }
            None => {
                let cache = cache.ok_or_else(corrupt)?;
                let read = cache.scratch.as_ref().ok_or_else(corrupt)?.read(body.place.ok_or_else(corrupt)?).and_then(decode);
                if read.is_err() { cache.broken.store(true,Ordering::Relaxed); }
                read?
            }
        };
        let items = Arc::new(items);
        body.charge(&this.home.meter,held);
        body.items = Some(items.clone());
        body.filled = None;
        drop(body);
        // The leaf before may go with it.
        drop(filled);
        if let Some(cache) = cache {
            cache.enter(T::hold(this));
            cache.trim();
        }
        Ok(items)
    }

    /// The entries for one look at them: those that aren't in memory don't
    /// come back for it.
    fn glimpse(&self) -> Result<Arc<Vec<T>>,SqlError> {
        let mut body = lock(&self.body);
        body.settle(&self.home.meter);
        if let Some(items) = &body.items { return Ok(items.clone()); }
        if let Some(filled) = body.filled.clone() {
            drop(body);
            return Ok(Arc::new(filled.rows()?.0));
        }
        // The place is this leaf's as long as it lives.
        let place = body.place;
        drop(body);
        let cache = self.home.cache.as_ref().ok_or_else(corrupt)?;
        let read = cache.scratch.as_ref().ok_or_else(corrupt)?.read(place.ok_or_else(corrupt)?).and_then(decode);
        if read.is_err() { cache.broken.store(true,Ordering::Relaxed); }
        Ok(Arc::new(read?.0))
    }

    /// Forget the entries, unless they were read since the last turn.
    fn turn(&self, scratch: Option<&Scratch>) -> Turn {
        if self.used.swap(false,Ordering::Relaxed) { return Turn::Stays; }
        // Somebody reads it just now.
        let Ok(mut body) = self.body.try_lock() else { return Turn::Stays; };
        body.settle(&self.home.meter);
        let Some(items) = body.items.clone() else { return Turn::Out; };
        if body.place.is_none() {
            let Some(place) = scratch.and_then(|s| s.write(&encode(&items))) else { return Turn::Full; };
            body.place = Some(place);
        }
        body.items = None;
        body.columns = Vec::new();
        let gone = std::mem::take(&mut body.extra).saturating_add(std::mem::take(&mut body.held));
        drop(body);
        self.home.meter.sub(gone);
        Turn::Out
    }

    /// How many entries it has.
    pub(crate) fn count(&self) -> usize { self.len }

    /// The columns with these numbers, each if it was made before.
    pub(crate) fn columns(&self, wanted: &[usize]) -> Vec<Option<Made>> {
        let body = lock(&self.body);
        let mut out = Vec::with_capacity(wanted.len());
        for w in wanted { out.push(body.columns.iter().find(|c| c.0 == *w).map(|c| c.1.clone())); }
        out
    }

    /// Lets go of the columns that a strip has.
    fn forget(&self, has: &dyn Fn(usize) -> bool) {
        let mut body = lock(&self.body);
        if body.columns.is_empty() { return; }
        body.columns.retain(|c| !has(c.0));
        let mut extra = 0usize;
        for (_,c) in &body.columns { extra = extra.saturating_add(c.as_ref().map_or(0,|c| c.weight())).saturating_add(std::mem::size_of::<(usize,Made)>()); }
        let before = std::mem::replace(&mut body.extra,extra);
        drop(body);
        self.home.meter.sub(before.saturating_sub(extra));
    }

    /// Keeps columns made from the entries for the next one who asks, as long
    /// as memory isn't short. Only a leaf that nobody changes any more can.
    pub(crate) fn keep(&self, wanted: &[usize], made: &[Made]) {
        let Some(cache) = self.home.cache.as_ref().filter(|c| c.scratch.is_some()) else { return; };
        if !self.entered.load(Ordering::Acquire) || cache.over(cache.share.load(Ordering::Relaxed) / 4) { return; }
        let mut body = lock(&self.body);
        if body.items.is_none() { return; }
        let mut extra = 0usize;
        for (w,c) in wanted.iter().zip(made) {
            if body.columns.iter().any(|c| c.0 == *w) { continue; }
            extra = extra.saturating_add(c.as_ref().map_or(0,|c| c.weight())).saturating_add(std::mem::size_of::<(usize,Made)>());
            body.columns.push((*w,c.clone()));
        }
        body.extra = body.extra.saturating_add(extra);
        self.home.meter.add(extra);
    }
}

/// What a directory keeps in the order of the last key under it.
trait Ends {
    type Key: Ord;
    fn end(&self) -> &Self::Key;
    /// The head of its last key (`Entry::head`).
    fn head(&self) -> u64;
}

impl<T: Entry> Ends for Leaf<T> {
    type Key = T::Key;
    fn end(&self) -> &T::Key { &self.last }
    fn head(&self) -> u64 { T::head(&self.last) }
}

/// Those of `old` that `new` doesn't share, and the other way round.
/// Few comparisons need a look at a key.
fn apart<P: Ends>(old: &[Arc<P>], new: &[Arc<P>]) -> (Vec<Arc<P>>,Vec<Arc<P>>) {
    let (mut gone,mut come) = (Vec::new(),Vec::new());
    let (mut i,mut j) = (0usize,0usize);
    loop {
        let order = match (old.get(i),new.get(j)) {
            (Some(a),Some(b)) => if Arc::ptr_eq(a,b) {
                i = i.saturating_add(1);
                j = j.saturating_add(1);
                continue;
            } else { a.end().cmp(b.end()) },
            (Some(_),None) => Order::Less,
            (None,Some(_)) => Order::Greater,
            (None,None) => return (gone,come),
        };
        if order != Order::Greater {
            if let Some(a) = old.get(i) { gone.push(a.clone()); }
            i = i.saturating_add(1);
        }
        if order != Order::Less {
            if let Some(b) = new.get(j) { come.push(b.clone()); }
            j = j.saturating_add(1);
        }
    }
}

/// What one entry was before and is afterwards.
pub(crate) type Turned<T> = (Option<T>,Option<T>);

/// Add what differs between two orders of entries, each given in parts. False
/// if `turned` gets longer than `most`.
fn compare<T: Entry>(old: &[Arc<Vec<T>>], now: &[Arc<Vec<T>>], most: usize, turned: &mut Vec<Turned<T>>) -> bool {
    let ((mut m,mut i),(mut n,mut j)) = ((0usize,0usize),(0usize,0usize));
    loop {
        while old.get(m).map_or(false, |v| i >= v.len()) { m = m.saturating_add(1); i = 0; }
        while now.get(n).map_or(false, |v| j >= v.len()) { n = n.saturating_add(1); j = 0; }
        let (a,b) = (old.get(m).and_then(|v| v.get(i)),now.get(n).and_then(|v| v.get(j)));
        let order = match (a,b) {
            (Some(a),Some(b)) => a.key().cmp(b.key()),
            (Some(_),None) => Order::Less,
            (None,Some(_)) => Order::Greater,
            (None,None) => return true,
        };
        let (a,b) = (if order == Order::Greater { None } else { a },if order == Order::Less { None } else { b });
        if a.is_some() { i = i.saturating_add(1); }
        if b.is_some() { j = j.saturating_add(1); }
        if let (Some(a),Some(b)) = (a,b) { if a.version() == b.version() { continue; } }
        if turned.len() >= most { return false; }
        turned.push((a.cloned(),b.cloned()));
    }
}

/// The same for two leaves with the same entries but other notes, which takes
/// a look at the notes only. None if the leaves aren't such.
fn compare_notes<T: Entry>(old: &Leaf<T>, now: &Leaf<T>, most: usize, turned: &mut Vec<Turned<T>>) -> Option<bool> {
    let body = lock(&old.body);
    let (items,before) = (body.items.clone()?,body.notes.clone());
    drop(body);
    let body = lock(&now.body);
    if !Arc::ptr_eq(&items,body.items.as_ref()?) { return None; }
    let kept = |key: &T::Key| match items.binary_search_by(|e| e.key().cmp(key)) { Ok(n) => items.get(n).cloned(), Err(_) => None };
    let (mut i,mut j) = (0usize,0usize);
    loop {
        let (a,b) = (before.get(i),body.notes.get(j));
        let order = match (a,b) {
            (Some(a),Some(b)) => a.0.cmp(&b.0),
            (Some(_),None) => Order::Less,
            (None,Some(_)) => Order::Greater,
            (None,None) => return Some(true),
        };
        let (a,b) = (if order == Order::Greater { None } else { a },if order == Order::Less { None } else { b });
        if a.is_some() { i = i.saturating_add(1); }
        if b.is_some() { j = j.saturating_add(1); }
        let Some((key,_)) = a.or(b) else { return Some(true); };
        let a = match a { Some(a) => a.1.clone(), None => kept(key) };
        let b = match b { Some(b) => b.1.clone(), None => kept(key) };
        match (&a,&b) {
            (None,None) => continue,
            (Some(a),Some(b)) if a.version() == b.version() => continue,
            _ => {}
        }
        if turned.len() >= most { return Some(false); }
        turned.push((a,b));
    }
}

/// The entries of these leaves, a part for each.
fn entries<T: Entry>(leaves: &[Arc<Leaf<T>>]) -> Result<Vec<Arc<Vec<T>>>,SqlError> {
    let mut all = Vec::with_capacity(leaves.len());
    for leaf in leaves { all.push(Leaf::load(leaf,true)?); }
    Ok(all)
}

fn encode<T: Entry>(items: &[T]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in items { e.write(&mut out); }
    out
}

/// What `encode` wrote, and what it takes in memory.
fn decode<T: Entry>(bytes: Vec<u8>) -> Result<(Vec<T>,usize),SqlError> {
    let all = Arc::new(bytes);
    let mut from = Input(&all);
    let mut items = Vec::with_capacity(ENTRIES);
    while !from.0.is_empty() { items.push(T::read(&mut from,&all)?); }
    // Free of what is between them.
    pack(&mut items,0);
    let held = measure(&items).0;
    Ok((items,held))
}

/// A list is copied as a whole up to this length.
const SHORT: usize = 16;
/// How many parts of a longer one stand beside it at most: these are copied
/// each time, and the list once for so many.
fn most(len: usize) -> usize { (len / 8).clamp(8,32) }

/// The parts of a list, and the heads of their last keys (`Entry::head`) side
/// by side once a reader has asked for them. A search in these takes one or two
/// looks into the memory instead of one for each part that it compares with.
/// They always are those of `all`: where a part changes in a list that has them,
/// it stands beside the list (`List::slot`) until `List::fold` puts both in.
/// Whatever else changes the list forgets them (`List::whole`).
struct Parts<P> {
    all: Vec<Arc<P>>,
    heads: OnceLock<Vec<u64>>,
}

impl<P> Clone for Parts<P> {
    fn clone(&self) -> Self { Parts { all: self.all.clone(), heads: OnceLock::new() } }
}

/// Parts in the order of their last keys. Many images share most of them, and
/// each part counts its references, so that copying a long list for a single
/// new part is slow where many threads do it. So a copy shares the list as one
/// and has the few parts that were replaced since beside it.
struct List<P> {
    parts: Arc<Parts<P>>,
    /// What stands in for some of `parts`, by rising place.
    fresh: Vec<(usize,Arc<P>)>,
    /// How often a part was replaced since `parts` was made. The list keeps
    /// all that it had then in memory, so there is a limit to this.
    turns: usize,
}

impl<P> Clone for List<P> {
    fn clone(&self) -> Self { List { parts: self.parts.clone(), fresh: self.fresh.clone(), turns: self.turns } }
}

impl<P> List<P> {
    fn of(parts: Vec<Arc<P>>) -> List<P> { List { parts: Arc::new(Parts { all: parts, heads: OnceLock::new() }), fresh: Vec::new(), turns: 0 } }

    fn len(&self) -> usize { self.parts.all.len() }

    fn at(&self, i: usize) -> Option<&Arc<P>> {
        if !self.fresh.is_empty() {
            if let Ok(n) = self.fresh.binary_search_by(|f| f.0.cmp(&i)) { return self.fresh.get(n).map(|f| &f.1); }
        }
        self.parts.all.get(i)
    }

    fn end(&self) -> Option<&Arc<P>> { self.at(self.len().checked_sub(1)?) }

    fn all(&self) -> Vec<Arc<P>> {
        let mut all = self.parts.all.clone();
        for (i,p) in &self.fresh { if let Some(slot) = all.get_mut(*i) { *slot = p.clone(); } }
        all
    }

    /// The list by itself, to change it in any way.
    fn whole(&mut self) -> &mut Vec<Arc<P>> {
        let Parts { all: parts, heads } = Arc::make_mut(&mut self.parts);
        *heads = OnceLock::new();
        for (i,p) in std::mem::take(&mut self.fresh) { if let Some(slot) = parts.get_mut(i) { *slot = p; } }
        self.turns = 0;
        parts
    }

    /// Take part `i` out.
    fn cut(&mut self, i: usize) {
        let parts = self.whole();
        if i < parts.len() { parts.remove(i); }
    }

    /// Put a part before the one at `i`.
    fn put(&mut self, i: usize, part: Arc<P>) {
        let parts = self.whole();
        let i = i.min(parts.len());
        parts.insert(i,part);
    }

    /// Take out the parts from `i` on.
    fn split(&mut self, i: usize) -> Vec<Arc<P>> {
        let parts = self.whole();
        let i = i.min(parts.len());
        parts.split_off(i)
    }
}

/// A list part by part, without a search for each.
struct Walk<'a,P> {
    list: &'a List<P>,
    at: usize,
    /// The first of the fresh parts that isn't before `at`.
    fresh: usize,
}

impl<'a,P> Walk<'a,P> {
    fn of(list: &'a List<P>) -> Walk<'a,P> { Walk { list, at: 0, fresh: 0 } }

    fn part(&self) -> Option<&'a Arc<P>> {
        match self.list.fresh.get(self.fresh) {
            Some(f) if f.0 == self.at => Some(&f.1),
            _ => self.list.parts.all.get(self.at),
        }
    }

    fn step(&mut self) {
        if self.list.fresh.get(self.fresh).map_or(false, |f| f.0 == self.at) { self.fresh = self.fresh.saturating_add(1); }
        self.at = self.at.saturating_add(1);
    }
}

impl<P: Ends> List<P> {
    /// Those that `new` doesn't share, and the other way round, like `apart`.
    /// Two lists that go back to the same one differ in fresh parts at most.
    fn apart(&self, new: &Self) -> (Vec<Arc<P>>,Vec<Arc<P>>) {
        let (mut gone,mut come) = (Vec::new(),Vec::new());
        if Arc::ptr_eq(&self.parts,&new.parts) {
            let mut places = Vec::with_capacity(self.fresh.len().saturating_add(new.fresh.len()));
            for f in &self.fresh { places.push(f.0); }
            for f in &new.fresh { places.push(f.0); }
            places.sort_unstable();
            places.dedup();
            for i in places {
                let (Some(a),Some(b)) = (self.at(i),new.at(i)) else { continue; };
                if Arc::ptr_eq(a,b) { continue; }
                gone.push(a.clone());
                come.push(b.clone());
            }
            return (gone,come);
        }
        let (mut old,mut now) = (Walk::of(self),Walk::of(new));
        loop {
            let (a,b) = (old.part(),now.part());
            let order = match (a,b) {
                (Some(a),Some(b)) => if Arc::ptr_eq(a,b) {
                    old.step();
                    now.step();
                    continue;
                } else { a.end().cmp(b.end()) },
                (Some(_),None) => Order::Less,
                (None,Some(_)) => Order::Greater,
                (None,None) => return (gone,come),
            };
            if order != Order::Greater {
                gone.extend(a.cloned());
                old.step();
            }
            if order != Order::Less {
                come.extend(b.cloned());
                now.step();
            }
        }
    }

    /// The place of one part, to put another there or, if nobody shares it,
    /// to change it.
    fn slot(&mut self, i: usize) -> Option<&mut Arc<P>> {
        self.turns = self.turns.saturating_add(1);
        let mut known = self.fresh.binary_search_by(|f| f.0.cmp(&i));
        // Where readers search, a part that changes stands beside the list also
        // if nobody shares that, so that the heads stay true.
        let read = self.parts.heads.get().is_some();
        let full = self.turns > self.len() || known.is_err() && self.fresh.len() >= most(self.len());
        if self.len() <= SHORT || !read && (full || Arc::get_mut(&mut self.parts).is_some()) { return self.whole().get_mut(i); }
        if full {
            self.fold();
            self.turns = 1;
            known = Err(0);
        }
        let n = match known {
            Ok(n) => n,
            Err(n) => {
                let part = self.parts.all.get(i)?.clone();
                if n > self.fresh.len() { return None; }
                self.fresh.insert(n,(i,part));
                n
            }
        };
        self.fresh.get_mut(n).map(|f| &mut f.1)
    }

    /// Put the fresh parts into the list. The heads stay, with those of these
    /// parts: to make them anew looks at every part, and the parts lie anywhere
    /// in the memory.
    fn fold(&mut self) {
        let mut heads = self.parts.heads.get().cloned();
        let fresh = std::mem::take(&mut self.fresh);
        if let Some(heads) = &mut heads {
            for (i,p) in &fresh { if let Some(head) = heads.get_mut(*i) { *head = p.head(); } }
        }
        let parts = Arc::make_mut(&mut self.parts);
        for (i,p) in fresh { if let Some(slot) = parts.all.get_mut(i) { *slot = p; } }
        parts.heads = OnceLock::new();
        if let Some(heads) = heads { let _ = parts.heads.set(heads); }
    }

    /// The heads of the parts, without those that stand in for some of them.
    fn heads(&self) -> &[u64] {
        if let Some(heads) = self.parts.heads.get() { return heads; }
        let mut heads = Vec::with_capacity(self.parts.all.len());
        for p in &self.parts.all { heads.push(p.head()); }
        let _ = self.parts.heads.set(heads);
        self.parts.heads.get().map_or(&[], |heads| heads.as_slice())
    }

    /// The heads of the first and the last part.
    fn ends(&self) -> (u64,u64) {
        let heads = self.heads();
        (heads.first().copied().unwrap_or(0),heads.last().copied().unwrap_or(0))
    }

    /// The part where `key` with the head `x` most likely belongs, and the
    /// heads that the parts before it and it end with. A part that stands in
    /// for another may end elsewhere, so what isn't found there may still be
    /// in one beside it. The parts lie between the heads in `ends`, as far as
    /// is known.
    fn likely(&self, key: &P::Key, x: u64, ends: (u64,u64)) -> Option<(&P,u64,u64)> {
        let heads = self.heads();
        let mut i = first_from(heads,x,between(ends.0,ends.1,heads.len(),x));
        // Long keys may have the same head in several parts.
        if heads.get(i.saturating_add(1)) == Some(&x) {
            let mut high = heads.len();
            while i < high {
                let mid = i.midpoint(high);
                if *heads.get(mid)? > x || self.at(mid)?.end().cmp(key) != Order::Less { high = mid; } else { i = mid.saturating_add(1); }
            }
        } else if heads.get(i) == Some(&x) && self.at(i)?.end().cmp(key) == Order::Less { i = i.saturating_add(1); }
        let before = i.checked_sub(1).and_then(|n| heads.get(n)).copied().unwrap_or(ends.0);
        Some((self.at(i)?.as_ref(),before,*heads.get(i)?))
    }

    /// The place of the first part that doesn't end before `key`.
    fn seat(&self, key: &P::Key) -> usize {
        let mut i = match self.parts.all.binary_search_by(|p| p.end().cmp(key)) { Ok(i) | Err(i) => i };
        if self.fresh.is_empty() { return i; }
        // The new parts may end elsewhere than those they replaced, but they
        // are in order as well, so the place is where these two loops stop.
        while let Some(p) = i.checked_sub(1).and_then(|n| self.at(n)) {
            if p.end().cmp(key) == Order::Less { break; }
            i = i.saturating_sub(1);
        }
        while let Some(p) = self.at(i) {
            if p.end().cmp(key) != Order::Less { break; }
            i = i.saturating_add(1);
        }
        i
    }
}

/// Neighbouring leaves. Like them, a twig that somebody else may read is
/// copied before a change, so that a commit doesn't touch the directory of
/// the whole relation.
struct Twig<T: Entry> {
    last: T::Key,
    /// No leaf has a later version.
    newest: u64,
    leaves: List<Leaf<T>>,
    meter: Arc<Meter>,
    charged: usize,
    /// What the entries weigh, once somebody has asked. `usize::MAX` if nobody has.
    bytes: AtomicUsize,
    /// The same for how many they are.
    count: AtomicUsize,
    /// Columns of its leaves, or of some that it had before.
    strips: Arc<Slot<T>>,
}

/// A twig is divided beyond this many leaves.
const LEAVES: usize = 128;

impl<T: Entry> Drop for Twig<T> {
    fn drop(&mut self) { self.meter.sub(self.charged); }
}

impl<T: Entry> Ends for Twig<T> {
    type Key = T::Key;
    fn end(&self) -> &T::Key { &self.last }
    fn head(&self) -> u64 { T::head(&self.last) }
}

impl<T: Entry> Twig<T> {
    fn new(leaves: Vec<Arc<Leaf<T>>>, meter: &Arc<Meter>) -> Result<Twig<T>,SqlError> {
        let last = leaves.last().ok_or_else(corrupt)?.last.clone();
        let mut newest = 0u64;
        for leaf in &leaves { newest = newest.max(leaf.newest); }
        let charged = leaves.len().saturating_mul(24).saturating_add(64);
        meter.add(charged);
        Ok(Twig { last, newest, leaves: List::of(leaves), meter: meter.clone(), charged, bytes: AtomicUsize::new(usize::MAX), count: AtomicUsize::new(usize::MAX),
            strips: Arc::default() })
    }

    /// `new` for leaves of which some were in the twig that had `strips`.
    fn heir(leaves: Vec<Arc<Leaf<T>>>, strips: &Option<Arc<Strips<T>>>, meter: &Arc<Meter>) -> Result<Twig<T>,SqlError> {
        let strips = strips.as_ref().filter(|s| s.knows(&leaves)).cloned();
        let mut twig = Twig::new(leaves,meter)?;
        twig.strips = Slot::with(strips);
        Ok(twig)
    }

    /// Its strips for twigs that divide its leaves.
    fn handed(&self) -> Option<Arc<Strips<T>>> { self.strips.now() }

    /// What the entries weigh, in memory or not.
    fn bytes(&self) -> usize {
        let known = self.bytes.load(Ordering::Relaxed);
        if known != usize::MAX { return known; }
        let mut n = 0usize;
        let mut walk = Walk::of(&self.leaves);
        while let Some(leaf) = walk.part() { n = n.saturating_add(leaf.bytes); walk.step(); }
        self.bytes.store(n,Ordering::Relaxed);
        n
    }

    /// How many entries there are. A query asks for a table's several times
    /// while it is planned, and the leaves are all over the memory.
    fn count(&self) -> usize {
        let known = self.count.load(Ordering::Relaxed);
        if known != usize::MAX { return known; }
        let mut n = 0usize;
        let mut walk = Walk::of(&self.leaves);
        while let Some(leaf) = walk.part() { n = n.saturating_add(leaf.len); walk.step(); }
        self.count.store(n,Ordering::Relaxed);
        n
    }

    /// A copy to change. Both have the same place for their strips, so whoever
    /// makes some makes them for both.
    fn follow(&self, meter: &Arc<Meter>) -> Twig<T> {
        meter.add(self.charged);
        self.strips.passed();
        Twig { last: self.last.clone(), newest: self.newest, leaves: self.leaves.clone(), meter: meter.clone(), charged: self.charged,
            bytes: AtomicUsize::new(usize::MAX), count: AtomicUsize::new(usize::MAX), strips: self.strips.clone() }
    }

    /// Take over what became of its leaves, of which there is at least one.
    fn settle(&mut self, newest: u64) {
        if let Some(leaf) = self.leaves.end() {
            if leaf.last != self.last { self.last = leaf.last.clone(); }
        }
        self.newest = self.newest.max(newest);
        self.bytes = AtomicUsize::new(usize::MAX);
        self.count = AtomicUsize::new(usize::MAX);
        let now = self.leaves.len().saturating_mul(24).saturating_add(64);
        if now == self.charged { return; }
        self.meter.add(now);
        self.meter.sub(self.charged);
        self.charged = now;
    }

    fn leaf(&self, key: &T::Key) -> usize { self.leaves.seat(key) }

    /// Replace, add or take away an entry (`Pages::alter`). Returns the one
    /// before, and the second half if the twig had to be divided. It may have
    /// no leaves left.
    fn adjust(&mut self, key: &T::Key, value: Option<T>, heir: bool, home: &Home, made: &mut Vec<T::Key>)
        -> Result<(Option<T>,Option<Twig<T>>),SqlError> {
        let i = self.leaf(key).min(self.leaves.len().saturating_sub(1));
        let slot = self.leaves.slot(i).ok_or_else(corrupt)?;
        // A private directory copies a published leaf onto its own meter
        // before editing, even when it happens to hold the last reference.
        // One that was handed to the cache may be in the scratch file only,
        // so it is copied too, also by the image that made it.
        if !Arc::ptr_eq(&slot.home.meter,&home.meter) || slot.entered.load(Ordering::Relaxed) || Arc::get_mut(slot).is_none() {
            let copy = Leaf::follow(slot,home)?;
            made.push(copy.last.clone());
            *slot = Arc::new(copy);
        }
        let leaf = Arc::get_mut(slot).ok_or_else(corrupt)?;
        let version = value.as_ref().map_or(0, |e| e.version());
        let (old,ends) = leaf.edit(key,value,heir)?;
        if leaf.len == 0 {
            self.leaves.cut(i);
            if self.leaves.len() == 0 { return Ok((old,None)); }
        } else {
            // The key by which `publish` finds this leaf may be gone.
            if ends { made.push(leaf.last.clone()); }
            if leaf.len > ENTRIES || leaf.bytes > BYTES && leaf.len > 1 {
                let (head,tail) = halves(leaf)?;
                made.push(head.last.clone());
                made.push(tail.last.clone());
                *slot = Arc::new(head);
                self.leaves.put(i.saturating_add(1),Arc::new(tail));
            }
        }
        self.settle(version);
        if self.leaves.len() <= LEAVES { return Ok((old,None)); }
        let half = self.leaves.len() / 2;
        let rest = self.leaves.split(half);
        self.settle(version);
        Ok((old,Some(Twig::heir(rest,&self.handed(),&home.meter)?)))
    }
}

/// Three binary searches for a point. Only the touched leaves are copied,
/// with their twigs and the list of the twigs, and of each at first only
/// what changes (`Body::notes`, `List`). Sequential inserts split the
/// last leaf in half.
pub(crate) struct Pages<T: Entry> {
    twigs: Arc<List<Twig<T>>>,
    /// Keys in the leaves made here that `publish` hasn't handed out yet.
    made: Vec<T::Key>,
    /// Lists of texts for its strips.
    lists: Arc<Lists>,
    widths: Arc<Widths>,
    fills: Reach,
}

/// The number of the last fill (fills.rs) that these rows have, and the columns
/// of those that their table has, the latest one last. A new file starts
/// without.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub(crate) struct Reach { pub last: u32, columns: [Option<usize>; crate::filling::MOST] }

impl Reach {
    pub(crate) fn of(fills: &crate::fills::Fills) -> Reach { fills.iter().fold(Reach::default(),|all,f| all.with(f)) }

    /// The same after one more, which takes the place of one for its column.
    pub(crate) fn with(self, fill: &crate::fills::Fill) -> Reach {
        let mut new = Reach { last: fill.number.max(self.last), ..Reach::default() };
        let others = self.columns.iter().flatten().filter(|c| **c != fill.column).copied();
        for (to,column) in new.columns.iter_mut().zip(others.chain(std::iter::once(fill.column))) { *to = Some(column); }
        new
    }

    /// Whether there may be fills for these columns, too.
    pub(crate) fn takes(&self, more: &[usize]) -> bool {
        self.columns.iter().flatten().filter(|c| !more.contains(c)).count().saturating_add(more.len()) <= crate::filling::MOST
    }
}

/// What is known of the length of the rows: up to a version, none has more
/// than so many values. It is true of a table's rows, not of one image of
/// them, so all copies share it; a new file starts without.
#[derive(Default)]
struct Widths(Mutex<Vec<(usize,u64)>>);

/// More columns are rarely added one by one.
const WIDTHS: usize = 32;

impl<T: Entry> Clone for Pages<T> {
    fn clone(&self) -> Self { Pages { twigs: self.twigs.clone(), made: self.made.clone(), lists: self.lists.clone(), widths: self.widths.clone(), fills: self.fills } }
}

impl<T: Entry> Default for Pages<T> {
    fn default() -> Self { Pages { twigs: Arc::new(List::of(Vec::new())), made: Vec::new(), lists: Arc::default(), widths: Arc::default(), fills: Reach::default() } }
}

impl<T: Entry> Pages<T> {
    /// The length of the list of twigs; the twigs count their own leaves.
    pub(crate) fn len(&self) -> usize { self.twigs.len() }

    pub(crate) fn reach(&self) -> Reach { self.fills }

    /// Note that the rows have what these fills give them.
    pub(crate) fn reaches(&mut self, reach: Reach) { self.fills = reach; }

    /// Whether these are the very pages of `other`, which takes no look at
    /// the entries. Equal copies aren't.
    pub(crate) fn same(&self, other: &Self) -> bool { Arc::ptr_eq(&self.twigs,&other.twigs) }

    /// Note that no row up to `version` has more than `width` values.
    pub(crate) fn note_width(&self, width: usize, version: u64) {
        let mut all = lock(&self.widths.0);
        if let Some(known) = all.iter_mut().find(|w| w.0 == width) { known.1 = known.1.max(version); return; }
        if all.len() >= WIDTHS { all.remove(0); }
        all.push((width,version));
    }

    /// The last version up to which no row has more than `width` values, as
    /// far as that is known. 0 if it isn't.
    pub(crate) fn narrow(&self, width: usize) -> u64 {
        lock(&self.widths.0).iter().filter(|w| w.0 <= width).map(|w| w.1).max().unwrap_or(0)
    }

    /// What the entries weigh, in memory or not.
    pub(crate) fn bytes(&self) -> usize {
        let mut n = 0usize;
        for i in 0..self.twigs.len() { n = n.saturating_add(self.twigs.at(i).map_or(0, |t| t.bytes())); }
        n
    }

    /// How many entries there are.
    pub(crate) fn count(&self) -> usize {
        let mut n = 0usize;
        for i in 0..self.twigs.len() { if let Some(t) = self.twigs.at(i) { n = n.saturating_add(t.count()); } }
        n
    }

    fn twig(&self, key: &T::Key) -> usize { self.twigs.seat(key) }

    fn leaves(&self) -> Leaves<'_,T> { Leaves { twigs: &self.twigs, at: 0, within: 0 } }

    /// The leaf where `key` belongs.
    fn page(&self, key: &T::Key) -> Option<&Arc<Leaf<T>>> {
        let twig = self.twigs.at(self.twig(key))?;
        twig.leaves.at(twig.leaf(key))
    }

    pub(crate) fn get(&self, key: &T::Key) -> Result<Option<T>,SqlError> {
        let Some(leaf) = self.page(key) else { return Ok(None); };
        let items = match Leaf::look(leaf,key)? { Look::One(e) => return Ok(e), Look::All(items) => items };
        let Ok(n) = items.binary_search_by(|e| e.key().cmp(key)) else { return Ok(None); };
        Ok(items.get(n).cloned())
    }

    /// What `f` makes of the first entry that doesn't come before `key`, looked
    /// for where it most likely is and without a copy of anything. `f` gives
    /// None for an entry that isn't the one, and has little to do, as nobody
    /// else reads the leaf meanwhile. If the result is None, the entry may be
    /// there all the same: only `walk` and `get` know that it isn't. With
    /// `exact` nothing but an entry with the whole `key` is looked for.
    pub(crate) fn glance<R,F>(&self, key: &T::Key, exact: bool, f: F) -> Option<R> where F: FnOnce(&T) -> Option<R> {
        let x = T::head(key);
        let (twig,lo,hi) = self.twigs.likely(key,x,self.twigs.ends())?;
        let (leaf,lo,hi) = twig.leaves.likely(key,x,(lo,hi))?;
        if !leaf.used.load(Ordering::Relaxed) { leaf.used.store(true,Ordering::Relaxed); }
        let body = lock(&leaf.body);
        let items = body.items.as_ref()?;
        match note_at(&body.notes,key,x,exact) {
            Noted::Here(note) => return f(note?),
            Noted::Unsure => return None,
            Noted::Elsewhere => {}
        }
        f(items.get(entry_from(items,key,x,T::guess(lo,hi,items.len(),x)))?)
    }

    /// Where `glance` would look for each of `keys`. To fetch what isn't in the
    /// processor's caches takes most of the time of a lookup, and it fetches
    /// several things at once if none of them depends on another. So each step
    /// is done for all keys before the next one. Only a lock ends that, which is
    /// why the entries are shared here and looked at later.
    pub(crate) fn spots(&self, keys: &[Option<T::Key>], exact: bool) -> Vec<Spot<T>> {
        let ends = self.twigs.ends();
        let mut seen = 0usize;
        let mut twigs = Vec::with_capacity(keys.len());
        for key in keys {
            let mut seat = None;
            if let Some(key) = key {
                let x = T::head(key);
                seat = self.twigs.likely(key,x,ends).map(|(twig,lo,hi)| (twig,x,lo,hi));
            }
            if let Some((twig,..)) = &seat { seen ^= Arc::as_ptr(&twig.leaves.parts).addr() ^ twig.leaves.fresh.len(); }
            twigs.push(seat);
        }
        for (twig,..) in twigs.iter().flatten() { seen ^= twig.leaves.parts.all.len() ^ twig.leaves.heads().len(); }
        for (twig,x,lo,hi) in twigs.iter().flatten() {
            let guess = between(*lo,*hi,twig.leaves.parts.all.len(),*x);
            if let (Some(head),Some(leaf)) = (twig.leaves.heads().get(guess),twig.leaves.parts.all.get(guess)) {
                seen ^= *head as usize ^ Arc::as_ptr(leaf).addr();
            }
        }
        let mut seats = Vec::with_capacity(keys.len());
        for (key,twig) in keys.iter().zip(&twigs) {
            let mut seat = None;
            if let (Some(key),Some((twig,x,lo,hi))) = (key,twig) {
                seat = twig.leaves.likely(key,*x,(*lo,*hi)).map(|(leaf,lo,hi)| (leaf,*x,lo,hi));
            }
            if let Some((leaf,..)) = &seat { seen ^= leaf.len ^ usize::from(leaf.body.is_poisoned()); }
            seats.push(seat);
        }
        std::hint::black_box(seen);
        let mut spots = Vec::with_capacity(keys.len());
        for (key,seat) in keys.iter().zip(seats) {
            spots.push(match (key,seat) {
                (Some(key),Some((leaf,x,lo,hi))) => leaf.spot(key,x,(lo,hi),exact),
                _ => Spot::Unsure,
            });
        }
        let mut seen = 0u64;
        for spot in &spots {
            if let Spot::Among(items,_,guess) = spot {
                if let Some(e) = items.get(*guess) { seen ^= T::head(e.key()); }
            }
        }
        std::hint::black_box(seen);
        spots
    }

    /// Visit the entries in order while `each` returns true.
    pub(crate) fn scan<F>(&self, mut each: F) -> Result<(),SqlError> where F: FnMut(&T) -> Result<bool,SqlError> {
        let mut leaves = self.leaves();
        while let Some(leaf) = leaves.next() {
            for e in Leaf::load(leaf,true)?.iter() { if !each(e)? { return Ok(()); } }
        }
        Ok(())
    }

    /// The same for the entries in part `part` of `of`, numbered from 0. The
    /// parts together have every entry once, those of the first come first.
    pub(crate) fn scan_part<F>(&self, part: usize, of: usize, mut each: F) -> Result<(),SqlError> where F: FnMut(&T) -> Result<bool,SqlError> {
        self.leaves_part(part,of,|leaf| {
            for e in Leaf::load(leaf,true)?.iter() { if !each(e)? { return Ok(false); } }
            Ok(true)
        })
    }

    pub(crate) fn leaf_count(&self) -> usize {
        let mut count = 0usize;
        for i in 0..self.twigs.len() { count = count.saturating_add(self.twigs.at(i).map_or(0, |t| t.leaves.len())); }
        count
    }

    /// `scan_part` for whole leaves.
    pub(crate) fn leaves_part<F>(&self, part: usize, of: usize, mut each: F) -> Result<(),SqlError>
    where F: FnMut(&Arc<Leaf<T>>) -> Result<bool,SqlError> {
        let all = self.leaf_count();
        let edge = |n: usize| if n >= of { all } else { all.saturating_mul(n) / of.max(1) };
        let (from,to) = (edge(part),edge(part.saturating_add(1)));
        let mut at = 0usize;
        for i in 0..self.twigs.len() {
            let Some(twig) = self.twigs.at(i) else { break; };
            let next = at.saturating_add(twig.leaves.len());
            if next > from {
                for n in from.saturating_sub(at)..to.saturating_sub(at).min(twig.leaves.len()) {
                    let Some(leaf) = twig.leaves.at(n) else { break; };
                    if !each(leaf)? { return Ok(()); }
                }
            }
            if next >= to { break; }
            at = next;
        }
        Ok(())
    }

    /// Visit the entries of the leaves that may hold one later than
    /// `version` while `each` returns true.
    pub(crate) fn since<F>(&self, version: u64, mut each: F) -> Result<(),SqlError> where F: FnMut(&T) -> Result<bool,SqlError> {
        for i in 0..self.twigs.len() {
            let Some(twig) = self.twigs.at(i) else { break; };
            if twig.newest <= version { continue; }
            for n in 0..twig.leaves.len() {
                let Some(leaf) = twig.leaves.at(n) else { break; };
                if leaf.newest <= version { continue; }
                for e in Leaf::load(leaf,false)?.iter() { if !each(e)? { return Ok(()); } }
            }
        }
        Ok(())
    }

    /// Visit the entries from `from` on while `each` returns true, or
    /// backwards those before `from`, the last of them first. Without `from`
    /// it begins at the end where the reading starts.
    pub(crate) fn walk<F>(&self, from: Option<&T::Key>, backward: bool, mut each: F) -> Result<(),SqlError>
    where F: FnMut(&T) -> Result<bool,SqlError> {
        // What comes after all entries belongs behind the last part.
        let last = self.twigs.len().saturating_sub(1);
        let mut at = match from {
            Some(k) if backward => self.twig(k).min(last),
            Some(k) => self.twig(k),
            None => if backward { last } else { 0 },
        };
        let mut edge = from;
        loop {
            let Some(twig) = self.twigs.at(at) else { return Ok(()); };
            let leaves = twig.leaves.len();
            let mut places = match edge {
                Some(k) if backward => 0..twig.leaf(k).saturating_add(1).min(leaves),
                Some(k) => twig.leaf(k)..leaves,
                None => 0..leaves,
            };
            while let Some(n) = if backward { places.next_back() } else { places.next() } {
                let Some(leaf) = twig.leaves.at(n) else { break; };
                let items = Leaf::load(leaf,false)?;
                let before = edge.take().map(|k| match items.binary_search_by(|e| e.key().cmp(k)) { Ok(i) | Err(i) => i });
                let part = match before {
                    Some(i) if backward => items.get(..i),
                    Some(i) => items.get(i..),
                    None => items.get(..),
                };
                let mut rows = part.unwrap_or(&[]).iter();
                while let Some(e) = if backward { rows.next_back() } else { rows.next() } {
                    if !each(e)? { return Ok(()); }
                }
            }
            if !backward { at = at.saturating_add(1); continue; }
            if at == 0 { return Ok(()); }
            at = at.saturating_sub(1);
        }
    }

    pub(crate) fn finder(&self) -> Finder<'_,T> { Finder { pages: self, items: None, next: 0, one: None } }

    /// The entries one by one, to compare with another order of them.
    pub(crate) fn cursor(&self) -> Cursor<'_,T> { Cursor { leaves: self.leaves(), items: None, next: 0 } }

    /// A cursor whose next entry is the first that isn't below `key`.
    pub(crate) fn cursor_from(&self, key: &T::Key) -> Result<Cursor<'_,T>,SqlError> {
        let at = self.twig(key);
        let within = self.twigs.at(at).map_or(0, |twig| twig.leaf(key));
        let mut leaves = Leaves { twigs: &self.twigs, at, within };
        let items = match leaves.next() { Some(leaf) => Some(Leaf::load(leaf,true)?), None => None };
        let next = items.as_ref().map_or(0, |v| v.partition_point(|e| e.key() < key));
        Ok(Cursor { leaves, items, next })
    }

    /// The entries that `new` doesn't have, or has in another version, each
    /// with the one that it has instead, and those that only `new` has. Only
    /// leaves that they don't share are read. None if it's more than `most`.
    pub(crate) fn turned(&self, new: &Self, most: usize) -> Result<Option<Vec<Turned<T>>>,SqlError> {
        let (gone,come) = self.twigs.apart(&new.twigs);
        let (mut old,mut now) = (Vec::new(),Vec::new());
        if gone.len() == come.len() {
            // Mostly the same twig before and after. If it's another one, some
            // leaves may be in both lists, and comparing them finds nothing.
            for (a,b) in gone.iter().zip(&come) {
                let (a,b) = a.leaves.apart(&b.leaves);
                old.extend(a);
                now.extend(b);
            }
        } else {
            for twig in &gone { old.extend(twig.leaves.all()); }
            for twig in &come { now.extend(twig.leaves.all()); }
            (old,now) = apart(&old,&now);
        }
        if old.len().max(now.len()) > most { return Ok(None); }
        let mut turned = Vec::new();
        // Leaves with the same ends, but for the very last, are the same ones
        // before and after.
        let mut paired = old.len() == now.len();
        for (n,(a,b)) in old.iter().zip(&now).enumerate() {
            if a.last != b.last && n.saturating_add(1) < old.len() { paired = false; break; }
        }
        if !paired { return Ok(compare(&entries(&old)?,&entries(&now)?,most,&mut turned).then_some(turned)); }
        for (a,b) in old.iter().zip(&now) {
            let few = match compare_notes(a,b,most,&mut turned) {
                Some(few) => few,
                None => compare(&[Leaf::load(a,true)?],&[Leaf::load(b,true)?],most,&mut turned),
            };
            if !few { return Ok(None); }
        }
        Ok(Some(turned))
    }

    /// Change here what changed from `base` to `new`, of which these pages
    /// were a copy. False if that is more than `most` entries or one that
    /// was changed here too; then these pages are of no use any more.
    pub(crate) fn blend(&mut self, base: &Self, new: &Self, most: usize, home: &Home) -> Result<bool,SqlError> {
        let Some(turned) = base.turned(new,most)? else { return Ok(false); };
        for (before,after) in turned {
            let key = match (&before,&after) {
                (Some(e),_) | (None,Some(e)) => e.key().clone(),
                (None,None) => continue,
            };
            let as_before = match (&self.get(&key)?,&before) {
                (Some(a),Some(b)) => a.version() == b.version(),
                (None,None) => true,
                _ => false,
            };
            if !as_before { return Ok(false); }
            self.change(&key,after,home)?;
        }
        Ok(true)
    }

    /// Replace, add or take away the entry under `key`; the one before.
    pub(crate) fn change(&mut self, key: &T::Key, value: Option<T>, home: &Home) -> Result<Option<T>,SqlError> {
        self.alter(key,value,false,home)
    }

    /// Put `value` in the place of an entry, as which it goes on
    /// (`Entry::succeed`): one way down instead of two. Returns the one before.
    /// If there was none, that is an error, and these pages are of no use any more.
    pub(crate) fn renew(&mut self, key: &T::Key, value: T, home: &Home) -> Result<T,SqlError> {
        self.alter(key,Some(value),true,home)?.ok_or_else(corrupt)
    }

    fn alter(&mut self, key: &T::Key, value: Option<T>, heir: bool, home: &Home) -> Result<Option<T>,SqlError> {
        // Nothing is ever handed out of a private set.
        if home.cache.is_none() { self.made.clear(); }
        let Some(end) = self.twigs.len().checked_sub(1) else {
            let value = value.ok_or_else(corrupt)?;
            let version = value.version();
            self.append(Leaf::new(vec![value],version,home)?)?;
            return Ok(None);
        };
        let at = self.twig(key).min(end);
        let twigs = Arc::make_mut(&mut self.twigs);
        let slot = twigs.slot(at).ok_or_else(corrupt)?;
        if !Arc::ptr_eq(&slot.meter,&home.meter) || Arc::get_mut(slot).is_none() {
            let copy = slot.follow(&home.meter);
            *slot = Arc::new(copy);
        }
        let twig = Arc::get_mut(slot).ok_or_else(corrupt)?;
        let (old,rest) = twig.adjust(key,value,heir,home,&mut self.made)?;
        if twig.leaves.len() == 0 { twigs.cut(at); }
        if let Some(rest) = rest { twigs.put(at.saturating_add(1),Arc::new(rest)); }
        Ok(old)
    }

    /// Add entries in rising order, none of which is there yet. Each leaf is
    /// copied once however many of them it gets, and up to `helpers` more
    /// threads do some of the twigs.
    pub(crate) fn merge(&mut self, items: Vec<T>, home: &Home, helpers: usize) -> Result<(),SqlError> {
        if items.is_empty() { return Ok(()); }
        if self.twigs.len() == 0 {
            let mut newest = 0u64;
            let mut last: Option<&T> = None;
            for e in &items {
                if last.map_or(false, |l| l.key() >= e.key()) { return Err(corrupt()); }
                newest = newest.max(e.version());
                last = Some(e);
            }
            let leaves = divide(items,newest,home)?;
            for leaf in &leaves { self.made.push(leaf.last.clone()); }
            return self.regrow(0,&leaves,home);
        }
        self.swap(&[],&items,home,helpers)?;
        Ok(())
    }

    /// `cut` and `merge` in one, for pages that have some entries.
    pub(crate) fn swap(&mut self, gone: &[T::Key], come: &[T], home: &Home, helpers: usize) -> Result<usize,SqlError> {
        let mut grafts = Vec::new();
        let (mut out,mut new) = (gone,come);
        loop {
            let first = match (out.first(),new.first().map(|e| e.key())) {
                (Some(a),Some(b)) => a.min(b),
                (Some(k),None) | (None,Some(k)) => k,
                (None,None) => break,
            };
            let at = self.twig(first).min(self.twigs.len().saturating_sub(1));
            let twig = self.twigs.at(at).ok_or_else(corrupt)?.clone();
            // What lies behind the last twig belongs to it.
            let end = at.saturating_add(1) >= self.twigs.len();
            let count = if end { new.len() } else { new.partition_point(|e| e.key() <= &twig.last) };
            let (come,later) = new.split_at_checked(count).ok_or_else(corrupt)?;
            new = later;
            let (gone,later) = out.split_at_checked(out.partition_point(|k| *k <= twig.last)).ok_or_else(corrupt)?;
            out = later;
            if come.is_empty() && gone.is_empty() { return Err(corrupt()); }
            grafts.push(Graft { at, twig, end, come, gone });
        }
        self.engraft(grafts,gone.len().saturating_add(come.len()),home,helpers)
    }

    /// Have what comes and goes done, and put the twigs that this gives in
    /// place of those before. Returns what the entries weighed that went.
    fn engraft(&mut self, grafts: Vec<Graft<'_,T>>, count: usize, home: &Home, helpers: usize) -> Result<usize,SqlError> {
        // Nothing is ever handed out of a private set.
        if home.cache.is_none() { self.made.clear(); }
        let mut weight = 0usize;
        let mut single = true;
        let mut all = Vec::with_capacity(grafts.len());
        for done in crate::run::divided(helpers.min(count / HELPED),1,home,&grafts,graft::<T>) {
            let done = done?;
            weight = weight.saturating_add(done.weight);
            single = single && done.twigs.len() == 1;
            self.made.extend(done.made);
            all.push(done.twigs);
        }
        let twigs = Arc::make_mut(&mut self.twigs);
        if single {
            for (graft,new) in grafts.iter().zip(all) {
                for twig in new { *twigs.slot(graft.at).ok_or_else(corrupt)? = twig; }
            }
            return Ok(weight);
        }
        let twigs = twigs.whole();
        let mut old = std::mem::take(twigs).into_iter();
        let mut next = 0usize;
        for (graft,new) in grafts.iter().zip(all) {
            for _ in next..graft.at { twigs.extend(old.next()); }
            let _ = old.next();
            next = graft.at.saturating_add(1);
            twigs.extend(new);
        }
        twigs.extend(old);
        Ok(weight)
    }

    /// Put these leaves in place of the twig at `at`, or at the end.
    fn regrow(&mut self, at: usize, leaves: &[Arc<Leaf<T>>], home: &Home) -> Result<(),SqlError> {
        // Like leaves, those that are divided get some room.
        let most = if leaves.len() > LEAVES { LEAVES / 4 * 3 } else { LEAVES };
        let twigs = Arc::make_mut(&mut self.twigs).whole();
        let rest = twigs.split_off(at.min(twigs.len()));
        let strips = rest.first().and_then(|t| t.handed());
        for some in leaves.chunks(most) { twigs.push(Arc::new(Twig::heir(some.to_vec(),&strips,&home.meter)?)); }
        twigs.extend(rest.into_iter().skip(1));
        Ok(())
    }

    /// `merge` for entries that were cut into leaves beforehand. They are
    /// taken as they are if none that is here belongs between them.
    pub(crate) fn lay(&mut self, parts: &[Cut<T>], newest: u64, home: &Home, helpers: usize) -> Result<usize,SqlError> {
        let mut weight = 0usize;
        for p in parts { weight = weight.saturating_add(p.bytes); }
        let (Some(first),Some(last)) = (parts.first(),parts.last()) else { return Ok(0); };
        let (Some(first),Some(last)) = (first.items.first(),last.items.last()) else { return Ok(0); };
        let at = self.twig(first.key()).min(self.twigs.len().saturating_sub(1));
        let (mut leaves,i) = match self.twigs.at(at) {
            Some(t) => (t.leaves.all(),t.leaf(first.key())),
            None => (Vec::new(),0),
        };
        let between = match leaves.get(i) {
            Some(leaf) => match Leaf::load(leaf,false)?.first() { Some(e) => e.key() <= last.key(), None => true },
            None => false,
        };
        if between {
            let mut all = Vec::new();
            for p in parts { all.extend_from_slice(&p.items); }
            self.merge(all,home,helpers)?;
            return Ok(weight);
        }
        let rest = leaves.split_off(i.min(leaves.len()));
        for p in parts {
            let leaf = Leaf::weighed(p.items.clone(),p.bytes,p.held,newest,home)?;
            self.made.push(leaf.last.clone());
            leaves.push(Arc::new(leaf));
        }
        leaves.extend(rest);
        self.regrow(at,&leaves,home)?;
        Ok(weight)
    }

    /// `renew` for many entries in rising order, all of which are here. Each
    /// leaf is copied once. Their versions are numbered from `first` on, and
    /// `newest` is no less than the last. Returns what the old ones and the
    /// new ones weigh.
    pub(crate) fn renew_all(&mut self, parts: &[Cut<T>], first: u64, newest: u64, home: &Home) -> Result<(usize,usize),SqlError> {
        if home.cache.is_none() { self.made.clear(); }
        let (mut before,mut after) = (0usize,0usize);
        let mut version = first;
        let mut new = Through { parts, part: 0, at: 0 };
        while let Some(e) = new.next() {
            let at = self.twig(e.key());
            let twig = self.twigs.at(at).ok_or_else(corrupt)?.clone();
            let mut leaves = Vec::with_capacity(twig.leaves.len());
            for leaf in &twig.leaves.all() {
                if new.next().map_or(true, |e| *e.key() > leaf.last) { leaves.push(leaf.clone()); continue; }
                let items = Leaf::load(leaf,false)?;
                let mut now = Vec::with_capacity(items.len());
                for old in items.iter() {
                    let Some(e) = new.next().filter(|e| e.key() == old.key()) else { now.push(old.clone()); continue; };
                    let mut e = e.clone();
                    e.succeed(old);
                    e.number(version);
                    version = version.checked_add(1).ok_or_else(corrupt)?;
                    before = before.saturating_add(old.weight());
                    after = after.saturating_add(e.weight());
                    now.push(e);
                    new.step();
                }
                // One that isn't there, or that was given twice.
                if new.next().map_or(false, |e| *e.key() <= leaf.last) { return Err(corrupt()); }
                for leaf in divide(now,newest,home)? {
                    self.made.push(leaf.last.clone());
                    leaves.push(leaf);
                }
            }
            if new.next().map_or(false, |e| *e.key() <= twig.last) { return Err(corrupt()); }
            self.regrow(at,&leaves,home)?;
        }
        Ok((before,after))
    }

    /// Take away entries, given by their keys in rising order. Each leaf is
    /// copied once however many of them it loses, and up to `helpers` more
    /// threads do some of the twigs. Returns what they weighed.
    pub(crate) fn cut(&mut self, keys: &[T::Key], home: &Home, helpers: usize) -> Result<usize,SqlError> {
        self.swap(keys,&[],home,helpers)
    }

    /// What is left of the twigs in part `part` of `of` without the entries
    /// that lead to rows in `gone`. Those that lose none stay as they are.
    pub(crate) fn thinned(&self, gone: &crate::erasures::Marks, part: usize, of: usize, home: &Home) -> Result<Thinned<T>,SqlError> {
        let all = self.twigs.len();
        let edge = |n: usize| if n >= of { all } else { all.saturating_mul(n) / of.max(1) };
        let mut left = Thinned { twigs: Vec::new(), leaves: Vec::new(), items: Vec::new(), bytes: 0, newest: 0, count: 0, weight: 0 };
        for i in edge(part)..edge(part.saturating_add(1)) {
            let twig = self.twigs.at(i).ok_or_else(corrupt)?;
            let mut loaded = Vec::with_capacity(twig.leaves.len());
            let before = left.count;
            for leaf in twig.leaves.all() {
                let items = Leaf::load(&leaf,false)?;
                let mut lost = 0usize;
                for e in items.iter() {
                    if !gone.has(e.address()) { continue; }
                    lost = lost.saturating_add(1);
                    left.weight = left.weight.saturating_add(e.weight());
                }
                left.count = left.count.saturating_add(lost);
                loaded.push((leaf,items,lost));
            }
            if left.count == before {
                left.close(home)?;
                left.twigs.push(twig.clone());
                continue;
            }
            for (leaf,items,lost) in loaded {
                if lost == items.len() { continue; }
                if lost == 0 {
                    left.fill(home)?;
                    left.leaf(leaf,home)?;
                    continue;
                }
                left.newest = if left.items.is_empty() { leaf.newest } else { left.newest.max(leaf.newest) };
                for e in items.iter() { if !gone.has(e.address()) { left.keep(e,home)?; } }
            }
        }
        left.close(home)?;
        Ok(left)
    }

    /// Have what `thinned` left of all parts, in their order. Only for a
    /// private set, of which nothing is ever handed out.
    pub(crate) fn rejoin(&mut self, parts: Vec<Thinned<T>>, home: &Home) -> Result<(),SqlError> {
        if home.cache.is_some() { return Err(corrupt()); }
        self.made.clear();
        let mut twigs = Vec::with_capacity(self.twigs.len());
        for part in parts { twigs.extend(part.twigs); }
        self.twigs = Arc::new(List::of(twigs));
        Ok(())
    }

    /// Add a leaf behind all others.
    fn append(&mut self, leaf: Leaf<T>) -> Result<(),SqlError> {
        self.made.push(leaf.last.clone());
        let meter = leaf.home.meter.clone();
        let newest = leaf.newest;
        let leaf = Arc::new(leaf);
        let twigs = Arc::make_mut(&mut self.twigs).whole();
        if let Some(slot) = twigs.last_mut() {
            if let Some(twig) = Arc::get_mut(slot) {
                if twig.leaves.len() < LEAVES / 2 {
                    twig.leaves.whole().push(leaf);
                    twig.settle(newest);
                    return Ok(());
                }
            }
        }
        twigs.push(Arc::new(Twig::new(vec![leaf],&meter)?));
        Ok(())
    }

    /// Add what another thread built from the entries behind all of these.
    pub(crate) fn join(&mut self, behind: Pages<T>) -> Result<(),SqlError> {
        if let (Some(last),Some(next)) = (self.twigs.end(),behind.twigs.at(0)) {
            if last.last.cmp(&next.last) != Order::Less { return Err(corrupt()); }
        }
        let mut more = behind.twigs.all();
        // The first thread's is taken as it is.
        if self.twigs.len() == 0 { self.twigs = Arc::new(List::of(more)); }
        else { Arc::make_mut(&mut self.twigs).whole().append(&mut more); }
        self.made.extend(behind.made);
        Ok(())
    }

    /// Let the leaves made since the last call leave memory. One that is
    /// changed after this is copied first, like any that others may read.
    pub(crate) fn publish(&mut self, cache: &Cache) {
        for key in std::mem::take(&mut self.made) {
            let Some(leaf) = self.page(&key) else { continue; };
            if !leaf.entered.swap(true,Ordering::Relaxed) { cache.enter(T::hold(leaf)); }
        }
    }
}

/// What is left of some pages without many of their entries.
pub(crate) struct Thinned<T: Entry> {
    twigs: Vec<Arc<Twig<T>>>,
    /// Leaves for the next twig, and entries for the next leaf, what they
    /// weigh and the latest version that they may have.
    leaves: Vec<Arc<Leaf<T>>>,
    items: Vec<T>,
    bytes: usize,
    newest: u64,
    /// How many entries went, and what they weighed.
    pub(crate) count: usize,
    pub(crate) weight: usize,
}

impl<T: Entry> Thinned<T> {
    fn keep(&mut self, e: &T, home: &Home) -> Result<(),SqlError> {
        let weight = e.weight();
        // Like leaves that are divided, they get some room.
        if self.items.len() >= ENTRIES / 4 * 3 || self.bytes.saturating_add(weight) > BYTES { self.fill(home)?; }
        self.bytes = self.bytes.saturating_add(weight);
        self.items.push(e.clone());
        Ok(())
    }

    /// The entries so far are a leaf.
    fn fill(&mut self, home: &Home) -> Result<(),SqlError> {
        if self.items.is_empty() { return Ok(()); }
        self.bytes = 0;
        let items = std::mem::replace(&mut self.items,Vec::with_capacity(ENTRIES / 4 * 3));
        let leaf = Leaf::new(items,self.newest,home)?;
        self.leaf(Arc::new(leaf),home)
    }

    fn leaf(&mut self, leaf: Arc<Leaf<T>>, home: &Home) -> Result<(),SqlError> {
        self.leaves.push(leaf);
        if self.leaves.len() >= LEAVES / 4 * 3 { self.bind(home)?; }
        Ok(())
    }

    /// The leaves so far are a twig.
    fn bind(&mut self, home: &Home) -> Result<(),SqlError> {
        if self.leaves.is_empty() { return Ok(()); }
        self.twigs.push(Arc::new(Twig::new(std::mem::take(&mut self.leaves),&home.meter)?));
        Ok(())
    }

    fn close(&mut self, home: &Home) -> Result<(),SqlError> {
        self.fill(home)?;
        self.bind(home)
    }
}

/// Entries that will be a leaf, and what they weigh.
#[derive(Clone)]
pub(crate) struct Cut<T: Entry> {
    pub items: Arc<Vec<T>>,
    bytes: usize,
    held: usize,
}

/// The entries of some leaves, one after the other.
struct Through<'a,T: Entry> { parts: &'a [Cut<T>], part: usize, at: usize }

impl<'a,T: Entry> Through<'a,T> {
    fn next(&self) -> Option<&'a T> { self.parts.get(self.part)?.items.get(self.at) }

    fn step(&mut self) {
        self.at = self.at.saturating_add(1);
        if self.parts.get(self.part).map_or(false, |p| self.at >= p.items.len()) {
            self.part = self.part.saturating_add(1);
            self.at = 0;
        }
    }
}

/// Cut entries in rising order into leaves that have some room.
pub(crate) fn cut<L: Loose>(items: Vec<L>) -> Vec<Cut<L::Entry>> {
    let mut parts = Vec::new();
    let mut part: Vec<L::Entry> = Vec::with_capacity(ENTRIES / 4 * 3);
    let mut bytes = 0usize;
    for e in items {
        let e = e.entry();
        let weight = e.weight();
        if !part.is_empty() && (part.len() >= ENTRIES / 4 * 3 || bytes.saturating_add(weight) > BYTES) {
            parts.push(Cut::of(std::mem::replace(&mut part,Vec::with_capacity(ENTRIES / 4 * 3)),bytes));
            bytes = 0;
        }
        bytes = bytes.saturating_add(weight);
        part.push(e);
    }
    if !part.is_empty() { parts.push(Cut::of(part,bytes)); }
    parts
}

impl<T: Entry> Cut<T> {
    /// One leaf with these entries, no more than `ENTRIES`.
    pub(crate) fn leaf(items: Vec<T>) -> Cut<T> {
        let bytes = items.iter().fold(0usize, |n,e| n.saturating_add(e.weight()));
        Cut::of(items,bytes)
    }

    fn of(mut items: Vec<T>, bytes: usize) -> Cut<T> {
        let held = tidy(&mut items);
        Cut { items: Arc::new(items), bytes, held }
    }
}

/// Many new rows of a heap and the pairs of its indexes, cut into leaves for
/// the image. The numbers of the rows are still to be given.
#[derive(Clone)]
pub struct Fresh {
    pub(crate) rows: Vec<Cut<RowEntry>>,
    pub(crate) pairs: Vec<(u32,Vec<Cut<PairEntry>>)>,
}

/// All rows of a heap that got a new file, cut into leaves for the image. One
/// with the version 0 is still to get its number, and an identity too if that
/// is 0.
#[derive(Clone)]
pub struct Relaid {
    pub(crate) rows: Vec<Cut<RowEntry>>,
    /// What others committed while the leaves were made: rows by their
    /// address, or none where there isn't one any more.
    pub(crate) late: Vec<(Tid,Option<RowEntry>)>,
}

/// So many entries that come or go are worth another thread.
const HELPED: usize = 512;
/// A twig with fewer changes than this shares its list of leaves with the one
/// before (`List`).
const CHANGES: usize = 16;

/// What comes to the twig at `at`, or goes from it, in rising order. All that
/// comes belongs to it if it is the last one (`end`).
struct Graft<'a,T: Entry> { at: usize, twig: Arc<Twig<T>>, end: bool, come: &'a [T], gone: &'a [T::Key] }

/// What becomes of a twig: one, or some if it had to be divided, or none if
/// nothing is left. With the last keys of the new leaves for `Pages::publish`,
/// and what the entries weighed that went.
struct Grafted<T: Entry> { twigs: Vec<Arc<Twig<T>>>, made: Vec<T::Key>, weight: usize }

fn graft<T: Entry>(home: &Home, job: &Graft<'_,T>) -> Result<Grafted<T>,SqlError> {
    if job.come.len().saturating_add(job.gone.len()) < CHANGES { graft_few(home,job) } else { graft_many(home,job) }
}

/// Change some leaves of a copy that shares the others.
fn graft_few<T: Entry>(home: &Home, job: &Graft<'_,T>) -> Result<Grafted<T>,SqlError> {
    let (mut twigs,mut made,mut weight) = (Vec::new(),Vec::new(),0usize);
    let mut now = job.twig.follow(&home.meter);
    // The halves that were divided from it, the first one last.
    let mut later: Vec<Twig<T>> = Vec::new();
    let (mut come,mut gone) = (job.come.iter().peekable(),job.gone.iter().peekable());
    loop {
        let out = match (gone.peek(),come.peek()) { (Some(k),Some(e)) => *k < e.key(), (Some(_),None) => true, (None,_) => false };
        let value = if out { None } else { come.next() };
        let Some(key) = (if out { gone.next() } else { value.map(|e| e.key()) }) else { break; };
        while now.leaves.len() == 0 || *key > now.last {
            let Some(next) = later.pop() else { break; };
            let done = std::mem::replace(&mut now,next);
            if done.leaves.len() != 0 { twigs.push(Arc::new(done)); }
        }
        // More goes than there is.
        if now.leaves.len() == 0 { return Err(corrupt()); }
        let (old,rest) = now.adjust(key,value.cloned(),false,home,&mut made)?;
        if old.is_some() == value.is_some() { return Err(corrupt()); }
        weight = weight.saturating_add(old.map_or(0, |e| e.weight()));
        later.extend(rest);
    }
    if now.leaves.len() != 0 { twigs.push(Arc::new(now)); }
    while let Some(next) = later.pop() { twigs.push(Arc::new(next)); }
    Ok(Grafted { twigs, made, weight })
}

/// Go through all leaves once and make those anew that get or lose something.
fn graft_many<T: Entry>(home: &Home, job: &Graft<'_,T>) -> Result<Grafted<T>,SqlError> {
    let old = job.twig.leaves.all();
    let count = old.len();
    let mut leaves = Vec::with_capacity(count);
    let (mut come,mut gone) = (job.come,job.gone);
    let (mut twigs,mut made,mut weight) = (Vec::new(),Vec::new(),0usize);
    for (n,leaf) in old.into_iter().enumerate() {
        let end = job.end && n.saturating_add(1) == count;
        let (new,later) = come.split_at_checked(if end { come.len() } else { come.partition_point(|e| e.key() <= &leaf.last) }).ok_or_else(corrupt)?;
        come = later;
        let (lost,later) = gone.split_at_checked(gone.partition_point(|k| *k <= leaf.last)).ok_or_else(corrupt)?;
        gone = later;
        if new.is_empty() && lost.is_empty() { leaves.push(leaf); continue; }
        let from = leaves.len();
        weight = weight.saturating_add(remade(leaf,new,lost,home,&mut leaves)?);
        for leaf in leaves.iter().skip(from) { made.push(leaf.last.clone()); }
    }
    // Some that aren't there.
    if !come.is_empty() || !gone.is_empty() { return Err(corrupt()); }
    // Like leaves, those that are divided get some room.
    let most = if leaves.len() > LEAVES { LEAVES / 4 * 3 } else { LEAVES };
    let strips = job.twig.handed();
    for some in leaves.chunks(most) { twigs.push(Arc::new(Twig::heir(some.to_vec(),&strips,&home.meter)?)); }
    Ok(Grafted { twigs, made, weight })
}

/// Put what becomes of a leaf into `out`. Returns what the entries weighed
/// that went.
fn remade<T: Entry>(leaf: Arc<Leaf<T>>, come: &[T], gone: &[T::Key], home: &Home, out: &mut Vec<Arc<Leaf<T>>>) -> Result<usize,SqlError> {
    let mut weight = 0usize;
    let more = come.iter().fold(0usize, |n,e| n.saturating_add(e.weight()));
    if come.len().saturating_add(gone.len()) < 4 && gone.len() < leaf.len && leaf.len.saturating_add(come.len()) <= ENTRIES
        && leaf.bytes.saturating_add(more) <= BYTES {
        let mut copy = Leaf::follow(&leaf,home)?;
        for e in come { if copy.edit(e.key(),Some(e.clone()),false)?.0.is_some() { return Err(corrupt()); } }
        for k in gone { weight = weight.saturating_add(copy.edit(k,None,false)?.0.ok_or_else(corrupt)?.weight()); }
        out.push(Arc::new(copy));
        return Ok(weight);
    }
    let items = Leaf::load(&leaf,false)?;
    let mut newest = leaf.newest;
    // A leaf that is full enough stays as it is if all go behind it.
    let behind = gone.is_empty() && items.len() >= ENTRIES / 2 && items.last().map(|e| e.key()) < come.first().map(|e| e.key());
    if behind { out.push(leaf); }
    let mut all: Vec<T> = Vec::with_capacity(come.len().saturating_add(ENTRIES));
    let mut new = come.iter().peekable();
    let mut lost = gone.iter().peekable();
    if !behind {
        for e in items.iter() {
            while let Some(n) = new.peek() {
                if n.key() >= e.key() { break; }
                newest = newest.max(n.version());
                all.extend(new.next().cloned());
            }
            if new.peek().map_or(false, |n| n.key() == e.key()) { return Err(corrupt()); }
            if matches!(lost.peek(), Some(k) if *k == e.key()) {
                weight = weight.saturating_add(e.weight());
                lost.next();
            } else { all.push(e.clone()); }
        }
    }
    for e in new {
        newest = newest.max(e.version());
        all.push(e.clone());
    }
    // One that isn't there, or that was given twice.
    if lost.next().is_some() { return Err(corrupt()); }
    let mut last: Option<&T> = None;
    for e in &all {
        if last.map_or(false, |l| l.key() >= e.key()) { return Err(corrupt()); }
        last = Some(e);
    }
    out.extend(divide(all,newest,home)?);
    Ok(weight)
}

/// Leaves for these entries, with some room in each if one doesn't do.
fn divide<T: Entry>(items: Vec<T>, newest: u64, home: &Home) -> Result<Vec<Arc<Leaf<T>>>,SqlError> {
    let most = if items.len() > ENTRIES { ENTRIES / 4 * 3 } else { ENTRIES };
    let mut leaves = Vec::new();
    let mut part = Vec::with_capacity(items.len().min(most));
    let mut bytes = 0usize;
    for e in items {
        let weight = e.weight();
        if !part.is_empty() && (part.len() >= most || bytes.saturating_add(weight) > BYTES) {
            leaves.push(Arc::new(Leaf::new(std::mem::replace(&mut part,Vec::with_capacity(most)),newest,home)?));
            bytes = 0;
        }
        bytes = bytes.saturating_add(weight);
        part.push(e);
    }
    if !part.is_empty() { leaves.push(Arc::new(Leaf::new(part,newest,home)?)); }
    Ok(leaves)
}

/// The two halves of a leaf that has become too large.
fn halves<T: Entry>(leaf: &mut Leaf<T>) -> Result<(Leaf<T>,Leaf<T>),SqlError> {
    let (newest,home) = (leaf.newest,leaf.home.clone());
    let body = inside(&mut leaf.body);
    body.settle(&home.meter);
    let items = body.items.as_ref().ok_or_else(corrupt)?;
    let (head,tail) = items.split_at_checked(items.len() / 2).ok_or_else(corrupt)?;
    Ok((Leaf::new(head.to_vec(),newest,&home)?,Leaf::new(tail.to_vec(),newest,&home)?))
}

/// Reads entries by their keys, one after the other. Keys that come close to
/// each other are often in the leaf that it has at hand.
pub(crate) struct Finder<'a,T: Entry> {
    pages: &'a Pages<T>,
    items: Option<Arc<Vec<T>>>,
    /// The place after the last entry found.
    next: usize,
    /// The last one that came from a leaf's notes.
    one: Option<T>,
}

impl<T: Entry> Finder<'_,T> {
    /// Whether the leaf at hand is the one where `key` belongs.
    fn near(&self, key: &T::Key) -> bool {
        self.items.as_ref().is_some_and(|v| v.first().is_some_and(|e| e.key() <= key) && v.last().is_some_and(|e| e.key() >= key))
    }

    pub(crate) fn seek(&mut self, key: &T::Key) -> Result<Option<&T>,SqlError> {
        if !self.near(key) {
            let Some(leaf) = self.pages.page(key) else { return Ok(None); };
            match Leaf::look(leaf,key)? {
                Look::One(e) => { self.items = None; self.one = e; return Ok(self.one.as_ref()); }
                Look::All(items) => self.items = Some(items),
            }
            self.next = 0;
        }
        let Some(items) = &self.items else { return Ok(None); };
        let n = if items.get(self.next).is_some_and(|e| e.key() == key) { self.next } else {
            match items.binary_search_by(|e| e.key().cmp(key)) { Ok(n) => n, Err(_) => return Ok(None) }
        };
        self.next = n.saturating_add(1);
        Ok(items.get(n))
    }
}

/// The leaves in order.
struct Leaves<'a,T: Entry> {
    twigs: &'a List<Twig<T>>,
    /// The twig, and the next leaf in it.
    at: usize,
    within: usize,
}

impl<'a,T: Entry> Leaves<'a,T> {
    fn next(&mut self) -> Option<&'a Arc<Leaf<T>>> {
        loop {
            let twig = self.twigs.at(self.at)?;
            if let Some(leaf) = twig.leaves.at(self.within) {
                self.within = self.within.saturating_add(1);
                return Some(leaf);
            }
            self.at = self.at.saturating_add(1);
            self.within = 0;
        }
    }
}

pub(crate) struct Cursor<'a,T: Entry> {
    leaves: Leaves<'a,T>,
    items: Option<Arc<Vec<T>>>,
    next: usize,
}

impl<T: Entry> Cursor<'_,T> {
    pub(crate) fn next(&mut self) -> Result<Option<T>,SqlError> {
        loop {
            if let Some(e) = self.items.as_ref().and_then(|v| v.get(self.next)) {
                self.next = self.next.saturating_add(1);
                return Ok(Some(e.clone()));
            }
            let Some(leaf) = self.leaves.next() else { return Ok(None); };
            self.items = Some(Leaf::load(leaf,true)?);
            self.next = 0;
        }
    }
}

/// All pairs of a new index in rising order, in parts that are a leaf of an
/// image each. The images share them, so that nothing copies a key.
#[derive(Default)]
pub struct Keys {
    parts: Vec<Part>,
    len: usize,
    bytes: usize,
}

struct Part {
    items: Arc<Vec<PairEntry>>,
    /// What it takes in memory.
    held: usize,
    /// What the entries weigh together (`Entry::weight`).
    weight: usize,
    /// The length of its keys, if all have the same.
    even: Option<usize>,
}

/// How long the keys of one part are.
pub(crate) struct Lengths<'a>(&'a Part);

impl Lengths<'_> {
    pub(crate) fn len(&self) -> usize { self.0.items.len() }

    /// The length of the key at `at`, and of how many from there on.
    #[inline]
    pub(crate) fn run(&self, at: usize) -> (usize,usize) {
        if let Some(len) = self.0.even { return (len,self.len().saturating_sub(at)); }
        (self.0.items.get(at).map_or(0,|e| e.0.0.as_slice().len()),1)
    }
}

impl From<Vec<(Vec<u8>,Tid)>> for Keys {
    /// They are in rising order.
    fn from(keys: Vec<(Vec<u8>,Tid)>) -> Keys { Keys::new(keys) }
}

impl Keys {
    pub(crate) fn new(keys: Vec<(Vec<u8>,Tid)>) -> Keys {
        let mut all = Keys { parts: Vec::with_capacity(keys.len() / (ENTRIES / 2)), len: keys.len(), bytes: 0 };
        let mut part = Vec::with_capacity(ENTRIES / 2);
        for (key,tid) in keys {
            all.bytes = all.bytes.saturating_add(key.len());
            // A key takes a page's third at most, so that `BYTES` isn't reached.
            part.push(((Key::of(&key),tid),()));
            if part.len() >= ENTRIES / 2 { all.push(std::mem::replace(&mut part,Vec::with_capacity(ENTRIES / 2))); }
        }
        if !part.is_empty() { all.push(part); }
        all
    }

    /// The same for the pairs of an image's index, whose rows may have other
    /// addresses now.
    pub(crate) fn relocated(pages: &Pages<PairEntry>, to: &dyn Fn(Tid) -> Option<Tid>) -> Result<Keys,SqlError> {
        let len = pages.count();
        let mut pairs: Vec<PairEntry> = Vec::with_capacity(len);
        let mut moved = false;
        pages.scan(|(pair,())| {
            let mut pair = pair.clone();
            if let Some(tid) = to(pair.1) { pair.1 = tid; moved = true; }
            pairs.push((pair,()));
            Ok(true)
        })?;
        // Equal keys follow the addresses.
        if moved { pairs.sort_by(|a,b| a.0.cmp(&b.0)); }
        let mut all = Keys { parts: Vec::with_capacity(len / (ENTRIES / 2)), len: pairs.len(), bytes: 0 };
        let mut part = Vec::with_capacity(ENTRIES / 2);
        for pair in pairs {
            all.bytes = all.bytes.saturating_add(pair.0.0.as_slice().len());
            part.push(pair);
            if part.len() >= ENTRIES / 2 { all.push(std::mem::replace(&mut part,Vec::with_capacity(ENTRIES / 2))); }
        }
        if !part.is_empty() { all.push(part); }
        Ok(all)
    }

    /// The same for part `part` of `of` of the pairs, where every row has
    /// another address and the addresses follow each other as before.
    pub(crate) fn carried(pages: &Pages<PairEntry>, part: usize, of: usize, to: &dyn Fn(Tid) -> Result<Tid,SqlError>) -> Result<Keys,SqlError> {
        let mut all = Keys { parts: Vec::with_capacity(pages.count() / of.max(1) / (ENTRIES / 2)), len: 0, bytes: 0 };
        let mut some = Vec::with_capacity(ENTRIES / 2);
        pages.scan_part(part,of,|((key,tid),())| {
            all.bytes = all.bytes.saturating_add(key.as_slice().len());
            all.len = all.len.saturating_add(1);
            some.push(((key.clone(),to(*tid)?),()));
            if some.len() >= ENTRIES / 2 { all.push(std::mem::replace(&mut some,Vec::with_capacity(ENTRIES / 2))); }
            Ok(true)
        })?;
        if !some.is_empty() { all.push(some); }
        Ok(all)
    }

    /// Those that follow each other as one.
    pub(crate) fn joined(all: Vec<Keys>) -> Keys {
        let mut one = Keys { parts: Vec::new(), len: 0, bytes: 0 };
        for keys in all {
            one.len = one.len.saturating_add(keys.len);
            one.bytes = one.bytes.saturating_add(keys.bytes);
            one.parts.extend(keys.parts);
        }
        one
    }

    fn push(&mut self, mut part: Vec<PairEntry>) {
        let held = tidy(&mut part);
        let first = part.first().map_or(0,|e| e.0.0.as_slice().len());
        let even = part.iter().all(|e| e.0.0.as_slice().len() == first).then_some(first);
        let weight = part.iter().fold(0usize,|n,e| n.saturating_add(e.weight()));
        self.parts.push(Part { items: Arc::new(part),held,weight,even });
    }

    /// The lengths of the keys of each part.
    pub(crate) fn lengths(&self) -> impl Iterator<Item=Lengths<'_>> { self.parts.iter().map(Lengths) }

    /// `count` pairs from the one at `at` of the part `part` on.
    pub(crate) fn stretch(&self, part: usize, at: usize, count: usize) -> Vec<(&[u8],Tid)> {
        let mut some = Vec::with_capacity(count);
        let mut at = at;
        for p in self.parts.iter().skip(part) {
            let left = count.saturating_sub(some.len());
            if left == 0 { break; }
            some.extend(p.items.iter().skip(at).take(left).map(|((key,tid),())| (key.as_slice(),*tid)));
            at = 0;
        }
        some
    }

    /// The first and the last one of them. None if there are none.
    pub(crate) fn ends(&self, mut part: usize, at: usize, count: usize) -> Option<((&[u8],Tid),(&[u8],Tid))> {
        let first = self.parts.get(part)?.items.get(at)?;
        let mut last = at.saturating_add(count.checked_sub(1)?);
        loop {
            let items = &self.parts.get(part)?.items;
            if let Some(e) = items.get(last) { return Some(((first.0.0.as_slice(),first.0.1),(e.0.0.as_slice(),e.0.1))); }
            last = last.saturating_sub(items.len());
            part = part.saturating_add(1);
        }
    }

    pub fn len(&self) -> usize { self.len }

    pub fn is_empty(&self) -> bool { self.len == 0 }

    /// The length of all keys together.
    pub(crate) fn bytes(&self) -> usize { self.bytes }

    /// All pairs in order.
    pub fn iter(&self) -> impl Iterator<Item=(&[u8],Tid)> {
        self.parts.iter().flat_map(|part| part.items.iter()).map(|((key,tid),())| (key.as_slice(),*tid))
    }

    /// The pages of an image that has just these pairs.
    pub(crate) fn pages(&self, home: &Home) -> Result<Pages<PairEntry>,SqlError> {
        let mut builder = Builder::new();
        for part in &self.parts { builder.share(part,home)?; }
        builder.finish(home)
    }
}

/// Puts keys that come in order into parts, without an allocation for each.
pub(crate) struct KeysMaker {
    all: Keys,
    part: Vec<PairEntry>,
    /// The keys of the part that need a buffer, except for very long ones.
    room: Vec<u8>,
    none: Arc<Vec<u8>>,
}

impl KeysMaker {
    pub(crate) fn new(count: usize) -> KeysMaker {
        KeysMaker { all: Keys { parts: Vec::with_capacity(count.div_ceil(ENTRIES / 2)),len: 0,bytes: 0 },
            part: Vec::with_capacity(count.min(ENTRIES / 2)),room: Vec::new(),none: Arc::default() }
    }

    /// Add one of at most nine bytes (`Key::short`).
    #[inline]
    pub(crate) fn short(&mut self, mark: u8, rest: u64, len: usize, tid: Tid) { self.add(Key::short(mark,rest,len),len,tid); }

    pub(crate) fn long(&mut self, key: &[u8], tid: Tid) {
        let new = if Key::is_here(key.len()) || key.len() > LONG { Key::of(key) } else {
            self.room.extend_from_slice(key);
            Key::There(Bytes::part(self.none.clone(),0,key.len()))
        };
        self.add(new,key.len(),tid);
    }

    #[inline]
    fn add(&mut self, key: Key, len: usize, tid: Tid) {
        self.all.bytes = self.all.bytes.saturating_add(len);
        self.all.len = self.all.len.saturating_add(1);
        self.part.push(((key,tid),()));
        if self.part.len() >= ENTRIES / 2 { self.flush(); }
    }

    fn flush(&mut self) {
        if self.part.is_empty() { return; }
        let mut part = std::mem::replace(&mut self.part,Vec::with_capacity(ENTRIES / 2));
        if !self.room.is_empty() {
            spread(&mut part,&self.room,&self.none,&mut Vec::new());
            self.room.clear();
        }
        self.all.push(part);
    }

    pub(crate) fn done(mut self) -> Keys {
        self.flush();
        self.all
    }
}

/// Builds the leaves of a whole relation from its entries in order, half
/// full like those that inserts leave behind.
pub(crate) struct Builder<T: Entry> {
    pub(crate) pages: Pages<T>,
    items: Vec<T>,
    bytes: usize,
    newest: u64,
    /// The bytes of rows whose buffer is `pending`.
    room: Vec<u8>,
    pending: Arc<Vec<u8>>,
}

impl Builder<PairEntry> {
    /// Add a leaf with pairs that others hold too.
    fn share(&mut self, part: &Part, home: &Home) -> Result<(),SqlError> {
        self.flush(home)?;
        if let (Some(twig),Some(first)) = (self.pages.twigs.end(),part.items.first()) {
            if twig.last.cmp(first.key()) != Order::Less { return Err(corrupt()); }
        }
        self.keep(Leaf::weighed(part.items.clone(),part.weight,part.held,0,home)?,home)
    }
}

impl Builder<RowEntry> {
    /// Add a row whose bytes the caller keeps. They are copied to their leaf
    /// without an allocation for each.
    pub(crate) fn add_row(&mut self, tid: Tid, slot: u64, version: u64, bytes: &[u8], home: &Home) -> Result<(),SqlError> {
        let at = self.room.len();
        self.room.extend_from_slice(bytes);
        self.add((tid,(slot,version,Bytes::part(self.pending.clone(),at,bytes.len()))),home)
    }
}

impl<T: Entry> Builder<T> {
    pub(crate) fn new() -> Self {
        Builder { pages: Pages::default(), items: Vec::with_capacity(ENTRIES / 2), bytes: 0, newest: 0, room: Vec::new(), pending: Arc::default() }
    }

    pub(crate) fn add(&mut self, e: T, home: &Home) -> Result<(),SqlError> {
        let before = match (self.items.last(),self.pages.twigs.end()) {
            (Some(last),_) => Some(last.key()),
            (None,Some(twig)) => Some(&twig.last),
            (None,None) => None,
        };
        if let Some(k) = before { if k.cmp(e.key()) != Order::Less { return Err(corrupt()); } }
        self.bytes = self.bytes.saturating_add(e.weight());
        self.newest = self.newest.max(e.version());
        self.items.push(e);
        if self.items.len() >= ENTRIES / 2 || self.bytes > BYTES { self.flush(home)?; }
        Ok(())
    }

    fn flush(&mut self, home: &Home) -> Result<(),SqlError> {
        if self.items.is_empty() { return Ok(()); }
        let mut items = std::mem::replace(&mut self.items,Vec::with_capacity(ENTRIES / 2));
        if !self.room.is_empty() {
            let all = Arc::new(std::mem::take(&mut self.room));
            for e in items.iter_mut() {
                let there = e.bytes().filter(|b| b.shared().is_some_and(|of| Arc::ptr_eq(of,&self.pending))).map(|b| b.within(all.clone()));
                if let Some(b) = there { e.put(b); }
            }
            pack(&mut items,0);
            // The next leaf can have the buffer, unless a long row was in it.
            if let Ok(mut room) = Arc::try_unwrap(all) {
                if room.capacity() <= BYTES.saturating_mul(2) { room.clear(); self.room = room; }
            }
        }
        let leaf = Leaf::new(items,self.newest,home)?;
        self.bytes = 0;
        self.keep(leaf,home)
    }


    fn keep(&mut self, leaf: Leaf<T>, home: &Home) -> Result<(),SqlError> {
        // Nobody has read it, so it is the first to go.
        leaf.used.store(false,Ordering::Relaxed);
        self.pages.append(leaf)?;
        let Some(cache) = &home.cache else { return Ok(()); };
        self.pages.publish(cache);
        if cache.trim() { Ok(()) } else { Err(full()) }
    }

    pub(crate) fn finish(mut self, home: &Home) -> Result<Pages<T>,SqlError> {
        self.flush(home)?;
        Ok(self.pages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn pairs(pages: &Pages<PairEntry>) -> Vec<PairEntry> {
        let mut all = Vec::new();
        assert!(pages.scan(|p| { all.push(p.clone()); Ok(true) }).is_ok());
        all
    }

    /// Entries added together leave what adding them one by one leaves.
    #[test]
    fn merged_like_single_changes() { for helpers in [0, 3] { merged_with(helpers); } }

    fn merged_with(helpers: usize) {
        let meter = Arc::new(Meter::new(1 << 30, None));
        let home = Home { meter: meter.clone(), cache: None };
        let entry = |n: u32| ((Key::of(&n.to_be_bytes()), (n, 1)), ());
        let mut merged: Pages<PairEntry> = Pages::default();
        let mut single: Pages<PairEntry> = Pages::default();
        // From, step, count: the first ones, behind all, between them, a few
        // here and there, before all, and more than one twig takes.
        for (from, step, count) in [(100_000u32, 4u32, 500u32), (102_000, 4, 3000), (100_001, 4, 2000),
            (100_002, 1000, 12), (10, 3, 700), (200_000, 1, 20_000), (100_003, 4, 3300)] {
            let old = merged.clone();
            let before = pairs(&old);
            let items: Vec<PairEntry> = (0..count).map(|i| entry(from + i * step)).collect();
            for e in &items { assert!(matches!(single.change(&e.0, Some(e.clone()), &home), Ok(None))); }
            assert!(merged.merge(items.clone(), &home, helpers).is_ok());
            assert!(pairs(&merged) == pairs(&single));
            // Whoever holds the former pages sees nothing of it.
            assert!(pairs(&old) == before);
            for e in items.iter().step_by(37) { assert!(matches!(merged.get(&e.0), Ok(Some(_)))); }
            // In order, back and forth, and what isn't there.
            let mut finder = merged.finder();
            for (n, e) in items.iter().enumerate() {
                let other = items.get(n * 7919 % items.len());
                for e in [Some(e), other].into_iter().flatten() {
                    assert!(matches!(finder.seek(&e.0), Ok(Some(f)) if f.0 == e.0));
                    assert!(matches!(finder.seek(&(e.0.0.clone(), (e.0.1.0, 2))), Ok(None)));
                }
            }
            assert!(matches!(finder.seek(&(Key::of(&[255; 9]), (0, 0))), Ok(None)));
            // Taken away together: all, some here and there, those of a stretch.
            for some in [items.clone(), items.iter().step_by(5).cloned().collect(), items.iter().skip(40).take(400).cloned().collect::<Vec<_>>()] {
                let (mut cut, mut one) = (merged.clone(), merged.clone());
                let keys: Vec<_> = some.iter().map(|e| e.0.clone()).collect();
                let weight = some.iter().fold(0, |n, e| n + e.weight());
                assert!(matches!(cut.cut(&keys, &home, helpers), Ok(n) if n == weight));
                for k in &keys { assert!(matches!(one.change(k, None, &home), Ok(Some(_)))); }
                assert!(pairs(&cut) == pairs(&one));
                assert!(cut.bytes() == one.bytes());
                if let Some(k) = keys.first() { assert!(cut.cut(std::slice::from_ref(k), &home, helpers).is_err()); }
            }
            // Some go while others come: many of a twig, or a few.
            for step in [3usize, 700] {
                let some: Vec<PairEntry> = items.iter().step_by(step).cloned().collect();
                let keys: Vec<_> = some.iter().map(|e| e.0.clone()).collect();
                let new: Vec<PairEntry> = some.iter().map(|e| ((e.0.0.clone(), (e.0.1.0, 7)), ())).collect();
                let (mut swapped, mut one) = (merged.clone(), merged.clone());
                assert!(matches!(swapped.swap(&keys, &new, &home, helpers), Ok(n) if n == some.iter().fold(0, |n, e| n + e.weight())));
                for k in &keys { assert!(matches!(one.change(k, None, &home), Ok(Some(_)))); }
                for e in &new { assert!(matches!(one.change(&e.0, Some(e.clone()), &home), Ok(None))); }
                assert!(pairs(&swapped) == pairs(&one));
                assert!(swapped.swap(&keys, &[], &home, helpers).is_err());
            }
            assert!(pairs(&merged) == pairs(&single));
            for twig in merged.twigs.all() {
                assert!(twig.leaves.len() != 0 && twig.leaves.len() <= LEAVES);
                for leaf in &twig.leaves.all() {
                    assert!(matches!(Leaf::load(leaf, false), Ok(items) if !items.is_empty() && items.len() <= ENTRIES));
                }
            }
        }
        // One that is there already is a mistake.
        assert!(merged.clone().merge(vec![entry(100_000)], &home, helpers).is_err());
        assert!(merged.clone().merge((0..9).map(|i| entry(100_000 + i)).collect(), &home, helpers).is_err());
        drop((merged, single));
        assert!(meter.live() == 0);
    }

    /// A walk gives at once what belongs to its edge, from either side of it,
    /// and nothing that lies before: what it passed over would be read in vain.
    #[test]
    fn walks_begin_at_the_edge() {
        let home = Home { meter: Arc::new(Meter::new(1 << 30, None)), cache: None };
        let entry = |n: u32| ((Key::of(&n.to_be_bytes()), (n, 1)), ());
        let mut pages: Pages<PairEntry> = Pages::default();
        let mut all: std::collections::BTreeSet<u32> = Default::default();
        assert!(pages.walk(Some(&entry(5).0), true, |_| Ok(true)).is_ok());
        // Many twigs, then parts that were replaced here and there.
        for (from, step, count) in [(1000u32, 10u32, 40_000u32), (1003, 5000, 60), (200_001, 10, 900), (500_000, 1, 300)] {
            assert!(pages.merge((0..count).map(|i| entry(from + i * step)).filter(|e| all.insert(e.0.1.0)).collect(), &home, 0).is_ok());
            assert!(pages.twigs.len() > 1);
            for i in 0..3000u32 {
                let edge = match i { 0 => 0, 1 => 1000, 2 => u32::MAX, _ => i.wrapping_mul(2_654_435_761) % 520_000 };
                for backward in [false, true] {
                    let mut seen = Vec::new();
                    let most = 1 + (i as usize % 3) * 150;
                    assert!(pages.walk(Some(&entry(edge).0), backward, |e| { seen.push(e.0.1.0); Ok(seen.len() < most) }).is_ok());
                    let right: Vec<u32> = if backward { all.range(..edge).rev().take(most).copied().collect() }
                        else { all.range(edge..).take(most).copied().collect() };
                    assert!(seen == right);
                }
            }
            let mut seen = Vec::new();
            assert!(pages.walk(None, true, |e| { seen.push(e.0.1.0); Ok(true) }).is_ok());
            assert!(seen.iter().rev().eq(all.iter()));
        }
    }

    /// A short lookup gives what a whole one does or nothing, and mostly the
    /// former, after any changes and with keys that begin alike.
    #[test]
    fn glances_agree_with_lookups() {
        let meter = Arc::new(Meter::new(1 << 30, None));
        let home = Home { meter: meter.clone(), cache: None };
        let short = |n: u32| { let mut key = vec![1u8]; key.extend_from_slice(&n.to_be_bytes()); key };
        let long = |n: u32| { let mut key = b"\x01the same beginning of all ".to_vec(); key.extend_from_slice(&n.to_be_bytes()); key };
        for (name, count, step) in [(0, 60_000u32, 1u32), (1, 9_000, 3), (2, 20_000, 2), (3, 300, 1), (4, 0, 1)] {
            let key = |n: u32| if name == 1 { long(n) } else { short(n) };
            let mut pairs: Pages<PairEntry> = Pages::default();
            let mut rows: Pages<RowEntry> = Pages::default();
            let tid = |n: u32| (n / 90, (n % 90 + 1) as u16);
            for n in 0..count {
                let n = n * step;
                assert!(pairs.change(&(Key::of(&key(n)), tid(n)), Some(((Key::of(&key(n)), tid(n)), ())), &home).is_ok());
                assert!(rows.change(&tid(n), Some((tid(n), (u64::from(n), 1, Bytes::whole(Arc::new(n.to_be_bytes().to_vec()))))), &home).is_ok());
            }
            for round in 0..12u32 {
                let (mut asked, mut hits, mut there) = (Vec::new(), 0u32, 0u32);
                for i in 0..400u32 { asked.push(i.wrapping_mul(7919) % (count * step).max(1) + i % 40 / 39 * count * step); }
                let keys: Vec<Option<(Key, Tid)>> = asked.iter().enumerate().map(|(i, n)| if i % 50 == 7 { None } else { Some((Key::of(&key(*n)), (0, 0))) }).collect();
                let tids: Vec<Option<Tid>> = asked.iter().map(|n| Some(tid(*n))).collect();
                let (spots, places) = (pairs.spots(&keys, false), rows.spots(&tids, true));
                assert!(spots.len() == asked.len() && places.len() == asked.len());
                for (i, n) in asked.iter().enumerate() {
                    let k = (Key::of(&key(*n)), tid(*n));
                    let (pair, row) = (pairs.get(&k).ok().flatten(), rows.get(&tid(*n)).ok().flatten());
                    let from = (k.0.clone(), (0, 0));
                    let one = pairs.glance(&from, false, |e| if e.0.0 == k.0 { Some(e.clone()) } else { None });
                    let many = spots.get(i).and_then(|s| s.find(&from)).filter(|e| e.0.0 == k.0).cloned();
                    if keys.get(i).is_some_and(|k| k.is_none()) { assert!(matches!(spots.get(i), Some(Spot::Unsure))); }
                    let same = rows.glance(&tid(*n), true, |e| if e.0 == tid(*n) { Some(e.clone()) } else { None });
                    let some = places.get(i).and_then(|s| s.find(&tid(*n))).filter(|e| e.0 == tid(*n)).cloned();
                    for (found, really) in [(&one, &pair), (&many, &pair)] { assert!(found.is_none() || found == really, "{} {}", name, n); }
                    for found in [&same, &some] { assert!(found.is_none() || found == &row, "{} {}", name, n); }
                    if pair.is_some() { there += 1; }
                    if one.is_some() && same.is_some() { hits += 1; }
                }
                // Nothing keeps it from most of them.
                assert!(hits * 10 >= there * if round == 0 { 10 } else { 6 }, "{} {} {} {}", name, round, hits, there);
                for i in 0..round * 30 {
                    let n = i.wrapping_mul(104_729) % (count * step * 2).max(50);
                    let (k, t) = ((Key::of(&key(n)), tid(n)), tid(n));
                    let old = matches!(rows.get(&t), Ok(Some(_)));
                    let new = if old && i % 3 == 0 { None } else { Some((t, (u64::from(n), 2, Bytes::whole(Arc::new(vec![round as u8]))))) };
                    if new.is_none() { assert!(pairs.change(&k, None, &home).is_ok()); }
                    else if !old { assert!(pairs.change(&k, Some((k.clone(), ())), &home).is_ok()); }
                    assert!(rows.change(&t, new, &home).is_ok());
                }
            }
        }
        assert!(meter.live() == 0);
    }

    #[test]
    fn searches_from_a_guess() {
        let heads: Vec<u64> = (0..200u64).map(|n| n / 3 * 10).collect();
        for x in 0..700u64 {
            let place = heads.partition_point(|h| *h < x);
            for guess in [0usize, 1, 50, 199, 200, 5000, usize::MAX] { assert!(first_from(&heads, x, guess) == place, "{} {}", x, guess); }
        }
        assert!(first_from(&[], 5, 3) == 0 && between(5, 5, 9, 5) == 0 && between(0, 10, 100, 5) == 50);
    }

    /// A width is known of all copies up to the last version that somebody
    /// noted for it or for a smaller one, and only the last few are kept.
    #[test]
    fn widths_that_are_known() {
        let pages: Pages<RowEntry> = Pages::default();
        assert!(pages.narrow(3) == 0);
        pages.note_width(3, 10);
        pages.clone().note_width(5, 20);
        assert!(pages.narrow(2) == 0 && pages.narrow(3) == 10 && pages.narrow(4) == 10 && pages.narrow(5) == 20 && pages.narrow(9) == 20);
        pages.note_width(3, 7);
        assert!(pages.narrow(3) == 10);
        assert!(Pages::<RowEntry>::default().narrow(9) == 0);
        for n in 0..WIDTHS { pages.note_width(100 + n, 30); }
        assert!(pages.narrow(99) == 0 && pages.narrow(100) == 30);
    }

    /// A private copy follows what others publish as if its own changes had
    /// been made on top, and says so when both changed the same entry.
    #[test]
    fn blended_like_made_again() {
        let meter = Arc::new(Meter::new(1 << 30, None));
        let home = Home { meter: meter.clone(), cache: None };
        let row = |n: u32, version: u64| -> RowEntry {
            ((n, 1), (u64::from(n), version, Bytes::whole(Arc::new(vec![1, 2, 3]))))
        };
        let all = |pages: &Pages<RowEntry>| {
            let mut all = Vec::new();
            assert!(pages.scan(|p| { all.push(p.clone()); Ok(true) }).is_ok());
            all
        };
        for start in [0u32, 3, 40_000] {
            let mut base: Pages<RowEntry> = Pages::default();
            for n in 0..start { assert!(base.change(&(n * 4, 1), Some(row(n * 4, 1)), &home).is_ok()); }
            let mut own = base.clone();
            let mut mine: Vec<(Tid, Option<RowEntry>)> = (0..3000).map(|n| ((1_000_000 + n, 1), Some(row(1_000_000 + n, 1 << 63)))).collect();
            for n in (0..start).step_by(1000) { mine.push(((n * 4, 1), None)); }
            for (key, new) in &mine { assert!(own.change(key, new.clone(), &home).is_ok()); }
            for round in 1..60u32 {
                let mut new = base.clone();
                // Others change a row, take one away and add some.
                for n in 0..round {
                    let n = n * 7919 % start.max(1) * 4;
                    if n % 4000 == 0 { continue; }
                    let key = (n, 1);
                    let old = matches!(new.get(&key), Ok(Some(_)));
                    if round % 3 == 0 && old { assert!(new.change(&key, None, &home).is_ok()); }
                    else { assert!(new.change(&key, Some(row(n, u64::from(round) + 1)), &home).is_ok()); }
                    assert!(new.change(&(n + 2, 1), Some(row(n + 2, u64::from(round) + 1)), &home).is_ok());
                }
                let mut again = new.clone();
                for (key, new) in &mine { assert!(again.change(key, new.clone(), &home).is_ok()); }
                let before = all(&own);
                let mut next = own.clone();
                assert!(matches!(next.blend(&base, &new, 1000, &home), Ok(true)));
                assert!(all(&next) == all(&again));
                assert!(all(&own) == before);
                if round > 5 && start > 5 { assert!(matches!(own.clone().blend(&base, &new, 5, &home), Ok(false))); }
                own = next;
                base = new;
            }
            if start > 0 {
                // A row that was taken away here has a new version there.
                let mut new = base.clone();
                assert!(new.change(&(0, 1), Some(row(0, 99)), &home).is_ok());
                assert!(matches!(own.blend(&base, &new, 1000, &home), Ok(false)));
            }
        }
        assert!(meter.live() == 0);
    }

    /// Copies of copies, each with a few changes, show what a map does, and
    /// those that they were made from stay as they were.
    #[test]
    fn noted_like_changed() {
        let meter = Arc::new(Meter::new(1 << 30, None));
        let home = Home { meter: meter.clone(), cache: None };
        let row = |n: u32, version: u64| -> RowEntry {
            let bytes = vec![1; usize::try_from(version % 700).unwrap()];
            ((n, 1), (u64::from(n), version, Bytes::whole(Arc::new(bytes))))
        };
        let mut model: BTreeMap<Tid, RowEntry> = BTreeMap::new();
        let mut pages: Pages<RowEntry> = Pages::default();
        for n in 0..30_000 {
            assert!(pages.change(&(n, 1), Some(row(n, 1)), &home).is_ok());
            model.insert((n, 1), row(n, 1));
        }
        let mut seed = 7u64;
        let mut draw = |n: u32| -> u32 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            u32::try_from((seed >> 33) % u64::from(n)).unwrap()
        };
        let mut kept = Vec::new();
        for round in 2..4000u64 {
            let mut next = pages.clone();
            for _ in 0..3 {
                // Mostly few leaves, so that notes pile up, also at the end.
                let n = match draw(4) { 0 => draw(40_000), 1 => 29_900 + draw(200), _ => draw(300) };
                let key = (n, 1);
                let new = if draw(3) == 0 { None } else { Some(row(n, round)) };
                if new.is_none() && !model.contains_key(&key) {
                    assert!(next.clone().change(&key, None, &home).is_err());
                    continue;
                }
                let old = match &new { Some(r) => model.insert(key, r.clone()), None => model.remove(&key) };
                let was = next.change(&key, new.clone(), &home);
                assert!(matches!(was, Ok(w) if w == old));
                assert!(matches!(next.get(&key), Ok(e) if e == new));
                assert!(matches!(next.finder().seek(&key), Ok(e) if e.cloned() == new));
            }
            if round % 400 == 0 { kept.push((pages.clone(), pages.bytes(), pages.leaf_count())); }
            pages = next;
            if round % 100 == 0 {
                let mut seen = Vec::new();
                // Without placing the notes of the leaves that go on.
                for key in model.keys() { if let Ok(Some(e)) = pages.get(key) { seen.push(e); } }
                assert!(seen.len() == model.len() && seen.iter().eq(model.values()));
                let weight: usize = model.values().map(|r| r.weight()).sum();
                assert!(pages.bytes() == weight && pages.count() == model.len());
            }
            if round % 1000 == 0 {
                let mut seen = Vec::new();
                assert!(pages.scan(|e| { seen.push(e.clone()); Ok(true) }).is_ok());
                assert!(seen.iter().eq(model.values()));
            }
        }
        for (old, bytes, leaves) in &kept {
            let mut weight = 0;
            assert!(old.scan(|e| { weight += e.weight(); Ok(true) }).is_ok());
            assert!(weight == *bytes && old.leaf_count() == *leaves);
        }
        drop(kept);
        drop(pages);
        assert!(meter.live() == 0);
    }

    /// A leaf whose rows are changed again and again keeps its vector and its
    /// buffers as long as nobody reads an older one, and whoever does sees what
    /// was there.
    #[test]
    fn changed_in_their_places() {
        assert!(std::mem::size_of::<RowEntry>() == 40);
        let meter = Arc::new(Meter::new(1 << 30, None));
        let home = Home { meter: meter.clone(), cache: None };
        let row = |n: u32, round: u32| -> RowEntry {
            ((n, 1), (u64::from(n), u64::from(round), Bytes::whole(Arc::new(vec![round as u8; 90 + n as usize % 9]))))
        };
        let all = |pages: &Pages<RowEntry>| {
            let mut all = Vec::new();
            assert!(pages.scan(|p| { all.push(p.clone()); Ok(true) }).is_ok());
            all
        };
        // Where the entries and their buffers are.
        let places = |pages: &Pages<RowEntry>| -> Vec<(usize, Vec<usize>)> {
            pages.twigs.all().iter().flat_map(|t| t.leaves.all()).map(|leaf| {
                let body = lock(&leaf.body);
                let Some(items) = &body.items else { panic!("no entries"); };
                let mut buffers: Vec<usize> = items.iter().filter_map(|e| e.1.2.shared()).map(|b| b.as_ptr() as usize).collect();
                buffers.sort_unstable();
                buffers.dedup();
                (items.as_ptr() as usize, buffers)
            }).collect()
        };
        let mut builder = Builder::new();
        for n in 0..128u32 { assert!(builder.add_row((n, 1), u64::from(n), 0, &vec![0; 90 + n as usize % 9], &home).is_ok()); }
        let Ok(mut pages) = builder.finish(&home) else { panic!("not built"); };
        let mut model: Vec<RowEntry> = (0..128).map(|n| row(n, 0)).collect();
        let had = places(&pages);
        assert!(had.len() == 2);
        let first = meter.live();
        let mut change = |pages: &mut Pages<RowEntry>, round: u32, most: usize| {
            let n = round * 7919 % 128;
            let mut next = pages.clone();
            let old = next.change(&(n, 1), Some(row(n, round)), &home);
            assert!(matches!(old, Ok(Some(e)) if model.get(n as usize) == Some(&e)));
            if let Some(e) = model.get_mut(n as usize) { *e = row(n, round); }
            *pages = next;
            // Without a look at all of them, which puts the notes in their places.
            if round % 50 == 0 { assert!(all(pages) == model); }
            assert!(meter.live() < most, "{} after {}, {} at first", meter.live(), round, first);
        };
        // Beside them there are only the notes and their rows.
        for round in 1..3000 { change(&mut pages, round, first * 5 / 4); }
        assert!(places(&pages) == had);
        let pinned = pages.clone();
        let seen = all(&pinned);
        // Two of each leaf, and up to 16 notes in the new one.
        for round in 3000..4000 { change(&mut pages, round, first * 5 / 2); }
        assert!(all(&pinned) == seen && places(&pinned) == had);
        assert!(places(&pages).iter().zip(&had).all(|(a, b)| a.0 != b.0 && a.1 != b.1));
        // Rows come and go.
        drop(pinned);
        for n in 0..60u32 { assert!(matches!(pages.change(&(n, 1), None, &home), Ok(Some(_)))); }
        for n in 0..60u32 { assert!(matches!(pages.change(&(n, 1), Some(row(n, 9)), &home), Ok(None))); }
        let now = all(&pages);
        assert!(now.len() == 128 && now.iter().take(60).cloned().eq((0..60).map(|n| row(n, 9))));
        drop((pages, now, seen));
        assert!(meter.live() == 0);
    }

    /// Every leaf is charged what its vectors and buffers take, however it came
    /// to be, and little of that is waste.
    #[test]
    fn charged_what_they_take() {
        fn check<T: Entry>(pages: &Pages<T>, meter: &Meter) -> (usize, usize) {
            let (mut all, mut waste) = (0, 0);
            for twig in pages.twigs.all() {
                all += twig.charged;
                for leaf in twig.leaves.all() {
                    let body = lock(&leaf.body);
                    let Some(items) = &body.items else { panic!("no entries"); };
                    let (held, spare) = measure(items);
                    let notes: usize = body.notes.iter().filter_map(|n| n.1.as_ref()).map(own).sum();
                    assert!(body.held == held + notes + if body.notes.is_empty() { 0 } else { vector(&body.notes) });
                    all += body.held + SHELL;
                    waste += spare;
                }
            }
            // A list holds some of the leaves that others have replaced (`fresh`).
            let live = meter.live.load(Ordering::Relaxed);
            let old = live.checked_sub(all);
            assert!(old.is_some_and(|n| n <= all / 3), "{} of {}", all, live);
            (all, waste)
        }
        let meter = Arc::new(Meter::new(1 << 30, None));
        let home = Home { meter: meter.clone(), cache: None };
        let id = 1;
        for len in [20usize, 120, 1000, 3000] {
            let mut builder = Builder::new();
            for n in 0..5000 { assert!(builder.add_row((n, 1), id, 1, &vec![7; len + n as usize % 9], &home).is_ok()); }
            let Ok(mut pages) = builder.finish(&home) else { panic!("not built"); };
            let (all, waste) = check(&pages, &meter);
            assert!(waste < all / 20 && all < 5000 * (len + 4) * 11 / 10 + 5000 * 72, "{}: {}", len, all);
            // Changed one by one, each in a copy that takes the place of the last.
            for n in 0..6000u32 {
                let key = (n * 7919 % 5500, 1);
                let mut bytes = Vec::with_capacity(len * 2);
                bytes.resize(len, 9);
                let new = if n % 11 == 0 && matches!(pages.get(&key), Ok(Some(_))) { None } else { Some((key, (id, 2, Bytes::whole(Arc::new(bytes))))) };
                let mut next = pages.clone();
                assert!(next.change(&key, new, &home).is_ok());
                pages = next;
                if n % 500 == 0 { check(&pages, &meter); }
            }
            check(&pages, &meter);
            assert!(pages.scan(|e| Ok(e.1.2.len() >= len)).is_ok());
            let (all, waste) = check(&pages, &meter);
            assert!(waste < all / 6, "{}: {} of {}", len, waste, all);
            let keys: Vec<Tid> = (0..5500).step_by(3).map(|n| (n, 1)).filter(|k| matches!(pages.get(k), Ok(Some(_)))).collect();
            assert!(pages.cut(&keys, &home, 0).is_ok());
            check(&pages, &meter);
        }
        for len in [8usize, 60] {
            let mut keys = Vec::new();
            for n in 0..5000u32 { let mut k = vec![b'k'; len]; k.extend(n.to_be_bytes()); keys.push((k, (n, 1))); }
            let Ok(mut pages) = Keys::new(keys.clone()).pages(&home) else { panic!("no pages"); };
            check(&pages, &meter);
            for (k, tid) in keys.iter().step_by(3) {
                assert!(matches!(pages.change(&(Key::of(k), *tid), None, &home), Ok(Some(_))));
                assert!(matches!(pages.change(&(Key::of(k), (tid.0, 2)), Some(((Key::of(k), (tid.0, 2)), ())), &home), Ok(None)));
            }
            check(&pages, &meter);
        }
        assert!(meter.live() == 0);
    }

    /// What goes to the scratch file and comes back is the same.
    #[test]
    fn written_and_read_back() {
        let id = 3;
        let rows: Vec<RowEntry> = [0usize, 5, 1024, 1025, 9000, 40].iter().zip(1u32..)
            .map(|(len, n)| ((n, 1), (id, u64::from(n), Bytes::whole(Arc::new(vec![n as u8; *len]))))).collect();
        assert!(matches!(decode::<RowEntry>(encode(&rows)), Ok((all, held)) if all == rows && held == measure(&all).0));
        let pairs: Vec<PairEntry> = [0usize, 22, 23, 2000].iter().map(|len| ((Key::of(&vec![1; *len]), (7, 8)), ())).collect();
        assert!(matches!(decode::<PairEntry>(encode(&pairs)), Ok((all, _)) if all == pairs));
        let mut short = encode(&rows);
        short.pop();
        assert!(decode::<RowEntry>(short).is_err());
    }

    #[test]
    fn lists_share_what_stays() {
        struct One(i32);
        impl Ends for One {
            type Key = i32;
            fn end(&self) -> &i32 { &self.0 }
            fn head(&self) -> u64 { 0 }
        }
        let mut list = List::of((0..200).map(|n| Arc::new(One(n))).collect::<Vec<Arc<One>>>());
        let mut model: Vec<i32> = (0..200).collect();
        for n in 0..1000usize {
            let old = list.clone();
            let before = model.clone();
            let i = n * 37 % 200;
            *list.slot(i).unwrap() = Arc::new(One(-1));
            model[i] = -1;
            assert!(list.fresh.len() <= most(200) && list.turns <= 200);
            assert!(old.all().iter().map(|p| p.0).eq(before));
            assert!((0..200).all(|i| list.at(i).unwrap().0 == model[i]));
            assert!(list.at(200).is_none() && list.end().unwrap().0 == model[199]);
            drop(old);
            if n % 50 == 0 { list.cut(i); list.put(i, Arc::new(One(5))); model[i] = 5; }
        }
        let rest = list.split(150);
        assert!(rest.len() == 50 && list.len() == 150 && list.all().iter().map(|p| p.0).eq(model[..150].iter().copied()));
    }

    /// The heads that a reader has asked for stay true while parts are replaced
    /// or change where they are, and go when parts come or leave.
    #[test]
    fn heads_stay_true() {
        struct End(u64);
        impl Ends for End {
            type Key = u64;
            fn end(&self) -> &u64 { &self.0 }
            fn head(&self) -> u64 { self.0 }
        }
        let truly = |list: &List<End>| list.parts.heads.get().map(|heads| heads.iter().copied().eq(list.parts.all.iter().map(|p| p.0)));
        for shared in [false, true] {
            let mut list = List::of((0..200u64).map(|n| Arc::new(End(n * 100))).collect());
            *list.slot(3).unwrap() = Arc::new(End(301));
            assert!(truly(&list).is_none() && list.heads().len() == 200);
            let mut model: Vec<u64> = list.all().iter().map(|p| p.0).collect();
            let mut kept = Vec::new();
            for n in 0..1000usize {
                if shared { kept = vec![list.clone()]; }
                let i = n * 37 % 200;
                let end = i as u64 * 100 + n as u64 % 100;
                let slot = list.slot(i).unwrap();
                match Arc::get_mut(slot) { Some(part) if n % 3 > 0 => part.0 = end, _ => *slot = Arc::new(End(end)) }
                model[i] = end;
                assert!(truly(&list) == Some(true) && kept.iter().all(|old| truly(old) == Some(true)));
                assert!(list.fresh.len() <= most(200) && list.turns <= 200);
                assert!((0..200).all(|i| list.at(i).unwrap().0 == model[i]));
            }
            assert!(list.all().iter().map(|p| p.0).eq(model.iter().copied()));
            list.cut(7);
            assert!(truly(&list).is_none() && list.heads().len() == 199 && truly(&list) == Some(true));
        }
    }

    /// A row that takes another one's place keeps its number, whether the
    /// leaf is shared or not, and the image before has the old one.
    #[test]
    fn renewed_rows_keep_their_number() {
        let meter = Arc::new(Meter::new(1 << 30, None));
        let home = Home { meter: meter.clone(), cache: None };
        let row = |n: u32, slot: u64, version: u64| -> RowEntry {
            ((n, 1), (slot, version, Bytes::whole(Arc::new(vec![1; n as usize % 90]))))
        };
        let mut pages: Pages<RowEntry> = Pages::default();
        for n in 0..1000 { assert!(pages.change(&(n, 1), Some(row(n, u64::from(n) + 7, 1)), &home).is_ok()); }
        let mut versions = vec![1u64; 1000];
        for round in 2..400u64 {
            let before = pages.clone();
            // The same leaf again and again, so that its notes are placed too.
            for n in [round as u32 % 1000, 500 + round as u32 % 3, 500 + round as u32 % 3] {
                let old = pages.renew(&(n, 1), row(n, 0, round), &home).unwrap();
                assert!(old.1.0 == u64::from(n) + 7 && old.1.1 == versions[n as usize]);
                versions[n as usize] = round;
            }
            let n = 500 + round as u32 % 3;
            assert!(before.get(&(n, 1)).unwrap().unwrap().1.1 < round);
        }
        for n in 0..1000u32 {
            assert!(pages.get(&(n, 1)).unwrap() == Some(row(n, u64::from(n) + 7, versions[n as usize])));
        }
        assert!(pages.clone().renew(&(5, 2), row(5, 0, 1), &home).is_err());
        drop(pages);
        assert!(meter.live() == 0);
    }
}
