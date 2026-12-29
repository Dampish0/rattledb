//! A denser form than that of the crate's root, **for bytes that stay in this
//! process's memory**. It isn't a disk format and may change with any version:
//! nothing that is written to a file or sent to anybody may be in it.
//!
//! What came before is named by distance and length, as in the other form, but
//! what is left is then written with short codes for what is frequent. The plain
//! bytes are coded in four streams, which are read side by side. A fifth one has
//! the steps: how many plain bytes, from how far back, how many bytes again. Each
//! of these is a class and some bits that say which of its values it is. The last
//! three distances have classes of their own, as rows and keys of the same length
//! repeat them again and again.
//!
//! ```text
//! u16 plain bytes, u16 steps, u16 each: length of the first four streams (little-endian);
//!   in the first number 0x8000 says that a model was used, and 0x4000 that the codes are the model's
//! lengths of the codes of the four alphabets, themselves coded, if the codes aren't the model's
//! four streams of plain bytes, or the plain bytes as they are (then all four lengths are 0)
//! the stream of the steps; what is behind the last step is plain bytes
//! ```
//!
//! Pages of one file resemble each other. A `Model`, made from some of them, has
//! what often comes, as if it stood before each page, and codes that suit them all.
//! What was packed with a model can only be unpacked with the same.
//!
//! No bytes make `unpack` panic, read or write outside its slices, or take memory.

/// Nothing longer than this is packed.
pub const MOST: usize = 8192;

/// The longest code of a plain byte, ...
const LONG: usize = 11;
/// ... of a class: three codes and their bits fit into 56, ...
const SHORT: usize = 8;
/// ... and of a code's length in the head.
const TINY: usize = 7;

/// The classes of runs and lengths, and those of distances.
const SIZES: usize = 56;
const BACKS: usize = 59;
/// All alphabets one after the other: plain bytes, runs, distances, lengths.
const ALL: usize = 256 + SIZES + BACKS + SIZES;

/// So many bytes of a model stand before each page.
const BEFORE: usize = 2 * MOST;

/// Bits in the first number.
const WITH: usize = 0x8000;
const SHARED: usize = 0x4000;

/// In the head: lengths 0 to 11, then 3 to 10 and 11 to 138 times 0.
const HEADS: usize = 14;
/// The numbers before the head.
const FIRST: usize = 12;

/// The shortest repetition from one of the last distances.
const LEAST: usize = 2;

/// A class of a value, and how many bits say which of the class it is. The first
/// `1 << plain` values have a class each, then there are four for each power of two.
fn class(v: usize, plain: u32) -> (usize, u32) {
    if v >> plain == 0 { return (v, 0); }
    let more = v.ilog2().saturating_sub(2);
    let octave = more.saturating_add(2).saturating_sub(plain) as usize;
    ((1usize << plain).wrapping_add(octave << 2).wrapping_add(v >> more & 3), more)
}

/// The least value of a class, and how many bits come on top.
fn least(class: usize, plain: u32) -> (u32, u32) {
    let Some(over) = class.checked_sub(1 << plain) else { return (class as u32, 0); };
    let more = (over as u32 >> 2).wrapping_add(plain).wrapping_sub(2) & 15;
    ((over as u32 & 3).wrapping_add(4) << more, more)
}

/// The lengths of the codes of symbols that come so often, at most `longest`.
/// What doesn't come has 0.
fn lengths(counts: &[u32], longest: usize, out: &mut [u8]) {
    let mut sorted = [0u32; 256];
    let mut n = 0usize;
    for (i, (c, o)) in counts.iter().zip(out.iter_mut()).enumerate() {
        *o = 0;
        if *c == 0 { continue; }
        if let Some(place) = sorted.get_mut(n) { *place = c << 8 | i as u32 & 255; n = n.wrapping_add(1); }
    }
    let Some(sorted) = sorted.get_mut(..n) else { return; };
    sorted.sort_unstable();
    // How many codes there are of each length.
    let mut many = [0u32; 33];
    if n == 1 { many[1] = 1; } else { depths(sorted, &mut many); }
    // Longer ones than allowed: shorten them, and make others longer until all fit.
    let mut sum = 0u64;
    let mut over = 0u32;
    for (l, m) in many.iter_mut().enumerate() { if l > longest { over = over.wrapping_add(*m); *m = 0; } }
    if let Some(m) = many.get_mut(longest) { *m = m.wrapping_add(over); }
    for (l, m) in many.iter().enumerate().take(longest.saturating_add(1)).skip(1) { sum = sum.wrapping_add(u64::from(*m) << (longest - l & 31)); }
    while sum > 1 << (longest & 31) {
        let Some(l) = (1..longest).rev().find(|l| many.get(*l).map_or(false, |m| *m > 0)) else { break; };
        if let Some(m) = many.get_mut(l) { *m = m.wrapping_sub(1); }
        if let Some(m) = many.get_mut(l.wrapping_add(1)) { *m = m.wrapping_add(2); }
        if let Some(m) = many.get_mut(longest) { *m = m.wrapping_sub(1); }
        sum = sum.wrapping_sub(1);
    }
    // The rarest have the longest codes.
    let mut rest = sorted.iter();
    for l in (1..=longest).rev() {
        for _ in 0..many.get(l).copied().unwrap_or(0) {
            let Some(s) = rest.next() else { return; };
            if let Some(o) = out.get_mut((s & 255) as usize) { *o = l as u8; }
        }
    }
}

/// How many symbols are how deep in the tree of the least sum. They are sorted, the
/// rarest first, and at least two.
fn depths(sorted: &[u32], many: &mut [u32; 33]) {
    // The nodes come into being with rising weights, so two queues are enough.
    let (mut weight, mut above) = ([0u32; 256], [0u8; 256]);
    let mut leaf_above = [0u8; 256];
    let n = sorted.len();
    let (mut leaf, mut node) = (0usize, 0usize);
    let last = n.saturating_sub(1);
    for new in 0..last {
        let mut sum = 0u32;
        for _ in 0..2 {
            let a = sorted.get(leaf).map_or(u32::MAX, |s| s >> 8);
            let b = if node < new { weight.get(node).copied().unwrap_or(u32::MAX) } else { u32::MAX };
            let place = if a <= b { let at = leaf; leaf = leaf.wrapping_add(1); leaf_above.get_mut(at) }
                else { let at = node; node = node.wrapping_add(1); above.get_mut(at) };
            if let Some(place) = place { *place = new as u8; }
            sum = sum.wrapping_add(a.min(b));
        }
        if let Some(w) = weight.get_mut(new) { *w = sum; }
    }
    let mut depth = [0u8; 256];
    for i in (0..last.saturating_sub(1)).rev() {
        let up = above.get(i).and_then(|a| depth.get(usize::from(*a))).copied().unwrap_or(0);
        if let Some(d) = depth.get_mut(i) { *d = up.saturating_add(1); }
    }
    for up in leaf_above.iter().take(n) {
        let d = depth.get(usize::from(*up)).copied().unwrap_or(0).min(31);
        if let Some(m) = many.get_mut(usize::from(d).wrapping_add(1)) { *m = m.wrapping_add(1); }
    }
}

