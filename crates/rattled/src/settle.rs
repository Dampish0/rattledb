//! Commits that are in the log but not on disk yet. A plain one gives the
//! installer lease back before its sync, so that the next can be installed
//! meanwhile and one sync covers them all. Nobody sees such a commit, and its
//! session keeps its locks, until the sync is done. Then they are published
//! in the order of the log. Whatever else takes the lease waits for them
//! first, and so finds the newest state published.
use crate::admission::Lease;
use crate::spaces::{Published, Shared, Space};
use store::{Csn, SnapshotGuard};
use types::SqlError;

/// A commit whose record may not be on disk.
pub(super) struct Commit {
    pub(super) csn: Csn,
    pub(super) xid: u64,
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
    /// None if there can't be one. Then the lease is kept until this is
    /// published, so that no commit has to build on it.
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
}

impl Space {
    /// Publish the commits up to `lsn`, which are on disk.
    fn reveal(&self, lsn: u64) {
        // An old image may be the last to hold what the new ones replaced.
        // Whoever begins a transaction needn't wait until that is freed.
        let mut old = Vec::new();
        let mut root = self.lock();
        while root.tail.front().map_or(false, |next| next.lsn <= lsn) {
            let Some(next) = root.tail.pop_front() else { break; };
            // Each one: row locks follow their rows from image to image.
            self.locks.publish(next.image.clone());
            root.csn = next.csn;
            old.push(std::mem::replace(&mut root.image,next.image));
            for commit in next.commits {
                // Under the same lock as the new CSN: a transaction that begins
                // now either sees this commit or finds it still tracked.
                if let Some(id) = commit.ssi { self.locks.ssi.finalize_commit(id, commit.csn); }
                self.store.running().reveal(commit.xid);
            }
        }
        drop(root);
        drop(old);
    }

    pub(super) fn unsettled(&self) -> Option<u64> { self.lock().tail.back().map(|last| last.lsn) }
}

impl Shared {
    /// Take the installer lease and publish what is installed. Only a plain
    /// commit goes through the gate without waiting for that.
    pub(super) fn enter(&self, check: impl Fn() -> Result<(), SqlError>) -> Result<Lease<'_>, SqlError> {
        let lease = self.gate.enter(check)?;
        self.drain()?;
        Ok(lease)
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
        let durable = self.store.settle(lsn).and_then(|_| self.node.advertise(&self.store, lsn));
        if let Err(e) = durable {
            for s in self.all() { s.lock().offline = true; }
            return Err(e);
        }
        space.reveal(lsn);
        Ok(())
    }
}
