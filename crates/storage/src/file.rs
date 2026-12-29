//! One seekable file per relation. Serialize seek plus transfer, since the
//! Rattle dialect exposes a shared file cursor and no positional read/write.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use types::SqlError;
use crate::changes::{Changes, Noted};
use crate::kept::Kept;
use crate::{internal, ops, page, Page, PAGE_SIZE};

const EXTENT: u64 = 1024 * 1024;

/// How many files `sync_all` syncs at a time. Each waits for the disk, and
/// the file system can serve several of them with one write of its journal.
const SYNCS: usize = 8;

/// A file and its cursor. Its lock is held while a page is read or written,
/// which may wait for the disk.
struct Handle {
    file: File,
    /// Whether the file may hold changes that no sync has covered. A file
    /// that was found at startup may: a killed server left them behind.
    unsynced: bool,
}

impl Handle {
    fn shared(file: File) -> Arc<Mutex<Handle>> { Arc::new(Mutex::new(Handle { file, unsynced: true })) }
}

/// The handles for reading a relation's file. Writes have one of their own, or
/// each would wait for the reads before it: a dirty page that makes room for
/// another one is written while the disk is busy with others of the same file.
struct Spares {
    /// The usual one, opened by the first read.
    usual: Mutex<Option<File>>,
    /// More of them, for those who want to read while the usual one is in use:
    /// the disk serves several at a time.
    idle: Mutex<Vec<File>>,
    /// How many of those more all relations have open.
    open: Arc<AtomicUsize>,
    /// How many relations have a usual one, and those `withheld`.
    readers: Arc<AtomicUsize>,
}

/// So many handles more than one per relation are open at most, and so many of
/// one relation stay open when nobody uses them.
const SPARES: usize = 128;
const IDLE: usize = 16;

/// So many relations have a handle for reading at most, as a process can't have
/// any number of files open. The others are read with the one for writes.
const READERS: usize = 256;

/// How many of them are out of reach from the start, as clients need most of
/// the files that this process may have open: an eighth is left for these.
fn withheld(limits: &str) -> usize {
    let most = limits.lines().find_map(|l| l.strip_prefix("Max open files"))
        .and_then(|l| l.split_whitespace().next()).and_then(|n| n.parse::<usize>().ok());
    // Without a number there is no limit.
    READERS.saturating_sub(most.map_or(READERS, |n| n / 8))
}

impl Spares {
    fn new(open: &Arc<AtomicUsize>, readers: &Arc<AtomicUsize>) -> Arc<Spares> {
        Arc::new(Spares { usual: Mutex::new(None), idle: Mutex::new(Vec::new()), open: open.clone(), readers: readers.clone() })
    }

    /// Have the usual one open, if there can be another.
    fn ready(&self, usual: &mut Option<File>, path: &str) {
        if usual.is_some() { return; }
        if self.readers.fetch_add(1, Ordering::Relaxed) < READERS {
            if let Ok(file) = File::open(path) { *usual = Some(file); return; }
        }
        self.readers.fetch_sub(1, Ordering::Relaxed);
    }

    /// None if there can't be another one now. The usual handle always works.
    fn take(&self, path: &str) -> Option<File> {
        if let Some(file) = self.idle.lock().ok()?.pop() { return Some(file); }
        if self.open.fetch_add(1, Ordering::Relaxed) < SPARES {
            if let Ok(file) = File::open(path) { return Some(file); }
        }
        self.open.fetch_sub(1, Ordering::Relaxed);
        None
    }