/// The codes for these lengths: `code << 16 | length`.
fn codes(lengths: &[u8], out: &mut [u32]) {
    let mut next = [0u32; 17];
    for l in lengths { if let Some(n) = next.get_mut(usize::from(*l).wrapping_add(1)) { *n = n.wrapping_add(1); } }
    // `next[l]` is the number of codes of length l - 1 now, and then the first code of length l.
    let mut code = 0u32;
    next[1] = 0;
    for l in next.iter_mut().skip(1) { let many = *l; code = code.wrapping_add(many) << 1; *l = code; }
    for (l, o) in lengths.iter().zip(out.iter_mut()) {
        *o = 0;
        if *l == 0 { continue; }
        if let Some(n) = next.get_mut(usize::from(*l)) { *o = *n << 16 | u32::from(*l); *n = n.wrapping_add(1); }
    }
}

/// Writes bits, the first the highest. It may write eight bytes behind them.
struct Put<'a> { bytes: &'a mut [u8], at: usize, bits: u64, have: u32 }

impl Put<'_> {
    /// At most 56 bits between two `flush`.
    #[inline(always)]
    fn put(&mut self, v: u64, n: u32) {
        self.have = self.have.wrapping_add(n);
        self.bits |= v.wrapping_shl(64u32.wrapping_sub(self.have));
    }
    #[inline(always)]
    fn code(&mut self, c: u32) { self.put(u64::from(c >> 16), c & 255); }
    /// A class, and the lowest of these bits, as many as go with it.
    #[inline(always)]
    fn class(&mut self, c: u32, bits: u64) {
        let more = c >> 8 & 15;
        self.put(u64::from(c >> 16) << more | bits & (1u64 << more).wrapping_sub(1), (c & 255).wrapping_add(more));
    }
    #[inline(always)]
    fn flush(&mut self) -> Option<()> {
        *self.bytes.get_mut(self.at..)?.first_chunk_mut::<8>()? = self.bits.to_be_bytes();
        self.at = self.at.wrapping_add((self.have >> 3) as usize);
        self.bits = self.bits.wrapping_shl(self.have & 56);
        self.have &= 7;
        Some(())
    }
    /// The next bit is the first of a byte.
    fn end(&mut self) -> Option<usize> {
        self.flush()?;
        if self.have > 0 { self.at = self.at.wrapping_add(1); }
        (self.bits, self.have) = (0, 0);
        Some(self.at)
    }
}

/// Reads bits as `Put` writes them.
struct Bits<'a> { s: &'a [u8], at: usize, bits: u64, have: u32 }

impl<'a> Bits<'a> {
    fn new(s: &'a [u8], at: usize) -> Bits<'a> { Bits { s, at, bits: 0, have: 0 } }
    /// Have at least 56 bits. Behind the end there are zeros.
    #[inline(always)]
    fn fill(&mut self) {
        let next = match self.s.get(self.at..).and_then(|s| s.first_chunk::<8>()) {
            Some(x) => u64::from_be_bytes(*x),
            None => tail(self.s, self.at),
        };
        self.bits |= next.wrapping_shr(self.have);
        self.at = self.at.wrapping_add((63u32.wrapping_sub(self.have) >> 3 & 7) as usize);
        self.have |= 56;
    }
    #[inline(always)]
    fn skip(&mut self, n: u32) {
        self.bits = self.bits.wrapping_shl(n);
        self.have = self.have.wrapping_sub(n);
    }
    /// The next bits, of which there must be some.
    #[inline(always)]
    fn peek(&self, n: usize) -> usize { (self.bits >> (64usize.wrapping_sub(n) & 63)) as usize }
    /// The first byte of which nothing is read.
    fn end(&self) -> usize { self.at.wrapping_sub((self.have >> 3) as usize) }
}

#[cold]
fn tail(s: &[u8], at: usize) -> u64 {
    let mut x = [0u8; 8];
    for (o, b) in x.iter_mut().zip(s.get(at..).unwrap_or_default()) { *o = *b; }
    u64::from_be_bytes(x)
}

/// Where the codes of each length begin in a table of `1 << longest` places. None
/// if they aren't exactly as many as there is room for, but for a single one.
fn starts(lengths: &[u8], longest: usize) -> Option<[u32; 13]> {
    let mut many = [0u32; 13];
    for l in lengths { let m = many.get_mut(usize::from(*l))?; *m = m.wrapping_add(1); }
    let mut at = 0u32;
    let mut codes = 0u32;
    for (l, m) in many.iter_mut().enumerate().skip(1) {
        let some = *m;
        *m = at;
        if some > 0 && l > longest { return None; }
        codes = codes.wrapping_add(some);
        at = at.wrapping_add(some << (longest.wrapping_sub(l) & 15));
    }
    if at == 1 << longest || codes <= 1 { Some(many) } else { None }
}

/// For each of the next bits: `symbol << 8 | length`.
fn byte_table(lengths: &[u8], table: &mut [u16; 1 << LONG]) -> Option<()> {
    let mut starts = starts(lengths, LONG)?;
    for (i, l) in lengths.iter().enumerate() {
        if *l == 0 { continue; }
        let start = starts.get_mut(usize::from(*l))?;
        let from = *start as usize;
        let end = from.checked_add(1 << (LONG.wrapping_sub(usize::from(*l)) & 15))?;
        table.get_mut(from..end)?.fill((i as u16) << 8 | u16::from(*l));
        *start = end as u32;
    }
    Some(())
}

/// For each of the next bits: `least value << 16 | more bits << 8 | length and more bits`.
fn class_table(lengths: &[u8], distances: bool, table: &mut [u32; 1 << SHORT]) -> Option<()> {
    let mut starts = starts(lengths, SHORT)?;
    for (i, l) in lengths.iter().enumerate() {
        if *l == 0 { continue; }
        let start = starts.get_mut(usize::from(*l))?;
        let from = *start as usize;
        let end = from.checked_add(1 << (SHORT.wrapping_sub(usize::from(*l)) & 15))?;
        let (v, more) = if !distances { least(i, 4) } else {
            // The last three distances are the values 0 to 2.
            match i.checked_sub(3) { None => (i as u32, 0), Some(i) => { let (v, more) = least(i, 2); (v.wrapping_add(3), more) } }
        };
        table.get_mut(from..end)?.fill(v << 16 | more << 8 | u32::from(*l).wrapping_add(more));
        *start = end as u32;
    }
    Some(())
}

/// The codes of all alphabets: `code << 16 | more bits << 8 | length`.
struct Codes { bytes: [u32; 256], runs: [u32; 64], backs: [u32; 64], lens: [u32; 64] }

/// The tables that read them.
struct Tables { bytes: [u16; 1 << LONG], runs: [u32; 1 << SHORT], backs: [u32; 1 << SHORT], lens: [u32; 1 << SHORT] }

/// The lengths of the codes of each alphabet.
fn parted(lengths: &[u8; ALL]) -> Option<(&[u8], &[u8], &[u8], &[u8])> {
    let (bytes, others) = lengths.split_at_checked(256)?;
    let (runs, others) = others.split_at_checked(SIZES)?;
    let (backs, lens) = others.split_at_checked(BACKS)?;
    Some((bytes, runs, backs, lens))
}

/// How many bits come on top of the code of a distance's class.
fn back_more(class: usize) -> u32 { class.checked_sub(3).map_or(0, |c| least(c, 2).1) }

impl Codes {
    fn new(lengths: &[u8; ALL]) -> Option<Codes> {
        let mut all = Codes { bytes: [0; 256], runs: [0; 64], backs: [0; 64], lens: [0; 64] };
        let (bytes, runs, backs, lens) = parted(lengths)?;
        codes(bytes, &mut all.bytes);
        codes(runs, &mut all.runs);
        codes(backs, &mut all.backs);
        codes(lens, &mut all.lens);
        for (i, c) in all.runs.iter_mut().enumerate() { *c |= least(i, 4).1 << 8; }
        for (i, c) in all.lens.iter_mut().enumerate() { *c |= least(i, 4).1 << 8; }
        for (i, c) in all.backs.iter_mut().enumerate() { *c |= back_more(i) << 8; }
        Some(all)
    }
}

impl Tables {
    fn empty() -> Tables { Tables { bytes: [0; 1 << LONG], runs: [0; 1 << SHORT], backs: [0; 1 << SHORT], lens: [0; 1 << SHORT] } }

