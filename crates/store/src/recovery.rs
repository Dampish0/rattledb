//! Normal abort and restart use the same idempotent slot restoration.
//! A system PageRedo can survive without its following CLR, so restoring
//! a slot also has to work when the slot already has its original value.
use crate::{codec::Input, corrupt, FIRST_REL};
use crate::redo::{self, Change, Crew, Pages};
use std::collections::BTreeSet;
use std::sync::Arc;
use storage::{heap_page, BufferPool, DataFiles, Page, PageOp, Tid};
use types::SqlError;
use wal::{Body, Kind, Record, RecoveryHandler, View};

pub(crate) fn page_record(rel: u32, page_no: u32, op: &PageOp) -> Kind {
    let row = match op { PageOp::Insert { tuple, .. } | PageOp::Update { tuple, .. } => tuple.len(), _ => 0 };
    let mut payload = Vec::with_capacity(row.saturating_add(8));
    op.encode(&mut payload);
    Kind::PageRedo { rel, page_no, payload }
}

/// Tag zero is a nontransactional reservation. Tags one and two describe
/// a formerly vacant and a formerly occupied slot respectively. Tag five
/// describes a page before a run of inserts (3, 4 and 6 are crate::index's).
pub(crate) fn allocation(rel: u32) -> Kind {
    let mut payload = vec![0];
    payload.extend_from_slice(&rel.to_le_bytes());
    Kind::Logical { payload }
}

pub(crate) struct Before {
    pub rel: u32,
    pub tid: Tid,
    slots: u16,
    row: Option<Vec<u8>>,
    /// Of a run, which `tid` gives the page of: the vacant slots it took.
    run: Option<Vec<u16>>,
}

impl Before {
    /// A page with `slots` slots before a run took `used` of them and more.
    pub fn run(rel: u32, block: u32, slots: u16, used: &[u16]) -> Before {
        Before { rel, tid: (block, 0), slots, row: None, run: Some(used.to_vec()) }
    }

    pub fn capture(rel: u32, tid: Tid, p: &Page) -> Result<Before, SqlError> {
        let slots = heap_page::slots(p)?;
        let row = if tid.1 < slots { heap_page::get(p, tid.1)?.map(|r| r.to_vec()) } else { None };
        Ok(Before { rel, tid, slots, row, run: None })
    }

    /// How many slots the page had.
    pub fn slots(&self) -> u16 { self.slots }

    /// Of a run of new rows: which of the slots that the page had they took.
    pub fn used(&self) -> Option<&[u16]> { self.run.as_deref() }

    /// The tuple that was there.
    pub fn row(&self) -> Option<&[u8]> { self.row.as_deref() }

    pub fn logical(&self) -> Kind {
        if let Some(used) = &self.run {
            let mut payload = vec![5];
            payload.extend_from_slice(&self.rel.to_le_bytes());
            payload.extend_from_slice(&self.tid.0.to_le_bytes());
            payload.extend_from_slice(&self.slots.to_le_bytes());
            for slot in used { payload.extend_from_slice(&slot.to_le_bytes()); }
            return Kind::Logical { payload };
        }
        let mut payload = Vec::with_capacity(self.row.as_ref().map_or(0, |r| r.len()).saturating_add(13));
        payload.push(if self.row.is_some() { 2 } else { 1 });
        payload.extend_from_slice(&self.rel.to_le_bytes());
        payload.extend_from_slice(&self.tid.0.to_le_bytes());
        payload.extend_from_slice(&self.tid.1.to_le_bytes());
        payload.extend_from_slice(&self.slots.to_le_bytes());
        if let Some(row) = &self.row {
            payload.extend_from_slice(row);
        }
        Kind::Logical { payload }
    }

    fn decode(record: &Record) -> Result<Before, SqlError> {
        if let Kind::Logical { payload } = &record.kind {
            let mut input = Input(payload);
            let tag = input.byte()?;
            let rel = input.word()?;
            let block = input.word()?;
            if tag == 5 {
                let slots = input.short()?;
                let mut used = Vec::new();
                while !input.0.is_empty() { used.push(input.short()?); }
                return Ok(Before::run(rel, block, slots, &used));
            }
            let tid = (block, input.short()?);
            let slots = input.short()?;
            let row = match tag {
                1 if input.0.is_empty() => None,
                2 if input.0.len() <= heap_page::MAX_TUPLE_SIZE => Some(input.0.to_vec()),
                _ => return Err(corrupt()),
            };
            return Ok(Before { rel, tid, slots, row, run: None });
        }
        Err(corrupt())
    }

