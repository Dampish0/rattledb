//! What a condition on one table says of another that it is joined to. In
//! `a.site = 1 AND b.site = a.site` only the rows of `b` with that `site` can
//! be of use, so `b` is read by it too: an index finds them, or at least
//! fewer rows are hashed. Nothing depends on these conditions but which rows
//! are read. The query tests its own as they are written.
use super::*;

/// Of how many equalities in a row a value is passed on at most.
const FAR: usize = 16;

/// The kinds of values for which equal ones are the same: two of one kind that
/// are equal to a third are equal, whatever the types of their columns.
fn sort_of(ty: Type) -> Option<u8> {
    match ty {
        Type::Int2 | Type::Int4 | Type::Int8 => Some(0),
        Type::Uuid => Some(1),
        Type::Date => Some(2),
        _ => None,
    }
}

/// The column that `b` is, perhaps as another whole number, and its type.
fn column(b: &Bound) -> Option<(usize,Type)> {
    let mut b = b;
    while let Kind::Cast { operand, .. } = &b.kind {
        if sort_of(b.ty) != Some(0) || sort_of(operand.ty) != Some(0) { return None; }
        b = operand;
    }
    sort_of(b.ty)?;
    Some((b.kind.column_slot()?,b.ty))
}

/// Whether the value of `b` is passed on to what it is equal to.
pub(super) fn passed(b: &Bound) -> bool { column(b).is_some() }

/// `other` as what a column of type `ty` is equal to. None if no value is.
fn value(engine: &Execution, other: &Bound, ty: Type) -> Option<Bound> {
    let v = access::literal(engine,other,ty)?;
    if other.ty == ty {
        // EXPLAIN shows a value that isn't there yet by its number.
        let there = !matches!(v,Value::Null) || matches!(other.kind,Kind::Param(n) if engine.engine.valueless(n));
        return there.then(|| other.clone());
    }
    if matches!(v,Value::Null) { return None; }
    Some(Bound::new(Kind::Const(v),ty,0))
}

/// The conditions `column = value` that follow from `tests` and from the
/// inner joins of `inputs`, whose columns begin at `ahead`.
fn follow(engine: &Execution, inputs: &[Input], tests: &given::Tests, ahead: usize) -> Vec<Bound> {
    let mut pairs: Vec<[(usize,Type);2]> = Vec::new();
    let mut values: Vec<(usize,Bound)> = Vec::new();
    for (n,t) in tests.all().into_iter().enumerate() {
        let Kind::Cmp(bind::CmpOp::Eq,a,b) = &t.kind else { continue; };
        match (column(a),column(b)) {
            (Some(x),Some(y)) => pairs.push([x,y]),
            (Some((slot,ty)),None) if tests.sure(n) => values.extend(value(engine,b,ty).map(|v| (slot,v))),
            (None,Some((slot,ty))) if tests.sure(n) => values.extend(value(engine,a,ty).map(|v| (slot,v))),
            _ => {}
        }
    }
    if values.is_empty() { return Vec::new(); }
    let mut start = ahead;
    for input in inputs {
        for s in &input.steps {
            // A later join may leave both columns NULL, but none of them then
            // is equal to a value, as one has to be for the query's condition.
            if s.kind != JoinKind::Inner { continue; }
            for t in access::terms(s.on.as_ref()) {
                let Kind::Cmp(bind::CmpOp::Eq,a,b) = &t.kind else { continue; };
                let (Some(x),Some(y)) = (column(a),column(b)) else { continue; };
                pairs.push([(x.0.saturating_add(start),x.1),(y.0.saturating_add(start),y.1)]);
            }
        }
        start = start.saturating_add(input.width);
    }
    let known = values.len();
    for _ in 0..FAR {
        let before = values.len();
        for [x,y] in &pairs {
            if sort_of(x.1) != sort_of(y.1) { continue; }
            for (from,to) in [(x,y),(y,x)] {
                if values.iter().any(|(n,_)| *n == to.0) { continue; }
                let Some(v) = values.iter().find(|(n,_)| *n == from.0).and_then(|(_,v)| value(engine,v,to.1)) else { continue; };
                values.push((to.0,v));
            }
        }
        if values.len() == before { break; }
    }
    let types = |slot: usize| pairs.iter().flatten().find(|(n,_)| *n == slot).map(|(_,ty)| *ty);
    values.into_iter().skip(known).filter_map(|(slot,v)| {
        let column = Bound::new(Kind::Column(slot),types(slot)?,0);
        Some(Bound::new(Kind::Cmp(bind::CmpOp::Eq,Box::new(column),Box::new(v)),Type::Bool,0))
    }).collect()
}

/// [`given::tests`] of the condition on the rows of `inputs`, whose columns
/// begin at `ahead`, and after them what follows for tables that it doesn't
/// name.
pub(super) fn tests<'f>(engine: &Execution, inputs: &[Input], filter: Option<&'f Bound>, total: usize, ahead: usize, outer: &[Value]) -> Result<given::Tests<'f>,SqlError> {
    let mut tests = given::tests(engine,None,filter,total,outer)?;
    if ahead == 0 && matches!(inputs,[one] if one.steps.is_empty()) { return Ok(tests); }
    let more = follow(engine,inputs,&tests,ahead);
    tests.also(more);
    Ok(tests)
}
