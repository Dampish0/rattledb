//! Physical streaming for rattleDB's single writer. Only publish positions
//! between transactions. The sender does not need the engine reservation.
mod control;
mod transport;
mod sender;
mod ranges;
mod receiver;
mod backup;
mod standard;
mod archive;
mod restore;
pub use archive::Stats;
pub use restore::Recovery;

pub use backup::{basebackup, Snapshot};
pub use control::History;
pub use receiver::follow;
pub use sender::serve;

use control::{invalid, Meta, slot_name};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use tls::Stream as TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use store::{Installed, Range, Store};
use sqlbase::SqlError;
use types::Value;

/// rattled holds its normal reservation only for these operations, never
/// across a network read or write.
pub trait Host: Sync {
    /// Offer standbys what was logged since the last commit, such as
    /// sequence changes, unless a transaction is being installed.
    fn offer(&self) -> Result<(), SqlError>;
    /// The stop position and the last commit timestamp through it.
    fn stop_backup(&self) -> Result<(u64, Option<u64>), SqlError>;
    fn snapshot(&self, pid: u32) -> Result<Snapshot, SqlError>;
    /// Install a range that ends between two transactions. `behind`: the
    /// primary has more.
    fn install(&self, history: &History, range: &mut Range, behind: bool) -> Result<(), SqlError>;
}

fn io(e: std::io::Error) -> SqlError { SqlError::new("08006", format!("replication I/O: {}", e)) }
fn error(msg: &str) -> SqlError { SqlError::new("55000", msg.to_string()) }
fn bad() -> SqlError { SqlError::new("08P01", "invalid replication message".to_string()) }

fn now() -> u64 {
    std::time::UNIX_EPOCH.try_elapsed().map_or(0, |d|
        (d.as_micros() as u64).saturating_sub(946684800000000))
}

pub fn lsn(n: u64) -> String { format!("{:X}/{:X}", n >> 32, n as u32) }

fn parse_lsn(text: &str) -> Result<u64, SqlError> {
    let (a, b) = text.split_once('/').ok_or_else(bad)?;
    let half = |s: &str| {
        if s.len() > 8 || !s.bytes().all(|b| b.is_ascii_hexdigit()) { return Err(bad()); }
        u32::from_str_radix(s, 16).map_err(|_| bad())
    };
    Ok(((half(a)? as u64) << 32) | half(b)? as u64)
}

/// Session ownership stays in the server. Engine callers authorize by
/// immutable login OID against their effective privileges.
#[derive(Clone, Default)]
pub struct Activity {
    pub pid: u32,
    pub role: u32,
    /// Database OID; 0 for a physical walsender.
    pub datid: u32,
    pub database: String,
    pub application: String,
    pub addr: String,
    pub port: u16,
    pub backend: String,
    pub start: u64,
    pub changed: u64,
    pub transaction: u64,
    pub xid: Option<u64>,
    pub query_start: u64,
    pub query: String,
    pub state: String,
    pub wait: Option<(String, String)>,
}

pub trait Sessions: Send + Sync {
    fn list(&self) -> Vec<Activity>;
    /// The live lock table of every database, for pg_locks.
    fn lock_tables(&self) -> Vec<(u32, std::sync::Arc<store::locks::Manager>)>;
    fn signal(&self, pid: u32, terminate: bool, timeout: u64, allow: &dyn Fn(u32, bool) -> bool)
        -> Result<bool, SqlError>;
    fn running(&self, pid: u32, text: &str);
    /// Load the configuration files again, and say whether that worked.
    fn reload(&self) -> bool;
    /// When they were last loaded, in microseconds since 2000.
    fn loaded(&self) -> Option<i64>;
    /// The path of the access rules file, if one is configured.
    fn access_rules(&self) -> Option<String>;
}

#[derive(Clone, Default)]
pub struct Receiver {
    pub start: u64,
    pub timeline: u32,
    pub slot: Option<String>,
    pub host: String,
    pub port: i32,
    pub written: u64,
    pub flushed: u64,
    pub sent: u64,
    pub receipt: u64,
    pub latest: u64,
}

/// One replication slot, for pg_replication_slots.
pub struct Slot {
    pub name: String,
    pub temporary: bool,
    /// The sender that uses it.
    pub active: Option<u32>,
    /// The oldest position it keeps, unless it lost that.
    pub restart: Option<u64>,
    /// Whether it fell too far behind to be used again.
    pub lost: bool,
    /// How many bytes may still be written before that happens.
    pub spare: Option<i64>,
}

