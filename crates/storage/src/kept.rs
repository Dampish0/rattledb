//! Pages that have left the pool, packed, in memory that the machine has to
//! spare. **Each is what its file has**: `DataFiles` takes a page out before it
//! writes to it, and one that was read from the file comes in only if nobody
//! has written there since. So whoever finds a page here needn't read the file,
//! and may forget any page at any time.
//!
//! The pages lie one after the other in segments, and segments in regions of
//! the size that the allocator gets from the system and gives back whole. So
//! nothing is lost between pages, and fewer regions are less memory at once. A
//! page that is taken out leaves its bytes unused until the segment's turn
//! comes: the oldest is emptied for new pages, and what was asked for since
//! then stays in it. One that is mostly unused comes earlier.
//!
//! Pages of indexes have segments of their own, which come long after those of
//! tables: one leaf leads to the rows of many pages, so it spares more reads.
//!
//! As long as all data files seem to fit, pages are packed in the form that takes
//! the least time. When they don't, a read costs more than any packing, and pages
//! get the dense form, which a model of their file makes denser still. The model
//! is learned here from pages of the file and goes with the last of them. Pages in
//! the quick form get the dense one when they leave the pool the next time.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use crate::buffer::PageId;
use crate::pack::{hopeless, pack, pack_densely, unpack, unpack_dense, Model};
use crate::{Page, PAGE_SIZE};

/// The places of so many neighbours are together.
const NEAR: u32 = 16;
/// What they take, with the map's share and the allocator's.
const NEARBY: usize = 192;

/// What a page has before its bytes: its file, its number and their count.
const HEAD: usize = 10;

/// A segment has at most 1 MB, or a `Place` has no room for a position in it.
const SEGMENT: usize = 1 << 20;
/// There are so many of them in a region. The allocator maps what is larger
/// than 32 MB by itself, whatever was freed before.
const SEGMENTS: usize = 33;
/// With a small limit both are smaller: there are about so many regions.
const REGIONS: usize = 8;
/// A page has to fit several times.
const SMALLEST: usize = 64 * 1024;

/// So many segments are looked at for one that has something to forget.
const TRIES: usize = 8;

/// Those of indexes have their turn once while those of tables have so many. So
/// an index that nobody uses any more leaves in the end.
const RARELY: usize = 8;

/// Pages are loaded again when one part in so many is free.
const PART: usize = 8;

/// The first byte of a packed page is its form: the quick one, the dense one
/// without a model, or from here on the dense one with that model of its file.
const QUICK: u8 = 0;
const DENSE: u8 = 1;
const MODELS: u8 = 2;

/// A file gets a model when it has so many pages here, and another one, from pages
/// of more places, when it has far more.
const LEARN: usize = 256;
const AGAIN: usize = 4096;
/// It is made from so many of them.
const SAMPLES: usize = 16;
/// All models take at most one part in so many of the limit.
const SHARE: usize = 64;
/// What one takes.
const MODEL: usize = std::mem::size_of::<Common>();

/// A model, and a number that no other has.
struct Common { number: u64, model: Model }

/// How a page is to be packed.
struct Way { form: u8, common: Option<Arc<Common>> }

/// What is known of a file that has pages here.
struct Of {
    pages: usize,
    /// It is at least so many pages long.
    size: u32,
    models: Vec<Arc<Common>>,
    /// With so many pages the next model is due.
    due: usize,
}

/// Where a page is, in one number: a mark, whether somebody has asked for it,
/// whether it was loaded and nobody ever has, 27 bits for the segment, 20 for
/// the position there and 14 for the length.
#[derive(Clone, Copy, Default, PartialEq)]
struct Place(u64);

const MARK: u64 = 1 << 63;
const ASKED: u64 = 1 << 62;
const LOADED: u64 = 1 << 61;

impl Place {
    fn new(segment: u32, at: usize, len: usize) -> Place {
        Place(MARK | (u64::from(segment) & 0x7ff_ffff) << 34 | (at as u64 & 0xf_ffff) << 14 | len as u64 & 0x3fff)
    }
    fn there(self) -> bool { self.0 & MARK != 0 }
    fn asked(self) -> bool { self.0 & ASKED != 0 }
    /// The same without these two marks.
    fn bare(self) -> Place { Place(self.0 & !(ASKED | LOADED)) }
    fn segment(self) -> u32 { (self.0 >> 34 & 0x7ff_ffff) as u32 }
    fn at(self) -> usize { (self.0 >> 14 & 0xf_ffff) as usize }
    fn len(self) -> usize { (self.0 & 0x3fff) as usize }
}

#[derive(Clone, Copy, Default)]
struct Segment {
    /// Up to here it is filled.
    used: usize,
    /// So much of that are pages that are still here.
    live: usize,
}

/// Segments with pages of one kind.
#[derive(Default)]
struct Queue {
    /// The one that gets the next page.
    open: Option<u32>,
    /// The filled ones, the oldest first.
    filled: VecDeque<u32>,
}

