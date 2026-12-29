//! A connection owns the engine, including any active transaction. The
//! installer lease spans frames, but no mutex spans execution or socket I/O.
use crate::admission::{Gate, Lease};
use crate::spaces::{advance, image_or_none, Published, Shared, Space};
use crate::settle::{Commit, Installed};
use crate::group::Order;
use crate::TcpStream;
use engine::{Description, Effects, Engine, Schema};
use sql::Statement;
use std::sync::atomic::{AtomicBool, Ordering};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use types::SqlError;
use store::{SnapshotGuard, Csn, Budget, locks::{self,Client,Resource}};

#[path = "prepared.rs"]
mod prepared;
#[path = "solitary.rs"]
mod solitary;
#[path = "importing.rs"]
mod importing;
#[path = "vacant.rs"]
mod vacant;
#[path = "vacuuming.rs"]
pub mod vacuuming;

struct Probe(Watch,engine::Limits,Arc<AtomicBool>);

/// The definitions and settings that a statement was described with.
pub struct Footing { version: u64, cluster: u64, basis: engine::Basis }

impl Footing {
    /// The generations of the definitions. See `Batch::generation`.
    pub fn definitions(&self) -> (u64,u64) { (self.version,self.cluster) }
}

impl Space {
    /// See `Batch::newest`: for a session `pid` that is `settled`, with the
    /// definitions `of`.
    pub fn newest(&self, pid: u32, of: (u64,u64), table: u32) -> Option<Arc<SnapshotGuard>> {
        if self.dropped.load(Ordering::Acquire) || !self.locks.readable(table) { return None; }
        if let Some(image) = self.views.image(pid,self.now(),of) { return Some(image).filter(|image| !image.is_lost()); }
        let root = self.lock();
        if root.offline || (root.version,root.cluster) != of { return None; }
        self.views.keep(pid,&root);
        root.image.clone().filter(|image| !image.is_lost()).map(Arc::new)
    }
}

/// The client's connection, or a second handle of its socket while COPY has
/// the stream to itself.
enum Watch { Stream(Arc<TcpStream>), Socket(std::net::TcpStream) }

impl locks::Check for Probe {
    fn check(&self) -> Result<(),SqlError> {
        if self.1.expired()? || self.2.load(Ordering::Relaxed) {
            return Err(SqlError::new("57014","canceling statement due to user request".to_string()));
        }
        let gone = match &self.0 {
            Watch::Stream(s) => s.disconnected(),
            Watch::Socket(s) => tls::closed(s),
        };
        if gone.unwrap_or(true) {
            return Err(SqlError::new("08006","client disconnected".to_string()));
        }
        Ok(())
    }

    fn left(&self) -> Option<Duration> { self.1.left().unwrap_or(Some(0)).map(Duration::from_micros) }
}



/// I includes an implicit transaction until Query completion or Sync.
/// E is local to the session. A failed subtransaction retains its writer until rollback.
pub struct Batch<'a> {
    pub settings: engine::Settings,
    /// What they were before the transaction, and a former one of these whose
    /// memory the next uses again.
    saved: Option<engine::Settings>,
    spare: Option<engine::Settings>,
    shared: &'a Shared,
    space: Arc<Space>,
    pub status: u8,
    admin: bool,
    pub canceled_wait: bool,
    /// Whether the session has ever listened. If not, it needn't ask the hub.
    pub listened: bool,
    lease: Option<Lease<'a>>,
    /// An installed write set. Freeing a large one takes time, for which
    /// nobody should have to wait.
    spent: Option<::store::Txn>,
    db: Option<Engine>,
    /// Generations of the definitions bound in `db` (see `Published`).
    version: u64,
    cluster: u64,
    /// The turn of the space (see `Root`) in which these were the published
    /// generations, or None for a space that was offline.
    seen: Cell<(u64,Option<(u64,u64)>)>,
    begin_lsn: u64,
    refresh: bool,
    ddl: bool,
    local: engine::Temporary,
    pinned: Option<SnapshotGuard>,
    /// The effect summary matching the definitions of an RR cut.
    pinned_effects: Option<Arc<Effects>>,
    /// The commit after which it last had rows, of a transaction that goes on
    /// without the store and without an image (`vacant`).
    since: Option<Csn>,
    /// It has named tables in LOCK TABLE.
    locked: bool,
    verdicts: crate::verdicts::Verdicts,
    /// Active SSI transaction ID (when isolation level is SERIALIZABLE).
    sxid: Option<u64>,
    ssi_poisoned: Arc<AtomicBool>,
    /// What the transaction has seen by way of its locks before it was on
    /// disk. Every `client` shares it.
    floor: Arc<locks::Floor>,
    /// The present statement has to run again: with the database to itself, or
    /// with the store if `serial`.
    force: bool,
    serial: bool,
    /// It has the database to itself, and its changes are private.
    secluded: bool,
    /// The writer locks held before the present statement, and whether it
    /// joined the concurrent writers itself or found the session there.
    entry: usize,
    joined: bool,
    /// The session's advisory locks before the present statement.
    holds: store::locks::SessionHolds,
    /// The statement runs again on newer definitions.
    again: bool,
    /// The statement may end its transaction, so it can't run again.
    pub turning: bool,
    vacuum: bool,
    /// The open transaction stores ANALYZE's result and nothing else.
    pub statistics: bool,
    pub capture_portal: bool,
    pub portal_pin: Option<SnapshotGuard>,
    /// The current statement is one of several in a simple Query.
    pub implicit_block: bool,
    charge: usize,
    attached: bool,
    command: store::CommandId,
    was_standby: bool,
    invalid: bool,
    /// The client is gone and the session is cleaning up after itself.
    leaving: bool,
    pub cancel: Arc<AtomicBool>,
    two_phase: prepared::State,
}

/// How `Batch::begin` lets a statement in.
struct Entry {
    /// It runs on an image, not with the store to itself.
    read: bool,
    /// Its changes stay private until COMMIT.
    private: bool,
    /// The transaction has definitions of its own to add to the published ones.
    merge: bool,
    /// It reads or changes rows.
    data: bool,
    /// Its new objects stay private.
    define: bool,
}

