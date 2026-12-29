//! Evaluating bound expressions against a row, and computing aggregates.

pub(crate) mod totals;

use std::borrow::Cow;
use std::cmp::Ordering;

use types::{arithmetic, codes, compare, negate, Numeric, SqlError, Type, Value};

use crate::bind::{AggFunc, AggSpec, Bound, CmpOp, Func, Kind};
use crate::SERVER_VERSION;
use crate::memory;

fn overflow() -> SqlError {
    SqlError::new(codes::NUMERIC_VALUE_OUT_OF_RANGE, String::from("value out of range: overflow"))
}

/// Bytes as the characters of the same numbers, for LIKE over bytea.
fn each_byte(bytes: &[u8]) -> String { bytes.iter().map(|&b| char::from(b)).collect() }

pub(crate) fn as_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        _ => None,
    }
}

fn matches_order(op: CmpOp, o: Ordering) -> bool {
    match op {
        CmpOp::Eq => o == Ordering::Equal,
        CmpOp::NotEq => o != Ordering::Equal,
        CmpOp::Lt => o == Ordering::Less,
        CmpOp::LtEq => o != Ordering::Greater,
        CmpOp::Gt => o == Ordering::Greater,
        CmpOp::GtEq => o != Ordering::Less,
    }
}

fn three_valued(value: Option<bool>) -> Value {
    match value {
        Some(b) => Value::Bool(b),
        None => Value::Null,
    }
}

/// A value, or where it is.
pub(crate) enum Seen<'a> { There(&'a Value), Made(Value) }

impl Seen<'_> {
    pub fn get(&self) -> &Value {
        match self { Seen::There(v) => v, Seen::Made(v) => v }
    }

    /// The value to hold on to, which copies it only if it stays elsewhere.
    pub fn take(self) -> Value {
        match self { Seen::There(v) => v.clone(), Seen::Made(v) => v }
    }
}

/// Where the value of `b` is, if nothing has to be computed for it.
#[inline]
pub(crate) fn there<'a>(engine: &crate::Execution, b: &'a Bound, row: &'a [Value]) -> Option<&'a Value> {
    if !engine.missing.is_empty() { return None; }
    match &b.kind {
        Kind::Stable(_,v) | Kind::Const(v) => Some(v),
        Kind::WireColumn(i,_) | Kind::Column(i) => row.get(*i),
        _ => None,
    }
}

/// `eval` for a value that is only looked at, without a copy of one that is
/// there already.
#[inline]
pub(crate) fn seen<'a>(engine: &crate::Execution, b: &'a Bound, row: &'a [Value], aggregates: &[Value]) -> Result<Seen<'a>, SqlError> {
    match there(engine, b, row) {
        Some(v) => Ok(Seen::There(v)),
        None => eval(engine, b, row, aggregates).map(Seen::Made),
    }
}

/// Whether a condition holds for one row. NULL is as good as false here, so
/// what follows a NULL in an AND isn't evaluated: `kind = 'n' AND v::int > 2`
/// never converts the `v` of a row without a kind.
pub(crate) fn holds(engine: &crate::Execution, b: &Bound, row: &[Value], aggregates: &[Value]) -> Result<bool, SqlError> {
    if engine.missing.is_empty() {
        match &b.kind {
            Kind::And(l, r) => return Ok(holds(engine, l, row, aggregates)? && holds(engine, r, row, aggregates)?),
            Kind::Or(l, r) => return Ok(holds(engine, l, row, aggregates)? || holds(engine, r, row, aggregates)?),
            Kind::Not(x) => return fails(engine, x, row, aggregates),
            _ => {}
        }
    }
    Ok(crate::is_true(&eval(engine, b, row, aggregates)?))
}

/// Whether a condition is false for one row, and not NULL.
fn fails(engine: &crate::Execution, b: &Bound, row: &[Value], aggregates: &[Value]) -> Result<bool, SqlError> {
    match &b.kind {
        Kind::And(l, r) => Ok(fails(engine, l, row, aggregates)? || fails(engine, r, row, aggregates)?),
        Kind::Or(l, r) => Ok(fails(engine, l, row, aggregates)? && fails(engine, r, row, aggregates)?),
        Kind::Not(x) => holds(engine, x, row, aggregates),
        _ => Ok(as_bool(&eval(engine, b, row, aggregates)?) == Some(false)),
    }
}

