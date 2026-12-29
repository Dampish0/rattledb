//! The pairs of a new index, on their way from the rows to the order of the
//! tree.
//!
//! Each thread that reads a part of the table keeps its pairs in a [`Pile`]:
//! a small entry for each with the first bytes of the key, and the longer keys
//! one after the other in one buffer. So nothing is allocated for a key, and
//! most comparisons need no look at it. The piles are sorted where they are
//! made. Then [`arranged`] cuts them all at the same keys and has several
//! threads merge what is between two cuts.
use crate::leaves::{Keys, KeysMaker};
use crate::txn::Stored;
use crate::{codec, corrupt, SqlError, Tid, Txn};
use btree::Spec;
use std::cmp::Ordering;
use std::sync::atomic::{AtomicUsize, Ordering as Memory};
use types::Value;

/// A key of at most so many bytes is all in its entry.
const SHORT: usize = 9;
/// Fewer entries than this are sorted by comparing them.
const FEW: usize = 96;
/// How many times a list is divided by some bits of its keys before the rest
/// is left to comparisons. It bounds the recursion.
const LEVELS: usize = 24;
/// The entries that are worth a range of their own, and so perhaps a thread.
const RANGE: usize = 16_384;
/// How many ranges there are for each thread: they aren't all equally long.
const EACH: usize = 4;
/// How many entries are looked at to find where a range ends.
const SAMPLES: usize = 24;
/// How many pairs are sorted or merged between two questions whether to go on.
const STEP: usize = 8192;
/// The same for rows that are read.
const ROWS: usize = 256;
/// How many keys are copied together.
const COPIED: usize = 128;

/// A pair of the index.
#[derive(Clone, Copy)]
struct Item {
    /// The eight bytes behind the first one of the key, zeros after its end.
    head: u64,
    /// Where the key starts in the buffer, if it is longer than `SHORT`: the
    /// lower and the upper bits.
    at: u32,
    block: u32,
    slot: u16,
    len: u16,
    /// The first byte of the key, which says whether the first value is NULL.
    mark: u8,
    above: u8,
    /// Whether any value is NULL.
    nulls: bool,
}

impl Item {
    fn tid(&self) -> Tid { (self.block, self.slot) }

    fn len(&self) -> usize { usize::from(self.len) }

    /// The key in the buffer. Nothing for a short one.
    #[inline]
    fn long<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        if self.len() <= SHORT { return &[]; }
        let from = (usize::from(self.above) << 32) | self.at as usize;
        bytes.get(from..from.saturating_add(self.len())).unwrap_or(&[])
    }

    /// What the entry doesn't have of the key.
    #[inline]
    fn rest<'a>(&self, bytes: &'a [u8]) -> &'a [u8] { self.long(bytes).get(SHORT..).unwrap_or(&[]) }

    /// How this key compares to one whose bytes may be in another buffer.
    #[inline]
    fn compare(&self, bytes: &[u8], other: &Item, others: &[u8]) -> Ordering {
        if self.mark != other.mark { return self.mark.cmp(&other.mark); }
        if self.head != other.head { return self.head.cmp(&other.head); }
        if self.len() > SHORT || other.len() > SHORT {
            let rest = self.rest(bytes).cmp(other.rest(others));
            if rest != Ordering::Equal { return rest; }
        }
        self.len.cmp(&other.len)
    }

    /// The order of the tree.
    #[inline]
    fn order(&self, bytes: &[u8], other: &Item, others: &[u8]) -> Ordering {
        match self.compare(bytes, other, others) {
            Ordering::Equal => self.tid().cmp(&other.tid()),
            unequal => unequal,
        }
    }
}

/// The eight bytes of a key from `from` on, zeros after its end.
#[inline]
fn word(key: &[u8], from: usize) -> u64 {
    let rest = key.get(from..).unwrap_or(&[]);
    if let Some(eight) = rest.first_chunk::<8>() { return u64::from_be_bytes(*eight); }
    let mut some = [0u8; 8];
    for (to, b) in some.iter_mut().zip(rest) { *to = *b; }
    u64::from_be_bytes(some)
}

