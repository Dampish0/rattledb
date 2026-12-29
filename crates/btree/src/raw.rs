//! Work on a node page as it is stored, without a key in memory of its own.
//! An index is mostly looked up, and an edit changes one entry of hundreds.
//! `Node` remains for what rebuilds a page.

use storage::{heap_page, Page};
use types::SqlError;
use crate::{corrupt, key, Tid};
use crate::node::{put, Cursor, Head, Node, CAPACITY, MAX_KEY, NODE};

/// A stored node.
pub(crate) struct Raw<'a> {
    pub head: Head,
    body: &'a [u8],
}

/// The first entry that is not below what was searched for.
pub(crate) struct Place {
    pub slot: usize,
    /// Where the entry starts, and its size if it is the searched one, else 0.
    at: usize,
    size: usize,
    /// Where the entry before it starts.
    last: Option<usize>,
    /// The child whose keys are below the entry.
    pub child: u32,
}

impl Place {
    pub fn found(&self) -> bool {
        self.size > 0
    }
}

impl<'a> Raw<'a> {
    pub fn read(p: &'a Page) -> Result<Raw<'a>, SqlError> {
        let (head, c) = Head::read(p)?;
        Ok(Raw { head, body: c.0 })
    }

    /// A leaf, where nothing else is expected.
    pub fn leaf(p: &'a Page) -> Result<Raw<'a>, SqlError> {
        let raw = Raw::read(p)?;
        if raw.head.level == 0 { Ok(raw) } else { Err(corrupt()) }
    }

    /// Where each entry starts. An insert at the end of a full leaf passes
    /// hundreds of entries, so this looks at nothing but their sizes.
    pub fn starts(&self) -> Result<Starts, SqlError> {
        let inner = self.head.level > 0;
        let (least, tail) = if inner { (1, 4) } else { (7, 0) };
        let mut starts: Starts = [0; MOST];
        if self.head.count > MOST { return Err(corrupt()); }
        let mut left = self.body;
        for start in starts.iter_mut().take(self.head.count) {
            *start = self.body.len().saturating_sub(left.len()) as u16;
            let (size, rest) = left.split_first_chunk::<2>().ok_or_else(corrupt)?;
            let size = u16::from_le_bytes(*size) as usize;
            if size < least || size > MAX_KEY { return Err(corrupt()); }
            left = rest.get(size.saturating_add(tail)..).ok_or_else(corrupt)?;
        }
        if left.is_empty() { Ok(starts) } else { Err(corrupt()) }
    }

    /// The first entry at or behind `key`, or only behind it with `past`.
    /// Without a key, the end.
    pub fn find(&self, key: Option<&[u8]>, past: bool) -> Result<Place, SqlError> { self.search(&self.starts()?, key, past) }

    /// `find` in a page of which `starts` were asked before.
    pub fn search(&self, starts: &Starts, key: Option<&[u8]>, past: bool) -> Result<Place, SqlError> {
        let at = |slot: usize| starts.get(slot).map(|&at| at as usize).ok_or_else(corrupt);
        let count = self.head.count;
        let mut low = count;
        if let Some(key) = key {
            low = 0;
            let mut high = count;
            while low < high {
                let mid = low + (high - low) / 2;
                let (k, _, _) = self.entry(at(mid)?)?;
                if k < key || (past && k == key) { low = mid + 1; } else { high = mid; }
            }
        }
        let last = low.checked_sub(1).map(at).transpose()?;
        let child = match last {
            Some(last) => self.entry(last)?.2,
            None => self.head.first,
        };
        if low >= count { return Ok(Place { slot: count, at: self.body.len(), child, last, size: 0 }); }
        let at = at(low)?;
        let (k, size, _) = self.entry(at)?;
        Ok(Place { slot: low, at, child, last, size: if key == Some(k) { size } else { 0 } })
    }

    /// Whether the entries on both sides of the place where a key belongs show
    /// that no key of the index begins with `prefix`, as that one does. Beside
    /// a place at the edge of the leaf there may be one in the next leaf.
    pub fn lone(&self, place: &Place, prefix: &[u8]) -> Result<bool, SqlError> {
        let other = |at: usize| Ok::<bool, SqlError>(!self.entry(at)?.0.starts_with(prefix));
        let before = match place.last { Some(at) => other(at)?, None => self.head.left == 0 };
        Ok(before && if place.slot < self.head.count { other(place.at)? } else { self.head.right == 0 })
    }

    /// Whether these are the neighbours and the pairs, and nothing else.
    pub fn holds(&self, left: u32, right: u32, pairs: &[(&[u8], Tid)]) -> bool {
        if self.head.left != left || self.head.right != right || self.head.count != pairs.len() { return false; }
        let mut c = Cursor(self.body);
        for (key, tid) in pairs {
            let Ok((k, _)) = c.entry(self.head.level) else { return false; };
            if key::unpack(k) != Ok((*key, *tid)) { return false; }
        }
        c.end().is_ok()
    }

    /// How many bytes the entries take.
    pub fn used(&self) -> usize { self.body.len() }

    /// The last key.
    pub fn last(&self) -> Result<Option<&'a [u8]>, SqlError> {
        self.find(None, false)?.last.map(|at| Ok(self.entry(at)?.0)).transpose()
    }

    /// The leaf with `count` more entries at its end, which are as a leaf has
    /// them and come behind the others.
    pub fn longer(&self, count: usize, entries: &[u8]) -> Result<Box<Page>, SqlError> {
        if self.head.level != 0 || self.body.len().saturating_add(entries.len()) > CAPACITY { return Err(corrupt()); }
        self.image(self.head.count.saturating_add(count), self.body.len(), entries, self.body.len())
    }

    pub fn fits(&self, key: &[u8]) -> bool {
        self.body.len().saturating_add(key.len()).saturating_add(2) <= CAPACITY
    }

    /// The leaf with one more key at its place.
    pub fn with(&self, place: &Place, key: &[u8]) -> Result<Box<Page>, SqlError> {
        if self.head.level != 0 || place.found() || key.len() <= 6 || key.len() > MAX_KEY || !self.fits(key) {
            return Err(corrupt());
        }
        let mut entry = Vec::with_capacity(key.len().saturating_add(2));
        put(&mut entry, key);
        self.image(self.head.count.saturating_add(1), place.at, &entry, place.at)
    }

    /// The leaf without the key that was found.
    pub fn without(&self, place: &Place) -> Result<Box<Page>, SqlError> {
        if self.head.level != 0 || !place.found() {
            return Err(corrupt());
        }
        self.image(self.head.count.saturating_sub(1), place.at, &[], place.at.saturating_add(place.size))
    }

    /// `count` entries: those before `until`, `between`, and those from `from`.
    fn image(&self, count: usize, until: usize, between: &[u8], from: usize) -> Result<Box<Page>, SqlError> {
        let head = self.head.bytes(count);
        let before = self.body.get(..until).ok_or_else(corrupt)?;
        let after = self.body.get(from..).ok_or_else(corrupt)?;
        heap_page::single(NODE, &[head.as_slice(), before, between, after])
    }
}

/// How long `Head::bytes` is, and where in it the number of entries stands.
const HEAD: usize = 15;
const COUNT: usize = 13;
/// The most entries that `Head::read` lets a node have.
const MOST: usize = CAPACITY / 7;
pub(crate) type Starts = [u16; MOST];

impl<'a> Raw<'a> {
    /// The key before the entry in this slot, and where the entry starts.
    fn seek(&self, slot: usize) -> Result<(&'a [u8], usize), SqlError> {
        let tail = if self.head.level == 0 { 0 } else { 4 };
        let mut last: &[u8] = &[];
        let mut left = self.body;
        // Replay does this for each record: no more checks than needed.
        for _ in 0..slot {
            let (size, rest) = left.split_first_chunk::<2>().ok_or_else(corrupt)?;
            let size = u16::from_le_bytes(*size) as usize;
            last = rest.get(..size).ok_or_else(corrupt)?;
            left = rest.get(size.saturating_add(tail)..).ok_or_else(corrupt)?;
        }
        Ok((last, self.body.len().saturating_sub(left.len())))
    }

