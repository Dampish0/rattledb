//! All rows of a table written anew, each with another value in one column:
//! ALTER TABLE does it for a new column whose values differ, for another type
//! of a column, and for one that goes.
//!
//! A new row is the bytes of the old one but for that column. Threads can make
//! them, as it takes no transaction. The table is locked and its new file is
//! empty, so it is known at once where each row will be, and a private set
//! holds all of them as one edit: there are no names to translate at COMMIT.
//! The rows keep their order. So do the entries of an index that doesn't have
//! the column: they are copied with the new addresses, and neither read from
//! the rows nor sorted.
use super::*;
use crate::bytes::{Bytes, CHUNK};
use crate::codec::Input;
use crate::leaves::{Cut, Fresh, Keys, PairEntry, Pages, RowEntry, ENTRIES};
use crate::noted::{spread, Part as Job, SHARE};
use crate::prebuilt::PAGES;
use crate::private::Change;
use crate::run::{build, built};
use crate::txn::Stored;
use btree::{Bound, Direction};
use storage::{heap_page, Part};
use types::Value;

/// How many pages are made at once under the installer lease. They are in
/// memory twice until they are logged.
const AHEAD: usize = 1024;
/// How many rows are put into the set at once where they go in one by one.
const TOGETHER: usize = 4096;
/// The most bytes of the rows of one leaf.
const LEAF: usize = 256 * 1024;

/// A row as it is stored.
pub struct Raw<'a>(Stored<'a>);

impl Raw<'_> {
    /// Its values, as `Txn::visit_wanted` gives them.
    pub fn values(&self, keep: &[bool], row: &mut Vec<Value>) -> Result<(), SqlError> { self.0.values(keep, row) }

    fn bytes(&self) -> Result<&[u8], SqlError> { if let Stored::Bytes(bytes) = &self.0 { Ok(bytes) } else { Err(corrupt()) } }
}

/// What becomes of each row of a table.
pub struct Patch {
    /// How many columns the rows have so far.
    width: usize,
    /// The values of the last ones, which a row may have been stored without,
    /// and the same encoded.
    rest: Vec<Value>,
    filled: Vec<Vec<u8>>,
    /// The column that gets a value, is new after the others, or goes.
    column: usize,
    /// The columns whose long values aren't packed (`Txn::keep_plain`).
    plain: Vec<bool>,
}

impl Patch {
    pub fn new(width: usize, rest: &[Value], column: usize, plain: Vec<bool>) -> Result<Patch, SqlError> {
        let mut filled = Vec::with_capacity(rest.len());
        for value in rest { filled.push(codec::add_value(Vec::new(), value, false)?); }
        Ok(Patch { width, rest: rest.to_vec(), filled, column, plain })
    }

    /// Add the new row to `out`. False if it takes a look at the values; what
    /// `out` got until then is of no use.
    fn splice(&self, out: &mut Vec<u8>, row: &[u8], new: Option<&Value>) -> Result<bool, SqlError> {
        let mut input = Input(row);
        let count = match input.byte()? {
            1 => input.word()? as usize,
            2 => { input.word()?; usize::MAX }
            5 => { input.long()?; usize::MAX }
            _ => return Err(corrupt()),
        };
        let body = input.0;
        let place = |left: &Input| body.len().saturating_sub(left.0.len());
        let (mut n, mut from, mut to) = (0usize, body.len(), body.len());
        while n < count && !input.0.is_empty() {
            if n == self.column { from = place(&input); }
            let tag = input.byte()?;
            if !codec::skip(&mut input, tag)? { return Ok(false); }
            if n == self.column { to = place(&input); }
            n = n.saturating_add(1);
        }
        // One of the first kind has as many values as it says.
        if count != usize::MAX && (n != count || !input.0.is_empty()) { return Ok(false); }
        let Some(missing) = self.width.checked_sub(n) else { return Ok(false); };
        let Some(rest) = self.filled.len().checked_sub(missing).and_then(|from| self.filled.get(from..)) else { return Ok(false); };
        out.extend_from_slice(&[2, 0, 0, 0, 0]);
        out.extend_from_slice(body.get(..from).ok_or_else(corrupt)?);
        if self.column < n { self.add(out, new)?; }
        out.extend_from_slice(body.get(to..).ok_or_else(corrupt)?);
        for (i, value) in (n..).zip(rest) {
            if i == self.column { self.add(out, new)?; } else { out.extend_from_slice(value); }
        }
        if self.column >= self.width { self.add(out, new)?; }
        Ok(true)
    }

