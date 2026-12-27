//! What a whole query over packed columns comes to, in one pass.
//!
//! A [`Sweep`] says all that a plain query does with the rows of a table: the
//! tests that they pass, the column whose numbers tell the groups apart, and
//! what is added up for each group. It owns all of that, so that any thread
//! can work on it, and it needs nothing but [`Packed`] columns. What a thread
//! has found is a [`Swept`]; those of several threads become one.
//!
//! No row looks for its group here. The number that tells the group is itself
//! the place where the totals are, and only at the end does somebody ask
//! which groups these numbers mean. A total and the count of its numbers are
//! in one machine word for as long as both fit, so that a row costs one
//! addition for both.
//!
//! All totals are whole numbers, so the order in which the rows come doesn't
//! matter, except in [`Moments::Running`].
use super::packed::Codes;
use super::{Bits, Packed, Slice, Sums};
use std::simd::prelude::*;
use std::sync::Arc;
use types::Type;

/// Rows that are unpacked together, eight words of [`Bits`].
const LOT: usize = 512;
const WORDS: usize = LOT / 64;
/// Few totals are there several times, side by side, so that the processor
/// needn't wait for one addition to begin the next one to the same total.
const LANES: usize = 4;
const SMALL: usize = 1024;
/// A word has the sum in its first bits and the count behind them.
const SPLIT: u32 = 40;
const ONE: u64 = 1 << SPLIT;
/// The numbers are so small that this many twigs fit before the words are full.
const TWIGS: u64 = 64;
/// How many places the totals begin with: that of the rows that don't count,
/// and that of the rows whose group has no number.
const FIRST: usize = 2;
/// See [`Sweep::roomy`].
const ROUND: i64 = 4096;
/// From this many set bits of 64 on, all 64 rows are added, some as nothing.
const MOST: u32 = 40;

/// What a row has to pass. The numbers are in units of the column's scale, and
/// a row without a value passes none but [`Check::There`].
#[derive(Clone, Debug)]
pub enum Check {
    Never,
    /// The column has a value, or, if true, it has none.
    There(usize,bool),
    /// From the first to the second.
    Between(usize,i64,i64),
    /// Any other number.
    But(usize,i64),
    /// One of the numbers, in order, or, if true, none of them.
    Among(usize,Vec<i64>,bool),
    Either(Vec<Check>,Vec<Check>),
}

/// The number of a row that is added up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Amount {
    /// The same for all rows.
    Same(i64),
    Column(usize),
    /// The product of two columns, which must be between these bounds.
    Product(usize,usize,i64,i64),
}

/// How the squares of numbers are added up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Moments {
    /// As whole numbers, in any order.
    Exact,
    /// As floating-point numbers, one after the other in the order of the rows.
    Running,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Work { Count, Sum, Least, Most, Moments(Moments), Distinct }

/// Something that is added up for each group.
#[derive(Clone, Debug)]
pub struct Add {
    pub work: Work,
    pub amount: Amount,
    /// Only for the rows that pass the last list of checks and none of those before.
    pub mask: Option<Vec<Vec<Check>>>,
    /// The number that all other rows have. Without it, they don't count.
    pub rest: Option<i64>,
}

/// A query over the columns of a table that are named by their place in a list.
#[derive(Clone, Debug)]
pub struct Sweep {
    /// The type and the scale that each column must have.
    pub columns: Vec<(Type,u32)>,
    pub checks: Vec<Check>,
    /// The column whose numbers tell the groups, or none for a single group.
    pub way: Option<usize>,
    pub adds: Vec<Add>,
    /// The numbers of the groups may be this far apart, and no further.
    pub limit: usize,
}

/// The counts of all groups.
#[derive(Clone, Debug, Default)]
struct Counts { cells: Vec<u64>, lanes: usize }

/// The sums and counts of all groups.
#[derive(Clone, Debug, Default)]
struct Cells {
    /// Each number is added less this, so that none is negative.
    base: i64,
    /// The sums, with the counts in the upper bits if `counts` is empty.
    cells: Vec<u64>,
    lanes: usize,
    counts: Counts,
    /// How large a sum and a count can be by now.
    used: u64,
    rows: u64,
    sums: Sums,
}

/// How many numbers there are, their sum and the sum of their squares.
#[derive(Clone, Copy, Debug, Default)]
struct Squares { base: i64, count: i64, sum: i128, squares: i128 }

/// The same as floating-point numbers, with the squares of the distances from
/// the mean.
#[derive(Clone, Copy, Debug, Default)]
struct Mean { count: i64, sum: f64, squares: f64 }

impl Mean {
    /// The steps of PostgreSQL's `float8_accum`, for numbers that are finite.
    fn add(&mut self, x: f64) {
        let n = self.count.saturating_add(1) as f64;
        let sum = self.sum + x;
        if self.count > 0 {
            let a = x * n - sum;
            self.squares += a * a * (1.0 / (n * self.count as f64));
        }
        self.count = self.count.saturating_add(1);
        self.sum = sum;
    }
}

/// Which numbers there are, a byte for each.
#[derive(Clone, Debug, Default)]
struct Seen {
    base: i64,
    list: Vec<u8>,
    /// All numbers from the first to the second are there.
    full: Option<(i64,i64)>,
    /// How many twigs came, and after which one to look whether it is full.
    twigs: u64,
    next: u64,
}

#[derive(Clone, Debug)]
enum Tally {
    /// How many rows there are says it.
    Rows,
    /// How many of the rows have no value.
    Missing(Counts),
    Counts(Counts),
    Cells(Cells),
    /// The least numbers or the greatest. One that no row can have stands for none.
    Best(Vec<i64>),
    Squares(Squares),
    Mean(Mean),
    Seen(Seen),
}

/// What some rows came to.
#[derive(Clone, Debug)]
pub struct Swept {
    /// The first number that has a place.
    base: i64,
    places: usize,
    /// The rows of each group, or those of them that `witness` doesn't count.
    rows: Counts,
    /// The sum that has a number of nearly every row.
    witness: Option<usize>,
    tallies: Vec<Tally>,
}

/// What became of one [`Add`]. Group 0 has the rows that don't count.
pub enum Total {
    Count(Vec<i64>),
    Sum(Sums),
    Best(Vec<Option<i64>>),
    /// The count, the sum, and the squares of the distances from the mean.
    Moments(i64,f64,f64),
    /// The numbers, in order.
    Distinct(Vec<i64>),
}

/// The totals of all groups. Group 1 has the rows without a number, or all if
/// no column tells the groups, and those after it are the numbers from `base` on.
pub struct Outcome {
    pub base: i64,
    pub rows: Vec<i64>,
    pub totals: Vec<Total>,
}

impl Outcome {
    /// The number of a group from 2 on.
    pub fn number(&self, group: usize) -> Option<i64> { self.base.checked_add(i64::try_from(group.checked_sub(FIRST)?).ok()?) }
}

/// How many times totals for so many groups are there.
fn lanes(places: usize) -> usize { if places <= SMALL { LANES } else { 1 } }

impl Counts {
    fn new(places: usize) -> Counts { let lanes = lanes(places); Counts { cells: vec![0; places.saturating_mul(lanes)],lanes } }

    fn get(&self, place: usize) -> i64 {
        let from = place.saturating_mul(self.lanes);
        let mut all = 0u64;
        for c in self.cells.get(from..from.saturating_add(self.lanes)).unwrap_or_default() { all = all.wrapping_add(*c); }
        all as i64
    }

    fn put(&mut self, place: usize, n: i64) { if let Some(c) = self.cells.get_mut(place.saturating_mul(self.lanes)) { *c = c.wrapping_add(n as u64); } }

    /// The same counts for more groups. The numbers begin `before` places later.
    fn moved(&self, old: usize, before: usize, places: usize) -> Counts {
        let mut out = Counts::new(places);
        for n in 0..old { out.put(shifted(n,before),self.get(n)); }
        out
    }
}

/// Where a place is after so many new numbers came before the others.
fn shifted(place: usize, before: usize) -> usize { if place < FIRST { place } else { place.saturating_add(before) } }

impl Cells {
    fn new(places: usize) -> Cells {
        let mut out = Cells { lanes: lanes(places),..Cells::default() };
        // Many wait until there is something to put into them.
        if places <= SMALL { out.fill(places); }
        out
    }

    /// Makes sure that `sums` has all groups.
    fn fill(&mut self, places: usize) { while self.sums.len() < places { self.sums.grow(); } }