pub struct Sender {
    pub pid: u32,
    pub state: String,
    pub sync: String,
    pub sent: String,
    pub write: String,
    pub flush: String,
    pub apply: String,
    pub reply: u64,
}

struct Peer {
    reply: u64,
    application: String,
    addr: String,
    slot: Option<String>,
    sent: u64,
    write: u64,
    flush: u64,
    apply: u64,
    keep: u64,
    /// When its slot was saved last.
    saved: Instant,
}

/// Up to where the standby on this slot has the log. The slot itself says what
/// was saved of that, and only log before it may go.
fn confirmed(peers: &BTreeMap<u32, Peer>, name: &str, pos: u64) -> u64 {
    peers.values().filter(|p| p.slot.as_deref() == Some(name)).fold(pos, |pos, p| pos.max(p.flush))
}

struct State {
    meta: Meta,
    end: u64,
    pruned: u64,
    archived: u64,
    stats: Stats,
    receiver: Option<Receiver>,
    peers: BTreeMap<u32, Peer>,
    backups: BTreeMap<u32, u64>,
    temporary: BTreeMap<u32, String>,
    transfer: Option<standard::Transfer>,
    serial: u64,
}

pub struct Node {
    dir: String,
    required: usize,
    cap: Option<u64>,
    state: Mutex<State>,
    /// Set once this was found to be no standby. It never becomes one again,
    /// so the statements that ask from then on needn't take the lock.
    primary: AtomicBool,
    /// Set by a promotion, whose thread may not have published the definitions
    /// of a primary yet. See `turned`.
    turning: AtomicBool,
    /// Whether a standby has caught up.
    level: AtomicBool,
    pub sessions: std::sync::Arc<dyn Sessions>,
}

impl Node {
    pub fn open(dir: &str, options: store::Options, standby: bool, required: usize, cap: Option<u64>, archive: Option<&str>, sessions: std::sync::Arc<dyn Sessions>)
        -> Result<(Node, Store), SqlError> {
        let mut metadata = None;
        let mut promote = false;
        let store = Store::open_managed(dir, options, || {
            let m = Meta::read(dir)?;
            promote = standard::import(dir, &m, standby)?;
            if m.received.is_some() != (standby || promote) {
                return Err(error("standby mode requires a base backup and --standby-of; promote before writable restart"));
            }
            let at = m.received;
            metadata = Some(m);
            Ok(at)
        })?;
        let meta = metadata.ok_or_else(invalid)?;
        meta.write(dir)?;
        let end = store.durable()?;
        let archived = archive::begin(dir, archive, end)?;
        let state = State { meta, end, pruned: 0, archived, stats: Stats::default(), receiver: None,
            peers: BTreeMap::new(), backups: BTreeMap::new(), temporary: BTreeMap::new(), transfer: None, serial: 0 };
        let node = Node { dir: dir.to_string(), required, cap, sessions, state: Mutex::new(state), primary: AtomicBool::new(false), turning: AtomicBool::new(false), level: AtomicBool::new(false) };
        if promote {
            node.promote(&store)?;
            standard::retire(dir)?;
        }
        if !standby { node.publish(&store)?; }
        Ok((node, store))
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, SqlError> {
        self.state.lock().map_err(|_| error("replication lock failed"))
    }

    pub fn archiving(&self) -> Result<bool, SqlError> { Ok(self.lock()?.archived != u64::MAX) }

    pub fn receiver(&self) -> Result<Option<Receiver>, SqlError> { Ok(self.lock()?.receiver.clone()) }

    pub fn senders(&self) -> Result<Vec<Sender>, SqlError> {
        let s = self.lock()?;
        Ok(s.peers.iter().map(|(&pid,p)| Sender {
            pid, state: if p.apply == s.end { "streaming" } else { "catchup" }.to_string(),
            sync: if self.required > 0 { "quorum" } else { "async" }.to_string(),
            sent: lsn(p.sent), write: lsn(p.write), flush: lsn(p.flush), apply: lsn(p.apply), reply: p.reply,
        }).collect())
    }

    pub fn slots(&self) -> Result<Vec<Slot>, SqlError> {
        let s = self.lock()?;
        let mut slots = Vec::new();
        for (name, &pos) in &s.meta.slots {
            let lost = pos == u64::MAX;
            let mut active = None;
            for (&pid, p) in &s.peers {
                if p.slot.as_deref() == Some(name.as_str()) { active = Some(pid); }
            }
            let pos = confirmed(&s.peers, name, pos);
            let left = self.cap.map(|limit| limit.saturating_sub(s.end.saturating_sub(pos)));
            slots.push(Slot { name: name.clone(), temporary: false, active, restart: if lost { None } else { Some(pos) }, lost,
                spare: if lost { None } else { left.and_then(|n| i64::try_from(n).ok()) } });
        }
        for (&pid, name) in &s.temporary {
            slots.push(Slot { name: name.clone(), temporary: true, active: Some(pid),
                restart: s.peers.get(&pid).map(|p| p.flush), lost: false, spare: None });
        }
        Ok(slots)
    }

    /// How far standbys may read the log.
    pub fn offered(&self) -> Result<u64, SqlError> { Ok(self.lock()?.end) }

    /// Whether commits wait for synchronous standbys.
    pub fn synchronous(&self) -> bool { self.required > 0 }

    pub fn standby(&self) -> bool {
        if self.primary.load(Ordering::Acquire) { return false; }
        let standby = self.state.lock().map_or(true, |s| s.meta.received.is_some());
        if !standby { self.primary.store(true, Ordering::Release); }
        standby
    }

    /// Whether this became a primary just now. Asked after `standby` said no.
    pub fn turning(&self) -> bool { self.turning.load(Ordering::Acquire) }

    /// The caller has had the installer lease since `turning`, and whoever
    /// promotes keeps it until the definitions are published.
    pub fn turned(&self) { self.turning.store(false,Ordering::Release); }

    /// The state, but nothing if it is locked and `busy` says that a range is
    /// being installed, which takes long.
    fn unless(&self, busy: bool) -> Result<Option<MutexGuard<'_, State>>, SqlError> {
        if busy { return Ok(self.state.try_lock().ok()); }
        self.lock().map(Some)
    }

