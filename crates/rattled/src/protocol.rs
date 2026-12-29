//! Each connection owns its statements, portals and store batch. Only
//! materialized values and metadata survive suspension, never a heap pin.
use crate::{analyzing, checkpointer};
use crate::batch::vacuuming;
use crate::encoding;
use crate::repeated::{self, Form, Known, Repeated};
use super::*;
use engine::{Column, Description, QueryResult};
use sql::Statement;
use types::Value;
use wire::Frontend;
use crate::lookout::{Lookout, Woken};
use std::time::{Duration, Instant};

/// An idle session gives back the memory that it only keeps for the next
/// statement once its client has been silent for this long.
fn quiet_time() -> Duration { Duration::from_secs(5) }
/// How long a write of notifications may make no progress before the client
/// counts as not reading.
const DELIVERY_SECONDS: u64 = 30;
mod cursor;
mod fastpath;
mod keyed;
mod procedures;
mod rounds;
pub(crate) use rounds::{Rounds, Sharing};

pub(super) enum Failure {
    Sql(SqlError),
    Connection(io::Error),
    End,
}

impl From<SqlError> for Failure {
    fn from(error: SqlError) -> Failure { Failure::Sql(error) }
}
impl From<wire::WireError> for Failure {
    fn from(error: wire::WireError) -> Failure { Failure::Sql(SqlError::new(error.code, error.message)) }
}
impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Failure { Failure::Connection(error) }
}

pub(super) type Response = Result<(), Failure>;

/// The messages that a client may send after its login.
const TAGS: &[u8] = b"QXSHBPDECdcfF";

/// The first message in `bytes`, if it's a valid one that is all there.
fn whole(bytes: &[u8]) -> Option<(u8, &[u8])> {
    let header: [u8; 5] = bytes.get(..5)?.try_into().ok()?;
    let (tag, length) = wire::message_header(header).ok()?;
    if !TAGS.contains(&tag) { return None; }
    Some((tag, bytes.get(5..length.checked_add(5)?)?))
}

/// Validate lengths before allocating. Grow only as bytes arrive.
pub(super) fn frame(stream: &mut TcpStream) -> Result<(u8, Vec<u8>), Failure> {
    taken(stream, |tag, body| (tag, body.to_vec()))?.map_or_else(|| pieced(stream), Ok)
}

/// What `f` makes of the next message, if all of it has arrived. It nearly
/// always has, with one read.
fn taken<R>(stream: &mut TcpStream, f: impl FnOnce(u8, &[u8]) -> R) -> Result<Option<R>, Failure> {
    let arrived = match stream.arrived() {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::Interrupted => &[],
        Err(e) => return Err(e.into()),
    };
    let Some((tag, body)) = whole(arrived) else { return Ok(None); };
    let length = body.len().saturating_add(5);
    let made = f(tag, body);
    stream.consume(length);
    Ok(Some(made))
}

/// The next message with its body, however it arrives.
fn pieced(stream: &mut TcpStream) -> Result<(u8, Vec<u8>), Failure> {
    let mut header = [0u8; 5];
    stream.read_exact(&mut header)?;
    let (tag, length) = match wire::message_header(header) {
        Ok(frame) => frame,
        Err(e) => {
            fatal(stream, e.code, &e.message)?;
            return Err(Failure::End);
        }
    };
    if !TAGS.contains(&tag) {
        fatal(stream, "08P01", &format!("invalid frontend message type {}", tag))?;
        return Err(Failure::End);
    }
    let mut body = Vec::new();
    if stream.take(length as u64).read_to_end(&mut body)? != length { return Err(Failure::End); }
    Ok((tag, body))
}

fn error_notices(out:&mut Vec<u8>,db:&engine::Engine,text:&str) {
    for n in db.error_notices() {
        if db.settings().hears(n.severity) { wire::diagnostic(out,b'N',&diagnostic(n.severity,&n.error,text),n.error.context.as_deref()); }
    }
}

/// The grammar retains the READ ONLY flag but erases the isolation
/// clause. Use its own lexer for the command options and boundaries so
/// strings, quoted identifiers and comments cannot set a transaction mode.
fn sources(text: &str, count: usize) -> Result<Vec<String>, SqlError> {
    if count <= 1 { return Ok(vec![text.to_string()]); }
    let mut start = None;
    let mut out = Vec::new();
    for token in sql::lexer::tokenize(text)? {
        match token.kind {
            sql::lexer::TokenKind::Semicolon | sql::lexer::TokenKind::Eof => {
                if let Some(i) = start.take() {
                    out.push(text.get(i..token.start).unwrap_or_default().to_string());
                }
            }
            _ if start.is_none() => start = Some(token.start),
            _ => {}
        }
    }
    Ok(out)
}

fn words(text: &str) -> Result<Vec<String>,SqlError> {
    Ok(sql::lexer::tokenize(text)?.into_iter().filter_map(|t| match t.kind {
        sql::lexer::TokenKind::Word { text, quoted: false } => Some(text),
        sql::lexer::TokenKind::Eof | sql::lexer::TokenKind::Semicolon => None,
        _ => Some(String::new()),
    }).collect())
}

/// The length of `begin deferrable`, the shortest text that sets a level or
/// deferral. Nearly every BEGIN is shorter.
const SHORTEST: usize = 16;

fn isolation(stmt: &Statement, text: &str) -> Result<Option<&'static str>,SqlError> {
    if text.len() < SHORTEST || !matches!(stmt,Statement::Start(_) | Statement::Begin | Statement::BeginReadOnly |
        Statement::BeginReadWrite) { return Ok(None); }
    let terms = words(text)?;
    for (i,t) in terms.iter().enumerate() {
        let at = |n:usize| terms.get(i.saturating_add(n)).map_or("",String::as_str);
        if t == "isolation" && at(1) == "level" {
            return Ok(match (at(2),at(3)) {
                ("read","committed") => Some("read committed"),
                ("read","uncommitted") => Some("read uncommitted"),
                ("repeatable","read") => Some("repeatable read"),
                ("serializable",_) => Some("serializable"),
                _ => None,
            });
        }
    }
    Ok(None)
}

/// The `SET TRANSACTION` that a `BEGIN` with modes stands for inside a
/// transaction: PostgreSQL warns that one is open, and still sets the modes.
fn modes(stmt: &Statement, text: &str) -> Result<Option<Statement>,SqlError> {
    if !matches!(stmt,Statement::Start(_) | Statement::Begin | Statement::BeginReadOnly |
        Statement::BeginReadWrite) { return Ok(None); }
    let mut terms = words(text)?;
    terms.retain(|t| !t.is_empty());
    let opening = if matches!(terms.get(1).map(String::as_str),Some("work" | "transaction")) { 2 } else { 1 };
    let rest: Vec<String> = terms.into_iter().skip(opening).collect();
    if rest.is_empty() { return Ok(None); }
    Ok(sql::parse(&format!("set transaction {}",rest.join(" ")))?.pop())
}

/// Whether `BEGIN` or `START TRANSACTION` says `DEFERRABLE`.
fn deferrable(stmt: &Statement, text: &str) -> Result<bool,SqlError> {
    if text.len() < SHORTEST || !matches!(stmt,Statement::Start(_) | Statement::Begin | Statement::BeginReadOnly |
        Statement::BeginReadWrite) { return Ok(false); }
    let terms = words(text)?;
    Ok(terms.iter().enumerate().any(|(i,t)| t == "deferrable"
        && i.checked_sub(1).and_then(|p| terms.get(p)).map_or(true,|p| p != "not")))
}

/// Like PostgreSQL, which rejects a cross-database name only when it
/// reaches that statement, a simple Query runs the statements before
/// it and then fails. Returns those statements, their texts and the error.
fn leading(text: &str, database: &str, error: SqlError) -> Result<(Vec<Statement>, Vec<String>, SqlError), SqlError> {
    if !(error.code == "0A000" && error.message.starts_with("cross-database references")) { return Err(error); }
    let mut out = Vec::new();
    let mut texts = Vec::new();
    for src in sources(text, 2)? {
        let Ok(mut parsed) = sql::parse_in(&src, Some(database)) else { return Ok((out, texts, error)); };
        if parsed.len() != 1 { return Err(error); }
        out.append(&mut parsed);
        texts.push(src);
    }
    Err(error)
}

/// What a prepared statement runs with.
struct Supplied<'p> {
    types: &'p [u32],
    values: Vec<Value>,
    /// The statement itself, unless it's only explained.
    of: Option<&'p Prepared>,
    /// The client sent no parameters but this text with constants, which `of`
    /// has parameters for. Its plan must be one that was made for them.
    form: Option<&'p Form>,
}

struct Prepared {
    text: String,
    /// Of a `PREPARE` beside other statements: its own part of `text`, which
    /// alone tells what running it may do.
    own: Option<String>,
    statement: Option<Statement>,
    desc: Description,
    runs: Arc<std::sync::atomic::AtomicU64>,
    /// The columns found last, and what they depend on. Clients bind the same
    /// statement again and again, mostly without any change in between.
    found: Mutex<Option<(batch::Footing,Columns)>>,
    /// The statement's plan, and what it depends on.
    plan: Mutex<Option<(batch::Footing,Arc<engine::Kept>)>>,
}

