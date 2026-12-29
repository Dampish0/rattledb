//! Physical replication. Only the server's exclusive transaction owner may
//! install a prefix. A failed install leaves the store offline until restart.
use super::*;
use wal::{Body, Checked};

pub(super) fn timestamp() -> Result<u64, SqlError> {
    let elapsed = std::time::UNIX_EPOCH.try_elapsed().map_err(io)?;
    u64::try_from(elapsed.as_micros()).ok().and_then(|n| n.checked_sub(946684800000000)).ok_or_else(offline)
}

/// While a standby is behind, it brings its pages to disk only after so many
/// times the usual amount of WAL.
const PUT_OFF: u64 = 3;

/// What a range has changed besides rows and pages.
pub struct Installed {
    /// Definitions or the list of relations may have changed.
    pub defined: bool,
}

impl Store {
    pub fn writer_xid(&self) -> Option<u64> {
        self.inner.lock().ok()?.active.and_then(|(xid, last)| if last == 0 { None } else { Some(xid) })
    }

    /// Last commit timestamp through the current WAL end (None: unknown)
    /// and the next transaction ID. At a replica's received position no
    /// transaction is open, so every lower ID was decided before it.
    pub fn consistent(&self) -> Result<(Option<u64>, u64), SqlError> {
        let _state = self.inner.lock()?;
        Ok((self.inner.wal.last_commit()?, self.inner.running.next()))
    }

    /// The caller holds the installer. Preserve contiguous record framing
    /// across the switch, including the case of a tail shorter than a header.
    /// Each filler record is appended under the state lock, which orders
    /// it against checkpoints, but written and synced after releasing it.
    pub fn mark_wal(&self, name: Option<&str>) -> Result<u64, SqlError> {
        let wal = &self.inner.wal;
        let size = self.inner.options.segment_size;
        let recovering = || SqlError::new("55000", "recovery is in progress".to_string());
        if let Some(label) = name {
            if label.is_empty() || label.len() > 63 {
                return Err(SqlError::new("22023", "restore point name must be 1 to 63 bytes".to_string()));
            }
            let s = self.inner.lock()?;
            if s.replica { return Err(recovering()); }
            let at = wal.append(&wal::Record::new(0, 0, Kind::RestorePoint(label.to_string())))?;
            drop(s);
            wal.flush_to(at)?;
            return Ok(at);
        }
        loop {
            let s = self.inner.lock()?;
            if s.replica { return Err(recovering()); }
            let at = wal.end_lsn()?;
            if at % size == 0 {
                drop(s);
                wal.flush_to(at)?;
                return Ok(at);
            }
            let mut left = size.saturating_sub(at % size);
            if left < 26 { left = left.checked_add(size).ok_or_else(corrupt)?; }
            let mut n = left.min(wal::MAX_RECORD as u64);
            if n < left && left.saturating_sub(n) < 26 { n = n.saturating_sub(26); }
            let pad = n.checked_sub(26).ok_or_else(corrupt)?;
            let end = wal.append(&wal::Record::new(0, 0, Kind::Padding(pad as usize)))?;
            drop(s);
            wal.flush_to(end)?;
        }
    }

    pub fn position(&self) -> Result<u64, SqlError> {
        self.inner.wal.end_lsn()
    }

    /// Bring the commits up to `lsn` to disk, together with those that others
    /// have logged meanwhile. After a failure only recovery can tell which
    /// of them survive, so nobody may go on.
    pub fn settle(&self, lsn: u64) -> Result<(), SqlError> {
        let _waiting = self.inner.pool.waits().begin();
        self.inner.wal.flush_to(lsn).map_err(|e| {
            if let Ok(mut s) = self.inner.state.lock() { s.failed = true; }
            self.inner.available.notify_all();
            SqlError::new("08007", "transaction resolution unknown".to_string()).with_detail(e.message)
        })
    }

    /// Abort can leave buffered records. Never advertise those before sync.
    pub fn durable(&self) -> Result<u64, SqlError> {
        let end = self.position()?;
        self.inner.wal.flush_to(end)?;
        Ok(end)
    }

