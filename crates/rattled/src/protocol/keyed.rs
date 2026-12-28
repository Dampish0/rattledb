//! A prepared read of one row by its key, from Bind to Sync at once. Such a
//! statement changes nothing and waits for nobody, so it needs no transaction
//! of its own to be set up and taken down: a look into the newest snapshot is
//! all there is to it.
//!
//! This only answers when nothing can be special about the execution. Until
//! then it has written nothing and taken no message, and the usual way starts
//! from the beginning. That way also makes the plan, so a statement comes here
//! from its second execution on, and again after each change of a definition, a
//! right or a setting (`Prepared::plan`).
//!
//! A simple query that the session has sent before with another key
//! (`repeated`) is such an execution too, and comes the same way.
//!
//! Clients that send many executions at a time get all the answers at a time.
use super::*;
use crate::repeated::Form;
use engine::{Hit, List, Point, Settings};
use std::cell::Cell;
use std::sync::atomic::AtomicU64;
use store::{Field, Sight, SnapshotGuard};
use wire::{Codes, Single};

/// Digits as nearly every client writes them. Anything else that an integer
/// may look like goes the usual way.
fn integer(text: &[u8]) -> Option<i64> {
    let (negative, digits) = match text.split_first() { Some((b'-', rest)) => (true, rest), _ => (false, text) };
    if digits.is_empty() || digits.len() > 18 { return None; }
    let mut n = 0i64;
    for d in digits {
        if !d.is_ascii_digit() { return None; }
        n = n.checked_mul(10)?.checked_add(i64::from(d.wrapping_sub(b'0')))?;
    }
    Some(if negative { n.checked_neg()? } else { n })
}

/// The value of a parameter that is a whole number.
fn number(oid: u32, bytes: &[u8], binary: bool) -> Option<i64> {
    Some(match (oid, binary) {
        (20, false) => integer(bytes)?,
        (21, false) => i64::from(i16::try_from(integer(bytes)?).ok()?),
        (23, false) => i64::from(i32::try_from(integer(bytes)?).ok()?),
        (20, true) => i64::from_be_bytes(bytes.try_into().ok()?),
        (21, true) => i64::from(i16::from_be_bytes(bytes.try_into().ok()?)),
        (23, true) => i64::from(i32::from_be_bytes(bytes.try_into().ok()?)),
        _ => return None,
    })
}

/// The whole numbers in an array of the type `oid`, as nearly every client
/// writes them, but for NULL. Anything else goes the usual way.
fn numbers(oid: u32, bytes: &[u8], binary: bool) -> Option<Vec<i64>> {
    let of = match oid { 1005 => 21, 1007 => 23, 1016 => 20, _ => return None };
    let mut all = Vec::new();
    if !binary {
        let inside = bytes.strip_prefix(b"{")?.strip_suffix(b"}")?;
        if inside.is_empty() { return Some(all); }
        for item in inside.split(|b| *b == b',') { if item != b"NULL" { all.push(number(of, item, false)?); } }
        return Some(all);
    }
    // The dimensions, whether there is a NULL, and the type of the elements.
    let word = |at: usize| bytes.get(at..at.checked_add(4)?).and_then(wire::read_u32);
    let (dimensions, nulls) = (word(0)?, word(4)?);
    if dimensions > 1 || nulls > 1 || word(8)? != of { return None; }
    if dimensions == 0 { return if bytes.len() == 12 { Some(all) } else { None }; }
    // How many there are, and the number of the first one. That doesn't matter,
    // but it has to leave room for the others.
    let (count, first) = (word(12)?, word(16)?);
    if first != 1 || count > i32::MAX as u32 - 1 { return None; }
    let mut rest = bytes.get(20..)?;
    for _ in 0..count {
        let (length, after) = rest.split_at_checked(4)?;
        let length = wire::read_u32(length)?;
        rest = after;
        if length == u32::MAX { if nulls == 0 { return None; } else { continue; } }
        let (item, after) = rest.split_at_checked(usize::try_from(length).ok()?)?;
        all.push(number(of, item, true)?);
        rest = after;
    }
    if rest.is_empty() { Some(all) } else { None }
}

/// `n` as a value of the type `oid`.
pub(super) fn valued(oid: u32, n: i64) -> Option<Value> {
    Some(match oid {
        20 => Value::Int8(n),
        21 => Value::Int2(i16::try_from(n).ok()?),
        23 => Value::Int4(i32::try_from(n).ok()?),
        _ => return None,
    })
}