impl<'a> Batch<'a> {
    pub fn new(shared: &'a Shared, space: Arc<Space>, cancel: Arc<AtomicBool>, admin: bool) -> Batch<'a> {
        Batch {
            local: engine::Temporary::default(), settings: engine::Settings::new(""),
            saved: None, spare: None, refresh: true, shared, space, admin, canceled_wait: false, listened: false,
            status: b'I', begin_lsn: 0, lease: None, spent: None, db: None, version: 0, cluster: 0, seen: Cell::new((0,None)),
            ddl: false, pinned: None, pinned_effects: None, since: None, locked: false, verdicts: Default::default(), sxid: None, ssi_poisoned: Arc::new(AtomicBool::new(false)), floor: Arc::default(), force: false, serial: false, secluded: false, entry: 0, joined: true, holds: Default::default(), again: false, turning: false,
            vacuum: false, statistics: false, capture_portal: false, implicit_block: false,
            portal_pin: None, charge: 0, attached: false, command: 0,
            was_standby: false, invalid: false, leaving: false, cancel, two_phase: Default::default(),
        }
    }

    pub fn recoverable(&self) -> bool {
        !self.invalid && self.saved.is_some() && self.db.as_ref().map_or(false, Engine::has_savepoints)
    }

    /// After an error behind a savepoint: give up the locks taken since then,
    /// as PostgreSQL does. With the installer lease the block keeps the store
    /// to itself until it ends anyway.
    pub fn retreat(&mut self) {
        if self.lease.is_some() || self.status != b'T' { return; }
        // ROLLBACK TO does it again, and says so if it can't.
        if let Some(db) = &mut self.db { let _ = db.retreat(); }
    }

    /// A private write set has its ID from its first write on, before
    /// it installs; the physical writer once it has logged.
    pub fn writer_xid(&self) -> Option<u64> {
        self.lease.as_ref().and_then(|_| self.space.store.writer_xid())
            .or_else(|| self.db.as_ref().and_then(|db| db.xid_if_assigned()))
    }

    /// The session's cursors, wherever its temporary state is at the moment.
    pub fn cursors(&self) -> engine::Cursors {
        match &self.db {
            Some(db) if self.attached => db.cursors(),
            _ => self.local.cursors(),
        }
    }

    /// The session's list of prepared statements, as `cursors` finds them.
    pub fn statements(&self) -> engine::PreparedList {
        match &self.db {
            Some(db) if self.attached => db.statements(),
            _ => self.local.statements(),
        }
    }

    /// The session's notifications and channels, as `cursors` finds them.
    fn signals(&self) -> engine::Signals {
        match &self.db {
            Some(db) if self.attached => db.signals(),
            _ => self.local.signals(),
        }
    }

    pub fn hub(&self) -> &crate::notify::Hub { &self.space.hub }

    pub fn standby(&self) -> bool { self.shared.node.standby() }

    pub fn check_cancel(&self) -> Result<(), SqlError> {
        if self.settings.expired()? {
            self.cancel.store(true, Ordering::Relaxed);
            return Err(SqlError::new("57014", "canceling statement due to statement timeout".to_string()));
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err(SqlError::new("57014", String::from("canceling statement due to user request")));
        }
        Ok(())
    }

    /// Parse without reserving the single writer. A multiplexed client may
    /// be waiting for ParseComplete before it can service the current owner.
    pub fn describe(&mut self, stmt: &Statement, types: &[u32]) -> Result<Description, SqlError> {
        if self.saved.is_some() {
            if let Some(db) = &mut self.db { return db.describe(stmt, types); }
        }
        self.with_schema(|db| db.describe(stmt, types))
    }

    /// What a description made now depends on. None if the session has
    /// definitions of its own, which carry no version.
    pub fn footing(&self) -> Option<Footing> {
        let (version,cluster) = self.generation()?;
        Some(Footing { version, cluster, basis: self.settings.basis() })
    }

    /// The generations of the definitions that a description made now uses.
    pub fn generation(&self) -> Option<(u64,u64)> {
        if self.lease.is_some() || self.ddl || self.has_temporary() { return None; }
        if self.saved.is_some() && self.db.is_some() {
            if self.db.as_ref().map_or(false,Engine::own_definitions) { return None; }
            return Some((self.version,self.cluster));
        }
        let (turn,seen) = self.seen.get();
        if turn == self.space.now() { return seen; }
        let (pid,turn) = (self.settings.pid,self.space.now());
        if let Some(now) = self.space.views.generation(pid,turn) {
            self.seen.set((turn,Some(now)));
            return Some(now);
        }
        let root = self.space.lock();
        let now = if root.offline { None } else { Some((root.version,root.cluster)) };
        self.seen.set((root.turn(),now));
        self.space.views.keep(pid,&root);
        now
    }

    /// Whether what was described on `old` still holds.
    pub fn stands_on(&self, old: &Footing) -> bool {
        self.settings.rests_on(&old.basis)
            && self.generation().map_or(false,|now| now == (old.version,old.cluster))
    }

    /// The newest image, for a statement that reads one table and nothing else
    /// between two transactions, in READ COMMITTED like most. None if what was
    /// described on `old` no longer holds, or if the statement could have to
    /// wait or to fail.
    pub fn newest(&self, old: &Footing, table: u32) -> Option<Arc<SnapshotGuard>> {
        if !self.settled(old) { return None; }
        self.space.newest(self.settings.pid,old.definitions(),table)
    }

    /// Whether `newest` depends on nothing of the session, which stays so until
    /// it does something else.
    pub fn settled(&self, old: &Footing) -> bool {
        self.saved.is_none() && self.lease.is_none() && !self.ddl && !self.has_temporary()
            && self.settings.ordinary() && self.settings.rests_on(&old.basis)
    }

    /// The database that the session is connected to.
    pub fn home(&self) -> Arc<Space> { self.space.clone() }

    /// The statement and parameter types that a FunctionCall of `oid` runs.
    pub fn function_target(&mut self, oid: u32) -> Result<(String, Vec<u32>), SqlError> {
        if self.saved.is_some() {
            if let Some(db) = &mut self.db { return db.fastpath_target(oid); }
        }
        self.with_schema(|db| db.fastpath_target(oid))
    }

    /// The OIDs of a `PREPARE`'s declared types, user types included.
    pub fn parameter_oids(&mut self, types: &[sql::TypeName]) -> Result<Vec<u32>, SqlError> {
        let each = |db: &mut Engine| types.iter().map(|t| db.prepare_oid(t)).collect();
        if self.saved.is_some() {
            if let Some(db) = &mut self.db { return each(db); }
        }
        self.with_schema(each)
    }

    /// Run `f` with the committed definitions, under this session's identity.
    fn with_schema<T>(&mut self, f: impl FnOnce(&mut Engine) -> Result<T, SqlError>) -> Result<T, SqlError> {
        // Never install a caller's role, settings or temporary namespace
        // in the copy of the schema shared with other sessions.
        let root = self.space.lock();
        if root.offline { return Err(offline()); }
        if self.version != root.version || self.cluster != root.cluster {
            let mut db = root.schema.session(self.space.store.clone(), self.shared.node.clone());
            db.ground();
            self.db = Some(db);
            self.version = root.version;
            self.cluster = root.cluster;
        }
        drop(root);
        let db = self.db.as_mut().ok_or_else(missing)?;
        db.settings_mut().take_over(&self.settings);
        db.refresh_identity()?;
        db.attach(&mut self.local);
        let result = f(db);
        db.detach_into(&mut self.local);
        result
    }

    fn wait_check(&self, stream: &TcpStream) -> Result<(),SqlError> {
        self.check_cancel()?;
        if !self.leaving && stream.disconnected().unwrap_or(true) {
            return Err(SqlError::new("08006", "client disconnected".to_string()));
        }
        Ok(())
    }

    fn unregister(&mut self) {
        let charge = std::mem::take(&mut self.charge);
        if charge != 0 {
            let mut root = self.space.lock();
            root.rr_bytes = root.rr_bytes.saturating_sub(charge);
        }
    }

    fn abort_ssi(&mut self) {
        if let Some(id) = self.sxid.take() {
            self.space.locks.ssi.abort(id);
        }
        // Usually nobody else has had it.
        match Arc::get_mut(&mut self.ssi_poisoned) {
            Some(own) => *own.get_mut() = false,
            None => self.ssi_poisoned = Arc::new(AtomicBool::new(false)),
        }
    }

    fn client(&mut self,stream:&Arc<TcpStream>) -> Client {
        let used = self.db.as_mut().and_then(Engine::take_manager).filter(|m| Arc::ptr_eq(m,&self.space.locks));
        Client { manager:used.unwrap_or_else(|| self.space.locks.clone()), floor:self.floor.clone(), pid:self.settings.pid,
            timeout:self.settings.lock_timeout, deadlock:self.settings.deadlock_timeout,
            repeatable:matches!(self.settings.isolation(),"repeatable read"|"serializable"),
            check:if self.leaving { None }
                else { Some(Arc::new(Probe(Watch::Stream(stream.clone()),self.settings.limits(),self.cancel.clone()))) } }
    }

    /// The newest state that this transaction has seen, as long as it isn't
    /// published. Its statements must not read an older one.
    fn floor(&self) -> Option<SnapshotGuard> {
        let image = self.floor.state()?;
        if image.changes().csn > self.space.locks.settled() { return Some(image); }
        self.floor.clear();
        None
    }

    /// Wait until all that this transaction has seen is on disk and published:
    /// before an answer that the client takes as final. An error means that the
    /// server can't tell what is left of it.
    pub fn confirm(&self) -> Result<(),SqlError> {
        match self.floor() {
            Some(image) => self.shared.settle(&self.space,image.changes().end),
            None => Ok(()),
        }
    }

    /// A checkpoint between two writers, for a session that isn't one.
    pub fn checkpoint(&self) -> Result<(),SqlError> { self.space.store.checkpoint_soon() }

    /// Take logical admission before physical ownership. In particular
    /// a DDL waiter must leave the installer free for existing writers.
    /// Returns whether the new objects of the statement stay private, and what
    /// the statement waits for locks with.
    fn begin(&mut self, stream: &Arc<TcpStream>, stmt: &Statement, text: &str, mode: Option<&str>, ddl:bool, given: &[types::Value])
        -> Result<(bool,Client),SqlError> {
        self.check_cancel()?;
        // A statement that runs again keeps the place it has among the writers.
        let again = std::mem::take(&mut self.again);
        if !again {
            self.joined = true;
            self.holds = self.space.locks.session_holds(self.settings.pid);
        }
        if self.space.dropped.load(Ordering::Acquire) {
            return Err(SqlError::new("3D000", format!("database with OID {} does not exist", self.space.oid)));
        }
        let first = self.saved.is_none();
        let patience = self.patience(stmt,ddl,first,given);
        if patience > 0 { self.shared.await_first(&self.space,patience,|| self.wait_check(stream))?; }
        if first {
            self.was_standby = self.standby();
            if !self.was_standby && self.shared.node.turning() {
                // A promotion is about to publish other definitions. What
                // begins with those of the standby could not be committed.
                let _lease = self.shared.enter(|| self.wait_check(stream))?;
                self.shared.node.turned();
            }
            self.settings.begin(self.was_standby);
            let mut saved = self.spare.take();
            match &mut saved { Some(s) => s.take_over(&self.settings), None => saved = Some(self.settings.clone()) }
            self.saved = saved;
        }
        if let Some(level) = mode {
            if self.status != b'T' { self.settings.set_isolation(level)?; }
        }
        self.secluded = false;
        let session = (ddl || matches!(stmt,Statement::Maintenance { vacuum: false, .. })) && self.defines_locally(stmt,first);
        let mut define = session || ddl && self.defines(stmt,first);
        let coded = ddl && self.codes(stmt,text);
        let ddl = ddl && !define && !coded;
        let client = self.client(stream);
        let repeatable = client.repeatable;
        if ddl { self.lock_schema(&client,stmt)?; }
        let dml = matches!(stmt,Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) |
            Statement::LockTable(..) | Statement::With(..)) || matches!(stmt,Statement::Copy(c) if c.input || matches!(c.source,sql::CopySource::Change(_)));
        // It reads like a query. If a function in it writes, it has the store to itself.
        let copying = !dml && matches!(stmt,Statement::Copy(_));
        let mut data = dml || define || coded || copying || matches!(stmt,Statement::Select(_) | Statement::Explain(_) | Statement::DeclareCursor(_));
        let control = vacant::controls(stmt,ddl);
        if self.lease.is_some() {
            let tracks = !control && !ddl && self.settings.isolation() == "serializable" && self.sxid.is_none();
            // Both go by what is published.
            if ddl || tracks { self.shared.drain()?; }
            if tracks {
                let csn = self.space.lock().csn;
                let id = self.space.locks.ssi.begin(self.settings.pid, csn, self.settings.read_only());
                self.sxid = Some(id);
                self.db.as_mut().ok_or_else(missing)?.attach_ssi(Some(store::ssi::Session {
                    manager: self.space.locks.ssi.clone(),
                    id,
                    poisoned: self.ssi_poisoned.clone(),
                }))?;
            }
            return Ok((false,client));
        }
        // Single-source monitoring queries (pg_stat_activity, cancel and
        // terminate) read only live session state, so they skip the schema
        // lock: an operator must be able to see and stop a session that a
        // queued DDL statement is waiting behind.
        let reads = data && !(matches!(stmt,Statement::Select(_)) && crate::activity::aside(text));
        // A transaction that keeps its snapshot could not write after a
        // definition change, so it holds off all of them, not only those
        // that readers can't run beside.
        let reading = if repeatable && !self.settings.read_only() { locks::ROW_EXCLUSIVE } else { locks::ACCESS };
        if reads { client.acquire(Resource::Schema,reading,locks::WAIT,"schema")?; }
        let force = std::mem::take(&mut self.force);
        let serial = std::mem::take(&mut self.serial);
        let eligible = !force && (control || data);
        if !again { self.entry = client.manager.mark(client.pid); }
        let queries = data && !dml && !define && !coded;
        let verdict = if data { self.verdicts.kept(text) } else { None };
        let mut reader = queries && verdict.map_or(false,|v| v.read);
        // Most statements go by what is newest, with the definitions that the
        // session has, and find that without the lock on what is published.
        let newest = eligible && !repeatable && self.pinned.is_none() && self.since.is_none() && !define && !coded;
        let writer = data && !reader && !copying && verdict.map_or(false,|v| v.private);
        if newest && (control || reader || writer) {
            if writer {
                admit(&client,locks::ACCESS,reads.then_some(locks::ACCESS))?;
                // An earlier statement of the transaction took it, and it
                // protects what that one wrote.
                if !again { self.joined = client.manager.mark(client.pid) == self.entry; }
            }
            let (turn,of) = (self.space.now(),(self.version,self.cluster));
            let image = if data { self.space.views.find(client.pid,turn,of,&self.verdicts) }
                else { self.space.views.image(client.pid,turn,of).map(|image| SnapshotGuard::clone(&image)) };
            if let Some(image) = image.filter(|image| !image.is_lost()) {
                let view = newer(Some(image),self.floor());
                return self.enter(client,view,first,Entry { read: true, private: writer, merge: false, data, define });
            }
        }
        // A snapshot that is kept is a published one.
        if repeatable && self.pinned.is_none() { self.confirm()?; }
        let (mut apart,mut root) = loop {
            let apart = eligible && self.is_apart(stmt,text,control,repeatable)?;
            if eligible && data && !apart && self.pinned.is_none() { self.revive(&client,stream)?; }
            let mut root = self.space.lock();
            if !root.drop_lost(self.space.budget.limit()) { break (apart,root); }
            // Without it, a BEGIN needs no lease that it would keep for as long
            // as its client waits.
            self.space.locks.publish(None);
        };
        let mut read = eligible && (root.image.is_some() || self.pinned.is_some() || apart);
        let mut private = false;
        while read && data {
            // Most statements only read, as the session knows from before.
            if reader && self.verdicts.by(self.pinned_effects.as_ref().unwrap_or(&root.effects)) { break; }
            let version = root.version;
            let effects = self.pinned_effects.clone().unwrap_or_else(||root.effects.clone());
            drop(root);
            let verdict = if define || coded { engine::Verdict::default() } else { self.verdicts.of(&effects,text) };
            reader = queries && self.verdicts.kept(text).map_or(false,|v| v.read);
            private = dml || define || coded || !verdict.read;
            if private {
                read = define || !copying && if coded { effects.code_safe(text) } else { verdict.private };
                if read {
                    admit(&client,locks::ACCESS,reads.then_some(locks::ACCESS))?;
                    // An earlier statement of the transaction took it.
                    if !again { self.joined = client.manager.mark(client.pid) == self.entry; }
                }
            }
            root = self.space.lock();
            if private && self.pinned.is_some() && self.version < root.breaks.max(root.revised) { return Err(locks::stale()); }
            // Definitions changed since this statement was classified.
            if self.pinned.is_none() && version != root.version && root.image.is_some() { continue; }
            read &= (self.pinned.is_some() || version == root.version) && (root.image.is_some() || !private && (self.pinned.is_some() || apart));
            break;
        }
        apart &= read && !private;
        if !read {
            // What it reads from the disk with the lease, all others wait for.
            let ahead = if reads && root.image.is_none() { root.schema.sought(stmt,given) } else { None };
            drop(root);
            if let Some(rows) = ahead { self.space.store.look_ahead(rows.table,rows.index,&rows.spec,&rows.key); }
            if define || coded {
                // The image has gone meanwhile, or the code is another one.
                self.force_lease();
                (self.force,self.serial) = (false,false);
                self.lock_schema(&client,stmt)?;
            }
            let held = if ddl || define || coded { Some(self.schema_mode(stmt)) } else { reads.then_some(locks::ACCESS) };
            // Two that have a place among the writers can't both have it alone.
            // If this statement has taken it, nothing is changed yet: the
            // definitions that allowed it are others now, or the snapshot has
            // gone while it waited.
            if !std::mem::replace(&mut self.joined,true) {
                client.manager.rewind(client.pid,self.entry);
                if let Some(mode) = held { client.acquire(Resource::Schema,mode,locks::WAIT,"schema")?; }
            }
            admit(&client,locks::EXCLUSIVE,held)?;
            if !serial && self.secludes(stmt) && self.seclude()? {
                self.secluded = true;
                (read,private,define,data) = (true,true,true,true);
                root = self.space.lock();
            } else {
                self.unregister();
                self.invalid = true;
                // Rows are read as the store has them, on disk or not. The
                // conflict checks go by what is published.
                let rows = data && !define && !coded && !self.was_standby && self.settings.isolation() != "serializable";
                self.lease = Some(if rows {
                    let (lease,seen) = self.shared.enter_rows(&self.space,|| self.wait_check(stream))?;
                    if let Some(seen) = seen { self.floor.raise(&seen); }
                    lease
                } else { self.shared.enter(|| self.wait_check(stream))? });
                root = self.space.lock();
                let csn = root.newest_csn();
                if self.pinned.as_ref().map_or(false, |s| s.changes().csn != csn) {
                    return Err(locks::stale());
                }
                vacant::resume(&mut self.since,self.db.as_ref(),csn,repeatable)?;
                self.invalid = false;
                self.begin_lsn = self.space.store.position()?;
            }
        }
        if root.offline { return Err(offline()); }
        // An RR cut keeps the definitions it was taken with, even when a
        // routine or trigger has since published a new generation.
        let keep = read && self.pinned.is_some();
        let mut merge = false;
        if (self.version != root.version || self.cluster != root.cluster) && !keep {
            merge = !first && self.db.as_ref().map_or(false,Engine::own_definitions);
            if merge {
                // Its own are not among the published ones.
            } else if !first {
                self.db.as_mut().ok_or_else(missing)?.rebind(&root.schema);
            } else {
                let mut db = root.schema.session(self.space.store.clone(), self.shared.node.clone());
                db.ground();
                self.db = Some(db);
            }
            self.version = root.version;
            self.cluster = root.cluster;
        }
        let view = if keep { None }
            else if apart { self.hollow(&root,data,repeatable) }
            else { newer(root.image.clone(),self.floor()) };
        if apart {
            // What it is to see is settled by the first query, even by one that
            // reads nothing.
            if data && repeatable && self.since.is_none() {
                self.since = Some(root.newest_csn());
                if self.settings.isolation() == "serializable" && self.sxid.is_none() {
                    self.sxid = Some(self.space.locks.ssi.begin(self.settings.pid, root.csn, self.settings.read_only()));
                }
            }
        } else if read && data && self.since.is_some() {
            let csn = view.as_ref().map_or(root.csn,|v| v.changes().csn);
            vacant::resume(&mut self.since,self.db.as_ref(),csn,repeatable)?;
        }
        if apart {
        } else if read && data && repeatable && self.pinned.is_none() {
            self.charge = view.as_ref().ok_or_else(missing)?.bytes();
            root.rr_bytes = root.rr_bytes.checked_add(self.charge).ok_or_else(missing)?;
            root.peak_rr = root.peak_rr.max(root.rr_bytes);
            self.pinned = view.clone();
            self.pinned_effects = Some(root.effects.clone());
            if self.settings.isolation() == "serializable" && self.sxid.is_none() {
                let csn = view.as_ref().ok_or_else(missing)?.changes().csn;
                self.sxid = Some(self.space.locks.ssi.begin(self.settings.pid, csn, self.settings.read_only()));
            }
        } else if !read && !control && !ddl && self.settings.isolation() == "serializable" && self.sxid.is_none() {
            self.sxid = Some(self.space.locks.ssi.begin(self.settings.pid, root.csn, self.settings.read_only()));
        }
        if newest && read && !apart { self.space.views.keep(client.pid,&root); }
        drop(root);
        self.enter(client,view,first,Entry { read, private, merge, data, define })
    }

