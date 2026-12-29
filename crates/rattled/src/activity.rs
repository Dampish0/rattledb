//! One entry per authenticated backend. Never hold a registry lock
//! over a socket operation, engine admission or a termination wait.
use super::*;
use repl::{Activity, Sessions};
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

/// Whether a SELECT keeps out of the way of DDL statements: `monitor` or `advisory`.
/// All of the functions and views that these are about have names with `pg_`.
pub fn aside(text: &str) -> bool {
    text.as_bytes().windows(3).any(|w| matches!(w, [p, g, b'_'] if matches!(p, b'p' | b'P') && matches!(g, b'g' | b'G'))) && (monitor(text) || advisory(text))
}

/// These single-source monitoring queries need only the committed
/// catalog. A procedure holding the DDL barrier must remain cancellable.
/// Keep joins, routines and ordinary data reads on the normal path.
pub fn monitor(text: &str) -> bool {
    use sql::lexer::TokenKind;
    let Ok(tokens) = sql::lexer::tokenize(text) else { return false; };
    let mut monitor = false;
    let mut from = false;
    let mut source = false;
    for token in tokens {
        match token.kind {
            TokenKind::Word { text, .. } => match text.as_str() {
                "pg_cancel_backend" | "pg_terminate_backend" | "pg_reload_conf" => monitor = true,
                "from" if !from => from = true,
                "pg_stat_activity" if from && !source => { monitor = true; source = true; }
                "select" | "pg_catalog" | "where" | "and" | "or" | "is" | "null" | "not" |
                "pid" | "pg_backend_pid" | "query" | "backend_xid" | "state" | "state_change" |
                "application_name" | "datname" | "usename" | "backend_type" | "client_addr" | "client_port" |
                "backend_start" | "xact_start" | "query_start" | "wait_event_type" | "wait_event" => {}
                _ => return false,
            },
            TokenKind::Comma if source => return false,
            _ => {}
        }
    }
    monitor && from == source
}

/// A SELECT of nothing but advisory lock calls on constants or their hashes reads no
/// relation, so it skips the schema lock too: a waiter for a lock must not
/// block the DDL of the lock's holder, nor the holder's unlock wait behind
/// a queued DDL statement.
pub fn advisory(text: &str) -> bool {
    use sql::lexer::TokenKind;
    let Ok(tokens) = sql::lexer::tokenize(text) else { return false; };
    let mut calls = false;
    let mut alias = false;
    for token in tokens {
        match token.kind {
            TokenKind::Word { .. } if alias => alias = false,
            TokenKind::Word { text, .. } => match text.as_str() {
                "pg_advisory_lock" | "pg_advisory_lock_shared" | "pg_try_advisory_lock"
                | "pg_try_advisory_lock_shared" | "pg_advisory_unlock" | "pg_advisory_unlock_shared"
                | "pg_advisory_unlock_all" | "pg_advisory_xact_lock" | "pg_advisory_xact_lock_shared"
                | "pg_try_advisory_xact_lock" | "pg_try_advisory_xact_lock_shared" => calls = true,
                "as" => alias = true,
                "select" | "pg_catalog" | "cast" | "bigint" | "int" | "integer" | "int4" | "int8" => {}
                "hashtext" | "hashtextextended" | "text" => {}
                _ => return false,
            },
            _ => {}
        }
    }
    calls
}

struct Backend {
    /// Without `state` and the wait for the client, which `list` fills in.
    row: Activity,
    state: &'static str,
    /// Waiting for the client's next message.
    reading: bool,
    admin: bool,
    secret: u32,
    cancel: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    socket: std::net::TcpStream,
    /// When the session last ran `row.query` again, if that was later than what
    /// `row` says. Then it needs neither the lock nor the entry.
    pulse: Arc<AtomicU64>,
}

impl Backend {
    fn shown(&self) -> Activity {
        let mut row = self.row.clone();
        let pulse = self.pulse.load(Ordering::Relaxed);
        if pulse != 0 { (row.changed, row.query_start) = (pulse, pulse); }
        row.state = self.state.to_string();
        if self.reading { row.wait = Some(("Client".to_string(), "ClientRead".to_string())); }
        row
    }
}

/// Every statement writes its session's entry, so the entries are divided over
/// this many mutexes.
const PARTS: usize = 64;

#[derive(Default)]
struct Part {
    live: Mutex<BTreeMap<u32, Backend>>,
    /// Two sessions on different processors don't share a cache line, nor
    /// two lines next to each other, which processors fetch together.
    _apart: [u64; 13],
}

pub struct Registry {
    /// Who does reads by key for many sessions.
    pub rounds: protocol::Rounds,
    parts: Vec<Part>,
    /// Held while a session is let in, so that the limits are exact.
    door: Mutex<()>,
    /// The server is stopping: nobody is let in any more.
    closing: AtomicBool,
    /// Each database's lock table, for pg_locks.
    tables: Mutex<Vec<(u32, std::sync::Weak<store::locks::Manager>)>>,
    /// The files that pg_reload_conf() loads again.
    config: std::sync::OnceLock<Arc<config::Config>>,
}

