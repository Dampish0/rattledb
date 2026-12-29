//! Fills (fills.rs) in files: the format, and how they come and go.
//!
//! A fill has a heap file of its own, beside that of its table. Its pages are
//! written, logged, replayed, copied and archived like those of any heap, and
//! what recovery undoes for a row it undoes here too. A row of the system heap
//! (tag five) leads from the table's file to it, with the number, the writer
//! and the column. The file goes with the table's: a table that gets a new one
//! gets rows that have the values themselves.
//!
//! The rows of such a heap are parts of chunks, each as long as fits on a page:
//! the version (1), the chunk, the part and how many parts it has (4 each), and
//! then its bytes. Chunk 0 says what the fill is about: the column, how many
//! chunks follow, and for each column before it what a row has that was stored
//! without it, as rows have values. The others have first the addresses: how
//! many rows and pages there are, and for each page its number, the first slot
//! (2), how many rows it has (2), and whether they follow each other without a
//! gap (1) or have their slots here (2 each). Then comes the column
//! (columns/src/stored.rs).
use crate::codec;
use crate::fills::{Chunk, Fill, Fills, Tids};
use crate::private::Change;
use crate::run::Records;
use crate::spaces::{self, Ddl};
use crate::txn::heap;
use crate::{corrupt, entries, recovery, Edit, Feature, Shared, SqlError, State, Tid, Txn, SYSTEM};
use columns::Packed;
use std::collections::BTreeMap;
use std::sync::Arc;
use storage::{heap_page::MAX_TUPLE_SIZE, Heap};
use types::Value;
use wal::Record;

/// A table has no more fills than that, one for each column. Whoever reads a row for the first time
/// looks into each of them, so then it's time for a new file.
pub const MOST: usize = 8;

/// The version of what is in the rows of a fill's heap.
const VERSION: u8 = 1;
/// What a part has before its bytes.
const HEAD: usize = 13;
/// So many parts go into the log under one hold of the state lock.
const TOGETHER: usize = 256;

/// The fills of a table in the order of their numbers, each with its file.
#[derive(Clone, Default)]
pub(crate) struct Kept {
    pub files: Vec<u32>,
    pub fills: Fills,
}

impl State {
    /// The number of a table's last fill, which its new rows get. 0 if there
    /// is none.
    pub(crate) fn last_fill(&self, phys: u32) -> u32 {
        self.fills.get(&phys).and_then(|k| k.fills.last()).map_or(0, |f| f.number)
    }

    pub(crate) fn fills(&self, phys: u32) -> Fills { self.fills.get(&phys).map_or_else(Fills::default, |k| k.fills.clone()) }

    fn add_fill(&mut self, phys: u32, file: u32, fill: Arc<Fill>) -> Result<(), SqlError> {
        let kept = self.fills.entry(phys).or_default();
        let Err(at) = kept.fills.binary_search_by_key(&fill.number, |f| f.number) else { return Err(corrupt()); };
        kept.files.insert(at.min(kept.files.len()), file);
        let all = Arc::make_mut(&mut kept.fills);
        all.insert(at.min(all.len()), fill);
        Ok(())
    }

    fn take_fill(&mut self, phys: u32, file: u32) -> Result<Arc<Fill>, SqlError> {
        let kept = self.fills.get_mut(&phys).ok_or_else(corrupt)?;
        let at = kept.files.iter().position(|f| *f == file).filter(|n| *n < kept.fills.len()).ok_or_else(corrupt)?;
        kept.files.remove(at);
        let fill = Arc::make_mut(&mut kept.fills).remove(at);
        if kept.files.is_empty() { self.fills.remove(&phys); }
        Ok(fill)
    }

    /// The pages of a table with those of its fills.
    pub(crate) fn pages(&self, files: &storage::DataFiles, phys: u32) -> Result<u32, SqlError> {
        let mut n = files.num_pages(phys)?;
        for file in self.fills.get(&phys).iter().flat_map(|k| &k.files) { n = n.saturating_add(files.num_pages(*file)?); }
        Ok(n)
    }
}

/// Take back what `Ddl::Filled` stands for.
pub(crate) fn unlay(db: &Shared, s: &mut State, table: u32, file: u32) -> Result<(), SqlError> {
    s.take_fill(table, file)?;
    s.heaps.remove(&file);
    db.unlink(file)
}