    /// Makes sure that `rows` numbers from `low` to `high` can be added.
    fn ready(&mut self, places: usize, low: i64, high: i64, rows: u64) {
        let empty = self.cells.is_empty();
        let far = high.wrapping_sub(self.base) as u64;
        if empty || low < self.base || far > u64::from(u32::MAX) {
            self.flush(places);
            // The next ones may begin a little below.
            let base = low.saturating_sub((high.wrapping_sub(low) as u64 / 8) as i64);
            self.base = if low >= 0 { base.max(0) } else { base };
            if high.wrapping_sub(self.base) as u64 > u64::from(u32::MAX) { self.base = low; }
        }
        let far = high.wrapping_sub(self.base) as u64;
        let used = far.saturating_mul(rows);
        let narrow = self.counts.cells.is_empty() && used.saturating_mul(TWIGS) < ONE;
        let full = self.used.saturating_add(used) >= if narrow { ONE } else { 1 << 62 } || self.rows.saturating_add(rows) >= 1 << (64 - SPLIT);
        if !narrow && self.counts.cells.is_empty() || full { self.flush(places); }
        if self.cells.is_empty() { self.cells = vec![0; places.saturating_mul(self.lanes)]; }
        if !narrow && self.counts.cells.is_empty() { self.counts = Counts::new(places); }
        self.used = self.used.saturating_add(used);
        self.rows = self.rows.saturating_add(rows);
    }

    /// Takes the sums and counts out of the words.
    fn flush(&mut self, places: usize) {
        if self.rows != 0 {
            let split = self.counts.cells.is_empty();
            let far = self.base.unsigned_abs().saturating_mul(self.rows).saturating_add(self.used);
            if self.sums.is_empty() && split && far <= i64::MAX as u64 {
                let (mut list,base) = (Vec::with_capacity(places),self.base);
                for some in self.cells.chunks_exact_mut(self.lanes.max(1)) {
                    let (mut sum,mut count) = (0u64,0i64);
                    for c in some {
                        let cell = std::mem::take(c);
                        sum = sum.wrapping_add(cell & (ONE - 1));
                        count = count.wrapping_add((cell >> SPLIT) as i64);
                    }
                    list.push((base.wrapping_mul(count).wrapping_add(sum as i64),count));
                }
                self.sums = Sums::known(list,far);
                (self.used,self.rows) = (0,0);
                return;
            }
            self.fill(places);
            for place in 0..places {
                let (mut sum,mut count) = (0u64,0i64);
                let from = place.saturating_mul(self.lanes);
                for c in self.cells.get_mut(from..from.saturating_add(self.lanes)).unwrap_or_default() {
                    let cell = std::mem::take(c);
                    if split { sum = sum.wrapping_add(cell & (ONE - 1)); count = count.wrapping_add((cell >> SPLIT) as i64); } else { sum = sum.wrapping_add(cell); }
                }
                if !split { count = self.counts.get(place); }
                if count != 0 { self.sums.put(place,i128::from(sum).wrapping_add(i128::from(self.base).wrapping_mul(i128::from(count))),count); }
            }
            self.counts.cells.fill(0);
        }
        self.used = 0;
        self.rows = 0;
    }

    /// Adds the words of `other` if they mean the same as these and the sums
    /// still fit. What was taken out of them already isn't added.
    fn join(&mut self, other: &mut Cells) -> bool {
        let most = if self.counts.cells.is_empty() { ONE } else { 1 << 62 };
        let (used,rows) = (self.used.saturating_add(other.used),self.rows.saturating_add(other.rows));
        if self.base != other.base || self.cells.len() != other.cells.len() || self.counts.cells.len() != other.counts.cells.len()
            || used >= most || rows >= 1 << (64 - SPLIT) { return false; }
        for (x,y) in self.cells.iter_mut().zip(&other.cells) { *x = x.wrapping_add(*y); }
        for (x,y) in self.counts.cells.iter_mut().zip(&other.counts.cells) { *x = x.wrapping_add(*y); }
        (self.used,self.rows,other.used,other.rows) = (used,rows,0,0);
        true
    }

    fn moved(&mut self, old: usize, before: usize, places: usize) -> Cells {
        self.flush(old);
        let mut out = Cells::new(places);
        if self.sums.is_empty() { return out; }
        out.fill(places);
        for n in 0..old {
            let (sum,count) = self.sums.get(n);
            if count != 0 { out.sums.put(shifted(n,before),sum,count); }
        }
        out
    }
}

impl Squares {
    /// Adds the numbers of others, each of which is its base and what they have.
    fn add(&mut self, count: i64, sum: i128, squares: i128, base: i64) {
        if self.count == 0 { self.base = base; }
        // The distance is less than 2^32, and so are the numbers.
        let by = i128::from(base).wrapping_sub(i128::from(self.base));
        let n = i128::from(count);
        self.count = self.count.wrapping_add(count);
        self.sum = self.sum.wrapping_add(sum).wrapping_add(n.wrapping_mul(by));
        self.squares = self.squares.wrapping_add(squares).wrapping_add(by.wrapping_mul(sum).wrapping_mul(2)).wrapping_add(n.wrapping_mul(by).wrapping_mul(by));
    }

    fn finish(&self, scale: u32) -> (i64,f64,f64) {
        if self.count == 0 { return (0,0.0,0.0); }
        let n = i128::from(self.count);
        let by = 10f64.powi(i32::try_from(scale).unwrap_or(0));
        let sum = self.sum.wrapping_add(n.wrapping_mul(i128::from(self.base)));
        let squares = n.wrapping_mul(self.squares).wrapping_sub(self.sum.wrapping_mul(self.sum));
        (self.count,sum as f64 / by,squares.max(0) as f64 / self.count as f64 / by / by)
    }
}

impl Seen {
    fn missing(&self, low: i64, high: i64) -> bool { self.full.map_or(true,|(from,to)| low < from || high > to) }

    /// Makes it reach from `low` to `high`.
    fn reach(&mut self, low: i64, high: i64) {
        let end = |base: i64,len: usize| base.saturating_add(i64::try_from(len).unwrap_or(i64::MAX)).saturating_sub(1);
        let (from,to) = if self.list.is_empty() { (low,high) } else { (low.min(self.base),high.max(end(self.base,self.list.len()))) };
        let size = usize::try_from(to.wrapping_sub(from)).unwrap_or(0).saturating_add(1);
        if size == self.list.len() { return; }
        let before = if self.list.is_empty() { 0 } else { usize::try_from(self.base.wrapping_sub(from)).unwrap_or(0) };
        let mut list = vec![0u8; before];
        list.append(&mut self.list);
        list.resize(size,0);
        self.list = list;
        self.base = from;
    }

    /// Notes that a twig with these numbers is done.
    fn done(&mut self, low: i64, high: i64) {
        self.twigs = self.twigs.saturating_add(1);
        if self.twigs < self.next || !self.missing(low,high) { return; }
        self.next = self.twigs.saturating_mul(2);
        let from = usize::try_from(low.wrapping_sub(self.base)).unwrap_or(0);
        let to = usize::try_from(high.wrapping_sub(self.base)).unwrap_or(0).saturating_add(1);
        if self.list.get(from..to).map_or(false,|l| l.iter().fold(1u8,|all,x| all & *x) == 1) { self.full = Some((low,high)); }
    }
}

/// Writes numbers as wider ones, each moved up by `$up` bits and with one of
/// 16 numbers added in turn.
macro_rules! widen {
    ($values:expr, $up:expr, $more:expr, $out:expr) => {
        for (out,some) in $out.chunks_mut(16).zip($values.chunks(16)) {
            for ((o,x),m) in out.iter_mut().zip(some).zip(&$more) { *o = u32::from(*x).wrapping_shl($up).wrapping_add(*m); }
        }
    };
}

impl Slice {
    /// Writes the codes of the rows from `at` on, each with `add` added.
    fn lay(&self, at: usize, add: u32, out: &mut [u32; LOT]) { self.spread(at,0,[add; 16],out); }

    /// Does that for the places of groups that have their totals four times, so
    /// that four rows in a row have four different places.
    fn deal(&self, at: usize, add: u32, out: &mut [u32; LOT]) {
        self.spread(at,2,DEALT.map(|n| add.wrapping_mul(LANES as u32).wrapping_add(n)),out);
    }

