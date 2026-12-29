//! Each database's published image and definitions, shared by all sessions, and how they are rebuilt.

use crate::admission::Gate;
use engine::{Effects, Engine, Schema};
use std::collections::{BTreeMap, VecDeque};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use types::SqlError;
use store::{locks, Budget, Csn, SnapshotGuard};
use crate::settle::Installed;

/// The image, definitions and effect summary always change together, so
/// a reader taking them under one lock sees a matching set.
pub(super) struct Published {
    pub(super) image: Option<SnapshotGuard>,
    pub(super) csn: Csn,
    pub(super) rr_bytes: usize,
    pub(super) peak_rr: usize,
    /// Fenced until recovery. A replay rebuild does not set it: Parse
    /// and Describe keep using the previous definitions meanwhile.
    pub(super) offline: bool,
    pub(super) schema: Schema,
    pub(super) effects: Arc<Effects>,
    /// Generation of this database's own definitions. A private writer
    /// that started on an older one gets 40001 at commit.
    pub(super) version: u64,
    /// The last version that changed more than a transaction's own new
    /// objects. A private writer goes on beside later ones.
    pub(super) breaks: u64,
    /// The last version in which a private transaction changed definitions
    /// that others had: kept snapshots must not write after it, while
    /// transactions that rebind at each statement can go on and commit.
    pub(super) revised: u64,
    /// Generation of the cluster-wide rows (roles, memberships, databases)
    /// in `schema`. Sessions rebind when it changes, but no writer fails.
    pub(super) cluster: u64,
    /// A disabled image is rebuilt in full no earlier than `retry`, and
    /// only once `want` more bytes fit beside the roots still pinned.
    pub(super) retry: Csn,
    pub(super) backoff: u64,
    pub(super) want: usize,
    /// Commits in the order of the log that wait for their sync.
    pub(super) tail: VecDeque<Installed>,
    /// The first image is being made beside others (`first`). Until it is
    /// published, each commit leaves its changes here.
    pub(super) making: Option<crate::first::Making>,
    /// On a standby: it waits for that to begin.
    pub(super) queued: bool,
    /// Somebody is about to publish a snapshot that reads the store
    /// (`Batch::revive`).
    pub(super) reviving: bool,
    /// Before this commit nobody tries that again, as it has failed.
    pub(super) aground: Csn,
}

impl Published {
    /// Whether there is no image, neither a published one nor one that waits
    /// for its sync. Then whoever reads rows has the lease.
    pub(super) fn is_vacant(&self) -> bool { self.image.is_none() && self.tail.iter().all(|next| next.image.is_none()) }

    /// Drop a published snapshot that can't be read any more, as too much has
    /// changed since. Whether there was one: then nobody may go by it.
    pub(super) fn drop_lost(&mut self, limit: usize) -> bool {
        if !self.image.as_ref().map_or(false, SnapshotGuard::is_lost) { return false; }
        self.image = None;
        // The next one is there if it only waits for its sync.
        if self.is_vacant() {
            let csn = self.csn;
            self.attempted(&None, csn, true, limit);
        }
        true
    }

    /// Whether commit `csn` is to try for an image again, though there is none
    /// to go on from.
    pub(super) fn is_due(&self, csn: Csn, budget: &Budget) -> bool {
        let limit = budget.limit();
        limit != 0 && self.making.is_none() && csn >= self.retry
            && (budget.spills() || budget.live().saturating_add(self.want) <= limit)
    }

    /// Record the outcome of an attempt to build an image at `csn`.
    pub(super) fn attempted(&mut self, image: &Option<SnapshotGuard>, csn: Csn, fresh: bool, limit: usize) {
        match image {
            Some(view) => { self.backoff = 1; self.want = view.bytes(); }
            None => {
                self.retry = csn.saturating_add(self.backoff);
                self.backoff = self.backoff.saturating_mul(2).min(1024);
                if fresh { self.want = limit; }
            }
        }
    }
}

