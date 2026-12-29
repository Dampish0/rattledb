//! One column of many neighbouring rows in as few bytes for each as the
//! values need: whole and decimal numbers as their distance from the least
//! one, texts as places in a list of the different ones.
//!
//! What a whole block comes to is counted once, when it is packed: its least
//! and greatest number, their sum, and how many there are. For texts it is
//! how many rows have each of them, if they are few. A query that wants just
//! that doesn't look at the rows.
//!
//! Most queries look at a few thousand rows at a time and drop most of them
//! after a test. The tests here run on the narrow numbers, many of which fit
//! into one register, and the least and greatest number of each block often
//! answer for all of its rows. What is still needed then becomes a
//! [`Column`], for all rows or for some.
use super::{Bits, Column, Data, Seed, Slots, Words, ABSENT};
use std::simd::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use types::Type;

/// So many different texts are no reason to look how many rows there are.
const SOME: usize = 64;
/// So many rows tell whether it is with them as with those before, which had
/// too many different texts.
const FIRST: usize = 512;
/// A list of texts gets no longer than this many times the texts of the rows
/// that it is made longer for, so that lists that few rows share stay short.
const ROOM: usize = 2;
/// Up to this many numbers are compared one by one.
const FEW: usize = 4;
/// Numbers this near to each other are looked up among bits.
const NEAR: u64 = 1 << 16;
/// How many rows have each text is counted if there are at least so many rows
/// for each of the texts, so that the counts take less than the rows do.
const OFTEN: usize = 4;

/// What lists of texts have in common of which one is the beginning of the
/// other, and how long the longest of them is. Only that one can be made
/// longer in the same line, or two could have different texts at one place.
pub type Line = Arc<AtomicUsize>;

/// Different texts, for the rows of many blocks. It never changes, but there
/// can be a longer one with the same beginning.
#[derive(Clone, Debug, Default)]
pub struct Dictionary {
    line: Line,
    words: Words,
}

impl PartialEq for Dictionary {
    fn eq(&self, other: &Dictionary) -> bool { self.words == other.words }
}

impl Dictionary {
    pub fn words(&self) -> &Words { &self.words }

    /// Tells lists apart in which a place can mean different texts.
    pub fn line(&self) -> &Line { &self.line }

    /// About how many bytes it takes.
    pub fn weight(&self) -> usize {
        self.words.bytes.len().saturating_add(self.words.ends.len().saturating_mul(8)).saturating_add(std::mem::size_of::<Dictionary>())
    }

    /// Its texts as bytes, for [`Dictionary::read`].
    pub fn write(&self) -> Vec<u8> {
        let words = &self.words;
        let mut out = Vec::with_capacity(words.ends.len().saturating_mul(8).saturating_add(words.bytes.len()).saturating_add(8));
        out.extend_from_slice(&(words.ends.len() as u64).to_le_bytes());
        for end in &words.ends { out.extend_from_slice(&(*end as u64).to_le_bytes()); }
        out.extend_from_slice(&words.bytes);
        out
    }

    /// The list of `line` that `write` wrote. None if these bytes are none.
    pub fn read(line: &Line, from: &[u8]) -> Option<Dictionary> {
        let (count,rest) = from.split_first_chunk::<8>()?;
        let (ends,bytes) = rest.split_at_checked(usize::try_from(u64::from_le_bytes(*count)).ok()?.checked_mul(8)?)?;
        let mut words = Words { ends: ends.as_chunks::<8>().0.iter().map(|e| u64::from_le_bytes(*e) as usize).collect(),bytes: bytes.to_vec(),..Words::default() };
        words.ends.shrink_to_fit();
        if !words.ends.is_sorted() || words.ends.last().copied().unwrap_or(0) != bytes.len() { return None; }
        Some(Dictionary { line: line.clone(),words })
    }

    /// A list that has the texts `own`, which are all different, and where
    /// each of them is: `hint` if that has them all, or else a longer one, or
    /// one of its own if `hint` has too many others.
    fn with(hint: Option<&Arc<Dictionary>>, own: &Words) -> Option<(Arc<Dictionary>,Vec<u32>)> {
        let mut places = Vec::with_capacity(own.len());
        if let Some(hint) = hint {
            let mut known = Texts::default();
            for n in 0..hint.words.len() { known.place(hint.words.word(n)); }
            let mut longer = 0usize;
            for n in 0..own.len() {
                let word = own.word(n);
                let place = known.find(word);
                if place.is_none() { longer = longer.saturating_add(word.len()).saturating_add(8); }
                places.push(place);
            }
            if longer == 0 { return Some((hint.clone(),numbered(places.into_iter().flatten())?)); }
            let size = |w: &Words| w.bytes.len().saturating_add(w.ends.len().saturating_mul(8));
            if size(&hint.words).saturating_add(longer) <= size(own).saturating_mul(ROOM) {
                let mut words = hint.words.clone();
                let mut out = Vec::with_capacity(own.len());
                for (n,place) in places.into_iter().enumerate() {
                    out.push(match place { Some(p) => p, None => words.push(own.word(n)) });
                }
                // Another twig may have made it longer in the meantime, with other texts.
                let (had,has) = (hint.words.len(),words.len());
                let line = if hint.line.compare_exchange(had,has,Ordering::AcqRel,Ordering::Acquire).is_ok() { hint.line.clone() } else { Arc::new(AtomicUsize::new(has)) };
                return Some((Arc::new(Dictionary { line,words }),numbered(out.into_iter())?));
            }
        }
        let mut words = own.clone();
        words.places = Vec::new();
        Some((Arc::new(Dictionary { line: Arc::new(AtomicUsize::new(own.len())),words }),numbered(0..own.len())?))
    }
}

fn numbered(places: impl Iterator<Item=usize>) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    for p in places { out.push(u32::try_from(p).ok()?); }
    Some(out)
}

/// Texts that can be looked up.
#[derive(Default)]
struct Texts { seed: Seed, slots: Slots, words: Words }

impl Texts {
    fn find(&self, word: &[u8]) -> Option<usize> { self.held(self.seed.bytes(word),word) }

    fn held(&self, hash: u64, word: &[u8]) -> Option<usize> {
        let mut from = hash as usize;
        while let Some(n) = self.slots.next(hash,&mut from) { if self.words.word(n) == word { return Some(n); } }
        None
    }

    fn place(&mut self, word: &[u8]) -> usize {
        let hash = self.seed.bytes(word);
        if let Some(n) = self.held(hash,word) { return n; }
        self.slots.add(hash);
        self.words.push(word)
    }
}

/// Numbers of 17 to 24 bits: the first eight bits of each, and apart from them
/// the rest. A comparison mostly needs only the first ones, so that it reads
/// one byte for a row and not four.
#[derive(Clone, Debug)]
pub(crate) struct Split {
    high: Vec<u8>,
    low: Vec<u16>,
    /// How many bits are in `low`.
    shift: u32,
}

impl Split {
    /// The numbers of `all` less `from`, which are no more than `span`.
    fn of(all: &[i64], from: i64, span: u64) -> Split {
        let shift = 64u32.saturating_sub(span.leading_zeros()).saturating_sub(8);
        let rest = 1u64.wrapping_shl(shift).wrapping_sub(1);
        Split {
            high: all.iter().map(|x| (x.wrapping_sub(from) as u64).wrapping_shr(shift) as u8).collect(),
            low: all.iter().map(|x| (x.wrapping_sub(from) as u64 & rest) as u16).collect(),
            shift,
        }
    }

