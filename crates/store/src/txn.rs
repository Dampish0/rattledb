//! The only transactional WAL chain consists of logical slot changes and
//! CLRs. All physiological records are redo-only (xid zero).
use crate::leaves::Keys;
use crate::snapshot::Edit;
use crate::{codec, corrupt, decode_row, encode_row, recovery, spaces::Ddl, Shared, State, Tid, SYSTEM, SHARED_SPACE};
use std::collections::BTreeMap;
use std::sync::Arc;
use storage::{apply, EditLog, Heap, Page, PageOp};
use types::{SqlError, Value};
use wal::{Kind, PageFrame, Record};

pub(crate) struct Step {
    start: u64,
    prev: u64,
    before: Undo,
    pub(crate) ddl: Option<Ddl>,
}

pub(crate) enum Undo {
    Heap(recovery::Before),
    Pair(Vec<u8>),
    /// A run of new pairs, and where their keys' values are.
    Pairs(Arc<Vec<u8>>, KeySource),
}

/// Where to find the values of the keys in a run. Only a transaction that is
/// prepared for a two-phase commit needs them.
pub(crate) enum KeySource {
    /// The address and the values of each.
    Each(Vec<(Tid, Arc<Vec<Value>>)>),
    /// In these columns of the rows.
    Rows(Arc<Vec<usize>>),
}

/// What a run or an edit has for `Txn::journal_log`.
pub(crate) enum KeyValues {
    Known(crate::index::PairEdit),
    /// A new pair of this relation, for a row at this address, whose key is in
    /// these columns.
    InRow(u32, Tid, Arc<Vec<usize>>),
}

impl Step {
    pub(crate) fn page(start: u64, prev: u64, before: recovery::Before) -> Step {
        Step { start, prev, before: Undo::Heap(before), ddl: None }
    }
    pub(crate) fn pair(start: u64, prev: u64, undo: Vec<u8>) -> Step {
        Step { start, prev, before: Undo::Pair(undo), ddl: None }
    }
    pub(crate) fn pairs(start: u64, prev: u64, undo: Arc<Vec<u8>>, from: KeySource) -> Step {
        Step { start, prev, before: Undo::Pairs(undo, from), ddl: None }
    }
}

/// The record of a whole page, made before whoever changes the page has the
/// installer lease. It is good as long as the page has this LSN.
pub(crate) struct Ready {
    pub(crate) rel: u32,
    pub(crate) n: u32,
    pub(crate) lsn: u64,
    pub(crate) frame: PageFrame,
}

/// How the log tells of one change of a page.
enum Logged { Page(PageFrame), Change(Record) }

/// Logs one edit of a heap, and before that how to undo it.
struct Noting<'a> {
    tx: &'a mut Txn,
    db: &'a Shared,
    dirty: &'a mut BTreeMap<(u32, u32), u64>,
    rel: u32,
    /// The slot whose earlier state was logged last.
    previous: Option<Tid>,
    /// This one must start a row (crate::spill).
    start: Option<Tid>,
    /// Who else reads the store meanwhile.
    live: Option<Arc<crate::Space>>,
}

impl EditLog for Noting<'_> {
    fn image(&mut self, n: u32, lsn: u64) -> Result<Option<u64>, SqlError> {
        let Ok(i) = self.tx.images.binary_search_by_key(&(self.rel, n), |r| (r.rel, r.n)) else { return Ok(None); };
        let ready = self.tx.images.remove(i);
        // Another commit was faster.
        if ready.lsn != lsn { return Ok(None); }
        let end = self.db.wal.append_page(&ready.frame)?;
        self.dirty.entry((self.rel, n)).or_insert(end);
        Ok(Some(end))
    }

    fn change(&mut self, tid: Tid, page: &Page, op: &PageOp) -> Result<u64, SqlError> {
        // An image is encoded without a copy in between.
        let logged = match op {
            PageOp::FullImage(p) => Logged::Page((crate::images::Target { file: self.rel, packs: self.db.packs() }).frame(tid.0, storage::IMAGE, p)?),
            _ => Logged::Change(Record::new(0, 0, recovery::page_record(self.rel, tid.0, op))),
        };
        let mut done = None;
        if self.previous != Some(tid) {
            let before = recovery::Before::capture(self.rel, tid, page)?;
            if self.start == Some(tid) && before.row().map_or(true, crate::spill::is_part) {
                return Err(SqlError::new("02000", "heap tuple not found".to_string()));
            }
            let prev = self.tx.last;
            let undo = Record::new(self.tx.xid, prev, before.logical());
            let (start, end) = match &logged {
                Logged::Page(_) => self.db.wal.append_at(&undo)?,
                Logged::Change(redo) => {
                    let (start, end, last) = self.db.wal.append_two(&undo, redo)?;
                    done = Some(last);
                    (start, end)
                }
            };
            self.tx.last = end;
            self.tx.steps.push(Step { start, prev, before: Undo::Heap(before), ddl: None });
            self.previous = Some(tid);
            self.tx.trace();
            if let Some(live) = &self.live { self.tx.tell(live)?; }
        }
        let end = match (done, &logged) {
            (Some(end), _) => end,
            (None, Logged::Page(frame)) => self.db.wal.append_page(frame)?,
            (None, Logged::Change(redo)) => self.db.wal.append(redo)?,
        };
        self.dirty.entry((self.rel, tid.0)).or_insert(end);
        Ok(end)
    }
}

/// Statement boundary. The anchor rejects a stale mark from a discarded branch.
#[derive(Clone, Copy)]
pub struct Mark {
    pub(crate) intents: usize,
    pub(crate) locks: usize,
    changes: (usize,usize,bool),
    pub(crate) temporary: usize,
    xid: u64,
    depth: usize,
    anchor: Option<u64>,
}

/// Explicitly commit or abort. Abandoning a writer leaves recovery in
/// charge of its undo chain and prevents any further work on this handle.
pub struct Txn {
    pub locks: Option<crate::locks::Client>,
    pub(crate) ssi: Option<crate::ssi::Session>,
    pub(crate) private: crate::private::Writes,
    pub temp: crate::Temporary,
    pub(crate) snapshot: Option<crate::SnapshotGuard>,
    pub(crate) sequencer: Option<crate::Sequencer>,
    /// A snapshot transaction's ID, assigned at its first write; for the
    /// physical writer, whether txid_current() exposed its ID.
    pub(crate) early: std::cell::Cell<u64>,
    /// What `finished` said, until the next snapshot.
    pub(crate) seen: std::cell::RefCell<Option<types::xids::Snapshot>>,
    pub(crate) journal: crate::snapshot::Journal,
    pub(crate) owner: Option<Arc<Shared>>,
    pub(crate) xid: u64,
    /// Database whose relations and catalog partition this handle uses.
    pub(crate) space: u32,
    /// A shared catalog row changed; other databases must reload.
    pub(crate) shared_write: bool,
    /// A catalog row or relation of this database changed.
    pub(crate) local_write: bool,
    /// Commit synchronously even for an asynchronous writer.
    pub(crate) force_sync: bool,
    /// The caller syncs the log and shows the commit after that.
    later: bool,
    pub(crate) last: u64,
    pub(crate) steps: Vec<Step>,
    pub(crate) failed: bool,
    /// Sticky: a snapshot reader reached a write path. Its statement
    /// result is void even if a procedural handler caught the error.
    denied: std::cell::Cell<bool>,
    /// Definitions have moved on: the statement runs again on new ones.
    pub(crate) outdated: std::cell::Cell<bool>,
    /// The commit whose definitions the running statement uses.
    pub(crate) known: crate::Csn,
    /// It reads only this part of each relation, of so many.
    pub(crate) part: Option<(usize,usize)>,
    /// How many other threads may help to put a private set into the store.
    pub helpers: usize,
    /// See `pack_images`.
    pub(crate) packs: bool,
    /// What was made of its private set before the installer lease.
    pub(crate) prebuilt: Option<crate::prebuilt::Prebuilt>,
    /// Records of whole pages for the same purpose.
    pub(crate) images: Vec<Ready>,
    /// Pairs of a load that wait to be sorted.
    pub(crate) held: Vec<crate::held::Held>,
    /// See `keep_plain`.
    plain: BTreeMap<u32, Vec<bool>>,
    /// While it writes to the store: where the rows of open cursors are.
    pub(crate) trail: std::cell::RefCell<Option<Box<crate::trail::Trail>>>,
}