    /// Checkpoint pruning and sender registration share this lock. The
    /// checkpoint's own undo/redo horizon remains an independent upper bound.
    pub fn publish(&self, store: &Store) -> Result<u64, SqlError> {
        let end = store.durable()?;
        self.offer(store, self.lock()?, end)?;
        Ok(end)
    }

    /// Let standbys read a commit that ends at `end` and is on disk, while
    /// later ones are still being written.
    pub fn advertise(&self, store: &Store, end: u64) -> Result<(), SqlError> {
        let s = self.lock()?;
        if end <= s.end { return Ok(()); }
        self.offer(store, s, end)
    }

    fn offer(&self, store: &Store, mut s: MutexGuard<'_, State>, end: u64) -> Result<(), SqlError> {
        if s.meta.received.is_some() { return Ok(()); }
        s.end = end;
        let mut keep = end.min(s.archived);
        for peer in s.peers.values() { keep = keep.min(peer.keep); }
        for &start in s.backups.values() { keep = keep.min(start); }
        if let Some(t) = &s.transfer { keep = keep.min(t.start); }
        let mut changed = false;
        let s = &mut *s;
        for (name, pos) in &mut s.meta.slots {
            if self.cap.map_or(false, |limit| end.saturating_sub(confirmed(&s.peers, name, *pos)) > limit) {
                eprintln!("replication slot {} invalidated: max-slot-wal-keep exceeded", name);
                *pos = u64::MAX;
                changed = true;
            }
            keep = keep.min(*pos);
        }
        if changed { s.meta.write(&self.dir)?; }
        if keep / wal::DEFAULT_SEGMENT_SIZE > s.pruned / wal::DEFAULT_SEGMENT_SIZE {
            s.pruned = store.prune(keep)?;
        }
        Ok(())
    }

    /// A connection has ended. Its slot goes on from where it was.
    fn leave(&self, pid: u32) -> Result<(), SqlError> {
        let mut s = self.lock()?;
        s.backups.remove(&pid);
        let Some(peer) = s.peers.remove(&pid) else { return Ok(()) };
        self.save_slot(&mut s, &peer)
    }

    fn save_slot(&self, s: &mut State, peer: &Peer) -> Result<(), SqlError> {
        let Some(pos) = peer.slot.as_ref().and_then(|name| s.meta.slots.get_mut(name)) else { return Ok(()) };
        if peer.flush <= *pos { return Ok(()); }
        *pos = peer.flush;
        s.meta.write(&self.dir)
    }