/// One database: its published definitions and image, its lock table
/// and its share of the image budget. The installer lease, the WAL and
/// the commit order stay cluster-wide.
pub struct Space {
    pub oid: u32,
    pub(super) store: store::Store,
    pub(super) locks: Arc<locks::Manager>,
    /// The database's LISTEN and NOTIFY mailboxes.
    pub(super) hub: crate::notify::Hub,
    pub(super) budget: Budget,
    published: Mutex<Published>,
    /// Counts up whenever `published` may have changed, before its lock is
    /// released. What a session read there holds until this moves, so it
    /// needn't queue for the lock to find that out.
    turn: AtomicU64,
    /// Copies for statements, which then don't take the lock.
    pub(super) views: crate::views::Views,
    /// Whether the first image is being made (`Published::making`), for those
    /// who don't take the lock.
    unready: AtomicBool,
    /// Sessions whose commits are installed together.
    pub(super) line: crate::group::Line,
    /// Set once DROP DATABASE committed; the space is never reused.
    pub(super) dropped: AtomicBool,
}

/// What is published, under its lock.
pub(super) struct Root<'a> {
    published: MutexGuard<'a, Published>,
    turn: &'a AtomicU64,
    views: &'a crate::views::Views,
    unready: &'a AtomicBool,
    locks: &'a locks::Manager,
    changed: bool,
    /// What went out of use, to be freed once others have the lock.
    old: Vec<crate::views::View>,
}

impl Root<'_> {
    /// The turn that what is read here belongs to.
    pub(super) fn turn(&self) -> u64 { self.turn.load(Ordering::Acquire) }

    /// Tell those who don't take the lock of what has changed. The turn comes
    /// first: who finds that a commit is settled has to find its image too.
    pub(super) fn show(&mut self) {
        self.changed = false;
        let turn = self.turn.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        self.unready.store(self.published.making.is_some(), Ordering::Release);
        self.old.append(&mut self.views.show(&self.published, turn));
        self.locks.settle(self.published.csn);
    }
}

impl Deref for Root<'_> {
    type Target = Published;
    fn deref(&self) -> &Published { &self.published }
}

impl DerefMut for Root<'_> {
    fn deref_mut(&mut self) -> &mut Published {
        self.changed = true;
        &mut self.published
    }
}

impl Drop for Root<'_> {
    fn drop(&mut self) {
        if self.changed { self.show(); }
    }
}

impl Space {
    pub(super) fn lock(&self) -> Root<'_> {
        Root { published: self.published.lock().unwrap_or_else(|e| e.into_inner()), turn: &self.turn, views: &self.views,
            unready: &self.unready, locks: &self.locks, changed: false, old: Vec::new() }
    }

    /// The present turn of what is published.
    pub(super) fn now(&self) -> u64 { self.turn.load(Ordering::Acquire) }

    /// Whether the first image is still being made.
    pub(super) fn is_unready(&self) -> bool { self.unready.load(Ordering::Acquire) }

    /// The database as `db` has read its definitions, without an image.
    pub(super) fn new(db: &Engine, store: store::Store, budget: Budget) -> Arc<Space> {
        let schema = db.schema();
        let effects = Arc::new(schema.effects());
        let root = Published { schema, effects, version: 1, breaks: 1, revised: 0, cluster: 1, image: None, csn: 1,
            rr_bytes: 0, peak_rr: 0, offline: false, retry: 0, backoff: 1, want: 0, tail: VecDeque::new(), making: None, queued: false, reviving: false, aground: 0 };
        let locks = Arc::new(locks::Manager::with(store.running()));
        locks.settle(root.csn);
        Arc::new(Space { oid: store.space(), store, locks, hub: Default::default(), budget,
            published: Mutex::new(root), turn: AtomicU64::new(1), views: crate::views::Views::new(),
            unready: AtomicBool::new(false), line: Default::default(), dropped: AtomicBool::new(false) })
    }
}

pub struct Shared {
    pub node: Arc<repl::Node>,
    pub replication_user: Option<String>,
    /// The cluster's store handle, for WAL and backup operations.
    pub(super) store: store::Store,
    /// Holds a sync back, or fails it.
    #[cfg(test)]
    pub(super) hold: crate::early_tests::Hold,
    pub(super) gate: Gate,
    pub(super) budget: Budget,
    /// The snapshots of open transactions that others may start on.
    pub(super) exports: Arc<engine::Exports>,
    /// `postgres`, which answers login admission (cluster-wide rows are
    /// the same in every database). Kept even if that database is dropped.
    pub(super) root: Arc<Space>,
    pub(super) spaces: Mutex<BTreeMap<u32, Arc<Space>>>,
    /// Lists every database's lock table in pg_locks.
    pub(super) registry: Arc<crate::activity::Registry>,
    pub(super) autovacuum: crate::autovacuum::Control,
    /// The databases that get their first image in the background.
    pub(super) making: crate::first::Queue,
    /// On a standby, log that was repeated and isn't shown yet.
    pub(super) hidden: crate::following::Hidden,
}

