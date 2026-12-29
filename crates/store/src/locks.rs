//! Transaction locks. A waiter has one outstanding request. Rebuild
//! edges while holding the queue mutex so cancellations, conversions
//! and new blockers cannot leave a stale cycle.
use super::*;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

mod light;
use light::{heavy,light,Light};
mod single;
use single::{single,Single,Taken};
mod spans;
pub use spans::Claim;
pub(crate) use spans::Scope;
use spans::{Span,Spans};

#[derive(Clone,PartialEq,Eq,PartialOrd,Ord)]
pub enum Resource {
    Schema,
    Writers,
    Table(u32),
    /// A name in a schema that an open transaction defines.
    Name(u32,String),
    Row(u32,u64,u64),
    /// The bytes are shared: a load locks a key for each of its rows.
    Key(u32,Arc<Vec<u8>>),
    /// An advisory lock as pg_locks shows it: classid, objid and objsubid
    /// (1 for one bigint key, 2 for two int keys).
    Advisory(u32,u32,u8),
}

/// The most advisory locks one session may hold in each scope, so that a
/// client can't grow the lock table without bound.
pub const MAX_ADVISORY: usize = 100_000;

// Table modes in PostgreSQL lock number order (zero based). Row modes
// use the same four conflict sets as these particular table modes.
pub const ACCESS: u8 = 0;
pub const ROW_SHARE: u8 = 1;
pub const ROW_EXCLUSIVE: u8 = 2;
/// Keeps out another change of the table, but no reader or writer.
pub const MAINTAIN: u8 = 3;
/// Definition changes that readers can run beside.
pub const DEFINE: u8 = 5;
/// PostgreSQL's EXCLUSIVE: others can still read the table.
pub const READABLE: u8 = 6;
pub const EXCLUSIVE: u8 = 7;
pub const KEY_SHARE: u8 = 1;
pub const SHARE: u8 = 4;
pub const NO_KEY: u8 = 5;
pub const UPDATE: u8 = 6;
pub const SI_READ: u8 = 8;

fn conflicts(a:u8,b:u8) -> bool {
    match (a.min(b),a.max(b)) {
        (0,x) => x >= 7,
        (1,x) => x >= 6,
        (2,x) => x >= 4,
        (3,_) => true,
        (4,x) => x >= 5,
        _ => true,
    }
}

/// Holding `held` already excludes everyone a `wanted` grant would.
/// Row strengths are totally ordered, so a stronger tuple lock covers a
/// weaker request; a weaker one must be converted (upgraded).
fn covers(held:u8,wanted:u8) -> bool {
    (0..8u8).all(|x| !conflicts(wanted,x) || conflicts(held,x))
}

pub fn name(mode:u8) -> &'static str {
    match mode {
        0 => "AccessShareLock", 1 => "RowShareLock", 2 => "RowExclusiveLock",
        3 => "ShareUpdateExclusiveLock", 4 => "ShareLock", 5 => "ShareRowExclusiveLock",
        6 => "ExclusiveLock", 8 => "SIReadLock", _ => "AccessExclusiveLock",
    }
}

pub const WAIT:u8 = 0;
pub const NOWAIT:u8 = 1;
pub const SKIP:u8 = 2;

/// Lock owners from here up stand in for prepared transactions, which no
/// session owns. Backends' process IDs stay below.
pub const STAND_IN: u32 = 3_000_000_000;
pub const STAND_IN_SPAN: u32 = 1_000_000_000;

/// Whether a lock owner is a prepared transaction.
pub fn stands_in(owner: u32) -> bool { owner >= STAND_IN }

/// A row lock of a prepared transaction by the row's address, so that it can
/// be taken again when the published image gives the row a new identity.
#[derive(Clone)]
pub struct Pinned {
    pub rel: u32,
    pub tid: Tid,
    pub key: Option<(u32,Vec<u8>)>,
    pub mode: u8,
}

pub trait Check: Send + Sync {
    fn check(&self) -> Result<(),SqlError>;

    /// How long it will be until `check` fails by itself, if that is known.
    fn left(&self) -> Option<Duration> { None }
}

/// How long a waiter sleeps at most before it looks whether its client is
/// still there. A grant, a cancel request and the end of a time limit wake it
/// in time, so with many waiters this should be rare.
const LOOK: Duration = Duration::from_millis(100);

/// The same for who looks for a deadlock each time: whoever has waited for
/// longer than deadlock_timeout, and at first who wants the store to itself.
/// A cycle that others close is found here sooner than by them, who have only
/// begun to wait.
const LOOK_SOON: Duration = Duration::from_millis(10);

/// How long "at first" is.
const SOON: Duration = Duration::from_millis(50);

#[derive(Default)]
struct Queue {
    held: Vec<(u32,u8)>,
    line: Vec<(u32,u8)>,
}

impl Queue {
    fn blockers(&self,pid:u32,mode:u8) -> Vec<u32> {
        let mut out = Vec::new();
        for &(owner,m) in &self.held {
            if owner != pid && conflicts(m,mode) { out.push(owner); }
        }
        for &(owner,m) in &self.line {
            if owner == pid { break; }
            // Don't queue a conversion behind someone blocked by us.
            if conflicts(m,mode) && !self.held.iter().any(|&(p,h)| p==pid && conflicts(h,m)) {
                out.push(owner);
            }
        }
        out
    }
}

/// Session-level advisory locks with the number of times each was taken.
pub type SessionHolds = BTreeMap<(Resource,u8),u64>;

#[derive(Default)]
struct State {
    /// The locks of all sessions, but for light ones that nobody opposes, and
    /// those on rows and keys that nobody else wants.
    queues: BTreeMap<Resource,Queue>,
    /// The transaction's grants with their places, but for those two kinds.
    history: BTreeMap<u32,Vec<(Resource,u8,usize)>>,
    /// Advisory locks held until released, with how often each was taken.
    /// A grant stays in `held` while this or `history` still has it.
    session: BTreeMap<u32,SessionHolds>,
    /// The advisory grants in `history`, so finding one doesn't scan it.
    xact: BTreeMap<u32,BTreeSet<(Resource,u8)>>,
    waiting: BTreeMap<u32,(Resource,u8,Arc<Condvar>)>,
    pinned: BTreeMap<u32,Vec<Pinned>>,
    light: Arc<Light>,
    single: Arc<Single>,
    /// Whom to wake once the state is free, if that is left to the caller.
    /// Someone who is woken before that only waits again, for the state, and
    /// so does everybody else for as long as waking them takes.
    later: Option<Vec<Arc<Condvar>>>,
}

impl State {
    /// A cycle of waits through `start`, as (waiter, whom it waits for).
    fn cycle(&self,start:u32) -> Option<Vec<(u32,u32)>> {
        let mut seen = BTreeSet::new();
        let mut from = BTreeMap::new();
        let mut pending = vec![start];
        while let Some(p) = pending.pop() {
            if !seen.insert(p) { continue; }
            let Some((r,m,_)) = self.waiting.get(&p) else { continue };
            let Some(q) = self.queues.get(r) else { continue };
            for other in q.blockers(p,*m) {
                if other == start {
                    let mut path = vec![(p,start)];
                    let mut at = p;
                    while at != start && path.len() <= seen.len() {
                        let Some(&before) = from.get(&at) else { break };
                        path.push((before,at));
                        at = before;
                    }
                    return Some(path);
                }
                if !seen.contains(&other) {
                    from.entry(other).or_insert(p);
                    pending.push(other);
                }
            }
        }
        None
    }

    /// Whether `waiter` waits for `other` only because of the order of the
    /// line: nothing that `other` holds conflicts with the request.
    fn only_queued_behind(&self,waiter:u32,other:u32) -> bool {
        let Some((r,m,_)) = self.waiting.get(&waiter) else { return false };
        let Some(q) = self.queues.get(r) else { return false };
        !q.held.iter().any(|&(p,h)| p == other && conflicts(h,*m))
    }

    /// Move `waiter` in its line to just before `other`.
    fn pass(&mut self,waiter:u32,other:u32) {
        let Some((r,m,bell)) = self.waiting.get(&waiter) else { return };
        let Some(q) = self.queues.get_mut(r) else { return };
        let mode = *m;
        q.line.retain(|&(p,_)| p != waiter);
        let at = q.line.iter().position(|&(p,_)| p == other).unwrap_or(0);
        q.line.insert(at,(waiter,mode));
        if q.blockers(waiter,mode).is_empty() { bell.notify_one(); }
    }

