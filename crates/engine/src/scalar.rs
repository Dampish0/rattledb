//! Resolve overloads before converting unknown strings and parameters.
use super::*;
use bind::{implicit_cast, not_exist_function};
use types::Zone;

type Signature = (Vec<Type>,Type);
type Res<T> = Result<T,SqlError>;

pub(super) fn bind(b: &mut Binder, name: &str, args: Vec<Bound>, params: Vec<Type>, ty: Type, at: usize) -> Res<Bound> {
    for (a,&t) in args.iter().zip(&params) {
        if t != Type::Unknown && a.ty != Type::Unknown && a.ty != t && !implicit_cast(a.ty,t) {
            return Err(not_exist_function(name,&args,at));
        }
    }
    let mut values = Vec::new();
    for (i,a) in args.into_iter().enumerate() {
        values.push(match params.get(i) {
            None | Some(Type::Unknown) => a,
            Some(&t) => b.coerce_implicit(a,t)?,
        });
    }
    Ok(Bound::new(Kind::Call(name.to_string(),values),ty,at))
}

pub(super) fn operator(op: &str, a: Type, b: Type) -> Option<Signature> {
    use Type::*;
    // Most conditions compare, and none of these is below.
    if matches!(op,"=" | "<" | ">" | "<=" | ">=" | "<>") { return None; }
    let same = |t| (vec![a,b],t);
    Some(match (op,a,b) {
        ("~" | "~*" | "!~" | "!~*",_,_) => (vec![Text,Text],Bool),
        ("->" | "->>" | "#>" | "#>>",Json | Jsonb,_) => {
            let key = if op.starts_with('#') { Array(25) } else if b == Int4 { Int4 } else { Text };
            (vec![a,key],if op.ends_with(">>") { Text } else { a })
        }
        ("@>" | "<@",_,_) => (vec![Jsonb,Jsonb],Bool),
        ("?",_,_) => (vec![Jsonb,Text],Bool),
        ("?|" | "?&",_,_) => (vec![Jsonb,Array(25)],Bool),
        ("@?" | "@@",_,_) => (vec![Jsonb,JsonPath],Bool),
        ("#-",_,_) => (vec![Jsonb,Array(25)],Jsonb),
        ("||",Jsonb,Jsonb | Unknown) | ("||",Unknown,Jsonb) => (vec![Jsonb,Jsonb],Jsonb),
        ("-",Jsonb,_) => (vec![Jsonb,if matches!(b,Int4 | Array(25)) { b } else { Text }],Jsonb),
        ("+" | "-",Date,Int4) | ("+",Int4,Date) => same(Date),
        ("+",Date,Time) | ("+",Time,Date) => same(Timestamp),
        ("-",Date,Date) => same(Int4),
        ("-",Time,Time) => same(Interval),
        ("-",Date | Timestamp | Timestamptz,Date | Timestamp | Timestamptz) => {
            let t = if a == Timestamptz || b == Timestamptz { Timestamptz } else { Timestamp };
            (vec![t,t],Interval)
        }
        ("+",Date,Timetz) | ("+",Timetz,Date) => same(Timestamptz),
        // A time counts as an interval where only that has an operator.
        ("+" | "-",Timestamp | Timestamptz | Timetz,Time) => (vec![a,Interval],a),
        ("+",Time,Timestamp | Timestamptz | Timetz) => (vec![Interval,b],b),
        ("-",Date,Time) => (vec![a,Interval],Timestamp),
        ("-",Interval,Time) => (vec![a,Interval],a),
        ("*" | "/",Time,_) if b.is_numeric() || b == Unknown => (vec![Interval,Float8],Interval),
        ("*",_,Time) if a.is_numeric() || a == Unknown => (vec![Float8,Interval],Interval),
        ("+" | "-",Timetz,Interval) => same(Timetz),
        ("+",Interval,Timetz) => same(Timetz),
        ("+",Time | Timetz | Timestamp | Timestamptz,Unknown) => (vec![a,Interval],a),
        ("+",Unknown,Time | Timetz | Timestamp | Timestamptz) => (vec![Interval,b],b),
        ("-",Timetz,Unknown) => (vec![a,Interval],a),
        // Otherwise an untyped literal takes the type of the other side.
        ("-",Date,Unknown) | ("-",Unknown,Date) => (vec![Date,Date],Int4),
        ("-",Time | Timestamp | Timestamptz,Unknown) => (vec![a,a],Interval),
        ("-",Unknown,Time | Timestamp | Timestamptz) => (vec![b,b],Interval),
        ("+" | "-",Interval,Unknown) | ("+" | "-",Unknown,Interval) => (vec![Interval,Interval],Interval),
        ("+" | "-",_,Interval) if a.temporal().is_some() => same(if a == Date { Timestamp } else { a }),
        ("+",Interval,_) if b.temporal().is_some() => same(if b == Date { Timestamp } else { b }),
        ("*" | "/",Interval,_) => (vec![Interval,Float8],Interval),
        ("*",_,Interval) => (vec![Float8,Interval],Interval),
        _ => return None,
    })
}

