//! Many new rows of a table with the pairs of its indexes as one edit of a
//! private set. INSERT … SELECT would else keep an edit and a change for each
//! row and pair, and have the leaves of the image's indexes copied for every
//! few of them, as keys mostly come in no order.
//!
//! Threads encode a share of the rows each and sort its pairs ([`Press`]).
//! Then the pairs of all shares are merged once. Anything unusual, such as a
//! key that is there already, leaves nothing done: the caller then writes the
//! rows one after the other and comes to the error, or waits, at the right one.
//!
//! The rows have names that follow each other, as private rows do. COMMIT
//! turns them into addresses and makes the pages before it takes the installer
//! lease (`prebuilt.rs`). Both rise alike, so the pairs keep their order.
use super::*;
use crate::bytes::Bytes;
use crate::erasures::Marks;
use crate::held::merged;
use crate::leaves::{cut, Cut, Fresh, PairEntry, RowEntry};
use crate::locks::{Claim, Scope};
use crate::private::Change;
use crate::run::{divided, Moved, Sorted, Together};
use crate::slab::Whole;
use crate::slab_pairs::Part;
use crate::txn::KeySource;
use btree::{NewPair, Spec};
use std::collections::BTreeSet;
use types::Value;

/// A thread gets at least so many rows.
const SHARE: usize = 2000;

/// An index of whole columns that has every row of its table.
pub struct PlainIndex {
    pub index: u32,
    pub columns: Vec<usize>,
    pub spec: Spec,
    /// Whether two rows with equal keys clash, and also if those have NULLs.
    pub clash: (bool, bool),
}

/// Makes new rows of a table ready, in any thread.
pub struct Press {
    rel: u32,
    xmin: u32,
    /// The number in the name of the first row.
    first: u32,
    plain: Vec<bool>,
    indexes: Vec<PlainIndex>,
}

/// A new row, with values that it gets as they are stored.
pub type NewRow<'a> = (&'a [Value], Option<&'a Kept>);

/// The pairs that some rows have in one index, in its order.
struct Run {
    pairs: Part,
    /// Which rows have a NULL in the key. Empty if none has.
    nulls: Vec<bool>,
}

/// The rows of one thread.
struct Pressed {
    rows: Vec<Cut<RowEntry>>,
    count: usize,
    size: usize,
    runs: Vec<Run>,
}

/// New rows of one table, with names, and their pairs.
pub struct Bulk {
    pub(crate) rel: u32,
    pub(crate) xmin: u32,
    first: u32,
    count: usize,
    /// How long the rows are together.
    size: usize,
    rows: Vec<Cut<RowEntry>>,
    pub(crate) keys: Vec<BulkKeys>,
}

/// The pairs of one index.
pub(crate) struct BulkKeys {
    pub index: u32,
    pub columns: Arc<Vec<usize>>,
    pub spec: Spec,
    pub(crate) clash: (bool, bool),
    /// As undo records have them, but for the index's file and the addresses.
    parts: Vec<Part>,
    leaves: Vec<Cut<PairEntry>>,
    /// By the place of the row, as in `Run`.
    nulls: Vec<bool>,
    /// The same by address, for rows that have one.
    voids: Option<Marks>,
}

/// The first bytes of a pair, which nearly always decide.
fn head(pair: &[u8]) -> u64 {
    let mut head = [0u8; 8];
    for (to, from) in head.iter_mut().zip(pair) { *to = *from; }
    u64::from_be_bytes(head)
}

/// The address at the end of a pair.
pub(crate) fn address(pair: &[u8]) -> Result<Tid, SqlError> {
    let [a, b, c, d, e, f] = *pair.last_chunk::<6>().ok_or_else(corrupt)?;
    Ok((u32::from_be_bytes([a, b, c, d]), u16::from_be_bytes([e, f])))
}

