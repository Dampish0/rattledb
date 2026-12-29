//! Durable, single-writer transactions over rattleDB heaps. One Store per
//! cluster. A Txn owns its writer reservation and can live in an engine batch.
mod batch;
pub use batch::{column_of, Batch, Twigs, TwigsMark, BYTES, LETTERS};
pub use leaves::{Hints, Whole};
mod codec;
mod fills;
pub use fills::Tids;
mod filling;
pub use filling::{Column as FilledColumn, Filling, MOST as MOST_FILLS};
mod index;
mod leafing;
mod images;
mod pile;
pub use pile::{arranged, Alone, Arranged, Pile};
pub use leaves::Keys;
mod recovery;
mod redo;
mod many;
mod kept;
pub use kept::Kept;
mod noted;
mod slab;
mod bulk;
pub use bulk::{Bulk, NewRow, PlainIndex, Press};
mod slab_pairs;
mod held;
pub use slab::{Flat, Layer, Slab};
pub use slab_pairs::FlatKeys;
mod erasures;
pub use erasures::{Erasure, Keyed, Wanted};
mod renew;
mod renewals;
pub use renewals::{Packed, Renewal};
mod turns;
pub use turns::Turning;
mod renewing;
mod remake;
pub use remake::{Block, Patch, Raw, Rewritten};
mod run;
pub use run::Moved;
mod prebuilt;
mod relay;
mod removals;
mod checkpoint;
mod gate;
mod touched;
pub use touched::Repeated;
mod range;
mod replication;
pub use range::Range;
pub use replication::Installed;
mod txn;
mod spaces;
mod spill;
mod entries;
pub mod locks;
pub mod machine;
pub mod ssi;
mod private;
mod late;
mod hollow;
mod ahead;
mod prepared;
mod prepared_codec;
pub use prepared::{export_locks, Claim, Info as PreparedInfo, Lock as PreparedLock, Log as PreparedLog, Record as PreparedRecord, Reservation};
pub use private::Change;
mod bytes;
mod leaves;
mod scratch;
mod shelf;
mod sequence;
pub mod running;
mod steps;
pub use sequence::{Change as SequenceChange, Counter, Sequencer};
pub use steps::Steps;
mod live;
use live::Space;
mod snapshot;
pub use snapshot::{Budget, ChangeBatch, Changes, CommandId, Csn, Draft, Edit, First, Found, Made, Piece, Reader, RowId, Seen, Sight, SnapshotGuard, TransactionId};
mod temp;
mod surveyor;
mod keeper;
mod vacuum;
mod widths;
pub use vacuum::Emptied;
pub use temp::{Temporary, TEMPORARY_OIDS};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod load_tests;
#[cfg(test)]
mod features_tests;
#[cfg(test)]
mod relay_tests;
#[cfg(test)]
mod images_tests;
#[cfg(test)]
mod erasures_tests;
#[cfg(test)]
mod bulk_tests;
#[cfg(test)]
mod renewals_tests;
#[cfg(test)]
mod turns_tests;
#[cfg(test)]
mod remake_tests;
#[cfg(test)]
mod filling_tests;

pub use codec::{decode_row, encode_row, unstamped_row, Field, LONG};
pub use storage::Tid;
pub use wal::Feature;
pub use txn::{Getter, Mark, Txn};
use spaces::Names;
use codec::Input;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;
use storage::{BufferPool, DataFiles, Heap};
use gate::{Barrier, Gate};
use types::SqlError;
use wal::{Control, Kind, Wal};

const SYSTEM: u32 = 1;
const FIRST_REL: u32 = 16384;
/// Catalog partition of cluster-wide objects (roles, databases).
pub const SHARED_SPACE: u32 = 0;
/// The `postgres` database. Pre-databases directories hold only it.
pub const DEFAULT_SPACE: u32 = 5;

fn corrupt() -> SqlError {
    SqlError::new("XX001", "invalid store data".to_string())
}

fn offline() -> SqlError {
    SqlError::new("55000", "store requires recovery".to_string())
}

fn io(e: std::io::Error) -> SqlError {
    SqlError::new("58030", format!("store I/O error: {}", e))
}

/// How much log comes together before a checkpoint. The first change of a page
/// after one logs the whole page, so with little log between them nearly every
/// small commit to a large table logs several. With more, recovery takes
/// longer: about a second for each 150 MiB of small commits.
const DISTANCE: u64 = 1024 * 1024 * 1024;