impl Prepared {
    fn found(&self) -> std::sync::MutexGuard<'_,Option<(batch::Footing,Columns)>> {
        self.found.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Where the plan for the statement that `batch` has begun is or goes.
    fn kept(&self, batch: &batch::Batch) -> Option<Arc<engine::Kept>> {
        if !matches!(self.statement,Some(Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_))) { return None; }
        let mut slot = self.plan.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((footing,kept)) = slot.as_ref() {
            if batch.stands_on(footing) { return Some(kept.clone()); }
        }
        let kept: Arc<engine::Kept> = Default::default();
        *slot = Some((batch.footing()?,kept.clone()));
        Some(kept)
    }

    /// It ran `n` times more. Only the session's own thread says so, so nobody
    /// else can come between.
    fn ran(&self, n: u64) { self.runs.store(self.runs.load(Ordering::Relaxed).wrapping_add(n), Ordering::Relaxed); }

    /// Keep the plan, but not what makes the next read by key short.
    fn slim(&self) {
        let mut slot = self.plan.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(kept) = slot.as_mut().and_then(|(_,kept)| Arc::get_mut(kept)) { kept.slim(); }
    }

    /// The plan, if what it depends on is still as it was.
    fn standing(&self, batch: &batch::Batch) -> Option<Arc<engine::Kept>> {
        let slot = self.plan.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().filter(|(footing,_)| batch.stands_on(footing)).map(|(_,kept)| kept.clone())
    }

    fn check_columns(&self, columns: &Option<Vec<Column>>) -> Result<(), SqlError> {
        let same = match (&self.desc.columns, columns) {
            (None, None) => true,
            (Some(old), Some(new)) => old.len() == new.len() && old.iter().zip(new).all(|(a, b)|
                a.type_oid == b.type_oid && a.type_modifier == b.type_modifier),
            _ => false,
        };
        if !same {
            let mut e = SqlError::new("0A000", String::from("cached plan must not change result type"));
            // Rails and JDBC drop their statement by this field alone.
            e.object_mut().routine = "RevalidateCachedQuery".to_string();
            return Err(e);
        }
        Ok(())
    }
}

/// What a statement returns, shared by all portals that run it.
type Columns = Arc<Option<Vec<Column>>>;

struct Portal {
    columns: Columns,
    prepared: Arc<Prepared>,
    values: Vec<Value>,
    formats: Vec<i16>,
    result: Option<QueryResult>,
    // Retain the source generation even if another portal refreshes RC.
    pin: Option<store::SnapshotGuard>,
    next: usize,
}

/// The open portals by name. Nearly every client only ever has the one without
/// a name, which so needs no place in the map.
#[derive(Default)]
struct Portals {
    unnamed: Option<Portal>,
    named: BTreeMap<String, Portal>,
}

impl Portals {
    fn contains_key(&self, name: &str) -> bool { self.get(name).is_some() }

    fn get(&self, name: &str) -> Option<&Portal> {
        if name.is_empty() { self.unnamed.as_ref() } else { self.named.get(name) }
    }

    fn insert(&mut self, name: String, portal: Portal) {
        if name.is_empty() { self.unnamed = Some(portal); } else { self.named.insert(name, portal); }
    }

    fn remove(&mut self, name: &str) -> Option<Portal> {
        if name.is_empty() { self.unnamed.take() } else { self.named.remove(name) }
    }

    fn clear(&mut self) {
        self.unnamed = None;
        if !self.named.is_empty() { self.named.clear(); }
    }
}

struct Session<'a> {
    registry: &'a Registry,
    stopped: Arc<AtomicBool>,
    batch: batch::Batch<'a>,
    skip: bool,
    /// The client was told ReadyForQuery and has sent nothing since.
    ready: bool,
    statements: BTreeMap<String, Arc<Prepared>>,
    portals: Portals,
    /// The characteristics that the block has from the one that it chained.
    chained: Option<(String,bool,bool)>,
    text: String,
    context: Option<String>,
    /// What of the output is in the client's encoding.
    border: encoding::Border,
    /// What `charset` found, and the parameters it comes from.
    spoken: Option<(engine::Basis, Option<engine::encoding::Charset>)>,
    /// What simple queries have run before but for their constants.
    repeated: Repeated<Arc<Prepared>>,
    /// The one that ran last, if it is a read by key.
    again: Option<keyed::Again>,
    /// What reads by key have yet to tell others.
    tally: keyed::Tally,
    /// Watches the socket and the mailbox once the session listens.
    lookout: Option<Arc<Lookout>>,
}

fn absent(name: &str) -> SqlError {
    let which = if name.is_empty() { "unnamed prepared statement".to_string() } else { format!("prepared statement \"{}\"", name) };
    SqlError::new("26000", format!("{} does not exist", which))
}

fn no_portal(name: &str) -> SqlError {
    SqlError::new("34000", format!("portal \"{}\" does not exist", name))
}

fn describe(out: &mut Vec<u8>, columns: &Option<Vec<Column>>, formats: &[i16]) {
    match columns {
        None => wire::put_empty(out, b'n'),
        Some(columns) => {
            let fields: Vec<wire::Field> = columns.iter().map(|c| wire::Field {
                name: &c.name, table_oid: c.table_oid, column: c.column_number,
                type_oid: c.type_oid, type_size: c.type_size, type_modifier: c.type_modifier,
            }).collect();
            wire::put_description(out, &fields, formats);
        }
    }
}

/// A binary array of `oid`, `reg*` or `name`. It's read as the array of
/// `integer` or `text` with the same layout; an `oid` has no sign.
fn builtin_array(element: u32, bytes: &[u8]) -> Result<Value, Failure> {
    let (header,array,held) = match element {
        18 => (17u32,1001,types::Type::Text),
        19 => (25,1009,types::Type::Text),
        _ => (23,1007,types::Type::Int8),
    };
    let mut copy = bytes.to_vec();
    match copy.get_mut(8..12) {
        Some(at) if *at == element.to_be_bytes() => at.copy_from_slice(&header.to_be_bytes()),
        _ => return Err(SqlError::new("42804", "binary data has a wrong array element type".to_string()).into()),
    }
    let ty = types::Type::extended(array).ok_or_else(|| SqlError::new("XX000", "no array type".to_string()))?;
    let value = types::receive(ty, &copy)?;
    let Value::Array(_,a) = &value else { return Ok(value); };
    Ok(types::arrays::map(a,held,|x| match x {
        Value::Int4(n) => Ok(Value::Int8(i64::from(*n as u32))),
        Value::Bytea(b) => Ok(Value::Text(types::char_type::written(b.first().copied().unwrap_or(0)))),
        Value::Text(s) if s.len() > 63 => Err(SqlError::new("42622", "identifier too long".to_string())),
        other => Ok(other.clone()),
    })?)
}

/// Names the portal and the parameter that an error is about. PostgreSQL shows
/// nothing of a text value unless log_parameter_max_length_on_error is set.
fn placed(mut e: SqlError, portal: &str, i: usize, written: Option<&str>) -> SqlError {
    let portal = if portal.is_empty() { "unnamed portal".to_string() } else { format!("portal \"{}\"", portal) };
    let value = match written { None => "", Some("") => " = ''", Some(_) => " = '...'" };
    let place = format!("{} parameter ${}{}", portal, i.saturating_add(1), value);
    e.context = Some(match e.context { Some(inner) => format!("{}\n{}", inner, place), None => place });
    e
}

/// The error for a binary parameter with fewer or more bytes than its type has.
fn sized(e: SqlError, oid: u32, bytes: &[u8], format: i16, i: usize) -> SqlError {
    let width = match oid { 16 => 1usize, 21 => 2, 23 | 26 | 700 => 4, 20 | 701 => 8, 2950 => 16, _ => return e };
    if format != 1 || e.code != "22P03" { return e; }
    if bytes.len() > width {
        return SqlError::new("22P03", format!("incorrect binary data format in bind parameter {}", i.saturating_add(1)));
    }
    let what = if width == 1 { "no data" } else { "insufficient data" };
    SqlError::new("08P01", format!("{} left in message", what))
}

/// The binary form of an array of `oid`, `reg*` or `name`, the reverse of
/// `builtin_array`.
fn builtin_array_bytes(element: u32, value: &Value) -> Result<Vec<u8>, Failure> {
    let held = match element { 18 => types::Type::Bytea, 19 => types::Type::Text, _ => types::Type::Int4 };
    let narrowed = match value {
        Value::Array(_,a) => types::arrays::map(a,held,|x| Ok(match x {
            Value::Int8(n) => Value::Int4(*n as u32 as i32),
            Value::Text(s) if element == 18 => Value::Bytea(vec![types::char_type::code(s)]),
            other => other.clone(),
        }))?,
        other => other.clone(),
    };
    let mut bytes = types::send(&narrowed)?;
    if let Some(at) = bytes.get_mut(8..12) { at.copy_from_slice(&element.to_be_bytes()); }
    Ok(bytes)
}