    /// Whether `start` is deadlocked. As PostgreSQL's detector does, a cycle
    /// that exists only because of the order of a line is broken by letting a
    /// waiter on it pass the one ahead. One made of held locks stays.
    fn deadlocked(&mut self,start:u32) -> bool {
        let mut left = self.waiting.len();
        while let Some(path) = self.cycle(start) {
            if left == 0 { return true; }
            left = left.saturating_sub(1);
            let Some(&(waiter,other)) = path.iter().find(|&&(w,o)| self.only_queued_behind(w,o))
                else { return true };
            self.pass(waiter,other);
        }
        false
    }

    /// Record a grant to `pid`, or a further advisory hold of one it has.
    fn hold(&mut self,pid:u32,r:&Resource,mode:u8,session:bool) {
        let noted = light(r,mode);
        if noted && self.light.has_noted(pid,r,mode) { return; }
        let q = self.queues.entry(r.clone()).or_default();
        let new = !q.held.contains(&(pid,mode));
        if new {
            q.held.push((pid,mode));
            if heavy(r,mode) { self.light.oppose(r); }
        }
        if single(r) {
            if new { self.light.rows(pid,vec![r.clone()],mode); }
            return;
        }
        if session {
            let count = self.session.entry(pid).or_default().entry((r.clone(),mode)).or_insert(0);
            *count = count.saturating_add(1);
        } else if noted {
            self.light.granted(pid,r,mode);
        } else if !matches!(r,Resource::Advisory(..)) || self.xact.entry(pid).or_default().insert((r.clone(),mode)) {
            let at = self.light.counted(pid,1);
            self.history.entry(pid).or_default().push((r.clone(),mode,at));
        }
    }

    /// Take over the light locks on `r`, which somebody opposes by now, or
    /// what `single` has of it.
    fn gather(&mut self,r:&Resource) {
        let found = if single(r) { self.single.hand(r) } else { self.light.hand(r) };
        if found.is_empty() { return; }
        let q = self.queues.entry(r.clone()).or_default();
        for grant in found { if !q.held.contains(&grant) { q.held.push(grant); } }
    }

    /// Release the grants of `pid` from the `mark`th on.
    fn back(&mut self,pid:u32,mark:usize) {
        let Some(mut log) = self.history.remove(&pid) else { return };
        while log.last().map_or(false,|entry| entry.2 >= mark) {
            if let Some((r,m,_)) = log.pop() { self.release(&r,pid,m); }
        }
        if !log.is_empty() { self.history.insert(pid,log); }
    }

    /// Release those of these light locks that are in the queues.
    fn release_noted(&mut self,pid:u32,gone:&[light::Noted]) {
        for n in gone { if n.moved { self.remove(&n.resource,pid,Some(n.mode)); } }
    }

    /// Release these locks on rows and keys, which are in the queues.
    fn release_rows(&mut self,pid:u32,gone:&[light::RowGrant]) {
        for (r,mode,_) in gone { self.remove(r,pid,Some(*mode)); }
    }

    /// Give up one transaction grant, unless the session holds it too.
    fn release(&mut self,r:&Resource,pid:u32,mode:u8) {
        if matches!(r,Resource::Advisory(..)) {
            if let Some(set) = self.xact.get_mut(&pid) {
                set.remove(&(r.clone(),mode));
                if set.is_empty() { self.xact.remove(&pid); }
            }
            if self.session.get(&pid).map_or(false,|held| held.contains_key(&(r.clone(),mode))) { return; }
        }
        self.remove(r,pid,Some(mode));
    }

    /// Give up a session hold that `session` no longer lists.
    fn drop_session(&mut self,r:&Resource,pid:u32,mode:u8) {
        if !self.xact.get(&pid).map_or(false,|set| set.contains(&(r.clone(),mode))) {
            self.remove(r,pid,Some(mode));
        }
    }

    /// Grant without asking, once: the grant was compatible when it was made.
    fn grant(&mut self,owner:u32,r:&Resource,mode:u8) {
        if self.queues.get(r).map_or(false,|q|q.held.contains(&(owner,mode))) { return; }
        if !heavy(r,mode) {
            if single(r) { self.gather(r); }
            self.hold(owner,r,mode,false);
            return;
        }
        self.light.oppose(r);
        self.gather(r);
        self.hold(owner,r,mode,false);
        self.light.relent(r);
    }

    /// Lock the pinned rows under the identities `image` gives them.
    fn repin(&mut self,image:&SnapshotGuard) {
        let mut grants = Vec::new();
        for (&owner,rows) in &self.pinned {
            for row in rows {
                let id = match &row.key {
                    Some((index,key)) => image.key_tid(*index,key),
                    None => Ok(None),
                }.and_then(|moved|image.row_id(row.rel,moved.unwrap_or(row.tid)));
                match id {
                    Ok(Some(id)) => grants.push((owner,Resource::Row(row.rel,id.generation,id.slot),row.mode)),
                    Ok(None) => {}
                    // The row can't be read back: nobody may write the table.
                    Err(_) => grants.push((owner,Resource::Table(row.rel),EXCLUSIVE)),
                }
            }
        }
        for (owner,r,mode) in grants { self.grant(owner,&r,mode); }
    }

    fn remove(&mut self,r:&Resource,pid:u32,held:Option<u8>) {
        if let Some(q) = self.queues.get_mut(r) {
            match held {
                Some(m) => {
                    let before = q.held.len();
                    q.held.retain(|pair| *pair != (pid,m));
                    if heavy(r,m) && q.held.len() != before { self.light.relent(r); }
                }
                None => q.line.retain(|&(p,_)| p != pid),
            }
            // Wake only newly eligible requests on this resource. A hot
            // tuple must not wake an entire server of unrelated waiters.
            for &(p,m) in &q.line {
                if q.blockers(p,m).is_empty() {
                    let Some((_,_,bell)) = self.waiting.get(&p) else { continue };
                    match &mut self.later {
                        Some(later) => later.push(bell.clone()),
                        None => bell.notify_one(),
                    }
                }
            }
            if q.held.is_empty() && q.line.is_empty() {
                self.queues.remove(r);
                if single(r) { self.single.done(r); }
            }
        }
    }
}

/// How many altered tables are remembered one by one.
const ALTERED: usize = 10_000;

/// The commits that changed a table others could be using. A statement reads
/// definitions before it locks its tables, so it has to look here after that.
#[derive(Default)]
struct Altered {
    tables: BTreeMap<u32,Csn>,
    /// Every table counts as altered at this commit.
    floor: Csn,
}

pub struct Manager {
    state: Mutex<State>,
    light: Arc<Light>,
    single: Arc<Single>,
    /// What whoever gets a lock reads: the newest state, settled or not.
    image: Mutex<Option<SnapshotGuard>>,
    /// The commit up to which everything is on disk and shown to all.
    settled: AtomicU64,
    altered: Mutex<Altered>,
    /// The last commit in `altered`. Most statements need no more than this.
    last_altered: AtomicU64,
    /// Whether any session has ever taken a session-level advisory lock.
    advised: std::sync::atomic::AtomicBool,
    pub ssi: Arc<crate::ssi::Manager>,
    /// The cluster's transactions in progress.
    running: Arc<crate::running::Running>,
}

impl Default for Manager {
    fn default() -> Manager {
        let light: Arc<Light> = Arc::default();
        let single: Arc<Single> = Arc::default();
        Manager {
            state: Mutex::new(State { light: light.clone(), single: single.clone(), ..State::default() }),
            light,
            single,
            image: Mutex::default(),
            settled: AtomicU64::new(0),
            altered: Mutex::default(),
            last_altered: AtomicU64::new(0),
            advised: std::sync::atomic::AtomicBool::new(false),
            ssi: Arc::default(),
            running: Arc::default(),
        }
    }
}

impl Manager {
    pub fn with(running: Arc<crate::running::Running>) -> Manager { Manager { running, ..Manager::default() } }