/// Evaluates `b` for one row. `aggregates` holds the finished aggregate values of the query.
pub(crate) fn eval(engine: &crate::Execution, b: &Bound, row: &[Value], aggregates: &[Value]) -> Result<Value, SqlError> {
    if !engine.missing.is_empty() {
        if engine.missing.contains(b) { return Ok(Value::Null); }
        if engine.present.contains(b) {
            // `a + 1` has its value in the set `(a + 1)`, though `a` has none.
            let mut whole = engine.clone();
            whole.missing.clear();
            whole.present.clear();
            return eval(&whole,b,row,aggregates);
        }
    }
    match &b.kind {
        Kind::Extra(i) => Ok(aggregates.iter().rev().nth(*i).cloned().unwrap_or(Value::Null)),
        Kind::Grouping(args) => {
            let mut mask = 0i32;
            for a in args { mask = mask.saturating_mul(2).saturating_add(i32::from(engine.missing.contains(a))); }
            Ok(Value::Int4(mask))
        }
        Kind::TypeOf(arg) => {
            if let Kind::Call(name,args) = &arg.kind {
                if let Some(Ok(id)) = name.strip_prefix("#declared").map(str::parse::<u32>) {
                    for a in args { eval(engine,a,row,aggregates)?; }
                    return Ok(Value::Text(engine.engine.declared_type(arg.ty,id)));
                }
            }
            eval(engine,arg,row,aggregates)?;
            if let Kind::Call(name,_) = &arg.kind {
                if name == "#pseudo2277" { return Ok(Value::Text("anyarray".to_string())); }
                if name == "#pseudo2275" { return Ok(Value::Text("cstring".to_string())); }
            }
            let seen = arg.wire().or_else(|| crate::builtin::wire(arg).map(|w| w.0)
                .filter(|&o| crate::builtin_domains::is_wire(o) || crate::vectors::label(o).is_some()));
            if let Some(name) = seen.and_then(crate::vectors::label) { return Ok(Value::Text(name.to_string())); }
            Ok(Value::Text(match seen {
                Some(2206) => "regtype".to_string(), Some(2249) => "record".to_string(),
                Some(2287) => "record[]".to_string(),
                Some(oid) if crate::builtin_domains::of_wire(oid).is_some() => crate::builtin_domains::of_wire(oid)
                    .and_then(|(id,array)| crate::builtin_domains::full_label(id,array)).unwrap_or_default(),
                _ => engine.engine.type_name(arg.ty),
            }))
        }
        Kind::Call(name,args) if name.starts_with("#json") =>
            crate::json_eval::eval_call(engine,name,args,b.ty,row,aggregates),
        Kind::Call(name,args) => {
            if let Some(value) = crate::quick::call(engine,name,args,b.ty,row,aggregates)? { return Ok(value); }
            let mut values = Vec::with_capacity(args.len());
            let mut held = crate::memory::Arguments::new(&engine.engine.memory);
            for a in args {
                let v = eval(engine,a,row,aggregates)?;
                held.hold(&v)?;
                values.push(v);
            }
            // These make much of little.
            if held.bytes() != 0 || matches!(name.as_str(), "#extarray_fill" | "#extformat") {
                engine.engine.room(crate::memory::made_bytes(name,&values,b.ty,held.bytes()))?;
            }
            if matches!(name.as_str(), "#identity" | "nextval" | "setval" | "currval" | "lastval" | "pg_get_serial_sequence") {
                return engine.engine.counter(name,&values,args.first().map_or(b.pos, |a| a.pos));
            }
            if matches!(name.as_str(), "txid_current"|"pg_current_xact_id"|"txid_current_if_assigned"|"pg_current_xact_id_if_assigned") {
                return engine.engine.current_xid(name);
            }
            if matches!(name.as_str(), "pg_current_snapshot"|"txid_current_snapshot") {
                return engine.engine.current_snapshot(name == "txid_current_snapshot");
            }
            if matches!(name.as_str(), "pg_xact_status"|"txid_status") { return engine.engine.xact_status(values.first()); }
            if name == "#row" {
                let fields = args.iter().zip(values).map(|(a,v)| (if a.ty == Type::Unknown { Type::Text } else { a.ty },v)).collect();
                let row = Value::record(2249,fields,None);
                // Rows in rows can be short here and endless when printed.
                if args.iter().any(|a| matches!(a.ty, Type::Named(_)) || a.ty.element().is_some()) { types::printable(&row)?; }
                return Ok(row);
            }
            if crate::rows::whole_parts(name).is_some() {
                return Ok(crate::rows::whole_value(name,b.ty,values,args.iter().map(|a| a.ty)));
            }
            if let Some(n) = name.strip_prefix("#attr") {
                if let Some(Value::Record(_,fields,_)) = values.first() {
                    return Ok(n.parse::<usize>().ok().and_then(|i| fields.get(i)).map_or(Value::Null,|p| p.1.clone()));
                }
                return Ok(Value::Null);
            }
            if let Some(id) = name.strip_prefix("#domain") {
                let v = values.pop().unwrap_or(Value::Null);
                engine.engine.check_domain(id.parse().map_err(|_| crate::no_transaction())?,&v)?;
                return Ok(v);
            }
            if name.starts_with("#pseudo") { return Ok(Value::Null); }
            if name == "#named" {
                let value = values.first().unwrap_or(&Value::Null);
                return if values.len() > 1 { engine.engine.named_cast(b.ty,value) } else { engine.engine.named_value(b.ty,value) };
            }
            if name.starts_with("#enum_") { return engine.engine.enum_function(name,b.ty,&values); }
            if crate::builtin::signature(name,values.len()).is_some() || name.starts_with("cast_") || name.starts_with("regout_") {
                // Database lookups fail at run time, which PostgreSQL reports
                // without a position.
                let runtime = matches!(name.as_str(), "pg_database_size" | "has_database_privilege" | "set_config" | "current_setting")
                    || name.strip_prefix("cast_").map_or(false,|n| crate::builtin_domains::lookup(n).is_some())
                    || name.starts_with("has_") && name.ends_with("_privilege") || name=="row_security_active"
                    || name.starts_with("pg_event_trigger_") || name.starts_with("brin_")
                    || matches!(name.as_str(), "to_regtype" | "to_regtypemod" | "pg_input_is_valid" | "cast_int2vector" | "cast_oidvector");
                return crate::builtin::apply(engine.engine,name,&values).map_err(|e| if runtime { e } else { e.or_at(b.pos) }).and_then(types::sized);
            }
            crate::scalar::apply(engine.engine,name,&values,b.ty).and_then(types::sized)
        }
        Kind::User(..) => engine.engine.scalar_function(engine, b, row, aggregates),
        Kind::Quantify { left, array, test, all } => {
            let left = eval(engine, left, row, aggregates)?;
            let Value::Array(_, items) = eval(engine, array, row, aggregates)? else { return Ok(Value::Null); };
            let mut unknown = false;
            for item in items.unnest() {
                engine.engine.check_cancel()?;
                match eval(engine, test, &[left.clone(), item.clone().unwrap_or(Value::Null)], &[])? {
                    Value::Bool(found) if found != *all => return Ok(Value::Bool(found)),
                    Value::Null => unknown = true,
                    _ => {}
                }
            }
            Ok(if unknown { Value::Null } else { Value::Bool(*all) })
        }
        Kind::Param(n) => engine.engine.parameter_value(*n, b.pos),
        Kind::Stable(_,v) | Kind::Const(v) => Ok(v.clone()),
        Kind::NumericLiteral(text) => Numeric::parse(text).map(Value::Number),
        Kind::WireColumn(i,_) | Kind::Column(i) => Ok(row.get(*i).cloned().unwrap_or(Value::Null)),
        Kind::OuterAgg(i) => engine.outer.get(*i).cloned().ok_or_else(crate::no_transaction),
        Kind::Agg(i) => Ok(aggregates.get(*i).cloned().unwrap_or(Value::Null)),
        Kind::Cast { operand, truncate, clamped } => {
            let v = eval(engine, operand, row, aggregates)?;
            if b.ty.is_text() && matches!(v, Value::Record(..) | Value::Array(..)) { types::printable(&v)?; }
            match &v {
                Value::Text(s) | Value::Bpchar(s) => engine.engine.weigh_text(b.ty, s)?,
                Value::Json(j) if b.ty == Type::Jsonb => engine.engine.weigh_json(j.as_str())?,
                _ => {}
            }
            let v = if operand.wire().is_some() && b.ty.is_text() {
                engine.engine.settings.format(&v).map(Value::Text).unwrap_or(Value::Null)
            } else if *clamped { types::clamp_in(&v, operand.ty, b.ty, engine.engine.clock()?)?
            } else { types::cast_in(&v, operand.ty, b.ty, engine.engine.clock()?)? };
            Ok(match (v, truncate) {
                (Value::Array(t,a),Some(n)) => crate::arrays::typmod(t,&a,*n,true)?,
                (Value::Number(x), Some(n)) => {
                    let (p,s) = crate::bind::precision(*n);
                    Value::Number(x.coerce(p,s)?)
                }
                (Value::Bpchar(s), Some(n)) => types::bpchar(&s, *n, true)?,
                (Value::Text(s), Some(n)) => Value::Text(s.chars().take(*n).collect()),
                (Value::Bit(s), Some(n)) => Value::Bit(types::fit_bits(&s, *n, false, true)?),
                (Value::Varbit(s), Some(n)) => Value::Varbit(types::fit_bits(&s, *n, true, true)?),
                (Value::Timetz(t), Some(n)) => Value::timetz(types::temporal_modify(&t.0, i32::try_from(*n).unwrap_or(-1))?,t.1),
                (Value::Temporal(t), Some(n)) => Value::Temporal(types::temporal_modify(&t, i32::try_from(*n).unwrap_or(-1))?),
                (v, _) => v,
            })
        }
        Kind::Arith(op, l, r) => {
            let lv = eval(engine, l, row, aggregates)?;
            let rv = eval(engine, r, row, aggregates)?;
            arithmetic(*op, &lv, &rv)
        }
        Kind::Pow(l, r) => {
            let lv = eval(engine, l, row, aggregates)?;
            let rv = eval(engine, r, row, aggregates)?;
            match (lv, rv) {
                (Value::Float8(x), Value::Float8(y)) => power(x, y),
                _ => Ok(Value::Null),
            }
        }
        Kind::Neg(operand) => negate(&eval(engine, operand, row, aggregates)?),
        Kind::Cmp(op, l, r) => {
            let lv = seen(engine, l, row, aggregates)?;
            let rv = seen(engine, r, row, aggregates)?;
            Ok(three_valued(compare(lv.get(), rv.get())?.map(|o| matches_order(*op, o))))
        }
        Kind::ArrayQuery(plan) => {
            let values: Vec<_> = plan.subquery(engine,row,aggregates)?.iter()
                .map(|r| r.first().cloned().unwrap_or(Value::Null)).collect();
            let nested = plan.targets.first().map_or(false,|t| t.bound.ty.element().is_some());
            crate::arrays::construct(b.ty,&values,nested)
        }
        Kind::Scalar(plan) => {
            let result = plan.subquery(engine,row,aggregates)?;
            if result.len() > 1 {
                return Err(SqlError::new("21000", String::from("more than one row returned by a subquery used as an expression")));
            }
            if plan.targets.len() > 1 {
                return Ok(result.first().map_or(Value::Null,|r| Value::record(2249,plan.targets.iter().map(|t| match t.bound.ty {
                    Type::Unknown => Type::Text,
                    ty => ty,
                }).zip(r.iter().cloned()).collect(),None)));
            }
            Ok(result.first().and_then(|r| r.first()).cloned().unwrap_or(Value::Null))
        }
        Kind::Rows { left, test, keys, all, plan } =>
            crate::row_compare::quantified(engine, (left, test, keys, *all), plan.as_deref(), row, aggregates),
        Kind::Exists(plan) => Ok(Value::Bool(plan.exists(engine,row,aggregates)?)),
        Kind::Quantified { left, op, ty, all, plan } => {
            let lhs = eval(engine, left, row, aggregates)?;
            let from = plan.targets.first().map_or(*ty, |t| t.bound.ty);
            let equality = matches!((op, all), (CmpOp::Eq, false) | (CmpOp::NotEq, true));
            if equality && crate::hashing::alike(left.ty,*ty) && !matches!(ty, Type::Named(_)) {
                if let Some(members) = plan.members(engine, from, *ty)? {
                    return Ok(match members.contains(&lhs) {
                        Some(true) => Value::Bool(!*all),
                        Some(false) => Value::Bool(*all),
                        None => Value::Null,
                    });
                }
            }
            let mut answer = Value::Bool(*all);
            for r in plan.subquery(engine,row,aggregates)?.iter() {
                let rhs = types::cast_in(r.first().unwrap_or(&Value::Null), from, *ty, engine.engine.clock()?)?;
                match compare(&lhs, &rhs)? {
                    None => answer = Value::Null,
                    Some(o) if matches_order(*op, o) != *all => return Ok(Value::Bool(!*all)),
                    _ => {}
                }
            }
            Ok(answer)
        }
        Kind::Distinct { left, right, negated } => {
            let lv = eval(engine, left, row, aggregates)?;
            let rv = eval(engine, right, row, aggregates)?;
            let distinct = match (lv.is_null(), rv.is_null()) {
                (true, true) => false,
                (true, false) | (false, true) => true,
                (false, false) => compare(&lv, &rv)? != Some(Ordering::Equal),
            };
            Ok(Value::Bool(distinct != *negated))
        }
        Kind::Concat(l, r) => {
            let mut held = crate::memory::Arguments::new(&engine.engine.memory);
            let lv = eval(engine, l, row, aggregates)?;
            held.hold(&lv)?;
            let rv = eval(engine, r, row, aggregates)?;
            held.hold(&rv)?;
            match (lv, rv) {
                (Value::Text(mut a), Value::Text(c)) => {
                    types::within(a.len().saturating_add(c.len()))?;
                    a.push_str(&c);
                    Ok(Value::Text(a))
                }
                _ => Ok(Value::Null),
            }
        }
        Kind::Not(operand) => {
            let v = eval(engine, operand, row, aggregates)?;
            Ok(three_valued(as_bool(&v).map(|x| !x)))
        }
        Kind::And(l, r) => {
            let lv = as_bool(&eval(engine, l, row, aggregates)?);
            if lv == Some(false) {
                return Ok(Value::Bool(false));
            }
            let rv = as_bool(&eval(engine, r, row, aggregates)?);
            Ok(match (lv, rv) {
                (_, Some(false)) => Value::Bool(false),
                (Some(true), Some(true)) => Value::Bool(true),
                _ => Value::Null,
            })
        }
        Kind::Or(l, r) => {
            let lv = as_bool(&eval(engine, l, row, aggregates)?);
            if lv == Some(true) {
                return Ok(Value::Bool(true));
            }
            let rv = as_bool(&eval(engine, r, row, aggregates)?);
            Ok(match (lv, rv) {
                (_, Some(true)) => Value::Bool(true),
                (Some(false), Some(false)) => Value::Bool(false),
                _ => Value::Null,
            })
        }
        Kind::IsNull { operand, negated } => {
            let v = seen(engine, operand, row, aggregates)?;
            let v = v.get();
            if let Value::Record(_,fields,_) = v {
                return Ok(Value::Bool(fields.iter().all(|(_,f)| f.is_null() != *negated)));
            }
            Ok(Value::Bool(v.is_null() != *negated))
        }
        Kind::IsBool { operand, value, negated } => {
            let v = as_bool(&eval(engine, operand, row, aggregates)?);
            Ok(Value::Bool((v == *value) != *negated))
        }
        Kind::InList { tests, negated, known } =>
            Ok(crate::in_list::evaluate(engine, tests, *known, row, aggregates)?.map_or(Value::Null, |found| Value::Bool(found != *negated))),
        Kind::Like { operand, pattern, escape, negated, case_insensitive } => {
            let v = seen(engine, operand, row, aggregates)?;
            let p = seen(engine, pattern, row, aggregates)?;
            let e = match escape {
                Some(e) => Some(eval(engine, e, row, aggregates)?),
                None => None,
            };
            let (text, pattern) = match (v.get(), p.get()) {
                (Value::Text(t) | Value::Bpchar(t), Value::Text(p)) => (Cow::Borrowed(t.as_str()), Cow::Borrowed(p.as_str())),
                (Value::Bytea(t), Value::Bytea(p)) => (Cow::Owned(each_byte(t)), Cow::Owned(each_byte(p))),
                _ => return Ok(Value::Null),
            };
            let escape = match e {
                Some(Value::Text(s)) => Some(s),
                Some(Value::Bytea(s)) => Some(each_byte(&s)),
                None => None,
                _ => return Ok(Value::Null),
            };
            let matched = regex::like(&text,&pattern,escape.as_deref(),*case_insensitive,|| engine.engine.check_cancel().is_err())?;
            Ok(Value::Bool(matched != *negated))
        }
        Kind::Case { whens, else_result } => {
            for (condition, result) in whens {
                if as_bool(&eval(engine, condition, row, aggregates)?) == Some(true) {
                    return eval(engine, result, row, aggregates);
                }
            }
            match else_result {
                Some(e) => eval(engine, e, row, aggregates),
                None => Ok(Value::Null),
            }
        }
        Kind::Coalesce(args) => {
            for arg in args {
                let v = eval(engine, arg, row, aggregates)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        Kind::Extreme { args, greatest } => {
            let mut best = Value::Null;
            for arg in args {
                let v = eval(engine, arg, row, aggregates)?;
                if v.is_null() {
                    continue;
                }
                let better = match compare(&v, &best)? {
                    None => true,
                    Some(o) => (o == Ordering::Greater) == *greatest && o != Ordering::Equal,
                };
                if better {
                    best = v;
                }
            }
            Ok(best)
        }
        Kind::Once { values, test } => crate::held::evaluate(engine, values, test, row, aggregates),
        Kind::Held(i, _) => crate::held::value(engine, *i),
        Kind::NullIf { value, other } => {
            // PostgreSQL leaves out the other argument of a constant NULL.
            if matches!(value.kind, Kind::Const(Value::Null)) { return Ok(Value::Null); }
            if let Kind::Cast { operand, clamped: true, .. } = &value.kind {
                let v = eval(engine, operand, row, aggregates)?;
                let cast = types::clamp_in(&v, operand.ty, value.ty, engine.engine.clock()?)?;
                let same = compare(&cast, &eval(engine, other, row, aggregates)?)?.map_or(false, |o| matches_order(CmpOp::Eq, o));
                return Ok(if same { Value::Null } else { v });
            }
            let v = eval(engine, value, row, aggregates)?;
            let same = compare(&v, &eval(engine, other, row, aggregates)?)?.map_or(false, |o| matches_order(CmpOp::Eq, o));
            Ok(if same { Value::Null } else { v })
        }
        Kind::Func(func, args) => {
            let mut values = Vec::new();
            let mut held = crate::memory::Arguments::new(&engine.engine.memory);
            for arg in args {
                let v = eval(engine, arg, row, aggregates)?;
                held.hold(&v)?;
                values.push(v);
            }
            use crate::functions::Builtin;
            let name = match func {
                Func::Builtin(Builtin::Repeat) => "repeat",
                Func::Builtin(Builtin::Lpad) => "lpad",
                Func::Builtin(Builtin::Rpad) => "rpad",
                Func::Builtin(Builtin::Replace) if held.bytes() != 0 => "replace",
                _ => "",
            };
            if held.bytes() != 0 || !name.is_empty() {
                engine.engine.room(crate::memory::made_bytes(name, &values, b.ty, held.bytes()))?;
            }
            if let Func::Replication(name) = func {
                return operation(engine.engine, name, &values);
            }
            function(*func, values, &engine.engine.settings).and_then(types::sized)
        }
    }
}

/// The values of `items`, which become one row. The large ones count until
/// it is whole, for they are held together.
pub(crate) fn each<'a>(engine: &crate::Execution, items: impl Iterator<Item = &'a Bound>, row: &[Value], aggregates: &[Value]) -> Result<Vec<Value>, SqlError> {
    let mut held = crate::memory::Arguments::new(&engine.engine.memory);
    let mut values = Vec::with_capacity(items.size_hint().0);
    for b in items {
        let v = eval(engine, b, row, aggregates)?;
        held.hold(&v)?;
        values.push(v);
    }
    Ok(values)
}

/// Keep signal checks and replication administration off the recursive
/// expression evaluation stack.
fn operation(db: &crate::Engine, name: &str, values: &[Value]) -> Result<Value, SqlError> {
    let node = db.replication.as_ref().ok_or_else(crate::no_transaction)?;
    if matches!(name, "pg_cancel_backend" | "pg_terminate_backend") {
        let Some(Value::Int4(pid)) = values.first() else { return Ok(Value::Null); };
        let timeout = match values.get(1) {
            None => 0,
            Some(Value::Int8(t)) if *t >= 0 => *t as u64,
            Some(Value::Null) => return Ok(Value::Null),
            _ => return Err(SqlError::new("22003", "\"timeout\" must not be negative".to_string())),
        };
        let allowed = |oid, admin| db.superuser() || (!admin && !db.sec().admin(oid)
            && (db.sec().has(db.uid(), oid, "usage") || db.sec().has(db.uid(), 4200, "usage")));
        let wait = if *pid as u32 == db.settings.pid { 0 } else { timeout };
        return Ok(Value::Bool(node.sessions.signal(*pid as u32, name == "pg_terminate_backend", wait, &allowed)?));
    }
    if name == "pg_reload_conf" {
        if !db.superuser() { return Err(SqlError::new("42501", "permission denied for function pg_reload_conf".to_string())); }
        return Ok(Value::Bool(node.sessions.reload()));
    }
    if matches!(name, "pg_switch_wal" | "pg_create_restore_point" | "pg_promote" | "pg_create_physical_replication_slot" | "pg_drop_replication_slot")
        && db.tx()?.read_view() {
        db.tx()?.deny();
        return Err(crate::no_transaction());
    }
    node.function(db.store()?, db.superuser(), name, values)
}

pub(crate) fn power(x: f64, y: f64) -> Result<Value, SqlError> {
    if x == 0.0 && y < 0.0 {
        return Err(SqlError::new(
            codes::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            String::from("zero raised to a negative power is undefined"),
        ));
    }
    if x < 0.0 && y.is_finite() && y.floor() != y {
        return Err(SqlError::new(
            codes::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            String::from("a negative number raised to a non-integer power yields a complex result"),
        ));
    }
    let result = x.powf(y);
    if result.is_infinite() && x.is_finite() && y.is_finite() {
        return Err(overflow());
    }
    if result == 0.0 && x != 0.0 && x.is_finite() && y.is_finite() {
        return Err(SqlError::new(codes::NUMERIC_VALUE_OUT_OF_RANGE, String::from("value out of range: underflow")));
    }
    Ok(Value::Float8(result))
}

fn function(func: Func, mut values: Vec<Value>, settings: &crate::Settings) -> Result<Value, SqlError> {
    if let Func::Builtin(f) = func { return crate::functions::apply(f, &values, settings); }
    if func == Func::Version {
        return Ok(Value::Text(format!(
            "PostgreSQL {} on x86_64-pc-linux-gnu, compiled by rattle, 64-bit",
            SERVER_VERSION
        )));
    }
    let v = match values.pop() {
        Some(v) => v,
        None => return Ok(Value::Null),
    };
    match (func, v) {
        (_, Value::Null) => Ok(Value::Null),
        (Func::Lower, Value::Text(s)) => Ok(Value::Text(s.to_ascii_lowercase())),
        (Func::Upper, Value::Text(s)) => Ok(Value::Text(s.to_ascii_uppercase())),
        (Func::Length, Value::Text(s)) => {
            let n = s.chars().count();
            Ok(Value::Int4(i32::try_from(n).unwrap_or(i32::MAX)))
        }
        (Func::Abs, Value::Int4(n)) => n
            .checked_abs()
            .map(Value::Int4)
            .ok_or_else(|| SqlError::new(codes::NUMERIC_VALUE_OUT_OF_RANGE, String::from("integer out of range"))),
        (Func::Abs, Value::Int8(n)) => n
            .checked_abs()
            .map(Value::Int8)
            .ok_or_else(|| SqlError::new(codes::NUMERIC_VALUE_OUT_OF_RANGE, String::from("bigint out of range"))),
        (Func::Abs, Value::Int2(x)) => builtins::numbers::int2("abs",x,0).map(Value::Int2),
        (Func::Abs, Value::Float4(x)) => Ok(Value::Float4(x.abs())),
        (Func::Abs, Value::Float8(f)) => Ok(Value::Float8(f.abs())),
        (Func::Abs, Value::Number(d)) => Ok(Value::Number(d.abs())),
        _ => Ok(Value::Null),
    }
}

/// The values that an aggregate with DISTINCT has had. They are all of one
/// type, so one of the two sets stays empty.
#[derive(Default)]
pub(crate) struct Known {
    whole: columns::Numbers,
    others: std::collections::HashSet<Vec<u8>,crate::hashing::Seed>,
    /// The last value's key, to use its memory again.
    key: Vec<u8>,
}

/// The bytes that a whole number takes in a set.
pub(crate) const WHOLE: usize = 24;

impl Known {
    /// Takes over whole numbers, for one that has nothing yet.
    pub fn adopt(&mut self, numbers: columns::Numbers) { self.whole = numbers; }

    /// The bytes that the pair takes if it is new.
    pub fn add(&mut self, value: &Value, sep: &Value) -> Option<usize> {
        let whole = match value {
            Value::Int2(n) => Some(i64::from(*n)),
            Value::Int4(n) => Some(i64::from(*n)),
            Value::Int8(n) => Some(*n),
            _ => None,
        };
        if let (Some(n),true) = (whole,sep.is_null()) { return self.whole.insert(n).then_some(WHOLE); }
        self.key.clear();
        crate::catalog::encode_key_part(value,&mut self.key);
        crate::catalog::encode_key_part(sep,&mut self.key);
        if self.others.contains(&self.key) { return None; }
        self.others.insert(self.key.clone());
        Some(self.key.len().saturating_add(crate::query::KEY))
    }

    /// Adds another's values. Returns the bytes that those take which both had.
    fn join(&mut self, mut rhs: Known) -> usize {
        if self.others.len() < rhs.others.len() { std::mem::swap(&mut self.others,&mut rhs.others); }
        let mut both = self.whole.join(rhs.whole).saturating_mul(WHOLE);
        for key in rhs.others {
            let bytes = key.len().saturating_add(crate::query::KEY);
            if !self.others.insert(key) { both = both.saturating_add(bytes); }
        }
        both
    }

    fn len(&self) -> i64 { i64::try_from(self.whole.len().saturating_add(self.others.len())).unwrap_or(i64::MAX) }
}

/// Whether DISTINCT makes a difference.
pub(crate) fn unique(spec: &AggSpec) -> bool {
    spec.distinct && !matches!(spec.func,AggFunc::Min | AggFunc::Max | AggFunc::BoolAnd | AggFunc::BoolOr)
}

/// The percentile that this is, if it needs nothing but the plain numbers of
/// its argument, in any order (see [`crate::stats::Values`]).
pub(crate) fn percentile(a: &AggSpec) -> Option<&'static str> {
    let AggFunc::Ordered(op @ ("percentile_cont" | "percentile_disc")) = a.func else { return None; };
    let ([key],Some(arg),Some(direct)) = (a.order.as_slice(),&a.arg,&a.direct) else { return None; };
    let whole = matches!(arg.ty,Type::Int2 | Type::Int4 | Type::Int8 | Type::Date | Type::Timestamp | Type::Timestamptz);
    (a.user.is_none() && !a.distinct && a.separator.is_none() && direct.ty == Type::Float8 && key.bound == *arg
        && (arg.ty == Type::Float8 || op == "percentile_disc" && whole)).then_some(op)
}

