//! Which transaction IDs are in progress, for `pg_current_snapshot()` and
//! `pg_xact_status()`. A private transaction counts from the moment it draws
//! its ID until its session has published or dropped the work. The installer
//! counts until its lease ends, so an ID never looks finished while a new
//! snapshot could still miss its rows.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use types::{xids::Snapshot, SqlError};
use crate::{Shared, State, Txn};

/// How many rolled back transactions are remembered.
const ABORTED: usize = 1 << 16;

#[derive(Default)]
struct Ids {
    /// The next one to be drawn.
    next: u64,
    /// On a standby only the physical writer draws them.
    standby: bool,
    open: BTreeSet<u64>,
    /// The installer's, or 0.
    writer: u64,
    /// Committed in the log, but not yet shown to anyone, and in which database.
    later: BTreeMap<u64, u32>,
    aborted: BTreeSet<u64>,
    /// Nothing is known about how older transactions ended.
    floor: u64,
}

#[derive(Default)]
pub struct Running(Mutex<Ids>);

impl Running {
    fn lock(&self) -> MutexGuard<'_, Ids> { self.0.lock().unwrap_or_else(|e| e.into_inner()) }

    /// The next transaction ID.
    pub(crate) fn next(&self) -> u64 { self.lock().next }

    /// IDs below `next` are taken.
    pub(crate) fn reach(&self, next: u64) {
        let mut ids = self.lock();
        ids.next = ids.next.max(next);
    }

    /// Whether this is a standby.
    pub(crate) fn follow(&self, standby: bool) { self.lock().standby = standby; }

    pub(crate) fn follows(&self) -> bool { self.lock().standby }

    /// An ID for the physical writer, also a standby's (replay, local
    /// bookkeeping). It is the installer's at once, so that nobody finds it
    /// neither running nor to come.
    pub(crate) fn draw(&self) -> Result<u64, SqlError> {
        let mut ids = self.lock();
        let xid = ids.draw()?;
        ids.writer = xid;
        Ok(xid)
    }

    /// An ID for a private write set. It is in progress at once if it is
    /// `tracked`, so that no snapshot finds it neither running nor to come.
    pub(crate) fn begin(&self, tracked: bool) -> Result<u64, SqlError> {
        let mut ids = self.lock();
        if ids.standby { return Err(SqlError::new("XX000", "cannot assign TransactionIds during recovery".to_string())); }
        let xid = ids.draw()?;
        if tracked { ids.open.insert(xid); }
        Ok(xid)
    }

    /// This ID, drawn before, belongs to a transaction of a lock table.
    pub(crate) fn open(&self, xid: u64) { self.lock().open.insert(xid); }

    pub(crate) fn close(&self, xid: u64, committed: bool) {
        let mut ids = self.lock();
        ids.open.remove(&xid);
        if committed { return; }
        ids.aborted.insert(xid);
        if ids.aborted.len() > ABORTED {
            if let Some(oldest) = ids.aborted.pop_first() { ids.floor = ids.floor.max(oldest.saturating_add(1)); }
        }
    }

    pub(crate) fn install(&self, xid: u64) { self.lock().writer = xid; }

    /// The lease ends: what the installer wrote is published or gone.
    pub fn installed(&self) { self.lock().writer = 0; }

    /// The installer's commit waits for its sync, or is about to be published.
    /// Until `reveal` only those who read an image with it count it as finished.
    pub fn defer(&self, xid: u64, space: u32) {
        let mut ids = self.lock();
        ids.open.remove(&xid);
        if ids.writer == xid { ids.writer = 0; }
        ids.later.insert(xid, space);
    }

    /// The commit is published.
    pub fn reveal(&self, xid: u64) { self.lock().later.remove(&xid); }

    pub(crate) fn forget(&self, before: u64) {
        let mut ids = self.lock();
        ids.floor = ids.floor.max(before);
    }

    /// The next ID and all in progress, but for the unpublished commits of
    /// `space` and those that the image of `shown` has, at one moment.
    fn ids(&self, space: Option<u32>, shown: Option<&Moment>) -> (u64, Vec<u64>) {
        let ids = self.lock();
        let mut all: Vec<u64> = ids.open.iter().copied().chain(Some(ids.writer).filter(|x| *x != 0)).collect();
        for (xid, home) in &ids.later {
            if space != Some(*home) && !shown.map_or(false, |m| m.finished(*xid)) { all.push(*xid); }
        }
        (ids.next, all)
    }
}

impl Ids {
    fn draw(&mut self) -> Result<u64, SqlError> {
        let xid = self.next;
        self.next = xid.checked_add(1).ok_or_else(|| SqlError::new("54000", "xid exhausted".to_string()))?;
        Ok(xid)
    }
}

/// What ran at one moment: the next ID and the IDs in progress.
#[derive(Clone, Default)]
pub(crate) struct Moment { next: u64, running: Vec<u64> }

impl Moment {
    /// For a transaction that reads the image of `shown`. An unpublished commit
    /// that the image has is finished for this one only.
    pub(crate) fn now(db: &Shared, shown: Option<&Moment>) -> Moment {
        let (next, running) = db.running.ids(None, shown);
        Moment { next, running }
    }

    /// The same moment for a transaction that has just given the ID `xid` back
    /// without having used it.
    pub(crate) fn without(mut self, xid: u64) -> Moment {
        self.running.retain(|x| *x != xid);
        self
    }