    fn fill(&mut self, lengths: &[u8; ALL], plain: bool) -> Option<()> {
        let (bytes, runs, backs, lens) = parted(lengths)?;
        if plain { byte_table(bytes, &mut self.bytes)?; }
        class_table(runs, false, &mut self.runs)?;
        class_table(backs, true, &mut self.backs)?;
        class_table(lens, false, &mut self.lens)
    }
}

/// How often each symbol comes.
struct Counts { bytes: [u32; 256], runs: [u32; SIZES], backs: [u32; BACKS], lens: [u32; SIZES] }

impl Counts {
    fn new(each: u32) -> Counts { Counts { bytes: [each; 256], runs: [each; SIZES], backs: [each; BACKS], lens: [each; SIZES] } }

    fn plain(&mut self, bytes: &[u8]) {
        for b in bytes { if let Some(c) = self.bytes.get_mut(usize::from(*b)) { *c = c.wrapping_add(1); } }
    }

    fn lengths(&self) -> Option<[u8; ALL]> {
        let mut all = [0u8; ALL];
        let (bytes, others) = all.split_at_mut_checked(256)?;
        let (runs, others) = others.split_at_mut_checked(SIZES)?;
        let (backs, lens) = others.split_at_mut_checked(BACKS)?;
        lengths(&self.bytes, LONG, bytes);
        lengths(&self.runs, SHORT, runs);
        lengths(&self.backs, SHORT, backs);
        lengths(&self.lens, SHORT, lens);
        Some(all)
    }

    /// The bits of all codes: those of the plain bytes, and those of the steps.
    fn bits(&self, lengths: &[u8; ALL]) -> Option<(usize, usize)> {
        let (bytes, runs, backs, lens) = parted(lengths)?;
        Some((bits_of(&self.bytes, bytes), bits_of(&self.runs, runs).wrapping_add(bits_of(&self.backs, backs)).wrapping_add(bits_of(&self.lens, lens))))
    }

    fn add(&mut self, other: &Counts) {
        for (a, b) in self.bytes.iter_mut().zip(&other.bytes) { *a = a.wrapping_add(*b); }
        for (a, b) in self.runs.iter_mut().zip(&other.runs) { *a = a.wrapping_add(*b); }
        for (a, b) in self.backs.iter_mut().zip(&other.backs) { *a = a.wrapping_add(*b); }
        for (a, b) in self.lens.iter_mut().zip(&other.lens) { *a = a.wrapping_add(*b); }
    }
}

/// So many places of repetitions are remembered, by a hash of the four bytes there.
const PLACES: usize = 8192;

/// A repetition as long as this is taken without a look for a better one.
const ENOUGH: usize = 32;

/// All that is searched, and eight bytes that are read behind it.
const SIZE: usize = BEFORE + MOST + 8;

/// What pages of one kind have in common.
pub struct Model {
    before: [u8; BEFORE],
    places: [u16; PLACES],
    lengths: [u8; ALL],
    codes: Codes,
    tables: Tables,
    /// How many bytes a page takes with it.
    usual: usize,
}

impl Model {
    /// A model from some whole pages, if it makes pages like these smaller by a
    /// sixteenth or more. Those that repeat little but themselves, like the
    /// entries of an index, are better off with codes of their own.
    pub fn new(samples: &[&[u8]]) -> Option<Model> {
        let model = Model::from(samples)?;
        let mut out = Vec::new();
        for s in samples.iter().skip(2) { pack(s, None, 2 * MOST, &mut out); }
        let alone = out.len().checked_div(samples.len().saturating_sub(2))?;
        if model.usual > alone.saturating_sub(alone / 16) { None } else { Some(model) }
    }

