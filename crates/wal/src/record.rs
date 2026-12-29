//! Little-endian records. The CRC protects the length and all header fields.
use crate::{corrupt, no_memory, Lsn};
use types::SqlError;

pub(crate) const HEADER: usize = 26;
/// Includes the header. Bounds scratch space even for a plausible but false length.
pub const MAX_RECORD: usize = 4 * 1024 * 1024;

/// All page and catalog bytes belong to the caller.
#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    PageRedo { rel: u32, page_no: u32, payload: Vec<u8> },
    Commit,
    /// Version two decisions carry UTC microseconds since 2000.
    CommitAt(u64),
    RestorePoint(String),
    Padding(usize),
    /// The bits of features that whatever follows may use (`Feature`).
    Needs(u64),
    Abort,
    /// redo_lsn is a scan boundary. rec_lsn and last_lsn are record ends.
    Checkpoint {
        redo_lsn: Lsn,
        dirty_pages: Vec<(u32, u32, Lsn)>,
        active_xids: Vec<(u64, Lsn)>,
        next_xid: u64,
        next_rel: u32,
    },
    Logical { payload: Vec<u8> },
    /// Redo the inverse of the record at original_start, then skip it during undo.
    Compensation { original_start: Lsn, undo_next_lsn: Lsn },
}

/// xid zero is nontransactional. Link each transaction's records with append's result.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub xid: u64,
    pub prev_lsn: Lsn,
    pub flags: u8,
    pub kind: Kind,
}

fn too_large() -> SqlError {
    SqlError::new("54000", "WAL record exceeds 4 MiB".to_string())
}

/// Fill in the checksum of a record that is complete but for it.
fn seal(record: &mut [u8]) -> Result<(), SqlError> {
    let crc = crc32c::crc32c(record);
    record.get_mut(4..8).ok_or_else(bad_record)?.copy_from_slice(&crc.to_le_bytes());
    Ok(())
}

/// The encoded redo record of a page, for no transaction. It doesn't say
/// where in the log it stands, so any thread can make it beforehand.
pub struct PageFrame(Vec<u8>);

/// Where the number of the page is.
const NUMBER: std::ops::Range<usize> = 30..34;

/// Shorter frames get their checksum anew, which takes less time. The others
/// are plain page images, all of one length.
const LONG: usize = 8192;

/// The length of the long frames that have been renumbered, and what each bit
/// of the number changes in their checksum.
static SHIFTS: std::sync::OnceLock<(usize, [u32; 32])> = std::sync::OnceLock::new();

/// A CRC is linear: two records of one length whose bytes differ by `d` have
/// checksums that differ by those of `d` and of zeros.
fn shifts(len: usize) -> [u32; 32] {
    let mut record = vec![0u8; len];
    let none = crc32c::crc32c(&record);
    let mut out = [0u32; 32];
    for (bit, shift) in (0u32..).zip(out.iter_mut()) {
        if let Some(to) = record.get_mut(NUMBER) { to.copy_from_slice(&1u32.wrapping_shl(bit).to_le_bytes()); }
        *shift = crc32c::crc32c(&record) ^ none;
    }
    out
}