pub(super) fn parameter(oid: u32, bytes: &[u8], format: i16, clock: types::Clock) -> Result<Value, Failure> {
    if oid >= 16384 {
        if format == 1 { return Ok(Value::Bytea(bytes.to_vec())); }
        if format == 0 { return Ok(Value::Text(wire::binary::text(bytes)?)); }
    }
    // The engine converts the text of an `oid` or `reg*` parameter, or of an
    // array of them; a binary one is four bytes.
    if let Some(array) = engine::converted_parameter(oid) {
        if format == 0 { return Ok(Value::Text(wire::binary::text(bytes)?)); }
        if format == 1 && !array { return Ok(Value::Text(wire::binary::receive(26, bytes)?)); }
    }
    if format == 1 {
        if let Some(element) = engine::element_parameter(oid) {
            let _room = engine::memory::receiving(types::Type::Int8.array(), bytes)?;
            return builtin_array(element,bytes);
        }
        if let Some(ty) = types::Type::extended(oid) {
            let _room = engine::memory::receiving(ty, bytes)?;
            return Ok(types::receive(ty, bytes)?);
        }
    }
    let text = match format {
        0 => wire::binary::text(bytes)?,
        1 => wire::binary::receive(oid, bytes)?,
        _ => return Err(SqlError::new("22023", format!("unsupported format code: {}", format)).into()),
    };
    let ty = engine::parameter_type(oid)?;
    let room = engine::memory::reading(ty, &text)?;
    let mut value = types::parse_in(ty, &text, clock)?;
    drop(room);
    match &mut value {
        Value::Int8(n) if oid == 26 => {
            if *n < i32::MIN as i64 || *n > u32::MAX as i64 {
                return Err(SqlError::new("22003", format!("value \"{}\" is out of range for type oid", text)).into());
            }
            *n = (*n as u32) as i64;
        }
        Value::Text(s) if oid == 19 => {
            while s.len() > 63 { s.pop(); }
        }
        _ => {}
    }
    Ok(value)
}

/// The binary form of the value whose text is `s`.
pub(super) fn binary_field(result: &QueryResult, index: usize, i: usize, oid: u32, s: &str) -> Result<Vec<u8>, Failure> {
    let typed = result.typed_rows.get(index).and_then(|r| r.get(i));
    // A `reg*` value prints as a name and is sent as its number.
    if let (Some(false),Some(types::Value::Int8(n))) = (engine::converted_parameter(oid),typed) {
        return Ok((*n as u32).to_be_bytes().to_vec());
    }
    Ok(match typed {
        Some(v) if oid >= 16384 || oid == 2249 || types::Type::extended(oid).is_some() => types::send(v)?,
        typed => match (engine::element_parameter(oid),typed) {
            (Some(element),Some(v)) => builtin_array_bytes(element,v)?,
            _ => wire::binary::send(oid,s)?,
        },
    })
}

fn row(out: &mut Vec<u8>, result: &QueryResult, index: usize, values: &[Option<String>], formats: &[i16], set: Option<engine::encoding::Charset>) -> Response {
    if set.is_none() && (formats.is_empty() || formats == [0]) {
        let fields: Vec<Option<&[u8]>> = values.iter().map(|v| v.as_ref().map(|s| s.as_bytes())).collect();
        wire::put_data_row(out, &fields);
        return Ok(());
    }
    let mut encoded = Vec::new();
    for (i, v) in values.iter().enumerate() {
        let oid = result.columns.as_ref().and_then(|cols| cols.get(i)).map_or(0, |c| c.type_oid);
        encoded.push(match v {
            None => None,
            Some(s) if wire::format_at(formats, i) == 1 => Some(binary_field(result, index, i, oid, s)?),
            Some(s) => Some(s.as_bytes().to_vec()),
        });
    }
    if let Some(set) = set {
        for (i, v) in encoded.iter_mut().enumerate() {
            let Some(bytes) = v else { continue };
            let column = result.columns.as_ref().and_then(|cols| cols.get(i));
            let (oid, size) = column.map_or((0, 0), |c| (c.type_oid, c.type_size));
            *bytes = encoding::value(set, oid, size, wire::format_at(formats, i), bytes)?;
        }
    }
    let fields: Vec<Option<&[u8]>> = encoded.iter().map(|v| v.as_deref()).collect();
    wire::put_data_row(out, &fields);
    Ok(())
}

impl<'a> Session<'a> {
    /// What the client speaks, if that has to be converted. Every message asks
    /// more than once, so the answer is kept until a parameter changes.
    fn charset(&mut self) -> Option<engine::encoding::Charset> {
        if let Some((basis, set)) = &self.spoken {
            if self.batch.settings.unmoved(basis) { return *set; }
        }
        let set = encoding::charset(&self.batch.settings);
        self.spoken = Some((self.batch.settings.basis(), set));
        set
    }

    /// What depends on the session's temporary objects is dropped durably
    /// when it ends, however it ends.
    fn leave(&mut self, stream:&mut Arc<TcpStream>) {
        self.settle();
        if let Err(e) = self.batch.finish(false,None) { eprintln!("rattled: disconnect rollback: {}", e.message); return; }
        if !self.batch.leave() { return; }
        let mut out = Vec::new();
        let stmt = Statement::Discard(sql::Discard::All);
        let done = self.execute(stream, &mut out, &stmt, "DISCARD ALL", None, None, None)
            .and_then(|_| self.finish(stream, true, &mut out).map_err(Failure::from));
        if let Err(Failure::Sql(e)) = done { eprintln!("rattled: session end cleanup: {}", e.message); }
    }

    fn finish(&mut self, stream:&Arc<TcpStream>, commit: bool, out: &mut Vec<u8>) -> Result<(), SqlError> {
        self.portals.clear();
        let done = self.batch.finish(commit,Some(stream));
        if let Some(db) = self.batch.engine() { error_notices(out,db,&self.text); }
        done?;
        self.replication_warning(out);
        Ok(())
    }

    fn replication_warning(&mut self, out: &mut Vec<u8>) {
        if std::mem::take(&mut self.batch.canceled_wait) {
            let warning = SqlError::new("01000", "canceling wait for synchronous replication due to user request".to_string())
                .with_detail("The transaction has already committed locally, but might not have been replicated to the standby.".to_string());
            wire::put_notice(out, &diagnostic("WARNING", &warning, ""));
        }
    }