    /// Two of the pages stand before all others, the rest say how often what comes.
    /// None if there are too few.
    fn from(samples: &[&[u8]]) -> Option<Model> {
        let (first, others) = samples.split_at_checked(2)?;
        if others.is_empty() || samples.iter().any(|s| s.len() != MOST) { return None; }
        let mut model = Model { before: [0; BEFORE], places: [0; PLACES], lengths: [0; ALL],
            codes: Codes { bytes: [0; 256], runs: [0; 64], backs: [0; 64], lens: [0; 64] }, tables: Tables::empty(), usual: 0 };
        for (o, s) in model.before.chunks_exact_mut(MOST).zip(first) { o.copy_from_slice(s); }
        for (i, four) in model.before.windows(4).enumerate() {
            let place = model.places.get_mut(hash(u32::from_le_bytes(*four.first_chunk()?)))?;
            *place = i.wrapping_add(1) as u16;
        }
        // Whatever may come has a code.
        let mut counts = Counts::new(1);
        for s in others {
            let mut parts = Parts::new(s, Some(&model))?;
            parts.search()?;
            counts.add(&parts.counts);
        }
        model.lengths = counts.lengths()?;
        model.codes = Codes::new(&model.lengths)?;
        model.tables.fill(&model.lengths, true)?;
        let mut out = Vec::new();
        for s in others { pack(s, Some(&model), 2 * MOST, &mut out); }
        model.usual = out.len().checked_div(others.len())?;
        Some(model)
    }
}

/// What a page consists of.
struct Parts {
    /// What is before the page, the page, and zeros.
    all: [u8; SIZE],
    begin: usize,
    end: usize,
    places: [u16; PLACES],
    /// The plain bytes. A copy may write 16 bytes too much.
    plain: [u8; MOST + 16],
    many: usize,
    /// The steps: three classes of six bits, and the bits that go with them.
    steps: Vec<u64>,
    /// The bits that go with all classes.
    more: usize,
    counts: Counts,
}

/// Where the parts of a step are.
const RUN: u32 = 6;
const BACK: u32 = 23;
const LEN: u32 = 41;

#[inline(always)]
fn hash(x: u32) -> usize { (x.wrapping_mul(0x9E37_79B1) >> 19) as usize }

/// Four bytes. There are always some more behind those that are looked at.
#[inline(always)]
fn four(s: &[u8; SIZE], at: usize) -> u32 { s.get(at..).and_then(|s| s.first_chunk::<4>()).map_or(0, |x| u32::from_le_bytes(*x)) }

#[inline(always)]
fn eight(s: &[u8; SIZE], at: usize) -> u64 { s.get(at..).and_then(|s| s.first_chunk::<8>()).map_or(0, |x| u64::from_le_bytes(*x)) }

/// How many bytes from `a` on are the same as from `b` on, which is behind it, up to `end`.
#[inline(always)]
fn same(s: &[u8; SIZE], a: usize, b: usize, end: usize) -> usize {
    let mut at = b;
    let back = b.wrapping_sub(a);
    while at < end {
        let other = eight(s, at.wrapping_sub(back)) ^ eight(s, at);
        if other != 0 { return at.wrapping_add((other.trailing_zeros() >> 3) as usize).min(end).wrapping_sub(b); }
        at = at.wrapping_add(8);
    }
    end.wrapping_sub(b)
}

/// The best repetition at a place: what it saves in bits, about, its distance and
/// its length. `place` is the last one with the same hash, counted from 1.
#[inline(always)]
fn best(s: &[u8; SIZE], end: usize, x: u32, at: usize, place: u16, last: (usize, usize, usize)) -> (i32, usize, usize) {
    let mut best = (0i32, 0usize, 0usize);
    let mut one = last.0;
    let mut k = 0;
    loop {
        // One of the first distances may reach before the first byte.
        if one <= at && one != 0 {
            let other = x ^ four(s, at.wrapping_sub(one));
            if other << 8 == 0 {
                let len = if other != 0 { 3 } else { same(s, at.wrapping_sub(one), at, end) };
                let gain = (len as i32).wrapping_mul(5).wrapping_sub(5);
                if gain > best.0 { best = (gain, one, len); }
            }
        }
        if k == 2 { break; }
        k = if k == 0 { 1 } else { 2 };
        one = if k == 1 { last.1 } else { last.2 };
    }
    if let Some(a) = usize::from(place).checked_sub(1) && four(s, a) == x {
        let len = same(s, a, at, end);
        let back = at.wrapping_sub(a);
        let gain = (len as i32).wrapping_mul(5).wrapping_sub(8).wrapping_sub(((back as u32 | 1).ilog2().wrapping_mul(13) >> 4) as i32);
        if gain > best.0 { best = (gain, back, len); }
    }
    best
}

impl Parts {
    fn new(s: &[u8], model: Option<&Model>) -> Option<Parts> {
        let mut parts = Parts { all: [0; SIZE], begin: 0, end: 0, places: [0; PLACES], plain: [0; MOST + 16], many: 0, steps: Vec::with_capacity(1500), more: 0, counts: Counts::new(0) };
        if let Some(model) = model {
            *parts.all.first_chunk_mut()? = model.before;
            parts.places = model.places;
            parts.begin = BEFORE;
        }
        parts.end = parts.begin.checked_add(s.len())?;
        parts.all.get_mut(parts.begin..parts.end)?.copy_from_slice(s);
        Some(parts)
    }

    fn step(&mut self, from: usize, at: usize, which: usize, back: usize, len: usize) -> Option<()> {
        let run = at.wrapping_sub(from);
        crate::copy(&mut self.plain, self.many, &self.all, from, run)?;
        self.many = self.many.wrapping_add(run);
        let l = len.wrapping_sub(LEAST);
        let (r, a) = class(run, 4);
        let (n, c) = class(l, 4);
        let (k, b) = if which < 3 { (which, 0) } else { let (k, b) = class(back, 2); (k.wrapping_add(3), b) };
        let count = self.counts.runs.get_mut(r)?; *count = count.wrapping_add(1);
        let count = self.counts.backs.get_mut(k)?; *count = count.wrapping_add(1);
        let count = self.counts.lens.get_mut(n)?; *count = count.wrapping_add(1);
        self.more = self.more.wrapping_add((a.wrapping_add(b).wrapping_add(c)) as usize);
        self.steps.push(r as u64 | rest(run, a) << RUN | (k as u64) << (BACK - 6) | rest(back, b) << BACK | (n as u64) << (LEN - 6) | rest(l, c) << LEN);
        Some(())
    }

    fn search(&mut self) -> Option<()> {
        // The last three distances.
        let mut last = (1usize, 0usize, 0usize);
        let end = self.end;
        let stop = end.saturating_sub(4);
        let (mut at, mut from, mut missed) = (self.begin, self.begin, 0usize);
        while at <= stop && end >= 4 {
            let x = four(&self.all, at);
            let place = self.places.get_mut(hash(x))?;
            let before = *place;
            *place = at.wrapping_add(1) as u16;
            let (mut gain, mut back, mut len) = best(&self.all, end, x, at, before, last);
            if gain <= 0 {
                // Where nothing comes again, look less often.
                at = at.wrapping_add(1).wrapping_add(missed >> 5);
                missed = missed.wrapping_add(1);
                continue;
            }
            // One byte later there may be a better one.
            while len < ENOUGH && at < stop {
                let next = at.wrapping_add(1);
                let x = four(&self.all, next);
                let place = self.places.get_mut(hash(x))?;
                let before = *place;
                *place = next.wrapping_add(1) as u16;
                let found = best(&self.all, end, x, next, before, last);
                if found.0 <= gain.wrapping_add(4) { break; }
                at = next;
                (gain, back, len) = found;
            }
            let after = at.wrapping_add(len);
            while at > from && at > back && self.all.get(at.wrapping_sub(1)) == self.all.get(at.wrapping_sub(1).wrapping_sub(back)) { at = at.wrapping_sub(1); }
            let (a, b, c) = last;
            let which = if back == a { 0 } else if back == b { last = (b, a, c); 1 } else { last = (back, a, b); if back == c { 2 } else { 3 } };
            self.step(from, at, which, back, after.wrapping_sub(at))?;
            // Of what was skipped one place is enough: all others cost time for nearly nothing.
            let near = after.wrapping_sub(2);
            if near <= stop { *self.places.get_mut(hash(four(&self.all, near)))? = near.wrapping_add(1) as u16; }
            (at, from, missed) = (after, after, 0);
        }
        let own = self.all.get(from..end)?;
        let many = self.many.wrapping_add(own.len());
        self.plain.get_mut(self.many..many)?.copy_from_slice(own);
        self.many = many;
        self.counts.plain(self.plain.get(..many)?);
        Some(())
    }
}

/// The bits that say which value of its class this is.
#[inline(always)]
fn rest(v: usize, more: u32) -> u64 { v as u64 & (1u64 << (more & 15)).wrapping_sub(1) }

/// The symbols that say all lengths, with their bits: `symbol << 8 | bits`.
fn head<'a>(lengths: &[u8; ALL], out: &'a mut [u16; ALL], many: &mut [u32; HEADS]) -> Option<&'a [u16]> {
    let mut n = 0usize;
    let mut zeros = 0usize;
    for (i, l) in lengths.iter().chain(&[1u8]).enumerate() {
        if *l == 0 { zeros = zeros.wrapping_add(1); continue; }
        while zeros > 0 {
            let (symbol, some, bits) = if zeros < 3 { (0, 1, 0) } else if zeros < 11 { (12, zeros, zeros.wrapping_sub(3)) } else { let some = zeros.min(138); (13, some, some.wrapping_sub(11)) };
            *out.get_mut(n)? = symbol << 8 | bits as u16;
            let count = many.get_mut(usize::from(symbol))?;
            *count = count.wrapping_add(1);
            n = n.wrapping_add(1);
            zeros = zeros.wrapping_sub(some);
        }
        // The one behind the end isn't one of them.
        if i == ALL { break; }
        *out.get_mut(n)? = u16::from(*l) << 8;
        let count = many.get_mut(usize::from(*l))?;
        *count = count.wrapping_add(1);
        n = n.wrapping_add(1);
    }
    out.get(..n)
}