/// The value of a parameter of one of the types that a point takes.
fn given(oid: u32, bytes: &[u8], binary: bool, settings: &Settings) -> Option<Value> {
    Some(match oid {
        20 => Value::Int8(number(oid, bytes, binary)?),
        21 => Value::Int2(i16::try_from(number(oid, bytes, binary)?).ok()?),
        23 => Value::Int4(i32::try_from(number(oid, bytes, binary)?).ok()?),
        25 | 1043 | 2950 => parameter(oid, bytes, i16::from(binary), settings.clock().ok()?).ok()?,
        _ => return None,
    })
}

/// Append an integer as text.
fn put_integer(out: &mut Vec<u8>, n: i64) {
    let mut digits = [0u8; 20];
    let mut left = n.unsigned_abs();
    let mut used = 0usize;
    for slot in digits.iter_mut().rev() {
        *slot = b'0'.wrapping_add((left % 10) as u8);
        left /= 10;
        used = used.saturating_add(1);
        if left == 0 { break; }
    }
    if n < 0 {
        used = used.saturating_add(1);
        if let Some(slot) = digits.len().checked_sub(used).and_then(|at| digits.get_mut(at)) { *slot = b'-'; }
    }
    let from = digits.len().saturating_sub(used);
    wire::put_field(out, digits.get(from..));
}

/// Append `value` as a client gets a column of type `oid`. None if it can't be.
fn put_value(out: &mut Vec<u8>, value: &Value, oid: u32, binary: bool, settings: &Settings) -> Option<()> {
    match (value, oid, binary) {
        (Value::Null, ..) => wire::put_field(out, None),
        (Value::Int2(n), 21, false) => put_integer(out, i64::from(*n)),
        (Value::Int4(n), 23, false) => put_integer(out, i64::from(*n)),
        (Value::Int8(n), 20, false) => put_integer(out, *n),
        (Value::Int2(n), 21, true) => wire::put_field(out, Some(&n.to_be_bytes())),
        (Value::Int4(n), 23, true) => wire::put_field(out, Some(&n.to_be_bytes())),
        (Value::Int8(n), 20, true) => wire::put_field(out, Some(&n.to_be_bytes())),
        (Value::Text(s), 25 | 1043, _) => wire::put_field(out, Some(s.as_bytes())),
        (_, _, false) => wire::put_field(out, Some(settings.format(value)?.as_bytes())),
        // As `binary_field` does it.
        (_, _, true) if types::Type::extended(oid).is_some() => wire::put_field(out, Some(&types::send(value).ok()?)),
        (_, _, true) => wire::put_field(out, Some(&wire::binary::send(oid, &settings.format(value)?).ok()?)),
    }
    Some(())
}

/// The answers that are always the same.
pub(super) const BOUND: &[u8] = b"2\0\0\0\x04";
const FOUND: &[u8] = b"C\0\0\0\x0dSELECT 1\0";
pub(super) const NOTHING: &[u8] = b"C\0\0\0\x0dSELECT 0\0";
pub(super) const READY: &[u8] = b"Z\0\0\0\x05I";

/// `put_value` for what a row holds. False if it is for `put_value`.
#[inline]
fn put_stored(out: &mut Vec<u8>, field: &Field<'_>, oid: u32, binary: bool) -> bool {
    match (field, oid, binary) {
        (Field::Null, ..) => wire::put_field(out, None),
        (Field::Int2(n), 21, false) => put_integer(out, i64::from(*n)),
        (Field::Int4(n), 23, false) => put_integer(out, i64::from(*n)),
        (Field::Int8(n), 20, false) => put_integer(out, *n),
        (Field::Int2(n), 21, true) => wire::put_field(out, Some(&n.to_be_bytes())),
        (Field::Int4(n), 23, true) => wire::put_field(out, Some(&n.to_be_bytes())),
        (Field::Int8(n), 20, true) => wire::put_field(out, Some(&n.to_be_bytes())),
        (Field::Bool(b), 16, false) => wire::put_field(out, Some(if *b { b"t" } else { b"f" })),
        (Field::Bool(b), 16, true) => wire::put_field(out, Some(&[u8::from(*b)])),
        (Field::Text(s), 25 | 1043, _) | (Field::Text(s), 1042, false) => wire::put_field(out, Some(s.as_bytes())),
        _ => return false,
    }
    true
}

/// The description of a point's columns.
pub(super) fn described(point: &Point, results: &Codes<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    describe(&mut out, point.columns(), &results.list());
    out
}

