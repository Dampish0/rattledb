//! Checkpoints. Most of the pages go to disk beside the writers; only those
//! changed meanwhile are written while nobody may begin (docs/wal.md).

use super::*;

/// Writers of an attended store make a checkpoint themselves once this many
/// times the usual amount of WAL has come together.
const BEHIND: u64 = 4;

impl Shared {
    /// Whether a writer has to make a checkpoint before it begins.
    pub(crate) fn overdue(&self, s: &State) -> Result<bool, SqlError> {
        let times = if self.attended.load(Ordering::Acquire) { BEHIND } else { 1 };
        self.due(s, self.options.checkpoint_bytes.saturating_mul(times))
    }

    fn due(&self, s: &State, limit: u64) -> Result<bool, SqlError> {
        Ok(limit != 0 && self.wal.end_lsn()?.saturating_sub(s.checkpoint) >= limit)
    }

    /// Write back and sync what is dirty now, beside the writers. The second
    /// turn has only what was changed during the first.
    fn ahead(&self) -> Result<(), SqlError> {
        let known: BTreeSet<u32> = self.lock()?.heaps.keys().copied().collect();
        for _ in 0..2 {
            let end = self.wal.end_lsn()?;
            self.wal.flush_to(end)?;
            self.pool.flush_ahead(end)?;
            self.pool.sync_files(&|rel| known.contains(&rel))?;
        }
        Ok(())
    }

    fn snapshot(&self, s: &mut State) -> Result<(u64, Kind), SqlError> {
        let at = self.wal.end_lsn()?;
        self.pool.set_redo_lsn(at);
        s.horizon = at;
        for tree in s.trees.values() { tree.set_redo_lsn(at)?; }
        if s.active.is_none() {
            self.pool.flush_all()?;
            self.pool.sync_files(&|rel| s.heaps.contains_key(&rel))?;
            s.base = at;
            s.dirty.clear();
        }
        for (key, end) in self.pool.dirty_pages() {
            s.dirty.entry(key).or_insert(end);
        }
        let dirty_pages = s.dirty.iter().map(|(&(r, n), &end)| (r, n, end)).collect();
        let active_xids = s.active.iter().copied().collect();
        Ok((at, Kind::Checkpoint { redo_lsn: s.base, dirty_pages, active_xids,
            next_xid: s.next_xid, next_rel: s.next_rel }))
    }

    pub(crate) fn checkpoint(&self, close: bool) -> Result<(), SqlError> {
        let _serial = self.checkpointer.lock().map_err(|_| offline())?;
        self.record(self.lock()?, close)
    }

    /// The caller has `checkpointer`.
    fn record<'a>(&'a self, mut s: MutexGuard<'a, State>, close: bool) -> Result<(), SqlError> {
        loop {
            if close && s.active.is_some() {
                return Err(SqlError::new("25001", "transaction still active".to_string()));
            }
            if s.replica { return Ok(()); }
            if close { sequence::settle(self, &mut s)?; }
            let (at, snapshot) = match self.snapshot(&mut s) {
                Ok(pair) => pair,
                Err(e) => {
                    s.failed = true;
                    return Err(e);
                }
            };
            // The WAL append compares the observed end. Something that logs
            // without the state lock can win here. Edits continue once the
            // record is in the WAL, before it is on disk.
            let redo = s.base;
            let begun = wal::begin_checkpoint(&self.wal, at, snapshot, !self.managed);
            drop(s);
            match begun {
                Err(e) if e.code == "40001" => {
                    s = self.lock()?;
                    continue;
                }
                Err(e) => return Err(e),
                Ok(begun) => {
                    let end = wal::finish_checkpoint(&self.wal, begun)?;
                    self.redo.store(redo, Ordering::Release);
                    self.lock()?.checkpoint = end;
                }
            }
            if close {
                let commit_time = self.wal.last_commit()?;
                Control { checkpoint_lsn: at, redo_lsn: at, clean_shutdown: true, commit_time }.write(&self.dir)?;
                self.redo.store(at, Ordering::Release);
            }
            return Ok(());
        }
    }
}

impl Store {
    /// Publish a fuzzy checkpoint, including any active undo chain.
    pub fn checkpoint(&self) -> Result<(), SqlError> {
        self.inner.checkpoint(false)
    }

    /// Make a checkpoint if one is due, and return whether it was. For a
    /// thread that calls this again and again: writers then rarely stop for one.
    pub fn tend(&self) -> Result<bool, SqlError> {
        let db = &self.inner;
        db.attended.store(true, Ordering::Release);
        {
            // A standby's store is offline while it replays.
            let s = db.state.lock().map_err(|_| offline())?;
            if s.failed || s.replica || s.settled || !db.due(&s, db.options.checkpoint_bytes)? { return Ok(false); }
        }
        if let Err(e) = db.ahead() {
            // After a failed sync nobody knows what the disk has.
            db.state.lock().map_err(|_| offline())?.failed = true;
            db.available.notify_all();
            return Err(e);
        }
        // Between two writers, or recovery would still have to start before
        // the older one.
        let mut s = db.lock()?;
        s.tending = true;
        while s.active.is_some() && !s.failed {
            s = db.available.wait(s).map_err(|_| offline())?;
        }
        s.tending = false;
        // They see it once this one lets go of the state.
        db.available.notify_all();
        if s.failed || s.replica || s.settled { return Ok(false); }
        // Whoever has it, a CHECKPOINT, does the same work, and may wait for
        // the state.
        let Ok(_serial) = db.checkpointer.try_lock() else { return Ok(false); };
        db.record(s, false)?;
        Ok(true)
    }
}