fn bits_of(counts: &[u32], lengths: &[u8]) -> usize {
    let mut n = 0usize;
    for (c, l) in counts.iter().zip(lengths) { n = n.wrapping_add((*c as usize).wrapping_mul(usize::from(*l))); }
    n
}

/// Whether these bytes look like nothing that packs: all values come about as often,
/// and what is at some places isn't anywhere near. That is so for what was packed
/// or enciphered before. It takes a small part of the time of `pack`, which finds
/// the same at the end. For less than a page the answer is no.
pub fn hopeless(s: &[u8]) -> bool {
    if s.len() < MOST { return false; }
    let mut counts = [0u16; 256];
    let mut looked = 0u32;
    for some in s.chunks_exact(8) {
        // Not always the same column of rows whose length is a multiple of 8.
        if let Some(c) = some.get((looked >> 3 & 7) as usize).and_then(|b| counts.get_mut(usize::from(*b))) { *c = c.wrapping_add(1); }
        looked = looked.wrapping_add(1);
    }
    // If all came equally often, that would be looked * (looked / 256 + 1), and a
    // page of which one byte in 25 is the same has a third more.
    let mut squares = 0u32;
    for c in &counts { squares = squares.wrapping_add(u32::from(*c).wrapping_mul(u32::from(*c))); }
    if squares > looked.wrapping_mul((looked >> 8).wrapping_add(1)) / 4 * 5 { return false; }
    // Remember every 16th place, and look for 16 neighbours at a time.
    let mut places = [0u16; 1024];
    let mut found = 0u32;
    for (i, piece) in s.chunks_exact(16).enumerate() {
        let Some(x) = piece.first_chunk::<4>() else { return false; };
        if let Some(place) = places.get_mut(hash(u32::from_le_bytes(*x)) >> 3) { *place = i.wrapping_add(1) as u16; }
    }
    for (i, piece) in s.chunks_exact(256).enumerate() {
        for (k, four) in piece.windows(4).take(16).enumerate() {
            let Some(x) = four.first_chunk::<4>() else { return false; };
            let Some(before) = places.get(hash(u32::from_le_bytes(*x)) >> 3).and_then(|p| usize::from(*p).checked_sub(1)) else { continue; };
            let own = k == 0 && before == i << 4;
            if !own && s.get(before << 4..).and_then(|s| s.first_chunk::<4>()) == Some(x) { found = found.wrapping_add(1); }
        }
    }
    found < 2
}

/// Append `s` to `out` in fewer than `most` bytes, and return whether that was
/// possible. `out` is as it was if not.
pub fn pack(s: &[u8], model: Option<&Model>, most: usize, out: &mut Vec<u8>) -> bool {
    let old = out.len();
    let done = packed(s, model, most, out).is_some();
    if !done { out.truncate(old); }
    done
}

fn packed(s: &[u8], model: Option<&Model>, most: usize, out: &mut Vec<u8>) -> Option<()> {
    if s.len() > MOST { return None; }
    let mut parts = Parts::new(s, model)?;
    parts.search()?;
    let flags = if model.is_some() { WITH } else { 0 };
    if let Some(model) = model {
        let (plain, steps) = parts.counts.bits(&model.lengths)?;
        let size = parts.size(plain, steps);
        // The codes of a model that doesn't suit the page may be longer than its own.
        if size <= model.usual.wrapping_add(model.usual >> 2) || model.usual == 0 { return parts.write(&model.codes, plain / 8, size, None, flags | SHARED, most, out); }
    }
    let lengths = parts.counts.lengths()?;
    let codes = Codes::new(&lengths)?;
    let (plain, steps) = parts.counts.bits(&lengths)?;
    let mut said = lengths;
    // What isn't used needn't be said.
    if parts.stays(plain / 8) { said.first_chunk_mut::<256>()?.fill(0); }
    let mut heads = [0u16; ALL];
    let mut many = [0u32; HEADS];
    let heads = head(&said, &mut heads, &mut many)?;
    let mut tiny = [0u8; HEADS];
    self::lengths(&many, TINY, &mut tiny);
    let head_bits = bits_of(&many, &tiny).wrapping_add(many[12] as usize * 3).wrapping_add(many[13] as usize * 7).wrapping_add(HEADS * 3);
    let size = parts.size(plain, steps).wrapping_add(head_bits / 8).wrapping_add(1);
    parts.write(&codes, plain / 8, size, Some((heads, tiny)), flags, most, out)
}

impl Parts {
    /// Plain bytes that codes hardly make shorter stay as they are: that is faster to read.
    fn stays(&self, coded: usize) -> bool { coded.wrapping_add(64) >= self.many.wrapping_sub(self.many >> 5) }

    /// The most bytes that all take with so many bits. Each stream may end in the middle of a byte.
    fn size(&self, plain: usize, steps: usize) -> usize {
        let plain = if self.stays(plain / 8) { self.many } else { (plain / 8).wrapping_add(4) };
        FIRST.wrapping_add(plain).wrapping_add(steps.wrapping_add(self.more) / 8).wrapping_add(1)
    }