    /// The last part of `begin`: give the engine the image `view` and tell it
    /// what the statement may do.
    fn enter(&mut self, client: Client, view: Option<SnapshotGuard>, first: bool, entry: Entry) -> Result<(bool,Client),SqlError> {
        let Entry { read, private, merge, data, define } = entry;
        let db = self.db.as_mut().ok_or_else(missing)?;
        if first {
            db.set_admin(self.admin);
            db.set_cancel(Some(self.cancel.clone()));
        }
        if read && self.capture_portal && data {
            self.portal_pin = self.pinned.clone().or_else(||view.clone());
        }
        let began = if read {
            if let Some(image) = view { db.pin(image)?; }
            // `note_statement` does it for a query, before anything needs it.
            if private || merge || !data {
                db.participate(Client { check:None, manager:client.manager.clone(), floor:client.floor.clone(), ..client },private)
            } else { Ok(()) }
        } else {
            // The new writer doesn't know what the former one defined.
            self.ddl |= db.shares_definitions();
            db.install(view).map(|_| ())
        };
        let began = if merge { began.and_then(|_| db.merge_definitions()) } else { began };
        if began.is_ok() {
            if let Some(id) = self.sxid {
                db.attach_ssi(Some(store::ssi::Session {
                    manager: self.space.locks.ssi.clone(),
                    id,
                    poisoned: self.ssi_poisoned.clone(),
                }))?;
            }
        }
        if first { db.attach(&mut self.local); self.attached = true; }
        began.map(|_| (define && read,client))
    }

