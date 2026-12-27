//! Checkpoints. The usual one logs its record between two writers, and then
//! writes the pages that were dirty at that point beside the writers. Only
//! when they are on disk does recovery start there (docs/wal.md).

use super::*;
use std::time::{Duration, Instant};

/// Writers of an attended store make a checkpoint themselves once this many
/// times the usual amount of WAL has come together.
const BEHIND: u64 = 3;

/// Smaller pools keep their frames for the others: a checkpoint writes their
/// few pages while nobody may begin.
const SMALL: usize = 64;

/// How many pages a checkpoint writes before it syncs them and looks around.
const PORTION: usize = 128;

/// How long at most until the next portion, so that a checkpoint also ends
/// when nobody writes any more.
const REST: Duration = Duration::from_millis(100);

/// A checkpoint whose record is in the log at `at`, while the pages from
/// before it are still being written.
pub(crate) struct Written {
    at: u64,
    /// The dirty pages up to there. They count again if it is given up.
    older: BTreeMap<(u32, u32), u64>,
}

/// What `write_out` still has to do for one.
pub(crate) struct Started {
    pub(crate) at: u64,
    begun: wal::Begun,
    /// The relations of that point. One whose DROP is under way later on may
    /// come back.
    rels: BTreeSet<u32>,
}

impl Shared {
    /// Whether a writer has to make a checkpoint before it begins.
    pub(crate) fn overdue(&self, s: &State) -> Result<bool, SqlError> {
        let times = if self.attended.load(Ordering::Acquire) { BEHIND } else { 1 };
        self.due(s, self.options.checkpoint_bytes.saturating_mul(times))
    }

    fn due(&self, s: &State, limit: u64) -> Result<bool, SqlError> {
        // Not since the last checkpoint: one made while a writer was active
        // left the start of recovery where it was.
        Ok(limit != 0 && self.wal.end_lsn()?.saturating_sub(s.base.min(s.checkpoint)) >= limit)
    }

    /// Wait until no writer is active, and let none begin meanwhile. With a
    /// `patience`, give up then.
    fn quiet<'a>(&'a self, mut s: MutexGuard<'a, State>, patience: Option<Duration>) -> Result<MutexGuard<'a, State>, SqlError> {
        let start = Instant::now();
        s.tending = true;
        while s.active.is_some() && !s.failed {
            s = match patience {
                None => {
                    s.stalled = s.stalled.saturating_add(1);
                    self.available.wait(s).map_err(|_| offline())?
                }
                Some(most) => {
                    let left = most.saturating_sub(start.elapsed());
                    if left.is_zero() { break; }
                    s.stalled = s.stalled.saturating_add(1);
                    self.available.wait_timeout(s, left).map_err(|_| offline())?.0
                }
            };
            s.stalled = s.stalled.saturating_sub(1);
        }
        s.tending = false;
        // They see it once this one lets go of the state.
        self.available.notify_all();
        Ok(s)
    }

    /// From here on the first change of each page logs the whole page.
    pub(crate) fn horizon(&self, s: &mut State) -> Result<u64, SqlError> {
        let at = self.wal.end_lsn()?;
        self.pool.set_redo_lsn(at);
        s.horizon = at;
        for tree in s.trees.values() { tree.set_redo_lsn(at)?; }
        Ok(at)
    }

    /// Log a checkpoint at a point where no writer is active. Its pages aren't
    /// on disk yet, so recovery must not use it before `write_out`. The caller
    /// has `checkpointer`.
    fn announce(&self, s: &mut State) -> Result<Started, SqlError> {
        give_up(s);
        loop {
            let at = self.horizon(s)?;
            let kind = Kind::Checkpoint { redo_lsn: at, dirty_pages: Vec::new(), active_xids: Vec::new(),
                next_xid: self.running.next(), next_rel: s.next_rel };
            match wal::begin_checkpoint(&self.wal, at, kind, !self.managed) {
                // Something that logs without the state lock was faster.
                Err(e) if e.code == "40001" => {}
                Err(e) => return Err(e),
                Ok(begun) => {
                    s.written = Some(Written { at, older: std::mem::take(&mut s.dirty) });
                    return Ok(Started { at, begun, rels: s.heaps.keys().copied().collect() });
                }
            }
        }
    }

    /// `announce`, after whose failure the log may be broken.
    pub(crate) fn started(&self, s: &mut State) -> Result<Started, SqlError> {
        let made = self.announce(s);
        if made.is_err() { s.failed = true; }
        made
    }

    /// Whether the checkpoint at `at` still goes on. Another one that was made
    /// meanwhile, or a shutdown, ends it.
    fn goes_on(&self, at: u64) -> Result<bool, SqlError> {
        let s = self.state.lock().map_err(|_| offline())?;
        Ok(!s.failed && !s.settled && s.written.as_ref().map_or(false, |w| w.at == at))
    }

