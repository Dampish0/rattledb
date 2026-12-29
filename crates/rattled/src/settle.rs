//! Commits that are in the log but not on disk yet. A plain one gives the
//! installer lease back before its sync, so that the next can be installed
//! meanwhile and one sync covers them all. Its locks go then too, and who gets
//! one sees the commit, but has no final answer before the sync is done
//! (`Batch::confirm`). To all others the commits are published after it, in the
//! order of the log. Whatever else takes the lease waits for them
//! first, and so finds the newest state published. The rules are in
//! docs/mvcc.md, "Locks go before the sync".
//!
//! Without an image all rows are read from the store, by whoever has the lease.
//! That one sees the commits which wait for their sync, and has no final answer
//! before that either (`Shared::enter_rows`).
use crate::admission::Lease;
use crate::spaces::{Published, Root, Shared, Space};
use store::{Csn, SnapshotGuard};
use types::SqlError;

/// A commit whose record may not be on disk.
pub(super) struct Commit {
    pub(super) csn: Csn,
    pub(super) xid: u64,
    /// Whose locks it has.
    pub(super) pid: u32,
    /// Its serializable transaction.
    pub(super) ssi: Option<u64>,
}

/// Commits that become visible together: one, or those of a group (`group`).
pub(super) struct Installed {
    /// The end of the last one's record.
    pub(super) lsn: u64,
    /// The number of the last one.
    pub(super) csn: Csn,
    pub(super) commits: Vec<Commit>,
    /// None if there can't be one. If those before it have one, the lease and
    /// the locks are kept until this is published, so that no commit has to
    /// build on it.
    pub(super) image: Option<SnapshotGuard>,
}

impl Published {
    /// The state that the next commit builds on.
    pub(super) fn newest(&self) -> (Csn, Option<SnapshotGuard>) {
        match self.tail.back() {
            Some(last) => (last.csn, last.image.clone()),
            None => (self.csn, self.image.clone()),
        }
    }

    pub(super) fn newest_csn(&self) -> Csn { self.tail.back().map_or(self.csn, |last| last.csn) }
}

impl Space {
    /// Put commits that are in the log behind the others that wait for the
    /// disk. The caller has the lease. If they have an image, whoever gets a
    /// lock from now on goes by that, and their own locks may go.
    pub(super) fn queue(&self, root: &mut Root<'_>, installed: Installed) {
        if installed.image.is_some() { self.locks.publish(installed.image.clone()); }
        root.tail.push_back(installed);
    }

    /// Publish the commits up to `lsn`, which are on disk.
    fn reveal(&self, lsn: u64) {
        // An old image may be the last to hold what the new ones replaced.
        // Whoever begins a transaction needn't wait until that is freed.
        let mut old = Vec::new();
        let mut commits = Vec::new();
        let mut root = self.lock();
        while root.tail.front().map_or(false, |next| next.lsn <= lsn) {
            let Some(next) = root.tail.pop_front() else { break; };
            // Those with an image have been the locks' newest one since `queue`.
            if next.image.is_none() { self.locks.publish(None); }
            root.csn = next.csn;
            old.push(std::mem::replace(&mut root.image,next.image));
            commits.extend(next.commits);
        }
        // `Txn::finished` counts on this order: an ID is only gone from the
        // running ones once the older image is known not to be the newest.
        if !commits.is_empty() { root.show(); }
        for commit in commits {
            // Under the same lock as the new CSN: a transaction that begins
            // now either sees this commit or finds it still tracked.
            if let Some(id) = commit.ssi { self.locks.ssi.finalize_commit(id, commit.csn); }
            self.store.running().reveal(commit.xid);
        }
        drop(root);
        drop(old);
    }

    pub(super) fn unsettled(&self) -> Option<u64> { self.lock().tail.back().map(|last| last.lsn) }

    /// What the store has for whoever reads it now, if not all of that is on
    /// disk: a snapshot without content.
    pub(super) fn ahead_of_disk(&self, root: &Root<'_>) -> Option<SnapshotGuard> {
        let last = root.tail.back()?;
        let later: Vec<u64> = root.tail.iter().flat_map(|next| next.commits.iter().map(|commit| commit.xid)).collect();
        Some(self.store.ahead_of_disk(&self.budget, last.csn, root.version, last.lsn, &later))
    }
}

impl Shared {
    /// Take the installer lease and publish what is installed. Only a plain
    /// commit goes through the gate without waiting for that.
    pub(super) fn enter(&self, check: impl Fn() -> Result<(), SqlError>) -> Result<Lease<'_>, SqlError> {
        let lease = self.gate.enter(check)?;
        self.drain()?;
        // On a standby: whoever has the lease may go by the store itself.
        self.show_log()?;
        Ok(lease)
    }

    /// The lease for a statement that only reads or changes rows of `space`. If
    /// that has no image, nothing is published first. Whoever gets a state with
    /// the lease has to raise its floor to that.
    pub(super) fn enter_rows(&self, space: &Space, check: impl Fn() -> Result<(), SqlError>)
        -> Result<(Lease<'_>, Option<SnapshotGuard>), SqlError> {
        let lease = self.gate.enter(check)?;
        let root = space.lock();
        if root.is_vacant() && !self.node.standby() {
            let seen = space.ahead_of_disk(&root);
            drop(root);
            return Ok((lease, seen));
        }
        drop(root);
        self.drain()?;
        self.show_log()?;
        Ok((lease, None))
    }

    /// Publish everything installed so far. Runs under the lease.
    pub(super) fn drain(&self) -> Result<(), SqlError> {
        for space in self.all() {
            if let Some(lsn) = space.unsettled() { self.settle(&space, lsn)?; }
        }
        Ok(())
    }

    /// Bring the log to disk up to `lsn` and publish the commits it holds. The
    /// lease isn't needed. If the sync fails, nobody knows which commits
    /// survive: only recovery can tell.
    pub(super) fn settle(&self, space: &Space, lsn: u64) -> Result<(), SqlError> {
        #[cfg(test)]
        let held = self.hold.pass();
        #[cfg(not(test))]
        let held = Ok(());
        let durable = held.and_then(|_| self.store.settle(lsn)).and_then(|_| self.node.advertise(&self.store, lsn));
        if let Err(e) = durable {
            for s in self.all() { s.lock().offline = true; }
            return Err(e);
        }
        space.reveal(lsn);
        Ok(())
    }
}
