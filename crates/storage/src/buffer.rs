//! CLOCK buffer pool. A guard takes the frame's box and marks the frame as
//! its own until it is dropped. No page-table lock survives a file or WAL
//! call. A frame gets its memory with the first page it holds, so a server
//! that reads little uses little. From then on it keeps that memory, and
//! pages are copied into it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use types::SqlError;
use crate::loader::{Loader, Room, Waits};
use crate::{internal, page, DataFiles, Page, PAGE_SIZE};

pub type PageId = (u32, u32);

/// How often `flush_pages` lets others go on with a page whose WAL it flushes.
const TURNS: u32 = 3;

/// Frames get their memory together: first for so many, then for as many again
/// as have some, up to the second number. Frames are never given up, and one
/// by one they would lie among what a load has in memory only for a while.
/// The space between them would then be of little use to others.
const FIRST: usize = 16;
const MOST: usize = 2048;

/// An adapter for the engine's WAL. Success promises durability through lsn.
pub trait WalFlush: Send + Sync {
    fn flush_to(&self, lsn: u64) -> Result<(), SqlError>;
}

struct Frame {
    key: Option<PageId>,
    /// None while a guard holds the page, and before the first one.
    data: Option<Box<Page>>,
    /// A guard has this frame.
    pinned: bool,
    recent: bool,
    dirty: Option<u64>,
}

struct Table {
    frames: Vec<Frame>,
    index: BTreeMap<PageId, usize>,
    hand: usize,
    /// Frames that `flush_pages` writes out right now.
    flushing: BTreeSet<usize>,
    /// How many threads wait for a page. Nobody is woken without need: that
    /// is a system call, and nearly every page is given back unwanted.
    waiting: usize,
    /// How many threads load a page for later (`warm`).
    warming: usize,
}

impl Table {
    /// At most two revolutions, even when every frame is pinned.
    fn victim(&mut self) -> Result<usize, SqlError> {
        for _ in 0..2 {
            for _ in 0..self.frames.len() {
                let i = self.hand;
                self.hand = if i + 1 == self.frames.len() { 0 } else { i + 1 };
                let f = self.frames.get_mut(i).ok_or_else(internal)?;
                if !f.pinned {
                    if !f.recent {
                        return Ok(i);
                    }
                    f.recent = false;
                }
            }
        }
        Err(SqlError::new("53000", "no unpinned buffers available".to_string()))
    }
}

/// Memory for frames that have none yet.
struct Spare {
    /// How many pages there were, with those that frames have now.
    made: usize,
    pages: Vec<Box<Page>>,
}

/// Says without a lock that a page is in the pool and was logged up to `lsn`.
/// Two pages may have the same one, and the last to come has it. So it is only a
/// hint: whoever goes by it must be as right without it.
#[derive(Default)]
struct Hint {
    /// The page, or 0. No relation has the number 0.
    page: AtomicU64,
    lsn: AtomicU64,
}

/// There is a hint for so many frames. It takes 16 bytes.
const PER_HINT: usize = 4;

fn packed((rel, n): PageId) -> u64 { u64::from(rel) << 32 | u64::from(n) }

pub struct BufferPool {
    /// The number of frames, which never changes.
    size: usize,
    files: Arc<DataFiles>,
    wal: Arc<dyn WalFlush>,
    table: Mutex<Table>,
    available: Condvar,
    /// The checkpoint horizon.
    redo: AtomicU64,
    spare: Mutex<Spare>,
    hints: Vec<Hint>,
    /// Heaps whose room somebody should learn, see `want_survey`.
    wanted: Mutex<Vec<u32>>,
    loader: Arc<Loader>,
    /// What leaves this pool is kept elsewhere in memory. Only one pool of the
    /// same files may do that: a page that another one has changed isn't what
    /// this one has.
    keeps: AtomicBool,
    /// Raised before each change of a page, when the page is listed already.
    edits: AtomicU64,
    /// How many scans read ahead now.
    scans: AtomicUsize,
}

/// Readers also pin exclusively in M2. Drop before pinning the same page again.
pub struct ReadGuard<'a> {
    pool: &'a BufferPool,
    index: usize,
    data: Option<Box<Page>>,
    dirty: bool,
}

impl ReadGuard<'_> {
    pub fn page(&self) -> Result<&Page, SqlError> {
        self.data.as_deref().ok_or_else(internal)
    }
}

