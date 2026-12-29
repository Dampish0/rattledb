//! A page in fewer bytes, for the pages that stay in memory packed and for page
//! images in the log. The form is that of crate `pack`, so what `unpack` reads
//! never changes. `pack` may choose other steps.

use crate::{Page, PAGE_SIZE};

/// What isn't smaller than this is kept as it is.
const WORTH: usize = PAGE_SIZE - PAGE_SIZE / 16;

/// Write the page to `out`, which is emptied first, in fewer bytes. Returns
/// whether that was worth it.
pub fn pack(p: &Page, out: &mut Vec<u8>) -> bool {
    out.clear();
    ::pack::quick(p, WORTH, out)
}

/// Make the page of what `pack` wrote. None if these bytes don't say all of a
/// page and nothing more; `p` has anything then.
pub fn unpack(s: &[u8], p: &mut Page) -> Option<()> { ::pack::unpack(s, p) }

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct Dice(pub u64);
    impl Dice {
        pub(crate) fn roll(&mut self, below: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize % below.max(1)
        }
    }

    /// A page like those of a table: a gap, rows that resemble each other, and
    /// `noise` of 256 bytes that don't.
    pub(crate) fn page(dice: &mut Dice, noise: usize) -> Page {
        let mut p = [0u8; PAGE_SIZE];
        let gap = dice.roll(PAGE_SIZE);
        let row: Vec<u8> = (0..1 + dice.roll(200)).map(|_| dice.roll(256) as u8).collect();
        for i in gap..PAGE_SIZE { p[i] = if dice.roll(256) < noise { dice.roll(256) as u8 } else { row[i % row.len()] }; }
        p
    }

    #[test]
    fn pages_come_back() {
        let mut dice = Dice(7);
        let mut out = Vec::new();
        let (mut smaller, mut whole) = (0, 0);
        for i in 0..3000 {
            let p = page(&mut dice, [0, 3, 40, 256][i % 4]);
            if pack(&p, &mut out) {
                assert!(out.len() < WORTH);
                let mut back = [9u8; PAGE_SIZE];
                assert!(unpack(&out, &mut back).is_some() && back == p);
                smaller += 1;
            } else { whole += 1; }
        }
        assert!(smaller > 1500 && whole > 30, "{} {}", smaller, whole);
        let mut back = [9u8; PAGE_SIZE];
        assert!(pack(&[0; PAGE_SIZE], &mut out) && out.len() < 60);
        assert!(unpack(&out, &mut back).is_some() && back == [0; PAGE_SIZE]);
    }

    /// Whatever the bytes are, there is an answer, and never a wrong length.
    #[test]
    fn damaged_bytes_do_no_harm() {
        let mut dice = Dice(11);
        let mut out = Vec::new();
        let mut back = [0u8; PAGE_SIZE];
        assert!(unpack(&[], &mut back).is_none());
        for _ in 0..300 {
            let p = page(&mut dice, 5);
            if !pack(&p, &mut out) { continue; }
            for _ in 0..40 {
                let mut bad = out.clone();
                match dice.roll(3) {
                    0 => bad.truncate(dice.roll(out.len())),
                    1 => bad.push(dice.roll(256) as u8),
                    _ => { let at = dice.roll(bad.len()); bad[at] = dice.roll(256) as u8; }
                }
                let _ = unpack(&bad, &mut back);
            }
        }
        for _ in 0..50_000 {
            let bytes: Vec<u8> = (0..dice.roll(80)).map(|_| dice.roll(256) as u8).collect();
            let _ = unpack(&bytes, &mut back);
        }
    }
}