    pub(crate) fn len(&self) -> usize { self.high.len() }

    fn get(&self, n: usize) -> Option<u32> {
        Some(u32::from(*self.high.get(n)?).wrapping_shl(self.shift) | u32::from(*self.low.get(n)?))
    }

    /// Both parts of a number of the column.
    fn parts(&self, code: i64) -> (u8,u16) {
        let code = code as u64;
        (code.wrapping_shr(self.shift) as u8,(code & 1u64.wrapping_shl(self.shift).wrapping_sub(1)) as u16)
    }

    /// The numbers of some neighbouring rows.
    pub(crate) fn some(&self, from: usize, to: usize) -> Vec<u32> {
        let mut out = Vec::with_capacity(to.saturating_sub(from));
        let shift = self.shift;
        let (high,low) = (self.high.get(from..to).unwrap_or_default(),self.low.get(from..to).unwrap_or_default());
        out.extend(high.iter().zip(low).map(|(h,l)| u32::from(*h).wrapping_shl(shift) | u32::from(*l)));
        out
    }

    /// Writes the numbers of some rows, each moved up by `up` bits and with
    /// one of 16 numbers added in turn.
    pub(crate) fn lay(&self, from: usize, to: usize, up: u32, more: [u32; 16], out: &mut [u32]) {
        let (high,low) = (self.high.get(from..to).unwrap_or_default(),self.low.get(from..to).unwrap_or_default());
        let shift = self.shift.wrapping_add(up);
        for ((out,high),low) in out.chunks_mut(16).zip(high.chunks(16)).zip(low.chunks(16)) {
            for (((o,h),l),m) in out.iter_mut().zip(high).zip(low).zip(&more) {
                *o = (u32::from(*h).wrapping_shl(shift) | u32::from(*l).wrapping_shl(up)).wrapping_add(*m);
            }
        }
    }

    /// Keeps the rows `from` to before `to` whose number is one of `first` to `last`.
    fn between(&self, keep: &mut Bits, from: usize, to: usize, first: i64, last: i64) {
        let ((first,least),(last,most)) = (self.parts(first),self.parts(last));
        let full = 1u32.wrapping_shl(self.shift).wrapping_sub(1) as u16;
        let (start,span) = (Simd::splat(first),Simd::splat(last.wrapping_sub(first)));
        // The rows with these first bits need a look at the others.
        let (one,two) = (Simd::splat(if least != 0 { first } else { last }),Simd::splat(if most != full { last } else { first }));
        let sure = least == 0 && most == full;
        let (high,low) = (self.high.get(from..to).unwrap_or_default(),self.low.get(from..to).unwrap_or_default());
        for ((mask,high),low) in keep.masks().iter_mut().zip(high.chunks(64)).zip(low.chunks(64)) {
            if *mask == 0 { continue; }
            let x = Simd::<u8,64>::load_or(high,Simd::splat(0));
            *mask &= (x - start).simd_le(span).to_bitmask();
            if sure { continue; }
            let mut left = *mask & (x.simd_eq(one) | x.simd_eq(two)).to_bitmask();
            while left != 0 {
                let n = left.trailing_zeros() as usize;
                let bit = left & left.wrapping_neg();
                left ^= bit;
                let (Some(x),Some(y)) = (high.get(n),low.get(n)) else { break; };
                if *x == first && *y < least || *x == last && *y > most { *mask &= !bit; }
            }
        }
    }

    /// Keeps those whose number is one of `values`, or, if `not`, none of them.
    fn among(&self, keep: &mut Bits, from: usize, to: usize, values: [i64; FEW], not: bool) {
        let values = values.map(|v| self.parts(v));
        let (high,low) = (self.high.get(from..to).unwrap_or_default(),self.low.get(from..to).unwrap_or_default());
        for ((mask,high),low) in keep.masks().iter_mut().zip(high.chunks(64)).zip(low.chunks(64)) {
            if *mask == 0 { continue; }
            let mut found = 0u64;
            let x = Simd::<u8,64>::load_or(high,Simd::splat(0));
            for (first,rest) in values {
                let mut near = *mask & x.simd_eq(Simd::splat(first)).to_bitmask();
                while near != 0 {
                    let n = near.trailing_zeros();
                    let bit = near & near.wrapping_neg();
                    near ^= bit;
                    if low.get(n as usize) == Some(&rest) { found |= bit; }
                }
            }
            *mask &= if not { !found } else { found };
        }
    }
}

/// The numbers of the rows in the narrowest form that holds them.
#[derive(Clone, Debug)]
pub(crate) enum Codes {
    One(Vec<u8>),
    Two(Vec<u16>),
    /// Three bytes for each.
    Three(Split),
    Four(Vec<u32>),
    /// The numbers themselves.
    Eight(Vec<i64>),
    Float(Vec<f64>),
}

/// Appends the numbers as bytes, the lowest of each first.
macro_rules! put {
    ($out:expr, $values:expr, $size:literal) => {{
        let from = $out.len();
        $out.resize(from.saturating_add($values.len().saturating_mul($size)),0);
        for (o,x) in $out.get_mut(from..).unwrap_or_default().as_chunks_mut::<$size>().0.iter_mut().zip($values) { *o = x.to_le_bytes(); }
    }};
}

/// Takes the first `$rows` numbers of what `put` wrote.
macro_rules! get {
    ($from:ident, $rows:expr, $ty:ty, $size:literal) => {{
        let (these,rest) = $from.split_at_checked($rows.checked_mul($size)?)?;
        $from = rest;
        let these: Vec<$ty> = these.as_chunks::<$size>().0.iter().map(|x| <$ty>::from_le_bytes(*x)).collect();
        these
    }};
}

/// The values of one column in many rows.
#[derive(Clone, Debug)]
pub struct Packed {
    /// As in [`Column`].
    ty: Type,
    scale: u32,
    /// The least number and the greatest. The first is more than the second
    /// if there is none.
    low: i64,
    high: i64,
    pub(crate) codes: Codes,
    /// What the codes of texts mean.
    words: Option<Arc<Dictionary>>,
    gaps: Vec<u8>,
    absent: bool,
    /// What the numbers of each block come to. Empty if they aren't numbers.
    zones: Vec<Zone>,
    /// How many rows have each text of the list, as far as it went then.
    /// Empty if nobody counted.
    often: Vec<u16>,
    /// How many rows have a value.
    there: usize,
}

/// What the numbers of one block come to.
#[derive(Clone, Copy, Debug)]
struct Zone {
    /// Its first row.
    from: usize,
    /// The least and the greatest that is there.
    low: i64,
    high: i64,
    sum: i128,
    count: i64,
}

