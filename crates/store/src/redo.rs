//! Repeats page changes of the log with the pages of late in memory, and with
//! several threads if the log is long. Each thread has its own pages, by their
//! place, so that every page sees its changes in the order of the log. What
//! isn't a change of one page is done by the thread that reads (`Restart`).
use crate::{corrupt, images};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{Builder, JoinHandle};
use storage::{page, BufferPool, DataFiles, Lane, Page, WriteGuard, PAGE_SIZE};
use types::SqlError;

/// The most threads that change pages.
const WORKERS: usize = 6;
/// One thread is faster for so many bytes of page changes.
pub(crate) const SHORT: usize = 1024 * 1024;
/// How many bytes of changes, or how many, a thread gets at a time.
const BATCH: usize = 256 * 1024;
const CHANGES: usize = 8192;
/// How many batches wait for each thread.
const QUEUE: usize = 3;
/// So many neighbours have the same thread, which writes them together.
const NEIGHBOURS: u32 = 32;
/// The most that is written with one call.
const RUN: usize = 256 * 1024;

/// The threads that this machine has for it, beside the one that reads the log
/// and those that check it. None if there is only one.
pub(crate) fn workers() -> usize {
    match std::thread::available_parallelism().map_or(1, |n| n.get()) {
        0 | 1 => 0,
        n => (n.saturating_mul(5) / 8).clamp(1, WORKERS),
    }
}

/// A page that redo has in memory.
struct Held {
    page: Box<Page>,
    /// The page's LSN in its file. One with another is written back, and one
    /// that wasn't read for it (`None`) too.
    stored: Option<u64>,
    /// When it was last asked for, in the order of all requests.
    used: u64,
}

/// One change of a page, whose bytes are somewhere else.
#[derive(Clone, Copy)]
pub(crate) struct Change {
    pub lsn: u64,
    pub rel: u32,
    pub block: u32,
}

pub(crate) fn is_index(payload: &[u8]) -> bool { matches!(images::told(payload).first(), Some(32..=42 | 44..=47)) }

/// Whether a change replaces the whole page.
pub(crate) fn is_image(payload: &[u8]) -> bool {
    let told = images::told(payload);
    if is_index(told) { btree::is_image(told) } else { storage::is_image(told) }
}

/// The pages of late. A long log changes the same ones again and again, in no
/// order.
pub(crate) struct Pages {
    files: Lane,
    held: HashMap<(u32, u32), Held>,
    /// How many pages may be in memory.
    most: usize,
    clock: u64,
    /// A running standby has its pages here instead, where readers find them.
    pool: Option<Arc<BufferPool>>,
}

impl Pages {
    pub fn new(files: Arc<DataFiles>, most: usize) -> Pages { Pages { files: Lane::new(files), held: HashMap::new(), most, clock: 0, pool: None } }

    /// Change the pages of a buffer pool, which writes them when it wants to.
    pub fn pooled(pool: Arc<BufferPool>) -> Pages {
        Pages { files: Lane::new(pool.files().clone()), held: HashMap::new(), most: 1, clock: 0, pool: Some(pool) }
    }

    /// Bring every page to its file, and forget them all. A pool keeps its own.
    pub fn flush(&mut self) -> Result<(), SqlError> { self.retire(u64::MAX) }

    /// Do that with the pages that nobody asked for since `until`, in the
    /// order of the files.
    fn retire(&mut self, until: u64) -> Result<(), SqlError> {
        let mut old: Vec<(u32, u32)> = self.held.iter().filter(|(_, h)| h.used <= until).map(|(key, _)| *key).collect();
        old.sort_unstable();
        // Pages that follow one another, and the first of them.
        let mut run: Vec<u8> = Vec::new();
        let mut first = (0u32, 0u32);
        for key in old {
            let mut held = self.held.remove(&key).ok_or_else(corrupt)?;
            if Some(page::lsn(&held.page)) == held.stored { continue; }
            let next = first.1.saturating_add((run.len() / PAGE_SIZE) as u32);
            if !run.is_empty() && (key != (first.0, next) || run.len() >= RUN) {
                self.files.write_run(first.0, first.1, &run)?;
                run.clear();
            }
            if run.is_empty() { first = key; }
            page::set_checksum(&mut held.page);
            run.extend_from_slice(held.page.as_slice());
        }
        if run.is_empty() { return Ok(()); }
        self.files.write_run(first.0, first.1, &run)
    }

