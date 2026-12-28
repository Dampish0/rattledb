//! The bytes of rows and keys, as the leaves of an image hold them.
//!
//! An allocation for each row costs more than the bytes of a short one. So
//! the short ones of a leaf lie one after the other in a few buffers, and
//! keys that are shorter still need none. What changes afterwards has a
//! buffer of its own until its leaf is packed again (leaves.rs).
use std::cmp::Ordering;
use std::sync::Arc;

/// The most bytes in one buffer: the largest block that the allocator cuts
/// from its small pages.
pub(crate) const CHUNK: usize = 8192;
/// Longer ones keep a buffer of their own.
pub(crate) const LONG: usize = 1024;
/// What an `Arc` of a vector takes beside the vector's buffer.
pub(crate) const OWNER: usize = 48;
/// A length for a buffer that belongs to one row or key.
const WHOLE: u32 = u32::MAX;

/// What the allocator takes for `size` bytes: blocks are 16 bytes apart up to
/// 1 KiB, then there are four sizes to each doubling.
pub(crate) fn block(size: usize) -> usize {
    let step = match size {
        0 => return 0,
        1..=1024 => 16,
        1025..=2048 => 256,
        2049..=4096 => 512,
        4097..=8192 => 1024,
        8193..=16384 => 2048,
        16385..=32768 => 4096,
        32769..=65536 => 8192,
        65537..=131072 => 16384,
        131073..=262144 => 32768,
        // These have a mapping of their own.
        _ => 4096,
    };
    size.div_ceil(step).saturating_mul(step)
}

/// Bytes in a buffer that others may share.
#[derive(Clone)]
pub(crate) struct Bytes {
    of: Arc<Vec<u8>>,
    from: u32,
    len: u32,
}

impl Bytes {
    /// All of `of`.
    pub(crate) fn whole(of: Arc<Vec<u8>>) -> Bytes { Bytes { of, from: 0, len: WHOLE } }

    /// A part of `of`; all bytes from `from` on if there are fewer than `len`.
    pub(crate) fn part(of: Arc<Vec<u8>>, from: usize, len: usize) -> Bytes {
        match (u32::try_from(from),u32::try_from(len)) {
            (Ok(from),Ok(len)) if len != WHOLE => Bytes { of, from, len },
            _ => Bytes::whole(Arc::new(of.iter().skip(from).take(len).copied().collect())),
        }
    }

    pub(crate) fn len(&self) -> usize { if self.len == WHOLE { self.of.len() } else { self.len as usize } }

    /// The same part of another buffer.
    pub(crate) fn within(&self, of: Arc<Vec<u8>>) -> Bytes { Bytes { of, from: self.from, len: self.len } }

    pub(crate) fn as_slice(&self) -> &[u8] {
        if self.len == WHOLE { return &self.of; }
        let (from,len) = (self.from as usize,self.len as usize);
        self.of.get(from..from.saturating_add(len)).unwrap_or(&[])
    }

    /// The buffer, if it isn't this one's own.
    pub(crate) fn shared(&self) -> Option<&Arc<Vec<u8>>> { if self.len == WHOLE { None } else { Some(&self.of) } }

    /// What it takes beside a shared buffer.
    pub(crate) fn own(&self) -> usize {
        if self.len == WHOLE { block(self.of.capacity()).saturating_add(OWNER) } else { 0 }
    }

    /// The same without a hold on what others need.
    pub(crate) fn alone(self) -> Bytes {
        if self.len == WHOLE { self } else { Bytes::whole(Arc::new(self.as_slice().to_vec())) }
    }
}

impl PartialEq for Bytes {
    fn eq(&self, other: &Self) -> bool { self.as_slice() == other.as_slice() }
}

/// The longest key that needs no buffer.
const HERE: usize = 22;

/// The encoded key of an index entry.
#[derive(Clone)]
pub(crate) enum Key {
    Here(u8,[u8; HERE]),
    There(Bytes),
}

impl Key {
    pub(crate) fn of(key: &[u8]) -> Key {
        let mut here = [0u8; HERE];
        if let (Some(to),Ok(len)) = (here.get_mut(..key.len()),u8::try_from(key.len())) {
            to.copy_from_slice(key);
            return Key::Here(len,here);
        }
        Key::There(Bytes::whole(Arc::new(key.to_vec())))
    }