impl Drop for ReadGuard<'_> {
    fn drop(&mut self) {
        let mut logged = None;
        let mut table = self.pool.lock();
        if let Some(frame) = table.frames.get_mut(self.index) {
            frame.data = self.data.take();
            frame.pinned = false;
            frame.dirty = if self.dirty {
                frame.data.as_ref().map(|p| page::lsn(p))
            } else {
                None
            };
            logged = frame.key.zip(frame.dirty);
        }
        let wanted = table.waiting > 0;
        drop(table);
        if let Some((key, lsn)) = logged { self.pool.hint(key, lsn); }
        if wanted { self.pool.available.notify_all(); }
    }
}

/// A mutable borrow marks the frame dirty, even if the caller changes no bytes.
pub struct WriteGuard<'a>(ReadGuard<'a>);

/// The right to use one frame for a page that is only needed later.
pub struct Ahead<'a>(&'a BufferPool);

impl Drop for Ahead<'_> {
    fn drop(&mut self) {
        let mut table = self.0.lock();
        table.warming = table.warming.saturating_sub(1);
    }
}

impl WriteGuard<'_> {
    pub fn page(&self) -> Result<&Page, SqlError> {
        self.0.page()
    }

    pub fn page_mut(&mut self) -> Result<&mut Page, SqlError> {
        self.0.pool.edit();
        self.0.dirty = true;
        self.0.data.as_deref_mut().ok_or_else(internal)
    }

    /// Put another image in the page's place.
    pub(crate) fn replace(&mut self, p: Box<Page>) {
        self.0.pool.edit();
        self.0.dirty = true;
        self.0.data = Some(p);
    }
}

impl BufferPool {
    pub fn new(files: Arc<DataFiles>, frames: usize, wal: Arc<dyn WalFlush>)
        -> Result<BufferPool, SqlError> {
        if frames == 0 {
            return Err(SqlError::new("22023", "empty buffer pool".to_string()));
        }
        let mut table = Table { frames: Vec::new(), index: BTreeMap::new(), hand: 0,
            flushing: BTreeSet::new(), waiting: 0, warming: 0 };
        table.frames.try_reserve_exact(frames)
            .map_err(|_| SqlError::new("53200", "out of memory".to_string()))?;
        for _ in 0..frames {
            table.frames.push(Frame {
                key: None, data: None, pinned: false, recent: false, dirty: None,
            });
        }
        let mut hints = Vec::new();
        let count = (frames / PER_HINT).max(1);
        hints.try_reserve_exact(count).map_err(|_| SqlError::new("53200", "out of memory".to_string()))?;
        hints.resize_with(count, Hint::default);
        let loader = Arc::new(Loader::new(files.clone()));
        Ok(BufferPool { loader, keeps: AtomicBool::new(false), edits: AtomicU64::new(0), scans: AtomicUsize::new(0), files, wal, size: frames, table: Mutex::new(table), available: Condvar::new(), redo: AtomicU64::new(0),
            spare: Mutex::new(Spare { made: 0, pages: Vec::new() }), hints, wanted: Mutex::new(Vec::new()) })
    }

    /// Where the hint of a page is. Pages next to each other have their own.
    fn hint_of(&self, (rel, n): PageId) -> Option<&Hint> {
        let place = u64::from(rel).wrapping_mul(0x9E37_79B9).wrapping_add(u64::from(n));
        self.hints.get((place as usize).checked_rem(self.hints.len())?)
    }

    fn hint(&self, key: PageId, lsn: u64) {
        if let Some(hint) = self.hint_of(key) {
            hint.lsn.store(lsn, Ordering::Relaxed);
            hint.page.store(packed(key), Ordering::Relaxed);
        }
    }

    /// The pool gives up a page.
    fn unhint(&self, key: PageId) {
        if let Some(hint) = self.hint_of(key).filter(|h| h.page.load(Ordering::Relaxed) == packed(key)) {
            hint.page.store(0, Ordering::Relaxed);
        }
    }

    /// Whether a hint says that the page is here and that its next change
    /// needn't log all of it.
    fn hinted(&self, key: PageId) -> bool {
        self.hint_of(key).map_or(false, |h| h.page.load(Ordering::Relaxed) == packed(key)
            && h.lsn.load(Ordering::Relaxed) > self.redo.load(Ordering::Acquire))
    }

    pub fn files(&self) -> &Arc<DataFiles> {
        &self.files
    }

    /// Sync what was written to the files that `chosen` accepts.
    pub fn sync_files(&self, chosen: &dyn Fn(u32) -> bool) -> Result<(), SqlError> {
        DataFiles::sync_all(&self.files, chosen)
    }