/// Recovery has at least this many pages in memory, 8 MiB, however small the
/// pool is to be. No client uses any then.
const RESTORED: usize = 1024;
/// How often to look, a millisecond apart, whether nobody reads a page of a
/// file any more that goes.
const PATIENCE: usize = 500;

/// Segment size must remain fixed for the life of a cluster. A zero
/// checkpoint threshold selects explicit checkpoints only.
#[derive(Clone, Copy)]
pub struct Options {
    pub frames: usize,
    pub segment_size: u64,
    pub synchronous_commit: bool,
    pub checkpoint_bytes: u64,
    pub packed: Keep,
}

/// How much memory pages may take that have left the buffer pool.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Keep {
    /// A share of what the machine has to spare, once the data doesn't fit.
    Auto,
    Off,
    /// So many bytes.
    Bytes(usize),
}

impl Default for Options {
    fn default() -> Options {
        Options { frames: 256, segment_size: wal::DEFAULT_SEGMENT_SIZE,
            synchronous_commit: true, checkpoint_bytes: DISTANCE, packed: Keep::Auto }
    }
}

struct State {
    trees: BTreeMap<u32, Arc<btree::Btree>>,
    horizon: u64,
    heaps: BTreeMap<u32, Arc<Heap>>,
    names: Names,
    /// By the files of their tables.
    fills: BTreeMap<u32, filling::Kept>,
    next_rel: u32,
    active: Option<(u64, u64)>,
    failed: bool,
    replica: bool,
    /// The last checkpoint of the primary that a standby could restart from,
    /// if its pages aren't on disk yet, and the time of the last commit then.
    eligible: Option<(u64, Option<u64>)>,
    /// A standby has more log to repeat than it has received.
    behind: bool,
    /// What it repeated and no image shows, if there is one.
    touched: Option<touched::Touched>,
    checkpoint: u64,
    // At a quiescent writeback boundary there are no outstanding undo
    // references. Since then retain first dirties even across eviction.
    base: u64,
    dirty: BTreeMap<(u32, u32), u64>,
    /// The checkpoint that is being written beside the writers.
    written: Option<checkpoint::Written>,
    /// Live sequence counters (crate::sequence); never durable themselves.
    counters: BTreeMap<u32, sequence::Cell>,
    /// Set when the clean-shutdown checkpoint settles the counters: no
    /// counter may move after its exact value was written.
    settled: bool,
    /// A checkpoint waits for the writer to finish; no other begins first.
    tending: bool,
    /// How many wait for `Shared::available`. Waking nobody takes a system
    /// call too, and every commit would make one with the state locked.
    stalled: usize,
    /// Where the system heap's rows are, once something asked.
    entries: Option<entries::Entries>,
    /// What the snapshots share that read the store itself, by database (live).
    lives: BTreeMap<u32, std::sync::Weak<Space>>,
}

struct Shared {
    dir: String,
    options: Options,
    managed: bool,
    pool: Arc<BufferPool>,
    wal: Arc<Wal>,
    /// How far a standby may bring its pages to disk.
    gate: Arc<Gate>,
    state: Mutex<State>,
    available: Condvar,
    checkpointer: Mutex<()>,
    /// Where recovery would start: the redo position in the control file. It
    /// moves only once that file is on disk.
    redo: AtomicU64,
    /// No log before this position is left to delete.
    pruned: AtomicU64,
    /// Someone calls `Store::tend`, so writers needn't stop for checkpoints.
    attended: AtomicBool,
    /// The directory was initialized by this open.
    created: bool,
    /// See `Shared::packs`.
    packs: AtomicBool,
    prepared: Mutex<prepared::Registry>,
    running: Arc<running::Running>,
    /// By the files of tables that `relay` wrote: the one that first had the
    /// addresses of their rows.
    origins: Mutex<BTreeMap<u32, u32>>,
}