impl PageFrame {
    /// The same bytes as `Record::new(0, 0, Kind::PageRedo { .. })` has, with
    /// the payload in two parts.
    pub fn new(rel: u32, page_no: u32, head: &[u8], body: &[u8]) -> Result<PageFrame, SqlError> {
        let len = HEADER.saturating_add(8).saturating_add(head.len()).saturating_add(body.len());
        if len > MAX_RECORD { return Err(too_large()); }
        let mut out = Vec::new();
        out.try_reserve(len).map_err(|_| no_memory())?;
        out.extend_from_slice(&(len as u32).to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0, 1, 0]);
        out.extend_from_slice(&[0; 16]);
        out.extend_from_slice(&rel.to_le_bytes());
        out.extend_from_slice(&page_no.to_le_bytes());
        out.extend_from_slice(head);
        out.extend_from_slice(body);
        seal(&mut out)?;
        Ok(PageFrame(out))
    }

    /// The same page under another number. Nothing but the number and the
    /// checksum is touched.
    pub fn renumber(&mut self, page_no: u32) -> Result<(), SqlError> {
        let len = self.0.len();
        let number = self.0.get_mut(NUMBER).and_then(|b| b.first_chunk_mut::<4>()).ok_or_else(bad_record)?;
        let changed = u32::from_le_bytes(*number) ^ page_no;
        *number = page_no.to_le_bytes();
        let known = if len < LONG { None } else { Some(SHIFTS.get_or_init(|| (len, shifts(len)))) };
        let sum = self.0.get_mut(4..8).and_then(|b| b.first_chunk_mut::<4>()).ok_or_else(bad_record)?;
        let Some((_, shifts)) = known.filter(|k| k.0 == len) else {
            *sum = [0; 4];
            return seal(&mut self.0);
        };
        let mut crc = u32::from_le_bytes(*sum);
        for (bit, shift) in (0u32..).zip(shifts) {
            if changed.wrapping_shr(bit) & 1 == 1 { crc ^= *shift; }
        }
        *sum = crc.to_le_bytes();
        Ok(())
    }

    /// What says how the page changes: `head` and `body` of `new`.
    pub fn payload(&self) -> &[u8] { self.0.get(HEADER.saturating_add(8)..).unwrap_or_default() }

    pub(crate) fn bytes(&self) -> &[u8] { &self.0 }
}

/// What a record says, while its bytes stay where they are. Replay looks at
/// millions of them, so it copies none.
#[derive(Debug)]
pub enum Body<'a> {
    PageRedo { rel: u32, page_no: u32, payload: &'a [u8] },
    Logical { payload: &'a [u8] },
    /// Never one of the kinds above.
    Other(Kind),
}

/// A record in somebody else's memory.
#[derive(Debug)]
pub struct View<'a> {
    pub xid: u64,
    pub prev_lsn: Lsn,
    pub flags: u8,
    pub body: Body<'a>,
}

impl Record {
    /// Flags are opaque and default to zero.
    pub fn new(xid: u64, prev_lsn: Lsn, kind: Kind) -> Record {
        Record { xid, prev_lsn, flags: 0, kind }
    }

    fn layout(&self) -> Result<(u8, usize), SqlError> {
        let (tag, size) = match &self.kind {
            Kind::PageRedo { payload, .. } => (1, payload.len().checked_add(8)),
            Kind::Commit => (2, Some(0)),
            Kind::CommitAt(_) => (7, Some(8)),
            Kind::RestorePoint(name) if !name.is_empty() && name.len() <= 63 => (8, Some(name.len())),
            Kind::RestorePoint(_) => return Err(bad_record()),
            Kind::Padding(n) => (9, Some(*n)),
            Kind::Needs(_) => (10, Some(8)),
            Kind::Abort => (3, Some(0)),
            Kind::Checkpoint { dirty_pages, active_xids, .. } => {
                let items = dirty_pages.len().checked_add(active_xids.len()).ok_or_else(too_large)?;
                (4, items.checked_mul(16).and_then(|n| n.checked_add(28)))
            }
            Kind::Logical { payload } => (5, Some(payload.len())),
            Kind::Compensation { .. } => (6, Some(16)),
        };
        let len = size.and_then(|n| n.checked_add(HEADER)).ok_or_else(too_large)?;
        if len > MAX_RECORD {
            return Err(too_large());
        }
        Ok((tag, len))
    }

    /// Encodes exactly one record, with no alignment padding between records.
    pub fn encode(&self) -> Result<Vec<u8>, SqlError> {
        let mut out = Vec::new();
        self.encode_onto(&mut out)?;
        Ok(out)
    }