    fn write(&self, codes: &Codes, coded: usize, size: usize, head: Option<(&[u16], [u8; HEADS])>, flags: usize, most: usize, out: &mut Vec<u8>) -> Option<()> {
        if size >= most { return None; }
        let plain = self.plain.get(..self.many)?;
        let start = out.len();
        out.resize(start.checked_add(size)?.checked_add(16)?, 0);
        let mut to = Put { bytes: out.get_mut(start..)?, at: FIRST, bits: 0, have: 0 };
        if let Some((heads, tiny)) = head {
            let mut tiny_codes = [0u32; HEADS];
            self::codes(&tiny, &mut tiny_codes);
            for l in &tiny { to.put(u64::from(*l), 3); }
            to.flush()?;
            for h in heads {
                let symbol = usize::from(h >> 8);
                to.code(*tiny_codes.get(symbol)?);
                if symbol >= 12 { to.put(u64::from(h & 255), if symbol == 12 { 3 } else { 7 }); }
                to.flush()?;
            }
        }
        let mut begin = to.end()?;
        let mut sizes = [0u16; 4];
        if self.stays(coded) {
            let end = begin.checked_add(plain.len())?;
            to.bytes.get_mut(begin..end)?.copy_from_slice(plain);
            to.at = end;
        } else {
            let quarter = plain.len() / 4;
            let mut rest = plain;
            for (k, size) in sizes.iter_mut().enumerate() {
                let (own, others) = rest.split_at_checked(if k == 3 { rest.len() } else { quarter })?;
                rest = others;
                let mut fives = own.chunks_exact(5);
                for five in &mut fives {
                    for b in five { to.code(*codes.bytes.get(usize::from(*b))?); }
                    to.flush()?;
                }
                for b in fives.remainder() { to.code(*codes.bytes.get(usize::from(*b))?); }
                let end = to.end()?;
                *size = u16::try_from(end.wrapping_sub(begin)).ok()?;
                begin = end;
            }
        }
        for step in &self.steps {
            to.class(*codes.runs.get((step & 63) as usize)?, step >> RUN);
            to.class(*codes.backs.get((step >> (BACK - 6) & 63) as usize)?, step >> BACK);
            to.class(*codes.lens.get((step >> (LEN - 6) & 63) as usize)?, step >> LEN);
            to.flush()?;
        }
        let end = to.end()?;
        let first = to.bytes.first_chunk_mut::<FIRST>()?;
        let numbers = [u16::try_from(plain.len() | flags).ok()?, u16::try_from(self.steps.len()).ok()?, sizes[0], sizes[1], sizes[2], sizes[3]];
        for (o, n) in first.chunks_exact_mut(2).zip(numbers) { o.copy_from_slice(&n.to_le_bytes()); }
        out.truncate(start.checked_add(end)?);
        if end < most { Some(()) } else { None }
    }
}

fn number(s: &[u8], at: usize) -> Option<usize> { Some(usize::from(u16::from_le_bytes(*s.get(at..)?.first_chunk::<2>()?))) }

/// The lengths of all codes, and where the streams begin.
fn read_head(s: &[u8], lengths: &mut [u8; ALL]) -> Option<usize> {
    let mut from = Bits::new(s, FIRST);
    let mut tiny = [0u8; HEADS];
    from.fill();
    for l in &mut tiny { *l = from.peek(3) as u8; from.skip(3); }
    let mut starts = starts(&tiny, TINY)?;
    let mut table = [0u16; 1 << TINY];
    for (i, l) in tiny.iter().enumerate().filter(|(_, l)| **l > 0) {
        let start = starts.get_mut(usize::from(*l))?;
        let at = *start as usize;
        let end = at.checked_add(1 << (TINY.wrapping_sub(usize::from(*l)) & 7))?;
        table.get_mut(at..end)?.fill((i as u16) << 8 | u16::from(*l));
        *start = end as u32;
    }
    let mut at = 0usize;
    while at < ALL {
        from.fill();
        // Four times 7 bits and 7 more.
        for _ in 0..4 {
            let e = *table.get(from.peek(TINY))?;
            if e == 0 { return None; }
            from.skip(u32::from(e & 255));
            let symbol = (e >> 8) as u8;
            if symbol < 12 {
                *lengths.get_mut(at)? = symbol;
                at = at.wrapping_add(1);
            } else {
                let (bits, least) = if symbol == 12 { (3, 3) } else { (7, 11) };
                at = at.wrapping_add(from.peek(bits)).wrapping_add(least);
                from.skip(bits as u32);
            }
            if at >= ALL { break; }
        }
    }
    if at == ALL { Some(from.end()) } else { None }
}

/// One plain byte.
#[inline(always)]
fn byte(from: &mut Bits, table: &[u16; 1 << LONG]) -> u8 {
    let e = table.get(from.peek(LONG)).copied().unwrap_or(0);
    from.skip(u32::from(e & 15));
    (e >> 8) as u8
}

/// The plain bytes, from four streams at once. Each has a quarter, the last also what is left over.
fn plain_bytes(s: &[u8], at: usize, sizes: [usize; 4], table: &[u16; 1 << LONG], out: &mut [u8]) -> Option<usize> {
    let [i, j, k, l] = sizes;
    let (b, c) = (at.checked_add(i)?, at.checked_add(i)?.checked_add(j)?);
    let d = c.checked_add(k)?;
    let end = d.checked_add(l)?;
    let mut from = [Bits::new(s, at), Bits::new(s, b), Bits::new(s, c), Bits::new(s, d)];
    let quarter = out.len() / 4;
    let (o1, rest) = out.split_at_mut_checked(quarter)?;
    let (o2, rest) = rest.split_at_mut_checked(quarter)?;
    let (o3, o4) = rest.split_at_mut_checked(quarter)?;
    let (mut o1, mut o2, mut o3, mut o4) = (o1.chunks_exact_mut(5), o2.chunks_exact_mut(5), o3.chunks_exact_mut(5), o4.chunks_exact_mut(5));
    let [f1, f2, f3, f4] = &mut from;
    // The shorter ones first: `zip` then takes nothing from the last one that it doesn't use.
    for (((p1, p2), p3), p4) in (&mut o1).zip(&mut o2).zip(&mut o3).zip(&mut o4) {
        f1.fill(); f2.fill(); f3.fill(); f4.fill();
        for (((q1, q2), q3), q4) in p1.iter_mut().zip(p2).zip(p3).zip(p4) {
            *q1 = byte(f1, table); *q2 = byte(f2, table); *q3 = byte(f3, table); *q4 = byte(f4, table);
        }
    }
    f1.fill(); f2.fill(); f3.fill();
    for q in o1.into_remainder() { *q = byte(f1, table); }
    for q in o2.into_remainder() { *q = byte(f2, table); }
    for q in o3.into_remainder() { *q = byte(f3, table); }
    // The last one may be up to three longer.
    for five in &mut o4 { f4.fill(); for q in five { *q = byte(f4, table); } }
    f4.fill();
    for q in o4.into_remainder() { *q = byte(f4, table); }
    if f1.end() == b && f2.end() == c && f3.end() == d && f4.end() == end { Some(end) } else { None }
}

/// The value of the next class, and its bits.
#[inline(always)]
fn value(from: &mut Bits, table: &[u32; 1 << SHORT]) -> usize {
    let e = table.get(from.peek(SHORT)).copied().unwrap_or(0);
    let all = e & 31;
    let more = e >> 8 & 15;
    let low = (from.bits >> (64u32.wrapping_sub(all) & 63)) as usize & (1usize << more).wrapping_sub(1);
    from.skip(all);
    ((e >> 16) as usize).wrapping_add(low)
}