    fn add(&self, out: &mut Vec<u8>, new: Option<&Value>) -> Result<(), SqlError> {
        let plain = self.plain.get(self.column) == Some(&true);
        if let Some(value) = new { *out = codec::add_value(std::mem::take(out), value, plain)?; }
        Ok(())
    }

    /// The new row, value by value.
    fn change(&self, row: &[u8], new: Option<&Value>) -> Result<Vec<Value>, SqlError> {
        let mut values = decode_row(row)?;
        let missing = self.width.checked_sub(values.len()).ok_or_else(corrupt)?;
        let rest = self.rest.len().checked_sub(missing).and_then(|from| self.rest.get(from..)).ok_or_else(corrupt)?;
        values.extend_from_slice(rest);
        match (new, values.get_mut(self.column)) {
            (Some(new), Some(old)) => *old = new.clone(),
            (Some(new), None) => values.push(new.clone()),
            (None, Some(_)) => { values.remove(self.column); }
            (None, None) => {}
        }
        Ok(values)
    }
}

/// Rows one after the other, with their old addresses and where they start.
struct Buffer { bytes: Vec<u8>, rows: Vec<(Tid, usize)> }

/// New rows as one thread makes them from a part of the old ones, in the
/// order of their addresses.
#[derive(Default)]
pub struct Rewritten {
    full: Vec<Buffer>,
    /// The last rows, in a buffer that is used again and again.
    open: Vec<u8>,
    rows: Vec<(Tid, usize)>,
    count: usize,
    bytes: usize,
    longest: usize,
}

impl Rewritten {
    pub fn count(&self) -> usize { self.count }

    /// How many bytes the rows take.
    pub fn bytes(&self) -> usize { self.bytes }

    /// Add the row that `patch` makes of the one at `tid`, with this value.
    pub fn add(&mut self, tid: Tid, row: &Raw<'_>, patch: &Patch, new: Option<&Value>) -> Result<(), SqlError> {
        let row = row.bytes()?;
        let start = self.open.len();
        if !patch.splice(&mut self.open, row, new)? {
            self.open.truncate(start);
            self.open = codec::add_unstamped(std::mem::take(&mut self.open), &patch.change(row, new)?, &patch.plain)?;
        }
        let size = self.open.len().saturating_sub(start);
        self.count = self.count.saturating_add(1);
        self.bytes = self.bytes.saturating_add(size);
        self.longest = self.longest.max(size);
        if start != 0 && self.open.len() > CHUNK {
            // It is the first of the next buffer.
            self.close(start);
            self.rows.push((tid, 0));
        } else { self.rows.push((tid, start)); }
        if self.rows.len() >= ENTRIES / 4 * 3 { self.close(self.open.len()); }
        Ok(())
    }

    /// The rows up to `end` get a buffer of the size that they need.
    fn close(&mut self, end: usize) {
        let bytes = self.open.get(..end).unwrap_or_default().to_vec();
        self.open.drain(..end.min(self.open.len()));
        self.full.push(Buffer { bytes, rows: std::mem::take(&mut self.rows) });
    }

    /// Each row's old address and its bytes.
    fn iter(&self) -> impl Iterator<Item = (Tid, &[u8])> {
        self.full.iter().flat_map(|b| {
            let ends = b.rows.iter().skip(1).map(|r| r.1).chain(std::iter::once(b.bytes.len()));
            b.rows.iter().zip(ends).map(|((tid, start), end)| (*tid, b.bytes.get(*start..end).unwrap_or_default()))
        })
    }
}