struct Shelf {
    places: BTreeMap<(u32, u32), Box<[Place; NEAR as usize]>>,
    files: BTreeMap<u32, Of>,
    /// The sum of their sizes in pages.
    data: u64,
    /// How many models there are, and how many there have been.
    models: usize,
    numbers: u64,
    /// The limit in bytes.
    most: usize,
    /// How many pages there are, and how many bytes they have.
    pages: usize,
    live: usize,
    /// A region gets memory for a segment when that is used first.
    regions: Vec<Option<Vec<u8>>>,
    segments: Vec<Segment>,
    /// Those without pages.
    free: Vec<u32>,
    tables: Queue,
    indexes: Queue,
    /// How many segments had to make room since one of an index had to.
    turns: usize,
    /// All room was used up, and there hasn't been much since.
    full: bool,
    /// How many regions there may be.
    allowed: usize,
    /// The size of a segment, and how many a region has.
    size: usize,
    per: usize,
}

/// The page whose bytes begin here, and how many they are.
fn header(region: &[u8], at: usize) -> Option<(PageId, usize)> {
    let head = region.get(at..)?.first_chunk::<HEAD>()?;
    let [a, b, c, d, e, f, g, h, i, j] = *head;
    Some(((u32::from_le_bytes([a, b, c, d]), u32::from_le_bytes([e, f, g, h])), usize::from(u16::from_le_bytes([i, j]))))
}

impl Shelf {
    fn held(&self) -> usize { self.regions.iter().filter(|r| r.is_some()).count() }

    fn queue(&mut self, index: bool) -> &mut Queue { if index { &mut self.indexes } else { &mut self.tables } }

    fn region(&self) -> usize { self.size.saturating_mul(self.per) }

    fn bytes(&self) -> usize {
        self.held().saturating_mul(self.region()).saturating_add(self.beside())
    }

    /// What is needed beside the regions.
    fn beside(&self) -> usize { self.places.len().saturating_mul(NEARBY).saturating_add(self.models.saturating_mul(MODEL)) }

    /// Whether room is worth more than time. The quick form makes most files a
    /// little less than half as large. Those that it doesn't may use up the room,
    /// but only what lies there counts: writes alone fill it with what is no more.
    fn dense(&self) -> bool {
        let little = self.full && self.live / 3 > self.allowed.saturating_mul(self.region()) / 4;
        little || self.data.saturating_mul(PAGE_SIZE as u64) > (self.most as u64).saturating_add(self.most as u64 / 2)
    }

    fn common(&self, rel: u32, form: u8) -> Option<&Arc<Common>> {
        self.files.get(&rel)?.models.get(usize::from(form.checked_sub(MODELS)?))
    }

    /// How the next page of this file is packed: with its last model.
    fn way(&self, rel: u32) -> Way {
        if !self.dense() { return Way { form: QUICK, common: None }; }
        let models = self.files.get(&rel).map_or(0, |f| f.models.len());
        let form = MODELS.saturating_add(models.min(200) as u8).saturating_sub(1);
        Way { form, common: self.common(rel, form).cloned() }
    }

    /// Whether what `way` needs is still here. If not, nobody could read the page.
    fn knows(&self, rel: u32, way: &Way) -> bool {
        way.common.as_ref().map_or(true, |own| self.common(rel, way.form).map_or(false, |c| c.number == own.number))
    }

    /// Whether a page has the quick form, and should have the other.
    fn outdated(&self, place: Place) -> bool {
        if !self.dense() || place.len() == PAGE_SIZE { return false; }
        let (r, base) = self.within(place.segment());
        let at = base.saturating_add(place.at()).saturating_add(HEAD);
        self.regions.get(r).and_then(|r| r.as_ref()).and_then(|r| r.get(at)) == Some(&QUICK)
    }

    /// The pages to make a model of this file from, if one is due. It is then on its way.
    fn samples(&mut self, rel: u32) -> Vec<PageId> {
        let room = self.models.saturating_add(1).saturating_mul(MODEL) <= self.most / SHARE;
        let dense = self.dense();
        let Some(file) = self.files.get_mut(&rel) else { return Vec::new(); };
        if !dense || !room || file.pages < file.due { return Vec::new(); }
        file.due = usize::MAX;
        let step = self.places.range((rel, 0)..=(rel, u32::MAX)).count().div_ceil(SAMPLES).max(1);
        let mut samples = Vec::with_capacity(SAMPLES);
        for ((_, group), near) in self.places.range((rel, 0)..=(rel, u32::MAX)).step_by(step) {
            if let Some(i) = near.iter().position(|p| p.there()) { samples.push((rel, group.saturating_mul(NEAR).saturating_add(i as u32))); }
        }
        // The first ones are what the others are compared with. The first pages of a
        // file are often unlike the rest.
        let half = samples.len() / 2;
        samples.rotate_left(half);
        samples
    }

    /// Use this model from now on, or the one that there is.
    fn learned(&mut self, rel: u32, model: Option<Model>) {
        let number = self.numbers;
        let Some(file) = self.files.get_mut(&rel) else { return; };
        // While another file with this number has come, it may have its own.
        if file.due != usize::MAX { return; }
        if file.pages < AGAIN { file.due = AGAIN; }
        let Some(model) = model else { return; };
        file.models.push(Arc::new(Common { number, model }));
        self.numbers = number.wrapping_add(1);
        self.models = self.models.saturating_add(1);
        self.fit(self.most);
    }