/// Room for `count` more: an error if there is none, and not the end of the
/// server.
fn room<T>(all: &mut Vec<T>, count: usize) -> Result<(), SqlError> {
    all.try_reserve(count).map_err(|_| SqlError::new("53200", "out of memory".to_string()))
}

/// The pairs that one thread has found.
pub struct Pile {
    items: Vec<Item>,
    bytes: Vec<u8>,
    /// Whether they came in the order of the tree, and in that of the rows.
    sorted: bool,
    rising: bool,
}

impl Default for Pile {
    fn default() -> Pile { Pile::new(0) }
}

impl Pile {
    /// One with room for so many pairs.
    pub fn new(rows: usize) -> Pile { Pile { items: Vec::with_capacity(rows), bytes: Vec::new(), sorted: true, rising: true } }

    pub fn len(&self) -> usize { self.items.len() }

    pub fn is_empty(&self) -> bool { self.items.is_empty() }

    /// How long all keys are together.
    pub fn key_bytes(&self) -> usize { self.items.iter().fold(0usize, |n, i| n.saturating_add(i.len())) }

    /// Add the pair of a row whose key has these values.
    pub fn add(&mut self, spec: &Spec, values: &[Value], tid: Tid) -> Result<(), SqlError> {
        let from = self.bytes.len();
        self.bytes = spec.key_onto(std::mem::take(&mut self.bytes), values)?;
        self.close(from, tid, values.iter().any(Value::is_null))
    }

    /// Add the pair whose key `write` puts at the end of the buffer. It says
    /// whether a value is NULL, or None if it can't; then nothing is added.
    pub(crate) fn add_written(&mut self, tid: Tid, write: &mut dyn FnMut(&mut Vec<u8>) -> Option<bool>) -> Result<bool, SqlError> {
        let from = self.bytes.len();
        let Some(nulls) = write(&mut self.bytes) else {
            self.bytes.truncate(from);
            return Ok(false);
        };
        self.close(from, tid, nulls)?;
        Ok(true)
    }

    /// The buffer has a new key from `from` on.
    #[inline]
    fn close(&mut self, from: usize, (block, slot): Tid, nulls: bool) -> Result<(), SqlError> {
        let key = self.bytes.get(from..).unwrap_or(&[]);
        let large = || SqlError::new("54000", "too many index entries".to_string());
        let len = u16::try_from(key.len()).map_err(|_| large())?;
        let item = Item { head: word(key, 1), at: from as u32, block, slot, len, mark: key.first().copied().unwrap_or(0),
            above: u8::try_from(from >> 32).map_err(|_| large())?, nulls };
        if key.len() <= SHORT { self.bytes.truncate(from); }
        if let Some(last) = self.items.last() {
            if self.sorted && last.order(&self.bytes, &item, &self.bytes) == Ordering::Greater { self.sorted = false; }
            if last.tid() > item.tid() { self.rising = false; }
        }
        self.items.push(item);
        Ok(())
    }

    /// Bring them into the order of the tree. `go` says now and then whether
    /// to go on; after a no they are in no order.
    pub fn sort(&mut self, go: &dyn Fn() -> Result<(), SqlError>) -> Result<(), SqlError> {
        if self.sorted { return Ok(()); }
        let mut spare = Vec::new();
        room(&mut spare, self.items.len())?;
        spare.extend_from_slice(&self.items);
        let keys = Sorting { bytes: &self.bytes, rising: self.rising, go };
        keys.by_mark(&mut self.items, &mut spare)?;
        self.sorted = true;
        Ok(())
    }
}

/// What is done with a row whose key can't be taken from its bytes.
type Other<'a> = dyn FnMut(Tid, &mut Vec<Value>, &mut Pile) -> Result<(), SqlError> + 'a;