    /// The page `p` as undoing this leaves it.
    pub fn inverse(&self, p: &Page) -> Result<PageOp, SqlError> {
        let mut copy = Box::new(*p);
        match &self.run {
            Some(used) => heap_page::vacate(&mut copy, self.slots, used)?,
            None => heap_page::restore(&mut copy, self.tid.1, self.slots, self.row.as_deref())?,
        }
        Ok(PageOp::FullImage(copy))
    }

    /// The same without the page at hand. It's enough for the log too, unless
    /// the page has to be logged whole.
    pub fn blind(&self) -> PageOp {
        match &self.run {
            Some(used) => PageOp::Vacate { slots: self.slots, used: used.clone() },
            None => PageOp::Restore { slot: self.tid.1, slots: self.slots, tuple: self.row.clone() },
        }
    }
}

/// Applies the log to the data files, with the pages of late in memory. They
/// may reach the files late and in any order, because WAL is durable before it
/// is read, the recovery writer forces each CLR group first, and until the
/// next checkpoint another restart starts from the same place. If the log is
/// long, other threads change the pages (`redo`).
pub(crate) struct Restart<'a> {
    files: &'a DataFiles,
    present: &'a mut BTreeSet<u32>,
    pub replica: bool,
    /// The pages, until there are threads that have them.
    pages: Option<Pages>,
    crew: Option<Crew>,
    /// How many threads may change pages, and after how many bytes of changes.
    pub workers: usize,
    pub short: usize,
    /// How many bytes this one has done.
    seen: usize,
    pub inverses: Vec<Vec<u8>>,
    pub next_rel: u32,
    /// Whether the system heap changed or a relation was allocated.
    pub defined: bool,
    /// What it changes is noted here, if images follow.
    pub touched: Option<crate::touched::Touched>,
}

/// A pool with fewer frames has none to spare for several threads.
const SMALL: usize = 64;

impl<'a> Restart<'a> {
    /// `most` pages may be in memory, whoever has them.
    pub fn new(files: &'a Arc<DataFiles>, present: &'a mut BTreeSet<u32>, most: usize) -> Restart<'a> {
        Restart { files, present, replica: false, pages: Some(Pages::new(files.clone(), most)), crew: None,
            workers: redo::workers(), short: redo::SHORT, seen: 0, inverses: Vec::new(), next_rel: FIRST_REL, defined: false, touched: None }
    }

    /// For a standby that is running: the pages stay in its pool.
    pub fn following(pool: &'a Arc<BufferPool>, present: &'a mut BTreeSet<u32>) -> Restart<'a> {
        let mut own = Restart::new(pool.files(), present, 1);
        own.replica = true;
        own.pages = Some(Pages::pooled(pool.clone()));
        if pool.frames() < SMALL { own.workers = 0; }
        own
    }

    /// Bring every page to its file, and forget them all.
    pub fn flush(&mut self) -> Result<(), SqlError> {
        if let Some(crew) = &mut self.crew { return crew.flush(); }
        self.pages.as_mut().ok_or_else(corrupt)?.flush()
    }

    /// Wait for the changes that threads are still making.
    fn settle(&mut self) -> Result<(), SqlError> {
        match &mut self.crew { Some(crew) => crew.settle(), None => Ok(()) }
    }

    /// Recovery ended with `later`. If a thread met an error too, that is of
    /// an earlier record.
    pub fn failure(&mut self, later: SqlError) -> SqlError { self.settle().err().unwrap_or(later) }

    /// Files grow here, in the order of the log, and not where the pages are
    /// changed: whether a page exists doesn't depend on how far others are.
    fn change(&mut self, change: Change, payload: &[u8]) -> Result<(), SqlError> {
        if change.rel == crate::SYSTEM { self.defined = true; }
        else if let Some(touched) = &mut self.touched {
            if !redo::is_index(payload) { touched.page(change.rel, change.block); }
        }
        if redo::is_image(payload) && change.block >= self.files.num_pages(change.rel)? {
            // Builds reserve block zero and publish it last. Splits can
            // also leave unreachable, unwritten allocations behind.
            self.files.extend_to(change.rel, change.block)?;
        }
        if self.crew.is_none() && self.workers > 0 {
            self.seen = self.seen.saturating_add(payload.len());
            if self.seen > self.short {
                let pages = self.pages.take().ok_or_else(corrupt)?;
                match Crew::new(pages, self.workers) {
                    Ok(crew) => self.crew = Some(crew),
                    // Without a thread to spare this one goes on.
                    Err(pages) => { self.pages = Some(pages); self.workers = 0; }
                }
            }
        }
        if let Some(crew) = &mut self.crew { return crew.put(change, payload); }
        self.pages.as_mut().ok_or_else(corrupt)?.apply(change, payload)
    }

    #[cfg(test)]
    fn held(&self) -> usize {
        self.pages.as_ref().map_or(0, |p| p.len()) + self.crew.as_ref().map_or(0, |c| c.len())
    }
}