    /// Take the lock on the definitions as a whole that a change of existing
    /// ones needs.
    fn lock_schema(&self, client: &Client, stmt: &Statement) -> Result<(),SqlError> {
        let mode = self.schema_mode(stmt);
        if !client.acquire(Resource::Schema,mode,locks::SKIP,"schema")? {
            // Two sessions that have read and now want to change
            // definitions would each wait for the other's reads.
            if !client.repeatable && self.lease.is_none() { client.manager.forget(client.pid,&Resource::Schema); }
            client.acquire(Resource::Schema,mode,locks::WAIT,"schema")?;
        }
        Ok(())
    }

    fn schema_mode(&self, stmt: &Statement) -> u8 {
        // A serializable transaction's DDL is not tracked for conflicts.
        if beside_readers(stmt) && self.settings.isolation() != "serializable" { locks::DEFINE } else { locks::EXCLUSIVE }
    }

    /// Whether the statement only touches definitions of this session.
    fn defines_locally(&self, stmt: &Statement, first: bool) -> bool {
        if self.force || self.lease.is_some() { return false; }
        let known = match &self.db {
            Some(db) if !first => db.defines_locally(stmt),
            // ANALYZE by itself has its own way beside writers.
            _ => !matches!(stmt,Statement::Maintenance { .. }) && engine::may_define_locally(stmt,&self.local),
        };
        known && self.space.lock().image.as_ref().map_or(false,|image| !image.is_live())
    }

    /// Whether the statement makes objects that stay private until COMMIT.
    fn defines(&self, stmt: &Statement, first: bool) -> bool {
        // A serializable transaction's DDL is not tracked for conflicts.
        if self.force || self.lease.is_some() || self.settings.isolation() == "serializable" { return false; }
        // What another session changes, a kept snapshot can't follow.
        let older = self.settings.isolation() != "repeatable read";
        let known = match &self.db {
            Some(db) if !first => db.defines_privately(stmt,older),
            _ => engine::may_define(stmt,older),
        };
        known && self.space.lock().image.as_ref().map_or(false,|image| !image.is_live())
    }

    /// Whether `stmt` is a DO or CALL that only changes rows, so that it can
    /// run beside other writers. It can't end its transaction then.
    pub fn codes(&self, stmt: &Statement, text: &str) -> bool {
        if self.turning || self.force || self.lease.is_some() || !Engine::turns(stmt) { return false; }
        let (effects,image) = {
            let root = self.space.lock();
            (self.pinned_effects.clone().unwrap_or_else(|| root.effects.clone()),root.image.is_some())
        };
        image && effects.code_safe(text)
    }

    /// Rerun the current statement as a snapshot reader or writer: others
    /// have committed definitions since it began.
    pub fn rerun(&mut self) {
        self.space.locks.restore_holds(self.settings.pid,&self.holds);
        self.again = true;
        self.portal_pin = None;
    }

