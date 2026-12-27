//! Hashes for groups and joins, which make one for every row: a short key
//! takes two or three multiplications. Nobody can choose keys with equal
//! hashes without knowing the numbers that were drawn for it.
use std::collections::{HashSet, hash_map::RandomState};
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use types::Value;

#[derive(Clone,Copy)]
pub(crate) struct Seed {
    first: u64,
    /// Odd, so that it is never 0.
    factor: u64,
}

/// A number that nobody can foresee.
fn drawn(from: &RandomState, count: u64, n: u8) -> u64 {
    let mut hasher = from.build_hasher();
    hasher.write_u64(count);
    hasher.write(&[n]);
    hasher.finish()
}

/// Every bit of both numbers has a part in every bit of the result.
#[inline]
fn mixed(a: u64, b: u64) -> u64 {
    let product = u128::from(a).wrapping_mul(u128::from(b));
    product as u64 ^ (product >> 64) as u64
}

impl Seed {
    /// Another one each time. The system is asked for random numbers only
    /// once: a statement that changes one row draws several seeds.
    pub fn draw() -> Seed {
        static RANDOM: OnceLock<RandomState> = OnceLock::new();
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let random = RANDOM.get_or_init(RandomState::new);
        let count = COUNT.fetch_add(1,Ordering::Relaxed);
        Seed { first: drawn(random,count,1),factor: drawn(random,count,2) | 1 }
    }

    pub fn bytes(&self, key: &[u8]) -> u64 {
        let mut hash = self.first ^ key.len() as u64;
        let words = key.chunks_exact(8);
        let rest = words.remainder();
        for word in words {
            if let Ok(w) = word.try_into() { hash = mixed(hash ^ u64::from_le_bytes(w),self.factor); }
        }
        let mut last = 0u64;
        for &b in rest { last = last << 8 | u64::from(b); }
        mixed(hash ^ last,self.factor)
    }

    #[inline]
    pub fn number(&self, n: u64) -> u64 { mixed(self.first ^ n,self.factor) }
}

impl Default for Seed {
    fn default() -> Seed { Seed::draw() }
}

/// Lets the sets and maps of the standard library use a [`Seed`].
pub(crate) struct Hash {
    seed: Seed,
    value: u64,
}

impl BuildHasher for Seed {
    type Hasher = Hash;
    fn build_hasher(&self) -> Hash { Hash { seed: *self,value: 0 } }
}

impl Hasher for Hash {
    fn write(&mut self, bytes: &[u8]) { self.value = self.seed.number(self.value ^ self.seed.bytes(bytes)); }
    fn write_usize(&mut self, n: usize) { self.value = self.seed.number(self.value ^ n as u64); }
    fn write_i64(&mut self, n: i64) { self.value = self.seed.number(self.value ^ n as u64); }
    fn finish(&self) -> u64 { self.value }
}

/// Values of one type, or keys made of several, to ask whether one of them
/// is there. NULL is for whoever asks.
pub(crate) struct Set {
    whole: columns::Numbers,
    others: HashSet<Vec<u8>,Seed>,
}

impl Default for Set {
    fn default() -> Set { Set { whole: columns::Numbers::large(),others: HashSet::default() } }
}

impl Set {
    /// Returns the length of the value's key.
    pub fn add(&mut self, v: &Value) -> usize {
        if let Some(n) = whole(v) { self.whole.insert(n); return 9; }
        let mut key = Vec::new();
        crate::catalog::encode_key_part(v,&mut key);
        self.add_key(key)
    }

    /// Has these numbers and no other values from now on. Returns the bytes
    /// that they count for.
    pub fn take(&mut self, numbers: columns::Numbers) -> usize {
        self.others.clear();
        self.whole = numbers;
        self.whole.len().saturating_mul(crate::eval::WHOLE)
    }

    /// Whether it has nothing but whole numbers.
    pub fn numbers_only(&self) -> bool { self.others.is_empty() }

    pub fn has_number(&self, n: i64) -> bool { self.whole.contains(n) }

    pub fn has(&self, v: &Value) -> bool {
        if let Some(n) = whole(v) { return self.whole.contains(n); }
        let mut key = Vec::new();
        crate::catalog::encode_key_part(v,&mut key);
        self.others.contains(&key)
    }

    pub fn add_key(&mut self, key: Vec<u8>) -> usize {
        let bytes = key.len();
        self.others.insert(key);
        bytes
    }

    pub fn has_key(&self, key: &[u8]) -> bool { self.others.contains(key) }

    pub fn is_empty(&self) -> bool { self.whole.is_empty() && self.others.is_empty() }
}

/// The number that a whole one of any size is.
#[inline]
pub(crate) fn whole(v: &Value) -> Option<i64> {
    match v {
        Value::Int4(n) => Some(i64::from(*n)),
        Value::Int8(n) => Some(*n),
        Value::Int2(n) => Some(i64::from(*n)),
        _ => None,
    }
}

/// Whether values of this type that are equal are the same [`whole`] number.
pub(crate) fn numbered(ty: types::Type) -> bool { matches!(ty,types::Type::Int2 | types::Type::Int4 | types::Type::Int8) }

/// Whether equal values of the two types have equal keys: for one type, and
/// for whole numbers of different sizes.
pub(crate) fn alike(a: types::Type, b: types::Type) -> bool { a == b || numbered(a) && numbered(b) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_knows_whole_numbers_of_any_size() {
        let mut set = Set::default();
        assert!(set.is_empty());
        set.add(&Value::Int8(7));
        set.add(&Value::Int2(-1));
        assert!(set.has(&Value::Int4(7)) && set.has(&Value::Int2(7)) && set.has(&Value::Int8(-1)));
        assert!(!set.has(&Value::Int4(1)) && !set.has(&Value::Text(String::from("7"))) && !set.is_empty());
        set.add(&Value::Text(String::from("seven")));
        assert!(set.has(&Value::Text(String::from("seven"))) && !set.has(&Value::Text(String::from("seve"))));
        set.add_key(vec![1,2,3]);
        assert!(set.has_key(&[1,2,3]) && !set.has_key(&[1,2]) && !set.has_key(&[]));
    }

    #[test]
    fn every_byte_of_a_key_counts() {
        let seed = Seed::draw();
        let long: Vec<u8> = (0..20).collect();
        let mut other = long.clone();
        if let Some(b) = other.last_mut() { *b = 0; }
        assert!(seed.bytes(&long) == seed.bytes(&long) && seed.bytes(&long) != seed.bytes(&other));
        assert!(seed.bytes(&[0]) != seed.bytes(&[0,0]) && seed.number(1) != seed.number(2));
    }
}