/// `pairs` in the order of the index.
pub(crate) fn arranged(pairs: &Part) -> Result<Part, SqlError> {
    let strip = pairs.strip();
    let mut all: Vec<(u64, &[u8])> = Vec::with_capacity(strip.len());
    for n in 0..strip.len() {
        let pair = strip.pair(n)?;
        all.push((head(pair), pair));
    }
    all.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let mut made = Part { undo: Vec::with_capacity(pairs.undo.len()), starts: Vec::with_capacity(all.len()) };
    for (_, pair) in all {
        made.starts.push(u32::try_from(made.undo.len()).map_err(|_| corrupt())?);
        made.undo.extend_from_slice(&u16::try_from(pair.len()).map_err(|_| corrupt())?.to_le_bytes());
        made.undo.extend_from_slice(pair);
    }
    Ok(made)
}

/// Add the pair of a row to those of an index.
pub(crate) fn pair_onto(pairs: &mut Part, spec: &Spec, key: &[Value], tid: Tid) -> Result<(), SqlError> {
    let from = pairs.undo.len();
    let start = u32::try_from(from).map_err(|_| corrupt())?;
    pairs.undo.extend_from_slice(&[0; 2]);
    let mut undo = spec.key_onto(std::mem::take(&mut pairs.undo), key)?;
    undo.extend_from_slice(&tid.0.to_be_bytes());
    undo.extend_from_slice(&tid.1.to_be_bytes());
    let len = undo.len().saturating_sub(from).saturating_sub(2);
    *undo.get_mut(from..).and_then(|b| b.first_chunk_mut::<2>()).ok_or_else(corrupt)? = u16::try_from(len).map_err(|_| corrupt())?.to_le_bytes();
    pairs.undo = undo;
    pairs.starts.push(start);
    Ok(())
}

struct Share<'a> { press: &'a Press, at: usize, rows: &'a [NewRow<'a>] }

