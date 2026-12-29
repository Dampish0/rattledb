//! Makes long bytes shorter: what came before in the last 64 kB is named by its
//! distance and length instead of being written again.
//!
//! The packed form is a series of steps, and it is a disk format, of long values
//! (docs/catalog.md) and of page images in the log (docs/wal.md):
//!
//! ```text
//! token u8: run << 4 | (length - 4)
//! [255 ...] rest      if the run is 15 or more: what is added to 15
//! run bytes           as they are
//! distance u16        little-endian, from 1; the last step ends before it
//! [255 ...] rest      if length - 4 is 15 or more
//! ```
//!
//! The last step has a run only, which may be empty. The plain length isn't in
//! there: who packs keeps it, and `unpack` fills exactly as many bytes.
//! `pack` saves more, `quick` takes less than half the time; both write this form.
//! No bytes make this crate panic, read or write outside its slices, or
//! allocate more than its caller asked for.

pub mod dense;

use std::cell::RefCell;

/// The shortest repetition that is worth naming.
const LEAST: usize = 4;

/// Places are remembered by the hash of the four bytes there: so many
/// different ones ...
const PLACES: usize = 4096;

/// ... and the last few of each. Twice as many take twice the time and gain
/// little, and with one alone the result is a twentieth longer.
const WAYS: usize = 4;

/// The greatest distance that two bytes can tell.
const FAR: usize = 65535;

/// A repetition as long as this is taken without a look for a better one.
const LONG: usize = 16;

/// Nobody looks for a longer repetition than this at the same place.
const ENOUGH: usize = 32;

/// One plain byte needs at least a 255th of a packed one.
const MOST: usize = 255;

fn four(s: &[u8], at: usize) -> Option<u32> { Some(u32::from_le_bytes(*s.get(at..)?.first_chunk::<4>()?)) }

fn eight(s: &[u8], at: usize) -> Option<u64> { Some(u64::from_le_bytes(*s.get(at..)?.first_chunk::<8>()?)) }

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

/// Copy `n` bytes from `s` at `from` to `out` at `to`. Up to 16 bytes behind
/// them may change too, as a copy of a fixed length is a good deal faster.
#[inline(always)]
fn copy(out: &mut [u8], to: usize, s: &[u8], from: usize, n: usize) -> Option<()> {
    if n <= 16 {
        if let (Some(a), Some(b)) = (s.get(from..)?.first_chunk::<16>(), out.get_mut(to..)?.first_chunk_mut::<16>()) {
            *b = *a;
            return Some(());
        }
    }
    out.get_mut(to..to.checked_add(n)?)?.copy_from_slice(s.get(from..from.checked_add(n)?)?);
    Some(())
}

/// Where the packed bytes go. None as soon as there is no room.
struct Out<'a> { bytes: &'a mut [u8], at: usize }

impl Out<'_> {
    fn byte(&mut self, b: u8) -> Option<()> {
        *self.bytes.get_mut(self.at)? = b;
        self.at = self.at.checked_add(1)?;
        Some(())
    }

    /// The part of a length that its four bits had no room for.
    fn rest(&mut self, mut n: usize) -> Option<()> {
        while n >= 255 { self.byte(255)?; n = n.saturating_sub(255); }
        self.byte(n as u8)
    }

    fn run(&mut self, s: &[u8], from: usize, to: usize, more: usize) -> Option<()> {
        let run = to.checked_sub(from)?;
        self.byte((run.min(15) << 4 | more.min(15)) as u8)?;
        if run >= 15 { self.rest(run.saturating_sub(15))?; }
        copy(self.bytes, self.at, s, from, run)?;
        self.at = self.at.checked_add(run)?;
        Some(())
    }

    fn step(&mut self, s: &[u8], from: usize, to: usize, back: usize, len: usize) -> Option<()> {
        let more = len.checked_sub(LEAST)?;
        self.run(s, from, to, more)?;
        let [a, b] = (back as u16).to_le_bytes();
        self.byte(a)?;
        self.byte(b)?;
        if more >= 15 { self.rest(more.saturating_sub(15))?; }
        Some(())
    }
}

