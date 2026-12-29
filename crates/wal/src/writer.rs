//! Leader-follower group commit. Only one thread writes to the files, but
//! appends can run throughout disk I/O, and the next one can write while the
//! last ones still sync (`pace` says when). Whoever finds a writer at work, or
//! a sync that covers its records, waits at a bell of its own. When a sync is
//! done, whoever did it says to each of them how that went, and a writer that
//! is done names the next. So those who wake up don't all need the mutex,
//! which whoever appends would have to wait for.
//!
//! Syncs may end in any order, but `flushed` moves over them in the order of
//! the log. So nobody relies on a record while one before it can still be lost.
use crate::{advance, corrupt, invalid, io_error, no_memory, Checked, Control, Feature, Kind, Lsn, PageFrame, Reader, Record, MAX_RECORD};
use crate::pace::{Pace, Step};
use crate::segment::{Segments, DEFAULT_SEGMENT_SIZE};
use std::collections::VecDeque;
use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use types::SqlError;

/// How much may be in the files but not synced when more records make room for
/// themselves. A load writes far more than one batch before its commit, and a
/// sync for each would only make it wait.
const UNSYNCED: u64 = 16 * 1024 * 1024;

/// So much is worth a sync by the thread that `follow`s the log, and so much
/// may be on its way to the disk before a load waits for it. A commit of
/// somebody else can have to wait for all of that.
const WORTH: u64 = 4 * 1024 * 1024;
const FAR: u64 = 48 * 1024 * 1024;

/// On a disk that is quick, a commit that is alone waits this long for others.
const GATHER_US: u64 = 75;

/// What a waiter is told.
enum News {
    /// Its records are where it wants them.
    Done,
    /// It is the writer now.
    Lead,
    /// Something changed for the writer that waits to begin.
    Look,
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

    /// Wait until it rings, but no longer than `most`.
    fn pause(&self, most: Option<Duration>) {
        let Some(most) = most else { self.listen(); return; };
        let news = self.news.lock().unwrap_or_else(|e| e.into_inner());
        if news.is_none() { drop(self.rung.wait_timeout(news, most)); }
    }
}

struct Waiter {
    lsn: Lsn,
    durable: bool,
    bell: Arc<Bell>,
}

/// Memory of the log's buffer up to this size is used again.
const SPARE: usize = 1024 * 1024;

/// A commit decision of either version, recognised by kind, not size.
fn decision(kind: &Kind) -> bool {
    matches!(kind, Kind::Commit | Kind::CommitAt(_) | Kind::Abort)
}

/// A sync at work.
struct Flight {
    number: u64,
    /// It covers the log up to here.
    target: Lsn,
    /// Whether no other has been at work since it began.
    alone: bool,
    done: bool,
}

struct State {
    // The records from `written` to `end`.
    pending: Vec<u8>,
    // Empty, with the memory of what was written last. Otherwise `pending`
    // would grow from nothing after each write, and copy itself each time.
    spare: Vec<u8>,
    end: Lsn,
    // Up to here the log is on disk for good.
    flushed: Lsn,
    // Up to here it is in the files. The part behind `flushed` can still be
    // lost, so only `append` cares.
    written: Lsn,
    // Somebody writes, or was told to. Whoever waits does so for this one or
    // for a sync at work.
    writing: bool,
    // The syncs at work, in the order of the log, and when the last one began.
    flights: VecDeque<Flight>,
    begun: Option<Instant>,
    number: u64,
    // Files that no sync uses right now, with the start of their segment.
    idle: Vec<(Lsn, File)>,
    pace: Pace,
    // The writer, if it waits before its sync.
    ready: Option<Arc<Bell>>,
    // pending holds exactly one transaction decision and nothing else.
    lone: bool,
    waiting: Vec<Waiter>,
    failed: Option<SqlError>,
    calls: u64,
    // Timestamp of the last commit record through end (None: unknown or
    // a legacy commit). Archive recovery bounds time targets with it.
    last_commit: Option<u64>,
    // Whether a thread `follow`s the log.
    followed: bool,
    // Whoever writes takes it along and brings it back.
    open: Option<(Lsn, Arc<File>)>,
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

