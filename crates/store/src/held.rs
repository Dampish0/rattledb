//! Pairs of a long load that come in no order. Each slab would change nearly
//! every leaf of the index. So they wait in memory, and are sorted and go in
//! together when the load ends or when they are too many. Until then nothing
//! may look into the index: `Txn::tree` refuses it.
use super::*;
use crate::bytes::Key;
use crate::leaves::{cut, Cut, Fresh, PairEntry};
use crate::slab_pairs::{Order, Pairs, Part, Whole};
use btree::Strip;
use std::sync::atomic::Ordering;

/// So many bytes of pairs may wait, for all indexes of a table.
const MOST: usize = if cfg!(test) { 1 << 18 } else { 256 << 20 };
/// About how many go into one undo record.
const PART: usize = if cfg!(test) { 1 << 14 } else { 1 << 20 };
/// How many samples are taken for each part. With more, they get more even.
const SAMPLES: usize = 32;

/// A set of hashes. Two keys with the same hash count as the same key, which
/// only makes a load look at its rows one by one.
#[derive(Default)]
pub(crate) struct Seen {
    /// Zero is a free place.
    slots: Vec<u64>,
    count: usize,
}

impl Seen {
    fn home(&self, mark: u64) -> usize { (mark as usize) & self.slots.len().saturating_sub(1) }

    fn has(&self, mark: u64) -> bool {
        let mark = mark.max(1);
        let mut at = self.home(mark);
        for _ in 0..self.slots.len() {
            match self.slots.get(at) { Some(0) | None => return false, Some(m) if *m == mark => return true, _ => {} }
            at = at.wrapping_add(1) & self.slots.len().saturating_sub(1);
        }
        false
    }

    /// Whether any of these is there.
    pub(crate) fn any(&self, marks: &[u64]) -> bool {
        for mark in marks { if self.has(*mark) { return true; } }
        false
    }

    fn put(&mut self, mark: u64) {
        let mark = mark.max(1);
        let mut at = self.home(mark);
        let last = self.slots.len().saturating_sub(1);
        for _ in 0..self.slots.len() {
            let Some(slot) = self.slots.get_mut(at) else { return; };
            if *slot == mark { return; }
            if *slot == 0 { *slot = mark; self.count = self.count.saturating_add(1); return; }
            at = at.wrapping_add(1) & last;
        }
    }

    fn add(&mut self, marks: &[u64]) {
        // No more than half full.
        let wanted = self.count.saturating_add(marks.len()).saturating_mul(2).max(1024).next_power_of_two();
        if wanted > self.slots.len() {
            let old = std::mem::replace(&mut self.slots, vec![0; wanted]);
            self.count = 0;
            for mark in old { if mark != 0 { self.put(mark); } }
        }
        for mark in marks { self.put(*mark); }
    }
}

/// What waits for one index.
pub(crate) struct Held {
    pub(crate) index: u32,
    phys: u32,
    columns: Arc<Vec<usize>>,
    /// The payload of an undo record without pairs.
    empty: Vec<u8>,
    runs: Vec<Part>,
    /// The keys that nobody else may have, of all that this load brought.
    pub(crate) seen: Seen,
    /// Whether that is all the index has.
    pub(crate) alone: bool,
    count: usize,
    size: usize,
}

/// Pairs in order, as the index and the image take them.
pub(crate) struct Sorted {
    pub(crate) parts: Vec<Part>,
    pub(crate) leaves: Vec<Cut<PairEntry>>,
}

/// How many pairs of a run come before this one.
fn below(run: &Strip<'_>, pair: Option<&[u8]>, none: usize) -> Result<usize, SqlError> {
    let Some(pair) = pair else { return Ok(none); };
    let (mut low, mut high) = (0usize, run.len());
    while low < high {
        let middle = low.saturating_add(high.saturating_sub(low) / 2);
        if run.pair(middle)? < pair { low = middle.saturating_add(1); } else { high = middle; }
    }
    Ok(low)
}

/// The first bytes of a pair, which nearly always decide.
fn head(pair: &[u8]) -> u64 {
    let mut head = [0u8; 8];
    for (to, from) in head.iter_mut().zip(pair) { *to = *from; }
    u64::from_be_bytes(head)
}