/// All rows of a table that has nothing but them: its first page has the
/// first of them, and no page has a gap.
pub struct Block {
    rows: Vec<Cut<RowEntry>>,
    /// How many rows each page has.
    counts: Vec<u16>,
    count: usize,
    bytes: usize,
    xmin: u32,
}

/// Where rows go: for each part the new addresses, and how many each page gets.
type Laid = (Vec<Vec<Tid>>, Vec<u16>);

fn lay(parts: &[Rewritten]) -> Result<Laid, SqlError> {
    let mut all = Vec::with_capacity(parts.len());
    let mut counts = Vec::new();
    let (mut page, mut slots, mut bytes) = (0u32, 0u16, 0usize);
    for part in parts {
        let mut tids = Vec::with_capacity(part.count);
        for (_, row) in part.iter() {
            if slots != 0 && !heap_page::holds(usize::from(slots).saturating_add(1), bytes.saturating_add(row.len())) {
                counts.push(slots);
                page = page.checked_add(1).ok_or_else(corrupt)?;
                (slots, bytes) = (0, 0);
            }
            tids.push((page, slots));
            slots = slots.checked_add(1).ok_or_else(corrupt)?;
            bytes = bytes.saturating_add(row.len());
        }
        all.push(tids);
    }
    if slots != 0 { counts.push(slots); }
    Ok((all, counts))
}

/// Leaves for the rows of one part, which go to these places.
fn leaves((part, tids, xmin): (Rewritten, Vec<Tid>, u32)) -> Result<Vec<Cut<RowEntry>>, SqlError> {
    let mut all = Vec::with_capacity(part.count / (ENTRIES / 2));
    let mut leaf: Vec<RowEntry> = Vec::with_capacity(ENTRIES);
    let mut held = 0usize;
    let mut tids = tids.into_iter();
    for Buffer { mut bytes, rows } in part.full {
        // A leaf has whole buffers, so that nothing need be copied for it.
        if !leaf.is_empty() && (leaf.len().saturating_add(rows.len()) > ENTRIES || held.saturating_add(bytes.len()) > LEAF) {
            all.push(Cut::leaf(std::mem::replace(&mut leaf, Vec::with_capacity(ENTRIES))));
            held = 0;
        }
        for (_, start) in &rows { codec::mark_writer(bytes.get_mut(*start..).ok_or_else(corrupt)?, xmin)?; }
        let end = bytes.len();
        held = held.saturating_add(end);
        let bytes = Arc::new(bytes);
        let ends = rows.iter().skip(1).map(|r| r.1).chain(std::iter::once(end));
        for ((_, start), end) in rows.iter().zip(ends) {
            leaf.push((tids.next().ok_or_else(corrupt)?, (0, 0, Bytes::part(bytes.clone(), *start, end.saturating_sub(*start)))));
        }
    }
    if !leaf.is_empty() { all.push(Cut::leaf(leaf)); }
    Ok(all)
}

impl Block {
    pub(crate) fn count(&self) -> usize { self.count }

    pub(crate) fn pages(&self) -> u32 { u32::try_from(self.counts.len()).unwrap_or(u32::MAX) }

    /// About what it takes in memory.
    pub(crate) fn held(&self) -> usize { self.bytes.saturating_add(self.count.saturating_mul(std::mem::size_of::<RowEntry>())) }

    /// Its leaves, whose rows have no numbers yet.
    pub(crate) fn parts(&self) -> &[Cut<RowEntry>] { &self.rows }

    fn new(parts: Vec<Rewritten>, (tids, counts): Laid, xmin: u32) -> Result<Block, SqlError> {
        let (mut count, mut bytes) = (0usize, 0usize);
        let mut jobs = Vec::with_capacity(parts.len());
        for (part, tids) in parts.into_iter().zip(tids) {
            count = count.saturating_add(part.count);
            bytes = bytes.saturating_add(part.bytes);
            jobs.push(Job::of((part, tids, xmin)));
        }
        spread(&mut jobs, leaves);
        let mut rows = Vec::new();
        for job in jobs { rows.extend(job.made.ok_or_else(corrupt)??); }
        Ok(Block { rows, counts, count, bytes, xmin })
    }