/// The same for `Ddl::Unfilled`.
pub(crate) fn relay(db: &Shared, s: &mut State, table: u32, file: u32, fill: &Arc<Fill>) -> Result<(), SqlError> {
    s.heaps.insert(file, Arc::new(Heap::new(db.pool.clone(), file)));
    s.add_fill(table, file, fill.clone())
}

/// All fills that the system heap names. `known` has those that were there
/// before, which needn't be read again.
pub(crate) fn load(found: Vec<spaces::Laid>, heaps: &BTreeMap<u32, Arc<Heap>>, known: &BTreeMap<u32, Kept>)
    -> Result<BTreeMap<u32, Kept>, SqlError> {
    let mut all: BTreeMap<u32, Kept> = BTreeMap::new();
    let mut found = found;
    found.sort_unstable_by_key(|l| (l.table, l.number));
    for laid in found {
        let old = known.get(&laid.table).and_then(|k| k.fills.get(k.files.iter().position(|f| *f == laid.file)?));
        let fill = match old {
            Some(fill) => fill.clone(),
            None => Arc::new(read(&**heaps.get(&laid.file).ok_or_else(corrupt)?, &laid)?),
        };
        let kept = all.entry(laid.table).or_default();
        if kept.fills.last().is_some_and(|f| f.number >= fill.number) { return Err(corrupt()); }
        kept.files.push(laid.file);
        Arc::make_mut(&mut kept.fills).push(fill);
    }
    Ok(all)
}

/// Bytes as the rows of a fill's heap.
fn cut(chunk: u32, bytes: &[u8]) -> Option<Vec<Vec<u8>>> {
    let most = MAX_TUPLE_SIZE.checked_sub(HEAD)?;
    let total = u32::try_from(bytes.len().div_ceil(most).max(1)).ok()?;
    let mut all = Vec::with_capacity(total as usize);
    for part in 0..total {
        let from = (part as usize).checked_mul(most)?;
        let some = bytes.get(from..bytes.len().min(from.checked_add(most)?))?;
        let mut row = Vec::with_capacity(some.len().saturating_add(HEAD));
        row.push(VERSION);
        for n in [chunk, part, total] { row.extend_from_slice(&n.to_le_bytes()); }
        row.extend_from_slice(some);
        all.push(row);
    }
    Some(all)
}

fn word(from: &mut &[u8]) -> Option<u32> {
    let (head, rest) = from.split_first_chunk::<4>()?;
    *from = rest;
    Some(u32::from_le_bytes(*head))
}

fn half(from: &mut &[u8]) -> Option<u16> {
    let (head, rest) = from.split_first_chunk::<2>()?;
    *from = rest;
    Some(u16::from_le_bytes(*head))
}

/// What a fill's heap has.
fn read(heap: &Heap, laid: &spaces::Laid) -> Result<Fill, SqlError> {
    let mut parts: BTreeMap<(u32, u32), Vec<u8>> = BTreeMap::new();
    let mut totals: BTreeMap<u32, u32> = BTreeMap::new();
    heap.scan(|_, row| {
        let mut head = row.get(1..HEAD).ok_or_else(corrupt)?;
        let (chunk, part, total) = (word(&mut head).ok_or_else(corrupt)?, word(&mut head).ok_or_else(corrupt)?, word(&mut head).ok_or_else(corrupt)?);
        if row.first() != Some(&VERSION) || part >= total || *totals.entry(chunk).or_insert(total) != total
            || parts.insert((chunk, part), row.get(HEAD..).ok_or_else(corrupt)?.to_vec()).is_some() { return Err(corrupt()); }
        Ok(())
    })?;
    let mut whole = Vec::with_capacity(totals.len());
    for (n, (chunk, total)) in totals.iter().enumerate() {
        if usize::try_from(*chunk) != Ok(n) { return Err(corrupt()); }
        let mut bytes = Vec::new();
        for part in 0..*total { bytes.extend_from_slice(&parts.remove(&(*chunk, part)).ok_or_else(corrupt)?); }
        whole.push(bytes);
    }
    let mut whole = whole.into_iter();
    let (column, before, count) = about(&whole.next().ok_or_else(corrupt)?).ok_or_else(corrupt)?;
    let mut chunks = Vec::with_capacity(whole.len());
    for bytes in whole { chunks.push(Arc::new(unpack(&bytes).ok_or_else(corrupt)?)); }
    if chunks.len() != count || column != laid.column as usize { return Err(corrupt()); }
    Fill::known(laid.number, laid.xmin, column, before, chunks).ok_or_else(corrupt)
}

