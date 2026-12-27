//! COPY records may span any number of CopyData frames, including a split
//! UTF-8 sequence, escape, doubled quote or CRLF. Buffer one logical row.
use crate::encoding;
use super::*;
use batch::Batch;
use copy_file::Sink;
use protocol::{Failure, Response};
use sql::{CopySource, CopyStatement};
use engine::encoding::{Charset, Encoding};
use sql::CopyHeader;
use std::borrow::Cow;
use copy_early::{Forerun, Prepared, JOB};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use types::Value;

/// What a part of a table takes, about, while it waits to be sent.
const PART: usize = 1 << 17;
/// What comes before the data of a CopyData message: its type and its length.
const FRAME: usize = 5;

/// Read all of COPY FROM's data, before any of it is written. No lock that
/// keeps other writers out is needed while the client sends it, and the rows
/// can be applied again on the serialized path.
pub(super) fn receive(stream: &mut TcpStream, out: &mut Vec<u8>, batch: &mut Batch,
                      spec: &CopyStatement, context: &mut Option<String>) -> Result<Spool, Failure> {
    let (table, list) = source(spec)?;
    let set = converts(batch,spec)?;
    let columns = batch.acquire()?.copy_names(table,list,spec)?;
    let file = match &spec.end {
        sql::CopyEnd::File(name) => Some(engine::server_files::copy_source(batch.settings.value("data_directory").unwrap_or("."), name)?),
        _ => None,
    };
    if file.is_none() {
        wire::put_copy_response(out, true, columns.len(), spec.binary);
        stream.flush_batch(out,false)?;
    }
    let path = format!("{}/copy_spool.{}", batch.settings.value("data_directory").unwrap_or("."), batch.settings.pid);
    let mut input = Input {
        spec, batch, context, name: &table.name, raw: Vec::new(),
        // One name for each session that the process serves.
        spool: Spool { memory: Vec::new(), file: None, records: 0, path, crlf: false,
            pieces: Vec::new(), open: (0, 0, 0), begun: 0, whole: true, early: None, rows: None, titled: spec.header != CopyHeader::No && !spec.binary, sized: !spec.binary },
        set,
        quoted: false, escaped: false, cr: false, ended: false,
        columns, started: false, skip: 0, looked: false,
    };
    match file {
        Some(file) => input.read_file(file)?,
        None => input.read(stream)?,
    }
    input.spool.close();
    input.spool.finish()?;
    Ok(input.spool)
}

/// The encoding that the data has to be converted from or to. The fields of the binary format have the
/// session's encoding, whatever the option says.
pub(super) fn converts(batch: &Batch, spec: &CopyStatement) -> Result<Option<Charset>, SqlError> {
    let Some((name, at)) = &spec.encoding else { return Ok(encoding::charset(&batch.settings)) };
    let named = Encoding::parse(name).ok_or_else(|| engine::encoding::unsupported(name).map(|e| e.or_at(*at)).unwrap_or_else(||
        SqlError::at("22023", String::from("argument to option \"encoding\" must be a valid encoding name"), *at)))?;
    Ok(if spec.binary { encoding::charset(&batch.settings) } else { named.charset() })
}

/// Text of the client's in a message, cut as PostgreSQL cuts it.
fn shown(text: &str) -> String {
    if text.len() <= 100 { return text.to_string(); }
    let mut end = 0usize;
    for (at, c) in text.char_indices() {
        let next = at.saturating_add(c.len_utf8());
        if next > 100 { break; }
        end = next;
    }
    format!("{}...", text.get(..end).unwrap_or(""))
}

pub(super) fn source(spec: &CopyStatement) -> Result<(&sql::QualifiedName,&Option<Vec<sql::Ident>>), SqlError> {
    match &spec.source {
        CopySource::Table(t, l) => Ok((t, l)),
        _ => Err(SqlError::new("0A000", String::from("COPY FROM requires a table"))),
    }
}

/// Write the rows that `receive` read, and fire the statement's triggers.
/// A failure leaves nothing of them behind.
pub(super) fn apply(batch: &mut Batch, spec: &CopyStatement, spool: &mut Spool,
                    context: &mut Option<String>) -> Result<usize, Failure> {
    let (table, list) = source(spec)?;
    let mut target = batch.acquire()?.copy_target(table,list,spec)?;
    let result = rows(batch, spec, &table.name, &mut target, spool, context);
    if result.is_err() {
        batch.rollback_copy(&target)?;
    }
    result
}

/// The most bytes of COPY data kept in memory.
const MEMORY: usize = 8 << 20;

/// The records of one COPY, each after its length. What does not fit in
/// memory goes to a file that has no name, so it leaves nothing behind.
pub(super) struct Spool {
    memory: Vec<u8>,
    file: Option<File>,
    path: String,
    records: usize,
    /// Whether the lines end in a carriage return.
    crlf: bool,
    /// How many bytes each piece takes here. A piece is what a COPY writes
    /// together: up to `COPY_ROWS` rows, or `COPY_TEXT` bytes of text. A
    /// header has one of its own.
    pieces: Vec<usize>,
    /// The bytes here, the rows and the text of the piece that is not full.
    open: (usize, usize, usize),
    /// How many pieces began before `memory` did, and whether it begins with
    /// a new one.
    begun: usize,
    whole: bool,
    /// The threads that make rows of what goes to the file, and then the rows.
    early: Option<Forerun>,
    rows: Option<copy_early::Rows>,
    /// Whether the first record is a header.
    titled: bool,
    /// Whether the size of the data counts, as for text.
    sized: bool,
}

fn spool_error(e: io::Error) -> SqlError {
    if e.kind() == io::ErrorKind::StorageFull {
        SqlError::new("53100", format!("could not write to temporary file: {}", e))
    } else {
        SqlError::new("58030", format!("could not access temporary file: {}", e))
    }
}

impl Spool {
    fn push(&mut self, record: &[u8]) -> Result<(), SqlError> {
        let length = u32::try_from(record.len()).map_err(|_| SqlError::new("54000", String::from("COPY row too long")))?;
        self.memory.extend_from_slice(&length.to_le_bytes());
        self.memory.extend_from_slice(record);
        let (bytes, rows, text) = self.open;
        self.open = (bytes.saturating_add(record.len()).saturating_add(4), rows.saturating_add(1),
            if self.sized { text.saturating_add(record.len()) } else { 0 });
        if self.open.1 >= engine::COPY_ROWS || self.open.2 >= engine::COPY_TEXT || self.titled && self.records == 0 { self.close(); }
        self.records = self.records.saturating_add(1);
        let full = if self.early.is_some() && self.file.is_some() { JOB } else { MEMORY };
        // Whole pieces can be prepared, but one may be large.
        if self.memory.len() >= full && self.open.1 == 0 || self.memory.len() >= MEMORY.saturating_mul(2) { self.spill()?; }
        Ok(())
    }

    /// The next record starts a new piece.
    fn close(&mut self) {
        if self.open.1 != 0 { self.pieces.push(self.open.0); }
        self.open = (0, 0, 0);
    }

    fn spill(&mut self) -> Result<(), SqlError> {
        if self.file.is_none() {
            let file = OpenOptions::new().read(true).write(true).create(true).truncate(true)
                .open(&self.path).map_err(spool_error)?;
            fs::remove_file(&self.path).map_err(spool_error)?;
            self.file = Some(file);
        }
        let file = self.file.as_mut().ok_or_else(|| spool_error(io::Error::from(io::ErrorKind::Other)))?;
        file.write_all(&self.memory).map_err(spool_error)?;
        let data = Arc::new(std::mem::take(&mut self.memory));
        if let (Some(early), true, Some(sizes)) = (&mut self.early, self.whole, self.pieces.get(self.begun..)) {
            early.put(&data, self.begun, sizes, self.crlf);
        }
        self.begun = self.pieces.len();
        self.whole = self.open.1 == 0;
        if let Ok(mut memory) = Arc::try_unwrap(data) {
            memory.clear();
            self.memory = memory;
        }
        Ok(())
    }