fn pressed(_: u32, share: &Share<'_>) -> Result<Pressed, SqlError> { share.press.run(share.at, share.rows) }

impl Press {
    /// Make these rows ready, the first of which is the `at`th of all.
    fn run(&self, at: usize, rows: &[NewRow<'_>]) -> Result<Pressed, SqlError> {
        let mut entries = Vec::with_capacity(rows.len());
        let mut size = 0usize;
        let mut runs: Vec<Run> = self.indexes.iter()
            .map(|_| Run { pairs: Part { undo: Vec::new(), starts: Vec::with_capacity(rows.len()) }, nulls: Vec::new() }).collect();
        let mut key: Vec<Value> = Vec::new();
        let mut retry = codec::Retry::default();
        for (n, (row, kept)) in rows.iter().enumerate() {
            let place = u32::try_from(at.saturating_add(n)).map_err(|_| corrupt())?;
            let name = (self.first.checked_add(place).ok_or_else(corrupt)?, u16::MAX);
            let bytes = match kept {
                Some(kept) => codec::encode_kept(row, self.xmin, &self.plain, kept, &mut retry)?,
                None => codec::encode_stamped(row, self.xmin, &self.plain)?,
            };
            // A longer one takes several tuples and goes in by itself.
            if bytes.len().saturating_add(4) > storage::heap_page::MAX_TUPLE_SIZE { return Err(corrupt()); }
            size = size.saturating_add(bytes.len());
            // The image numbers it.
            entries.push(Whole((name, (0, 0, Bytes::whole(Arc::new(bytes))))));
            for (index, run) in self.indexes.iter().zip(runs.iter_mut()) {
                key.clear();
                for column in &index.columns { key.push(row.get(*column).ok_or_else(corrupt)?.clone()); }
                if key.iter().any(|v| v.is_null()) {
                    run.nulls.resize(rows.len(), false);
                    if let Some(null) = run.nulls.get_mut(n) { *null = true; }
                }
                pair_onto(&mut run.pairs, &index.spec, &key, name)?;
            }
        }
        for run in &mut runs { run.pairs = arranged(&run.pairs)?; }
        Ok(Pressed { rows: cut(entries), count: rows.len(), size, runs })
    }

    /// All rows, by up to `helpers` threads beside this one. An error only
    /// says that they have to be written one by one.
    pub fn bulk(self, rows: &[NewRow<'_>], helpers: usize) -> Result<Option<Arc<Bulk>>, SqlError> {
        let size = rows.len().div_ceil(helpers.saturating_add(1)).max(SHARE);
        let mut work = Vec::new();
        for (n, rows) in rows.chunks(size).enumerate() { work.push(Share { press: &self, at: n.saturating_mul(size), rows }); }
        let mut parts = Vec::with_capacity(work.len());
        for made in divided(helpers, 1, 0, &work, pressed) { parts.push(made?); }
        drop(work);
        let (mut count, mut size) = (0usize, 0usize);
        let (mut leaves, mut runs): (Vec<Cut<RowEntry>>, Vec<(Vec<Part>, Vec<bool>)>) = (Vec::new(), Vec::new());
        for _ in &self.indexes { runs.push((Vec::with_capacity(parts.len()), Vec::new())); }
        for part in parts {
            for ((all, nulls), run) in runs.iter_mut().zip(part.runs) {
                if !run.nulls.is_empty() {
                    nulls.resize(count, false);
                    nulls.extend(run.nulls);
                }
                all.push(run.pairs);
            }
            leaves.extend(part.rows);
            count = count.saturating_add(part.count);
            size = size.saturating_add(part.size);
        }
        let mut keys = Vec::with_capacity(runs.len());
        for (index, (runs, mut nulls)) in self.indexes.into_iter().zip(runs) {
            if !nulls.is_empty() { nulls.resize(count, false); }
            let (mut parts, mut leaves) = (Vec::new(), Vec::new());
            let runs: Vec<&Part> = runs.iter().collect();
            for sorted in merged(&[], &runs, helpers, true)? {
                parts.extend(sorted.parts);
                leaves.extend(sorted.leaves);
            }
            let PlainIndex { index, columns, spec, clash } = index;
            keys.push(BulkKeys { index, columns: Arc::new(columns), spec, clash, parts, leaves, nulls, voids: None });
        }
        let all = Bulk { rel: self.rel, xmin: self.xmin, first: self.first, count, size, rows: leaves, keys };
        for keys in &all.keys { if !keys.distinct(all.first)? { return Ok(None); } }
        Ok(Some(Arc::new(all)))
    }
}

/// The rows that a statement has written in several edits from the `n`th on,
/// as one, and where they end. An index then gets its new pairs once.
pub(crate) fn joined(log: &[Change], edits: &[(CommandId, Edit)], n: usize, helpers: usize) -> Result<(Arc<Bulk>, usize), SqlError> {
    let (Some(Change::Bulk(_, first)), Some((command, _))) = (log.get(n), edits.get(n)) else { return Err(corrupt()); };
    let mut all = vec![first];
    let (mut end, mut count, mut size) = (n.saturating_add(1), first.count, first.size);
    while let (Some(Change::Bulk(_, next)), Some((c, _))) = (log.get(end), edits.get(end)) {
        if c != command || !first.goes_on(count, next) { break; }
        count = count.saturating_add(next.count);
        size = size.saturating_add(next.size);
        all.push(next);
        end = end.saturating_add(1);
    }
    if all.len() == 1 { return Ok((first.clone(), end)); }
    let mut keys = Vec::with_capacity(first.keys.len());
    for (at, one) in first.keys.iter().enumerate() {
        let (mut runs, mut nulls, mut before): (Vec<&Part>, Vec<bool>, usize) = (Vec::new(), Vec::new(), 0);
        for bulk in &all {
            let part = bulk.keys.get(at).ok_or_else(corrupt)?;
            runs.extend(&part.parts);
            if !part.nulls.is_empty() {
                nulls.resize(before, false);
                nulls.extend(&part.nulls);
            }
            before = before.saturating_add(bulk.count);
        }
        if !nulls.is_empty() { nulls.resize(count, false); }
        let (mut parts, mut leaves) = (Vec::new(), Vec::new());
        for sorted in merged(&[], &runs, helpers, true)? {
            parts.extend(sorted.parts);
            leaves.extend(sorted.leaves);
        }
        keys.push(BulkKeys { index: one.index, columns: one.columns.clone(), spec: one.spec.clone(), clash: one.clash, parts, leaves, nulls, voids: None });
    }
    let mut rows = Vec::new();
    for bulk in &all { rows.extend(bulk.rows.iter().cloned()); }
    Ok((Arc::new(Bulk { rel: first.rel, xmin: first.xmin, first: first.first, count, size, rows, keys }), end))
}

impl BulkKeys {
    /// New pairs of rows that are there already.
    pub(crate) fn turned(index: &PlainIndex, parts: Vec<Part>, leaves: Vec<Cut<PairEntry>>, voids: Option<Marks>) -> BulkKeys {
        BulkKeys { index: index.index, columns: Arc::new(index.columns.clone()), spec: index.spec.clone(), clash: index.clash, parts, leaves, nulls: Vec::new(), voids }
    }

    fn null(&self, first: u32, tid: Tid) -> bool {
        if let Some(voids) = &self.voids { return voids.has(tid); }
        !self.nulls.is_empty() && self.nulls.get(tid.0.wrapping_sub(first) as usize).copied().unwrap_or(true)
    }

    /// The keys that nobody else may have, in rising order.
    fn alone(&self, first: u32) -> Result<Vec<&[u8]>, SqlError> { Ok(self.alone_at(first)?.into_iter().map(|k| k.0).collect()) }

    /// The same with the row of each.
    pub(crate) fn alone_at(&self, first: u32) -> Result<Vec<(&[u8], Tid)>, SqlError> {
        let mut all = Vec::new();
        if !self.clash.0 { return Ok(all); }
        for part in &self.parts {
            let strip = part.strip();
            for n in 0..strip.len() {
                let tid = address(strip.pair(n)?)?;
                if !self.clash.1 && self.null(first, tid) { continue; }
                all.push((strip.key(n)?, tid));
            }
        }
        Ok(all)
    }

    /// The first and the last key.
    fn ends(&self) -> Result<Option<(&[u8], &[u8])>, SqlError> {
        let (Some(first), Some(last)) = (self.parts.first(), self.parts.last()) else { return Ok(None); };
        let last = last.strip();
        Ok(Some((first.strip().key(0)?, last.key(last.len().saturating_sub(1))?)))
    }

    pub(crate) fn distinct(&self, first: u32) -> Result<bool, SqlError> { Ok(!self.alone(first)?.windows(2).any(|w| matches!(w, [a, b] if a == b))) }

    /// Whether one of the rows has this key.
    fn has(&self, key: &[u8]) -> Result<bool, SqlError> {
        // The first part that ends with it or behind it.
        for part in &self.parts {
            let strip = part.strip();
            let Some(last) = strip.len().checked_sub(1) else { continue; };
            if strip.key(last)? < key { continue; }
            let (mut low, mut high) = (0usize, last);
            while low < high {
                let middle = low.saturating_add(high.saturating_sub(low) / 2);
                if strip.key(middle)? < key { low = middle.saturating_add(1); } else { high = middle; }
            }
            return Ok(strip.key(low)? == key);
        }
        Ok(false)
    }

    /// The pairs for the index in the file `phys`, once it is known where the
    /// rows go: the one with the name `first` to the first of `tids`.
    pub(crate) fn placed(&self, phys: u32, spec: &Spec, helpers: usize, first: u32, tids: &[Tid]) -> Result<Sorted, SqlError> {
        self.put(phys, spec, helpers, To::Names(first, tids))
    }

    /// The same for rows of table `rel` that were there before.
    pub(crate) fn settled(&self, phys: u32, spec: &Spec, helpers: usize, moved: &Moved, rel: u32) -> Result<Sorted, SqlError> {
        if !moved.any(rel) { return self.put(phys, spec, helpers, To::Same); }
        self.put(phys, spec, helpers, To::Moved(moved, rel))?.again(phys, spec, &self.columns)
    }

    fn put(&self, phys: u32, spec: &Spec, helpers: usize, to: To<'_>) -> Result<Sorted, SqlError> {
        let header = crate::index::run(phys, spec, std::iter::empty())?;
        let work: Vec<Placing<'_>> = self.parts.iter().map(|part| Placing { keys: self, part, header: &header, unique: spec.unique, to }).collect();
        let mut made = Vec::with_capacity(work.len());
        for part in divided(helpers, 1, 0, &work, placed) { made.push(part?); }
        Sorted::of(made)
    }

    /// The same for the image.
    pub(crate) fn leaves_at(&self, helpers: usize, first: u32, tids: &[Tid]) -> Result<Vec<Cut<PairEntry>>, SqlError> {
        let work: Vec<Hanging<'_, PairEntry>> = self.leaves.chunks(LEAVES).map(|leaves| Hanging { leaves, first, tids }).collect();
        let mut all = Vec::with_capacity(self.leaves.len());
        for some in divided(helpers, 1, 0, &work, pairs_at) { all.extend(some?); }
        Ok(all)
    }
}

/// So many leaves get their addresses together.
const LEAVES: usize = 256;

/// Where the rows of some pairs are.
#[derive(Clone, Copy)]
enum To<'a> {
    /// They have names from this one on, and these addresses.
    Names(u32, &'a [Tid]),
    /// Where the pairs say.
    Same,
    /// There too, but for those of this table that are noted.
    Moved(&'a Moved, u32),
}

struct Placing<'a> { keys: &'a BulkKeys, part: &'a Part, header: &'a [u8], unique: bool, to: To<'a> }

/// Some pairs of an index with the undo record that they need.
pub(crate) type Placed = (Vec<NewPair>, Vec<u8>, KeySource);

fn at(first: u32, tids: &[Tid], name: Tid) -> Result<Tid, SqlError> {
    tids.get(name.0.checked_sub(first).ok_or_else(corrupt)? as usize).copied().ok_or_else(corrupt)
}

fn placed(_: u32, job: &Placing<'_>) -> Result<Placed, SqlError> {
    let strip = job.part.strip();
    let mut undo = Vec::with_capacity(job.header.len().saturating_add(job.part.undo.len()));
    undo.extend_from_slice(job.header);
    let mut pairs = Vec::with_capacity(strip.len());
    for n in 0..strip.len() {
        let pair = strip.pair(n)?;
        let name = address(pair)?;
        let (first, tid) = match job.to {
            To::Names(first, tids) => (first, at(first, tids, name)?),
            To::Same => (0, name),
            To::Moved(moved, rel) => (0, moved.find(rel, name).unwrap_or(name)),
        };
        undo.extend_from_slice(&u16::try_from(pair.len()).map_err(|_| corrupt())?.to_le_bytes());
        undo.extend_from_slice(strip.key(n)?);
        undo.extend_from_slice(&tid.0.to_be_bytes());
        undo.extend_from_slice(&tid.1.to_be_bytes());
        pairs.push(NewPair::copied(strip.key(n)?, tid, job.unique && !job.keys.null(first, name)));
    }
    Ok((pairs, undo, KeySource::Rows(job.keys.columns.clone())))
}

struct Hanging<'a, T: crate::leaves::Entry> { leaves: &'a [Cut<T>], first: u32, tids: &'a [Tid] }

fn pairs_at(_: u32, job: &Hanging<'_, PairEntry>) -> Result<Vec<Cut<PairEntry>>, SqlError> {
    let mut all = job.leaves.to_vec();
    for pair in all.iter_mut().flat_map(|leaf| Arc::make_mut(&mut leaf.items)) { pair.0.1 = at(job.first, job.tids, pair.0.1)?; }
    Ok(all)
}

fn rows_at(_: u32, job: &Hanging<'_, RowEntry>) -> Result<Vec<Cut<RowEntry>>, SqlError> {
    let mut all = job.leaves.to_vec();
    for row in all.iter_mut().flat_map(|leaf| Arc::make_mut(&mut leaf.items)) { row.0 = at(job.first, job.tids, row.0)?; }
    Ok(all)
}

impl Bulk {
    /// Only new pairs, of rows that are there already.
    pub(crate) fn turned(rel: u32, xmin: u32, keys: Vec<BulkKeys>) -> Bulk { Bulk { rel, xmin, first: 0, count: 0, size: 0, rows: Vec::new(), keys } }

    pub fn count(&self) -> usize { self.count }

    /// Whether `next` has the rows after the first `count` from here on, for
    /// the same indexes.
    fn goes_on(&self, count: usize, next: &Bulk) -> bool {
        next.rel == self.rel && next.xmin == self.xmin && u32::try_from(count).ok().and_then(|n| self.first.checked_add(n)) == Some(next.first)
            && next.keys.len() == self.keys.len() && next.keys.iter().zip(&self.keys).all(|(a, b)| a.index == b.index)
    }

    pub(crate) fn size(&self) -> usize { self.size }

    /// How many rows and pairs it has.
    pub(crate) fn edits(&self) -> usize { self.count.saturating_mul(self.keys.len().saturating_add(1)) }

    pub(crate) fn first(&self) -> u32 { self.first }

    pub fn names(&self) -> Vec<Tid> { (self.first..).take(self.count).map(|n| (n, u16::MAX)).collect() }

    /// About what it takes in memory.
    pub(crate) fn held(&self) -> usize {
        let rows = self.size.saturating_add(self.count.saturating_mul(std::mem::size_of::<RowEntry>()));
        self.keys.iter().flat_map(|k| &k.parts).fold(rows, |n, part| {
            n.saturating_add(part.undo.len().saturating_mul(2)).saturating_add(part.starts.len().saturating_mul(4 + std::mem::size_of::<PairEntry>()))
        })
    }

    /// What the image gets: rows without numbers, and the pairs.
    pub(crate) fn fresh(&self) -> Fresh {
        Fresh { rows: self.rows.clone(), pairs: self.keys.iter().map(|k| (k.index, k.leaves.clone())).collect() }
    }

    /// The encoded rows.
    pub(crate) fn rows(&self) -> impl Iterator<Item=&Bytes> + '_ { self.rows.iter().flat_map(|part| part.items.iter()).map(|row| &row.1.2) }

    /// The rows for the image, once they have addresses.
    pub(crate) fn leaves_at(&self, helpers: usize, tids: &[Tid]) -> Result<Vec<Cut<RowEntry>>, SqlError> {
        let work: Vec<Hanging<'_, RowEntry>> = self.rows.chunks(LEAVES).map(|leaves| Hanging { leaves, first: self.first, tids }).collect();
        let mut all = Vec::with_capacity(self.rows.len());
        for some in divided(helpers, 1, 0, &work, rows_at) { all.extend(some?); }
        Ok(all)
    }

    /// Whether one of its rows locks this key of a unique index.
    pub(crate) fn has_key(&self, index: u32, key: &[u8]) -> Result<bool, SqlError> {
        match self.keys.iter().find(|k| k.index == index) { Some(keys) => keys.has(key), None => Ok(false) }
    }

    /// Whether one of its rows and one of `other` have the same key in this
    /// index. Loads side by side mostly have keys of their own range.
    pub(crate) fn shares(&self, other: &Bulk, index: u32) -> Result<bool, SqlError> {
        let of = |bulk: &Bulk| bulk.keys.iter().position(|k| k.index == index);
        let (Some(mine), Some(theirs)) = (of(self).and_then(|n| self.keys.get(n)), of(other).and_then(|n| other.keys.get(n))) else { return Ok(false); };
        let (Some(a), Some(b)) = (mine.ends()?, theirs.ends()?) else { return Ok(false); };
        if a.1 < b.0 || b.1 < a.0 { return Ok(false); }
        let (mine, theirs) = (mine.alone(self.first)?, theirs.alone(other.first)?);
        let mut theirs = theirs.into_iter().peekable();
        for key in mine {
            while theirs.next_if(|k| *k < key).is_some() {}
            if theirs.peek() == Some(&key) { return Ok(true); }
        }
        Ok(false)
    }

    /// The keys that its rows lock in this index.
    pub(crate) fn keys_in(&self, index: u32) -> Result<Vec<Vec<u8>>, SqlError> {
        let Some(keys) = self.keys.iter().find(|k| k.index == index) else { return Ok(Vec::new()); };
        Ok(keys.alone(self.first)?.into_iter().map(|key| key.to_vec()).collect())
    }

    /// The same as changes of single rows and pairs.
    pub(crate) fn singly(&self) -> Result<Vec<Change>, SqlError> {
        let mut all = Vec::with_capacity(self.edits());
        for (name, bytes) in self.names().into_iter().zip(self.rows()) {
            let bytes = Arc::new(bytes.as_slice().to_vec());
            let row = decode_row(&bytes)?;
            all.push(Change::Row(self.rel, name, true, Some(bytes)));
            for keys in &self.keys {
                let mut key = Vec::with_capacity(keys.columns.len());
                for column in keys.columns.iter() { key.push(row.get(*column).cloned().unwrap_or(Value::Null)); }
                all.push(Change::Pair(self.rel, keys.index, name, Arc::new(key), true));
            }
        }
        Ok(all)
    }
}

impl Txn {
    /// Get ready to put many new rows into a table that `gathers`, whose
    /// indexes are these. None on the serialized path, which writes them as
    /// they come.
    pub fn press(&self, rel: u32, indexes: Vec<PlainIndex>) -> Result<Option<Press>, SqlError> {
        if !self.private.enabled || self.private.withheld || !self.gathers(rel) { return Ok(None); }
        // A snapshot that reads the store has a transaction's rows one by one.
        if self.snapshot.as_ref().map_or(false, crate::SnapshotGuard::is_live) { return Ok(None); }
        let first = self.next_name()?;
        Ok(Some(Press { rel, xmin: self.row_xid()?, first, plain: self.plain_columns(rel).to_vec(), indexes }))
    }

    /// How many bytes of rows may wait to be written together.
    pub fn waiting_room(&self) -> usize { self.journal.limit / 32 }

    /// Whether no index has a key of these rows that it may not have twice.
    pub(crate) fn bulk_fits(&self, new: &Bulk) -> Result<bool, SqlError> {
        if !new.keys.iter().any(|k| k.clash.0) { return Ok(true); }
        let latest = self.constraint_view(new.rel)?;
        let view = latest.as_ref().unwrap_or(self);
        for keys in &new.keys {
            if keys.clash.0 && !view.lacks_keys(keys.index, &keys.alone(new.first)?)? { return Ok(false); }
        }
        Ok(true)
    }

    /// Put these rows into the set, with a lock on each key that has to be the
    /// only one. False, with nothing done, if that takes a closer look: a key
    /// is there already, or somebody else has a lock on one.
    pub fn insert_bulk(&mut self, new: Arc<Bulk>) -> Result<bool, SqlError> {
        self.declare()?;
        if new.count == 0 || !self.private.enabled || new.first != self.next_name()? || new.xmin != self.row_xid()? { return Ok(false); }
        // Before it has the locks: whoever goes on row by row shouldn't have
        // those of later rows.
        if !self.bulk_fits(&new)? { return Ok(false); }
        let indexes: Vec<u32> = new.keys.iter().filter(|k| k.clash.0 && self.reserves(k.index)).map(|k| k.index).collect();
        if let (Some(l), false) = (self.locks.as_ref(), indexes.is_empty()) {
            self.assign_xid()?;
            if !matches!(l.claim(Scope::New { indexes, rows: new.clone() }, BTreeSet::new()), Claim::Done) { return Ok(false); }
            // Somebody may have committed one just before.
            if !self.bulk_fits(&new)? { return Ok(false); }
        }
        self.name_rows(new.count)?;
        self.append_private(Edit::Bulk(new.rel, new.clone()), Change::Bulk(new.rel, new))?;
        Ok(true)
    }

    /// Put the rows into the store with the pairs, where nothing was made for
    /// them beforehand.
    pub(crate) fn apply_bulk(&mut self, moved: &mut Moved, new: &Bulk) -> Result<(), SqlError> {
        let rows = new.rows().map(|row| Arc::new(row.as_slice().to_vec())).collect();
        let tids = self.insert_run(new.rel, rows)?;
        if tids.len() != new.count { return Err(corrupt()); }
        for keys in &new.keys {
            let (phys, tree) = self.tree(keys.index)?;
            let spec = tree.specification();
            // Some rows may have gone to pages with room, in any order.
            let run = if tids.is_sorted() { keys.placed(phys, spec, self.helpers, new.first, &tids)? }
                else { keys.placed(phys, spec, self.helpers, new.first, &tids)?.again(phys, spec, &keys.columns)? };
            if !self.pair_sorted(keys.index, run, None, true)? { return Err(corrupt()); }
        }
        moved.runs.push(Together { rel: new.rel, names: new.names(), tids });
        Ok(())
    }
}