    fn lock(&self) -> MutexGuard<'_,State> {
        self.state.lock().unwrap_or_else(|e|e.into_inner())
    }

    /// `image` is what whoever gets a lock from now on has to go by. Call this
    /// before the first lock of the commit that made it goes, and in the order
    /// of the commits. It need not be on disk yet (see `Floor`).
    pub fn publish(&self,image:Option<SnapshotGuard>) {
        // Before anyone can see the new identities.
        if let Some(image) = &image {
            let mut state = self.lock();
            if !state.pinned.is_empty() { state.repin(image); }
        }
        let mut newest = self.image.lock().unwrap_or_else(|e|e.into_inner());
        let old = std::mem::replace(&mut *newest,image);
        // What only the old one held is freed after others can go on.
        drop(newest);
        drop(old);
    }

    /// Everything up to commit `csn` is on disk and shown to all. Call this once
    /// every new statement finds it there.
    pub fn settle(&self,csn:Csn) { self.settled.store(csn,Ordering::SeqCst); }

    /// The last commit that every new statement sees.
    pub fn settled(&self) -> Csn { self.settled.load(Ordering::SeqCst) }

    /// Commit `csn` changed these tables. Call this before their locks go.
    pub fn alter(&self,tables:&BTreeSet<u32>,csn:Csn) {
        if tables.is_empty() { return; }
        let mut all = self.altered.lock().unwrap_or_else(|e|e.into_inner());
        self.last_altered.fetch_max(csn,Ordering::SeqCst);
        if all.tables.len().saturating_add(tables.len()) > ALTERED {
            all.tables.clear();
            all.floor = csn;
            return;
        }
        for oid in tables { all.tables.insert(*oid,csn); }
    }

    /// Whether a commit after `csn` changed the table.
    pub fn altered_since(&self,oid:u32,csn:Csn) -> bool {
        if self.last_altered.load(Ordering::SeqCst) <= csn { return false; }
        let all = self.altered.lock().unwrap_or_else(|e|e.into_inner());
        all.floor > csn || all.tables.get(&oid).map_or(false,|at| *at > csn)
    }

    /// The newest image, or None while images are disabled. It need not be
    /// settled: a transaction asks its `Client`, which remembers that.
    pub fn latest(&self) -> Result<Option<SnapshotGuard>,SqlError> {
        Ok(self.image.lock().map_err(|_|offline())?.clone())
    }

    /// Whether another session waits for a table-level lock that `pid` holds,
    /// so work in the background can give way.
    pub fn blocks(&self,pid:u32) -> bool {
        let state = self.lock();
        state.waiting.iter().any(|(who,(r,mode,_))| *who != pid && state.queues.get(r)
            .map_or(false,|q| q.held.iter().any(|&(p,h)| p == pid && conflicts(h,*mode))))
    }

    /// Whom `pid` waits for, as pg_blocking_pids says it. Only the first in
    /// line for a row waits for those that hold it.
    pub fn blocking(&self,pid:u32) -> Vec<u32> {
        let state = self.lock();
        let Some((r,mode,_)) = state.waiting.get(&pid) else { return Vec::new(); };
        let Some(q) = state.queues.get(r) else { return Vec::new(); };
        let mut all = q.blockers(pid,*mode);
        if matches!(r,Resource::Row(..)) {
            let mut ahead = Vec::new();
            for &(owner,_) in &q.line {
                if owner == pid { break; }
                if all.contains(&owner) { ahead.push(owner); }
            }
            if !ahead.is_empty() { all = ahead; }
        }
        all.sort_unstable();
        all.dedup();
        all
    }

    /// How many grants the transaction of `pid` has had, to come back to.
    pub fn mark(&self,pid:u32) -> usize { self.light.count(pid) }

    /// Record `pid`'s transaction ID until `end`.
    pub fn own(&self,pid:u32,xid:u64) {
        self.running.open(xid);
        let old = self.light.own(pid,xid);
        // The statement started over in a new transaction.
        if let Some(old) = old.filter(|old| *old != xid) { self.running.close(old,false); }
    }

    /// The transaction-level grants of `pid`.
    pub fn held(&self,pid:u32) -> Vec<(Resource,u8)> {
        let state = self.lock();
        let mut all = self.light.noted_of(pid);
        for (r,m,at) in state.history.get(&pid).into_iter().flatten() { all.push((*at,(r.clone(),*m))); }
        drop(state);
        all.sort_by_key(|(at,_)| *at);
        all.into_iter().map(|(_,grant)| grant).collect()
    }

    /// Whether `pid` holds an advisory lock on one object both for its
    /// session and for its transaction.
    pub fn doubly_held(&self,pid:u32) -> bool {
        let state = self.lock();
        let (Some(session),Some(xact)) = (state.session.get(&pid),state.xact.get(&pid)) else { return false };
        xact.iter().any(|(r,_)|session.keys().any(|(s,_)|s == r))
    }

    /// Let `pid` read the definitions beside `holder`, if that one does. The
    /// grant doesn't queue behind a change that waits for `holder`.
    pub fn share_schema(&self,holder:u32,pid:u32) {
        let mut state = self.lock();
        // Nobody can get a lock against readers while the queues are locked.
        if self.light.touches(holder,&Resource::Schema)
            || state.queues.get(&Resource::Schema).map_or(false,|q| q.held.iter().any(|h| h.0 == holder)) {
            state.grant(pid,&Resource::Schema,ACCESS);
        }
    }

    /// Give the transaction locks of `pid` to the stand-in `owner`. Its
    /// session locks stay.
    pub fn hand_over(&self,pid:u32,owner:u32) {
        let mut state = self.lock();
        let log = state.history.remove(&pid).unwrap_or_default();
        for (r,m,_) in &log {
            if let Some(q) = state.queues.get_mut(r) {
                for held in &mut q.held { if *held == (pid,*m) { held.0 = owner; } }
            }
        }
        state.history.insert(owner,log);
        let mut held = self.light.leave(pid).unwrap_or_default();
        held.common = true;
        for n in &mut held.noted {
            let q = state.queues.entry(n.resource.clone()).or_default();
            if n.moved { q.held.retain(|grant| *grant != (pid,n.mode)); }
            q.held.push((owner,n.mode));
            n.moved = true;
        }
        for (r,mode,_) in &held.rows {
            if !self.single.rename(pid,owner,r) { continue; }
            if let Some(q) = state.queues.get_mut(r) {
                for grant in &mut q.held { if *grant == (pid,*mode) { grant.0 = owner; } }
            }
        }
        self.light.stand(owner,held);
        if let Some(set) = state.xact.remove(&pid) { state.xact.insert(owner,set); }
    }

    /// The locks of a prepared transaction: `locks` are granted if `owner`
    /// does not hold them yet, and `rows` follow the published image.
    pub fn stand_in(&self,owner:u32,xid:u64,locks:Vec<(Resource,u8)>,rows:Vec<Pinned>) -> Result<(),SqlError> {
        let image = self.latest()?;
        let mut state = self.lock();
        for (r,mode) in locks { state.grant(owner,&r,mode); }
        self.running.open(xid);
        self.light.known(owner);
        self.light.own(owner,xid);
        state.pinned.insert(owner,rows);
        if let Some(image) = image { state.repin(&image); }
        Ok(())
    }

    /// Release everything `pid` holds at the end of its transaction, whose
    /// work has been published if it was committed.
    pub fn end(&self,pid:u32,committed:bool) {
        let Some(held) = self.light.leave(pid) else { return };
        self.release_all(pid,held,committed);
    }

    /// Release what `pid` holds as soon as its commit is in the log and
    /// `publish` has its image, before it is on disk. All of it stays until
    /// `end` if one of the locks keeps out sessions that would not notice whom
    /// they follow: they take a weak mode on a table and read what is settled.
    pub fn end_early(&self,pid:u32) {
        // The lists of its own have no such lock.
        if self.light.is_common(pid) && self.lock().history.get(&pid).map_or(false,|log| log.iter()
            .any(|(r,mode,_)| follows(r,*mode) && !matches!(r,Resource::Advisory(..)) || matches!(r,Resource::Name(..)))) { return; }
        if let Some(held) = self.light.leave(pid) { self.release_all(pid,held,true); }
    }

    /// Everything of `pid`, which has left its own list already: `held`.
    fn release_all(&self,pid:u32,held:light::Held,committed:bool) {
        let rows = self.free(pid,held.rows,&held.spans);
        if held.common || !rows.is_empty() || held.noted.iter().any(|n| n.moved) {
            let mut state = self.lock();
            state.later = Some(Vec::new());
            state.back(pid,0);
            state.release_noted(pid,&held.noted);
            state.release_rows(pid,&rows);
            state.pinned.remove(&pid);
            let bells = state.later.take().unwrap_or_default();
            drop(state);
            for bell in bells { bell.notify_one(); }
        }
        if let Some(xid) = held.xid { self.running.close(xid,committed); }
    }

    /// Release these locks on rows and keys, but for those that are in the
    /// common table, which are returned.
    fn free(&self,pid:u32,mut rows:Vec<light::RowGrant>,spans:&[(Arc<Span>,usize)]) -> Vec<light::RowGrant> {
        rows.retain(|(r,mode,_)| self.single.free(pid,r,*mode));
        for (span,at) in spans { rows.extend(self.single.spans.free(span).into_iter().map(|r| (r,UPDATE,*at))); }
        rows
    }

    /// Have the locks of `pid` on many rows or keys one by one, as `held` lists
    /// them and a stand-in takes them over.
    pub fn unfold(&self,pid:u32) -> Result<(),SqlError> {
        let spans = self.light.spans_of(pid);
        for (span,_) in &spans {
            let all = span.list()?;
            // Whoever wants one meanwhile finds both.
            for r in &all { self.single.unfold(pid,r); }
            self.light.rows(pid,all,UPDATE);
        }
        self.light.unspanned(pid);
        // What the common table has of them is in the list now.
        for (span,_) in &spans { self.single.spans.free(span); }
        Ok(())
    }

    /// Sessions with a transaction ID, as pg_locks reports them.
    pub fn xids(&self) -> Vec<(u32,u64)> { self.light.xids() }

    /// If `pid` waits for a lock, have it look now whether it has to stop.
    pub fn rouse(&self,pid:u32) {
        let bell = self.lock().waiting.get(&pid).map(|(_,_,bell)| bell.clone());
        if let Some(bell) = bell { bell.notify_one(); }
    }

    /// Undo the grants after `mark`.
    pub fn rewind(&self,pid:u32,mark:usize) {
        let Some(mut state) = self.back(pid,mark) else { return };
        state.back(pid,mark);
    }

    /// Undo the listed grants after `mark`. Returns the common table if that
    /// may have others.
    fn back(&self,pid:u32,mark:usize) -> Option<MutexGuard<'_,State>> {
        let gone = self.light.back(pid,mark);
        let rows = self.free(pid,gone.rows,&gone.spans);
        if !gone.common && rows.is_empty() && !gone.noted.iter().any(|n| n.moved) { return None; }
        let mut state = self.lock();
        state.release_noted(pid,&gone.noted);
        state.release_rows(pid,&rows);
        Some(state)
    }

    /// Undo the grants after `mark` except those on names and on tables that
    /// the statement changes. It runs again, and has waited for them.
    pub fn rewind_to_names(&self,pid:u32,mark:usize) {
        let Some(mut state) = self.back(pid,mark) else { return };
        let Some(mut log) = state.history.remove(&pid) else { return };
        let mut names = Vec::new();
        while log.last().map_or(false,|entry| entry.2 >= mark) {
            match log.pop() {
                Some((r,m,_)) if matches!(r,Resource::Name(..)) || m >= MAINTAIN && matches!(r,Resource::Table(_)) => names.push((r,m)),
                Some((r,m,_)) => state.release(&r,pid,m),
                None => break,
            }
        }
        while let Some((r,m)) = names.pop() { log.push((r,m,self.light.counted(pid,1))); }
        if !log.is_empty() { state.history.insert(pid,log); }
    }

    /// Whether `pid` has `r` in exactly this mode.
    pub fn holds(&self,pid:u32,r:&Resource,mode:u8) -> bool {
        if light(r,mode) { return self.light.has_noted(pid,r,mode); }
        if single(r) { if let Some(known) = self.single.has(pid,r,mode) { return known; } }
        self.lock().queues.get(r).map_or(false,|q| q.held.contains(&(pid,mode)))
    }

    /// Give up `pid`'s grants on `r`, which is no row or key, before its
    /// transaction ends.
    pub fn forget(&self,pid:u32,r:&Resource) {
        let gone = self.light.drop_noted(pid,r);
        if !gone.common && !gone.noted.iter().any(|n| n.moved) { return; }
        let mut state = self.lock();
        state.release_noted(pid,&gone.noted);
        let mut modes = Vec::new();
        if let Some(log) = state.history.get_mut(&pid) {
            log.retain(|entry| { if entry.0 == *r { modes.push(entry.1); } entry.0 != *r });
        }
        for mode in modes { state.release(r,pid,mode); }
    }

    /// Release only the advisory locks taken since `mark`: what rolling back
    /// to a savepoint undoes for the writer that keeps its other locks.
    pub fn rewind_advisory(&self,pid:u32,mark:usize) {
        let mut state = self.lock();
        if let Some(mut log) = state.history.remove(&pid) {
            let mut kept = Vec::new();
            while log.last().map_or(false,|entry| entry.2 >= mark) {
                match log.pop() {
                    Some((r,m,_)) if matches!(r,Resource::Advisory(..)) => state.release(&r,pid,m),
                    Some(other) => kept.push(other),
                    None => break,
                }
            }
            while let Some(entry) = kept.pop() { log.push(entry); }
            if !log.is_empty() { state.history.insert(pid,log); }
        }
    }

    /// Undo one session-level advisory hold. False if `pid` had none.
    pub fn unlock(&self,pid:u32,r:&Resource,mode:u8) -> bool {
        let mut state = self.lock();
        let key = (r.clone(),mode);
        let Some(held) = state.session.get_mut(&pid) else { return false };
        let Some(count) = held.get_mut(&key) else { return false };
        *count = count.saturating_sub(1);
        if *count == 0 {
            held.remove(&key);
            if held.is_empty() { state.session.remove(&pid); }
            state.drop_session(r,pid,mode);
        }
        true
    }

    /// Release every session-level advisory lock of `pid`.
    pub fn unlock_all(&self,pid:u32) {
        let mut state = self.lock();
        if let Some(held) = state.session.remove(&pid) {
            for (r,m) in held.keys() { state.drop_session(r,pid,*m); }
        }
    }

    /// The session-level advisory holds of `pid`.
    pub fn session_holds(&self,pid:u32) -> SessionHolds {
        // Every statement of every session asks. One session's own holds
        // change only in its own thread.
        if !self.advised.load(std::sync::atomic::Ordering::Relaxed) { return SessionHolds::new(); }
        self.lock().session.get(&pid).cloned().unwrap_or_default()
    }

    /// Give `pid` the session-level holds back that it had: the statement
    /// that changed them runs again. One that somebody else took meanwhile
    /// stays theirs.
    pub fn restore_holds(&self,pid:u32,saved:&SessionHolds) {
        let mut state = self.lock();
        let now = state.session.get(&pid).cloned().unwrap_or_default();
        if now == *saved { return; }
        let mut kept = SessionHolds::new();
        for ((r,mode),count) in saved {
            let key = (r.clone(),*mode);
            if !now.contains_key(&key) {
                if state.queues.get(r).map_or(false,|q| q.held.iter().any(|(p,_)| *p != pid)) { continue; }
                state.hold(pid,r,*mode,true);
            }
            kept.insert(key,*count);
        }
        let gone: Vec<(Resource,u8)> = now.keys().filter(|k| !kept.contains_key(k)).cloned().collect();
        if kept.is_empty() { state.session.remove(&pid); } else { state.session.insert(pid,kept); }
        for (r,mode) in gone { state.drop_session(&r,pid,mode); }
    }

    pub fn report(&self) -> Vec<(Resource,u32,u8,bool)> {
        let state = self.lock();
        let mut rows = self.light.apart();
        self.single.all(&mut rows);
        for (r,q) in &state.queues {
            for &(pid,m) in &q.held { rows.push((r.clone(),pid,m,true)); }
            for &(pid,m) in &q.line { rows.push((r.clone(),pid,m,false)); }
        }
        rows
    }
}