    /// All of the data is here.
    fn finish(&mut self) -> Result<(), SqlError> {
        if self.file.is_some() { self.spill()?; }
        self.rows = self.early.take().map(Forerun::finish);
        Ok(())
    }

    fn source(&self) -> Source<'_> { Source { memory: &self.memory, file: self.file.as_ref() } }
}

/// Where the text of the records is.
#[derive(Clone, Copy, Default)]
struct Source<'a> {
    memory: &'a [u8],
    file: Option<&'a File>,
}

impl Source<'_> {
    fn read(&self, at: usize, size: usize) -> Result<Vec<u8>, SqlError> {
        let Some(mut file) = self.file else {
            let part = at.checked_add(size).and_then(|end| self.memory.get(at..end));
            return part.map(<[u8]>::to_vec).ok_or_else(|| spool_error(io::ErrorKind::UnexpectedEof.into()));
        };
        file.seek(SeekFrom::Start(u64::try_from(at).unwrap_or(u64::MAX))).map_err(spool_error)?;
        let mut raw = vec![0; size];
        file.read_exact(&mut raw).map_err(spool_error)?;
        Ok(raw)
    }
}

struct Input<'a, 'b> {
    spec: &'a CopyStatement,
    batch: &'a mut Batch<'b>,
    context: &'a mut Option<String>,
    name: &'a str,
    spool: Spool,
    raw: Vec<u8>,
    quoted: bool,
    escaped: bool,
    cr: bool,
    ended: bool,
    columns: Vec<String>,
    set: Option<Charset>,
    /// In the binary format: whether the header was read, and how much of
    /// its extension is still to come.
    started: bool,
    skip: usize,
    /// Whether it is known if rows can be made while others arrive.
    looked: bool,
}

/// What a binary file starts with. Four bytes of flags and the length of the
/// header's extension follow.
const SIGNATURE: &[u8] = b"PGCOPY\n\xff\r\n\0";
const HEADER: usize = 19;

/// The length of the header's extension, or `None` if not all of the header
/// is there.
fn header(raw: &[u8]) -> Result<Option<usize>, SqlError> {
    if raw.get(..SIGNATURE.len()).is_some_and(|s| s != SIGNATURE) { return Err(bad("COPY file signature not recognized")); }
    let Some(flags) = encoding::int(raw, 11) else { return Ok(None) };
    if flags & 0x1_0000 != 0 { return Err(bad("invalid COPY file header (WITH OIDS)")); }
    if flags & !0xffff != 0 { return Err(bad("unrecognized critical flags in COPY file header")); }
    let Some(length) = encoding::int(raw, 15) else { return Ok(None) };
    usize::try_from(length).map(Some).map_err(|_| bad("invalid COPY file header (missing length)"))
}

/// A field, `None` if it is null, and what follows it.
type Bytes<'a> = (Option<&'a [u8]>, &'a [u8]);

/// The binary field at the start of `raw`, or `None` if not all of it is there.
fn field(raw: &[u8]) -> Result<Option<Bytes<'_>>, SqlError> {
    let Some(length) = encoding::int(raw, 0) else { return Ok(None) };
    let rest = raw.get(4..).unwrap_or(&[]);
    if length == -1 { return Ok(Some((None, rest))); }
    let length = usize::try_from(length).map_err(|_| bad("invalid field size"))?;
    Ok(match (rest.get(..length), rest.get(length..)) {
        (Some(value), Some(after)) => Some((Some(value), after)),
        _ => None,
    })
}

/// How many bytes come before the first of `stops`, or the end. It looks at
/// eight bytes at once.
fn before<const N: usize>(data: &[u8], stops: [u8; N]) -> usize {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const TOPS: u64 = 0x8080_8080_8080_8080;
    let wide = stops.map(|s| ONES.wrapping_mul(u64::from(s)));
    let mut left = data;
    while let Some((eight, rest)) = left.split_first_chunk::<8>() {
        let word = u64::from_le_bytes(*eight);
        let mut found = 0u64;
        for w in &wide {
            // The lowest bit set belongs to the first byte that is zero here.
            let other = word ^ *w;
            found |= other.wrapping_sub(ONES) & !other & TOPS;
        }
        if found != 0 {
            return data.len().saturating_sub(left.len()).saturating_add((found.trailing_zeros() / 8) as usize);
        }
        left = rest;
    }
    let more = left.iter().position(|b| stops.contains(b)).unwrap_or(left.len());
    data.len().saturating_sub(left.len()).saturating_add(more)
}

impl Input<'_, '_> {
    /// Reads a file of the server.
    fn read_file(&mut self, mut file: File) -> Response {
        let mut data = vec![0u8; 1 << 16];
        loop {
            self.batch.check_cancel()?;
            let n = file.read(&mut data).map_err(|e| engine::server_files::failed("could not read from COPY file", &e))?;
            if n == 0 { return self.end(); }
            self.data(data.get(..n).unwrap_or(&[]).to_vec())?;
        }
    }

    /// The next part of the data, cut anywhere.
    fn data(&mut self, mut body: Vec<u8>) -> Response {
        if self.spec.binary {
            self.raw.extend_from_slice(&body);
            return self.tuples();
        }
        let Some(set) = self.set else { return self.lines(&body); };
        // The rows before a byte that has no character come first.
        let rest = body.split_off(set.known(&body).min(body.len()));
        let body = set.to_utf8(&body)?;
        self.lines(&body)?;
        if !rest.is_empty() {
            *self.context = Some(format!("COPY {}, line {}", self.name, self.spool.records.saturating_add(1)));
            set.to_utf8(&rest)?;
        }
        Ok(())
    }

    /// The end of the data.
    fn end(&mut self) -> Response {
        if self.spec.binary { return self.finished(); }
        if !self.raw.is_empty() { self.record()?; }
        Ok(())
    }

    fn read(&mut self, stream: &mut TcpStream) -> Response {
        loop {
            let (tag, mut body) = protocol::frame(stream)?;
            self.batch.check_cancel()?;
            if tag == b'f' {
                if let Some(set) = encoding::charset(&self.batch.settings) { body = encoding::request(set, tag, body)?; }
            }
            // A COPY that stays in memory is done soon enough.
            if !self.looked && self.spool.memory.len() >= MEMORY / 2 {
                self.looked = true;
                // An error shows when the rows are written.
                self.spool.early = Forerun::new(self.batch, self.spec, self.spool.crlf).ok().flatten();
            }
            match tag {
                b'd' => self.data(body)?,
                b'c' if body.is_empty() => return self.end(),
                b'f' => {
                    if let wire::Frontend::CopyFail(message) = wire::decode(tag, &body)? {
                        *self.context = Some(format!("COPY {}, line {}", self.name, self.spool.records.saturating_add(1)));
                        return Err(SqlError::new("57014", format!("COPY from stdin failed: {}", message)).into());
                    }
                }
                b'X' => return Err(Failure::End),
                b'H' | b'S' if body.is_empty() => {}
                _ => return Err(SqlError::new("08P01", format!("unexpected message type 0x{:02X} during COPY from stdin", tag)).into()),
            }
        }
    }

