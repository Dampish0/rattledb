//! A single opaque slot lets storage validate and evict index blocks.
//! The storage flags distinguish nodes (2) and metapages (3).

use storage::{heap_page, page, Page, Tid, PAGE_SIZE};
use types::SqlError;
use crate::corrupt;

pub(crate) const NODE: u8 = 2;
const META: u8 = 3;
pub(crate) const MAX_HEIGHT: u8 = 32;
pub(crate) const MAX_KEY: usize = 2700;
pub(crate) const CAPACITY: usize = heap_page::MAX_TUPLE_SIZE - 15;

pub(crate) struct Cursor<'a>(pub &'a [u8]);

impl<'a> Cursor<'a> {
    #[inline]
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], SqlError> {
        let data = self.0.get(..n).ok_or_else(corrupt)?;
        self.0 = self.0.get(n..).ok_or_else(corrupt)?;
        Ok(data)
    }

    #[inline]
    pub fn byte(&mut self) -> Result<u8, SqlError> {
        self.take(1)?.first().copied().ok_or_else(corrupt)
    }

    #[inline]
    pub fn short(&mut self) -> Result<u16, SqlError> {
        let mut buf = [0; 2];
        buf.copy_from_slice(self.take(2)?);
        Ok(u16::from_le_bytes(buf))
    }

    #[inline]
    pub fn number(&mut self) -> Result<u32, SqlError> {
        let mut buf = [0; 4];
        buf.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(buf))
    }

    pub fn bytes(&mut self) -> Result<Vec<u8>, SqlError> {
        Ok(self.key()?.to_vec())
    }

    #[inline]
    pub fn key(&mut self) -> Result<&'a [u8], SqlError> {
        let n = self.short()? as usize;
        if n == 0 || n > MAX_KEY {
            return Err(corrupt());
        }
        self.take(n)
    }

    /// One entry of a node at this level: its key and its right child.
    #[inline]
    pub fn entry(&mut self, level: u8) -> Result<(&'a [u8], u32), SqlError> {
        let key = self.key()?;
        let child = if level == 0 { 0 } else { self.number()? };
        if (level == 0 && key.len() <= 6) || (level > 0 && child == 0) {
            return Err(corrupt());
        }
        Ok((key, child))
    }

    pub fn end(&self) -> Result<(), SqlError> {
        if self.0.is_empty() { Ok(()) } else { Err(corrupt()) }
    }
}

pub(crate) fn put(data: &mut Vec<u8>, bytes: &[u8]) {
    data.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    data.extend_from_slice(bytes);
}

fn payload(p: &Page, kind: u8) -> Result<Cursor<'_>, SqlError> {
    let h = page::header(p)?;
    if h.flags != kind || h.lower != 32 {
        return Err(corrupt());
    }
    let bytes = heap_page::get(p, 0)?.ok_or_else(corrupt)?;
    if bytes.len() + h.upper as usize != PAGE_SIZE {
        return Err(corrupt());
    }
    Ok(Cursor(bytes))
}

fn pack(kind: u8, data: &[u8]) -> Result<Box<Page>, SqlError> {
    heap_page::single(kind, &[data])
}

/// The level of a page that waits to be used again.
const FREE: u8 = 255;

/// A page out of the tree. It names the next one, or 0 at the end.
pub(crate) fn free_page(next: u32) -> Result<Box<Page>, SqlError> {
    let mut data = vec![FREE];
    data.extend_from_slice(&next.to_le_bytes());
    pack(NODE, &data)
}

/// The page after this one in the list of free pages.
pub(crate) fn next_free(p: &Page) -> Result<u32, SqlError> {
    let mut c = payload(p, NODE)?;
    if c.byte()? != FREE {
        return Err(corrupt());
    }
    let next = c.number()?;
    c.end()?;
    Ok(next)
}

/// The durable split plan. A zero parent means the new root is already built.
pub(crate) struct Split {
    pub left: u32,
    pub right: u32,
    pub next: u32,
    pub parent: u32,
    pub keep: u16,
    pub slot: u16,
    pub separator: Vec<u8>,
}