    fn spread(&self, at: usize, up: u32, more: [u32; 16], out: &mut [u32; LOT]) {
        let from = self.from.saturating_add(at).min(self.to);
        let to = from.saturating_add(LOT).min(self.to);
        match &self.all.codes {
            Codes::One(v) => widen!(v.get(from..to).unwrap_or_default(),up,more,out),
            Codes::Two(v) => widen!(v.get(from..to).unwrap_or_default(),up,more,out),
            Codes::Three(v) => v.lay(from,to,up,more,out),
            Codes::Four(v) => widen!(v.get(from..to).unwrap_or_default(),up,more,out),
            Codes::Eight(_) | Codes::Float(_) => {}
        }
    }

    /// Which rows have a value. None if all do.
    fn there(&self) -> Option<Bits> {
        if !self.has_gaps() { return None; }
        let mut bits = Bits::all(self.len());
        self.keep_there(&mut bits,false);
        Some(bits)
    }
}

/// Keeps the rows that pass all of the checks.
fn sift(checks: &[Check], columns: &[Slice], keep: &mut Bits) {
    for c in checks {
        let (Check::There(n,_) | Check::Between(n,..) | Check::But(n,_) | Check::Among(n,..)) = c else {
            if let Check::Either(x,y) = c {
                let mut other = keep.clone();
                sift(x,columns,keep);
                sift(y,columns,&mut other);
                keep.join(&other);
            } else { keep.clear(); }
            continue;
        };
        let Some(s) = columns.get(*n) else { keep.clear(); continue; };
        match c {
            Check::There(_,without) => s.keep_there(keep,*without),
            Check::Between(_,low,high) => s.keep_between(keep,*low,*high),
            Check::But(_,x) => s.keep_but(keep,*x),
            Check::Among(_,values,not) => s.keep_among(keep,values,*not),
            Check::Never | Check::Either(..) => {}
        }
    }
}

/// Adds numbers, and `each` with every one of them, at their places in `cells`.
fn pour(cells: &mut [u64], ids: &[u32; LOT], numbers: &[u32; LOT], each: u64, words: &[u64; WORDS]) {
    if words.iter().all(|w| *w == u64::MAX) { dense(cells,ids,numbers,each); return; }
    for ((word,ids),numbers) in words.iter().zip(ids.chunks_exact(64)).zip(numbers.chunks_exact(64)) {
        if *word == u64::MAX { dense(cells,ids,numbers,each); } else { some(cells,ids,numbers,each,*word); }
    }
}

/// Does that for all of the rows.
fn dense(cells: &mut [u64], ids: &[u32], numbers: &[u32], each: u64) {
    for (g,x) in ids.iter().zip(numbers) {
        if let Some(t) = cells.get_mut(*g as usize) { *t = t.wrapping_add(each.wrapping_add(u64::from(*x))); }
    }
}

/// Does that for those of 64 rows whose bits are set.
fn some(cells: &mut [u64], ids: &[u32], numbers: &[u32], each: u64, word: u64) {
    let mut left = word;
    if word.count_ones() < MOST {
        while left != 0 {
            let n = left.trailing_zeros() as usize;
            left &= left.wrapping_sub(1);
            let (Some(g),Some(x)) = (ids.get(n),numbers.get(n)) else { return; };
            if let Some(t) = cells.get_mut(*g as usize) { *t = t.wrapping_add(each.wrapping_add(u64::from(*x))); }
        }
        return;
    }
    for (g,x) in ids.iter().zip(numbers) {
        let all = 0u64.wrapping_sub(left & 1);
        left >>= 1;
        if let Some(t) = cells.get_mut(*g as usize) { *t = t.wrapping_add(each.wrapping_add(u64::from(*x)) & all); }
    }
}

/// Counts the rows whose bits are set.
fn tally(cells: &mut [u64], ids: &[u32; LOT], words: &[u64; WORDS]) {
    for (word,ids) in words.iter().zip(ids.chunks_exact(64)) {
        if *word == u64::MAX {
            for g in ids { if let Some(t) = cells.get_mut(*g as usize) { *t = t.wrapping_add(1); } }
            continue;
        }
        let mut left = *word;
        while left != 0 {
            let n = left.trailing_zeros() as usize;
            left &= left.wrapping_sub(1);
            if let Some(t) = ids.get(n).and_then(|g| cells.get_mut(*g as usize)) { *t = t.wrapping_add(1); }
        }
    }
}

/// Which of the four places of a group each of 16 rows has.
const DEALT: [u32; 16] = [0,1,2,3,0,1,2,3,0,1,2,3,0,1,2,3];

/// The bits of four rows as numbers that have all bits or none.
fn spread(word: u64) -> Simd<u32,4> {
    const ALL: u32 = u32::MAX;
    static SPREAD: [[u32; 4]; 16] = [
        [0,0,0,0],[ALL,0,0,0],[0,ALL,0,0],[ALL,ALL,0,0],[0,0,ALL,0],[ALL,0,ALL,0],[0,ALL,ALL,0],[ALL,ALL,ALL,0],
        [0,0,0,ALL],[ALL,0,0,ALL],[0,ALL,0,ALL],[ALL,ALL,0,ALL],[0,0,ALL,ALL],[ALL,0,ALL,ALL],[0,ALL,ALL,ALL],[ALL,ALL,ALL,ALL],
    ];
    Simd::from_array(SPREAD.get((word & 15) as usize).copied().unwrap_or_default())
}

/// The sum of the numbers whose bits are set.
fn total(numbers: &[u32; LOT], words: &[u64; WORDS]) -> u64 {
    let mut sum = Simd::<u64,4>::splat(0);
    for (word,numbers) in words.iter().zip(numbers.chunks_exact(64)) {
        let (mut left,mut some) = (*word,numbers);
        if left == u64::MAX {
            while let Some((x,more)) = some.split_first_chunk::<4>() { sum += Simd::<u32,4>::from_array(*x).cast::<u64>(); some = more; }
            continue;
        }
        while let (Some((x,more)),true) = (some.split_first_chunk::<4>(),left != 0) {
            sum += (Simd::<u32,4>::from_array(*x) & spread(left)).cast::<u64>();
            left >>= 4;
            some = more;
        }
    }
    let mut out = 0u64;
    for x in sum.to_array() { out = out.wrapping_add(x); }
    out
}

/// The sum of the numbers whose bits are set, and that of their squares.
fn squares(numbers: &[u32; LOT], words: &[u64; WORDS]) -> (u64,u64) {
    let (mut sum,mut square) = (0u64,0u64);
    for (word,numbers) in words.iter().zip(numbers.chunks_exact(64)) {
        let mut left = *word;
        if left == u64::MAX {
            for x in numbers { let x = u64::from(*x); sum = sum.wrapping_add(x); square = square.wrapping_add(x.wrapping_mul(x)); }
            continue;
        }
        while left != 0 {
            let n = left.trailing_zeros() as usize;
            left &= left.wrapping_sub(1);
            let x = numbers.get(n).map_or(0,|x| u64::from(*x));
            sum = sum.wrapping_add(x);
            square = square.wrapping_add(x.wrapping_mul(x));
        }
    }
    (sum,square)
}

/// The greatest of the numbers whose bits are set, or the least. Some are.
fn best(numbers: &[u32; LOT], words: &[u64; WORDS], most: bool) -> u32 {
    // The least is the greatest of the numbers with all bits turned round.
    let turn = if most { 0u32 } else { u32::MAX };
    let (turned,mut all) = (Simd::<u32,4>::splat(turn),Simd::<u32,4>::splat(0));
    for (word,numbers) in words.iter().zip(numbers.chunks_exact(64)) {
        let (mut left,mut some) = (*word,numbers);
        while let (Some((x,more)),true) = (some.split_first_chunk::<4>(),left != 0) {
            all = all.simd_max((Simd::from_array(*x) ^ turned) & spread(left));
            left >>= 4;
            some = more;
        }
    }
    let mut out = 0u32;
    for x in all.to_array() { out = out.max(x); }
    out ^ turn
}

/// Puts `rest` in the place of the numbers whose bits aren't set.
fn choose(numbers: &mut [u32; LOT], words: &[u64], rest: Simd<u32,4>) {
    for (word,numbers) in words.iter().zip(numbers.chunks_exact_mut(64)) {
        if *word == u64::MAX { continue; }
        let (mut left,mut some) = (*word,numbers);
        while let Some((x,more)) = std::mem::take(&mut some).split_first_chunk_mut::<4>() {
            let all = spread(left);
            *x = ((Simd::from_array(*x) & all) | (rest & !all)).to_array();
            left >>= 4;
            some = more;
        }
    }
}

