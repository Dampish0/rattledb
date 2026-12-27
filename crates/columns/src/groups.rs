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

/// An empty slot of [`Numbers`]. This number itself is kept apart.
const FREE: i64 = i64::MIN;
/// So many numbers have a bit each in a page, which has so many words.
const PAGE: usize = 1 << 15;
const PAGE_WORDS: usize = PAGE / 64;
/// Numbers from `-BELOW` to `PAGES * PAGE - BELOW` can have bits.
const PAGES: usize = 2048;
const BELOW: i64 = 1 << 20;
/// Fewer numbers than this stay without bits.
const SOME: usize = 1024;
/// Unless they are known to be in so many pages.
const CLOSE: usize = 8;

/// Different whole numbers.
#[derive(Clone, Default)]
pub struct Numbers {
    seed: Seed,
    /// Each number at the first free slot from where its hash points. At least
    /// half of the slots are free, and their number is a power of two.
    slots: Vec<i64>,
    /// How many are in `slots`.
    held: usize,
    /// Whether [`FREE`] is one of them.
    least: bool,
    /// Whether numbers that aren't large may have a bit instead of a slot,
    /// and whether they do, which begins once there are some.
    large: bool,
    broad: bool,
    /// The bits, in pages that are empty until a number is in them.
    pages: Vec<Vec<u64>>,
    marked: usize,
}

/// The page that has the bit of `n`, the word there, and the bit.
#[inline]
fn spot(n: i64) -> Option<(usize,usize,u64)> {
    let at = usize::try_from(n.checked_add(BELOW)?).ok()?;
    let page = at / PAGE;
    (page < PAGES).then_some((page,at % PAGE / 64,1u64 << (at % 64)))
}

impl Numbers {
    /// For one large set: it may take 8 MB, whatever numbers there are, but
    /// a number takes a bit where many are close to each other.
    pub fn large() -> Numbers { Numbers { large: true,..Numbers::default() } }

    /// The same without drawing a seed, which takes longer than a few numbers do.
    pub fn seeded(seed: Seed, large: bool) -> Numbers {
        Numbers { seed,slots: Vec::new(),held: 0,least: false,large,broad: false,pages: Vec::new(),marked: 0 }
    }

    pub fn len(&self) -> usize { self.held.saturating_add(self.marked).saturating_add(usize::from(self.least)) }

    pub fn is_empty(&self) -> bool { self.len() == 0 }

    /// Whether the number is new.
    #[inline]
    pub fn insert(&mut self, n: i64) -> bool {
        if self.broad {
            if let Some((page,word,bit)) = spot(n) {
                if let Some(w) = self.pages.get_mut(page).and_then(|p| p.get_mut(word)) {
                    let new = *w & bit == 0;
                    *w |= bit;
                    self.marked = self.marked.saturating_add(usize::from(new));
                    return new;
                }
                return self.begin(page,word,bit);
            }
        }
        self.hold(n)
    }

    /// The first number of a page.
    fn begin(&mut self, page: usize, word: usize, bit: u64) -> bool {
        if self.pages.len() <= page { self.pages.resize_with(page.saturating_add(1),Vec::new); }
        if let Some(p) = self.pages.get_mut(page) {
            if p.is_empty() { p.resize(PAGE_WORDS,0); }
            if let Some(w) = p.get_mut(word) { *w |= bit; }
        }
        self.marked = self.marked.saturating_add(1);
        true
    }

    /// Adds a number that has no bit.
    fn hold(&mut self, n: i64) -> bool {
        if n == FREE { return !std::mem::replace(&mut self.least,true); }
        if self.large && !self.broad && self.held >= SOME {
            self.widen();
            return self.insert(n);
        }
        if self.held.saturating_add(1).saturating_mul(2) > self.slots.len() { self.reserve(self.held.saturating_add(1)); }
        let mask = self.slots.len().saturating_sub(1);
        let mut at = self.home(n) & mask;
        for _ in 0..self.slots.len() {
            let Some(slot) = self.slots.get_mut(at) else { return false; };
            if *slot == n { return false; }
            if *slot == FREE {
                *slot = n;
                self.held = self.held.saturating_add(1);
                return true;
            }
            at = at.saturating_add(1) & mask;
        }
        false
    }

    /// Gives a bit to each number that can have one.
    fn widen(&mut self) {
        self.broad = true;
        self.held = 0;
        for x in std::mem::take(&mut self.slots) { if x != FREE { self.insert(x); } }
    }

    /// Says that numbers from `low` to `high` will come. A large set begins
    /// with bits if these fit in a few pages.
    pub fn expect(&mut self, low: i64, high: i64) {
        if !self.large || self.broad { return; }
        let (Some(first),Some(last)) = (spot(low),spot(high)) else { return; };
        if last.0.checked_sub(first.0).map_or(false,|n| n < CLOSE) { self.widen(); }
    }

    #[inline]
    fn home(&self, n: i64) -> usize { self.seed.add(self.seed.start(),n as u64) as usize }

    /// Makes room for so many in all.
    fn reserve(&mut self, count: usize) {
        let size = count.saturating_mul(2).checked_next_power_of_two().unwrap_or(0).max(16);
        if size <= self.slots.len() { return; }
        let mask = size.saturating_sub(1);
        let before = std::mem::replace(&mut self.slots,vec![FREE; size]);
        for n in before {
            if n == FREE { continue; }
            let mut at = self.home(n) & mask;
            for _ in 0..size {
                if let Some(slot) = self.slots.get_mut(at) { if *slot == FREE { *slot = n; break; } }
                at = at.saturating_add(1) & mask;
            }
        }
    }