impl Default for Registry {
    fn default() -> Registry {
        Registry { rounds: Default::default(), parts: (0..PARTS).map(|_| Part::default()).collect(), door: Mutex::default(), closing: AtomicBool::new(false), tables: Mutex::default(),
            config: std::sync::OnceLock::new() }
    }
}

fn now() -> u64 { engine::micros().unwrap_or(0).max(0) as u64 }

impl Registry {
    /// The entries that `pid`'s is among.
    fn live(&self, pid: u32) -> Option<std::sync::MutexGuard<'_, BTreeMap<u32, Backend>>> {
        self.parts.get(pid as usize % PARTS).map(|p| p.live.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Change the entry of `pid` if it has one.
    fn entry(&self, pid: u32, f: impl FnOnce(&mut Backend)) {
        if let Some(mut live) = self.live(pid) { if let Some(b) = live.get_mut(&pid) { f(b); } }
    }

    /// How many entries satisfy `f`.
    fn number(&self, f: impl Fn(&Backend) -> bool) -> usize {
        let mut n = 0usize;
        for part in &self.parts {
            n = n.saturating_add(part.live.lock().unwrap_or_else(|e| e.into_inner()).values().filter(|b| f(b)).count());
        }
        n
    }

    /// Said once, before the first session.
    pub fn configure(&self, config: &Arc<config::Config>) { let _ = self.config.set(Arc::clone(config)); }

    /// Refuse a session over its role's or database's connection limit
    /// (superusers are exempt), naming which limit was reached.
    pub fn register(&self, mut row: Activity, role: &engine::Admission, database_limit: i32, secret: u32,
        cancel: Arc<AtomicBool>, stopped: Arc<AtomicBool>, socket: std::net::TcpStream) -> Result<(), &'static str> {
        let _door = self.door.lock().unwrap_or_else(|e| e.into_inner());
        if self.closing.load(Ordering::Acquire) { return Err("closing"); }
        let client = row.backend == "client backend";
        if self.registered(row.pid) || (!role.admin && role.limit >= 0 && client
            && self.number(|b| b.row.role == role.oid && b.row.backend == "client backend") >= role.limit as usize) {
            return Err("role");
        }
        if !role.admin && database_limit >= 0 && row.datid != 0
            && self.number(|b| b.row.datid == row.datid) >= database_limit as usize {
            return Err("database");
        }
        row.role = role.oid;
        row.start = now();
        row.changed = row.start;
        let mut live = self.live(row.pid).ok_or("role")?;
        live.insert(row.pid, Backend { row, state: "idle", reading: true, secret, admin: role.admin, cancel, stopped, socket, pulse: Arc::default() });
        Ok(())
    }

    fn registered(&self, pid: u32) -> bool { self.live(pid).map_or(false, |live| live.contains_key(&pid)) }

    pub fn remove(&self, pid: u32) { if let Some(mut live) = self.live(pid) { live.remove(&pid); } }

