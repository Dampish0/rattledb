//! A segment is just a piece of the byte stream. No headers or boundary padding.
use crate::{advance, corrupt, invalid, io_error, Lsn};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use types::SqlError;

pub const DEFAULT_SEGMENT_SIZE: u64 = 64 * 1024 * 1024;

/// How far ahead of the log the disk space is taken. A sync that also has to
/// record new blocks of the file takes about twice as long as one that
/// doesn't, and a full disk shows before a commit needs the room.
const AHEAD: u64 = 1024 * 1024;

/// How much of the log after a record `Past` reads along with it.
pub(crate) const NEAR: u64 = 64 * 1024;

/// The smallest segment that is prepared beforehand.
const PREPARED: u64 = 16 * AHEAD;

/// The next segment while it is being prepared, and when it is ready. Their
/// names aren't those of segments, so nothing else takes them for one.
const DRAFT: &str = "spare.tmp";
const SPARE: &str = "spare";

fn zeros(mut file: &File, mut left: u64) -> Result<(), SqlError> {
    let zeros = vec![0u8; 64 * 1024];
    while left > 0 {
        let n = (left as usize).min(zeros.len());
        file.write_all(zeros.get(..n).unwrap_or(&zeros)).map_err(io_error)?;
        left = left.saturating_sub(n as u64);
    }
    Ok(())
}

/// Write zeros from `at`, where the file stands, to the end of that piece.
fn fill(file: &File, at: u64, size: u64) -> Result<(), SqlError> {
    let past = at % AHEAD;
    if past == 0 { return Ok(()); }
    zeros(file, AHEAD.saturating_sub(past).min(size.saturating_sub(at)))
}

pub(crate) fn check_size(size: u64) -> Result<(), SqlError> {
    if size < 1024 || size > 1 << 30 {
        return Err(invalid("WAL segment size must be between 1 KiB and 1 GiB"));
    }
    Ok(())
}

pub(crate) fn path(dir: &str, start: Lsn) -> String {
    format!("{}/wal/{:016X}", dir, start)
}

/// Hold the directory lock for the writer's entire life, including tail discovery.
pub(crate) struct Segments {
    pub(crate) dir: String,
    pub(crate) size: u64,
    directory: File,
    /// The file that `reserve` works on, and how much of it is on disk.
    draft: Mutex<Option<(File, u64)>>,
    /// `SPARE` is there, full of zeros and on disk.
    ready: AtomicBool,
    /// The start of the last segment that was made from it.
    filled: AtomicU64,
}