    /// The region of a segment, and where that begins in it.
    fn within(&self, s: u32) -> (usize, usize) {
        let s = s as usize;
        (s.checked_div(self.per).unwrap_or(0), s.checked_rem(self.per).unwrap_or(0).saturating_mul(self.size))
    }

    fn place(&self, (rel, n): PageId) -> Option<Place> {
        self.places.get(&(rel, n / NEAR))?.get((n % NEAR) as usize).copied().filter(|p| p.there())
    }

    fn place_mut(&mut self, (rel, n): PageId) -> Option<&mut Place> {
        self.places.get_mut(&(rel, n / NEAR))?.get_mut((n % NEAR) as usize).filter(|p| p.there())
    }

    fn remove(&mut self, key: PageId) -> bool {
        let Some(place) = self.place(key) else { return false; };
        if let Some(s) = self.segments.get_mut(place.segment() as usize) {
            s.live = s.live.saturating_sub(place.len().saturating_add(HEAD));
        }
        self.lose(key);
        true
    }

    /// The place of a page whose segment knows of it already.
    fn lose(&mut self, (rel, n): PageId) {
        let group = (rel, n / NEAR);
        let Some(near) = self.places.get_mut(&group) else { return; };
        if let Some(place) = near.get_mut((n % NEAR) as usize) {
            self.live = self.live.saturating_sub(place.len().saturating_add(HEAD));
            *place = Place::default();
        }
        if near.iter().all(|p| !p.there()) { self.places.remove(&group); }
        self.pages = self.pages.saturating_sub(1);
        let Some(file) = self.files.get_mut(&rel) else { return; };
        file.pages = file.pages.saturating_sub(1);
        if file.pages > 0 { return; }
        self.data = self.data.saturating_sub(u64::from(file.size));
        self.models = self.models.saturating_sub(file.models.len());
        self.files.remove(&rel);
    }

    /// Memory for more segments.
    fn grow(&mut self) -> bool {
        let mut region: Vec<u8> = Vec::new();
        if region.try_reserve_exact(self.region()).is_err() { return false; }
        let at = match self.regions.iter().position(|r| r.is_none()) {
            Some(at) => at,
            None => { self.regions.push(None); self.regions.len().saturating_sub(1) }
        };
        if let Some(place) = self.regions.get_mut(at) { *place = Some(region); }
        let first = at.saturating_mul(self.per);
        let end = first.saturating_add(self.per);
        if self.segments.len() < end { self.segments.resize(end, Segment::default()); }
        for s in (first..end).rev() {
            if let Some(segment) = self.segments.get_mut(s) { *segment = Segment::default(); }
            self.free.push(s as u32);
        }
        true
    }

    /// Whether there is room for many pages that no other has to leave. Once it
    /// was used up, there has to be a good part of it again: what changes make
    /// free here and there isn't worth long reads.
    fn roomy(&mut self) -> bool {
        if self.full {
            let empty = |s: &&u32| self.segments.get(**s as usize).map_or(false, |s| s.live == 0);
            let some = self.tables.filled.iter().chain(&self.indexes.filled).filter(empty).count().saturating_add(self.free.len())
                .saturating_add(self.allowed.saturating_sub(self.held()).saturating_mul(self.per));
            self.full = some.saturating_mul(PART) < self.allowed.saturating_mul(self.per);
        }
        self.allowed > 0 && !self.full
    }

    /// A segment with room for more. With `spare` only one that is empty.
    /// Without any, the room is used up.
    fn next(&mut self, spare: bool) -> Option<u32> {
        if self.free.is_empty() && self.held() < self.allowed { self.grow(); }
        if let Some(s) = self.free.pop() { return Some(s); }
        if let Some((index, at)) = self.find(&|s| s.live == 0) {
            let s = self.queue(index).filled.remove(at)?;
            self.clean(s, true);
            return Some(s);
        }
        self.full = true;
        if spare { return None; }
        for turn in 1..=TRIES {
            let (index, at) = self.oldest();
            let s = self.queue(index).filled.remove(at)?;
            self.clean(s, turn == TRIES);
            if self.segments.get(s as usize).map_or(false, |own| own.used <= self.size / 4 * 3) { return Some(s); }
            self.queue(index).filled.push_back(s);
        }
        None
    }

    /// The first filled segment that is like this, one of tables if there is any.
    fn find(&self, like: &dyn Fn(&Segment) -> bool) -> Option<(bool, usize)> {
        let is = |s: &u32| self.segments.get(*s as usize).map_or(false, like);
        let table = self.tables.filled.iter().position(is).map(|at| (false, at));
        table.or_else(|| self.indexes.filled.iter().position(is).map(|at| (true, at)))
    }

    /// Whose turn it is to make room.
    fn oldest(&mut self) -> (bool, usize) {
        if let Some(wasted) = self.find(&|s| s.live < s.used / 2) { return wasted; }
        self.turns = self.turns.saturating_add(1);
        let (tables, indexes) = (self.tables.filled.len(), self.indexes.filled.len());
        let index = tables == 0 || indexes > 0 && self.turns.saturating_mul(indexes) >= tables.saturating_mul(RARELY);
        if index { self.turns = 0; }
        (index, 0)
    }