    /// Moves the whole rows at the start of `raw` to the spool.
    fn tuples(&mut self) -> Response {
        let raw = std::mem::take(&mut self.raw);
        let mut at = 0usize;
        if !self.started {
            if let Some(extension) = header(&raw)? {
                self.started = true;
                self.skip = extension;
                at = HEADER;
            }
        }
        if self.started {
            let skipped = self.skip.min(raw.len().saturating_sub(at));
            self.skip = self.skip.saturating_sub(skipped);
            at = at.saturating_add(skipped);
            while self.skip == 0 {
                let Some(length) = self.tuple(raw.get(at..).unwrap_or(&[]))? else { break };
                at = at.saturating_add(length);
            }
        }
        self.raw = if at == 0 { raw } else { raw.get(at..).unwrap_or(&[]).to_vec() };
        if self.raw.len() >= wire::MAX_MESSAGE_LENGTH as usize {
            return Err(SqlError::new("54000", String::from("COPY row too long")).into());
        }
        Ok(())
    }

    /// Spools the row at the start of `raw` and gives its length, or `None` if
    /// not all of it is there.
    fn tuple(&mut self, raw: &[u8]) -> Result<Option<usize>, Failure> {
        if self.ended {
            if raw.is_empty() { return Ok(None); }
            return Err(self.malformed("received copy data after EOF marker", None));
        }
        let (Some(&high), Some(&low)) = (raw.first(), raw.get(1)) else { return Ok(None) };
        let count = i16::from_be_bytes([high, low]);
        if count == -1 {
            self.ended = true;
            return Ok(Some(2));
        }
        let width = self.columns.len();
        if usize::try_from(count).ok() != Some(width) {
            return Err(self.malformed(&format!("row field count is {}, expected {}", count, width), None));
        }
        let start = raw.get(2..).unwrap_or(&[]);
        let mut rest = start;
        for i in 0..width {
            match field(rest) {
                Ok(Some((_, after))) => rest = after,
                Ok(None) => return Ok(None),
                Err(e) => return Err(self.malformed(&e.message, Some(i))),
            }
        }
        let length = start.len().saturating_sub(rest.len());
        self.spool.push(start.get(..length).unwrap_or(&[]))?;
        Ok(Some(length.saturating_add(2)))
    }

    /// The end of the data. The row count that ends a file may be missing.
    fn finished(&mut self) -> Response {
        if !self.started {
            return Err(bad(match self.raw.len() {
                0..=10 => "COPY file signature not recognized",
                11..=14 => "invalid COPY file header (missing flags)",
                _ => "invalid COPY file header (missing length)",
            }).into());
        }
        if self.skip != 0 { return Err(bad("invalid COPY file header (wrong length)").into()); }
        if self.raw.len() < 2 { return Ok(()); }
        let raw = std::mem::take(&mut self.raw);
        let mut rest = raw.get(2..).unwrap_or(&[]);
        let mut column = 0usize;
        while let Ok(Some((_, after))) = field(rest) {
            rest = after;
            column = column.saturating_add(1);
        }
        Err(self.malformed("unexpected EOF in COPY data", Some(column)))
    }

    /// An error in the row that comes after those in the spool.
    fn malformed(&mut self, message: &str, column: Option<usize>) -> Failure {
        let mut place = format!("COPY {}, line {}", self.name, self.spool.records.saturating_add(1));
        if let Some(name) = column.and_then(|i| self.columns.get(i)) { place.push_str(&format!(", column {}", name)); }
        *self.context = Some(place);
        bad(message).into()
    }

    /// `byte` for each of these. Most only belong to the row, and go there
    /// together.
    fn lines(&mut self, mut data: &[u8]) -> Response {
        let s = self.spec;
        while let Some(&first) = data.first() {
            let mut plain = 0usize;
            if !self.ended && !self.cr && !self.escaped {
                plain = if s.csv { before(data, [b'\n', b'\r', s.quote, s.escape]) } else { before(data, [b'\n', b'\r', b'\\']) };
                plain = plain.min((wire::MAX_MESSAGE_LENGTH as usize).saturating_sub(self.raw.len()));
            }
            if plain == 0 {
                self.byte(first)?;
                plain = 1;
            } else if self.raw.is_empty() && !self.quoted && data.get(plain) == Some(&b'\n') {
                // A whole row needs no copy of its own.
                match data.get(..plain).unwrap_or(&[]) {
                    b"\\." => self.ended = true,
                    row => self.spool.push(row)?,
                }
                plain = plain.saturating_add(1);
            } else {
                self.raw.extend_from_slice(data.get(..plain).unwrap_or(&[]));
            }
            data = data.get(plain..).unwrap_or(&[]);
        }
        Ok(())
    }

    fn byte(&mut self, b: u8) -> Response {
        if self.ended { return Ok(()); }
        if self.cr {
            self.cr = false;
            if b == b'\n' { return Ok(()); }
        }
        let s = self.spec;
        if self.escaped {
            self.escaped = false;
        } else if s.csv && b == s.quote {
            // Adjacent doubled quotes toggle twice, leaving the same state.
            self.quoted = !self.quoted;
        } else if (s.csv && self.quoted && b == s.escape) || (!s.csv && b == b'\\') {
            self.escaped = true;
        } else if !self.quoted && matches!(b, b'\n' | b'\r') {
            self.cr = b == b'\r';
            self.spool.crlf |= self.cr;
            return self.record();
        }
        if self.raw.len() >= wire::MAX_MESSAGE_LENGTH as usize {
            return Err(SqlError::new("54000", String::from("COPY row too long")).into());
        }
        self.raw.push(b);
        Ok(())
    }

    fn record(&mut self) -> Response {
        if self.raw.as_slice() == b"\\." {
            self.ended = true;
            self.raw.clear();
            return Ok(());
        }
        // In the text format the marker also ends a line with data before it.
        if !self.spec.csv && self.raw.ends_with(b"\\.") {
            let marks = self.raw.iter().rev().skip(1).take_while(|b| **b == b'\\').count();
            if marks % 2 == 1 {
                self.ended = true;
                self.raw.truncate(self.raw.len().saturating_sub(2));
            }
        }
        self.spool.push(&self.raw)?;
        self.raw.clear();
        Ok(())
    }
}

/// Some records of the data that are written together.
pub(super) struct Piece {
    /// Empty as long as only `made` is needed.
    raw: Vec<u8>,
    /// Where it is in the spool, and its size.
    at: usize,
    size: usize,
    /// The rows, if they are prepared.
    made: Option<Arc<Prepared>>,
    /// Whether the data starts with it.
    first: bool,
}

/// A row's fields, each `None` where its column's default is asked for.
type Given = Vec<Option<Value>>;

/// What a thread has made of a piece. Where something is wrong it leaves the
/// row out, and the thread that writes finds the error, in its turn.
struct Made {
    piece: Piece,
    /// The rows as the store wants them.
    ready: Option<engine::Ready>,
    /// How many lines they take.
    lines: usize,
    /// Without `ready`, the values of each row.
    rows: Vec<Option<Given>>,
}

/// The records of a piece.
struct Records<'a>(&'a [u8]);

impl<'a> Iterator for Records<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let length = u32::from_le_bytes(*self.0.first_chunk::<4>()?) as usize;
        let rest = self.0.get(4..)?;
        let record = rest.get(..length)?;
        self.0 = rest.get(length..)?;
        Some(record)
    }
}

/// What it takes to make rows of the data, in any thread.
pub(super) struct Shape<'a> {
    pub spec: &'a CopyStatement,
    pub fields: Arc<engine::Fields>,
    pub maker: Option<&'a engine::Maker>,
    pub set: Option<Charset>,
    /// As `now` in a value: when the transaction started.
    pub clock: types::Clock,
    /// What ends a line.
    pub end: u8,
    /// Whether the transaction may start later, so that `clock` is wrong.
    pub early: bool,
}

