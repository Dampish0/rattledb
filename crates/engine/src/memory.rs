//! The memory that statements hold in rows, and the limits on it, so that one
//! statement can't use up the machine and take every session down with it.
//!
//! A [`Meter`] counts for one session's statement and adds to the server's
//! [`Pool`]. The count is an estimate by the size of the values (see
//! [`row_bytes`]). Execution of a statement is a stack, so a finished step
//! gives back what it no longer holds with [`Meter::mark`] and
//! [`Meter::release`]; what stays until the statement ends is [`Meter::keep`]t.

use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicUsize, Ordering};
use types::{SqlError, Type, Value};

/// A statement that holds less than this goes on when the server is full.
const SMALL: usize = 16 * 1024 * 1024;
/// Meters take from the pool in steps, to leave it alone for most rows.
const STEP: usize = 1024 * 1024;
/// The default limit if the machine's memory can't be read.
const UNKNOWN_MACHINE: usize = 4 * 1024 * 1024 * 1024;

/// What all statements of the server hold together.
pub struct Pool {
    used: AtomicUsize,
    limit: OnceLock<usize>,
}

static SERVER: Pool = Pool { used: AtomicUsize::new(0), limit: OnceLock::new() };

impl Pool {
    /// A pool of its own with a given limit, for the tests.
    pub fn new(limit: usize) -> Pool {
        let pool = Pool { used: AtomicUsize::new(0), limit: OnceLock::new() };
        let _ = pool.limit.set(limit);
        pool
    }

    pub fn used(&self) -> usize { self.used.load(Ordering::Relaxed) }

    /// `RATTLEDB_QUERY_MEMORY` in bytes; else half of the machine's or the
    /// container's memory.
    fn limit(&self) -> usize {
        *self.limit.get_or_init(|| configured(std::env::var("RATTLEDB_QUERY_MEMORY").ok().as_deref(),
            store::machine::memory()))
    }
}

pub fn configured(setting: Option<&str>, memory: Option<usize>) -> usize {
    setting.and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0)
        .unwrap_or_else(|| memory.map_or(UNKNOWN_MACHINE, |n| n / 2))
}

/// The bytes of one statement. A statement runs on one thread, so only the
/// pool needs read-modify-write operations.
pub struct Meter {
    pool: &'static Pool,
    /// Given back by `release`.
    held: AtomicUsize,
    /// Given back when the statement ends.
    kept: AtomicUsize,
    /// This meter's share of the pool: at least `held + kept`.
    granted: AtomicUsize,
    /// What all threads of the statement were granted, if several run it.
    statement: Option<Arc<AtomicUsize>>,
}

impl Default for Meter {
    fn default() -> Meter { Meter::of(&SERVER) }
}

impl Drop for Meter {
    fn drop(&mut self) {
        self.pool.used.fetch_sub(self.granted.load(Ordering::Relaxed), Ordering::Relaxed);
    }
}

/// About how many bytes the value of type `ty` takes that reading `s` makes,
/// for the types whose reader builds much more than the text before anyone
/// can count it: many small parts. 0 for the others, and for a short text.
pub(crate) fn read_bytes(ty: Type, s: &str) -> usize {
    // Even the worst text of this length makes a small value.
    if s.len() < 65536 { return 0; }
    match ty.element() {
        Some(Type::Jsonb) => json::weight(s, true),
        None if ty == Type::Jsonb => json::weight(s, false),
        // int2vector has blanks between its elements, and no braces.
        Some(_) => count(s, if s.starts_with(['{', '[']) { b',' } else { b' ' }).saturating_mul(ELEMENT),
        None => match ty {
            Type::Int4Multi | Type::Int8Multi | Type::NumMulti | Type::DateMulti | Type::TsMulti | Type::TstzMulti | Type::Path
                | Type::Polygon | Type::TsVector | Type::Hstore | Type::Snapshot | Type::TxidSnapshot => s.len().saturating_mul(12),
            _ => 0,
        },
    }
}

/// What an element of an array takes while its text is split.
const ELEMENT: usize = 120;

/// From how many bytes on a temporary value counts.
const LARGE: usize = 65536;

/// No text or bytea is longer, so what would be one fails by itself.
const LONGEST: usize = 1 << 30;