/// A number less another one that is no greater, in the low bits.
fn low(x: i64, base: i64) -> u32 { x.wrapping_sub(base) as u32 }

/// No product of two numbers from these ranges is less than the first or more
/// than the second. None if one could be too long.
fn corners(a: (i64,i64), b: (i64,i64)) -> Option<(i64,i64)> {
    let mut out = (i64::MAX,i64::MIN);
    for x in [a.0,a.1] { for y in [b.0,b.1] {
        let n = x.checked_mul(y)?;
        out = (out.0.min(n),out.1.max(n));
    } }
    Some(out)
}

impl Add {
    /// Whether it adds something for every row that has a value.
    fn whole(&self) -> bool { self.mask.is_none() || self.rest.is_some() }

    /// The least and the greatest number that it can meet in these columns,
    /// None if they are too far apart.
    fn range(&self, columns: &[Arc<Packed>]) -> Option<(i64,i64)> {
        let of = |n: usize| columns.get(n).filter(|p| p.numbers() && !matches!(p.codes,Codes::Eight(_))).map(|p| p.range()).filter(|r| r.0 <= r.1);
        let (mut low,mut high) = match self.amount {
            Amount::Same(x) => (x,x),
            Amount::Column(n) => of(n)?,
            Amount::Product(a,b,least,most) => corners(of(a)?,of(b)?).filter(|r| r.0 >= least && r.1 <= most)?,
        };
        if let Some(x) = self.rest { low = low.min(x); high = high.max(x); }
        (high.checked_sub(low)? <= i64::from(u32::MAX)).then_some((low,high))
    }

    /// Writes its numbers less `base` for the rows from `at` on.
    fn lay(&self, columns: &[Slice], at: usize, base: i64, chosen: Option<&[u64]>, out: &mut [u32; LOT]) {
        match self.amount {
            Amount::Same(x) => out.fill(low(x,base)),
            Amount::Column(n) => if let Some(s) = columns.get(n) { s.lay(at,low(s.range().0,base),out); },
            Amount::Product(a,b,..) => {
                let (Some(a),Some(b)) = (columns.get(a),columns.get(b)) else { return; };
                let mut other = [0u32; LOT];
                // The product less the base fits, whatever is cut off before.
                a.lay(at,low(a.range().0,0),out);
                b.lay(at,low(b.range().0,0),&mut other);
                let base = low(base,0);
                let less = Simd::<u32,8>::splat(base);
                for (x,y) in out.chunks_exact_mut(8).zip(other.chunks_exact(8)) {
                    (Simd::<u32,8>::load_or(x,less) * Simd::<u32,8>::load_or(y,less) - less).copy_to_slice(x);
                }
            }
        }
        if let (Some(words),Some(x)) = (chosen,self.rest) { choose(out,words,Simd::splat(low(x,base))); }
    }

    /// The columns whose values a row needs to count.
    fn reads(&self) -> [Option<usize>; 2] {
        match self.amount { Amount::Same(_) => [None,None], Amount::Column(n) => [Some(n),None], Amount::Product(a,b,..) => [Some(a),Some(b)] }
    }
}

/// The rows of a block that something is added for.
struct Chosen {
    /// The rows that count, if not all that passed.
    rows: Option<Bits>,
    /// Those that have their own number and not the rest's.
    own: Option<Bits>,
    /// Whether nothing in the block changes it.
    idle: bool,
}

impl Sweep {
    /// What no rows at all come to.
    pub fn begin(&self) -> Swept {
        let places = if self.way.is_some() { 0 } else { FIRST };
        let witness = self.adds.iter().position(|a| self.way.is_some() && a.work == Work::Sum && a.whole() && !matches!(a.amount,Amount::Same(_)));
        let mut out = Swept { base: 0,places,rows: Counts::new(places),witness,tallies: Vec::with_capacity(self.adds.len()) };
        for a in &self.adds { out.tallies.push(Swept::tally(a,places)); }
        out
    }

    /// Many places begin and end at round numbers, so that all threads have
    /// the same ones though each has seen others of the numbers.
    fn roomy(&self, from: i64, last: i64) -> Option<(i64,i64)> {
        if last.checked_sub(from)? < ROUND { return Some((from,last)); }
        let (low,high) = (from & !(ROUND - 1),last | (ROUND - 1));
        let size = usize::try_from(high.checked_sub(low)?).ok()?;
        Some(if size < self.limit { (low,high) } else { (from,last) })
    }

    /// The numbers from which on groups have places, and how many places there
    /// are, once these columns are added. None if they can't be, and then
    /// others have to look at the rows.
    fn reach(&self, to: &Swept, columns: &[Arc<Packed>]) -> Option<(i64,usize)> {
        if columns.len() != self.columns.len() { return None; }
        for (p,(ty,scale)) in columns.iter().zip(&self.columns) { if p.ty() != *ty || p.scale() != *scale || p.absent() { return None; } }
        for (a,t) in self.adds.iter().zip(&to.tallies) {
            if matches!(t,Tally::Rows) { continue; }
            if let (Work::Count,Amount::Column(n)) = (a.work,a.amount) { columns.get(n)?; continue; }
            let (low,high) = a.range(columns)?;
            match t {
                Tally::Best(_) => if low == i64::MIN || high == i64::MAX { return None; },
                Tally::Squares(s) => {
                    let base = if s.count == 0 { low } else { s.base };
                    if high.checked_sub(low)? >= 1 << 24 || low.checked_sub(base)?.unsigned_abs() >= 1 << 31 || high.checked_sub(base)?.unsigned_abs() >= 1 << 31 { return None; }
                }
                // All of them are numbers that a floating-point one can be.
                Tally::Mean(_) => if low < -(1 << 53) || high > 1 << 53 { return None; },
                Tally::Seen(s) => {
                    let (from,to) = if s.list.is_empty() { (low,high) } else { (low.min(s.base),high.max(s.base.checked_add(i64::try_from(s.list.len()).ok()?)?)) };
                    if usize::try_from(to.checked_sub(from)?).ok()? >= self.limit { return None; }
                }
                _ => {}
            }
        }
        let Some(way) = self.way else { return Some((to.base,to.places)); };
        let p = columns.get(way).filter(|p| p.numbers() && !matches!(p.codes,Codes::Eight(_)))?;
        let (low,high) = p.range();
        if low > high { return None; }
        let had = to.places.saturating_sub(FIRST);
        if had == 0 {
            let size = usize::try_from(high.checked_sub(low)?).ok()?.checked_add(1)?;
            if size > self.limit { return None; }
            let (from,last) = self.roomy(low,high)?;
            return Some((from,usize::try_from(last.checked_sub(from)?).ok()?.checked_add(1)?.checked_add(FIRST)?));
        }
        let end = to.base.checked_add(i64::try_from(had).ok()?)?.checked_sub(1)?;
        if low >= to.base && high <= end { return Some((to.base,to.places)); }
        let (mut from,mut last) = (low.min(to.base),high.max(end));
        let size = usize::try_from(last.checked_sub(from)?).ok()?.checked_add(1)?;
        if size > self.limit { return None; }
        // More of them will come on the same side.
        let more = i64::try_from((size / 2).min(self.limit.saturating_sub(size))).ok()?;
        if last > end { last = last.checked_add(more)?; } else { from = from.checked_sub(more)?; }
        let (from,last) = self.roomy(from,last)?;
        Some((from,usize::try_from(last.checked_sub(from)?).ok()?.checked_add(1)?.checked_add(FIRST)?))
    }

    /// How many bytes `add` needs in all for these columns, besides those for
    /// the columns. None if it can't add them.
    pub fn needs(&self, to: &Swept, columns: &[Arc<Packed>]) -> Option<usize> {
        let (_,places) = self.reach(to,columns)?;
        // The words of a total, its count, and the sum that both go to.
        let each = 8usize.saturating_mul(lanes(places));
        let mut bytes = places.saturating_mul(each);
        for t in &to.tallies {
            bytes = bytes.saturating_add(match t {
                Tally::Rows | Tally::Squares(_) | Tally::Mean(_) => 0,
                Tally::Best(_) => places.saturating_mul(8),
                Tally::Seen(_) => self.limit,
                Tally::Missing(_) | Tally::Counts(_) => places.saturating_mul(each),
                Tally::Cells(_) => places.saturating_mul(each.saturating_mul(2).saturating_add(32)),
            });
        }
        Some(bytes)
    }

