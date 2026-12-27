//! The sorted, shared leaves of a snapshot image, and the memory they take.
//!
//! A published leaf never changes: a writer copies it first. So what it holds
//! can be in memory, in the scratch file or in both, and a root that is over
//! its budget only has to forget the leaves that nobody has read lately.
use crate::scratch::{Place, Scratch};
use crate::{corrupt, RowId, SqlError, Tid};
use crate::codec::Input;
use columns::Column;
use std::cmp::Ordering as Order;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

fn full() -> SqlError { SqlError::new("53200", "snapshot budget exhausted".to_string()) }
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_,T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// A leaf is split beyond this many entries or bytes.
const ENTRIES: usize = 128;
const BYTES: usize = 256 * 1024;
/// What a leaf takes when its entries are in the scratch file only.
pub(crate) const SHELL: usize = 224;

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
    pub(crate) fn live(&self) -> usize { self.live.load(Ordering::Relaxed) }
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
pub(crate) trait Entry: Clone {
    type Key: Ord + Clone;
    fn key(&self) -> &Self::Key;
    /// An estimate: the encoded payload plus allocation overhead.
    fn weight(&self) -> usize;
    /// The number of the change that made it, 0 where nobody asks.
    fn version(&self) -> u64;
    fn write(&self, out: &mut Vec<u8>);
    fn read(from: &mut Input) -> Result<Self,SqlError>;
    fn hold(leaf: &Arc<Leaf<Self>>) -> Held;
}

/// A row's identity, the number of the change that made this version of it,
/// and its encoded values.
pub(crate) type Tuple = (RowId,u64,Arc<Vec<u8>>);
pub(crate) type Row = (Tid,Tuple);
pub(crate) type Pair = ((Vec<u8>,Tid),());

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn put_tid(out: &mut Vec<u8>, tid: Tid) {
    out.extend_from_slice(&tid.0.to_le_bytes());
    out.extend_from_slice(&tid.1.to_le_bytes());
}

fn take_bytes(from: &mut Input) -> Result<Vec<u8>,SqlError> {
    let len = usize::try_from(from.long()?).map_err(|_| corrupt())?;
    Ok(from.take(len)?.to_vec())
}

fn take_tid(from: &mut Input) -> Result<Tid,SqlError> { Ok((from.word()?,from.short()?)) }

impl Entry for Row {
    type Key = Tid;
    fn key(&self) -> &Tid { &self.0 }
    fn weight(&self) -> usize { self.1.2.len().saturating_add(200) }
    fn version(&self) -> u64 { self.1.1 }
    fn write(&self, out: &mut Vec<u8>) {
        let (id,version,bytes) = &self.1;
        put_tid(out,self.0);
        out.extend_from_slice(&id.incarnation.to_le_bytes());
        out.extend_from_slice(&id.generation.to_le_bytes());
        out.extend_from_slice(&id.slot.to_le_bytes());
        out.extend_from_slice(&version.to_le_bytes());
        put_bytes(out,bytes);
    }
    fn read(from: &mut Input) -> Result<Row,SqlError> {
        let tid = take_tid(from)?;
        let id = RowId { incarnation: from.word()?, generation: from.long()?, slot: from.long()? };
        let version = from.long()?;
        Ok((tid,(id,version,Arc::new(take_bytes(from)?))))
    }
    fn hold(leaf: &Arc<Leaf<Row>>) -> Held { Held::Rows(Arc::downgrade(leaf)) }
}

impl Entry for Pair {
    type Key = (Vec<u8>,Tid);
    fn key(&self) -> &(Vec<u8>,Tid) { &self.0 }
    fn weight(&self) -> usize { self.0.0.len().saturating_add(112) }
    fn version(&self) -> u64 { 0 }
    fn write(&self, out: &mut Vec<u8>) {
        put_bytes(out,&self.0.0);
        put_tid(out,self.0.1);
    }
    fn read(from: &mut Input) -> Result<Pair,SqlError> {
        let key = take_bytes(from)?;
        Ok(((key,take_tid(from)?),()))
    }
    fn hold(leaf: &Arc<Leaf<Pair>>) -> Held { Held::Pairs(Arc::downgrade(leaf)) }
}

/// A published leaf with its entries in memory, without keeping it alive.
pub(crate) enum Held {
    Rows(Weak<Leaf<Row>>),
    Pairs(Weak<Leaf<Pair>>),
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
}