    fn give(&self, file: File) {
        if let Ok(mut idle) = self.idle.lock() {
            if idle.len() < IDLE { idle.push(file); return; }
        }
        self.open.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for Spares {
    fn drop(&mut self) {
        let left = self.idle.lock().map_or(0, |idle| idle.len());
        self.open.fetch_sub(left, Ordering::Relaxed);
        if self.usual.lock().map_or(false, |usual| usual.is_some()) { self.readers.fetch_sub(1, Ordering::Relaxed); }
    }
}

struct Relation {
    /// For writes and syncs. Whoever holds this lock doesn't ask for that of
    /// the relations.
    handle: Arc<Mutex<Handle>>,
    spares: Arc<Spares>,
    pages: u32,
    allocated: u64,
    written: Written,
}

/// Which blocks of a file this server has written since it started. All others
/// are as the one before it left them.
#[derive(Default)]
struct Written {
    /// It has made the file itself.
    all: bool,
    /// A bit for each block, as far as there are any.
    blocks: Vec<u64>,
}

impl Written {
    fn add(&mut self, n: u32) {
        if self.all { return; }
        let at = (n / 64) as usize;
        if at >= self.blocks.len() { self.blocks.resize(at.saturating_add(1), 0); }
        if let Some(b) = self.blocks.get_mut(at) { *b |= 1 << (n % 64); }
    }

    fn has(&self, n: u32) -> bool {
        self.all || self.blocks.get((n / 64) as usize).map_or(false, |b| *b >> (n % 64) & 1 == 1)
    }
}

impl Relation {
    /// Have at least so many pages.
    fn grow(&mut self, pages: u32) -> Result<(), SqlError> {
        if pages <= self.pages { return Ok(()); }
        if offset(pages) > self.allocated {
            let size = ((offset(pages) - 1) / EXTENT + 1) * EXTENT;
            let mut h = open(&self.handle)?;
            h.unsynced = true;
            h.file.set_len(size).map_err(io_error)?;
            drop(h);
            self.allocated = size;
        }
        self.pages = pages;
        Ok(())
    }
}

/// Own the directory lock for as long as any relation can be accessed.
pub struct DataFiles {
    base: String,
    /// Locked for a moment only, never while a page is read or written: every
    /// change of a row asks how many pages there are.
    relations: Mutex<BTreeMap<u32, Relation>>,
    /// See `Spares::open`.
    spares: Arc<AtomicUsize>,
    readers: Arc<AtomicUsize>,
    /// Where the log ended when the server started, once that is known.
    end: AtomicU64,
    /// Whether the server's messages say already that this was too early.
    told: AtomicBool,
    /// Pages in memory that are the same as in their files.
    kept: Kept,
    changes: Changes,
    /// The files are larger than the system's cache can be, so it needn't have
    /// what this process keeps itself.
    alone: AtomicBool,
    _lock: File,
}

fn io_error(error: io::Error) -> SqlError {
    SqlError::new("58030", format!("data file I/O error: {}", error))
}

fn invalid(rel: u32, n: u32) -> SqlError {
    SqlError::new("XX001", format!("invalid page in block {} of relation base/{}", n, rel))
}

fn missing(rel: u32) -> SqlError {
    SqlError::new("42P01", format!("relation base/{} is not open", rel))
}

fn too_large() -> SqlError {
    SqlError::new("54000", "relation too large".to_string())
}

fn offset(n: u32) -> u64 {
    n as u64 * PAGE_SIZE as u64
}

fn open(handle: &Mutex<Handle>) -> Result<MutexGuard<'_, Handle>, SqlError> {
    handle.lock().map_err(|_| internal())
}

/// Read pages from block `n` on, as many as `p` has room for.
fn read(file: &mut File, rel: u32, n: u32, p: &mut [u8]) -> Result<(), SqlError> {
    file.seek(SeekFrom::Start(offset(n))).map_err(io_error)?;
    file.read_exact(p).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof { invalid(rel, n) } else { io_error(e) }
    })
}

/// How PostgreSQL writes a position in the log.
fn position(lsn: u64) -> String { format!("{:X}/{:X}", lsn >> 32, lsn & 0xffff_ffff) }

/// These blocks are read next. Else the system asks the disk for a small part
/// of a long read at a time and waits for each: a cloud disk gave six threads
/// 147 MB/s that way and 264 with this.
const WILL_NEED: u32 = 3;
/// The system needn't have them in its cache any more. If it won't hear of
/// that, they take memory twice.
const DONT_NEED: u32 = 4;
/// So many blocks are a long read.
const LONG: u32 = 32;

fn advise(file: &File, first: u32, count: u32, what: u32) {
    let (from, len) = (offset(first), offset(count));
    if let (Ok(from), Ok(len)) = (usize::try_from(from), usize::try_from(len)) {
        let _ = std::os::linux::fadvise64(file.as_raw_fd().cast_unsigned(), from, len, what);
    }
}

/// Lasts as long as a write to these blocks.
struct Writing<'a> {
    changes: &'a Changes,
    rel: u32,
    first: u32,
    last: u32,
}

impl Drop for Writing<'_> {
    fn drop(&mut self) { self.changes.end(self.rel, self.first, self.last); }
}

/// Whether a page as it was read can be used.
fn sound(rel: u32, n: u32, p: &Page) -> Result<(), SqlError> {
    if !page::checksum_ok(p) || ops::validate(p).is_err() { return Err(invalid(rel, n)); }
    Ok(())
}

