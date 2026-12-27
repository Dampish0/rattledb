//! Sequential scan with bounded memory. Only malformed frames mean end of log.
//! Propagate real I/O errors so they can never authorize truncation.
use crate::{advance, corrupt, io_error, no_memory, segment, Lsn, Record, View, MAX_RECORD};
use crate::record::HEADER;
use std::fs::File;
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom};
use types::SqlError;

/// How much `Reader` asks a file for at a time, and how much if it reads all
/// of a long log.
const PIECE: usize = 8 * 1024;
pub(crate) const LONG: usize = 128 * 1024;

/// Scan starting at a record boundary. position() stays at the last good end.
pub struct Reader {
    dir: String,
    size: u64,
    end: Lsn,
    input: Option<BufReader<File>>,
    done: bool,
    /// The last record.
    bytes: Vec<u8>,
    piece: usize,
}

impl Reader {
    pub fn open(dir: &str, from: Lsn) -> Result<Reader, SqlError> {
        Reader::with_segment_size(dir, from, segment::DEFAULT_SEGMENT_SIZE)
    }

    pub fn with_segment_size(dir: &str, from: Lsn, size: u64) -> Result<Reader, SqlError> {
        segment::check_size(size)?;
        Ok(Reader { dir: dir.to_string(), size, end: from, input: None, done: false, bytes: Vec::new(), piece: PIECE })
    }

    /// The same, for a log of which `most` bytes are expected.
    pub(crate) fn long(dir: &str, from: Lsn, size: u64, most: u64) -> Result<Reader, SqlError> {
        let mut reader = Reader::with_segment_size(dir, from, size)?;
        if most > LONG as u64 { reader.piece = LONG; }
        Ok(reader)
    }

    pub fn position(&self) -> Lsn {
        self.end
    }

    /// A short segment ends the stream even if a later file exists.
    fn fill(&mut self, mut pos: Lsn, mut dest: &mut [u8]) -> Result<bool, SqlError> {
        while !dest.is_empty() {
            let offset = pos % self.size;
            let room = self.size.checked_sub(offset).ok_or_else(|| corrupt("invalid WAL size"))?;
            if self.input.is_none() {
                let base = pos.checked_sub(offset).ok_or_else(|| corrupt("invalid WAL offset"))?;
                let mut file = match File::open(segment::path(&self.dir, base)) {
                    Ok(file) => file,
                    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
                    Err(e) => return Err(io_error(e)),
                };
                if file.metadata().map_err(io_error)?.len() > self.size {
                    return Err(corrupt("oversize WAL segment"));
                }
                file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
                self.input = Some(BufReader::with_capacity(self.piece, file));
            }
            let n = dest.len().min(room as usize);
            let input = self.input.as_mut().ok_or_else(|| corrupt("missing WAL segment"))?;
            let part = dest.get_mut(..n).ok_or_else(|| corrupt("short WAL buffer"))?;
            if let Err(e) = input.read_exact(part) {
                if e.kind() == ErrorKind::UnexpectedEof {
                    return Ok(false);
                }
                return Err(io_error(e));
            }
            if n == room as usize {
                self.input = None;
            }
            pos = advance(pos, n)?;
            dest = dest.get_mut(n..).ok_or_else(|| corrupt("short WAL buffer"))?;
        }
        Ok(true)
    }

    /// Returns (exclusive end, record). Once stopped, never look past an invalid frame.
    pub fn next_record(&mut self) -> Result<Option<(Lsn, Record)>, SqlError> {
        match self.next_view()? {
            Some((end, view)) => Ok(Some((end, view.record()?))),
            None => Ok(None),
        }
    }

    /// The same without a copy. The record stays until the next call.
    pub fn next_view(&mut self) -> Result<Option<(Lsn, View<'_>)>, SqlError> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let mut prefix = [0; 4];
        if !self.fill(self.end, &mut prefix)? {
            return Ok(None);
        }
        let len = u32::from_le_bytes(prefix) as usize;
        if len < HEADER || len > MAX_RECORD {
            return Ok(None);
        }
        let mut bytes = std::mem::take(&mut self.bytes);
        bytes.clear();
        bytes.try_reserve(len).map_err(|_| no_memory())?;
        bytes.extend_from_slice(&prefix);
        bytes.resize(len, 0);
        let rest = bytes.get_mut(4..).ok_or_else(|| corrupt("short WAL buffer"))?;
        let whole = self.fill(advance(self.end, 4)?, rest)?;
        self.bytes = bytes;
        if !whole {
            return Ok(None);
        }
        let view = match View::decode(&self.bytes) {
            Ok(view) => view,
            Err(e) if e.code == "XX001" => return Ok(None),
            Err(e) => return Err(e),
        };
        self.end = advance(self.end, len)?;
        self.done = false;
        Ok(Some((self.end, view)))
    }
}

/// How much of the log before a record `Past` reads along with it.
const BEHIND: u64 = 192 * 1024;

/// Looks up single records. Undo goes backwards through the log a record at a
/// time, and its compensations name one after another too, so most are near
/// the last one.
pub(crate) struct Past {
    dir: String,
    size: u64,
    /// Where `bytes` starts in the log. They are of one segment, or one record.
    base: Lsn,
    bytes: Vec<u8>,
}

impl Past {
    pub(crate) fn new(dir: &str, size: u64) -> Past {
        Past { dir: dir.to_string(), size, base: 0, bytes: Vec::new() }
    }

    /// Where the record at `start` lies in `bytes`, if all of it does.
    fn held(&self, start: Lsn) -> Option<(usize, usize)> {
        let at = usize::try_from(start.checked_sub(self.base)?).ok()?;
        let (prefix, _) = self.bytes.get(at..)?.split_first_chunk::<4>()?;
        let end = at.checked_add(u32::from_le_bytes(*prefix) as usize)?;
        if end <= self.bytes.len() { Some((at, end)) } else { None }
    }

    fn load(&mut self, start: Lsn) -> Result<(), SqlError> {
        let first = start.checked_sub(start % self.size.max(1)).unwrap_or(0);
        self.base = first.max(start.saturating_sub(BEHIND));
        self.bytes.clear();
        let most = BEHIND.saturating_add(segment::NEAR).min(first.saturating_add(self.size).saturating_sub(self.base));
        let mut file = File::open(segment::path(&self.dir, first)).map_err(io_error)?;
        file.seek(SeekFrom::Start(self.base.saturating_sub(first))).map_err(io_error)?;
        file.take(most).read_to_end(&mut self.bytes).map_err(io_error)?;
        if self.held(start).is_some() { return Ok(()); }
        // It goes on in the next segment, or is very long.
        let mut reader = Reader::with_segment_size(&self.dir, start, self.size)?;
        let found = reader.next_view()?.is_some();
        self.base = start;
        self.bytes = if found { reader.bytes } else { Vec::new() };
        Ok(())
    }

    /// The record that starts here, with its exclusive end.
    pub(crate) fn at(&mut self, start: Lsn) -> Result<(Lsn, View<'_>), SqlError> {
        if self.held(start).is_none() { self.load(start)?; }
        let missing = || corrupt("broken WAL transaction link");
        let (from, to) = self.held(start).ok_or_else(missing)?;
        let end = advance(start, to.saturating_sub(from))?;
        Ok((end, View::decode(self.bytes.get(from..to).ok_or_else(missing)?)?))
    }
}