    /// Rebind SELECT against the current catalog for fresh origins and
    /// column names. A change to the promised wire types requires a new Parse.
    fn columns(&mut self, p: &Prepared) -> Result<Columns, SqlError> {
        if let Some(stmt @ (Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) | Statement::Call(_) | Statement::Explain(_))) = &p.statement {
            if let Some((footing,columns)) = p.found().as_ref() {
                if self.batch.stands_on(footing) { return Ok(columns.clone()); }
            }
            let desc = self.batch.describe(stmt, &p.desc.parameters)?;
            p.check_columns(&desc.columns)?;
            let columns = Arc::new(desc.columns);
            *p.found() = self.batch.footing().map(|f| (f,columns.clone()));
            return Ok(columns);
        }
        // The cursor as it is now; there is no promised row type to keep.
        if let Some(Statement::Fetch { name, is_move: false, .. }) = &p.statement {
            return Ok(Arc::new(self.batch.cursors().columns(name)));
        }
        if let Some(Statement::Execute(id, _)) = &p.statement {
            return Ok(Arc::new(self.statements.get(id).and_then(|p| p.desc.columns.clone())));
        }
        Ok(Arc::new(p.desc.columns.clone()))
    }

    fn check(&self, stmt: &Statement) -> Result<(), SqlError> {
        if let (b'E', Statement::RollbackTo(name)) = (self.batch.status, stmt) {
            if !self.batch.recoverable() {
                return Err(SqlError::new("3B001", format!("savepoint \"{}\" does not exist", name)));
            }
        }
        if self.batch.status == b'E' && !matches!(stmt, Statement::Commit | Statement::Rollback | Statement::Chain(_) | Statement::RollbackTo(_) | Statement::TwoPhase(sql::TwoPhase::Prepare, _)) {
            return Err(SqlError::new("25P02", String::from("current transaction is aborted, commands ignored until end of transaction block")));
        }
        Ok(())
    }

    fn prepare(&mut self, name: String, statement: Option<Statement>, types: &[u32], source: Option<&str>) -> Result<(), SqlError> {
        let desc = match &statement {
            Some(stmt) => {
                self.check(stmt)?;
                if let Statement::Execute(id, _) = stmt {
                    // Whether there is such a statement counts when it runs.
                    let columns = self.statements.get(id).and_then(|p| p.desc.columns.clone());
                    Description { parameters: types.to_vec(), columns }
                } else {
                    self.batch.describe(stmt, types)?
                }
            }
            None => Description { parameters: types.to_vec(), columns: None },
        };
        // An error in the statement itself comes first.
        if !name.is_empty() && self.statements.contains_key(&name) {
            return Err(SqlError::new("42P05", format!("prepared statement \"{}\" already exists", name)));
        }
        let runs: Arc<std::sync::atomic::AtomicU64> = Default::default();
        self.batch.statements().insert(&name, engine::PreparedRow { statement: self.text.clone(),
            prepared: engine::micros().unwrap_or(0), parameters: desc.parameters.clone(),
            results: desc.columns.as_ref().map(|c| c.iter().map(|c| c.type_oid).collect()),
            from_sql: source.is_some(), runs: Arc::clone(&runs) });
        let own = source.filter(|s| !s.is_empty() && s.len() < self.text.len()).map(str::to_string);
        self.statements.insert(name, Arc::new(Prepared { text: self.text.clone(), own, statement, desc, runs, found: Mutex::new(None), plan: Mutex::new(None) }));
        Ok(())
    }

    fn bind(&mut self, b: wire::Binding) -> Response {
        let p = self.statements.get(&b.statement).cloned().ok_or_else(|| absent(&b.statement))?;
        if let Some(stmt) = &p.statement { self.check(stmt)?; }
        if !b.portal.is_empty() && (self.portals.contains_key(&b.portal) || self.batch.cursors().contains(&b.portal)) {
            return Err(cursor::duplicate(&b.portal).into());
        }
        let oids = &p.desc.parameters;
        if b.values.len() != oids.len() {
            return Err(SqlError::new("08P01", format!("bind message supplies {} parameters, but prepared statement \"{}\" requires {}",
                b.values.len(), b.statement, oids.len())).into());
        }
        let columns = self.columns(&p)?;
        let mut values = Vec::new();
        for (i, (&oid, bytes)) in oids.iter().zip(&b.values).enumerate() {
            values.push(match bytes {
                None => Value::Null,
                Some(bytes) => {
                    let format = wire::format_at(&b.formats, i);
                    let converted;
                    let bytes = if let Some(set) = self.charset() {
                        converted = encoding::parameter(set, oid, format, bytes).map_err(|e| placed(e, &b.portal, i, None))?;
                        &converted
                    } else { bytes };
                    let clock = self.batch.settings.clock()?;
                    match parameter(oid, bytes, format, clock) {
                        Ok(value) => value,
                        Err(Failure::Sql(e)) => {
                            let written = std::str::from_utf8(bytes).ok().filter(|_| format == 0);
                            return Err(placed(sized(e, oid, bytes, format, i), &b.portal, i, written).into());
                        }
                        Err(e) => return Err(e),
                    }
                }
            });
        }
        // What returns no rows takes any formats. A bad value is told first.
        let count = (*columns).as_ref().map(|c| c.len());
        if b.results.len() > 1 && count.map_or(false, |n| n != b.results.len()) {
            return Err(SqlError::new("08P01", format!("bind message has {} result formats but query has {} columns", b.results.len(), count.unwrap_or(0))).into());
        }
        for &code in b.results.iter().filter(|_| count.is_some()) {
            if code != 0 && code != 1 {
                return Err(SqlError::new("22023", format!("unsupported format code: {}", code)).into());
            }
        }
        self.portals.insert(b.portal, Portal { columns, prepared: p, formats: b.results, values, next: 0, result: None, pin: None });
        Ok(())
    }

    /// The statement that `EXECUTE id(args)` names, and the text that tells
    /// what running it may do.
    fn executed(&self, id: &str, args: &[sql::Expr], source: &str) -> Result<(Arc<Prepared>, String), SqlError> {
        use sql::lexer::TokenKind;
        let p = Arc::clone(self.statements.get(id).ok_or_else(|| absent(id))?);
        let count = p.desc.parameters.len();
        // PostgreSQL doesn't look at the arguments of one without parameters.
        if count > 0 && args.len() != count {
            return Err(SqlError::new("42601", format!("wrong number of parameters for prepared statement \"{}\"", id))
                .with_detail(format!("Expected {} parameters but got {}.", count, args.len())));
        }
        // Include argument expressions in the effect check, but
        // omit the EXECUTE keyword itself (dynamic in PL/pgSQL).
        let start = sql::lexer::tokenize(source)?.into_iter()
            .skip_while(|t| !matches!(&t.kind,TokenKind::Word { text, .. } if text == "execute"))
            .find(|t| matches!(t.kind,TokenKind::LParen)).map_or(source.len(),|t|t.start);
        let sql = format!("{} {}",p.own.as_ref().unwrap_or(&p.text),source.get(start..).unwrap_or_default());
        Ok((p, sql))
    }

    /// Utility statements and SQL PREPARE share this path with simple Query.
    /// Runs one statement and, while `pg_stat_statements` is installed, records
    /// it with its time and row count. Failed statements are not recorded.
    fn run(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>, stmt: &Statement,
           source: &str, params: Option<Supplied>) -> Result<QueryResult, Failure> {
        let started = if self.batch.statements_on() { Some(std::time::Instant::now()) } else { None };
        let prepared = match stmt { Statement::Execute(id, _) => self.statements.get(id).map(|p| p.text.clone()), _ => None };
        let repeats = params.as_ref().map_or(false, |p| p.form.is_some());
        let mut result = self.run_statement(stream, out, stmt, source, params);
        // A concurrent index build commits its invalid index, then fails.
        if result.is_ok() {
            if let Some(e) = self.batch.failed_build() {
                self.finish(stream,true,out)?;
                result = Err(e.into());
            }
        }
        if let (Some(t), Ok(r)) = (started, &result) {
            let text = prepared.as_deref().unwrap_or(if repeats { &self.text } else { source });
            self.batch.record_statement(text, prepared.is_some(), &r.tag, t.elapsed().as_secs_f64() * 1000.0);
        }
        result
    }

    fn run_statement(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>, stmt: &Statement,
           source: &str, params: Option<Supplied>) -> Result<QueryResult, Failure> {
        self.check(stmt)?;
        self.batch.settings.start()?;
        let tag = match stmt {
            Statement::DeclareCursor(d) if self.portals.contains_key(&d.name) => {
                return Err(cursor::duplicate(&d.name).into());
            }
            Statement::Commit | Statement::Rollback => {
                if self.batch.status == b'I' {
                    let warning = SqlError::new("25P01", String::from("there is no transaction in progress"));
                    wire::put_notice(out, &diagnostic("WARNING", &warning, ""));
                }
                let commit = self.batch.status != b'E' && matches!(stmt, Statement::Commit);
                self.batch.status = b'I';
                self.finish(stream,commit, out)?;
                if commit { "COMMIT" } else { "ROLLBACK" }
            }
            Statement::TwoPhase(sql::TwoPhase::Prepare, gid) => {
                // PostgreSQL also prepares the implicit block of a query
                // string with several statements, after a warning.
                let implicit = self.batch.status == b'I' && self.batch.implicit_block;
                // As the first statement it has nothing to prepare yet.
                if implicit && !self.batch.pending() {
                    self.batch.note_statement(stmt, stream, source, None)?;
                    self.batch.acquire()?;
                }
                if implicit {
                    let warning = SqlError::new("25P01", String::from("there is no transaction in progress"));
                    wire::put_notice(out, &diagnostic("WARNING", &warning, ""));
                }
                if implicit || self.batch.status == b'T' {
                    self.batch.status = b'I';
                    self.portals.clear();
                    self.batch.prepare_transaction(gid, stream)?;
                    self.replication_warning(out);
                    "PREPARE TRANSACTION"
                } else {
                    // A failed block rolls back; no block at all only warns.
                    let commit = self.batch.status != b'E';
                    if commit {
                        let warning = SqlError::new("25P01", String::from("there is no transaction in progress"));
                        wire::put_notice(out, &diagnostic("WARNING", &warning, ""));
                    }
                    self.batch.status = b'I';
                    self.finish(stream,commit, out)?;
                    "ROLLBACK"
                }
            }
            Statement::TwoPhase(what, gid) => {
                let commit = *what == sql::TwoPhase::Commit;
                let tag = if commit { "COMMIT PREPARED" } else { "ROLLBACK PREPARED" };
                if self.batch.status != b'I' || self.batch.implicit_block || self.batch.pending() {
                    return Err(SqlError::new("25001", format!("{} cannot run inside a transaction block", tag)).into());
                }
                self.batch.finish_prepared(gid, commit, stream)?;
                self.replication_warning(out);
                tag
            }
            Statement::Chain(commit) => {
                if self.batch.status == b'I' {
                    let what = if *commit { "COMMIT" } else { "ROLLBACK" };
                    return Err(SqlError::new("25P01", format!("{} AND CHAIN can only be used in transaction blocks", what)).into());
                }
                let commit = *commit && self.batch.status != b'E';
                // A failure has undone what BEGIN and SET chose, but not
                // what the block inherited from the one that it chained.
                let characteristics = if self.batch.status != b'E' { self.batch.settings.characteristics() } else {
                    self.chained.clone().unwrap_or_else(|| self.batch.settings.default_characteristics())
                };
                let (mode, read_only, deferrable) = characteristics;
                self.batch.status = b'I';
                self.finish(stream,commit, out)?;
                let begin = if read_only { Statement::BeginReadOnly } else { Statement::BeginReadWrite };
                let (_,block) = self.execute(stream, out, &begin, "begin", Some(&mode), None, None)?;
                if block { self.batch.status = b'T'; }
                if deferrable { self.defer()?; }
                self.chained = Some((mode,read_only,deferrable));
                if commit { "COMMIT" } else { "ROLLBACK" }
            }
            Statement::Prepare(name, types, inner) => {
                let oids = self.batch.parameter_oids(types)?;
                self.prepare(name.clone(), Some((**inner).clone()), &oids, Some(source))?;
                "PREPARE"
            }
            Statement::Deallocate(name) => {
                if let Some(id) = name {
                    self.statements.remove(id).ok_or_else(|| absent(id))?;
                    self.batch.statements().remove(id);
                    "DEALLOCATE"
                } else {
                    self.statements.retain(|name, _| name.is_empty());
                    self.batch.statements().clear();
                    "DEALLOCATE ALL"
                }
            }
            Statement::Discard(sql::Discard::All) => {
                if self.batch.status == b'I' && !self.batch.implicit_block && self.batch.pending() {
                    return Err(SqlError::new("25001", String::from("DISCARD ALL cannot be executed within a pipeline")).into());
                }
                let (result,_) = self.execute(stream, out, stmt, source, None, None, params)?;
                // Committed at once, so that a later error cannot bring back
                // part of the session that is already gone. Ends the portals.
                self.finish(stream,true,out)?;
                self.statements.retain(|name, _| name.is_empty());
                self.batch.statements().clear();
                return Ok(result);
            }
            // Plans of a prepared statement: of its execution with these values.
            Statement::Explain(e) if matches!(e.statement, Statement::Execute(..)) => {
                let Statement::Execute(id, args) = &e.statement else { return Err(absent("").into()); };
                let (p, sql) = self.executed(id, args, source)?;
                let inner = p.statement.clone().ok_or_else(|| absent(id))?;
                let explain = Statement::Explain(Box::new(sql::Explain { statement: inner, ..(**e).clone() }));
                let oids = p.desc.parameters.as_slice();
                let (result,_) = self.execute(stream, out, &explain, &sql, None, Some(args), Some(Supplied { types: oids, values: Vec::new(), of: None, form: None }))?;
                return Ok(result);
            }
            Statement::Maintenance { vacuum: false, spec, .. } if analyzing::beside_writers(&self.batch) => {
                return Ok(analyzing::command(&mut self.batch, stream, stmt, spec)?);
            }
            Statement::Maintenance { vacuum: true, spec, .. } if analyzing::beside_writers(&self.batch) => {
                return Ok(vacuuming::command(&mut self.batch, stream, stmt, spec)?);
            }
            Statement::Checkpoint if analyzing::beside_writers(&self.batch) => {
                return Ok(checkpointer::command(&mut self.batch, stream)?);
            }
            Statement::Execute(id, args) => {
                let (p, sql) = self.executed(id, args, source)?;
                p.runs.fetch_add(1,Ordering::Relaxed);
                let oids = &p.desc.parameters;
                let inner = p.statement.as_ref().ok_or_else(|| absent(id))?;
                if matches!(inner, Statement::Start(_) | Statement::Begin | Statement::BeginReadOnly | Statement::BeginReadWrite | Statement::Commit | Statement::Rollback | Statement::Chain(_)) {
                    return Err(SqlError::new("0A000", String::from("cannot EXECUTE transaction control")).into());
                }
                let (result,_) = self.execute(stream, out, inner, &sql, None, Some(args), Some(Supplied { types: oids.as_slice(), values: Vec::new(), of: Some(&*p), form: None }))?;
                p.check_columns(&result.columns)?;
                return Ok(result);
            }
            Statement::Copy(spec) => {
                let mode = isolation(stmt,source)?;
                self.batch.note_statement(stmt, stream, source, mode)?;
                self.batch.acquire()?.copy_allowed(spec)?;
                if matches!(spec.end, sql::CopyEnd::Program(_)) {
                    return Err(SqlError::new("0A000", "COPY with an external program is not supported".to_string())
                        .with_detail("rattleDB never starts other programs.".to_string()).into());
                }
                let mut context = None;
                let result = if spec.input {
                    self.copy_from(stream, out, stmt, source, mode, spec, &mut context)
                } else {
                    self.copy_to(stream, out, stmt, source, mode, spec)
                };
                // COPY converts what it frames, and flushes on the way.
                self.border.done(out);
                self.context = context;
                let count = result?;
                return Ok(command(format!("COPY {}", count)));
            }
            _ => {
                let mode = isolation(stmt,source)?;
                if self.batch.status == b'T' {
                    if let Some(set) = modes(stmt,source)? {
                        if let Err(e) = self.execute(stream, out, &set, source, None, None, None) {
                            // The warning still comes first.
                            let open = SqlError::new("25001","there is already a transaction in progress".to_string());
                            if self.batch.settings.hears("WARNING") { wire::put_notice(out, &diagnostic("WARNING", &open, &self.text)); }
                            return Err(e.into());
                        }
                    }
                }
                let (result,block) = self.execute(stream, out, stmt, source, mode, None, params)?;
                if block {
                    self.batch.status = b'T';
                    if matches!(stmt, Statement::Start(_) | Statement::Begin | Statement::BeginReadOnly | Statement::BeginReadWrite) {
                        self.chained = None;
                    }
                    if deferrable(stmt,source)? { self.defer()?; }
                }
                return Ok(result);
            }
        };
        Ok(command(String::from(tag)))
    }

    /// Make the transaction that has just begun deferrable.
    fn defer(&mut self) -> Result<(), SqlError> {
        self.batch.settings.set_deferrable();
        self.batch.acquire()?.settings_mut().set_deferrable();
        Ok(())
    }

    /// Read a query's rows first, on a snapshot or, if that reached a write,
    /// under the installer lease. Then send them. The rows of a stored table
    /// are sent while they are read, which can't reach a write.
    fn copy_to(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>, stmt: &Statement, text: &str,
               mode: Option<&str>, spec: &sql::CopyStatement) -> Result<usize, Failure> {
        let set = copy::converts(&self.batch, spec)?;
        if matches!(spec.source, sql::CopySource::Change(_)) {
            self.batch.rerun();
            let (result, _) = self.execute(stream, out, stmt, text, mode, None, None)?;
            self.batch.confirm()?;
            for notice in result.notices.iter().filter(|n| self.batch.settings.hears(n.severity)) {
                wire::put_notice(out, &diagnostic(notice.severity, &notice.error, &self.text));
            }
            return copy::output(socket(stream)?, out, &mut self.batch, spec, set, &result);
        }
        let mut retried = false;
        loop {
            let db = self.batch.acquire()?;
            let result = db.copy_source(&spec.source, spec.binary);
            db.clear_probe();
            if result.is_err() && !retried && db.snapshot_denied() {
                drop(db.error_notices());
                retried = self.batch.force_lease();
                self.batch.note_statement(stmt, stream, text, mode)?;
                continue;
            }
            let copied = result?;
            // A file of the server stays, whatever becomes of the transaction.
            self.batch.confirm()?;
            return match copied {
                engine::Copied::All(result) => copy::output(socket(stream)?, out, &mut self.batch, spec, set, &result),
                engine::Copied::Table(rows) => copy::send_table(socket(stream)?, out, &mut self.batch, spec, set, &rows),
            };
        }
    }

    /// Read the client's rows, then write them as one statement: on the
    /// newest snapshot, again if it waited for a table that then changed, and
    /// under the installer lease if a private write is refused.
    fn copy_from(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>, stmt: &Statement, text: &str,
                 mode: Option<&str>, spec: &sql::CopyStatement, context: &mut Option<String>) -> Result<usize, Failure> {
        // Nobody waits until this client has sent its rows.
        if !self.batch.keeps_snapshot() { self.batch.step_aside()?; }
        let mut rows = copy::receive(socket(stream)?, out, &mut self.batch, spec, context)?;
        let mut retried = false;
        let mut reruns = 0u32;
        loop {
            if !retried { self.batch.rerun(); }
            self.batch.note_statement(stmt, stream, text, mode)?;
            *context = None;
            let result = copy::apply(&mut self.batch, spec, &mut rows, context);
            let db = self.batch.acquire()?;
            db.clear_probe();
            if result.is_err() && !retried && db.snapshot_denied() {
                drop(db.error_notices());
                if db.outdated() && reruns < 64 {
                    reruns = reruns.saturating_add(1);
                    db.again();
                } else {
                    retried = self.batch.force_lease();
                }
                continue;
            }
            error_notices(out,db,&self.text);
            if result.is_ok() { self.batch.settings = db.settings().clone(); }
            return result;
        }
    }

    /// A snapshot reader that reached a write is never answered, even if
    /// a procedural handler caught the denial: the outcome is discarded
    /// and the statement reruns once under the installer lease. Results
    /// are materialized first, so nothing from the first run was sent.
    fn execute(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>, stmt: &Statement, text: &str,
               mode: Option<&str>, args: Option<&[sql::Expr]>, params: Option<Supplied>)
        -> Result<(QueryResult, bool), Failure> {
        if args.is_none() && self.turns(stmt) && !self.batch.codes(stmt, text) { return Ok((self.run_turning(stream, out, stmt, text, params.map(|p| (p.types,p.values)))?, false)); }
        let mut retried = false;
        // Each rerun has one more of the names that it defines.
        let mut reruns = 0u32;
        loop {
            let given = match &params { Some(p) if args.is_none() => p.values.as_slice(), _ => &[] };
            self.batch.note_given(stmt, stream, text, mode, given)?;
            self.batch.acquire()?;
            let form = params.as_ref().and_then(|p| p.form);
            let kept = params.as_ref().and_then(|p| p.of)
                .and_then(|p| if form.is_some() { p.standing(&self.batch) } else { p.kept(&self.batch) });
            // Its constants may mean something else now.
            let anew = if form.is_some() && kept.is_none() { sql::parse_in(&self.text, Some(&self.batch.settings.database))?.pop() } else { None };
            let db = self.batch.acquired()?;
            let result = match (&params, args) {
                _ if anew.is_some() => anew.as_ref().map_or_else(|| Err(absent("")), |stmt| db.execute(stmt)),
                (Some(p), None) if form.is_some() => db.execute_params(stmt, p.types, p.values.clone(), kept)
                    .map_err(|e| match form { Some(f) => f.placed(e), None => e }),
                (Some(p), Some(args)) =>
                    db.arguments(args, p.types).and_then(|values| db.execute_params(stmt, p.types, values, kept)),
                (Some(p), None) => db.execute_params(stmt, p.types, p.values.clone(), kept),
                (None, _) => db.execute(stmt),
            };
            db.clear_probe();
            if result.is_err() && !retried && db.snapshot_denied() {
                drop(db.error_notices());
                if db.outdated() && reruns < 64 {
                    reruns = reruns.saturating_add(1);
                    db.again();
                    self.batch.rerun();
                } else {
                    retried = self.batch.force_lease();
                }
                continue;
            }
            if result.is_err() { error_notices(out,db,&self.text); }
            let result = result?;
            let block = db.in_block();
            self.batch.adopt_settings();
            return Ok((result, block));
        }
    }

    fn emit(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>, result: &QueryResult, formats: &[i16],
            next: &mut usize, limit: i32, simple: bool, last: bool) -> Response {
        if *next == 0 {
            for notice in result.notices.iter().filter(|n| self.batch.settings.hears(n.severity)) {
                wire::put_notice(out, &diagnostic(notice.severity, &notice.error, &self.text));
            }
            if simple && result.columns.is_some() { describe(out, &result.columns, formats); }
        }
        // Before the commit below, so that an untranslatable message aborts.
        let set = self.charset();
        self.border.seal(out, set)?;
        let max = if limit <= 0 { usize::MAX } else { limit as usize };
        let mut count = 0usize;
        for values in result.rows.get(*next..).unwrap_or(&[]).iter().take(max) {
            self.batch.check_cancel()?;
            row(out, result, next.saturating_add(count), values, formats, set)?;
            self.border.done(out);
            // No later answer ends the transaction of a statement by itself but
            // the one that these rows belong to.
            if out.len() >= OUTPUT_LIMIT {
                // Nobody waits until a slow client has taken the rows, or for the sync.
                if self.batch.status == b'I' || !self.batch.keeps_snapshot() { self.batch.step_aside()?; }
                if self.batch.status == b'I' { self.batch.confirm()?; }
            }
            flush_large(socket(stream)?, out)?;
            self.border.done(out);
            count = count.saturating_add(1);
        }
        // The last simple-query tag waits for commit. Delivery failures
        // before that point must still roll back earlier writes.
        if simple && last && self.batch.status == b'I' { self.finish(stream,true, out)?; }
        *next = next.saturating_add(count);
        if count == max {
            wire::put_empty(out, b's');
        } else if !simple && result.columns.is_some() && result.tag.starts_with("SELECT ") {
            wire::put_command_complete(out, &format!("SELECT {}", count));
        } else if !simple && result.tag.starts_with("FETCH ") {
            wire::put_command_complete(out, &format!("FETCH {}", count));
        } else if let Some((verb,_)) = result.tag.rsplit_once(' ').filter(|_| !simple && result.columns.is_some()
            && ["INSERT ","UPDATE ","DELETE ","MERGE "].iter().any(|t| result.tag.starts_with(t))) {
            // Of RETURNING, too, only the rows of this Execute count.
            wire::put_command_complete(out, &format!("{} {}", verb, count));
        } else {
            wire::put_command_complete(out, &result.tag);
        }
        Ok(())
    }

    /// The client's text as `standard_conforming_strings = on` would write it.
    fn conforming(&mut self, text: String, out: &mut Vec<u8>) -> Result<String, SqlError> {
        let settings = &self.batch.settings;
        if settings.conforms() { return Ok(text); }
        let found = sql::conforming::conforming(&text);
        let (new, warnings) = match found {
            Ok(found) => found,
            Err(e) => { self.text = text; return Err(e); }
        };
        if settings.value("escape_string_warning") != Some("off") && settings.hears("WARNING") {
            for w in &warnings { wire::put_notice(out, &diagnostic("WARNING", &w.error, &text)); }
        }
        Ok(new)
    }

    /// Run the query in `text` with the plan of an earlier one that differed
    /// only in constants. False if there is none; then nothing has happened.
    fn repeat(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>) -> Result<bool, Failure> {
        if self.batch.status == b'E' { return Ok(false); }
        let Some(form) = repeated::form(&self.text) else { return Ok(false); };
        let p = match self.repeated.find(&form) {
            None => { self.repeated.note(&form, Known::Seen); return Ok(false); }
            Some(Known::Unfit) => return Ok(false),
            Some(Known::Ready(p)) => p.clone(),
            Some(Known::Seen) => {
                // Not while the session has definitions of its own.
                let Some(footing) = self.batch.footing() else { return Ok(false); };
                let known = match self.parameterized(&form, footing) { Some(p) => Known::Ready(Arc::new(p)), None => Known::Unfit };
                let ready = match &known { Known::Ready(p) => Some(p.clone()), _ => None };
                self.repeated.note(&form, known);
                let Some(p) = ready else { return Ok(false); };
                p
            }
        };
        let Some(stmt) = &p.statement else { return Ok(false); };
        let types = p.desc.parameters.as_slice();
        let clock = self.batch.settings.clock()?;
        let Some(values) = form.values(types, clock) else { return Ok(false); };
        if self.simply(&p, &values, out) {
            if !self.again.as_ref().is_some_and(|a| a.is(&self.text)) { self.again = keyed::Again::new(&form, &self.text, p); }
            return Ok(true);
        }
        self.batch.implicit_block = false;
        let result = self.run(stream, out, stmt, form.query(), Some(Supplied { types, values, of: Some(&*p), form: Some(&form) }));
        match p.standing(&self.batch) {
            Some(kept) if kept.lasts() => {}
            Some(_) => self.repeated.note(&form, Known::Unfit),
            None => self.repeated.note(&form, Known::Seen),
        }
        let result = result?;
        self.emit(stream, out, &result, &[], &mut 0, 0, true, true)?;
        Ok(true)
    }

    /// The query of `form` as a prepared statement that depends on `footing`.
    fn parameterized(&mut self, form: &Form, footing: batch::Footing) -> Option<Prepared> {
        let statement = form.parsed(&self.batch.settings.database)?;
        let desc = self.batch.describe(&statement, &form.declared()).ok()?;
        if !form.suits(&desc.parameters) || !self.batch.stands_on(&footing) { return None; }
        Some(Prepared { text: String::new(), own: None, statement: Some(statement), desc, runs: Default::default(), found: Mutex::new(None),
            plan: Mutex::new(Some((footing,Default::default()))) })
    }

    fn dispatch(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>, msg: Frontend) -> Response {
        // Parse, Bind and Sync look at the time as well: neither the statement before nor the client's pause counts.
        self.batch.start_clock()?;
        match msg {
            Frontend::Query(text) => {
                self.statements.remove("");
                if !text.trim_ascii().is_empty() { self.portals.remove(""); }
                self.registry.running(self.batch.settings.pid, &text);
                self.text = self.conforming(text, out)?;
                if self.repeat(stream, out)? { return Ok(()); }
                // For as long as the statements live.
                let _room = engine::memory::stating(&self.text)?;
                let (statements, texts, deferred) = match sql::parse_in(&self.text, Some(&self.batch.settings.database)) {
                    Ok(statements) => {
                        // Classify each statement by its own text. If the lexical
                        // split disagrees with the parser (BEGIN ATOMIC bodies),
                        // empty texts route every statement through the installer.
                        let texts = sources(&self.text,statements.len()).unwrap_or_default();
                        let texts = if texts.len() == statements.len() { texts }
                            else { vec![String::new(); statements.len()] };
                        (statements, texts, None)
                    }
                    Err(e) => {
                        let (statements, texts, error) = leading(&self.text, &self.batch.settings.database, e)?;
                        (statements, texts, Some(error))
                    }
                };
                if statements.is_empty() {
                    if let Some(error) = deferred { return Err(error.into()); }
                    if self.batch.status == b'I' { self.finish(stream,true, out)?; }
                    wire::put_empty_query_response(out);
                }
                let mut texts = texts.into_iter();
                let multi = statements.len() > 1 || deferred.is_some();
                self.batch.look_ahead(statements.get(1..).unwrap_or_default());
                let mut statements = statements.iter().peekable();
                while let Some(stmt) = statements.next() {
                    self.batch.implicit_block = multi;
                    let result = self.run(stream, out, stmt, &texts.next().unwrap_or_default(), None);
                    self.batch.implicit_block = false;
                    let result = result?;
                    let mut next = 0;
                    let formats = self.simple_formats(stmt);
                    self.emit(stream, out, &result, formats, &mut next, 0, true, statements.peek().is_none() && deferred.is_none())?;
                }
                if let Some(error) = deferred { return Err(error.into()); }
            }
            Frontend::Parse(name, text, types) => {
                self.registry.running(self.batch.settings.pid, &text);
                self.text = self.conforming(text, out)?;
                if name.is_empty() { self.statements.remove(""); }
                let _room = engine::memory::stating(&self.text)?;
                let mut stmts = sql::parse_in(&self.text, Some(&self.batch.settings.database))?;
                if stmts.len() > 1 {
                    return Err(SqlError::new("42601", String::from("cannot insert multiple commands into a prepared statement")).into());
                }
                self.prepare(name, stmts.pop(), &types, None)?;
                wire::put_empty(out, b'1');
            }
            Frontend::Bind(b) => {
                self.bind(b)?;
                wire::put_empty(out, b'2');
            }
            Frontend::Describe(statement, name) => {
                if statement {
                    let p = self.statements.get(&name).cloned().ok_or_else(|| absent(&name))?;
                    let columns = self.columns(&p)?;
                    if let Some(stmt) = p.statement.as_ref().filter(|_| columns.is_some()) { self.check(stmt)?; }
                    wire::put_parameters(out, &p.desc.parameters);
                    describe(out, &columns, &[]);
                } else if let Some(p) = self.portals.get(&name) {
                    describe(out, &p.columns, &p.formats);
                } else {
                    self.describe_cursor(out, &name)?;
                }
            }
            Frontend::Execute(name, limit) => {
                let Some(mut p) = self.portals.remove(&name) else {
                    return self.execute_cursor(stream, out, &name, limit);
                };
                let prepared = &p.prepared;
                // What returned no rows ran as a whole, and can't run again.
                if p.result.as_ref().map_or(false, |r| r.columns.is_none()) {
                    if let Some(stmt) = &prepared.statement { self.check(stmt)?; }
                    let e = SqlError::new("55000", format!("portal \"{}\" cannot be run", name));
                    self.portals.insert(name, p);
                    return Err(e.into());
                }
                self.registry.running(self.batch.settings.pid, &prepared.text);
                // Its memory serves again, unless a huge statement left it behind.
                if self.text.capacity() > 65536 { self.text = String::new(); }
                self.text.clear();
                self.text.push_str(&prepared.text);
                let mut keep = true;
                if let Some(stmt) = &prepared.statement {
                    if p.result.is_none() {
                        let params = Supplied { types: prepared.desc.parameters.as_slice(), values: std::mem::take(&mut p.values), of: Some(&**prepared), form: None };
                        prepared.runs.fetch_add(1,Ordering::Relaxed);
                        self.batch.capture_portal = limit > 0;
                        // These would commit what ran since the last Sync.
                        let pipelined = self.batch.status == b'I' && self.batch.pending();
                        self.batch.implicit_block = pipelined && matches!(stmt, Statement::Maintenance { vacuum: true, .. }
                            | Statement::Routine(_) | Statement::CreateIndex(_) | Statement::DropIndex(..) | Statement::Reindex(_) | Statement::Cluster(_));
                        let mut result = self.run(stream, out, stmt, &prepared.text, Some(params));
                        if let (true, Err(Failure::Sql(e))) = (pipelined, &mut result) {
                            if let Some(what) = e.message.strip_suffix(" cannot run inside a transaction block") {
                                e.message = format!("{} cannot be executed within a pipeline", what);
                            }
                        }
                        self.batch.implicit_block = false;
                        self.batch.capture_portal = false;
                        p.pin = self.batch.portal_pin.take();
                        let result = result?;
                        // DDL may also have run between Bind and Execute.
                        if !matches!(stmt, Statement::Fetch { .. } | Statement::Execute(..)) { prepared.check_columns(&result.columns)?; }
                        p.result = Some(result);
                    }
                    if let Some(result) = &p.result {
                        self.emit(stream, out, result, &p.formats, &mut p.next, limit, false, false)?;
                        if limit == 0 || p.next >= result.rows.len() { p.pin = None; }
                    }
                    keep = !matches!(stmt, Statement::Commit | Statement::Rollback | Statement::Chain(_) | Statement::TwoPhase(sql::TwoPhase::Prepare, _));
                } else {
                    wire::put_empty_query_response(out);
                }
                if keep { self.portals.insert(name, p); }
            }
            Frontend::Close(statement, name) => {
                if statement { self.statements.remove(&name); self.batch.statements().remove(&name); }
                else if self.portals.remove(&name).is_none() { self.batch.cursors().close(&name); }
                wire::put_empty(out, b'3');
            }
            Frontend::FunctionCall(call) => self.function_call(stream, out, call)?,
            Frontend::Sync => {
                self.skip = false;
                if self.batch.status == b'I' { self.finish(stream,true, out)?; }
            }
            Frontend::Flush if self.batch.status == b'I' => self.batch.confirm()?,
            Frontend::Flush | Frontend::CopyDone | Frontend::CopyFail(_) | Frontend::CopyData(_) => {}
            Frontend::Terminate => return Err(Failure::End),
            Frontend::Unknown(tag) => {
                fatal(socket(stream)?, "08P01", &format!("invalid frontend message type {}", tag))?;
                return Err(Failure::End);
            }
        }
        Ok(())
    }

    fn exchange(&mut self, stream: &mut Arc<TcpStream>) -> Response {
        let mut out = socket(stream)?.batch();
        let mut reported = self.batch.settings.reported();
        self.border.done(&out);
        loop {
            if std::mem::take(&mut self.ready) {
                self.ride(stream)?;
                self.idle(stream, &mut out)?;
            }
            // A setting that has changed is for the usual way to report.
            if !self.batch.settings.moved(&reported) && self.keyed(stream, &mut out)? { continue; }
            self.settle();
            let set = self.charset();
            let skip = self.skip;
            // None if the message is skipped until the next Sync.
            let decode = |tag: u8, body: &[u8]| (tag, if skip && tag != b'S' && tag != b'X' { None } else { Some(match set {
                None => wire::decode(tag, body).map_err(Failure::from),
                Some(set) => encoding::request(set, tag, body.to_vec()).map_err(Failure::from)
                    .and_then(|body| wire::decode(tag, &body).map_err(Failure::from)),
            }) });
            let (tag, decoded) = match taken(socket(stream)?, decode)? {
                Some(message) => message,
                None => { let (tag, body) = pieced(socket(stream)?)?; decode(tag, &body) }
            };
            let Some(decoded) = decoded else { continue; };
            self.batch.cancel.store(false, Ordering::Relaxed);
            if self.stopped.load(Ordering::Acquire) { return Err(Failure::End); }
            self.context = None;
            let result = match decoded {
                Ok(msg) => self.dispatch(stream, &mut out, msg),
                Err(e) => Err(e),
            };
            if self.stopped.load(Ordering::Acquire) { return Err(Failure::End); }
            let result = result.and_then(|()| {
                let set = self.charset();
                Ok(self.border.seal(&mut out, set)?)
            });
            let failed = match result {
                Ok(()) => false,
                Err(Failure::Sql(error)) => {
                    let mut error = error;
                    if error.code == "57014" && self.batch.settings.transaction_expired().unwrap_or(false) {
                        socket(stream)?.flush_batch(&mut out,false)?;
                        self.border.done(&out);
                        let (code,message) = engine::TRANSACTION_TIMEOUT;
                        fatal(socket(stream)?,code,message)?;
                        return Err(Failure::End);
                    }
                    if error.code == "57014" && self.batch.settings.expired().unwrap_or(false) {
                        error.message = "canceling statement due to statement timeout".to_string();
                    }
                    let mut error = if self.batch.recoverable() { self.batch.retreat(); error } else {
                        self.finish(stream,false, &mut out).err().unwrap_or(error)
                    };
                    // COPY says where it was after what the error itself says.
                    if let Some(place) = self.context.take() {
                        error.context = Some(match error.context.take() { Some(inner) => format!("{}\n{}", inner, place), None => place });
                    }
                    if self.batch.status == b'T' { self.batch.status = b'E'; }
                    wire::diagnostic(&mut out, b'E', &diagnostic("ERROR", &error, &self.text), error.context.as_deref());
                    let set = self.charset();
                    if let Err(e) = self.border.seal(&mut out, set) {
                        wire::diagnostic(&mut out, b'E', &diagnostic("ERROR", &e, ""), None);
                        self.border.done(&out);
                    }
                    self.skip = !matches!(tag, b'Q' | b'S' | b'F');
                    true
                }
                Err(other) => return Err(other),
            };
            if self.batch.settings.moved(&reported) {
                for (name, value) in self.batch.settings.changes(&reported) {
                    wire::put_parameter_status(&mut out, name, &value);
                }
                reported = self.batch.settings.reported();
            }
            // A setting that the client's encoding can't spell goes unreported.
            let set = self.charset();
            let _ = self.border.seal(&mut out, set);
            let mut delivering = false;
            if matches!(tag, b'Q' | b'S' | b'F') {
                // Outside a transaction block, what has arrived goes out
                // before the client hears that the session is ready.
                if self.batch.status == b'I' { delivering = self.deliver(stream, &mut out)?; }
                // Without a transaction there is no ID to look for.
                let xid = if self.batch.status == b'I' { None } else { self.batch.writer_xid() };
                self.registry.idle(self.batch.settings.pid, self.batch.status, xid,
                    self.batch.settings.application_name());
                wire::put_ready_for_query(&mut out, self.batch.status);
                self.ready = true;
            }
            if failed || matches!(tag, b'Q' | b'S' | b'H' | b'F') || out.len() >= OUTPUT_LIMIT {
                if delivering { socket(stream)?.set_write_timeout(Some(Duration::from_secs(DELIVERY_SECONDS)))?; }
                socket(stream)?.flush_batch(&mut out,false)?;
                self.border.done(&out);
                if delivering { socket(stream)?.set_write_timeout(None)?; }
            }
        }
    }
}

