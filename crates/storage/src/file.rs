//! One seekable file per relation. Serialize seek plus transfer, since the
//! Rattle dialect exposes a shared file cursor and no positional read/write.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use types::SqlError;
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

/// More handles of a relation's file, for those who want to read a page while
/// another one is read or written: the disk serves several at a time.
struct Spares {
    idle: Mutex<Vec<File>>,
    /// How many of them all relations have open.
    open: Arc<AtomicUsize>,
}

/// So many handles more than one per relation are open at most, and so many of
/// one relation stay open when nobody uses them.
const SPARES: usize = 128;
const IDLE: usize = 16;

impl Spares {
    fn new(open: &Arc<AtomicUsize>) -> Arc<Spares> { Arc::new(Spares { idle: Mutex::new(Vec::new()), open: open.clone() }) }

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
    }
}

struct Relation {
    /// Whoever holds this lock doesn't ask for that of the relations.
    handle: Arc<Mutex<Handle>>,
    spares: Arc<Spares>,
    pages: u32,
    allocated: u64,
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

fn read(file: &mut File, rel: u32, n: u32, p: &mut Page) -> Result<(), SqlError> {
    file.seek(SeekFrom::Start(offset(n))).map_err(io_error)?;
    file.read_exact(p).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof { invalid(rel, n) } else { io_error(e) }
    })
}

/// A page as it was read, if it can be used.
fn sound(rel: u32, n: u32, p: Box<Page>) -> Result<Box<Page>, SqlError> {
    if !page::checksum_ok(&p) || ops::validate(&p).is_err() { return Err(invalid(rel, n)); }
    Ok(p)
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
        Ok(DataFiles { base, relations: Mutex::new(BTreeMap::new()), spares: Arc::new(AtomicUsize::new(0)), _lock: lock })
    }

    fn files(&self) -> Result<MutexGuard<'_, BTreeMap<u32, Relation>>, SqlError> {
        self.relations.lock().map_err(|_| internal())
    }

    /// Create and open a new relation. Never truncate an existing file.
    pub fn create(&self, rel: u32) -> Result<(), SqlError> {
        let mut files = self.files()?;
        let path = format!("{}/{}", self.base, rel);
        let file = OpenOptions::new().read(true).write(true).create_new(true)
            .open(path.as_str()).map_err(io_error)?;
        files.insert(rel, Relation { handle: Handle::shared(file), spares: Spares::new(&self.spares), pages: 0, allocated: 0 });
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
        files.insert(rel, Relation { handle: Handle::shared(file), spares: Spares::new(&self.spares), pages: pages as u32, allocated });
        Ok(())
    }

    /// The caller must retire cached pages before unlinking the relation.
    pub fn drop_relation(&self, rel: u32) -> Result<(), SqlError> {
        let mut files = self.files()?;
        let path = format!("{}/{}", self.base, rel);
        fs::remove_file(path.as_str()).map_err(io_error)?;
        files.remove(&rel);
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

    /// Reject bad CRCs and malformed layouts before admission to the cache.
    pub fn read_page(&self, rel: u32, n: u32) -> Result<Box<Page>, SqlError> {
        let (handle, spares) = {
            let files = self.files()?;
            let r = files.get(&rel).ok_or_else(|| missing(rel))?;
            if n >= r.pages { return Err(invalid(rel, n)); }
            (r.handle.clone(), r.spares.clone())
        };
        let mut p = Box::new([0; PAGE_SIZE]);
        // Checking takes longer than reading, and others wait for the file.
        let busy = match handle.try_lock() {
            Ok(mut h) => { read(&mut h.file, rel, n, &mut p)?; false }
            Err(_) => true,
        };
        if busy {
            match spares.take(&format!("{}/{}", self.base, rel)) {
                Some(mut file) => {
                    let done = read(&mut file, rel, n, &mut p);
                    spares.give(file);
                    done?;
                }
                None => read(&mut open(&handle)?.file, rel, n, &mut p)?,
            }
        }
        sound(rel, n, p)
    }

    /// The bytes of `count` pages from `first` on, as the file has them. The
    /// caller checks each page.
    pub(crate) fn read_run(&self, rel: u32, first: u32, count: u32) -> Result<Vec<u8>, SqlError> {
        let (handle, end) = {
            let files = self.files()?;
            let r = files.get(&rel).ok_or_else(|| missing(rel))?;
            let end = first.checked_add(count).filter(|end| *end <= r.pages).ok_or_else(|| invalid(rel, first))?;
            (r.handle.clone(), end)
        };
        let size = usize::try_from(offset(end).saturating_sub(offset(first))).map_err(|_| too_large())?;
        let mut bytes = vec![0; size];
        let mut h = open(&handle)?;
        h.file.seek(SeekFrom::Start(offset(first))).map_err(io_error)?;
        h.file.read_exact(&mut bytes).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof { invalid(rel, first) } else { io_error(e) }
        })?;
        Ok(bytes)
    }

    /// Write a checksummed copy. The buffer pool enforces WAL ordering.
    pub fn write_page(&self, rel: u32, n: u32, p: &Page) -> Result<(), SqlError> {
        let mut image = *p;
        page::set_checksum(&mut image);
        let handle = self.holding(rel, n)?;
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
        read(&mut self.own(rel)?.file, rel, n, &mut p)?;
        sound(rel, n, p)
    }

    /// Write pages that follow one another from block `first` on, whose
    /// checksums are set, with one call.
    pub fn write_run(&mut self, rel: u32, first: u32, pages: &[u8]) -> Result<(), SqlError> {
        let count = u32::try_from(pages.len() / PAGE_SIZE).map_err(|_| too_large())?;
        let last = first.checked_add(count).and_then(|n| n.checked_sub(1)).ok_or_else(too_large)?;
        if !self.has(rel, last)? { return Err(invalid(rel, last)); }
        let file = &mut self.own(rel)?.file;
        let written = file.seek(SeekFrom::Start(offset(first))).and_then(|_| file.write_all(pages));
        // Said afterwards: a sync in between may not have covered all of it.
        let handle = self.files.holding(rel, last)?;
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
        assert!(files.read_page(5, 1).is_ok() && open() == 0);
        let handle = files.holding(5, 0).unwrap();
        let held = handle.lock().unwrap();
        for n in 0..3 { assert!(files.read_page(5, n).is_ok()); }
        assert!(files.read_page(5, 3).err() == Some(invalid(5, 3)));
        assert!(open() == 1);
        drop(held);
        // They go with the relation.
        files.drop_relation(5).unwrap();
        assert!(open() == 0);
    }
}