    /// Rerun the current statement with the database to itself, or if that
    /// isn't enough under the installer lease: a snapshot reader reached a
    /// write. Nothing from the first run was sent. True if it is the lease,
    /// after which there is no other way.
    pub fn force_lease(&mut self) -> bool {
        self.serial = self.secluded || self.db.as_ref().map_or(true,Engine::crowded);
        if !self.serial { if let Some(db) = &self.db { db.again(); } }
        self.space.locks.restore_holds(self.settings.pid,&self.holds);
        // The first run changed nothing, so its place among the concurrent
        // writers and its row locks go. Two sessions that kept theirs would
        // each wait for the other to leave.
        if !std::mem::replace(&mut self.joined,true) {
            self.space.locks.rewind(self.settings.pid,self.entry);
        }
        self.force = true;
        self.portal_pin = None;
        self.serial
    }

    /// Whether an earlier statement's transaction is still open.
    pub fn pending(&self) -> bool { self.saved.is_some() }

    /// Once the transaction is over, whether ending the session changes
    /// permanent definitions. If so, stop watching the client, which is gone.
    pub fn leave(&mut self) -> bool {
        if !self.local.referenced() { return false; }
        self.leaving = true;
        self.implicit_block = false;
        self.status = b'I';
        self.cancel.store(false, Ordering::Relaxed);
        true
    }

    fn has_temporary(&self) -> bool {
        !self.local.is_empty() || self.attached && self.db.as_ref().map_or(false, Engine::has_temporary)
    }

    pub fn acquire(&mut self) -> Result<&mut Engine, SqlError> {
        self.check_cancel()?;
        let db = self.db.as_mut().ok_or_else(missing)?;
        if std::mem::take(&mut self.refresh) { db.settings_mut().take_over(&self.settings); }
        db.refresh_identity()?;
        db.set_implicit_block(self.implicit_block);
        Ok(db)
    }

    /// Give what comes next the whole statement_timeout, also in the engine
    /// that a transaction block keeps.
    pub fn start_clock(&mut self) -> Result<(), SqlError> {
        self.settings.start()?;
        if let Some(db) = &mut self.db { db.settings_mut().timed_as(&self.settings); }
        Ok(())
    }

    /// Keep the settings that the statement left in the engine.
    pub fn adopt_settings(&mut self) {
        if let Some(db) = &self.db { self.settings.take_over(db.settings()); }
    }

    /// The engine for the next row of a statement that has `acquire`d it.
    pub fn acquired(&mut self) -> Result<&mut Engine, SqlError> { self.db.as_mut().ok_or_else(missing) }

    /// Hand the engine to a statement that may end its transactions. It has to
    /// come back before anything else here is used.
    pub fn lend(&mut self) -> Result<Engine, SqlError> {
        self.acquire()?;
        self.db.take().ok_or_else(missing)
    }

    /// The engine, which still has the notices of triggers that a commit fired.
    pub fn engine(&self) -> Option<&Engine> { self.db.as_ref() }

    pub fn lent(&self) -> bool { self.db.is_none() }

    pub fn give_back(&mut self, db: Engine) { self.db = Some(db); }

    pub fn failed_build(&mut self) -> Option<SqlError> { self.db.as_mut().and_then(Engine::take_failed_build) }

    pub fn rollback_copy(&mut self, target: &engine::CopyTarget) -> Result<(), SqlError> {
        self.db.as_mut().ok_or_else(missing)?.rollback_copy(target)
    }

    /// CREATE, DROP and ALTER DATABASE wait for other sessions before
    /// taking the installer lease, so an idle session never stalls the
    /// commits of every database (see `Engine::prepare_database`).
    fn prepare_database(&mut self, text: &str) -> Result<(),SqlError> {
        let mut words = text.split_whitespace();
        let (_, second) = (words.next(), words.next());
        if !second.map_or(false, |w| w.eq_ignore_ascii_case("database")) { return Ok(()); }
        let mut db = {
            let root = self.space.lock();
            if root.offline { return Err(offline()); }
            root.schema.session(self.space.store.clone(), self.shared.node.clone())
        };
        db.ground();
        *db.settings_mut() = self.settings.clone();
        db.refresh_identity()?;
        db.set_admin(self.admin);
        db.prepare_database(text)
    }

    /// Whether `pg_stat_statements` is installed and collecting for this session.
    pub fn statements_on(&self) -> bool { self.db.as_ref().map_or(false, |d| d.statements_active()) }

    pub fn record_statement(&self, text: &str, executing: bool, tag: &str, ms: f64) {
        if let Some(d) = self.db.as_ref() { d.record_statement(text, executing, tag, ms); }
    }

    pub fn note_statement(&mut self, stmt: &Statement, stream: &Arc<TcpStream>, text: &str, mode: Option<&str>) -> Result<(),SqlError> {
        self.note_given(stmt,stream,text,mode,&[])
    }

    /// `note_statement` for one with the parameters `given`.
    pub fn note_given(&mut self, stmt: &Statement, stream: &Arc<TcpStream>, text: &str, mode: Option<&str>, given: &[types::Value]) -> Result<(),SqlError> {
        // Inside a block the command fails with 25001 anyway.
        if let Statement::Routine(text) = stmt {
            if self.saved.is_none() && self.status == b'I' && !self.implicit_block { self.prepare_database(text)?; }
        }
        let ddl = matches!(stmt, Statement::Truncate(..) | Statement::Sequence { .. } | Statement::AlterSequence(..) | Statement::DropSequence(_) | Statement::ViewOwner(..) | Statement::Existing(_) | Statement::Owner(..) | Statement::TypeDdl(..) | Statement::DropType(..) | Statement::View(_) | Statement::AlterView(..) | Statement::Refresh(..)
            | Statement::DropView(..) | Statement::Temporary(..) | Statement::TableAs(..) | Statement::CreateTable(_) | Statement::DropTable(_) | Statement::Alter(..)
            | Statement::CreateIndex(_) | Statement::DropIndex(..) | Statement::Reindex(_) | Statement::Cluster(_) | Statement::CreateSchema(..) | Statement::Extension { .. }
            | Statement::DropSchema(..) | Statement::RenameSchema(..) | Statement::Comment(..) | Statement::Routine(_) | Statement::Call(_))
            || matches!(stmt, Statement::Discard(sql::Discard::All | sql::Discard::Temp)) && self.has_temporary()
            // A catalog write is a change of definitions.
            || matches!(stmt, Statement::Update(s) if engine::sets_convalidated(s))
            // It moves the rows that others have read.
            || matches!(stmt, Statement::Maintenance { vacuum: true, spec, .. }
                if spec.full || spec.options.iter().any(|o| o.name.eq_ignore_ascii_case("full")));
        // The list of sessions keeps only the start of a long statement.
        self.settings.query = if text.len() > 1023 { Some(Arc::from(text)) } else { None };
        let (define,mut client) = self.begin(stream,stmt,text,mode,ddl,given)?;
        if let Some(id) = importing::named(stmt) { self.import(id)?; }
        // Code that changes definitions says so itself. But a serializable
        // transaction isn't tracked while it runs code with the store to itself.
        // What stayed private shows at COMMIT.
        self.ddl |= ddl && !define && (!Engine::turns(stmt) || self.lease.is_some() && self.settings.isolation() == "serializable");
        // COPY needs the only handle of the stream for its transfer, so its
        // lock waits watch a second one.
        if matches!(stmt,Statement::Copy(_)) {
            client.check = if self.leaving { None } else {
                stream.watcher().ok().map(|s| Arc::new(Probe(Watch::Socket(s),self.settings.limits(),self.cancel.clone())) as Arc<dyn locks::Check>)
            };
        }
        self.command = advance(self.command)?;
        let db = self.db.as_mut().ok_or_else(missing)?;
        db.participate(client,false)?;
        db.define_privately(define)?;
        db.command(self.command,self.space.budget.limit())?;
        db.exports_to(&self.shared.exports,(self.version,self.cluster));
        self.refresh = true;
        self.locked |= matches!(stmt, Statement::LockTable(..));
        self.vacuum |= matches!(stmt, Statement::Maintenance { vacuum: true, .. });
        Ok(())
    }