/// Packs one value after the other. It remembers places by numbers that go on
/// rising, so that nothing has to be cleared between two values.
struct Packer { places: Vec<[u32; WAYS]>, base: u32 }

impl Packer {
    /// Note that `x` is at `at` now. Returns the longest of the repetitions
    /// that begin at the last places where it was: its place and its length.
    fn turn(&mut self, s: &[u8], x: u32, at: usize) -> Option<Option<(usize, usize)>> {
        let place = self.places.get_mut((x.wrapping_mul(0x9E37_79B1) >> (32 - PLACES.trailing_zeros())) as usize)?;
        let old = *place;
        let [a, b, c, _] = old;
        *place = [self.base.wrapping_add(at as u32), a, b, c];
        let mut best: Option<(usize, usize)> = None;
        for last in old {
            // The ones behind it are still further away.
            if last < self.base { break; }
            let a = last.wrapping_sub(self.base) as usize;
            if a >= at || at.saturating_sub(a) > FAR { break; }
            if four(s, a) != Some(x) { continue; }
            if let Some((_, len)) = best {
                if len >= ENOUGH { break; }
                // A longer one has the same bytes up to there.
                let last = len.saturating_sub(3);
                if four(s, a.saturating_add(last)) != four(s, at.saturating_add(last)) { continue; }
            }
            let len = same(s, a.saturating_add(LEAST), at.saturating_add(LEAST)).saturating_add(LEAST);
            if best.map_or(true, |b| len > b.1) { best = Some((a, len)); }
        }
        Some(best)
    }

    /// The numbers of `length` places. Of a table that they would overflow, nothing is kept.
    fn begin(&mut self, length: u32) -> Option<u32> {
        if self.places.is_empty() || self.base.checked_add(length).is_none() {
            self.places = vec![[0; WAYS]; PLACES];
            self.base = 1;
        }
        self.base.checked_add(length)
    }

    fn pack(&mut self, s: &[u8], out: &mut Out<'_>) -> Option<()> {
        let next = self.begin(u32::try_from(s.len()).ok()?)?;
        let done = self.steps(s, out);
        self.base = next;
        done
    }

    fn steps(&mut self, s: &[u8], out: &mut Out<'_>) -> Option<()> {
        // What is before `from` is written.
        let (mut at, mut from, mut missed) = (0usize, 0usize, 0usize);
        while let Some(x) = four(s, at) {
            let Some((mut a, mut len)) = self.turn(s, x, at)? else {
                // Where nothing comes again, look less often.
                at = at.saturating_add(1).saturating_add(missed >> 5);
                missed = missed.saturating_add(1);
                continue;
            };
            // One byte later there may be a longer one.
            let next = at.saturating_add(1);
            if len < LONG && let Some(y) = four(s, next) && let Some((b, other)) = self.turn(s, y, next)? {
                if other > len.saturating_add(1) { (at, a, len) = (next, b, other); }
            }
            let back = at.saturating_sub(a);
            while at > from && a > 0 && s.get(at.saturating_sub(1)) == s.get(a.saturating_sub(1)) {
                (at, a, len) = (at.saturating_sub(1), a.saturating_sub(1), len.saturating_add(1));
            }
            out.step(s, from, at, back, len)?;
            at = at.saturating_add(len);
            from = at;
            missed = 0;
            let two = at.saturating_sub(2);
            if let Some(y) = four(s, two) { self.turn(s, y, two)?; }
        }
        out.run(s, from, s.len(), 0)
    }
}

thread_local! {
    /// The table is made when a thread packs its first value.
    static PACKER: RefCell<Packer> = const { RefCell::new(Packer { places: Vec::new(), base: 1 }) };
}

/// Append `s` to `out` in at most `most` bytes. Where that isn't enough, which
/// is found out early, `out` is as it was and the answer is false.
pub fn pack(s: &[u8], most: usize, out: &mut Vec<u8>) -> bool {
    let start = out.len();
    let most = most.min(s.len());
    // `copy` may write 16 bytes too much.
    let Some(room) = start.checked_add(most).and_then(|end| end.checked_add(16)) else { return false; };
    out.resize(room, 0);
    let length = match out.get_mut(start..) {
        Some(bytes) => {
            let mut to = Out { bytes, at: 0 };
            let done = PACKER.try_with(|p| p.try_borrow_mut().ok()?.pack(s, &mut to));
            if matches!(done, Ok(Some(()))) && to.at <= most { Some(to.at) } else { None }
        }
        None => None,
    };
    out.truncate(start.saturating_add(length.unwrap_or(0)));
    length.is_some()
}