impl Zone {
    fn of(from: usize, values: &[i64], gaps: &[u8]) -> Zone {
        let mut z = Zone { from,low: i64::MAX,high: i64::MIN,sum: 0,count: 0 };
        if gaps.is_empty() {
            for x in values { z.low = z.low.min(*x); z.high = z.high.max(*x); }
            for x in values { z.sum = z.sum.wrapping_add(i128::from(*x)); }
            z.count = i64::try_from(values.len()).unwrap_or(i64::MAX);
        } else {
            for (x,g) in values.iter().zip(gaps) {
                if *g != 0 { continue; }
                z.low = z.low.min(*x);
                z.high = z.high.max(*x);
                // Not even all rows there can be make it overflow.
                z.sum = z.sum.wrapping_add(i128::from(*x));
                z.count = z.count.wrapping_add(1);
            }
        }
        z
    }
}

impl Packed {
    /// The columns behind one another. `edges` has the first row of each
    /// block, and `hint` a list that may have the texts; it gets the one that
    /// does. None if the columns don't fit together, or if nearly every row
    /// has a text of its own.
    pub fn of(parts: &[Arc<Column>], edges: &[usize], hint: &mut Option<Arc<Dictionary>>) -> Option<Packed> { Packed::after(parts,edges,hint,0) }

    /// `of`, after `refused` other rows of the column had too many different
    /// texts. If the first of these have all different ones as well, no more are
    /// looked at. But only if these are no more rows than those: texts that
    /// come again after a while are too many for a few rows and not for more.
    pub fn after(parts: &[Arc<Column>], edges: &[usize], hint: &mut Option<Arc<Dictionary>>, refused: usize) -> Option<Packed> {
        let (ty,scale) = parts.iter().find(|c| c.ty != Type::Unknown).map_or((Type::Unknown,0),|c| (c.ty,c.scale));
        let mut rows = 0usize;
        for c in parts {
            rows = rows.saturating_add(c.len());
            if matches!(c.data,Data::Loose(..)) || c.ty != Type::Unknown && (c.ty != ty || c.scale != scale) { return None; }
        }
        let mut gaps = Vec::new();
        if parts.iter().any(|c| c.has_gaps()) {
            gaps.reserve(rows);
            for c in parts {
                if c.has_gaps() { gaps.extend_from_slice(&c.gaps); } else { gaps.resize(gaps.len().saturating_add(c.len()),0); }
            }
        }
        let absent = parts.iter().any(|c| c.absent);
        let mut made = Packed { ty,scale,low: i64::MAX,high: i64::MIN,codes: Codes::One(Vec::new()),words: None,gaps,absent,zones: Vec::new(),often: Vec::new(),there: 0 };
        made.there = rows.saturating_sub(made.gaps.iter().filter(|g| **g != 0).count());
        match ty {
            Type::Float8 => {
                let mut all = Vec::with_capacity(rows);
                for c in parts {
                    match &c.data { Data::Float(v) => all.extend_from_slice(v), _ => all.resize(all.len().saturating_add(c.len()),0.0) }
                }
                made.codes = Codes::Float(all);
            }
            Type::Text | Type::Bpchar => made.spell(parts,rows,hint,refused)?,
            _ => {
                let mut all: Vec<i64> = Vec::with_capacity(rows);
                for c in parts { all.extend_from_slice(c.whole()?); }
                for (n,from) in edges.iter().enumerate() {
                    let to = edges.get(n.saturating_add(1)).copied().unwrap_or(rows);
                    let one = Zone::of(*from,all.get(*from..to)?,if made.gaps.is_empty() { &[] } else { made.gaps.get(*from..to)? });
                    made.low = made.low.min(one.low);
                    made.high = made.high.max(one.high);
                    made.zones.push(one);
                }
                made.narrow(all);
            }
        }
        Some(made)
    }

    /// Takes the numbers, once `low` and `high` are known.
    fn narrow(&mut self, all: Vec<i64>) {
        let low = self.low;
        let span = if low > self.high { 0 } else { self.high.wrapping_sub(low) as u64 };
        if span > u64::from(u32::MAX) { self.codes = Codes::Eight(all); return; }
        // A row without a value has some number that nobody looks at, but not
        // one that is too long.
        self.codes = if span <= u64::from(u8::MAX) { Codes::One(all.iter().map(|x| x.wrapping_sub(low) as u8).collect()) }
            else if span <= u64::from(u16::MAX) { Codes::Two(all.iter().map(|x| x.wrapping_sub(low) as u16).collect()) }
            else if span < 1 << 24 { Codes::Three(Split::of(&all,low,span)) }
            else { Codes::Four(all.iter().map(|x| x.wrapping_sub(low) as u32).collect()) };
    }

    /// Takes texts.
    fn spell(&mut self, parts: &[Arc<Column>], rows: usize, hint: &mut Option<Arc<Dictionary>>, refused: usize) -> Option<()> {
        let mut own = Texts::default();
        let mut told = rows > refused || rows <= SOME;
        let mut places: Vec<usize> = Vec::with_capacity(rows);
        for c in parts {
            let Data::Words(words) = &c.data else { places.resize(places.len().saturating_add(c.len()),0); continue; };
            let mut each = vec![usize::MAX; words.len()];
            for (n,p) in words.places.iter().enumerate() {
                if !c.there(n) { places.push(0); continue; }
                let place = each.get_mut(*p as usize)?;
                if *place == usize::MAX { *place = own.place(words.word(*p as usize)); }
                places.push(*place);
            }
            if own.words.len() > SOME.max(rows / 2) { return None; }
            if !told && places.len() >= FIRST {
                if own.words.len() == places.len() { return None; }
                told = true;
            }
        }
        let (all,codes) = Dictionary::with(hint.as_ref(),&own.words)?;
        *hint = Some(all.clone());
        self.words = Some(all);
        let mut list = Vec::with_capacity(rows);
        for (n,p) in places.iter().enumerate() {
            let there = self.gaps.get(n).map_or(true,|g| *g == 0);
            list.push(if there { i64::from(*codes.get(*p)?) } else { 0 });
        }
        self.low = 0;
        self.high = list.iter().copied().max().unwrap_or(0);
        let texts = usize::try_from(self.high).unwrap_or(usize::MAX).saturating_add(1);
        if texts.saturating_mul(OFTEN) <= rows && rows <= usize::from(u16::MAX) {
            self.often.resize(texts,0);
            for (n,p) in list.iter().enumerate() {
                if self.gaps.get(n).map_or(false,|g| *g != 0) { continue; }
                if let Some(o) = self.often.get_mut(*p as usize) { *o = o.wrapping_add(1); }
            }
        }
        self.narrow(list);
        Some(())
    }

    /// What it says without its rows: the least number, the greatest, their
    /// sum, and how many there are. It has none of the rows, and of texts and
    /// floating-point numbers it says nothing that means anything.
    pub fn head(&self) -> Packed {
        let codes = match &self.codes {
            Codes::One(_) => Codes::One(Vec::new()),
            Codes::Two(_) => Codes::Two(Vec::new()),
            Codes::Three(s) => Codes::Three(Split { high: Vec::new(),low: Vec::new(),shift: s.shift }),
            Codes::Four(_) => Codes::Four(Vec::new()),
            Codes::Eight(_) => Codes::Eight(Vec::new()),
            Codes::Float(_) => Codes::Float(Vec::new()),
        };
        Packed { ty: self.ty,scale: self.scale,low: self.low,high: self.high,codes,words: None,gaps: Vec::new(),absent: self.absent,
            zones: self.zones.clone(),often: self.often.clone(),there: self.there }
    }