/// Whether [`AggState::unite`] can put two halves of it together.
pub(crate) fn merges(a: &AggSpec) -> bool {
    if percentile(a).is_some() { return true; }
    a.user.is_none() && a.order.is_empty() && a.direct.is_none() && (!unique(a) || a.func == AggFunc::Count)
        && matches!(a.func,AggFunc::CountStar | AggFunc::Count | AggFunc::Sum | AggFunc::Avg | AggFunc::Min | AggFunc::Max
            | AggFunc::BoolAnd | AggFunc::BoolOr | AggFunc::Any | AggFunc::Stats(_) | AggFunc::FloatStats(_) | AggFunc::Bits(_))
}

/// What an aggregate that has nothing but a function and a column looks at.
pub(crate) enum Plain { Rows, Column(usize) }

/// How [`AggState::count_in`] steps this aggregate, if it can.
pub(crate) fn plain(a: &AggSpec) -> Option<Plain> {
    if a.user.is_some() || a.filter.is_some() || a.separator.is_some() || a.direct.is_some() || !a.order.is_empty() || unique(a) { return None; }
    match (a.func,&a.arg) {
        (AggFunc::CountStar,_) => Some(Plain::Rows),
        (AggFunc::Count | AggFunc::Sum | AggFunc::Avg | AggFunc::Min | AggFunc::Max,Some(arg)) => match arg.kind {
            Kind::Column(i) | Kind::WireColumn(i,_) => Some(Plain::Column(i)),
            _ => None,
        },
        _ => None,
    }
}