/// About what a temporary value takes if that is much, without a look at all
/// its parts: an expression asks for each argument of each call.
#[inline]
pub(crate) fn bulk(value: &Value) -> usize {
    use Value::*;
    let bytes = match value {
        Text(s) | Bpchar(s) | Citext(s) | Xml(s) => s.len(),
        Bytea(b) => b.len(),
        Json(j) => j.as_str().len(),
        Array(_, a) => {
            let n = usize::try_from(a.cardinality()).unwrap_or(0);
            // The others are taken to be like the first one.
            n.saturating_mul(std::mem::size_of::<Option<Value>>().saturating_add(a.unnest().next().map_or(0, |v| v.as_ref().map_or(0, |v| value_bytes(v, 1)))))
        }
        _ => return 0,
    };
    if bytes < LARGE { 0 } else { bytes }
}

/// The large arguments that a call holds together, counted until it is over.
pub(crate) struct Arguments<'a> {
    meter: &'a Meter,
    bytes: usize,
}

impl<'a> Arguments<'a> {
    #[inline]
    pub(crate) fn new(meter: &'a Meter) -> Arguments<'a> { Arguments { meter, bytes: 0 } }

    #[inline]
    pub(crate) fn hold(&mut self, value: &Value) -> Result<(), SqlError> {
        match bulk(value) {
            0 => Ok(()),
            bytes => {
                self.meter.add(bytes)?;
                self.bytes = self.bytes.saturating_add(bytes);
                Ok(())
            }
        }
    }

    pub(crate) fn bytes(&self) -> usize { self.bytes }
}

impl<'a> Drop for Arguments<'a> {
    #[inline]
    fn drop(&mut self) { if self.bytes != 0 { self.meter.sub(self.bytes); } }
}

/// What the call `name(a)` makes, as far as its arguments tell: for functions
/// that make much out of little, and with large arguments (`held` bytes) for
/// all whose result (`ty`) isn't of a fixed size.
pub(crate) fn made_bytes(name: &str, a: &[Value], ty: Type, held: usize) -> usize {
    use Value::*;
    let size = |n: i32| usize::try_from(n).unwrap_or(0);
    let name = name.strip_prefix("#ext").or_else(|| name.strip_prefix("#x:")).unwrap_or(name);
    let bytes = match (name, a) {
        ("repeat", [Text(s) | Bpchar(s), Int4(n)]) => s.len().saturating_mul(size(*n)),
        ("lpad" | "rpad", [_, Int4(n), ..]) => size(*n),
        ("array_fill", [item, Array(_, sizes), ..]) => {
            let mut n = 1usize;
            for d in sizes.unnest() { if let Some(Int4(d)) = d { n = n.saturating_mul(size(*d)); } }
            // More elements than an array may have fail by themselves.
            if n > LONGEST / 8 { return 0; }
            return n.saturating_mul(std::mem::size_of::<Option<Value>>().saturating_add(value_bytes(item, 1)));
        }
        ("format", [Text(f), ..]) => widths(f).saturating_add(if held == 0 { 0 } else { count(f, b'%').saturating_mul(held) }),
        _ if held == 0 => return 0,
        ("replace", [Text(s), Text(from), Text(to)]) if !from.is_empty() && to.len() > from.len() =>
            s.len().saturating_add(s.matches(from.as_str()).count().saturating_mul(to.len())),
        // One character can become 18, which are four bytes each on the way.
        ("normalize", [Text(s), ..]) if !s.is_ascii() => return s.len().saturating_mul(8)
            .saturating_add(s.matches('\u{fdfa}').count().saturating_mul(144)),
        ("hstore", [Array(_, keys), ..]) => return size(keys.cardinality()).saturating_mul(2 * ELEMENT),
        ("array_shuffle" | "array_sample", _) => return held.saturating_mul(2),
        ("array_to_string", [Array(_, items), Text(by), ..]) => held.saturating_add(size(items.cardinality()).saturating_mul(by.len())),
        _ if ty.element().is_some() || ty.is_text() || matches!(ty, Type::Bytea | Type::Json | Type::Jsonb | Type::Xml) => return held,
        _ => 0,
    };
    if bytes < LARGE || bytes > LONGEST { 0 } else { bytes }
}

/// The widths that a format of `format` asks for, all together.
fn widths(format: &str) -> usize {
    let (mut all, mut n, mut inside) = (0usize, 0usize, false);
    for b in format.bytes() {
        match b {
            b'%' => { inside = !inside; n = 0; }
            b'0'..=b'9' if inside => n = n.saturating_mul(10).saturating_add(usize::from(b - b'0')),
            // It was the number of an argument.
            b'$' => n = 0,
            b'-' => {}
            _ => { if inside { all = all.saturating_add(n); } inside = false; n = 0; }
        }
    }
    all
}

/// The rows that a function over a large array or document makes at once.
pub(crate) fn listed_bytes(name: &str, a: &[Value]) -> usize {
    let row = ROW.saturating_add(SLOTS.saturating_mul(std::mem::size_of::<Value>()));
    let entries = match (name, a) {
        ("unnest" | "generate_subscripts", _) => {
            let mut most = 0usize;
            for v in a { if let Value::Array(_, x) = v { most = most.max(usize::try_from(x.cardinality()).unwrap_or(0)); } }
            most
        }
        (_, [Value::Json(j)]) if j.as_str().len() >= LARGE => count(j.as_str(), b','),
        _ => 0,
    };
    if entries < 1024 { 0 } else { entries.saturating_mul(row) }
}

/// What the characters of a text take that a regular expression looks at.
pub(crate) fn scan_bytes(s: &str) -> usize { if s.len() < LARGE { 0 } else { s.len().saturating_mul(6) } }

/// About how many bytes the statements of a long text take once they are read
/// and planned: an item of a list, its comma included, needs much more than
/// its two characters. 0 for texts of less than a megabyte.
pub(crate) fn statement_bytes(text: &str) -> usize {
    if text.len() < STEP { return 0; }
    let first = text.trim_start().get(..6).unwrap_or_default();
    let insert = first.eq_ignore_ascii_case("insert");
    let row = std::mem::size_of::<sql::Select>();
    let (mut quote, mut depth, mut closed, mut bytes) = (None, 0usize, false, 0usize);
    for b in text.bytes() {
        if let Some(q) = quote { if b == q { quote = None; } continue; }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'(' => depth = depth.saturating_add(1),
            b')' => { depth = depth.saturating_sub(1); closed = true; continue; }
            // The rows of an INSERT need no query of their own, and its
            // values are mostly small.
            b',' if insert && depth <= 1 => bytes = bytes.saturating_add(ELEMENT),
            b',' if closed => bytes = bytes.saturating_add(row).saturating_add(2 * ELEMENT),
            b',' => bytes = bytes.saturating_add(2 * ELEMENT),
            _ if b.is_ascii_whitespace() => continue,
            _ => {}
        }
        closed = false;
    }
    bytes
}