impl Shape<'_> {
    /// How many lines a record takes. The lines in quotes count. PostgreSQL
    /// learns from the first row how lines end, so it doesn't count those in
    /// it.
    fn lines(&self, raw: &[u8], first: bool) -> usize {
        if !self.spec.csv || first && self.end != b'\r' { return 1; }
        raw.iter().filter(|&&b| b == self.end).count().saturating_add(1)
    }

    /// The values of a record, if a thread without an engine can make them.
    fn given(&self, raw: &[u8]) -> Option<Given> {
        if self.spec.binary {
            if !self.fields.direct() { return None; }
            return received(self, raw, &|_, value| Ok(value)).ok();
        }
        if !self.fields.portable() { return None; }
        let text = types::utf8(raw).ok()?;
        if self.spec.csv && unterminated(self.spec, raw) { return None; }
        parsed(self, text).ok()
    }

    /// The rows of these records as the store wants them, and how many lines
    /// they take. `None` if something is wrong with one.
    pub fn ready(&self, maker: &engine::Maker, raw: &[u8], first: bool) -> Option<(engine::Ready, usize)> {
        let mut ready = maker.start();
        let mut lines = 0usize;
        for (n, raw) in Records(raw).enumerate() {
            lines = lines.saturating_add(self.lines(raw, first && n == 0));
            if !maker.add(&mut ready, self.given(raw)?) { return None; }
        }
        Some((ready, lines))
    }

    fn make(&self, mut piece: Piece) -> Made {
        if piece.first && self.spec.header != CopyHeader::No && !self.spec.binary {
            return Made { piece, ready: None, lines: 0, rows: Vec::new() };
        }
        if let Some(maker) = self.maker {
            let made = match piece.made.take().map(Arc::try_unwrap) {
                Some(Ok(made)) => Some((maker.finish(made.ready), made.lines)),
                Some(Err(kept)) => maker.finished(&kept.ready).map(|ready| (ready, kept.lines)),
                None => self.ready(maker, &piece.raw, piece.first).map(|(ready, lines)| (maker.finish(ready), lines)),
            };
            let (ready, lines) = made.map_or((None, 0), |(ready, lines)| (Some(ready), lines));
            return Made { piece, ready, lines, rows: Vec::new() };
        }
        let mut rows = Vec::new();
        for raw in Records(&piece.raw) { rows.push(self.given(raw)); }
        Made { piece, ready: None, lines: 0, rows }
    }
}

fn rows(batch: &mut Batch, spec: &CopyStatement, name: &str, target: &mut engine::CopyTarget,
        spool: &mut Spool, context: &mut Option<String>) -> Result<usize, Failure> {
    let records = spool.records;
    let end = if spool.crlf { b'\r' } else { b'\n' };
    let mut counts = Counts::default();
    let set = encoding::charset(&batch.settings);
    let engine = batch.acquire()?;
    // A row that ON_ERROR leaves out moves the bounds between pieces.
    let mut maker = if spec.ignore { None } else { engine.copy_maker(target)? };
    let spooled = spool.file.is_some();
    if let Some(maker) = maker.as_mut().filter(|_| spooled) {
        engine.copy_layer(target, maker, spool.pieces.iter().fold(0usize, |n, size| n.saturating_add(*size)))?;
    }
    let shape = Shape { spec, fields: target.fields.clone(), maker: maker.as_ref(), set, clock: engine.clock()?, end, early: false };
    if !spool.rows.as_ref().is_some_and(|rows| rows.fit(&shape)) { spool.rows = None; }
    // Rows of a private set may have to be written again.
    let keep = maker.as_ref().is_some_and(engine::Maker::copies);
    let crew = engine.copy_helpers(target, spool.pieces.len())?;
    if records == 0 && spec.header == CopyHeader::Match {
        *context = Some(format!("COPY {}, line 1: \"\"", name));
        names(spec, "", target)?;
    }
    let mut early = spool.rows.take();
    let source = spool.source();
    counts.source = source;
    let (mut n, mut at) = (0usize, 0usize);
    let result = engine::ahead(crew.size(), &mut || {
        let left = spool.pieces.get(n..).unwrap_or(&[]);
        if left.is_empty() { return Ok(None) }
        let made = early.as_mut().and_then(|rows| if keep { rows.at(n).cloned() } else { rows.take(n) });
        let (pieces, size) = match &made {
            Some(made) => (made.pieces, left.iter().take(made.pieces).fold(0usize, |n, size| n.saturating_add(*size))),
            // Large jobs become whole pages. They end where others begin.
            None if spooled && shape.maker.is_some() => copy_early::group(left, n),
            None => (1, left.first().copied().unwrap_or(0)),
        };
        let raw = if made.is_some() { Vec::new() } else { source.read(at, size)? };
        let piece = Piece { raw, at, size, made, first: n == 0 };
        n = n.saturating_add(pieces.max(1));
        at = at.saturating_add(size);
        Ok(Some((piece, size)))
    }, &|piece| shape.make(piece), &mut |made| write(batch, name, target, &shape, made, records, &mut counts, context));
    if result.is_err() {
        drop(counts);
        // The rows may have to be written again.
        spool.rows = early;
        return result.map(|()| 0);
    }
    store(batch, name, target, &shape, records, &mut counts, context)?;
    drop(crew);
    *context = None;
    let skipped = counts.skipped;
    if skipped != 0 {
        batch.acquire()?.copy_notice(format!("{} {} skipped due to data type incompatibility", skipped,
            if skipped == 1 { "row was" } else { "rows were" }), None)?;
    }
    if let Err(e) = batch.acquire()?.copy_finish(target) {
        *context = target.failed().map(|line| format!("COPY {}, line {}", name, line));
        return Err(e.into());
    }
    Ok(counts.written)
}

/// How far a COPY has come.
#[derive(Default)]
struct Counts<'a> {
    source: Source<'a>,
    /// Records and lines of the data that are done.
    records: usize,
    lines: usize,
    written: usize,
    skipped: usize,
    /// Rows that are ready to be written, and the pieces that they are from,
    /// each with its lines. They come after all that is counted here.
    ready: Option<engine::Ready>,
    pieces: Vec<(Piece, usize)>,
    /// How many bytes of the data they are.
    size: usize,
}

/// So many bytes of the data are written together once a COPY knows about how
/// much room its rows take. Then few pages are written before they are full,
/// and each leaf of an index that many keys go to is written once for them.
const TOGETHER: usize = 4 << 20;
const TYPICAL: usize = 1000;

/// Writes a piece, which comes after all others so far, or keeps it until
/// there are more.
fn write(batch: &mut Batch, name: &str, target: &mut engine::CopyTarget, shape: &Shape, made: Made,
         records: usize, counts: &mut Counts, context: &mut Option<String>) -> Response {
    let Made { piece, ready, lines, rows } = made;
    if let Some(ready) = ready {
        batch.check_cancel()?;
        let apart = match &mut counts.ready { Some(before) => before.append(ready), None => Some(ready) };
        if let Some(ready) = apart {
            store(batch, name, target, shape, records, counts, context)?;
            counts.ready = Some(ready);
        }
        counts.size = counts.size.saturating_add(piece.size);
        counts.pieces.push((piece, lines));
        let whole = counts.ready.as_ref().is_some_and(engine::Ready::whole);
        if !whole && counts.records >= TYPICAL && counts.size < TOGETHER { return Ok(()); }
        return store(batch, name, target, shape, records, counts, context);
    }
    store(batch, name, target, shape, records, counts, context)?;
    write_rows(batch, name, target, shape, (piece, rows), records, counts, context)
}

