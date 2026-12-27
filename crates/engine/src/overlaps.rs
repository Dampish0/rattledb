//! `(start, end) OVERLAPS (start, length)`: which of PostgreSQL's thirteen forms the arguments
//! take, and the answer. It isn't strict, as one known end can be enough to tell.

use super::*;
use bind::{implicit_cast, not_exist_function};
use std::cmp::Ordering;

/// What the first and the third argument are, and the lengths that may replace an end.
const POINTS: [(Type, bool); 4] =
    [(Type::Timetz, false), (Type::Timestamptz, true), (Type::Time, true), (Type::Timestamp, true)];

pub(super) fn bind(b: &mut Binder, args: Vec<Bound>, builtin: bool, at: usize) -> Result<Bound, SqlError> {
    let types: Vec<u32> = args.iter().map(|a| a.ty.oid()).collect();
    if let Some(params) = b.engine.and_then(|db| db.builtin_parameters("overlaps", &types)) {
        return scalar::bind(b, "overlaps", args, params, Type::Bool, at);
    }
    let fits = |i: usize, t: Type| args.get(i).is_some_and(|a| a.ty == Type::Unknown || a.ty == t || implicit_cast(a.ty, t));
    let any = args.len() == 4 && POINTS.iter().any(|(t, lengths)| {
        fits(0, *t) && fits(2, *t)
            && (fits(1, *t) || *lengths && fits(1, Type::Interval))
            && (fits(3, *t) || *lengths && fits(3, Type::Interval))
    });
    let name = if builtin { "pg_catalog.overlaps" } else { "overlaps" };
    let mut e = not_exist_function(name, &args, at);
    e.hint = Some(String::from(if any {
        e.code = "42725";
        e.message = e.message.replace("does not exist", "is not unique");
        "Could not choose a best candidate function. You might need to add explicit type casts."
    } else {
        "No function matches the given name and argument types. You might need to add explicit type casts."
    }));
    Err(e)
}

/// A period with its known point first; `None` if it has none.
fn period(start: Value, end: Value) -> Result<Option<(Value, Value)>, SqlError> {
    Ok(match (start.is_null(), end.is_null()) {
        (true, true) => None,
        (true, false) => Some((end, start)),
        (false, false) if types::compare(&start, &end)? == Some(Ordering::Greater) => Some((end, start)),
        _ => Some((start, end)),
    })
}

/// The answer once both starts are known, for the period that starts first and the other start.
fn reaches(end: &Value, start: &Value, other_end: &Value) -> Result<Value, SqlError> {
    if end.is_null() {
        return Ok(Value::Null);
    }
    if types::compare(start, end)? == Some(Ordering::Less) {
        return Ok(Value::Bool(true));
    }
    Ok(if other_end.is_null() { Value::Null } else { Value::Bool(false) })
}

pub(super) fn apply(db: &Engine, args: &[Value]) -> Result<Value, SqlError> {
    let zone = db.settings.zone;
    let end = |start: Option<&Value>, end: Option<&Value>| -> Result<Value, SqlError> {
        Ok(match (start, end) {
            (Some(Value::Temporal(s)), Some(Value::Temporal(step)))
                if step.kind() == types::TimeKind::Interval && s.kind() != types::TimeKind::Interval =>
                Value::Temporal(s.add(*step, zone)?),
            // A length from an unknown start ends nowhere.
            (Some(Value::Null), Some(Value::Temporal(step))) if step.kind() == types::TimeKind::Interval => Value::Null,
            (_, Some(v)) => v.clone(),
            _ => Value::Null,
        })
    };
    let start = |n: usize| args.get(n).cloned().unwrap_or(Value::Null);
    let first = period(start(0), end(args.first(), args.get(1))?)?;
    let second = period(start(2), end(args.get(2), args.get(3))?)?;
    let (Some((s1, e1)), Some((s2, e2))) = (first, second) else { return Ok(Value::Null); };
    match types::compare(&s1, &s2)? {
        Some(Ordering::Greater) => reaches(&e2, &s1, &e1),
        Some(Ordering::Less) => reaches(&e1, &s2, &e2),
        _ if e1.is_null() || e2.is_null() => Ok(Value::Null),
        _ => Ok(Value::Bool(true)),
    }
}