pub(crate) fn missing() -> SqlError {
    SqlError::new("42P01", "relation does not exist".to_string())
}

fn invalid() -> SqlError {
    SqlError::new("25P02", "transaction is not usable".to_string())
}

pub(crate) fn heap(s: &State, rel: u32) -> Result<Arc<Heap>, SqlError> {
    s.heaps.get(&rel).cloned().ok_or_else(missing)
}

/// How many rows of a scan are tested before it judges whether that helps.
const SAMPLE: usize = 64;

/// A row as a scan finds it.
pub(crate) enum Stored<'a> {
    /// Of a temporary table.
    Row(&'a [Value]),
    Bytes(&'a [u8]),
}

impl Stored<'_> {
    pub(crate) fn values(&self, keep: &[bool], row: &mut Vec<Value>) -> Result<(), SqlError> {
        match self {
            Stored::Row(values) => {
                row.clear();
                row.extend_from_slice(values);
                Ok(())
            }
            Stored::Bytes(bytes) => codec::decode_into(bytes, keep, row),
        }
    }
}

/// Reads many rows of one relation by their addresses.
pub struct Getter<'a> {
    tx: &'a Txn,
    rel: u32,
    finder: Option<crate::leaves::Finder<'a,crate::leaves::RowEntry>>,
    /// Rows that were looked for together, in the order they are read in.
    ahead: std::vec::IntoIter<crate::snapshot::Sight>,
}

impl Getter<'_> {
    /// Says which rows `read` will be asked for next, in that order. Then they
    /// are looked for together, which is faster if they are far apart.
    pub fn expect(&mut self, tids: &[Tid]) -> Result<(), SqlError> {
        if self.finder.is_none() { return Ok(()); }
        if let Some(view) = self.tx.sight(self.rel)? { self.ahead = view.sights(self.rel, tids).into_iter(); }
        Ok(())
    }

    /// The bytes of a row, for [`crate::Packed::splice`]. None if there is no
    /// such row, or if it isn't in an image.
    pub fn stored(&mut self, tid: Tid) -> Result<Option<&[u8]>, SqlError> {
        let Some(finder) = &mut self.finder else { return Ok(None); };
        Ok(finder.seek(&tid)?.map(|found| found.1.2.as_slice()))
    }

    /// The same for somebody who holds on to them.
    pub(crate) fn held(&mut self, tid: Tid) -> Result<Option<crate::bytes::Bytes>, SqlError> {
        let Some(finder) = &mut self.finder else { return Ok(None); };
        Ok(finder.seek(&tid)?.map(|found| found.1.2.clone()))
    }

    /// [`Txn::get_wanted`] into `row`, whatever that holds. False if there is
    /// no such row.
    pub fn read(&mut self, tid: Tid, keep: &[bool], row: &mut Vec<Value>) -> Result<bool, SqlError> {
        let Some(finder) = &mut self.finder else {
            let Some(found) = self.tx.get_wanted(self.rel, tid, keep)? else { return Ok(false); };
            *row = found;
            return Ok(true);
        };
        let sight = self.ahead.next();
        let (slot, bytes) = match sight.as_ref().and_then(|s| s.at(tid)) {
            Some(found) => found,
            None => match finder.seek(&tid)? {
                Some((_, (slot, _, bytes))) => (slot, bytes.as_slice()),
                None => return Ok(false),
            },
        };
        if tid.1 != u16::MAX {
            if let (Some(s), Some(view)) = (&self.tx.ssi, &self.tx.snapshot) { s.read_tuple(self.rel, view.identity(self.rel, *slot))?; }
        }
        codec::decode_into(bytes, keep, row)?;
        Ok(true)
    }
}

impl Txn {
    pub(super) fn new(owner: Arc<Shared>, xid: u64, space: u32) -> Txn {
        Txn { locks: None, ssi: None, private: crate::private::Writes::default(), temp: crate::Temporary::default(), plain: BTreeMap::new(), owner: Some(owner), snapshot: None,
            sequencer: None, early: std::cell::Cell::new(0), seen: std::cell::RefCell::new(None), journal: crate::snapshot::Journal::default(), xid, space, shared_write: false,
            local_write: false, force_sync: false, later: false, last: 0, steps: Vec::new(), failed: false, denied: std::cell::Cell::new(false),
            outdated: std::cell::Cell::new(false), known: 0, part: None, helpers: 0, packs: false, prebuilt: None, images: Vec::new(), held: Vec::new(), trail: Default::default() }
    }

    /// Readers deliberately have no capability to access the live store.
    pub fn reader(root: crate::SnapshotGuard) -> Txn {
        let known = root.changes().csn;
        Txn { locks: None, ssi: None, private: crate::private::Writes::default(), temp: crate::Temporary::default(), plain: BTreeMap::new(), owner: None, snapshot: Some(root),
            sequencer: None, early: std::cell::Cell::new(0), seen: std::cell::RefCell::new(None), journal: crate::snapshot::Journal::default(), xid: 0, space: SHARED_SPACE,
            shared_write: false, local_write: false, force_sync: false, later: false, last: 0, steps: Vec::new(), failed: false,
            denied: std::cell::Cell::new(false), outdated: std::cell::Cell::new(false), known, part: None, helpers: 0, packs: false, prebuilt: None, images: Vec::new(), held: Vec::new(), trail: Default::default() }
    }

    /// What this transaction reads from, its own changes included, for
    /// readers that finish before it goes on. `None` if that is the store.
    pub fn seen_from(&self) -> Result<Option<crate::SnapshotGuard>, SqlError> { Ok(self.all_seen()?.cloned()) }

    /// A reader of part `part` of `of` of the rows of any relation. Numbered
    /// from 0, the parts one after the other are all rows in their order.
    pub fn part_reader(root: crate::SnapshotGuard, part: usize, of: usize) -> Txn {
        let mut tx = Self::reader(root);
        tx.part = Some((part,of));
        tx
    }