/// The running state of one aggregate.
pub(crate) struct AggState {
    value: Accumulator,
    count: i64,
    seen: Option<Box<Known>>,
    ordered: Vec<crate::stats::Item>,
}

impl AggState {
    pub fn new(spec: &AggSpec) -> AggState {
        AggState { value: Accumulator::new(spec), count: 0, ordered: Vec::new(), seen: None }
    }

    pub fn step(&mut self, engine: &crate::Execution, spec: &AggSpec, row: &[Value], finished: &[Value]) -> Result<(), SqlError> {
        if let Some(f) = &spec.filter {
            if !crate::is_true(seen(engine,f,row,finished)?.get()) { return Ok(()); }
        }
        if let (AggFunc::CountStar,Accumulator::Count(n)) = (spec.func,&mut self.value) {
            *n = n.saturating_add(1);
            return Ok(());
        }
        // Most aggregates only look at the value, so it stays in the row
        // until one has to keep it.
        let value = match &spec.arg {
            Some(arg) => seen(engine, arg, row, finished)?,
            None => Seen::Made(Value::Null),
        };
        if spec.arg.is_some() && value.get().is_null() && !matches!(spec.func,AggFunc::Collect | AggFunc::User | AggFunc::JsonArray(..) | AggFunc::JsonObject(..) | AggFunc::Ordered("rank"|"dense_rank"|"percent_rank"|"cume_dist")) {
            return Ok(());
        }
        let sep = match &spec.separator {
            Some(arg) => seen(engine, arg, row, finished)?,
            None => Seen::Made(Value::Null),
        };
        if unique(spec) {
            match self.seen.get_or_insert_with(Default::default).add(value.get(),sep.get()) {
                Some(bytes) => engine.hold(bytes)?,
                None => return Ok(()),
            }
        }
        if let Accumulator::Values(all) = &mut self.value {
            engine.hold(std::mem::size_of::<f64>())?;
            return all.add(value.get());
        }
        if !spec.order.is_empty() {
            let mut keys = Vec::new();
            for k in &spec.order {
                keys.push(if spec.arg.as_ref() == Some(&k.bound) { value.get().clone() } else { eval(engine,&k.bound,row,finished)? });
            }
            engine.hold(memory::row_bytes(&keys).saturating_add(std::mem::size_of::<crate::stats::Item>())
                .saturating_add(memory::value_bytes(value.get(),0)).saturating_add(memory::value_bytes(sep.get(),0)))?;
            self.ordered.push((keys,value.take(),sep.take()));
            return Ok(());
        }
        // The other states have a size that the input doesn't change.
        if let Accumulator::Collect(..) | Accumulator::Array(..) | Accumulator::Object(..) | Accumulator::Strings(_)
            | Accumulator::Bytes(_) | Accumulator::Ranges(..) | Accumulator::Xml(_) = &self.value {
            let item = if matches!(self.value,Accumulator::Strings(_) | Accumulator::Bytes(_)) { 0 }
                else { std::mem::size_of::<Value>() };
            engine.hold(item.saturating_add(memory::value_bytes(value.get(),0)).saturating_add(memory::value_bytes(sep.get(),0)))?;
        }
        self.add(engine,spec,value,sep)
    }