pub(super) fn signature(name: &str, args: &[Bound]) -> Option<Signature> {
    use Type::*;
    let n = args.len();
    let ty = |i: usize| args.get(i).map_or(Unknown,|a| a.ty);
    let stamp = |t| if t == Timestamp { Timestamp } else { Timestamptz };
    let optional = |v: Vec<Type>,t| (v.into_iter().take(n).collect(),t);
    Some(match (name,n) {
        ("similar" | "!similar" | "regexp_like",2..=3) => (vec![Text;n],Bool),
        ("substring",2..=3) if ty(1).is_text() && (n == 2 || ty(2).is_text()) => (vec![Text;n],Text),
        ("regexp_match" | "regexp_split_to_array",2..=3) => (vec![Text;n],Array(25)),
        ("regexp_replace",3..=4) if ty(3).is_text() => (vec![Text;n],Text),
        ("regexp_replace",4..=6) => optional(vec![Text,Text,Text,Int4,Int4,Text],Text),
        ("regexp_count",2..=4) => optional(vec![Text,Text,Int4,Text],Int4),
        ("regexp_instr",2..=7) => optional(vec![Text,Text,Int4,Int4,Int4,Text,Int4],Int4),
        ("regexp_substr",2..=6) => optional(vec![Text,Text,Int4,Int4,Text,Int4],Text),
        ("gcd" | "lcm",2) => {
            let t = if ty(0) == Numeric || ty(1) == Numeric { Numeric }
                else if ty(0) == Int8 || ty(1) == Int8 { Int8 } else { Int4 };
            (vec![t,t],t)
        }
        ("exp" | "ln" | "log" | "log10",1) => {
            let t = if ty(0) == Numeric { Numeric } else { Float8 };
            (vec![t],t)
        }
        ("log",2) => (vec![Numeric;2],Numeric),
        ("factorial",1) => (vec![Int8],Numeric),
        ("scale" | "min_scale",1) => (vec![Numeric],Int4),
        ("trim_scale",1) => (vec![Numeric],Numeric),
        // Whole numbers fit both forms, of which `float8` is preferred.
        ("width_bucket",4) if args.iter().take(3).any(|a| matches!(a.ty,Float4 | Float8)) || args.iter().take(3).all(|a| a.ty != Numeric) =>
            (vec![Float8,Float8,Float8,Int4],Int4),
        ("width_bucket",4) => (vec![Numeric,Numeric,Numeric,Int4],Int4),
        ("pg_sleep",1) => (vec![Float8],Text),
        ("random",0) => (vec![],Float8),
        ("random",2) if ty(0) == Numeric || ty(1) == Numeric => (vec![Numeric,Numeric],Numeric),
        ("random",2) => {
            let t = if ty(0) == Int8 || ty(1) == Int8 { Int8 } else { Int4 };
            (vec![t,t],t)
        }
        ("random_normal",0..=2) => (vec![Float8;n],Float8),
        ("setseed",1) => (vec![Float8],Text),
        _ if crate::signals::volatile(name) => return crate::signals::signature(name,n),
        _ if crate::file_functions::is_function(name) => return crate::file_functions::signature(name,n),
        _ if crate::lo_functions::is_function(name) => return crate::lo_functions::signature(name,n),
        _ if crate::utility::is_function(name) => return crate::utility::signature(name,&args.iter().map(|a| a.ty).collect::<Vec<_>>()),
        ("now" | "current_timestamp" | "clock_timestamp" | "transaction_timestamp" | "statement_timestamp",0) => (vec![],Timestamptz),
        ("localtimestamp",0) => (vec![],Timestamp),
        ("current_date",0) => (vec![],Date),
        ("localtime",0) => (vec![],Time),
        ("current_time",0) => (vec![],Timetz),
        // The session's zone.
        ("timezone",1) => match ty(0) {
            Time | Timetz => (vec![Timetz],Timetz),
            Timestamp => (vec![Timestamp],Timestamptz),
            _ => (vec![Timestamptz],Timestamp),
        },
        ("timezone",2) if matches!(ty(1),Time | Timetz) => (vec![if ty(0) == Interval { Interval } else { Text },Timetz],Timetz),
        ("timezone",2) => (vec![if ty(0) == Interval { Interval } else { Text },stamp(ty(1))],if ty(1) == Timestamp { Timestamptz } else { Timestamp }),
        // Only `extract` knows which fields a date has.
        ("date_part",2) if ty(1) == Date => (vec![Text,Timestamp],Float8),
        ("extract" | "date_part",2) => (vec![Text,ty(1)], if name == "extract" { Numeric } else { Float8 }),
        // A `time` is cast to `interval`; there is no three-argument form.
        ("date_trunc",2) if ty(1) == Time => (vec![Text,Interval],Interval),
        ("date_trunc",2..=3) => {
            let t = if ty(1) == Interval { Interval } else { stamp(ty(1)) };
            optional(vec![Text,t,Text],t)
        }
        ("date_add" | "date_subtract",2..=3) => optional(vec![Timestamptz,Interval,Text],Timestamptz),
        ("date_bin",3) => { let t = stamp(ty(1)); (vec![Interval,t,t],t) }
        ("age",1) if ty(0) == Xid => (vec![Xid],Int4),
        ("age",1..=2) => (vec![stamp(ty(0));n],Interval),
        ("make_date",3) => (vec![Int4;3],Date),
        ("make_time",3) => (vec![Int4,Int4,Float8],Time),
        ("make_timestamp",6) | ("make_timestamptz",6..=7) =>
            optional(vec![Int4,Int4,Int4,Int4,Int4,Float8,Text],if name == "make_timestamp" { Timestamp } else { Timestamptz }),
        ("make_interval",0..=7) => optional(vec![Int4,Int4,Int4,Int4,Int4,Int4,Float8],Interval),
        ("to_timestamp",1) => (vec![Float8],Timestamptz),
        ("to_timestamp",2) => (vec![Text,Text],Timestamptz),
        ("to_date",2) => (vec![Text,Text],Date),
        ("to_char",2) => (vec![match ty(0) {
            Date => Timestamptz,
            Int2 => Float8,
            Time => Interval,
            t @ (Int4 | Int8 | Numeric | Float4 | Float8 | Timestamp | Timestamptz | Interval) => t,
            _ => return None,
        },Text],Text),
        ("to_number",2) => (vec![Text,Text],Numeric),
        ("justify_interval" | "justify_hours" | "justify_days",1) => (vec![Interval],Interval),
        ("isfinite",1) if ty(0).temporal().is_some() => (vec![ty(0)],Bool),
        ("row_to_json",1 | 2) if matches!(ty(0),Named(_)) => (optional(vec![Unknown,Bool],Json)),
        ("array_to_json",1 | 2) if ty(0).element().is_some() => (optional(vec![Unknown,Bool],Json)),
        ("json_build_object" | "json_build_array",_) | ("to_json",1) => (vec![],Json),
        ("jsonb_build_object" | "jsonb_build_array",_) | ("to_jsonb",1) => (vec![],Jsonb),
        ("json_object" | "jsonb_object",1..=2) => (vec![Array(25);n],if name == "json_object" { Json } else { Jsonb }),
        ("jsonb_typeof" | "jsonb_pretty",1) => (vec![Jsonb],Text),
        ("json_typeof",1) => (vec![Json],Text),
        ("jsonb_array_length",1) => (vec![Jsonb],Int4),
        ("json_array_length",1) => (vec![Json],Int4),
        ("json_strip_nulls",1) => (vec![Json],Json),
        ("jsonb_strip_nulls",1) => (vec![Jsonb],Jsonb),
        ("jsonb_set" | "jsonb_insert",3..=4) | ("jsonb_set_lax",3..=5) =>
            optional(vec![Jsonb,Array(25),Jsonb,Bool,Text],Jsonb),
        ("jsonb_path_exists" | "jsonb_path_match" | "jsonb_path_exists_tz" | "jsonb_path_match_tz",2..=4) => optional(vec![Jsonb,JsonPath,Jsonb,Bool],Bool),
        ("jsonb_path_query_first" | "jsonb_path_query_array" | "jsonb_path_query_first_tz" | "jsonb_path_query_array_tz",2..=4) => optional(vec![Jsonb,JsonPath,Jsonb,Bool],Jsonb),
        _ => return None,
    })
}