    /// Its rows as bytes, for `filled` of its head.
    pub fn write(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.weight());
        out.extend_from_slice(&(self.len() as u64).to_le_bytes());
        match &self.codes {
            Codes::One(v) => out.extend_from_slice(v),
            Codes::Two(v) => put!(out,v,2),
            Codes::Three(s) => { out.extend_from_slice(&s.high); put!(out,&s.low,2); }
            Codes::Four(v) => put!(out,v,4),
            Codes::Eight(v) => put!(out,v,8),
            Codes::Float(v) => put!(out,v,8),
        }
        out.extend_from_slice(&self.gaps);
        out
    }

    /// The column that this is the head of, from what `write` wrote of it, and
    /// the list of its texts. None if the bytes aren't that.
    pub fn filled(&self, words: Option<Arc<Dictionary>>, from: &[u8]) -> Option<Packed> {
        let (rows,mut from) = from.split_first_chunk::<8>()?;
        let rows = usize::try_from(u64::from_le_bytes(*rows)).ok()?;
        let codes = match &self.codes {
            Codes::One(_) => Codes::One(get!(from,rows,u8,1)),
            Codes::Two(_) => Codes::Two(get!(from,rows,u16,2)),
            Codes::Three(s) => Codes::Three(Split { high: get!(from,rows,u8,1),low: get!(from,rows,u16,2),shift: s.shift }),
            Codes::Four(_) => Codes::Four(get!(from,rows,u32,4)),
            Codes::Eight(_) => Codes::Eight(get!(from,rows,i64,8)),
            Codes::Float(_) => Codes::Float(get!(from,rows,f64,8)),
        };
        if !from.is_empty() && from.len() != rows { return None; }
        Some(Packed { codes,words,gaps: from.to_vec(),..self.head() })
    }

    pub fn len(&self) -> usize {
        match &self.codes { Codes::One(v) => v.len(), Codes::Two(v) => v.len(), Codes::Three(v) => v.len(), Codes::Four(v) => v.len(), Codes::Eight(v) => v.len(), Codes::Float(v) => v.len() }
    }

    pub fn is_empty(&self) -> bool { self.len() == 0 }

    /// The list that its texts are in.
    pub fn dictionary(&self) -> Option<&Arc<Dictionary>> { self.words.as_ref() }

    pub fn ty(&self) -> Type { self.ty }
    pub fn scale(&self) -> u32 { self.scale }
    /// What the rows without a value have instead of 0. Empty if all have one.
    pub(crate) fn holes(&self) -> &[u8] { &self.gaps }
    /// Whether rows can be older than the column.
    pub fn absent(&self) -> bool { self.absent }
    /// Whether it has numbers in units of its scale.
    pub fn numbers(&self) -> bool { self.words.is_none() && !matches!(self.codes,Codes::Float(_)) }
    /// Whether its blocks begin at these rows, or it has none to tell apart.
    pub fn divided(&self, edges: &[usize]) -> bool { self.zones.len() <= 1 || self.zones.iter().map(|z| z.from).eq(edges.iter().copied()) }

    /// The first row of each block. Only numbers have blocks.
    pub(crate) fn edges(&self) -> Vec<usize> { self.zones.iter().map(|z| z.from).collect() }

    /// How many rows have a value.
    pub fn there(&self) -> usize { self.there }
    /// The least number and the greatest. The first is more than the second if there is none.
    pub fn range(&self) -> (i64,i64) { (self.low,self.high) }

    /// The sum of all numbers, and how many they are.
    pub fn total(&self) -> (i128,i64) {
        let (mut sum,mut count) = (0i128,0i64);
        for z in &self.zones { sum = sum.wrapping_add(z.sum); count = count.wrapping_add(z.count); }
        (sum,count)
    }

    /// How many rows have each text of its list, if that was counted. No row
    /// has one behind these.
    pub fn often(&self) -> Option<&[u16]> { if self.often.is_empty() { None } else { Some(&self.often) } }

    /// About how many bytes it takes without the list of its texts.
    pub fn weight(&self) -> usize {
        let each = match &self.codes { Codes::One(_) => 1, Codes::Two(_) => 2, Codes::Three(_) => 3, Codes::Four(_) => 4, _ => 8 };
        self.len().saturating_mul(each).saturating_add(self.gaps.len()).saturating_add(self.zones.len().saturating_mul(std::mem::size_of::<Zone>()))
            .saturating_add(self.often.len().saturating_mul(2))
            .saturating_add(std::mem::size_of::<Packed>())
    }
}

/// Some neighbouring rows of a [`Packed`] column, all in one block.
#[derive(Clone, Debug)]
pub struct Slice {
    pub(crate) all: Arc<Packed>,
    pub(crate) from: usize,
    pub(crate) to: usize,
    /// No number of these rows is less than the first or more than the second.
    zone: Option<(i64,i64)>,
    /// What the numbers come to, if these are all rows of the block.
    total: Option<(i128,i64)>,
}

/// Runs `$do` with `$v` as the codes of the rows if they are narrow
/// numbers, and `$other` if not.
macro_rules! narrow {
    ($slice:expr, $v:ident => $do:expr, $other:expr) => {
        match &$slice.all.codes {
            Codes::One(all) => { let $v = all.get($slice.from..$slice.to).unwrap_or_default(); $do }
            Codes::Two(all) => { let $v = all.get($slice.from..$slice.to).unwrap_or_default(); $do }
            Codes::Three(all) => { let all = all.some($slice.from,$slice.to); let $v = all.as_slice(); $do }
            Codes::Four(all) => { let $v = all.get($slice.from..$slice.to).unwrap_or_default(); $do }
            _ => $other,
        }
    };
}

/// The first values of an array, with zeros for those that aren't there. The
/// loops over many rows leave their ends to it.
fn padded<T: Copy + Default, const N: usize>(values: &[T]) -> [T; N] {
    let mut out = [T::default(); N];
    for (o,v) in out.iter_mut().zip(values) { *o = *v; }
    out
}

/// Compares 64 values at a time, `$lanes` side by side, and keeps the rows
/// for which that says so.
macro_rules! lanes {
    ($keep:expr, $values:expr, $ty:ty, $lanes:literal, $x:ident => $passes:expr) => {
        let mut rest = $values;
        for mask in $keep.masks().iter_mut() {
            if rest.is_empty() { break; }
            let padding;
            let some = match rest.split_first_chunk::<64>() {
                Some((some,more)) => { rest = more; some }
                None => { padding = padded::<$ty,64>(rest); rest = &[]; &padding }
            };
            if *mask == 0 { continue; }
            let (mut found,mut at,mut part) = (0u64,0u32,some.as_slice());
            while let Some((x,more)) = part.split_first_chunk::<$lanes>() {
                let $x = Simd::from_array(*x);
                found |= ($passes).to_bitmask().wrapping_shl(at);
                at = at.wrapping_add($lanes);
                part = more;
            }
            *mask &= found;
        }
    };
}