impl Shared {
    fn lock(&self) -> Result<MutexGuard<'_, State>, SqlError> {
        let s = self.state.lock().map_err(|_| offline())?;
        if s.failed {
            return Err(offline());
        }
        Ok(s)
    }

    fn sync_base(&self) -> Result<(), SqlError> {
        File::open(format!("{}/base", self.dir)).and_then(|f| f.sync_all()).map_err(io)
    }

    /// See `Store::has`.
    pub(crate) fn has(&self, feature: Feature) -> bool { self.wal.has(feature) }

    /// See `Store::need`.
    pub(crate) fn need(&self, feature: Feature) -> Result<(), SqlError> {
        if self.wal.has(feature) { return Ok(()); }
        if self.running.follows() { return Err(SqlError::new("55000", "recovery is in progress".to_string())); }
        self.wal.need(feature)
    }

    /// Remove a relation's file. Startup removes it again if a power loss
    /// brings it back, so nothing waits for the disk here.
    fn unlink(&self, rel: u32) -> Result<(), SqlError> {
        // Whoever still reads a page of it for a snapshot finds out next that
        // it is no more, and doesn't wait for anything meanwhile.
        for _ in 0..PATIENCE {
            match self.pool.discard_relation(rel) {
                Err(e) if e.code == "55006" => std::thread::sleep(std::time::Duration::from_millis(1)),
                done => { done?; return self.pool.files().drop_relation(rel); }
            }
        }
        self.pool.discard_relation(rel)?;
        self.pool.files().drop_relation(rel)
    }
}

impl State {
    /// Who has to know what the database's writer changes, if there is anyone.
    fn live(&self, space: u32) -> Option<Arc<Space>> { self.lives.get(&space)?.upgrade() }

    /// The file is about to go. Snapshots can't read it any more.
    fn part_with(&self, phys: u32) {
        for space in self.lives.values() { if let Some(space) = space.upgrade() { space.part_with(phys); } }
    }
}

/// Clones share a single cluster. Nested routines reuse the active Txn
/// and need the handle for replication status. Only the owner closes it.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Shared>,
    /// Database of transactions begun through this handle.
    space: u32,
}

fn inventory(dir: &str, files: &DataFiles) -> Result<BTreeSet<u32>, SqlError> {
    let mut present = BTreeSet::new();
    for item in fs::read_dir(format!("{}/base", dir)).map_err(io)? {
        if let Ok(name) = item.map_err(io)?.file_name().into_string() {
            if let Ok(rel) = name.parse::<u32>() {
                if name == rel.to_string() && (rel == SYSTEM || rel >= FIRST_REL) {
                    files.open_relation(rel)?;
                    present.insert(rel);
                }
            }
        }
    }
    Ok(present)
}

impl Store {
    /// Acquire the cluster lock, replay history and finish every loser
    /// before making the writer or any heap available to clients.
    pub fn open(dir: &str, options: Options) -> Result<Store, SqlError> {
        Store::open_inner(dir, options, false, || Ok(None))
    }

    /// The server owns retention. Read its durable receive boundary only
    /// after acquiring the cluster lock, before recovery examines the tail.
    pub fn open_managed<F: FnOnce() -> Result<Option<u64>, SqlError>>(
        dir: &str, options: Options, frontier: F,
    ) -> Result<Store, SqlError> {
        Store::open_inner(dir, options, true, frontier)
    }