    /// Make room by giving up the half that was used least recently. Doing
    /// that seldom and for many pages keeps the cost of each one small.
    fn make_room(&mut self) -> Result<(), SqlError> {
        if self.held.len() < self.most { return Ok(()); }
        let mut used: Vec<u64> = self.held.values().map(|h| h.used).collect();
        used.sort();
        match used.get(used.len() / 2) {
            Some(until) => self.retire(*until),
            None => Ok(()),
        }
    }

    /// A page to change. An `image` replaces it as a whole, so then its file
    /// isn't read: should the page there be newer, the records after the image
    /// bring it back to that state.
    fn page(&mut self, rel: u32, n: u32, image: bool) -> Result<&mut Page, SqlError> {
        self.clock = self.clock.saturating_add(1);
        if !self.held.contains_key(&(rel, n)) {
            self.make_room()?;
            if !self.files.has(rel, n)? { return Err(corrupt()); }
            let page = if image { Box::new([0; PAGE_SIZE]) } else { self.files.read_page(rel, n)? };
            let stored = if image { None } else { Some(page::lsn(&page)) };
            self.held.insert((rel, n), Held { page, stored, used: 0 });
        }
        let held = self.held.get_mut(&(rel, n)).ok_or_else(corrupt)?;
        held.used = self.clock;
        Ok(held.page.as_mut())
    }

    /// The log ends at `end`. Forget the pages that are newer, which no record
    /// has changed: whoever needs one reads it again, and is told
    /// (`DataFiles::log_ended`).
    pub fn ended(&mut self, end: u64) { self.held.retain(|_, h| page::lsn(&h.page) <= end); }

    /// Make a change, unless the page has it already.
    pub fn apply(&mut self, c: Change, payload: &[u8]) -> Result<(), SqlError> {
        if let Some(pool) = &self.pool { return change(pin(pool, c, payload)?.page_mut()?, c, payload); }
        change(self.page(c.rel, c.block, is_image(payload))?, c, payload)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize { self.held.len() }
}

fn change(page: &mut Page, c: Change, payload: &[u8]) -> Result<(), SqlError> {
    if page::lsn(page) >= c.lsn { return Ok(()); }
    let plain = images::plain(payload)?;
    let payload = plain.as_deref().unwrap_or(payload);
    if is_index(payload) { btree::redo(page, payload, c.lsn) } else { storage::redo(page, payload, c.lsn) }
}

/// The page that a change is for. What the pool has is never newer than the
/// change, as the log is repeated once and in its order.
fn pin<'a>(pool: &'a BufferPool, c: Change, payload: &[u8]) -> Result<WriteGuard<'a>, SqlError> {
    if is_image(payload) { pool.pin_blank(c.rel, c.block) } else { pool.pin_write(c.rel, c.block) }
}

/// Changes in the order of the log, each with the end of its payload in
/// `bytes`, and whether all pages are to go to their files after them.
#[derive(Default)]
struct Batch {
    changes: Vec<(Change, usize)>,
    bytes: Vec<u8>,
    flush: bool,
}

impl Batch {
    /// The first change that failed is named by its LSN.
    fn apply(&self, pages: &mut Pages) -> Result<(), (u64, SqlError)> {
        if let Some(pool) = &pages.pool { return self.apply_pooled(pool); }
        let mut from = 0;
        for (change, end) in &self.changes {
            let payload = self.bytes.get(from..*end).ok_or_else(|| (change.lsn, corrupt()))?;
            pages.apply(*change, payload).map_err(|e| (change.lsn, e))?;
            from = *end;
        }
        if self.flush { pages.flush().map_err(|e| (u64::MAX, e))?; }
        Ok(())
    }