    /// Give up log that a standby doesn't need since its last restart point,
    /// unless a backup does. A primary does it whenever it publishes.
    pub fn tidy(&self, store: &Store) -> Result<(), SqlError> {
        let s = self.lock()?;
        if s.meta.received.is_none() { return Ok(()); }
        let mut keep = s.transfer.as_ref().map_or(u64::MAX, |t| t.start);
        for &start in s.backups.values() { keep = keep.min(start); }
        store.prune(keep)?;
        Ok(())
    }

    /// Only actual flush reports count. Polling also bounds the time to
    /// notice a CancelRequest or timeout with no sender connected.
    pub fn wait<F>(&self, end: u64, canceled: F) -> Result<bool, SqlError>
    where F: Fn() -> Result<bool, SqlError> {
        if self.required == 0 { return Ok(true); }
        loop {
            if self.lock()?.peers.values().filter(|p| p.flush >= end).count() >= self.required {
                return Ok(true);
            }
            if canceled()? { return Ok(false); }
            std::thread::sleep(Duration::from_micros(250));
        }
    }

    fn slot(&self, name: &str, create: bool) -> Result<u64, SqlError> {
        if !slot_name(name) { return Err(SqlError::new("42602", "invalid replication slot name".to_string())); }
        let mut s = self.lock()?;
        if s.meta.received.is_some() { return Err(error("cannot manage replication slots during recovery")); }
        let mut meta = s.meta.clone();
        if create {
            if meta.slots.len() >= 4096 { return Err(error("too many replication slots")); }
            if s.temporary.values().any(|v| v == name) || meta.slots.insert(name.to_string(), s.end).is_some() {
                return Err(SqlError::new("42710", "replication slot already exists".to_string()));
            }
        } else {
            if s.peers.values().any(|p| p.slot.as_deref() == Some(name)) {
                return Err(error("replication slot is active"));
            }
            if meta.slots.remove(name).is_none() {
                return Err(SqlError::new("42704", "replication slot does not exist".to_string()));
            }
        }
        meta.write(&self.dir)?;
        s.meta = meta;
        Ok(s.end)
    }

    pub fn promote(&self, store: &Store) -> Result<(), SqlError> {
        let mut s = self.lock()?;
        if s.meta.received.is_none() { return Err(error("recovery is not in progress")); }
        if store.position()? != s.end || s.meta.history.forks.len() >= 4096 { return Err(invalid()); }
        let mut meta = s.meta.clone();
        meta.history.forks.push((s.end, control::random()?));
        archive::atomic(&self.dir, &format!("{:08X}.history", meta.history.timeline()),
            meta.history.text(meta.history.timeline())?.as_bytes())?;
        meta.received = None;
        meta.write(&self.dir)?;
        store.promote()?;
        self.turning.store(true,Ordering::Release);
        s.meta = meta;
        eprintln!("promoted to timeline {} at {}", s.meta.history.timeline(), lsn(s.end));
        Ok(())
    }

    /// A killed receiver either discards the suffix or repeats it in full.
    /// The caller has the installer lease, and refreshes the definitions
    /// before it releases readers.
    ///
    /// The lock is free while the log is written and repeated: positions and
    /// the state of the receiver can be read meanwhile.
    pub fn install(&self, store: &Store, history: &History, range: &mut Range, behind: bool) -> Result<Installed, SqlError> {
        let (start, end) = (range.start(), range.end());
        let mut next = history.clone();
        // Do not claim a child timeline until its fork point has arrived.
        next.forks.retain(|(fork, _)| *fork <= end);
        {
            let mut s = self.lock()?;
            if s.meta.received != Some(start) || !history.follows(&s.meta.history, start) ||
                store.position()? != start || end < start { return Err(error("stale replication stream")); }
            if start == end {
                if next != s.meta.history {
                    let mut meta = s.meta.clone();
                    meta.history = next;
                    meta.write(&self.dir)?;
                    s.meta = meta;
                }
                return Ok(Installed { defined: false });
            }
        }
        let decided = range.summary().decided;
        let installed = store.install(range, behind, &|| {
            let mut s = self.lock()?;
            let mut meta = s.meta.clone();
            meta.history = next.clone();
            if decided { meta.timestamp = now(); }
            meta.received = Some(end);
            meta.write(&self.dir)?;
            s.meta = meta;
            Ok(())
        })?;
        Ok(installed)
    }