    /// Leave in a segment only the pages that somebody has asked for since the
    /// last time, or with `all` none, and move them together.
    fn clean(&mut self, s: u32, all: bool) {
        let (r, base) = self.within(s);
        let Some(mut region) = self.regions.get_mut(r).and_then(|r| r.take()) else { return; };
        let used = self.segments.get(s as usize).map_or(0, |s| s.used);
        let (mut at, mut to) = (0usize, 0usize);
        while at < used {
            let Some((key, len)) = header(&region, base.saturating_add(at)) else { break; };
            let whole = len.saturating_add(HEAD);
            let next = at.saturating_add(whole);
            let place = self.place(key).filter(|p| p.bare() == Place::new(s, at, len));
            if let Some(place) = place {
                let from = base.saturating_add(at);
                if place.asked() && !all && base.saturating_add(next) <= region.len() && to <= at {
                    region.copy_within(from..from.saturating_add(whole), base.saturating_add(to));
                    if let Some(place) = self.place_mut(key) { *place = Place::new(s, to, len); }
                    to = to.saturating_add(whole);
                } else {
                    self.lose(key);
                }
            }
            at = next;
        }
        if let Some(own) = self.segments.get_mut(s as usize) { *own = Segment { used: to, live: to }; }
        if let Some(r) = self.regions.get_mut(r) { *r = Some(region); }
    }

    fn put(&mut self, key: PageId, bytes: &[u8], way: &Way, index: bool, spare: bool) -> Option<()> {
        let whole = bytes.len().saturating_add(HEAD);
        self.remove(key);
        let fits = |shelf: &Shelf, s: u32| shelf.segments.get(s as usize).map_or(false, |own| own.used.saturating_add(whole) <= shelf.size);
        let s = match self.queue(index).open.filter(|s| fits(self, *s)) {
            Some(s) => s,
            None => {
                let queue = self.queue(index);
                if let Some(s) = queue.open.take() { queue.filled.push_back(s); }
                let s = self.next(spare)?;
                self.queue(index).open = Some(s);
                s
            }
        };
        // The model may have gone with the last page of the file, also just now.
        if !self.knows(key.0, way) { return None; }
        let (r, base) = self.within(s);
        let end = base.saturating_add(self.size);
        let own = self.segments.get_mut(s as usize)?;
        let region = self.regions.get_mut(r)?.as_mut()?;
        if region.len() < end { region.resize(end, 0); }
        let from = base.saturating_add(own.used);
        let room = region.get_mut(from..from.checked_add(whole)?)?;
        let (head, body) = room.split_at_mut_checked(HEAD)?;
        head.get_mut(..4)?.copy_from_slice(&key.0.to_le_bytes());
        head.get_mut(4..8)?.copy_from_slice(&key.1.to_le_bytes());
        head.get_mut(8..)?.copy_from_slice(&u16::try_from(bytes.len()).ok()?.to_le_bytes());
        body.copy_from_slice(bytes);
        let mut place = Place::new(s, own.used, bytes.len());
        if spare { place.0 |= LOADED; }
        own.used = own.used.saturating_add(whole);
        own.live = own.live.saturating_add(whole);
        let near = self.places.entry((key.0, key.1 / NEAR)).or_insert_with(|| Box::new([Place::default(); NEAR as usize]));
        *near.get_mut((key.1 % NEAR) as usize)? = place;
        self.pages = self.pages.saturating_add(1);
        self.live = self.live.saturating_add(whole);
        let file = self.files.entry(key.0).or_insert_with(|| Of { pages: 0, size: 0, models: Vec::new(), due: LEARN });
        file.pages = file.pages.saturating_add(1);
        let size = key.1.saturating_add(1).max(file.size);
        self.data = self.data.saturating_add(u64::from(size.saturating_sub(file.size)));
        file.size = size;
        Some(())
    }

    /// Give a region back, that of the oldest pages.
    fn drop_region(&mut self) -> bool {
        let s = self.tables.filled.front().or(self.free.first()).or(self.indexes.filled.front()).copied().or(self.tables.open).or(self.indexes.open);
        let Some(s) = s else { return false; };
        let (r, _) = self.within(s);
        let first = r.saturating_mul(self.per);
        for s in first..first.saturating_add(self.per) { self.clean(s as u32, true); }
        let per = self.per;
        let gone = |s: &u32| (*s as usize).checked_div(per) == Some(r);
        self.free.retain(|s| !gone(s));
        for queue in [&mut self.tables, &mut self.indexes] {
            queue.filled.retain(|s| !gone(s));
            if queue.open.map_or(false, |s| gone(&s)) { queue.open = None; }
        }
        if let Some(r) = self.regions.get_mut(r) { *r = None; }
        true
    }

    /// Take at most so many bytes from now on. If that makes all of it go, or if
    /// the regions are far too small for the new limit, they get another size.
    fn limit(&mut self, bytes: usize) {
        self.most = bytes;
        let size = (bytes / REGIONS / SEGMENTS).clamp(SMALLEST, SEGMENT);
        let per = (bytes / REGIONS).checked_div(size).unwrap_or(1).clamp(1, SEGMENTS);
        if size.saturating_mul(per) / 4 > self.region() { while self.drop_region() {} }
        if self.held() > 0 { self.fit(bytes); }
        if self.held() > 0 { return; }
        self.regions.clear();
        self.segments.clear();
        self.full = false;
        (self.size, self.per) = (size, per);
        self.fit(bytes);
    }