    /// Adds all rows of some columns, which `needs` said it can.
    pub fn add(&self, to: &mut Swept, columns: &[Arc<Packed>], rows: usize) {
        let Some((base,places)) = self.reach(to,columns) else { return; };
        to.widen(self,base,places);
        // What each number is less than what is added for it.
        let mut bases = Vec::with_capacity(self.adds.len());
        for (a,t) in self.adds.iter().zip(&mut to.tallies) {
            let (low,high) = match a.range(columns) { Some(r) => r, None => (0,0) };
            bases.push(match t {
                Tally::Cells(c) if self.way.is_some() => { c.ready(places,low,high,rows as u64); c.base }
                Tally::Seen(s) => { if s.missing(low,high) { s.reach(low,high); } s.base }
                _ => low,
            });
        }
        let edges = columns.iter().map(|p| p.edges()).find(|e| !e.is_empty()).unwrap_or(vec![0]);
        for (block,from) in edges.iter().enumerate() {
            let end = edges.get(block.saturating_add(1)).copied().unwrap_or(rows);
            let mut slices = Vec::with_capacity(columns.len());
            for p in columns { slices.push(Slice::new(p,*from,end,block)); }
            self.block(to,&slices,end.saturating_sub(*from),&bases);
        }
        for (a,t) in self.adds.iter().zip(&mut to.tallies) {
            if let (Tally::Seen(s),Some((low,high))) = (t,a.range(columns)) { s.done(low,high); }
        }
    }

    /// Which rows of a block count for an [`Add`], of those that passed.
    fn chosen(&self, a: &Add, t: &Tally, columns: &[Slice], keep: &Bits) -> Chosen {
        let mut out = Chosen { rows: None,own: None,idle: false };
        if matches!(t,Tally::Rows) { out.idle = true; return out; }
        // No number here can change what is known.
        if let (Amount::Column(n),None) = (a.amount,a.rest) {
            if let Some((low,high)) = columns.get(n).map(|s| s.bounds()) {
                out.idle = match t {
                    Tally::Best(v) if self.way.is_none() => v.get(1).map_or(false,|x| if a.work == Work::Most { *x >= high } else { *x <= low }),
                    Tally::Seen(s) => low <= high && !s.missing(low,high),
                    _ => false,
                };
                if out.idle { return out; }
            }
        }
        if let Some(lists) = &a.mask {
            let mut left = keep.clone();
            if let Some((last,before)) = lists.split_last() {
                for list in before {
                    let mut own = left.clone();
                    sift(list,columns,&mut own);
                    left.without(&own);
                }
                sift(last,columns,&mut left);
            }
            out.own = Some(left);
        }
        // Of these rows only those with a value count.
        for s in a.reads().into_iter().flatten().filter_map(|n| columns.get(n)) {
            let Some(there) = s.there() else { continue; };
            let mut none = Bits::all(there.rows());
            none.without(&there);
            if let Some(own) = &out.own { none.only(own); }
            let mut rows = out.rows.take().unwrap_or(keep.clone());
            if matches!(t,Tally::Missing(_)) { rows.only(&none); } else { rows.without(&none); }
            out.rows = Some(rows);
        }
        if matches!(t,Tally::Missing(_)) && out.rows.is_none() { out.idle = true; }
        if a.rest.is_none() {
            if let Some(own) = out.own.take() {
                out.rows = Some(match out.rows.take() { Some(mut rows) => { rows.only(&own); rows } None => own });
            }
        }
        if out.rows.as_ref().map_or(false,|r| !r.any()) { out.idle = true; }
        out
    }

    fn block(&self, to: &mut Swept, columns: &[Slice], rows: usize, bases: &[i64]) {
        // Whoever wants the totals of all rows needn't look at any.
        if self.way.is_none() && self.checks.is_empty() && self.adds.iter().zip(&to.tallies).all(|(a,t)| matches!(t,Tally::Rows) || a.known(t,columns)) {
            to.rows.put(1,i64::try_from(rows).unwrap_or(0));
            for (a,t) in self.adds.iter().zip(&mut to.tallies) { a.counted(t,columns); }
            return;
        }
        let mut keep = Bits::all(rows);
        sift(&self.checks,columns,&mut keep);
        if !keep.any() { return; }
        let all = keep.count();
        let mut chosen = Vec::with_capacity(self.adds.len());
        for (a,t) in self.adds.iter().zip(&to.tallies) { chosen.push(self.chosen(a,t,columns,&keep)); }
        // The rows that nothing else counts.
        let lone = if self.way.is_none() {
            to.rows.put(1,i64::try_from(all).unwrap_or(0));
            Bits::none(0)
        } else {
            match to.witness.and_then(|n| chosen.get(n)) {
                None => keep.clone(),
                Some(c) if c.idle => keep.clone(),
                Some(Chosen { rows: Some(rows),.. }) => { let mut lone = keep.clone(); lone.without(rows); lone }
                Some(_) => Bits::none(0),
            }
        };
        let lone = Some(lone).filter(|l| l.any());
        if self.way.is_none() {
            for ((a,t),c) in self.adds.iter().zip(&mut to.tallies).zip(&mut chosen) { if !c.idle { c.idle = all == rows && a.counted(t,columns); } }
        }
        if chosen.iter().all(|c| c.idle) && lone.is_none() { return; }
        let way = self.way.and_then(|n| columns.get(n));
        let gaps = way.and_then(|s| s.there());
        let (mut ids,mut numbers) = ([1u32; LOT],[0u32; LOT]);
        let several = to.rows.lanes == LANES;
        let mut at = 0usize;
        for lot in keep.words().chunks(WORDS) {
            let first = at / 64;
            if lot.iter().all(|w| *w == 0) { at = at.saturating_add(LOT); continue; }
            let words = |bits: &Bits| -> [u64; WORDS] {
                let mut out = [0u64; WORDS];
                for (o,w) in out.iter_mut().zip(bits.words().get(first..).unwrap_or_default()) { *o = *w; }
                out
            };
            if let Some(s) = way {
                let add = low(s.range().0,to.base).wrapping_add(FIRST as u32);
                if several { s.deal(at,add,&mut ids); } else { s.lay(at,add,&mut ids); }
                if let Some(there) = &gaps { choose(&mut ids,&words(there),if several { Simd::from_array([4,5,6,7]) } else { Simd::splat(1) }); }
            }
            if let Some(lone) = &lone { tally(&mut to.rows.cells,&ids,&words(lone)); }
            // What `numbers` has now.
            let mut had = None;
            for (((a,t),c),base) in self.adds.iter().zip(&mut to.tallies).zip(&chosen).zip(bases) {
                if c.idle { continue; }
                let rows = words(c.rows.as_ref().unwrap_or(&keep));
                if rows.iter().all(|w| *w == 0) { continue; }
                if let Tally::Counts(n) | Tally::Missing(n) = t {
                    if way.is_some() { tally(&mut n.cells,&ids,&rows); }
                    else { let mut some = 0u32; for w in rows { some = some.wrapping_add(w.count_ones()); } n.put(1,i64::from(some)); }
                    continue;
                }
                let own = c.own.as_ref().map(|own| words(own));
                if had != Some((a.amount,*base)) || a.rest.is_some() { a.lay(columns,at,*base,own.as_ref().map(|w| w.as_slice()),&mut numbers); }
                had = Some((a.amount,*base)).filter(|_| a.rest.is_none());
                t.take(a,&ids,&numbers,&rows,*base,way.is_some(),several,self.scale(a));
            }
            at = at.saturating_add(LOT);
        }
    }

    /// The scale of the column that is added.
    fn scale(&self, a: &Add) -> u32 { match a.amount { Amount::Column(n) => self.columns.get(n).map_or(0,|c| c.1), _ => 0 } }
}

impl Add {
    /// Adds all rows of a block to the only group by what was counted when it was packed.
    /// Whether [`Add::counted`] can add the block's rows.
    fn known(&self, t: &Tally, columns: &[Slice]) -> bool {
        let (Amount::Column(n),None) = (self.amount,&self.mask) else { return false; };
        matches!(t,Tally::Cells(_) | Tally::Best(_)) && columns.get(n).map_or(false,|s| s.numbers() && s.total().is_some())
    }