    /// Readers find all that this standby has repeated. The caller has the
    /// installer lease.
    pub fn shown(&self, store: &Store) -> Result<(), SqlError> {
        let end = store.position()?;
        let mut s = self.lock()?;
        if s.meta.received == Some(end) { s.end = end; }
        Ok(())
    }

    /// Whether this standby has, or had not long ago, all that the primary has.
    pub fn level(&self) -> bool { self.level.load(Ordering::Acquire) }

    pub fn function(&self, store: &Store, admin: bool, name: &str, args: &[Value]) -> Result<Value, SqlError> {
        match name {
            "pg_switch_wal" | "pg_create_restore_point" | "pg_promote" | "pg_create_physical_replication_slot" | "pg_drop_replication_slot" if !admin =>
                return Err(SqlError::new("42501", "must be superuser to manage replication".to_string())),
            "pg_switch_wal" => return Ok(Value::Lsn(store.mark_wal(None)?)),
            "pg_create_restore_point" => {
                let Some(Value::Text(name)) = args.first() else { return Ok(Value::Null); };
                return Ok(Value::Lsn(store.mark_wal(Some(name))?));
            }
            "pg_promote" => { self.promote(store)?; return Ok(Value::Bool(true)); }
            "pg_create_physical_replication_slot" | "pg_drop_replication_slot" => {
                let slot = match args.first() { Some(Value::Text(s)) => s, _ => return Ok(Value::Null) };
                let pos = self.slot(slot, name == "pg_create_physical_replication_slot")?;
                return Ok(Value::Lsn(pos));
            }
            _ => {}
        }
        let s = self.lock()?;
        let standby = s.meta.received.is_some();
        match name {
            "pg_is_in_recovery" => Ok(Value::Bool(standby)),
            "pg_current_wal_lsn" | "pg_current_wal_insert_lsn" | "pg_current_wal_flush_lsn" | "pg_walfile_name" if standby =>
                Err(error("recovery is in progress")
                    .with_hint(String::from("WAL control functions cannot be executed during recovery."))),
            // A record is on disk before its commit answers, so the three agree.
            "pg_current_wal_lsn" | "pg_current_wal_insert_lsn" | "pg_current_wal_flush_lsn" => Ok(Value::Lsn(store.position()?)),
            "pg_walfile_name" => Ok(match args.first() {
                Some(Value::Lsn(at)) => Value::Text(standard::filename(s.meta.history.timeline(), *at)),
                _ => Value::Null,
            }),
            "pg_last_wal_receive_lsn" => Ok(s.meta.received.map_or(Value::Null, Value::Lsn)),
            // What is received may still have to be repeated.
            "pg_last_wal_replay_lsn" => Ok(if standby { Value::Lsn(s.end) } else { Value::Null }),
            "pg_last_xact_replay_timestamp" if s.meta.timestamp != 0 =>
                types::Temporal::recv(types::TimeKind::Timestamptz, &s.meta.timestamp.to_be_bytes()).map(Value::Temporal),
            "pg_last_xact_replay_timestamp" => Ok(Value::Null),
            "rattledb_replication_status" => {
                let mut out = String::new();
                for p in s.peers.values() {
                    out.push_str(&format!("{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                        p.application, p.addr, if p.apply == s.end { "streaming" } else { "catchup" },
                        lsn(p.sent), lsn(p.write), lsn(p.flush), lsn(p.apply),
                        if self.required > 0 { "quorum" } else { "async" }));
                }
                Ok(Value::Text(out))
            }
            "nextval" | "setval" if standby => Err(SqlError::new("25006",
                format!("cannot execute {}() in a read-only transaction", name))),
            _ => Err(SqlError::new("42883", format!("function {} does not exist", name))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions() {
        for n in [0, 1, 0xffff_ffff, u64::MAX] { assert!(parse_lsn(&lsn(n)).ok() == Some(n)); }
        for bad in ["0", "/1", "3/-1", "F/100000000", "0/0/0"] { assert!(parse_lsn(bad).is_err()); }
    }

    #[test]
    fn history_prefix() {
        let old = History { id: 8, forks: vec![(12, 3)] };
        let new = History { id: 8, forks: vec![(12, 3), (40, 4)] };
        assert!(new.follows(&old, 40));
        assert!(!new.follows(&old, 41));
        assert!(!old.follows(&new, 12));
        assert!(!new.follows(&History { id: 8, forks: vec![(12, 7)] }, 12));
        assert!(new.text(3).and_then(|s| History::parse(8, &s)).ok() == Some(new));
    }
}