impl Txn {
    /// Add the pairs that an index of the columns `keys` has for all rows of
    /// `rel`, a table with `width` columns. `other` gets the rows that hold
    /// less than that or values of a rare type, decoded as far as the key
    /// needs it. `go` says before every few rows whether to go on.
    pub fn pile(&self, rel: u32, width: usize, keys: &[usize], spec: &Spec, pile: &mut Pile, go: &dyn Fn() -> Result<(), SqlError>,
        other: &mut Other<'_>) -> Result<(), SqlError> {
        let keep: Vec<bool> = (0..width).map(|n| keys.contains(&n)).collect();
        let of = self.part.map_or(1, |p| p.1).max(1);
        // The parts are about as long as each other.
        let rows = self.about(rel).map_or(0, |rows| rows.div_ceil(of).saturating_add(rows / 64));
        let mut values = Vec::new();
        let mut left = 0usize;
        self.visit_stored(rel, |tid, row| {
            if left == 0 {
                go()?;
                left = ROWS;
                // Most keys are about as long as the first ones. Who wants no
                // more than those gets no room for the others.
                if pile.items.len() == ROWS {
                    room(&mut pile.items, rows)?;
                    let size = pile.bytes.len() / ROWS;
                    room(&mut pile.bytes, size.saturating_mul(rows))?;
                }
            }
            left = left.saturating_sub(1);
            if let Stored::Bytes(bytes) = &row {
                if pile.add_written(tid, &mut |out| codec::spell(bytes, keys, &spec.columns, out))? { return Ok(true); }
            }
            row.values(&keep, &mut values)?;
            other(tid, &mut values, pile)?;
            Ok(true)
        })
    }
}

/// What sorting the entries of one pile takes beside them.
struct Sorting<'a> {
    bytes: &'a [u8],
    /// Whether entries are in the order of their rows. No step changes that
    /// for equal ones.
    rising: bool,
    go: &'a dyn Fn() -> Result<(), SqlError>,
}