    pub fn prune(&self, keep: u64) -> Result<u64, SqlError> {
        let db = &self.inner;
        let before = db.redo.load(Ordering::Acquire).min(keep);
        let size = db.options.segment_size.max(1);
        // While a checkpoint is due, every commit asks.
        if before / size > db.pruned.load(Ordering::Acquire) / size {
            db.wal.prune(before)?;
            db.pruned.store(before, Ordering::Release);
        }
        Ok(before)
    }

    /// Promotion holds the engine reservation. Preserve the full-image
    /// horizon at least through the last received record.
    pub fn promote(&self) -> Result<(), SqlError> {
        let db = &self.inner;
        let mut s = db.lock()?;
        db.horizon(&mut s)?;
        // What a heap knows of the room in its pages is from before.
        let rels: Vec<u32> = s.heaps.keys().copied().collect();
        for rel in rels { s.heaps.insert(rel, Arc::new(Heap::new(db.pool.clone(), rel))); }
        s.eligible = None;
        s.replica = false;
        s.behind = false;
        s.touched = None;
        db.gate.keep(u64::MAX);
        db.running.follow(false);
        db.running.forget(db.running.next());
        Ok(())
    }

    /// Log a whole range that the primary sent and repeat it. The caller holds
    /// the installer lease. `promise` makes the end of the range the position
    /// that a restart keeps; it is called once, when the range is on disk.
    /// While the standby is `behind`, more follows at once, and `tend` puts
    /// off its restart points.
    ///
    /// After an error the store is offline until it is opened again: that cuts
    /// the log at the last promise, and the pages have nothing from behind it.
    pub fn install(&self, range: &mut Range, behind: bool, promise: &(dyn Fn() -> Result<(), SqlError> + Sync))
        -> Result<Installed, SqlError> {
        let db = &self.inner;
        let (present, touched) = {
            let mut s = db.lock()?;
            if !s.replica || s.active.is_some() || self.position()? != range.start() { return Err(offline()); }
            s.behind = behind;
            (s.heaps.keys().copied().collect(), s.touched.take())
        };
        let done = self.take_in(range, present, touched, behind, promise);
        if done.is_err() {
            if let Ok(mut s) = db.state.lock() { s.failed = true; }
            db.available.notify_all();
        }
        done
    }

    fn take_in(&self, range: &mut Range, mut present: BTreeSet<u32>, touched: Option<touched::Touched>, behind: bool,
        promise: &(dyn Fn() -> Result<(), SqlError> + Sync))
        -> Result<Installed, SqlError> {
        let db = &self.inner;
        let (summary, end) = (range.summary(), range.end());
        let mut handler = recovery::Restart::following(&db.pool, &mut present);
        handler.touched = touched;
        let long = end.saturating_sub(range.start()) > redo::SHORT as u64;
        match range.pieces() {
            // The disk and the pages are busy at the same time.
            Some(pieces) if long => std::thread::scope(|scope| {
                let write = move || {
                    let logged = db.write_log(pieces, end, summary.needed, promise);
                    if logged.is_err() { db.gate.fail(); }
                    logged
                };
                let log = std::thread::Builder::new().spawn_scoped(scope, write).ok();
                // Without a thread one comes after the other.
                if log.is_none() { write()?; }
                let mut again = wal::Repeat::new(&db.dir, db.options.segment_size);
                let mut redone = Ok(());
                for piece in pieces {
                    redone = db.repeat(&mut again, piece, &mut handler);
                    if redone.is_err() { break; }
                }
                if let Some(log) = log { log.join().unwrap_or_else(|_| Err(offline()))?; }
                redone
            }),
            _ => {
                range.each(&mut |piece| db.wal.append_checked(piece).map(|end| db.gate.logged(end)))?;
                db.wal.flush_to(end)?;
                promise()?;
                db.wal.adopt(summary.needed)?;
                db.gate.keep(end);
                let mut again = wal::Repeat::new(&db.dir, db.options.segment_size);
                range.each(&mut |piece| db.repeat(&mut again, piece, &mut handler))
            }
        }.map_err(|e| handler.failure(e))?;
        handler.flush()?;
        let (allocated, defined, next_rel) = (handler.next_rel > FIRST_REL, handler.defined, handler.next_rel.max(summary.next_rel));
        let touched = handler.touched.take();
        drop(handler);
        db.running.reach(summary.next_xid);
        // After promotion a primary restart expects registered files
        // to exist. Make new directory entries durable before that switch.
        if allocated { db.sync_base()?; }
        let mut s = db.lock()?;
        s.next_rel = s.next_rel.max(next_rel);
        s.horizon = end;
        s.touched = touched;
        // The sequences may have moved on. Nobody advances them here.
        s.counters.clear();
        db.pool.set_redo_lsn(end);
        if defined {
            // The engine opens them again with their new definitions.
            s.trees.clear();
            let (heaps, names, fills) = registry(&db.pool, &mut present, s.next_rel, &s.fills)?;
            s.heaps = heaps;
            s.names = names;
            s.fills = fills;
            s.entries = None;
        }
        // The commit time covers all that is installed, which recovery always
        // repeats from this checkpoint.
        if let Some(at) = summary.checkpoint { s.eligible = Some((at, db.wal.last_commit()?)); }
        s.behind = behind;
        Ok(Installed { defined })
    }
}