impl Session<'_> {
    /// Wait for the next request under the idle and transaction timeouts.
    /// Without one the read that follows does the waiting, unless the session
    /// listens: then its lookout also wakes it for its mailbox.
    ///
    /// No notification is lost when it arrives as the session goes idle: it
    /// rings the lookout, which remembers that until the next wait.
    fn idle(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>) -> Response {
        let patience = self.batch.settings.patience(self.batch.status != b'I')?;
        let mut waited = Duration::ZERO;
        if let Some(hold) = self.batch.holds_up() {
            let hold = patience.map_or(hold,|(limit,..)| hold.min(limit));
            if hold.is_zero() { if socket(stream)?.buffered() { return Ok(()); } }
            else if socket(stream)?.wait(hold)? { return Ok(()); }
            waited = hold;
            // The next statement tells what went wrong here.
            let _ = self.batch.step_aside();
        }
        let mut slim = false;
        loop {
            let pid = self.batch.settings.pid;
            let mail = if self.batch.listened { self.batch.hub().waiting(pid, self.lookout.as_ref()) } else { notify::Waiting::Never };
            let listening = match mail {
                notify::Waiting::Never => false,
                notify::Waiting::Nothing => true,
                notify::Waiting::Queued if self.batch.status != b'I' => true,
                notify::Waiting::Queued | notify::Waiting::Overflowed => {
                    let mut out = socket(stream)?.batch();
                    self.border.done(&out);
                    self.deliver(stream, &mut out)?;
                    socket(stream)?.set_write_timeout(Some(Duration::from_secs(DELIVERY_SECONDS)))?;
                    socket(stream)?.flush_batch(&mut out,false)?;
                    socket(stream)?.set_write_timeout(None)?;
                    true
                }
            };
            if listening && self.lookout.is_none() {
                self.lookout = Some(Lookout::start(socket(stream)?.watcher()?)?);
                // Mail may have come before the mailbox knew of it.
                continue;
            }
            let left = patience.map(|(limit,..)| limit.saturating_sub(waited));
            if !listening && left.is_none() {
                if socket(stream)?.quiet(quiet_time())? { self.slim(stream, out)?; }
                return Ok(());
            }
            let slice = match left {
                Some(left) if slim || left < quiet_time() => Some(left),
                _ if slim => None,
                _ => Some(quiet_time()),
            };
            if let (true, Some(lookout)) = (listening, &self.lookout) {
                if socket(stream)?.buffered() { return Ok(()); }
                socket(stream)?.steady()?;
                let start = Instant::try_now()?;
                match lookout.wait(slice) {
                    Woken::Client => return Ok(()),
                    Woken::Mail => { waited = waited.saturating_add(start.elapsed()); continue; }
                    Woken::Late => {}
                }
            } else if socket(stream)?.wait(slice.unwrap_or(quiet_time()))? { return Ok(()); }
            waited = waited.saturating_add(slice.unwrap_or_default());
            if !slim { self.slim(stream, out)?; slim = true; }
            if let Some((limit,code,message)) = patience {
                if waited < limit { continue; }
                fatal(socket(stream)?,code,message)?;
                return Err(Failure::End);
            }
        }
    }

    /// Give back what is only kept so that the next statement needn't ask for
    /// it: empty buffers, and the memory that this thread has freed.
    fn slim(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>) -> Response {
        *out = socket(stream)?.batch();
        self.border.done(out);
        self.settle();
        self.text = String::new();
        self.repeated.clear();
        self.again = None;
        self.tally.habit.slim();
        for p in self.statements.values() { p.slim(); }
        socket(stream)?.slim();
        std::alloc::release_kept();
        Ok(())
    }

    /// Append the queued notifications to `out`, and say whether there were
    /// any. A session whose queue overflowed is ended instead.
    fn deliver(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>) -> Result<bool,Failure> {
        let queued = if self.batch.listened { self.batch.hub().drain(self.batch.settings.pid) } else { Some(Vec::new()) };
        let Some(queued) = queued else {
            socket(stream)?.set_write_timeout(Some(Duration::from_secs(DELIVERY_SECONDS)))?;
            socket(stream)?.flush_batch(out,false)?;
            fatal(socket(stream)?,"54000","terminating connection because its notification queue is full")?;
            return Err(Failure::End);
        };
        for n in &queued { wire::put_notification(out, n.sender, &n.channel, &n.payload); }
        let set = self.charset();
        if let Err(e) = self.border.seal(out, set) {
            socket(stream)?.flush_batch(out,false)?;
            fatal(socket(stream)?,e.code,&e.message)?;
            return Err(Failure::End);
        }
        Ok(!queued.is_empty())
    }
}

