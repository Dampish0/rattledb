//! Calls that queries make once for each row, such as `day + 7` and
//! `date_trunc('month', day)`, without the search through all functions that
//! [`scalar::apply`] is. The outcome is the same.
use super::*;
use eval::seen;
use types::Zone;

#[derive(Clone,Copy)]
enum Work { Add, Sub, Trunc, Part, Extract }

/// What the call is, if it is one of these. Its arguments have the types that
/// the function takes, or are NULL.
fn known(name: &str, a: &Bound, b: &Bound) -> Option<Work> {
    let time = |b: &Bound| b.ty.temporal().is_some();
    let work = match name {
        "+" | "-" if time(a) && (time(b) || b.ty == Type::Int4) || name == "+" && a.ty == Type::Int4 && time(b) =>
            return Some(if name == "+" { Work::Add } else { Work::Sub }),
        "date_trunc" => Work::Trunc,
        "date_part" => Work::Part,
        "extract" => Work::Extract,
        _ => return None,
    };
    (a.ty == Type::Text && time(b)).then_some(work)
}

/// The value of `name(a, b)`, or None if it isn't one of these.
#[inline]
pub(crate) fn call(engine: &Execution, name: &str, args: &[Bound], ty: Type, row: &[Value], aggregates: &[Value]) -> Result<Option<Value>,SqlError> {
    let [a,b] = args else { return Ok(None); };
    if !matches!(name.len(),1 | 7 | 9 | 10) { return Ok(None); }
    let Some(work) = known(name,a,b) else { return Ok(None); };
    let (a,b) = (seen(engine,a,row,aggregates)?,seen(engine,b,row,aggregates)?);
    if let Some(value) = made(work,a.get(),b.get(),ty,engine.engine.settings.zone)? { return Ok(Some(value)); }
    scalar::apply(engine.engine,name,&[a.take(),b.take()],ty).map(Some)
}

/// None if these are other values than one expects.
fn made(work: Work, a: &Value, b: &Value, ty: Type, zone: Zone) -> Result<Option<Value>,SqlError> {
    use Value::*;
    Ok(Some(match (work,a,b) {
        (_,Null,_) | (_,_,Null) => Null,
        (Work::Add,Temporal(x),Int4(n)) | (Work::Add,Int4(n),Temporal(x)) => Temporal(x.add_days(*n)?),
        (Work::Sub,Temporal(x),Int4(n)) => Temporal(x.sub_days(*n)?),
        (Work::Add,Temporal(x),Temporal(y)) => Temporal(x.add(*y,zone)?),
        (Work::Sub,Temporal(x),Temporal(y)) if ty == Type::Int4 => Int4(x.days_since(*y)?),
        (Work::Sub,Temporal(x),Temporal(y)) => Temporal(x.sub(*y,zone)?),
        (Work::Trunc,Text(field),Temporal(x)) => Temporal(if x.isfinite() { x.date_trunc(field,zone)? } else { *x }),
        (Work::Part,Text(field),Temporal(x)) => x.date_part(field,zone)?.map_or(Null,Float8),
        (Work::Extract,Text(field),Temporal(x)) => x.field(field,zone)?.map_or(Ok(Null),scalar::field)?,
        _ => return Ok(None),
    }))
}