/// Chunk 0 of a fill.
fn head(fill: &Fill) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for n in [fill.column, fill.chunks.len()] { out.extend_from_slice(&u32::try_from(n).ok()?.to_le_bytes()); }
    for value in fill.before() {
        out.extend_from_slice(&u32::try_from(value.len()).ok()?.to_le_bytes());
        out.extend_from_slice(value);
    }
    Some(out)
}

fn about(mut from: &[u8]) -> Option<(usize, Vec<Vec<u8>>, usize)> {
    let (column, count) = (word(&mut from)? as usize, word(&mut from)? as usize);
    let mut before = Vec::new();
    while !from.is_empty() {
        let len = word(&mut from)? as usize;
        let (value, rest) = from.split_at_checked(len)?;
        // It must be one value that rows can have.
        let mut row = vec![2, 0, 0, 0, 0];
        row.extend_from_slice(value);
        if codec::decode_row(&row).ok()?.len() != 1 { return None; }
        before.push(value.to_vec());
        from = rest;
    }
    (before.len() == column).then_some((column, before, count))
}

/// The bytes of a chunk.
fn pack(chunk: &Chunk) -> Option<Vec<u8>> {
    let tids = &chunk.tids;
    let mut out = Vec::with_capacity(tids.weight().saturating_mul(2));
    for n in [tids.len(), tids.pages().count()] { out.extend_from_slice(&u32::try_from(n).ok()?.to_le_bytes()); }
    for (page, slots) in tids.pages() {
        let (first, last) = (*slots.first()?, *slots.last()?);
        let dense = usize::from(last.checked_sub(first)?).checked_add(1)? == slots.len();
        out.extend_from_slice(&page.to_le_bytes());
        out.extend_from_slice(&first.to_le_bytes());
        out.extend_from_slice(&u16::try_from(slots.len()).ok()?.to_le_bytes());
        out.push(u8::from(dense));
        if !dense { for slot in slots { out.extend_from_slice(&slot.to_le_bytes()); } }
    }
    chunk.values.store(out)
}

fn unpack(mut from: &[u8]) -> Option<Chunk> {
    let (rows, pages) = (word(&mut from)? as usize, word(&mut from)?);
    let mut tids = Tids::default();
    for _ in 0..pages {
        let (page, first, count) = (word(&mut from)?, half(&mut from)?, half(&mut from)?);
        let (dense, rest) = from.split_first()?;
        from = rest;
        if count == 0 || tids.len() > rows { return None; }
        for n in 0..count {
            let slot = if *dense != 0 { first.checked_add(n)? } else { half(&mut from)? };
            if !tids.push((page, slot)) { return None; }
        }
    }
    if tids.len() != rows { return None; }
    Chunk::new(Arc::new(tids), Arc::new(Packed::stored(from)?))
}

/// The new values of the rows of one twig (`Twigs`), and the bytes that a file
/// has for them. Making it takes no lock, so that several threads can.
pub struct Filling { chunk: Arc<Chunk>, rows: Vec<Vec<u8>> }

impl Filling {
    /// For the twig with number `n`, whose addresses are `tids`. None if there
    /// can be no fill with these values.
    pub fn new(n: usize, tids: Arc<Tids>, values: Packed) -> Option<Filling> {
        let chunk = Chunk::new(tids, Arc::new(values))?;
        let rows = cut(u32::try_from(n.checked_add(1)?).ok()?, &pack(&chunk)?)?;
        Some(Filling { chunk: Arc::new(chunk), rows })
    }

    /// About how many bytes it takes.
    pub fn weight(&self) -> usize {
        self.rows.iter().fold(self.chunk.values.weight(), |n, r| n.saturating_add(r.len())).saturating_add(self.chunk.tids.weight())
    }
}