    /// The key that starts here, the size of its entry, and its right child.
    fn entry(&self, at: usize) -> Result<(&'a [u8], usize, u32), SqlError> {
        let mut c = Cursor(self.body.get(at..).ok_or_else(corrupt)?);
        let all = c.0.len();
        let (key, child) = c.entry(self.head.level)?;
        Ok((key, all.saturating_sub(c.0.len()), child))
    }
}

/// `Raw::with` in the page itself, which has not changed since `find`.
pub(crate) fn put_at(p: &mut Page, place: &Place, key: &[u8]) -> Result<(), SqlError> {
    let raw = Raw::leaf(p)?;
    let count = raw.head.count.saturating_add(1) as u16;
    if place.found() || key.len() <= 6 || key.len() > MAX_KEY || !raw.fits(key) { return Err(corrupt()); }
    let len = (key.len() as u16).to_le_bytes();
    heap_page::splice(p, HEAD.saturating_add(place.at), 0, &[&len, key])?;
    heap_page::patch(p, 0, COUNT, &count.to_le_bytes())
}

/// `Raw::without` in the same way.
pub(crate) fn take_at(p: &mut Page, place: &Place) -> Result<(), SqlError> {
    let count = Raw::leaf(p)?.head.count.checked_sub(1).ok_or_else(corrupt)? as u16;
    if !place.found() { return Err(corrupt()); }
    heap_page::splice(p, HEAD.saturating_add(place.at), place.size, &[])?;
    heap_page::patch(p, 0, COUNT, &count.to_le_bytes())
}

/// Redo of one more entry: `Node::insert`, but in the page itself.
pub(crate) fn insert(p: &mut Page, slot: usize, key: &[u8], child: u32) -> Result<(), SqlError> {
    let raw = Raw::read(p)?;
    let count = raw.head.count;
    let inner = raw.head.level > 0;
    let size = key.len().saturating_add(if inner { 6 } else { 2 });
    if slot > count || inner != (child != 0) || (!inner && key.len() <= 6) || key.len() > MAX_KEY
        || raw.body.len().saturating_add(size) > CAPACITY {
        return Err(corrupt());
    }
    let (before, at) = raw.seek(slot)?;
    if before >= key || (slot < count && raw.entry(at)?.0 <= key) {
        return Err(corrupt());
    }
    let len = (key.len() as u16).to_le_bytes();
    let link = child.to_le_bytes();
    let link: &[u8] = if inner { &link } else { &[] };
    heap_page::splice(p, HEAD.saturating_add(at), 0, &[&len, key, link])?;
    heap_page::patch(p, 0, COUNT, &(count.saturating_add(1) as u16).to_le_bytes())
}

/// Redo of one entry less.
pub(crate) fn remove(p: &mut Page, slot: usize) -> Result<(), SqlError> {
    let raw = Raw::read(p)?;
    let count = raw.head.count;
    if slot >= count { return Err(corrupt()); }
    let (_, at) = raw.seek(slot)?;
    let (_, size, _) = raw.entry(at)?;
    heap_page::splice(p, HEAD.saturating_add(at), size, &[])?;
    heap_page::patch(p, 0, COUNT, &(count.saturating_sub(1) as u16).to_le_bytes())
}

/// A copy of an inner page, to go from one of its children to the next without
/// a pin.
pub(crate) struct Fork {
    first: u32,
    data: Vec<u8>,
    /// Where each separator starts and ends in `data`, and the child behind it.
    ways: Vec<(u16, u16, u32)>,
}

impl Fork {
    pub fn read(p: &Page, level: u8) -> Result<Fork, SqlError> {
        let raw = Raw::read(p)?;
        if raw.head.level != level || level == 0 { return Err(corrupt()); }
        let mut ways = Vec::with_capacity(raw.head.count);
        let mut c = Cursor(raw.body);
        for _ in 0..raw.head.count {
            let (key, child) = c.entry(level)?;
            let end = raw.body.len().saturating_sub(c.0.len()).saturating_sub(4);
            ways.push((end.saturating_sub(key.len()) as u16, end as u16, child));
        }
        c.end()?;
        Ok(Fork { first: raw.head.first, data: raw.body.to_vec(), ways })
    }