impl Sorting<'_> {
    fn compared(&self, items: &mut [Item]) -> Result<(), SqlError> {
        items.sort_unstable_by(|a, b| a.order(self.bytes, b, self.bytes));
        Ok(())
    }

    /// The first byte has one of three values, and mostly the same.
    fn by_mark(&self, items: &mut [Item], spare: &mut [Item]) -> Result<(), SqlError> {
        let first = items.first().map_or(0, |i| i.mark);
        if items.iter().all(|i| i.mark == first) { return self.by_word(items, spare, 0, LEVELS); }
        // A stable sort, and only runs of the same byte are moved.
        items.sort_by_key(|i| i.mark);
        let (mut left, mut spare) = (items, spare);
        while let Some(mark) = left.first().map(|i| i.mark) {
            let count = left.partition_point(|i| i.mark <= mark).max(1);
            let (Some((some, others)), Some((room, more))) = (left.split_at_mut_checked(count), spare.split_at_mut_checked(count)) else { return Err(corrupt()); };
            self.by_word(some, room, 0, LEVELS)?;
            (left, spare) = (others, more);
        }
        Ok(())
    }

    /// Sort entries whose keys are the same up to word `at`, which is in the
    /// place of their first one. `spare` is as long as `items`.
    fn by_word(&self, items: &mut [Item], spare: &mut [Item], at: usize, left: usize) -> Result<(), SqlError> {
        if items.len() <= FEW || left == 0 { return self.compared(items); }
        let (mut any, mut every) = (0u64, u64::MAX);
        for i in items.iter() {
            any |= i.head;
            every &= i.head;
        }
        let vary = any ^ every;
        let below = left.saturating_sub(1);
        if vary == 0 { return self.behind(items, spare, at, below); }
        let top = 64u32.saturating_sub(vary.leading_zeros());
        let bits = if items.len() >= 1 << 15 { 11 } else { 8 };
        let span = top.saturating_sub(vary.trailing_zeros());
        let window = span.min(bits * 2);
        let shift = top.saturating_sub(window);
        if items.len() >= STEP { (self.go)()?; }
        // The lower bits first. A second pass keeps their order.
        if window > bits {
            scatter(items, spare, shift, bits);
            if items.len() >= STEP { (self.go)()?; }
            scatter(spare, items, shift.saturating_add(bits), window.saturating_sub(bits));
        } else {
            scatter(items, spare, shift, window);
            items.copy_from_slice(spare);
        }
        // What is the same in these bits.
        let (mut rest, mut spare, mut done) = (items, spare, 0usize);
        while let Some(first) = rest.first().map(|i| i.head.wrapping_shr(shift)) {
            let count = rest.iter().take_while(|i| i.head.wrapping_shr(shift) == first).count().max(1);
            let (Some((some, others)), Some((room, more))) = (rest.split_at_mut_checked(count), spare.split_at_mut_checked(count)) else { return Err(corrupt()); };
            if count > 1 {
                if span <= window { self.behind(some, room, at, below)?; } else { self.by_word(some, room, at, below)?; }
            }
            done = done.saturating_add(count);
            if done >= STEP {
                (self.go)()?;
                done = 0;
            }
            (rest, spare) = (others, more);
        }
        Ok(())
    }

    /// Sort entries that are the same in word `at`, too.
    fn behind(&self, items: &mut [Item], spare: &mut [Item], at: usize, left: usize) -> Result<(), SqlError> {
        let end = at.saturating_add(1).saturating_mul(8).saturating_add(1);
        let (mut least, mut most) = (usize::MAX, 0usize);
        for i in items.iter() {
            least = least.min(i.len());
            most = most.max(i.len());
        }
        // Nothing is left of any key.
        if most <= end && least == most && self.rising { return Ok(()); }
        if most <= end || items.len() <= FEW || left == 0 { return self.compared(items); }
        let first = items.first().map_or(0, |i| i.head);
        for i in items.iter_mut() { i.head = word(i.long(self.bytes), end); }
        self.by_word(items, spare, at.saturating_add(1), left)?;
        for i in items.iter_mut() { i.head = first; }
        Ok(())
    }
}

/// Copy the entries to `to` in the order of `bits` bits of their word, and as
/// they were where those are the same.
fn scatter(from: &[Item], to: &mut [Item], shift: u32, bits: u32) {
    let mut ends = [0usize; 1 << 11];
    let mask = 1u64.wrapping_shl(bits).wrapping_sub(1).min((1 << 11) - 1);
    for i in from {
        if let Some(n) = ends.get_mut((i.head.wrapping_shr(shift) & mask) as usize) { *n = n.saturating_add(1); }
    }
    let mut at = 0usize;
    for n in &mut ends {
        let start = at;
        at = at.saturating_add(*n);
        *n = start;
    }
    for i in from {
        let Some(n) = ends.get_mut((i.head.wrapping_shr(shift) & mask) as usize) else { continue; };
        if let Some(place) = to.get_mut(*n) { *place = *i; }
        *n = n.saturating_add(1);
    }
}

/// All pairs in the order of the tree.
#[derive(Default)]
pub struct Arranged {
    pub keys: Keys,
    /// The first row in that order whose key the next one has too, if equal
    /// keys were looked for. Then `keys` isn't complete.
    pub twin: Option<Tid>,
    /// The first row in that order with a NULL in its key.
    pub null: Option<Tid>,
}

/// Which pairs may not have the same key.
#[derive(Clone, Copy, PartialEq)]
pub enum Alone { None, WithoutNull, All }

/// An entry with the buffer of its pile.
type Known<'a> = (&'a Item, &'a [u8]);

/// What comes of the entries between two cuts.
struct Merged<'a> {
    keys: Keys,
    ends: Option<(Known<'a>, Known<'a>)>,
    twin: Option<Tid>,
    null: Option<Tid>,
}