/// Take an empty leaf out of the tree. It is not its parent's first child,
/// so its left neighbour is a child of the same parent and takes over its keys.
pub(crate) struct Unlink {
    pub leaf: u32,
    pub left: u32,
    pub right: u32,
    pub parent: u32,
    pub slot: u16,
    /// The free page that the leaf goes in front of.
    pub free: u32,
}

/// What a crash may have left half done.
pub(crate) enum Plan {
    Split(Split),
    Unlink(Unlink),
}

/// In front of the first free page and a plan of any kind. Written only while
/// there is something of either, so other files stay as older versions know them.
const EXTENDED: u8 = 16;

pub(crate) struct Meta {
    pub root: u32,
    pub height: u8,
    pub signature: Vec<u8>,
    pub pending: Option<Plan>,
    /// The first free page, or 0.
    pub free: u32,
    pub lsn: u64,
}

impl Meta {
    pub fn read(p: &Page) -> Result<Meta, SqlError> {
        let mut c = payload(p, META)?;
        let root = c.number()?;
        let height = c.byte()?;
        let signature = c.bytes()?;
        if root == 0 || height == 0 || height > MAX_HEIGHT || signature.len() > 161 {
            return Err(corrupt());
        }
        let mut kind = c.byte()?;
        let mut free = 0;
        if kind == EXTENDED {
            free = c.number()?;
            kind = c.byte()?;
            if (free == 0 && kind != 2) || free == root {
                return Err(corrupt());
            }
        }
        let pending = match kind {
            0 => None,
            1 => {
                let s = Split {
                    left: c.number()?, right: c.number()?, next: c.number()?, parent: c.number()?,
                    keep: c.short()?, slot: c.short()?, separator: c.bytes()?,
                };
                if s.left == 0 || s.right == 0 || s.left == s.right || s.keep == 0
                    || s.parent == s.left || s.parent == s.right
                    || s.next == s.left || s.next == s.right
                    || (s.next != 0 && s.next == s.parent) {
                    return Err(corrupt());
                }
                Some(Plan::Split(s))
            }
            2 => {
                let u = Unlink {
                    leaf: c.number()?, left: c.number()?, right: c.number()?, parent: c.number()?,
                    slot: c.short()?, free,
                };
                let blocks = [u.leaf, u.left, u.parent, u.right, free];
                for (i, n) in blocks.iter().enumerate() {
                    // The neighbour on the right and the next free page may be missing.
                    if (*n == 0 && i < 3) || (*n != 0 && blocks.iter().skip(i + 1).any(|m| m == n)) {
                        return Err(corrupt());
                    }
                }
                if u.leaf == root || u.left == root {
                    return Err(corrupt());
                }
                Some(Plan::Unlink(u))
            }
            _ => return Err(corrupt()),
        };
        c.end()?;
        Ok(Meta { root, height, signature, pending, free, lsn: page::lsn(p) })
    }

    pub fn image(&self) -> Result<Box<Page>, SqlError> {
        let mut data = self.root.to_le_bytes().to_vec();
        data.push(self.height);
        put(&mut data, &self.signature);
        if self.free != 0 || matches!(self.pending, Some(Plan::Unlink(_))) {
            data.push(EXTENDED);
            data.extend_from_slice(&self.free.to_le_bytes());
        }
        match &self.pending {
            None => data.push(0),
            Some(Plan::Split(s)) => {
                data.push(1);
                for n in [s.left, s.right, s.next, s.parent] {
                    data.extend_from_slice(&n.to_le_bytes());
                }
                data.extend_from_slice(&s.keep.to_le_bytes());
                data.extend_from_slice(&s.slot.to_le_bytes());
                put(&mut data, &s.separator);
            }
            Some(Plan::Unlink(u)) => {
                data.push(2);
                for n in [u.leaf, u.left, u.right, u.parent] {
                    data.extend_from_slice(&n.to_le_bytes());
                }
                data.extend_from_slice(&u.slot.to_le_bytes());
            }
        }
        pack(META, &data)
    }
}