/// Writes the rows that are ready.
fn store(batch: &mut Batch, name: &str, target: &mut engine::CopyTarget, shape: &Shape,
         records: usize, counts: &mut Counts, context: &mut Option<String>) -> Response {
    let Some(ready) = counts.ready.take() else { return Ok(()); };
    let pieces = std::mem::take(&mut counts.pieces);
    counts.size = 0;
    batch.check_cancel()?;
    let count = ready.count();
    let done = counts.records.saturating_add(count);
    let lines = pieces.iter().fold(counts.lines, |n, (_, lines)| n.saturating_add(*lines));
    *context = None;
    match batch.acquired()?.copy_ready(target, ready, (done, records)) {
        Ok(true) => {
            counts.records = done;
            counts.lines = lines;
            counts.written = counts.written.saturating_add(count);
        }
        Ok(false) => for (piece, _) in pieces {
            write_rows(batch, name, target, shape, (piece, Vec::new()), records, counts, context)?;
        }
        Err(e) => {
            *context = Some(format!("COPY {}, line {}", name, lines));
            return Err(e.into());
        }
    }
    Ok(())
}

/// Writes the rows of a piece one by one, with their values as far as a thread
/// has made them.
fn write_rows(batch: &mut Batch, name: &str, target: &mut engine::CopyTarget, shape: &Shape, (mut piece, rows): (Piece, Vec<Option<Given>>),
         records: usize, counts: &mut Counts, context: &mut Option<String>) -> Response {
    let mut rows = rows.into_iter();
    if piece.raw.is_empty() { piece.raw = counts.source.read(piece.at, piece.size)?; }
    for raw in Records(&piece.raw) {
        if let Err(e) = batch.check_cancel() {
            if shape.spec.binary && counts.lines != 0 { *context = Some(format!("COPY {}, line {}", name, counts.lines)); }
            return Err(e.into());
        }
        let first = counts.records == 0;
        counts.lines = counts.lines.saturating_add(shape.lines(raw, first));
        counts.records = counts.records.saturating_add(1);
        target.place = (counts.lines, if shape.spec.binary { 0 } else { raw.len() });
        target.count = (counts.records, records);
        match row(batch, shape, name, target, (first, counts.lines), raw, rows.next().flatten(), context)? {
            Row::Written => counts.written = counts.written.saturating_add(1),
            Row::Skipped => counts.skipped = counts.skipped.saturating_add(1),
            Row::Dropped => {}
        }
    }
    Ok(())
}

/// What became of one record.
enum Row {
    Written,
    /// The header, or a row that WHERE or a trigger dropped.
    Dropped,
    /// Left out by ON_ERROR ignore.
    Skipped,
}

impl Row {
    fn of(written: bool) -> Row { if written { Row::Written } else { Row::Dropped } }
}

/// Whether ON_ERROR ignore covers an error in a value: the type refuses it,
/// or a domain's constraint does.
fn soft(e: &SqlError, checked: bool) -> bool {
    matches!(e.code, "23502" | "23514") || !checked && matches!(e.code.get(..2), Some("22" | "42"))
}

/// Reports the value that ON_ERROR ignore skips a row for.
fn skip(batch: &mut Batch, spec: &CopyStatement, name: &str, line: usize, column: &str, value: Option<&str>) -> Result<Row, Failure> {
    if spec.verbose {
        let value = value.map_or_else(|| String::from("null input"), |v| format!("\"{}\"", shown(v)));
        batch.acquire()?.copy_notice(format!("skipping row due to data type incompatibility at line {} for column \"{}\": {}", line, column, value),
            Some(format!("COPY {}", name)))?;
    }
    Ok(Row::Skipped)
}

/// Checks a header against the names of the columns.
fn names(spec: &CopyStatement, raw: &str, target: &engine::CopyTarget) -> Response {
    let given = fields(spec, raw, usize::MAX)?;
    let width = target.fields.columns.len();
    if given.len() != width {
        return Err(bad(&format!("wrong number of fields in header line: got {}, expected {}", given.len(), width)).into());
    }
    for (i, (got, (column, _))) in given.iter().zip(&target.fields.columns).enumerate() {
        let got = match got {
            Field::Value(v) if **v == **column => continue,
            Field::Value(v) => format!("\"{}\"", v),
            Field::Null => format!("null value (\"{}\")", spec.null),
            Field::Default => format!("\"{}\"", spec.default.as_deref().unwrap_or("")),
        };
        return Err(bad(&format!("column name mismatch in header line field {}: got {}, expected \"{}\"", i.saturating_add(1), got, column)).into());
    }
    Ok(())
}

/// Whether a record is the first, and its line.
type Place = (bool, usize);

/// Parse and write one record, whose values are `given` if a thread could
/// make them. An error without a context of its own gets the line's text.
fn row(batch: &mut Batch, shape: &Shape, name: &str, target: &mut engine::CopyTarget,
       place: Place, raw: &[u8], given: Option<Given>, context: &mut Option<String>) -> Result<Row, Failure> {
    *context = None;
    if shape.spec.binary { return binary(batch, shape, name, target, place.1, raw, given, context); }
    let text = types::utf8(raw)?;
    let result = record(batch, shape, name, target, place, text, given, context);
    if result.is_err() && context.is_none() {
        *context = Some(format!("COPY {}, line {}: \"{}\"", name, place.1, shown(text)));
    }
    result
}

fn binary(batch: &mut Batch, shape: &Shape, name: &str, target: &mut engine::CopyTarget,
       line: usize, raw: &[u8], given: Option<Given>, context: &mut Option<String>) -> Result<Row, Failure> {
    let place = |field: Option<usize>| match field.and_then(|i| shape.fields.columns.get(i)) {
        Some((column, _)) => format!("COPY {}, line {}, column {}", name, line, column),
        None => format!("COPY {}, line {}", name, line),
    };
    let engine = batch.acquired()?;
    let row = match given {
        Some(row) => row,
        None => match received(shape, raw, &|oid, value| engine.client_value(oid, &value)) {
            Ok(row) => row,
            Err((e, field)) => {
                *context = Some(place(Some(field)));
                return Err(e);
            }
        },
    };
    match engine.copy_row(target, row) {
        Err(e) => {
            *context = Some(match (target.invalid_field, target.failed()) {
                (None, Some(line)) => format!("COPY {}, line {}", name, line),
                (field, _) => place(field),
            });
            Err(e.into())
        }
        Ok(written) => Ok(Row::of(written)),
    }
}

/// What is wrong with a record, and the field and the text of the value that
/// its type refuses, if it is that.
struct Wrong {
    error: Failure,
    value: Option<(usize, String)>,
}

impl From<Failure> for Wrong {
    fn from(error: Failure) -> Wrong { Wrong { error, value: None } }
}

/// The text of a field's value, or `None` for NULL.
fn text<'a>(shape: &'a Shape, i: usize, field: Field<'a>) -> Option<Cow<'a, str>> {
    let null = &shape.spec.null;
    match field {
        Field::Null if shape.fields.force_not_null.get(i) == Some(&true) => Some(Cow::Borrowed(null.as_str())),
        Field::Null | Field::Default => None,
        Field::Value(v) if *v == **null && shape.fields.force_null.get(i) == Some(&true) => None,
        Field::Value(v) => Some(v),
    }
}