    /// The same in a pool, which all threads share: page by page, so that each
    /// one is asked for once. Which of several errors comes first is all the
    /// same there.
    fn apply_pooled(&self, pool: &BufferPool) -> Result<(), (u64, SqlError)> {
        let mut order = Vec::with_capacity(self.changes.len());
        let mut from = 0;
        for (change, end) in &self.changes {
            // The start of the payload keeps the order of the log.
            order.push((change.rel, change.block, from, *end, change.lsn));
            from = *end;
        }
        order.sort_unstable();
        let mut held: Option<((u32, u32), WriteGuard<'_>)> = None;
        for (rel, block, from, end, lsn) in order {
            let fail = |e| (lsn, e);
            let c = Change { lsn, rel, block };
            let payload = self.bytes.get(from..end).ok_or_else(|| fail(corrupt()))?;
            if held.as_ref().map_or(true, |(key, _)| *key != (rel, block)) {
                held = None;
                held = Some(((rel, block), pin(pool, c, payload).map_err(fail)?));
            }
            let (_, guard) = held.as_mut().ok_or_else(|| fail(corrupt()))?;
            guard.page_mut().and_then(|page| change(page, c, payload)).map_err(fail)?;
        }
        Ok(())
    }

    fn clear(&mut self) {
        self.changes.clear();
        self.bytes.clear();
        self.flush = false;
    }
}

struct Inbox {
    waiting: VecDeque<Batch>,
    /// Empty ones, to be filled again.
    spare: Vec<Batch>,
    busy: bool,
    closed: bool,
    /// The first error. What comes after it isn't applied.
    failed: Option<(u64, SqlError)>,
}

/// What a worker and the thread that reads the log share.
struct Desk {
    inbox: Mutex<Inbox>,
    more: Condvar,
    done: Condvar,
    /// The worker's, except while it has nothing to do.
    pages: Mutex<Pages>,
}

impl Desk {
    fn new(pages: Pages) -> Desk {
        let inbox = Inbox { waiting: VecDeque::new(), spare: Vec::new(), busy: false, closed: false, failed: None };
        Desk { inbox: Mutex::new(inbox), more: Condvar::new(), done: Condvar::new(), pages: Mutex::new(pages) }
    }

    fn inbox(&self) -> MutexGuard<'_, Inbox> { self.inbox.lock().unwrap_or_else(|e| e.into_inner()) }

    fn pages(&self) -> MutexGuard<'_, Pages> { self.pages.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Apply batches until the desk is closed.
    fn work(&self) {
        let mut inbox = self.inbox();
        while !inbox.closed {
            let Some(mut batch) = inbox.waiting.pop_front() else {
                inbox = self.more.wait(inbox).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            inbox.busy = true;
            let sound = inbox.failed.is_none();
            drop(inbox);
            let result = if sound { batch.apply(&mut self.pages()) } else { Ok(()) };
            batch.clear();
            inbox = self.inbox();
            inbox.busy = false;
            inbox.spare.push(batch);
            if let Err(e) = result { inbox.failed = Some(e); }
            self.done.notify_one();
        }
    }

    /// Hand over `batch` and get an empty one. With `room`, wait until there
    /// is some; then false if the worker has failed, and the batch stays.
    fn send(&self, batch: &mut Batch, room: bool) -> bool {
        let mut inbox = self.inbox();
        while room && inbox.waiting.len() >= QUEUE && inbox.failed.is_none() {
            inbox = self.done.wait(inbox).unwrap_or_else(|e| e.into_inner());
        }
        if room && inbox.failed.is_some() { return false; }
        let empty = inbox.spare.pop().unwrap_or_default();
        inbox.waiting.push_back(std::mem::replace(batch, empty));
        drop(inbox);
        self.more.notify_one();
        true
    }

    /// Wait until nothing is left to do.
    fn settle(&self) -> Option<(u64, SqlError)> {
        let mut inbox = self.inbox();
        while inbox.busy || !inbox.waiting.is_empty() {
            inbox = self.done.wait(inbox).unwrap_or_else(|e| e.into_inner());
        }
        inbox.failed.clone()
    }

    fn close(&self) {
        self.inbox().closed = true;
        self.more.notify_all();
    }
}

/// The threads, with the batches that are being filled for them.
pub(crate) struct Crew {
    desks: Vec<(Arc<Desk>, Batch)>,
    threads: Vec<JoinHandle<()>>,
    /// All has been applied that was put.
    idle: bool,
    /// The threads aren't given anything more, except to flush.
    alone: bool,
}

impl Crew {
    /// Divide `pages` over up to `count` threads. Without any, they come back.
    pub fn new(pages: Pages, count: usize) -> Result<Crew, Pages> {
        let mut crew = Crew { desks: Vec::new(), threads: Vec::new(), idle: true, alone: false };
        for _ in 0..count {
            let own = match &pages.pool {
                Some(pool) => Pages::pooled(pool.clone()),
                None => Pages::new(pages.files.files().clone(), 1),
            };
            let desk = Arc::new(Desk::new(own));
            let shared = desk.clone();
            let Ok(thread) = Builder::new().spawn(move || shared.work()) else { break };
            crew.threads.push(thread);
            crew.desks.push((desk, Batch::default()));
        }
        if crew.desks.is_empty() { return Err(pages); }
        let share = (pages.most / crew.desks.len()).max(1);
        for (desk, _) in &crew.desks {
            let mut own = desk.pages();
            own.most = share;
            own.clock = pages.clock;
        }
        for (key, held) in pages.held {
            if let Some((desk, _)) = crew.desks.get(crew.owner(key.0, key.1)) { desk.pages().held.insert(key, held); }
        }
        Ok(crew)
    }