    /// Give back regions until there are no more than so many bytes allow.
    fn fit(&mut self, bytes: usize) {
        loop {
            let room = bytes.saturating_sub(self.beside());
            self.allowed = room.checked_div(self.region()).unwrap_or(0);
            if self.held() <= self.allowed || !self.drop_region() { return; }
        }
    }
}

pub(crate) struct Kept {
    shelf: Mutex<Shelf>,
    /// The limit in bytes. With 0 nothing is kept.
    limit: AtomicUsize,
    /// Whether there is room for pages that nobody has asked for yet.
    roomy: AtomicBool,
    /// So many pages that were loaded were asked for later.
    spared: AtomicU64,
}

impl Kept {
    pub fn new() -> Kept {
        let shelf = Shelf { places: BTreeMap::new(), files: BTreeMap::new(), data: 0, models: 0, numbers: 0, most: 0, pages: 0, live: 0,
            regions: Vec::new(), segments: Vec::new(), free: Vec::new(), tables: Queue::default(), indexes: Queue::default(), turns: 0,
            full: false, allowed: 0, size: SMALLEST, per: 1 };
        Kept { shelf: Mutex::new(shelf), limit: AtomicUsize::new(0), roomy: AtomicBool::new(false), spared: AtomicU64::new(0) }
    }

    fn lock(&self) -> MutexGuard<'_, Shelf> { self.shelf.lock().unwrap_or_else(|e| e.into_inner()) }

    pub fn on(&self) -> bool { self.limit.load(Ordering::Acquire) != 0 }

    pub fn roomy(&self) -> bool { self.roomy.load(Ordering::Relaxed) }

    /// How many reads were spared by loading: each page counts once, as it
    /// would have been here from then on in any case.
    pub fn spared(&self) -> u64 { self.spared.load(Ordering::Relaxed) }

    pub fn limit(&self) -> usize { self.limit.load(Ordering::Acquire) }

    /// What it takes, and how many pages it has.
    pub fn size(&self) -> (usize, usize) {
        let shelf = self.lock();
        (shelf.bytes(), shelf.pages)
    }

    /// How many bytes a page takes. While there are few, half of its size.
    pub fn each(&self) -> usize {
        let shelf = self.lock();
        if shelf.pages < 1000 { return PAGE_SIZE / 2; }
        shelf.live.checked_div(shelf.pages).unwrap_or(PAGE_SIZE).saturating_add(NEARBY / NEAR as usize)
    }

    /// Whether so few of these pages are missing that no long read is worth it.
    pub fn has_most(&self, rel: u32, first: u32, count: u32) -> bool {
        let shelf = self.lock();
        let missing = (first..first.saturating_add(count)).filter(|n| shelf.place((rel, *n)).is_none()).count();
        missing.saturating_mul(PART) <= count as usize
    }

    /// Whether pages had to go for it.
    pub fn set_limit(&self, bytes: usize) -> bool {
        let mut shelf = self.lock();
        let had = shelf.pages;
        shelf.limit(bytes);
        let some = shelf.allowed > 0;
        self.limit.store(if some { bytes } else { 0 }, Ordering::Release);
        self.roomy.store(some && shelf.roomy(), Ordering::Relaxed);
        shelf.pages < had
    }

    pub fn has(&self, key: PageId) -> bool { self.on() && self.lock().place(key).is_some() }

    /// The page, if it is here. With `asked` it then stays longer.
    pub fn get(&self, key: PageId, p: &mut Page, asked: bool) -> bool {
        if !self.on() { return false; }
        let mut packed = [0u8; PAGE_SIZE];
        let mut shelf = self.lock();
        let Some(place) = shelf.place_mut(key) else { return false; };
        if asked {
            if place.0 & LOADED != 0 { self.spared.fetch_add(1, Ordering::Relaxed); }
            place.0 = place.0 & !LOADED | ASKED;
        }
        let place = *place;
        let (r, base) = shelf.within(place.segment());
        let from = base.saturating_add(place.at()).saturating_add(HEAD);
        let bytes = shelf.regions.get(r).and_then(|r| r.as_ref()).and_then(|r| r.get(from..from.saturating_add(place.len())));
        let Some((own, bytes)) = packed.get_mut(..place.len()).zip(bytes) else { return false; };
        own.copy_from_slice(bytes);
        let form = own.first().copied().unwrap_or(QUICK);
        let common = if place.len() == PAGE_SIZE { None } else { shelf.common(key.0, form).cloned() };
        drop(shelf);
        if place.len() == PAGE_SIZE { *p = packed; return true; }
        let own = packed.get(1..place.len());
        let done = own.and_then(|own| if form == QUICK { unpack(own, p) } else { unpack_dense(own, common.as_ref().map(|c| &c.model), p) });
        if done.is_some() { return true; }
        // It can't be used, and the file has it.
        self.remove(key);
        false
    }