pub(super) fn bad() -> SqlError { SqlError::new("42883","no matching function signature".to_string()) }

pub(super) fn apply(db: &Engine, name: &str, a: &[Value], ty: Type) -> Res<Value> {
    use Value::*;
    if let Some(code) = name.strip_prefix("#ext#set@") { return crate::places::apply(db,code,a,ty); }
    if name.starts_with("#xml") { return crate::xml_sql::apply(name,a,db.settings.zone); }
    if crate::geometry::takes(name,a) { return crate::geometry::apply(name,a); }
    if let (Some(spec),[v,place @ ..]) = (name.strip_prefix(crate::column_size::CALL),a) { return crate::column_size::apply(db,spec,v,place); }
    if let Some(op) = name.strip_prefix("#ext") {
        if op == "gen_random_uuid" { return db.random_uuid(); }
        db.weigh_call(op,a)?;
        return crate::extras::apply(op,a,ty,db.settings.zone);
    }
    if let Some(f) = crate::search::called(name) { db.weigh_call(f,a)?; return crate::search::apply(db,f,a); }
    if let Some(f) = name.strip_prefix("#x:") { return crate::extensions::apply(db,f,a); }
    if matches!(name,"array" | "#matrix") { return crate::arrays::apply(name,a,ty); }
    if let ("json_populate_record" | "jsonb_populate_record",[base,doc,..]) = (name,a) {
        // Not strict: a NULL row type value is how the columns are named.
        let parsed;
        let doc = match doc {
            Json(j) => j,
            Jsonb(j) => { parsed = json::Json::parse(&j.to_string())?; &parsed }
            _ => return Ok(base.clone()),
        };
        let columns = db.row_columns(ty.oid()).ok_or_else(bad)?;
        let base = match base { Record(_,parts,_) => Some(parts.as_slice()), _ => None };
        let values = db.populate_row(doc,&columns,base)?;
        return Ok(Value::record(ty.oid(),columns.iter().map(|c| c.ty).zip(values).collect(),None));
    }
    if name.starts_with("json_build_") || name.starts_with("jsonb_build_") {
        let data = a.iter().map(|v| db.datum(v)).collect::<Result<Vec<_>,_>>()?;
        let items: Vec<_> = a.iter().zip(&data).map(|(v,d)| d.input(v)).collect();
        return Ok(match name {
            "json_build_array" => Json(json::Json::build_array(&items)?),
            "json_build_object" => Json(json::Json::build_object(&items)?),
            "jsonb_build_array" => Value::jsonb(json::Jsonb::build_array(&items)?),
            _ => Value::jsonb(json::Jsonb::build_object(&items)?),
        });
    }
    if matches!(name,"num_nulls" | "num_nonnulls") {
        let nulls = name == "num_nulls";
        return Ok(Int4(i32::try_from(a.iter().filter(|v| v.is_null() == nulls).count()).unwrap_or(i32::MAX)));
    }
    if name == "overlaps" { return crate::overlaps::apply(db,a); }
    if crate::signals::volatile(name) { return db.signal_function(name,a); }
    if name == "pg_current_logfile" { return db.file_function(name,a); }
    if name == "similar_escape" { return db.utility_function(name,a); }
    if a.iter().enumerate().any(|(i,v)| v.is_null() && !(name == "jsonb_set_lax" && i == 2)) { return Ok(Null); }
    if crate::file_functions::is_function(name) { return db.file_function(name,a); }
    if crate::lo_functions::is_function(name) { return db.large_object_function(name,a); }
    if crate::utility::is_function(name) { return db.utility_function(name,a); }
    match (name,a) {
        ("random" | "random_normal" | "setseed",_) => db.random_function(name,a),
        ("pg_sleep",[Float8(seconds)]) => db.sleep(*seconds),
        ("factorial",[Int8(x)]) => Ok(Number(types::Numeric::factorial(*x)?)),
        ("width_bucket",[Float8(x),Float8(lo),Float8(hi),Int4(n)]) => Ok(Int4(numeric::Numeric::float8_bucket(*x,*lo,*hi,*n)?)),
        ("width_bucket",[Number(x),Number(lo),Number(hi),Int4(n)]) => Ok(Int4(x.width_bucket(lo,hi,*n)?)),
        ("scale",[Number(x)]) => Ok(x.scale().map(Int4).unwrap_or(Null)),
        ("min_scale",[Number(x)]) => Ok(x.min_scale().map(Int4).unwrap_or(Null)),
        ("trim_scale",[Number(x)]) => Ok(Number(x.trim_scale())),
        ("exp",[Number(x)]) => Ok(Number(x.exp()?)),
        ("ln",[Number(x)]) => Ok(Number(x.ln()?)),
        ("log" | "log10",[Number(x)]) => Ok(Number(x.log10()?)),
        ("log",[Number(x),Number(y)]) => Ok(Number(x.log(y)?)),
        ("exp" | "ln" | "log" | "log10",[Float8(x)]) => {
            if name != "exp" && *x <= 0.0 {
                return Err(SqlError::new("2201E", if *x == 0.0 { "cannot take logarithm of zero" }
                    else { "cannot take logarithm of a negative number" }.to_string()));
            }
            let y = match name { "exp" => x.exp(), "ln" => x.ln(), _ => x.log10() };
            if name == "exp" && x.is_finite() && (y.is_infinite() || y == 0.0) {
                return Err(SqlError::new("22003",format!("value out of range: {}",if y == 0.0 { "underflow" } else { "overflow" })));
            }
            Ok(Float8(y))
        }
        ("gcd" | "lcm",[x,y]) => {
            let l = types::cast(x,ty,Type::Numeric)?;
            let r = types::cast(y,ty,Type::Numeric)?;
            if let (Number(u),Number(v)) = (l,r) {
                let w = if name == "gcd" { u.gcd(&v)? } else { u.lcm(&v)? };
                types::cast(&Number(w),Type::Numeric,ty)
            } else { Err(bad()) }
        }
        ("to_char",[Number(x),Text(fmt)]) => Ok(Text(x.to_char(fmt)?)),
        ("to_char",[Int4(x),Text(fmt)]) => Ok(Text(numeric::Numeric::int4_to_char(*x,fmt)?)),
        ("to_char",[Int8(x),Text(fmt)]) => Ok(Text(numeric::Numeric::int8_to_char(*x,fmt)?)),
        ("to_char",[Float4(x),Text(fmt)]) => Ok(Text(numeric::Numeric::float4_to_char(*x,fmt)?)),
        ("to_char",[Float8(x),Text(fmt)]) => Ok(Text(numeric::Numeric::float8_to_char(*x,fmt)?)),
        ("to_number",[Text(x),Text(fmt)]) => Ok(numeric::Numeric::to_number(x,fmt)?.map(Number).unwrap_or(Null)),
        ("~" | "~*" | "!~" | "!~*" | "similar" | "!similar" | "substring",_) => pattern(db,name,a),
        _ if name.starts_with("regexp_") => pattern(db,name,a),
        _ if name.starts_with("json") || name.starts_with("to_json") || matches!(name,"row_to_json" | "array_to_json")
            || matches!(a.first(),Some(Json(_) | Jsonb(_))) =>
            document(db,name,a),
        _ => temporal(db,name,a,ty),
    }
}

