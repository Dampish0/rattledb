//! New versions of many rows of one table at once, as an UPDATE of a large
//! part of it makes them. The keys of all indexes stay. A private set holds
//! them as one edit: their bytes one after the other, by address, in leaves
//! that the image takes in. A row for itself takes several allocations and a
//! place in three lists, which is most of what a long UPDATE used to cost.
use super::*;
use crate::bytes::{Bytes, CHUNK};
use crate::leaves::{cut, Cut, RowEntry};
use crate::private::{synthetic, Change};
use crate::recovery;
use crate::txn::Step;
use btree::NewPair;
use locks::Resource;
use types::Value;
use wal::Record;

/// Fewer rows than this become edits of their own.
const LEAST: usize = 64;
/// Fewer rows of a page than this change one by one.
const FULL: usize = 3;
/// How many rows are locked before it is asked again whether to go on.
const TOGETHER: usize = 4096;

/// An entry of an index: its key, the row's address and the key's values.
type Pair = (NewPair, Tid, Arc<Vec<Value>>);

/// The rows, and where the key of each index is in them.
pub struct Renewal {
    rows: Vec<Cut<RowEntry>>,
    count: usize,
    bytes: usize,
    keys: Vec<(u32, Vec<usize>)>,
}

/// One buffer of encoded rows, and where in it each of them starts.
#[derive(Default)]
struct Buffer { bytes: Vec<u8>, rows: Vec<(Tid, usize)> }

/// Rows as a thread makes them, without a transaction's number in them.
#[derive(Default)]
pub struct Packed { full: Vec<Buffer>, open: Buffer, count: usize, plain: Vec<bool> }

impl Packed {
    /// Rows for a table with these columns whose long values aren't packed (`Txn::keep_plain`).
    pub fn of(plain: &[bool]) -> Packed { Packed { plain: plain.to_vec(), ..Packed::default() } }

    /// Add a row. Returns how many bytes it takes.
    pub fn push(&mut self, tid: Tid, row: &[Value]) -> Result<usize, SqlError> {
        let start = self.open.bytes.len();
        self.open.bytes = codec::add_unstamped(std::mem::take(&mut self.open.bytes), row, &self.plain)?;
        Ok(self.added(tid, start))
    }

    /// `push` for a row that has the values of `old`, a stored row, in the
    /// columns `idle`, whatever `row` says of them. Nobody has to unpack them.
    /// None if that can't be done.
    pub fn splice(&mut self, tid: Tid, row: &[Value], old: &[u8], idle: &[bool]) -> Result<Option<usize>, SqlError> {
        let start = self.open.bytes.len();
        let (bytes, done) = codec::add_spliced(std::mem::take(&mut self.open.bytes), row, &self.plain, old, idle)?;
        self.open.bytes = bytes;
        Ok(if done { Some(self.added(tid, start)) } else { None })
    }

    /// Notes the row that begins at `start`, and returns its size.
    fn added(&mut self, tid: Tid, start: usize) -> usize {
        let size = self.open.bytes.len().saturating_sub(start);
        if start != 0 && self.open.bytes.len() > CHUNK {
            // It is the first of the next buffer.
            let bytes = self.open.bytes.split_off(start);
            self.full.push(std::mem::replace(&mut self.open, Buffer { bytes, rows: Vec::new() }));
            self.open.rows.push((tid, 0));
        } else { self.open.rows.push((tid, start)); }
        self.count = self.count.saturating_add(1);
        size
    }

    pub fn count(&self) -> usize { self.count }

    /// The addresses of the rows, in the order in which they came.
    pub fn tids(&self) -> Vec<Tid> {
        let mut all = Vec::with_capacity(self.count);
        for buffer in self.full.iter().chain(std::iter::once(&self.open)) { all.extend(buffer.rows.iter().map(|r| r.0)); }
        all
    }