// Only a running statement shares the socket for a non-consuming
// disconnect probe. The protocol is its sole owner again before I/O.
fn socket(stream:&mut Arc<TcpStream>) -> Result<&mut TcpStream,Failure> {
    Arc::get_mut(stream).ok_or_else(||Failure::Connection(io::Error::from(io::ErrorKind::Other)))
}

fn command(tag: String) -> QueryResult {
    QueryResult { tag, typed_rows: Vec::new(), rows: Vec::new(), columns: None, notices: Vec::new() }
}

pub(super) fn messages(stream: &mut Arc<TcpStream>, shared: &Shared, space: Arc<spaces::Space>, cancel: Arc<AtomicBool>, admin: bool, settings: engine::Settings, database: &str, pid: u32, registry: &Registry, stopped: Arc<AtomicBool>) -> io::Result<()> {
    let mut session = Session { registry, stopped,
        batch: batch::Batch::new(shared, space, cancel, admin), skip: false, ready: true,
        portals: Portals::default(), statements: BTreeMap::new(), chained: None, text: String::new(), context: None,
        border: encoding::Border::default(), spoken: None, repeated: Repeated::new(), again: None, tally: keyed::Tally::default(), lookout: None,
    };
    session.batch.settings = settings;
    session.batch.settings.database = database.to_string();
    session.batch.settings.pid = pid;
    session.tally.join(registry, pid);
    let (own, port) = stream.own_shown()?;
    session.batch.settings.port = i32::from(port);
    session.batch.settings.server_addr = own;
    socket(stream).map_err(|_| io::Error::from(io::ErrorKind::Other))?.read_ahead();
    // Batch::drop aborts on Terminate, EOF and short writes, even in COPY.
    let ended = session.exchange(stream);
    if let Some(lookout) = &session.lookout { lookout.end(); }
    session.leave(stream);
    match ended {
        Err(Failure::Connection(error)) => Err(error),
        _ => Ok(()),
    }
}