impl Shared {
    /// Bring a range to the log and the disk, and promise it. What it needs
    /// is in the control file before a page can reach its file.
    fn write_log(&self, pieces: &[Checked], end: u64, needed: u64, promise: &(dyn Fn() -> Result<(), SqlError> + Sync)) -> Result<(), SqlError> {
        for piece in pieces { self.gate.logged(self.wal.append_checked(piece)?); }
        self.wal.flush_to(end)?;
        promise()?;
        self.wal.adopt(needed)?;
        self.gate.keep(end);
        Ok(())
    }

    fn repeat(&self, again: &mut wal::Repeat, piece: &Checked, handler: &mut recovery::Restart<'_>) -> Result<(), SqlError> {
        let mut records = piece.records();
        while let Some((start, end, view)) = records.step()? {
            if matches!(&view.body, Body::Other(Kind::Compensation { .. })) {
                // It names a record before it, which is read from the log.
                self.gate.await_logged(piece.end())?;
                self.wal.write_out(piece.end())?;
            }
            again.step(start, end, &view, handler)?;
        }
        Ok(())
    }

    /// Bring all pages to disk, so that recovery can start at the primary's
    /// last checkpoint, if there is a new one. This goes on beside the
    /// installation of further log: a page that has changes from after the
    /// checkpoint has its image after it too, and the gate holds it back until
    /// a restart keeps those changes. False if there was nothing to do.
    pub(crate) fn restart(&self) -> Result<bool, SqlError> {
        let _serial = self.checkpointer.lock().map_err(|_| offline())?;
        let (at, commit_time, rels) = {
            let s = self.lock()?;
            let Some((at, commit_time)) = s.eligible else { return Ok(false) };
            let most = self.options.checkpoint_bytes.saturating_mul(PUT_OFF);
            let log = self.wal.end_lsn()?.saturating_sub(self.redo.load(Ordering::Acquire));
            if !s.replica || s.behind && log < most { return Ok(false); }
            let rels: BTreeSet<u32> = s.heaps.keys().copied().collect();
            (at, commit_time, rels)
        };
        let mut pages: Vec<(u32, u32)> = self.pool.dirty_pages().into_iter().map(|(key, _)| key).collect();
        // In the order of the files.
        pages.sort_unstable();
        self.pool.flush_pages(&pages)?;
        self.pool.sync_files(&|rel| rels.contains(&rel))?;
        self.sync_base()?;
        self.wal.restart_from(&Control::at(at, at, commit_time))?;
        self.redo.store(at, Ordering::Release);
        let mut s = self.lock()?;
        s.base = at;
        s.checkpoint = at;
        // Another one may have come meanwhile.
        if s.eligible.map_or(false, |(newest, _)| newest == at) { s.eligible = None; }
        Ok(true)
    }
}

impl Store {
    /// Where recovery would start now.
    pub fn restarts_at(&self) -> u64 { self.inner.redo.load(Ordering::Acquire) }
}