/// The same for tests that take one value at a time.
macro_rules! singly {
    ($keep:expr, $values:expr, $x:ident => $passes:expr) => {
        for (mask,some) in $keep.masks().iter_mut().zip($values.chunks(64)) {
            if *mask == 0 { continue; }
            let mut found = 0u64;
            for (n,$x) in some.iter().enumerate() { found |= u64::from($passes).wrapping_shl(n as u32); }
            *mask &= found;
        }
    };
}

impl Slice {
    /// The rows `from` to before `to`, which are in this block.
    pub fn new(all: &Arc<Packed>, from: usize, to: usize, block: usize) -> Slice {
        let to = to.min(all.len());
        let zone = all.zones.get(block);
        let end = all.zones.get(block.saturating_add(1)).map_or(all.len(),|z| z.from);
        let total = zone.filter(|z| z.from == from && end == to).map(|z| (z.sum,z.count));
        Slice { all: all.clone(),from: from.min(to),to,zone: zone.map(|z| (z.low,z.high)),total }
    }

    pub fn len(&self) -> usize { self.to.saturating_sub(self.from) }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
    pub fn ty(&self) -> Type { self.all.ty }
    pub fn scale(&self) -> u32 { self.all.scale }
    /// Whether rows can be older than the column.
    pub fn absent(&self) -> bool { self.all.absent }
    pub fn dictionary(&self) -> Option<&Arc<Dictionary>> { self.all.words.as_ref() }
    /// Whether it has numbers in units of its scale.
    pub fn numbers(&self) -> bool { self.all.words.is_none() && !matches!(self.all.codes,Codes::Float(_)) }

    /// The sum of its numbers and how many they are, and the least and the
    /// greatest if there is one. None if somebody would have to add them up.
    pub fn total(&self) -> Option<(i128,i64,i64,i64)> {
        let ((sum,count),(low,high)) = (self.total?,self.zone?);
        Some((sum,count,low,high))
    }

    /// No number of the whole column is less than the first or more than the
    /// second. The codes count from the first.
    pub fn range(&self) -> (i64,i64) { (self.all.low,self.all.high) }
    /// The same, but closer if it is known for the block that the rows are in.
    pub fn bounds(&self) -> (i64,i64) { self.zone.unwrap_or(self.range()) }

    pub(crate) fn gaps(&self) -> &[u8] { self.all.gaps.get(self.from..self.to).unwrap_or_default() }

    /// Whether some row has no value.
    pub fn has_gaps(&self) -> bool { self.gaps().iter().any(|g| *g != 0) }

    /// All rows as a column.
    pub fn column(&self) -> Column {
        let gaps = if self.has_gaps() { self.gaps().to_vec() } else { Vec::new() };
        let data = match (&self.all.codes,&self.all.words) {
            (Codes::Float(v),_) => Data::Float(v.get(self.from..self.to).unwrap_or_default().to_vec()),
            (_,Some(words)) => {
                let places = narrow!(self,v => v.iter().map(|c| u32::from(*c)).collect(),Vec::new());
                Data::Words(Words { places,shared: Some(words.clone()),..Words::default() })
            }
            (Codes::Eight(v),_) => Data::Whole(v.get(self.from..self.to).unwrap_or_default().to_vec()),
            _ => {
                let low = self.all.low;
                Data::Whole(narrow!(self,v => v.iter().map(|c| low.wrapping_add(i64::from(*c))).collect(),Vec::new()))
            }
        };
        self.finished(data,gaps)
    }

    /// The code of row `n`, or its number if that is what is kept.
    pub(crate) fn code(&self, n: usize) -> Option<i64> {
        let at = self.from.checked_add(n).filter(|at| *at < self.to)?;
        match &self.all.codes {
            Codes::One(v) => v.get(at).map(|c| i64::from(*c)),
            Codes::Two(v) => v.get(at).map(|c| i64::from(*c)),
            Codes::Three(v) => v.get(at).map(i64::from),
            Codes::Four(v) => v.get(at).map(|c| i64::from(*c)),
            Codes::Eight(v) => v.get(at).copied(),
            Codes::Float(_) => None,
        }
    }

    /// The value of one row, as [`Column::value_at`] has it.
    pub fn value_at(&self, n: usize) -> Option<types::Value> {
        if self.gaps().get(n).map_or(false,|g| *g != 0) || self.all.ty == Type::Unknown { return Some(types::Value::Null); }
        if let Codes::Float(v) = &self.all.codes { return Some(types::Value::Float8(*v.get(self.from..self.to)?.get(n)?)); }
        if let Some(words) = &self.all.words {
            let word = String::from_utf8(words.words.word(usize::try_from(self.code(n)?).ok()?).to_vec()).ok()?;
            return Some(types::Value::Text(word));
        }
        let number = match &self.all.codes {
            Codes::Eight(_) => self.code(n)?,
            _ => self.all.low.wrapping_add(self.code(n)?),
        };
        super::value(self.all.ty,self.all.scale,number)
    }

    /// The rows with these numbers as a column.
    pub fn picked(&self, rows: &[u32]) -> Column {
        let mut gaps = Vec::new();
        if self.has_gaps() {
            let all = self.gaps();
            for n in rows { gaps.push(all.get(*n as usize).copied().unwrap_or(0)); }
        }
        let data = match (&self.all.codes,&self.all.words) {
            (Codes::Float(v),_) => {
                let v = v.get(self.from..self.to).unwrap_or_default();
                Data::Float(rows.iter().map(|n| v.get(*n as usize).copied().unwrap_or(0.0)).collect())
            }
            (_,Some(words)) => {
                let places = narrow!(self,v => rows.iter().map(|n| v.get(*n as usize).map_or(0,|c| u32::from(*c))).collect(),Vec::new());
                Data::Words(Words { places,shared: Some(words.clone()),..Words::default() })
            }
            (Codes::Eight(v),_) => {
                let v = v.get(self.from..self.to).unwrap_or_default();
                Data::Whole(rows.iter().map(|n| v.get(*n as usize).copied().unwrap_or(0)).collect())
            }
            _ => {
                let low = self.all.low;
                Data::Whole(narrow!(self,v => rows.iter().map(|n| v.get(*n as usize).map_or(0,|c| low.wrapping_add(i64::from(*c)))).collect(),Vec::new()))
            }
        };
        self.finished(data,gaps)
    }

    fn finished(&self, data: Data, gaps: Vec<u8>) -> Column {
        let mut data = data;
        // Sums rely on it.
        if let Data::Whole(v) = &mut data { for (x,g) in v.iter_mut().zip(&gaps) { if *g != 0 { *x = 0; } } }
        let absent = self.all.absent && gaps.iter().any(|g| *g == ABSENT);
        Column { ty: self.all.ty,scale: self.all.scale,data,gaps,absent }
    }

    /// [`Slice::column`] with a list of only the texts that these rows have.
    pub fn apart(&self) -> Column {
        let mut made = self.column();
        let missing = std::mem::take(&mut made.gaps);
        if let Data::Words(words) = &mut made.data {
            let mut own = Words::default();
            // Few rows and maybe many texts, so each is looked for.
            let mut known: Vec<(u32,u32)> = Vec::new();
            for (n,p) in words.places.iter_mut().enumerate() {
                if missing.get(n).map_or(false,|g| *g != 0) { *p = 0; continue; }
                match known.binary_search_by(|k| k.0.cmp(p)) {
                    Ok(at) => *p = known.get(at).map_or(0,|k| k.1),
                    Err(at) => {
                        let place = u32::try_from(own.push(words.shared.as_ref().map_or(&[][..],|d| d.words.word(*p as usize)))).unwrap_or(u32::MAX);
                        known.insert(at.min(known.len()),(*p,place));
                        *p = place;
                    }
                }
            }
            own.places = std::mem::take(&mut words.places);
            *words = own;
        }
        made.gaps = missing;
        made
    }