/// The pairs of all runs from `from` to before `to`.
fn sorted(empty: &[u8], runs: &[&Part], (from, to): (Option<&[u8]>, Option<&[u8]>), leaves: bool) -> Result<Sorted, SqlError> {
    let mut all: Vec<(u64, &[u8])> = Vec::new();
    for run in runs {
        let run = run.strip();
        for n in below(&run, from, 0)?..below(&run, to, run.len())? {
            let pair = run.pair(n)?;
            all.push((head(pair), pair));
        }
    }
    // It finds the runs that are in order already.
    all.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let mut parts = Vec::new();
    let mut part = Part { undo: empty.to_vec(), starts: Vec::new() };
    let mut entries = Vec::with_capacity(if leaves { all.len() } else { 0 });
    for (_, pair) in all {
        if !part.starts.is_empty() && part.undo.len().saturating_add(pair.len()).saturating_add(2) > PART {
            parts.push(std::mem::replace(&mut part, Part { undo: empty.to_vec(), starts: Vec::new() }));
        }
        part.starts.push(u32::try_from(part.undo.len()).map_err(|_| corrupt())?);
        part.undo.extend_from_slice(&u16::try_from(pair.len()).map_err(|_| corrupt())?.to_le_bytes());
        part.undo.extend_from_slice(pair);
        if !leaves { continue; }
        let (key, at) = pair.split_last_chunk::<6>().ok_or_else(corrupt)?;
        let [a, b, c, d, e, f] = *at;
        entries.push(Whole(((Key::of(key), (u32::from_be_bytes([a, b, c, d]), u16::from_be_bytes([e, f]))), ())));
    }
    if !part.starts.is_empty() { parts.push(part); }
    Ok(Sorted { parts, leaves: cut(entries) })
}

type Range<'a> = (Option<&'a [u8]>, Option<&'a [u8]>);