    /// Keep a page that leaves the pool. The caller has it for itself, and its
    /// file has the same.
    pub fn put(&self, key: PageId, p: &Page) {
        self.add(key, p, None);
    }

    /// Keep a page that was read from its file, if no other has to leave for it
    /// and `current` still says that the file has the same.
    pub fn put_spare(&self, key: PageId, p: &Page, current: &dyn Fn() -> bool) {
        if !self.roomy() { return; }
        self.add(key, p, Some(current));
    }

    fn add(&self, key: PageId, p: &Page, current: Option<&dyn Fn() -> bool>) {
        if !self.on() { return; }
        let shelf = self.lock();
        if shelf.place(key).map_or(false, |place| current.is_some() || !shelf.outdated(place)) { return; }
        let way = shelf.way(key.0);
        drop(shelf);
        let mut out = Vec::with_capacity(PAGE_SIZE);
        let done = if hopeless(p) { false } else if way.form == QUICK {
            // `pack` empties what it writes to.
            let done = pack(p, &mut out);
            if done { out.insert(0, QUICK); }
            done
        } else {
            out.push(way.form);
            pack_densely(p, way.common.as_ref().map(|c| &c.model), &mut out)
        };
        let bytes = if done { out.as_slice() } else { p.as_slice() };
        let mut shelf = self.lock();
        if let Some(current) = current {
            // Whoever writes takes the page out under this lock, after `current`
            // has begun to say no.
            if shelf.place(key).is_some() || !current() { return; }
        }
        shelf.put(key, bytes, &way, crate::page::of_index(p), current.is_some());
        self.roomy.store(!shelf.full, Ordering::Relaxed);
        let samples = shelf.samples(key.0);
        drop(shelf);
        if !samples.is_empty() { self.learn(key.0, &samples); }
    }

    /// Make a model of a file from these pages. That takes some milliseconds, once or
    /// twice for each large file.
    #[cold]
    fn learn(&self, rel: u32, samples: &[PageId]) {
        let mut pages = Vec::with_capacity(samples.len());
        let mut p = [0u8; PAGE_SIZE];
        for key in samples { if self.get(*key, &mut p, false) { pages.push(p); } }
        let pages: Vec<&[u8]> = pages.iter().map(|p| p.as_slice()).collect();
        let model = Model::new(&pages);
        self.lock().learned(rel, model);
    }

    /// These pages of a file are about to be written.
    pub fn take_out(&self, rel: u32, first: u32, last: u32) {
        if !self.on() { return; }
        let mut shelf = self.lock();
        for n in first..=last { shelf.remove((rel, n)); }
    }

    fn remove(&self, key: PageId) { self.lock().remove(key); }

