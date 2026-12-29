//! Sums of many groups at once, and the groups of rows by their codes.
//!
//! A query with `GROUP BY` first finds the group of each row, as a number,
//! and then goes through each column with these numbers. Here both read the
//! codes of a packed column as they are, without an array of whole values in
//! between.
use super::packed::Codes;
use super::{Bits, Column, Slice};

/// What a table of groups has for a number that nobody has met yet. No group
/// has a number this large, nor any that has its highest bit.
pub const UNKNOWN: u32 = u32::MAX;

/// The highest bit of a group's number.
const TOP: u32 = 1 << 31;

/// Rows whose values are multiplied together.
const LOT: usize = 64;

/// Runs `$do` with `$v` as the codes of the rows, whatever their width is,
/// and `$low` as what has to be added to each.
macro_rules! coded {
    ($slice:expr, $v:ident, $low:ident => $do:expr, $other:expr) => {
        match &$slice.all.codes {
            Codes::One(all) => { let ($v,$low) = (all.get($slice.from..$slice.to).unwrap_or_default(),$slice.range().0); $do }
            Codes::Two(all) => { let ($v,$low) = (all.get($slice.from..$slice.to).unwrap_or_default(),$slice.range().0); $do }
            Codes::Three(all) => { let all = all.some($slice.from,$slice.to); let ($v,$low) = (all.as_slice(),$slice.range().0); $do }
            Codes::Four(all) => { let ($v,$low) = (all.get($slice.from..$slice.to).unwrap_or_default(),$slice.range().0); $do }
            Codes::Eight(all) => { let ($v,$low) = (all.get($slice.from..$slice.to).unwrap_or_default(),0i64); $do }
            Codes::Float(_) => $other,
        }
    };
}

/// The sum and the count of the numbers of each group.
///
/// A machine word holds most sums, and then a group takes half as much memory
/// as with a longer one, and the processor adds in one step. `used` tells how
/// far from 0 any of them can be by now.
#[derive(Clone, Debug, Default)]
pub struct Sums {
    near: Vec<(i64,i64)>,
    /// The same for sums that may be longer. One of the two is empty.
    far: Vec<(i128,i64)>,
    wide: bool,
    used: u64,
}

/// No number is farther from 0.
fn most(values: &[i64]) -> u64 {
    let mut bits = 0i64;
    for x in values { bits |= *x ^ (*x >> 63); }
    (bits as u64).saturating_add(1)
}

impl Sums {
    /// These sums, none of which has numbers that come to more than `used`.
    pub(crate) fn known(near: Vec<(i64,i64)>, used: u64) -> Sums { Sums { near,far: Vec::new(),wide: false,used } }

    /// Adds a group.
    pub fn grow(&mut self) { if self.wide { self.far.push((0,0)); } else { self.near.push((0,0)); } }

    pub fn len(&self) -> usize { if self.wide { self.far.len() } else { self.near.len() } }

    pub fn is_empty(&self) -> bool { self.len() == 0 }

    /// The sum and the count of group `n`.
    pub fn get(&self, n: usize) -> (i128,i64) {
        if self.wide { return self.far.get(n).copied().unwrap_or((0,0)); }
        self.near.get(n).map_or((0,0),|s| (i128::from(s.0),s.1))
    }

    /// Makes sure that so many numbers, none farther from 0 than `most`, can be added.
    fn room(&mut self, most: u64, rows: usize) {
        if self.wide { return; }
        self.used = self.used.saturating_add(most.saturating_mul(rows as u64));
        if self.used <= i64::MAX as u64 { return; }
        self.wide = true;
        self.far.reserve(self.near.len());
        for (sum,count) in std::mem::take(&mut self.near) { self.far.push((i128::from(sum),count)); }
    }