/// A physical leaf key includes its TID. An inner key has a right downlink.
pub(crate) struct Item {
    pub key: Vec<u8>,
    pub child: u32,
}

impl Item {
    pub fn size(&self) -> usize {
        self.key.len() + if self.child == 0 { 2 } else { 6 }
    }
}

/// A leaf with these pairs, which have to rise. The caller has seen to it
/// that they fit.
pub(crate) fn leaf(left: u32, right: u32, pairs: &[(&[u8], Tid)]) -> Result<Box<Page>, SqlError> {
    let mut data = Head { level: 0, left, right, first: 0, count: 0 }.bytes(pairs.len());
    data.reserve(CAPACITY);
    let mut before: Option<&(&[u8], Tid)> = None;
    for pair in pairs {
        if before.map_or(false, |b| b >= pair) {
            return Err(crate::invalid("bulk input must be strictly sorted by key and TID"));
        }
        let (key, tid) = pair;
        let len = u16::try_from(key.len().saturating_add(6)).map_err(|_| corrupt())?;
        data.extend_from_slice(&len.to_le_bytes());
        data.extend_from_slice(key);
        data.extend_from_slice(&tid.0.to_be_bytes());
        data.extend_from_slice(&tid.1.to_be_bytes());
        before = Some(pair);
    }
    pack(NODE, &data)
}

/// The same from entries as a leaf stores them.
pub(crate) fn stored(left: u32, right: u32, count: usize, entries: &[u8]) -> Result<Box<Page>, SqlError> {
    let head = Head { level: 0, left, right, first: 0, count: 0 }.bytes(count);
    heap_page::single(NODE, &[head.as_slice(), entries])
}

/// What a node says before its entries.
pub(crate) struct Head {
    pub level: u8,
    pub left: u32,
    pub right: u32,
    pub first: u32,
    pub count: usize,
}

impl Head {
    /// Also returns the entries.
    pub fn read(p: &Page) -> Result<(Head, Cursor<'_>), SqlError> {
        let mut c = payload(p, NODE)?;
        let level = c.byte()?;
        let left = c.number()?;
        let right = c.number()?;
        let first = c.number()?;
        let count = c.short()? as usize;
        if level >= MAX_HEIGHT || (level == 0) != (first == 0)
            || (level > 0 && (left != 0 || right != 0)) || count > CAPACITY / 7 {
            return Err(corrupt());
        }
        Ok((Head { level, left, right, first, count }, c))
    }

    /// The stored form, before `count` entries.
    pub fn bytes(&self, count: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(15);
        data.push(self.level);
        for n in [self.left, self.right, self.first] {
            data.extend_from_slice(&n.to_le_bytes());
        }
        data.extend_from_slice(&(count as u16).to_le_bytes());
        data
    }
}

pub(crate) struct Node {
    pub level: u8,
    pub left: u32,
    pub right: u32,
    pub first: u32,
    pub items: Vec<Item>,
}

impl Node {
    pub fn empty(level: u8, first: u32) -> Node {
        Node { level, first, left: 0, right: 0, items: Vec::new() }
    }

    pub fn read(p: &Page) -> Result<Node, SqlError> {
        let (head, mut c) = Head::read(p)?;
        let mut items: Vec<Item> = Vec::with_capacity(head.count);
        for _ in 0..head.count {
            let (key, child) = c.entry(head.level)?;
            if items.last().map_or(false, |prev| prev.key.as_slice() >= key) {
                return Err(corrupt());
            }
            items.push(Item { key: key.to_vec(), child });
        }
        c.end()?;
        Ok(Node { level: head.level, left: head.left, right: head.right, first: head.first, items })
    }

    /// The level of a node that `read` would accept.
    pub fn check(p: &Page) -> Result<u8, SqlError> {
        let (head, mut c) = Head::read(p)?;
        let mut last: &[u8] = &[];
        for _ in 0..head.count {
            let (key, _) = c.entry(head.level)?;
            if last >= key {
                return Err(corrupt());
            }
            last = key;
        }
        c.end()?;
        Ok(head.level)
    }