    /// Write and sync the pages from before it beside the writers, and let
    /// recovery start there. With `paced` it takes most of the time until the
    /// next checkpoint, so that the disk has room for the commits. False if
    /// it was given up.
    pub(crate) fn write_out(&self, started: Started, paced: bool) -> Result<bool, SqlError> {
        let Started { at, begun, rels } = started;
        let mut pages: Vec<(u32, u32)> = self.pool.dirty_pages().into_iter().map(|(key, _)| key).collect();
        // In the order of the files.
        pages.sort();
        // The log that may come until the last portion.
        let room = self.options.checkpoint_bytes.saturating_sub(self.options.checkpoint_bytes / 5).max(1);
        let total = pages.len() as u64;
        let mut done = 0u64;
        for portion in pages.chunks(PORTION) {
            {
                // One at a time: a sync that finds another at work on the same
                // file wouldn't wait for it.
                let _serial = self.checkpointer.lock().map_err(|_| offline())?;
                if !self.goes_on(at)? { return Ok(false); }
                self.wal.flush_to(self.wal.end_lsn()?)?;
                self.pool.flush_pages(portion)?;
                let files: BTreeSet<u32> = portion.iter().map(|key| key.0).collect();
                self.pool.sync_files(&|rel| files.contains(&rel))?;
            }
            done = done.saturating_add(portion.len() as u64);
            let start = Instant::now();
            while paced && done < total && start.elapsed() < REST && self.goes_on(at)? {
                let log = self.wal.end_lsn()?.saturating_sub(at);
                if u128::from(done).saturating_mul(u128::from(room)) <= u128::from(log).saturating_mul(u128::from(total)) { break; }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let _serial = self.checkpointer.lock().map_err(|_| offline())?;
        if !self.goes_on(at)? { return Ok(false); }
        // Also what others wrote to make room in the pool.
        self.pool.sync_files(&|rel| rels.contains(&rel))?;
        let end = wal::finish_checkpoint(&self.wal, begun)?;
        self.redo.store(at, Ordering::Release);
        let mut s = self.lock()?;
        s.written = None;
        s.base = at;
        s.checkpoint = end;
        Ok(true)
    }

    /// `write_out`, after whose failure nobody knows what the disk has.
    fn carry_out(&self, started: Started, paced: bool) -> Result<bool, SqlError> {
        let done = self.write_out(started, paced);
        if done.is_err() {
            self.state.lock().map_err(|_| offline())?.failed = true;
            self.available.notify_all();
        }
        done
    }

    fn snapshot(&self, s: &mut State) -> Result<(u64, Kind), SqlError> {
        give_up(s);
        let at = self.horizon(s)?;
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
            next_xid: self.running.next(), next_rel: s.next_rel }))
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

/// Another checkpoint takes the place of the one that is being written. Until
/// it is made, recovery needs the earlier pages as before.
fn give_up(s: &mut State) {
    if let Some(w) = s.written.take() {
        for (key, end) in w.older { s.dirty.insert(key, end); }
    }
}

impl Store {
    /// Publish a fuzzy checkpoint, including any active undo chain.
    pub fn checkpoint(&self) -> Result<(), SqlError> {
        self.inner.checkpoint(false)
    }

    /// `CHECKPOINT`: between two writers if that comes within a second, since
    /// only such a one lets recovery start later. A transaction that is
    /// active for longer gets a fuzzy one.
    pub fn checkpoint_soon(&self) -> Result<(), SqlError> {
        let db = &self.inner;
        if db.lock()?.replica { return Ok(()); }
        let started = {
            let _serial = db.checkpointer.lock().map_err(|_| offline())?;
            let mut s = db.quiet(db.lock()?, Some(Duration::from_millis(1000)))?;
            if s.failed { return Err(offline()); }
            if s.active.is_some() || s.replica || s.settled || db.pool.frames() < SMALL { return db.record(s, false); }
            db.started(&mut s)?
        };
        // One that took its place may have begun beside an open transaction.
        if db.carry_out(started, false)? { Ok(()) } else { db.checkpoint(false) }
    }

    /// Prepare the log's next segment a little, and return whether that was
    /// due. For a thread that calls this again and again.
    /// A standby that is behind fills its segments at once, so there the zeros
    /// would only take half of the disk's time.
    pub fn reserve_log(&self) -> Result<bool, SqlError> {
        if self.inner.state.lock().map_err(|_| offline())?.behind { return Ok(false); }
        self.inner.wal.reserve()
    }

    /// Sync the log once a load has written much of it, so that the load needn't
    /// wait for the disk. For a thread that calls this again and again.
    pub fn follow_log(&self) -> Result<(), SqlError> { self.inner.wal.follow() }

    /// Make a checkpoint, or on a standby a restart point, if one is due, and
    /// return whether it was. For a
    /// thread that calls this again and again: writers then rarely stop for one.
    pub fn tend(&self) -> Result<bool, SqlError> {
        let db = &self.inner;
        db.attended.store(true, Ordering::Release);
        {
            let s = db.state.lock().map_err(|_| offline())?;
            if s.replica && !s.failed && !s.settled {
                drop(s);
                return db.restart();
            }
            if s.failed || s.replica || s.settled || !db.due(&s, db.options.checkpoint_bytes)? { return Ok(false); }
        }
        let started = {
            // Between two writers, or recovery would still have to start
            // before the older one.
            let mut s = db.quiet(db.lock()?, None)?;
            if s.failed || s.replica || s.settled { return Ok(false); }
            // Whoever has it, a CHECKPOINT, does the same work, and may wait
            // for the state.
            let Ok(_serial) = db.checkpointer.try_lock() else { return Ok(false); };
            if db.pool.frames() < SMALL {
                db.record(s, false)?;
                return Ok(true);
            }
            db.started(&mut s)?
        };
        db.carry_out(started, true)
    }
}