impl DataFiles {
    /// Create a directory if needed. A second opener must fail without waiting.
    pub fn open(root: &str) -> Result<DataFiles, SqlError> {
        if root.is_empty() {
            return Err(SqlError::new("22023", "empty data directory".to_string()));
        }
        let base = format!("{}/base", root);
        fs::create_dir_all(base.as_str()).map_err(io_error)?;
        let path = format!("{}/krait.pid", root);
        let lock = OpenOptions::new().read(true).write(true).create(true)
            .open(path.as_str()).map_err(io_error)?;
        lock.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => SqlError::new("55P03",
                "lock file \"krait.pid\" already exists".to_string()),
            TryLockError::Error(err) => io_error(err),
        })?;
        let readers = fs::read_to_string("/proc/self/limits").map_or(0, |limits| withheld(&limits));
        Ok(DataFiles { base, relations: Mutex::new(BTreeMap::new()), spares: Arc::new(AtomicUsize::new(0)), readers: Arc::new(AtomicUsize::new(readers)),
            end: AtomicU64::new(u64::MAX), told: AtomicBool::new(false),
            kept: Kept::new(), changes: Changes::new(), alone: AtomicBool::new(false), _lock: lock })
    }

    fn files(&self) -> Result<MutexGuard<'_, BTreeMap<u32, Relation>>, SqlError> {
        self.relations.lock().map_err(|_| internal())
    }

    /// Recovery has found the end of the log. Pages go to their files after the
    /// log that changed them, so from now on a page with a later change that
    /// this server hasn't written itself is refused: the log has lost its end,
    /// and other pages may lack changes that were made before that one.
    pub fn log_ended(&self, lsn: u64) { self.end.store(lsn, Ordering::Release); }

    /// Refuse a page from the file that has a change from behind that end.
    pub(crate) fn covered(&self, rel: u32, n: u32, p: &Page) -> Result<(), SqlError> {
        let (at, end) = (page::lsn(p), self.end.load(Ordering::Acquire));
        // Nearly all pages of a server that has just started end here.
        if at <= end { return Ok(()); }
        if self.files()?.get(&rel).map_or(true, |r| r.written.has(n)) { return Ok(()); }
        if !self.told.swap(true, Ordering::Relaxed) {
            eprintln!("the write-ahead log has lost its end: block {} of relation base/{} was changed at {}, but the log ended at {} when the server \
                started. Changes that were committed are missing. Restore the data directory from a backup.", n, rel, position(at), position(end));
        }
        Err(invalid(rel, n)
            .with_detail(format!("The page was changed at {}, but the write-ahead log ended at {} when the server started.", position(at), position(end)))
            .with_hint("The log has lost its end, and changes that were committed are missing. Restore the data directory from a backup.".to_string()))
    }

    /// Refuse a page from the file that is damaged or has such a change.
    pub(crate) fn check(&self, rel: u32, n: u32, p: &Page) -> Result<(), SqlError> {
        sound(rel, n, p)?;
        self.covered(rel, n, p)
    }

    /// Create and open a new relation. Never truncate an existing file.
    pub fn create(&self, rel: u32) -> Result<(), SqlError> {
        let mut files = self.files()?;
        let path = format!("{}/{}", self.base, rel);
        let file = OpenOptions::new().read(true).write(true).create_new(true)
            .open(path.as_str()).map_err(io_error)?;
        self.other_file(rel);
        files.insert(rel, Relation { handle: Handle::shared(file), spares: Spares::new(&self.spares, &self.readers), pages: 0, allocated: 0, written: Written { all: true, blocks: Vec::new() } });
        Ok(())
    }

    /// Recover the logical end from the last written page. The unwritten
    /// part of a preallocated extent consists of all-zero blocks.
    pub fn open_relation(&self, rel: u32) -> Result<(), SqlError> {
        let mut files = self.files()?;
        if files.contains_key(&rel) {
            return Ok(());
        }
        let path = format!("{}/{}", self.base, rel);
        let mut file = OpenOptions::new().read(true).write(true)
            .open(path.as_str()).map_err(io_error)?;
        let allocated = file.metadata().map_err(io_error)?.len();
        let count = allocated / PAGE_SIZE as u64;
        if count > u32::MAX as u64 + 1 {
            return Err(too_large());
        }
        if allocated % PAGE_SIZE as u64 != 0 {
            return Err(invalid(rel, count as u32));
        }
        let mut pages = count;
        let mut p = [0; PAGE_SIZE];
        while pages > 0 {
            read(&mut file, rel, (pages - 1) as u32, &mut p)?;
            if p.iter().any(|b| *b != 0) {
                break;
            }
            pages -= 1;
        }
        if pages > u32::MAX as u64 {
            return Err(too_large());
        }
        files.insert(rel, Relation { handle: Handle::shared(file), spares: Spares::new(&self.spares, &self.readers), pages: pages as u32, allocated, written: Written::default() });
        Ok(())
    }

    /// The caller must retire cached pages before unlinking the relation.
    pub fn drop_relation(&self, rel: u32) -> Result<(), SqlError> {
        let mut files = self.files()?;
        let path = format!("{}/{}", self.base, rel);
        fs::remove_file(path.as_str()).map_err(io_error)?;
        files.remove(&rel);
        self.other_file(rel);
        Ok(())
    }

    pub fn num_pages(&self, rel: u32) -> Result<u32, SqlError> {
        Ok(self.files()?.get(&rel).ok_or_else(|| missing(rel))?.pages)
    }

    /// Reserve one zero block and return its number. Grow the backing file
    /// in 1 MiB increments. Unwritten trailing reservations vanish on restart.
    pub fn extend(&self, rel: u32) -> Result<u32, SqlError> { self.extend_by(rel, 1) }

    /// The same for `count` blocks in a row. Returns the first.
    pub fn extend_by(&self, rel: u32, count: u32) -> Result<u32, SqlError> {
        let mut files = self.files()?;
        let r = files.get_mut(&rel).ok_or_else(|| missing(rel))?;
        let n = r.pages;
        r.grow(n.checked_add(count).ok_or_else(too_large)?)?;
        Ok(n)
    }

    /// Have at least the blocks up to `n`. Several may ask at once, each for
    /// a block of its own.
    pub fn extend_to(&self, rel: u32, n: u32) -> Result<(), SqlError> {
        let mut files = self.files()?;
        let r = files.get_mut(&rel).ok_or_else(|| missing(rel))?;
        r.grow(n.checked_add(1).ok_or_else(too_large)?)
    }

    /// The file with block `n`. A file never gets shorter, so the block stays
    /// there. If the relation is dropped meanwhile, the file that is read or
    /// written is one without a name.
    fn holding(&self, rel: u32, n: u32) -> Result<Arc<Mutex<Handle>>, SqlError> {
        let files = self.files()?;
        let r = files.get(&rel).ok_or_else(|| missing(rel))?;
        if n >= r.pages { return Err(invalid(rel, n)); }
        Ok(r.handle.clone())
    }

    /// The number stands for another file from now on, or for none.
    fn other_file(&self, rel: u32) {
        self.changes.file();
        self.kept.forget(rel);
    }

    /// The same for a caller that is about to write the blocks from `first` to
    /// `last`. **Every write comes through here**: from now until the second
    /// value is dropped, nothing that was read from these blocks may be kept.
    fn writing(&self, rel: u32, first: u32, last: u32) -> Result<(Arc<Mutex<Handle>>, Writing<'_>), SqlError> {
        let mut files = self.files()?;
        let r = files.get_mut(&rel).ok_or_else(|| missing(rel))?;
        if last >= r.pages { return Err(invalid(rel, last)); }
        for n in first..=last { r.written.add(n); }
        let handle = r.handle.clone();
        drop(files);
        // In this order: whoever reads them now asks for the numbers before it
        // keeps something, and what was kept before goes now.
        self.changes.begin(rel, first, last);
        let writing = Writing { changes: &self.changes, rel, first, last };
        self.kept.take_out(rel, first, last);
        Ok((handle, writing))
    }

    pub(crate) fn kept(&self) -> &Kept { &self.kept }

    pub(crate) fn note(&self, rel: u32, first: u32, count: u32) -> Noted { self.changes.note(rel, first, count) }

    /// Whether the file still has what was read from block `n` after `noted`.
    pub(crate) fn unchanged(&self, noted: &Noted, rel: u32, n: u32) -> bool { self.changes.same(noted, rel, n) }

    /// Whether the system's cache should give up what is read to be kept here.
    pub(crate) fn set_alone(&self, alone: bool) { self.alone.store(alone, Ordering::Relaxed); }

    /// How many bytes all files have.
    pub fn total(&self) -> u64 {
        self.files().map_or(0, |files| files.values().fold(0u64, |n, r| n.saturating_add(offset(r.pages))))
    }

    /// Reject bad CRCs, malformed layouts and pages that are newer than the log
    /// before admission to the cache.
    pub fn read_page(&self, rel: u32, n: u32) -> Result<Box<Page>, SqlError> {
        let mut p = Box::new([0; PAGE_SIZE]);
        self.fetch(rel, n, 1, &mut *p, false)?;
        // Checking takes longer than reading, so nobody waits for the file
        // meanwhile.
        self.check(rel, n, &p)?;
        Ok(p)
    }

    /// The same for a page that stays in this process.
    pub(crate) fn read_to_keep(&self, rel: u32, n: u32) -> Result<Box<Page>, SqlError> {
        let mut p = Box::new([0; PAGE_SIZE]);
        self.fetch(rel, n, 1, &mut *p, true)?;
        self.check(rel, n, &p)?;
        Ok(p)
    }

    /// Read `count` blocks from `first` on into `bytes`, which has that size,
    /// beside others that read or write the file. With `keep` they stay in this
    /// process.
    fn fetch(&self, rel: u32, first: u32, count: u32, bytes: &mut [u8], keep: bool) -> Result<(), SqlError> {
        let alone = keep && self.alone.load(Ordering::Relaxed);
        let read = |file: &mut File, bytes: &mut [u8]| {
            if count >= LONG { advise(file, first, count, WILL_NEED); }
            read(file, rel, first, bytes)?;
            if alone { advise(file, first, count, DONT_NEED); }
            Ok(())
        };
        let (handle, spares) = {
            let files = self.files()?;
            let r = files.get(&rel).ok_or_else(|| missing(rel))?;
            if first.checked_add(count).map_or(true, |end| end > r.pages) { return Err(invalid(rel, first)); }
            (r.handle.clone(), r.spares.clone())
        };
        let path = format!("{}/{}", self.base, rel);
        let mut without = false;
        if let Ok(mut usual) = spares.usual.try_lock() {
            spares.ready(&mut usual, &path);
            if let Some(file) = usual.as_mut() { return read(file, bytes); }
            without = true;
        }
        // A relation that can't have one for reading takes the other if that
        // is free.
        if without {
            if let Ok(mut h) = handle.try_lock() { return read(&mut h.file, bytes); }
        }
        match spares.take(&path) {
            Some(mut file) => {
                let done = read(&mut file, bytes);
                spares.give(file);
                done
            }
            None => read(&mut open(&handle)?.file, bytes),
        }
    }

    /// Have the system begin to read these pages, which `read_run` asks for
    /// soon. Nothing depends on it, and it waits for nobody.
    pub(crate) fn announce(&self, rel: u32, first: u32, count: u32) {
        let some = self.files().ok().and_then(|files| files.get(&rel).map(|r| (r.handle.clone(), r.spares.clone())));
        let Some((handle, spares)) = some else { return; };
        if let Ok(h) = handle.try_lock() { advise(&h.file, first, count, WILL_NEED); return; }
        if let Some(file) = spares.take(&format!("{}/{}", self.base, rel)) {
            advise(&file, first, count, WILL_NEED);
            spares.give(file);
        }
    }

    /// The bytes of `count` pages from `first` on, as the file has them. The
    /// caller checks each page. With `keep` they stay in this process.
    pub(crate) fn read_run(&self, rel: u32, first: u32, count: u32, keep: bool) -> Result<Vec<u8>, SqlError> {
        // Before the memory is asked for.
        let pages = self.num_pages(rel)?;
        if first.checked_add(count).map_or(true, |end| end > pages) { return Err(invalid(rel, first)); }
        let mut bytes = vec![0; usize::try_from(offset(count)).map_err(|_| too_large())?];
        self.fetch(rel, first, count, &mut bytes, keep)?;
        Ok(bytes)
    }

    /// Write a checksummed copy. The buffer pool enforces WAL ordering.
    pub fn write_page(&self, rel: u32, n: u32, p: &Page) -> Result<(), SqlError> {
        let mut image = *p;
        page::set_checksum(&mut image);
        let (handle, _writing) = self.writing(rel, n, n)?;
        let mut h = open(&handle)?;
        h.unsynced = true;
        h.file.seek(SeekFrom::Start(offset(n))).map_err(io_error)?;
        h.file.write_all(&image).map_err(io_error)
    }

    pub fn sync(&self, rel: u32) -> Result<(), SqlError> {
        self.sync_file(rel, false)
    }

    /// Make every write that finished before this call durable, in the
    /// files that `chosen` accepts. Files without new writes cost nothing.
    pub fn sync_all(files: &Arc<DataFiles>, chosen: &dyn Fn(u32) -> bool) -> Result<(), SqlError> {
        let mut parts: Vec<Vec<u32>> = Vec::new();
        for (n, rel) in files.unsynced()?.into_iter().filter(|rel| chosen(*rel)).enumerate() {
            match parts.get_mut(n % SYNCS) {
                Some(part) => part.push(rel),
                None => parts.push(vec![rel]),
            }
        }
        let own = parts.pop().unwrap_or_default();
        let mut workers = Vec::new();
        let mut result = Ok(());
        for part in parts {
            let shared = files.clone();
            let list = part.clone();
            match thread::Builder::new().spawn(move || shared.sync_list(&list)) {
                Ok(worker) => workers.push(worker),
                // Without a thread to spare this one does the work.
                Err(_) => result = result.and(files.sync_list(&part)),
            }
        }
        result = result.and(files.sync_list(&own));
        for worker in workers {
            result = result.and(worker.join().unwrap_or_else(|_| Err(internal())));
        }
        result
    }

    /// The relations whose files have writes that no sync has covered.
    fn unsynced(&self) -> Result<Vec<u32>, SqlError> {
        // A page that is being written right now may keep us waiting.
        let handles: Vec<(u32, Arc<Mutex<Handle>>)> = self.files()?.iter().map(|(&rel, r)| (rel, r.handle.clone())).collect();
        let mut list = Vec::new();
        for (rel, handle) in handles {
            if open(&handle)?.unsynced { list.push(rel); }
        }
        Ok(list)
    }

    fn sync_list(&self, list: &[u32]) -> Result<(), SqlError> {
        for &rel in list { self.sync_file(rel, true)?; }
        Ok(())
    }

    /// Sync one file while others are read and written. `listed` allows it to
    /// have been dropped since. A failure leaves the file marked.
    fn sync_file(&self, rel: u32, listed: bool) -> Result<(), SqlError> {
        let handle = match self.files()?.get(&rel) {
            Some(r) => r.handle.clone(),
            None if listed => return Ok(()),
            None => return Err(missing(rel)),
        };
        let mut h = open(&handle)?;
        let file = match h.file.try_clone() {
            Ok(file) => {
                // A write from here on marks it again.
                h.unsynced = false;
                file
            }
            // No descriptor to spare: the others wait meanwhile.
            Err(_) => {
                h.file.sync_data().map_err(io_error)?;
                h.unsynced = false;
                return Ok(());
            }
        };
        drop(h);
        if let Err(e) = file.sync_data() {
            open(&handle)?.unsynced = true;
            return Err(io_error(e));
        }
        Ok(())
    }
}