pub(super) fn advance(n: u64) -> Result<u64, SqlError> {
    n.checked_add(1).ok_or_else(|| SqlError::new("54000", "generation exhausted".to_string()))
}

/// The physical store is unaffected by a failure to build an image. Fall
/// back to serialized reads instead of fencing the server.
pub(super) fn image_or_none(built: Result<Option<SnapshotGuard>,SqlError>) -> Option<SnapshotGuard> {
    built.unwrap_or_else(|e| {
        eprintln!("rattled: snapshot image disabled: {} {}", e.code, e.message);
        None
    })
}

/// Give the images a scratch file. Without one they can't outgrow the budget.
fn scratch(budget: Budget, dir: &str) -> Budget {
    let limit = u64::try_from(budget.total()).unwrap_or(u64::MAX);
    let cap = std::env::var("RATTLEDB_SNAPSHOT_SCRATCH_BYTES").ok().and_then(|v| v.parse().ok())
        .unwrap_or(limit.saturating_mul(4));
    if limit == 0 || cap == 0 { return budget; }
    budget.clone().with_scratch(&format!("{}/snapshot_scratch", dir), cap).unwrap_or_else(|e| {
        eprintln!("rattled: snapshots stay in memory: {} {}", e.code, e.message);
        budget
    })
}

impl Shared {
    pub fn new(mut engine: Engine, dir: &str, node: Arc<repl::Node>, replication_user: Option<String>,
        registry: Arc<crate::activity::Registry>) -> Result<Shared,SqlError> {
        let limit = std::env::var("RATTLEDB_SNAPSHOT_BYTES").ok().and_then(|v| v.parse().ok())
            .unwrap_or_else(|| store::machine::image_budget(store::machine::memory()));
        let budget = scratch(Budget::new(limit), dir);
        let store = engine.store()?.clone();
        let root = Space::new(&engine, store.clone(), budget.space());
        registry.track_locks(root.oid, &root.locks);
        let running = store.running();
        let shared = Shared { node, replication_user, store,
            #[cfg(test)]
            hold: Default::default(),
            gate: Gate::new(running), budget, exports: Default::default(), root: root.clone(),
            spaces: Mutex::new(BTreeMap::new()), registry, autovacuum: Default::default(), making: Default::default(),
            hidden: Default::default() };
        engine.end_batch(true)?;
        let list = root.lock().schema.databases();
        // The definitions of every database are loaded at start, so a login
        // never waits for the installer to read a catalog. The images of large
        // ones follow in the background.
        shared.sync(&list, true)?;
        shared.restore_prepared()?;
        // What was written so far had no lease.
        shared.store.running().installed();
        Ok(shared)
    }

    pub(super) fn spaces(&self) -> MutexGuard<'_, BTreeMap<u32, Arc<Space>>> {
        self.spaces.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every space whose definitions must follow cluster-wide changes.
    pub(super) fn all(&self) -> Vec<Arc<Space>> {
        let mut v: Vec<Arc<Space>> = self.spaces().values().cloned().collect();
        if !v.iter().any(|s| s.oid == self.root.oid) { v.push(self.root.clone()); }
        v
    }

    pub fn admission(&self, user: &str, database: &str) -> Result<engine::Admission,SqlError> {
        self.root.lock().schema.admission(user, database)
    }

    /// The live space of a database, if loaded.
    pub fn space(&self, oid: u32) -> Option<Arc<Space>> {
        self.spaces().get(&oid).filter(|s| !s.dropped.load(Ordering::Acquire)).cloned()
    }