    // Rattle aborts on panic, so the dialect's poison branch is unreachable.
    fn lock(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The memory of a frame that had none.
    fn room(&self) -> Box<Page> {
        let mut spare = self.spare.lock().unwrap_or_else(|e| e.into_inner());
        if spare.pages.is_empty() {
            let count = spare.made.clamp(FIRST, MOST).min(self.size.saturating_sub(spare.made));
            for _ in 0..count { spare.pages.push(Box::new([0; PAGE_SIZE])); }
            spare.made = spare.made.saturating_add(count);
        }
        let page = spare.pages.pop();
        drop(spare);
        match page { Some(page) => page, None => Box::new([0; PAGE_SIZE]) }
    }

    /// Have a page in the memory of a frame.
    fn fill(&self, data: &mut Option<Box<Page>>, image: &Page) {
        let mut own = match data.take() { Some(own) => own, None => self.room() };
        *own = *image;
        *data = Some(own);
    }

    /// Wait until a page is given back or loaded.
    fn wait<'a>(&self, mut table: MutexGuard<'a, Table>) -> Result<MutexGuard<'a, Table>, SqlError> {
        table.waiting = table.waiting.saturating_add(1);
        let mut table = self.available.wait(table).map_err(|_| internal())?;
        table.waiting = table.waiting.saturating_sub(1);
        Ok(table)
    }

    /// Set the checkpoint horizon under the engine's writer lock.
    pub fn set_redo_lsn(&self, lsn: u64) {
        self.redo.store(lsn, Ordering::Release);
    }

    /// Whether the next change of the page has to log all of it. Certain
    /// only for who holds the engine's writer lock.
    pub fn needs_image(&self, p: &Page) -> bool {
        page::lsn(p) <= self.redo.load(Ordering::Acquire)
    }

    /// A copy of a page of rows whose next change has to log all of it, if
    /// the pool has the page and nobody uses it. Whoever is about to change
    /// the page can make the record from that before it's their turn. The
    /// page is still the same then if its LSN is.
    pub fn unlogged(&self, rel: u32, n: u32) -> Option<Box<Page>> {
        let mut table = self.lock();
        let i = *table.index.get(&(rel, n))?;
        let f = table.frames.get(i)?;
        // While another page makes room for it, the frame has the old one.
        if f.pinned || f.key != Some((rel, n)) { return None; }
        let p = f.data.as_deref()?;
        if page::lsn(p) == 0 || !self.needs_image(p) { return None; }
        let guard = self.take(&mut table, i).ok()?;
        drop(table);
        let p = guard.page().ok()?;
        if page::header(p).ok()?.page_type != page::HEAP { return None; }
        Some(Box::new(*p))
    }

    fn take<'a>(&'a self, table: &mut Table, i: usize) -> Result<ReadGuard<'a>, SqlError> {
        let f = table.frames.get_mut(i).ok_or_else(internal)?;
        if f.pinned { return Err(internal()); }
        f.pinned = true;
        Ok(ReadGuard { pool: self, index: i, data: f.data.take(), dirty: f.dirty.is_some() })
    }

    /// The only path from a dirty frame to disk. A failure leaves it dirty.
    fn write(&self, guard: &mut ReadGuard<'_>, key: Option<PageId>) -> Result<(), SqlError> {
        if guard.dirty {
            let (rel, n) = key.ok_or_else(internal)?;
            let p = guard.page()?;
            self.wal.flush_to(page::lsn(p))?;
            self.files.write_page(rel, n, p)?;
            guard.dirty = false;
        }
        Ok(())
    }

    /// On a miss reserve *both* names during I/O. Old-page readers must
    /// wait for write-out and new-page readers must not load a duplicate.
    pub fn pin_read(&self, rel: u32, n: u32) -> Result<ReadGuard<'_>, SqlError> { self.pin(rel, n, true) }

    /// Put the logged image of a page that has just been added to its file
    /// into the pool. Nobody has written to that page yet, so the file has
    /// nothing to say about it and isn't read.
    pub fn put_new(&self, rel: u32, n: u32, image: Box<Page>) -> Result<(), SqlError> {
        let mut guard = self.pin(rel, n, false)?;
        self.edit();
        self.fill(&mut guard.data, &image);
        guard.dirty = true;
        Ok(())
    }

    /// The same with an image whose record ends at `lsn`, which it lacks.
    pub fn put_logged(&self, rel: u32, n: u32, image: &Page, lsn: u64) -> Result<(), SqlError> {
        let mut guard = self.pin(rel, n, false)?;
        self.edit();
        self.fill(&mut guard.data, image);
        if let Some(own) = &mut guard.data { page::set_lsn(own, lsn); }
        guard.dirty = true;
        Ok(())
    }

    /// A page whose next change replaces all of it. So it comes empty, and its
    /// file isn't read. The caller makes that change before anyone may look.
    pub fn pin_blank(&self, rel: u32, n: u32) -> Result<WriteGuard<'_>, SqlError> {
        let mut guard = self.pin(rel, n, false)?;
        self.edit();
        self.fill(&mut guard.data, &[0; PAGE_SIZE]);
        guard.dirty = true;
        Ok(WriteGuard(guard))
    }

    /// Without `load` a page that isn't in the pool comes with whatever the
    /// frame had. The caller must fill it before anyone else can look.
    fn pin(&self, rel: u32, n: u32, load: bool) -> Result<ReadGuard<'_>, SqlError> {
        let key = (rel, n);
        let mut table = self.lock();
        while let Some(&i) = table.index.get(&key) {
            let f = table.frames.get_mut(i).ok_or_else(internal)?;
            if !f.pinned {
                f.recent = true;
                return self.take(&mut table, i);
            }
            table = self.wait(table)?;
        }
        let i = table.victim()?;
        let old = table.frames.get(i).ok_or_else(internal)?.key;
        let mut guard = self.take(&mut table, i)?;
        table.index.insert(key, i);
        drop(table);

        let loaded = match self.write(&mut guard, old) {
            Ok(()) => {
                self.keep(old, &guard);
                if load { self.loader.read(rel, n).map(Some) } else { Ok(None) }
            }
            Err(error) => Err(error),
        };
        let mut table = self.lock();
        match loaded {
            Err(error) => {
                table.index.remove(&key);
                drop(table);
                Err(error)
            }
            Ok(image) => {
                if let Some(previous) = old {
                    table.index.remove(&previous);
                    self.unhint(previous);
                }
                let f = table.frames.get_mut(i).ok_or_else(internal)?;
                f.key = Some(key);
                f.recent = true;
                f.dirty = None;
                let wanted = table.waiting > 0;
                drop(table);
                if let Some(image) = image { self.fill(&mut guard.data, &image); }
                if wanted { self.available.notify_all(); }
                Ok(guard)
            }
        }
    }

    /// A page that was written leaves the pool. Nobody else gets at it yet.
    fn keep(&self, old: Option<PageId>, guard: &ReadGuard<'_>) {
        if !self.keeps.load(Ordering::Relaxed) { return; }
        if let (Some(old), Some(p)) = (old, guard.data.as_deref()) { self.files.kept().put(old, p); }
    }

    /// Only scans that read ahead ask for this. One that begins after it was
    /// found that there is none looks into the pool later, and finds this page.
    fn edit(&self) { if self.scans.load(Ordering::SeqCst) > 0 { self.edits.fetch_add(1, Ordering::SeqCst); } }

    /// One more scan reads ahead. Returns how many did before.
    pub(crate) fn scan_begins(&self) -> usize { self.scans.fetch_add(1, Ordering::SeqCst) }

    pub(crate) fn scan_ends(&self) { self.scans.fetch_sub(1, Ordering::SeqCst); }

    /// While this stays the same, no page has been changed since the scan began.
    pub(crate) fn edits(&self) -> u64 { self.edits.load(Ordering::SeqCst) }

    /// Those who wait for the log should say so here: the disk is theirs.
    pub fn waits(&self) -> &Waits { self.loader.waits() }

    /// From now on keep pages that leave the pool, as far as `room` allows. It
    /// hears how many bytes that takes now and how many the files have. For a
    /// thread that comes back whenever this says.
    pub fn tend(&self, room: &dyn Fn(usize, u64) -> Room) -> Duration {
        self.keeps.store(true, Ordering::Relaxed);
        Loader::tend(&self.loader, room)
    }

    #[cfg(test)]
    pub(crate) fn loader(&self) -> &Loader { &self.loader }

    /// Bring a page to memory that somebody is about to change, so that this
    /// thread waits for the disk and not the one that has all writers behind
    /// it. Whatever goes wrong is found again when the page is needed. Most
    /// of the frames stay free for others.
    pub fn warm(&self, rel: u32, n: u32) {
        let mut table = self.lock();
        if let Some(&i) = table.index.get(&(rel, n)) {
            if let Some(f) = table.frames.get_mut(i) { f.recent = true; }
            return;
        }
        drop(table);
        let Some(_ahead) = self.ahead() else { return; };
        if self.files.num_pages(rel).map_or(false, |end| n < end) {
            let _ = self.pin_read(rel, n);
        }
    }

    /// Whoever looks at pages only to prepare something asks for this first,
    /// and has one page at a time. None if too many do that already, as the
    /// one that has all writers behind it must always find a frame.
    pub fn ahead(&self) -> Option<Ahead<'_>> {
        let mut table = self.lock();
        if table.warming >= table.frames.len() / 8 { return None; }
        table.warming = table.warming.saturating_add(1);
        Some(Ahead(self))
    }

    /// Those of `pages` that aren't in memory, or of which `unlogged` may make
    /// a copy. That is none for most commits, and as a rule the hints say so.
    /// If one is wrong, the page is loaded or copied when it is changed.
    /// Somebody is about to change all of them, as with `warm`.
    pub fn unready(&self, pages: &BTreeSet<PageId>) -> Vec<PageId> {
        let mut rest = Vec::new();
        for key in pages { if !self.hinted(*key) { rest.push(*key); } }
        if rest.is_empty() { return rest; }
        let pages = std::mem::take(&mut rest);
        let mut table = self.lock();
        for key in &pages {
            let f = match table.index.get(key).copied() { Some(i) => table.frames.get_mut(i), None => None };
            let Some(f) = f else { rest.push(*key); continue; };
            f.recent = true;
            if f.pinned || f.key != Some(*key) { continue; }
            if f.data.as_deref().map_or(false, |p| page::lsn(p) != 0 && self.needs_image(p)) { rest.push(*key); }
        }
        rest
    }

    /// Somebody should learn how much room the pages of this heap have.
    pub(crate) fn want_survey(&self, rel: u32) {
        if let Ok(mut wanted) = self.wanted.lock() { wanted.push(rel); }
    }

    /// The heap that has waited longest for that. It is off the list then.
    pub fn wanted_survey(&self) -> Option<u32> {
        let mut wanted = self.wanted.lock().ok()?;
        if wanted.is_empty() { None } else { Some(wanted.remove(0)) }
    }

    /// Which of these pages of a relation the pool has, or is writing out.
    pub(crate) fn present(&self, rel: u32, first: u32, end: u32) -> Vec<u32> {
        self.lock().index.range((rel, first)..(rel, end)).map(|(key, _)| key.1).collect()
    }

    /// How many pages the pool has room for.
    pub fn frames(&self) -> usize { self.size }

    pub fn pin_write(&self, rel: u32, n: u32) -> Result<WriteGuard<'_>, SqlError> {
        Ok(WriteGuard(self.pin_read(rel, n)?))
    }

    /// Last published page LSNs, including dirty victims still in write-out.
    pub fn dirty_pages(&self) -> Vec<(PageId, u64)> {
        let table = self.lock();
        let mut pages = Vec::new();
        for f in &table.frames {
            if let (Some(key), Some(lsn)) = (f.key, f.dirty) {
                pages.push((key, lsn));
            }
        }
        pages
    }

    /// Visit each frame once. Call without any guards. Pages changed after
    /// their turn can remain dirty. The checkpoint must sync relation files.
    pub fn flush_all(&self) -> Result<(), SqlError> {
        let count = self.size;
        for i in 0..count {
            let mut table = self.lock();
            while table.frames.get(i).ok_or_else(internal)?.pinned {
                table = self.wait(table)?;
            }
            let key = table.frames.get(i).ok_or_else(internal)?.key;
            let mut guard = self.take(&mut table, i)?;
            drop(table);
            self.write(&mut guard, key)?;
        }
        Ok(())
    }

    /// Write back those of these pages that are still dirty, beside others that
    /// use the pool. Once it returns, each has been written since the call or
    /// before. A page in use is waited for. One whose WAL isn't on disk yet is
    /// left to its users while that is flushed, unless it is changed again and
    /// again.
    pub fn flush_pages(&self, pages: &[PageId]) -> Result<(), SqlError> {
        for &key in pages {
            let mut durable = 0u64;
            let mut turns = 0u32;
            loop {
                let mut table = self.lock();
                // Whoever took the frame for another page wrote this one.
                let Some(&i) = table.index.get(&key) else { break };
                let f = table.frames.get(i).ok_or_else(internal)?;
                if f.pinned {
                    drop(self.wait(table)?);
                    continue;
                }
                let Some(lsn) = f.dirty else { break };
                if lsn > durable && turns < TURNS {
                    drop(table);
                    self.wal.flush_to(lsn)?;
                    durable = lsn;
                    turns = turns.saturating_add(1);
                    continue;
                }
                let mut guard = self.take(&mut table, i)?;
                table.flushing.insert(i);
                drop(table);
                let written = self.write(&mut guard, Some(key));
                drop(guard);
                self.lock().flushing.remove(&i);
                written?;
                break;
            }
        }
        Ok(())
    }

    /// Forget a dropped relation under the engine's exclusive DDL lock.
    pub fn discard_relation(&self, rel: u32) -> Result<(), SqlError> {
        let mut table = self.lock();
        // Only `flush_pages` may still have a page of it, and not for long.
        while table.flushing.iter().any(|&i| table.frames.get(i)
            .map_or(false, |f| f.pinned && f.key.map_or(false, |k| k.0 == rel))) {
            table = self.wait(table)?;
        }
        let mut gone = Vec::new();
        for (&key, &i) in &table.index {
            if key.0 == rel {
                if table.frames.get(i).ok_or_else(internal)?.pinned {
                    return Err(SqlError::new("55006", "relation is in use".to_string()));
                }
                gone.push((key, i));
            }
        }
        for (key, i) in gone {
            table.index.remove(&key);
            let f = table.frames.get_mut(i).ok_or_else(internal)?;
            f.key = None;
            f.dirty = None;
            f.recent = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_page;

    struct Recorder {
        calls: Mutex<Vec<u64>>,
        files: Arc<DataFiles>,
        fail: Mutex<bool>,
    }

    impl WalFlush for Recorder {
        fn flush_to(&self, lsn: u64) -> Result<(), SqlError> {
            // Each block is changed once. A premature write would be visible here.
            assert!(lsn > 0 && lsn <= 100);
            let before = self.files.read_page(1, (lsn - 1) as u32)?;
            assert!(page::lsn(&before) == 0);
            if *self.fail.lock().unwrap() {
                return Err(internal());
            }
            self.calls.lock().unwrap().push(lsn);
            Ok(())
        }
    }

    #[test]
    fn clock_and_wal_order() {
        let files = Arc::new(DataFiles::open(&crate::scratch("clock")).unwrap());
        files.create(1).unwrap();
        let wal = Arc::new(Recorder {
            calls: Mutex::new(Vec::new()), files: files.clone(), fail: Mutex::new(true),
        });
        let pool = BufferPool::new(files.clone(), 4, wal.clone()).unwrap();
        assert!(pool.lock().frames.iter().all(|f| f.data.is_none()));
        // A page that can't be read leaves its frame usable.
        assert!(pool.pin_read(1, 0).is_err());
        assert!(pool.lock().frames.iter().all(|f| !f.pinned && f.key.is_none()));
        pool.flush_all().unwrap();
        for n in 0..100 {
            assert!(files.extend(1) == Ok(n));
            if n == 4 {
                let mut pins = Vec::new();
                for k in 0..4 {
                    pins.push(pool.pin_read(1, k).unwrap());
                }
                assert!(pool.pin_read(1, n).err().unwrap().code == "53000");
                drop(pins);
                assert!(pool.pin_read(1, n).is_err());
                assert!(pool.dirty_pages().len() == 4);
                *wal.fail.lock().unwrap() = false;
            }
            let mut guard = pool.pin_write(1, n).unwrap();
            let p = guard.page_mut().unwrap();
            heap_page::init(p);
            page::set_lsn(p, n as u64 + 1);
        }
        assert!(pool.dirty_pages().len() == 4);
        pool.flush_all().unwrap();
        assert!(pool.dirty_pages().is_empty());
        for n in 0..100 {
            let guard = pool.pin_read(1, n).unwrap();
            assert!(page::lsn(guard.page().unwrap()) == n as u64 + 1);
        }
        let mut calls = wal.calls.lock().unwrap();
        calls.sort();
        assert!(calls.len() == 100);
        for (i, &lsn) in calls.iter().enumerate() {
            assert!(lsn == i as u64 + 1);
        }
    }

    /// A frame keeps its memory whatever page it gets, however it gets it, and
    /// there is no more of it than for all frames.
    #[test]
    fn frames_keep_their_memory() {
        let files = Arc::new(DataFiles::open(&crate::scratch("keep")).unwrap());
        files.create(1).unwrap();
        let mut image = [0; page::PAGE_SIZE];
        heap_page::init(&mut image);
        for n in 0..200 {
            assert!(files.extend(1) == Ok(n));
            page::set_lsn(&mut image, n as u64 + 1);
            files.write_page(1, n, &image).unwrap();
        }
        let places = |pool: &BufferPool| -> Vec<Option<usize>> {
            pool.lock().frames.iter().map(|f| f.data.as_ref().map(|p| p.as_ptr() as usize)).collect()
        };
        let pool = BufferPool::new(files.clone(), 50, Arc::new(Durable)).unwrap();
        for n in 0..50 { drop(pool.pin_read(1, n).unwrap()); }
        let had = places(&pool);
        assert!(had.iter().all(|p| p.is_some()) && had.iter().collect::<BTreeSet<_>>().len() == 50);
        let spare = pool.spare.lock().unwrap();
        assert!(spare.made == 50 && spare.pages.is_empty());
        drop(spare);
        for n in 50..200u32 {
            if n % 3 == 0 {
                page::set_lsn(&mut image, 1000);
                pool.put_new(1, n, Box::new(image)).unwrap();
            }
            let lsn = page::lsn(pool.pin_read(1, n).unwrap().page().unwrap());
            assert!(lsn == if n % 3 == 0 { 1000 } else { n as u64 + 1 });
        }
        assert!(places(&pool) == had && pool.spare.lock().unwrap().made == 50);
        // A page that isn't there takes nothing from the one that is.
        assert!(pool.pin_read(1, 200).is_err());
        assert!(page::lsn(pool.pin_read(1, 199).unwrap().page().unwrap()) == 200);
        assert!(places(&pool) == had);
    }

    #[test]
    fn warm_leaves_most_frames_alone() {
        let files = Arc::new(DataFiles::open(&crate::scratch("warm")).unwrap());
        files.create(1).unwrap();
        let mut image = [0; page::PAGE_SIZE];
        heap_page::init(&mut image);
        for n in 0..20 {
            assert!(files.extend(1) == Ok(n));
            files.write_page(1, n, &image).unwrap();
        }
        let held = |pool: &BufferPool| pool.lock().frames.iter().filter(|f| f.key.is_some()).count();
        // Too small to spare one.
        let pool = BufferPool::new(files.clone(), 7, Arc::new(Durable)).unwrap();
        pool.warm(1, 0);
        assert!(held(&pool) == 0);
        let pool = BufferPool::new(files.clone(), 8, Arc::new(Durable)).unwrap();
        for n in [3, 4, 3, 20, 4] { pool.warm(1, n); }
        // No such relation, which is nobody's business here.
        pool.warm(2, 0);
        let table = pool.lock();
        assert!(table.index.keys().copied().collect::<Vec<_>>() == vec![(1, 3), (1, 4)]);
        assert!(table.warming == 0 && table.waiting == 0 && table.frames.iter().all(|f| !f.pinned));
    }

    #[test]
    fn whoever_waits_for_a_page_gets_it() {
        let files = Arc::new(DataFiles::open(&crate::scratch("handed_over")).unwrap());
        files.create(1).unwrap();
        assert!(files.extend(1) == Ok(0));
        let pool = Arc::new(BufferPool::new(files, 2, Arc::new(Durable)).unwrap());
        heap_page::init(pool.pin_write(1, 0).unwrap().page_mut().unwrap());
        let mut threads = Vec::new();
        for _ in 0..8 {
            let pool = pool.clone();
            threads.push(std::thread::spawn(move || for _ in 0..2000 {
                let mut g = pool.pin_write(1, 0).unwrap();
                let p = g.page_mut().unwrap();
                let lsn = page::lsn(p);
                page::set_lsn(p, lsn + 1);
            }));
        }
        for t in threads { assert!(t.join().is_ok()); }
        assert!(page::lsn(pool.pin_read(1, 0).unwrap().page().unwrap()) == 16000);
        assert!(pool.lock().waiting == 0);
    }

    struct Durable;

    impl WalFlush for Durable {
        fn flush_to(&self, _lsn: u64) -> Result<(), SqlError> { Ok(()) }
    }

    #[test]
    fn flushed_beside_others() {
        let files = Arc::new(DataFiles::open(&crate::scratch("beside")).unwrap());
        files.create(1).unwrap();
        let pool = Arc::new(BufferPool::new(files.clone(), 8, Arc::new(Durable)).unwrap());
        for n in 0..12 {
            assert!(files.extend(1) == Ok(n));
            let mut guard = pool.pin_write(1, n).unwrap();
            let p = guard.page_mut().unwrap();
            heap_page::init(p);
            page::set_lsn(p, n as u64 + 1);
        }
        // The first four gave their frames to others, and were written then.
        let mut used = pool.pin_write(1, 5).unwrap();
        let other = pool.clone();
        let pages: Vec<PageId> = (0..10).map(|n| (1, n)).collect();
        let worker = std::thread::spawn(move || other.flush_pages(&pages).is_ok());
        while pool.dirty_pages().iter().any(|e| (e.0).1 == 4) { std::thread::yield_now(); }
        assert!(!worker.is_finished());
        page::set_lsn(used.page_mut().unwrap(), 50);
        drop(used);
        assert!(worker.join().unwrap());
        let left: Vec<u32> = pool.dirty_pages().iter().map(|e| (e.0).1).collect();
        assert!(left == vec![10, 11]);
        for n in 0..10u32 {
            assert!(page::lsn(&files.read_page(1, n).unwrap()) == if n == 5 { 50 } else { n as u64 + 1 });
        }
        assert!(pool.lock().flushing.is_empty() && pool.lock().waiting == 0);
        pool.discard_relation(1).unwrap();
        assert!(pool.dirty_pages().is_empty());
    }

    #[test]
    fn dropped_while_flushed() {
        let files = Arc::new(DataFiles::open(&crate::scratch("dropped")).unwrap());
        let pool = Arc::new(BufferPool::new(files.clone(), 64, Arc::new(Durable)).unwrap());
        for rel in 1..40u32 {
            files.create(rel).unwrap();
            for n in 0..20 {
                assert!(files.extend(rel) == Ok(n));
                let mut guard = pool.pin_write(rel, n).unwrap();
                let p = guard.page_mut().unwrap();
                heap_page::init(p);
                page::set_lsn(p, 1);
            }
            let other = pool.clone();
            let pages: Vec<PageId> = (0..20).map(|n| (rel, n)).collect();
            let worker = std::thread::spawn(move || other.flush_pages(&pages).is_ok());
            pool.discard_relation(rel).unwrap();
            files.drop_relation(rel).unwrap();
            assert!(worker.join().unwrap());
        }
    }

    #[test]
    fn unlogged_pages_are_copied() {
        struct Quiet;
        impl WalFlush for Quiet { fn flush_to(&self, _: u64) -> Result<(), SqlError> { Ok(()) } }
        let files = Arc::new(DataFiles::open(&crate::scratch("unlogged")).unwrap());
        files.create(1).unwrap();
        let pool = BufferPool::new(files.clone(), 4, Arc::new(Quiet)).unwrap();
        for n in 0..4 {
            assert!(files.extend(1) == Ok(n));
            // The last one stays as the file has it.
            if n == 3 { break; }
            let mut guard = pool.pin_write(1, n).unwrap();
            let p = guard.page_mut().unwrap();
            heap_page::init(p);
            if n == 2 { *p = [0; crate::PAGE_SIZE]; }
            page::set_lsn(p, 5);
        }
        assert!(pool.unlogged(1, 0).is_none());
        let all: BTreeSet<PageId> = [(1, 0), (1, 1), (1, 2), (1, 3), (2, 0)].into_iter().collect();
        assert!(pool.unready(&all) == vec![(1, 3), (2, 0)]);
        pool.set_redo_lsn(5);
        assert!(pool.unready(&all) == vec![(1, 0), (1, 1), (1, 2), (1, 3), (2, 0)]);
        let copy = pool.unlogged(1, 0).unwrap();
        assert!(*copy == *pool.pin_read(1, 0).unwrap().page().unwrap());
        // It lets go of the page, and waits for nobody who has it.
        let guard = pool.pin_write(1, 1).unwrap();
        assert!(pool.unlogged(1, 1).is_none() && pool.unready(&all).first() == Some(&(1, 0)) && !pool.unready(&all).contains(&(1, 1)));
        drop(guard);
        assert!(pool.unlogged(1, 1).is_some() && pool.unlogged(1, 1).is_some());
        // Not a page of rows, not in memory, and never written.
        assert!(pool.unlogged(1, 2).is_none() && pool.unlogged(1, 3).is_none() && pool.unlogged(2, 0).is_none());
        drop(pool.pin_read(1, 3));
        assert!(pool.unlogged(1, 3).is_none());
        assert!(!pool.hinted((1, 0)) && pool.unready(&all).contains(&(1, 0)));
        page::set_lsn(pool.pin_write(1, 0).unwrap().page_mut().unwrap(), 6);
        assert!(pool.unlogged(1, 0).is_none());
        assert!(pool.hinted((1, 0)) && !pool.unready(&all).contains(&(1, 0)));
        // A hint goes with the next checkpoint, and with its page.
        pool.set_redo_lsn(6);
        assert!(!pool.hinted((1, 0)));
        pool.set_redo_lsn(5);
        assert!(pool.hinted((1, 0)));
        for _ in 4..9 { files.extend(1).unwrap(); }
        for n in 4..9 { drop(pool.pin_read(1, n).unwrap()); }
        assert!(!pool.hinted((1, 0)) && pool.unready(&all).contains(&(1, 0)));
    }
}