    /// Adds `count` numbers with this sum to group `n`.
    pub fn put(&mut self, n: usize, sum: i128, count: i64) {
        self.room(u64::try_from(sum.unsigned_abs()).unwrap_or(u64::MAX),1);
        // Not even all rows there can be make the longer one overflow.
        if self.wide { if let Some(t) = self.far.get_mut(n) { *t = (t.0.wrapping_add(sum),t.1.wrapping_add(count)); } }
        else if let Some(t) = self.near.get_mut(n) { *t = (t.0.wrapping_add(sum as i64),t.1.wrapping_add(count)); }
    }

    /// Adds the numbers of a column, each to the group that `ids` has for its row.
    pub fn add(&mut self, ids: &[u32], c: &Column) {
        let Some(v) = c.units() else { return; };
        self.room(most(v),v.len());
        let gaps = c.has_gaps();
        if self.wide {
            for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                // No jump for those without a value: nobody could foresee it.
                let there = !gaps || c.there(n);
                let x = if there { *x } else { 0 };
                if let Some(t) = self.far.get_mut(*g as usize) { *t = (t.0.wrapping_add(i128::from(x)),t.1.wrapping_add(i64::from(there))); }
            }
            return;
        }
        for (n,(g,x)) in ids.iter().zip(v).enumerate() {
            let there = !gaps || c.there(n);
            let x = if there { *x } else { 0 };
            if let Some(t) = self.near.get_mut(*g as usize) { *t = (t.0.wrapping_add(x),t.1.wrapping_add(i64::from(there))); }
        }
    }

    /// The same for packed numbers: of all rows, or of those in `rows`. `ids`
    /// has as many groups as there are rows. False if they aren't numbers.
    pub fn add_slice(&mut self, ids: &[u32], s: &Slice, rows: Option<&[u32]>) -> bool {
        if !s.numbers() { return false; }
        self.room(farthest(s),ids.len());
        if self.wide || s.has_gaps() {
            let c = match rows { Some(rows) => s.picked(rows),None => s.column() };
            self.add(ids,&c);
            return true;
        }
        let near = self.near.as_mut_slice();
        coded!(s,v,low => match rows {
            None => for (g,x) in ids.iter().zip(v) {
                if let Some(t) = near.get_mut(*g as usize) { *t = (t.0.wrapping_add(low.wrapping_add(i64::from(*x))),t.1.wrapping_add(1)); }
            },
            Some(rows) => for (g,n) in ids.iter().zip(rows) {
                let Some(x) = v.get(*n as usize) else { continue; };
                if let Some(t) = near.get_mut(*g as usize) { *t = (t.0.wrapping_add(low.wrapping_add(i64::from(*x))),t.1.wrapping_add(1)); }
            },
        },());
        true
    }

    /// Whether `add_products` can do it: none is less than `least` or more
    /// than `most`, whichever rows there are.
    pub fn multiplies(a: &Slice, b: &Slice, least: i64, most: i64) -> bool {
        if !a.numbers() || !b.numbers() || a.has_gaps() || b.has_gaps() { return false; }
        farthest(a).checked_mul(farthest(b)).map_or(false,|far| far <= most.unsigned_abs().min(least.unsigned_abs()))
    }

    /// The same for the products of two columns. False if one could be out
    /// of these bounds, and then nothing was added.
    pub fn add_products(&mut self, ids: &[u32], a: &Slice, b: &Slice, rows: Option<&[u32]>, least: i64, most: i64) -> bool {
        if !Sums::multiplies(a,b,least,most) { return false; }
        self.room(farthest(a).saturating_mul(farthest(b)),ids.len());
        if !self.wide {
            let near = self.near.as_mut_slice();
            coded!(a,x,low => { let from = low; coded!(b,y,low => products(near,ids,(x,from),(y,low),rows),()) },());
            return true;
        }
        let (mut x,mut y) = ([0i64; LOT],[0i64; LOT]);
        let mut at = 0usize;
        for ids in ids.chunks(LOT) {
            let some = rows.map(|r| r.get(at..at.saturating_add(ids.len())).unwrap_or_default());
            a.put(at,some,&mut x);
            b.put(at,some,&mut y);
            at = at.saturating_add(LOT);
            for (g,(x,y)) in ids.iter().zip(x.iter().zip(&y)) {
                let n = x.wrapping_mul(*y);
                if let Some(t) = self.far.get_mut(*g as usize) { *t = (t.0.wrapping_add(i128::from(n)),t.1.wrapping_add(1)); }
            }
        }
        true
    }

    /// Adds the same number for each of the rows.
    pub fn add_same(&mut self, ids: &[u32], x: i64) {
        self.room(x.unsigned_abs(),ids.len());
        if self.wide {
            for g in ids { if let Some(t) = self.far.get_mut(*g as usize) { *t = (t.0.wrapping_add(i128::from(x)),t.1.wrapping_add(1)); } }
            return;
        }
        for g in ids { if let Some(t) = self.near.get_mut(*g as usize) { *t = (t.0.wrapping_add(x),t.1.wrapping_add(1)); } }
    }

    /// Adds the groups of `more` from the second on, each to the one that
    /// `places` has for it.
    pub fn unite(&mut self, more: &Sums, places: &[u32]) {
        self.room(more.used,1);
        if self.wide {
            for (n,g) in places.iter().enumerate() {
                let (sum,count) = more.get(n.saturating_add(1));
                if let Some(t) = self.far.get_mut(*g as usize) { *t = (t.0.wrapping_add(sum),t.1.wrapping_add(count)); }
            }
            return;
        }
        // The others are no longer than what there is room for.
        for (g,x) in places.iter().zip(more.near.iter().skip(1)) {
            if let Some(t) = self.near.get_mut(*g as usize) { *t = (t.0.wrapping_add(x.0),t.1.wrapping_add(x.1)); }
        }
    }
}