pub fn stale() -> SqlError {
    SqlError::new("40001","could not serialize access due to concurrent update".to_string())
}

/// Two transactions changed the same catalog entry.
pub fn changed() -> SqlError {
    SqlError::new("XX000","tuple concurrently updated".to_string())
}

pub fn deleted() -> SqlError {
    SqlError::new("40001","could not serialize access due to concurrent delete".to_string())
}

/// The newest state that a transaction has seen by way of a lock although it
/// was not settled: in the log, but maybe not on disk, and not shown to others.
/// Without an image, it is what it has read in the store, as a snapshot without
/// content (`hollow`).
/// Until it is, the transaction must not end with an answer, and its later
/// statements must not read anything older. All clients of a session share one.
#[derive(Default)]
pub struct Floor(Mutex<Option<SnapshotGuard>>);

impl Floor {
    fn lock(&self) -> MutexGuard<'_,Option<SnapshotGuard>> { self.0.lock().unwrap_or_else(|e|e.into_inner()) }

    pub fn state(&self) -> Option<SnapshotGuard> { self.lock().clone() }

    /// The transaction has seen the state `image`.
    pub fn raise(&self,image:&SnapshotGuard) {
        let mut held = self.lock();
        if held.as_ref().map_or(false,|old| old.changes().csn >= image.changes().csn) { return; }
        let old = held.replace(image.clone());
        drop(held);
        drop(old);
    }

    /// The transaction is over, or what it saw is settled.
    pub fn clear(&self) {
        let old = self.lock().take();
        drop(old);
    }
}

/// Whether whoever gets `mode` on `r` may count on seeing what the holders
/// before it did, though nothing it reads for that goes through
/// `Client::latest`: a strong lock on a table, or an advisory lock.
fn follows(r:&Resource,mode:u8) -> bool {
    match r {
        Resource::Advisory(..) => true,
        Resource::Schema | Resource::Writers | Resource::Table(_) => mode > ROW_EXCLUSIVE,
        _ => false,
    }
}