impl Cache {
    pub(crate) fn new(meter: Arc<Meter>, share: Arc<AtomicUsize>, scratch: Option<Arc<Scratch>>) -> Cache {
        Cache { meter, share, scratch, ring: Mutex::default(), broken: AtomicBool::new(false) }
    }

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

struct Body<T> {
    items: Option<Arc<Vec<T>>>,
    place: Option<Place>,
    /// Columns that were made from the entries, by number. None for one that
    /// no array holds. They go when the entries go.
    columns: Vec<(usize,Made)>,
    /// What the columns weigh.
    extra: usize,
}

pub(crate) type Made = Option<Arc<Column>>;

pub(crate) struct Leaf<T: Entry> {
    last: T::Key,
    /// No entry has a later version.
    newest: u64,
    bytes: usize,
    home: Home,
    entered: AtomicBool,
    used: AtomicBool,
    body: Mutex<Body<T>>,
}

impl<T: Entry> Drop for Leaf<T> {
    fn drop(&mut self) {
        let body = self.body.get_mut().unwrap_or_else(|e| e.into_inner());
        let bytes = if body.items.is_some() { self.bytes.saturating_add(body.extra) } else { 0 };
        self.home.meter.sub(bytes.saturating_add(SHELL));
        let scratch = self.home.cache.as_ref().and_then(|c| c.scratch.as_ref());
        if let (Some(place),Some(scratch)) = (body.place,scratch) { scratch.free(place); }
    }
}

impl<T: Entry> Leaf<T> {
    fn new(items: Vec<T>, newest: u64, home: &Home) -> Result<Leaf<T>,SqlError> { Leaf::of(Arc::new(items),newest,home) }

    fn of(items: Arc<Vec<T>>, newest: u64, home: &Home) -> Result<Leaf<T>,SqlError> {
        let bytes = items.iter().try_fold(0usize, |n,e| n.checked_add(e.weight())).ok_or_else(corrupt)?;
        Leaf::weighed(items,bytes,newest,home)
    }

    /// The same if somebody has added up what they weigh.
    fn weighed(items: Arc<Vec<T>>, bytes: usize, newest: u64, home: &Home) -> Result<Leaf<T>,SqlError> {
        let last = items.last().ok_or_else(corrupt)?.key().clone();
        home.meter.add(bytes.saturating_add(SHELL));
        Ok(Leaf { last, newest, bytes, home: home.clone(), entered: AtomicBool::new(false), used: AtomicBool::new(true),
            body: Mutex::new(Body { items: Some(items), place: None, columns: Vec::new(), extra: 0 }) })
    }

    /// The entries. A scan leaves no mark of use, so that one pass over a
    /// large table doesn't push out what others read again and again.
    pub(crate) fn load(this: &Arc<Self>, scan: bool) -> Result<Arc<Vec<T>>,SqlError> {
        if !scan && !this.used.load(Ordering::Relaxed) { this.used.store(true,Ordering::Relaxed); }
        let mut body = lock(&this.body);
        if let Some(items) = &body.items { return Ok(items.clone()); }
        let cache = this.home.cache.as_ref().ok_or_else(corrupt)?;
        let scratch = cache.scratch.as_ref().ok_or_else(corrupt)?;
        let read = scratch.read(body.place.ok_or_else(corrupt)?).and_then(|bytes| decode(&bytes));
        if read.is_err() { cache.broken.store(true,Ordering::Relaxed); }
        let items = Arc::new(read?);
        this.home.meter.add(this.bytes);
        body.items = Some(items.clone());
        drop(body);
        cache.enter(T::hold(this));
        cache.trim();
        Ok(items)
    }

    /// Forget the entries, unless they were read since the last turn.
    fn turn(&self, scratch: Option<&Scratch>) -> Turn {
        if self.used.swap(false,Ordering::Relaxed) { return Turn::Stays; }
        // Somebody reads it just now.
        let Ok(mut body) = self.body.try_lock() else { return Turn::Stays; };
        let Some(items) = body.items.clone() else { return Turn::Out; };
        if body.place.is_none() {
            let Some(place) = scratch.and_then(|s| s.write(&encode(&items))) else { return Turn::Full; };
            body.place = Some(place);
        }
        body.items = None;
        body.columns = Vec::new();
        let extra = std::mem::take(&mut body.extra);
        drop(body);
        self.home.meter.sub(self.bytes.saturating_add(extra));
        Turn::Out
    }

    /// The columns with these numbers, if all of them were made before.
    pub(crate) fn columns(&self, wanted: &[usize]) -> Option<Vec<Made>> {
        let body = lock(&self.body);
        if body.columns.is_empty() { return None; }
        let mut out = Vec::with_capacity(wanted.len());
        for w in wanted { out.push(body.columns.iter().find(|c| c.0 == *w)?.1.clone()); }
        Some(out)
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
}

impl<T: Entry> Ends for Leaf<T> {
    type Key = T::Key;
    fn end(&self) -> &T::Key { &self.last }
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

/// The entries of some leaves in a row.
fn entries<T: Entry>(leaves: &[Arc<Leaf<T>>]) -> Result<Vec<T>,SqlError> {
    let mut all = Vec::new();
    for leaf in leaves { all.extend_from_slice(&Leaf::load(leaf,true)?); }
    Ok(all)
}

fn encode<T: Entry>(items: &[T]) -> Vec<u8> {
    let mut out = Vec::new();
    for e in items { e.write(&mut out); }
    out
}

fn decode<T: Entry>(bytes: &[u8]) -> Result<Vec<T>,SqlError> {
    let mut from = Input(bytes);
    let mut items = Vec::new();
    while !from.0.is_empty() { items.push(T::read(&mut from)?); }
    Ok(items)
}

/// Neighbouring leaves. Like them, a twig that somebody else may read is
/// copied before a change, so that a commit doesn't touch the directory of
/// the whole relation.
struct Twig<T: Entry> {
    last: T::Key,
    /// No leaf has a later version.
    newest: u64,
    leaves: Vec<Arc<Leaf<T>>>,
    meter: Arc<Meter>,
    charged: usize,
}

/// A twig is divided beyond this many leaves.
const LEAVES: usize = 128;

impl<T: Entry> Drop for Twig<T> {
    fn drop(&mut self) { self.meter.sub(self.charged); }
}

impl<T: Entry> Ends for Twig<T> {
    type Key = T::Key;
    fn end(&self) -> &T::Key { &self.last }
}

impl<T: Entry> Twig<T> {
    fn new(leaves: Vec<Arc<Leaf<T>>>, meter: &Arc<Meter>) -> Result<Twig<T>,SqlError> {
        let last = leaves.last().ok_or_else(corrupt)?.last.clone();
        let mut newest = 0u64;
        for leaf in &leaves { newest = newest.max(leaf.newest); }
        let charged = leaves.len().saturating_mul(16).saturating_add(64);
        meter.add(charged);
        Ok(Twig { last, newest, leaves, meter: meter.clone(), charged })
    }