    #[inline]
    pub fn contains(&self, n: i64) -> bool {
        if self.broad {
            if let Some((page,word,bit)) = spot(n) {
                return self.pages.get(page).and_then(|p| p.get(word)).map_or(false,|w| *w & bit != 0);
            }
        }
        self.has(n)
    }

    /// `contains` for a number without a bit.
    fn has(&self, n: i64) -> bool {
        if n == FREE { return self.least; }
        let mask = self.slots.len().saturating_sub(1);
        let mut at = self.home(n) & mask;
        for _ in 0..self.slots.len() {
            match self.slots.get(at) { Some(x) if *x == n => return true, Some(x) if *x != FREE => {} _ => return false }
            at = at.saturating_add(1) & mask;
        }
        false
    }

    /// All of them, in no order that means anything.
    pub fn list(&self) -> Vec<i64> {
        let mut out = Vec::with_capacity(self.len());
        if self.least { out.push(FREE); }
        for n in &self.slots { if *n != FREE { out.push(*n); } }
        for (page,words) in self.pages.iter().enumerate() {
            for (at,word) in words.iter().enumerate() {
                let start = page.saturating_mul(PAGE).saturating_add(at.saturating_mul(64)) as i64;
                let mut left = *word;
                while left != 0 {
                    out.push(start.saturating_add(i64::from(left.trailing_zeros())).saturating_sub(BELOW));
                    left &= left.wrapping_sub(1);
                }
            }
        }
        out
    }

    /// Adds another's numbers. Returns how many both had.
    pub fn join(&mut self, other: Numbers) -> usize {
        let mut other = other;
        if other.broad && !self.broad || other.broad == self.broad && other.held > self.held { std::mem::swap(self,&mut other); }
        let together = self.len().saturating_add(other.len());
        if other.broad {
            // Both have bits, and `other` has only the rest in its slots.
            if self.pages.len() < other.pages.len() { self.pages.resize_with(other.pages.len(),Vec::new); }
            let mut marked = 0usize;
            for (mine,theirs) in self.pages.iter_mut().zip(std::mem::take(&mut other.pages)) {
                if mine.is_empty() { *mine = theirs; } else { for (a,b) in mine.iter_mut().zip(&theirs) { *a |= *b; } }
            }
            for page in &self.pages { for w in page { marked = marked.saturating_add(w.count_ones() as usize); } }
            self.marked = marked;
        }
        // Room for all at once: numbers that come in the order of their slots
        // would crowd at the front of a smaller table.
        if !self.broad || other.broad { self.reserve(self.held.saturating_add(other.held)); }
        if other.least { self.hold(FREE); }
        for n in &other.slots { if *n != FREE { self.insert(*n); } }
        together.saturating_sub(self.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_numbers_have_bits() {
        let range = [(-5i64,60_000i64),(-BELOW,-BELOW + 9),(-BELOW - 1,0),(0,1 << 40),(i64::MIN,i64::MAX)];
        for (n,(low,high)) in range.into_iter().enumerate() {
            let (mut told,mut other) = (Numbers::large(),Numbers::large());
            assert!(told.insert(low) && other.insert(low));
            told.expect(low,high);
            assert!(told.broad == (n < 2));
            for x in [high,low,low.wrapping_add(3),i64::MIN,i64::MAX,7] { assert!(told.insert(x) == other.insert(x)); }
            for x in [low,high,7,8,i64::MIN,i64::MAX,low.wrapping_add(4)] { assert!(told.contains(x) == other.contains(x)); }
            assert!(told.len() == other.len());
        }
    }

    #[test]
    fn sets_of_numbers() {
        for broad in [false,true] {
            let made = || if broad { Numbers::large() } else { Numbers::default() };
            let some = [0i64,-1,1,63,64,-BELOW,-BELOW - 1,i64::MIN,i64::MAX,(PAGES * PAGE) as i64 - BELOW,(PAGES * PAGE) as i64 - BELOW - 1];
            let mut set = made();
            assert!(set.is_empty());
            for n in some { assert!(!set.contains(n) && set.insert(n) && !set.insert(n) && set.contains(n)); }
            for n in 0..5000i64 { set.insert(n * 7919 % 3001 * 1_000_003); }
            assert!(set.broad == broad && !set.contains(2) && set.contains(1_000_003));
            let mut list = set.list();
            list.sort();
            assert!(list.len() == set.len() && set.len() == 3000 + some.len());
            for n in some { assert!(list.binary_search(&n).is_ok()); }
            // With one of either kind.
            for other in [Numbers::default(),Numbers::large(),{ let mut all = Numbers::large(); all.broad = true; all }] {
                let (mut other,mut all) = (other,set.clone());
                for n in [0i64,5,i64::MIN,i64::MIN + 5,1 << 40,3_000_000] { other.insert(n); }
                let (count,theirs) = (all.len(),other.clone());
                assert!(all.join(other) == 2 && all.len() == count + 4);
                for n in theirs.list().into_iter().chain(set.list()) { assert!(all.contains(n)); }
                assert!(all.list().len() == all.len());
                let mut back = theirs;
                assert!(back.join(set.clone()) == 2 && back.len() == all.len());
            }
        }
    }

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