#[derive(Clone)]
pub struct Client {
    pub manager: Arc<Manager>,
    pub floor: Arc<Floor>,
    pub pid: u32,
    pub timeout: u64,
    pub deadlock: u64,
    pub repeatable: bool,
    pub check: Option<Arc<dyn Check>>,
}

impl Client {
    /// The newest image, settled or not. From here on the transaction has seen it.
    pub(crate) fn latest(&self) -> Result<Option<SnapshotGuard>,SqlError> {
        let image = self.manager.latest()?;
        if let Some(image) = &image {
            if image.changes().csn > self.manager.settled() { self.floor.raise(image); }
        }
        Ok(image)
    }

    /// Take a lock until the transaction ends or rolls back past it.
    pub fn acquire(&self,r:Resource,mode:u8,how:u8,table:&str) -> Result<bool,SqlError> {
        self.request(r,mode,how,table,false)
    }

    /// Take these keys or rows from the `from`th on, up to the first that somebody
    /// else has or awaits: its place, or the end.
    pub(crate) fn take_free(&self,keys:&[Resource],from:usize,mode:u8) -> usize {
        let mut n = from;
        let mut taken = Vec::new();
        while let Some(r) = keys.get(n) {
            match self.manager.single.take(self.pid,r,mode) {
                Taken::New => taken.push(r.clone()),
                Taken::Had => {}
                // Somebody else has it, or waits for this one.
                Taken::Common => if !self.manager.lock().queues.get(r).map_or(false,|q| q.held.iter()
                    .any(|&(p,h)| p==self.pid && covers(h,mode))) { break; }
            }
            n = n.saturating_add(1);
        }
        if !taken.is_empty() { self.manager.light.rows(self.pid,taken,mode); }
        n
    }

    /// Take a lock on many rows or keys at once, unless somebody else has or
    /// awaits one of them. It has `had` already, one by one.
    pub(crate) fn claim(&self,scope:Scope,had:BTreeSet<Resource>) -> Claim {
        let (claim,span) = self.manager.single.spans.claim(&self.manager.single,self.pid,scope,had);
        if let Some(span) = span { self.manager.light.spanned(self.pid,span); }
        claim
    }

    /// Take an advisory lock that stays until it is unlocked as often as it
    /// was taken, or the session ends.
    pub fn acquire_session(&self,r:Resource,mode:u8,how:u8,table:&str) -> Result<bool,SqlError> {
        self.request(r,mode,how,table,true)
    }

    fn request(&self,r:Resource,mode:u8,how:u8,table:&str,session:bool) -> Result<bool,SqlError> {
        if session { self.manager.advised.store(true,Ordering::Relaxed); }
        if light(&r,mode) && self.manager.light.take(self.pid,&r,mode) { return Ok(true); }
        if single(&r) {
            match self.manager.single.take(self.pid,&r,mode) {
                Taken::New => { self.manager.light.rows(self.pid,vec![r],mode); return Ok(true); }
                Taken::Had => return Ok(true),
                Taken::Common => {}
            }
        }
        let follows = follows(&r,mode);
        let granted = if heavy(&r,mode) {
            self.manager.light.oppose(&r);
            let result = self.ask(r.clone(),mode,how,table,session);
            self.manager.light.relent(&r);
            result?
        } else { self.ask(r,mode,how,table,session)? };
        // After the grant: the image of a commit comes before its locks go.
        if granted && follows { self.latest()?; }
        Ok(granted)
    }

    /// Request a lock from the common table. `r` is opposed if it has to be.
    fn ask(&self,r:Resource,mode:u8,how:u8,table:&str,session:bool) -> Result<bool,SqlError> {
        let mut state = self.manager.lock();
        if heavy(&r,mode) || single(&r) { state.gather(&r); }
        let advisory = matches!(r,Resource::Advisory(..));
        if advisory {
            let held = if session { state.session.get(&self.pid).map_or(0,BTreeMap::len) }
                else { state.xact.get(&self.pid).map_or(0,BTreeSet::len) };
            if held >= MAX_ADVISORY {
                return Err(SqlError::new("53200","out of shared memory".to_string())
                    .with_hint("You might need to increase \"max_locks_per_transaction\".".to_string()));
            }
        }
        let q = state.queues.entry(r.clone()).or_default();
        // Tuple and key grants are converted in place: an existing grant
        // satisfies an equal or weaker request, and a stronger request is
        // queued as a conversion that keeps the weaker grant meanwhile.
        // Table modes stay separate entries, as pg_locks reports them.
        let tuple = matches!(r,Resource::Row(..)|Resource::Key(..));
        if q.held.iter().any(|&(p,h)| p==self.pid && (h==mode || tuple && covers(h,mode))) {
            if advisory { state.hold(self.pid,&r,mode,session); }
            return Ok(true);
        }
        if q.blockers(self.pid,mode).is_empty() {
            state.hold(self.pid,&r,mode,session);
            return Ok(true);
        }
        if how == SKIP { return Ok(false); }
        if how == NOWAIT {
            let what = if matches!(r,Resource::Row(..)) { "row in relation" } else { "relation" };
            return Err(SqlError::new("55P03",format!("could not obtain lock on {} \"{}\"",what,table)));
        }
        let clock = |_| SqlError::new("58000","clock unavailable".to_string());
        let start = Instant::try_now().map_err(clock)?;
        q.line.push((self.pid,mode));
        let bell = Arc::new(Condvar::new());
        state.waiting.insert(self.pid,(r.clone(),mode,bell.clone()));
        let deadlock = Duration::from_millis(self.deadlock);
        let mut elapsed = Duration::ZERO;
        let mut left = self.check.as_ref().and_then(|c|c.left());
        loop {
            // Until the next thing that could be due.
            let mut rest = if elapsed >= deadlock || r == Resource::Writers && elapsed < SOON { LOOK_SOON } else { LOOK };
            if self.timeout != 0 { rest = rest.min(Duration::from_millis(self.timeout).saturating_sub(elapsed)); }
            if elapsed < deadlock { rest = rest.min(deadlock.saturating_sub(elapsed)); }
            if let Some(left) = left { rest = rest.min(left); }
            // Zero is no time to wait, and what is due shows below.
            let (guard,_) = bell.wait_timeout(state,rest.max(Duration::from_millis(1)))
                .unwrap_or_else(|e|e.into_inner());
            state = guard;
            // Mostly it has been woken because the lock is free.
            if state.queues.get(&r).map_or(false,|q| q.blockers(self.pid,mode).is_empty()) {
                state.waiting.remove(&self.pid);
                state.hold(self.pid,&r,mode,session);
                state.remove(&r,self.pid,None);
                return Ok(true);
            }
            drop(state);
            left = self.check.as_ref().and_then(|c|c.left());
            let check = self.check.as_ref().map_or(Ok(()),|c|c.check())
                .and_then(|_|Instant::try_now().map_err(clock));
            state = self.manager.lock();
            let result = check.and_then(|now| {
                elapsed = now.duration_since(start);
                if self.timeout != 0 && elapsed >= Duration::from_millis(self.timeout) {
                    return Err(SqlError::new("55P03","canceling statement due to lock timeout".to_string()));
                }
                let q = state.queues.get(&r).ok_or_else(corrupt)?;
                let others = q.blockers(self.pid,mode);
                if others.is_empty() { return Ok(true); }
                // Two writers that both need the serialized path can only
                // wait for each other: say so at once.
                let soon = r == Resource::Writers && elapsed < SOON;
                if (soon || elapsed >= deadlock) && state.deadlocked(self.pid) {
                    return Err(SqlError::new("40P01","deadlock detected".to_string()).with_detail(
                        format!("Process {} waits for {} on {} {}; blocked by process {}.",
                            self.pid,name(mode),if advisory {"advisory lock"} else {"relation"},table,
                            others.first().copied().unwrap_or(0))));
                }
                // Passing others in the line may have made this one eligible.
                Ok(state.queues.get(&r).map_or(false,|q| q.blockers(self.pid,mode).is_empty()))
            });
            if matches!(result,Ok(false)) { continue; }
            state.waiting.remove(&self.pid);
            if result.is_ok() { state.hold(self.pid,&r,mode,session); }
            state.remove(&r,self.pid,None);
            return result;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn row_conflicts() {
        for (i,a) in [KEY_SHARE,SHARE,NO_KEY,UPDATE].into_iter().enumerate() {
            for (j,b) in [KEY_SHARE,SHARE,NO_KEY,UPDATE].into_iter().enumerate() {
                assert!(conflicts(a,b) == (i+j >= 3));
            }
        }
    }

    #[test]
    fn tuple_upgrade() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        let r = Resource::Row(12,1,9);
        // A non-key update admits a foreign key probe.
        assert!(matches!(a.acquire(r.clone(),NO_KEY,WAIT,"t"),Ok(true)));
        let mark = m.mark(1);
        assert!(matches!(a.acquire(r.clone(),SHARE,WAIT,"t"),Ok(true)));
        assert!(m.mark(1) == mark);
        let probe = m.mark(2);
        assert!(matches!(b.acquire(r.clone(),KEY_SHARE,SKIP,"t"),Ok(true)));
        // A later delete must convert to UPDATE and wait for the probe.
        assert!(a.acquire(r.clone(),UPDATE,NOWAIT,"t").is_err());
        m.rewind(2,probe);
        assert!(matches!(a.acquire(r.clone(),UPDATE,NOWAIT,"t"),Ok(true)));
        assert!(Some(m.mark(1)) == mark.checked_add(1));
        assert!(matches!(b.acquire(r.clone(),KEY_SHARE,SKIP,"t"),Ok(false)));
        assert!(matches!(a.acquire(r.clone(),NO_KEY,WAIT,"t"),Ok(true)));
        assert!(Some(m.mark(1)) == mark.checked_add(1));
        // Rolling back the conversion restores the weaker grant only.
        m.rewind(1,mark);
        assert!(matches!(b.acquire(r.clone(),KEY_SHARE,SKIP,"t"),Ok(true)));
        assert!(matches!(b.acquire(r,SHARE,SKIP,"t"),Ok(false)));
    }

    #[test]
    fn free_keys_up_to_a_busy_one() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        let keys: Vec<Resource> = (0..5u8).map(|n| Resource::Key(9,Arc::new(vec![n]))).collect();
        assert!(matches!(b.acquire(keys[3].clone(),UPDATE,WAIT,"i"),Ok(true)));
        let mark = m.mark(1);
        assert!(a.take_free(&keys,0,UPDATE) == 3);
        assert!(a.take_free(&keys,4,UPDATE) == 5);
        assert!(matches!(b.acquire(keys[2].clone(),UPDATE,SKIP,"i"),Ok(false)));
        m.end(2,true);
        // Its own are no obstacle.
        assert!(a.take_free(&keys,0,UPDATE) == 5);
        // Going back to the savepoint frees them.
        m.rewind(1,mark);
        assert!(b.take_free(&keys,0,UPDATE) == 5);
    }