    /// Up to here the log is on disk, or a sync at work will bring it there.
    fn covered(&self) -> Lsn { self.flights.back().map_or(self.flushed, |f| f.target.max(self.flushed)) }

    /// Whether the end is so far ahead of the last sync that it is time for one.
    fn heavy(&self) -> bool { self.end.saturating_sub(self.covered()) > UNSYNCED }

    /// Whether there is enough in the files for a sync that nobody waits for.
    fn behind(&self) -> bool { self.written.saturating_sub(self.covered()) > WORTH }

    /// Whether whoever makes room has to sync the log itself.
    fn due(&self) -> bool { self.heavy() && !(self.followed && self.end.saturating_sub(self.flushed) <= FAR) }

    /// What to tell whom, now that something was written or synced. With `free`
    /// the writer is done, and the next one is told first, so that the disk is
    /// idle as briefly as possible. After a failure nobody writes.
    fn hand_on(&mut self, free: bool) -> Vec<(Arc<Bell>, News)> {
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
        if free {
            // One that needs a sync does the work of one that doesn't, too.
            // Those whose sync is at work only wait for it.
            let covered = self.covered();
            let next = late.iter().position(|w| w.durable && w.lsn > covered).or_else(|| late.iter().position(|w| !w.durable));
            self.writing = next.is_some();
            if let Some(next) = next { told.insert(0, (late.remove(next).bell, News::Lead)); }
        } else if let Some(bell) = &self.ready {
            told.insert(0, (bell.clone(), News::Look));
        }
        self.waiting = late;
        told
    }

    /// A sync of everything in the files begins.
    fn launch(&mut self) -> u64 {
        self.number = self.number.wrapping_add(1);
        for f in &mut self.flights { f.alone = false; }
        let alone = self.flights.is_empty();
        self.flights.push_back(Flight { number: self.number, target: self.written, alone, done: false });
        self.begun = Some(Instant::now());
        self.number
    }

    /// The sync with this number is done.
    fn land(&mut self, number: u64, took: Duration) {
        for f in &mut self.flights {
            if f.number == number {
                f.done = true;
                self.pace.note(f.alone, took);
            }
        }
        while self.flights.front().map_or(false, |f| f.done) {
            let Some(f) = self.flights.pop_front() else { return; };
            if self.failed.is_none() { self.flushed = self.flushed.max(f.target); }
        }
    }
}

fn ring_all(told: Vec<(Arc<Bell>, News)>) {
    for (bell, news) in told { bell.ring(news); }
}

/// The control file. Whoever has the lock may write it.
struct Published {
    last: Option<Control>,
    /// All bits that the log or the file has.
    needed: u64,
}

/// One per cluster. Share via Arc. Drop does no I/O, flush explicitly before shutdown.
pub struct Wal {
    pub(crate) segments: Segments,
    state: Mutex<State>,
    // There may be enough for whoever `follow`s the log.
    more: Condvar,
    control: Mutex<Published>,
    /// The features whose bits are on disk.
    needed: AtomicU64,
}

impl Wal {
    pub fn open(dir: &str) -> Result<Wal, SqlError> {
        Wal::with_segment_size(dir, DEFAULT_SEGMENT_SIZE)
    }

    /// The data directory must exist. Keep the segment size fixed for this cluster.
    pub fn with_segment_size(dir: &str, size: u64) -> Result<Wal, SqlError> {
        let segments = Segments::lock(dir, size)?;
        let control = Control::admit(dir)?;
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
        let mut needed = 0;
        while let Some((_, rec)) = reader.next_record()? {
            last = commit_time(&rec.kind, last);
            if let Kind::Needs(bits) = &rec.kind { needed |= *bits; }
        }
        let wal = Wal::resume(segments, reader.position(), last, control)?;
        wal.adopt(needed)?;
        Ok(wal)
    }