impl RecoveryHandler for Restart<'_> {
    fn redo(&mut self, lsn: u64, record: &View<'_>) -> Result<(), SqlError> {
        match &record.body {
            Body::PageRedo { rel, page_no, payload } if self.present.contains(rel) => {
                if let Some((&43, bytes)) = payload.split_first() {
                    if crate::index::relation(bytes)? != *rel { return Err(corrupt()); }
                    if !self.replica { self.inverses.push(bytes.to_vec()); }
                    if let Some(touched) = &mut self.touched { touched.pairs(bytes, true)?; }
                    return Ok(());
                }
                return self.change(Change { lsn, rel: *rel, block: *page_no }, payload);
            }
            Body::Logical { payload } if record.xid != 0 => {
                if let (Some(touched), Some(3 | 4 | 6)) = (&mut self.touched, payload.first()) { touched.pairs(payload, false)?; }
            }
            Body::Logical { payload } => {
                let mut input = Input(payload);
                if input.byte()? != 0 || input.0.len() != 4 {
                    return Err(corrupt());
                }
                let rel = input.word()?;
                if rel < FIRST_REL { return Err(corrupt()); }
                self.next_rel = self.next_rel.max(rel.checked_add(1).ok_or_else(corrupt)?);
                self.defined = true;
                // A primary creates files outside WAL after forcing the reservation.
                // A standby may only have that reservation on disk after a crash.
                if self.replica && self.present.insert(rel) {
                    self.files.create(rel)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn redone(&mut self, end: u64) -> Result<(), SqlError> {
        match (&mut self.crew, &mut self.pages) {
            (Some(crew), _) => crew.dismiss(end)?,
            (None, Some(pages)) => pages.ended(end),
            _ => {}
        }
        // Before undo, which must not build on a page from behind it.
        self.files.log_ended(end);
        Ok(())
    }

    fn compensation_redo(&mut self, record: &Record) -> Result<Option<Kind>, SqlError> {
        if let Kind::Logical { payload } = &record.kind {
            if matches!(payload.first(), Some(3 | 4 | 6)) {
                let rel = crate::index::relation(payload)?;
                self.inverses.push(payload.clone());
                let mut redo = vec![43];
                redo.extend_from_slice(payload);
                return Ok(Some(Kind::PageRedo { rel, page_no: 0, payload: redo }));
            }
        }
        let b = Before::decode(record)?;
        // A logical-only prefix may name an unwritten reservation. Every
        // changed page has a covering image since the retained undo boundary.
        if !self.present.contains(&b.rel) || b.tid.0 >= self.files.num_pages(b.rel)? {
            if b.row.is_some() && self.present.contains(&b.rel) {
                return Err(corrupt());
            }
            return Ok(None);
        }
        let (rel, block) = (b.rel, b.tid.0);
        Ok(Some(page_record(rel, block, &b.blind())))
    }

    fn undo(&mut self, _: u64, _: &Record) -> Result<(), SqlError> {
        Err(corrupt())
    }

    fn compensate(&mut self, clr: u64, _: u64, record: &Record) -> Result<(), SqlError> {
        if let Kind::Logical { payload } = &record.kind {
            if matches!(payload.first(), Some(3 | 4 | 6)) {
                if let Some(touched) = &mut self.touched { touched.pairs(payload, true)?; }
                return Ok(());
            }
        }
        let b = Before::decode(record)?;
        // It may name a page that never came to be.
        if !self.present.contains(&b.rel) || b.tid.0 >= self.files.num_pages(b.rel)? { return Ok(()); }
        let change = Change { lsn: clr, rel: b.rel, block: b.tid.0 };
        let mut payload = Vec::new();
        b.blind().encode(&mut payload);
        self.change(change, &payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage::page;

    fn redo(r: &mut Restart<'_>, lsn: u64, n: u32, op: &PageOp) {
        let bytes = Record::new(0, 0, page_record(20000, n, op)).encode().unwrap();
        r.redo(lsn, &View::decode(&bytes).unwrap()).unwrap();
    }

    /// More pages than fit, changed in turns: each gets all of its changes,
    /// whether they came from memory or from the file.
    #[test]
    fn pages_come_and_go() {
        let dir = crate::tests::scratch("restart_pages");
        let files = Arc::new(DataFiles::open(&dir).unwrap());
        files.create(20000).unwrap();
        let mut present = BTreeSet::from([20000]);
        for most in [1, 2, 3, 7, 100] {
            let mut r = Restart::new(&files, &mut present, most);
            let mut lsn = 1000 * most as u64;
            for n in (0..10u32).rev() {
                lsn += 1;
                redo(&mut r, lsn, n, &PageOp::FullImage(heap_page::single(0, &[&[1]]).unwrap()));
            }
            for turn in 1..=5u16 {
                for n in [0, 5, 0, 9, 3, 0, 8] {
                    lsn += 1;
                    let tuple = vec![turn as u8, n as u8, lsn as u8];
                    redo(&mut r, lsn, n, &PageOp::Update { slot: 0, tuple });
                    assert!(r.held() <= most);
                }
            }
            r.flush().unwrap();
            assert!(r.held() == 0);
            for (n, back) in [(8, 0), (0, 1), (3, 2), (9, 3), (5, 5)] {
                let p = files.read_page(20000, n).unwrap();
                assert!(page::lsn(&p) == lsn - back);
                assert!(heap_page::get(&p, 0).unwrap() == Some(&[5, n as u8, (lsn - back) as u8][..]));
            }
            assert!(heap_page::get(&files.read_page(20000, 7).unwrap(), 0).unwrap() == Some(&[1][..]));
        }
    }

    fn change(lsn: u64, n: u32, op: &PageOp) -> (u64, Vec<u8>) {
        (lsn, Record::new(0, 0, page_record(20000, n, op)).encode().unwrap())
    }

    /// Images of pages far apart and close together, in no order, and many
    /// changes of each.
    fn history() -> Vec<(u64, Vec<u8>)> {
        let mut log = Vec::new();
        let pages: Vec<u32> = (0..150u32).map(|i| i.wrapping_mul(77) % 150 * if i % 3 == 0 { 9 } else { 1 }).collect();
        for n in &pages {
            log.push(change(log.len() as u64 + 1, *n, &PageOp::FullImage(heap_page::single(0, &[&[1]]).unwrap())));
        }
        for turn in 0..6000usize {
            let lsn = log.len() as u64 + 1;
            let n = pages[turn * turn % pages.len()];
            log.push(change(lsn, n, &PageOp::Update { slot: 0, tuple: vec![lsn as u8; turn % 50 + 1] }));
        }
        log
    }

    /// Give `log` to so many threads, and what comes of it.
    fn replay(name: &str, log: &[(u64, Vec<u8>)], most: usize, workers: usize) -> (Result<(), SqlError>, Vec<u8>) {
        let dir = crate::tests::scratch(name);
        let files = Arc::new(DataFiles::open(&dir).unwrap());
        files.create(20000).unwrap();
        let mut present = BTreeSet::from([20000]);
        let mut r = Restart::new(&files, &mut present, most);
        r.workers = workers;
        r.short = 0;
        let mut result = Ok(());
        for (lsn, bytes) in log {
            result = r.redo(*lsn, &View::decode(bytes).unwrap());
            if result.is_err() { break; }
        }
        assert!(r.crew.is_some() == (workers > 0));
        let result = match result {
            Ok(()) => r.redone(u64::MAX).and_then(|()| r.flush()),
            Err(e) => Err(r.failure(e)),
        };
        if result.is_ok() { assert!(r.held() == 0); }
        drop(r);
        // The threads had a share of the files, and are gone.
        assert!(Arc::strong_count(&files) == 1);
        (result, std::fs::read(format!("{}/base/20000", dir)).unwrap())
    }

    /// The files are the same to the byte however many threads there are, also
    /// if the pages don't fit into memory.
    #[test]
    fn threads_change_nothing() {
        let log = history();
        let (result, alone) = replay("redo_alone", &log, 10000, 0);
        assert!(result.is_ok() && alone.len() > 100 * storage::PAGE_SIZE);
        for (most, workers) in [(10000, 1), (10000, 2), (10000, 8), (20, 0), (20, 1), (20, 2), (20, 8), (1, 3)] {
            let (result, bytes) = replay(&format!("redo_threads_{}_{}", most, workers), &log, most, workers);
            assert!(result.is_ok() && bytes == alone);
        }
    }

    /// Of several bad records the first one ends recovery, with the same error
    /// as without threads, whichever thread meets it.
    #[test]
    fn first_error_counts() {
        let bad = |lsn: u64, missing: bool| if missing {
            change(lsn, 1_000_000, &PageOp::Delete { slot: 0 })
        } else {
            change(lsn, lsn as u32 % 7, &PageOp::Delete { slot: 999 })
        };
        for turn in 0..4 {
            let mut log = history();
            for (i, at) in [3000usize, 3001, 3005, 5900].into_iter().enumerate() {
                log[at] = bad(at as u64 + 1, (i + turn) % 2 == 0);
            }
            let (alone, _) = replay(&format!("redo_error_{}", turn), &log, 50, 0);
            assert!(alone.is_err());
            for workers in [1, 2, 8] {
                assert!(replay(&format!("redo_error_{}_{}", turn, workers), &log, 50, workers).0 == alone);
            }
        }
    }
}