    /// The same behind the records that `out` has. After an error `out` is of
    /// no use any more. Returns how long the record is.
    pub(crate) fn encode_onto(&self, out: &mut Vec<u8>) -> Result<usize, SqlError> {
        let (tag, len) = self.layout()?;
        let from = out.len();
        out.try_reserve(len).map_err(|_| no_memory())?;
        out.extend_from_slice(&(len as u32).to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0, tag, self.flags]);
        out.extend_from_slice(&self.xid.to_le_bytes());
        out.extend_from_slice(&self.prev_lsn.to_le_bytes());
        match &self.kind {
            Kind::PageRedo { rel, page_no, payload } => {
                out.extend_from_slice(&rel.to_le_bytes());
                out.extend_from_slice(&page_no.to_le_bytes());
                out.extend_from_slice(payload);
            }
            Kind::Logical { payload } => out.extend_from_slice(payload),
            Kind::Checkpoint { redo_lsn, dirty_pages, active_xids, next_xid, next_rel } => {
                out.extend_from_slice(&redo_lsn.to_le_bytes());
                out.extend_from_slice(&next_xid.to_le_bytes());
                out.extend_from_slice(&next_rel.to_le_bytes());
                out.extend_from_slice(&(dirty_pages.len() as u32).to_le_bytes());
                out.extend_from_slice(&(active_xids.len() as u32).to_le_bytes());
                for &(rel, page, rec) in dirty_pages {
                    out.extend_from_slice(&rel.to_le_bytes());
                    out.extend_from_slice(&page.to_le_bytes());
                    out.extend_from_slice(&rec.to_le_bytes());
                }
                for &(xid, last) in active_xids {
                    out.extend_from_slice(&xid.to_le_bytes());
                    out.extend_from_slice(&last.to_le_bytes());
                }
            }
            Kind::Compensation { original_start, undo_next_lsn } => {
                out.extend_from_slice(&original_start.to_le_bytes());
                out.extend_from_slice(&undo_next_lsn.to_le_bytes());
            }
            Kind::CommitAt(n) | Kind::Needs(n) => out.extend_from_slice(&n.to_le_bytes()),
            Kind::RestorePoint(name) => out.extend_from_slice(name.as_bytes()),
            Kind::Padding(_) => out.resize(from.saturating_add(len), 0),
            Kind::Commit | Kind::Abort => {}
        }
        seal(out.get_mut(from..).ok_or_else(bad_record)?)?;
        Ok(len)
    }

    /// Requires an exact length and a valid checksum before copying any payload.
    pub fn decode(bytes: &[u8]) -> Result<Record, SqlError> { View::decode(bytes)?.record() }
}

/// Whether a frame is as long as it says and has a valid checksum.
pub(crate) fn sealed(bytes: &[u8]) -> bool {
    let mut input = Input(bytes);
    let (Ok(len), Ok(expected)) = (input.word(), input.word()) else { return false };
    if len as usize != bytes.len() || bytes.len() < HEADER || bytes.len() > MAX_RECORD { return false; }
    let crc = crc32c::extend(crc32c::crc32c(&len.to_le_bytes()), &[0; 4]);
    crc32c::extend(crc, input.0) == expected
}

fn owned(bytes: &[u8]) -> Result<Vec<u8>, SqlError> {
    let mut out = Vec::new();
    out.try_reserve(bytes.len()).map_err(|_| no_memory())?;
    out.extend_from_slice(bytes);
    Ok(out)
}

impl<'a> View<'a> {
    /// The same with memory of its own.
    pub fn record(self) -> Result<Record, SqlError> {
        let kind = match self.body {
            Body::PageRedo { rel, page_no, payload } => Kind::PageRedo { rel, page_no, payload: owned(payload)? },
            Body::Logical { payload } => Kind::Logical { payload: owned(payload)? },
            Body::Other(kind) => kind,
        };
        Ok(Record { xid: self.xid, prev_lsn: self.prev_lsn, flags: self.flags, kind })
    }