/// The query that a session has sent last, around the number in it by which it
/// looks for a row.
pub(super) struct Again {
    p: Arc<Prepared>,
    before: String,
    after: String,
    /// Whether the number is a `bigint`.
    wide: bool,
}

impl Again {
    pub(super) fn new(form: &Form, text: &str, p: Arc<Prepared>) -> Option<Again> {
        let (before, after, wide) = form.around(text)?;
        Some(Again { p, before, after, wide })
    }

    /// The number, if `text` is this query with any.
    fn number(&self, text: &str) -> Option<i64> {
        let digits = text.strip_prefix(self.before.as_str())?.strip_suffix(self.after.as_str())?.as_bytes();
        if digits.first() == Some(&b'-') { return None; }
        let n = integer(digits)?;
        if i32::try_from(n).is_err() == self.wide { Some(n) } else { None }
    }

    pub(super) fn is(&self, text: &str) -> bool { self.number(text).is_some() }
}

/// The most bytes of rows that the answer to a list of keys has here.
const LONGEST: usize = 1 << 20;

/// How many reads look for their rows at a time.
pub(super) const TOGETHER: usize = 64;

/// One read of a run.
pub(super) struct Want<'a> {
    /// The key.
    pub(super) n: i64,
    text: &'a str,
    /// The bytes of its messages.
    length: usize,
    /// Whether the client is told that the session is ready after it.
    sync: bool,
}

/// What `asked` wants, if its one value is a whole number of type `oid`.
pub(super) fn wanted<'a>(oid: u32, asked: &Single<'_>, text: &'a str) -> Option<Want<'a>> {
    let mut values = asked.values;
    let (Some(Some(bytes)), None) = (values.next(), values.next()) else { return None; };
    Some(Want { n: number(oid, bytes, asked.formats.binary(0))?, text, length: asked.length, sync: asked.sync })
}

/// How the answers of a run begin and look. All are for the same statement and
/// see the same image.
pub(super) struct Manner<'a> {
    pub(super) point: &'a Point,
    pub(super) columns: &'a [Column],
    pub(super) image: &'a SnapshotGuard,
    /// What comes before the row.
    pub(super) lead: [&'a [u8]; 2],
    pub(super) results: Codes<'a>,
}

/// Reads that were answered one after the other.
struct Run<'a> {
    /// The last one's text.
    text: &'a str,
    /// The bytes of their messages.
    used: usize,
    reads: i64,
    found: i64,
    /// Whether the client was told that the session is ready, and whether that
    /// was the last it was told.
    told: bool,
    ready: bool,
    simple: bool,
    /// Which prepared statement ran, if it was only one: its address.
    who: usize,
}

/// What reads by key have yet to tell others: how many there were, and since
/// when the session is idle. To tell it for each would take as long as the
/// read. PostgreSQL's sessions also count for a second before they do.
#[derive(Default)]
pub(super) struct Tally {
    /// The table and the index, how many reads there were in it and how many
    /// found a row, and when the last one was.
    kept: Cell<((u32, u32), i64, i64, i64)>,
    /// The definitions under which the last one was.
    under: Cell<Option<(u64, u64)>>,
    /// When reads were last counted where others see them.
    landed: Cell<i64>,
    /// The statement whose text the registry has, and when it last ran.
    said: Cell<usize>,
    pulse: Arc<AtomicU64>,
    /// Whether a reader could do the session's reads.
    pub(super) habit: rounds::Habit,
}

/// How long reads may go uncounted while more follow, in microseconds.
const UNCOUNTED: i64 = 1_000_000;

impl Tally {
    pub(super) fn join(&self, registry: &Registry, pid: u32) { registry.follow(pid, &self.pulse); }

    pub(super) fn said(&self) -> usize { self.said.get() }

    pub(super) fn pulse(&self) -> Arc<AtomicU64> { self.pulse.clone() }

    /// Note what a reader has done for the session, the last of it at `now`,
    /// once all from before is counted.
    pub(super) fn rode(&self, reads: i64, found: i64, now: i64, under: (u64, u64), place: Option<(u32, u32)>) {
        let Some(place) = place.filter(|_| reads != 0) else { return; };
        self.under.set(Some(under));
        self.kept.set((place, reads, found, now));
        self.landed.set(now);
    }
}