impl Segments {
    pub(crate) fn lock(dir: &str, size: u64) -> Result<Segments, SqlError> {
        check_size(size)?;
        let name = format!("{}/wal", dir);
        match fs::create_dir(&name) {
            Ok(()) => File::open(dir).and_then(|f| f.sync_all()).map_err(io_error)?,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io_error(e)),
        }
        let directory = File::open(&name).map_err(io_error)?;
        directory.try_lock().map_err(|_| SqlError::new("55P03", "cannot lock WAL directory".to_string()))?;
        // Even a finished one may have been in use as a segment when the
        // system stopped, and so have records in it.
        for old in [DRAFT, SPARE] {
            match fs::remove_file(format!("{}/{}", name, old)) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(io_error(e)),
                _ => {}
            }
        }
        Ok(Segments { dir: dir.to_string(), size, directory, draft: Mutex::new(None),
            ready: AtomicBool::new(false), filled: AtomicU64::new(u64::MAX) })
    }

    /// Prepare the next segment, so that no commit has to write its zeros and
    /// wait for the disk to record its blocks. Each call writes and syncs one
    /// piece if one is due while the log ends at `end`, and returns whether.
    /// The last piece is due when three quarters of the segment before are used.
    pub(crate) fn reserve(&self, end: Lsn) -> Result<bool, SqlError> {
        let done = self.prepare(end);
        // The commits may need its room.
        if done.is_err() { let _ = fs::remove_file(format!("{}/wal/{}", self.dir, DRAFT)); }
        done
    }

    fn prepare(&self, end: Lsn) -> Result<bool, SqlError> {
        if self.size < PREPARED || self.ready.load(Ordering::Acquire) { return Ok(false); }
        let used = end % self.size;
        let mut draft = self.draft.lock().map_err(|_| corrupt("log segment lock"))?;
        let name = format!("{}/wal/{}", self.dir, DRAFT);
        let (file, done) = match draft.take() {
            Some(old) => old,
            // The log is as long as it was: nobody writes.
            None if used < AHEAD => return Ok(false),
            None => {
                let file = OpenOptions::new().write(true).create(true).truncate(true).open(&name).map_err(io_error)?;
                file.set_len(self.size).map_err(io_error)?;
                (file, 0)
            }
        };
        if done >= used.saturating_add(used / 3) && done < self.size {
            *draft = Some((file, done));
            return Ok(false);
        }
        let n = AHEAD.min(self.size.saturating_sub(done));
        // After an error the file is given up, and the next call begins again.
        zeros(&file, n)?;
        file.sync_data().map_err(io_error)?;
        let done = done.saturating_add(n);
        if done < self.size {
            *draft = Some((file, done));
        } else {
            file.sync_all().map_err(io_error)?;
            fs::rename(&name, format!("{}/wal/{}", self.dir, SPARE)).map_err(io_error)?;
            self.ready.store(true, Ordering::Release);
        }
        Ok(true)
    }

    /// The file of a segment that begins, which must not exist yet.
    fn begin(&self, base: Lsn) -> Result<File, SqlError> {
        let name = path(&self.dir, base);
        if self.ready.load(Ordering::Acquire) && fs::symlink_metadata(&name).is_err() {
            fs::rename(format!("{}/wal/{}", self.dir, SPARE), &name).map_err(io_error)?;
            self.filled.store(base, Ordering::Release);
            self.ready.store(false, Ordering::Release);
            return OpenOptions::new().write(true).open(&name).map_err(io_error);
        }
        let file = OpenOptions::new().write(true).create_new(true).open(&name).map_err(io_error)?;
        file.set_len(self.size).map_err(io_error)?;
        Ok(file)
    }

    /// Sync the log from `from` on, with what a killed server had written but
    /// not synced. Whatever is read from it afterwards stays there, so pages
    /// may reach their files although the end of the log isn't known yet.
    pub(crate) fn settle(&self, from: Lsn) -> Result<(), SqlError> {
        let mut base = from.checked_sub(from % self.size.max(1)).unwrap_or(0);
        loop {
            match File::open(path(&self.dir, base)) {
                Ok(file) => file.sync_data().map_err(io_error)?,
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) => return Err(io_error(e)),
            }
            base = base.checked_add(self.size).ok_or_else(|| corrupt("WAL position overflow"))?;
        }
        self.directory.sync_all().map_err(io_error)
    }

    /// Drop every suffix file, even beyond a gap. Shrinking before extending ensures
    /// that a shorter replacement cannot expose a stale but checksum-valid record.
    pub(crate) fn repair(&self, end: Lsn) -> Result<(), SqlError> {
        let offset = end % self.size;
        let base = end.checked_sub(offset).ok_or_else(|| corrupt("invalid WAL offset"))?;
        let mut obsolete = Vec::new();
        for entry in fs::read_dir(format!("{}/wal", self.dir)).map_err(io_error)? {
            let item = entry.map_err(io_error)?;
            if let Ok(name) = item.file_name().into_string() {
                if name.len() == 16 {
                    if let Ok(start) = u64::from_str_radix(&name, 16) {
                        if name != format!("{:016X}", start) || start % self.size != 0 {
                            return Err(invalid("unexpected WAL segment name or segment size"));
                        }
                        if start > base || (start == base && offset == 0) {
                            obsolete.push(start);
                        }
                    }
                }
            }
        }
        if end > 0 {
            let start = if offset == 0 {
                base.checked_sub(self.size).ok_or_else(|| corrupt("invalid WAL end"))?
            } else {
                base
            };
            let mut last = OpenOptions::new().write(true).open(path(&self.dir, start)).map_err(io_error)?;
            if offset != 0 {
                last.set_len(offset).map_err(io_error)?;
                last.set_len(self.size).map_err(io_error)?;
                last.seek(SeekFrom::Start(offset)).map_err(io_error)?;
                fill(&last, offset, self.size)?;
            }
            // Also covers a process crash after write but before fdatasync.
            last.sync_data().map_err(io_error)?;
        }
        for start in obsolete {
            fs::remove_file(path(&self.dir, start)).map_err(io_error)?;
        }
        self.directory.sync_all().map_err(io_error)
    }

    /// The caller has durably advanced control and accounted for undo.
    pub(crate) fn prune(&self, before: Lsn) -> Result<(), SqlError> {
        let mut removed = false;
        for entry in fs::read_dir(format!("{}/wal", self.dir)).map_err(io_error)? {
            if let Ok(name) = entry.map_err(io_error)?.file_name().into_string() {
                if let Ok(start) = u64::from_str_radix(&name, 16) {
                    if start % self.size == 0 && name == format!("{:016X}", start)
                        && start.checked_add(self.size).map_or(false, |end| end <= before) {
                        fs::remove_file(path(&self.dir, start)).map_err(io_error)?;
                        removed = true;
                    }
                }
            }
        }
        if removed {
            self.directory.sync_all().map_err(io_error)?;
        }
        Ok(())
    }

    /// The segment that starts at `base`, opened once more for a sync. The
    /// system reports a failed write only once for each time that a file is
    /// open. So two syncs at once through the same one could take that report
    /// from each other, and one would vouch for records that are lost.
    pub(crate) fn handle(&self, base: Lsn) -> Result<File, SqlError> {
        OpenOptions::new().write(true).open(path(&self.dir, base)).map_err(io_error)
    }

    /// Write `data` at `pos`. A segment that is full by then is synced here,
    /// and so is the directory after a new one. `open` is the segment that
    /// the last write ended in, with its start: only that one may still need
    /// a sync, which is the caller's.
    pub(crate) fn write(&self, open: &mut Option<(Lsn, Arc<File>)>, mut pos: Lsn, mut data: &[u8], calls: &mut u64) -> Result<(), SqlError> {
        let mut created = false;
        while !data.is_empty() {
            let offset = pos % self.size;
            let base = pos.checked_sub(offset).ok_or_else(|| corrupt("invalid WAL offset"))?;
            let room = self.size.checked_sub(offset).ok_or_else(|| corrupt("invalid WAL size"))?;
            let n = data.len().min(room as usize);
            let file = match open.take() {
                Some((start, file)) if start == base && offset != 0 => file,
                _ if offset == 0 => {
                    created = true;
                    Arc::new(self.begin(base)?)
                }
                _ => Arc::new(self.handle(base)?),
            };
            let mut out = &*file;
            out.seek(SeekFrom::Start(offset)).map_err(io_error)?;
            out.write_all(data.get(..n).ok_or_else(|| corrupt("short WAL buffer"))?).map_err(io_error)?;
            let end = offset.saturating_add(n as u64);
            if self.filled.load(Ordering::Acquire) != base && (offset % AHEAD == 0 || offset / AHEAD != end / AHEAD) {
                fill(&file, end, self.size)?;
            }
            if end >= self.size {
                *calls = calls.saturating_add(1);
                file.sync_data().map_err(io_error)?;
            }
            *open = Some((base, file));
            data = data.get(n..).ok_or_else(|| corrupt("short WAL buffer"))?;
            pos = advance(pos, n)?;
        }
        if created {
            self.directory.sync_all().map_err(io_error)?;
        }
        Ok(())
    }
}