    /// The rows for a transaction, in entries for the image.
    fn stamped(self, xmin: u32, except: &BTreeSet<Tid>, out: &mut Vec<RowEntry>) -> Result<(), SqlError> {
        for Buffer { mut bytes, rows } in self.full.into_iter().chain(std::iter::once(self.open)) {
            for (_, start) in &rows { codec::mark_writer(bytes.get_mut(*start..).ok_or_else(corrupt)?, xmin)?; }
            let end = bytes.len();
            let bytes = Arc::new(bytes);
            let mut next = rows.iter().skip(1).map(|r| r.1);
            for (tid, start) in &rows {
                let len = next.next().unwrap_or(end).saturating_sub(*start);
                if except.contains(tid) { continue; }
                out.push((*tid, (0, 0, Bytes::part(bytes.clone(), *start, len))));
            }
        }
        Ok(())
    }
}

/// Bytes of a row that nobody else holds.
fn alone(row: &RowEntry) -> Arc<Vec<u8>> { Arc::new(row.1.2.as_slice().to_vec()) }

impl Renewal {
    fn of(rows: Vec<RowEntry>, keys: Vec<(u32, Vec<usize>)>) -> Renewal {
        let bytes = rows.iter().fold(0usize, |n, r| n.saturating_add(r.1.2.len()));
        Renewal { count: rows.len(), bytes, rows: cut(rows), keys }
    }

    /// The same rows written after fill `number` of their table.
    fn numbered(&self, number: u32) -> Result<Renewal, SqlError> {
        let mut rows = Vec::with_capacity(self.count);
        for (tid, (slot, version, bytes)) in self.iter() {
            rows.push((*tid, (*slot, *version, Bytes::whole(crate::codec::numbered(&Arc::new(bytes.as_slice().to_vec()), number)?))));
        }
        Ok(Renewal::of(rows, self.keys.clone()))
    }

    pub(crate) fn count(&self) -> usize { self.count }

    /// About what it takes in memory.
    pub(crate) fn held(&self) -> usize { self.bytes.saturating_add(self.count.saturating_mul(std::mem::size_of::<RowEntry>())) }

    pub(crate) fn parts(&self) -> &[Cut<RowEntry>] { &self.rows }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &RowEntry> { self.rows.iter().flat_map(|p| p.items.iter()) }

    pub(crate) fn indexes(&self) -> impl Iterator<Item = u32> + '_ { self.keys.iter().map(|k| k.0) }

    /// Whether the row at this address is among them.
    pub(crate) fn has(&self, tid: Tid) -> bool {
        let at = self.rows.partition_point(|p| p.items.last().map_or(true, |e| e.0 < tid));
        self.rows.get(at).map_or(false, |p| p.items.binary_search_by(|e| e.0.cmp(&tid)).is_ok())
    }

    /// The key that each index has for a row.
    fn keys_of(&self, row: &[u8]) -> Result<Vec<(u32, Vec<Value>)>, SqlError> {
        if self.keys.is_empty() { return Ok(Vec::new()); }
        let mut keep = vec![false; self.keys.iter().flat_map(|k| &k.1).max().map_or(0, |n| n.saturating_add(1))];
        for column in self.keys.iter().flat_map(|k| &k.1) { if let Some(k) = keep.get_mut(*column) { *k = true; } }
        let row = codec::decode_wanted(row, &keep)?;
        let mut all = Vec::with_capacity(self.keys.len());
        for (index, columns) in &self.keys {
            let mut key = Vec::with_capacity(columns.len());
            for column in columns { key.push(row.get(*column).ok_or_else(corrupt)?.clone()); }
            all.push((*index, key));
        }
        Ok(all)
    }

    /// The same as a change of each row.
    pub(crate) fn singly(&self, rel: u32) -> Result<Vec<Change>, SqlError> {
        let mut all = Vec::with_capacity(self.count);
        for row in self.iter() { all.push(Change::Rewrite(rel, row.0, alone(row), self.keys_of(row.1.2.as_slice())?)); }
        Ok(all)
    }
}

impl Txn {
    /// Whether `renew_rows` takes rows of this table. A row that is new in
    /// this transaction has no address yet that locks and leaves go by.
    pub fn takes_renewal(&self, rel: u32) -> bool {
        self.gathers(rel) && self.private_writer() && !self.has_new_rows()
            && !self.snapshot.as_ref().map_or(false, crate::SnapshotGuard::is_live)
    }