    /// False if that doesn't say it.
    fn counted(&self, t: &mut Tally, columns: &[Slice]) -> bool {
        let (Amount::Column(n),None) = (self.amount,&self.mask) else { return false; };
        let Some((sum,count,low,high)) = columns.get(n).filter(|s| s.numbers()).and_then(|s| s.total()) else { return false; };
        match t {
            Tally::Cells(cells) => cells.sums.put(1,sum,count),
            Tally::Best(v) => if let Some(x) = v.get_mut(1).filter(|_| count != 0) { *x = if self.work == Work::Most { high.max(*x) } else { low.min(*x) }; },
            _ => return false,
        }
        true
    }
}

impl Tally {
    /// Adds numbers, each less `base`, for the rows whose bits are set.
    fn take(&mut self, a: &Add, ids: &[u32; LOT], numbers: &[u32; LOT], words: &[u64; WORDS], base: i64, many: bool, several: bool, scale: u32) {
        let mut count = 0u32;
        if !many { for w in words { count = count.wrapping_add(w.count_ones()); } }
        match self {
            Tally::Cells(c) => {
                if !many {
                    let sum = total(numbers,words);
                    c.sums.put(1,i128::from(sum).wrapping_add(i128::from(base).wrapping_mul(i128::from(count))),i64::from(count));
                } else if c.counts.cells.is_empty() {
                    pour(&mut c.cells,ids,numbers,ONE,words);
                } else {
                    pour(&mut c.cells,ids,numbers,0,words);
                    tally(&mut c.counts.cells,ids,words);
                }
            }
            Tally::Squares(s) => {
                let (sum,squares) = squares(numbers,words);
                s.add(i64::from(count),i128::from(sum),i128::from(squares),base);
            }
            Tally::Best(v) if !many => {
                let x = base.wrapping_add(i64::from(best(numbers,words,a.work == Work::Most)));
                if let Some(t) = v.get_mut(1) { *t = if a.work == Work::Most { x.max(*t) } else { x.min(*t) }; }
            }
            Tally::Best(_) | Tally::Mean(_) | Tally::Seen(_) => {
                let by = 10f64.powi(i32::try_from(scale).unwrap_or(0));
                for ((word,ids),numbers) in words.iter().zip(ids.chunks_exact(64)).zip(numbers.chunks_exact(64)) {
                    if let (Tally::Seen(s),u64::MAX) = (&mut *self,*word) {
                        for x in numbers { if let Some(b) = s.list.get_mut(*x as usize) { *b = 1; } }
                        continue;
                    }
                    let mut left = *word;
                    while left != 0 {
                        let n = left.trailing_zeros() as usize;
                        left &= left.wrapping_sub(1);
                        let (Some(g),Some(x)) = (ids.get(n),numbers.get(n)) else { break; };
                        match self {
                            Tally::Best(v) => if let Some(t) = v.get_mut(if several { *g as usize / LANES } else { *g as usize }) {
                                let x = base.wrapping_add(i64::from(*x));
                                *t = if a.work == Work::Most { x.max(*t) } else { x.min(*t) };
                            },
                            Tally::Mean(m) => m.add(base.wrapping_add(i64::from(*x)) as f64 / by),
                            Tally::Seen(s) => if let Some(b) = s.list.get_mut(*x as usize) { *b = 1; },
                            _ => {}
                        }
                    }
                }
            }
            Tally::Rows | Tally::Missing(_) | Tally::Counts(_) => {}
        }
    }
}

impl Swept {
    fn tally(a: &Add, places: usize) -> Tally {
        match (a.work,a.amount) {
            (Work::Count | Work::Sum,Amount::Same(_)) if a.mask.is_none() => Tally::Rows,
            (Work::Count,Amount::Column(_)) if a.mask.is_none() => Tally::Missing(Counts::new(places)),
            (Work::Count,_) => Tally::Counts(Counts::new(places)),
            (Work::Sum,_) => Tally::Cells(Cells::new(places)),
            (Work::Least,_) => Tally::Best(vec![i64::MAX; places]),
            (Work::Most,_) => Tally::Best(vec![i64::MIN; places]),
            (Work::Moments(Moments::Exact),_) => Tally::Squares(Squares::default()),
            (Work::Moments(Moments::Running),_) => Tally::Mean(Mean::default()),
            (Work::Distinct,_) => Tally::Seen(Seen::default()),
        }
    }

    /// Makes places for the numbers from `base` on.
    fn widen(&mut self, sweep: &Sweep, base: i64, places: usize) {
        if places == self.places && base == self.base { return; }
        let old = self.places;
        let before = if old == 0 { 0 } else { usize::try_from(self.base.wrapping_sub(base)).unwrap_or(0) };
        self.rows = self.rows.moved(old,before,places);
        for (a,t) in sweep.adds.iter().zip(&mut self.tallies) {
            match t {
                Tally::Missing(c) | Tally::Counts(c) => *c = c.moved(old,before,places),
                Tally::Cells(c) => *c = c.moved(old,before,places),
                Tally::Best(v) => {
                    let mut list = vec![if a.work == Work::Most { i64::MIN } else { i64::MAX }; places];
                    for (n,x) in v.iter().enumerate() { if let Some(o) = list.get_mut(shifted(n,before)) { *o = *x; } }
                    *v = list;
                }
                Tally::Rows | Tally::Squares(_) | Tally::Mean(_) | Tally::Seen(_) => {}
            }
        }
        self.base = base;
        self.places = places;
    }

    /// Adds what another thread has found. False if both together are too
    /// far apart, and then this one is of no use any more.
    pub fn unite(&mut self, sweep: &Sweep, other: Swept) -> bool {
        let mut other = other;
        if other.places == 0 { return true; }
        if self.places == 0 { *self = other; return true; }
        if sweep.way.is_some() {
            let end = |s: &Swept| s.base.saturating_add(i64::try_from(s.places.saturating_sub(FIRST)).unwrap_or(i64::MAX));
            let (from,to) = (self.base.min(other.base),end(self).max(end(&other)));
            let Some(size) = to.checked_sub(from).and_then(|n| usize::try_from(n).ok()).filter(|n| *n <= sweep.limit.saturating_mul(2)) else { return false; };
            self.widen(sweep,from,size.saturating_add(FIRST));
        }
        let before = usize::try_from(other.base.wrapping_sub(self.base)).unwrap_or(0);
        let mut places = Vec::with_capacity(other.places);
        for n in 1..other.places { places.push(u32::try_from(shifted(n,before)).unwrap_or(0)); }
        if other.places == self.places { for (x,y) in self.rows.cells.iter_mut().zip(&other.rows.cells) { *x = x.wrapping_add(*y); } }
        else { for n in 0..other.places { self.rows.put(shifted(n,before),other.rows.get(n)); } }
        for ((a,mine),theirs) in sweep.adds.iter().zip(&mut self.tallies).zip(&mut other.tallies) {
            match (mine,theirs) {
                (Tally::Missing(x),Tally::Missing(y)) | (Tally::Counts(x),Tally::Counts(y)) => for n in 0..other.places { x.put(shifted(n,before),y.get(n)); },
                (Tally::Cells(x),Tally::Cells(y)) => {
                    // Most often both have the same places, and only words.
                    if self.places == other.places && x.join(y) && y.sums.is_empty() { continue; }
                    x.flush(self.places);
                    y.flush(other.places);
                    x.fill(self.places);
                    x.sums.unite(&y.sums,&places);
                }
                (Tally::Best(x),Tally::Best(y)) => for (n,y) in y.iter().enumerate() {
                    if let Some(x) = x.get_mut(shifted(n,before)) { *x = if a.work == Work::Most { (*x).max(*y) } else { (*x).min(*y) }; }
                },
                (Tally::Squares(x),Tally::Squares(y)) => {
                    if y.count == 0 { continue; }
                    if x.count != 0 && x.base.checked_sub(y.base).map_or(true,|d| d.unsigned_abs() >= 1 << 31) { return false; }
                    x.add(y.count,y.sum,y.squares,y.base);
                }
                (Tally::Seen(x),Tally::Seen(y)) => {
                    if y.list.is_empty() { continue; }
                    let end = |s: &Seen| s.base.saturating_add(i64::try_from(s.list.len()).unwrap_or(i64::MAX)).saturating_sub(1);
                    let (low,high) = if x.list.is_empty() { (y.base,end(y)) } else { (x.base.min(y.base),end(x).max(end(y))) };
                    if high.checked_sub(low).and_then(|n| usize::try_from(n).ok()).map_or(true,|n| n > sweep.limit.saturating_mul(2)) { return false; }
                    x.reach(low,high);
                    let from = usize::try_from(y.base.wrapping_sub(x.base)).unwrap_or(0);
                    for (x,y) in x.list.iter_mut().skip(from).zip(&y.list) { *x |= *y; }
                }
                // Only one thread can add them in order.
                (Tally::Mean(_),Tally::Mean(y)) => if y.count != 0 { return false; },
                _ => {}
            }
        }
        true
    }