    /// Which of `n` things in a list a `part_reader` has to deal with.
    pub fn share(&self, n: usize) -> std::ops::Range<usize> {
        let Some((part,of)) = self.part else { return 0..n; };
        let edge = |part: usize| if part >= of { n } else { n.saturating_mul(part) / of.max(1) };
        edge(part)..edge(part.saturating_add(1))
    }

    pub fn attach_ssi(&mut self, session: Option<crate::ssi::Session>) {
        self.ssi = session;
    }

    pub fn ssi_session(&self) -> Option<crate::ssi::Session> {
        self.ssi.clone()
    }

    /// Explicitly record a relation-level SIREAD predicate lock (used by
    /// non-btree index probes whose key space does not preserve SQL order).
    pub fn read_relation(&self, rel: u32) -> Result<(), SqlError> {
        if !self.temp.contains(rel) {
            if let Some(s) = &self.ssi { s.read_relation(rel)?; }
        }
        Ok(())
    }

    pub fn statement(&mut self, command: crate::CommandId, limit: usize) {
        self.journal.command = command;
        self.journal.limit = limit;
        if self.owner.is_some() { *self.seen.get_mut() = None; }
    }

    pub fn read_view(&self) -> bool { self.snapshot.is_some() }
    pub fn private_writer(&self) -> bool { self.private.enabled }

    /// The root that this reader sees, to keep reading it after later
    /// statements have taken newer ones. A writer has none, and a private
    /// writer's root must stay unshared.
    pub fn root(&self) -> Option<crate::SnapshotGuard> {
        if self.private.enabled { None } else { self.filled().cloned() }
    }

    /// Whether the relation exists for this transaction's reads.
    pub fn has_relation(&self, rel: u32) -> bool {
        match &self.snapshot {
            Some(_) => self.filled().map_or(false,|view| view.has_relation(rel)),
            None => self.shared().and_then(|db| { let s = db.lock()?; self.resolve(&s, rel) }).is_ok(),
        }
    }
    pub fn pending(&self) -> bool { !self.private.edits.is_empty() }
    /// How many edits that is. Each pair of a new index counts as one.
    pub fn edit_count(&self) -> usize { self.private.count }

    /// Whether a table got a new file, which `edit_count` doesn't show.
    pub fn renewed(&self) -> bool {
        self.private.edits.iter().any(|(_, e)| matches!(e, Edit::Clear(_) | Edit::Refill(..)))
    }

    /// Record that a reader attempted a write. Only a writer clears it,
    /// by replacing this handle.
    pub fn deny(&self) { if self.snapshot.is_some() { self.denied.set(true); } }
    pub fn denied(&self) -> bool { self.denied.get() || self.out_of_reach() }

    /// Whether it has tried to read what can't be read any more (crate::live).
    pub(crate) fn out_of_reach(&self) -> bool {
        self.snapshot.as_ref().map_or(false, crate::SnapshotGuard::has_failed) || self.checks_failed()
    }
    pub(crate) fn allow(&self) { self.denied.set(false); }

    /// Whether this writer logged or journaled anything. Redo-only sequence
    /// allocations are live store state instead (crate::sequence).
    pub fn wrote(&self) -> bool {
        self.last != 0 || !self.steps.is_empty() || !self.journal.edits.is_empty() || self.journal.overflowed()
    }

    /// The committed image that it reads: its own, or the newest one for the
    /// writer that has the store to itself.
    pub fn image(&self) -> Result<Option<crate::SnapshotGuard>,SqlError> {
        if let Some(root) = self.all_seen()? { return Ok(Some(root.clone())); }
        match &self.locks { Some(l) => l.manager.latest(), None => Ok(None) }
    }

    pub fn repin(&mut self, root: crate::SnapshotGuard) -> Result<(),SqlError> {
        if self.snapshot.is_none() { return Err(invalid()); }
        let known = root.changes().csn;
        if !self.locks.as_ref().map_or(false, |l| l.repeatable) { *self.seen.get_mut() = None; }
        self.join_view();
        self.rebase(root)?;
        self.known = known;
        self.refreshed();
        Ok(())
    }

    pub(crate) fn shared(&self) -> Result<Arc<Shared>, SqlError> {
        if self.failed { return Err(invalid()); }
        self.deny();
        self.owner.clone().ok_or_else(invalid)
    }