/// How many files a `Lane` has open at most.
const LANE: usize = 64;

/// A way to the files for one of several threads that each have pages of their
/// own. It has handles of its own too, as the others would wait for a shared
/// one during each read and write. Files may only grow meanwhile.
pub struct Lane {
    files: Arc<DataFiles>,
    open: BTreeMap<u32, Own>,
}

struct Own {
    file: File,
    /// At least so many pages exist.
    pages: u32,
}

impl Lane {
    pub fn new(files: Arc<DataFiles>) -> Lane { Lane { files, open: BTreeMap::new() } }

    pub fn files(&self) -> &Arc<DataFiles> { &self.files }

    fn own(&mut self, rel: u32) -> Result<&mut Own, SqlError> {
        if !self.open.contains_key(&rel) {
            let pages = self.files.num_pages(rel)?;
            if self.open.len() >= LANE { self.open.clear(); }
            let path = format!("{}/{}", self.files.base, rel);
            let file = OpenOptions::new().read(true).write(true).open(path.as_str()).map_err(io_error)?;
            self.open.insert(rel, Own { file, pages });
        }
        self.open.get_mut(&rel).ok_or_else(internal)
    }

    /// Whether the relation has block `n`.
    pub fn has(&mut self, rel: u32, n: u32) -> Result<bool, SqlError> {
        if n < self.own(rel)?.pages { return Ok(true); }
        let pages = self.files.num_pages(rel)?;
        self.own(rel)?.pages = pages;
        Ok(n < pages)
    }