/// New values for one column of all rows of a table.
pub struct Column {
    pub column: usize,
    /// What a row has for the columns before it if it was stored without them.
    pub before: Vec<Value>,
    /// One for each twig, in their order.
    pub parts: Vec<Filling>,
}

/// A fill with the rows of its heap, which nobody needs once they are there.
pub struct Laying { fill: Arc<Fill>, rows: Vec<Vec<u8>> }

impl Laying {
    pub(crate) fn weight(&self) -> usize { self.rows.iter().fold(0, |n, r| n.saturating_add(r.len())) }
}

impl Txn {
    /// Whether the rows of a table can get values by fills for these columns:
    /// this transaction has it as it was committed and writes for itself.
    pub fn takes_fill(&self, rel: u32, columns: &[usize]) -> bool {
        if !self.private_writer() || self.temp.contains(rel) || self.ssi.is_some() || !self.as_committed(rel) { return false; }
        // Such a transaction doesn't see what others have committed since it began.
        if self.locks.as_ref().map_or(true, |l| l.repeatable) { return false; }
        let Ok(Some(view)) = self.sight(rel) else { return false; };
        view.pages(rel).is_some_and(|p| p.reach().takes(columns))
    }

    /// Give all rows of a table new values. The caller has locked it against
    /// other writers, reads it as it was committed last, and has made the
    /// parts from that; `Store::need` has said that there may be fills. False
    /// if there can be no such fill, and nothing has happened.
    pub fn lay_fills(&mut self, rel: u32, columns: Vec<Column>) -> Result<bool, SqlError> {
        let wanted: Vec<usize> = columns.iter().map(|c| c.column).collect();
        if !self.takes_fill(rel, &wanted) { return Ok(false); }
        let xmin = self.row_xid()?;
        let mut all = Vec::with_capacity(columns.len());
        for c in columns {
            let (mut chunks, mut rows) = (Vec::with_capacity(c.parts.len()), Vec::with_capacity(c.parts.len().saturating_add(1)));
            for part in c.parts { chunks.push(part.chunk); rows.extend(part.rows); }
            let number = self.reserve_oid()?;
            let Some(fill) = Fill::new(number, xmin, c.column, &c.before, chunks) else { return Ok(false); };
            let Some(first) = head(&fill).and_then(|h| cut(0, &h)) else { return Ok(false); };
            rows.extend(first);
            all.push((Arc::new(fill), rows));
        }
        for (fill, rows) in all {
            self.append_private(Edit::Filled(rel, fill.clone()), Change::Filled(rel, Arc::new(Laying { fill, rows })))?;
        }
        Ok(true)
    }

    /// Put a fill into the store, in a file that has its number. It has a
    /// value for every row there is, so an older one for the same column goes.
    pub(crate) fn apply_filled(&mut self, rel: u32, new: &Laying) -> Result<(), SqlError> {
        let xmin = self.row_xid()?;
        let fill = if new.fill.xmin == xmin { new.fill.clone() } else { Arc::new(new.fill.written_by(xmin)) };
        let db = self.shared()?;
        db.need(Feature::Fills)?;
        let file = fill.number;
        let phys = {
            let mut s = db.lock()?;
            let phys = self.resolve(&s, rel)?;
            if phys == SYSTEM || s.last_fill(phys) >= file { return Err(corrupt()); }
            self.add_file(&db, &mut s, phys, file, &fill)?;
            phys
        };
        for some in new.rows.chunks(TOGETHER) {
            let bytes: Vec<&[u8]> = some.iter().map(|r| r.as_slice()).collect();
            let mut s = db.lock()?;
            let table = heap(&s, file)?;
            let mut log = Records { tx: self, db: &db, state: &mut s, phys: file, logged: false };
            let result = table.insert_run(&bytes, &mut log);
            let logged = log.logged;
            s.active = Some((self.xid, self.last));
            if result.is_err() && logged { self.failed = true; }
            result?;
        }
        self.unlay(&db, &mut *db.lock()?, phys, |old| old.column == fill.column && old.number < file)?;
        if self.journal.limit != 0 { self.journal.push(Edit::Filled(rel, fill)); }
        Ok(())
    }