/// The values of a record of text or CSV.
fn parsed(shape: &Shape, raw: &str) -> Result<Given, Wrong> {
    let columns = &shape.fields.columns;
    let values = fields(shape.spec, raw, columns.len())?;
    // The fields before a missing one are read first.
    let missing = columns.get(values.len());
    // PostgreSQL looks for the marker while it splits the line, so this error
    // comes before one of any value, which ON_ERROR might pass over.
    for (i, field) in values.iter().enumerate() {
        if matches!(field, Field::Default) && !shape.fields.defaulted(i) {
            return Err(Failure::from(bad("unexpected default marker in COPY data")
                .with_detail(format!("Column \"{}\" has no default value.", columns.get(i).map_or("", |c| c.0.as_str())))).into());
        }
    }
    let mut row = Vec::with_capacity(values.len());
    for (i, ((_, ty), field)) in columns.iter().zip(values).enumerate() {
        if matches!(field, Field::Default) {
            row.push(None);
            continue;
        }
        row.push(Some(match text(shape, i, field) {
            None => Value::Null,
            Some(value) if shape.fields.unparsed(i) => Value::Text(value.into_owned()),
            Some(value) if shape.early && !copy_early::timeless(*ty, &value) => return Err(Failure::from(bad("")).into()),
            Some(value) => match engine::memory::reading(*ty, &value)
                .and_then(|_room| types::parse_in(*ty, &value, shape.clock)).and_then(|v| shape.fields.fit(i, v)) {
                Ok(v) => v,
                Err(e) => return Err(Wrong { error: e.into(), value: Some((i, value.into_owned())) }),
            },
        }));
    }
    match missing {
        Some((column, _)) => Err(Failure::from(bad(&format!("missing data for column \"{}\"", column))).into()),
        None => Ok(row),
    }
}

fn record(batch: &mut Batch, shape: &Shape, name: &str, target: &mut engine::CopyTarget,
       place: Place, raw: &str, given: Option<Given>, context: &mut Option<String>) -> Result<Row, Failure> {
    let (first, number) = place;
    let spec = shape.spec;
    let columns = &shape.fields.columns;
    let prefix = || format!("COPY {}, line {}", name, number);
    let row = match given {
        Some(row) => row,
        None => {
            // Nobody splits a header that isn't compared.
            if first && spec.header == CopyHeader::Yes { return Ok(Row::Dropped); }
            // An unfinished quoted field runs to the end of the data.
            if spec.csv && unterminated(spec, raw.as_bytes()) { return Err(bad("unterminated CSV quoted field").into()); }
            if first && spec.header == CopyHeader::Match {
                names(spec, raw, target)?;
                return Ok(Row::Dropped);
            }
            match parsed(shape, raw) {
                Ok(row) => row,
                Err(wrong) => {
                    let Some((i, value)) = wrong.value else {
                        // PostgreSQL finds this before it has the whole line.
                        if matches!(&wrong.error, Failure::Sql(e) if e.message == CORRUPT) { *context = Some(prefix()); }
                        return Err(wrong.error);
                    };
                    let column = columns.get(i).map_or("", |c| c.0.as_str());
                    if spec.ignore && matches!(&wrong.error, Failure::Sql(e) if soft(e, false)) {
                        return skip(batch, spec, name, number, column, Some(&value));
                    }
                    *context = Some(format!("{}, column {}: \"{}\"", prefix(), column, shown(&value)));
                    return Err(wrong.error);
                }
            }
        }
    };
    // PostgreSQL reports only the line number during index insertion.
    let written = match batch.acquired()?.copy_row(target, row) {
        Err(e) => {
            if let Some(i) = target.invalid_field {
                if let Some((column,_)) = columns.get(i) {
                    let value = fields(spec, raw, columns.len()).ok().and_then(|all| all.into_iter().nth(i)).and_then(|f| text(shape, i, f));
                    let value = value.as_deref();
                    if spec.ignore && soft(&e, !shape.fields.unparsed(i)) {
                        let skipped = skip(batch, spec, name, number, column, value);
                        target.invalid_field = None;
                        return skipped;
                    }
                    let value = value.map_or_else(|| "null input".to_string(), |s| format!("\"{}\"",shown(s)));
                    *context = Some(format!("{}, column {}: {}",prefix(),column,value));
                }
            }
            if let Some(line) = target.failed() {
                *context = Some(format!("COPY {}, line {}", name, line));
            } else if e.code == "23505" && target.bare {
                *context = Some(prefix());
            }
            return Err(e.into());
        }
        Ok(written) => written,
    };
    Ok(Row::of(written))
}

/// The values of a row in the binary format, or an error with the field that
/// it comes from. `client` turns what a client can send into what the engine
/// keeps.
fn received(shape: &Shape, raw: &[u8], client: &dyn Fn(u32, Value) -> Result<Value, SqlError>) -> Result<Given, (Failure, usize)> {
    let mut row = Vec::with_capacity(shape.fields.columns.len());
    let mut rest = raw;
    for i in 0..shape.fields.columns.len() {
        let (value, after) = match field(rest) {
            Ok(Some(found)) => found,
            Ok(None) => return Err((bad("unexpected EOF in COPY data").into(), i)),
            Err(e) => return Err((e.into(), i)),
        };
        rest = after;
        row.push(Some(match value {
            None => Value::Null,
            Some(bytes) => sent(shape, i, bytes, client).map_err(|e| (e, i))?,
        }));
    }
    Ok(row)
}

/// The value of one field in the binary format.
fn sent(shape: &Shape, i: usize, bytes: &[u8], client: &dyn Fn(u32, Value) -> Result<Value, SqlError>) -> Result<Value, Failure> {
    let oid = shape.fields.wire(i);
    let value = match (shape.set, oid) {
        (Some(set), _) => protocol::parameter(oid, &encoding::parameter(set, oid, 1, bytes)?, 1, shape.clock)?,
        // These have no other form than the bytes.
        (None, 20) => match <[u8; 8]>::try_from(bytes) {
            Ok(n) => Value::Int8(i64::from_be_bytes(n)),
            Err(_) => protocol::parameter(oid, bytes, 1, shape.clock)?,
        },
        (None, 23) => match <[u8; 4]>::try_from(bytes) {
            Ok(n) => Value::Int4(i32::from_be_bytes(n)),
            Err(_) => protocol::parameter(oid, bytes, 1, shape.clock)?,
        },
        (None, _) => protocol::parameter(oid, bytes, 1, shape.clock)?,
    };
    Ok(shape.fields.fit(i, client(oid, value)?)?)
}

/// Whether a CSV record ends inside quotes.
fn unterminated(s: &CopyStatement, raw: &[u8]) -> bool {
    let (mut quoted,mut escaped) = (false,false);
    for &b in raw {
        if escaped { escaped = false; }
        else if b == s.quote { quoted = !quoted; }
        else if quoted && b == s.escape { escaped = true; }
    }
    quoted
}

fn bad(message: &str) -> SqlError { SqlError::new("22P04", String::from(message)) }

/// A field of the text formats.
enum Field<'a> {
    Null,
    Default,
    Value(Cow<'a, str>),
}

