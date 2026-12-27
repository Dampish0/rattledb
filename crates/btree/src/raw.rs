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

    /// The first entry at or behind `key`, or only behind it with `past`.
    /// Without a key, the end.
    pub fn find(&self, key: Option<&[u8]>, past: bool) -> Result<Place, SqlError> {
        let mut c = Cursor(self.body);
        let mut child = self.head.first;
        for slot in 0..self.head.count {
            let at = self.body.len().saturating_sub(c.0.len());
            let (k, next) = c.entry(self.head.level)?;
            if let Some(key) = key {
                let same = k == key;
                if (same && !past) || (!same && k > key) {
                    let end = self.body.len().saturating_sub(c.0.len());
                    return Ok(Place { slot, at, child, size: if same { end.saturating_sub(at) } else { 0 } });
                }
            }
            child = next;
        }
        c.end()?;
        Ok(Place { slot: self.head.count, at: self.body.len(), child, size: 0 })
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

    /// The entry that starts here, with its size.
    fn entry(&self, at: usize) -> Result<(&'a [u8], usize), SqlError> {
        let mut c = Cursor(self.body.get(at..).ok_or_else(corrupt)?);
        let all = c.0.len();
        let (key, _) = c.entry(self.head.level)?;
        Ok((key, all.saturating_sub(c.0.len())))
    }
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
    let (_, size) = raw.entry(at)?;
    heap_page::splice(p, HEAD.saturating_add(at), size, &[])?;
    heap_page::patch(p, 0, COUNT, &(count.saturating_sub(1) as u16).to_le_bytes())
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
