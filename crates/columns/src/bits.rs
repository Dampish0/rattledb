//! Which rows of a batch are kept, a bit for each.
//!
//! A processor compares many codes at once and gives a bit for each, so a
//! test of 64 rows is one word to combine, and rows that are gone already are
//! stepped over 64 at a time.

/// The eight rows of each byte, the lowest bit first.
static EIGHT: [[bool; 8]; 256] = eight();

const fn eight() -> [[bool; 8]; 256] {
    let mut out = [[false; 8]; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut n = 0;
        while n < 8 {
            out[byte][n] = byte >> n & 1 != 0;
            n += 1;
        }
        byte += 1;
    }
    out
}

/// Rows that are kept. Bits past the last row are never set.
#[derive(Clone, Debug, PartialEq)]
pub struct Bits {
    masks: Vec<u64>,
    rows: usize,
}

impl Bits {
    /// All of so many rows.
    pub fn all(rows: usize) -> Bits {
        let mut masks = vec![u64::MAX; rows.div_ceil(64)];
        let over = rows % 64;
        if let (Some(last),true) = (masks.last_mut(),over != 0) { *last = 1u64.wrapping_shl(over as u32).wrapping_sub(1); }
        Bits { masks,rows }
    }

    /// None of so many rows.
    pub fn none(rows: usize) -> Bits { Bits { masks: vec![0; rows.div_ceil(64)],rows } }

    pub fn of(keep: &[bool]) -> Bits {
        let mut masks = Vec::with_capacity(keep.len().div_ceil(64));
        for some in keep.chunks(64) {
            // Mostly all or none of them are kept.
            if !some.contains(&true) { masks.push(0); continue; }
            if some.len() == 64 && !some.contains(&false) { masks.push(u64::MAX); continue; }
            let mut mask = 0u64;
            for (n,k) in some.iter().enumerate() { mask |= u64::from(*k).wrapping_shl(n as u32); }
            masks.push(mask);
        }
        Bits { masks,rows: keep.len() }
    }

    /// How many rows there are, kept or not.
    pub fn rows(&self) -> usize { self.rows }

    /// How many are kept.
    pub fn count(&self) -> usize {
        let mut all = 0usize;
        for m in &self.masks { all = all.wrapping_add(m.count_ones() as usize); }
        all
    }

    pub fn any(&self) -> bool { self.masks.iter().any(|m| *m != 0) }

    /// Keeps no row.
    pub fn clear(&mut self) { self.masks.fill(0); }

    /// Lets go of one row.
    pub fn remove(&mut self, row: usize) {
        if let Some(m) = self.masks.get_mut(row / 64) { *m &= !1u64.wrapping_shl((row % 64) as u32); }
    }

    /// Keeps those of `other`, which is about the same rows, as well.
    pub fn join(&mut self, other: &Bits) {
        for (m,o) in self.masks.iter_mut().zip(&other.masks) { *m |= *o; }
    }

    /// Lets go of those of `other`, which is about the same rows.
    pub fn without(&mut self, other: &Bits) {
        for (m,o) in self.masks.iter_mut().zip(&other.masks) { *m &= !*o; }
    }

    /// The groups `ids` of the rows, but 0 for those that aren't kept.
    pub fn grouped(&self, ids: &[u32], out: &mut Vec<u32>) {
        out.clear();
        out.reserve(ids.len());
        for (m,some) in self.masks.iter().zip(ids.chunks(64)) {
            let mut left = *m;
            for g in some {
                // All bits of the number, or none.
                out.push(*g & 0u32.wrapping_sub(left as u32 & 1));
                left >>= 1;
            }
        }
    }

    /// The numbers of the rows that are kept, in order.
    pub fn numbers(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.count());
        let mut base = 0u32;
        for m in &self.masks {
            let mut left = *m;
            while left != 0 {
                out.push(base.wrapping_add(left.trailing_zeros()));
                left &= left.wrapping_sub(1);
            }
            base = base.wrapping_add(64);
        }
        out
    }

    /// The same row by row, for loops over whole values.
    pub fn list(&self) -> Vec<bool> {
        let mut out = vec![false; self.rows];
        for (m,some) in self.masks.iter().zip(out.chunks_mut(64)) {
            if *m == 0 { continue; }
            if *m == u64::MAX { some.fill(true); continue; }
            for (bits,eight) in m.to_le_bytes().into_iter().zip(some.chunks_mut(8)) {
                let Some(rows) = EIGHT.get(usize::from(bits)) else { continue; };
                for (o,r) in eight.iter_mut().zip(rows) { *o = *r; }
            }
        }
        out
    }

    /// Keeps only rows that `other` has too.
    pub fn only(&mut self, other: &Bits) { for (m,o) in self.masks.iter_mut().zip(&other.masks) { *m &= *o; } }

    /// Writes what `list` gives over rows that are there already.
    pub fn write(&self, keep: &mut [bool]) {
        let list = self.list();
        if list.len() == keep.len() { keep.copy_from_slice(&list); }
    }

    /// Has a test for rows of whole values sort out some.
    pub fn through(&mut self, test: &mut dyn FnMut(&mut [bool]) -> bool) -> bool {
        let mut list = self.list();
        let sure = test(&mut list);
        *self = Bits::of(&list);
        sure
    }

    /// The words of 64 rows, for tests that go through them side by side
    /// with 64 values each. They only ever take bits away.
    pub(crate) fn masks(&mut self) -> &mut [u64] { &mut self.masks }

    /// The same to read.
    pub(crate) fn words(&self) -> &[u64] { &self.masks }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_a_list() {
        for rows in [0usize,1,63,64,65,128,200] {
            assert!(Bits::all(rows).list() == vec![true; rows] && Bits::all(rows).count() == rows);
            assert!(!Bits::none(rows).any() && Bits::none(rows).list() == vec![false; rows]);
            let list: Vec<bool> = (0..rows).map(|n| n.wrapping_mul(7) % 5 < 2).collect();
            let mut bits = Bits::of(&list);
            assert!(bits.list() == list && bits.rows() == rows);
            let numbers: Vec<u32> = (0..rows as u32).filter(|n| list.get(*n as usize) == Some(&true)).collect();
            assert!(bits.numbers() == numbers && bits.count() == numbers.len() && bits.any() != numbers.is_empty());
            let mut all = bits.clone();
            all.join(&Bits::of(&list.iter().map(|k| !*k).collect::<Vec<bool>>()));
            assert!(all == Bits::all(rows));
            for n in &numbers { bits.remove(*n as usize); }
            assert!(bits == Bits::none(rows));
            all.clear();
            assert!(!all.any());
            let mut rest = Bits::all(rows);
            let mut both = Bits::of(&list);
            both.only(&rest);
            assert!(both == Bits::of(&list));
            rest.without(&Bits::of(&list));
            both.only(&rest);
            assert!(!both.any());
            assert!(rest.list() == list.iter().map(|k| !*k).collect::<Vec<bool>>());
            let ids: Vec<u32> = (0..rows as u32).map(|n| u32::MAX - n).collect();
            let mut some = vec![7];
            Bits::of(&list).grouped(&ids,&mut some);
            assert!(some == ids.iter().zip(&list).map(|(g,k)| if *k { *g } else { 0 }).collect::<Vec<u32>>());
        }
    }
}