    /// All totals.
    pub fn finish(mut self, sweep: &Sweep) -> Outcome {
        let places = self.places;
        for t in &mut self.tallies { if let Tally::Cells(c) = t { c.flush(places); c.fill(places); } }
        let mut rows = Vec::with_capacity(places);
        let witness = self.witness.and_then(|n| match self.tallies.get(n) { Some(Tally::Cells(c)) => Some(c), _ => None });
        for n in 0..places { rows.push(self.rows.get(n).wrapping_add(witness.map_or(0,|c| c.sums.get(n).1))); }
        let mut totals = Vec::with_capacity(self.tallies.len());
        for (a,t) in sweep.adds.iter().zip(self.tallies) {
            totals.push(match t {
                Tally::Rows => if let (Work::Sum,Amount::Same(x)) = (a.work,a.amount) {
                    let mut sums = Sums::default();
                    for (n,count) in rows.iter().enumerate() { sums.grow(); sums.put(n,i128::from(x).wrapping_mul(i128::from(*count)),*count); }
                    Total::Sum(sums)
                } else { Total::Count(rows.clone()) },
                Tally::Missing(c) => Total::Count(rows.iter().enumerate().map(|(n,r)| r.wrapping_sub(c.get(n))).collect()),
                Tally::Counts(c) => { let mut list = Vec::with_capacity(places); for n in 0..places { list.push(c.get(n)); } Total::Count(list) }
                Tally::Cells(c) => Total::Sum(c.sums),
                Tally::Best(v) => {
                    let none = if a.work == Work::Most { i64::MIN } else { i64::MAX };
                    Total::Best(v.into_iter().map(|x| (x != none).then_some(x)).collect())
                }
                Tally::Squares(s) => { let (n,sum,squares) = s.finish(sweep.scale(a)); Total::Moments(n,sum,squares) }
                Tally::Mean(m) => Total::Moments(m.count,m.sum,m.squares),
                Tally::Seen(s) => {
                    let mut list = Vec::new();
                    for (n,b) in s.list.iter().enumerate() { if *b != 0 { list.push(s.base.wrapping_add(i64::try_from(n).unwrap_or(0))); } }
                    Total::Distinct(list)
                }
            });
        }
        Outcome { base: self.base,rows,totals }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, Maker};