/// Fail if there is no room to read the statements in `text`.
pub fn stating(text: &str) -> Result<Option<Meter>, SqlError> { taken(statement_bytes(text)) }

/// The same as `reading` for the binary form of a value.
pub fn receiving(ty: Type, bytes: &[u8]) -> Result<Option<Meter>, SqlError> { taken(received_bytes(ty, bytes)) }

pub(crate) fn received_bytes(ty: Type, bytes: &[u8]) -> usize {
    if bytes.len() < LARGE { return 0; }
    let number = |at: usize| bytes.get(at..at.saturating_add(4)).and_then(|b| <[u8; 4]>::try_from(b).ok()).map_or(0, |b| u32::from_be_bytes(b) as usize);
    if let Some(element) = ty.element() {
        let mut n = 1usize;
        for d in 0..number(0).min(6) { n = n.saturating_mul(number(d.saturating_mul(8).saturating_add(12))); }
        // Each element has its length before it.
        n = n.min(bytes.len() / 4);
        let slot = std::mem::size_of::<Option<Value>>();
        return match element {
            Type::Bool | Type::Int2 | Type::Int4 | Type::Int8 | Type::Float4 | Type::Float8 => n.saturating_mul(slot),
            Type::Jsonb => json::weight_of(bytes, true).saturating_add(n.saturating_mul(slot)),
            _ if element.temporal().is_some() || element == Type::Uuid => n.saturating_mul(slot),
            _ if element.is_text() || matches!(element, Type::Bytea | Type::Numeric | Type::Json) =>
                n.saturating_mul(slot.saturating_add(32)).saturating_add(bytes.len()),
            _ => n.saturating_mul(slot.saturating_add(256)).saturating_add(bytes.len()),
        };
    }
    match ty {
        Type::Jsonb => json::weight_of(bytes, false),
        Type::Hstore => number(0).min(bytes.len() / 8).saturating_mul(2 * ELEMENT).saturating_add(bytes.len()),
        Type::Int4Multi | Type::Int8Multi | Type::NumMulti | Type::DateMulti | Type::TsMulti | Type::TstzMulti =>
            number(0).min(bytes.len() / 5).saturating_mul(2 * ELEMENT),
        Type::TsVector => number(0).min(bytes.len() / 3).saturating_mul(ELEMENT).saturating_add(bytes.len()),
        _ => 0,
    }
}