    /// Keeps only rows that have a value, or, if `without`, that have none.
    pub fn keep_there(&self, keep: &mut Bits, without: bool) {
        let gaps = self.gaps();
        if gaps.is_empty() {
            if without { keep.clear(); }
            return;
        }
        let zero = Simd::splat(0u8);
        if without { lanes!(keep,gaps,u8,16,x => x.simd_ne(zero)); } else { lanes!(keep,gaps,u8,16,x => x.simd_eq(zero)); }
    }

    /// Keeps only rows whose number is one of `low` to `high`.
    pub fn keep_between(&self, keep: &mut Bits, low: i64, high: i64) {
        let (least,most) = self.zone.unwrap_or((self.all.low,self.all.high));
        if low > high || low > most || high < least { keep.clear(); return; }
        if low > least || high < most {
            // Both are among the column's numbers now, so that the codes hold them.
            let (low,high) = (low.max(self.all.low),high.min(self.all.high));
            let (first,span) = (low.wrapping_sub(self.all.low),high.wrapping_sub(low) as u64);
            // A code below the first becomes a very large one.
            match &self.all.codes {
                Codes::One(v) => {
                    let (first,span) = (Simd::splat(first as u8),Simd::splat(span as u8));
                    lanes!(keep,v.get(self.from..self.to).unwrap_or_default(),u8,16,x => (x - first).simd_le(span));
                }
                Codes::Two(v) => {
                    let (first,span) = (Simd::splat(first as u16),Simd::splat(span as u16));
                    lanes!(keep,v.get(self.from..self.to).unwrap_or_default(),u16,16,x => (x - first).simd_le(span));
                }
                Codes::Three(v) => v.between(keep,self.from,self.to,first,high.wrapping_sub(self.all.low)),
                Codes::Four(v) => {
                    let (first,span) = (Simd::splat(first as u32),Simd::splat(span as u32));
                    lanes!(keep,v.get(self.from..self.to).unwrap_or_default(),u32,8,x => (x - first).simd_le(span));
                }
                Codes::Eight(v) => singly!(keep,v.get(self.from..self.to).unwrap_or_default(),x => x.wrapping_sub(low) as u64 <= span),
                Codes::Float(_) => {}
            }
        }
        self.keep_there(keep,false);
    }

    /// Keeps only rows whose number is another one.
    pub fn keep_but(&self, keep: &mut Bits, value: i64) { self.keep_among(keep,&[value],true); }

    /// Keeps only rows whose number is one of `values`, which are in order,
    /// or, if `not`, isn't.
    pub fn keep_among(&self, keep: &mut Bits, values: &[i64], not: bool) {
        let (least,most) = self.zone.unwrap_or((self.all.low,self.all.high));
        let mut near: Vec<i64> = Vec::with_capacity(values.len());
        for v in values { if *v >= least && *v <= most && near.last() != Some(v) { near.push(*v); } }
        let (Some(first),Some(last)) = (near.first().copied(),near.last().copied()) else {
            if not { self.keep_there(keep,false); } else { keep.clear(); }
            return;
        };
        let low = self.all.low;
        let span = last.wrapping_sub(first) as u64;
        if near.len() <= FEW && !matches!(self.all.codes,Codes::Eight(_) | Codes::Float(_)) {
            // The last one again and again, so that there are always four.
            let mut four = [0i64; FEW];
            for (n,f) in four.iter_mut().enumerate() { *f = near.get(n).copied().unwrap_or(last).wrapping_sub(low); }
            let [a,b,c,d] = four;
            macro_rules! any_of {
                ($v:expr, $ty:ty, $lanes:literal) => {{
                    let v = $v.get(self.from..self.to).unwrap_or_default();
                    let (a,b,c,d) = (Simd::splat(a as $ty),Simd::splat(b as $ty),Simd::splat(c as $ty),Simd::splat(d as $ty));
                    if not { lanes!(keep,v,$ty,$lanes,x => !(x.simd_eq(a) | x.simd_eq(b) | x.simd_eq(c) | x.simd_eq(d))); }
                    else { lanes!(keep,v,$ty,$lanes,x => x.simd_eq(a) | x.simd_eq(b) | x.simd_eq(c) | x.simd_eq(d)); }
                }};
            }
            match &self.all.codes {
                Codes::One(v) => any_of!(v,u8,16),
                Codes::Two(v) => any_of!(v,u16,8),
                Codes::Three(v) => v.among(keep,self.from,self.to,four,not),
                Codes::Four(v) => any_of!(v,u32,4),
                _ => {}
            }
        } else if span < NEAR {
            // A bit for every number from the first to the last.
            let mut table = vec![0u64; ((span / 64) as usize).saturating_add(1)];
            for v in &near {
                let at = v.wrapping_sub(first) as u64;
                if let Some(t) = table.get_mut((at / 64) as usize) { *t |= 1u64.wrapping_shl((at % 64) as u32); }
            }
            let among = |n: i64| {
                let at = n.wrapping_sub(first) as u64;
                table.get((at / 64) as usize).map_or(false,|t| t.wrapping_shr((at % 64) as u32) & 1 != 0)
            };
            if let Codes::Eight(v) = &self.all.codes { singly!(keep,v.get(self.from..self.to).unwrap_or_default(),x => among(*x) != not); }
            else { narrow!(self,v => singly!(keep,v,x => among(low.wrapping_add(i64::from(*x))) != not),()); }
        } else if let Codes::Eight(v) = &self.all.codes {
            singly!(keep,v.get(self.from..self.to).unwrap_or_default(),x => near.binary_search(x).is_ok() != not);
        } else {
            narrow!(self,v => singly!(keep,v,x => near.binary_search(&low.wrapping_add(i64::from(*x))).is_ok() != not),());
        }
        self.keep_there(keep,false);
    }

    /// Keeps only the rows of the texts that `passes` has for each place in
    /// the list of texts.
    pub fn keep_words(&self, keep: &mut Bits, passes: &[bool]) {
        narrow!(self,v => singly!(keep,v,x => passes.get(*x as usize).copied().unwrap_or(false)),());
        self.keep_there(keep,false);
    }
}

/// One column of some rows, in either form.
#[derive(Clone, Debug)]
pub enum Part { Made(Arc<Column>), Packed(Slice) }

impl Part {
    pub fn value_at(&self, n: usize) -> Option<types::Value> {
        match self { Part::Made(c) => c.value_at(n), Part::Packed(s) => s.value_at(n) }
    }