fn share(empty: &[u8], runs: &[&Part], leaves: bool, ranges: &[Range<'_>], slots: &mut [Option<Result<Sorted, SqlError>>]) {
    for (range, slot) in ranges.iter().zip(slots) { *slot = Some(sorted(empty, runs, *range, leaves)); }
}

/// All pairs of these runs in order. Up to `helpers` threads take a share.
pub(crate) fn merged(empty: &[u8], runs: &[&Part], helpers: usize, leaves: bool) -> Result<Vec<Sorted>, SqlError> {
    let (mut size, mut count) = (0usize, 0usize);
    for run in runs {
        size = size.saturating_add(run.undo.len());
        count = count.saturating_add(run.starts.len());
    }
    let parts = (size / (PART / 4 * 3)).saturating_add(1);
    let step = (count / parts.saturating_mul(SAMPLES)).max(1);
    let mut samples: Vec<&[u8]> = Vec::new();
    // Runs together count as one long one.
    let mut next = step / 2;
    for run in runs {
        let run = run.strip();
        while next < run.len() {
            samples.push(run.pair(next)?);
            next = next.saturating_add(step);
        }
        next = next.saturating_sub(run.len());
    }
    samples.sort();
    let mut ranges: Vec<Range<'_>> = Vec::new();
    let mut from = None;
    for sample in samples.iter().skip(SAMPLES).step_by(SAMPLES) {
        ranges.push((from, Some(*sample)));
        from = Some(*sample);
    }
    ranges.push((from, None));
    let mut made: Vec<Option<Result<Sorted, SqlError>>> = Vec::with_capacity(ranges.len());
    for _ in &ranges { made.push(None); }
    let each = ranges.len().div_ceil(helpers.saturating_add(1)).max(1);
    std::thread::scope(|s| {
        let mut shares = ranges.chunks(each).zip(made.chunks_mut(each));
        let own = shares.next();
        for (ranges, slots) in shares {
            // What a thread that can't be had leaves out is done below.
            let _ = std::thread::Builder::new().spawn_scoped(s, move || share(empty, runs, leaves, ranges, slots));
        }
        if let Some((ranges, slots)) = own { share(empty, runs, leaves, ranges, slots); }
    });
    let mut all = Vec::with_capacity(ranges.len());
    for (range, made) in ranges.iter().zip(made) {
        all.push(match made { Some(made) => made?, None => sorted(empty, runs, *range, leaves)? });
    }
    Ok(all)
}

impl Txn {
    /// Whether these pairs wait for others. The first of an empty index do,
    /// since nobody knows yet in what order the next ones come.
    fn waits(&mut self, order: &Order, pairs: &Pairs) -> Result<bool, SqlError> {
        let Some(first) = pairs.first()? else { return Ok(false); };
        if order.loose.load(Ordering::Relaxed) { return Ok(true); }
        if let Some(at) = self.held.iter().position(|h| h.index == pairs.index) {
            let rises = match self.held.get(at).and_then(|h| h.runs.last()) {
                Some(run) => run.strip().key(run.starts.len().saturating_sub(1))? < first,
                None => false,
            };
            if !rises { order.loose.store(true, Ordering::Relaxed); return Ok(true); }
            let held = self.held.swap_remove(at);
            self.release_pairs(held)?;
            return Ok(false);
        }
        let tree = self.bare_tree(pairs.index)?.1;
        if tree.is_empty()? { return Ok(true); }
        if tree.ends_before(first)? { return Ok(false); }
        order.loose.store(true, Ordering::Relaxed);
        Ok(true)
    }

    /// As `append_pairs`, or have them wait.
    pub(crate) fn hold_pairs(&mut self, order: &Order, places: &[u32], pairs: Pairs) -> Result<(), SqlError> {
        if !self.waits(order, &pairs)? { return self.append_pairs(places, pairs); }
        let marks = order.marks(&pairs)?;
        let at = match self.held.iter().position(|h| h.index == pairs.index) {
            Some(at) => at,
            None => {
                let alone = self.bare_tree(pairs.index)?.1.is_empty()?;
                let empty = crate::index::run(pairs.phys, &order.spec, std::iter::empty())?;
                self.held.push(Held { index: pairs.index, phys: pairs.phys, columns: pairs.columns.clone(), empty, runs: Vec::new(),
                    seen: Seen::default(), alone, count: 0, size: 0 });
                self.held.len().saturating_sub(1)
            }
        };
        let held = self.held.get_mut(at).ok_or_else(corrupt)?;
        if held.phys != pairs.phys { return Err(corrupt()); }
        held.seen.add(&marks);
        held.count = held.count.saturating_add(pairs.count);
        held.size = held.size.saturating_add(pairs.size);
        for mut part in pairs.parts {
            part.renumber(places)?;
            held.runs.push(part);
        }
        let all = self.held.iter().flat_map(|h| &h.runs).fold(0usize, |n, run| n.saturating_add(run.undo.len()));
        if all <= MOST { return Ok(()); }
        for mut held in std::mem::take(&mut self.held) {
            let next = Held { index: held.index, phys: held.phys, columns: held.columns.clone(), empty: held.empty.clone(), runs: Vec::new(),
                seen: std::mem::take(&mut held.seen), alone: held.alone, count: 0, size: 0 };
            self.release_pairs(held)?;
            self.held.push(next);
        }
        Ok(())
    }

    /// Put all pairs that wait into their indexes. A load does it at its end
    /// and before anything else happens to its table.
    pub fn settle_pairs(&mut self) -> Result<(), SqlError> {
        for held in std::mem::take(&mut self.held) { self.release_pairs(held)?; }
        Ok(())
    }

    fn release_pairs(&mut self, held: Held) -> Result<(), SqlError> {
        let Held { index, phys, columns, empty, runs, count, size, .. } = held;
        if runs.is_empty() { return Ok(()); }
        let (now, tree) = self.bare_tree(index)?;
        if now != phys { return Err(corrupt()); }
        let db = self.shared()?;
        let noted = self.journal.limit != 0 && !self.journal.overflowed();
        let runs: Vec<&Part> = runs.iter().collect();
        let made = merged(&empty, &runs, self.helpers, noted)?;
        drop(runs);
        let mut leaves = Vec::new();
        for sorted in made {
            // Whether they may be there was found out when they came.
            for part in sorted.parts { self.append_part(&db, &tree, part, &columns, &[])?; }
            leaves.extend(sorted.leaves);
        }
        if noted { self.journal.load(index, Fresh { rows: Vec::new(), pairs: vec![(index, leaves)] }, count, size); }
        Ok(())
    }
}
