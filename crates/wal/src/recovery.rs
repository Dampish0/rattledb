//! Serial analysis, redo and restartable logical undo. See docs/wal.md.
use crate::{corrupt, invalid, no_memory, Body, Control, Kind, Lsn, Reader, Record, View, Wal, DEFAULT_SEGMENT_SIZE};
use crate::reader::Past;
use crate::scan::Scan;
use crate::segment::Segments;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use types::SqlError;

/// Page changes must check page LSN before applying. Logical changes and their
/// inverses must be repeatable. A failed callback stops recovery immediately.
pub trait RecoveryHandler {
    /// The log up to `lsn` is on disk, but where it ends isn't known yet.
    fn redo(&mut self, lsn: Lsn, record: &View<'_>) -> Result<(), SqlError>;
    fn undo(&mut self, lsn: Lsn, record: &Record) -> Result<(), SqlError>;

    /// Everything has been given to `redo`. A handler that puts work off
    /// finishes it here: the log isn't changed before that has succeeded.
    fn redone(&mut self) -> Result<(), SqlError> { Ok(()) }

    /// Optional redo-only page operation for a logical inverse. Generate
    /// this from the record alone, as preceding inverses may be buffered.
    /// It precedes the CLR and must tolerate replay without that CLR.
    fn compensation_redo(&mut self, _record: &Record) -> Result<Option<Kind>, SqlError> {
        Ok(None)
    }

    /// Override when an inverse writes pages. Use clr_lsn for their WAL rule
    /// and page LSN check. The default suits idempotent logical handlers.
    fn compensate(&mut self, clr_lsn: Lsn, original_lsn: Lsn, record: &Record) -> Result<(), SqlError> {
        self.undo(original_lsn, record)
    }
}

/// Transaction counts reflect analysis, before appending recovery's aborts.
#[derive(Debug)]
pub struct RecoveryReport {
    pub analyzed: u64,
    pub redone: u64,
    pub undone: u64,
    pub replayed_clrs: u64,
    pub committed: u64,
    pub aborted: u64,
    pub in_flight: u64,
    pub dirty_pages: usize,
    pub next_xid: u64,
    pub next_rel: u32,
    pub end_lsn: Lsn,
    pub elapsed: Duration,
}

/// Publish a consistent snapshot at the observed WAL end. Retry with a fresh
/// snapshot on 40001. Serialize checkpointers, but allow writes during sync.
pub fn checkpoint(wal: &Wal, at: Lsn, snapshot: Kind) -> Result<Lsn, SqlError> {
    let begun = begin_checkpoint(wal, at, snapshot, false)?;
    finish_checkpoint(wal, begun)
}

/// A checkpoint whose record is in the WAL, but which recovery doesn't use yet.
pub struct Begun {
    at: Lsn,
    redo: Lsn,
    end: Lsn,
    commit_time: Option<u64>,
    prune: bool,
}

/// The first half of `checkpoint`, which waits for no disk: a caller can
/// keep writers out so that none gets in after the snapshot. With `prune` the
/// redo boundary must also cover all active chains and CLR references. Only
/// then may whole earlier segments be removed.
pub fn begin_checkpoint(wal: &Wal, at: Lsn, snapshot: Kind, prune: bool) -> Result<Begun, SqlError> {
    let redo = validate(&snapshot, at)?;
    let mut record = Record::new(0, 0, snapshot);
    record.flags = prune as u8;
    let (_, end, commit_time) = wal.append_noting(&record, Some(at))?;
    Ok(Begun { at, redo, end, commit_time, prune })
}

/// Make it durable and let recovery start there.
pub fn finish_checkpoint(wal: &Wal, begun: Begun) -> Result<Lsn, SqlError> {
    let Begun { at, redo, end, commit_time, prune } = begun;
    wal.flush_to(end)?;
    wal.publish(&Control { checkpoint_lsn: at, redo_lsn: redo, clean_shutdown: false, commit_time })?;
    if prune {
        wal.segments.prune(redo)?;
    }
    Ok(end)
}

fn validate(snapshot: &Kind, at: Lsn) -> Result<Lsn, SqlError> {
    match snapshot {
        Kind::Checkpoint { redo_lsn, dirty_pages, active_xids, .. } => {
            if *redo_lsn > at {
                return Err(invalid("redo starts after checkpoint"));
            }
            for &(_, _, rec) in dirty_pages {
                if rec <= *redo_lsn || rec > at {
                    return Err(invalid("dirty page outside checkpoint redo range"));
                }
            }
            for &(xid, last) in active_xids {
                if xid == 0 || last > at {
                    return Err(invalid("invalid checkpoint transaction"));
                }
            }
            Ok(*redo_lsn)
        }
        _ => Err(invalid("expected a WAL checkpoint")),
    }
}

#[derive(Clone, Copy)]
enum Txn {
    /// Where its last record ends, and a place that none of its records in the
    /// scanned part of the log begins before.
    Active(Lsn, Lsn),
    Committed,
    Aborted,
}

struct Analysis {
    txns: HashMap<u64, Txn>,
    /// The transaction of the last record, which `txns` doesn't know of yet:
    /// mostly the next record is of the same one. As `Txn::Active` says.
    open: Option<(u64, Lsn, Lsn)>,
    dirty: HashSet<(u32, u32)>,
    /// The page of the last record. None has this one from the start.
    page: (u32, u32),
    next_xid: u64,
    next_rel: u32,
    analyzed: u64,
    /// Whether a transaction may have begun before the redo boundary: this
    /// checkpoint doesn't say that none did. That part of the log may be gone.
    earlier: bool,
    /// Where the checkpoint's record ends. Analysis begins there, redo may
    /// have begun before.
    known: Lsn,
    /// Page changes that end before are in the files.
    first_page: Lsn,
    last_commit: Option<u64>,
}

impl Analysis {
    fn page(&mut self, key: (u32, u32)) -> Result<(), SqlError> {
        if key == self.page { return Ok(()); }
        self.page = key;
        self.dirty.try_reserve(1).map_err(|_| no_memory())?;
        self.dirty.insert(key);
        Ok(())
    }