    /// `step` for an aggregate that is [`plain`], which most are. It doesn't
    /// have to ask for every row what the aggregate hasn't got.
    #[inline]
    pub fn count_in(&mut self, engine: &crate::Execution, spec: &AggSpec, plain: &Plain, row: &[Value]) -> Result<(),SqlError> {
        let Plain::Column(i) = plain else {
            if let Accumulator::Count(n) = &mut self.value { *n = n.saturating_add(1); }
            return Ok(());
        };
        let Some(v) = row.get(*i).filter(|_| engine.missing.is_empty()) else { return self.step(engine,spec,row,&[]); };
        match (&mut self.value,v) {
            (_,Value::Null) => return Ok(()),
            (Accumulator::Count(n),_) => { *n = n.saturating_add(1); return Ok(()); }
            (Accumulator::SumInt(Some(sum)),Value::Int4(x)) => if let Some(next) = sum.checked_add(i64::from(*x)) {
                *sum = next;
                return Ok(());
            },
            (Accumulator::Numbers(a),Value::Number(x)) => return a.add(x),
            _ => {}
        }
        self.add(engine,spec,Seen::There(v),Seen::Made(Value::Null))
    }

    fn add(&mut self, engine: &crate::Execution, spec: &AggSpec, value: Seen, sep: Seen) -> Result<(),SqlError> {
        match &mut self.value {
            Accumulator::User(state) => {
                let (Some(state),Some(call)) = (state.as_mut(),spec.user.as_ref()) else { return Err(crate::scalar::bad()); };
                return state.step(engine,call,value.take());
            }
            Accumulator::Collect(_,a,nested) => {
                if *nested {
                    return a.push_array(match value.get() { Value::Array(_,v) => Some(v.as_ref()), _ => None });
                }
                return a.push(types::arrays::item(value.take()));
            }
            Accumulator::Array(a,_,strict) => {
                if let Some(seen) = strict {
                    *seen = true;
                    if value.get().is_null() { return Ok(()); }
                }
                let datum = engine.engine.datum(value.get())?;
                return a.add(datum.input(value.get()),crate::rows::composite_value(value.get()));
            }
            Accumulator::Object(a,b,strict,seen) => {
                let k = engine.engine.datum(value.get())?;
                let v = engine.engine.datum(sep.get())?;
                let key = k.input(value.get());
                let item = v.input(sep.get());
                if let Some(seen) = seen.as_mut().filter(|_| !matches!(key,json::Input::Null)) {
                    let written = json::Json::build_object(&[key,json::Input::Null])?.as_str().to_string();
                    let quoted = written.strip_prefix('{').and_then(|s| s.strip_suffix(" : null}")).unwrap_or("").to_string();
                    if !seen.insert(quoted.clone()) {
                        let message = if *b { "duplicate JSON object key value".to_string() }
                            else { format!("duplicate JSON object key value: {}",quoted) };
                        return Err(SqlError::new("22030",message));
                    }
                }
                if *strict && sep.get().is_null() && !matches!(key,json::Input::Null) { return Ok(()); }
                return Ok(if *b { a.add_jsonb(key,item)? } else { a.add(key,item)? });
            }
            _ => {}
        }
        if spec.func == AggFunc::Avg && matches!(spec.ty, Type::Float8 | Type::Interval) {
            self.count = self.count.checked_add(1).ok_or_else(overflow)?;
        }
        self.value.add(spec.func, value, sep)
    }