/// Adds the product of two numbers for each row, or for each of `rows`, to its
/// group. A column is its codes and what each of them is less than its number.
fn products<A: Copy + Into<i64>, B: Copy + Into<i64>>(near: &mut [(i64,i64)], ids: &[u32], a: (&[A],i64), b: (&[B],i64), rows: Option<&[u32]>) {
    match rows {
        None => for (g,(x,y)) in ids.iter().zip(a.0.iter().zip(b.0)) {
            let n = a.1.wrapping_add((*x).into()).wrapping_mul(b.1.wrapping_add((*y).into()));
            if let Some(t) = near.get_mut(*g as usize) { *t = (t.0.wrapping_add(n),t.1.wrapping_add(1)); }
        },
        Some(rows) => for (g,row) in ids.iter().zip(rows) {
            let (Some(x),Some(y)) = (a.0.get(*row as usize),b.0.get(*row as usize)) else { continue; };
            let n = a.1.wrapping_add((*x).into()).wrapping_mul(b.1.wrapping_add((*y).into()));
            if let Some(t) = near.get_mut(*g as usize) { *t = (t.0.wrapping_add(n),t.1.wrapping_add(1)); }
        },
    }
}

/// No number of the column is farther from 0.
fn farthest(s: &Slice) -> u64 {
    let (low,high) = s.range();
    if low > high { 0 } else { low.unsigned_abs().max(high.unsigned_abs()) }
}

impl Slice {
    /// Writes the numbers of the rows from `at` on, or of those in `rows`,
    /// from the beginning of `out`.
    fn put(&self, at: usize, rows: Option<&[u32]>, out: &mut [i64; LOT]) {
        if let Codes::Three(_) = &self.all.codes {
            let low = self.range().0;
            for (n,o) in out.iter_mut().enumerate() {
                let row = match rows { Some(rows) => rows.get(n).map(|r| *r as usize),None => at.checked_add(n) };
                *o = row.and_then(|r| self.code(r)).map_or(0,|x| low.wrapping_add(x));
            }
            return;
        }
        coded!(self,v,low => match rows {
            None => for (o,x) in out.iter_mut().zip(v.get(at..).unwrap_or_default()) { *o = low.wrapping_add(i64::from(*x)); },
            Some(rows) => for (o,n) in out.iter_mut().zip(rows) { *o = v.get(*n as usize).map_or(0,|x| low.wrapping_add(i64::from(*x))); },
        },());
    }

