//! What an image knows of each relation, by OID. A commit changes a few
//! relations and shares the rest with the image before it, however many
//! there are: a copy counts one reference, and a change copies the list of
//! the parts and the one part it is in. Both have about as many entries as
//! the square root of all.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub(crate) struct Shelf<T> {
    parts: Arc<Vec<Arc<BTreeMap<u32, T>>>>,
    len: usize,
}

impl<T> Clone for Shelf<T> {
    fn clone(&self) -> Self { Shelf { parts: self.parts.clone(), len: self.len } }
}

impl<T> Default for Shelf<T> {
    fn default() -> Self { Shelf { parts: Arc::new(Vec::new()), len: 0 } }
}

/// Which of `parts` parts has `rel`. The OIDs of tables are often a fixed
/// step apart, so they are mixed first.
fn seat(rel: u32, parts: usize) -> usize {
    let mixed = (rel.wrapping_mul(0x9E37_79B1) >> 8) as usize;
    mixed.checked_rem(parts).unwrap_or(0)
}

impl<T: Clone> Shelf<T> {
    pub(crate) fn len(&self) -> usize { self.len }

    pub(crate) fn get(&self, rel: &u32) -> Option<&T> { self.parts.get(seat(*rel, self.parts.len()))?.get(rel) }

    pub(crate) fn contains_key(&self, rel: &u32) -> bool { self.get(rel).is_some() }

    pub(crate) fn get_mut(&mut self, rel: &u32) -> Option<&mut T> {
        // Nothing is copied for one that isn't here.
        if !self.contains_key(rel) { return None; }
        let n = seat(*rel, self.parts.len());
        Arc::make_mut(Arc::make_mut(&mut self.parts).get_mut(n)?).get_mut(rel)
    }

    pub(crate) fn insert(&mut self, rel: u32, value: T) -> Option<T> {
        if self.len >= self.parts.len().saturating_mul(self.parts.len()) { self.spread(); }
        let n = seat(rel, self.parts.len());
        let part = Arc::make_mut(&mut self.parts).get_mut(n)?;
        let old = Arc::make_mut(part).insert(rel, value);
        if old.is_none() { self.len = self.len.saturating_add(1); }
        old
    }

    pub(crate) fn remove(&mut self, rel: &u32) -> Option<T> {
        if !self.contains_key(rel) { return None; }
        let n = seat(*rel, self.parts.len());
        let old = Arc::make_mut(Arc::make_mut(&mut self.parts).get_mut(n)?).remove(rel);
        if old.is_some() { self.len = self.len.saturating_sub(1); }
        old
    }

    /// Twice as many parts, or the first one.
    fn spread(&mut self) {
        let count = self.parts.len().saturating_mul(2).max(1);
        let mut parts: Vec<BTreeMap<u32, T>> = Vec::with_capacity(count);
        for _ in 0..count { parts.push(BTreeMap::new()); }
        for part in self.parts.iter() {
            for (rel, value) in part.iter() {
                if let Some(to) = parts.get_mut(seat(*rel, count)) { to.insert(*rel, value.clone()); }
            }
        }
        let mut shared = Vec::with_capacity(count);
        for part in parts { shared.push(Arc::new(part)); }
        self.parts = Arc::new(shared);
    }

    /// All of them, in no order that means anything.
    pub(crate) fn each(&self) -> Vec<(u32, &T)> {
        let mut all = Vec::with_capacity(self.len);
        for part in self.parts.iter() {
            for (rel, value) in part.iter() { all.push((*rel, value)); }
        }
        all
    }

    pub(crate) fn keys(&self) -> Vec<u32> {
        let mut all = Vec::with_capacity(self.len);
        for part in self.parts.iter() {
            for rel in part.keys() { all.push(*rel); }
        }
        all
    }

    /// Add to `out` the relations that may be other ones here than in
    /// `other`. Those in parts that both share are the same.
    pub(crate) fn apart(&self, other: &Self, out: &mut BTreeSet<u32>) {
        if Arc::ptr_eq(&self.parts, &other.parts) { return; }
        if self.parts.len() != other.parts.len() {
            for rel in self.keys() { out.insert(rel); }
            for rel in other.keys() { out.insert(rel); }
            return;
        }
        for (a, b) in self.parts.iter().zip(other.parts.iter()) {
            if Arc::ptr_eq(a, b) { continue; }
            for rel in a.keys() { out.insert(*rel); }
            for rel in b.keys() { out.insert(*rel); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Like a map, and what a copy changes stays its own.
    #[test]
    fn shelf_like_a_map() {
        let (mut shelf, mut map) = (Shelf::default(), BTreeMap::new());
        let mut n = 7u32;
        for i in 0..3000u32 {
            n = n.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let rel = 16384 + (n >> 16) % 700 * 4;
            if i % 3 == 2 { assert!(shelf.remove(&rel) == map.remove(&rel)); }
            else { assert!(shelf.insert(rel, i) == map.insert(rel, i)); }
            if let Some(v) = shelf.get_mut(&(rel + 4)) { *v += 1; }
            if let Some(v) = map.get_mut(&(rel + 4)) { *v += 1; }
            assert!(shelf.len() == map.len() && shelf.get(&rel) == map.get(&rel));
        }
        let mut keys = shelf.keys();
        keys.sort_unstable();
        assert!(keys == map.keys().copied().collect::<Vec<_>>());
        assert!(shelf.each().iter().all(|(rel, v)| map.get(rel) == Some(*v)));

        let mut copy = shelf.clone();
        let mut apart = BTreeSet::new();
        copy.apart(&shelf, &mut apart);
        assert!(apart.is_empty() && copy.get_mut(&1).is_none() && copy.remove(&1).is_none());
        copy.apart(&shelf, &mut apart);
        assert!(apart.is_empty());
        let rel = keys.first().copied().unwrap_or(0);
        if let Some(v) = copy.get_mut(&rel) { *v = 1_000_000; }
        copy.apart(&shelf, &mut apart);
        assert!(apart.contains(&rel) && apart.len() < 100 && shelf.get(&rel) == map.get(&rel));
        // Another number of parts tells nothing, so it names all.
        for rel in 0..2000 { copy.insert(rel, 0); }
        apart.clear();
        copy.apart(&shelf, &mut apart);
        assert!(apart.len() == copy.len());
    }
}