    /// The separator in this place, if there are so many.
    pub fn key(&self, n: usize) -> Option<&[u8]> {
        let (from, to, _) = *self.ways.get(n)?;
        self.data.get(from as usize..to as usize)
    }

    /// How many separators are not above this key.
    pub fn upto(&self, key: &[u8]) -> usize {
        let mut low = 0usize;
        let mut high = self.ways.len();
        while low < high {
            let mid = low.midpoint(high);
            if self.key(mid).map_or(false, |k| k <= key) { low = mid.saturating_add(1); } else { high = mid; }
        }
        low
    }

    /// The child behind so many separators.
    pub fn child(&self, n: usize) -> Result<u32, SqlError> {
        let child = match n.checked_sub(1) { Some(n) => self.ways.get(n).ok_or_else(corrupt)?.2, None => self.first };
        if child == 0 { Err(corrupt()) } else { Ok(child) }
    }
}

/// A scan's own copy of a leaf, which it reads without a pin.
pub(crate) struct Leaf {
    pub left: u32,
    pub right: u32,
    data: Vec<u8>,
    /// Where each key starts and ends in `data`.
    spans: Vec<(u16, u16)>,
}

impl Leaf {
    pub fn read(p: &Page) -> Result<Leaf, SqlError> {
        let raw = Raw::leaf(p)?;
        let mut spans = Vec::with_capacity(raw.head.count);
        let mut c = Cursor(raw.body);
        let mut last: &[u8] = &[];
        for _ in 0..raw.head.count {
            let (key, _) = c.entry(0)?;
            if last >= key {
                return Err(corrupt());
            }
            let end = raw.body.len().saturating_sub(c.0.len());
            spans.push((end.saturating_sub(key.len()) as u16, end as u16));
            last = key;
        }
        c.end()?;
        Ok(Leaf { left: raw.head.left, right: raw.head.right, data: raw.body.to_vec(), spans })
    }

    /// From a node that a half done split or unlink had to be applied to.
    pub fn of(node: &Node) -> Result<Leaf, SqlError> {
        Leaf::read(&*node.image()?)
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn key(&self, slot: usize) -> Result<&[u8], SqlError> {
        let (from, to) = *self.spans.get(slot).ok_or_else(corrupt)?;
        self.data.get(from as usize..to as usize).ok_or_else(corrupt)
    }

    /// How many keys are below this one.
    pub fn below(&self, key: &[u8]) -> Result<usize, SqlError> {
        let mut low = 0;
        let mut high = self.spans.len();
        while low < high {
            let mid = low + (high - low) / 2;
            if self.key(mid)? < key { low = mid + 1; } else { high = mid; }
        }
        Ok(low)
    }
}