/// The entries of each pile between two cuts, and its buffer.
type Runs<'a> = Vec<(&'a [Item], &'a [u8])>;

impl Alone {
    fn twins(self, a: Known<'_>, b: Known<'_>) -> bool {
        self != Alone::None && (self == Alone::All || !b.0.nulls) && a.0.compare(a.1, b.0, b.1) == Ordering::Equal
    }
}

/// Give the maker these pairs. The keys lie anywhere in the buffers, so the
/// processor has to wait for most of them. It can do that for several at once
/// when nothing else depends on them.
fn hand_over(some: &mut Vec<Known<'_>>, maker: &mut KeysMaker) {
    let mut seen = 0u8;
    for (item, bytes) in some.iter() {
        let key = item.long(bytes);
        seen ^= key.first().copied().unwrap_or(0) ^ key.last().copied().unwrap_or(0);
    }
    std::hint::black_box(seen);
    for (item, bytes) in some.drain(..) {
        if item.len() <= SHORT { maker.short(item.mark, item.head, item.len(), item.tid()); } else { maker.long(item.long(bytes), item.tid()); }
    }
}

/// Merge these runs, until two are twins.
fn merge<'a>(mut runs: Runs<'a>, alone: Alone, go: &dyn Fn() -> Result<(), SqlError>) -> Result<Merged<'a>, SqlError> {
    let count = runs.iter().fold(0usize, |n, r| n.saturating_add(r.0.len()));
    let mut maker = KeysMaker::new(count);
    let mut made = Merged { keys: Keys::default(), ends: None, twin: None, null: None };
    let mut last: Option<Known<'a>> = None;
    let mut first: Option<Known<'a>> = None;
    let mut left = STEP;
    let mut some: Vec<Known<'a>> = Vec::with_capacity(COPIED);
    runs.retain(|r| !r.0.is_empty());
    while !runs.is_empty() {
        if left == 0 {
            go()?;
            left = STEP;
        }
        left = left.saturating_sub(1);
        let mut least = 0usize;
        let mut best: Option<Known<'a>> = None;
        for (n, (items, bytes)) in runs.iter().enumerate() {
            let Some(item) = items.first() else { continue; };
            if best.map_or(true, |(b, others)| item.order(bytes, b, others) == Ordering::Less) {
                (least, best) = (n, Some((item, *bytes)));
            }
        }
        let Some(next) = best else { break; };
        if let Some((items, _)) = runs.get_mut(least) {
            *items = items.get(1..).unwrap_or(&[]);
            if items.is_empty() { runs.remove(least); }
        }
        if first.is_none() { first = Some(next); }
        if last.is_some_and(|l| alone.twins(l, next)) {
            made.twin = last.map(|l| l.0.tid());
            break;
        }
        if next.0.nulls && made.null.is_none() { made.null = Some(next.0.tid()); }
        some.push(next);
        if some.len() >= COPIED { hand_over(&mut some, &mut maker); }
        last = Some(next);
    }
    hand_over(&mut some, &mut maker);
    made.ends = first.zip(last);
    made.keys = maker.done();
    Ok(made)
}

/// The entries of all piles as runs of about the same number of pairs, each
/// range behind the one before.
fn ranges(piles: &[Pile], count: usize) -> Vec<Runs<'_>> {
    let size = piles.iter().fold(0usize, |n, p| n.saturating_add(p.len()));
    let step = (size / count.saturating_mul(SAMPLES).max(1)).max(1);
    let mut samples: Vec<Known<'_>> = Vec::new();
    // Piles together count as one long one.
    let mut next = step / 2;
    for pile in piles {
        while let Some(item) = pile.items.get(next) {
            samples.push((item, pile.bytes.as_slice()));
            next = next.saturating_add(step);
        }
        next = next.saturating_sub(pile.len());
    }
    samples.sort_unstable_by(|a, b| a.0.order(a.1, b.0, b.1));
    let mut left: Runs<'_> = piles.iter().map(|p| (p.items.as_slice(), p.bytes.as_slice())).collect();
    let mut all = Vec::with_capacity(count);
    let each = samples.len().div_ceil(count.max(1)).max(1);
    for (cut, others) in samples.iter().skip(each).step_by(each) {
        let mut some = Vec::with_capacity(left.len());
        for (items, bytes) in &mut left {
            let at = items.partition_point(|i| i.order(bytes, cut, others) == Ordering::Less);
            let (before, behind) = items.split_at_checked(at).unwrap_or((items, &[]));
            some.push((before, *bytes));
            *items = behind;
        }
        all.push(some);
    }
    all.push(left);
    all
}