    /// Construct all fallible row and membership changes before the
    /// decision. After force, a failed publication fences further work.
    /// A commit that changed nothing keeps the CSN, so RR cuts stay valid.
    /// Also returns the WAL position covering the batch's counter values.
    fn decide(&mut self, commit: bool, stream:Option<&Arc<TcpStream>>) -> Result<(u64,u64),SqlError> {
        // A transaction that only read has nothing to wait for.
        let waits = commit && self.db.as_ref().map_or(false,|db| db.pending() || db.deferred_events());
        let client = match stream.filter(|_| waits) { Some(s) => Some(self.client(s)), None => None };
        let late = client.clone();
        let serializable = self.settings.isolation() == "serializable";
        if let Some(gid) = self.two_phase.preparing.take().filter(|_| commit) {
            return self.decide_prepare(&gid, stream);
        }
        // COMMIT PREPARED: conflicts were checked when it was prepared.
        let resolving = self.two_phase.resolving.take();
        let mut ssi_staged = resolving.flatten();
        let db = self.db.as_mut().ok_or_else(missing)?;
        // Then the definitions that changed are all the transaction's own.
        let own_only = self.lease.is_none() && !db.deferred_events();
        // It had the database to itself, so nobody was told what it changes.
        let solitary = self.lease.is_none() && db.solitary();
        // The install starts a new writer, which doesn't know the former.
        let revises = own_only && db.revises_definitions();
        if self.lease.is_none() {
            // Temporary definitions are no change for others.
            db.catalog_published();
            self.ddl |= db.shares_definitions() || solitary && db.renewed();
        }
        // It only read. Nothing below concerns it but its conflicts with others.
        if commit && own_only && self.sxid.is_none() && resolving.is_none() && !db.pending()
            && !self.ssi_poisoned.load(Ordering::Relaxed) {
            let covered = db.take_sequence_lsn();
            db.end_batch(true)?;
            return Ok((0,covered));
        }
        let altered = db.altered_tables();
        // It only wrote rows, and nobody but the readers has to hear of it:
        // others may install theirs while it waits for its sync.
        let plain = own_only && !solitary && !self.ddl && !self.vacuum && !self.was_standby && resolving.is_none()
            && altered.is_empty() && !db.signals().pending_actions();
        if commit && plain {
            if let Some(client) = client.clone() {
                if let Some(done) = self.join(client, serializable)? { return Ok(done); }
            }
        }
        let seen = self.floor();
        let db = self.db.as_mut().ok_or_else(missing)?;
        // The private transaction, once it is installed.
        let mut spent = None;
        if commit && self.lease.is_none() && db.pending() {
            if self.ssi_poisoned.load(Ordering::Relaxed) {
                db.end_batch(false)?;
                return Err(store::ssi::rw_conflict());
            }
            let installed = (|| {
                let client = client.ok_or_else(missing)?;
                // A deferred trigger reads what has been committed by now,
                // unless the transaction keeps the snapshot it has.
                if db.deferred_events() && !client.repeatable {
                    let root = self.space.lock();
                    let view = if root.version == self.version { newer(root.image.clone(),seen) } else { None };
                    drop(root);
                    if let Some(view) = view { db.pin(view)?; }
                }
                // Deferred FK checks may need to wait for an uncommitted
                // parent delete. Let that owner enter the installer first.
                if let Err(e) = db.validate_private(client.clone()) {
                    // No published image to check against: exclude the
                    // other private writers and check physically at end.
                    if !db.snapshot_denied() { return Err(e); }
                    client.acquire(Resource::Writers,locks::EXCLUSIVE,locks::WAIT,"writers")?;
                }
                let writes = if !serializable { None }
                    // What a trigger that has yet to fire writes is unknown.
                    else if db.deferred_events() { Some(store::ssi::WriteSet::everything()) }
                    else { Some(db.ssi_write_set(None)) };
                // Nothing is installed yet, so a cancel or disconnect
                // while queued for the installer simply rolls back.
                db.warm();
                let check = || client.check.as_ref().map_or(Ok(()),|c|c.check());
                let mut again = 0u32;
                let root = loop {
                    self.lease = Some(if plain { self.shared.gate.enter(check)? } else { self.shared.enter(check)? });
                    let root = self.space.lock();
                    if root.offline { return Err(offline()); }
                    let (_,view) = root.newest();
                    drop(root);
                    // New files that were made before others committed what
                    // doesn't fit them are made again, which takes a while.
                    // The last time, nobody comes in between.
                    if db.meets(view.as_ref()) || view.is_none() { break self.space.lock(); }
                    again = again.saturating_add(1);
                    if again > 2 {
                        db.warm();
                        db.meets(view.as_ref());
                        break self.space.lock();
                    }
                    self.lease = None;
                    db.warm();
                };
                // A disabled image no longer matters here: replay applies
                // the private changes to the physical store under the lease.
                if self.version < root.breaks { return Err(locks::stale()); }
                let (newest,view) = root.newest();
                let moved = self.version != root.version || self.cluster != root.cluster;
                (self.version,self.cluster) = (root.version,root.cluster);
                drop(root);
                let own = db.own_definitions();
                if let Some(writes) = writes {
                    let id = self.sxid.ok_or_else(missing)?;
                    self.space.locks.ssi.stage_commit_at(id, writes, Some(advance(newest)?)).map_err(|e| { self.sxid = None; e })?;
                    ssi_staged = Some(id);
                }
                self.begin_lsn = self.space.store.position()?;
                spent = db.install(view)?;
                if !moved { return Ok(()); }
                if own { return db.merge_definitions(); }
                db.rebind(&self.space.lock().schema);
                Ok(())
            })();
            if let Err(e) = installed { db.end_batch(false)?; return Err(e); }
        }
        // Before the image is made: what the triggers write belongs in it.
        if commit && self.lease.is_some() && db.deferred_events() {
            let fired = late.ok_or_else(missing).and_then(|client| db.validate_private(client));
            if let Err(e) = fired { db.end_batch(false)?; return Err(e); }
        }
        let covered = db.take_sequence_lsn();
        if self.lease.is_none() {
            if commit {
                if self.ssi_poisoned.load(Ordering::Relaxed) {
                    db.end_batch(false)?;
                    return Err(store::ssi::rw_conflict());
                }
                if let Some(id) = self.sxid.take() {
                    let csn = self.space.lock().csn;
                    if let Err(e) = self.space.locks.ssi.commit_read_only(id, csn) {
                        db.end_batch(false)?;
                        return Err(e);
                    }
                }
            }
            db.end_batch(commit)?;
            return Ok((0,covered));
        }
        let shared = self.shared;
        let space = self.space.clone();
        let wrote_shared = db.wrote_shared();
        // Only cluster-wide rows changed (CREATE ROLE, CREATE DATABASE,
        // GRANT ON DATABASE): this database's writers stay valid too.
        let cluster_only = wrote_shared && !db.wrote_local();
        shared.divide(&space);
        let limit = space.budget.limit();
        // `pg_promote()` in this statement: `first_images` comes after it.
        let promoted = self.was_standby && !shared.node.standby();
        let changed = self.ddl || db.catalog_changed();
        // On a standby nobody changes anything. Its images follow the log.
        let decided = commit && !shared.node.standby() && (changed || self.vacuum || promoted || db.wrote());
        let little = !changed && !wrote_shared && !shared.node.standby();
        let (vacant,due) = {
            let root = space.lock();
            (root.is_vacant(),root.is_due(root.newest_csn().saturating_add(1),&space.budget))
        };
        // It has only to do with rows, and the store is all there is to read
        // them from. Whoever does that knows what isn't on disk yet.
        let rows = vacant && little && !solitary && !self.ddl && !self.vacuum && !self.was_standby && resolving.is_none()
            && db.altered_tables().is_empty() && !db.signals().pending_actions();
        if rows && !decided && !serializable && covered == 0 {
            // Nothing to publish. `finish` waits for what it has read.
            db.end_batch(commit)?;
            return Ok((0,covered));
        }
        let bare = rows && decided && !due && (!serializable || self.sxid.is_some());
        let mut later = bare || plain && decided && little && limit != 0 && !vacant;
        // Any other commit follows only what is published.
        if !later {
            if let Err(e) = shared.drain() { db.end_batch(false)?; return Err(e); }
        }
        let prepared = (|| {
            let version = if commit && changed && !cluster_only { advance(self.version)? } else { self.version };
            let root = space.lock();
            let (base_csn,mut prior) = root.newest();
            let csn = if decided { advance(base_csn)? } else { base_csn };
            // VACUUM retries a disabled image at once; otherwise wait for
            // the backoff and for pinned roots to leave room.
            let making = root.making.is_some();
            let full = !bare && prior.is_none() && !making && !promoted && (changed || self.vacuum || root.is_due(csn,&space.budget));
            let waiting = !root.tail.is_empty();
            drop(root);
            if commit && serializable && ssi_staged.is_none() && resolving.is_none() {
                if self.ssi_poisoned.load(Ordering::Relaxed) {
                    return Err(store::ssi::rw_conflict());
                }
                if !self.ddl {
                    let id = match self.sxid {
                        Some(id) => id,
                        None if decided => {
                            let id = space.locks.ssi.begin(self.settings.pid, base_csn, self.settings.read_only());
                            self.sxid = Some(id);
                            id
                        }
                        None => 0,
                    };
                    if id != 0 {
                        let writes = if decided { db.ssi_write_set(prior.as_ref()) } else { store::ssi::WriteSet::default() };
                        space.locks.ssi.stage_commit(id, writes).map_err(|e| { self.sxid = None; e })?;
                        ssi_staged = Some(id);
                    }
                }
            }
            let attempt = decided && limit != 0 && !shared.node.standby() && (prior.is_some() || full);
            let first = if later && waiting && attempt {
                // Those before it may hold the memory that it lacks.
                let built = db.candidate(prior.as_ref(),&space.budget,csn,version).ok().flatten();
                if built.is_none() {
                    prior = None;
                    shared.drain()?;
                    prior = space.lock().image.clone();
                }
                built
            } else { None };
            let image = if first.is_some() { first } else if attempt {
                image_or_none(db.candidate(prior.as_ref(),&space.budget,csn,version))
            } else { None };
            // The first image is made beside this, and has to hear of it.
            let told = if making && decided { Some(db.take_changes()?) } else { None };
            Ok((version,csn,image,attempt,prior.is_none(),told))
        })();
        let (version,csn,mut image,attempt,fresh,mut told) = match prepared {
            Ok(p) => p,
            Err(e) => { db.end_batch(false)?; return Err(e); }
        };
        later &= bare || image.is_some();
        let xid = if later { db.commit_later() } else if decided { db.installing() } else { 0 };
        db.end_batch(commit)?;
        self.two_phase.resolved = commit && resolving.is_some();
        db.detach_into(&mut self.local);
        self.attached = false;
        if later {
            match space.store.position().and_then(|end| { if let Some(view) = &mut image { view.seal(end)?; } Ok(end) }) {
                Ok(end) => {
                    let ssi = ssi_staged.take();
                    if ssi.is_some() { self.sxid = None; }
                    let mut root = space.lock();
                    if attempt { root.attempted(&image,csn,fresh,limit); }
                    if let Some(making) = &mut root.making { making.follow(csn,told.take(),limit / 4); }
                    let pid = self.settings.pid;
                    space.queue(&mut root, Installed { lsn: end, csn, commits: vec![Commit { csn, xid, pid, ssi }], image });
                    drop(root);
                    self.lease = None;
                    // Without an image only who has the lease next may follow at
                    // once. What else waits for a lock wouldn't notice whom it follows.
                    if bare { space.locks.forget(pid,&Resource::Writers); } else { space.locks.end_early(pid); }
                    drop(spent.take());
                    shared.settle(&space,end)?;
                    return Ok((end,covered));
                }
                Err(e) => {
                    eprintln!("rattled: snapshot image disabled: {} {}", e.code, e.message);
                    image = None;
                    shared.drain()?;
                    space.store.running().reveal(xid);
                }
            }
        }
        let end = match shared.node.publish(&shared.store) {
            Ok(end) => end,
            Err(e) => { for s in shared.all() { s.lock().offline = true; } return Err(e); }
        };
        let staged = ssi_staged.take();
        if staged.is_some() { self.sxid = None; }
        if let Some(id) = staged.filter(|_| !decided) { space.locks.ssi.finalize_commit(id, csn); }
        if decided {
            // Durable now: a failure here disables the image, never the commit.
            if let Some(Err(e)) = image.as_mut().map(|view| view.seal(end)) {
                eprintln!("rattled: snapshot image disabled: {} {}", e.code, e.message);
                image = None;
            }
            let schema = if changed {
                let schema = db.schema();
                let effects = Arc::new(schema.effects());
                Some((schema,effects))
            } else { None };
            let mut root = space.lock();
            // Whoever reads its rows from here on must not find it running.
            if xid != 0 { space.store.running().defer(xid,space.oid); }
            root.csn = csn;
            if let Some(making) = &mut root.making { making.follow(csn,told,limit / 4); }
            if attempt { root.attempted(&image,csn,fresh,limit); }
            root.image = image;
            space.locks.publish(root.image.clone());
            if !altered.is_empty() { space.locks.alter(&altered,csn); }
            // Under the same lock as the new CSN: a transaction that begins
            // now either sees this commit or finds it still tracked.
            if let Some(id) = staged { space.locks.ssi.finalize_commit(id, csn); }
            let committed = schema.as_ref().filter(|_| wrote_shared).map(|(schema,_)| (schema.databases(), db.schema()));
            if let Some((schema,effects)) = schema {
                db.catalog_published();
                self.version = version;
                root.version = version;
                if (!own_only || solitary) && !self.statistics { root.breaks = version; }
                // A snapshot that is kept wouldn't notice this.
                if revises { root.revised = version; }
                root.schema = schema;
                root.effects = effects;
                if wrote_shared {
                    match advance(root.cluster) {
                        Ok(cluster) => { root.cluster = cluster; self.cluster = cluster; }
                        Err(e) => { eprintln!("rattled: database {} offline: {}", space.oid, e.message); root.offline = true; }
                    }
                }
            }
            drop(root);
            // Still under the lease: other databases see cluster-wide
            // changes before any later statement runs.
            if let Some((list, committed)) = committed { shared.refresh(space.oid, &committed, &list); }
            space.store.running().reveal(xid);
        }
        self.spent = spent;
        Ok((end,covered))
    }