fn count(s: &str, byte: u8) -> usize { s.bytes().filter(|b| *b == byte).count() }

/// The same for a function that splits its text argument into many parts at
/// once. 0 for the others.
pub(crate) fn split_bytes(name: &str, a: &[Value]) -> usize {
    let long = |v: &Value| matches!(v, Value::Text(s) | Value::Xml(s) if s.len() >= 65536);
    if !a.iter().any(long) { return 0; }
    match (name, a) {
        ("string_to_array" | "string_to_table", [Value::Text(s), by, ..]) => match by {
            Value::Text(by) if by.is_empty() => 0,
            Value::Text(by) => s.matches(by.as_str()).count().saturating_mul(ELEMENT),
            _ => s.len().saturating_mul(ELEMENT),
        },
        // Each tag makes a node, and the text around it another one.
        ("xpath" | "xpath_exists", [_, Value::Xml(s), ..]) => count(s, b'<').saturating_mul(256),
        ("plainto_tsquery" | "phraseto_tsquery" | "websearch_to_tsquery" | "to_tsquery" | "ts_headline" | "ts_debug" | "ts_parse", _) => {
            let mut parts = 0usize;
            for v in a {
                let Value::Text(s) = v else { continue };
                let mut word = false;
                for b in s.bytes() {
                    let now = b.is_ascii_alphanumeric() || !b.is_ascii();
                    if now != word || matches!(b, b'<' | b'-' | b'+' | b'&' | b'/' | b'.') { parts = parts.saturating_add(1); }
                    word = now;
                }
            }
            // A token, what the dictionary makes of it, and both texts.
            parts.saturating_mul(192)
        }
        _ => 0,
    }
}

/// Fail if there is no room to read `s` as a value of type `ty`; for input
/// that is read outside of a statement. The room is taken while the meter lives.
pub fn reading(ty: Type, s: &str) -> Result<Option<Meter>, SqlError> {
    taken(read_bytes(ty, s))
}

/// Room for `bytes` outside of a statement, taken while the meter lives.
fn taken(bytes: usize) -> Result<Option<Meter>, SqlError> {
    match bytes {
        0 => Ok(None),
        bytes => {
            let meter = Meter::default();
            meter.add(bytes)?;
            Ok(Some(meter))
        }
    }
}

/// What a meter held when a nested statement began; dropping it gives back
/// all that was added since, also after an error.
pub struct Scope {
    meter: Arc<Meter>,
    held: usize,
    kept: usize,
}

impl Drop for Scope {
    fn drop(&mut self) { self.meter.restore(self.held, self.kept); }
}

pub fn scope(meter: &Arc<Meter>) -> Scope {
    Scope { meter: meter.clone(), held: meter.mark(), kept: meter.kept.load(Ordering::Relaxed) }
}

impl Meter {
    pub fn of(pool: &'static Pool) -> Meter {
        Meter { pool, held: AtomicUsize::new(0), kept: AtomicUsize::new(0), granted: AtomicUsize::new(0), statement: None }
    }

    /// A meter for each of `n` threads that run a part of this meter's
    /// statement. Its limit holds for them and this one together.
    pub fn divide(&self, n: usize) -> Vec<Meter> {
        let all = Arc::new(AtomicUsize::new(self.total()));
        let mut parts = Vec::new();
        for _ in 0..n {
            let mut part = Meter::of(self.pool);
            part.statement = Some(all.clone());
            parts.push(part);
        }
        parts
    }

    pub fn total(&self) -> usize {
        self.held.load(Ordering::Relaxed).saturating_add(self.kept.load(Ordering::Relaxed))
    }

    pub fn mark(&self) -> usize { self.held.load(Ordering::Relaxed) }

    /// Give back what was added since `mark`, apart from what was kept.
    pub fn release(&self, mark: usize) {
        self.held.store(self.mark().min(mark), Ordering::Relaxed);
        self.shrink();
    }

    /// Fail if a value that a step makes and hands on at once takes too much.
    pub(crate) fn admit(&self, value: &Value) -> Result<(), SqlError> {
        // The value itself is too small to matter.
        if value_bytes(value, 0) == 0 { return Ok(()); }
        let mark = self.mark();
        self.add(row_bytes(std::slice::from_ref(value)))?;
        self.release(mark);
        Ok(())
    }