/// So many first bytes that came before are remembered by `quick`, by a hash of 12 bits.
const KNOWN: usize = 4096;

/// The rest of a length that its four bits had no room for.
fn more(out: &mut Vec<u8>, mut n: usize) {
    while n >= 255 { out.push(255); n = n.saturating_sub(255); }
    out.push(n as u8);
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

/// Append `s`, which has less than 64 kB, to `out` in fewer than `most` bytes,
/// and return whether that was possible. `out` has anything behind its old end
/// if not. It takes a fraction of the time of `pack` and saves less: it knows
/// only the last place of each four bytes.
pub fn quick(s: &[u8], most: usize, out: &mut Vec<u8>) -> bool {
    if s.len() > FAR { return false; }
    let most = out.len().saturating_add(most);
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
        if out.len() >= most { return false; }
    }
    step(out, s.get(from..).unwrap_or_default(), None);
    out.len() < most
}

/// Whether so many packed bytes can make so many plain ones. Ask before room is
/// made for the plain ones, as the lengths may be damaged.
pub fn possible(packed: usize, plain: usize) -> bool { plain <= packed.saturating_mul(MOST) }

/// A length whose four bits are 15.
fn long(s: &[u8], at: &mut usize) -> Option<usize> {
    let mut n = 15usize;
    loop {
        let b = *s.get(*at)?;
        *at = at.checked_add(1)?;
        n = n.checked_add(usize::from(b))?;
        if b != 255 { return Some(n); }
    }
}

/// Copy `n` bytes to `to` from `back` bytes before it. They may reach into what they make.
fn again(out: &mut [u8], to: usize, back: usize, n: usize) -> Option<()> {
    let from = to.checked_sub(back)?;
    let end = to.checked_add(n)?;
    if back == 0 || end > out.len() { return None; }
    let mut to = to;
    // Twice as many are there after each round.
    while to < end {
        let some = end.checked_sub(to)?.min(to.checked_sub(from)?);
        out.copy_within(from..from.checked_add(some)?, to);
        to = to.checked_add(some)?;
    }
    Some(())
}

/// A repetition of up to 18 bytes from 8 or more bytes before, if there is room
/// for 24.
fn near(out: &mut [u8], to: usize, back: usize) -> Option<()> {
    let part = out.get_mut(to.checked_sub(back)?..to.checked_add(24)?)?;
    for k in [0usize, 8, 16] {
        let x = *part.get(k..)?.first_chunk::<8>()?;
        *part.get_mut(back.checked_add(k)?..)?.first_chunk_mut::<8>()? = x;
    }
    Some(())
}

/// Fill `out` with what was packed as `s`. None if `s` doesn't say exactly so
/// many bytes; `out` has anything then.
pub fn unpack(s: &[u8], out: &mut [u8]) -> Option<()> {
    let (mut at, mut to) = (0usize, 0usize);
    loop {
        let token = usize::from(*s.get(at)?);
        at = at.checked_add(1)?;
        let mut run = token >> 4;
        if run == 15 { run = long(s, &mut at)?; }
        let end = to.checked_add(run)?;
        if end > out.len() { return None; }
        copy(out, to, s, at, run)?;
        to = end;
        at = at.checked_add(run)?;
        if at >= s.len() { return if at == s.len() && to == out.len() { Some(()) } else { None }; }
        let back = usize::from(u16::from_le_bytes(*s.get(at..)?.first_chunk::<2>()?));
        at = at.checked_add(2)?;
        let mut len = token & 15;
        if len == 15 { len = long(s, &mut at)?; }
        len = len.checked_add(LEAST)?;
        if len <= 24 && back >= 8 && near(out, to, back).is_some() {
            to = to.checked_add(len)?;
            continue;
        }
        again(out, to, back, len)?;
        to = to.checked_add(len)?;
    }
}