    fn txn(&mut self, xid: u64, status: Txn) -> Result<(), SqlError> {
        self.txns.try_reserve(1).map_err(|_| no_memory())?;
        self.txns.insert(xid, status);
        self.next_xid = self.next_xid.max(xid.checked_add(1).ok_or_else(|| corrupt("xid exhausted"))?);
        Ok(())
    }

    /// Bring `txns` up to date.
    fn settle(&mut self) -> Result<(), SqlError> {
        match self.open.take() {
            Some((xid, last, from)) => {
                let from = match self.txns.get(&xid) { Some(Txn::Active(_, before)) => from.min(*before), _ => from };
                self.txn(xid, Txn::Active(last, from))
            }
            None => Ok(()),
        }
    }

    fn seed(&mut self, dir: &str, size: u64, control: Control) -> Result<(), SqlError> {
        let mut reader = Reader::with_segment_size(dir, control.checkpoint_lsn, size)?;
        let (known, record) = reader.next_record()?.ok_or_else(|| corrupt("missing WAL checkpoint"))?;
        if validate(&record.kind, control.checkpoint_lsn)? != control.redo_lsn {
            return Err(corrupt("control and WAL disagree on redo"));
        }
        self.known = known;
        self.first_page = known;
        self.last_commit = control.commit_time;
        if let Kind::Checkpoint { dirty_pages, active_xids, next_xid, next_rel, .. } = record.kind {
            self.next_xid = next_xid;
            self.next_rel = next_rel;
            for (rel, page, rec) in dirty_pages {
                self.page((rel, page))?;
                self.first_page = self.first_page.min(rec);
            }
            for (xid, last) in active_xids {
                self.txn(xid, Txn::Active(last, if last != 0 { control.redo_lsn } else { Lsn::MAX }))?;
                if last != 0 {
                    self.earlier = record.flags & 1 == 0;
                }
            }
        }
        self.analyzed = 1;
        Ok(())
    }

