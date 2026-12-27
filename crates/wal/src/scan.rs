//! Goes through a long log for recovery: read in large pieces, whose checksums
//! other threads compare. What the caller gets is what `Reader` would give it,
//! record by record. The log ends at the first bad record in its own order,
//! and nothing that was read ahead after that counts, not even an error.
use crate::{advance, corrupt, io_error, no_memory, segment, Lsn, View, MAX_RECORD};
use crate::record::{sealed, HEADER};
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{Builder, JoinHandle};
use types::SqlError;

/// How much is read at first, and at a time once the log turns out to be long.
const FIRST: usize = 64 * 1024;
const PIECE: usize = 1024 * 1024;
/// The first thread checks this much by itself: a shorter log is done before
/// another one has begun.
const SHORT: u64 = 4 * 1024 * 1024;
/// The most threads that check. Each does about 2 GB per second.
const CHECKERS: usize = 2;
/// How many pieces are read ahead for each of them.
const AHEAD: u64 = 3;

fn checkers() -> usize {
    (std::thread::available_parallelism().map_or(1, |n| n.get()) / 4).min(CHECKERS)
}

/// What comes after the records of a piece.
enum After {
    More,
    End,
    Fail(SqlError),
}

/// Some whole records that follow one another.
struct Piece {
    base: Lsn,
    bytes: Vec<u8>,
    /// Where each record ends in `bytes`.
    ends: Vec<usize>,
    /// How many of them have a valid checksum, up to the first that hasn't.
    good: usize,
    after: After,
}

impl Piece {
    fn new(base: Lsn, after: After) -> Piece { Piece { base, bytes: Vec::new(), ends: Vec::new(), good: 0, after } }

    fn frame(&self, n: usize) -> Option<&[u8]> {
        let from = match n.checked_sub(1) { Some(last) => *self.ends.get(last)?, None => 0 };
        self.bytes.get(from..*self.ends.get(n)?)
    }

    /// Find the records by their lengths. False if there can't be another one.
    fn divide(&mut self) -> bool {
        let mut at = self.ends.last().copied().unwrap_or(0);
        while let Some((prefix, _)) = self.bytes.get(at..).and_then(|rest| rest.split_first_chunk::<4>()) {
            let len = u32::from_le_bytes(*prefix) as usize;
            if len < HEADER || len > MAX_RECORD { return false; }
            at = at.saturating_add(len);
            if at > self.bytes.len() { break; }
            self.ends.push(at);
        }
        true
    }

    fn check(&mut self) {
        let mut good = 0usize;
        while let Some(frame) = self.frame(good) {
            if !sealed(frame) { break; }
            good = good.saturating_add(1);
        }
        self.good = good;
    }
}

/// What the threads hand each other. Each piece has a number.
struct Line {
    waiting: VecDeque<(u64, Piece)>,
    checked: BTreeMap<u64, Piece>,
    closed: bool,
}

struct Desk {
    line: Mutex<Line>,
    /// There is a piece to check, or never will be another.
    more: Condvar,
    done: Condvar,
}

impl Desk {
    fn line(&self) -> MutexGuard<'_, Line> { self.line.lock().unwrap_or_else(|e| e.into_inner()) }