    struct Dice(u64);
    impl Dice {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 20) % n
        }
    }

    type Values = Vec<Option<i64>>;

    /// Twigs of a table with columns that have so many numbers from their
    /// lows on, which `drift` moves from twig to twig, and a NULL in every so many rows.
    fn twigs(dice: &mut Dice, shapes: &[(i64,u64,i64,u64)], count: usize) -> Vec<(Vec<Arc<Packed>>,Vec<Values>)> {
        let mut out = Vec::new();
        for twig in 0..count {
            let mut edges = Vec::new();
            let mut lens = Vec::new();
            for _ in 0..3 { edges.push(lens.iter().sum::<usize>()); lens.push(dice.next(900) as usize + 1); }
            let (mut columns,mut values) = (Vec::new(),Vec::new());
            for (low,span,drift,none) in shapes {
                let (mut parts,mut all) = (Vec::new(),Vec::new());
                for (n,len) in lens.iter().enumerate() {
                    let mut maker = Maker::new();
                    for row in 0..*len {
                        // There is one number at least, and a block without NULLs.
                        let gap = *none != 0 && n != 1 && dice.next(*none) == 0;
                        if gap && row != 0 { maker.gap(false); all.push(None); continue; }
                        let x = low.wrapping_add(drift.wrapping_mul(twig as i64)).wrapping_add(dice.next(*span) as i64);
                        maker.whole(Type::Int8,0,x);
                        all.push(Some(x));
                    }
                    let Some(made) = maker.done() else { panic!("no column"); };
                    parts.push(Arc::new(made));
                }
                let Some(p) = Packed::of(&parts,&edges,&mut None) else { panic!("not packed"); };
                columns.push(Arc::new(p));
                values.push(all);
            }
            out.push((columns,values));
        }
        out
    }

    fn passes(checks: &[Check], row: &[Option<i64>]) -> bool {
        checks.iter().all(|c| match c {
            Check::Never => false,
            Check::There(n,without) => row.get(*n).copied().flatten().is_none() == *without,
            Check::Between(n,low,high) => row.get(*n).copied().flatten().map_or(false,|x| x >= *low && x <= *high),
            Check::But(n,x) => row.get(*n).copied().flatten().map_or(false,|v| v != *x),
            Check::Among(n,list,not) => row.get(*n).copied().flatten().map_or(false,|v| list.contains(&v) != *not),
            Check::Either(x,y) => passes(x,row) || passes(y,row),
        })
    }

    /// The number that a row adds, if it counts.
    fn amount(a: &Add, row: &[Option<i64>]) -> Option<i64> {
        let own = a.mask.as_ref().map_or(true,|m| m.split_last().map_or(false,|(last,before)| passes(last,row) && !before.iter().any(|l| passes(l,row))));
        if !own { return a.rest; }
        let of = |n: usize| row.get(n).copied().flatten();
        match a.amount { Amount::Same(x) => Some(x), Amount::Column(n) => of(n), Amount::Product(x,y,..) => Some(of(x)? * of(y)?) }
    }

    /// Compares a sweep by several threads' parts with a plain loop over all rows.
    fn compare(sweep: &Sweep, all: &[(Vec<Arc<Packed>>,Vec<Values>)], threads: usize) {
        let mut parts: Vec<Swept> = (0..threads).map(|_| sweep.begin()).collect();
        for (n,(columns,values)) in all.iter().enumerate() {
            let Some(part) = parts.get_mut(n % threads) else { panic!("no part"); };
            assert!(sweep.needs(part,columns).is_some());
            sweep.add(part,columns,values.first().map_or(0,|v| v.len()));
        }
        let mut parts = parts.into_iter();
        let Some(mut swept) = parts.next() else { panic!("no part"); };
        for p in parts { assert!(swept.unite(sweep,p)); }
        let out = swept.finish(sweep);
        let mut rows: Vec<Vec<Option<i64>>> = Vec::new();
        for (_,values) in all { for n in 0..values.first().map_or(0,|v| v.len()) { rows.push(values.iter().map(|v| v.get(n).copied().flatten()).collect()); } }
        rows.retain(|r| passes(&sweep.checks,r));
        let group = |r: &Vec<Option<i64>>| match sweep.way { None => 1, Some(w) => r.get(w).copied().flatten().map_or(1,|x| (x - out.base) as usize + 2) };
        let mut grouped: Vec<Vec<&Vec<Option<i64>>>> = vec![Vec::new(); out.rows.len()];
        for r in &rows { let Some(g) = grouped.get_mut(group(r)) else { panic!("no group"); }; g.push(r); }
        assert!(out.rows.first() == Some(&0) || sweep.way.is_some());
        assert!(out.totals.len() == sweep.adds.len());
        for (g,rows) in grouped.iter().enumerate().skip(1) {
            assert!(out.rows.get(g).copied() == Some(rows.len() as i64), "rows of {}", g);
            if g > 1 { assert!(out.number(g) == Some(out.base + g as i64 - 2)); }
            for (a,t) in sweep.adds.iter().zip(&out.totals) {
                let numbers: Vec<i64> = rows.iter().filter_map(|r| amount(a,r)).collect();
                match t {
                    Total::Count(v) => assert!(v.get(g).copied() == Some(numbers.len() as i64), "count {:?}", a),
                    Total::Sum(s) => assert!(s.get(g) == (numbers.iter().map(|x| i128::from(*x)).sum(),numbers.len() as i64), "sum {:?}", a),
                    Total::Best(v) => assert!(v.get(g).copied().flatten() == if a.work == Work::Most { numbers.iter().max().copied() } else { numbers.iter().min().copied() }),
                    Total::Moments(n,sum,squares) => {
                        let mean = numbers.iter().map(|x| *x as f64).sum::<f64>() / numbers.len().max(1) as f64;
                        let plain: f64 = numbers.iter().map(|x| (*x as f64 - mean) * (*x as f64 - mean)).sum();
                        assert!(*n == numbers.len() as i64 && *sum == numbers.iter().sum::<i64>() as f64);
                        assert!((*squares - plain).abs() <= plain.abs() * 1e-9 + 1e-6,"{} {}",squares,plain);
                    }
                    Total::Distinct(v) => {
                        let mut list = numbers.clone();
                        list.sort();
                        list.dedup();
                        assert!(*v == list);
                    }
                }
            }
        }
    }

    fn add(work: Work, amount: Amount) -> Add { Add { work,amount,mask: None,rest: None } }

    const ANY: (i64,i64) = (i64::MIN,i64::MAX);

    #[test]
    fn like_a_plain_loop() {
        let mut dice = Dice(11);
        // The group, two numbers, and one with a wide range; few groups and many.
        for (span,drift,none) in [(1,0,0),(9,0,0),(9,3,5),(700,0,3),(3000,500,0),(3000,-700,9)] {
            for (low,wide,gaps) in [(0,100_000u64,0),(-40,50,4),(-5_000_000_000,60_000,0),(7,1 << 23,6)] {
                let all = twigs(&mut dice,&[(-5,span,drift,none),(low,wide,0,gaps),(3,40,0,0)],7);
                let mid = low + wide as i64 / 2;
                let mask = Some(vec![vec![Check::Between(1,mid,i64::MAX)],vec![Check::Among(2,vec![4,9,11,30],true)]]);
                let adds = vec![
                    add(Work::Count,Amount::Same(1)),add(Work::Sum,Amount::Column(1)),add(Work::Count,Amount::Column(1)),
                    add(Work::Least,Amount::Column(1)),add(Work::Most,Amount::Column(1)),add(Work::Sum,Amount::Same(-7)),
                    Add { work: Work::Sum,amount: Amount::Column(1),mask: mask.clone(),rest: None },
                    Add { work: Work::Sum,amount: Amount::Column(1),mask: mask.clone(),rest: Some(low + 1) },
                    Add { work: Work::Sum,amount: Amount::Same(1),mask: mask.clone(),rest: Some(0) },
                    Add { work: Work::Count,amount: Amount::Column(1),mask: mask.clone(),rest: None },
                    Add { work: Work::Count,amount: Amount::Same(1),mask: mask.clone(),rest: None },
                    Add { work: Work::Most,amount: Amount::Column(1),mask,rest: None },
                ];
                for checks in [vec![],vec![Check::Between(1,low + wide as i64 / 9,i64::MAX),Check::But(2,5)],vec![Check::Between(2,5,6)],
                    vec![Check::Either(vec![Check::There(1,true)],vec![Check::Among(2,vec![3,4,5,20],false)])],vec![Check::Never]] {
                    for way in [Some(0),None] {
                        let mut adds = adds.clone();
                        if wide < 1 << 23 && low > -100 { adds.push(add(Work::Sum,Amount::Product(1,2,ANY.0,ANY.1))); }
                        if way.is_none() {
                            adds.push(add(Work::Moments(Moments::Exact),Amount::Column(1)));
                            adds.push(add(Work::Distinct,Amount::Column(0)));
                        }
                        let sweep = Sweep { columns: vec![(Type::Int8,0); 3],checks: checks.clone(),way,adds,limit: 1 << 18 };
                        for threads in [1,3] { compare(&sweep,&all,threads); }
                    }
                }
            }
        }
    }

    /// Without a sum of all rows somebody has to count them.
    #[test]
    fn single_totals() {
        let mut dice = Dice(5);
        let all = twigs(&mut dice,&[(100,50,20,4),(-9,300,1000,3)],9);
        for work in [Work::Count,Work::Sum,Work::Least,Work::Most] {
            for amount in [Amount::Same(4),Amount::Column(1)] {
                if matches!((work,amount),(Work::Least | Work::Most,Amount::Same(_))) { continue; }
                for way in [Some(0),None] {
                    compare(&Sweep { columns: vec![(Type::Int8,0); 2],checks: Vec::new(),way,adds: vec![add(work,amount)],limit: 1 << 12 },&all,2);
                }
            }
        }
        compare(&Sweep { columns: vec![(Type::Int8,0); 2],checks: vec![Check::There(1,false)],way: Some(0),adds: Vec::new(),limit: 1 << 12 },&all,2);
        for checks in [vec![],vec![Check::Between(0,100,120)]] {
            compare(&Sweep { columns: vec![(Type::Int8,0); 2],checks,way: None,adds: vec![add(Work::Distinct,Amount::Column(1)),add(Work::Moments(Moments::Running),Amount::Column(1))],limit: 1 << 14 },&all,1);
        }
    }

    /// Sums longer than one word holds beside their counts.
    #[test]
    fn words_that_fill_up() {
        let mut cells = Cells::new(3);
        let (mut sum,mut count) = (0i128,0i64);
        for n in 0..400u64 {
            let (low,high) = if n % 50 == 49 { (-(1 << 30),1 << 30) } else { (n as i64 % 3,(1 << 20) + n as i64) };
            cells.ready(3,low,high,8192);
            let split = cells.counts.cells.is_empty();
            for _ in 0..8192 {
                if let Some(c) = cells.cells.get_mut(9) { *c += super::low(high,cells.base) as u64 + if split { ONE } else { 0 }; }
                if !split { cells.counts.put(2,1); }
                sum += i128::from(high);
                count += 1;
            }
        }
        cells.flush(3);
        assert!(cells.sums.get(2) == (sum,count) && cells.sums.get(1) == (0,0));
    }

    #[test]
    fn what_it_leaves_to_others() {
        let mut dice = Dice(2);
        let all = twigs(&mut dice,&[(0,50,0,0),(i64::MIN,9,0,0),(0,1 << 40,0,0),(1 << 40,9,0,0)],1);
        let Some((columns,_)) = all.first() else { panic!("no twig"); };
        let sweep = |way,work,amount| Sweep { columns: vec![(Type::Int8,0); 4],checks: Vec::new(),way,adds: vec![add(work,amount)],limit: 1 << 12 };
        let takes = |s: &Sweep| s.needs(&s.begin(),columns).is_some();
        assert!(takes(&sweep(Some(0),Work::Sum,Amount::Column(1))) && takes(&sweep(Some(1),Work::Count,Amount::Same(1))));
        // The least number of all stands for none, and some are too far apart.
        assert!(!takes(&sweep(None,Work::Least,Amount::Column(1))));
        assert!(!takes(&sweep(None,Work::Sum,Amount::Column(2))) && !takes(&sweep(Some(2),Work::Count,Amount::Same(1))));
        assert!(!takes(&sweep(None,Work::Moments(Moments::Running),Amount::Column(1))));
        // Products that are too long for the column's type, or for any.
        assert!(takes(&sweep(None,Work::Sum,Amount::Product(0,0,0,i64::MAX))) && !takes(&sweep(None,Work::Sum,Amount::Product(0,0,0,100))));
        assert!(!takes(&sweep(None,Work::Sum,Amount::Product(3,3,i64::MIN,i64::MAX))));
        // Another type or scale than the first ones had.
        for other in [(Type::Int4,0),(Type::Int8,1)] {
            let mut s = sweep(Some(0),Work::Sum,Amount::Column(1));
            if let Some(c) = s.columns.get_mut(3) { *c = other; }
            assert!(!takes(&s));
        }
        // Groups too far from those that are there.
        let mut far = sweep(Some(0),Work::Count,Amount::Same(1));
        far.limit = 60;
        let mut swept = far.begin();
        far.add(&mut swept,columns,columns.first().map_or(0,|c| c.len()));
        let other = Column::repeated(Type::Int8,0,90,5);
        let Some(p) = Packed::of(&[Arc::new(other)],&[0],&mut None) else { panic!("not packed"); };
        assert!(far.needs(&swept,&vec![Arc::new(p); 4]).is_none());
        assert!(far.needs(&swept,&columns.clone()).is_some());
    }
}