/// The markers of null and default are compared before de-escaping. CSV
/// quotes always distinguish literal data from a marker.
fn fields<'a>(s: &CopyStatement, text: &'a str, width: usize) -> Result<Vec<Field<'a>>, Failure> {
    let raw = text.as_bytes();
    let mut result = Vec::with_capacity(width.min(raw.len()).min(1600));
    if width == 0 && raw.is_empty() { return Ok(result); }
    let special = if s.csv { s.quote } else { b'\\' };
    let mut pos = 0usize;
    loop {
        if result.len() >= width { return Err(bad("extra data after last expected column").into()); }
        let start = pos;
        // Most fields have nothing to unescape.
        let plain = raw.get(start..).unwrap_or_default();
        let length = before(plain, [s.delimiter, special]);
        if plain.get(length) != Some(&special) {
            let field = plain.get(..length).unwrap_or_default();
            result.push(if field == s.null.as_bytes() {
                Field::Null
            } else if s.default.as_ref().is_some_and(|d| field == d.as_bytes()) {
                Field::Default
            } else {
                // It ends at ASCII characters, so it is whole.
                let end = start.saturating_add(length);
                Field::Value(Cow::Borrowed(text.get(start..end).ok_or_else(|| bad("invalid field"))?))
            });
            pos = start.saturating_add(length);
            if pos >= raw.len() { break; }
            pos = pos.saturating_add(1);
            continue;
        }
        let mut bytes = Vec::new();
        let mut quoted = false;
        let mut literal = false;
        while let Some(&b) = raw.get(pos) {
            if !quoted && b == s.delimiter { break; }
            pos = pos.saturating_add(1);
            if s.csv {
                let next = raw.get(pos).copied();
                if quoted && b == s.escape && (next == Some(s.escape) || next == Some(s.quote)) {
                    if let Some(ch) = next { bytes.push(ch); }
                    pos = pos.saturating_add(1);
                } else if b == s.quote {
                    literal = true;
                    quoted = !quoted;
                } else {
                    bytes.push(b);
                }
            } else if b == b'\\' {
                bytes.push(unescape(raw, &mut pos)?);
            } else {
                bytes.push(b);
            }
        }
        if quoted { return Err(bad("unterminated CSV quoted field").into()); }
        if !literal && raw.get(start..pos) == Some(s.null.as_bytes()) {
            result.push(Field::Null);
        } else if !literal && s.default.as_ref().is_some_and(|d| raw.get(start..pos) == Some(d.as_bytes())) {
            result.push(Field::Default);
        } else {
            result.push(Field::Value(Cow::Owned(wire::binary::text(&bytes)?)));
        }
        if pos >= raw.len() { break; }
        pos = pos.saturating_add(1);
    }
    Ok(result)
}

const CORRUPT: &str = "end-of-copy marker corrupt";

fn unescape(raw: &[u8], pos: &mut usize) -> Result<u8, SqlError> {
    let b = *raw.get(*pos).ok_or_else(|| bad(CORRUPT))?;
    *pos = pos.saturating_add(1);
    Ok(match b {
        b'b' => 8, b'f' => 12, b'n' => 10, b'r' => 13, b't' => 9, b'v' => 11,
        b'.' => return Err(bad(CORRUPT)),
        b'x' | b'0'..=b'7' => {
            let base = if b == b'x' { 16 } else { 8 };
            let mut value = if b == b'x' { 0u8 } else { b - b'0' };
            let mut found = false;
            for _ in 0..2 {
                match raw.get(*pos).and_then(|c| (*c as char).to_digit(base)) {
                    Some(digit) => {
                        value = value.wrapping_mul(base as u8).wrapping_add(digit as u8);
                        *pos = pos.saturating_add(1);
                        found = true;
                    }
                    None => break,
                }
            }
            if b == b'x' && !found { b } else { value }
        }
        _ => b,
    })
}

fn encode(s: &CopyStatement, out: &mut Vec<u8>, value: &str, force: bool, single: bool) {
    let bytes = value.as_bytes();
    // Most values have nothing to escape. Without a way out of the loop the
    // compiler tests many bytes at once.
    if s.csv {
        let special = bytes.iter().fold(false, |any, &b| any | (b == s.delimiter) | (b == s.quote) | (b == b'\n') | (b == b'\r'));
        if !(special || force || value == s.null || (single && value == "\\.")) {
            out.extend_from_slice(bytes);
            return;
        }
        out.push(s.quote);
        for &b in bytes {
            if b == s.quote || b == s.escape { out.push(s.escape); }
            out.push(b);
        }
        out.push(s.quote);
        return;
    }
    if !bytes.iter().fold(false, |any, &b| any | ((b >= 8) & (b <= 13)) | (b == s.delimiter) | (b == b'\\')) {
        out.extend_from_slice(bytes);
        return;
    }
    for &b in bytes {
        let escaped = match b {
            8 => b'b', 12 => b'f', 10 => b'n', 13 => b'r', 9 => b't', 11 => b'v',
            _ if b == s.delimiter || b == b'\\' => b,
            _ => { out.push(b); continue; }
        };
        out.push(b'\\');
        out.push(escaped);
    }
}

/// A whole number in decimal, put at the end of `digits`.
fn decimal(n: i64, digits: &mut [u8; 20]) -> &str {
    let mut left = n.unsigned_abs();
    let mut used = 0usize;
    for d in digits.iter_mut().rev() {
        if left == 0 && used != 0 {
            if n < 0 {
                *d = b'-';
                used = used.saturating_add(1);
            }
            break;
        }
        *d = b'0'.saturating_add((left % 10) as u8);
        left /= 10;
        used = used.saturating_add(1);
    }
    digits.get(digits.len().saturating_sub(used)..).and_then(|d| std::str::from_utf8(d).ok()).unwrap_or("0")
}

/// How COPY TO writes the rows of a table.
struct Writer<'a> {
    spec: &'a CopyStatement,
    rows: &'a engine::CopyRows,
    /// Which columns FORCE_QUOTE names.
    force: Vec<bool>,
    set: Option<Charset>,
    /// Whether each row goes into a message of its own.
    framed: bool,
}

/// The data of one part of a table.
struct Written {
    data: Vec<u8>,
    /// Where the second row begins.
    first: usize,
    rows: usize,
    /// What went wrong after those rows.
    result: Result<(), SqlError>,
}

impl Writer<'_> {
    fn part(&self, n: usize) -> Written {
        let mut data = Vec::new();
        let mut line = Vec::new();
        let (mut first, mut rows) = (0usize, 0usize);
        let result = self.rows.read(n, &mut |row| {
            line.clear();
            if self.spec.binary { self.binary(&mut line, row)?; } else { self.text(&mut line, row)?; }
            if self.framed { wire::put_copy_data(&mut data, &line); } else { data.extend_from_slice(&line); }
            if rows == 0 { first = data.len(); }
            rows = rows.saturating_add(1);
            Ok(())
        });
        Written { data, first, rows, result }
    }

    fn text(&self, line: &mut Vec<u8>, row: &[Value]) -> Result<(), SqlError> {
        let single = self.force.len() == 1;
        let mut digits = [0; 20];
        for (i, (value, &forced)) in self.rows.fields(row).zip(&self.force).enumerate() {
            if i != 0 { line.push(self.spec.delimiter); }
            match value {
                Value::Null => line.extend_from_slice(self.spec.null.as_bytes()),
                Value::Int2(v) => encode(self.spec, line, decimal(i64::from(*v), &mut digits), forced, single),
                Value::Int4(v) => encode(self.spec, line, decimal(i64::from(*v), &mut digits), forced, single),
                Value::Int8(v) => encode(self.spec, line, decimal(*v, &mut digits), forced, single),
                Value::Text(s) | Value::Bpchar(s) => encode(self.spec, line, s, forced, single),
                v => match self.rows.format(v) {
                    Some(s) => encode(self.spec, line, &s, forced, single),
                    None => line.extend_from_slice(self.spec.null.as_bytes()),
                },
            }
        }
        line.push(b'\n');
        if let Some(set) = self.set { *line = encoding::encode(set, line)?; }
        Ok(())
    }

    fn binary(&self, line: &mut Vec<u8>, row: &[Value]) -> Result<(), SqlError> {
        line.extend_from_slice(&i16::try_from(self.rows.columns.len()).unwrap_or(i16::MAX).to_be_bytes());
        for (value, c) in self.rows.fields(row).zip(&self.rows.columns) {
            match (c.type_oid, value) {
                (_, Value::Null) => line.extend_from_slice(&(-1i32).to_be_bytes()),
                (23, Value::Int4(v)) => {
                    line.extend_from_slice(&4i32.to_be_bytes());
                    line.extend_from_slice(&v.to_be_bytes());
                }
                (20, Value::Int8(v)) => {
                    line.extend_from_slice(&8i32.to_be_bytes());
                    line.extend_from_slice(&v.to_be_bytes());
                }
                (25 | 1042 | 1043, Value::Text(s) | Value::Bpchar(s)) => self.sent(line, c, s.as_bytes())?,
                (oid, v) if types::Type::extended(oid).is_some() => self.sent(line, c, &types::send(v)?)?,
                (oid, v) => {
                    let bytes = wire::binary::send(oid, &self.rows.format(v).unwrap_or_default()).map_err(|e| SqlError::new(e.code, e.message))?;
                    self.sent(line, c, &bytes)?;
                }
            }
        }
        Ok(())
    }

    fn sent(&self, line: &mut Vec<u8>, c: &engine::Column, bytes: &[u8]) -> Result<(), SqlError> {
        let converted;
        let bytes = match self.set {
            Some(set) => {
                converted = encoding::value(set, c.type_oid, c.type_size, 1, bytes)?;
                converted.as_slice()
            }
            None => bytes,
        };
        line.extend_from_slice(&i32::try_from(bytes.len()).unwrap_or(i32::MAX).to_be_bytes());
        line.extend_from_slice(bytes);
        Ok(())
    }
}

