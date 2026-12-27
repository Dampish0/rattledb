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
use super::*;
use engine::{Hit, Point, Settings};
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

/// The value of a parameter of one of the types that a point takes.
fn given(oid: u32, bytes: &[u8], binary: bool, settings: &Settings) -> Option<Value> {
    Some(match (oid, binary) {
        (20, false) => Value::Int8(integer(bytes)?),
        (21, false) => Value::Int2(i16::try_from(integer(bytes)?).ok()?),
        (23, false) => Value::Int4(i32::try_from(integer(bytes)?).ok()?),
        (20, true) => Value::Int8(i64::from_be_bytes(bytes.try_into().ok()?)),
        (21, true) => Value::Int2(i16::from_be_bytes(bytes.try_into().ok()?)),
        (23, true) => Value::Int4(i32::from_be_bytes(bytes.try_into().ok()?)),
        (25 | 1043 | 2950, _) => parameter(oid, bytes, i16::from(binary), settings.clock().ok()?).ok()?,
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

/// How the answer is to look.
struct Asked<'a> {
    /// Whether it begins with the answer to a Bind.
    bound: bool,
    describe: bool,
    results: Codes<'a>,
}

/// Append the answer to all messages but Sync, or to a simple query.
fn answer(out: &mut Vec<u8>, asked: &Asked<'_>, point: &Point, row: Option<&[Value]>, settings: &Settings) -> Option<()> {
    let columns = point.columns().as_ref()?;
    if asked.bound { wire::put_empty(out, b'2'); }
    if asked.describe { describe(out, point.columns(), &asked.results.list()); }
    if let Some(row) = row {
        let start = wire::start_row(out, columns.len());
        for (i, (value, column)) in point.values(row).zip(columns).enumerate() {
            put_value(out, value, column.type_oid, asked.results.binary(i), settings)?;
        }
        wire::end_row(out, start);
    }
    wire::put_command_complete(out, if row.is_some() { "SELECT 1" } else { "SELECT 0" });
    Some(())
}

impl Session<'_> {
    /// Answer the messages before the next Sync if they have arrived with it
    /// and are the read of one row by its key. Anything else stays as it is.
    #[inline(never)] // What it has on the stack isn't there while others run.
    pub(super) fn keyed(&mut self, stream: &mut Arc<TcpStream>, out: &mut Vec<u8>) -> Response {
        if self.skip || self.batch.status != b'I' || self.batch.implicit_block || self.charset().is_some() { return Ok(()); }
        let arrived = match socket(stream)?.arrived() {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let Some(asked) = wire::single(arrived) else { return Ok(()); };
        if self.stopped.load(Ordering::Acquire) { return Ok(()); }
        self.batch.cancel.store(false, Ordering::Relaxed);
        let written = out.len();
        if self.looked_up(&asked, out).is_none() {
            out.truncate(written);
            return Ok(());
        }
        let length = asked.length;
        socket(stream)?.consume(length);
        self.context = None;
        self.portals.clear();
        Ok(())
    }

    fn looked_up(&self, asked: &Single<'_>, out: &mut Vec<u8>) -> Option<()> {
        let p = self.statements.get(asked.statement)?;
        let slot = p.plan.lock().unwrap_or_else(|e| e.into_inner());
        let (footing, kept) = slot.as_ref()?;
        let point = kept.point()?;
        let settings = &self.batch.settings;
        let oids = p.desc.parameters.as_slice();
        let count = point.columns().as_ref()?.len();
        if asked.values.count() != oids.len() || asked.results.count() > 1 && asked.results.count() != count { return None; }
        let mut values = Vec::with_capacity(oids.len());
        for (i, (&oid, bytes)) in oids.iter().zip(asked.values).enumerate() {
            values.push(given(oid, bytes?, asked.formats.binary(i), settings)?);
        }
        p.check_columns(point.columns()).ok()?;
        let how = Asked { bound: true, describe: asked.describe, results: asked.results };
        self.pointed(footing, point, &values, &how, out)?;
        self.registry.running(settings.pid, &p.text);
        p.runs.fetch_add(1, Ordering::Relaxed);
        Some(())
    }

    /// Answer a simple query whose form `p` is and whose constants are
    /// `values`. False if that takes the usual way; then nothing has happened.
    #[inline(never)]
    pub(super) fn simply(&mut self, stream: &Arc<TcpStream>, p: &Prepared, values: &[Value], out: &mut Vec<u8>) -> Result<bool, Failure> {
        if self.batch.status != b'I' || self.batch.implicit_block || self.charset().is_some() { return Ok(false); }
        let written = out.len();
        let found = {
            let slot = p.plan.lock().unwrap_or_else(|e| e.into_inner());
            let how = Asked { bound: false, describe: true, results: Codes::default() };
            match slot.as_ref().and_then(|(footing, kept)| Some((footing, kept.point()?))) {
                Some((footing, point)) => self.pointed(footing, point, values, &how, out),
                None => None,
            }
        };
        if found.is_some() {
            if let Err(e) = self.finish(stream, true, out) {
                out.truncate(written);
                return Err(e.into());
            }
        } else { out.truncate(written); }
        Ok(found.is_some())
    }

    /// Read `point` and append the answer.
    fn pointed(&self, footing: &batch::Footing, point: &Point, values: &[Value], how: &Asked<'_>, out: &mut Vec<u8>) -> Option<()> {
        let settings = &self.batch.settings;
        let image = self.batch.newest(footing, point.table())?;
        let row = match point.read(&image, values) {
            Hit::Unsure => return None,
            Hit::Nothing => None,
            Hit::Row(row) => Some(row),
        };
        drop(image);
        answer(out, how, point, row.as_deref(), settings)?;
        if let Some(db) = self.batch.engine() { db.count_point(point, row.is_some()); }
        Some(())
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
}