    /// Combine disjoint blocks left to right. Only bounded-size states
    /// participate. A collection must still write every output element.
    pub fn merge(&mut self, spec: &AggSpec, rhs: &AggState) -> Result<(),SqlError> {
        use Accumulator::*;
        self.count = self.count.checked_add(rhs.count).ok_or_else(overflow)?;
        match (&mut self.value,&rhs.value) {
            (Count(a),Count(b)) => *a = a.checked_add(*b).ok_or_else(overflow)?,
            (Numbers(a),Numbers(b)) => a.merge(b)?,
            (FloatStats(_,a),FloatStats(_,b)) => a.merge(b)?,
            (Values(a),Values(b)) => a.join(b),
            (_,SumInt(Some(v))) => self.value.add(spec.func,Seen::Made(Value::Int8(*v)),Seen::Made(Value::Null))?,
            (_,SumFloat(Some(v))) => self.value.add(spec.func,Seen::Made(Value::Float8(*v)),Seen::Made(Value::Null))?,
            (_,Extreme(v) | Fold(_,v)) => self.value.add(spec.func,Seen::There(v),Seen::Made(Value::Null))?,
            (_,SumInt(None) | SumFloat(None)) => {}
            _ => return Err(crate::scalar::bad()),
        }
        Ok(())
    }