/// What `extract` gives for a field.
pub(super) fn field(field: datetime::Field) -> Res<Value> {
    Ok(Value::Number(match field {
        datetime::Field::Units(n,scale) => types::Numeric::of_units(n,scale),
        datetime::Field::Infinite(negative) => types::Numeric::parse(if negative { "-Infinity" } else { "Infinity" })?,
    }))
}

fn temporal(db: &Engine, name: &str, a: &[Value], ty: Type) -> Res<Value> {
    use Value::*;
    let z = db.settings.zone;
    let i = |n: usize| match a.get(n) { Some(Int4(v)) => *v, _ => 0 };
    let f = |n: usize| match a.get(n) { Some(Float8(v)) => *v, _ => 0.0 };
    let value = match (name,a) {
        ("now" | "transaction_timestamp" | "current_timestamp" | "current_date" | "localtime" | "localtimestamp",[]) =>
            db.clock()?.parse(ty.temporal().ok_or_else(bad)?,"now")?,
        ("current_time",[]) => {
            let clock = db.clock()?;
            let zone = clock.parse(types::TimeKind::Timestamptz,"now")?.timetz_zone(clock);
            return Ok(Value::timetz(clock.parse(types::TimeKind::Time,"now")?,zone));
        }
        ("clock_timestamp",[]) => types::Clock::new(z,micros()?)?.parse(types::TimeKind::Timestamptz,"now")?,
        ("statement_timestamp",[]) => types::Clock::new(z,db.stmt_start)?.parse(types::TimeKind::Timestamptz,"now")?,
        ("+",[Temporal(x),Int4(n)]) | ("+",[Int4(n),Temporal(x)]) => x.add_days(*n)?,
        ("-",[Temporal(x),Int4(n)]) => x.sub_days(*n)?,
        ("+",[Temporal(d),Timetz(t)]) | ("+",[Timetz(t),Temporal(d)]) => {
            let (t,zone) = t.as_ref();
            if ty == Type::Timetz { return Ok(Value::timetz(t.add(*d,z)?,*zone)); }
            return Ok(d.add(*t,*zone)?.cast(types::TimeKind::Timestamptz,*zone)?.map(Temporal).unwrap_or(Null));
        }
        ("-",[Timetz(t),Temporal(d)]) => return Ok(Value::timetz(t.0.sub(*d,z)?,t.1)),
        ("+",[Temporal(x),Temporal(y)]) => x.add(*y,z)?,
        ("-",[Temporal(x),Temporal(y)]) if ty == Type::Int4 => return Ok(Int4(x.days_since(*y)?)),
        ("-",[Temporal(x),Temporal(y)]) => x.sub(*y,z)?,
        ("*",[Temporal(x),Float8(n)]) | ("*",[Float8(n),Temporal(x)]) => x.mul(*n)?,
        ("/",[Temporal(x),Float8(n)]) => x.div(*n)?,
        ("timezone",[zone,Timetz(x)]) => {
            let zone = match zone { Text(name) => named_zone(db,name)?, Temporal(step) => step.displacement()?, _ => return Err(bad()) };
            let (x,zone) = x.0.timetz_in(x.1,zone,db.clock()?)?;
            return Ok(Value::timetz(x,zone));
        }
        ("timezone",[Timetz(x)]) => {
            let (x,zone) = x.0.timetz_in(x.1,z,db.clock()?)?;
            return Ok(Value::timetz(x,zone));
        }
        ("timezone",[Temporal(x)]) => x.timezone(z)?,
        // Neither a zone nor a field changes infinity, so PostgreSQL does not read them.
        ("timezone",[_,Temporal(x)]) if !x.isfinite() => x.timezone(types::Zone::UTC)?,
        ("date_trunc",[Text(_),Temporal(x),..]) if !x.isfinite() => *x,
        ("timezone",[Text(zone),Temporal(x)]) => x.timezone(named_zone(db,zone)?)?,
        ("timezone",[Temporal(step),Temporal(x)]) => x.timezone(step.displacement()?)?,
        // An ID below 3 is older than any other.
        ("age",[Xid(x)]) => return Ok(Int4(if *x < 3 { i32::MAX } else { (db.tx()?.newest_xid()? as u32).wrapping_sub(*x) as i32 })),
        ("age",[Temporal(x)]) => db.clock()?.age(*x)?,
        ("age",[Temporal(x),Temporal(y)]) => x.age(*y,z)?,
        ("date_bin",[Temporal(step),Temporal(x),Temporal(origin)]) => x.date_bin(*step,*origin)?,
        ("date_add" | "date_subtract",[Temporal(x),Temporal(step),rest @ ..]) => {
            let zone = match rest { [Text(zone)] => named_zone(db,zone)?, _ => z };
            if name == "date_add" { x.add(*step,zone)? } else { x.sub(*step,zone)? }
        }
        ("date_trunc",[Text(field),Temporal(x)]) => x.date_trunc(field,z)?,
        ("date_trunc",[Text(field),Temporal(x),Text(zone)]) => x.date_trunc(field,named_zone(db,zone)?)?,
        ("date_part",[Text(field),Temporal(x)]) => return Ok(x.date_part(field,z)?.map(Float8).unwrap_or(Null)),
        ("extract" | "date_part",[Text(field),Timetz(t)]) => {
            let (t,zone) = t.as_ref();
            let (text,float) = t.zoned_part(field,*zone)?;
            return Ok(if name == "extract" { Number(types::Numeric::parse(&text)?) } else { Float8(float) });
        }
        ("extract",[Text(name),Temporal(x)]) => return x.field(name,z)?.map_or(Ok(Null),field),
        ("to_char",[Temporal(x),Text(fmt)]) => return Ok(x.to_char(fmt,z)?.map(Text).unwrap_or(Null)),
        ("to_timestamp",[Text(s),Text(fmt)]) => db.clock()?.to_timestamp(s,fmt)?,
        ("to_timestamp",[Float8(n)]) => datetime::to_timestamp(*n)?,
        ("to_date",[Text(s),Text(fmt)]) => datetime::to_date(s,fmt)?,
        ("isfinite",[Temporal(x)]) => return Ok(Bool(x.isfinite())),
        ("justify_hours",[Temporal(x)]) => x.justify_hours()?,
        ("justify_days",[Temporal(x)]) => x.justify_days()?,
        ("justify_interval",[Temporal(x)]) => x.justify_interval()?,
        ("make_date",_) => datetime::make_date(i(0),i(1),i(2))?,
        ("make_time",_) => datetime::make_time(i(0),i(1),f(2))?,
        ("make_interval",_) => datetime::make_interval(i(0),i(1),i(2),i(3),i(4),i(5),f(6))?,
        ("make_timestamp",_) => datetime::make_timestamp(i(0),i(1),i(2),i(3),i(4),f(5))?,
        ("make_timestamptz",_) => {
            let zone = match a.get(6) { Some(Text(s)) => Zone::parse_iso(s)?, _ => z };
            datetime::make_timestamptz(i(0),i(1),i(2),i(3),i(4),f(5),zone)?
        }
        _ => return Err(bad()),
    };
    Ok(Temporal(value))
}