    pub(crate) fn edit(&mut self, db: &Shared, s: &mut State, rel: u32, target: Option<Tid>, row: Option<&[u8]>)
        -> Result<Tid, SqlError> {
        // A failed edit leaves these forgotten.
        let entries = if rel == SYSTEM { s.entries.take() } else { None };
        // A long row of a table is several tuples (crate::spill). The old
        // parts go after the new row is in place.
        let tid = if rel == SYSTEM {
            self.edit_tuple(db, s, rel, target, row)?
        } else {
            let long = match row {
                Some(row) if row.len() > storage::heap_page::MAX_TUPLE_SIZE => {
                    // Nothing is written if there is no such row.
                    if let Some(tid) = target { crate::spill::parts(&*heap(s, rel)?, tid)?; }
                    Some(crate::spill::pack(row, |part| self.edit_tuple(db, s, rel, None, Some(part)))?)
                }
                _ => None,
            };
            let first = self.steps.len();
            let tid = self.edit_noting(db, s, rel, target, long.as_deref().or(row), target)?;
            if let Some(from) = target.filter(|from| *from != tid) {
                let last = self.steps.len().saturating_sub(1);
                if let Some(live) = s.live(self.space) { live.moved(self.xid, last, rel, from, tid); }
                if let Some(trail) = self.trail.get_mut() { trail.moved(last, rel, from, tid); }
            }
            // The first step is about the slot that the row was in.
            let old = match self.steps.get(first).map(|step| &step.before) {
                Some(Undo::Heap(before)) if target == Some(before.tid) => match before.row() {
                    Some(tuple) if crate::spill::is_long(tuple) => crate::spill::parts_of(&*heap(s, rel)?, tuple)?,
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            for part in old { self.edit_tuple(db, s, rel, Some(part), None)?; }
            tid
        };
        if let Some(mut entries) = entries {
            entries.follow(target, tid, row)?;
            s.entries = Some(entries);
        }
        Ok(tid)
    }

    /// The same for a row of a table, with a note for the next image.
    fn edit_row(&mut self, rel: u32, target: Option<Tid>, row: Option<Arc<Vec<u8>>>) -> Result<Tid, SqlError> {
        let db = self.shared()?;
        let mut s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        let row = if s.fills.is_empty() { row } else { row.map(|r| codec::numbered(&r, s.last_fill(phys))).transpose()? };
        let tid = self.edit(&db, &mut s, phys, target, row.as_ref().map(|r| r.as_slice()))?;
        if phys != SYSTEM && self.journal.limit != 0 {
            self.journal.push(crate::Edit::Row(rel,target,row.map(|v| (tid,v))));
        }
        Ok(tid)
    }

    /// An encoded row of a private set.
    pub(crate) fn put_bytes(&mut self, rel: u32, target: Option<Tid>, row: &Arc<Vec<u8>>) -> Result<Tid, SqlError> {
        let row = if self.private.kept.contains(&rel) { row.clone() } else { codec::restamp(row, self.row_xid()?)? };
        self.edit_row(rel, target, Some(row))
    }

    /// Change one tuple, logging how to undo it first.
    pub(crate) fn edit_tuple(&mut self, db: &Shared, s: &mut State, rel: u32, target: Option<Tid>, tuple: Option<&[u8]>)
        -> Result<Tid, SqlError> {
        self.edit_noting(db, s, rel, target, tuple, None)
    }

    /// The same. If there is a tuple at `start`, it must start a row.
    fn edit_noting(&mut self, db: &Shared, s: &mut State, rel: u32, target: Option<Tid>, tuple: Option<&[u8]>, start: Option<Tid>)
        -> Result<Tid, SqlError> {
        let table = heap(s, rel)?;
        let live = s.live(self.space);
        let mut log = Noting { tx: self, db, dirty: &mut s.dirty, rel, previous: None, start, live };
        let result = table.edit(target, tuple, &mut log);
        let previous = log.previous;
        s.active = Some((self.xid, self.last));
        if result.is_err() && previous.is_some() {
            // A prefix can have reached WAL even though Heap published nothing.
            self.failed = true;
        }
        result
    }

    /// The id that stamps rows this transaction writes.
    pub fn row_xid(&self) -> Result<u32, SqlError> {
        self.declare()?;
        // A transaction id is 32 bits wide to SQL.
        Ok(self.assign_xid()? as u32)
    }

    /// Say in the directory that rows may have packed values, once one was
    /// made. Every way in which a row gets into the log or a file comes by
    /// here after the row was encoded, mostly with `row_xid`.
    pub(crate) fn declare(&self) -> Result<(), SqlError> {
        if !codec::folded() { return Ok(()); }
        let db = self.owner.as_ref().or(self.sequencer.as_ref().map(|s| s.home()));
        db.map_or(Ok(()), |db| db.need(crate::Feature::PackedValues))
    }

    /// Whether tables may have long values that new rows can get as they are
    /// stored. Those that didn't pack don't count before one was tried.
    pub fn has_long(&self) -> bool {
        codec::failed() || self.owner.as_ref().or(self.sequencer.as_ref().map(|s| s.home())).map_or(false, |db| db.has(crate::Feature::PackedValues))
    }

    /// The columns of a table whose long values stay as they are when this
    /// transaction writes a row: those with the storage EXTERNAL or PLAIN. The
    /// caller says it before it writes. Rows can have such a value packed all
    /// the same, for example from before.
    pub fn keep_plain(&mut self, rel: u32, columns: Vec<bool>) {
        if columns.is_empty() { self.plain.remove(&rel); } else { self.plain.insert(rel, columns); }
    }

    pub(crate) fn plain_columns(&self, rel: u32) -> &[bool] { self.plain.get(&rel).map_or(&[], |c| c) }

    /// A row of a table for this transaction to write, in the place of `old`
    /// if there is one.
    pub(crate) fn stamped_row(&self, rel: u32, row: &[Value], old: Option<Tid>) -> Result<Vec<u8>, SqlError> {
        let (xid,plain) = (self.row_xid()?,self.plain_columns(rel));
        let old = match old {
            Some(tid) if codec::lengthy(row) => match self.sight(rel)? { Some(view) => view.stored(rel,tid)?, None => None },
            _ => None,
        };
        let bytes = match old {
            Some(old) => codec::encode_over(row,xid,plain,old.as_slice())?,
            None => codec::encode_stamped(row,xid,plain)?,
        };
        self.declare()?;
        Ok(bytes)
    }

    /// Temporary rows are writable where no id can be assigned.
    fn temp_stamp(&self) -> u32 { self.row_xid().unwrap_or(codec::FROZEN_XID) }

    /// Catalog rows stay in version one, which holds no id.
    fn row_bytes(&self, rel: u32, row: &[Value], old: Option<Tid>) -> Result<Vec<u8>, SqlError> {
        if rel == SYSTEM { encode_row(row) } else { self.stamped_row(rel,row,old) }
    }

    /// The `xmin` of the current version of a tuple.
    pub fn stamp(&self, rel: u32, tid: Tid) -> Result<u32, SqlError> {
        if self.temp.contains(rel) { return Ok(self.temp.stamp(rel,tid).unwrap_or(codec::FROZEN_XID)); }
        if let Some(view) = self.sight(rel)? { return view.stamp(rel,tid); }
        let db = self.shared()?;
        let s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        match crate::spill::get(&*heap(&s, phys)?, tid)? {
            Some(bytes) => codec::stamp(&crate::filling::present(&s.fills(phys), tid, bytes)?),
            _ => Ok(codec::FROZEN_XID),
        }
    }

    /// How many bytes a packed value of a stored row takes. None if it isn't packed.
    pub fn folded(&self, rel: u32, tid: Tid, column: usize) -> Result<Option<usize>, SqlError> {
        if self.temp.contains(rel) { return Ok(None); }
        if let Some(view) = self.sight(rel)? {
            return Ok(view.stored(rel, tid)?.and_then(|bytes| codec::folded_size(bytes.as_slice(), column)));
        }
        let db = self.shared()?;
        let s = db.lock()?;
        Ok(crate::spill::get(&*heap(&s, self.resolve(&s, rel)?)?, tid)?.and_then(|bytes| codec::folded_size(&bytes, column)))
    }

    /// The TID may be reused after deletion.
    pub fn insert(&mut self, rel: u32, row: &[Value]) -> Result<Tid, SqlError> {
        if self.temp.contains(rel) { let xmin = self.temp_stamp(); return self.temp.edit(rel,None,Some(row.to_vec()),xmin); }
        if self.private.enabled { return self.stage(rel,None,Some(row)); }
        let bytes = self.row_bytes(rel,row,None)?;
        self.edit_row(rel, None, Some(Arc::new(bytes)))
    }

    /// Always keep the returned TID. A growing tuple may move.
    pub fn update(&mut self, rel: u32, tid: Tid, row: &[Value]) -> Result<Tid, SqlError> {
        if self.temp.contains(rel) { let xmin = self.temp_stamp(); return self.temp.edit(rel,Some(tid),Some(row.to_vec()),xmin); }
        if self.private.enabled { return self.stage(rel,Some(tid),Some(row)); }
        let bytes = self.row_bytes(rel,row,Some(tid))?;
        self.edit_row(rel, Some(tid), Some(Arc::new(bytes)))
    }

    /// A missing tuple gives 02000.
    pub fn delete(&mut self, rel: u32, tid: Tid) -> Result<(), SqlError> {
        if self.temp.contains(rel) { return self.temp.edit(rel,Some(tid),None,0).map(|_| ()); }
        if self.private.enabled { return self.stage(rel,Some(tid),None).map(|_|()); }
        self.edit_row(rel, Some(tid), None)?;
        Ok(())
    }

    /// Read the transaction's current version of a tuple.
    pub fn get(&self, rel: u32, tid: Tid) -> Result<Option<Vec<Value>>, SqlError> { self.get_wanted(rel, tid, &[]) }

    /// `get` for a reader that uses some columns only, as with [`Txn::visit_wanted`].
    pub fn get_wanted(&self, rel: u32, tid: Tid, keep: &[bool]) -> Result<Option<Vec<Value>>, SqlError> {
        if let Some(rows) = self.temp.rows(rel) { return Ok(rows.get(&tid).cloned()); }
        if let Some(view) = self.sight(rel)? {
            if tid.1 != u16::MAX {
                if let Some(s) = &self.ssi {
                    if let Some(id) = view.row_id(rel, tid)? { s.read_tuple(rel, id)?; }
                }
            }
            return view.get(rel,tid,keep);
        }
        if rel != SYSTEM {
            if let Some(s) = &self.ssi { s.read_relation(rel)?; }
        }
        let db = self.shared()?;
        let s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        match crate::spill::get(&*heap(&s, phys)?, tid)? {
            Some(bytes) => Ok(Some(codec::decode_wanted(&crate::filling::present(&s.fills(phys), tid, bytes)?, keep)?)),
            None => Ok(None),
        }
    }

    /// Where the rows with these keys are in the unique btree `index`, in the
    /// order of the keys. None if it has to be read key by key.
    pub fn by_keys(&self, index: u32, keys: &[&[Value]]) -> Result<Option<Vec<Option<Tid>>>, SqlError> {
        if self.temp.contains(index) || self.ssi.is_some() || self.private.enabled { return Ok(None); }
        match self.sight(index)? {
            Some(view) => view.sought_all(index, keys).map(Some),
            None => Ok(None),
        }
    }

    pub fn getter(&self, rel: u32) -> Result<Getter<'_>, SqlError> {
        let finder = match self.sight(rel)? {
            Some(view) if !self.temp.contains(rel) && !view.is_live() => Some(view.finder(rel)?),
            _ => None,
        };
        Ok(Getter { tx: self, rel, finder, ahead: Vec::new().into_iter() })
    }

    /// No state lock or heap pin survives a callback. Subqueries can scan
    /// the same table. Heap::scan propagates our private stop signal.
    pub fn visit<F>(&self, rel: u32, mut visit: F) -> Result<(), SqlError>
    where F: FnMut(Tid, Vec<Value>) -> Result<bool, SqlError> {
        self.visit_wanted(rel, &[], |tid, row| visit(tid, std::mem::take(row)))
    }

    /// `visit` for a reader that uses some columns only. `keep` is empty, or
    /// names every column that the relation has. Those that it says no to may
    /// be NULL, which saves decoding them. The next row goes where the last
    /// one was, so `visit` takes out what it wants to hold on to.
    pub fn visit_wanted<F>(&self, rel: u32, keep: &[bool], mut visit: F) -> Result<(), SqlError>
    where F: FnMut(Tid, &mut Vec<Value>) -> Result<bool, SqlError> {
        let mut values = Vec::new();
        self.visit_stored(rel, |tid, row| {
            row.values(keep, &mut values)?;
            visit(tid, &mut values)
        })
    }

    /// `visit_wanted` for a reader that takes few of the rows and doesn't have
    /// to look at them to know which: it gets those that `pick` returns
    /// something for, with that. The others aren't decoded.
    pub fn visit_picked<T, P, F>(&self, rel: u32, keep: &[bool], mut pick: P, mut visit: F) -> Result<(), SqlError>
    where P: FnMut() -> Result<Option<T>, SqlError>, F: FnMut(T, &mut Vec<Value>) -> Result<(), SqlError> {
        let mut values = Vec::new();
        self.visit_stored(rel, |_, row| {
            if let Some(place) = pick()? {
                row.values(keep, &mut values)?;
                visit(place, &mut values)?;
            }
            Ok(true)
        })
    }

    /// `visit_wanted` for a reader that has no use for the rows that fail
    /// `test`, which gets the columns in `reads`. The others of a row are
    /// decoded once it passed. All of `reads` is in `keep`. Rows that pass may
    /// come untested, so `visit` has to test them again.
    pub fn sift<T, F>(&self, rel: u32, reads: &[bool], keep: &[bool], mut test: T, mut visit: F) -> Result<(), SqlError>
    where T: FnMut(&mut Vec<Value>) -> Result<bool, SqlError>, F: FnMut(Tid, &mut Vec<Value>) -> Result<bool, SqlError> {
        let (mut few, mut values) = (Vec::new(), Vec::new());
        let (mut tested, mut passed) = (0usize, 0usize);
        self.visit_stored(rel, |tid, row| {
            // Where most rows pass, reading them twice is the slower way.
            if tested < SAMPLE || passed <= tested / 4 {
                tested = tested.saturating_add(1);
                row.values(reads, &mut few)?;
                if !test(&mut few)? { return Ok(true); }
                passed = passed.saturating_add(1);
            }
            row.values(keep, &mut values)?;
            visit(tid, &mut values)
        })
    }

    /// About how many rows a relation has. `None` where that isn't known
    /// without counting.
    pub fn about(&self, rel: u32) -> Option<usize> {
        match self.temp.rows(rel) {
            Some(rows) => Some(rows.len()),
            None => self.sight(rel).ok().flatten().and_then(|view| view.about(rel)),
        }
    }

    pub(crate) fn visit_stored<F>(&self, rel: u32, mut visit: F) -> Result<(), SqlError>
    where F: FnMut(Tid, Stored) -> Result<bool, SqlError> {
        if let Some(rows) = self.temp.rows(rel) {
            for (&tid,row) in rows { if !visit(tid,Stored::Row(row))? { break; } }
            return Ok(());
        }
        if let Some(view) = self.sight(rel)? {
            if let Some(s) = &self.ssi { s.read_relation(rel)?; }
            let each = |tid: Tid, bytes: &[u8]| visit(tid,Stored::Bytes(bytes));
            return match self.part { Some((part,of)) => view.visit_part(rel,part,of,each), None => view.visit(rel,each) };
        }
        if rel != SYSTEM {
            if let Some(s) = &self.ssi { s.read_relation(rel)?; }
        }
        let db = self.shared()?;
        let s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        let (h, fills) = (heap(&s, phys)?, s.fills(phys));
        drop(s);
        let mut over = crate::fills::Over::new(&fills);
        let mut stopped = false;
        let result = crate::spill::scan(&h, |tid, bytes| {
            let made = over.row(tid, bytes)?;
            if visit(tid, Stored::Bytes(made.as_deref().unwrap_or(bytes)))? { return Ok(()); }
            stopped = true;
            Err(invalid())
        });
        if stopped { Ok(()) } else { result }
    }

    pub fn open_index(&self, rel: u32, spec: btree::Spec) -> Result<(), SqlError> {
        if self.temp.contains(rel) { return Ok(()); }
        if self.snapshot.is_some() { return if self.view()?.has_relation(rel) { Ok(()) } else { Err(corrupt()) }; }
        let db = self.shared()?;
        let mut s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        heap(&s, phys)?;
        crate::index::open(&db, &mut s, phys, spec)?;
        Ok(())
    }

    pub fn build_index(&mut self, spec: btree::Spec, rows: &[(Vec<Value>, Tid)]) -> Result<u32, SqlError> {
        self.build_index_checked(spec, rows, || Ok(()))
    }

    /// Check before each bulk page reaches WAL, including publication of
    /// the root. Registry undo discards a partially built tree on cancel.
    pub fn build_index_checked<F>(&mut self, spec: btree::Spec, rows: &[(Vec<Value>, Tid)], mut check: F)
        -> Result<u32, SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        check()?;
        // A private index is for a heap that `index_heap` names.
        if self.private.definitions { self.deny(); }
        let rel = self.create_relation()?;
        self.fill_index(rel, spec, rows, check)?;
        Ok(rel)
    }