    /// The same for the transaction with this number. No row gets longer.
    fn stamped(&self, xmin: u32) -> Result<Block, SqlError> {
        let mut rows = Vec::with_capacity(self.rows.len());
        for part in &self.rows {
            let mut leaf: Vec<RowEntry> = Vec::with_capacity(part.items.len());
            for (tid, (_, _, bytes)) in part.items.iter() {
                let mut row = bytes.as_slice().to_vec();
                codec::mark_writer(&mut row, xmin)?;
                leaf.push((*tid, (0, 0, Bytes::whole(Arc::new(row)))));
            }
            rows.push(Cut::leaf(leaf));
        }
        Ok(Block { rows, counts: self.counts.clone(), count: self.count, bytes: self.bytes, xmin })
    }
}

/// The new address of each old one.
struct Places {
    /// The place of the first row that no earlier page has, by pages.
    first: Vec<usize>,
    old: Vec<Tid>,
    new: Vec<Tid>,
}

impl Places {
    fn of(parts: &[Rewritten], tids: &[Vec<Tid>]) -> Result<Places, SqlError> {
        let count = parts.iter().fold(0usize, |n, p| n.saturating_add(p.count));
        let (mut old, mut new) = (Vec::with_capacity(count), Vec::with_capacity(count));
        for (part, tids) in parts.iter().zip(tids) {
            for buffer in &part.full { old.extend(buffer.rows.iter().map(|r| r.0)); }
            new.extend_from_slice(tids);
        }
        if old.len() != new.len() || !old.is_sorted_by(|a, b| a < b) { return Err(corrupt()); }
        let mut first = Vec::new();
        for (n, tid) in old.iter().enumerate() {
            while first.len() <= tid.0 as usize { first.push(n); }
        }
        first.push(old.len());
        Ok(Places { first, old, new })
    }

    fn find(&self, tid: Tid) -> Result<Tid, SqlError> {
        let page = tid.0 as usize;
        let start = self.first.get(page).copied().ok_or_else(lost)?;
        // Mostly no slot of a page is vacant.
        let guess = start.saturating_add(usize::from(tid.1));
        let at = if self.old.get(guess) == Some(&tid) { guess } else {
            let end = self.first.get(page.saturating_add(1)).copied().ok_or_else(lost)?;
            let n = self.old.get(start..end).ok_or_else(corrupt)?.binary_search(&tid).map_err(|_| lost())?;
            start.saturating_add(n)
        };
        self.new.get(at).copied().ok_or_else(corrupt)
    }
}

fn lost() -> SqlError { SqlError::new("XX002", "an index has an entry without a row".to_string()) }

/// Part `part` of `of` of an index.
struct Carried<'a> { pages: &'a Pages<PairEntry>, part: usize, of: usize, places: &'a Places }