    /// Take over what became of its leaves, of which there is at least one.
    fn settle(&mut self, newest: u64) {
        if let Some(leaf) = self.leaves.last() {
            if leaf.last != self.last { self.last = leaf.last.clone(); }
        }
        self.newest = self.newest.max(newest);
        let now = self.leaves.len().saturating_mul(16).saturating_add(64);
        self.meter.add(now);
        self.meter.sub(self.charged);
        self.charged = now;
    }

    fn leaf(&self, key: &T::Key) -> usize {
        match self.leaves.binary_search_by(|l| l.last.cmp(key)) { Ok(i) | Err(i) => i }
    }
}

/// Three binary searches for a point. Only the touched leaves are copied,
/// with their twigs and the list of the twigs. Sequential inserts split the
/// last leaf in half.
pub(crate) struct Pages<T: Entry> {
    twigs: Arc<Vec<Arc<Twig<T>>>>,
    /// Keys in the leaves made here that `publish` hasn't handed out yet.
    made: Vec<T::Key>,
}

impl<T: Entry> Clone for Pages<T> {
    fn clone(&self) -> Self { Pages { twigs: self.twigs.clone(), made: self.made.clone() } }
}

impl<T: Entry> Default for Pages<T> {
    fn default() -> Self { Pages { twigs: Arc::new(Vec::new()), made: Vec::new() } }
}

impl<T: Entry> Pages<T> {
    /// The length of the list of twigs; the twigs count their own leaves.
    pub(crate) fn len(&self) -> usize { self.twigs.len() }

    /// Whether these are the very pages of `other`, which takes no look at
    /// the entries. Equal copies aren't.
    pub(crate) fn same(&self, other: &Self) -> bool { Arc::ptr_eq(&self.twigs,&other.twigs) }

    /// What the entries weigh, in memory or not.
    pub(crate) fn bytes(&self) -> usize {
        let mut n = 0usize;
        for twig in self.twigs.iter() { for leaf in &twig.leaves { n = n.saturating_add(leaf.bytes); } }
        n
    }

    fn twig(&self, key: &T::Key) -> usize {
        match self.twigs.binary_search_by(|t| t.last.cmp(key)) { Ok(i) | Err(i) => i }
    }

    /// The leaf where `key` belongs.
    fn page(&self, key: &T::Key) -> Option<&Arc<Leaf<T>>> {
        let twig = self.twigs.get(self.twig(key))?;
        twig.leaves.get(twig.leaf(key))
    }

    pub(crate) fn get(&self, key: &T::Key) -> Result<Option<T>,SqlError> {
        let Some(leaf) = self.page(key) else { return Ok(None); };
        let items = Leaf::load(leaf,false)?;
        let Ok(n) = items.binary_search_by(|e| e.key().cmp(key)) else { return Ok(None); };
        Ok(items.get(n).cloned())
    }