    /// About how many bytes it keeps in memory.
    pub fn weight(&self) -> usize {
        match self { Part::Made(c) => c.weight(), Part::Packed(s) => s.len().saturating_mul(8) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Maker;

    /// The same numbers each time.
    struct Dice(u64);
    impl Dice {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }
    }

    fn parts(dice: &mut Dice, blocks: usize, make: &mut dyn FnMut(&mut Dice,&mut Maker)) -> (Vec<Arc<Column>>,Vec<usize>) {
        let (mut all,mut edges,mut rows) = (Vec::new(),Vec::new(),0usize);
        for _ in 0..blocks {
            edges.push(rows);
            for _ in 0..3 {
                let mut maker = Maker::new();
                let (len,none) = (dice.next(40) + 1,dice.next(4) == 0);
                for _ in 0..len {
                    if none || dice.next(7) == 0 { maker.gap(false); } else { make(dice,&mut maker); }
                    rows += 1;
                }
                let Some(made) = maker.done() else { panic!("no column"); };
                all.push(Arc::new(made));
            }
        }
        (all,edges)
    }

    /// Whether the slice says of each row what the values say.
    fn check(all: &[Arc<Column>], packed: &Arc<Packed>, edges: &[usize], dice: &mut Dice, low: i64, span: u64) {
        let mut values: Vec<Option<i64>> = Vec::new();
        for c in all { for n in 0..c.len() { values.push(c.units().and_then(|v| v.get(n).copied()).filter(|_| c.there(n))); } }
        assert!(packed.len() == values.len());
        // What was written and read again is the same.
        let (head,bytes) = (packed.head(),packed.write());
        assert!(head.is_empty() && head.range() == packed.range() && head.total() == packed.total() && head.there() == packed.there());
        let Some(again) = head.filled(packed.dictionary().cloned(),&bytes) else { panic!("not read"); };
        assert!(format!("{:?}",again) == format!("{:?}",packed));
        assert!(head.filled(None,bytes.get(..bytes.len() - 1).unwrap_or_default()).is_none() || packed.is_empty());
        let come = |some: &[Option<i64>]| some.iter().flatten().fold((0i128,0i64,i64::MAX,i64::MIN),|t,x| (t.0 + i128::from(*x),t.1 + 1,t.2.min(*x),t.3.max(*x)));
        let whole = come(&values);
        assert!((whole.0,whole.1) == packed.total() && (whole.2,whole.3) == packed.range() && packed.there() as i64 == whole.1);
        for (block,from) in edges.iter().enumerate() {
            let to = edges.get(block + 1).copied().unwrap_or(values.len());
            let some = values.get(*from..to).unwrap_or_default();
            let slice = Slice::new(packed,*from,to,block);
            assert!(slice.total() == Some(come(some)));
            if some.len() > 1 { assert!(Slice::new(packed,*from,to - 1,block).total().is_none() && Slice::new(packed,*from + 1,to,block).total().is_none()); }
            let whole = slice.column();
            for (n,v) in some.iter().enumerate() {
                assert!(whole.there(n) == v.is_some() && slice.value_at(n) == whole.value_at(n));
                assert!(whole.units().and_then(|u| u.get(n).copied()) == Some(v.unwrap_or(0)));
            }
            let rows: Vec<u32> = (0..some.len() as u32).filter(|_| dice.next(3) == 0).collect();
            let picked = slice.picked(&rows);
            assert!(picked.len() == rows.len());
            for (n,row) in rows.iter().enumerate() { assert!(picked.there(n) == whole.there(*row as usize) && picked.units().map(|u| u.get(n)) == whole.units().map(|u| u.get(*row as usize))); }
            for _ in 0..20 {
                let mut near = |dice: &mut Dice| low.wrapping_add(dice.next(span.saturating_add(3)) as i64).wrapping_sub(1);
                let (a,b) = (near(dice),near(dice));
                let mut list: Vec<i64> = (0..dice.next(12)).map(|_| near(dice)).collect();
                list.sort();
                let not = dice.next(2) == 0;
                let before: Vec<bool> = some.iter().map(|_| dice.next(5) != 0).collect();
                let test = |run: &dyn Fn(&mut Bits),passes: &dyn Fn(i64) -> bool| {
                    let mut keep = Bits::of(&before);
                    run(&mut keep);
                    for ((k,b),v) in keep.list().iter().zip(&before).zip(some) { assert!(*k == (*b && v.map_or(false,|v| passes(v)))); }
                };
                test(&|k| slice.keep_between(k,a,b),&|v| v >= a && v <= b);
                test(&|k| slice.keep_between(k,i64::MIN,b),&|v| v <= b);
                test(&|k| slice.keep_between(k,a,i64::MAX),&|v| v >= a);
                test(&|k| slice.keep_but(k,a),&|v| v != a);
                test(&|k| slice.keep_among(k,&list,not),&|v| list.contains(&v) != not);
                test(&|k| slice.keep_there(k,false),&|_| true);
            }
        }
    }

    #[test]
    fn numbers_of_every_width() {
        let mut dice = Dice(7);
        for (low,span) in [(0,1),(-3,200),(1_000_000,256),(-70_000,65_535),(i64::MIN,65_536),(-9,65_538),(0,100_000),(i64::MAX - 1_500_000,1_500_000),(-5,1 << 24),(7,(1 << 24) + 99),(5,1 << 32),(-9,(1 << 32) - 1),(i64::MIN,u64::MAX - 5)] {
            let (all,edges) = parts(&mut dice,4,&mut |dice,maker| maker.whole(Type::Int8,0,low.wrapping_add(dice.next(span) as i64)));
            let Some(packed) = Packed::of(&all,&edges,&mut None) else { panic!("not packed"); };
            check(&all,&Arc::new(packed),&edges,&mut dice,low,span);
            // Many rows at once, and more than one word of them.
            let many: Vec<Arc<Column>> = all.iter().chain(&all).chain(&all).cloned().collect();
            let Some(packed) = Packed::of(&many,&[0],&mut None) else { panic!("not packed"); };
            check(&many,&Arc::new(packed),&[0],&mut dice,low,span);
        }
        // The ends of the range.
        let mut maker = Maker::new();
        for n in [i64::MIN,0,i64::MAX] { maker.whole(Type::Int8,0,n); }
        let all: Vec<Arc<Column>> = maker.done().into_iter().map(Arc::new).collect();
        let Some(packed) = Packed::of(&all,&[0],&mut None) else { panic!("not packed"); };
        check(&all,&Arc::new(packed),&[0],&mut dice,i64::MAX - 2,3);
    }

    #[test]
    fn split_numbers_near_the_ends() {
        // Every first byte, and what is left at both ends of it.
        for bits in 17..=24u32 {
            let (step,top) = (1i64 << (bits - 8),(1i64 << bits) - 1);
            let mut maker = Maker::new();
            let mut values = Vec::new();
            for n in 0..256i64 { for x in [n * step,n * step + 1,n * step + step - 1] { values.push(x - 5); } }
            for x in &values { maker.whole(Type::Int8,0,*x); }
            let all: Vec<Arc<Column>> = maker.done().into_iter().map(Arc::new).collect();
            let Some(packed) = Packed::of(&all,&[0],&mut None) else { panic!("not packed"); };
            assert!(matches!(packed.codes,Codes::Three(_)) && packed.weight() < values.len() * 3 + 400);
            let slice = Slice::new(&Arc::new(packed),0,values.len(),0);
            let ends = [0,1,step - 1,step,step + 1,7 * step,7 * step + 1,8 * step - 1,top - step,top - step + 1,top - 1,top];
            for a in ends {
                for b in ends {
                    let (a,b) = (a - 5,b - 5);
                    let mut keep = Bits::all(values.len());
                    slice.keep_between(&mut keep,a,b);
                    assert!(keep.list() == values.iter().map(|v| *v >= a && *v <= b).collect::<Vec<bool>>());
                    for not in [false,true] {
                        let mut keep = Bits::all(values.len());
                        slice.keep_among(&mut keep,&[a.min(b),a.max(b)],not);
                        assert!(keep.list() == values.iter().map(|v| (*v == a || *v == b) != not).collect::<Vec<bool>>());
                    }
                }
            }
        }
    }

    #[test]
    fn nothing_but_nulls() {
        let all = vec![Arc::new(Column::nothing(5)),Arc::new(Column::nothing(3))];
        let Some(packed) = Packed::of(&all,&[0,5],&mut None) else { panic!("not packed"); };
        let slice = Slice::new(&Arc::new(packed),5,8,1);
        assert!(slice.column() == Column::nothing(3) && slice.ty() == Type::Unknown);
        for not in [false,true] {
            let mut keep = Bits::all(3);
            slice.keep_among(&mut keep,&[0],not);
            assert!(!keep.any());
        }
        let mut keep = Bits::all(3);
        slice.keep_between(&mut keep,i64::MIN,i64::MAX);
        assert!(!keep.any());
        keep = Bits::all(3);
        slice.keep_there(&mut keep,true);
        assert!(keep == Bits::all(3));
    }

    #[test]
    fn texts_share_a_list() {
        let mut dice = Dice(3);
        let mut hint = None;
        let mut before: Option<Arc<Packed>> = None;
        for most in [5,12,300] {
            let (all,edges) = parts(&mut dice,12,&mut |dice,maker| maker.word(Type::Text,format!("w{}",dice.next(most)).as_bytes()));
            let Some(packed) = Packed::of(&all,&edges,&mut hint) else { assert!(most == 300); continue; };
            let packed = Arc::new(packed);
            if let (Some(a),Some(b)) = (before.as_ref().and_then(|p| p.dictionary()),packed.dictionary()) {
                assert!(Arc::ptr_eq(a.line(),b.line()) && b.words().len() >= a.words().len());
                for n in 0..a.words().len() { assert!(a.words().word(n) == b.words().word(n)); }
            }
            let mut values = Vec::new();
            for c in &all { for n in 0..c.len() { values.push(c.value_at(n)); } }
            assert!(packed.often().is_some() == (most < 300));
            if let Some(d) = packed.dictionary() {
                let (list,bytes) = (d.write(),packed.write());
                let Some(again) = Dictionary::read(d.line(),&list) else { panic!("not read"); };
                assert!(again == **d && Arc::ptr_eq(again.line(),d.line()) && again.weight() == d.weight());
                assert!(Dictionary::read(d.line(),list.get(1..).unwrap_or_default()).is_none() && Dictionary::read(d.line(),&[1]).is_none());
                let Some(filled) = packed.head().filled(Some(Arc::new(again)),&bytes) else { panic!("not read"); };
                assert!(format!("{:?}",filled) == format!("{:?}",packed));
            }
            if let (Some(often),Some(d)) = (packed.often(),packed.dictionary()) {
                for (n,count) in often.iter().enumerate() {
                    let word = types::Value::Text(String::from_utf8_lossy(d.words().word(n)).to_string());
                    assert!(usize::from(*count) == values.iter().filter(|v| **v == Some(word.clone())).count());
                }
                assert!(often.iter().map(|n| usize::from(*n)).sum::<usize>() == packed.there());
            }
            for (block,from) in edges.iter().enumerate() {
                let to = edges.get(block + 1).copied().unwrap_or(values.len());
                let slice = Slice::new(&packed,*from,to,block);
                let (whole,own) = (slice.column(),slice.apart());
                for n in 0..slice.len() { assert!(slice.value_at(n) == whole.value_at(n) && Some(&whole.value_at(n)) == values.get(from + n) && whole.value_at(n) == own.value_at(n)); }
                let rows = [2u32,0];
                if slice.len() > 2 { assert!(slice.picked(&rows).value_at(1) == whole.value_at(0)); }
            }
            before = Some(packed);
        }
        assert!(before.is_some());
        // 600 texts, each of them three times, but far apart.
        let (all,_) = parts(&mut dice,1,&mut |_,maker| maker.gap(false));
        let first = all.len();
        let mut maker = Maker::new();
        for n in 0..1800 { maker.word(Type::Text,format!("t{}",n % 600).as_bytes()); }
        let Some(made) = maker.done().map(Arc::new) else { panic!("no column"); };
        assert!(first > 0 && Packed::after(&[made.clone()],&[0],&mut None,0).is_some());
        assert!(Packed::after(&[made.clone(),made.clone()],&[0,1800],&mut None,3600).is_some());
        // Texts that come again after 900 rows are too many for 1000 rows, and
        // that says nothing about more of them.
        let round = |rows: usize| { let mut m = Maker::new(); for n in 0..rows { m.word(Type::Text,format!("n{}",n % 900).as_bytes()); } m.done().map(Arc::new) };
        let (Some(few),Some(many)) = (round(1000),round(4000)) else { panic!("refused"); };
        assert!(Packed::after(&[few.clone()],&[0],&mut None,0).is_none());
        assert!(Packed::after(&[few],&[0],&mut None,1000).is_none());
        assert!(Packed::after(&[many],&[0],&mut None,1000).is_some());
    }

    #[test]
    fn a_list_that_two_make_longer() {
        let words = |list: &[&str]| {
            let mut own = Texts::default();
            for w in list { own.place(w.as_bytes()); }
            own.words
        };
        let Some((first,_)) = Dictionary::with(None,&words(&["a","b","c","d"])) else { panic!("no list"); };
        let Some((x,at)) = Dictionary::with(Some(&first),&words(&["x","a","b","c","d"])) else { panic!("no list"); };
        let Some((y,_)) = Dictionary::with(Some(&first),&words(&["y","a","b","c","d"])) else { panic!("no list"); };
        assert!(at == [4,0,1,2,3] && Arc::ptr_eq(first.line(),x.line()));
        assert!(y.words().word(4) == b"y" && !Arc::ptr_eq(first.line(),y.line()));
        let Some((z,_)) = Dictionary::with(Some(&x),&words(&["z","x","a","b","c","d"])) else { panic!("no list"); };
        assert!(Arc::ptr_eq(z.line(),x.line()) && z.words().word(4) == b"x" && z.words().word(5) == b"z");
    }

    #[test]
    fn only_columns_that_go_together() {
        let one = Arc::new(Column::repeated(Type::Numeric,2,150,3));
        let other = Arc::new(Column::repeated(Type::Numeric,1,15,3));
        assert!(Packed::of(&[one.clone(),other],&[0],&mut None).is_none());
        assert!(Packed::of(&[one.clone(),Arc::new(Column::nothing(2)),one],&[0],&mut None).map(|p| p.len()) == Some(8));
    }
}