/// Copy `n` bytes to `to` from `back` bytes before it. They may reach into what they make.
#[inline(always)]
fn again(out: &mut [u8], to: usize, back: usize, n: usize) -> Option<()> {
    if n <= 32 && back >= 16 && let Some(part) = out.get_mut(to.checked_sub(back)?..to.checked_add(32)?) {
        let x = *part.first_chunk::<16>()?;
        *part.get_mut(back..)?.first_chunk_mut::<16>()? = x;
        if n > 16 {
            let y = *part.get(16..)?.first_chunk::<16>()?;
            *part.get_mut(back.wrapping_add(16)..)?.first_chunk_mut::<16>()? = y;
        }
        return Some(());
    }
    if n <= 24 && back >= 8 && crate::near(out, to, back).is_some() { return Some(()); }
    crate::again(out, to, back, n)
}

/// Copy `n` bytes that begin before the page.
#[inline(always)]
fn earlier(before: &[u8], out: &mut [u8], to: usize, back: usize, n: usize) -> Option<()> {
    let from = before.len().checked_sub(back.checked_sub(to)?)?;
    let some = n.min(before.len().wrapping_sub(from));
    if some <= 32 && let (Some(x), Some(y)) = (before.get(from..)?.first_chunk::<32>(), out.get_mut(to..)?.first_chunk_mut::<32>()) { *y = *x; }
    else { out.get_mut(to..to.checked_add(some)?)?.copy_from_slice(before.get(from..from.checked_add(some)?)?); }
    if some == n { return Some(()); }
    again(out, to.checked_add(some)?, back, n.wrapping_sub(some))
}

/// Fill `out` with what was packed as `s`, with the same model. None if `s` doesn't
/// say exactly so many bytes; `out` has anything then.
pub fn unpack(s: &[u8], model: Option<&Model>, out: &mut [u8]) -> Option<()> {
    if out.len() > MOST { return None; }
    let (first, steps) = (number(s, 0)?, number(s, 2)?);
    let many = first & 0x3fff;
    let sizes = [number(s, 4)?, number(s, 6)?, number(s, 8)?, number(s, 10)?];
    let model = if first & WITH != 0 { Some(model?) } else { None };
    let before = model.map_or(&[] as &[u8], |m| &m.before);
    if first & SHARED != 0 { return streams(s, FIRST, many, steps, sizes, &model?.tables, before, out); }
    let mut lengths = [0u8; ALL];
    let at = read_head(s, &mut lengths)?;
    let mut tables = Tables::empty();
    tables.fill(&lengths, sizes != [0; 4])?;
    streams(s, at, many, steps, sizes, &tables, before, out)
}