impl<'a> Run<'a> {
    fn new(text: &'a str, simple: bool, who: usize) -> Run<'a> {
        Run { text, used: 0, reads: 0, found: 0, told: false, ready: false, simple, who }
    }

    /// Count one more, and tell the client if the session is ready after it.
    fn add(&mut self, out: &mut Vec<u8>, length: usize, found: bool, ready: bool) {
        self.used = self.used.saturating_add(length);
        self.reads = self.reads.saturating_add(1);
        self.found = self.found.saturating_add(i64::from(found));
        if ready { out.extend_from_slice(READY); }
        self.told |= ready;
        self.ready = ready;
    }
}

impl Session<'_> {
    /// Answer what has arrived as long as it is reads of one row by its key,
    /// and send the answers in one go. A client that sends many at a time so
    /// costs a system call for all of them, not one for each. True if the
    /// client then has the session ready; anything else is for the usual way.
    #[inline(never)] // What it has on the stack isn't there while others run.
    pub(super) fn keyed(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>) -> Result<bool, Failure> {
        // A session that listens hears of notifications before it is ready.
        if self.skip || self.batch.status != b'I' || self.batch.implicit_block || self.batch.listened || self.charset().is_some() { return Ok(false); }
        let mut ready = false;
        loop {
            let arrived = match socket(stream)?.arrived() {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(ready),
                Err(e) => return Err(e.into()),
            };
            if !matches!(arrived.first(), Some(b'B' | b'Q')) || self.stopped.load(Ordering::Acquire) { return Ok(ready); }
            self.batch.cancel.store(false, Ordering::Relaxed);
            let run = self.burst(arrived, out);
            let rest = arrived.get(run.used..).unwrap_or(&[]);
            let cut = wire::cut(rest);
            if run.used != 0 {
                socket(stream)?.consume(run.used);
                self.context = None;
                self.portals.clear();
                if run.simple { self.statements.remove(""); }
                ready = run.ready;
                self.ready = ready;
            } else if !ready { return Ok(false); }
            if run.told {
                socket(stream)?.flush_batch(out, false)?;
                self.border.done(out);
            }
            // The next one is only half there.
            if !cut || !socket(stream)?.more()? { return Ok(ready); }
        }
    }