    fn open_inner<F: FnOnce() -> Result<Option<u64>, SqlError>>(
        dir: &str, options: Options, managed: bool, frontier: F,
    ) -> Result<Store, SqlError> {
        let start = Instant::now();
        // DataFiles creates base/ and a lock file. Check the cluster identity
        // before making any changes to a pre-existing, nonempty directory.
        if !dir.is_empty() {
            match fs::read_dir(dir) {
                Ok(mut entries) => {
                    if entries.next().transpose().map_err(io)?.is_some() && Control::read(dir)?.is_none() {
                        return Err(SqlError::new("22023", format!("{} is not a rattleDB cluster (missing krait.control)", dir)));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io(e)),
            }
        }
        let files = Arc::new(DataFiles::open(dir)?);
        let control = Control::read(dir)?;
        let received = frontier()?;
        if let Some(end) = received {
            if !control.map_or(false, |c| c.checkpoint_lsn < end) { return Err(corrupt()); }
            wal::discard_suffix(dir, options.segment_size, end)?;
        }
        let mut present = inventory(dir, &files)?;
        if !present.contains(&SYSTEM) {
            if control.is_some() || !present.is_empty() {
                return Err(corrupt());
            }
            files.create(SYSTEM)?;
            present.insert(SYSTEM);
        }
        let mut handler = recovery::Restart::new(&files, &mut present, options.frames.max(RESTORED));
        handler.replica = received.is_some();
        let (report, wal) = match wal::recover_and_open(dir, options.segment_size, &mut handler) {
            Ok(done) => done,
            Err(e) => return Err(handler.failure(e)),
        };
        handler.flush()?;
        if let Some(end) = received {
            if report.end_lsn != end || report.in_flight != 0 { return Err(corrupt()); }
        }
        let next_rel = report.next_rel.max(handler.next_rel);
        let inverses = handler.inverses;
        let wal = Arc::new(wal);
        let gate = Arc::new(Gate::new(received));
        let pool = Arc::new(BufferPool::new(files.clone(), options.frames, Arc::new(Barrier(wal.clone(), gate.clone())))?);
        pool.set_redo_lsn(report.end_lsn);
        let (heaps, names, fills) = registry(&pool, &mut present, next_rel, &BTreeMap::new())?;
        let state = State { trees: BTreeMap::new(), horizon: report.end_lsn, heaps, names, fills, next_rel, active: None,
            replica: received.is_some(), eligible: None, behind: false, touched: None, failed: false, checkpoint: report.end_lsn, base: report.end_lsn, dirty: BTreeMap::new(), written: None, counters: BTreeMap::new(), settled: false, tending: false, stalled: 0, entries: None, lives: BTreeMap::new() };
        let store = Store { inner: Arc::new(Shared {
            dir: dir.to_string(), options, managed, pool, wal, gate, state: Mutex::new(state),
            available: Condvar::new(), checkpointer: Mutex::new(()), redo: AtomicU64::new(control.map_or(0, |c| c.redo_lsn)), pruned: AtomicU64::new(0), attended: AtomicBool::new(false), packs: AtomicBool::new(false), created: control.is_none(),
            prepared: Mutex::default(),
            running: Arc::default(),
            origins: Mutex::default(),
        }), space: DEFAULT_SPACE };
        store.inner.running.reach(report.next_xid);
        store.inner.running.follow(received.is_some());
        store.inner.running.forget(report.next_xid);
        store.inner.sync_base()?;
        // Never admit a new writer until every deferred pair has been installed
        // and a checkpoint has retired its replay record.
        let deferred = !inverses.is_empty();
        if deferred { index::restore(&store.inner, inverses)?; }
        if deferred || report.redone != 0 || report.replayed_clrs != 0 || report.in_flight != 0 || control.is_none() {
            store.checkpoint()?;
        } else if let Some(mut c) = control {
            // Always republish, at least as version 3. Builds before that
            // then refuse this directory instead of misreading it.
            c.clean_shutdown = false;
            c.commit_time = store.inner.wal.last_commit()?;
            store.inner.wal.restart_from(&c)?;
        }
        eprintln!("store recovery analyzed={} redo={} undo={} clrs={} end={} us={}",
            report.analyzed, report.redone, report.undone, report.replayed_clrs,
            report.end_lsn, start.elapsed().as_micros());
        Ok(store)
    }

    /// Wait for exclusive access. Unless someone calls `tend` often enough,
    /// automatic checkpointing runs between batches.
    pub fn begin(&self) -> Result<Txn, SqlError> { self.begin_as(0) }

    /// Begin the physical writer under a transaction ID that a private
    /// write set was already given at its first write (0: allocate one).
    /// Installs stay serial, so WAL chains never interleave, but decision
    /// order then differs from ID order.
    pub fn begin_as(&self, early: u64) -> Result<Txn, SqlError> {
        let mut s = self.inner.lock()?;
        loop {
            if s.failed {
                return Err(offline());
            }
            if s.active.is_some() || s.tending {
                s.stalled = s.stalled.saturating_add(1);
                s = self.inner.available.wait(s).map_err(|_| offline())?;
                s.stalled = s.stalled.saturating_sub(1);
                continue;
            }
            if !s.replica && self.inner.overdue(&s)? {
                drop(s);
                self.checkpoint()?;
                s = self.inner.lock()?;
                continue;
            }
            let reuse = early != 0 && early < self.inner.running.next();
            let xid = if reuse { self.inner.running.install(early); early } else { self.inner.running.draw()? };
            s.active = Some((xid, 0));
            self.inner.packs.store(false, Ordering::Relaxed);
            let tx = Txn::new(self.inner.clone(), xid, self.space);
            // The ID stays visibly assigned (backend_xid) before any write.
            if reuse { tx.early.set(xid); }
            return Ok(tx);
        }
    }

    /// A handle whose transactions run in another database.
    pub fn in_space(&self, space: u32) -> Store {
        Store { inner: self.inner.clone(), space }
    }

    pub fn space(&self) -> u32 { self.space }

    /// Whether data may have the form of this feature. One atomic read.
    pub fn has(&self, feature: Feature) -> bool { self.inner.wal.has(feature) }

    /// Call this before the first byte of a new form can reach the log or a
    /// file: from then on only builds that know the form open the directory,
    /// and go on with the log. Once the feature is set, this is one atomic
    /// read. The first time it logs a record, syncs the log and replaces the
    /// control file (three to four syncs), and returns when all of that is on
    /// disk. There is no way back, not by a rollback either.
    ///
    /// A session may call it at any time, inside a transaction too, with or
    /// without the installer lease, and while it holds locks on tables and
    /// rows, the state of the store or a page: it takes only the locks of the
    /// log, below which nobody takes others. But everyone who needs what the
    /// caller holds waits for those syncs as well, so it is better called
    /// before the lease. After an error, whatever it is, nothing may be written
    /// in the new form. It is an error on a standby, which has a feature once
    /// its primary has it, and for a feature that this build doesn't read
    /// (`BUILT` in crates/wal/src/features.rs).
    pub fn need(&self, feature: Feature) -> Result<(), SqlError> { self.inner.need(feature) }

    /// The bits of all features in use, for a copy of the directory. Those
    /// that the log sets later aren't in it.
    pub fn needed(&self) -> u64 { self.inner.wal.needed() }

    /// Bytes of all relation files of a database, including pages
    /// awaiting a checkpoint. Readers may call it; it takes no writer.
    pub fn space_bytes(&self, space: u32) -> Result<i64, SqlError> {
        let s = self.inner.lock()?;
        let mut pages = 0i64;
        for (_, phys) in s.names.space(space) {
            pages = pages.saturating_add(i64::from(s.pages(self.inner.pool.files(), phys)?));
        }
        Ok(pages.saturating_mul(8192))
    }

    /// Whether this open created the cluster directory.
    pub fn created(&self) -> bool { self.inner.created }

    /// Quiesce first. Force data and WAL and publish a clean control file.
    pub fn close(self) -> Result<(), SqlError> {
        self.inner.checkpoint(true)
    }
}

/// Reconstruct both relation membership and fresh heap handles from the
/// replayed system heap. Retire orphan files only at a decision boundary.
/// Fills that `known` has aren't read again.
fn registry(pool: &Arc<BufferPool>, present: &mut BTreeSet<u32>, next_rel: u32, known: &BTreeMap<u32, filling::Kept>)
    -> Result<(BTreeMap<u32, Arc<Heap>>, Names, BTreeMap<u32, filling::Kept>), SqlError> {
    let mut heaps = BTreeMap::new();
    let mut names = Names::default();
    let system = Arc::new(Heap::new(pool.clone(), SYSTEM));
    present.remove(&SYSTEM);
    let mut laid = Vec::new();
    system.scan(|_, row| {
        let row = spaces::entry(row)?;
        if let spaces::Entry::Fill(l) = row {
            if l.file < FIRST_REL || l.file >= next_rel || !present.remove(&l.file) { return Err(corrupt()); }
            heaps.insert(l.file, Arc::new(Heap::new(pool.clone(), l.file)));
            laid.push(l);
        } else if let spaces::Entry::Relation { phys, space, logical } = row {
            if phys < FIRST_REL || phys >= next_rel || logical < FIRST_REL || !present.remove(&phys) {
                return Err(corrupt());
            }
            names.insert(phys, space, logical)?;
            heaps.insert(phys, Arc::new(Heap::new(pool.clone(), phys)));
        }
        Ok(())
    })?;
    if laid.iter().any(|l| names.of(l.table).is_none()) { return Err(corrupt()); }
    let fills = filling::load(laid, &heaps, known)?;
    heaps.insert(SYSTEM, system);
    for &rel in present.iter() {
        pool.discard_relation(rel)?;
        pool.files().drop_relation(rel)?;
    }
    Ok((heaps, names, fills))
}