/// The names of the columns, if the data begins with them.
fn title(s: &CopyStatement, columns: &[engine::Column], set: Option<Charset>) -> Result<Option<Vec<u8>>, SqlError> {
    if s.binary || s.header == CopyHeader::No { return Ok(None); }
    let mut line = Vec::new();
    for (i, c) in columns.iter().enumerate() {
        if i != 0 { line.push(s.delimiter); }
        encode(s, &mut line, &c.name, false, columns.len() == 1);
    }
    line.push(b'\n');
    if let Some(set) = set { line = encoding::encode(set, &line)?; }
    Ok(Some(line))
}

/// Sends the rows of a table while they are read, which is what `output`
/// does with those of a query. The next parts are read and written by other
/// threads, if there are any.
pub(super) fn send_table(stream: &mut TcpStream, out: &mut Vec<u8>, batch: &mut Batch, s: &CopyStatement, set: Option<Charset>, rows: &engine::CopyRows)
    -> Result<usize, Failure> {
    let (force, crew) = {
        let engine = batch.acquire()?;
        (engine.copy_quoted(s, &rows.columns)?, engine.copy_senders(rows))
    };
    let mut sink = Sink::open(stream, out, s, rows.columns.len())?;
    if let Some(line) = title(s, &rows.columns, set)? { sink.put(&line)?; }
    // The first row, or the end if there is none, shares a message with this.
    let mut head = if s.binary { [SIGNATURE, &[0; 8]].concat() } else { Vec::new() };
    let writer = Writer { spec: s, rows, force, set, framed: !matches!(s.end, sql::CopyEnd::File(_)) };
    let mut left = 0..rows.parts();
    let mut count = 0usize;
    engine::ahead(crew.size(), &mut || Ok(left.next().map(|n| (n, PART))), &|n| writer.part(n), &mut |part: Written| -> Response {
        batch.check_cancel()?;
        let mut data = part.data.as_slice();
        if part.rows != 0 && !head.is_empty() {
            let (row, others) = data.split_at_checked(part.first).unwrap_or((data, &[]));
            head.extend_from_slice(row.get(if writer.framed { FRAME } else { 0 }..).unwrap_or_default());
            sink.put(&head)?;
            head.clear();
            data = others;
        }
        sink.put_all(data)?;
        count = count.saturating_add(part.rows);
        Ok(part.result?)
    })?;
    drop(crew);
    batch.acquire()?.copy_sent(rows, count);
    if s.binary {
        head.extend_from_slice(&(-1i16).to_be_bytes());
        sink.put(&head)?;
    }
    sink.close()?;
    Ok(count)
}

pub(super) fn output(stream: &mut TcpStream, out: &mut Vec<u8>, batch: &mut Batch, s: &CopyStatement, set: Option<Charset>, result: &engine::QueryResult)
    -> Result<usize, Failure> {
    let columns = result.columns.as_deref().unwrap_or_default();
    let force = batch.acquire()?.copy_quoted(s, columns)?;
    let mut sink = Sink::open(stream, out, s, columns.len())?;
    let mut line = Vec::new();
    if s.binary {
        line.extend_from_slice(SIGNATURE);
        line.extend_from_slice(&[0; 8]);
        for (index, row) in result.rows.iter().enumerate() {
            batch.check_cancel()?;
            line.extend_from_slice(&i16::try_from(row.len()).unwrap_or(i16::MAX).to_be_bytes());
            for (i, (value, c)) in row.iter().zip(columns).enumerate() {
                let Some(text) = value else {
                    line.extend_from_slice(&(-1i32).to_be_bytes());
                    continue;
                };
                let mut bytes = protocol::binary_field(result, index, i, c.type_oid, text)?;
                if let Some(set) = set { bytes = encoding::value(set, c.type_oid, c.type_size, 1, &bytes)?; }
                line.extend_from_slice(&i32::try_from(bytes.len()).unwrap_or(i32::MAX).to_be_bytes());
                line.extend_from_slice(&bytes);
            }
            sink.put(&line)?;
            line.clear();
        }
        line.extend_from_slice(&(-1i16).to_be_bytes());
        sink.put(&line)?;
        sink.close()?;
        return Ok(result.rows.len());
    }
    if let Some(line) = title(s, columns, set)? { sink.put(&line)?; }
    for row in &result.rows {
        batch.check_cancel()?;
        line.clear();
        for (i,(field,&forced)) in row.iter().zip(&force).enumerate() {
            if i != 0 { line.push(s.delimiter); }
            match field {
                None => line.extend_from_slice(s.null.as_bytes()),
                Some(value) => encode(s, &mut line, value, forced, columns.len() == 1),
            }
        }
        line.push(b'\n');
        if let Some(set) = set {
            sink.put(&encoding::encode(set, &line)?)?;
        } else {
            sink.put(&line)?;
        }
    }
    sink.close()?;
    Ok(result.rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_header_as_far_as_it_came() {
        let whole = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\x03";
        assert!(header(whole).is_ok_and(|n| n == Some(3)));
        assert!(header(whole.get(..18).unwrap_or(&[])).is_ok_and(|n| n.is_none()));
        assert!(header(b"PGCOPY\n\xff\n\n\0").is_err());
        assert!(header(b"PGCOPY\n\xff\r\n\0\0\x01\0\0").is_err());
    }

    #[test]
    fn finds_the_first_stop() {
        for at in 0..40usize {
            for len in at..40 {
                let mut data = vec![b'x'; len];
                // A byte that only differs in its low bit must not count.
                if let Some(b) = data.get_mut(at) { *b = b'\n'; }
                if let Some(b) = data.get_mut(at.saturating_add(1)) { *b = b'\n' ^ 1; }
                if let Some(b) = data.get_mut(at.saturating_add(3)) { *b = b'\t'; }
                assert!(before(&data, [b'\t', b'\n']) == at.min(len));
                assert!(before(&data, [b'\r']) == len);
            }
        }
    }

    #[test]
    fn splits_fields() {
        assert!(field(b"\0\0\0\x02abc").is_ok_and(|f| f == Some((Some(b"ab".as_slice()), b"c".as_slice()))));
        assert!(field(b"\xff\xff\xff\xffc").is_ok_and(|f| f == Some((None, b"c".as_slice()))));
        assert!(field(b"\0\0\0\x02a").is_ok_and(|f| f.is_none()));
        assert!(field(b"\xff\xff\xff\xfe").is_err());
    }
}