    /// The number of row `n`, or the place of its text. None without a value.
    pub fn number(&self, n: usize) -> Option<i64> {
        if self.gaps().get(n).map_or(false,|g| *g != 0) { return None; }
        let code = self.code(n)?;
        Some(if matches!(self.all.codes,Codes::Eight(_)) { code } else { self.range().0.wrapping_add(code) })
    }

    /// Finds the groups of the rows, or of those in `rows`: `table` has them
    /// for the numbers from `base` on, or [`UNKNOWN`], and `none` is that of
    /// the rows without a value. A text counts as its place in the list. Rows
    /// that aren't in `keep` get 0; those in `rows` are all kept. Returns
    /// whether all are known now.
    pub fn grouped(&self, table: &[u32], base: i64, none: u32, keep: &Bits, rows: Option<&[u32]>, out: &mut Vec<u32>) -> bool {
        out.clear();
        let gaps = self.gaps();
        // Where the group of the first code is. No number is too far off then.
        let from = match &self.all.codes { Codes::Eight(_) => 0, _ => self.range().0.wrapping_sub(base) as usize };
        let base = match &self.all.codes { Codes::Eight(_) => base, _ => 0 };
        let table = table.get(from..).unwrap_or_default();
        let mut all = 0u32;
        coded!(self,v,_low => match rows {
            Some(rows) if gaps.is_empty() => out.extend(rows.iter().map(|n| {
                let x = v.get(*n as usize).map_or(usize::MAX,|x| i64::from(*x).wrapping_sub(base) as usize);
                let g = table.get(x).copied().unwrap_or(UNKNOWN);
                all |= g;
                g
            })),
            Some(rows) => {
                out.reserve(rows.len());
                for n in rows {
                    let x = v.get(*n as usize).map_or(usize::MAX,|x| i64::from(*x).wrapping_sub(base) as usize);
                    let g = table.get(x).copied().unwrap_or(UNKNOWN);
                    let g = if gaps.get(*n as usize).map_or(false,|g| *g != 0) { none } else { g };
                    all |= g;
                    out.push(g);
                }
            }
            None => {
                out.reserve(v.len());
                let mut at = 0usize;
                for (mask,some) in keep.words().iter().zip(v.chunks(64)) {
                    if *mask == 0 { out.resize(out.len().saturating_add(some.len()),0); at = at.saturating_add(64); continue; }
                    if gaps.is_empty() && *mask == u64::MAX {
                        out.extend(some.iter().map(|x| {
                            let g = table.get(i64::from(*x).wrapping_sub(base) as usize).copied().unwrap_or(UNKNOWN);
                            all |= g;
                            g
                        }));
                    } else {
                        let missing = gaps.get(at..).unwrap_or_default();
                        let mut left = *mask;
                        for (n,x) in some.iter().enumerate() {
                            let g = table.get(i64::from(*x).wrapping_sub(base) as usize).copied().unwrap_or(UNKNOWN);
                            let g = if missing.get(n).map_or(false,|g| *g != 0) { none } else { g };
                            let g = g & 0u32.wrapping_sub(left as u32 & 1);
                            left >>= 1;
                            all |= g;
                            out.push(g);
                        }
                    }
                    at = at.saturating_add(64);
                }
            }
        },return false);
        all & TOP == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Maker, Packed};
    use std::sync::Arc;
    use types::Type;