    /// How much more the statement may take, and the error for taking more.
    pub(crate) fn left(&self) -> (usize, SqlError) {
        let limit = self.pool.limit();
        let most = limit.saturating_sub(limit / 4);
        (most.saturating_sub(self.total()), too_much(most))
    }

    /// Give back `bytes` that a step added and has dropped.
    pub fn sub(&self, bytes: usize) {
        self.held.store(self.mark().saturating_sub(bytes), Ordering::Relaxed);
        self.shrink();
    }

    /// Count bytes that a later `release` can give back.
    #[inline]
    pub fn add(&self, bytes: usize) -> Result<(), SqlError> {
        let held = self.held.load(Ordering::Relaxed).saturating_add(bytes);
        let total = held.saturating_add(self.kept.load(Ordering::Relaxed));
        if total > self.granted.load(Ordering::Relaxed) { self.grow(total)?; }
        self.held.store(held, Ordering::Relaxed);
        Ok(())
    }

    /// Count bytes that stay until the statement ends: a cache of results.
    pub fn keep(&self, bytes: usize) -> Result<(), SqlError> {
        let total = self.total().saturating_add(bytes);
        if total > self.granted.load(Ordering::Relaxed) { self.grow(total)?; }
        self.kept.store(self.kept.load(Ordering::Relaxed).saturating_add(bytes), Ordering::Relaxed);
        Ok(())
    }

    /// Count bytes that the statement holds already, even if that is too much:
    /// the next `add` fails then, also one of 0 bytes.
    pub(crate) fn owe(&self, bytes: usize) {
        if self.keep(bytes).is_err() { self.kept.store(self.kept.load(Ordering::Relaxed).saturating_add(bytes), Ordering::Relaxed); }
    }

    /// The statement ended.
    pub fn clear(&self) { self.restore(0, 0); }

    fn restore(&self, held: usize, kept: usize) {
        self.held.store(self.mark().min(held), Ordering::Relaxed);
        self.kept.store(self.kept.load(Ordering::Relaxed).min(kept), Ordering::Relaxed);
        if self.total() == 0 { self.give_back(0); } else { self.shrink(); }
    }

    fn shrink(&self) {
        let total = self.total();
        if self.granted.load(Ordering::Relaxed) > total.saturating_add(2 * STEP) {
            self.give_back(total.saturating_add(STEP));
        }
    }

    fn give_back(&self, down_to: usize) {
        let granted = self.granted.load(Ordering::Relaxed);
        if granted > down_to {
            self.pool.used.fetch_sub(granted.saturating_sub(down_to), Ordering::Relaxed);
            if let Some(all) = &self.statement { all.fetch_sub(granted.saturating_sub(down_to), Ordering::Relaxed); }
            self.granted.store(down_to, Ordering::Relaxed);
        }
    }

    /// Take enough from the pool for `total` bytes, or say why not.
    fn grow(&self, total: usize) -> Result<(), SqlError> {
        let limit = self.pool.limit();
        let most = limit.saturating_sub(limit / 4);
        let granted = self.granted.load(Ordering::Relaxed);
        let others = self.statement.as_ref().map_or(0, |all| all.load(Ordering::Relaxed).saturating_sub(granted));
        if total.saturating_add(others) > most {
            return Err(too_much(most));
        }
        let mut want = total.saturating_add(STEP - 1) / STEP * STEP;
        want = want.min(most).max(total);
        let more = want.saturating_sub(granted);
        let before = self.pool.used.fetch_add(more, Ordering::Relaxed);
        if before.saturating_add(more) > limit && total > SMALL {
            self.pool.used.fetch_sub(more, Ordering::Relaxed);
            return Err(refused(format!(
                "The statements of all sessions together need more than {} bytes of memory, the limit set by RATTLEDB_QUERY_MEMORY.",
                limit)));
        }
        if let Some(all) = &self.statement { all.fetch_add(more, Ordering::Relaxed); }
        self.granted.store(want, Ordering::Relaxed);
        Ok(())
    }
}

fn too_much(most: usize) -> SqlError {
    refused(format!("The statement needs more than {} bytes of memory, the most for one statement: three quarters of RATTLEDB_QUERY_MEMORY.", most))
}

fn refused(detail: String) -> SqlError {
    SqlError::new("53200", "out of memory".to_string()).with_detail(detail)
}