    /// Lock rows of the view, from the `from`th on, up to the first that
    /// somebody else has or awaits: its place, or the end. `lock_row` waits
    /// for that one. Nobody waits here, so the order of the addresses is one
    /// in which two statements like this can't wait for each other.
    pub fn lock_free_rows(&self, rel: u32, tids: &[Tid], from: usize, mode: u8) -> Result<usize, SqlError> {
        let (Some(l), Some(view)) = (&self.locks, self.sight(rel)?) else { return Ok(tids.len()); };
        if self.temp.contains(rel) || self.alone(rel) { return Ok(tids.len()); }
        self.assign_xid()?;
        let mut n = from;
        while let Some(some) = tids.get(n..).map(|t| t.get(..TOGETHER).unwrap_or(t)).filter(|t| !t.is_empty()) {
            let mut rows = Vec::with_capacity(some.len());
            for tid in some {
                let (slot, _) = view.mark(rel, *tid)?.ok_or_else(corrupt)?;
                let id = view.identity(rel, slot);
                rows.push(Resource::Row(rel, id.generation, id.slot));
            }
            let got = l.take_free(&rows, 0, mode);
            n = n.saturating_add(got);
            if got < rows.len() { break; }
            if let Some(check) = &l.check { check.check()?; }
        }
        Ok(n)
    }