fn carried(c: Carried<'_>) -> Result<Keys, SqlError> { Keys::carried(c.pages, c.part, c.of, &|tid| c.places.find(tid)) }

impl Txn {
    /// Whether `remake` takes this table.
    pub fn remakes(&self, rel: u32) -> bool { !self.temp.contains(rel) && self.renews(rel) }

    /// The rows of a stored table as they are, in the order of their addresses.
    pub fn visit_raw<F>(&self, rel: u32, mut visit: F) -> Result<(), SqlError>
    where F: FnMut(Tid, &Raw<'_>) -> Result<bool, SqlError> {
        self.visit_stored(rel, |tid, row| visit(tid, &Raw(row)))
    }

    /// Give a table that it `remakes` these rows, made of all that it has, and
    /// its `indexes` the entries that they had for them. The parts follow each
    /// other as the addresses do. The other indexes are up to the caller.
    pub fn remake(&mut self, rel: u32, mut parts: Vec<Rewritten>, indexes: &[u32], helpers: usize, check: &mut dyn FnMut() -> Result<(), SqlError>)
        -> Result<(), SqlError> {
        if !self.remakes(rel) {
            self.deny();
            return Err(SqlError::new("XX000", "cannot rewrite a relation that others may use".to_string()));
        }
        for part in &mut parts { if !part.rows.is_empty() { part.close(part.open.len()); } }
        if parts.iter().any(|p| p.longest.saturating_add(4) > heap_page::MAX_TUPLE_SIZE) { return self.remake_singly(rel, parts, indexes, check); }
        let laid = lay(&parts)?;
        let mut trees = Vec::with_capacity(indexes.len());
        if !indexes.is_empty() {
            let places = Places::of(&parts, &laid.0)?;
            for index in indexes {
                check()?;
                trees.push((*index, Arc::new(self.carry(*index, &places, helpers, check)?)));
            }
        }
        check()?;
        let block = Arc::new(Block::new(parts, laid, self.row_xid()?)?);
        check()?;
        if self.private.enabled {
            self.append_private(Edit::Clear(rel), Change::Clear(rel))?;
            if block.count != 0 { self.append_private(Edit::Block(rel, block.clone()), Change::Block(rel, block))?; }
            for (index, keys) in trees { self.append_private(Edit::Refill(index, keys.clone()), Change::Refill(rel, index, keys))?; }
            return Ok(());
        }
        self.clear_stored(rel)?;
        let before = std::mem::replace(&mut self.helpers, helpers);
        let done = self.lay_block(rel, &block, check);
        self.helpers = before;
        done?;
        for (index, keys) in trees { self.refill_stored(index, keys, &mut *check)?; }
        Ok(())
    }

    /// The entries of an index for the new addresses.
    fn carry(&self, index: u32, places: &Places, helpers: usize, check: &mut dyn FnMut() -> Result<(), SqlError>) -> Result<Keys, SqlError> {
        if let Some(view) = self.sight(index)?.filter(|view| !view.is_live()) {
            let pages = view.entries(index).ok_or_else(corrupt)?;
            let of = helpers.min(pages.count() / SHARE).saturating_add(1);
            let mut jobs = Vec::with_capacity(of);
            for part in 0..of { jobs.push(Job::of(Carried { pages, part, of, places })); }
            spread(&mut jobs, carried);
            let mut all = Vec::with_capacity(of);
            for job in jobs { all.push(job.made.ok_or_else(corrupt)??); }
            return Ok(Keys::joined(all));
        }
        let mut keys: Vec<(Vec<u8>, Tid)> = Vec::with_capacity(places.old.len());
        self.range(index, Bound::Unbounded, Bound::Unbounded, Direction::Forward, |key, tid| {
            check()?;
            keys.push((key.to_vec(), places.find(tid)?));
            Ok(true)
        })?;
        Ok(Keys::new(keys))
    }

    /// `remake` where some row takes several tuples, which have no place yet.
    fn remake_singly(&mut self, rel: u32, parts: Vec<Rewritten>, indexes: &[u32], check: &mut dyn FnMut() -> Result<(), SqlError>) -> Result<(), SqlError> {
        let mut trees = Vec::with_capacity(indexes.len());
        for index in indexes {
            let mut keys: Vec<(Vec<u8>, Tid)> = Vec::new();
            self.range(*index, Bound::Unbounded, Bound::Unbounded, Direction::Forward, |key, tid| {
                check()?;
                keys.push((key.to_vec(), tid));
                Ok(true)
            })?;
            trees.push((*index, keys));
        }
        let xmin = self.row_xid()?;
        if self.private.enabled { self.append_private(Edit::Clear(rel), Change::Clear(rel))?; } else { self.clear_stored(rel)?; }
        let (mut old, mut new): (Vec<Tid>, Vec<Tid>) = (Vec::new(), Vec::new());
        for part in parts {
            for some in part.full.chunks(TOGETHER / ENTRIES) {
                check()?;
                let mut rows = Vec::new();
                for buffer in some {
                    let ends = buffer.rows.iter().skip(1).map(|r| r.1).chain(std::iter::once(buffer.bytes.len()));
                    for ((tid, start), end) in buffer.rows.iter().zip(ends) {
                        let mut row = buffer.bytes.get(*start..end).ok_or_else(corrupt)?.to_vec();
                        codec::mark_writer(&mut row, xmin)?;
                        old.push(*tid);
                        rows.push(Arc::new(row));
                    }
                }
                new.extend(self.insert_bytes(rel, rows)?);
            }
        }
        for (index, mut keys) in trees {
            for (_, tid) in keys.iter_mut() { *tid = old.binary_search(tid).ok().and_then(|n| new.get(n)).copied().ok_or_else(lost)?; }
            // On the serialized path a row may go to any page with room.
            keys.sort_unstable();
            self.refill_index(rel, index, keys, &mut *check)?;
        }
        Ok(())
    }

    /// Put a block into the empty file of its table. The pages are made a part
    /// at a time and handed over, so that memory never has all of them more
    /// than once. To take the file back is enough to undo it, so no page says how.
    pub(crate) fn lay_block(&mut self, rel: u32, block: &Block, check: &mut dyn FnMut() -> Result<(), SqlError>) -> Result<(), SqlError> {
        let xmin = self.row_xid()?;
        let other = if block.xmin == xmin { None } else { Some(block.stamped(xmin)?) };
        let block = other.as_ref().unwrap_or(block);
        let db = self.shared()?;
        let (phys, heap) = {
            let s = db.lock()?;
            let phys = self.resolve(&s, rel)?;
            (phys, crate::txn::heap(&s, phys)?)
        };
        let mut rows = block.rows.iter().flat_map(|p| p.items.iter()).map(|e| e.1.2.as_slice());
        let mut next = 0u32;
        for counts in block.counts.chunks(AHEAD) {
            check()?;
            let count = counts.iter().fold(0usize, |n, c| n.saturating_add(usize::from(*c)));
            let refs: Vec<&[u8]> = rows.by_ref().take(count).collect();
            let mut work: Vec<(u32, Part<'_>)> = Vec::with_capacity(counts.len());
            let mut left = refs.as_slice();
            for (n, count) in (next..).zip(counts) {
                let (part, rest) = left.split_at_checked(usize::from(*count)).ok_or_else(corrupt)?;
                work.push((n, part));
                left = rest;
            }
            let mut made = build(db.making(self.helpers), phys, &work, built).into_iter();
            for some in work.chunks(PAGES) {
                let mut s = db.lock()?;
                heap.append_made(some.len(), &mut |first| {
                    if first != next { return Err(corrupt()); }
                    let mut logged = Vec::with_capacity(some.len());
                    for ((n, _), page) in some.iter().zip(made.by_ref()) {
                        let (image, frame) = page?;
                        let end = db.wal.append_page(&frame)?;
                        s.dirty.entry((phys, *n)).or_insert(end);
                        logged.push((image, end));
                    }
                    Ok(logged)
                })?;
                next = next.checked_add(u32::try_from(some.len()).map_err(|_| corrupt())?).ok_or_else(corrupt)?;
            }
        }
        let fresh = Fresh { rows: block.rows.clone(), pairs: Vec::new() };
        // A commit takes in what a private set was charged for before.
        if self.prebuilt.is_some() { self.journal.push(Edit::Load(rel, Box::new(fresh))); }
        else { self.journal.load(rel, fresh, block.count, block.bytes); }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn raw(bytes: &[u8]) -> Raw<'_> { Raw(Stored::Bytes(bytes)) }

#[cfg(test)]
impl Rewritten {
    /// The bytes of the only row.
    pub(crate) fn first(&self) -> &[u8] { &self.open }
}