/// Preserve JSON null independently of SQL NULL inside builders and aggregates.
pub(super) fn input<'a>(v: &'a Value,s: &'a str) -> json::Input<'a> {
    use json::Input;
    match v {
        Value::Null => Input::Null,
        Value::Json(j) => Input::Json(j),
        Value::Jsonb(j) => Input::Jsonb(j),
        Value::Bool(b) => Input::Bool(*b),
        _ if types::type_of(v).is_numeric() => Input::Number(s),
        _ => Input::Text(s),
    }
}

fn refs(v: &array::Array<Value>) -> Vec<Option<&str>> {
    v.unnest().map(|s| match s { Some(Value::Text(t)) => Some(t.as_str()), _ => None }).collect()
}

fn document(db: &Engine, name: &str, a: &[Value]) -> Res<Value> {
    use Value::*;
    let path = match a.get(1) { Some(Array(_,v)) => refs(v), _ => Vec::new() };
    let keys: Vec<&str> = path.iter().filter_map(|s| *s).collect();
    let option = |i: usize,default| match a.get(i) { Some(Bool(v)) => *v, _ => default };
    // Each function that looks into a json value reads all of it.
    if let (Some(Json(j)),false) = (a.first(),matches!(name,"to_json" | "to_jsonb" | "json_typeof")) { db.weigh_json(j.as_str())?; }
    Ok(match (name,a) {
        ("to_json",[v]) => Json(db.json_value(v,false)?),
        ("to_jsonb",[v]) => {
            let j = db.json_value(v,false)?;
            db.weigh_json(j.as_str())?;
            Value::jsonb(json::Jsonb::parse(j.as_str())?)
        }
        ("row_to_json" | "array_to_json",[v,..]) => Json(db.json_value(v,option(1,false))?),
        ("json_object" | "jsonb_object",[Array(_,k),..]) => {
            let values = if a.len() == 2 { Some(path.as_slice()) } else { None };
            if name == "json_object" { Json(json::Json::object(&refs(k),values)?) }
            else { Value::jsonb(json::Jsonb::object(&refs(k),values)?) }
        }
        ("->" | "->>" | "#>" | "#>>",[x,k]) => {
            if keys.len() != path.len() { return Ok(Null); }
            let text = name.ends_with(">>");
            match x {
                Json(j) => {
                    let part = match k { Int4(i) => j.element(*i)?, Text(s) => j.field(s)?, _ => j.path(&keys)? };
                    match part {
                        None => Null, Some(v) if text => v.text()?.map(Text).unwrap_or(Null), Some(v) => Json(v),
                    }
                }
                Jsonb(j) => {
                    let part = match k { Int4(i) => j.element(*i), Text(s) => j.field(s), _ => j.path(&keys) };
                    match part {
                        None => Null, Some(v) if text => v.text().map(Text).unwrap_or(Null), Some(v) => Value::jsonb(v.clone()),
                    }
                }
                _ => return Err(bad()),
            }
        }
        ("@>",[Jsonb(j),Jsonb(k)]) => Bool(j.contains(k)),
        ("<@",[Jsonb(j),Jsonb(k)]) => Bool(k.contains(j)),
        ("?",[Jsonb(j),Text(k)]) => Bool(j.exists(k)),
        ("?|",[Jsonb(j),_]) => Bool(j.exists_any(&keys)),
        ("?&",[Jsonb(j),_]) => Bool(j.exists_all(&keys)),
        ("||",[Jsonb(j),Jsonb(k)]) => Value::jsonb(j.concat(k)?),
        ("-",[Jsonb(j),Int4(i)]) => Value::jsonb(j.delete_index(*i)?),
        ("-",[Jsonb(j),Text(k)]) => Value::jsonb(j.delete(&[k.as_str()])?),
        ("-",[Jsonb(j),Array(..)]) => Value::jsonb(j.delete(&keys)?),
        ("#-",[Jsonb(j),_]) => Value::jsonb(j.delete_path(&path)?),
        ("jsonb_typeof",[Jsonb(j)]) => Text(j.kind().to_string()),
        ("json_typeof",[Json(j)]) => Text(j.kind().to_string()),
        ("jsonb_pretty",[Jsonb(j)]) => Text(j.pretty()),
        ("jsonb_array_length",[Jsonb(j)]) => Int4(i32::try_from(j.array_length()?).map_err(|_| bad())?),
        ("json_array_length",[Json(j)]) => Int4(i32::try_from(j.array_length()?).map_err(|_| bad())?),
        ("json_strip_nulls",[Json(j)]) => Json(j.without_nulls()?),
        ("jsonb_strip_nulls",[Jsonb(j)]) => Value::jsonb(j.strip_nulls()),
        ("jsonb_set",[Jsonb(j),_,Jsonb(v),..]) => Value::jsonb(j.set(&path,v,option(3,true))?),
        ("jsonb_insert",[Jsonb(j),_,Jsonb(v),..]) => Value::jsonb(j.insert(&path,v,option(3,false))?),
        ("jsonb_set_lax",[Jsonb(j),_,v,..]) => {
            let value = match v { Jsonb(k) => Some(k.as_ref()), _ => None };
            let treatment = match a.get(4) { Some(Text(s)) => Some(s.as_str()), _ => Some("use_json_null") };
            Value::jsonb(j.set_lax(&path,value,option(3,true),treatment)?)
        }
        (_,[Jsonb(j),JsonPath(p),..]) => {
            let vars = match a.get(2) { Some(Jsonb(v)) => Some(v.as_ref()), _ => None };
            let silent = option(3,name.starts_with('@'));
            let zones = if name.ends_with("_tz") { Some(db.clock()?) } else { None };
            match name.strip_suffix("_tz").unwrap_or(name) {
                "@?" | "jsonb_path_exists" => p.exists(j,vars,silent,zones)?.map(Bool).unwrap_or(Null),
                "@@" | "jsonb_path_match" => p.matches(j,vars,silent,zones)?.map(Bool).unwrap_or(Null),
                "jsonb_path_query_first" => p.query_first(j,vars,silent,zones)?.map(Value::jsonb).unwrap_or(Null),
                _ => Value::jsonb(p.query_array(j,vars,silent,zones)?),
            }
        }
        _ => return Err(bad()),
    })
}