    /// What control's checkpoint knew.
    fn begin(dir: &str, size: u64, control: Option<Control>) -> Result<Analysis, SqlError> {
        let mut table = Analysis {
            txns: HashMap::new(), open: None, dirty: HashSet::new(), page: (u32::MAX, u32::MAX), next_xid: 1, next_rel: 1,
            analyzed: 0, earlier: false, known: 0, first_page: 0,
            // A new cluster has committed nothing before its first record.
            last_commit: Some(0),
        };
        if let Some(c) = control {
            table.seed(dir, size, c)?;
        }
        Ok(table)
    }

    /// One more record after the checkpoint, from `start` to `lsn`.
    fn note(&mut self, start: Lsn, lsn: Lsn, view: &View<'_>) -> Result<(), SqlError> {
        self.analyzed = self.analyzed.saturating_add(1);
        if let Body::PageRedo { rel, page_no, .. } = &view.body {
            self.page((*rel, *page_no))?;
            self.next_rel = self.next_rel.max(rel.checked_add(1).ok_or_else(|| corrupt("relation id exhausted"))?);
        }
        let decided = match &view.body {
            Body::Other(Kind::Commit) => {
                self.last_commit = None;
                Some(Txn::Committed)
            }
            Body::Other(Kind::CommitAt(time)) => {
                self.last_commit = Some(*time);
                Some(Txn::Committed)
            }
            Body::Other(Kind::Abort) => Some(Txn::Aborted),
            _ => None,
        };
        if view.xid == 0 { return Ok(()); }
        let from = match self.open {
            Some((xid, _, from)) if xid == view.xid => from,
            _ => { self.settle()?; start }
        };
        match decided {
            Some(status) => {
                self.open = None;
                self.txn(view.xid, status)
            }
            None => {
                self.open = Some((view.xid, lsn, from));
                Ok(())
            }
        }
    }