    /// Cap a space's next image at what the other databases' images
    /// leave of the cluster budget, which is a hard limit (the cluster
    /// meter refuses any charge beyond it). A database may use what the
    /// others leave; when that is less than an equal share, the images
    /// of databases holding more than an equal share are retired,
    /// largest first, and this one is capped at the equal share, so
    /// shares converge and a database that never commits cannot keep
    /// more than its share. Runs under the installer lease.
    pub(super) fn divide(&self, space: &Space) {
        // While the others have at most half, this one may use the rest: as
        // soon as one of them holds an image, an equal share is no more than
        // that. Each commit asks, so this neither lists nor locks them.
        let whole = space.budget.total();
        let mut held = if self.root.oid == space.oid { 0 } else { self.root.budget.live() };
        for (oid, other) in self.spaces().iter() {
            if *oid != space.oid && *oid != self.root.oid { held = held.saturating_add(other.budget.live()); }
        }
        if held <= whole / 2 {
            space.budget.set_share(whole.saturating_sub(held));
            return;
        }
        let others: Vec<Arc<Space>> = self.all().into_iter().filter(|s| s.oid != space.oid).collect();
        let holding = others.iter().filter(|s| s.lock().image.is_some()).count();
        let mut used = others.iter().fold(0usize, |n, s| n.saturating_add(s.budget.live()));
        let total = space.budget.total();
        let fair = total / holding.saturating_add(1);
        if total.saturating_sub(used) >= fair {
            space.budget.set_share(total.saturating_sub(used));
            return;
        }
        let mut large: Vec<(usize, Arc<Space>)> = others.into_iter().map(|s| (s.budget.live(), s)).filter(|(n, _)| *n > fair).collect();
        large.sort_by(|a, b| b.0.cmp(&a.0));
        for (bytes, other) in large {
            if total.saturating_sub(used) >= fair { break; }
            // Its cold leaves can go to the scratch file instead.
            other.budget.set_share(fair);
            if other.budget.trim() {
                used = used.saturating_sub(bytes.saturating_sub(other.budget.live()));
                continue;
            }
            // Its next commit builds on what is published by then.
            if other.unsettled().map_or(false, |lsn| self.settle(&other, lsn).is_err()) { continue; }
            let mut root = other.lock();
            if root.image.take().is_none() { continue; }
            other.locks.publish(None);
            // Rebuild no sooner than the backoff, and only within a share.
            let csn = root.csn;
            root.attempted(&None, csn, true, fair);
            drop(root);
            // Readers still pinning the old root release it later; until
            // then the cluster meter refuses charges beyond the limit.
            used = used.saturating_sub(bytes);
        }
        space.budget.set_share(fair);
    }

    /// Load a database's definitions, and see to its first image. Runs under
    /// the installer lease (or before the server accepts connections).
    pub(super) fn load(&self, oid: u32) -> Result<Arc<Space>,SqlError> {
        let store = self.store.in_space(oid);
        let mut db = self.root.lock().schema.session(store.clone(), self.node.clone());
        db.reload()?;
        if !self.node.standby() {
            db.begin_batch()?;
            db.drop_dangling_temporary()?;
            db.end_batch(true)?;
        }
        let budget = self.budget.space();
        let attempt = budget.total() != 0;
        let space = Space::new(&db, store, budget);
        self.registry.track_locks(space.oid, &space.locks);
        if attempt { self.first_image(&space)?; }
        Ok(space)
    }

    /// Match the loaded spaces to the database list: load new databases,
    /// retire dropped ones. `fresh` also reloads `postgres` itself. A
    /// database that fails to load is listed offline; the first error is
    /// returned after every other database was handled.
    pub(super) fn sync(&self, list: &[(u32, String)], fresh: bool) -> Result<(),SqlError> {
        let current: Vec<u32> = self.spaces().keys().copied().collect();
        let mut failed = None;
        for (oid,_) in list {
            if current.contains(oid) { continue; }
            let loaded = if *oid == self.root.oid && !fresh { Ok(self.root.clone()) }
                else if *oid == self.root.oid { self.reload_root() } else { self.load(*oid) };
            let space = match loaded {
                Ok(space) => space,
                Err(e) => {
                    eprintln!("rattled: database {} offline: {} {}", oid, e.code, e.message);
                    let db = self.root.lock().schema.session(self.store.in_space(*oid), self.node.clone());
                    let space = Space::new(&db, self.store.in_space(*oid), self.budget.space());
                    space.lock().offline = true;
                    failed.get_or_insert(e);
                    space
                }
            };
            self.spaces().insert(*oid, space);
        }
        for oid in current {
            if list.iter().any(|(o,_)| *o == oid) { continue; }
            if let Some(space) = self.spaces().remove(&oid) {
                space.dropped.store(true, Ordering::Release);
                let mut root = space.lock();
                root.image = None;
                root.making = None;
                space.locks.publish(None);
            }
        }
        self.take_notes()?;
        failed.map_or(Ok(()), Err)
    }