    /// The same for counts of distinct values too. Returns the bytes that are
    /// free again.
    pub fn unite(&mut self, spec: &AggSpec, rhs: &mut AggState) -> Result<usize,SqlError> {
        if !unique(spec) { return self.merge(spec,rhs).map(|()| 0); }
        let Some(theirs) = rhs.seen.take() else { return Ok(0); };
        let seen = self.seen.get_or_insert_with(Default::default);
        let both = seen.join(*theirs);
        self.value = Accumulator::Count(seen.len());
        Ok(both)
    }

    /// Read a running prefix without consuming its transition state.
    pub fn current(&self) -> Result<Option<Value>,SqlError> {
        use Accumulator::*;
        Ok(Some(match &self.value {
            Count(n) => Value::Int8(*n),
            SumInt(n) => n.map(Value::Int8).unwrap_or(Value::Null),
            SumFloat(n) => divided(n.map_or(Value::Null,Value::Float8),self.count)?,
            Extreme(v) => v.clone(),
            Fold(_,v) => divided(v.clone(),self.count)?,
            Numbers(a) => a.finish()?.map(Value::Number).unwrap_or(Value::Null),
            FloatStats(op,a) => a.finish(op),
            _ => return Ok(None),
        }))
    }

    /// A running prefix, a user aggregate's included.
    pub fn peek(&self, engine: &crate::Execution, spec: &AggSpec) -> Result<Option<Value>,SqlError> {
        match (&self.value,&spec.user) {
            (Accumulator::User(Some(state)),Some(call)) => state.result(engine,call).map(Some),
            _ => self.current(),
        }
    }

    pub fn finish(mut self, engine: &crate::Execution, spec: &AggSpec, row: &[Value]) -> Result<Value, SqlError> {
        if let (Accumulator::Values(all),AggFunc::Ordered(op)) = (&mut self.value,spec.func) {
            let v = match &spec.direct { Some(b) => eval(engine,b,row,&[])?, None => Value::Null };
            return all.percentile(op,v,spec.arg.as_ref().map_or(Type::Float8,|b| b.ty),spec.order.first().map_or(false,|k| k.descending));
        }
        if !spec.order.is_empty() {
            let mut items = std::mem::take(&mut self.ordered);
            items.sort_by(|a,b| crate::compare_keys(&a.0,&b.0,&spec.order));
            if let AggFunc::Ordered(op) = spec.func {
                let v = match &spec.direct { Some(b) => eval(engine,b,row,&[])?, None => Value::Null };
                return crate::stats::ordered(op,&items,v,&spec.order);
            }
            for (_,v,sep) in items { self.add(engine,spec,Seen::Made(v),Seen::Made(sep))?; }
        }
        if let (Accumulator::User(Some(state)),Some(call)) = (&self.value,&spec.user) {
            return state.result(engine,call);
        }
        let value = self.value.finish()?;
        divided(value,self.count)
    }
}

/// The running sum as `avg(float8)` or `avg(interval)` reports it; other
/// aggregates count no rows.
fn divided(value: Value, count: i64) -> Result<Value,SqlError> {
    Ok(match value {
        // PostgreSQL adds to 0, which makes an average of -0 a plain 0.
        Value::Float8(x) if count != 0 => Value::Float8((x + 0.0) / count as f64),
        Value::Temporal(x) if count != 0 => Value::Temporal(x.div(count as f64)?),
        v => v,
    })
}

/// Makes `best` the value, in the memory that it has where both are texts:
/// in a table in ascending order, each row has a new greatest one.
fn replace(best: &mut Value, value: Seen) {
    if let (Value::Text(old),Seen::There(Value::Text(new))) = (&mut *best,&value) {
        old.clear();
        old.push_str(new);
        return;
    }
    *best = value.take();
}