    /// An empty file for a fill of this table, and the row that leads to it.
    pub(crate) fn add_file(&mut self, db: &Shared, s: &mut State, table: u32, file: u32, fill: &Arc<Fill>) -> Result<(), SqlError> {
        if s.heaps.contains_key(&file) { return Err(corrupt()); }
        // As in `register`.
        db.wal.append(&Record::new(0, 0, recovery::allocation(file)))?;
        db.pool.files().create(file)?;
        let column = u32::try_from(fill.column).map_err(|_| corrupt())?;
        let row = spaces::fill_row(&spaces::Laid { table, file, number: fill.number, xmin: fill.xmin, column });
        if let Err(e) = self.edit(db, s, SYSTEM, None, Some(&row)) {
            db.unlink(file)?;
            return Err(e);
        }
        self.steps.last_mut().ok_or_else(corrupt)?.ddl = Some(Ddl::Filled(table, file));
        s.heaps.insert(file, Arc::new(Heap::new(db.pool.clone(), file)));
        s.add_fill(table, file, fill.clone())
    }

    /// Take the fills of a file away that nobody needs any more.
    pub(crate) fn unlay(&mut self, db: &Shared, s: &mut State, phys: u32, which: impl Fn(&Fill) -> bool) -> Result<(), SqlError> {
        let Some(kept) = s.fills.get(&phys) else { return Ok(()); };
        let files: Vec<u32> = kept.files.iter().zip(kept.fills.iter()).filter(|(_, f)| which(f)).map(|(file, _)| *file).collect();
        for file in files {
            let tid = entries::find(s, entries::Name::Fill(file))?.ok_or_else(corrupt)?;
            self.edit(db, s, SYSTEM, Some(tid), None)?;
            let fill = s.fills.get(&phys).and_then(|k| k.fills.get(k.files.iter().position(|f| *f == file)?)).ok_or_else(corrupt)?.clone();
            self.steps.last_mut().ok_or_else(corrupt)?.ddl = Some(Ddl::Unfilled(phys, file, fill));
            s.take_fill(phys, file)?;
            s.heaps.remove(&file);
        }
        Ok(())
    }

    /// The number for new rows of this table (codec.rs).
    pub(crate) fn last_fill(&self, rel: u32) -> Result<u32, SqlError> {
        let db = self.shared()?;
        let s = db.lock()?;
        if s.fills.is_empty() { return Ok(0); }
        Ok(s.last_fill(self.resolve(&s, rel)?))
    }
}

/// What the row at `tid` is, which a heap has like this.
pub(crate) fn present(fills: &Fills, tid: Tid, bytes: Vec<u8>) -> Result<Vec<u8>, SqlError> {
    Ok(crate::fills::overlaid(tid, &bytes, fills)?.unwrap_or(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fills::tests::fill;

    #[test]
    fn chunks_are_read_as_they_were() {
        let tids: Vec<Tid> = (0..5000u32).filter(|n| n % 100 > 60 || n % 2 == 0 && n / 100 % 3 != 0).map(|n| (n / 100 * 3, (n % 100) as u16)).collect();
        let rows: Vec<(Tid, Value)> = tids.iter().enumerate().map(|(n, t)| (*t, if n % 11 == 0 { Value::Null } else { Value::Int8(n as i64 * 1_000_003) })).collect();
        let before = [Value::Int4(7), Value::Null, Value::Text("x".repeat(300))];
        let old = fill(9, 3, &before, &rows, 700);
        let Some(first) = head(&old) else { panic!("no head"); };
        let Some((column, values, count)) = about(&first) else { panic!("not read"); };
        assert!(column == 3 && count == old.chunks.len() && values.as_slice() == old.before());
        for cut in 0..first.len() { assert!(about(&first[..cut]).is_none()); }
        for chunk in &old.chunks {
            let Some(bytes) = pack(chunk) else { panic!("not packed"); };
            let Some(new) = unpack(&bytes) else { panic!("not read"); };
            assert!(new.tids == chunk.tids && new.values.len() == chunk.values.len());
            for n in (0..bytes.len()).step_by(37) { assert!(unpack(&bytes[..n]).is_none()); }
        }
        // Long ones take several rows, all of which fit on a page.
        let Some(parts) = cut(4, &vec![5; 20_000]) else { panic!("not cut"); };
        assert!(parts.len() == 3 && parts.iter().all(|p| p.len() <= MAX_TUPLE_SIZE));
    }
}