    /// End all sessions of clients, as pg_terminate_backend() does, let nobody
    /// in any more, and wait until they are gone, but not longer than `most`.
    /// Standbys stay connected: they still get the end of the log.
    pub fn dismiss(&self, most: Duration) {
        {
            let _door = self.door.lock().unwrap_or_else(|e| e.into_inner());
            self.closing.store(true, Ordering::Release);
        }
        let mut pids = Vec::new();
        for part in &self.parts {
            for (pid, b) in part.live.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                if b.row.backend != "client backend" { continue; }
                // All know it before the first ends: what one gives up mustn't
                // let another go on that is about to end as well.
                b.stopped.store(true, Ordering::Release);
                b.cancel.store(true, Ordering::Relaxed);
                pids.push(*pid);
            }
        }
        for pid in pids {
            if let Err(e) = self.signal(pid, true, 0, &|_, _| true) { eprintln!("rattled: session {} not ended: {}", pid, e.message); }
        }
        let start = Instant::now();
        while self.number(|b| b.row.backend == "client backend") > 0 && start.elapsed() < most {
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn cancel(&self, pid: u32, key: u32) {
        let mut known = false;
        self.entry(pid, |b| if b.secret == key {
            b.cancel.store(true, Ordering::Relaxed);
            known = true;
        });
        if known { self.rouse(pid); }
    }

    /// A session that waits for a lock looks at once whether it has to stop.
    fn rouse(&self, pid: u32) {
        for (_, locks) in self.lock_tables() { locks.rouse(pid); }
    }

    /// The lock manager can report a wait without exposing lock objects.
    pub fn wait(&self, pid: u32, wait: Option<(&str, &str)>) {
        self.entry(pid, |b| {
            b.reading = false;
            b.row.wait = wait.map(|(kind, name)| (kind.to_string(), name.to_string()));
        });
    }

    /// From now on `pid` tells by `pulse` that it ran the same once more.
    pub fn follow(&self, pid: u32, pulse: &Arc<AtomicU64>) { self.entry(pid, |b| b.pulse = pulse.clone()); }

    /// The session ran `text` at `now`, or several statements of which that was
    /// the last. With `ends` it is idle again, as `running` and `idle` say it.
    pub fn looked(&self, pid: u32, text: &str, application: &str, ends: bool, now: i64) {
        self.entry(pid, |b| {
            b.pulse.store(0, Ordering::Relaxed);
            b.state = if ends { "idle" } else { "active" };
            b.reading = ends;
            let r = &mut b.row;
            if text.len() > 1023 { r.query = text.chars().take(1023).collect(); }
            else if r.query != text {
                r.query.clear();
                r.query.push_str(text);
            }
            if r.application != application { r.application = application.to_string(); }
            r.changed = now.max(0) as u64;
            r.query_start = r.changed;
            r.transaction = if ends { 0 } else { r.changed };
            r.xid = None;
            r.wait = None;
        });
    }

    pub fn idle(&self, pid: u32, status: u8, xid: Option<u64>, application: &str) {
        self.entry(pid, |b| {
            b.pulse.store(0, Ordering::Relaxed);
            b.state = match status {
                b'T' => "idle in transaction",
                b'E' => "idle in transaction (aborted)",
                _ => "idle",
            };
            b.reading = true;
            let r = &mut b.row;
            if r.application != application { r.application = application.to_string(); }
            r.xid = xid;
            if status == b'I' { r.transaction = 0; }
            r.changed = now();
            r.wait = None;
        });
    }
}

impl Registry {
    /// List a database's lock table in pg_locks while it is alive.
    pub fn track_locks(&self, database: u32, manager: &Arc<store::locks::Manager>) {
        let mut all = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|(_, m)| m.strong_count() > 0);
        all.push((database, Arc::downgrade(manager)));
    }
}

impl Sessions for Registry {
    fn reload(&self) -> bool { self.config.get().map_or(false, |c| c.reload()) }

    fn loaded(&self) -> Option<i64> { self.config.get().map(|c| c.loaded()) }

    fn access_rules(&self) -> Option<String> { self.config.get().and_then(|c| c.access_rules()) }

    fn list(&self) -> Vec<Activity> {
        let mut all = Vec::new();
        for part in &self.parts {
            all.extend(part.live.lock().unwrap_or_else(|e| e.into_inner()).values().map(Backend::shown));
        }
        all.sort_by_key(|row| row.pid);
        all
    }

    fn lock_tables(&self) -> Vec<(u32, Arc<store::locks::Manager>)> {
        self.tables.lock().unwrap_or_else(|e| e.into_inner()).iter()
            .filter_map(|(d, m)| m.upgrade().map(|m| (*d, m))).collect()
    }

    fn running(&self, pid: u32, text: &str) {
        self.entry(pid, |b| {
            b.pulse.store(0, Ordering::Relaxed);
            b.state = "active";
            b.reading = false;
            let r = &mut b.row;
            if text.len() > 1023 { r.query = text.chars().take(1023).collect(); }
            else if r.query != text {
                // In the memory of the one before it.
                r.query.clear();
                r.query.push_str(text);
            }
            r.changed = now();
            r.query_start = r.changed;
            if r.transaction == 0 && r.backend == "client backend" { r.transaction = r.changed; }
            r.wait = None;
        });
    }

    fn signal(&self, pid: u32, terminate: bool, timeout: u64, allow: &dyn Fn(u32, bool) -> bool)
        -> Result<bool, SqlError> {
        let Some(live) = self.live(pid) else { return Ok(false); };
        let Some(b) = live.get(&pid) else { return Ok(false); };
        if !allow(b.row.role, b.admin) {
            let action = if terminate { "terminate process" } else { "cancel query" };
            return Err(SqlError::new("42501", format!("permission denied to {}", action)));
        }
        if terminate { b.stopped.store(true, Ordering::Release); }
        b.cancel.store(true, Ordering::Relaxed);
        let socket = if terminate {
            Some(b.socket.try_clone().map_err(|_| SqlError::new("58030", "cannot signal backend".to_string()))?)
        } else { None };
        drop(live);
        self.rouse(pid);
        let Some(socket) = socket else { return Ok(true); };
        // Wake an idle reader, retaining the write side for FATAL 57P01.
        let _ = socket.shutdown(std::net::Shutdown::Read);
        if timeout == 0 { return Ok(true); }
        let start = Instant::now();
        while self.registered(pid) {
            if start.elapsed() >= Duration::from_millis(timeout) { return Ok(false); }
            thread::sleep(Duration::from_millis(1));
        }
        Ok(true)
    }
}