type Slot<'a> = std::sync::Mutex<Option<Result<Merged<'a>, SqlError>>>;

/// Merge one range after the other that nobody else has taken.
fn share<'a>(ranges: &[Runs<'a>], next: &AtomicUsize, slots: &[Slot<'a>], alone: Alone, go: &(dyn Fn() -> Result<(), SqlError> + Sync)) {
    loop {
        let n = next.fetch_add(1, Memory::Relaxed);
        let (Some(runs), Some(slot)) = (ranges.get(n), slots.get(n)) else { return; };
        let made = merge(runs.clone(), alone, go);
        if let Ok(mut slot) = slot.lock() { *slot = Some(made); }
    }
}

/// The pairs of all these piles, each of which is sorted, in order. Up to
/// `helpers` threads take a share. `go` says now and then whether to go on.
/// The answer doesn't depend on how many piles or threads there are.
pub fn arranged(piles: &[Pile], helpers: usize, alone: Alone, go: &(dyn Fn() -> Result<(), SqlError> + Sync)) -> Result<Arranged, SqlError> {
    go()?;
    let size = piles.iter().fold(0usize, |n, p| n.saturating_add(p.len()));
    let threads = helpers.min(size / RANGE).saturating_add(1);
    let ranges = ranges(piles, if threads == 1 { 1 } else { threads.saturating_mul(EACH).min(size / RANGE).max(1) });
    let slots: Vec<Slot<'_>> = ranges.iter().map(|_| Slot::default()).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        let (ranges, slots, next) = (&ranges, &slots, &next);
        for _ in 1..threads {
            // Whoever is there does the work of a thread that can't be had.
            let _ = std::thread::Builder::new().spawn_scoped(s, move || share(ranges, next, slots, alone, go));
        }
        share(ranges, next, slots, alone, go);
    });
    let mut all = Arranged::default();
    let mut keys = Vec::with_capacity(slots.len());
    let mut last: Option<Known<'_>> = None;
    for (runs, slot) in ranges.iter().zip(slots) {
        let made = match slot.into_inner().ok().flatten() { Some(made) => made?, None => merge(runs.clone(), alone, go)? };
        if let Some((first, end)) = made.ends {
            if last.is_some_and(|l| alone.twins(l, first)) { all.twin = last.map(|l| l.0.tid()); }
            last = Some(end);
        }
        if all.null.is_none() { all.null = made.null; }
        if all.twin.is_none() { all.twin = made.twin; }
        if all.twin.is_some() { break; }
        keys.push(made.keys);
    }
    all.keys = Keys::joined(keys);
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use btree::Column;
    use types::Type;

    /// Numbers that look random and are the same each time.
    struct Dice(u64);

    impl Dice {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.0 ^ (self.0 >> 29)
        }
        fn below(&mut self, n: u64) -> u64 { (self.next() >> 8) % n.max(1) }
    }

    fn spec(columns: &[(Type, bool, bool)]) -> Spec {
        Spec { name: "i".to_string(), unique: false,
            columns: columns.iter().map(|&(ty, desc, nulls_first)| Column { ty, desc, nulls_first, short: Column::shortens(ty) }).collect() }
    }

    #[test]
    fn no_room_is_an_error() {
        let mut items: Vec<Item> = Vec::new();
        assert!(room(&mut items, usize::MAX / 64).map_err(|e| e.code == "53200") == Err(true));
        assert!(room(&mut items, 1000).is_ok() && items.capacity() >= 1000);
    }

    fn go() -> Result<(), SqlError> { Ok(()) }

    /// What the piles come to is what sorting the encoded keys gives, with the
    /// first twin and the first NULL, for any number of piles and threads.
    fn same(spec: &Spec, rows: &[Vec<Value>], tids: &[Tid]) {
        let mut plain: Vec<(Vec<u8>, Tid, bool)> = Vec::new();
        for (row, tid) in rows.iter().zip(tids) {
            let Ok(key) = spec.key(row) else { panic!("no key") };
            plain.push((key, *tid, row.iter().any(Value::is_null)));
        }
        plain.sort();
        let twin = |all: bool| plain.windows(2).find(|w| w[0].0 == w[1].0 && (all || !w[1].2)).map(|w| w[0].1);
        let null = plain.iter().find(|p| p.2).map(|p| p.1);
        for (parts, helpers) in [(1usize, 0usize), (1, 2), (3, 0), (3, 2), (7, 3)] {
            let mut piles = Vec::new();
            let size = rows.len().div_ceil(parts).max(1);
            for (rows, tids) in rows.chunks(size).zip(tids.chunks(size)) {
                let mut pile = Pile::default();
                for (row, tid) in rows.iter().zip(tids) { assert!(pile.add(spec, row, *tid).is_ok()); }
                assert!(pile.sort(&|| Ok(())).is_ok());
                piles.push(pile);
            }
            let Ok(all) = arranged(&piles, helpers, Alone::None, &go) else { panic!("nothing") };
            assert!(all.keys.len() == plain.len() && all.twin.is_none() && all.null == null);
            assert!(all.keys.bytes() == plain.iter().map(|p| p.0.len()).sum::<usize>());
            assert!(all.keys.iter().zip(&plain).all(|((key, tid), p)| key == p.0.as_slice() && tid == p.1));
            for (alone, nulls) in [(Alone::WithoutNull, false), (Alone::All, true)] {
                let Ok(all) = arranged(&piles, helpers, alone, &go) else { panic!("nothing") };
                assert!(all.twin == twin(nulls), "{} {}", parts, helpers);
            }
        }
    }

    fn tids(count: usize) -> Vec<Tid> { (0..count).map(|n| ((n / 100) as u32, (n % 100) as u16)).collect() }

    #[test]
    fn numbers_and_nulls() {
        let mut dice = Dice(1);
        for (count, below) in [(0usize, 9u64), (1, 9), (90, 9), (5000, 1 << 40), (70_000, 1 << 20), (70_000, 300), (120_000, u64::MAX)] {
            for (desc, first) in [(false, false), (true, true), (false, true)] {
                let mut rows = Vec::new();
                for _ in 0..count {
                    rows.push(vec![if dice.below(50) == 0 { Value::Null } else { Value::Int8(dice.below(below) as i64 - 1000) }]);
                }
                same(&spec(&[(Type::Int8, desc, first)]), &rows, &tids(count));
            }
        }
        // They come in order, and rows from behind.
        let rows: Vec<Vec<Value>> = (0..50_000).map(|n| vec![Value::Int4(n / 3)]).collect();
        same(&spec(&[(Type::Int4, false, false)]), &rows, &tids(50_000));
        let mut back = tids(50_000);
        back.reverse();
        same(&spec(&[(Type::Int4, false, false)]), &rows, &back);
    }

    /// Short keys of dates and timestamps, alone and beside others.
    #[test]
    fn times() {
        let mut dice = Dice(5);
        let mut moment = |date: bool| {
            let n = dice.below(20);
            if n == 0 { return Value::Null; }
            let near = dice.below(4000) as i64 - 2000;
            let (kind, bytes) = if date {
                let n = match n { 1 => i32::MIN, 2 => i32::MAX, _ => near as i32 };
                (types::TimeKind::Date, n.to_be_bytes().to_vec())
            } else {
                let n = match n { 1 => i64::MIN, 2 => i64::MAX, 3..=9 => near, _ => near * 86_400_000_123 };
                (types::TimeKind::Timestamptz, n.to_be_bytes().to_vec())
            };
            match types::Temporal::recv(kind, &bytes) { Ok(t) => Value::Temporal(t), Err(e) => panic!("{:?}", e) }
        };
        let rows: Vec<Vec<Value>> = (0..40_000).map(|_| vec![moment(false), moment(true)]).collect();
        for (desc, first) in [(false, false), (true, true), (true, false)] {
            same(&spec(&[(Type::Timestamptz, desc, first), (Type::Date, false, first)]), &rows, &tids(40_000));
        }
        let one: Vec<Vec<Value>> = rows.iter().map(|r| r.get(1..).unwrap_or(&[]).to_vec()).collect();
        same(&spec(&[(Type::Date, false, false)]), &one, &tids(40_000));
    }

    /// Keys that begin alike for one word or for many, and some that end
    /// where others go on.
    #[test]
    fn long_keys() {
        let mut dice = Dice(2);
        let texts = |dice: &mut Dice, long: bool| -> Value {
            let start = if long { "the same beginning of a name that goes on and on and on ".repeat(1 + dice.below(5) as usize) } else { "name ".to_string() };
            let mut s = format!("{}{}", start, dice.below(20_000));
            if dice.below(9) == 0 { s.push('\u{1}'); }
            if dice.below(9) == 0 { s.truncate(3); }
            Value::Text(s)
        };
        for long in [false, true] {
            let mut rows = Vec::new();
            for _ in 0..40_000 { rows.push(vec![texts(&mut dice, long)]); }
            same(&spec(&[(Type::Text, false, false)]), &rows, &tids(40_000));
            same(&spec(&[(Type::Text, true, true)]), &rows, &tids(40_000));
        }
        let mut rows = Vec::new();
        for _ in 0..40_000 {
            let small = Value::Int4(dice.below(4) as i32);
            rows.push(vec![if dice.below(9) == 0 { Value::Null } else { small }, texts(&mut dice, false), Value::Int4(dice.below(100) as i32)]);
        }
        same(&spec(&[(Type::Int4, true, false), (Type::Text, false, false), (Type::Int4, false, false)]), &rows, &tids(40_000));
        // One longer than any buffer that leaves share.
        let rows: Vec<Vec<Value>> = (0..700).map(|n| vec![Value::Text(format!("{}{}", "x".repeat(if n % 7 == 0 { 2000 } else { 30 }), n % 50))]).collect();
        same(&spec(&[(Type::Text, false, false)]), &rows, &tids(700));
    }

    /// It ends when the session is told to.
    #[test]
    fn stops() {
        let mut pile = Pile::default();
        for n in 0..100_000 { assert!(pile.add(&spec(&[(Type::Int4, false, false)]), &[Value::Int4(n)], (n as u32, 1)).is_ok()); }
        let calls = AtomicUsize::new(0);
        let stop = || if calls.fetch_add(1, Memory::Relaxed) < 3 { Ok(()) } else { Err(SqlError::new("57014", "canceled".to_string())) };
        for helpers in [0, 2] {
            calls.store(0, Memory::Relaxed);
            assert!(matches!(arranged(std::slice::from_ref(&pile), helpers, Alone::None, &stop), Err(e) if e.code == "57014"));
        }
        let mut mixed = Pile::default();
        for n in 0..100_000 { assert!(mixed.add(&spec(&[(Type::Int4, false, false)]), &[Value::Int4(n * 7919 % 100_003)], (n as u32, 1)).is_ok()); }
        calls.store(0, Memory::Relaxed);
        assert!(matches!(mixed.sort(&stop), Err(e) if e.code == "57014"));
    }
}