    pub(crate) fn finished(&self, xid: u64) -> bool { xid < self.next && !self.running.contains(&xid) }

    /// As the image that `publisher` made for its database will show it. That
    /// has the commits before it, also those that wait for their sync.
    pub(crate) fn of(db: &Shared, _state: &State, publisher: u64, space: u32) -> Moment {
        let (next, mut running) = db.running.ids(Some(space), None);
        running.retain(|x| *x != publisher);
        Moment { next, running }
    }
}

impl crate::Store {
    /// Shared by the lock tables of all databases and the installer's lease.
    pub fn running(&self) -> Arc<Running> { self.inner.running.clone() }
}

impl Txn {
    /// The store, for what a snapshot reader may do beside its snapshot too.
    pub(crate) fn cluster(&self) -> Result<Arc<Shared>, SqlError> {
        self.owner.clone().or_else(|| self.sequencer.as_ref().map(|s| s.shared().clone()))
            .ok_or_else(|| SqlError::new("25006", "transaction IDs are not available here".to_string()))
    }

    /// What `age(xid)` counts from: this transaction's ID, or else the next one.
    pub fn newest_xid(&self) -> Result<u64, SqlError> {
        if let Some(own) = self.xid_if_assigned() { return Ok(own); }
        Ok(self.cluster()?.running.next())
    }

    /// The transactions that this one's snapshot counts as finished. Within a
    /// statement, or a transaction that keeps its snapshot, it stays the same.
    pub fn finished(&self) -> Result<Snapshot, SqlError> {
        if let Some(seen) = &*self.seen.borrow() { return Ok(seen.clone()); }
        let db = self.cluster()?;
        // Who reads the store itself sees commits that aren't on disk yet.
        let floor = if self.snapshot.is_some() { None } else { self.locks.as_ref().and_then(|l| l.floor.state()) };
        let mut now = {
            let s = db.lock()?;
            // The primary doesn't say which of its transactions are running.
            if s.replica {
                return Err(SqlError::new("0A000", "transaction snapshots are not supported on a standby".to_string()));
            }
            Moment::now(&db, self.snapshot.as_ref().or(floor.as_ref()).map(|root| root.moment()))
        };
        if let Some(root) = &self.snapshot {
            // What has finished by now may have been committed after the
            // image that this transaction reads, unless that is still the
            // published one. An image that isn't settled yet never is.
            if self.locks.as_ref().map_or(true, |l| l.manager.settled() != root.changes().csn) {
                let then = root.moment();
                // A prepared transaction that was found at startup is only
                // known since then.
                now.running.retain(|x| *x < then.next);
                now.running.extend(then.running.iter().copied());
                now.next = then.next;
            }
        }
        let own = Some(if self.owner.is_some() { self.xid } else { self.early.get() }).filter(|x| *x != 0);
        let seen = Snapshot::new(now.next, now.running, own);
        *self.seen.borrow_mut() = Some(seen.clone());
        Ok(seen)
    }

    /// How a transaction ended: `None` for one from before the start of this
    /// server, or too many rollbacks ago.
    pub fn status_of(&self, xid: u64) -> Result<Option<&'static str>, SqlError> {
        let db = self.cluster()?;
        let s = db.lock()?;
        if xid >= db.running.next() {
            return Err(SqlError::new("22023", format!("transaction ID {} is in the future", xid)));
        }
        if s.replica || xid == 0 { return Ok(None); }
        // PostgreSQL's bootstrap and frozen IDs.
        if xid < 3 { return Ok(Some("committed")); }
        // A commit that isn't published is finished for those who have seen it.
        let floor = self.locks.as_ref().and_then(|l| l.floor.state());
        let shown = floor.as_ref().or(self.snapshot.as_ref()).map(|root| root.moment());
        if db.running.ids(None, shown).1.contains(&xid) { return Ok(Some("in progress")); }
        let ids = db.running.lock();
        if xid < ids.floor { return Ok(None); }
        Ok(Some(if ids.aborted.contains(&xid) { "aborted" } else { "committed" }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A commit that waits for its sync is in progress to all but the images
    /// of its own database.
    #[test]
    fn deferred_commits_are_in_progress() {
        let ids = Running::default();
        let seen = |space| { let mut all = ids.ids(space, None).1; all.sort_unstable(); all };
        ids.open(5);
        ids.open(6);
        ids.install(5);
        ids.defer(5, 1);
        assert!(ids.lock().writer == 0);
        assert!(seen(None) == vec![5, 6]);
        assert!(seen(Some(2)) == vec![5, 6]);
        assert!(seen(Some(1)) == vec![6]);
        // Who reads an image with the commit counts it as finished, and
        // nothing else that is running.
        let shown = Moment { next: 7, running: vec![6] };
        let mut all = ids.ids(None, Some(&shown)).1;
        all.sort_unstable();
        assert!(all == vec![6]);
        let older = Moment { next: 5, running: Vec::new() };
        assert!(ids.ids(None, Some(&older)).1.len() == 2);
        // The next one takes the lease in the meantime.
        ids.install(7);
        ids.reveal(5);
        assert!(seen(None) == vec![6, 7]);
        ids.close(6, false);
        ids.installed();
        assert!(seen(None).is_empty());
        assert!(ids.lock().aborted.contains(&6) && !ids.lock().aborted.contains(&5));
    }
}