    /// Answer the reads that `arrived` begins with. Nothing has happened if
    /// `used` of the result is 0.
    fn burst(&self, arrived: &[u8], out: &mut Vec<u8>) -> Run<'static> {
        let mut all = Run::new("", false, 0);
        let Ok(now) = engine::micros() else { return all; };
        let mut text = "";
        while out.len() < OUTPUT_LIMIT {
            let rest = arrived.get(all.used..).unwrap_or(&[]);
            let run = match rest.first() {
                // A simple query drops the statement without a name.
                Some(b'B') if !all.simple || !self.statements.contains_key("") => self.bound(rest, out, now),
                Some(b'Q') => self.asked(rest, out, now),
                _ => None,
            };
            let Some(run) = run else { break; };
            text = run.text;
            all.who = if all.used == 0 || all.who == run.who { run.who } else { 0 };
            all.used = all.used.saturating_add(run.used);
            all.told |= run.told;
            all.ready = run.ready;
            all.simple |= run.simple;
        }
        if all.used != 0 {
            let tally = &self.tally;
            tally.habit.add(all.who != 0 && all.ready && tally.said.get() == all.who, now);
            if all.who != 0 && all.ready && tally.said.get() == all.who { tally.pulse.store(now.max(0) as u64, Ordering::Relaxed); } else {
                let settings = &self.batch.settings;
                self.registry.looked(settings.pid, text, settings.application_name(), all.ready, now);
                tally.said.set(if all.ready { all.who } else { 0 });
            }
        }
        all
    }

    /// Answer executions of the prepared statement that `arrived` begins with.
    /// All of them had arrived before this looks for the newest image and for
    /// locks, so one look is as good for all as one for each.
    fn bound<'a>(&'a self, arrived: &'a [u8], out: &mut Vec<u8>, now: i64) -> Option<Run<'a>> {
        let asked = wire::single(arrived)?;
        let p = self.statements.get(asked.statement)?;
        let slot = p.plan.lock().unwrap_or_else(|e| e.into_inner());
        let (footing, kept) = slot.as_ref()?;
        if let Some(list) = kept.list() { return self.listed(p, footing, list, &asked, out, now); }
        let point = kept.point()?;
        let (statement, describes, results) = (asked.statement, asked.describe, asked.results);
        let own;
        let lead = match results.uniform() {
            _ if !describes => &[][..],
            // Nearly all drivers want all columns alike, and most say so.
            Some(binary) => point.head(binary).get_or_init(|| described(point, &results)),
            None => { own = described(point, &results); own.as_slice() }
        };
        let image = self.batch.newest(footing, point.table())?;
        let how = self.manner(p, &image, point, [BOUND, lead], results)?;
        let mut run = Run::new(&p.text, false, Arc::as_ptr(p).addr());
        let whole = match (p.desc.parameters.as_slice(), point.whole()) { ([oid], Some(0)) => Some(*oid), _ => None };
        let mut next = Some(asked);
        while let (Some(oid), Some(_)) = (whole, next) {
            let mut wants = Vec::new();
            let mut at = run.used;
            while let Some(asked) = next.take_if(|_| wants.len() < TOGETHER) {
                let Some(want) = wanted(oid, &asked, &p.text) else { break; };
                at = at.saturating_add(asked.length);
                // Mostly there is only one, which needs no list.
                if wants.is_empty() && arrived.len() <= at {
                    how.answer(&want, None, oid, &self.batch.settings, &mut run, out);
                    break;
                }
                wants.push(want);
                next = arrived.get(at..).and_then(wire::single).filter(|s| s.statement == statement && s.describe == describes && s.results == results);
            }
            if wants.is_empty() || !how.answers(&wants, oid, &self.batch.settings, &mut run, out) { next = None; }
        }
        if whole.is_none() {
            while let Some(asked) = next {
                let written = out.len();
                let Some(found) = self.execution(&how, &p.desc.parameters, &asked, out) else { out.truncate(written); break; };
                run.add(out, asked.length, found, asked.sync);
                if out.len() >= OUTPUT_LIMIT { break; }
                next = arrived.get(run.used..).and_then(wire::single).filter(|s| s.statement == statement && s.describe == describes && s.results == results);
            }
        }
        self.count(p, footing, point, &run, now)?;
        Some(run)
    }

    /// Answer one execution that reads the rows with a list of keys.
    fn listed<'a>(&self, p: &'a Arc<Prepared>, footing: &batch::Footing, list: &List, asked: &Single<'_>, out: &mut Vec<u8>, now: i64) -> Option<Run<'a>> {
        let oids = p.desc.parameters.as_slice();
        if asked.values.count() != oids.len() { return None; }
        let mut values = asked.values;
        let keys = if let (true, [oid]) = (list.array(), oids) {
            match values.next()? { Some(bytes) => numbers(*oid, bytes, asked.formats.binary(0))?, None => Vec::new() }
        } else {
            let mut given = Vec::with_capacity(oids.len());
            for (i, (oid, bytes)) in oids.iter().zip(values).enumerate() {
                given.push(match bytes { Some(bytes) => Some(number(*oid, bytes, asked.formats.binary(i))?), None => None });
            }
            list.keys(&given)?
        };
        let (point, results) = (list.point(), asked.results);
        let own = if asked.describe { described(point, &results) } else { Vec::new() };
        let image = self.batch.newest(footing, point.table())?;
        let how = self.manner(p, &image, point, [BOUND, own.as_slice()], results)?;
        let written = out.len();
        let Some(found) = how.list(list, keys, &self.batch.settings, out) else { out.truncate(written); return None; };
        let mut run = Run::new(&p.text, false, Arc::as_ptr(p).addr());
        run.add(out, asked.length, false, asked.sync);
        run.found = found;
        self.count(p, footing, point, &run, now)?;
        Some(run)
    }

    /// Answer the simple queries that `arrived` begins with, if they are the
    /// last one with other keys.
    fn asked<'a>(&'a self, arrived: &'a [u8], out: &mut Vec<u8>, now: i64) -> Option<Run<'a>> {
        let again = self.again.as_ref()?;
        let (text, length) = wire::query(arrived)?;
        let mut next = Some((again.number(text)?, text, length));
        if !self.batch.settings.conforms() { return None; }
        let p = &again.p;
        let slot = p.plan.lock().unwrap_or_else(|e| e.into_inner());
        let (footing, kept) = slot.as_ref()?;
        let point = kept.point()?;
        let results = Codes::default();
        let image = self.batch.newest(footing, point.table())?;
        let how = self.manner(p, &image, point, [&[], point.head(false).get_or_init(|| described(point, &results))], results)?;
        let mut run = Run::new(text, true, 0);
        if point.whole() != Some(0) { return None; }
        while next.is_some() {
            let mut wants = Vec::new();
            let mut at = run.used;
            while let Some((n, text, length)) = next.take_if(|_| wants.len() < TOGETHER) {
                let want = Want { n, text, length, sync: true };
                at = at.saturating_add(length);
                if wants.is_empty() && arrived.len() <= at {
                    how.answer(&want, None, if again.wide { 20 } else { 23 }, &self.batch.settings, &mut run, out);
                    break;
                }
                wants.push(want);
                next = arrived.get(at..).and_then(wire::query).and_then(|(text, length)| Some((again.number(text)?, text, length)));
            }
            if wants.is_empty() || !how.answers(&wants, if again.wide { 20 } else { 23 }, &self.batch.settings, &mut run, out) { break; }
        }
        self.count(p, footing, point, &run, now)?;
        Some(run)
    }

    /// What reads by `point` have in common, if they can be answered here.
    fn manner<'a>(&self, p: &Prepared, image: &'a SnapshotGuard, point: &'a Point, lead: [&'a [u8]; 2], results: Codes<'a>) -> Option<Manner<'a>> {
        let columns = point.columns().as_ref()?.as_slice();
        if results.count() > 1 && results.count() != columns.len() { return None; }
        p.check_columns(point.columns()).ok()?;
        Some(Manner { point, columns, image, lead, results })
    }

    /// Append the answer to one execution but for Sync, and say whether there
    /// was a row. After None the usual way has to answer.
    fn execution(&self, how: &Manner<'_>, oids: &[u32], asked: &Single<'_>, out: &mut Vec<u8>) -> Option<bool> {
        if asked.values.count() != oids.len() { return None; }
        let settings = &self.batch.settings;
        let mut values = Vec::with_capacity(oids.len());
        for (i, (&oid, bytes)) in oids.iter().zip(asked.values).enumerate() {
            values.push(given(oid, bytes?, asked.formats.binary(i), settings)?);
        }
        how.read(&values, settings, out)
    }

    /// Count what was read. None if that was nothing.
    fn count(&self, p: &Prepared, footing: &batch::Footing, point: &Point, run: &Run<'_>, now: i64) -> Option<()> {
        let reads = u64::try_from(run.reads).ok().filter(|n| *n != 0)?;
        let (place, landed) = (point.place(), self.tally.landed.get());
        let (mut of, mut all, mut found, _) = self.tally.kept.get();
        if of != place { self.land(); (of, all, found) = (place, 0, 0); }
        self.tally.under.set(Some(footing.definitions()));
        self.tally.kept.set((of, all.saturating_add(run.reads), found.saturating_add(run.found), now));
        if now.saturating_sub(landed).unsigned_abs() >= UNCOUNTED as u64 {
            self.land();
            self.tally.landed.set(now);
        }
        p.ran(reads);
        Some(())
    }

    /// Count what `count` has put aside where others see it.
    pub(super) fn land(&self) {
        let (place, reads, found, now) = self.tally.kept.replace(((0, 0), 0, 0, 0));
        if reads == 0 { return; }
        let Some(db) = self.batch.engine() else { return; };
        // Somebody may have dropped the table since, and its counters with it.
        if self.tally.under.get() == self.batch.generation() || db.counts_point(place) { db.count_point(place, reads, found, now); }
    }

    /// Tell others everything, before the session does something else or stays
    /// idle for long.
    pub(super) fn settle(&self) {
        self.tally.said.set(0);
        self.land();
    }

    /// Answer a simple query whose form `p` is and whose constants are
    /// `values`. False if that takes the usual way; then nothing has happened.
    #[inline(never)]
    pub(super) fn simply(&mut self, p: &Prepared, values: &[Value], out: &mut Vec<u8>) -> bool {
        // Without a transaction there is none to finish either.
        if self.batch.status != b'I' || self.batch.implicit_block || self.charset().is_some() { return false; }
        let written = out.len();
        let done = self.simplified(p, values, out).is_some();
        if !done { out.truncate(written); }
        done
    }

    fn simplified(&self, p: &Prepared, values: &[Value], out: &mut Vec<u8>) -> Option<()> {
        let slot = p.plan.lock().unwrap_or_else(|e| e.into_inner());
        let (footing, kept) = slot.as_ref()?;
        let (point, list) = match kept.list() { Some(list) => (list.point(), Some(list)), None => (kept.point()?, None) };
        let results = Codes::default();
        let image = self.batch.newest(footing, point.table())?;
        let how = self.manner(p, &image, point, [&[], point.head(false).get_or_init(|| described(point, &results))], results)?;
        let found = match list {
            Some(list) => how.list(list, list.named(values)?, &self.batch.settings, out)?,
            None => i64::from(how.read(values, &self.batch.settings, out)?),
        };
        if let Some(db) = self.batch.engine() { db.count_point(point.place(), 1, found, engine::micros().unwrap_or(0)); }
        Some(())
    }
}