    /// Which of these rows, in rising order and locked, others may have
    /// changed since this transaction's view: their places. `lock_row` tells
    /// what became of each.
    pub fn outrun(&self, rel: u32, tids: &[Tid]) -> Result<Vec<usize>, SqlError> {
        let (Some(l), Some(view)) = (&self.locks, self.sight(rel)?) else { return Ok(Vec::new()); };
        if self.temp.contains(rel) || self.alone(rel) { return Ok(Vec::new()); }
        let all = || (0..tids.len()).collect();
        let Some(latest) = l.latest()? else { return Ok(all()); };
        if latest.changes().csn == view.changes().csn { return Ok(Vec::new()); }
        let (Some(old), Some(new)) = (view.pages(rel), latest.pages(rel)) else { return Ok(all()); };
        if !latest.related(view) { return Ok(all()); }
        let Some(turned) = old.turned(new, tids.len().max(TOGETHER))? else { return Ok(all()); };
        let mut found = Vec::new();
        for (before, _) in turned {
            if let Some(n) = before.and_then(|e| tids.binary_search(&e.0).ok()) { found.push(n); }
        }
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    /// Give these rows of a table their new versions, but for those at the
    /// addresses in `except`, and then those of `instead`. They are locked, and
    /// each is there once. `keys` names the table's indexes and the columns of
    /// their keys, which stay the same. Returns how many rows it were.
    pub fn renew_rows(&mut self, rel: u32, packed: Vec<Packed>, except: &BTreeSet<Tid>, instead: Packed, keys: Vec<(u32, Vec<usize>)>)
        -> Result<usize, SqlError> {
        let xmin = self.row_xid()?;
        let mut rows = Vec::with_capacity(packed.iter().fold(0usize, |n, p| n.saturating_add(p.count)));
        for some in packed { some.stamped(xmin, except, &mut rows)?; }
        instead.stamped(xmin, &BTreeSet::new(), &mut rows)?;
        let count = rows.len();
        if count == 0 { return Ok(0); }
        if rows.iter().any(|r| synthetic(r.0)) { return Err(corrupt()); }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let renewal = Renewal::of(rows, keys);
        if renewal.count < LEAST {
            let mut new = Vec::with_capacity(renewal.count);
            for change in renewal.singly(rel)? {
                let Change::Rewrite(_, tid, row, _) = &change else { return Err(corrupt()); };
                new.push((Edit::Row(rel, Some(*tid), Some((*tid, row.clone()))), change));
            }
            self.append_many(new)?;
            let tids: Vec<Tid> = renewal.iter().map(|r| r.0).collect();
            self.touch(rel, &tids);
            return Ok(count);
        }
        let renewal = Arc::new(renewal);
        self.append_many(vec![(Edit::Renew(rel, renewal.clone()), Change::Renew(rel, renewal.clone()))])?;
        self.note_renewal(rel, renewal);
        Ok(count)
    }

    /// Put the rows into the store page by page. Those for which their page
    /// has no room go to another one, with their entries in the indexes.
    pub(crate) fn apply_renewal(&mut self, moved: &mut crate::run::Moved, rel: u32, new: &Arc<Renewal>) -> Result<(), SqlError> {
        let xmin = self.row_xid()?;
        let kept = self.private.kept.contains(&rel);
        let later;
        let new = match self.last_fill(rel)? {
            0 => new,
            number => { later = Arc::new(new.numbered(number)?); &later }
        };
        // Where each row is, and what it was called when it was changed.
        let mut rows: Vec<(Tid, &RowEntry)> = Vec::with_capacity(new.count);
        let mut same = true;
        for row in new.iter() {
            let tid = moved.find(rel, row.0).unwrap_or(row.0);
            same &= tid == row.0;
            rows.push((tid, row));
        }
        if !same { rows.sort_unstable_by(|a, b| a.0.cmp(&b.0)); }
        // The new version of a row that leaves its page is there before the
        // old one goes. So it never gets the place of another one that leaves,
        // which the image would still have.
        let mut late = Vec::new();
        let mut leaving = Vec::new();
        let mut bytes = Vec::new();
        let mut pages = Vec::new();
        let mut rest: &[(Tid, &RowEntry)] = &rows;
        while let Some(first) = rest.first() {
            let count = rest.iter().take_while(|r| r.0.0 == first.0.0).count();
            let (page, next) = rest.split_at_checked(count).ok_or_else(corrupt)?;
            rest = next;
            // Longer ones are in several tuples.
            let whole = page.iter().all(|r| {
                let row = r.1.1.2.as_slice();
                row.len() <= storage::heap_page::MAX_TUPLE_SIZE && (kept || codec::written_by(row, xmin))
            });
            if !whole || count < FULL { late.extend_from_slice(page); continue; }
            let gone = self.leaving(rel, first.0.0, page)?;
            for (row, _) in page.iter().zip(&gone).filter(|r| *r.1) {
                bytes.push(alone(row.1));
                leaving.push(*row);
            }
            pages.push((page, gone));
        }
        // For the image, that is one change of each row: who waits for a row
        // finds it at its new place.
        let noted = std::mem::take(&mut self.journal.limit);
        let placed = if bytes.is_empty() { Ok(Vec::new()) } else { self.insert_run(rel, bytes.clone()) };
        self.journal.limit = noted;
        let placed = placed?;
        if placed.len() != leaving.len() { return Err(corrupt()); }
        for (page, gone) in pages { self.renew_page(rel, page, &gone, &mut late)?; }
        let others = late.len().saturating_add(leaving.len());
        if noted != 0 && others < rows.len() {
            let all = if same && others == 0 { new.clone() } else {
                let mut left: Vec<Tid> = late.iter().chain(&leaving).map(|r| r.0).collect();
                left.sort_unstable();
                let mut left = left.into_iter().peekable();
                let mut done = Vec::with_capacity(rows.len().saturating_sub(others));
                for (tid, row) in &rows {
                    if left.peek().map_or(false, |t| t == tid) { left.next(); continue; }
                    done.push((*tid, row.1.clone()));
                }
                Arc::new(Renewal::of(done, Vec::new()))
            };
            self.journal.push(Edit::Renew(rel, all));
        }
        if noted != 0 {
            for (((tid, _), to), bytes) in leaving.iter().zip(&placed).zip(bytes) {
                self.journal.push(Edit::Row(rel, Some(*tid), Some((*to, bytes))));
            }
        }
        self.lead_to(moved, rel, new, leaving, placed)?;
        for (tid, row) in late {
            let physical = self.put_bytes(rel, Some(tid), &alone(row))?;
            if physical == tid { continue; }
            moved.note(rel, row.0, physical);
            for (index, key) in new.keys_of(row.1.2.as_slice())? {
                if !self.index_edit(index, &key, tid, false)? || !self.index_edit(index, &key, physical, true)? { return Err(corrupt()); }
            }
        }
        Ok(())
    }

    /// Have the indexes say that these rows are where they were `placed`.
    fn lead_to(&mut self, moved: &mut crate::run::Moved, rel: u32, new: &Renewal, rows: Vec<(Tid, &RowEntry)>, placed: Vec<Tid>)
        -> Result<(), SqlError> {
        if rows.is_empty() { return Ok(()); }
        let mut pairs: BTreeMap<u32, (Vec<Pair>, Vec<Pair>)> = BTreeMap::new();
        for ((tid, row), to) in rows.into_iter().zip(placed) {
            moved.note(rel, row.0, to);
            for (index, key) in new.keys_of(row.1.2.as_slice())? {
                let (_, tree) = self.tree(index)?;
                let spec = tree.specification();
                let encoded = spec.key(&key)?;
                let alone = spec.unique && !key.iter().any(|v| v.is_null());
                let key = Arc::new(key);
                let (old, new) = pairs.entry(index).or_default();
                old.push((NewPair::copied(&encoded, tid, false), tid, key.clone()));
                new.push((NewPair::new(encoded, to, alone), to, key));
            }
        }
        for (index, (mut old, new)) in pairs {
            self.unpair_all(index, &mut old)?;
            if !self.pair_run(index, new)? { return Err(corrupt()); }
        }
        Ok(())
    }

    /// Which of these rows of one page have to leave it.
    fn leaving(&self, rel: u32, n: u32, rows: &[(Tid, &RowEntry)]) -> Result<Vec<bool>, SqlError> {
        let db = self.shared()?;
        let s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        if phys == SYSTEM { return Err(corrupt()); }
        let table = crate::txn::heap(&s, phys)?;
        let new: Vec<(u16, &[u8])> = rows.iter().map(|r| (r.0.1, r.1.1.2.as_slice())).collect();
        table.crowded(n, &new)
    }

    /// Change rows of one page, given in the order of their slots, and take
    /// out those that are `gone`. Those that it can't hold go to `late`.
    fn renew_page<'a>(&mut self, rel: u32, rows: &[(Tid, &'a RowEntry)], gone: &[bool], late: &mut Vec<(Tid, &'a RowEntry)>)
        -> Result<(), SqlError> {
        let n = match rows.first() { Some(row) => row.0.0, None => return Ok(()) };
        let db = self.shared()?;
        let mut s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        if phys == SYSTEM { return Err(corrupt()); }
        let table = crate::txn::heap(&s, phys)?;
        let new: Vec<(u16, Option<&[u8]>)> = rows.iter().zip(gone).map(|(r, gone)| (r.0.1, (!gone).then_some(r.1.1.2.as_slice()))).collect();
        // The first tuples of long rows, whose other parts go afterwards.
        let mut long = Vec::new();
        let mut logged = false;
        let result = table.renew_run(n, &new, &mut |old, taken, ops| {
            // Undo goes backwards. A row that left finds its room again only
            // once those that got longer in it are as they were, so it is
            // the first here.
            let changed = rows.iter().zip(gone).zip(taken).filter(|r| *r.1).map(|r| r.0);
            for ((tid, _), _) in changed.clone().filter(|r| *r.1).chain(changed.filter(|r| !*r.1)) {
                let before = recovery::Before::capture(phys, *tid, old)?;
                match before.row() {
                    None => return Err(corrupt()),
                    Some(row) if crate::spill::is_part(row) => return Err(crate::txn::missing()),
                    Some(row) if crate::spill::is_long(row) => long.push(row.to_vec()),
                    _ => {}
                }
                let prev = self.last;
                let (start, end) = db.wal.append_at(&Record::new(self.xid, prev, before.logical()))?;
                logged = true;
                self.last = end;
                self.steps.push(Step::page(start, prev, before));
                self.told(&s)?;
            }
            let mut end = 0;
            for op in ops {
                end = db.wal.append(&db.page_change(phys, n, op))?;
                s.dirty.entry((phys, n)).or_insert(end);
            }
            Ok(end)
        });
        s.active = Some((self.xid, self.last));
        if result.is_err() && logged { self.failed = true; }
        let taken = result?;
        late.extend(rows.iter().zip(&taken).filter(|r| !*r.1).map(|r| *r.0));
        for head in long {
            for part in crate::spill::parts_of(&table, &head)? { self.edit_tuple(&db, &mut s, phys, Some(part), None)?; }
        }
        Ok(())
    }
}