    /// The image of `postgres`, built once at start in place.
    pub(super) fn reload_root(&self) -> Result<Arc<Space>,SqlError> {
        let space = self.root.clone();
        if self.budget.total() != 0 { self.first_image(&space)?; }
        Ok(space)
    }

    /// A durable commit changed cluster-wide rows: every other database
    /// takes them from the committing one's definitions (no catalog is
    /// read, and their own definitions and writers stay valid), then the
    /// space list follows CREATE and DROP DATABASE. Runs under the
    /// caller's lease. Never fails: the commit is already durable, so a
    /// database that cannot follow is fenced offline and logged.
    pub(super) fn refresh(&self, from: u32, committed: &Schema, list: &[(u32, String)]) {
        for space in self.all() {
            if space.oid == from || space.dropped.load(Ordering::Acquire) && space.oid != self.root.oid { continue; }
            let mut root = space.lock();
            match advance(root.cluster) {
                Ok(cluster) => {
                    root.schema = root.schema.with_cluster(committed);
                    root.cluster = cluster;
                }
                Err(e) => {
                    eprintln!("rattled: database {} offline: {} {}", space.oid, e.code, e.message);
                    root.offline = true;
                }
            }
        }
        if let Err(e) = self.sync(list, false) {
            eprintln!("rattled: cluster change not applied everywhere: {} {}", e.code, e.message);
        }
    }

    pub fn promote(&self) -> Result<(), SqlError> {
        let _lease = self.enter(|| Ok(()))?;
        self.node.promote(&self.store)?;
        // The definitions are those of a primary now, and nobody who began
        // on the standby may write by them. The images go on.
        self.follow_all(true)
    }

    /// Close under the installer lease, as the single writer did before:
    /// a standby's store is offline between receiving WAL and finishing
    /// replay, and a checkpoint there would fail. A writer left open by a
    /// client keeps the lease; give up after ten seconds, as before.
    pub fn close(&self) -> Result<(), SqlError> {
        let clock = |_| SqlError::new("58000", "clock unavailable".to_string());
        self.making.stop();
        self.autovacuum.stop();
        let start = std::time::Instant::try_now().map_err(clock)?;
        let _lease = self.enter(|| {
            let waited = std::time::Instant::try_now().map_err(clock)?.duration_since(start);
            if waited < std::time::Duration::from_secs(10) { Ok(()) }
            else { Err(SqlError::new("25001", "transaction still active".to_string())) }
        })?;
        let peak_rr = self.all().iter().map(|s| s.lock().peak_rr).max().unwrap_or(0);
        eprintln!("snapshot peak charged bytes={} peak RR pin bytes={} exclusion announcements={}",
            self.budget.peak(), peak_rr, engine::exclusion_announcements());
        self.store.clone().close()
    }
}

impl repl::Host for Shared {
    fn snapshot(&self, pid: u32) -> Result<repl::Snapshot, SqlError> {
        let _lease = self.enter(|| Ok(()))?;
        self.node.snapshot(&self.store, pid)
    }

    fn offer(&self) -> Result<(), SqlError> {
        if self.store.position()? <= self.node.offered()? { return Ok(()); }
        let Some(_lease) = self.gate.try_enter() else { return Ok(()) };
        // The sessions of these commits offer them after the sync.
        if self.all().iter().any(|s| s.unsettled().is_some()) { return Ok(()); }
        let published = self.node.publish(&self.store);
        if published.is_err() { for s in self.all() { s.lock().offline = true; } }
        published.map(|_| ())
    }

    fn stop_backup(&self) -> Result<(u64, Option<u64>), SqlError> {
        let _lease = self.enter(|| Ok(()))?;
        let stop = self.node.publish(&self.store)?;
        Ok((stop, self.store.consistent()?.0))
    }

    fn install(&self, history: &repl::History, range: &mut ::store::Range, behind: bool) -> Result<(), SqlError> {
        // Not `enter`: what isn't shown yet may wait for this range.
        let _lease = self.gate.enter(|| Ok(()))?;
        let empty = range.start() == range.end();
        let installed = self.node.install(&self.store, history, range, behind)?;
        if empty { Ok(()) } else { self.repeated(installed.defined, behind) }
    }
}