    pub fn used(&self) -> usize {
        self.items.iter().map(|i| i.size()).sum()
    }

    pub fn image(&self) -> Result<Box<Page>, SqlError> {
        let head = Head { level: self.level, left: self.left, right: self.right, first: self.first, count: 0 };
        let mut data = head.bytes(self.items.len());
        data.reserve(self.used());
        for item in &self.items {
            put(&mut data, &item.key);
            if self.level > 0 {
                data.extend_from_slice(&item.child.to_le_bytes());
            }
        }
        pack(NODE, &data)
    }

    /// The child to the left of slot i covers keys strictly below separator i.
    pub fn child(&self, slot: usize) -> Result<u32, SqlError> {
        if slot == 0 { Ok(self.first) }
        else { Ok(self.items.get(slot - 1).ok_or_else(corrupt)?.child) }
    }

    pub fn insert(&mut self, slot: usize, item: Item) -> Result<(), SqlError> {
        if slot > self.items.len() || item.key.is_empty() || item.key.len() > MAX_KEY
            || (self.level == 0) != (item.child == 0) || (self.level == 0 && item.key.len() <= 6)
            || self.items.get(slot).map_or(false, |r| r.key <= item.key)
            || (slot > 0 && self.items.get(slot - 1).map_or(false, |l| l.key >= item.key))
            || self.used() + item.size() > CAPACITY {
            return Err(corrupt());
        }
        self.items.insert(slot, item);
        Ok(())
    }

    /// Balance bytes, keeping at least one key on either side. An inner
    /// pivot moves up and its downlink becomes the new leftmost downlink.
    /// Where keys arrive in rising order, the left side stays nine tenths
    /// full instead, since it won't get any more. `Before` is for leaves:
    /// many keys will come from that one on, and it goes to the right side.
    pub fn split(&self, block: u32, place: Divide<'_>) -> Result<(usize, Vec<u8>, Node), SqlError> {
        let total = self.used();
        let mut best = total;
        let mut used = 0;
        let mut cut = 0;
        for (i, item) in self.items.iter().enumerate() {
            if i > 0 && (self.level == 0 || i + 1 < self.items.len()) {
                let right = total - used - if self.level == 0 { 0 } else { item.size() };
                let cost = used.max(right);
                let better = if matches!(place, Divide::Rising) { used <= CAPACITY / 10 * 9 } else { cost < best };
                if better {
                    cut = i;
                    best = cost;
                }
            }
            used += item.size();
        }
        let mut first = None;
        if let Divide::Before(key) = place {
            let below = self.items.iter().take_while(|i| i.key.as_slice() < key).count();
            if below > 0 && below < self.items.len() {
                cut = below;
                first = Some(key);
            }
        }
        if cut == 0 {
            return Err(corrupt());
        }
        let pivot = self.items.get(cut).ok_or_else(corrupt)?;
        let mut right = Node::empty(self.level, pivot.child);
        let sep = if self.level == 0 {
            right.left = block;
            right.right = self.right;
            separator(&self.items.get(cut - 1).ok_or_else(corrupt)?.key, first.unwrap_or(&pivot.key))?
        } else {
            pivot.key.clone()
        };
        for item in self.items.iter().skip(cut + (self.level > 0) as usize) {
            right.items.push(Item { key: item.key.clone(), child: item.child });
        }
        Ok((cut, sep, right))
    }
}

/// Where to divide a full node.
#[derive(Clone, Copy)]
pub enum Divide<'a> { Middle, Rising, Before(&'a [u8]) }

/// Any shorter prefix of right is also a prefix of left.
pub(crate) fn separator(left: &[u8], right: &[u8]) -> Result<Vec<u8>, SqlError> {
    if left >= right {
        return Err(corrupt());
    }
    let common = left.iter().zip(right.iter()).take_while(|(a, b)| a == b).count();
    Ok(right.get(..common + 1).ok_or_else(corrupt)?.to_vec())
}