    /// A key of at most nine bytes: the first one, and the others with zeros
    /// behind them.
    #[inline]
    pub(crate) fn short(mark: u8, rest: u64, len: usize) -> Key {
        let [a, b, c, d, e, f, g, h] = rest.to_be_bytes();
        Key::Here(len.min(9) as u8, [mark, a, b, c, d, e, f, g, h, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
    }

    /// Whether a key of so many bytes needs no buffer.
    pub(crate) fn is_here(len: usize) -> bool { len <= HERE }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Key::Here(len,key) => key.get(..usize::from(*len)).unwrap_or(&[]),
            Key::There(key) => key.as_slice(),
        }
    }

    /// A number that never falls from one key to a later one: the first bytes
    /// behind the mark that says whether the first column is NULL.
    #[inline]
    pub(crate) fn head(&self) -> u64 {
        if let Key::Here(len, [mark, a, b, c, d, e, f, g, h, ..]) = self {
            // Without a branch, as a search asks for this at each step.
            let unused = 72u32.saturating_sub(u32::from(*len).wrapping_mul(8)).min(64);
            let head = u64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h]) & u64::MAX.checked_shl(unused).unwrap_or(0);
            return match (len, mark) { (0, _) | (_, 0) => 0, (_, 1) => head, _ => u64::MAX };
        }
        let Some((mark, rest)) = self.as_slice().split_first() else { return 0; };
        match mark { 0 => 0, 1 => rest.first_chunk::<8>().map_or(0, |first| u64::from_be_bytes(*first)), _ => u64::MAX }
    }

    pub(crate) fn bytes(&self) -> Option<&Bytes> { match self { Key::Here(..) => None, Key::There(b) => Some(b) } }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool { self.as_slice() == other.as_slice() }
}
impl Eq for Key {}
impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}
impl Ord for Key {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering { self.as_slice().cmp(other.as_slice()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads_never_fall() {
        let mut keys: Vec<Vec<u8>> = vec![Vec::new()];
        for mark in [0u8,1,2,254,255] {
            for len in [0usize,1,2,7,8,9,21,22,40] {
                for (first,last) in [(0u8,0u8),(0,1),(1,0),(127,255),(255,255)] {
                    let mut key = vec![first; len];
                    if let Some(b) = key.last_mut() { *b = last; }
                    key.insert(0,mark);
                    keys.push(key);
                }
            }
        }
        keys.sort();
        for pair in keys.windows(2) {
            if let [a,b] = pair { assert!(Key::of(a).head() <= Key::of(b).head()); }
        }
        assert!(Key::of(&[1,0,0,0,7]).head() == 7 << 32 && Key::of(&[1; 40]).head() == Key::of(&[1; 12]).head());
    }

    #[test]
    fn keys_order_like_their_bytes() {
        assert!(std::mem::size_of::<Bytes>() == 16 && std::mem::size_of::<Key>() == 24);
        let mut keys: Vec<Vec<u8>> = Vec::new();
        for len in [0usize,1,5,21,22,23,24,400] {
            for last in [0u8,1,255] {
                let mut key = vec![7u8; len];
                if let Some(b) = key.last_mut() { *b = last; }
                keys.push(key);
            }
        }
        for a in &keys {
            assert!(Key::of(a).as_slice() == a.as_slice());
            assert!(Key::of(a).bytes().is_some() == (a.len() > HERE) && Key::is_here(a.len()) == (a.len() <= HERE));
            if let [mark, rest @ ..] = a.as_slice() {
                let mut eight = [0u8; 8];
                for (to, b) in eight.iter_mut().zip(rest) { *to = *b; }
                assert!(a.len() > 9 || Key::short(*mark, u64::from_be_bytes(eight), a.len()) == Key::of(a));
            }
            for b in &keys {
                assert!(Key::of(a).cmp(&Key::of(b)) == a.cmp(b));
                assert!(a > b || Key::of(a).head() <= Key::of(b).head());
                assert!((Key::of(a) == Key::of(b)) == (a == b));
            }
        }
    }

    #[test]
    fn parts_and_blocks() {
        let all = Arc::new(vec![1u8,2,3,4]);
        let part = Bytes::part(all.clone(),1,2);
        assert!(part.as_slice() == [2,3] && part.own() == 0 && part.shared().is_some());
        assert!(Bytes::part(all.clone(),3,9).as_slice().is_empty());
        let alone = part.clone().alone();
        assert!(alone == part && alone.shared().is_none() && alone.own() == OWNER + 16);
        assert!(Bytes::whole(all).as_slice() == [1,2,3,4]);
        for (size,takes) in [(0,0),(1,16),(16,16),(17,32),(1024,1024),(1025,1280),(2049,2560),(8192,8192),(8193,10240),(200_000,229_376)] {
            assert!(block(size) == takes, "{}", size);
        }
    }
}