    /// Commit a few changed rows together with other sessions that do the same
    /// (`group`). None if it has to be done alone, or can be at once.
    fn join(&mut self, client: Client, serializable: bool) -> Result<Option<(u64,u64)>,SqlError> {
        let db = self.db.as_mut().ok_or_else(missing)?;
        // With nobody to wait for, a line only costs time.
        if self.shared.gate.idle() { return Ok(None); }
        if !db.changed_little(crate::group::LITTLE) || db.own_definitions() || self.shared.node.standby()
            || self.ssi_poisoned.load(Ordering::Relaxed) { return Ok(None); }
        if let Err(e) = db.validate_private(client.clone()) {
            if db.snapshot_denied() { return Ok(None); }
            db.end_batch(false)?;
            return Err(e);
        }
        let ssi = if serializable {
            // Without one, the way alone says what is wrong.
            let Some(id) = self.sxid else { return Ok(None); };
            Some((id, db.ssi_write_set(None)))
        } else { None };
        db.warm();
        let db = self.db.take().ok_or_else(missing)?;
        let order = Order { db: Box::new(db), pid: self.settings.pid, version: self.version, cluster: self.cluster, ssi };
        let check = || client.check.as_ref().map_or(Ok(()),|c|c.check());
        let reply = self.shared.together(&self.space, order, check);
        self.db = Some(*reply.db);
        (self.version,self.cluster) = (reply.version,reply.cluster);
        let Some(result) = reply.result else { return Ok(None); };
        if reply.resolved { self.sxid = None; }
        drop(reply.spent);
        let end = result?;
        self.begin_lsn = reply.begin;
        self.two_phase.resolved = false;
        Ok(Some((end,reply.covered)))
    }