    fn dice(state: &mut u64, n: u64) -> u64 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (*state >> 33) % n
    }

    /// So many numbers from `low` on, and none in every `none`th row or so.
    fn slice(state: &mut u64, rows: usize, low: i64, span: u64, none: u64) -> (Slice,Vec<Option<i64>>) {
        let (mut maker,mut values) = (Maker::new(),Vec::new());
        for n in 0..rows {
            // The first two are the ends of the range.
            let x = match n { 0 => low, 1 => low.wrapping_add(span as i64), _ => low.wrapping_add(dice(state,span.saturating_add(1)) as i64) };
            if n > 1 && none != 0 && dice(state,none) == 0 { maker.gap(false); values.push(None); } else { maker.whole(Type::Int8,0,x); values.push(Some(x)); }
        }
        let made: Vec<Arc<Column>> = maker.done().into_iter().map(Arc::new).collect();
        let Some(p) = Packed::of(&made,&[0],&mut None) else { panic!("not packed"); };
        (Slice::new(&Arc::new(p),0,rows,0),values)
    }

    fn plain(ids: &[u32], values: &[Option<i128>], groups: usize) -> Vec<(i128,i64)> {
        let mut out = vec![(0,0); groups];
        for (g,v) in ids.iter().zip(values) {
            if let (Some(t),Some(v)) = (out.get_mut(*g as usize),v) { t.0 += *v; t.1 += 1; }
        }
        out
    }

    fn all(s: &Sums) -> Vec<(i128,i64)> { (0..s.len()).map(|n| s.get(n)).collect() }

    const RANGES: [(i64,u64); 8] = [(0,0),(-7,200),(1000,60_000),(0,99_999),(-5,1_048_576),(-1_099_511_627_776,2_199_023_255_552),(i64::MIN,u64::MAX),(9_223_372_036_854_775_798,9)];

    #[test]
    fn sums_like_a_plain_loop() {
        let mut state = 5u64;
        for (low,span) in RANGES {
            for none in [0,3] {
                let (s,values) = slice(&mut state,300,low,span,none);
                let ids: Vec<u32> = (0..300).map(|_| dice(&mut state,5) as u32).collect();
                let long: Vec<Option<i128>> = values.iter().map(|v| v.map(i128::from)).collect();
                let mut expected = plain(&ids,&long,5);
                let (mut packed,mut whole) = (Sums::default(),Sums::default());
                for _ in 0..5 { packed.grow(); whole.grow(); }
                assert!(packed.add_slice(&ids,&s,None));
                whole.add(&ids,&s.column());
                assert!(all(&packed) == expected && all(&whole) == expected);
                // Some of the rows, on top of the others.
                let rows: Vec<u32> = (0..300u32).filter(|n| n % 3 == 1).collect();
                let some: Vec<Option<i128>> = rows.iter().map(|n| long.get(*n as usize).copied().flatten()).collect();
                let ids = ids.get(..rows.len()).unwrap_or_default();
                assert!(packed.add_slice(ids,&s,Some(&rows)));
                whole.add_same(ids,low);
                let same = plain(ids,&vec![Some(i128::from(low)); rows.len()],5);
                for ((e,m),(w,x)) in expected.iter_mut().zip(plain(ids,&some,5)).zip(all(&whole).iter().zip(&same)) {
                    assert!(*w == (e.0 + x.0,e.1 + x.1));
                    *e = (e.0 + m.0,e.1 + m.1);
                }
                assert!(all(&packed) == expected);
                packed.put(4,i128::from(i64::MIN) * 3,2);
                if let Some(e) = expected.get_mut(4) { *e = (e.0 + i128::from(i64::MIN) * 3,e.1 + 2); }
                assert!(all(&packed) == expected);
                // A third group of its own, the first of the others, and none for the last.
                let mut united = Sums::default();
                for _ in 0..3 { united.grow(); }
                united.unite(&packed,&[2,1,2]);
                let e = |n: usize| expected.get(n).copied().unwrap_or((0,0));
                assert!(all(&united) == [(0,0),e(2),(e(1).0 + e(3).0,e(1).1 + e(3).1)]);
                united.unite(&united.clone(),&[1,2]);
                assert!(united.get(1) == (e(2).0 * 2,e(2).1 * 2));
            }
        }
    }

    #[test]
    fn products_like_a_plain_loop() {
        let mut state = 9u64;
        for (low,span) in RANGES {
            for (other,wide) in RANGES {
                let ((a,x),(b,y)) = (slice(&mut state,150,low,span,0),slice(&mut state,150,other,wide,0));
                let ids: Vec<u32> = (0..150).map(|_| dice(&mut state,3) as u32).collect();
                for rows in [None,Some((0..150u32).filter(|n| n % 4 != 0).collect::<Vec<u32>>())] {
                    let picked: Vec<usize> = match &rows { Some(r) => r.iter().map(|n| *n as usize).collect(), None => (0..150).collect() };
                    let ids = ids.get(..picked.len()).unwrap_or_default();
                    let mut products = Vec::new();
                    for n in &picked { products.push(x.get(*n).copied().flatten().zip(y.get(*n).copied().flatten()).map(|(x,y)| i128::from(x) * i128::from(y))); }
                    for (least,most) in [(i64::MIN,i64::MAX),(i64::from(i32::MIN),i64::from(i32::MAX))] {
                        let mut s = Sums::default();
                        for _ in 0..3 { s.grow(); }
                        let done = s.add_products(ids,&a,&b,rows.as_deref(),least,most);
                        let fits = products.iter().flatten().all(|p| *p >= i128::from(least) && *p <= i128::from(most));
                        assert!(fits || !done);
                        assert!(all(&s) == if done { plain(ids,&products,3) } else { vec![(0,0); 3] });
                        if low == -7 && other == 1000 { assert!(done); }
                    }
                }
            }
        }
        let (a,b) = (slice(&mut state,50,0,9,2).0,slice(&mut state,50,0,9,0).0);
        assert!(!Sums::default().add_products(&[0; 50],&a,&b,None,i64::MIN,i64::MAX));
    }

    #[test]
    fn groups_like_a_plain_loop() {
        let mut state = 3u64;
        for (low,span) in [(0,30),(-9,400),(70_000,90_000),(i64::MIN,1000)] {
            for none in [0,4] {
                let (s,values) = slice(&mut state,333,low,span,none);
                let before = dice(&mut state,50) as i64;
                let base = low.saturating_sub(before);
                let size = (span as usize) + low.wrapping_sub(base) as usize + 1;
                let mut table: Vec<u32> = (0..size as u32).map(|n| n + 2).collect();
                let of = |table: &[u32],n: usize| match values.get(n).copied().flatten() { Some(x) => table.get(x.wrapping_sub(base) as usize).copied().unwrap_or(0), None => 1 };
                for keep in [Bits::all(333),Bits::of(&(0..333).map(|n| n % 5 != 0 && !(64..128).contains(&n)).collect::<Vec<bool>>())] {
                    let mut out = Vec::new();
                    assert!(s.grouped(&table,base,1,&keep,None,&mut out));
                    let expected: Vec<u32> = keep.list().iter().enumerate().map(|(n,k)| if *k { of(&table,n) } else { 0 }).collect();
                    assert!(out == expected);
                    let rows = keep.numbers();
                    assert!(s.grouped(&table,base,1,&keep,Some(&rows),&mut out));
                    assert!(out == rows.iter().map(|n| of(&table,*n as usize)).collect::<Vec<u32>>());
                }
                // The second row's number isn't known, and then it isn't asked for.
                if let Some(t) = table.last_mut() { *t = UNKNOWN; }
                let mut out = Vec::new();
                assert!(!s.grouped(&table,base,1,&Bits::all(333),None,&mut out) && out.get(1) == Some(&UNKNOWN));
                let rest = Bits::of(&values.iter().map(|v| *v != low.checked_add(span as i64)).collect::<Vec<bool>>());
                assert!(s.grouped(&table,base,1,&rest,None,&mut out));
                if none != 0 { assert!(!s.grouped(&table,base,UNKNOWN,&Bits::all(333),None,&mut out)); }
                for (n,v) in values.iter().enumerate() { assert!(s.number(n) == *v); }
            }
        }
    }
}
