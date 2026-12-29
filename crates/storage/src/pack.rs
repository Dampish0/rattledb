//! Makes a page smaller for as long as it stays in memory. A byte says how many
//! bytes follow as they are and how many come again from further up the page,
//! then come the first ones and how far back the others are. Nothing of this
//! reaches a file, so the form may change with any version.

use crate::{Page, PAGE_SIZE};

/// What isn't smaller than this is kept as it is.
const WORTH: usize = PAGE_SIZE - PAGE_SIZE / 16;

/// Fewer bytes than this aren't worth pointing back to.
const LEAST: usize = 4;

/// So many first bytes that came before are remembered, by a hash of 12 bits.
const KNOWN: usize = 4096;

fn four(s: &[u8], at: usize) -> Option<u32> { Some(u32::from_le_bytes(*s.get(at..)?.first_chunk::<4>()?)) }

fn eight(s: &[u8], at: usize) -> Option<u64> { Some(u64::from_le_bytes(*s.get(at..)?.first_chunk::<8>()?)) }

/// The rest of a length that its four bits had no room for.
fn more(out: &mut Vec<u8>, mut n: usize) {
    while n >= 255 { out.push(255); n = n.saturating_sub(255); }
    out.push(n as u8);
}

/// How many bytes from `a` on are the same as from `b` on, which is behind it.
fn same(s: &[u8], a: usize, b: usize) -> usize {
    let mut n = 0usize;
    while let (Some(x), Some(y)) = (eight(s, a.saturating_add(n)), eight(s, b.saturating_add(n))) {
        if x != y { return n.saturating_add(((x ^ y).trailing_zeros() / 8) as usize); }
        n = n.saturating_add(8);
    }
    while let (Some(x), Some(y)) = (s.get(a.saturating_add(n)), s.get(b.saturating_add(n))) {
        if x != y { break; }
        n = n.saturating_add(1);
    }
    n
}

/// One step: `plain` as they are, then `len` bytes from `back` bytes before.
/// The last step has none of those.
fn step(out: &mut Vec<u8>, plain: &[u8], again: Option<(usize, usize)>) {
    let run = plain.len();
    let rest = again.map_or(0, |(_, len)| len.saturating_sub(LEAST));
    out.push((run.min(15) << 4 | rest.min(15)) as u8);
    if run >= 15 { more(out, run.saturating_sub(15)); }
    out.extend_from_slice(plain);
    if let Some((back, _)) = again {
        out.extend_from_slice(&(back as u16).to_le_bytes());
        if rest >= 15 { more(out, rest.saturating_sub(15)); }
    }
}

/// Write the page to `out`, which is emptied first, in fewer bytes. Returns
/// whether that was worth it.
pub(crate) fn pack(p: &Page, out: &mut Vec<u8>) -> bool {
    out.clear();
    let s = p.as_slice();
    // Where some four bytes were last, counted from 1.
    let mut known = [0u16; KNOWN];
    let (mut at, mut from, mut missed) = (0usize, 0usize, 0usize);
    while let Some(x) = four(s, at) {
        let Some(place) = known.get_mut((x.wrapping_mul(0x9E37_79B1) >> 20) as usize) else { break; };
        let before = usize::from(*place);
        *place = at.saturating_add(1) as u16;
        let same = match before.checked_sub(1) {
            Some(a) if four(s, a) == Some(x) => same(s, a, at),
            _ => 0,
        };
        if same < LEAST {
            // Where nothing comes again, look less often.
            at = at.saturating_add(1).saturating_add(missed >> 5);
            missed = missed.saturating_add(1);
            continue;
        }
        let back = at.saturating_add(1).saturating_sub(before);
        step(out, s.get(from..at).unwrap_or_default(), Some((back, same)));
        at = at.saturating_add(same);
        from = at;
        missed = 0;
        if out.len() >= WORTH { return false; }
    }
    if from < s.len() { step(out, s.get(from..).unwrap_or_default(), None); }
    out.len() < WORTH
}

fn next(s: &[u8], at: &mut usize) -> Option<u8> {
    let b = *s.get(*at)?;
    *at = at.saturating_add(1);
    Some(b)
}

/// A length whose four bits are `bits`.
fn length(s: &[u8], at: &mut usize, bits: u8) -> Option<usize> {
    let mut n = usize::from(bits);
    if bits < 15 { return Some(n); }
    loop {
        let b = next(s, at)?;
        n = n.checked_add(usize::from(b))?;
        if b != 255 { return Some(n); }
    }
}

/// Make the page of what `pack` wrote. None if these bytes don't say all of a
/// page and nothing more; `p` has anything then.
pub(crate) fn unpack(s: &[u8], p: &mut Page) -> Option<()> {
    let (mut at, mut to) = (0usize, 0usize);
    while at < s.len() {
        let head = next(s, &mut at)?;
        let run = length(s, &mut at, head >> 4)?;
        let plain = s.get(at..at.checked_add(run)?)?;
        let end = to.checked_add(run)?;
        p.get_mut(to..end)?.copy_from_slice(plain);
        at = at.checked_add(run)?;
        to = end;
        if at >= s.len() { break; }
        let back = usize::from(u16::from_le_bytes([next(s, &mut at)?, next(s, &mut at)?]));
        let mut rest = length(s, &mut at, head & 15)?.checked_add(LEAST)?;
        let from = to.checked_sub(back)?;
        if back == 0 || to.checked_add(rest)? > PAGE_SIZE { return None; }
        // The bytes may reach into what they make. Then twice as many are there
        // after each round.
        while rest > 0 {
            let some = rest.min(to.checked_sub(from)?);
            p.copy_within(from..from.checked_add(some)?, to);
            to = to.checked_add(some)?;
            rest = rest.checked_sub(some)?;
        }
    }
    if to == PAGE_SIZE { Some(()) } else { None }
}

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