    pub fn finish(&mut self, commit: bool, stream:Option<&Arc<TcpStream>>) -> Result<(), SqlError> {
        let Some(saved) = self.saved.take() else { return Ok(()); };
        self.two_phase.exported = self.shared.exports.end(self.settings.pid);
        let prepares = commit && self.two_phase.preparing.is_some();
        self.unregister();
        self.pinned = None;
        self.pinned_effects = None;
        (self.since,self.locked) = (None,false);
        self.portal_pin = None;
        (self.force,self.serial,self.secluded) = (false,false,false);
        self.again = false;
        self.command = 0;
        let signals = self.signals();
        let mut result = if !self.attached { Ok((0,0)) }
        else if self.invalid {
            self.db.as_mut().ok_or_else(missing).and_then(|db| db.end_batch(false)).map(|_| (0,0))
        } else { self.decide(commit,stream) };
        // Counter coverage belongs to this transaction only.
        if let Some(db) = &self.db { db.take_sequence_lsn(); }
        self.invalid = false;
        if let Some(db) = &mut self.db {
            if std::mem::take(&mut self.attached) { db.detach_into(&mut self.local); }
            db.set_cancel(None);
        }
        if !commit || result.is_err() {
            self.settings = saved;
            self.version = 0;
        } else {
            self.settings.commit();
            self.spare = Some(saved);
        }
        self.settings.leave();
        if self.lease.is_some() {
            let mut root = self.space.lock();
            if let Err(e) = &result {
                // A PREPARE that was refused has changed nothing: its
                // transaction is rolled back.
                let refused = prepares && !self.two_phase.begun;
                if !refused && matches!(e.code,"08007"|"58030"|"55000"|"XX001") { root.offline = true; }
            }
        }
        // Only committed work reaches here. The data is visible by now, and
        // a writer still holds the installer lease, so listeners hear
        // commits in order.
        let (channels, raised) = signals.take();
        if let Some(channels) = channels { self.listened = true; self.space.hub.subscribe(self.settings.pid, channels); }
        if !raised.is_empty() {
            // Listeners can't take back what they hear.
            match self.confirm() {
                Ok(()) => self.space.hub.publish(self.settings.pid, &raised),
                Err(e) => result = Err(e),
            }
        }
        self.abort_ssi();
        self.two_phase.preparing = None;
        self.two_phase.resolving = None;
        // `pg_promote()` in this statement: prepared transactions get their
        // locks while writer admission is still ours.
        if self.was_standby && !self.standby() {
            self.shared.first_images();
            if let Err(e) = self.shared.restore_prepared() {
                eprintln!("rattled: prepared transactions not locked: {} {}", e.code, e.message);
                self.space.lock().offline = true;
            }
        }
        self.ddl = false;
        self.vacuum = false;
        self.space.locks.end(self.settings.pid,commit && result.is_ok());
        engine::end_exclusion(self.settings.pid);
        self.lease = None;
        self.spent = None;
        self.refresh = true;
        // The client hears how the transaction ended, so what that rests on has
        // to be on disk. Others needn't wait for the locks meanwhile. A failed
        // commit doesn't say which of the last ones it failed for.
        if commit || stream.is_some() {
            let last = if commit && result.is_err() { self.space.unsettled() } else { None };
            let settled = match last {
                Some(lsn) => self.shared.settle(&self.space,lsn),
                None => self.confirm(),
            };
            if let Err(e) = settled { result = Err(e); }
        }
        self.floor.clear();
        let (end,covered) = result?;
        let mut target = if commit && end > self.begin_lsn { end } else { 0 };
        let canceled = || -> Result<bool,SqlError> { Ok(self.cancel.load(Ordering::Relaxed) || self.settings.expired()?) };
        if commit && covered != 0 && self.shared.node.synchronous() {
            // Counter values handed out in this transaction, cached ones
            // included, are covered by a record a standby may not have
            // yet: a promoted standby must never hand them out again.
            if covered > end {
                // The record lies beyond the last decision boundary.
                // Publish one; the queue for the installer ends on a cancel
                // or timeout like the standby wait, with the same warning.
                let entered = self.shared.enter(|| if canceled()? { Err(wait_canceled()) } else { Ok(()) });
                let lease = match entered {
                    Ok(lease) => lease,
                    Err(e) if e.code == WAIT_CANCELED => {
                        self.cancel.store(false, Ordering::Relaxed);
                        self.canceled_wait = true;
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                };
                let published = self.shared.node.publish(&self.shared.store);
                drop(lease);
                if published.is_err() { for s in self.shared.all() { s.lock().offline = true; } }
                target = target.max(published?);
            }
            target = target.max(covered);
        }
        if target != 0 && !self.shared.node.wait(target, canceled)? {
            self.cancel.store(false, Ordering::Relaxed);
            self.canceled_wait = true;
        }
        Ok(())
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.finish(false,None) { eprintln!("rattled: disconnect rollback: {}", e.message); }
        // Session locks and channels end with the session.
        self.space.hub.remove(self.settings.pid);
        self.space.locks.unlock_all(self.settings.pid);
    }
}

/// Whether readers can go on while `stmt`'s transaction is open. They keep
/// using the committed definitions, so this is where PostgreSQL locks no
/// existing relation against reads. A routine may do more than that, but
/// readers run on snapshots and never see it half done.
fn beside_readers(stmt: &Statement) -> bool {
    match stmt {
        Statement::CreateTable(_) | Statement::Temporary(..) | Statement::TableAs(..) | Statement::CreateIndex(_) |
        Statement::CreateSchema(..) | Statement::Comment(..) | Statement::Call(_) |
        Statement::Sequence { alter: false, .. } | Statement::Extension { create: true, .. } | Statement::Extension { alter: true, .. } => true,
        Statement::View(v) => !v.replace,
        Statement::Routine(src) => !matches!(sql::rule_command(src),
            Ok(Some(sql::RuleCommand::Create(_) | sql::RuleCommand::Drop { .. } | sql::RuleCommand::Rename { .. }))),
        _ => false,
    }
}

/// How often `admit` starts anew before it keeps its place.
const PATIENCE: u32 = 3;

/// Wait for a place among the writers. A session that holds one may go on
/// to change definitions, which waits for everyone who has a lock on them. So
/// whoever waits here gives up its own, of mode `held`, and takes it again
/// afterwards. A transaction that keeps its snapshot can't: its definitions
/// must stay.
///
/// Where both are always busy, one that gives up a place whenever the other
/// is taken might never have both. After a few rounds it keeps the place, and
/// only gives it up again if that would be a deadlock.
fn admit(client: &Client, mode: u8, held: Option<u8>) -> Result<(),SqlError> {
    if client.repeatable {
        client.acquire(Resource::Writers,mode,locks::WAIT,"writers")?;
        return Ok(());
    }
    let mut rounds = 0u32;
    loop {
        if client.acquire(Resource::Writers,mode,locks::SKIP,"writers")? { return Ok(()); }
        client.manager.forget(client.pid,&Resource::Schema);
        let mark = client.manager.mark(client.pid);
        client.acquire(Resource::Writers,mode,locks::WAIT,"writers")?;
        let Some(held) = held else { return Ok(()); };
        if client.acquire(Resource::Schema,held,locks::SKIP,"schema")? { return Ok(()); }
        rounds = rounds.saturating_add(1);
        if rounds >= PATIENCE {
            match client.acquire(Resource::Schema,held,locks::WAIT,"schema") {
                Ok(_) => return Ok(()),
                Err(e) if e.code == "40P01" => {}
                Err(e) => return Err(e),
            }
        }
        client.manager.rewind(client.pid,mark);
        client.acquire(Resource::Schema,held,locks::WAIT,"schema")?;
    }
}

/// The newer of the published image and one that its transaction has seen.
/// Where that is newer, definitions are the same in both: a commit that
/// changes them has everything before it published.
fn newer(published: Option<SnapshotGuard>, seen: Option<SnapshotGuard>) -> Option<SnapshotGuard> {
    match (published,seen) {
        (Some(a),Some(b)) => Some(if b.changes().csn > a.changes().csn { b } else { a }),
        (published,_) => published,
    }
}

fn missing() -> SqlError { SqlError::new("XX000", "missing session engine".to_string()) }

/// Internal marker: a canceled queue for the installer before a standby
/// wait. Never reaches the client; it becomes the canceled-wait warning.
const WAIT_CANCELED: &str = "57014";

fn wait_canceled() -> SqlError { SqlError::new(WAIT_CANCELED, "canceling wait for synchronous replication".to_string()) }

pub(super) fn offline() -> SqlError { SqlError::new("55000","store requires recovery".to_string()) }