    /// `build_index_checked` for the rows of `heap`. Of a relation that this
    /// transaction created, the index stays in the private set too.
    pub fn index_heap<F>(&mut self, heap: u32, spec: btree::Spec, rows: &[(Vec<Value>, Tid)], mut check: F)
        -> Result<u32, SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        if !self.private.definitions || !self.created(heap) && !self.alters(heap) { return self.build_index_checked(spec, rows, check); }
        check()?;
        self.fill_private(heap, spec, rows, check)
    }

    /// `index_heap` for keys as the tree holds them, in the order of the keys
    /// and then of the addresses. That no two of a unique index are equal has
    /// been checked, so that nothing is encoded, sorted or compared twice.
    pub fn index_keys<F>(&mut self, heap: u32, spec: btree::Spec, keys: impl Into<Keys>, mut check: F)
        -> Result<u32, SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        check()?;
        let keys: Keys = keys.into();
        if self.private.definitions {
            if self.created(heap) || self.alters(heap) { return self.fill_keys(heap, spec, keys, check); }
            self.deny();
        }
        let rel = self.create_relation()?;
        self.load_index(rel, spec, Arc::new(keys), Default::default(), check)?;
        Ok(rel)
    }

    /// `fill_index` with keys as the tree holds them, in order. That no two
    /// of a unique index are equal has been checked.
    pub(crate) fn load_index<F>(&mut self, rel: u32, spec: btree::Spec, keys: Arc<Keys>, ready: crate::leafing::Leaves, mut check: F)
        -> Result<(), SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        let db = self.shared()?;
        let mut s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        let tree = Arc::new(btree::Btree::create(db.pool.clone(), phys, spec.clone())?);
        tree.set_redo_lsn(s.horizon)?;
        tree.raise(&mut crate::leafing::Rising::new(&keys, ready, crate::index::Building { db: &db, state: &mut s, helpers: self.helpers, ready: Default::default(), check: &mut check }))?;
        s.trees.insert(phys, tree);
        // The next image takes the keys as they are instead of reading them.
        self.journal.push(Edit::Fill(rel, Arc::new(spec), keys));
        Ok(())
    }

    /// Put an index of these entries into a new file of `rel`.
    pub(crate) fn refill_stored<F>(&mut self, rel: u32, keys: Arc<Keys>, check: F) -> Result<(), SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        self.refill_into(rel, keys, None, Default::default(), check)
    }

    /// The same. `file` is the number that it gets, if it was taken before,
    /// and `ready` has leaves that were made for it.
    pub(crate) fn refill_into<F>(&mut self, rel: u32, keys: Arc<Keys>, file: Option<u32>, ready: crate::leafing::Leaves,
        mut check: F) -> Result<(), SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        let spec = self.tree(rel)?.1.specification().clone();
        let db = self.shared()?;
        let mut s = db.lock()?;
        let phys = match file {
            Some(new) => { self.replace_with(&db, &mut s, rel, new)?; new }
            None => self.replace_file(&db, &mut s, rel)?.1,
        };
        let tree = Arc::new(btree::Btree::create(db.pool.clone(), phys, spec)?);
        tree.set_redo_lsn(s.horizon)?;
        tree.raise(&mut crate::leafing::Rising::new(&keys, ready, crate::index::Building { db: &db, state: &mut s, helpers: self.helpers, ready: Default::default(), check: &mut check }))?;
        s.trees.insert(phys, tree);
        self.journal.push(Edit::Refill(rel, keys));
        Ok(())
    }

    /// Make the empty relation `rel` an index of these rows.
    pub(crate) fn fill_index<F>(&mut self, rel: u32, spec: btree::Spec, rows: &[(Vec<Value>, Tid)], mut check: F)
        -> Result<(), SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        let db = self.shared()?;
        let mut s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        let tree = Arc::new(btree::Btree::create(db.pool.clone(), phys, spec)?);
        tree.set_redo_lsn(s.horizon)?;
        tree.bulk_build(rows, None, &mut crate::index::Building { db: &db, state: &mut s, helpers: 0, ready: Default::default(), check: &mut check })?;
        s.trees.insert(phys, tree);
        Ok(())
    }

    /// The physical relation and its open tree.
    pub(crate) fn tree(&self, rel: u32) -> Result<(u32, Arc<btree::Btree>), SqlError> {
        if self.held.iter().any(|h| h.index == rel) { return Err(corrupt()); }
        self.bare_tree(rel)
    }

    /// The same if pairs still wait for it, too.
    pub(crate) fn bare_tree(&self, rel: u32) -> Result<(u32, Arc<btree::Btree>), SqlError> {
        let db = self.shared()?;
        let s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        heap(&s, phys)?;
        Ok((phys, s.trees.get(&phys).cloned().ok_or_else(missing)?))
    }

    pub fn check_index(&self, rel: u32) -> Result<(), SqlError> {
        self.tree(rel)?.1.check()
    }

    pub fn range<F>(&self, rel: u32, lo: btree::Bound<'_>, hi: btree::Bound<'_>,
        direction: btree::Direction, visit: F) -> Result<(), SqlError>
    where F: FnMut(&[u8], Tid) -> Result<bool, SqlError> {
        if self.temp.contains(rel) { return self.temp.range(rel,lo,hi,direction,visit); }
        if let Some(view) = self.sight(rel)? {
            if let Some(s) = &self.ssi {
                s.read_range(rel, view.range_pred(rel, lo, hi)?)?;
            }
            return view.range(rel,lo,hi,direction,visit);
        }
        let (_, tree) = self.tree(rel)?;
        if rel != SYSTEM {
            if let Some(s) = &self.ssi {
                let spec = tree.specification();
                let edge = |b: btree::Bound<'_>| -> Result<Option<Vec<u8>>, SqlError> {
                    match b {
                        btree::Bound::Unbounded => Ok(None),
                        btree::Bound::Included(v) | btree::Bound::Excluded(v) => {
                            Ok(Some(btree::encode(&spec.columns, v)?))
                        }
                    }
                };
                let pred = crate::ssi::RangePred {
                    low: edge(lo)?,
                    lo_inc: !matches!(lo, btree::Bound::Excluded(_)),
                    high: edge(hi)?,
                    hi_inc: !matches!(hi, btree::Bound::Excluded(_)),
                };
                s.read_range(rel, pred)?;
            }
        }
        tree.range_isolated(lo, hi, direction, visit)
    }

    /// Log the inverse before any structural or leaf change. The caller
    /// supplies a new pair for insertion and a live one for removal.
    pub fn index_edit(&mut self, rel: u32, key: &[Value], tid: Tid, insert: bool) -> Result<bool, SqlError> {
        if self.temp.contains(rel) { return self.temp.pair(rel,key,tid,insert); }
        let (phys, tree) = self.tree(rel)?;
        let db = self.shared()?;
        let mut s = db.lock()?;
        let payload = crate::index::pair(phys, tree.specification(), key, tid, !insert)?;
        let prev = self.last;
        let (start, end) = db.wal.append_at(&Record::new(self.xid, prev, Kind::Logical { payload: payload.clone() }))?;
        self.last = end;
        self.steps.push(Step { start, prev, before: Undo::Pair(payload), ddl: None });
        self.told(&s)?;
        s.active = Some((self.xid, self.last));
        let mut log = |r, n, op: &btree::BtreeOp| crate::index::append(&db, &mut s, r, n, op);
        let changed = if insert {
            matches!(tree.insert(key, tid, &mut log)?, btree::InsertResult::Inserted)
        } else {
            tree.delete(key, tid, &mut log)?
        };
        if changed && self.journal.limit != 0 {
            self.journal.push(crate::Edit::Pair(rel,tree.specification().key(key)?,tid,insert));
        }
        Ok(changed)
    }

    /// Materialize the statement's input in TID order before updating it.
    pub fn scan(&self, rel: u32) -> Result<Vec<(Tid, Vec<Value>)>, SqlError> {
        self.scan_checked(rel, || Ok(()))
    }

    /// Check for cancellation during materialization, before decoding and
    /// allocating each row. The callback must not reenter the store.
    pub fn scan_checked<F>(&self, rel: u32, mut check: F) -> Result<Vec<(Tid, Vec<Value>)>, SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        if let Some(view) = self.sight(rel)? {
            if !self.temp.contains(rel) {
                if let Some(s) = &self.ssi { s.read_relation(rel)?; }
                let mut out = Vec::new();
                view.visit(rel, |tid,bytes| { check()?; out.push((tid,decode_row(bytes)?)); Ok(true) })?;
                return Ok(out);
            }
        }
        if let Some(rows) = self.temp.rows(rel) {
            let mut out = Vec::new();
            for (&tid,row) in rows { check()?; out.push((tid,row.clone())); }
            return Ok(out);
        }
        if rel != SYSTEM {
            if let Some(s) = &self.ssi { s.read_relation(rel)?; }
        }
        let db = self.shared()?;
        let s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        let fills = s.fills(phys);
        let mut over = crate::fills::Over::new(&fills);
        let mut rows = Vec::new();
        crate::spill::scan(&*heap(&s, phys)?, |tid, bytes| {
            check()?;
            let made = over.row(tid, bytes)?;
            rows.push((tid, decode_row(made.as_deref().unwrap_or(bytes))?));
            Ok(())
        })?;
        Ok(rows)
    }

    /// The index edits of the undo stack, oldest first.
    pub(crate) fn pair_steps(&self) -> impl Iterator<Item=Result<KeyValues,SqlError>> + '_ {
        self.steps.iter().flat_map(|step| edits(&step.before))
    }

    /// Metadata-only objects share the permanent OID allocator with heaps.
    /// Allocation redo survives rollback, so a dropped signature cannot alias
    /// a cached plan that still holds its old OID.
    pub fn catalog_oid(&mut self) -> Result<u32, SqlError> {
        if self.private.definitions { return self.reserve_oid(); }
        let db = self.shared()?;
        let mut s = db.lock()?;
        let rel = s.next_rel;
        s.next_rel = rel.checked_add(1).ok_or_else(|| SqlError::new("54000", "OID exhausted".to_string()))?;
        db.wal.append(&Record::new(0, 0, recovery::allocation(rel)))?;
        Ok(rel)
    }

    /// The physical relation length includes pages awaiting a checkpoint.
    pub fn relation_bytes(&self, oid: u32) -> Result<i64,SqlError> {
        if self.temp.contains(oid) { return Ok(0); }
        if let Some(view) = self.sight(oid)? { return view.size(oid); }
        let db = self.shared()?;
        let s = db.lock()?;
        Ok(i64::from(s.pages(db.pool.files(), self.resolve(&s, oid)?)?).saturating_mul(8192))
    }

    /// Capture a statement start without touching disk.
    pub fn mark(&self) -> Mark {
        Mark { intents:self.private.edits.len(), locks:self.locks.as_ref().map_or(0,|l|l.manager.mark(l.pid)), changes: self.journal.mark(), temporary: self.temp.mark(),xid: self.xid, depth: self.steps.len(), anchor: self.steps.last().map(|s| s.start) }
    }

    /// Whoever reads the store meanwhile has to know of the last step before
    /// anything changes, and so has the trail of the cursors.
    pub(crate) fn told(&mut self, s: &State) -> Result<(), SqlError> {
        self.trace();
        s.live(self.space).map_or(Ok(()), |live| self.tell(&live))
    }

    fn trace(&mut self) {
        let Some(trail) = self.trail.get_mut() else { return; };
        if let Some(Undo::Heap(before)) = self.steps.last().map(|step| &step.before) {
            trail.step(self.steps.len().saturating_sub(1), before);
        }
    }

    /// From now on, know where the rows of these tables go: a cursor is open
    /// that has read them. Returns the number of the step from which
    /// `whither` follows them. None if this transaction doesn't write to the
    /// store itself, so that `whereabouts` finds them.
    pub fn watch(&self, tables: &std::collections::BTreeSet<u32>) -> Result<Option<usize>, SqlError> {
        if self.snapshot.is_some() { return Ok(None); }
        let mut trail = self.trail.try_borrow_mut().map_err(|_| corrupt())?;
        let db = self.shared()?;
        let s = db.lock()?;
        for &table in tables.iter().filter(|table| !self.temp.contains(**table)) {
            // One that its private set makes will have the file of its number.
            trail.get_or_insert_with(Default::default).watch(table, self.resolve(&s, table).unwrap_or(table));
        }
        Ok(Some(self.steps.len()))
    }

    /// Where the row of a watched table is now. It was at `tid` when `watch`
    /// returned `since`; without that, `tid` is what its private set called
    /// it, or where the newest commit had it before the set was replayed.
    /// None if it is gone.
    pub fn whither(&self, rel: u32, tid: Tid, since: Option<usize>) -> Result<Option<Tid>, SqlError> {
        // A temporary table never uses a place again.
        if self.temp.contains(rel) { return Ok(Some(tid)); }
        let trail = self.trail.try_borrow().map_err(|_| corrupt())?;
        let Some(trail) = trail.as_ref().filter(|t| t.watches(rel) && !t.is_lost(rel)) else { return Err(crate::locks::stale()); };
        let db = self.shared()?;
        let Some(file) = db.lock()?.names.phys(self.space, rel) else { return Ok(None); };
        Ok(match since { Some(since) => trail.follow(file, tid, since), None => trail.find(rel, file, tid) })
    }

    fn tell(&self, live: &crate::Space) -> Result<(), SqlError> {
        let step = self.steps.last().ok_or_else(corrupt)?;
        live.tell(self.xid, self.steps.len().saturating_sub(1), &step.before)
    }

    fn rollback(&mut self, db: &Shared, s: &mut State, depth: usize) -> Result<(), SqlError> {
        while self.steps.len() > depth {
            let step = self.steps.last().ok_or_else(corrupt)?;
            let mut heap = None;
            match &step.before {
                Undo::Heap(b) => {
                    if b.rel == SYSTEM { s.entries = None; }
                    let pin = db.pool.pin_write(b.rel, b.tid.0)?;
                    let op = b.inverse(pin.page()?)?;
                    // A whole page for each row would fill the disk when many are undone.
                    let whole = db.pool.needs_image(pin.page()?);
                    let redo = if whole { db.page_change(b.rel, b.tid.0, &op) } else { db.page_change(b.rel, b.tid.0, &b.blind()) };
                    let end = db.wal.append(&redo)?;
                    s.dirty.entry((b.rel, b.tid.0)).or_insert(end);
                    heap = Some((pin, op));
                }
                Undo::Pair(bytes) => crate::index::inverse(db, s, bytes)?,
                Undo::Pairs(bytes, _) => crate::index::inverse(db, s, bytes)?,
            }
            let clr = Kind::Compensation { original_start: step.start, undo_next_lsn: step.prev };
            self.last = db.wal.append(&Record::new(self.xid, self.last, clr))?;
            s.active = Some((self.xid, self.last));
            if let Some((mut pin, op)) = heap {
                apply(pin.page_mut()?, &op, self.last)?;
            }
            if let Undo::Heap(b) = &step.before {
                // The table finds the room again that this gave back.
                if let Some(heap) = s.heaps.get(&b.rel) { heap.relearn(b.tid.0); }
            }
            if let Some(ddl) = &step.ddl { ddl.undo(db, s)?; }
            self.steps.pop();
            if let Some(live) = s.live(self.space) { live.undone(self.xid, self.steps.len()); }
        }
        if let Some(trail) = self.trail.get_mut() { trail.undone(depth); }
        Ok(())
    }

    /// Undo through the statement boundary, retaining earlier changes.
    pub fn rollback_to(&mut self, mark: Mark) -> Result<(), SqlError> {
        self.held = Vec::new();
        if self.snapshot.is_some() {
            if let Some(l) = &self.locks {
                if self.outdated.get() && !self.yielded() { l.manager.rewind_to_names(l.pid,mark.locks); }
                else { l.manager.rewind(l.pid,mark.locks); }
            }
            self.unlocked();
            self.rewind_private(mark.intents)?;
            return self.temp.rollback(mark.temporary);
        }
        let db = self.shared()?;
        let anchor = mark.depth.checked_sub(1).and_then(|i| self.steps.get(i)).map(|s| s.start);
        if self.xid != mark.xid || mark.depth > self.steps.len() || anchor != mark.anchor {
            return Err(SqlError::new("3B001", "invalid savepoint".to_string()));
        }
        if let Some(l) = &self.locks { l.manager.rewind_advisory(l.pid,mark.locks); }
        let mut s = db.lock()?;
        self.failed = true;
        self.temp.rollback(mark.temporary)?;
        self.rollback(&db, &mut s, mark.depth)?;
        self.journal.rewind(mark.changes);
        self.failed = false;
        Ok(())
    }

    /// The notes are for the caller to drop: after a load that takes a while,
    /// and nobody has to wait for it.
    #[must_use]
    fn finish(&mut self, db: &Shared, s: &mut State) -> Vec<Step> {
        self.owner = None;
        s.active = None;
        if s.stalled > 0 { db.available.notify_all(); }
        std::mem::take(&mut self.steps)
    }

    /// A drop forces synchronous commit even for an async writer. Cleanup
    /// failures after the decision are retried by startup, never SQL errors.
    pub fn commit(&mut self) -> Result<(), SqlError> {
        if self.pending() || !self.held.is_empty() { return Err(invalid()); }
        if self.snapshot.take().is_some() { return Ok(()); }
        let db = self.shared()?;
        let mut s = db.lock()?;
        let sync = !self.later && (db.options.synchronous_commit || self.force_sync)
            || self.steps.iter().any(|st| st.ddl.as_ref().map_or(false, |d| d.dropped().is_some()));
        if self.steps.iter().any(|st| st.ddl.as_ref().map_or(false, |d| d.created())) {
            // A committed relation must have its file after a power loss.
            if let Err(e) = db.sync_base() {
                s.failed = true;
                db.available.notify_all();
                return Err(e);
            }
        }
        if self.last != 0 {
            let end = db.wal.append(&Record::new(self.xid, self.last, Kind::CommitAt(crate::replication::timestamp()?)))?;
            if sync {
                let waiting = db.pool.waits().begin();
                let done = db.wal.flush_to(end);
                drop(waiting);
                if let Err(e) = done {
                    // A device can fail fsync after persisting Commit. Never
                    // issue a contradictory Abort or let another session in.
                    s.failed = true;
                    db.available.notify_all();
                    return Err(SqlError::new("08007", "transaction resolution unknown".to_string())
                        .with_detail(e.message));
                }
            }
        }
        for step in &self.steps {
            if let Some(rel) = step.ddl.as_ref().and_then(|d| d.dropped()) {
                s.trees.remove(&rel);
                // A committed drop never comes back: forget its counter.
                s.counters.remove(&rel);
                s.part_with(rel);
                if let Err(e) = db.unlink(rel) {
                    eprintln!("store deferred unlink rel={} error={}", rel, e.message);
                }
            }
        }
        if self.later { db.running.defer(self.xid, self.space); }
        let steps = self.finish(&db, &mut s);
        drop(s);
        drop(steps);
        Ok(())
    }

    /// Have `commit` only log its decision. `Store::settle` brings it to disk.
    pub fn commit_later(&mut self) -> u64 {
        self.later = true;
        self.xid
    }

    /// The ID that this transaction writes with, or 0 if it only reads.
    pub fn writing(&self) -> u64 { if self.owner.is_some() { self.xid } else { 0 } }

    /// Restore the original TIDs, logging all inverses before Abort.
    pub fn abort(&mut self) -> Result<(), SqlError> {
        if self.snapshot.take().is_some() { return Ok(()); }
        let db = self.owner.clone().ok_or_else(invalid)?;
        let mut s = db.lock()?;
        self.failed = true;
        self.rollback(&db, &mut s, 0)?;
        if self.last != 0 {
            db.wal.append(&Record::new(self.xid, self.last, Kind::Abort))?;
        }
        let steps = self.finish(&db, &mut s);
        drop(s);
        drop(steps);
        Ok(())
    }
}

