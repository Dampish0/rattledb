//! Leader-follower group commit. Only one thread writes, but appends can run
//! throughout disk I/O. Whoever finds a writer at work waits at a bell of its
//! own. When the writer is done, it says to each of them how that went, and to
//! one whose records came too late that it writes next. So those who wake up
//! don't all need the mutex, which whoever appends would have to wait for.
use crate::{advance, corrupt, invalid, no_memory, Control, Kind, Lsn, PageFrame, Reader, Record, MAX_RECORD};
use crate::segment::{Segments, DEFAULT_SEGMENT_SIZE};
use std::fs::File;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use types::SqlError;

/// How much may be in the files but not synced when more records make room for
/// themselves. A load writes far more than one batch before its commit, and a
/// sync for each would only make it wait.
const UNSYNCED: u64 = 16 * 1024 * 1024;

/// What a waiter is told.
enum News {
    /// Its records are where it wants them.
    Done,
    /// It is the writer now.
    Lead,
    Failed(SqlError),
}

/// Where one thread waits. Only it and the writer that rings use the mutex.
#[derive(Default)]
struct Bell {
    news: Mutex<Option<News>>,
    rung: Condvar,
}

impl Bell {
    fn ring(&self, news: News) {
        // Rattle aborts on panic, so the mutex is never poisoned.
        *self.news.lock().unwrap_or_else(|e| e.into_inner()) = Some(news);
        self.rung.notify_one();
    }