/// Whether the `n` bytes of `a` from `i` and of `b` from `j` are there and the same.
fn equal(a: &[u8], i: usize, b: &[u8], j: usize, n: usize) -> Option<bool> {
    if n <= 16 {
        if let (Some(x), Some(y)) = (a.get(i..)?.first_chunk::<16>(), b.get(j..)?.first_chunk::<16>()) {
            let other = u128::from_le_bytes(*x) ^ u128::from_le_bytes(*y);
            return Some((other.trailing_zeros() / 8) as usize >= n);
        }
    }
    Some(a.get(i..i.checked_add(n)?)? == b.get(j..j.checked_add(n)?)?)
}

/// Whether `s` packs exactly these bytes. Faster than to unpack it, as nothing is written.
pub fn packs(s: &[u8], plain: &[u8]) -> bool { compared(s, plain).is_some() }

fn compared(s: &[u8], plain: &[u8]) -> Option<()> {
    let (mut at, mut to) = (0usize, 0usize);
    loop {
        let token = usize::from(*s.get(at)?);
        at = at.checked_add(1)?;
        let mut run = token >> 4;
        if run == 15 { run = long(s, &mut at)?; }
        let (stop, end) = (at.checked_add(run)?, to.checked_add(run)?);
        if !equal(s, at, plain, to, run)? { return None; }
        (at, to) = (stop, end);
        if at == s.len() { return if to == plain.len() { Some(()) } else { None }; }
        let back = usize::from(u16::from_le_bytes(*s.get(at..)?.first_chunk::<2>()?));
        at = at.checked_add(2)?;
        let mut len = token & 15;
        if len == 15 { len = long(s, &mut at)?; }
        len = len.checked_add(LEAST)?;
        if back == 0 || !equal(plain, to.checked_sub(back)?, plain, to, len)? { return None; }
        to = to.checked_add(len)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dice(u64);
    impl Dice {
        fn roll(&mut self, below: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize % below.max(1)
        }

        /// Words from a small set, with some noise between them.
        fn text(&mut self, length: usize, noise: usize) -> Vec<u8> {
            let words: Vec<Vec<u8>> = (0..1 + self.roll(40)).map(|_| (0..1 + self.roll(30)).map(|_| self.roll(256) as u8).collect()).collect();
            let mut out = Vec::new();
            while out.len() < length {
                if self.roll(100) < noise { out.push(self.roll(256) as u8); } else { out.extend_from_slice(&words[self.roll(words.len())]); }
            }
            out.truncate(length);
            out
        }
    }

    fn back(packed: &[u8], plain: usize) -> Option<Vec<u8>> {
        let mut out = vec![9; plain];
        unpack(packed, &mut out).map(|()| out)
    }

    #[test]
    fn values_come_back() {
        let mut dice = Dice(7);
        let mut packed = 0;
        for i in 0..4000 {
            let length = if i % 40 == 0 { dice.roll(300_000) } else { dice.roll(5000) };
            let s = dice.text(length, [0, 3, 40, 100][i % 4]);
            let mut out = b"before".to_vec();
            if !pack(&s, s.len(), &mut out) { assert!(out == b"before"); continue; }
            assert!(out.len() <= s.len() + 6 && out.starts_with(b"before"));
            let p = &out[6..];
            assert!(possible(p.len(), s.len()) && back(p, s.len()).as_ref() == Some(&s) && packs(p, &s));
            // Never in more bytes than were allowed.
            let mut less = Vec::new();
            assert!(!pack(&s, p.len() - 1, &mut less) && less.is_empty());
            assert!(pack(&s, p.len(), &mut less) && less == p);
            packed += 1;
        }
        assert!(packed > 2500, "{}", packed);
    }

    /// `quick` makes the same form, which `unpack` and `packs` read.
    #[test]
    fn quick_ones_come_back() {
        let mut dice = Dice(13);
        let mut packed = 0;
        for i in 0..3000 {
            let length = if i % 7 == 0 { 8192 } else { dice.roll(9000) };
            let s = dice.text(length, [0, 3, 40, 100][i % 4]);
            let mut out = b"before".to_vec();
            if !quick(&s, s.len(), &mut out) { continue; }
            assert!(out.len() < s.len() + 6 && out.starts_with(b"before"));
            let p = &out[6..];
            assert!(possible(p.len(), s.len()) && back(p, s.len()).as_ref() == Some(&s) && packs(p, &s));
            let mut less = Vec::new();
            assert!(!quick(&s, p.len(), &mut less) && quick(&s, p.len() + 1, &mut { Vec::new() }));
            packed += 1;
        }
        assert!(packed > 1500, "{}", packed);
        // It ends with a run, if only an empty one.
        let mut out = Vec::new();
        assert!(quick(&[7; 300], 300, &mut out) && out.last() == Some(&0));
        assert!(!quick(&[0; 65536], 65536, &mut out) && quick(&[0; 65535], 65535, &mut out));
    }

    /// The form is on disks: what was packed once must come back for ever.
    #[test]
    fn the_form_stays() {
        let mut out = Vec::new();
        assert!(pack(b"abcdefgh-abcdefgh-abcdefgh-xyz", 30, &mut out));
        assert!(out == b"\x9eabcdefgh-\x09\x00\x30xyz");
        assert!(back(b"\x9eabcdefgh-\x09\x00\x30xyz", 30).as_deref() == Some(b"abcdefgh-abcdefgh-abcdefgh-xyz"));
        assert!(back(b"\x1fa\x01\x00\xff\x05\x00", 1 + 19 + 260) == Some(vec![b'a'; 280]));
        assert!(back(b"\xf0\x01sixteen of these\x10!", 16).is_none());
        assert!(back(b"\x00", 0) == Some(Vec::new()));
        let long = [b"\xf0\x01".as_slice(), b"sixteen of these"].concat();
        assert!(back(&long, 16).as_deref() == Some(b"sixteen of these"));
    }

    /// Whatever the bytes are, there is an answer, and never a wrong length.
    #[test]
    fn damaged_bytes_do_no_harm() {
        let mut dice = Dice(11);
        assert!(back(&[], 0).is_none() && back(&[], 5).is_none());
        // Distance 0, one from before the value, and lengths without an end.
        for bad in [b"\x10a\x00\x00\x00".as_slice(), b"\x10a\x02\x00\x00", b"\xf0\xff\xff\xff", b"\x1fa\x01\x00\xff\xff", b"\x10"] {
            for plain in 0..40 { assert!(back(bad, plain).is_none() && !packs(bad, &vec![b'a'; plain])); }
        }
        for _ in 0..500 {
            let length = 1 + dice.roll(3000);
            let s = dice.text(length, 5);
            let mut out = Vec::new();
            if !pack(&s, s.len(), &mut out) { continue; }
            assert!(back(&out, s.len() - 1).is_none() && back(&out, s.len() + 1).is_none());
            for _ in 0..60 {
                let mut bad = out.clone();
                match dice.roll(3) {
                    0 => bad.truncate(dice.roll(out.len())),
                    1 => bad.push(dice.roll(256) as u8),
                    _ => { let at = dice.roll(bad.len()); bad[at] = dice.roll(256) as u8; }
                }
                let made = back(&bad, s.len());
                assert!(packs(&bad, &s) == (made.as_ref() == Some(&s)));
            }
        }
        for _ in 0..100_000 {
            let bytes: Vec<u8> = (0..dice.roll(80)).map(|_| dice.roll(256) as u8).collect();
            let plain = dice.roll(300);
            let _ = back(&bytes, plain);
        }
    }

    /// The numbers of the places begin again before they overflow.
    #[test]
    fn numbers_begin_again() {
        let mut dice = Dice(5);
        let s = dice.text(4000, 3);
        let mut packer = Packer { places: vec![[0; WAYS]; PLACES], base: u32::MAX - 9000 };
        let mut first = Vec::new();
        for _ in 0..8 {
            let mut bytes = vec![0; 5000];
            let mut out = Out { bytes: &mut bytes, at: 0 };
            assert!(packer.pack(&s, &mut out).is_some());
            let length = out.at;
            bytes.truncate(length);
            if first.is_empty() { first = bytes; } else { assert!(first == bytes); }
        }
        assert!(packer.base < 100_000);
    }
}
