//! Finds the place of a key among those seen before.
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

/// Every bit of both numbers has a part in every bit of the result.
#[inline]
fn mixed(a: u64, b: u64) -> u64 {
    let product = u128::from(a).wrapping_mul(u128::from(b));
    product as u64 ^ (product >> 64) as u64
}

/// Makes hashes of short keys with a few multiplications. Clients can't
/// choose keys with equal hashes without knowing the seed.
#[derive(Clone, Copy)]
pub struct Seed(u64,u64);

/// A number that nobody can foresee.
fn drawn(from: &RandomState, n: u8) -> u64 {
    let mut hasher = from.build_hasher();
    hasher.write(&[n]);
    hasher.finish()
}

impl Default for Seed {
    fn default() -> Seed { Seed::new() }
}

impl Seed {
    pub fn new() -> Seed {
        let random = RandomState::new();
        Seed(drawn(&random,1),drawn(&random,2) | 1)
    }

    /// Where the hash of a key begins that `add` gets the numbers of.
    #[inline]
    pub fn start(&self) -> u64 { self.0 }

    #[inline]
    pub fn add(&self, hash: u64, number: u64) -> u64 { mixed(hash ^ number,self.1) }

    pub fn bytes(&self, key: &[u8]) -> u64 {
        let mut hash = self.0 ^ key.len() as u64;
        let words = key.chunks_exact(8);
        let rest = words.remainder();
        for word in words {
            if let Ok(w) = word.try_into() { hash = mixed(hash ^ u64::from_le_bytes(w),self.1); }
        }
        let mut last = 0u64;
        for &b in rest { last = last << 8 | u64::from(b); }
        mixed(hash ^ last,self.1)
    }
}

/// The place that a free slot names.
const NONE: usize = usize::MAX;

/// The places of keys by their hashes. The keys themselves are somewhere
/// else, in the order in which they were added.
#[derive(Default)]
pub struct Slots {
    /// Each hash with its key's place, at the first free slot from where the
    /// hash's last bits point. At least half of the slots are free, and
    /// their number is a power of two.
    slots: Vec<(u64,usize)>,
    count: usize,
}

impl Slots {
    /// The place of the next key with this hash, from the slot that `from`
    /// names; `from` then names the one behind it. It starts with the hash.
    #[inline]
    pub fn next(&self, hash: u64, from: &mut usize) -> Option<usize> {
        let mask = self.slots.len().saturating_sub(1);
        for _ in 0..self.slots.len() {
            let &(h,n) = self.slots.get(*from & mask)?;
            if n == NONE { return None; }
            *from = from.wrapping_add(1);
            if h == hash { return Some(n); }
        }
        None
    }

    /// How many keys there are, which is the place of the next one.
    pub fn len(&self) -> usize { self.count }

    pub fn is_empty(&self) -> bool { self.count == 0 }

    /// Adds a key that isn't there yet and returns its place.
    pub fn add(&mut self, hash: u64) -> usize {
        let place = self.count;
        self.count = self.count.saturating_add(1);
        if self.count.saturating_mul(2) > self.slots.len() {
            let size = self.slots.len().saturating_mul(2).max(16);
            let before = std::mem::replace(&mut self.slots,vec![(0u64,NONE); size]);
            for (h,n) in before { if n != NONE { self.put(h,n); } }
        }
        self.put(hash,place);
        place
    }

    fn put(&mut self, hash: u64, place: usize) {
        let mask = self.slots.len().saturating_sub(1);
        let mut at = hash as usize & mask;
        for _ in 0..self.slots.len() {
            if let Some(slot) = self.slots.get_mut(at) {
                if slot.1 == NONE { *slot = (hash,place); return; }
            }
            at = at.saturating_add(1) & mask;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_key_has_its_place() {
        let seed = Seed::new();
        let mut keys: Vec<Vec<u8>> = Vec::new();
        let mut slots = Slots::default();
        for round in 0..2 {
            for n in 0..2000usize {
                let key = "k".repeat(n % 20).into_bytes().into_iter().chain(n.to_le_bytes()).collect::<Vec<u8>>();
                // Every tenth has the hash of another one.
                let hash = if n % 10 == 0 { 7 } else { seed.bytes(&key) };
                let mut from = hash as usize;
                let mut found = None;
                while let Some(place) = slots.next(hash,&mut from) {
                    if keys.get(place) == Some(&key) { found = Some(place); break; }
                }
                if round == 0 {
                    assert!(found.is_none() && slots.add(hash) == n);
                    keys.push(key);
                } else { assert!(found == Some(n)); }
            }
        }
        assert!(slots.len() == 2000);
    }

    #[test]
    fn numbers_have_hashes_of_their_own() {
        let seed = Seed::new();
        let a = seed.add(seed.add(seed.start(),1),2);
        assert!(a == seed.add(seed.add(seed.start(),1),2) && a != seed.add(seed.add(seed.start(),2),1));
    }
}