impl Drop for Txn {
    fn drop(&mut self) {
        if let Some(db) = &self.owner {
            if let Ok(mut s) = db.state.lock() {
                s.failed = self.last != 0 || s.failed;
                s.active = None;
                db.available.notify_all();
            }
        }
    }
}

/// The index edits that an undo record takes back.
fn edits(undo: &Undo) -> Vec<Result<KeyValues, SqlError>> {
    let mut out = Vec::new();
    match undo {
        Undo::Heap(_) => {}
        Undo::Pair(payload) => match crate::index::parse_pair(payload) {
            Ok(edit) => out.push(Ok(KeyValues::Known(edit))),
            Err(e) => out.push(Err(e)),
        },
        Undo::Pairs(payload, KeySource::Rows(columns)) => match crate::index::addresses(payload) {
            Ok((rel, tids)) => {
                out.reserve(tids.len());
                for tid in tids { out.push(Ok(KeyValues::InRow(rel, tid, columns.clone()))); }
            }
            Err(e) => out.push(Err(e)),
        },
        Undo::Pairs(payload, KeySource::Each(from)) => match crate::index::relation(payload) {
            Ok(rel) => {
                out.reserve(from.len());
                for (tid, key) in from.iter() { out.push(Ok(KeyValues::Known((rel, *tid, true, (**key).clone())))); }
            }
            Err(e) => out.push(Err(e)),
        },
    }
    out
}