    /// Visit the entries in order while `each` returns true.
    pub(crate) fn scan<F>(&self, mut each: F) -> Result<(),SqlError> where F: FnMut(&T) -> Result<bool,SqlError> {
        for twig in self.twigs.iter() {
            for leaf in &twig.leaves {
                for e in Leaf::load(leaf,true)?.iter() { if !each(e)? { return Ok(()); } }
            }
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
        for twig in self.twigs.iter() { count = count.saturating_add(twig.leaves.len()); }
        count
    }

    /// `scan_part` for whole leaves.
    pub(crate) fn leaves_part<F>(&self, part: usize, of: usize, mut each: F) -> Result<(),SqlError>
    where F: FnMut(&Arc<Leaf<T>>) -> Result<bool,SqlError> {
        let all = self.leaf_count();
        let edge = |n: usize| if n >= of { all } else { all.saturating_mul(n) / of.max(1) };
        let (from,to) = (edge(part),edge(part.saturating_add(1)));
        let mut at = 0usize;
        for twig in self.twigs.iter() {
            let next = at.saturating_add(twig.leaves.len());
            if next > from {
                let mine = twig.leaves.get(from.saturating_sub(at)..to.saturating_sub(at).min(twig.leaves.len())).unwrap_or(&[]);
                for leaf in mine { if !each(leaf)? { return Ok(()); } }
            }
            if next >= to { break; }
            at = next;
        }
        Ok(())
    }

    /// Visit the entries of the leaves that may hold one later than
    /// `version` while `each` returns true.
    pub(crate) fn since<F>(&self, version: u64, mut each: F) -> Result<(),SqlError> where F: FnMut(&T) -> Result<bool,SqlError> {
        for twig in self.twigs.iter() {
            if twig.newest <= version { continue; }
            for leaf in &twig.leaves {
                if leaf.newest <= version { continue; }
                for e in Leaf::load(leaf,false)?.iter() { if !each(e)? { return Ok(()); } }
            }
        }
        Ok(())
    }

    /// Visit the entries from `from` on while `each` returns true;
    /// backwards, from the end down to the leaf where `from` belongs.
    pub(crate) fn walk<F>(&self, from: Option<&T::Key>, backward: bool, mut each: F) -> Result<(),SqlError>
    where F: FnMut(&T) -> Result<bool,SqlError> {
        let first = from.map_or(0, |k| self.twig(k));
        let mut at = if backward { self.twigs.len() } else { first };
        let mut low = from.filter(|_| !backward);
        loop {
            if backward {
                if at <= first { return Ok(()); }
                at = at.saturating_sub(1);
            }
            let Some(twig) = self.twigs.get(at) else { return Ok(()); };
            let start = match from { Some(k) if at == first => twig.leaf(k), _ => 0 };
            // Not `skip`, which walks to `start`.
            let mut leaves = twig.leaves.get(start..).unwrap_or(&[]).iter();
            while let Some(leaf) = if backward { leaves.next_back() } else { leaves.next() } {
                let items = Leaf::load(leaf,false)?;
                let before = match low.take() {
                    Some(k) => match items.binary_search_by(|e| e.key().cmp(k)) { Ok(i) | Err(i) => i },
                    None => 0,
                };
                let mut rows = items.get(before..).unwrap_or(&[]).iter();
                while let Some(e) = if backward { rows.next_back() } else { rows.next() } {
                    if !each(e)? { return Ok(()); }
                }
            }
            if !backward { at = at.saturating_add(1); }
        }
    }

    pub(crate) fn finder(&self) -> Finder<'_,T> { Finder { pages: self, items: None, next: 0 } }

    /// The entries one by one, to compare with another order of them.
    pub(crate) fn cursor(&self) -> Cursor<'_,T> { Cursor { twigs: self.twigs.iter(), leaves: [].iter(), items: None, next: 0 } }

    /// The entries that `new` doesn't have, or has in another version, each
    /// with the one that it has instead, and those that only `new` has. Only
    /// leaves that they don't share are read. None if it's more than `most`.
    fn turned(&self, new: &Self, most: usize) -> Result<Option<Vec<(Option<T>,Option<T>)>>,SqlError> {
        let (gone,come) = apart(&self.twigs,&new.twigs);
        let (mut old,mut now) = (Vec::new(),Vec::new());
        for twig in &gone { old.extend_from_slice(&twig.leaves); }
        for twig in &come { now.extend_from_slice(&twig.leaves); }
        let (gone,come) = apart(&old,&now);
        if gone.len().max(come.len()) > most { return Ok(None); }
        let (old,now) = (entries(&gone)?,entries(&come)?);
        let mut turned = Vec::new();
        let (mut i,mut j) = (0usize,0usize);
        loop {
            let (a,b) = (old.get(i),now.get(j));
            let order = match (a,b) {
                (Some(a),Some(b)) => a.key().cmp(b.key()),
                (Some(_),None) => Order::Less,
                (None,Some(_)) => Order::Greater,
                (None,None) => return Ok(Some(turned)),
            };
            let (a,b) = (if order == Order::Greater { None } else { a },if order == Order::Less { None } else { b });
            if a.is_some() { i = i.saturating_add(1); }
            if b.is_some() { j = j.saturating_add(1); }
            if let (Some(a),Some(b)) = (a,b) { if a.version() == b.version() { continue; } }
            if turned.len() >= most { return Ok(None); }
            turned.push((a.cloned(),b.cloned()));
        }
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
        let slot = twigs.get_mut(at).ok_or_else(corrupt)?;
        if !Arc::ptr_eq(&slot.meter,&home.meter) || Arc::get_mut(slot).is_none() {
            let copy = Twig::new(slot.leaves.clone(),&home.meter)?;
            *slot = Arc::new(copy);
        }
        let twig = Arc::get_mut(slot).ok_or_else(corrupt)?;
        let i = twig.leaf(key).min(twig.leaves.len().saturating_sub(1));
        let slot = twig.leaves.get_mut(i).ok_or_else(corrupt)?;
        // A private directory copies a published leaf onto its own meter
        // before editing, even when it happens to hold the last reference.
        // One that was handed to the cache may be in the scratch file only,
        // so it is copied too, also by the image that made it.
        if !Arc::ptr_eq(&slot.home.meter,&home.meter) || slot.entered.load(Ordering::Relaxed) || Arc::get_mut(slot).is_none() {
            let copy = Leaf::new(Leaf::load(slot,false)?.to_vec(),slot.newest,home)?;
            self.made.push(copy.last.clone());
            *slot = Arc::new(copy);
        }
        let leaf = Arc::get_mut(slot).ok_or_else(corrupt)?;
        let version = value.as_ref().map_or(0, |e| e.version());
        let gain = value.as_ref().map_or(0, |e| e.weight());
        let body = leaf.body.get_mut().unwrap_or_else(|e| e.into_inner());
        let items = Arc::make_mut(body.items.as_mut().ok_or_else(corrupt)?);
        let old = match (items.binary_search_by(|e| e.key().cmp(key)),value) {
            (Ok(n),Some(v)) => Some(std::mem::replace(items.get_mut(n).ok_or_else(corrupt)?,v)),
            (Ok(n),None) if n < items.len() => Some(items.remove(n)),
            (Err(n),Some(v)) if n <= items.len() => { items.insert(n,v); None }
            _ => return Err(corrupt()),
        };
        let loss = old.as_ref().map_or(0, |e| e.weight());
        let bytes = leaf.bytes.checked_add(gain).and_then(|n| n.checked_sub(loss)).ok_or_else(corrupt)?;
        let end = items.last().map(|e| e.key().clone());
        let split = items.len() > ENTRIES || bytes > BYTES && items.len() > 1;
        leaf.home.meter.add(gain);
        leaf.home.meter.sub(loss);
        leaf.bytes = bytes;
        leaf.newest = leaf.newest.max(version);
        match end {
            None => {
                twig.leaves.remove(i);
                if twig.leaves.is_empty() { twigs.remove(at); return Ok(old); }
            }
            Some(end) => {
                if end != leaf.last {
                    // The key by which `publish` finds this leaf may be gone.
                    self.made.push(end.clone());
                    leaf.last = end;
                }
                if split {
                    let (head,tail) = halves(leaf)?;
                    self.made.push(head.last.clone());
                    self.made.push(tail.last.clone());
                    *slot = Arc::new(head);
                    twig.leaves.insert(i.saturating_add(1),Arc::new(tail));
                }
            }
        }
        twig.settle(version);
        if twig.leaves.len() > LEAVES {
            let half = twig.leaves.len() / 2;
            let rest = twig.leaves.split_off(half);
            twig.settle(version);
            let rest = Twig::new(rest,&home.meter)?;
            twigs.insert(at.saturating_add(1),Arc::new(rest));
        }
        Ok(old)
    }

    /// Add entries in rising order, none of which is there yet. Each leaf is
    /// copied once however many of them it gets.
    pub(crate) fn merge(&mut self, items: Vec<T>, home: &Home) -> Result<(),SqlError> {
        let mut new = items.into_iter().peekable();
        while let Some(first) = new.peek() {
            let at = self.twig(first.key()).min(self.twigs.len().saturating_sub(1));
            let (mut leaves,i) = match self.twigs.get(at) {
                Some(twig) => (twig.leaves.clone(),twig.leaf(first.key()).min(twig.leaves.len().saturating_sub(1))),
                None => (Vec::new(),0),
            };
            let old = leaves.get(i).cloned();
            // What lies behind the last leaf belongs to it.
            let end = if at.saturating_add(1) >= self.twigs.len() && i.saturating_add(1) >= leaves.len() { None }
                else { old.as_ref().map(|l| l.last.clone()) };
            let mut part = Vec::new();
            while let Some(e) = new.peek() {
                if end.as_ref().map_or(false, |k| e.key() > k) { break; }
                part.extend(new.next());
            }
            if part.len() < 4 && old.is_some() {
                for e in part {
                    let key = e.key().clone();
                    if self.change(&key,Some(e),home)?.is_some() { return Err(corrupt()); }
                }
                continue;
            }
            let (items,mut newest) = match &old {
                Some(leaf) => (Leaf::load(leaf,false)?,leaf.newest),
                None => (Arc::new(Vec::new()),0),
            };
            // A leaf that is full enough stays as it is if all go behind it.
            let behind = items.len() >= ENTRIES / 2 && items.last().map(|e| e.key()) < part.first().map(|e| e.key());
            let mut before = if behind { [].iter() } else { items.iter() }.peekable();
            let mut all: Vec<T> = Vec::with_capacity(part.len().saturating_add(ENTRIES));
            for e in part {
                while let Some(o) = before.peek() {
                    if o.key() >= e.key() { break; }
                    all.extend(before.next().cloned());
                }
                if before.peek().map_or(false, |o| o.key() == e.key()) || all.last().map_or(false, |o| o.key() >= e.key()) {
                    return Err(corrupt());
                }
                newest = newest.max(e.version());
                all.push(e);
            }
            all.extend(before.cloned());
            let made = divide(all,newest,home)?;
            for leaf in &made { self.made.push(leaf.last.clone()); }
            let mut rest = leaves.split_off(if behind { leaves.len() } else { i });
            if !behind && !rest.is_empty() { rest.remove(0); }
            leaves.extend(made);
            leaves.append(&mut rest);
            self.regrow(at,&leaves,home)?;
        }
        Ok(())
    }

    /// Put these leaves in place of the twig at `at`, or at the end.
    fn regrow(&mut self, at: usize, leaves: &[Arc<Leaf<T>>], home: &Home) -> Result<(),SqlError> {
        // Like leaves, those that are divided get some room.
        let most = if leaves.len() > LEAVES { LEAVES / 4 * 3 } else { LEAVES };
        let twigs = Arc::make_mut(&mut self.twigs);
        let rest = twigs.split_off(at.min(twigs.len()));
        for some in leaves.chunks(most) { twigs.push(Arc::new(Twig::new(some.to_vec(),&home.meter)?)); }
        twigs.extend(rest.into_iter().skip(1));
        Ok(())
    }

    /// `merge` for entries that were cut into leaves beforehand. They are
    /// taken as they are if none that is here belongs between them.
    pub(crate) fn lay(&mut self, parts: &[Cut<T>], newest: u64, home: &Home) -> Result<usize,SqlError> {
        let mut weight = 0usize;
        for p in parts { weight = weight.saturating_add(p.bytes); }
        let (Some(first),Some(last)) = (parts.first(),parts.last()) else { return Ok(0); };
        let (Some(first),Some(last)) = (first.items.first(),last.items.last()) else { return Ok(0); };
        let at = self.twig(first.key()).min(self.twigs.len().saturating_sub(1));
        let (mut leaves,i) = match self.twigs.get(at) {
            Some(t) => (t.leaves.clone(),t.leaf(first.key())),
            None => (Vec::new(),0),
        };
        let between = match leaves.get(i) {
            Some(leaf) => match Leaf::load(leaf,false)?.first() { Some(e) => e.key() <= last.key(), None => true },
            None => false,
        };
        if between {
            let mut all = Vec::new();
            for p in parts { all.extend_from_slice(&p.items); }
            self.merge(all,home)?;
            return Ok(weight);
        }
        let rest = leaves.split_off(i.min(leaves.len()));
        for p in parts {
            let leaf = Leaf::weighed(p.items.clone(),p.bytes,newest,home)?;
            self.made.push(leaf.last.clone());
            leaves.push(Arc::new(leaf));
        }
        leaves.extend(rest);
        self.regrow(at,&leaves,home)?;
        Ok(weight)
    }

    /// Take away entries, given by their keys in rising order. Each leaf is
    /// copied once however many of them it loses. Returns what they weighed.
    pub(crate) fn cut(&mut self, keys: &[T::Key], home: &Home) -> Result<usize,SqlError> {
        // Nothing is ever handed out of a private set.
        if home.cache.is_none() { self.made.clear(); }
        let mut weight = 0usize;
        let mut rest = keys;
        while let Some(first) = rest.first() {
            let at = self.twig(first).min(self.twigs.len().saturating_sub(1));
            let twig = self.twigs.get(at).ok_or_else(corrupt)?.clone();
            let mut leaves = Vec::with_capacity(twig.leaves.len());
            let before = rest.len();
            for leaf in &twig.leaves {
                let mut count = 0usize;
                for k in rest { if *k > leaf.last { break; } count = count.saturating_add(1); }
                if count == 0 { leaves.push(leaf.clone()); continue; }
                let (gone,later) = rest.split_at_checked(count).ok_or_else(corrupt)?;
                rest = later;
                let items = Leaf::load(leaf,false)?;
                let mut left = Vec::with_capacity(items.len().saturating_sub(count));
                let mut gone = gone.iter().peekable();
                for e in items.iter() {
                    if matches!(gone.peek(), Some(k) if *k == e.key()) {
                        weight = weight.saturating_add(e.weight());
                        gone.next();
                    } else { left.push(e.clone()); }
                }
                // One that isn't there, or that was given twice.
                if gone.next().is_some() { return Err(corrupt()); }
                if left.is_empty() { continue; }
                let leaf = Leaf::new(left,leaf.newest,home)?;
                self.made.push(leaf.last.clone());
                leaves.push(Arc::new(leaf));
            }
            if rest.len() == before { return Err(corrupt()); }
            let twigs = Arc::make_mut(&mut self.twigs);
            if leaves.is_empty() { twigs.remove(at); continue; }
            *twigs.get_mut(at).ok_or_else(corrupt)? = Arc::new(Twig::new(leaves,&home.meter)?);
        }
        Ok(weight)
    }

    /// Add a leaf behind all others.
    fn append(&mut self, leaf: Leaf<T>) -> Result<(),SqlError> {
        self.made.push(leaf.last.clone());
        let meter = leaf.home.meter.clone();
        let newest = leaf.newest;
        let leaf = Arc::new(leaf);
        let twigs = Arc::make_mut(&mut self.twigs);
        if let Some(slot) = twigs.last_mut() {
            if let Some(twig) = Arc::get_mut(slot) {
                if twig.leaves.len() < LEAVES / 2 {
                    twig.leaves.push(leaf);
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
        if let (Some(last),Some(next)) = (self.twigs.last(),behind.twigs.first()) {
            if last.last.cmp(&next.last) != Order::Less { return Err(corrupt()); }
        }
        Arc::make_mut(&mut self.twigs).extend(behind.twigs.iter().cloned());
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

/// Entries that will be a leaf, and what they weigh.
#[derive(Clone)]
pub(crate) struct Cut<T: Entry> {
    pub items: Arc<Vec<T>>,
    bytes: usize,
}

/// Cut entries in rising order into leaves that have some room.
pub(crate) fn cut<T: Entry>(items: Vec<T>) -> Vec<Cut<T>> {
    let mut parts = Vec::new();
    let mut part: Vec<T> = Vec::new();
    let mut bytes = 0usize;
    for e in items {
        let weight = e.weight();
        if !part.is_empty() && (part.len() >= ENTRIES / 4 * 3 || bytes.saturating_add(weight) > BYTES) {
            parts.push(Cut { items: Arc::new(std::mem::take(&mut part)), bytes });
            bytes = 0;
        }
        bytes = bytes.saturating_add(weight);
        part.push(e);
    }
    if !part.is_empty() { parts.push(Cut { items: Arc::new(part), bytes }); }
    parts
}

/// Many new rows of a heap and the pairs of its indexes, cut into leaves for
/// the image. The numbers of the rows are still to be given.
#[derive(Clone)]
pub struct Fresh {
    pub(crate) rows: Vec<Cut<Row>>,
    pub(crate) pairs: Vec<(u32,Vec<Cut<Pair>>)>,
}

/// Leaves for these entries, with some room in each if one doesn't do.
fn divide<T: Entry>(items: Vec<T>, newest: u64, home: &Home) -> Result<Vec<Arc<Leaf<T>>>,SqlError> {
    let most = if items.len() > ENTRIES { ENTRIES / 4 * 3 } else { ENTRIES };
    let mut leaves = Vec::new();
    let mut part = Vec::new();
    let mut bytes = 0usize;
    for e in items {
        let weight = e.weight();
        if !part.is_empty() && (part.len() >= most || bytes.saturating_add(weight) > BYTES) {
            leaves.push(Arc::new(Leaf::new(std::mem::take(&mut part),newest,home)?));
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
    let body = leaf.body.get_mut().unwrap_or_else(|e| e.into_inner());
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
}

impl<T: Entry> Finder<'_,T> {
    /// Whether the leaf at hand is the one where `key` belongs.
    fn near(&self, key: &T::Key) -> bool {
        self.items.as_ref().is_some_and(|v| v.first().is_some_and(|e| e.key() <= key) && v.last().is_some_and(|e| e.key() >= key))
    }

    pub(crate) fn seek(&mut self, key: &T::Key) -> Result<Option<&T>,SqlError> {
        if !self.near(key) {
            let Some(leaf) = self.pages.page(key) else { return Ok(None); };
            self.items = Some(Leaf::load(leaf,false)?);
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

pub(crate) struct Cursor<'a,T: Entry> {
    twigs: std::slice::Iter<'a,Arc<Twig<T>>>,
    leaves: std::slice::Iter<'a,Arc<Leaf<T>>>,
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
            if let Some(leaf) = self.leaves.next() {
                self.items = Some(Leaf::load(leaf,true)?);
                self.next = 0;
                continue;
            }
            let Some(twig) = self.twigs.next() else { return Ok(None); };
            self.leaves = twig.leaves.iter();
        }
    }
}

/// All pairs of a new index in rising order, in parts that are a leaf of an
/// image each. The images share them, so that nothing copies a key.
#[derive(Default)]
pub struct Keys {
    parts: Vec<Arc<Vec<Pair>>>,
    len: usize,
    bytes: usize,
}

impl Keys {
    pub(crate) fn new(keys: Vec<(Vec<u8>,Tid)>) -> Keys {
        let mut all = Keys { parts: Vec::with_capacity(keys.len() / (ENTRIES / 2)), len: keys.len(), bytes: 0 };
        let mut part = Vec::with_capacity(ENTRIES / 2);
        for key in keys {
            all.bytes = all.bytes.saturating_add(key.0.len());
            // A key takes a page's third at most, so that `BYTES` isn't reached.
            part.push((key,()));
            if part.len() >= ENTRIES / 2 { all.parts.push(Arc::new(std::mem::replace(&mut part,Vec::with_capacity(ENTRIES / 2)))); }
        }
        if !part.is_empty() { all.parts.push(Arc::new(part)); }
        all
    }

    pub(crate) fn len(&self) -> usize { self.len }

    /// The length of all keys together.
    pub(crate) fn bytes(&self) -> usize { self.bytes }

    pub(crate) fn iter(&self) -> impl Iterator<Item=(&[u8],Tid)> {
        self.parts.iter().flat_map(|part| part.iter()).map(|((key,tid),())| (key.as_slice(),*tid))
    }

    /// The pages of an image that has just these pairs.
    pub(crate) fn pages(&self, home: &Home) -> Result<Pages<Pair>,SqlError> {
        let mut builder = Builder::new();
        for part in &self.parts { builder.share(part,home)?; }
        builder.finish(home)
    }
}

/// Builds the leaves of a whole relation from its entries in order, half
/// full like those that inserts leave behind.
pub(crate) struct Builder<T: Entry> {
    pub(crate) pages: Pages<T>,
    items: Vec<T>,
    bytes: usize,
    newest: u64,
}

impl<T: Entry> Builder<T> {
    pub(crate) fn new() -> Self { Builder { pages: Pages::default(), items: Vec::new(), bytes: 0, newest: 0 } }

    pub(crate) fn add(&mut self, e: T, home: &Home) -> Result<(),SqlError> {
        let before = match (self.items.last(),self.pages.twigs.last()) {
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
        let leaf = Leaf::new(std::mem::take(&mut self.items),self.newest,home)?;
        self.bytes = 0;
        self.keep(leaf,home)
    }

    /// Add a leaf with entries that others hold too.
    fn share(&mut self, items: &Arc<Vec<T>>, home: &Home) -> Result<(),SqlError> {
        self.flush(home)?;
        if let (Some(twig),Some(first)) = (self.pages.twigs.last(),items.first()) {
            if twig.last.cmp(first.key()) != Order::Less { return Err(corrupt()); }
        }
        self.keep(Leaf::of(items.clone(),0,home)?,home)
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

    fn pairs(pages: &Pages<Pair>) -> Vec<Pair> {
        let mut all = Vec::new();
        assert!(pages.scan(|p| { all.push(p.clone()); Ok(true) }).is_ok());
        all
    }

    /// Entries added together leave what adding them one by one leaves.
    #[test]
    fn merged_like_single_changes() {
        let meter = Arc::new(Meter::new(1 << 30, None));
        let home = Home { meter: meter.clone(), cache: None };
        let entry = |n: u32| ((n.to_be_bytes().to_vec(), (n, 1)), ());
        let mut merged: Pages<Pair> = Pages::default();
        let mut single: Pages<Pair> = Pages::default();
        // From, step, count: the first ones, behind all, between them, a few
        // here and there, before all, and more than one twig takes.
        for (from, step, count) in [(100_000u32, 4u32, 500u32), (102_000, 4, 3000), (100_001, 4, 2000),
            (100_002, 1000, 12), (10, 3, 700), (200_000, 1, 20_000), (100_003, 4, 3300)] {
            let old = merged.clone();
            let before = pairs(&old);
            let items: Vec<Pair> = (0..count).map(|i| entry(from + i * step)).collect();
            for e in &items { assert!(matches!(single.change(&e.0, Some(e.clone()), &home), Ok(None))); }
            assert!(merged.merge(items.clone(), &home).is_ok());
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
            assert!(matches!(finder.seek(&(vec![255; 9], (0, 0))), Ok(None)));
            // Taken away together: all, some here and there, those of a stretch.
            for some in [items.clone(), items.iter().step_by(5).cloned().collect(), items.iter().skip(40).take(400).cloned().collect::<Vec<_>>()] {
                let (mut cut, mut one) = (merged.clone(), merged.clone());
                let keys: Vec<_> = some.iter().map(|e| e.0.clone()).collect();
                let weight = some.iter().fold(0, |n, e| n + e.weight());
                assert!(matches!(cut.cut(&keys, &home), Ok(n) if n == weight));
                for k in &keys { assert!(matches!(one.change(k, None, &home), Ok(Some(_)))); }
                assert!(pairs(&cut) == pairs(&one));
                assert!(cut.bytes() == one.bytes());
                if let Some(k) = keys.first() { assert!(cut.cut(std::slice::from_ref(k), &home).is_err()); }
            }
            assert!(pairs(&merged) == pairs(&single));
            for twig in merged.twigs.iter() {
                assert!(!twig.leaves.is_empty() && twig.leaves.len() <= LEAVES);
                for leaf in &twig.leaves {
                    assert!(matches!(Leaf::load(leaf, false), Ok(items) if !items.is_empty() && items.len() <= ENTRIES));
                }
            }
        }
        // One that is there already is a mistake.
        assert!(merged.clone().merge(vec![entry(100_000)], &home).is_err());
        assert!(merged.clone().merge((0..9).map(|i| entry(100_000 + i)).collect(), &home).is_err());
        drop((merged, single));
        assert!(meter.live() == 0);
    }

    /// A private copy follows what others publish as if its own changes had
    /// been made on top, and says so when both changed the same entry.
    #[test]
    fn blended_like_made_again() {
        let meter = Arc::new(Meter::new(1 << 30, None));
        let home = Home { meter: meter.clone(), cache: None };
        let row = |n: u32, version: u64| -> Row {
            ((n, 1), (RowId { incarnation: 1, generation: 1, slot: u64::from(n) }, version, Arc::new(vec![1, 2, 3])))
        };
        let all = |pages: &Pages<Row>| {
            let mut all = Vec::new();
            assert!(pages.scan(|p| { all.push(p.clone()); Ok(true) }).is_ok());
            all
        };
        for start in [0u32, 3, 40_000] {
            let mut base: Pages<Row> = Pages::default();
            for n in 0..start { assert!(base.change(&(n * 4, 1), Some(row(n * 4, 1)), &home).is_ok()); }
            let mut own = base.clone();
            let mut mine: Vec<(Tid, Option<Row>)> = (0..3000).map(|n| ((1_000_000 + n, 1), Some(row(1_000_000 + n, 1 << 63)))).collect();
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
}