    fn help(&self) {
        let mut line = self.line();
        while !line.closed {
            let Some((n, mut piece)) = line.waiting.pop_front() else {
                line = self.more.wait(line).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            drop(line);
            piece.check();
            line = self.line();
            line.checked.insert(n, piece);
            self.done.notify_one();
        }
    }

    fn put(&self, n: u64, piece: Piece) {
        self.line().waiting.push_back((n, piece));
        self.more.notify_one();
    }

    /// Piece `n`, checked here if nobody has begun it. While another thread is
    /// still at it, this one checks those after it.
    fn get(&self, n: u64) -> Piece {
        let mut line = self.line();
        loop {
            if let Some(piece) = line.checked.remove(&n) { return piece; }
            let Some((m, mut piece)) = line.waiting.pop_front() else {
                line = self.done.wait(line).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            drop(line);
            piece.check();
            if m == n { return piece; }
            line = self.line();
            line.checked.insert(m, piece);
        }
    }

    fn close(&self) {
        self.line().closed = true;
        self.more.notify_all();
    }
}

/// The files of the log as one stream of bytes.
struct Source {
    dir: String,
    size: u64,
    at: Lsn,
    input: Option<File>,
}

impl Source {
    /// Append the next `want` bytes. False if the stream ends before: a short
    /// segment ends it even if a later file exists.
    fn pull(&mut self, bytes: &mut Vec<u8>, want: usize) -> Result<bool, SqlError> {
        let mut left = want as u64;
        while left > 0 {
            let offset = self.at % self.size.max(1);
            let room = self.size.checked_sub(offset).ok_or_else(|| corrupt("invalid WAL size"))?;
            if self.input.is_none() {
                let base = self.at.checked_sub(offset).ok_or_else(|| corrupt("invalid WAL offset"))?;
                let mut file = match File::open(segment::path(&self.dir, base)) {
                    Ok(file) => file,
                    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
                    Err(e) => return Err(io_error(e)),
                };
                if file.metadata().map_err(io_error)?.len() > self.size {
                    return Err(corrupt("oversize WAL segment"));
                }
                file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
                self.input = Some(file);
            }
            let n = left.min(room);
            bytes.try_reserve(n as usize).map_err(|_| no_memory())?;
            let file = self.input.as_mut().ok_or_else(|| corrupt("missing WAL segment"))?;
            let got = file.by_ref().take(n).read_to_end(bytes).map_err(io_error)?;
            self.at = advance(self.at, got)?;
            if (got as u64) < n { return Ok(false); }
            if n == room { self.input = None; }
            left = left.saturating_sub(n);
        }
        Ok(true)
    }
}

/// Scan starting at a record boundary. position() stays at the last good end.
pub(crate) struct Scan {
    source: Source,
    from: Lsn,
    /// Nothing is read that begins here or later.
    until: Lsn,
    /// How much is read next.
    want: usize,
    /// The beginning of the record that follows the last piece, and where in
    /// the log that is.
    rest: Vec<u8>,
    base: Lsn,
    /// Nothing is left to read.
    over: bool,
    /// How many threads may check, after how many bytes, and those that do.
    most: usize,
    short: u64,
    crew: Vec<JoinHandle<()>>,
    desk: Arc<Desk>,
    /// How many pieces have been read, and how many were taken of them.
    read: u64,
    taken: u64,
    /// The piece the caller goes through, and the number of its next record.
    piece: Piece,
    next: usize,
    end: Lsn,
    done: bool,
}

impl Scan {
    /// The records from `from` on, at least those that begin before `until`.
    pub(crate) fn new(dir: &str, from: Lsn, size: u64, until: Lsn) -> Result<Scan, SqlError> {
        Scan::with(dir, from, size, until, checkers(), SHORT)
    }

    pub(crate) fn with(
        dir: &str, from: Lsn, size: u64, until: Lsn, most: usize, short: u64,
    ) -> Result<Scan, SqlError> {
        segment::check_size(size)?;
        let line = Line { waiting: VecDeque::new(), checked: BTreeMap::new(), closed: false };
        Ok(Scan {
            source: Source { dir: dir.to_string(), size, at: from, input: None },
            from, until, want: FIRST, rest: Vec::new(), base: from, over: false, most, short, crew: Vec::new(),
            desk: Arc::new(Desk { line: Mutex::new(line), more: Condvar::new(), done: Condvar::new() }),
            read: 0, taken: 0, piece: Piece::new(from, After::More), next: 0, end: from, done: false,
        })
    }

    pub(crate) fn position(&self) -> Lsn { self.end }

    /// Read the next piece, into the memory of an old one. It has at least one
    /// record, or is the last.
    fn fetch(&mut self, mut bytes: Vec<u8>, mut ends: Vec<usize>) -> Piece {
        bytes.clear();
        ends.clear();
        bytes.append(&mut self.rest);
        let mut piece = Piece { base: self.base, bytes, ends, good: 0, after: After::End };
        loop {
            let left = self.until.saturating_sub(self.source.at);
            let want = if left == 0 { self.want } else { (self.want as u64).min(left) as usize };
            let pulled = self.source.pull(&mut piece.bytes, want);
            let sound = piece.divide();
            match pulled {
                Err(e) if sound => piece.after = After::Fail(e),
                Ok(true) if sound && piece.ends.is_empty() => continue,
                Ok(true) if sound => piece.after = After::More,
                _ => {}
            }
            break;
        }
        self.want = self.want.saturating_mul(4).min(PIECE);
        self.over = !matches!(piece.after, After::More);
        let whole = piece.ends.last().copied().unwrap_or(0);
        self.base = self.base.saturating_add(whole as u64);
        self.rest.extend_from_slice(piece.bytes.get(whole..).unwrap_or_default());
        self.over |= self.base >= self.until;
        piece
    }

    /// Go on to the next piece.
    fn turn(&mut self) {
        let last = std::mem::replace(&mut self.piece, Piece::new(self.base, After::End));
        self.next = 0;
        let (mut bytes, mut ends) = (last.bytes, last.ends);
        if self.crew.len() < self.most && self.source.at.saturating_sub(self.from) >= self.short { self.hire(); }
        if self.crew.is_empty() {
            if self.over { return; }
            self.piece = self.fetch(bytes, ends);
            self.piece.check();
            return;
        }
        let ahead = (self.crew.len() as u64).saturating_mul(AHEAD);
        while !self.over && self.read.saturating_sub(self.taken) <= ahead {
            let piece = self.fetch(std::mem::take(&mut bytes), std::mem::take(&mut ends));
            self.desk.put(self.read, piece);
            self.read = self.read.saturating_add(1);
        }
        if self.taken < self.read {
            self.piece = self.desk.get(self.taken);
            self.taken = self.taken.saturating_add(1);
        }
    }

    /// Have others check from here on. Without a thread to spare, this one
    /// goes on alone.
    fn hire(&mut self) {
        for _ in 0..self.most {
            let desk = self.desk.clone();
            if let Ok(thread) = Builder::new().spawn(move || desk.help()) { self.crew.push(thread); }
        }
        self.most = self.crew.len();
    }

    /// The next record and its exclusive end. It stays until the next call.
    /// Once stopped, never look past an invalid frame.
    pub(crate) fn next_view(&mut self) -> Result<Option<(Lsn, View<'_>)>, SqlError> {
        while self.next >= self.piece.good {
            if self.done { return Ok(None); }
            let after = std::mem::replace(&mut self.piece.after, After::End);
            // The first bad one is the end, whatever follows.
            if self.piece.good < self.piece.ends.len() || matches!(after, After::End) {
                self.done = true;
                return Ok(None);
            }
            if let After::Fail(e) = after {
                self.done = true;
                return Err(e);
            }
            self.turn();
        }
        let frame = self.piece.frame(self.next).ok_or_else(|| corrupt("short WAL buffer"))?;
        let view = match View::read(frame) {
            Ok(view) => view,
            Err(e) if e.code == "XX001" => return Ok(None),
            Err(e) => return Err(e),
        };
        self.end = advance(self.end, frame.len())?;
        self.next = self.next.saturating_add(1);
        Ok(Some((self.end, view)))
    }
}

/// No thread outlives the scan, however it ends.
impl Drop for Scan {
    fn drop(&mut self) {
        self.desk.close();
        for thread in self.crew.drain(..) { let _ = thread.join(); }
    }
}