    #[test]
    fn locks_that_go_early() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        let row = Resource::Row(12,1,9);
        let strong = [None,Some((Resource::Table(12),MAINTAIN)),Some((Resource::Table(7),EXCLUSIVE)),
            Some((Resource::Schema,EXCLUSIVE)),
            Some((Resource::Schema,ACCESS)),Some((Resource::Advisory(0,7,1),EXCLUSIVE))];
        for (i,extra) in strong.into_iter().enumerate() {
            assert!(matches!(a.acquire(Resource::Table(12),ROW_EXCLUSIVE,WAIT,"t"),Ok(true)));
            assert!(matches!(a.acquire(row.clone(),UPDATE,WAIT,"t"),Ok(true)));
            if let Some((r,mode)) = extra { assert!(matches!(a.acquire(r,mode,WAIT,"t"),Ok(true))); }
            m.end_early(1);
            // Weak ones and an advisory lock hinder nothing.
            let goes = i == 0 || i > 3;
            assert!(matches!(b.acquire(row.clone(),UPDATE,SKIP,"t"),Ok(free) if free == goes));
            assert!(m.held(1).is_empty() == goes);
            m.end(1,true);
            assert!(m.held(1).is_empty());
            assert!(matches!(b.acquire(row.clone(),UPDATE,SKIP,"t"),Ok(true)));
            m.end(2,true);
        }
    }

    #[test]
    fn a_waiter_is_seen_by_the_holder() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:1000,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,timeout:1000,..a.clone() };
        assert!(matches!(a.acquire(Resource::Schema,ACCESS,WAIT,"t"),Ok(true)));
        assert!(!m.blocks(1));
        let waiter = std::thread::Builder::new().spawn(move || b.acquire(Resource::Schema,EXCLUSIVE,WAIT,"t").is_ok());
        let mut seen = false;
        for _ in 0..500 {
            if m.blocks(1) { seen = true; break; }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(seen && !m.blocks(2));
        m.end(1,true);
        assert!(matches!(waiter.map(|w| w.join()),Ok(Ok(true))));
    }

    #[test]
    fn a_cycle_through_the_line_is_reordered() {
        let m = Arc::new(Manager::default());
        let s = Client { manager:m.clone(),pid:1,timeout:4000,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let r = Client { pid:2,..s.clone() };
        let t = Client { pid:3,..s.clone() };
        let advisory = Resource::Advisory(0,7,1);
        assert!(s.acquire(advisory.clone(),EXCLUSIVE,WAIT,"").is_ok());
        assert!(r.acquire(Resource::Writers,ACCESS,WAIT,"t").is_ok());
        let queued = |pid| {
            for _ in 0..500 {
                if !m.blocking(pid).is_empty() { return true; }
                std::thread::sleep(Duration::from_millis(1));
            }
            false
        };
        let first = std::thread::Builder::new().spawn(move || r.acquire(advisory,EXCLUSIVE,WAIT,"").is_ok());
        assert!(queued(2));
        let second = std::thread::Builder::new().spawn(move || t.acquire(Resource::Writers,EXCLUSIVE,WAIT,"t").is_ok());
        assert!(queued(3));
        // Only the line puts the exclusive request between them.
        assert!(matches!(s.acquire(Resource::Writers,ACCESS,WAIT,"t"),Ok(true)));
        m.end(1,true);
        assert!(matches!(first.map(|w| w.join()),Ok(Ok(true))));
        m.end(2,true);
        assert!(matches!(second.map(|w| w.join()),Ok(Ok(true))));
    }

    #[test]
    fn a_cycle_of_held_locks_stays() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:4000,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        assert!(a.acquire(Resource::Table(1),EXCLUSIVE,WAIT,"t").is_ok());
        assert!(b.acquire(Resource::Table(2),EXCLUSIVE,WAIT,"u").is_ok());
        let ending = m.clone();
        let other = std::thread::Builder::new().spawn(move || {
            let got = b.acquire(Resource::Table(1),EXCLUSIVE,WAIT,"t").is_ok();
            ending.end(2,true);
            got
        });
        let got = a.acquire(Resource::Table(2),EXCLUSIVE,WAIT,"u").is_ok();
        m.end(1,true);
        assert!(matches!(other.map(|w| w.join()),Ok(Ok(theirs)) if theirs != got));
    }

    #[test]
    fn advisory_scopes() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        let r = Resource::Advisory(0,1,1);
        let free = |m:&Manager| { let ok = matches!(b.acquire(r.clone(),UPDATE,SKIP,""),Ok(true)); m.end(2,true); ok };
        assert!(matches!(a.acquire_session(r.clone(),UPDATE,WAIT,""),Ok(true)));
        assert!(matches!(a.acquire_session(r.clone(),UPDATE,WAIT,""),Ok(true)));
        assert!(matches!(a.acquire(r.clone(),UPDATE,WAIT,""),Ok(true)));
        // Unlocking the session holds keeps the transaction's.
        assert!(m.unlock(1,&r,UPDATE));
        assert!(m.unlock(1,&r,UPDATE));
        assert!(!m.unlock(1,&r,UPDATE));
        assert!(!free(&m));
        m.end(1,true);
        assert!(free(&m));
        // And the end of a transaction keeps the session's.
        assert!(matches!(a.acquire(r.clone(),UPDATE,WAIT,""),Ok(true)));
        assert!(matches!(a.acquire_session(r.clone(),UPDATE,WAIT,""),Ok(true)));
        m.end(1,true);
        assert!(!free(&m));
        m.unlock_all(1);
        assert!(free(&m));
    }

    #[test]
    fn restored_holds() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        let (r,s,t) = (Resource::Advisory(0,1,1),Resource::Advisory(0,1,2),Resource::Advisory(0,1,3));
        for x in [&r,&s,&s] { assert!(matches!(a.acquire_session(x.clone(),UPDATE,WAIT,""),Ok(true))); }
        let saved = m.session_holds(1);
        assert!(matches!(a.acquire_session(r.clone(),UPDATE,WAIT,""),Ok(true)));
        assert!(matches!(a.acquire_session(t.clone(),UPDATE,WAIT,""),Ok(true)));
        assert!(m.unlock(1,&s,UPDATE));
        assert!(m.unlock(1,&s,UPDATE));
        m.restore_holds(1,&saved);
        assert!(m.session_holds(1) == saved);
        // What it had is taken again, and the rest is free.
        assert!(matches!(b.acquire_session(s.clone(),UPDATE,SKIP,""),Ok(false)));
        assert!(matches!(b.acquire_session(t.clone(),UPDATE,SKIP,""),Ok(true)));
        // A lock that someone took meanwhile is theirs.
        assert!(m.unlock(1,&r,UPDATE));
        assert!(matches!(b.acquire_session(r.clone(),UPDATE,SKIP,""),Ok(true)));
        m.restore_holds(1,&saved);
        assert!(!m.unlock(1,&r,UPDATE));
        assert!(m.unlock(1,&s,UPDATE));
    }

    #[test]
    fn forget_keeps_marks() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        assert!(a.acquire(Resource::Schema,ACCESS,WAIT,"").is_ok());
        assert!(a.acquire(Resource::Table(9),ACCESS,WAIT,"").is_ok());
        let mark = m.mark(1);
        // Readers run beside most definition changes, not beside a DROP.
        assert!(matches!(b.acquire(Resource::Schema,DEFINE,SKIP,""),Ok(true)));
        assert!(matches!(b.acquire(Resource::Schema,EXCLUSIVE,SKIP,""),Ok(false)));
        m.forget(1,&Resource::Schema);
        assert!(m.mark(1) == mark);
        assert!(matches!(b.acquire(Resource::Schema,EXCLUSIVE,SKIP,""),Ok(true)));
        assert!(matches!(b.acquire(Resource::Table(9),EXCLUSIVE,SKIP,""),Ok(false)));
        m.end(1,true);
        assert!(matches!(b.acquire(Resource::Table(9),EXCLUSIVE,SKIP,""),Ok(true)));
    }

    #[test]
    fn light_locks_meet_heavy_ones() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        let c = Client { pid:3,..a.clone() };
        let t = Resource::Table(20000);
        assert!(matches!(a.acquire(t.clone(),ROW_EXCLUSIVE,WAIT,"t"),Ok(true)));
        let mark = m.mark(1);
        assert!(matches!(a.acquire(t.clone(),ACCESS,WAIT,"t"),Ok(true)));
        assert!(m.lock().queues.is_empty() && m.report().len() == 2);
        assert!(m.holds(1,&t,ACCESS) && !m.holds(1,&t,ROW_SHARE) && !m.holds(2,&t,ACCESS));
        // It doesn't conflict with either, and whoever comes next still sees both.
        assert!(matches!(b.acquire(t.clone(),MAINTAIN,SKIP,"t"),Ok(true)));
        assert!(matches!(c.acquire(t.clone(),SHARE,SKIP,"t"),Ok(false)));
        assert!(m.report().len() == 3);
        m.end(2,true);
        // The failed request left nothing behind that keeps others out.
        assert!(matches!(b.acquire(t.clone(),ROW_SHARE,SKIP,"t"),Ok(true)));
        assert!(m.lock().queues.get(&t).map_or(false,|q| q.held.len() == 2));
        m.end(2,true);
        assert!(matches!(c.acquire(t.clone(),EXCLUSIVE,SKIP,"t"),Ok(false)));
        m.rewind(1,mark);
        assert!(m.holds(1,&t,ROW_EXCLUSIVE) && !m.holds(1,&t,ACCESS));
        m.end(1,true);
        assert!(matches!(c.acquire(t.clone(),EXCLUSIVE,SKIP,"t"),Ok(true)));
        assert!(matches!(a.acquire(t.clone(),ACCESS,SKIP,"t"),Ok(false)));
        m.end(3,true);
        assert!(matches!(a.acquire(t.clone(),ACCESS,SKIP,"t"),Ok(true)));
        assert!(m.lock().queues.is_empty());
        // A prepared transaction keeps what its session had.
        m.hand_over(1,STAND_IN);
        assert!(m.held(1).is_empty() && m.held(STAND_IN) == vec![(t.clone(),ACCESS)]);
        assert!(matches!(b.acquire(t.clone(),EXCLUSIVE,SKIP,"t"),Ok(false)));
        m.end(STAND_IN,true);
        assert!(matches!(b.acquire(t,EXCLUSIVE,SKIP,"t"),Ok(true)));
    }

    #[test]
    fn light_locks_under_load() {
        // Readers and one that excludes them: nobody may be inside together.
        let m = Arc::new(Manager::default());
        let inside = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut all = Vec::new();
        for pid in 1..5u32 {
            let c = Client { manager:m.clone(),pid,timeout:0,deadlock:1000,repeatable:false,check:None,floor:Arc::default() };
            let inside = inside.clone();
            all.push(std::thread::Builder::new().spawn(move || {
                let mut good = true;
                for _ in 0..2000 {
                    let (mode,weight) = if pid == 1 { (EXCLUSIVE,1000) } else { (ACCESS,1) };
                    good &= matches!(c.acquire(Resource::Writers,mode,WAIT,"w"),Ok(true));
                    let before = inside.fetch_add(weight,Ordering::SeqCst);
                    good &= if pid == 1 { before == 0 } else { before < 1000 };
                    inside.fetch_sub(weight,Ordering::SeqCst);
                    c.manager.end(pid,true);
                }
                good
            }));
        }
        for t in all { assert!(matches!(t.map(|t| t.join()),Ok(Ok(true)))); }
        assert!(m.lock().queues.is_empty());
    }

    #[test]
    fn a_row_moves_to_the_common_table_and_back() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:1000,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        let r = Resource::Row(12,1,9);
        assert!(matches!(a.acquire(r.clone(),KEY_SHARE,WAIT,"t"),Ok(true)));
        let mark = m.mark(1);
        assert!(matches!(a.acquire(r.clone(),UPDATE,WAIT,"t"),Ok(true)));
        assert!(m.lock().queues.is_empty() && m.report().len() == 2);
        // Whoever comes second finds both modes, and leaves no trace.
        assert!(matches!(b.acquire(r.clone(),KEY_SHARE,SKIP,"t"),Ok(false)));
        assert!(m.lock().queues.get(&r).map_or(false,|q| q.held.len() == 2) && m.report().len() == 2);
        assert!(m.holds(1,&r,UPDATE) && !m.holds(2,&r,KEY_SHARE));
        m.rewind(1,mark);
        assert!(matches!(b.acquire(r.clone(),KEY_SHARE,SKIP,"t"),Ok(true)));
        assert!(m.held(1) == vec![(r.clone(),KEY_SHARE)]);
        // A prepared transaction takes over what is there and what is here.
        let own = Resource::Row(12,1,10);
        assert!(matches!(a.acquire(own.clone(),UPDATE,WAIT,"t"),Ok(true)));
        m.hand_over(1,STAND_IN);
        assert!(m.held(1).is_empty() && m.held(STAND_IN).len() == 2);
        assert!(matches!(a.acquire(own.clone(),SHARE,SKIP,"t"),Ok(false)));
        assert!(matches!(a.acquire(r.clone(),UPDATE,SKIP,"t"),Ok(false)));
        m.end(2,true);
        m.end(STAND_IN,true);
        assert!(m.lock().queues.is_empty() && m.report().is_empty());
        assert!(matches!(a.acquire(r.clone(),UPDATE,WAIT,"t"),Ok(true)));
        assert!(m.lock().queues.is_empty() && m.holds(1,&r,UPDATE));
        m.end(1,true);
        assert!(m.report().is_empty());
    }

    #[test]
    fn a_span_is_like_its_rows() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:1000,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        let row = |n: u64| Resource::Row(12,1,n);
        let span = |from: u64,to: u64| Scope::Rows { rel:12,generation:1,slots:(from..to).collect() };
        let none = BTreeSet::new;
        // While others have one of them, it has none.
        assert!(matches!(b.acquire(row(5),KEY_SHARE,WAIT,"t"),Ok(true)));
        let mark = m.mark(1);
        assert!(matches!(a.claim(span(0,100),none()),Claim::Busy(busy) if busy == vec![row(5)]));
        assert!(!m.holds(1,&row(4),UPDATE) && !m.holds(1,&row(6),UPDATE));
        assert!(matches!(a.claim(span(0,5),none()),Claim::Done) && matches!(a.claim(span(6,100),none()),Claim::Done));
        assert!(!m.holds(1,&row(5),UPDATE) && m.holds(1,&row(6),UPDATE) && !m.holds(1,&row(100),UPDATE) && !m.holds(2,&row(6),UPDATE));
        assert!(matches!(a.acquire(row(5),UPDATE,SKIP,"t"),Ok(false)));
        // Its own requests find what they have, those of others are refused.
        assert!(matches!(a.acquire(row(7),NO_KEY,SKIP,"t"),Ok(true)) && m.held(1).is_empty());
        for r in [row(0),row(99)] { assert!(matches!(b.acquire(r,KEY_SHARE,SKIP,"t"),Ok(false))); }
        assert!(matches!(b.acquire(row(100),UPDATE,SKIP,"t"),Ok(true)));
        assert!(m.holds(1,&row(99),UPDATE) && m.lock().queues.len() == 3);
        // Another span would share some with it, or many.
        assert!(matches!(b.claim(span(98,103),none()),Claim::Busy(busy) if busy == vec![row(98),row(99)]));
        assert!(matches!(b.claim(span(101,103),none()),Claim::Done));
        assert!(matches!(a.claim(span(100,3000),none()),Claim::Busy(busy) if busy == vec![row(100),row(101),row(102)]));
        assert!(matches!(a.claim(span(103,3000),none()),Claim::Done));
        assert!(matches!(b.claim(span(200,3000),none()),Claim::Busy(busy) if busy.len() > 1000 && busy.first() == Some(&row(200))));
        // Back to the savepoint, and all is free for others.
        m.rewind(1,mark);
        assert!(matches!(b.acquire(row(99),UPDATE,SKIP,"t"),Ok(true)) && matches!(b.acquire(row(6),UPDATE,SKIP,"t"),Ok(true)));
        m.end(2,true);
        // A prepared transaction takes over what is in it.
        assert!(matches!(a.claim(span(0,10),none()),Claim::Done));
        assert!(matches!(b.acquire(row(3),SHARE,SKIP,"t"),Ok(false)));
        assert!(m.unfold(1).is_ok() && m.held(1).len() == 10);
        m.hand_over(1,STAND_IN);
        for n in 0..10 { assert!(matches!(b.acquire(row(n),KEY_SHARE,SKIP,"t"),Ok(false))); }
        m.end(STAND_IN,true);
        for n in 0..10 { assert!(matches!(b.acquire(row(n),UPDATE,SKIP,"t"),Ok(true))); }
        // What it waited for before is no obstacle, wherever that lock is now.
        assert!(matches!(a.acquire(row(4),UPDATE,SKIP,"t"),Ok(false)));
        m.end(2,true);
        assert!(matches!(a.acquire(row(4),UPDATE,WAIT,"t"),Ok(true)));
        assert!(matches!(b.acquire(row(4),UPDATE,SKIP,"t"),Ok(false)));
        assert!(matches!(a.claim(span(0,10),[row(4)].into_iter().collect()),Claim::Done));
        for n in 0..10 { assert!(m.holds(1,&row(n),UPDATE) && matches!(b.acquire(row(n),KEY_SHARE,SKIP,"t"),Ok(false))); }
        m.end(1,true);
        for n in 0..10 { assert!(matches!(b.acquire(row(n),UPDATE,SKIP,"t"),Ok(true))); }
        m.end(2,true);
        assert!(m.lock().queues.is_empty() && m.report().is_empty());
    }

    #[test]
    fn spans_and_rows_under_load() {
        // Each adds to counters that only the holder of their row may touch.
        let m = Arc::new(Manager::default());
        let counts: Arc<Vec<AtomicU64>> = Arc::new((0..8).map(|_| AtomicU64::new(0)).collect());
        let mut all = Vec::new();
        for pid in 1..5u32 {
            let c = Client { manager:m.clone(),pid,timeout:0,deadlock:1000,repeatable:false,check:None,floor:Arc::default() };
            let counts = counts.clone();
            all.push(std::thread::Builder::new().spawn(move || {
                let mut good = true;
                for n in 0..2000u64 {
                    let add = |row: u64| if let Some(count) = counts.get(row as usize) {
                        let old = count.load(Ordering::Relaxed);
                        if n % 16 == 0 { std::thread::yield_now(); }
                        count.store(old.wrapping_add(1),Ordering::Relaxed);
                    };
                    if pid % 2 == 0 {
                        let row = n.wrapping_mul(u64::from(pid)) % 8;
                        good &= matches!(c.acquire(Resource::Row(1,1,row),NO_KEY,WAIT,"t"),Ok(true));
                        add(row);
                    } else {
                        // In order, as a DELETE does: nobody waits for a row and has a later one.
                        let mut next = 0u64;
                        while next < 8 {
                            let mut until = 8u64;
                            while next < until {
                                match c.claim(Scope::Rows { rel:1,generation:1,slots:(next..until).collect() },BTreeSet::new()) {
                                    Claim::Done => break,
                                    Claim::Busy(all) => until = all.iter().filter_map(|r| if let Resource::Row(_,_,n) = r { Some(*n) } else { None }).min().unwrap_or(next),
                                    Claim::Singly => return false,
                                }
                            }
                            if until < 8 { good &= matches!(c.acquire(Resource::Row(1,1,until),UPDATE,WAIT,"t"),Ok(true)); }
                            next = until + 1;
                        }
                        for row in 0..8 { add(row); }
                    }
                    c.manager.end(pid,true);
                }
                good
            }));
        }
        for t in all { assert!(matches!(t.map(|t| t.join()),Ok(Ok(true)))); }
        assert!(counts.iter().map(|c| c.load(Ordering::Relaxed)).sum::<u64>() == 2 * 2000 * 9);
        assert!(m.lock().queues.is_empty() && m.report().is_empty());
    }

    #[test]
    fn rows_under_load() {
        // Each adds to a counter that only the row's holder may touch.
        let m = Arc::new(Manager::default());
        let counts: Arc<Vec<AtomicU64>> = Arc::new((0..3).map(|_| AtomicU64::new(0)).collect());
        let mut all = Vec::new();
        for pid in 1..5u32 {
            let c = Client { manager:m.clone(),pid,timeout:0,deadlock:1000,repeatable:false,check:None,floor:Arc::default() };
            let counts = counts.clone();
            all.push(std::thread::Builder::new().spawn(move || {
                let mut good = true;
                for n in 0..3000u64 {
                    let row = n.wrapping_mul(u64::from(pid)) % 3;
                    good &= matches!(c.acquire(Resource::Row(1,1,row),NO_KEY,WAIT,"t"),Ok(true));
                    if let Some(count) = counts.get(row as usize) {
                        let old = count.load(Ordering::Relaxed);
                        if n % 16 == 0 { std::thread::yield_now(); }
                        count.store(old.wrapping_add(1),Ordering::Relaxed);
                    }
                    if n % 2 == 0 { c.manager.end_early(pid); }
                    c.manager.end(pid,true);
                }
                good
            }));
        }
        for t in all { assert!(matches!(t.map(|t| t.join()),Ok(Ok(true)))); }
        assert!(counts.iter().map(|c| c.load(Ordering::Relaxed)).sum::<u64>() == 12000);
        assert!(m.lock().queues.is_empty() && m.report().is_empty());
    }

    #[test]
    fn a_waiter_hears_of_a_cancel_at_once() {
        struct Flag(std::sync::atomic::AtomicBool);
        impl Check for Flag {
            fn check(&self) -> Result<(),SqlError> {
                if self.0.load(Ordering::SeqCst) { Err(stale()) } else { Ok(()) }
            }
        }
        let m = Arc::new(Manager::default());
        let flag = Arc::new(Flag(std::sync::atomic::AtomicBool::new(false)));
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:60_000,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,check:Some(flag.clone()),..a.clone() };
        let r = Resource::Row(12,1,9);
        assert!(matches!(a.acquire(r.clone(),UPDATE,WAIT,"t"),Ok(true)));
        let waiter = std::thread::Builder::new().spawn(move || b.acquire(r,UPDATE,WAIT,"t").is_err());
        for _ in 0..500 {
            if !m.blocking(2).is_empty() { break; }
            std::thread::sleep(Duration::from_millis(1));
        }
        flag.0.store(true,Ordering::SeqCst);
        m.rouse(2);
        assert!(matches!(waiter.map(|w| w.join()),Ok(Ok(true))));
        assert!(m.blocking(2).is_empty());
        m.end(1,true);
        assert!(m.report().is_empty());
    }

    #[test]
    fn queue_edges_and_rewind() {
        let m = Arc::new(Manager::default());
        let a = Client { manager:m.clone(),pid:1,timeout:0,deadlock:10,repeatable:false,check:None,floor:Arc::default() };
        let b = Client { pid:2,..a.clone() };
        let r = Resource::Row(12,1,7);
        assert!(a.acquire(r.clone(),SHARE,WAIT,"t").is_ok());
        let mark = m.mark(1);
        assert!(a.acquire(r.clone(),UPDATE,WAIT,"t").is_ok());
        assert!(matches!(b.acquire(r.clone(),SHARE,SKIP,"t"),Ok(false)));
        m.rewind(1,mark);
        assert!(matches!(b.acquire(r,SHARE,SKIP,"t"),Ok(true)));
    }
}
