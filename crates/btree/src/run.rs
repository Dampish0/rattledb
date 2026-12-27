//! Many pairs at once, in order: every leaf is read and written once,
//! however many of them it gets or loses. Where a leaf gets or loses only a
//! few, they are changed in the page itself, as single pairs are.

use std::cmp::Ordering;
use storage::{page, PAGE_SIZE};
use types::SqlError;
use crate::{internal, key, Append, Btree, BtreeOp, Tid};
use crate::node::{Item, Meta, Node, CAPACITY};
use crate::raw::Raw;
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

/// Whether fewer than `FEW` keys of a run belong in this leaf: `key` is within
/// it, and `later`, which comes so many after it, isn't. Behind the last key
/// there may be room for all of them.
fn sparse(leaf: &Raw, key: &[u8], later: Option<&[u8]>) -> Result<bool, SqlError> {
    let Some(last) = leaf.last()? else { return Ok(false); };
    Ok(key <= last && later.map_or(true, |k| k > last))
}

impl Btree {
    /// Add one pair of a run in place. None if it goes with the next ones, or
    /// if the leaf has to be looked at as a whole. False if it can't be there.
    fn put_one(&self, meta: &Meta, pair: &NewPair, later: Option<&NewPair>, horizon: u64, append: &mut Append<'_>)
        -> Result<Option<bool>, SqlError> {
        if meta.root == 0 { return Ok(None); }
        let (n, mut g) = self.descend(meta, Some(&pair.key), false)?;
        let leaf = Raw::leaf(g.page()?)?;
        if !sparse(&leaf, &pair.key, later.map(|p| p.bytes()))? || !leaf.fits(&pair.key) { return Ok(None); }
        let place = leaf.find(Some(&pair.key), false)?;
        if place.found() { return Ok(Some(false)); }
        if pair.alone && !leaf.lone(&place, logical(&pair.key))? { return Ok(None); }
        self.publish_key(n, &mut g, &place, Some(&pair.key), horizon, append)?;
        Ok(Some(true))
    }

    /// Take out one key of a run in place. None if it goes with the next
    /// ones, and false if it isn't there.
    fn take_one(&self, meta: &Meta, key: &[u8], later: Option<&[u8]>, horizon: u64, append: &mut Append<'_>)
        -> Result<Option<bool>, SqlError> {
        let (n, mut g) = self.descend(meta, Some(key), false)?;
        let leaf = Raw::leaf(g.page()?)?;
        if !sparse(&leaf, key, later)? { return Ok(None); }
        let place = leaf.find(Some(key), false)?;
        if !place.found() { return Ok(Some(false)); }
        self.publish_key(n, &mut g, &place, None, horizon, append)?;
        Ok(Some(true))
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
    /// its key may not be there twice; those before it can be in by then.
    pub fn insert_run(&self, pairs: &[NewPair], append: &mut Append<'_>) -> Result<bool, SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let mut meta = self.ready(*lock, append)?;
        let mut left = pairs;
        let mut roomy = false;
        while let Some(first) = left.first() {
            if !roomy {
                match self.put_one(&meta, first, left.get(FEW), *lock, append)? {
                    Some(true) => { left = left.get(1..).ok_or_else(internal)?; continue; }
                    Some(false) => return Ok(false),
                    None => {}
                }
            }
            let mut at = self.place(&meta, &first.key)?;
            let mut size = at.leaf.used();
            let mut count = 0usize;
            for p in left {
                size = size.saturating_add(p.key.len()).saturating_add(2);
                if size > CAPACITY || at.high.as_ref().map_or(false, |h| p.key >= *h) { break; }
                count = count.saturating_add(1);
            }
            if count == 0 {
                if roomy { return Err(internal()); }
                self.make_room(&mut meta, &first.key, true, *lock, append)?;
                roomy = true;
                continue;
            }
            roomy = false;
            let part = left.get(..count).ok_or_else(internal)?;
            let mut items: Vec<Item> = Vec::with_capacity(at.leaf.items.len().saturating_add(count));
            let mut old = std::mem::take(&mut at.leaf.items).into_iter().peekable();
            let mut ops = Vec::new();
            let single = part.iter().fold(0usize, |n, p| n.saturating_add(p.key.len()).saturating_add(48)) < PAGE_SIZE;
            for p in part {
                while let Some(i) = old.peek() {
                    if i.key >= p.key { break; }
                    items.extend(old.next());
                }
                if items.last().map_or(false, |i| i.key >= p.key) || old.peek().map_or(false, |i| i.key == p.key) {
                    return Ok(false);
                }
                if p.alone {
                    let key = logical(&p.key);
                    if items.last().map_or(false, |i| logical(&i.key) == key)
                        || old.peek().map_or(false, |i| logical(&i.key) == key) {
                        return Ok(false);
                    }
                    // Others with this key can be in the next leaf only if
                    // a separator is among them.
                    let outside = at.low.as_ref().map_or(false, |l| l.as_slice() > key)
                        || at.high.as_ref().map_or(false, |h| after(key.to_vec()).map_or(true, |a| a > *h));
                    if outside && self.holds(&meta, key)? { return Ok(false); }
                }
                if single { ops.push(BtreeOp::Insert { slot: items.len() as u16, key: p.key.clone(), child: 0 }); }
                items.push(Item { key: p.key.clone(), child: 0 });
            }
            items.extend(old);
            at.leaf.items = items;
            self.replace(at.block, &at.leaf, ops, *lock, append)?;
            left = left.get(count..).ok_or_else(internal)?;
        }
        Ok(true)
    }

    /// Remove stored keys, given in rising order. Those missing are left out.
    /// Returns how many there were.
    pub fn delete_run(&self, keys: &[&[u8]], append: &mut Append<'_>) -> Result<usize, SqlError> {
        let lock = self.structure.write().map_err(|_| internal())?;
        let mut meta = self.meta()?;
        let mut gone = 0usize;
        if meta.root == 0 { return Ok(gone); }
        self.complete(&mut meta, *lock, append)?;
        let mut left = keys;
        while let Some(first) = left.first() {
            if let Some(found) = self.take_one(&meta, first, left.get(FEW).copied(), *lock, append)? {
                gone = gone.saturating_add(usize::from(found));
                left = left.get(1..).ok_or_else(internal)?;
                continue;
            }
            let mut at = self.place(&meta, first)?;
            let count = left.iter().take_while(|k| at.high.as_ref().map_or(true, |h| **k < h.as_slice())).count().max(1);
            let mut doomed = left.get(..count).ok_or_else(internal)?.iter().peekable();
            let mut slots = Vec::new();
            let mut items = Vec::with_capacity(at.leaf.items.len());
            for (slot, item) in std::mem::take(&mut at.leaf.items).into_iter().enumerate() {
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
            gone = gone.saturating_add(slots.len());
            if !slots.is_empty() {
                at.leaf.items = items;
                // From the end, so that no slot moves before its turn.
                let ops = slots.iter().rev().map(|slot| BtreeOp::Delete { slot: *slot }).collect();
                self.replace(at.block, &at.leaf, ops, *lock, append)?;
            }
            left = left.get(count..).ok_or_else(internal)?;
        }
        Ok(gone)
    }
}