/// A vector's header where the row is held, and the allocator's part of its
/// buffer.
const ROW: usize = 64;
/// Rows are mostly built by pushing, which starts a buffer for four values.
const SLOTS: usize = 4;

/// The bytes of a heap allocation of `n` bytes, as glibc rounds it.
fn heap(n: usize) -> usize {
    if n == 0 { 0 } else { (n.saturating_add(23) & !15).max(32) }
}

/// An estimate of the memory that a row of values takes. Measured as the
/// server's growth for a million rows of `(int)`, `(int, text)`, `(text)` of
/// 500 bytes and `(numeric)`, it is within 5 % for each.
#[inline]
pub(crate) fn row_bytes(row: &[Value]) -> usize {
    if row.is_empty() { return ROW; }
    let mut bytes = ROW.saturating_add(row.len().max(SLOTS).saturating_mul(std::mem::size_of::<Value>()));
    for value in row {
        // Most rows of most tables are these: not worth a call for each.
        if !matches!(value, Value::Null | Value::Int4(_) | Value::Int8(_) | Value::Bool(_)) {
            bytes = bytes.saturating_add(value_bytes(value, 0));
        }
    }
    bytes
}

pub(crate) fn rows_bytes(rows: &[Vec<Value>]) -> usize {
    rows.iter().fold(0, |n, r| n.saturating_add(row_bytes(r)))
}

/// The same for a row as text, as a result is sent.
pub(crate) fn text_bytes(rows: &[Vec<Option<String>>]) -> usize {
    rows.iter().fold(0, |n, r| r.iter().flatten().fold(
        n.saturating_add(ROW).saturating_add(r.len().saturating_mul(std::mem::size_of::<Option<String>>())),
        |n, s| n.saturating_add(heap(s.len()))))
}

/// What a value holds besides itself.
pub(crate) fn value_bytes(value: &Value, depth: usize) -> usize {
    use Value::*;
    // Values nest no deeper than the types that hold them.
    if depth > 32 { return 0; }
    let inner = depth.saturating_add(1);
    match value {
        Null | Bool(_) | Int2(_) | Int4(_) | Int8(_) | Float4(_) | Float8(_) | Money(_) | Xid(_) | Lsn(_) | Xid8(_) | Tid(..)
        | Temporal(_) | Uuid(_) | Inet(_) | Cidr(_) | Macaddr(_) | Macaddr8(_) => 0,
        Text(s) | Bpchar(s) | Citext(s) | Xml(s) => heap(s.len()),
        Enum(_, _, s) => heap(s.len()),
        Timetz(t) => heap(std::mem::size_of_val(t.as_ref())),
        Ltree(p) => heap(p.as_str().len()),
        Bytea(b) => heap(b.len()),
        Snapshot(_, s) => 64usize.saturating_add(heap(s.xip.len().saturating_mul(8))),
        Bit(b) | Varbit(b) => heap(b.len() / 8 + 1),
        // Most numbers hold their digits themselves. The shared digits of a
        // long one have a header of their own.
        Number(n) if n.digit_count() <= 6 => 0,
        Number(n) => 48usize.saturating_add(heap(n.digit_count().saturating_mul(2))),
        Json(j) => heap(j.as_str().len()),
        Jsonb(j) => heap(std::mem::size_of_val(j.as_ref())).saturating_add(j.heap_bytes()),
        Hstore(h) => h.pairs().iter().fold(0, |n, (k, v)| n.saturating_add(64)
            .saturating_add(heap(k.len())).saturating_add(heap(v.as_ref().map_or(0, String::len)))),
        Array(_, a) => a.unnest().fold(64, |n, item| n.saturating_add(std::mem::size_of::<Option<Value>>())
            .saturating_add(item.as_ref().map_or(0, |v| value_bytes(v, inner)))),
        Record(_, parts, _) => parts.iter().fold(64, |n, part| n.saturating_add(std::mem::size_of::<(types::Type, Value)>())
            .saturating_add(value_bytes(&part.1, inner))),
        SearchRecord(fields) => fields.iter().fold(64, |n, v| n.saturating_add(std::mem::size_of::<Value>())
            .saturating_add(value_bytes(v, inner))),
        // Boxed structures whose parts aren't counted.
        TsVector(_) | TsQuery(_) | JsonPath(_) | Geo(_) | Range(..) | Lquery(_) | Ltxtquery(_) => 512,
    }
}