/// The page from the streams that begin at `at`.
fn streams(s: &[u8], at: usize, many: usize, steps: usize, sizes: [usize; 4], tables: &Tables, before: &[u8], out: &mut [u8]) -> Option<()> {
    let mut room = [0u8; MOST];
    let (plain, begin) = if sizes == [0; 4] {
        let end = at.checked_add(many)?;
        (s.get(at..end)?, end)
    } else {
        let end = plain_bytes(s, at, sizes, &tables.bytes, room.get_mut(..many)?)?;
        (room.get(..many)?, end)
    };
    let mut from = Bits::new(s, begin);
    let (mut at, mut to) = (0usize, 0usize);
    let mut last = (1usize, 0usize, 0usize);
    for _ in 0..steps {
        from.fill();
        let run = value(&mut from, &tables.runs);
        let back = value(&mut from, &tables.backs);
        let len = value(&mut from, &tables.lens).wrapping_add(LEAST);
        crate::copy(out, to, plain, at, run)?;
        at = at.wrapping_add(run);
        to = to.wrapping_add(run);
        let (a, b, c) = last;
        let back = match back {
            0 => a,
            1 => { last = (b, a, c); b }
            2 => { last = (c, a, b); c }
            _ => { let back = back.wrapping_sub(3); last = (back, a, b); back }
        };
        if to.checked_add(len)? > out.len() { return None; }
        if back > to { earlier(before, out, to, back, len)?; } else { again(out, to, back, len)?; }
        to = to.wrapping_add(len);
    }
    let rest = plain.get(at..)?;
    let end = out.get_mut(to..)?;
    if end.len() != rest.len() { return None; }
    end.copy_from_slice(rest);
    if from.end() == s.len() { Some(()) } else { None }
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
    }

    const KINDS: usize = 9;

    /// Pages of rows with words that all of them have, more than fit into one page.
    fn shared(dice: &mut Dice) -> Vec<u8> {
        let mut same = Dice(77);
        let words: Vec<Vec<u8>> = (0..600).map(|_| (0..8 + same.roll(20)).map(|_| b'a' + same.roll(26) as u8).collect()).collect();
        let mut p = Vec::new();
        while p.len() < MOST { p.extend_from_slice(&words[dice.roll(600)]); p.extend_from_slice(&[dice.roll(256) as u8, 0, 1]); }
        p.truncate(MOST);
        p
    }

    /// Pages of several kinds: zeros, one byte, anything at all, few different
    /// bytes, rows with numbers and words, entries that go up, long repetitions
    /// with some noise, a filled end, and what repeats at a short distance.
    fn page(dice: &mut Dice, kind: usize, n: usize) -> Vec<u8> {
        const WORDS: [&[u8]; 6] = [b"Brighton Road", b"paid", b"open, not sent", b"2024-11-", b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", b"x"];
        let mut p: Vec<u8> = Vec::new();
        match kind {
            0 => p = vec![0; n],
            1 => p = vec![dice.roll(256) as u8; n],
            2 => p = (0..n).map(|_| dice.roll(256) as u8).collect(),
            3 => p = (0..n).map(|_| [7, 7, 7, 9, 200, 31][dice.roll(6)]).collect(),
            4 => while p.len() < n {
                p.extend_from_slice(&(dice.roll(100_000) as u32).to_le_bytes());
                for _ in 0..3 { p.extend_from_slice(WORDS[dice.roll(6)]); }
            },
            5 => { let from = dice.roll(1 << 20); for i in 0..n / 15 + 1 { p.extend_from_slice(&((from + i) as u64).to_be_bytes()); p.extend_from_slice(&[0, 1, 0, 0, (i >> 4) as u8, i as u8 & 15, 0]); } }
            6 => { let row: Vec<u8> = (0..1 + dice.roll(300)).map(|_| dice.roll(256) as u8).collect(); p = (0..n).map(|i| if dice.roll(40) == 0 { dice.roll(256) as u8 } else { row[i % row.len()] }).collect(); }
            7 => { p = vec![0; n]; let from = dice.roll(n); for b in &mut p[from..] { *b = b'a' + dice.roll(20) as u8; } }
            _ => { let d = 1 + dice.roll(20); for i in 0..n { let b = if i < d || dice.roll(100) == 0 { dice.roll(256) as u8 } else { p[i - d] }; p.push(b); } }
        }
        p.truncate(n);
        p
    }

    fn model(dice: &mut Dice, kind: usize) -> Model {
        let pages: Vec<Vec<u8>> = (0..12).map(|_| page(dice, kind, MOST)).collect();
        let pages: Vec<&[u8]> = pages.iter().map(|p| p.as_slice()).collect();
        Model::from(&pages).unwrap()
    }

    /// How many bytes it took.
    fn comes_back(s: &[u8], model: Option<&Model>) -> usize {
        let mut out = vec![1, 2, 3];
        assert!(pack(s, model, 2 * MOST, &mut out) && out[..3] == [1, 2, 3], "{} bytes", s.len());
        let mut back = vec![9u8; s.len()];
        assert!(unpack(&out[3..], model, &mut back).is_some() && back == s, "{} bytes", s.len());
        // One byte more or less is another page.
        assert!(unpack(&out[3..], model, &mut vec![0; s.len() + 1]).is_none());
        if !s.is_empty() { assert!(unpack(&out[3..], model, &mut vec![0; s.len() - 1]).is_none()); }
        // `most` is what it says.
        let size = out.len() - 3;
        let mut less = vec![5u8];
        assert!(!pack(s, model, size, &mut less) && less == [5]);
        size
    }

    #[test]
    fn pages_come_back() {
        let mut dice = Dice(1);
        for kind in 0..KINDS {
            let own = model(&mut dice, kind);
            let other = model(&mut dice, (kind + 4) % KINDS);
            let (mut alone, mut with) = (0, 0);
            for _ in 0..60 {
                let p = page(&mut dice, kind, MOST);
                alone += comes_back(&p, None);
                with += comes_back(&p, Some(&own));
                comes_back(&p, Some(&other));
            }
            // Bytes without any order take some more than they are, and never much.
            assert!(alone < 60 * (MOST + 40) && with < 60 * (MOST + 40), "{}: {} {}", kind, alone, with);
            if matches!(kind, 0 | 1) { assert!(alone < 60 * 40); }
            if matches!(kind, 4 | 5) { assert!(alone < 60 * MOST / 3 && (kind == 5 || with < alone), "{}: {} {}", kind, alone, with); }
        }
    }

    #[test]
    fn all_lengths_come_back() {
        let mut dice = Dice(2);
        let own = model(&mut dice, 4);
        for n in (0..70).chain([255, 256, 257, 4095, MOST - 1]) {
            for kind in 0..KINDS {
                let s = page(&mut dice, kind, n);
                comes_back(&s, None);
                comes_back(&s, Some(&own));
            }
        }
        assert!(!pack(&[0; MOST + 1], None, 2 * MOST, &mut Vec::new()));
        assert!(unpack(&[0; 40], None, &mut [0; MOST + 1]).is_none());
    }

    /// A page out of the model's own is a repetition that begins before it, and one
    /// that goes on in the page.
    #[test]
    fn what_is_before_comes_again() {
        let mut dice = Dice(3);
        let pages: Vec<Vec<u8>> = (0..5).map(|_| page(&mut dice, 2, MOST)).collect();
        let slices: Vec<&[u8]> = pages.iter().map(|p| p.as_slice()).collect();
        let own = Model::from(&slices).unwrap();
        for at in [0, 1, 100, MOST - 20, MOST - 1] {
            let mut p = pages[1][at..].to_vec();
            for i in 0..at { p.push(p[i]); }
            assert!(comes_back(&p, Some(&own)) < 80);
            assert!(comes_back(&pages[0], Some(&own)) < 80);
        }
        // Of these none has anything of another, and of rows with the same words all have.
        assert!(Model::new(&slices).is_none());
        let rows: Vec<Vec<u8>> = (0..12).map(|_| shared(&mut dice)).collect();
        let rows: Vec<&[u8]> = rows.iter().map(|p| p.as_slice()).collect();
        assert!(Model::new(&rows).is_some());
        assert!(Model::new(&slices[..2]).is_none() && Model::new(&[]).is_none());
        assert!(Model::new(&[&pages[0], &pages[1], &pages[2][1..]]).is_none());
    }

    /// Only what can't be packed is hopeless, and all that is about random.
    #[test]
    fn hopeless_pages() {
        let mut dice = Dice(5);
        for i in 0..2000 {
            let kind = i % KINDS;
            let p = page(&mut dice, kind, MOST);
            let no = hopeless(&p);
            if kind == 2 { assert!(no); }
            if no { assert!(!pack(&p, None, MOST / 16 * 15, &mut Vec::new()), "{}", kind); }
            // What comes twice isn't, nor is what is a tenth of zeros.
            let mut p = page(&mut dice, 2, MOST);
            let back = 200 + dice.roll(MOST / 2 - 200);
            for i in back..MOST { p[i] = p[i - back]; }
            assert!(!hopeless(&p), "{}", back);
            let mut p = page(&mut dice, 2, MOST);
            for b in p.iter_mut().take(MOST / 10) { *b = 0; }
            assert!(!hopeless(&p));
        }
        assert!(!hopeless(&page(&mut dice, 2, MOST - 1)) && !hopeless(&[]));
    }

    /// Whatever the bytes are, there is an answer and no harm.
    #[test]
    fn damaged_bytes_do_no_harm() {
        let mut dice = Dice(4);
        let models: Vec<Model> = [4, 5, 2].iter().map(|k| model(&mut dice, *k)).collect();
        let mut back = [0u8; MOST];
        assert!(unpack(&[], None, &mut back).is_none() && unpack(&[], Some(&models[0]), &mut back).is_none());
        for i in 0..900 {
            let own = models.get(i % 4);
            let p = page(&mut dice, i % KINDS, MOST);
            let mut out = Vec::new();
            assert!(pack(&p, own, 2 * MOST, &mut out));
            // Without its model there is nothing to say.
            if own.is_some() { assert!(unpack(&out, None, &mut back).is_none()); }
            let _ = unpack(&out, models.get(dice.roll(3)), &mut back);
            assert!(unpack(&out[..dice.roll(out.len())], own, &mut back).is_none());
            for turn in 0..30 {
                let mut bad = out.clone();
                // The head has most of what can go wrong.
                let within = if turn % 2 == 0 { bad.len() } else { bad.len().min(60) };
                for _ in 0..1 + dice.roll(3) { let at = dice.roll(within); bad[at] ^= 1 << dice.roll(8); }
                let _ = unpack(&bad, own, &mut back);
                bad.push(dice.roll(256) as u8);
                let _ = unpack(&bad, own, &mut back);
            }
        }
        for _ in 0..50_000 {
            let mut bytes: Vec<u8> = (0..dice.roll(120)).map(|_| dice.roll(256) as u8).collect();
            if dice.roll(2) == 0 { for b in bytes.iter_mut().take(12).skip(1).step_by(2) { *b &= 0xc0; } }
            let _ = unpack(&bytes, models.get(dice.roll(4)), &mut back);
        }
    }
}