    /// Forget all pages of a file.
    pub fn forget(&self, rel: u32) {
        if !self.on() { return; }
        let mut shelf = self.lock();
        let groups: Vec<u32> = shelf.places.range((rel, 0)..=(rel, u32::MAX)).map(|(key, _)| key.1).collect();
        for group in groups {
            let first = group.saturating_mul(NEAR);
            for n in first..first.saturating_add(NEAR) { shelf.remove((rel, n)); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::tests::{page, rows, Dice};

    /// The counts agree with what is there.
    fn sound(kept: &Kept) {
        let shelf = kept.lock();
        let mut live = vec![0usize; shelf.segments.len()];
        let mut pages = 0;
        for ((rel, group), near) in &shelf.places {
            assert!(near.iter().any(|p| p.there()));
            for (i, p) in near.iter().enumerate().filter(|(_, p)| p.there()) {
                let (r, base) = shelf.within(p.segment());
                let region = shelf.regions[r].as_ref().unwrap();
                assert!(header(region, base + p.at()) == Some(((*rel, group * NEAR + i as u32), p.len())));
                live[p.segment() as usize] += p.len() + HEAD;
                pages += 1;
            }
        }
        assert!(pages == shelf.pages && shelf.held() <= shelf.allowed);
        assert!(shelf.live == live.iter().sum::<usize>());
        let mut of: BTreeMap<u32, (usize, u32)> = BTreeMap::new();
        for ((rel, group), near) in &shelf.places {
            let own = of.entry(*rel).or_default();
            for i in (0..NEAR).filter(|i| near[*i as usize].there()) { own.0 += 1; own.1 = own.1.max(group * NEAR + i + 1); }
        }
        assert!(of.len() == shelf.files.len() && shelf.files.iter().all(|(rel, f)| of[rel].0 == f.pages && of[rel].1 <= f.size));
        assert!(shelf.data == shelf.files.values().map(|f| u64::from(f.size)).sum::<u64>());
        assert!(shelf.models == shelf.files.values().map(|f| f.models.len()).sum::<usize>());
        for (s, own) in shelf.segments.iter().enumerate() { assert!(own.live == live[s] && own.live <= own.used && own.used <= shelf.size); }
        let mut all: Vec<u32> = shelf.free.iter().copied().collect();
        for queue in [&shelf.tables, &shelf.indexes] { all.extend(queue.filled.iter().chain(&queue.open)); }
        all.sort();
        let there: Vec<u32> = (0..shelf.segments.len() as u32).filter(|s| shelf.regions[shelf.within(*s).0].is_some()).collect();
        assert!(all == there);
    }

    /// Beside a plain map: whatever is found is what was put in last.
    #[test]
    fn like_a_map_that_forgets() {
        let mut dice = Dice(3);
        let kept = Kept::new();
        let mut p = [0; PAGE_SIZE];
        assert!(!kept.on() && !kept.get((1, 1), &mut p, true));
        kept.put((1, 1), &p);
        assert!(kept.size() == (0, 0));
        let mut model: BTreeMap<PageId, Page> = BTreeMap::new();
        let limits = [1 << 20, 3 << 20, 600_000, 0, 9 << 20];
        kept.set_limit(limits[0]);
        let mut found = 0;
        for i in 0..60_000 {
            let key = (1 + dice.roll(3) as u32, dice.roll(700) as u32);
            match dice.roll(20) {
                0..=8 => {
                    if kept.get(key, &mut p, i % 2 == 0) { found += 1; assert!(model.get(&key) == Some(&p)); }
                }
                9..=13 => {
                    kept.take_out(key.0, key.1, key.1);
                    let new = page(&mut dice, [0, 10, 256][i % 3]);
                    kept.put(key, &new);
                    model.insert(key, new);
                }
                14..=17 => {
                    // The file's page, which is what is kept if it is.
                    let new = *model.entry(key).or_insert([i as u8; PAGE_SIZE]);
                    kept.put_spare(key, &new, &|| true);
                    kept.put_spare((9, key.1), &new, &|| false);
                }
                18 => {
                    let last = key.1 + dice.roll(40) as u32;
                    kept.take_out(key.0, key.1, last);
                    for n in key.1..=last { model.remove(&(key.0, n)); assert!(!kept.has((key.0, n))); }
                }
                _ if dice.roll(40) == 0 => {
                    kept.forget(key.0);
                    model.retain(|k, _| k.0 != key.0);
                    assert!((0..800).all(|n| !kept.has((key.0, n))));
                }
                _ if dice.roll(40) == 0 => {
                    let limit = limits[dice.roll(limits.len())];
                    kept.set_limit(limit);
                    assert!(kept.on() == (limit > 0));
                }
                _ => {}
            }
            assert!(!kept.has((9, key.1)));
            let (bytes, _) = kept.size();
            // The places of the last pages may come on top until the next look.
            assert!(bytes <= kept.limit().saturating_add(NEARBY * 200));
            if i % 500 == 0 { sound(&kept); }
        }
        assert!(found > 1000);
        kept.set_limit(0);
        assert!(kept.size() == (0, 0));
    }

    /// What nobody asks for goes first, and spare pages push nobody out.
    #[test]
    fn asked_for_pages_stay() {
        let mut dice = Dice(5);
        let kept = Kept::new();
        kept.set_limit(2 << 20);
        let mut p = [0; PAGE_SIZE];
        for n in 0..40 { kept.put((1, n), &page(&mut dice, 256)); }
        assert!(kept.roomy());
        for n in 1000..4000 {
            kept.put_spare((1, n), &page(&mut dice, 256), &|| true);
        }
        assert!(!kept.roomy() && (0..40).all(|n| kept.has((1, n))) && !kept.has((1, 3999)));
        for n in 5000..7000 {
            for hot in 0..40 { assert!(kept.get((1, hot), &mut p, true)); }
            kept.put((1, n), &page(&mut dice, 256));
        }
        assert!(kept.has((1, 6999)) && !kept.has((1, 5000)));
        sound(&kept);
        // A few that go don't.
        for n in (6700..6990).step_by(10) { kept.take_out(1, n, n); }
        kept.set_limit(2 << 20);
        assert!(!kept.roomy());
        // Less room: some of the pages go, the rest is still right.
        let before = kept.size();
        kept.set_limit(1 << 20);
        let after = kept.size();
        assert!(after.0 <= 1 << 20 && after.1 < before.1 && after.1 > 0);
        sound(&kept);
        // All of a file makes room for others.
        kept.forget(1);
        assert!(!kept.set_limit(1 << 20) && kept.roomy());
        kept.put_spare((2, 1), &p, &|| true);
        assert!(kept.has((2, 1)) && kept.size().1 == 1 && kept.spared() == 0);
        // Only the first time was thanks to the loader.
        for _ in 0..3 { assert!(kept.get((2, 1), &mut p, true) && kept.spared() == 1); }
        sound(&kept);
    }

    /// Pages of tables push each other out long before those of an index, which
    /// go in the end if nobody asks for them.
    #[test]
    fn indexes_go_last() {
        let mut dice = Dice(7);
        let kept = Kept::new();
        kept.set_limit(4 << 20);
        let mut leaf = |n: u32| { let mut p = page(&mut dice, 256); p[13] = 2; kept.put((1, n), &p); };
        for n in 0..100 { leaf(n); }
        let mut dice = Dice(8);
        let mut p = [0; PAGE_SIZE];
        let mut table = |n: u32| { let mut p = page(&mut dice, 256); p[13] = 0; kept.put((2, n), &p); };
        for n in 0..1200 { table(n); }
        assert!(!kept.has((2, 0)) && (0..100).all(|n| kept.has((1, n))));
        for n in 1200..12_000 {
            table(n);
            if n % 50 == 0 { for n in 0..50 { kept.get((1, n), &mut p, true); } }
        }
        // The last ones are in the segment that would get the next.
        assert!((0..50).all(|n| kept.has((1, n))) && (50..70).all(|n| !kept.has((1, n))));
        sound(&kept);
    }

    #[test]
    fn what_is_worth_a_long_read() {
        let kept = Kept::new();
        kept.set_limit(4 << 20);
        let mut dice = Dice(9);
        assert!(!kept.has_most(1, 32, 32) && kept.each() == PAGE_SIZE / 2);
        for n in 32..60 { kept.put((1, n), &page(&mut dice, 10)); }
        assert!(kept.has_most(1, 32, 32) && !kept.has_most(1, 24, 32));
        for n in 100..1100 { kept.put((1, n), &page(&mut dice, 0)); }
        assert!(kept.each() < PAGE_SIZE / 2);
    }

    /// Files that don't fit are packed densely, with a model of their own that goes
    /// with them, and what was packed quickly before is packed again.
    #[test]
    fn dense_when_room_is_short() {
        let mut dice = Dice(9);
        let kept = Kept::new();
        let mut p = [0; PAGE_SIZE];
        let form = |key: PageId| {
            let shelf = kept.lock();
            let place = shelf.place(key).unwrap();
            let (r, base) = shelf.within(place.segment());
            (shelf.regions[r].as_ref().unwrap()[base + place.at() + HEAD], place.len())
        };
        // 6000 pages are more than one and a half times 24 MB, and 1000 aren't.
        kept.set_limit(24 << 20);
        let pages: Vec<Page> = (0..6000).map(|_| rows(&mut dice)).collect();
        for n in 0..1000 { kept.put((1, n), &pages[n as usize]); }
        assert!((0..1000).all(|n| form((1, n)).0 == QUICK) && kept.lock().models == 0);
        let quick = form((1, 7)).1;
        // The first of them says how large the file is, and brings the model. A second
        // one comes with many more.
        kept.put((1, 5999), &pages[5999]);
        assert!(form((1, 5999)).0 == QUICK && kept.lock().models == 1 && kept.lock().files[&1].models.len() == 1);
        for n in (1000..5999).rev() { kept.put((1, n), &pages[n as usize]); }
        assert!(form((1, 5998)).0 == MODELS && form((1, 1000)).0 == MODELS + 1 && form((1, 7)) == (QUICK, quick));
        kept.put_spare((1, 7), &pages[7], &|| true);
        assert!(form((1, 7)).0 == QUICK);
        for n in 0..6000 { kept.put((1, n), &pages[n as usize]); }
        assert!(form((1, 7)).0 == MODELS + 1 && form((1, 7)).1 < quick / 4 * 3, "{} {}", form((1, 7)).1, quick);
        sound(&kept);
        assert!(kept.size().1 == 6000 && kept.lock().models == 2);
        for n in 0..6000 { assert!(kept.get((1, n), &mut p, true) && p == pages[n as usize]); }
        // A page that was packed with a model that has gone since isn't kept.
        let way = kept.lock().way(1);
        assert!(way.form == MODELS + 1 && way.common.is_some());
        kept.forget(1);
        assert!(kept.lock().models == 0 && kept.size().1 == 0);
        assert!(kept.lock().put((1, 1), &[way.form, 0, 0], &way, false, false).is_none() && !kept.has((1, 1)));
        sound(&kept);
        kept.set_limit(0);
        assert!(kept.size() == (0, 0));
    }

    /// Writes make the store full of what is no more. That is no reason for the
    /// dense form, but too many pages that hardly get smaller are.
    #[test]
    fn dense_only_for_what_is_there() {
        let mut dice = Dice(10);
        let kept = Kept::new();
        kept.set_limit(8 << 20);
        for _ in 0..6000 {
            let n = dice.roll(500) as u32;
            kept.take_out(1, n, n);
            kept.put((1, n), &rows(&mut dice));
        }
        assert!(kept.lock().full && !kept.lock().dense());
        // 1300 pages are less than one and a half times the limit.
        for n in 0..1300 {
            let mut p = [0; PAGE_SIZE];
            for b in &mut p { *b = dice.roll(256) as u8; }
            kept.take_out(1, n, n);
            kept.put((1, n), &p);
        }
        assert!(kept.lock().full && kept.lock().dense());
        sound(&kept);
    }

    /// Large limits have regions that the allocator gives back.
    #[test]
    fn regions_of_the_size_that_goes_back() {
        let mut shelf = Kept::new().shelf.into_inner().unwrap();
        shelf.limit(1 << 30);
        assert!(shelf.region() > 32 << 20 && shelf.allowed == 31 && shelf.held() == 0);
        shelf.limit(1 << 20);
        assert!(shelf.region() == 128 * 1024 && shelf.allowed == 8);
        shelf.limit(1000);
        assert!(shelf.allowed == 0);
        let place = Place::new(0x7ff_ffff, SEGMENT - 1, PAGE_SIZE);
        assert!(place.segment() == 0x7ff_ffff && place.at() == SEGMENT - 1 && place.len() == PAGE_SIZE && !place.asked() && place.there());
    }
}