/// A zone argument is usually constant: parse it once per statement.
fn named_zone(db: &Engine, name: &str) -> Res<Zone> {
    let mut memo = db.zone_memo.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((text,zone)) = memo.as_ref() {
        if text == name { return Ok(*zone); }
    }
    let zone = Zone::parse(name)?;
    *memo = Some((name.to_string(),zone));
    Ok(zone)
}

pub(super) fn compile(db: &Engine, pattern: &str, flags: &str) -> Res<std::sync::Arc<regex::Regex>> {
    db.patterns.lock().unwrap_or_else(|e| e.into_inner()).compile(pattern,flags)
}

fn pattern(db: &Engine, name: &str, a: &[Value]) -> Res<Value> {
    use Value::*;
    let s = |i: usize| match a.get(i) { Some(Text(v)) => Some(v.as_str()), _ => None };
    let i = |i: usize| match a.get(i) { Some(Int4(v)) => Some(*v), _ => None };
    let similar = name.ends_with("similar") || (name == "substring" && a.len() == 3);
    let mut pat = s(1).ok_or_else(bad)?.to_string();
    let flags = match name {
        "~*" | "!~*" => "i",
        "regexp_instr" => s(5).unwrap_or(""),
        "regexp_substr" => s(4).unwrap_or(""),
        "regexp_count" => s(3).unwrap_or(""),
        "regexp_replace" => s(3).or_else(|| s(5)).unwrap_or(""),
        _ if similar => { pat = regex::similar_to_escape(&pat,s(2))?; "" }
        _ => s(2).unwrap_or(""),
    };
    let re = match compile(db,&pat,flags) {
        Ok(re) => re,
        Err(e) => {
            let (start,nth,end,group) = match name {
                "regexp_replace" => (i(3),i(4),None,None),
                "regexp_count" => (i(2),None,None,None),
                "regexp_instr" => (i(2),i(3),i(4),i(6)),
                "regexp_substr" => (i(2),i(3),None,i(5)),
                _ => (None,None,None,None),
            };
            if name.starts_with("regexp_") { regex::check(name,flags,start,nth,end,group)?; }
            return Err(e);
        }
    };
    let subject = s(0).ok_or_else(bad)?;
    db.room(crate::memory::scan_bytes(subject))?;
    let mut m = re.on(subject,|| db.check_cancel().is_err())?;
    let (room,full) = db.memory.left();
    m.limit(room,full);
    let start = i(2).unwrap_or(1);
    let nth = i(3).unwrap_or(1);
    Ok(match name {
        "regexp_match" => match m.regexp_match()? { Some(v) => types::arrays::strings(v)?, None => Null },
        "regexp_replace" => Text(m.regexp_replace(s(2).ok_or_else(bad)?,nth,i(4))?),
        "regexp_count" => Int4(m.regexp_count(start)?),
        "regexp_instr" => Int4(m.regexp_instr(start,nth,i(4).unwrap_or(0),i(6).unwrap_or(0))?),
        "regexp_substr" => m.regexp_substr(start,nth,i(5).unwrap_or(0))?.map(Text).unwrap_or(Null),
        "regexp_split_to_array" => types::arrays::strings(m.regexp_split_to_array()?.into_iter().map(Some).collect())?,
        "substring" => m.substring()?.map(Text).unwrap_or(Null),
        _ => Bool(m.regexp_like()? != name.starts_with('!')),
    })
}