    fn report(&self, end_lsn: Lsn) -> RecoveryReport {
        let mut report = RecoveryReport {
            analyzed: self.analyzed, redone: 0, undone: 0, replayed_clrs: 0,
            committed: 0, aborted: 0, in_flight: 0, dirty_pages: self.dirty.len(),
            next_xid: self.next_xid, next_rel: self.next_rel, end_lsn, elapsed: Duration::from_secs(0),
        };
        for txn in self.txns.values() {
            match txn {
                Txn::Committed => report.committed = report.committed.saturating_add(1),
                Txn::Aborted => report.aborted = report.aborted.saturating_add(1),
                Txn::Active(..) => report.in_flight = report.in_flight.saturating_add(1),
            }
        }
        report
    }
}

/// Recover an exclusively owned cluster before opening its writer.
pub fn recover<H: RecoveryHandler>(dir: &str, handler: &mut H) -> Result<RecoveryReport, SqlError> {
    recover_with_segment_size(dir, DEFAULT_SEGMENT_SIZE, handler)
}

/// Use the same size as Wal::with_segment_size on every restart.
pub fn recover_with_segment_size<H: RecoveryHandler>(
    dir: &str, size: u64, handler: &mut H,
) -> Result<RecoveryReport, SqlError> {
    Ok(recover_and_open(dir, size, handler)?.0)
}

/// Recover, and go on with the writer that logged the undo. It knows where the
/// log ends, so nobody has to read all of it again.
///
/// The log is read once: each record is redone as soon as analysis has seen
/// it. Redo repeats all of history, so it need not know which transactions
/// will turn out to be losers, nor where the log ends.
pub fn recover_and_open<H: RecoveryHandler>(
    dir: &str, size: u64, handler: &mut H,
) -> Result<(RecoveryReport, Wal), SqlError> {
    let start = Instant::now();
    let segments = Segments::lock(dir, size)?;
    let control = Control::read(dir)?;
    let from = control.map_or(0, |c| c.redo_lsn);
    segments.settle(from)?;
    let mut table = Analysis::begin(dir, size, control)?;
    let mut past = Past::new(dir, size);
    let mut scan = Scan::new(dir, from, size, u64::MAX)?;
    let mut done = Replayed { redone: 0, clrs: 0 };
    loop {
        let at = scan.position();
        let Some((lsn, view)) = scan.next_view()? else { break };
        if at >= table.known {
            table.note(at, lsn, &view)?;
        } else if lsn > table.known {
            return Err(corrupt("invalid redo boundary"));
        }
        if matches!(&view.body, Body::PageRedo { .. }) && lsn < table.first_page { continue; }
        done.replay(at, lsn, &view, &mut past, handler)?;
    }
    table.settle()?;
    let mut report = table.report(scan.position());
    if report.end_lsn < table.known {
        return Err(corrupt("gap in WAL redo range"));
    }
    report.redone = done.redone;
    report.replayed_clrs = done.clrs;
    drop(scan);
    handler.redone()?;
    let wal = Wal::resume(segments, report.end_lsn, table.last_commit)?;
    if report.in_flight != 0 {
        undo(dir, size, &wal, &table, handler, &mut past, &mut report)?;
    }
    report.end_lsn = wal.end_lsn()?;
    wal.flush_to(report.end_lsn)?;
    report.elapsed = start.elapsed();
    Ok((report, wal))
}

/// How many records were redone.
struct Replayed {
    redone: u64,
    clrs: u64,
}

impl Replayed {
    /// Repeat the record from `start` to `lsn`. Logical changes lack a
    /// page-table entry. CLRs are redo-only operations.
    fn replay<H: RecoveryHandler>(
        &mut self, start: Lsn, lsn: Lsn, view: &View<'_>, past: &mut Past, handler: &mut H,
    ) -> Result<(), SqlError> {
        match &view.body {
            Body::PageRedo { .. } | Body::Logical { .. } => {
                handler.redo(lsn, view)?;
                self.redone = self.redone.saturating_add(1);
            }
            Body::Other(Kind::Compensation { original_start, undo_next_lsn }) => {
                let (end, original) = past.at(*original_start)?;
                if end > start || original.xid != view.xid || original.prev_lsn != *undo_next_lsn
                    || matches!(&original.body, Body::Other(_)) {
                    return Err(corrupt("invalid WAL compensation"));
                }
                handler.compensate(lsn, end, &original.record()?)?;
                self.clrs = self.clrs.saturating_add(1);
            }
            _ => {}
        }
        Ok(())
    }
}

/// Repeat history over a durable WAL prefix. The standby supplies an
/// already decided range and therefore needs neither analysis nor undo.
pub fn replay_range<H: RecoveryHandler>(
    dir: &str, size: u64, from: Lsn, first_page: Lsn, handler: &mut H, end_lsn: Lsn,
) -> Result<(u64, u64), SqlError> {
    let mut done = Replayed { redone: 0, clrs: 0 };
    let mut past = Past::new(dir, size);
    let mut scan = Scan::new(dir, from, size, end_lsn)?;
    while scan.position() < end_lsn {
        let start = scan.position();
        let (lsn, view) = scan.next_view()?.ok_or_else(|| corrupt("gap in WAL redo range"))?;
        if lsn > end_lsn {
            return Err(corrupt("invalid redo boundary"));
        }
        if matches!(&view.body, Body::PageRedo { .. }) && lsn < first_page { continue; }
        done.replay(start, lsn, &view, &mut past, handler)?;
    }
    Ok((done.redone, done.clrs))
}

/// How many inverses are applied after one sync of the log, and how many
/// bytes of it they may come from.
const GROUP: usize = 1024;
const GROUP_BYTES: u64 = 1024 * 1024;

/// Force one bounded group before any callback can write its pages.
fn apply_group<H: RecoveryHandler>(
    wal: &Wal, handler: &mut H, pending: &mut Vec<(Lsn, Lsn, Record)>,
) -> Result<(), SqlError> {
    if let Some((through, _, _)) = pending.last() {
        wal.flush_to(*through)?;
    }
    for (clr, original, record) in pending.drain(..) {
        handler.compensate(clr, original, &record)?;
    }
    Ok(())
}

/// End pointers have no length trailer. Index only losers' record boundaries,
/// never their payloads.
fn boundaries(dir: &str, size: u64, from: Lsn, table: &Analysis, until: Lsn) -> Result<HashMap<Lsn, Lsn>, SqlError> {
    let mut starts = HashMap::new();
    let mut scan = Scan::new(dir, from, size, until)?;
    while scan.position() < until {
        let start = scan.position();
        let (end, rec) = scan.next_view()?.ok_or_else(|| corrupt("gap in WAL undo range"))?;
        if matches!(table.txns.get(&rec.xid), Some(Txn::Active(..))) {
            starts.try_reserve(1).map_err(|_| no_memory())?;
            starts.insert(end, start);
        }
    }
    Ok(starts)
}

/// Take back what the losers did. A chain can reach behind the checkpoint.
fn undo<H: RecoveryHandler>(
    dir: &str, size: u64, wal: &Wal, table: &Analysis, handler: &mut H, past: &mut Past, report: &mut RecoveryReport,
) -> Result<(), SqlError> {
    let mut from = report.end_lsn;
    for txn in table.txns.values() {
        if let Txn::Active(_, begun) = txn { from = from.min(*begun); }
    }
    let mut starts = boundaries(dir, size, from, table, report.end_lsn)?;
    let mut earlier = table.earlier;
    for (&xid, &txn) in &table.txns {
        if let Txn::Active(mut cursor, _) = txn {
            let mut last = cursor;
            let mut pending = Vec::new();
            let mut held = 0u64;
            while cursor != 0 {
                if earlier && !starts.contains_key(&cursor) {
                    earlier = false;
                    starts = boundaries(dir, size, 0, table, report.end_lsn)?;
                }
                let start = *starts.get(&cursor).ok_or_else(|| corrupt("missing WAL predecessor"))?;
                let (end, view) = past.at(start)?;
                let rec = view.record()?;
                if end != cursor || rec.xid != xid || rec.prev_lsn > start {
                    return Err(corrupt("invalid WAL predecessor"));
                }
                match &rec.kind {
                    Kind::Compensation { undo_next_lsn, .. } => {
                        if *undo_next_lsn > start {
                            return Err(corrupt("forward WAL compensation link"));
                        }
                        cursor = *undo_next_lsn;
                    }
                    Kind::PageRedo { .. } | Kind::Logical { .. } => {
                        let page = handler.compensation_redo(&rec)?;
                        let batch = page.is_some() && cursor.saturating_sub(start) <= 32768;
                        if let Some(page) = page {
                            if !matches!(&page, Kind::PageRedo { .. }) {
                                return Err(invalid("expected page redo for compensation"));
                            }
                            wal.append(&Record::new(0, 0, page))?;
                        }
                        let clr = Kind::Compensation { original_start: start, undo_next_lsn: rec.prev_lsn };
                        last = wal.append(&Record::new(xid, last, clr))?;
                        report.undone = report.undone.saturating_add(1);
                        let next = rec.prev_lsn;
                        pending.push((last, cursor, rec));
                        held = held.saturating_add(cursor.saturating_sub(start));
                        if !batch || pending.len() >= GROUP || held >= GROUP_BYTES {
                            apply_group(wal, handler, &mut pending)?;
                            held = 0;
                        }
                        cursor = next;
                    }
                    _ => return Err(corrupt("unexpected WAL record in undo chain")),
                }
            }
            apply_group(wal, handler, &mut pending)?;
            wal.append(&Record::new(xid, last, Kind::Abort))?;
        }
    }
    Ok(())
}