impl Manner<'_> {
    pub(super) fn begin(&self, out: &mut Vec<u8>) { for part in self.lead { out.extend_from_slice(part); } }

    /// Answer all of `wants`, whose key is a parameter of type `oid`. False if
    /// the usual way has to go on.
    fn answers<'a>(&self, wants: &[Want<'a>], oid: u32, settings: &Settings, run: &mut Run<'a>, out: &mut Vec<u8>) -> bool {
        // For a single one there is nothing to be gained.
        let sights = if wants.len() < 2 { Vec::new() } else { self.point.sights(self.image, &mut wants.iter().map(|w| w.n)) };
        for (i, want) in wants.iter().enumerate() {
            if !self.answer(want, sights.get(i), oid, settings, run, out) { return false; }
        }
        true
    }

    /// Answer one, whose row may be in `sight`, as `answers` does.
    fn answer<'a>(&self, want: &Want<'a>, sight: Option<&Sight>, oid: u32, settings: &Settings, run: &mut Run<'a>, out: &mut Vec<u8>) -> bool {
        let written = out.len();
        let found = if self.show(want.n, sight, out) { Some(true) } else {
            valued(oid, want.n).and_then(|value| self.read(&[value], settings, out))
        };
        let Some(found) = found else { out.truncate(written); return false; };
        run.add(out, want.length, found, want.sync);
        run.text = want.text;
        out.len() < OUTPUT_LIMIT
    }

    /// Append the row with the key `n`, which may be in `sight`, as it is
    /// stored. False if that can't be: then nothing is appended, and `read`
    /// finds out more.
    pub(super) fn show(&self, n: i64, sight: Option<&Sight>, out: &mut Vec<u8>) -> bool {
        let written = out.len();
        self.begin(out);
        let start = wire::start_row(out, self.columns.len());
        let mut columns = self.columns.iter().enumerate();
        let mut each = |field: Field<'_>| match columns.next() {
            Some((i, column)) => put_stored(out, &field, column.type_oid, self.results.binary(i)),
            None => false,
        };
        let shown = match sight {
            Some(sight) => self.point.show_one(sight, &mut each),
            None => self.point.show(self.image, n, &mut each),
        };
        if shown {
            wire::end_row(out, start);
            out.extend_from_slice(FOUND);
        } else { out.truncate(written); }
        shown
    }

    /// Append the answer for the parameters `values`, and say whether there was
    /// a row.
    fn read(&self, values: &[Value], settings: &Settings, out: &mut Vec<u8>) -> Option<bool> {
        let row = match self.point.read(self.image, values) {
            Hit::Unsure => return None,
            Hit::Nothing => None,
            Hit::Row(row) => Some(row),
        };
        self.begin(out);
        if let Some(row) = &row { self.put(row, settings, out)?; }
        out.extend_from_slice(if row.is_some() { FOUND } else { NOTHING });
        Some(row.is_some())
    }

    /// Append a row of the table.
    fn put(&self, row: &[Value], settings: &Settings, out: &mut Vec<u8>) -> Option<()> {
        let start = wire::start_row(out, self.columns.len());
        for (i, (value, column)) in self.point.values(row).zip(self.columns).enumerate() {
            put_value(out, value, column.type_oid, self.results.binary(i), settings)?;
        }
        wire::end_row(out, start);
        Some(())
    }

    /// Append the answer with all rows that have one of `keys`, and say how
    /// many there are. After None, `out` may have a part of it.
    fn list(&self, list: &List, keys: Vec<i64>, settings: &Settings, out: &mut Vec<u8>) -> Option<i64> {
        self.begin(out);
        let written = out.len();
        // The usual way counts the memory that a long answer takes.
        let found = list.read(self.image, keys, &mut |row| self.put(row, settings, out).is_some() && out.len().saturating_sub(written) <= LONGEST)?;
        wire::put_command_complete(out, &format!("SELECT {found}"));
        i64::try_from(found).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_are_as_the_usual_way_has_them() {
        for n in [0i64, 7, -7, 10, 99, 100, -2147483648, 999999999999999999, -999999999999999999] {
            assert!(integer(n.to_string().as_bytes()) == Some(n), "{}", n);
        }
        for text in ["", "-", "+1", " 1", "1 ", "0x1", "1_0", "1.0", "--1", "9999999999999999999"] {
            assert!(integer(text.as_bytes()).is_none(), "{}", text);
        }
        for n in [0i64, 5, -5, 10, 1234567890, i64::MAX, i64::MIN] {
            let mut out = Vec::new();
            put_integer(&mut out, n);
            let text = n.to_string();
            assert!(out.get(..4) == Some(&(text.len() as u32).to_be_bytes()[..]), "{}", n);
            assert!(out.get(4..) == Some(text.as_bytes()), "{}", n);
        }
    }

    #[test]
    fn arrays_are_as_the_usual_way_has_them() {
        let text = |s: &str| numbers(1007, s.as_bytes(), false);
        assert!(text("{}") == Some(vec![]) && text("{3,-1,NULL,3}") == Some(vec![3, -1, 3]));
        for s in ["", "{", "}", "{1", "1}", "{1,}", "{,1}", "{1, 2}", "{{1}}", "{\"1\"}", "[0:0]={1}", "{null}", "{2147483648}", "{1}}"] { assert!(text(s).is_none(), "{}", s); }
        assert!(numbers(1016, b"{2147483648}", false) == Some(vec![1 << 31]) && numbers(1009, b"{1}", false).is_none());
        let made = |head: [u32; 5], items: &[Option<i16>]| {
            let mut out: Vec<u8> = head.iter().flat_map(|n| n.to_be_bytes()).collect();
            for item in items {
                out.extend_from_slice(&if item.is_some() { 2u32 } else { u32::MAX }.to_be_bytes());
                if let Some(n) = item { out.extend_from_slice(&n.to_be_bytes()); }
            }
            out
        };
        let good = made([1, 1, 21, 3, 1], &[Some(5), None, Some(-6)]);
        assert!(numbers(1005, &good, true) == Some(vec![5, -6]) && numbers(1007, &good, true).is_none());
        for cut in 0..good.len() { assert!(numbers(1005, good.get(..cut).unwrap_or(&[]), true).is_none(), "{}", cut); }
        for bad in [[2, 1, 21, 3, 1], [1, 0, 21, 3, 1], [1, 2, 21, 3, 1], [1, 1, 23, 3, 1], [1, 1, 21, 2, 1], [1, 1, 21, 4, 1], [1, 1, 21, u32::MAX, 1], [1, 1, 21, 3, 0]] {
            assert!(numbers(1005, &made(bad, &[Some(5), None, Some(-6)]), true).is_none(), "{:?}", bad);
        }
        assert!(numbers(1005, good.get(..12).map(|h| [&[0; 8], h.get(8..).unwrap_or(&[])].concat()).unwrap_or_default().as_slice(), true) == Some(vec![]));
    }

    #[test]
    fn stored_values_look_like_others() {
        let settings = Settings::new("");
        for (field, value, oid) in [
            (Field::Null, Value::Null, 23), (Field::Bool(true), Value::Bool(true), 16), (Field::Bool(false), Value::Bool(false), 16),
            (Field::Int2(-3), Value::Int2(-3), 21), (Field::Int4(i32::MIN), Value::Int4(i32::MIN), 23), (Field::Int8(i64::MAX), Value::Int8(i64::MAX), 20),
            (Field::Text("a\u{e9}"), Value::Text("a\u{e9}".into()), 25), (Field::Text(""), Value::Text("".into()), 1043),
        ] {
            for binary in [false, true] {
                let (mut stored, mut usual) = (Vec::new(), Vec::new());
                assert!(put_stored(&mut stored, &field, oid, binary), "{}", oid);
                assert!(put_value(&mut usual, &value, oid, binary, &settings).is_some() && stored == usual, "{}", oid);
            }
        }
        // A number as something else than itself is for the usual way.
        assert!(!put_stored(&mut Vec::new(), &Field::Int4(1), 26, false) && !put_stored(&mut Vec::new(), &Field::Text("x"), 1042, true));
    }

    #[test]
    fn parameters_have_to_fit() {
        for (oid, n, bytes) in [(21, -2i64, &[255u8, 254][..]), (23, 7, &[0, 0, 0, 7]), (20, -1, &[255; 8])] {
            assert!(number(oid, bytes, true) == Some(n) && number(oid, n.to_string().as_bytes(), false) == Some(n), "{}", oid);
            assert!(number(oid, &[0; 3], true).is_none() && valued(oid, n).is_some(), "{}", oid);
        }
        assert!(number(21, b"32768", false).is_none() && number(23, b"2147483648", false).is_none() && number(25, b"1", false).is_none());
        assert!(valued(21, 32768).is_none() && valued(23, 1 << 40).is_none());
    }
}