    fn owner(&self, rel: u32, block: u32) -> usize {
        let place = (u64::from(rel) << 32) | u64::from(block / NEIGHBOURS);
        (place.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) as usize % self.desks.len().max(1)
    }

    pub fn put(&mut self, c: Change, payload: &[u8]) -> Result<(), SqlError> {
        let owner = self.owner(c.rel, c.block);
        let (desk, batch) = self.desks.get_mut(owner).ok_or_else(corrupt)?;
        // Undo gives its changes one by one, which isn't worth a thread.
        if self.alone { return desk.pages().apply(c, payload); }
        self.idle = false;
        batch.bytes.extend_from_slice(payload);
        batch.changes.push((c, batch.bytes.len()));
        if batch.bytes.len() < BATCH && batch.changes.len() < CHANGES { return Ok(()); }
        if desk.send(batch, true) { return Ok(()); }
        self.settle()?;
        Err(corrupt())
    }

    /// Wait until all is applied. Of several errors the first in the order of
    /// the log counts: the one that a single thread would have met.
    pub fn settle(&mut self) -> Result<(), SqlError> {
        if self.idle { return Ok(()); }
        for (desk, batch) in &mut self.desks {
            if !batch.changes.is_empty() || batch.flush { desk.send(batch, false); }
        }
        let mut first: Option<(u64, SqlError)> = None;
        for (desk, _) in &self.desks {
            if let Some(e) = desk.settle() {
                if first.as_ref().map_or(true, |f| e.0 < f.0) { first = Some(e); }
            }
        }
        self.idle = first.is_none();
        match first { Some((_, e)) => Err(e), None => Ok(()) }
    }

    /// Bring every page to its file.
    pub fn flush(&mut self) -> Result<(), SqlError> {
        for (_, batch) in &mut self.desks { batch.flush = true; }
        self.idle = false;
        self.settle()
    }

    /// Wait like `settle`, and make later changes in the thread that puts them.
    /// The log ends at `end`.
    pub fn dismiss(&mut self, end: u64) -> Result<(), SqlError> {
        self.settle()?;
        for (desk, _) in &self.desks { desk.pages().ended(end); }
        self.alone = true;
        Ok(())
    }

    #[cfg(test)]
    pub fn len(&self) -> usize { self.desks.iter().map(|(desk, _)| desk.pages().len()).sum() }
}

/// No thread outlives the crew, however recovery ends. What still waits then
/// isn't applied.
impl Drop for Crew {
    fn drop(&mut self) {
        for (desk, _) in &self.desks { desk.close(); }
        for thread in self.threads.drain(..) { let _ = thread.join(); }
    }
}