    fn listen(&self) -> News {
        let mut news = self.news.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(told) = news.take() { return told; }
            news = self.rung.wait(news).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct Waiter {
    lsn: Lsn,
    durable: bool,
    bell: Arc<Bell>,
}

struct State {
    // The records from `written` to `end`.
    pending: Vec<u8>,
    end: Lsn,
    // Up to here the log is on disk for good.
    flushed: Lsn,
    // Up to here it is in the files. The part behind `flushed` can still be
    // lost, so only `append` cares.
    written: Lsn,
    // Somebody writes, or was told to. Only then can anybody wait.
    writing: bool,
    waiting: Vec<Waiter>,
    failed: Option<SqlError>,
    calls: u64,
    // Timestamp of the last commit record through end (None: unknown or
    // a legacy commit). Archive recovery bounds time targets with it.
    last_commit: Option<u64>,
    // pending holds exactly one transaction decision and nothing else.
    lone: bool,
    // Whoever writes takes it along and brings it back.
    open: Option<(Lsn, File)>,
}

/// A commit decision of either version, recognised by kind, not size.
fn decision(kind: &Kind) -> bool {
    matches!(kind, Kind::Commit | Kind::CommitAt(_) | Kind::Abort)
}

fn commit_time(kind: &Kind, prior: Option<u64>) -> Option<u64> {
    match kind {
        Kind::CommitAt(t) => Some(*t),
        Kind::Commit => None,
        _ => prior,
    }
}

fn lock_error() -> SqlError {
    SqlError::new("XX000", "cannot lock WAL state".to_string())
}

impl State {
    fn check(&self) -> Result<(), SqlError> {
        match &self.failed {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    fn reached(&self, durable: bool) -> Lsn { if durable { self.flushed } else { self.written } }

    /// The writer is done: what to tell whom, the next writer first, so that
    /// the disk is idle as briefly as possible. After a failure nobody writes.
    fn hand_on(&mut self) -> Vec<(Arc<Bell>, News)> {
        let mut told = Vec::new();
        let mut late = Vec::new();
        for w in std::mem::take(&mut self.waiting) {
            if let Some(e) = &self.failed {
                told.push((w.bell, News::Failed(e.clone())));
            } else if w.lsn <= self.reached(w.durable) {
                told.push((w.bell, News::Done));
            } else {
                late.push(w);
            }
        }
        // One that needs a sync does the work of one that doesn't, too.
        let next = late.iter().position(|w| w.durable).unwrap_or(0);
        self.writing = !late.is_empty();
        if self.writing { told.insert(0, (late.remove(next).bell, News::Lead)); }
        self.waiting = late;
        told
    }
}

/// One per cluster. Share via Arc. Drop does no I/O, flush explicitly before shutdown.
pub struct Wal {
    pub(crate) segments: Segments,
    state: Mutex<State>,
}

impl Wal {
    pub fn open(dir: &str) -> Result<Wal, SqlError> {
        Wal::with_segment_size(dir, DEFAULT_SEGMENT_SIZE)
    }

    /// The data directory must exist. Keep the segment size fixed for this cluster.
    pub fn with_segment_size(dir: &str, size: u64) -> Result<Wal, SqlError> {
        let segments = Segments::lock(dir, size)?;
        let control = Control::read(dir)?;
        let from = control.map_or(0, |c| c.checkpoint_lsn);
        let mut reader = Reader::with_segment_size(dir, from, size)?;
        // A new cluster has committed nothing before its first record.
        let mut last = control.map_or(Some(0), |c| c.commit_time);
        if let Some(c) = control {
            match reader.next_record()? {
                Some((_, Record { kind: Kind::Checkpoint { redo_lsn, .. }, .. })) if redo_lsn == c.redo_lsn => {}
                _ => return Err(corrupt("missing WAL checkpoint")),
            }
        }
        while let Some((_, rec)) = reader.next_record()? { last = commit_time(&rec.kind, last); }
        Wal::resume(segments, reader.position(), last)
    }

    pub(crate) fn resume(segments: Segments, end: Lsn, last_commit: Option<u64>) -> Result<Wal, SqlError> {
        segments.repair(end)?;
        Ok(Wal {
            segments,
            state: Mutex::new(State {
                pending: Vec::new(), end, flushed: end, written: end, writing: false, waiting: Vec::new(), failed: None, calls: 0,
                last_commit, lone: false, open: None,
            }),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, SqlError> {
        let state = self.state.lock().map_err(|_| lock_error())?;
        state.check()?;
        Ok(state)
    }

    /// The exclusive end including records still in memory.
    pub fn end_lsn(&self) -> Result<Lsn, SqlError> {
        Ok(self.lock()?.end)
    }

    /// Caller holds the replication registry lock across the retention decision.
    pub fn prune(&self, before: Lsn) -> Result<(), SqlError> {
        self.segments.prune(before)
    }

    pub fn flushed_lsn(&self) -> Result<Lsn, SqlError> {
        Ok(self.lock()?.flushed)
    }

    /// Number of segment sync_data calls by completed writer batches since open.
    pub fn sync_count(&self) -> Result<u64, SqlError> {
        Ok(self.lock()?.calls)
    }

    /// Commit timestamp of the last commit record appended or found at
    /// open, including records not yet flushed. None means unknown.
    pub fn last_commit(&self) -> Result<Option<u64>, SqlError> {
        Ok(self.lock()?.last_commit)
    }

    /// Whether the next flush leader gives a lone decision its batching window.
    pub(crate) fn lone_decision(&self) -> Result<bool, SqlError> {
        Ok(self.lock()?.lone)
    }

    /// Return the exclusive end. Backpressure writes older records if necessary.
    pub fn append(&self, rec: &Record) -> Result<Lsn, SqlError> {
        self.append_frame(rec, None)
    }

    pub(crate) fn append_frame(&self, rec: &Record, expected: Option<Lsn>) -> Result<Lsn, SqlError> {
        Ok(self.append_noting(rec, expected)?.1)
    }

    /// Return where the record starts and its exclusive end.
    pub fn append_at(&self, rec: &Record) -> Result<(Lsn, Lsn), SqlError> {
        let (start, end, _) = self.append_noting(rec, None)?;
        Ok((start, end))
    }

    /// The record's start and end, and the last commit time through it,
    /// sampled atomically with the append (for the checkpoint's control file).
    pub(crate) fn append_noting(&self, rec: &Record, expected: Option<Lsn>) -> Result<(Lsn, Lsn, Option<u64>), SqlError> {
        self.add(&rec.encode()?, Some(&rec.kind), expected)
    }

    /// `append` for a page's record that is encoded already.
    pub fn append_page(&self, frame: &PageFrame) -> Result<Lsn, SqlError> {
        Ok(self.add(frame.bytes(), None, None)?.1)
    }

    /// Append an encoded record. `kind` may be left out if it doesn't end
    /// a transaction.
    fn add(&self, bytes: &[u8], kind: Option<&Kind>, expected: Option<Lsn>) -> Result<(Lsn, Lsn, Option<u64>), SqlError> {
        loop {
            let mut state = self.lock()?;
            let start = state.end;
            if let Some(at) = expected {
                if at != start {
                    return Err(SqlError::new("40001", "WAL advanced during checkpoint snapshot".to_string()));
                }
            }
            let end = advance(start, bytes.len())?;
            if !state.pending.is_empty() && state.pending.len().saturating_add(bytes.len()) > MAX_RECORD {
                drop(state);
                self.write_to(start, false)?;
                continue;
            }
            state.pending.try_reserve(bytes.len()).map_err(|_| no_memory())?;
            state.lone = state.pending.is_empty() && kind.map_or(false, decision);
            state.pending.extend_from_slice(bytes);
            state.end = end;
            if let Some(kind) = kind { state.last_commit = commit_time(kind, state.last_commit); }
            return Ok((start, end, state.last_commit));
        }
    }

    /// Synchronous commits share a flush. For async commits, drive flush_to
    /// periodically as well as at page writeback and shutdown.
    pub fn commit(&self, xid: u64, prev_lsn: Lsn, sync: bool) -> Result<Lsn, SqlError> {
        let end = self.append(&Record::new(xid, prev_lsn, Kind::Commit))?;
        if sync {
            self.flush_to(end)?;
        }
        Ok(end)
    }

    /// Durability barrier for both commit and page writeback. A failed write or
    /// sync is terminal for this handle, including callers already waiting.
    pub fn flush_to(&self, lsn: Lsn) -> Result<(), SqlError> { self.write_to(lsn, true) }

    /// Bring the log to the files up to `lsn`, and with `durable` to disk.
    /// Without it nobody may rely on the records yet: `flushed` stays where it
    /// is, unless so much has come together that it is time for a sync.
    fn write_to(&self, lsn: Lsn, durable: bool) -> Result<(), SqlError> {
        let mut state = self.lock()?;
        if lsn > state.end {
            return Err(invalid("cannot flush past WAL end"));
        }
        if lsn <= state.reached(durable) { return Ok(()); }
        if state.writing {
            let bell = Arc::new(Bell::default());
            state.waiting.push(Waiter { lsn, durable, bell: bell.clone() });
            drop(state);
            match bell.listen() {
                News::Done => return Ok(()),
                News::Failed(e) => return Err(e),
                News::Lead => {}
            }
        } else {
            state.writing = true;
            drop(state);
        }
        self.lead(durable)
    }

    /// Write what has been appended by now, as the one that `writing` stands
    /// for. That covers the caller's own records.
    fn lead(&self, durable: bool) -> Result<(), SqlError> {
        let mut state = self.state.lock().map_err(|_| lock_error())?;
        // Give a lone decision a short opportunity to collect other committers.
        if state.lone {
            drop(state);
            std::thread::sleep(Duration::from_micros(75));
            state = self.state.lock().map_err(|_| lock_error())?;
        }
        // A checkpoint can have failed since the last write.
        if state.failed.is_none() {
            let start = state.written;
            let target = state.end;
            let sync = durable || target.saturating_sub(state.flushed) > UNSYNCED;
            let batch = std::mem::take(&mut state.pending);
            state.lone = false;
            let mut open = state.open.take();
            drop(state);
            let mut calls = 0;
            let result = self.segments.write(&mut open, start, &batch, sync, &mut calls);
            state = self.state.lock().map_err(|_| lock_error())?;
            state.calls = state.calls.saturating_add(calls);
            state.open = open;
            match result {
                Ok(()) => {
                    state.written = target;
                    if sync { state.flushed = target; }
                }
                Err(e) => state.failed = Some(e),
            }
        }
        let told = state.hand_on();
        let checked = state.check();
        drop(state);
        for (bell, news) in told { bell.ring(news); }
        checked
    }

    pub(crate) fn publish(&self, control: &Control) -> Result<(), SqlError> {
        if let Err(e) = control.write(&self.segments.dir) {
            let mut state = self.state.lock().map_err(|_| lock_error())?;
            // Whoever waits hears of it from the writer.
            state.failed = Some(e.clone());
            return Err(e);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiter(lsn: Lsn, durable: bool) -> Waiter { Waiter { lsn, durable, bell: Arc::new(Bell::default()) } }

    fn state(flushed: Lsn, written: Lsn, waiting: Vec<Waiter>) -> State {
        State { pending: Vec::new(), end: 100, flushed, written, writing: true, waiting, failed: None, calls: 0,
            last_commit: None, lone: false, open: None }
    }

    /// `Done` as D, `Lead` as L and `Failed` as F.
    fn letters(told: &[(Arc<Bell>, News)]) -> String {
        told.iter().map(|(_, n)| match n { News::Done => 'D', News::Lead => 'L', News::Failed(_) => 'F' }).collect()
    }

    #[test]
    fn those_too_late_get_a_writer() {
        let all = vec![waiter(10, true), waiter(60, true), waiter(20, true), waiter(70, true)];
        let second = all.get(1).map(|w| w.bell.clone());
        let mut s = state(50, 50, all);
        let told = s.hand_on();
        assert!(letters(&told) == "LDD");
        assert!(told.first().zip(second).map_or(false, |(t, b)| Arc::ptr_eq(&t.0, &b)));
        assert!(s.writing && s.waiting.iter().map(|w| w.lsn).collect::<Vec<_>>() == vec![70]);
        s.flushed = 100;
        assert!(letters(&s.hand_on()) == "D");
        assert!(!s.writing && s.waiting.is_empty());
        assert!(s.hand_on().is_empty() && !s.writing);
    }

    #[test]
    fn in_the_files_is_not_on_disk() {
        // The records of all are written, but not synced.
        let mut s = state(0, 100, vec![waiter(40, false), waiter(40, true)]);
        assert!(letters(&s.hand_on()) == "LD" && s.writing);
        // Whoever needs a sync goes before one that only needs the room.
        let mut s = state(0, 0, vec![waiter(40, false), waiter(40, true)]);
        assert!(letters(&s.hand_on()) == "L");
        assert!(s.waiting.iter().map(|w| w.durable).collect::<Vec<_>>() == vec![false]);
    }

    #[test]
    fn a_failure_reaches_everybody() {
        let mut s = state(50, 50, vec![waiter(10, true), waiter(60, true), waiter(60, false)]);
        s.failed = Some(lock_error());
        // Even whose records may be on disk: nobody can rely on that disk.
        assert!(letters(&s.hand_on()) == "FFF");
        assert!(!s.writing && s.waiting.is_empty());
    }
}