    pub(crate) fn resume(segments: Segments, end: Lsn, last_commit: Option<u64>, control: Option<Control>) -> Result<Wal, SqlError> {
        segments.repair(end)?;
        let needed = control.map_or(0, |c| c.needed);
        Ok(Wal {
            segments,
            state: Mutex::new(State {
                pending: Vec::new(), spare: Vec::new(), end, flushed: end, written: end, writing: false, waiting: Vec::new(), failed: None, calls: 0,
                flights: VecDeque::new(), begun: None, number: 0, idle: Vec::new(), pace: Pace::default(), ready: None, lone: false,
                last_commit, open: None, followed: false,
            }),
            more: Condvar::new(),
            control: Mutex::new(Published { last: control, needed }),
            needed: AtomicU64::new(needed),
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

    /// One step towards the next segment, and whether there was one to do. For
    /// a thread of its own, which calls it again and again. An error harms
    /// nothing: commits then take the disk space themselves.
    pub fn reserve(&self) -> Result<bool, SqlError> {
        let end = self.end_lsn()?;
        self.segments.reserve(end)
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

    /// Whether exactly one decision waits to be written, and nothing else.
    #[cfg(test)]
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

    /// Append two records in one step, so that no other comes between them:
    /// how to undo a change, and the change. Neither ends a transaction.
    /// Returns where the first one starts and ends, and where the second ends.
    pub fn append_two(&self, first: &Record, second: &Record) -> Result<(Lsn, Lsn, Lsn), SqlError> {
        if decision(&first.kind) || decision(&second.kind) { return Err(invalid("a commit is logged alone")); }
        let mut bytes = Vec::new();
        let len = first.encode_onto(&mut bytes)?;
        second.encode_onto(&mut bytes)?;
        let (start, end, _) = self.add(&bytes, None, None)?;
        Ok((start, advance(start, len)?, end))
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

    /// Append records as another server has logged them, at the place that they
    /// had there. Returns where they end.
    pub fn append_checked(&self, piece: &Checked) -> Result<Lsn, SqlError> {
        let end = self.add(piece.bytes(), None, Some(piece.start())).map_err(|e| {
            if e.code == "40001" { corrupt("received WAL does not follow") } else { e }
        })?.1;
        if let Some(time) = piece.committed() { self.lock()?.last_commit = time; }
        Ok(end)
    }

    /// Bring the log to the files up to `lsn`, so that it can be read there.
    /// It may still be lost.
    pub fn write_out(&self, lsn: Lsn) -> Result<(), SqlError> { self.write_to(lsn, false) }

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
        loop {
            let mut state = self.lock()?;
            if lsn > state.end {
                return Err(invalid("cannot flush past WAL end"));
            }
            if lsn <= state.reached(durable) { return Ok(()); }
            if state.writing || durable && lsn <= state.covered() {
                let bell = Arc::new(Bell::default());
                state.waiting.push(Waiter { lsn, durable, bell: bell.clone() });
                let ready = if durable { None } else { state.ready.clone() };
                drop(state);
                if let Some(writer) = ready { writer.ring(News::Look); }
                match bell.listen() {
                    News::Done => return Ok(()),
                    News::Failed(e) => return Err(e),
                    News::Lead | News::Look => {}
                }
            } else {
                state.writing = true;
                drop(state);
            }
            self.lead(durable)?;
        }
    }

    /// Write what has been appended by now, as the one that `writing` stands
    /// for, and sync it if somebody needs that. This covers the caller's own
    /// records, but a sync before it may still be at work afterwards.
    fn lead(&self, durable: bool) -> Result<(), SqlError> {
        let mut state = self.state.lock().map_err(|_| lock_error())?;
        if durable && state.lone && state.pace.quick() && state.flights.is_empty() {
            drop(state);
            std::thread::sleep(Duration::from_micros(GATHER_US));
            state = self.state.lock().map_err(|_| lock_error())?;
        }
        while durable && state.failed.is_none() {
            let ago = state.begun.map_or(Duration::MAX, |t| t.elapsed());
            let rest = match state.pace.step(state.flights.len(), ago) {
                Step::Go => break,
                Step::Pause(rest) => Some(rest),
                Step::Queue => None,
            };
            // Whoever only needs room for more records needn't wait for the disk.
            if state.waiting.iter().any(|w| !w.durable) {
                state = self.pour(state)?;
                let told = state.hand_on(false);
                drop(state);
                ring_all(told);
            } else {
                let bell = Arc::new(Bell::default());
                state.ready = Some(bell.clone());
                drop(state);
                bell.pause(rest);
            }
            state = self.state.lock().map_err(|_| lock_error())?;
            state.ready = None;
        }
        // A checkpoint can have failed since the last write.
        if state.failed.is_none() { state = self.pour(state)?; }
        let base = if durable || state.due() { state.open.as_ref().map(|(base, _)| *base) } else { None };
        let mut flight = None;
        if let Some(base) = base {
            if state.failed.is_none() {
                // It has to be open before the sync counts as begun: a later
                // one must not be able to hear of a failure first and alone.
                match self.handle(&mut state, base) {
                    Ok(file) => {
                        state.calls = state.calls.saturating_add(1);
                        flight = Some((base, file, state.launch()));
                    }
                    Err(e) => state.failed = Some(e),
                }
            }
        }
        // Where syncs don't overlap, the next one would only wake up to wait.
        let last = flight.is_some() && !state.pace.overlaps();
        let told = if last { Vec::new() } else { state.hand_on(true) };
        if state.followed && state.behind() { self.more.notify_one(); }
        let checked = state.check();
        drop(state);
        ring_all(told);
        let Some(flight) = flight else { return checked; };
        self.sync(flight, last)
    }

    /// Wait until much is in the files that no sync covers, and sync it. For a
    /// thread of its own, which calls it again and again: a load then goes on
    /// while the disk is busy. An error before the sync harms nothing, as
    /// whoever writes much then syncs it.
    pub fn follow(&self) -> Result<(), SqlError> {
        let mut state = self.lock()?;
        state.followed = true;
        // Full segments are on disk already, and only the last one isn't full.
        let size = self.segments.size.max(1);
        while state.failed.is_none() && (!state.behind() || state.written % size == 0) {
            state = self.more.wait(state).map_err(|_| lock_error())?;
        }
        state.check()?;
        let base = state.written.saturating_sub(state.written % size);
        let file = match self.handle(&mut state, base) {
            Ok(file) => file,
            Err(e) => { state.followed = false; return Err(e); }
        };
        state.calls = state.calls.saturating_add(1);
        let number = state.launch();
        drop(state);
        self.sync((base, file, number), false)
    }

    /// Do a sync that was launched. With `last`, the caller is the writer still.
    fn sync(&self, (base, file, number): (Lsn, File, u64), last: bool) -> Result<(), SqlError> {
        let start = Instant::now();
        let synced = file.sync_data();
        let took = start.elapsed();
        let mut state = self.state.lock().map_err(|_| lock_error())?;
        if let Err(e) = synced {
            if state.failed.is_none() { state.failed = Some(io_error(e)); }
        }
        state.land(number, took);
        state.idle.push((base, file));
        let told = state.hand_on(last);
        let checked = state.check();
        drop(state);
        ring_all(told);
        checked
    }

    /// A file for a sync of the segment at `base` that no other sync uses.
    fn handle(&self, state: &mut State, base: Lsn) -> Result<File, SqlError> {
        state.idle.retain(|(start, _)| *start == base);
        match state.idle.pop() {
            Some((_, file)) => Ok(file),
            None => self.segments.handle(base),
        }
    }

    /// Write what is pending to the files. Only the writer does this, so the
    /// records stay in order while the mutex is free for those that append.
    fn pour<'a>(&'a self, mut state: MutexGuard<'a, State>) -> Result<MutexGuard<'a, State>, SqlError> {
        if state.pending.is_empty() { return Ok(state); }
        let start = state.written;
        let target = state.end;
        let spare = std::mem::take(&mut state.spare);
        let mut batch = std::mem::replace(&mut state.pending, spare);
        state.lone = false;
        let mut open = state.open.take();
        drop(state);
        let mut calls = 0;
        let result = self.segments.write(&mut open, start, &batch, &mut calls);
        let mut state = self.state.lock().map_err(|_| lock_error())?;
        state.calls = state.calls.saturating_add(calls);
        state.open = open;
        if batch.capacity() <= SPARE {
            batch.clear();
            state.spare = batch;
        }
        match result {
            Ok(()) => state.written = target,
            Err(e) => if state.failed.is_none() { state.failed = Some(e); },
        }
        Ok(state)
    }

    /// Whether data may have this form.
    pub fn has(&self, feature: Feature) -> bool { self.needed() & feature.bit() != 0 }

    /// The bits of all features that are in use.
    pub fn needed(&self) -> u64 { self.needed.load(Ordering::Acquire) }

    /// Make it durable that data may have this form from now on: a record in
    /// the log, a sync, the control file. A crash in between leaves a bit
    /// without a use, which harms nothing. After an error nothing may have the
    /// form, and the next call tries all of it again.
    ///
    /// This takes none but the log's own locks.
    pub fn need(&self, feature: Feature) -> Result<(), SqlError> {
        if self.has(feature) { return Ok(()); }
        crate::supported(feature.bit())?;
        // Kept until the end: a checkpoint from after the record would be
        // published without the bit.
        let mut control = self.control.lock().map_err(|_| lock_error())?;
        if self.has(feature) { return Ok(()); }
        let end = self.append(&Record::new(0, 0, Kind::Needs(feature.bit())))?;
        control.needed |= feature.bit();
        self.flush_to(end)?;
        self.mark(&mut control)
    }

    /// The log has these features on disk, as another server or an earlier run
    /// has logged them.
    pub fn adopt(&self, needed: u64) -> Result<(), SqlError> {
        if needed & !self.needed() == 0 { return Ok(()); }
        let mut control = self.control.lock().map_err(|_| lock_error())?;
        control.needed |= needed;
        self.mark(&mut control)
    }

    /// Bring the bits to the control file. A new cluster that has none yet gets
    /// them with its first checkpoint; until then recovery reads all of the log.
    fn mark(&self, control: &mut Published) -> Result<(), SqlError> {
        if let Some(last) = control.last {
            let next = Control { clean_shutdown: false, needed: control.needed, ..last };
            next.write(&self.segments.dir)?;
            control.last = Some(next);
        }
        self.needed.fetch_or(control.needed, Ordering::Release);
        Ok(())
    }

    /// Replace the control file. Its features are those that are known here,
    /// whatever `control` says. The caller has flushed the log and the pages
    /// that recovery from there relies on.
    pub fn restart_from(&self, control: &Control) -> Result<(), SqlError> {
        let mut held = self.control.lock().map_err(|_| lock_error())?;
        let next = Control { needed: held.needed, noted: held.last.map_or(0, |c| c.noted), ..*control };
        next.write(&self.segments.dir)?;
        held.last = Some(next);
        Ok(())
    }

    pub(crate) fn publish(&self, control: &Control) -> Result<(), SqlError> {
        if let Err(e) = self.restart_from(control) {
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
        State { pending: Vec::new(), spare: Vec::new(), end: 100, flushed, written, writing: true, waiting, failed: None, calls: 0,
            flights: VecDeque::new(), begun: None, number: 0, idle: Vec::new(), pace: Pace::default(), ready: None, lone: false,
            last_commit: None, open: None, followed: false }
    }

    /// `Done` as D, `Lead` as L, `Look` as K and `Failed` as F.
    fn letters(told: &[(Arc<Bell>, News)]) -> String {
        told.iter().map(|(_, n)| match n { News::Done => 'D', News::Lead => 'L', News::Look => 'K', News::Failed(_) => 'F' }).collect()
    }

    #[test]
    fn those_too_late_get_a_writer() {
        let all = vec![waiter(10, true), waiter(60, true), waiter(20, true), waiter(70, true)];
        let second = all.get(1).map(|w| w.bell.clone());
        let mut s = state(50, 50, all);
        let told = s.hand_on(true);
        assert!(letters(&told) == "LDD");
        assert!(told.first().zip(second).map_or(false, |(t, b)| Arc::ptr_eq(&t.0, &b)));
        assert!(s.writing && s.waiting.iter().map(|w| w.lsn).collect::<Vec<_>>() == vec![70]);
        s.flushed = 100;
        assert!(letters(&s.hand_on(true)) == "D");
        assert!(!s.writing && s.waiting.is_empty());
        assert!(s.hand_on(true).is_empty() && !s.writing);
    }

    #[test]
    fn in_the_files_is_not_on_disk() {
        // The records of all are written, but not synced.
        let mut s = state(0, 100, vec![waiter(40, false), waiter(40, true)]);
        assert!(letters(&s.hand_on(true)) == "LD" && s.writing);
        // Whoever needs a sync goes before one that only needs the room.
        let mut s = state(0, 0, vec![waiter(40, false), waiter(40, true)]);
        assert!(letters(&s.hand_on(true)) == "L");
        assert!(s.waiting.iter().map(|w| w.durable).collect::<Vec<_>>() == vec![false]);
    }

    #[test]
    fn a_failure_reaches_everybody() {
        let mut s = state(50, 50, vec![waiter(10, true), waiter(60, true), waiter(60, false)]);
        s.failed = Some(lock_error());
        // Even whose records may be on disk: nobody can rely on that disk.
        assert!(letters(&s.hand_on(true)) == "FFF");
        assert!(!s.writing && s.waiting.is_empty());
    }

    /// Two syncs at work: the later one ends first, and that is no news to
    /// anybody until the earlier one has ended too.
    #[test]
    fn syncs_count_in_the_order_of_the_log() {
        let mut s = state(0, 40, vec![waiter(30, true), waiter(60, true), waiter(90, true)]);
        let first = s.launch();
        s.written = 70;
        let second = s.launch();
        // Only the one that no sync covers has to write.
        assert!(s.covered() == 70 && letters(&s.hand_on(true)) == "L" && s.waiting.len() == 2);
        s.land(second, Duration::from_millis(1));
        assert!(s.flushed == 0 && s.hand_on(false).is_empty());
        s.land(first, Duration::from_millis(2));
        assert!(s.flushed == 70 && letters(&s.hand_on(false)) == "DD" && s.flights.is_empty());
    }

    #[test]
    fn a_failed_sync_takes_the_later_ones_with_it() {
        let mut s = state(0, 40, vec![waiter(60, true)]);
        let first = s.launch();
        s.written = 70;
        let second = s.launch();
        s.land(second, Duration::from_millis(1));
        s.failed = Some(lock_error());
        s.land(first, Duration::from_millis(1));
        assert!(s.flushed == 0 && letters(&s.hand_on(false)) == "F");
    }

    #[test]
    fn a_waiting_writer_hears_of_a_free_disk() {
        let mut s = state(0, 40, vec![waiter(30, true)]);
        let first = s.launch();
        let bell = Arc::new(Bell::default());
        s.ready = Some(bell.clone());
        s.land(first, Duration::from_millis(1));
        assert!(letters(&s.hand_on(false)) == "KD" && s.writing);
    }
}