enum Accumulator {
    Collect(Type,array::ArrayAgg<Value>,bool),
    Ranges(Type,&'static str,Vec<Value>),
    Fold(&'static str,Value),
    Bytes(Option<Vec<u8>>),
    Strings(Option<String>),
    /// The values of `xmlagg`, joined at the end.
    Xml(Vec<String>),
    Count(i64),
    SumInt(Option<i64>),
    Numbers(numeric::Accumulator),
    /// What a percentile picks from.
    Values(crate::stats::Values),
    FloatStats(&'static str,crate::stats::Moments),
    /// The state, jsonb, strict; an empty strict group over rows is `[]`.
    Array(json::ArrayAgg,bool,Option<bool>),
    /// The state, jsonb, strict, and the keys seen where they must differ.
    Object(json::ObjectAgg,bool,bool,Option<std::collections::BTreeSet<String>>),
    SumFloat(Option<f64>),
    Extreme(Value),
    User(Option<crate::aggregate_call::State>),
}

impl Accumulator {
    pub fn new(spec: &AggSpec) -> Accumulator {
        match spec.func {
            AggFunc::User => Accumulator::User(spec.user.as_ref().map(|c| crate::aggregate_call::State::new(c))),
            AggFunc::Collect => Accumulator::Collect(spec.ty,array::ArrayAgg::new(),
                spec.arg.as_ref().map_or(false,|a| a.ty.element().is_some())),
            AggFunc::Ranges(name) => Accumulator::Ranges(spec.ty,name,Vec::new()),
            AggFunc::Bits(op) => Accumulator::Fold(op,Value::Null),
            AggFunc::CountStar | AggFunc::Count => Accumulator::Count(0),
            AggFunc::Ordered(_) => match &spec.arg {
                Some(arg) if percentile(spec).is_some() => Accumulator::Values(crate::stats::Values::of(arg.ty)),
                _ => Accumulator::Extreme(Value::Null),
            },
            AggFunc::FloatStats(op) => Accumulator::FloatStats(op,crate::stats::Moments::default()),
            AggFunc::Stats(op) => Accumulator::Numbers(numeric::Accumulator::new(op)),
            AggFunc::JsonArray(b,strict) => Accumulator::Array(json::ArrayAgg::default(),b,strict.then_some(false)),
            AggFunc::JsonObject(b,strict,unique) => Accumulator::Object(json::ObjectAgg::default(),b,strict,
                unique.then(Default::default)),
            AggFunc::Sum | AggFunc::Avg => match spec.ty {
                Type::Int8 => Accumulator::SumInt(None),
                Type::Float4 | Type::Money | Type::Interval => Accumulator::Fold("+",Value::Null),
                Type::Float8 => Accumulator::SumFloat(None),
                _ => Accumulator::Numbers(numeric::Accumulator::new(
                    if spec.func == AggFunc::Avg { numeric::Aggregate::Avg } else { numeric::Aggregate::Sum })),
            },
            AggFunc::StringAgg if spec.ty == Type::Bytea => Accumulator::Bytes(None),
            AggFunc::StringAgg => Accumulator::Strings(None),
            AggFunc::XmlAgg => Accumulator::Xml(Vec::new()),
            AggFunc::Min | AggFunc::Max | AggFunc::BoolAnd | AggFunc::BoolOr | AggFunc::Any => Accumulator::Extreme(Value::Null),
        }
    }

    /// Adds one row's value of the aggregate's argument (`Null` for `count(*)`).
    pub fn add(&mut self, func: AggFunc, value: Seen, sep: Seen) -> Result<(), SqlError> {
        if func == AggFunc::CountStar {
            if let Accumulator::Count(n) = self {
                *n = n.saturating_add(1);
            }
            return Ok(());
        }
        if value.get().is_null() {
            return Ok(());
        }
        match self {
            Accumulator::Count(n) => *n = n.saturating_add(1),
            Accumulator::SumInt(sum) => {
                let x = match value.get() {
                    Value::Int2(x) => i64::from(*x),
                    Value::Int4(x) => i64::from(*x),
                    Value::Int8(x) => *x,
                    _ => return Ok(()),
                };
                let next = match sum {
                    None => Some(x),
                    Some(s) => match s.checked_add(x) {
                        Some(n) => Some(n),
                        None => {
                            return Err(SqlError::new(
                                codes::NUMERIC_VALUE_OUT_OF_RANGE,
                                String::from("bigint out of range"),
                            ))
                        }
                    },
                };
                *sum = next;
            }
            Accumulator::FloatStats(op,a) => a.add(op,value.take(),sep.take())?,
            Accumulator::Numbers(a) => match value.get() {
                Value::Int2(x) => a.add_i64(i64::from(*x))?,
                Value::Int4(x) => a.add_i64(i64::from(*x))?,
                Value::Int8(x) => a.add_i64(*x)?,
                Value::Number(x) => a.add(x)?,
                _ => {}
            }
            Accumulator::Array(..) | Accumulator::Object(..) => {}
            Accumulator::Values(all) => all.add(value.get())?,
            Accumulator::SumFloat(sum) => {
                let x = match value.get() {
                    Value::Float4(x) => f64::from(*x),
                    Value::Float8(x) => *x,
                    _ => return Ok(()),
                };
                let next = match sum {
                    None => x,
                    Some(s) => {
                        let r = *s + x;
                        if r.is_infinite() && s.is_finite() && x.is_finite() {
                            return Err(overflow());
                        }
                        r
                    }
                };
                *sum = Some(next);
            }
            Accumulator::Collect(..) => {}
            Accumulator::Ranges(_,_,items) => items.push(value.take()),
            Accumulator::Fold(op,v) => {
                *v = if v.is_null() { value.take() } else if let (Value::Temporal(a),Value::Temporal(b),"+") = (&*v,value.get(),*op) {
                    Value::Temporal(a.clone().add(b.clone(),datetime::Zone::UTC)?)
                } else if *op == "+" {
                    arithmetic(types::ArithmeticOp::Add,v,value.get())?
                } else { crate::extras::bits(op,v,value.get())? };
            }
            Accumulator::Bytes(buf) => {
                if let Some(out) = buf {
                    if let Value::Bytea(bytes) = value.get() {
                        let delim = if let Value::Bytea(delim) = sep.get() { delim.as_slice() } else { Default::default() };
                        types::within(out.len().saturating_add(delim.len()).saturating_add(bytes.len()))?;
                        out.extend_from_slice(delim);
                        out.extend_from_slice(bytes);
                    }
                } else if let Value::Bytea(bytes) = value.take() { *buf = Some(bytes); }
            }
            Accumulator::Xml(values) => if let Value::Xml(s) = value.take() { values.push(s); }
            Accumulator::Strings(buf) => {
                if let Some(out) = buf {
                    if let Value::Text(s) = value.get() {
                        if let Value::Text(delim) = sep.get() {
                            types::within(out.len().saturating_add(delim.len()))?;
                            out.push_str(delim);
                        }
                        types::within(out.len().saturating_add(s.len()))?;
                        out.push_str(s);
                    }
                } else if let Value::Text(s) = value.take() { *buf = Some(s); }
            }
            // `AggState` runs these, with the engine.
            Accumulator::User(_) => return Err(crate::scalar::bad()),
            Accumulator::Extreme(best) if func == AggFunc::Any => {
                if best.is_null() { *best = value.take(); }
            }
            Accumulator::Extreme(best) => {
                let greatest = func == AggFunc::Max || func == AggFunc::BoolOr;
                let better = match compare(value.get(), best)? {
                    None => true,
                    Some(o) => o != Ordering::Equal && (o == Ordering::Greater) == greatest,
                };
                if better { replace(best,value); }
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Value,SqlError> {
        Ok(match self {
            Accumulator::Collect(ty,a,_) => match a.finish() {
                Some(x) => Value::Array(ty.element().ok_or_else(crate::scalar::bad)?,std::sync::Arc::new(x)),
                None => Value::Null,
            },
            Accumulator::Bytes(b) => b.map(Value::Bytea).unwrap_or(Value::Null),
            Accumulator::Ranges(t,op,items) => types::spans::call(t,op,&items)?,
            Accumulator::Fold(_,v) => v,
            Accumulator::Count(n) => Value::Int8(n),
            Accumulator::SumInt(s) => s.map(Value::Int8).unwrap_or(Value::Null),
            Accumulator::FloatStats(op,a) => a.finish(op),
            Accumulator::Numbers(s) => s.finish()?.map(Value::Number).unwrap_or(Value::Null),
            Accumulator::Array(a,true,seen) => match a.finish_jsonb()? {
                Some(j) => Value::jsonb(j),
                None if seen == Some(true) => Value::jsonb(json::Jsonb::parse("[]")?),
                None => Value::Null,
            },
            Accumulator::Array(a,false,seen) => match a.finish()? {
                Some(j) => Value::Json(j),
                None if seen == Some(true) => Value::Json(json::Json::parse("[]")?),
                None => Value::Null,
            },
            Accumulator::Object(a,true,..) => a.finish_jsonb()?.map(Value::jsonb).unwrap_or(Value::Null),
            Accumulator::Object(a,false,..) => a.finish()?.map(Value::Json).unwrap_or(Value::Null),
            Accumulator::SumFloat(s) => s.map(Value::Float8).unwrap_or(Value::Null),
            Accumulator::Strings(s) => s.map(Value::Text).unwrap_or(Value::Null),
            Accumulator::Xml(values) => crate::xml_sql::aggregated(&values),
            Accumulator::Extreme(v) => v,
            Accumulator::User(_) | Accumulator::Values(_) => return Err(crate::scalar::bad()),
        })
    }
}