    pub fn read_page(&mut self, rel: u32, n: u32) -> Result<Box<Page>, SqlError> {
        if !self.has(rel, n)? { return Err(invalid(rel, n)); }
        let mut p = Box::new([0; PAGE_SIZE]);
        read(&mut self.own(rel)?.file, rel, n, &mut *p)?;
        self.files.check(rel, n, &p)?;
        Ok(p)
    }

    /// Write pages that follow one another from block `first` on, whose
    /// checksums are set, with one call.
    pub fn write_run(&mut self, rel: u32, first: u32, pages: &[u8]) -> Result<(), SqlError> {
        let count = u32::try_from(pages.len() / PAGE_SIZE).map_err(|_| too_large())?;
        let last = first.checked_add(count).and_then(|n| n.checked_sub(1)).ok_or_else(too_large)?;
        if !self.has(rel, last)? { return Err(invalid(rel, last)); }
        let files = self.files.clone();
        let (handle, _writing) = files.writing(rel, first, last)?;
        let file = &mut self.own(rel)?.file;
        let written = file.seek(SeekFrom::Start(offset(first))).and_then(|_| file.write_all(pages));
        // Said afterwards: a sync in between may not have covered all of it.
        open(&handle)?.unsynced = true;
        written.map_err(io_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_page;

    #[test]
    fn directory_lock_corruption_and_restart() {
        let path = crate::scratch("files");
        let files = DataFiles::open(&path).unwrap();
        assert!(DataFiles::open(&path).err().unwrap().code == "55P03");
        files.create(42).unwrap();
        assert!(files.extend(42) == Ok(0));
        let mut p = [0; PAGE_SIZE];
        heap_page::init(&mut p);
        page::set_lsn(&mut p, 12);
        files.write_page(42, 0, &p).unwrap();
        assert!(files.unsynced() == Ok(vec![42]));
        files.sync(42).unwrap();
        assert!(files.unsynced() == Ok(vec![]));
        drop(files);

        let files = DataFiles::open(&path).unwrap();
        files.open_relation(42).unwrap();
        assert!(files.num_pages(42) == Ok(1));
        // A killed server may have left writes that only the cache holds.
        assert!(files.unsynced() == Ok(vec![42]));
        page::set_checksum(&mut p);
        assert!(*files.read_page(42, 0).unwrap() == p);
        let name = format!("{}/base/42", path);
        let mut file = OpenOptions::new().write(true).open(name.as_str()).unwrap();
        assert!(file.metadata().unwrap().len() == EXTENT);
        file.seek(SeekFrom::Start(600)).unwrap();
        file.write_all(&[1]).unwrap();
        assert!(files.read_page(42, 0).err() == Some(invalid(42, 0)));
        files.drop_relation(42).unwrap();
        assert!(files.open_relation(42).is_err());
    }

    /// A page with a change from behind the end of the log is refused, but not
    /// one that this server has written or whose file it has made.
    #[test]
    fn pages_newer_than_the_log_are_refused() {
        let path = crate::scratch("log_ended");
        let page_at = |lsn: u64| { let mut p = [0; PAGE_SIZE]; heap_page::init(&mut p); page::set_lsn(&mut p, lsn); p };
        let files = DataFiles::open(&path).unwrap();
        files.create(5).unwrap();
        files.extend_by(5, 200).unwrap();
        for n in 0..200u32 { files.write_page(5, n, &page_at(u64::from(n) + 1)).unwrap(); }
        files.log_ended(3);
        assert!(files.read_page(5, 199).is_ok());
        drop(files);

        let files = Arc::new(DataFiles::open(&path).unwrap());
        files.open_relation(5).unwrap();
        // Nobody knows the end yet.
        assert!(files.read_page(5, 199).is_ok());
        files.log_ended(150);
        let mut lane = Lane::new(files.clone());
        for n in 0..200u32 {
            let (one, other) = (files.read_page(5, n), lane.read_page(5, n));
            assert!(one.is_ok() == (n < 150) && other.is_ok() == (n < 150));
            let Err(e) = one else { continue; };
            assert!(e.code == "XX001" && e.message == format!("invalid page in block {} of relation base/5", n));
            assert!(e.detail == Some(format!("The page was changed at 0/{:X}, but the write-ahead log ended at 0/96 when the server started.", n + 1)) && e.hint.is_some());
        }
        assert!(files.told.load(Ordering::Relaxed));
        files.write_page(5, 170, &page_at(400)).unwrap();
        let mut two = [page_at(500), page_at(501)];
        for p in &mut two { page::set_checksum(p); }
        lane.write_run(5, 191, &two.concat()).unwrap();
        files.extend(5).unwrap();
        files.write_page(5, 200, &page_at(600)).unwrap();
        for n in 150..=200u32 {
            let ours = [170, 191, 192, 200].contains(&n);
            assert!(files.read_page(5, n).is_ok() == ours && lane.read_page(5, n).is_ok() == ours);
        }
        assert!(files.write_page(5, 201, &page_at(1)).is_err());
        files.create(6).unwrap();
        files.extend(6).unwrap();
        files.write_page(6, 0, &page_at(700)).unwrap();
        assert!(files.read_page(6, 0).is_ok());
    }

    #[test]
    fn sync_covers_the_files_that_changed() {
        let files = Arc::new(DataFiles::open(&crate::scratch("sync_all")).unwrap());
        let mut p = [0; PAGE_SIZE];
        heap_page::init(&mut p);
        for rel in 1..=20 {
            files.create(rel).unwrap();
            files.extend(rel).unwrap();
            files.write_page(rel, 0, &p).unwrap();
        }
        DataFiles::sync_all(&files, &|rel| rel != 3).unwrap();
        assert!(files.unsynced() == Ok(vec![3]));
        files.write_page(7, 0, &p).unwrap();
        // The extent is there already, so only the end of the pages moves.
        assert!(files.extend(9) == Ok(1));
        assert!(files.unsynced() == Ok(vec![3, 7]));
        files.write_page(9, 1, &p).unwrap();
        files.drop_relation(7).unwrap();
        assert!(files.unsynced() == Ok(vec![3, 9]));
        DataFiles::sync_all(&files, &|_| true).unwrap();
        assert!(files.unsynced() == Ok(vec![]));
        assert!(files.sync(7).err().map(|e| e.code) == Some("42P01"));
    }

    #[test]
    fn a_busy_file_is_read_with_another_handle() {
        let files = DataFiles::open(&crate::scratch("spares")).unwrap();
        files.create(5).unwrap();
        let mut p = [0; PAGE_SIZE];
        heap_page::init(&mut p);
        for n in 0..3 {
            assert!(files.extend(5) == Ok(n));
            files.write_page(5, n, &p).unwrap();
        }
        let open = || files.spares.load(Ordering::Relaxed);
        let readers = || files.readers.load(Ordering::Relaxed);
        let none = readers();
        assert!(files.read_page(5, 1).is_ok() && open() == 0 && readers() == none + 1);
        let handle = files.holding(5, 0).unwrap();
        let spares = files.files().unwrap().get(&5).unwrap().spares.clone();
        // No read waits for a write.
        let held = handle.lock().unwrap();
        for n in 0..3 { assert!(files.read_page(5, n).is_ok()); }
        assert!(files.read_page(5, 3).err() == Some(invalid(5, 3)));
        assert!(files.read_run(5, 1, 2, false).unwrap().len() == 2 * PAGE_SIZE && files.read_run(5, 1, 3, false).is_err());
        assert!(open() == 0);
        drop(held);
        // Neither a write nor another read waits for a read.
        let held = spares.usual.lock().unwrap();
        files.write_page(5, 1, &p).unwrap();
        files.sync(5).unwrap();
        for n in 0..3 { assert!(files.read_page(5, n).is_ok()); }
        assert!(files.read_run(5, 0, 3, false).is_ok() && open() == 1);
        drop(held);
        // They go with the relation.
        drop(spares);
        files.drop_relation(5).unwrap();
        assert!(open() == 0 && readers() == none);
        // Without a descriptor to spare, all is done with the one for writes.
        files.readers.store(READERS, Ordering::Relaxed);
        files.spares.store(SPARES, Ordering::Relaxed);
        files.create(6).unwrap();
        for n in 0..3 { files.extend(6).unwrap(); files.write_page(6, n, &p).unwrap(); }
        for n in 0..3 { assert!(files.read_page(6, n).is_ok()); }
        assert!(files.read_run(6, 0, 3, false).is_ok() && open() == SPARES && readers() == READERS);
        let limit = |n: &str| withheld(&format!("Max processes  9  9  processes\nMax open files            {}   524288   files\n", n));
        assert!(limit("1024") == 128 && limit("4096") == 0 && limit("10") == 255 && limit("unlimited") == 0 && withheld("") == 0);
    }
}