    /// Requires an exact length and a valid checksum.
    pub fn decode(bytes: &'a [u8]) -> Result<View<'a>, SqlError> {
        if !sealed(bytes) { return Err(bad_record()); }
        View::read(bytes)
    }

    /// The same for a frame that `sealed` has accepted.
    pub(crate) fn read(bytes: &'a [u8]) -> Result<View<'a>, SqlError> {
        let mut input = Input(bytes);
        input.take(8)?;
        let tag = input.byte()?;
        let flags = input.byte()?;
        let xid = input.long()?;
        let prev_lsn = input.long()?;
        let kind = match tag {
            1 => {
                let (rel, page_no) = (input.word()?, input.word()?);
                return Ok(View { xid, prev_lsn, flags, body: Body::PageRedo { rel, page_no, payload: input.0 } });
            }
            5 => return Ok(View { xid, prev_lsn, flags, body: Body::Logical { payload: input.0 } }),
            2 => Kind::Commit,
            7 if xid != 0 => Kind::CommitAt(input.long()?),
            8 if xid == 0 && !input.0.is_empty() && input.0.len() <= 63 => {
                let name = owned(input.0)?;
                input.0 = &[];
                Kind::RestorePoint(String::from_utf8(name).map_err(|_| bad_record())?)
            }
            9 if xid == 0 && input.0.iter().all(|b| *b == 0) => {
                let n = input.0.len();
                input.take(n)?;
                Kind::Padding(n)
            }
            10 if xid == 0 => {
                let needed = input.long()?;
                // Nobody may go on without knowing what follows.
                crate::supported(needed)?;
                Kind::Needs(needed)
            }
            7..=10 => return Err(bad_record()),
            3 => Kind::Abort,
            4 => input.checkpoint()?,
            6 => Kind::Compensation { original_start: input.long()?, undo_next_lsn: input.long()? },
            _ => return Err(SqlError::new("0A000", format!("unknown WAL record type {}", tag))),
        };
        if !input.0.is_empty() {
            return Err(bad_record());
        }
        Ok(View { xid, prev_lsn, flags, body: Body::Other(kind) })
    }
}

fn bad_record() -> SqlError {
    corrupt("invalid WAL record")
}

/// A checked cursor shared with the control file decoder.
pub(crate) struct Input<'a>(pub(crate) &'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], SqlError> {
        let bytes = self.0.get(..n).ok_or_else(bad_record)?;
        self.0 = self.0.get(n..).ok_or_else(bad_record)?;
        Ok(bytes)
    }

    pub(crate) fn byte(&mut self) -> Result<u8, SqlError> {
        self.take(1)?.first().copied().ok_or_else(bad_record)
    }

    pub(crate) fn word(&mut self) -> Result<u32, SqlError> {
        let mut bytes = [0; 4];
        bytes.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(bytes))
    }

    pub(crate) fn long(&mut self) -> Result<u64, SqlError> {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(bytes))
    }

    fn checkpoint(&mut self) -> Result<Kind, SqlError> {
        let redo_lsn = self.long()?;
        let next_xid = self.long()?;
        let next_rel = self.word()?;
        let pages = self.word()? as usize;
        let txns = self.word()? as usize;
        if pages.checked_add(txns).and_then(|n| n.checked_mul(16)) != Some(self.0.len()) {
            return Err(bad_record());
        }
        let mut dirty_pages = Vec::new();
        let mut active_xids = Vec::new();
        dirty_pages.try_reserve(pages).map_err(|_| no_memory())?;
        active_xids.try_reserve(txns).map_err(|_| no_memory())?;
        for _ in 0..pages {
            dirty_pages.push((self.word()?, self.word()?, self.long()?));
        }
        for _ in 0..txns {
            active_xids.push((self.long()?, self.long()?));
        }
        Ok(Kind::Checkpoint { redo_lsn, dirty_pages, active_xids, next_xid, next_rel })
    }
}
