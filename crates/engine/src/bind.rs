//! Binding: resolving the names and types in an expression, as PostgreSQL's parse analysis
//! does. A bound expression knows its type, where every column comes from, and which casts run.
//!
//! String literals have type `unknown` until their context gives them one, and are converted
//! right away, so that `'abc'::int` fails here with the literal's position, as in PostgreSQL.

use sql::{BinaryOp, Expr, ExprKind, TypeName, UnaryOp};
use types::{codes, lookup_type, parse_text, ArithmeticOp, SqlError, Type, Value};

use crate::builtin_domains::Member;
use crate::catalog::ColumnDef;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CmpOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Func {
    Lower,
    Upper,
    Length,
    Abs,
    Version,
    Replication(&'static str),
    Builtin(crate::functions::Builtin),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum AggFunc {
    Avg,
    Collect,
    Ranges(&'static str),
    Bits(&'static str),
    Stats(numeric::Aggregate),
    FloatStats(&'static str),
    Ordered(&'static str),
    /// jsonb; strict skips NULL values.
    JsonArray(bool, bool),
    /// jsonb; strict skips pairs with NULL values; unique keys.
    JsonObject(bool, bool, bool),
    /// A user aggregate, which `AggSpec::user` holds.
    User,
    BoolAnd,
    BoolOr,
    /// `any_value`: the first value that is not NULL.
    Any,
    StringAgg,
    XmlAgg,
    CountStar,
    Count,
    Sum,
    Min,
    Max,
}

/// An aggregate of a query further out, by who computes it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Lift {
    /// The next query out; the position is for a refusal.
    Next(AggSpec, usize),
    /// One beyond that.
    Beyond(Box<Lift>),
}

/// Where a subquery finds the value of an outer aggregate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OuterSlot { Own(usize), Passed(usize) }

/// An aggregate call in a query, computed once per group.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AggSpec {
    pub func: AggFunc,
    pub filter: Option<Bound>,
    pub order: Vec<crate::SortKey>,
    pub direct: Option<Bound>,
    pub arg: Option<Bound>,
    pub separator: Option<Bound>,
    pub distinct: bool,
    pub ty: Type,
    pub user: Option<std::sync::Arc<crate::aggregate_call::Call>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Bound {
    pub kind: Kind,
    pub ty: Type,
    /// The type modifier a `RowDescription` reports: `n + 4` for `varchar(n)`, otherwise -1.
    pub typmod: i32,
    /// The leftmost position of the expression, where PostgreSQL points errors about it.
    pub pos: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kind {
    Const(Value),
    Param(usize),
    /// A numeric literal as written. Kept as text so that a cast to `double precision` is exact,
    /// as PostgreSQL's numeric-to-float8 cast also goes through text.
    NumericLiteral(String),
    Stable(Box<Bound>,Value),
    Column(usize),
    WireColumn(usize,u32),
    Agg(usize),
    OuterAgg(usize),
    Extra(usize),
    Grouping(Vec<Bound>),
    TypeOf(Box<Bound>),
    ArrayQuery(Box<crate::query::Plan>),
    Scalar(Box<crate::query::Plan>),
    Exists(Box<crate::query::Plan>),
    Quantified { left: Box<Bound>, op: CmpOp, ty: Type, all: bool, plan: Box<crate::query::Plan> },
    /// A row comparison: `test` is over the values of `left`, followed by a row of
    /// `plan` if there is one. `all` is the quantifier; without it the plan returns
    /// at most one row. `keys` are pairs that an equality can be looked up by.
    Rows { left: Vec<Bound>, test: Box<Bound>, keys: Vec<(Bound, Bound)>, all: Option<bool>, plan: Option<Box<crate::query::Plan>> },
    /// A cast from the operand's type to this expression's type. `truncate` is the `n` of an
    /// explicit cast to `varchar(n)`, which cuts the string silently. `clamped` is a cast of a
    /// date or timestamp that only a comparison sees: one that the new type has no value for is
    /// behind or before all of them, but not infinite.
    Cast { operand: Box<Bound>, truncate: Option<usize>, clamped: bool },
    Arith(ArithmeticOp, Box<Bound>, Box<Bound>),
    Pow(Box<Bound>, Box<Bound>),
    Neg(Box<Bound>),
    Cmp(CmpOp, Box<Bound>, Box<Bound>),
    Distinct { left: Box<Bound>, right: Box<Bound>, negated: bool },
    Concat(Box<Bound>, Box<Bound>),
    Not(Box<Bound>),
    And(Box<Bound>, Box<Bound>),
    Or(Box<Bound>, Box<Bound>),
    IsNull { operand: Box<Bound>, negated: bool },
    IsBool { operand: Box<Bound>, value: Option<bool>, negated: bool },
    /// `x IN (...)` as one bound `x = item` per item, or `x = ANY (array)` as
    /// one test. See [`crate::in_list`].
    InList { tests: Vec<Bound>, negated: bool, known: crate::in_list::Listed },
    Like { operand: Box<Bound>, pattern: Box<Bound>, escape: Option<Box<Bound>>, negated: bool, case_insensitive: bool },
    Case { whens: Vec<(Bound, Bound)>, else_result: Option<Box<Bound>> },
    Coalesce(Vec<Bound>),
    Extreme { args: Vec<Bound>, greatest: bool },
    /// `nullif(value, other)`. Each is evaluated once.
    NullIf { value: Box<Bound>, other: Box<Bound> },
    Func(Func, Vec<Bound>),
    Call(String, Vec<Bound>),
    User(u32, Vec<Bound>),
    /// `values` evaluated once, then `test`, where `Held(i)` is value `i`. See
    /// [`crate::held`].
    Once { values: Vec<Bound>, test: Box<Bound> },
    /// Its place in `values`, and the type that clients see if it's another.
    Held(usize, Option<(u32, i16)>),
    /// `left op ANY|ALL (array)` with a user operator: `test` is over a row of
    /// `left` and one element.
    Quantify { left: Box<Bound>, array: Box<Bound>, test: Box<Bound>, all: bool },
}

/// Positions are diagnostic metadata. GROUP BY compares expression structure.
impl PartialEq for Bound {
    fn eq(&self, other: &Bound) -> bool {
        // A stored expression has a configuration's OID, and a query its name too.
        if let (Type::Regconfig,Kind::Const(Value::Enum(_,a,_)),Kind::Const(Value::Enum(_,b,_))) = (self.ty,&self.kind,&other.kind) {
            return other.ty == Type::Regconfig && a == b;
        }
        self.ty == other.ty && self.typmod == other.typmod && self.kind == other.kind
    }
}

impl Kind {
    /// The slot of a plain column, whatever type clients see it as. Matching
    /// `Column` alone leaves out every `oid`, `name` and `reg*` column.
    pub fn column_slot(&self) -> Option<usize> {
        match self {
            Kind::Column(i) | Kind::WireColumn(i,_) => Some(*i),
            _ => None,
        }
    }
}

impl Bound {
    /// Follow the actual columns read by a write through view projections.
    /// A correlated subquery can read any column of its outer input.
    pub fn read_columns(&self,width:usize,out:&mut std::collections::BTreeSet<usize>) {
        let mut pending=vec![self];
        while let Some(b)=pending.pop() {
            match b.kind {
                Kind::Column(i) | Kind::WireColumn(i,_) if i < width => { out.insert(i); }
                Kind::Scalar(_)|Kind::Exists(_)|Kind::ArrayQuery(_)|Kind::Quantified { .. }|Kind::Rows { plan: Some(_), .. } => {
                    out.extend(0..width);
                }
                _ => pending.extend(b.children()),
            }
        }
    }

    /// The sub-query that this node itself runs.
    pub(crate) fn plan(&self) -> Option<&crate::query::Plan> {
        match &self.kind {
            Kind::ArrayQuery(plan) | Kind::Scalar(plan) | Kind::Exists(plan) | Kind::Quantified { plan, .. }
            | Kind::Rows { plan: Some(plan), .. } => Some(&**plan),
            _ => None,
        }
    }

    /// A subplan can call a writer even when the outer expression does not.
    pub fn can_call(&self) -> bool {
        matches!(self.kind, Kind::User(..) | Kind::ArrayQuery(_) | Kind::Scalar(_) | Kind::Exists(_) | Kind::Quantified { .. } | Kind::Rows { plan: Some(_), .. })
            || self.writes_large()
            || self.children().iter().any(|b| b.can_call())
    }

    /// Whether a sub-query is part of this.
    pub fn queries(&self) -> bool {
        matches!(self.kind, Kind::ArrayQuery(_) | Kind::Scalar(_) | Kind::Exists(_) | Kind::Quantified { .. } | Kind::Rows { plan: Some(_), .. })
            || self.children().iter().any(|b| b.queries())
    }

    /// A large object function writes through the transaction, which a scan
    /// must then not hold while it evaluates.
    pub fn writes_large(&self) -> bool {
        matches!(&self.kind, Kind::Call(name,_) if crate::lo_functions::writes(name))
            || self.children().iter().any(|b| b.writes_large())
    }

    pub fn wire(&self) -> Option<u32> {
        match self.kind {
            Kind::TypeOf(_) => Some(2206),
            Kind::WireColumn(_,oid) => Some(oid),
            Kind::Held(_,Some((2206,_))) => Some(2206),
            _ => None,
        }
    }

    /// Aggregate arguments have already moved to their own slots.
    pub fn children(&self) -> Vec<&Bound> {
        use Kind::*;
        match &self.kind {
            Extra(_) | Held(..) | Param(_) | Const(_) | NumericLiteral(_) | Agg(_) | OuterAgg(_) | WireColumn(..) | Column(_) | ArrayQuery(_) | Scalar(_) | Exists(_) => Vec::new(),
            Stable(operand,_) | TypeOf(operand) | Quantified { left: operand, .. } | Cast { operand, .. } | Neg(operand) | Not(operand)
            | IsNull { operand, .. } | IsBool { operand, .. } => vec![operand],
            Arith(_, a, b) | Cmp(_, a, b) | Pow(a, b) | Concat(a, b) | And(a, b) | Or(a, b)
            | Distinct { left: a, right: b, .. } | NullIf { value: a, other: b } | Quantify { left: a, array: b, .. } => vec![a, b],
            Grouping(args) | Call(_, args) | User(_, args) | Func(_, args) | Coalesce(args) | InList { tests: args, .. }
            | Rows { left: args, .. } | Extreme { args, .. } => args.iter().collect(),
            Once { values, test } => values.iter().chain(std::iter::once(&**test)).collect(),
            Like { operand, pattern, escape, .. } => {
                let mut v: Vec<&Bound> = vec![operand, pattern];
                if let Some(e) = escape { v.push(e); }
                v
            }
            Case { whens, else_result } => {
                let mut v = Vec::new();
                for (a, b) in whens { v.push(a); v.push(b); }
                if let Some(e) = else_result { v.push(e); }
                v
            }
        }
    }

    pub(crate) fn new(kind: Kind, ty: Type, pos: usize) -> Bound {
        Bound { kind, ty, typmod: -1, pos }
    }
}

/// Which casts may be applied without being asked for, following PostgreSQL's `pg_cast`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Coercion {
    Implicit,
    Assignment,
    Explicit,
}

/// An operand of a comparison between dates and timestamps of two types, cast to
/// the type of the other one. PostgreSQL has operators for each pair, which
/// know no value that is out of range.
pub(crate) fn clamped(mut b: Bound) -> Bound {
    use Type::*;
    let (to,Kind::Cast { operand,clamped,.. }) = (b.ty,&mut b.kind) else { return b; };
    let (from,to) = (operand.ty.element().unwrap_or(operand.ty),to.element().unwrap_or(to));
    *clamped = matches!((from,to),(Date,Timestamp | Timestamptz) | (Timestamp,Timestamptz));
    b
}

pub(crate) fn implicit_cast(from: Type, to: Type) -> bool {
    use Type::*;
    if let (Some(a),Some(b)) = (from.element(),to.element()) { return implicit_cast(a,b); }
    matches!(
        (from, to),
        (Int2,Int4 | Int8 | Numeric | Float4 | Float8) | (Int4 | Int8 | Numeric,Float4) |
        (Float4,Float8) | (Cidr,Inet) | (Macaddr,Macaddr8) | (Macaddr8,Macaddr) |
        (Int4, Int8) | (Int4, Float8) | (Int4, Numeric) | (Int8, Float8) | (Int8, Numeric) | (Numeric, Float8)
            | (Date, Timestamp | Timestamptz) | (Timestamp, Timestamptz) | (Time, Interval | Timetz)
            | (Varchar, Text) | (Text, Varchar) | (Bpchar, Text | Varchar) | (Text | Varchar, Bpchar)
            | (Citext, Text | Varchar) | (Bit, Varbit) | (Varbit, Bit)
    )
}

pub(crate) fn assignment_cast(from: Type, to: Type) -> bool {
    use Type::*;
    if from.is_numeric() && to.is_numeric() || from == Inet && to == Cidr { return true; }
    // Any type converts to a string type in an assignment, through its text form.
    matches!((from, to), (Int8, Int4) | (Float8, Int4) | (Float8, Int8) | (Float8, Numeric) | (Numeric, Int4) | (Numeric, Int8))
        || matches!((from,to), (Timestamp | Timestamptz, Date | Time | Timestamp) | (Timetz,Time) | (Timestamptz,Timetz)
            | (Interval, Time) | (Json, Jsonb) | (Jsonb, Json))
        || crate::geometry::cast(from, to) == Some(true)
        || matches!((from,to), (Money, Numeric) | (Numeric | Int4 | Int8, Money))
        || matches!(to, Text | Varchar | Bpchar | Citext) || from == Citext && to == Bpchar
}

fn explicit_cast(from: Type, to: Type) -> bool {
    use Type::*;
    crate::geometry::cast(from, to).is_some() || matches!(from, Text | Varchar | Bpchar | Citext) || matches!((from, to), (Xid8, Xid) | (Hstore, Json | Jsonb) | (Array(25), Hstore)) || matches!((from, to), (Int4 | Int8, Bit) | (Bit, Int4 | Int8)) || matches!((from, to), (Int2 | Int4 | Int8, Regconfig | Regdictionary) | (Regconfig | Regdictionary, Int4 | Int8)) || matches!((from, to), (Int4, Bool) | (Bool, Int4) | (Jsonb, Bool | Numeric | Int2 | Int4 | Int8 | Float4 | Float8))
}

/// A value of an object-name type such as `regclass`, which is held as a
/// number, turned to its text. Any other value stays as it is.
pub(crate) fn named(b: Bound) -> Bound {
    let wire = match &b.kind { Kind::WireColumn(_, oid) => Some(*oid), _ => crate::builtin::wire(&b).map(|w| w.0) };
    match wire {
        Some(oid) if crate::builtin_domains::is_wire(oid) && b.ty.element().unwrap_or(b.ty) == Type::Int8 => {
            let pos = b.pos;
            let ty = if b.ty.element().is_some() { Type::Text.array() } else { Type::Text };
            Bound::new(Kind::Call(format!("regout_{}", oid), vec![b]), ty, pos)
        }
        _ => b,
    }
}

/// What a string type gets from `b`: the name of an object such as a
/// `regclass`, or the text of an `int2vector` or `oidvector`.
fn worded(b: Bound) -> Bound {
    if b.ty.element().is_some() && matches!(b.wire().or_else(|| crate::builtin::wire(&b).map(|w| w.0)), Some(22 | 30)) {
        let pos = b.pos;
        return Bound::new(Kind::Call("vector_text".to_string(), vec![b]), Type::Text, pos);
    }
    named(b)
}

/// An array of object names as an array of their texts. A vector stays one of numbers.
fn worded_items(b: Bound) -> Bound { if b.ty.element().is_some() { named(b) } else { b } }

/// The function that finds a search configuration or dictionary by its name.
fn named_input(ty: Type) -> String {
    let name = if ty == Type::Regdictionary { "#ts:i:regdictionary_in" } else { "#ts:i:regconfig_in" };
    name.to_string()
}

pub(crate) fn cast_allowed(from: Type, to: Type, coercion: Coercion) -> bool {
    if let (Some(a),Some(b)) = (from.element(),to.element()) { return cast_allowed(a,b,coercion); }
    if coercion == Coercion::Explicit && from.family().map(|f| f.1) == Some(to) { return true; }
    match coercion {
        Coercion::Implicit => implicit_cast(from, to),
        Coercion::Assignment => implicit_cast(from, to) || assignment_cast(from, to),
        Coercion::Explicit => implicit_cast(from, to) || assignment_cast(from, to) || explicit_cast(from, to),
    }
}

/// The position PostgreSQL reports for a whole expression: that of its leftmost token.
pub(crate) fn leftmost(expr: &Expr) -> usize {
    let mut best = expr.position;
    let mut e = expr;
    loop {
        let first: Option<&Expr> = match &e.kind {
            ExprKind::Binary { left, .. } | ExprKind::IsDistinctFrom { left, .. } => Some(left),
            ExprKind::IsNull { operand, .. }
            | ExprKind::IsBool { operand, .. }
            | ExprKind::Between { operand, .. }
            | ExprKind::Quantified { operand, .. }
            | ExprKind::InList { operand, .. }
            | ExprKind::Like { operand, .. } => Some(operand),
            // A cast of ROW(...) is at its `::`.
            ExprKind::Cast { operand, .. } if !matches!(&operand.kind, ExprKind::Function { name, .. } if name == "row") => Some(operand),
            _ => None,
        };
        match first {
            Some(child) => {
                best = best.min(child.position);
                e = child;
            }
            None => return best,
        }
    }
}

/// A type name resolved to a type and, for `varchar(n)`, its length.
pub(crate) fn resolve_type(type_name: &TypeName) -> Result<(Type, Option<usize>), SqlError> {
    let position = type_name.position;
    // A refcursor is the cursor's name; it has no type of its own here.
    let name = if type_name.name == "refcursor" { "text" } else { &type_name.name };
    let ty = match lookup_type(name) {
        Ok(Some(ty)) => ty,
        Ok(None) => {
            return Err(SqlError::at(
                codes::UNDEFINED_OBJECT,
                format!("type \"{}\" does not exist", type_name.name),
                position,
            ))
        }
        Err(e) => return Err(e.or_at(position)),
    };
    let scalar = ty.element().unwrap_or(ty);
    if scalar == Type::Numeric && !type_name.modifiers.is_empty() {
        let (p,s) = match type_name.modifiers.as_slice() {
            [p] => (*p, 0),
            [p,s] => (*p,*s),
            _ => return Err(SqlError::at("42601", "invalid NUMERIC type modifier".to_string(), position)),
        };
        if !(1..=1000).contains(&p) {
            return Err(SqlError::at("22023", format!("NUMERIC precision {} must be between 1 and 1000", p), position));
        }
        if !(-1000..=1000).contains(&s) {
            return Err(SqlError::at("22023", format!("NUMERIC scale {} must be between -1000 and 1000", s), position));
        }
        return Ok((ty, Some(((p << 16) | (s & 2047)) as usize)));
    }
    if scalar == Type::Interval { return interval_typmod(type_name).map(|m| (ty, m)); }
    if timed(scalar) {
        // PostgreSQL also warns when it takes 6 for a higher precision.
        if let [n] = type_name.modifiers.as_slice() {
            if *n >= 0 { return Ok((ty, usize::try_from((*n).min(6)).ok())); }
        }
    }
    if matches!(scalar, Type::Varchar | Type::Bpchar) {
        let label = if scalar == Type::Bpchar { "char" } else { "varchar" };
        return match type_name.modifiers.as_slice() {
            [] if type_name.name.trim_end_matches("[]") == "character" => Ok((ty, Some(1))),
            [] => Ok((ty, None)),
            [n] => {
                if *n < 1 {
                    Err(SqlError::at(codes::INVALID_PARAMETER_VALUE, format!("length for type {} must be at least 1", label), position))
                } else if *n > 10485760 {
                    Err(SqlError::at(codes::INVALID_PARAMETER_VALUE, format!("length for type {} cannot exceed 10485760", label), position))
                } else {
                    Ok((ty, usize::try_from(*n).ok()))
                }
            }
            _ => Err(SqlError::at(codes::SYNTAX_ERROR, String::from("invalid type modifier"), position)),
        };
    }
    if scalar.is_bits() {
        let label = scalar.internal_name();
        return match type_name.modifiers.as_slice() {
            [] => Ok((ty, None)),
            [n] if *n < 1 => Err(SqlError::at(codes::INVALID_PARAMETER_VALUE, format!("length for type {} must be at least 1", label), position)),
            [n] => usize::try_from(*n).ok().filter(|&n| n <= types::MAX_BITS).map(|n| (ty, Some(n))).ok_or_else(||
                SqlError::at(codes::INVALID_PARAMETER_VALUE, format!("length for type {} cannot exceed {}", label, types::MAX_BITS), position)),
            _ => Err(SqlError::at(codes::INVALID_PARAMETER_VALUE, String::from("invalid type modifier"), position)),
        };
    }
    if !type_name.modifiers.is_empty() {
        return Err(SqlError::at(
            codes::SYNTAX_ERROR,
            format!("type modifier is not allowed for type \"{}\"", ty.internal_name()),
            position,
        ));
    }
    Ok((ty, None))
}

/// The OID of a pseudo-type that a NULL can be cast to.
fn pseudo_type(name: &str) -> Option<u32> {
    match name {
        "anyarray" => Some(2277), "anyelement" => Some(2283), "any" => Some(2276),
        "record" => Some(2249), "cstring" => Some(2275), _ => None,
    }
}

/// Whether the type's modifier is the precision of its seconds, and no more.
pub(crate) fn timed(scalar: Type) -> bool { matches!(scalar, Type::Time | Type::Timetz | Type::Timestamp | Type::Timestamptz) }

/// The type and the precision of `current_timestamp(p)` and the like.
pub(crate) fn now_precision(name: &str, args: &[Expr]) -> Option<(Type, usize)> {
    let ty = match name {
        "current_time" => Type::Timetz,
        "current_timestamp" => Type::Timestamptz,
        "localtime" => Type::Time,
        "localtimestamp" => Type::Timestamp,
        _ => return None,
    };
    match args { [Expr { kind: ExprKind::Number(n), .. }] => n.parse::<usize>().ok().map(|n| (ty, n.min(6))), _ => None }
}

/// The modifier of `interval(p)` or `interval day to second(p)`: the parser
/// gives `[p]`, or `[p or -1, mask of fields]`. None keeps everything.
fn interval_typmod(type_name: &TypeName) -> Result<Option<usize>, SqlError> {
    let (precision, mask) = match type_name.modifiers.as_slice() {
        [] => return Ok(None),
        [p] if *p >= 0 => (*p, i64::from(types::INTERVAL_ALL_FIELDS)),
        [p, mask] => (*p, *mask),
        _ => return Err(SqlError::at("42601", "invalid INTERVAL type modifier".to_string(), type_name.position)),
    };
    let precision = if precision < 0 { i64::from(types::INTERVAL_ANY_PRECISION) } else { precision.min(6) };
    if mask == i64::from(types::INTERVAL_ALL_FIELDS) && precision == i64::from(types::INTERVAL_ANY_PRECISION) { return Ok(None); }
    Ok(usize::try_from((mask << 16) | precision).ok())
}

/// PostgreSQL stores the signed scale in the low eleven bits.
pub(crate) fn precision(raw: usize) -> (i32,i32) {
    ((raw >> 16) as i32, ((raw as i32 & 2047) ^ 1024) - 1024)
}

/// PostgreSQL's type modifier: the declared length plus the four bytes of a
/// value's header, except for bit strings, whose modifier is the length, and
/// for dates and times.
pub(crate) fn typmod_of(ty: Type, max_length: Option<usize>) -> i32 {
    let scalar = ty.element().unwrap_or(ty);
    let header = if scalar.is_bits() || scalar == Type::Interval || timed(scalar) { 0 } else { 4 };
    max_length.and_then(|n| i32::try_from(n).ok()).and_then(|n| n.checked_add(header)).unwrap_or(-1)
}

/// The name PostgreSQL gives an output column that has no alias (its `FigureColname`), with
/// a strength: 2 for a column or function name, 1 for a type name or `case`, 0 for none.
fn figure_name(expr: &Expr) -> (Option<String>, u8) {
    match &expr.kind {
        ExprKind::Exists(_) => (Some(String::from("exists")), 2),
        ExprKind::ArrayQuery(_) => (Some("array".to_string()),2),
        ExprKind::Function { name,args,.. } if name == "#collate" || name.starts_with(crate::rules::PATH) =>
            args.first().map(figure_name).unwrap_or((None,0)),
        ExprKind::Function { name,.. } if name == "#collation_for" => (Some("pg_collation_for".to_string()),2),
        ExprKind::Function { name,.. } if name.starts_with("#field") =>
            (name.strip_prefix("#field").map(|s| s.to_string()),2),
        ExprKind::Function { name,args,.. } if name.starts_with("#get") =>
            args.first().map(figure_name).unwrap_or((None,0)),
        ExprKind::Function { name,.. } if name.starts_with("#any") || name.starts_with("#all") => (None,0),
        ExprKind::Scalar(q) => match q.items.first() {
            Some(sql::SelectItem::Expr { expr, alias }) => (Some(alias.clone().unwrap_or_else(|| column_name(expr))), 2),
            _ => (None, 0),
        },
        ExprKind::Column { table: Some(table), name } if name == sql::WHOLE_ROW =>
            (table.rsplit('\0').next().map(String::from), 2),
        ExprKind::Column { name, .. } => (Some(name.clone()), 2),
        ExprKind::Function { name, .. } if matches!(name.as_str(), "similar" | "!similar") => (None,0),
        ExprKind::Function { name, args, .. } if name == "#json format" => args.first().map(figure_name).unwrap_or((None,0)),
        ExprKind::Function { name, .. } if name.starts_with("#json") =>
            crate::json_sql::label(name).map_or((None,0), |n| (Some(n.to_string()),2)),
        ExprKind::Function { name, .. } if name == "#xmlisdocument" => (None,0),
        ExprKind::Function { name, .. } if name.starts_with("#xml") => (name.strip_prefix('#').map(String::from),2),
        ExprKind::Function { name, .. } => (Some(name.split_once('\0').map_or_else(
            || name.trim_start_matches(sql::WRITTEN), |p| p.1).to_string()), 2),
        // A bit string literal is a cast only inside the server. Stored
        // expressions have no positions, so the operand has to be a literal.
        ExprKind::Cast { operand, type_name } if type_name.name == "bit" && operand.position == expr.position
            && matches!(operand.kind, ExprKind::String(_)) => (None, 0),
        ExprKind::Cast { operand, type_name } => {
            let (inner, strength) = figure_name(operand);
            if strength >= 2 {
                return (inner, strength);
            }
            let name = match lookup_type(&type_name.name) {
                _ if crate::builtin_domains::lookup(&type_name.name).is_some() => String::from(crate::builtin_domains::lookup(&type_name.name)
                    .and_then(|(id,_)| crate::builtin_domains::label(id)).unwrap_or_default()),
                Ok(Some(ty)) => String::from(ty.element().unwrap_or(ty).internal_name()),
                _ => {
                    let name = type_name.name.trim_end_matches("[]");
                    crate::builtin::object(name).map_or_else(|| name.to_string(),|n| n.name)
                }
            };
            (Some(name), 1)
        }
        ExprKind::Modified(call,_) => figure_name(call),
        ExprKind::Case { else_result, .. } => {
            if let Some(e) = else_result {
                let name = figure_name(e);
                if name.1 == 2 { return name; }
            }
            (Some(String::from("case")), 1)
        }
        _ => (None, 0),
    }
}

pub(crate) fn column_name(expr: &Expr) -> String {
    figure_name(expr).0.unwrap_or_else(|| String::from("?column?"))
}

use crate::join::{RowKind, Scope};

pub(crate) struct Binder<'a> {
    pub engine: Option<&'a crate::Engine>,
    pub scope: Option<&'a Scope>,
    /// The clause being bound, for messages: `WHERE`, `UPDATE`, `VALUES`, `LIMIT`.
    pub clause: &'static str,
    pub aggregates_allowed: bool,
    /// Set where column references are not allowed: the SQLSTATE and message to report.
    pub column_ban: Option<(&'static str, &'static str)>,
    in_aggregate: bool,
    pub aggregates: Vec<AggSpec>,
    /// While an aggregate is bound for a query further out: what it lifted.
    raised: Option<Vec<Lift>>,
    pub named: Vec<(sql::Ident, sql::Window)>,
    pub windows: Vec<crate::window::Call>,
    pub srfs: Vec<(usize, crate::srf::Function)>,
    pub extra: usize,
    pub in_window: bool,
    pub grouping: Vec<Bound>,
    /// The type of the column that INSERT writes a subscript's element of.
    pub(super) target: Option<Type>,
    /// The one argument of the last call bound, if it is a row, and where the
    /// call is: `column(row)` is only tried once no function takes the row.
    pub(crate) row_argument: Option<(usize, Bound)>,
    /// Expressions that a call made from bound parts refers to. Binding them
    /// again would double the work at every level of nesting.
    pub(crate) ready: Vec<Bound>,
}

pub(super) fn not_exist_operator(left: Type, symbol: &str, right: Type, position: usize) -> SqlError {
    SqlError::at(
        codes::UNDEFINED_FUNCTION,
        format!("operator does not exist: {} {} {}", left.name(), symbol, right.name()),
        position,
    )
    .with_hint("No operator matches the given name and argument types. You might need to add explicit type casts.".to_string())
}

fn not_exist_prefix(symbol: &str, ty: Type, position: usize) -> SqlError {
    SqlError::at(codes::UNDEFINED_FUNCTION, format!("operator does not exist: {} {}", symbol, ty.name()), position)
        .with_hint("No operator matches the given name and argument type. You might need to add an explicit type cast.".to_string())
}

/// The type of an argument as its caller sees it: `oid`, not what holds it.
fn seen_type(b: &Bound) -> String {
    let seen = match crate::builtin_domains::bound_member(b) {
        Some(Member::Domain(id,array)) => crate::builtin_domains::full_label(id,array),
        _ => None,
    };
    seen.unwrap_or_else(|| b.ty.name().to_string())
}

/// Whether an argument has a type such as `oid` or `name`, which arithmetic
/// isn't defined for although numbers or text hold it.
fn nominal(b: &Bound) -> bool { matches!(crate::builtin_domains::bound_member(b),Some(Member::Domain(..))) }

/// A value for a JSON function. JSON has an `oid` or a `regclass` as a string
/// with its text, also as a field of a row.
fn spelled(b: Bound) -> Bound {
    let mut b = b;
    if let Kind::Call(name, items) = &mut b.kind {
        if name == "#row" || name.starts_with("#whole\0") {
            *items = std::mem::take(items).into_iter().map(spelled).collect();
            return b;
        }
    }
    named(b)
}

/// Whether the function or aggregate makes JSON of any value.
fn makes_json(name: &str) -> bool {
    matches!(name,"to_json" | "to_jsonb" | "row_to_json" | "array_to_json" | "json_build_array" | "json_build_object"
        | "jsonb_build_array" | "jsonb_build_object") || crate::json_sql::aggregate(name).is_some()
        || matches!(crate::json_sql::label(name),Some("json_object" | "json_array" | "json_scalar" | "json_arrayagg" | "json_objectagg"))
}

pub(crate) fn not_exist_function(name: &str, args: &[Bound], position: usize) -> SqlError {
    let name = name.trim_start_matches(sql::WRITTEN);
    let types: Vec<String> = args.iter().map(seen_type).collect();
    let name = name.strip_prefix("#ext").unwrap_or(name);
    SqlError::at(
        codes::UNDEFINED_FUNCTION,
        format!("function {}({}) does not exist", name, types.join(", ")),
        position,
    )
}

fn numeric_rank(ty: Type) -> u8 {
    match ty {
        Type::Int4 => 1,
        Type::Int8 => 2,
        Type::Numeric => 3,
        Type::Float4 => 4,
        Type::Float8 => 5,
        _ => 0,
    }
}

/// The type two branches of a `CASE` or arguments of `COALESCE` share, if any.
pub(super) fn unify(a: Type, b: Type) -> Option<Type> {
    if a == b {
        return Some(a);
    }
    if let (Some(x),Some(y)) = (a.element(),b.element()) { return unify(x,y).map(Type::array); }
    if matches!((a,b),(Type::Inet,Type::Cidr) | (Type::Cidr,Type::Inet)) { return Some(Type::Inet); }
    // An interval isn't one of the date and time types.
    if (a.temporal().is_some() || b.temporal().is_some()) && a != Type::Interval && b != Type::Interval {
        if implicit_cast(a,b) { return Some(b); }
        if implicit_cast(b,a) { return Some(a); }
    }
    if a.is_numeric() && b.is_numeric() {
        return Some(if numeric_rank(a) >= numeric_rank(b) { a } else { b });
    }
    if a.is_text() && b.is_text() {
        return Some(Type::Text);
    }
    // Each converts to the other, so the first one stays.
    if a.is_bits() && b.is_bits() {
        return Some(a);
    }
    None
}

impl<'a> Binder<'a> {
    /// The type of an expression with these branches. The keys of an index and
    /// of partitions are stored as they were computed once, when strings of
    /// several types were `text`, so they stay so. A query whose expression has
    /// another type doesn't take it for the key of such an index.
    fn branches(&self, bounds: &[Bound], context: &str) -> Result<Type, SqlError> {
        shared_type(bounds,context,!matches!(self.clause,
            "index expression" | "index predicate" | "partition key expression" | "transform expression"))
    }

    pub fn query(engine: &'a crate::Engine, scope: Option<&'a Scope>, clause: &'static str) -> Binder<'a> {
        let mut b = Self::new(scope, clause);
        b.engine = Some(engine);
        b
    }

    pub(super) fn subplan(&mut self, q: &sql::Select, at: usize) -> Result<Box<crate::query::Plan>, SqlError> {
        if self.clause=="DEFAULT expression" {
            return Err(SqlError::at("0A000","cannot use subquery in DEFAULT expression".to_string(),at));
        }
        if self.clause=="trigger WHEN condition" {
            return Err(SqlError::at("0A000","cannot use subquery in trigger WHEN condition".to_string(),at));
        }
        if self.clause==crate::copy::FILTER {
            return Err(SqlError::at("0A000","cannot use subquery in COPY FROM WHERE condition".to_string(),at));
        }
        let engine = self.engine.ok_or_else(|| SqlError::at(codes::FEATURE_NOT_SUPPORTED,
            format!("cannot use subquery in {}", if self.clause=="statistics expressions" { "statistics expression" } else { self.clause }), at))?;
        let (mut plan, lifts) = engine.lifting(|| engine.plan(q,self.scope,None))?;
        for lift in lifts {
            plan.outer_slots.push(match lift {
                Lift::Next(_,at) if !self.aggregates_allowed || self.in_aggregate =>
                    return Err(SqlError::at("42803",format!("aggregate functions are not allowed in {}",self.clauses()),at)),
                Lift::Next(spec,_) => {
                    self.aggregates.push(spec);
                    OuterSlot::Own(self.aggregates.len().saturating_sub(1))
                }
                Lift::Beyond(next) => OuterSlot::Passed(self.lift(engine,*next)?),
            });
        }
        Ok(Box::new(plan))
    }

    /// Hand an aggregate to the queries further out, and say which of theirs
    /// it is.
    fn lift(&mut self, engine: &crate::Engine, lift: Lift) -> Result<usize, SqlError> {
        match &mut self.raised {
            Some(raised) => { raised.push(lift); Ok(raised.len().saturating_sub(1)) }
            None => engine.lift(lift),
        }
    }

    pub fn new(scope: Option<&'a Scope>, clause: &'static str) -> Binder<'a> {
        Binder {
            engine: None,
            scope,
            clause,
            aggregates_allowed: false,
            column_ban: None,
            in_aggregate: false,
            aggregates: Vec::new(), raised: None,
            named: Vec::new(), windows: Vec::new(), srfs: Vec::new(),
            extra: 0, in_window: false, grouping: Vec::new(), target: None,
            row_argument: None, ready: Vec::new(),
        }
    }

    pub fn bind(&mut self, e: &Expr) -> Result<Bound, SqlError> {
        if let Some(engine) = self.engine { engine.stack.check()?; }
        let at = e.position;
        let pos = leftmost(e);
        match &e.kind {
            ExprKind::ArrayQuery(q) => {
                let plan = self.subplan(q,at)?;
                let ty = match plan.targets.as_slice() {
                    [t] => t.bound.ty.array(),
                    _ => return Err(SqlError::at("42601","subquery must return only one column".to_string(),at)),
                };
                Ok(Bound::new(Kind::ArrayQuery(plan),ty,pos))
            }
            ExprKind::Scalar(q) => {
                let plan = self.subplan(q, at)?;
                let target = match plan.targets.first() {
                    Some(t) if plan.targets.len() == 1 => &t.bound,
                    _ => return Err(SqlError::at(codes::SYNTAX_ERROR, String::from("subquery must return only one column"), at)),
                };
                Ok(Bound { ty: target.ty, typmod: target.typmod, pos, kind: Kind::Scalar(plan) })
            }
            ExprKind::Exists(q) => {
                let mut plan = self.subplan(q, at)?;
                plan.for_exists();
                if let Some(engine) = self.engine { plan.leave_out(engine,&[]); }
                Ok(Bound::new(Kind::Exists(plan), Type::Bool, pos))
            }
            ExprKind::Quantified { operand, op, all, query } => {
                let left = self.bind(operand)?;
                if let Some(cells) = crate::row_compare::cells(&left) {
                    return self.row_query(cells.to_vec(), op, Some(*all), query, at, pos);
                }
                let plan = self.subplan(query, at)?;
                let right = match plan.targets.first() {
                    Some(t) if plan.targets.len() == 1 => Bound::new(Kind::Column(0), t.bound.ty, at),
                    _ => {
                        let count = if plan.targets.is_empty() { "few" } else { "many" };
                        return Err(SqlError::at(codes::SYNTAX_ERROR, format!("subquery has too {} columns", count), at));
                    }
                };
                if !crate::operator_call::is_comparison(op.symbol()) || self.has_operator(op.symbol()) {
                    let element = right.ty;
                    let mut pair = [left.clone(), Bound::new(Kind::ArrayQuery(plan.clone()), element.array(), pos)];
                    self.quantified_operands(op.symbol(), &mut pair, at)?;
                    let [value, array] = pair;
                    if let Some(found) = self.user_quantified(op.symbol(), value, array, element, *all, at)? {
                        return Ok(found);
                    }
                }
                let (left, right) = self.comparison_operands(left, right, op.symbol(), at)?;
                let op = match op {
                    BinaryOp::NotEq => CmpOp::NotEq,
                    BinaryOp::Lt => CmpOp::Lt,
                    BinaryOp::LtEq => CmpOp::LtEq,
                    BinaryOp::Gt => CmpOp::Gt,
                    BinaryOp::GtEq => CmpOp::GtEq,
                    _ => CmpOp::Eq,
                };
                let kind = Kind::Quantified { left: Box::new(left), op, ty: right.ty, all: *all, plan };
                Ok(Bound::new(kind, Type::Bool, pos))
            }
            ExprKind::Param(_) if self.clause=="trigger WHEN condition" =>
                Err(SqlError::at("42P02","there is no parameter in a trigger WHEN condition".to_string(),at)),
            ExprKind::Param(n) => match self.engine {
                Some(engine) => engine.numbered_parameter(*n, pos),
                None => Err(crate::params::missing(*n, pos)),
            },
            ExprKind::Null => Ok(Bound::new(Kind::Const(Value::Null), Type::Unknown, pos)),
            ExprKind::Bool(b) => Ok(Bound::new(Kind::Const(Value::Bool(*b)), Type::Bool, pos)),
            ExprKind::Number(text) => Ok(number_literal(text, pos)),
            ExprKind::String(s) => Ok(Bound::new(Kind::Const(Value::Text(s.clone())), Type::Unknown, pos)),
            ExprKind::Default => Err(SqlError::at(
                codes::SYNTAX_ERROR,
                String::from("DEFAULT is not allowed in this context"),
                at,
            )),
            ExprKind::Column { table, name } => self.column(table.as_deref(), name, at),
            ExprKind::Unary { op, operand } => {
                let b = self.bind(operand)?;
                let symbol = match op {
                    UnaryOp::Not => None,
                    UnaryOp::Minus => Some("-"),
                    UnaryOp::Plus => Some("+"),
                    UnaryOp::Other(s) => Some(s.as_str()),
                };
                if let Some(symbol) = symbol {
                    if let Some(found) = self.user_operator(symbol, None, &b, at)? { return Ok(found); }
                }
                self.builtin_unary(op, b, at, pos)
            }
            ExprKind::Binary { op, left, right } => {
                let l = self.bind(left)?;
                if let (Some(cells), ExprKind::Scalar(query)) = (crate::row_compare::cells(&l), &right.kind) {
                    let found = self.row_query(cells.to_vec(), op, None, query, at, pos);
                    if let Some(db) = self.engine { db.forget_pins(at); }
                    return found;
                }
                let r = self.bind(right)?;
                if let Some(found) = self.row_test(op.symbol(), &l, &r, at, pos)? {
                    if let Some(db) = self.engine { db.forget_pins(at); }
                    return Ok(found);
                }
                if !matches!(op, BinaryOp::And | BinaryOp::Or) { crate::collations::conflict(left, right)?; }
                self.binary(op, l, r, at, pos)
            }
            ExprKind::IsNull { operand, negated } => {
                let b = self.bind(operand)?;
                Ok(Bound::new(Kind::IsNull { operand: Box::new(b), negated: *negated }, Type::Bool, pos))
            }
            ExprKind::IsBool { operand, value, negated } => {
                let b = self.bind(operand)?;
                let what = format!(
                    "IS {}{}",
                    if *negated { "NOT " } else { "" },
                    match value {
                        Some(true) => "TRUE",
                        Some(false) => "FALSE",
                        None => "UNKNOWN",
                    }
                );
                let b = self.require_bool(b, &what)?;
                Ok(Bound::new(Kind::IsBool { operand: Box::new(b), value: *value, negated: *negated }, Type::Bool, pos))
            }
            ExprKind::IsDistinctFrom { left, right, negated } => {
                let l = self.bind(left)?;
                let r = self.bind(right)?;
                if let (Some(a), Some(b)) = (crate::row_compare::cells(&l), crate::row_compare::cells(&r)) {
                    return self.distinct_cells(a, b, *negated, at, pos);
                }
                let (l, r) = self.comparison_operands(l, r, "=", at)?;
                Ok(Bound::new(Kind::Distinct { left: Box::new(l), right: Box::new(r), negated: *negated }, Type::Bool, pos))
            }
            ExprKind::Between { operand, low, high, negated, symmetric } => {
                let a = self.bind(operand)?;
                let mut lo = self.bind(low)?;
                let mut hi = self.bind(high)?;
                let mut values = Vec::new();
                let a = self.hold(a, false, &mut values);
                if *symmetric {
                    lo = self.hold(lo, false, &mut values);
                    hi = self.hold(hi, false, &mut values);
                }
                let forward = self.between(a.clone(), lo.clone(), hi.clone(), at, pos)?;
                let test = if *symmetric {
                    let backward = self.between(a, hi, lo, at, pos)?;
                    Bound::new(Kind::Or(Box::new(forward), Box::new(backward)), Type::Bool, pos)
                } else {
                    forward
                };
                let test = if *negated { Bound::new(Kind::Not(Box::new(test)), Type::Bool, pos) } else { test };
                Ok(crate::held::once(values, test))
            }
            ExprKind::InList { operand, list, negated } => {
                let a = self.bind(operand)?;
                let mut values = Vec::new();
                // PostgreSQL makes one test of a list without columns.
                let single = list.len() > 1 && !list.iter().any(|e| matches!(e.kind, ExprKind::Column { .. }));
                let a = if list.len() > 1 { self.hold(a, single, &mut values) } else { a };
                let mut tests = Vec::new();
                for item in list {
                    let b = self.bind(item)?;
                    let test = match self.row_test("=", &a, &b, at, pos) {
                        Ok(None) => self.compare(CmpOp::Eq, "=", a.clone(), b, at),
                        Ok(Some(test)) => Ok(test),
                        Err(e) => Err(e),
                    };
                    tests.push(test.map_err(|mut e| {
                        if *negated && e.code == "42883" { e.message = e.message.replacen(" = ", " <> ", 1); }
                        e
                    })?);
                }
                Ok(crate::held::once(values, crate::in_list::list(tests, *negated, pos)))
            }
            ExprKind::Like { operand, pattern, escape, negated, case_insensitive } => {
                let a = self.bind(operand)?;
                let p = self.bind(pattern)?;
                self.like(a, p, escape.as_deref(), *negated, *case_insensitive, at, pos)
            }
            ExprKind::Cast { operand, type_name } => {
                // A NULL of a pseudo-type: clients see that type, and no value is of it.
                if let (ExprKind::Null,Some(oid)) = (&operand.kind,pseudo_type(&type_name.name)) {
                    let null = Bound::new(Kind::Const(Value::Null),Type::Text,pos);
                    // PostgreSQL returns a NULL of anyelement or "any" as text.
                    if matches!(oid,2283|2276) { return Ok(null); }
                    return Ok(Bound::new(Kind::Call(format!("#pseudo{}",oid),vec![null]),Type::Text,pos));
                }
                if let (ExprKind::Param(n), Some(engine)) = (&operand.kind, self.engine) {
                    let declared = engine.declared_oid(*n);
                    if let Some(oid) = crate::params::wire_alias(&type_name.name).filter(|&oid| matches!(declared,0|705) || declared == oid) {
                        let b = engine.numbered_parameter(*n, pos)?;
                        if b.ty == Type::Unknown { engine.infer(*n, oid, pos)?; }
                        return self.cast(Bound { ty: engine.parameter(*n, pos)?.ty, ..b },
                            crate::parameter_type(oid)?, None, at, pos);
                    }
                }
                if let Some(wire) = crate::vectors::wire_of(&type_name.name) { return self.vector_cast(operand,wire,at,pos); }
                if let Some((ty,_)) = crate::builtin::cast_alias(&type_name.name) {
                    let mut arg = self.bind(operand)?;
                    if let Some(db)=self.engine {
                        if type_name.name.starts_with("reg") && !type_name.name.ends_with("[]") { db.stored_literal(&type_name.name,operand,&mut arg)?; }
                    }
                    if let Some((id,array)) = crate::builtin_domains::lookup(&type_name.name) {
                        let from = self.label(&arg);
                        return self.builtin_coerce(arg,id,array,true)?.ok_or_else(|| SqlError::at(codes::CANNOT_COERCE,
                            format!("cannot cast type {} to {}", from, crate::builtin_domains::full_label(id,array).unwrap_or_default()), at));
                    }
                    return Ok(Bound::new(Kind::Call(format!("cast_{}",type_name.name),vec![arg]),ty,pos));
                }
                let (ty,max_length,domain) = match self.engine {
                    Some(db) => db.cast_type(type_name)?,
                    None => crate::named::stored_type(type_name)?,
                };
                if let Some(db) = self.engine { db.warn_precision(ty,type_name); }
                if domain != 0 {
                    let mut b = self.bind(operand)?;
                    self.infer_domain(&mut b,domain,ty)?;
                    let b = self.based(b,domain,ty,true)?;
                    let value = self.cast(b,ty,max_length,at,pos)?;
                    let value = Bound::new(Kind::Call(format!("#domain{}",domain),vec![value]),ty,pos);
                    return Ok(match self.engine { Some(db) => db.shown_in(value,domain), None => value });
                }
                if let (Some(t),ExprKind::Function { name,args,.. }) = (ty.element(),&operand.kind) {
                    if name == "array" {
                        let value = self.array_expr(args,Some(t),pos)?;
                        return self.cast(value,ty,max_length,at,pos);
                    }
                }
                if matches!(&operand.kind, ExprKind::Function { name, .. } if name == "#xmlserialize") {
                    return self.xml_serialize(operand, ty, max_length, at, pos);
                }
                let mut b = self.bind(operand)?;
                if let Some(db) = self.engine { db.widen_row(&mut b, ty); }
                if ty == Type::Text {
                    if let Some(i) = b.kind.column_slot() {
                        let wire = self.scope.and_then(|s| s.columns.get(i)).and_then(|c| c.origin)
                            .and_then(|(id,n)| crate::system::wire(id,n));
                        if matches!(wire,Some((22|30,_))) {
                            return Ok(Bound::new(Kind::Call("vector_text".to_string(),vec![b]),ty,pos));
                        }
                    }
                }
                self.cast(b, ty, max_length, at, pos)
            }
            ExprKind::Modified(call, opts) => match &call.kind {
                ExprKind::Function { name,args,star,distinct,builtin } => self.function(name,args,*star,*distinct,*builtin,at,pos,opts),
                _ => Err(crate::scalar::bad()),
            },
            ExprKind::Function { name, args, .. } if name.starts_with("#json") => self.sql_json(name, args, at, pos),
            ExprKind::Function { name, args, .. } if name.starts_with("#xml") => self.sql_xml(name, args, at, pos),
            ExprKind::Function { name, args, builtin: true, .. } if name == "#collate" => self.collate(args, at),
            ExprKind::Function { name, args, .. } if name.starts_with(crate::rules::PATH) => {
                let (inner, db) = (args.first().ok_or_else(crate::scalar::bad)?, self.engine.ok_or_else(crate::scalar::bad)?);
                let around = db.set_path(crate::rules::marked(name));
                let bound = self.bind(inner);
                db.set_path(around);
                bound
            }
            ExprKind::Function { name, args, .. } if name == "#collation_for" || name == "pg_collation_for" && args.len() == 1 => self.collation_for(args, pos),
            ExprKind::Function { name, args, builtin, .. } if !*builtin && now_precision(name, args).is_some() => {
                let (ty, n) = now_precision(name, args).unwrap_or((Type::Timestamptz, 6));
                if let (Some(db),Some(Expr { kind: ExprKind::Number(raw), .. })) = (self.engine,args.first()) {
                    let written = TypeName { name: String::new(), modifiers: raw.parse().into_iter().collect(), dimensions: 0, position: 0 };
                    db.warn_precision(ty,&written);
                }
                let b = self.function(name, &[], false, false, false, at, pos, &sql::Options::default())?;
                self.cast(b, ty, Some(n), at, pos)
            }
            ExprKind::Function { name, .. } if name.starts_with(crate::record_call::READY) => self.ready_part(name),
            ExprKind::Function { name, args, star, distinct, builtin } => {
                let before = self.call_mark();
                self.function(name, args, *star, *distinct, *builtin, at, pos, &sql::Options::default()).map(crate::in_list::quantified).or_else(|e| {
                    // Not for an error of a call inside an argument.
                    if e.code != "42883" || e.position != Some(at) || *star || *distinct { return Err(e); }
                    match args.as_slice() {
                        [arg] => self.call_field(name,arg,at,e),
                        _ => Err(e),
                    }.or_else(|e| self.catalog_call(name,args,before,at,e))
                })
            }
            ExprKind::Case { operand, whens, else_result } => {
                let old = self.srfs.len();
                let mut values = Vec::new();
                let subject = match operand {
                    Some(o) => {
                        let b = self.bind(o)?;
                        Some(if whens.len() > 1 { self.hold(b, true, &mut values) } else { b })
                    }
                    None => None,
                };
                let mut conditions = Vec::new();
                let mut results = Vec::new();
                for when in whens {
                    let c = self.bind(&when.condition)?;
                    let c = match &subject {
                        Some(s) => self.compare(CmpOp::Eq, "=", s.clone(), c, when.condition.position)?,
                        None => self.require_bool(c, "CASE/WHEN")?,
                    };
                    conditions.push(c);
                    results.push(self.bind(&when.result)?);
                }
                if let Some(e) = else_result {
                    results.push(self.bind(e)?);
                }
                self.check_srf(old,"CASE")?;
                // PostgreSQL looks at ELSE first.
                let mut order: Vec<usize> = (0..results.len()).collect();
                if else_result.is_some() { if let Some(last) = order.pop() { order.insert(0,last); } }
                self.common_domain(&mut results,&order,"CASE")?;
                let ordered: Vec<Bound> = order.iter().filter_map(|&i| results.get(i).cloned()).collect();
                let ty = self.branches(&ordered,"CASE")?;
                let mut coerced = Vec::new();
                for r in results {
                    coerced.push(self.coerce_implicit(r, ty)?);
                }
                let else_result = if else_result.is_some() { coerced.pop().map(Box::new) } else { None };
                let whens: Vec<(Bound, Bound)> = conditions.into_iter().zip(coerced).collect();
                Ok(crate::held::once(values, Bound::new(Kind::Case { whens, else_result }, ty, pos)))
            }
        }
    }

    fn between(&mut self, a: Bound, lo: Bound, hi: Bound, at: usize, pos: usize) -> Result<Bound, SqlError> {
        let ge = match self.row_test(">=", &a, &lo, at, pos)? {
            Some(test) => test,
            None => self.compare(CmpOp::GtEq, ">=", a.clone(), lo, at)?,
        };
        let le = match self.row_test("<=", &a, &hi, at, pos)? {
            Some(test) => test,
            None => self.compare(CmpOp::LtEq, "<=", a, hi, at)?,
        };
        Ok(Bound::new(Kind::And(Box::new(ge), Box::new(le)), Type::Bool, pos))
    }

    /// A column reference by name, as PostgreSQL resolves it.
    fn column(&mut self, table: Option<&str>, name: &str, at: usize) -> Result<Bound, SqlError> {
        if table == Some(SLOT) { return self.slot_at(name.parse().map_err(|_| crate::no_transaction())?, at); }
        if let Some((code, message)) = self.column_ban {
            // A parameter or a PL/pgSQL variable is no column.
            if let Some(db) = self.engine {
                if db.bindings.try_borrow().map_err(|_|crate::no_transaction())?.as_ref().map_or(true,|b|b.arguments) {
                    if let Some(b) = db.local(self.scope, table, name, at)? { return Ok(b); }
                }
            }
            return Err(SqlError::at(code, String::from(message), at));
        }
        if let (sql::WHOLE_ROW, Some(t)) = (name, table) {
            let (schema, t) = qualifier(self.engine, t, "*", at)?;
            if let Some(b) = self.whole(schema, t, at)? { return Ok(b); }
            // A PL/pgSQL variable's row, `NEW.*`.
            let local = match self.engine { Some(db) => db.local(self.scope, Some(t), name, at)?, None => None };
            return match local {
                Some(b) => Ok(b),
                None => Err(self.scope.map_or_else(|| missing_from(t, at), |s| s.missing(t, at))),
            };
        }
        if let Some(db) = self.engine {
            if db.bindings.try_borrow().map_err(|_|crate::no_transaction())?.as_ref().map_or(true,|b|b.arguments) {
                if let Some(b) = db.local(self.scope, table, name, at)? { return Ok(b); }
            }
        }
        let (schema, table) = match table {
            Some(t) => { let (s, t) = qualifier(self.engine, t, name, at)?; (s, Some(t)) }
            None => (None, None),
        };
        let scope = match self.scope {
            Some(scope) => scope,
            None => {
                return Err(match table {
                    Some(t) => missing_from(t, at),
                    None => SqlError::at(codes::UNDEFINED_COLUMN, format!("column \"{}\" does not exist", name), at),
                })
            }
        };
        if name == "tableoid" {
            let mut found = None;
            for c in &scope.columns {
                if table.map_or(false, |t| t != c.table) { continue; }
                if let Some((oid,1)) = c.origin {
                    if found.is_some() {
                        return Err(SqlError::at("42702","column reference \"tableoid\" is ambiguous".to_string(),at));
                    }
                    found = Some(oid);
                }
            }
            // The rows of a table with others below it each know their own.
            let varies = |oid| self.engine.map_or(false,|db| db.tables.values().any(|t| t.oid == oid && (t.part.key.is_some() || t.part.heirs)));
            if let Some(oid) = found.filter(|&oid| !varies(oid)) {
                let v = Bound::new(Kind::Const(Value::Int8(i64::from(oid))),Type::Int8,at);
                return Ok(Bound::new(Kind::Call("cast_oid".to_string(),vec![v]),Type::Int8,at));
            }
        }
        match scope.find_in(schema, table, name, at)? {
            Some(index) => self.column_at(index, at),
            None => {
                if crate::system_columns::is_name(name) {
                    if let Some(index) = crate::system_columns::find(scope, table, name, at)? { return self.column_at(index, at); }
                    if self.clause == "check constraint" {
                        return Err(SqlError::at("42P10",
                            format!("system column \"{}\" reference in check constraint is invalid", name), at));
                    }
                }
                // A column wins over a function of the same name.
                if let Some(t) = table {
                    if self.callable_as_field(name) {
                        let row = sql::Expr { kind: ExprKind::Column { table: Some(t.to_string()),
                            name: sql::WHOLE_ROW.to_string() },position: at,height: 1 };
                        if let Ok(row) = self.bind(&row) {
                            if let Some(b) = self.field_call(row,name,at)? { return Ok(b); }
                        }
                    }
                }
                // Columns of any level win over relations of any level.
                if table.is_none() {
                    if let Some(b) = self.whole(None, name, at)? { return Ok(b); }
                }
                Err(SqlError::at(
                    codes::UNDEFINED_COLUMN,
                    match table {
                        Some(t) => format!("column {}.{} does not exist", t, name),
                        None => format!("column \"{}\" does not exist", name),
                    },
                    at,
                ))
            }
        }
    }

    /// The FROM item `table` as one value, of its row type or of `record`;
    /// `None` if there is no such item. See [`crate::rows`] for the encoding.
    fn whole(&mut self, schema: Option<Option<u32>>, table: &str, at: usize) -> Result<Option<Bound>, SqlError> {
        let Some(scope) = self.scope else { return Ok(None); };
        let Some((slots, whole)) = scope.whole(schema, table, at)? else { return Ok(None); };
        if let (RowKind::Scalar, &[slot]) = (whole.kind, slots.as_slice()) { return self.column_at(slot, at).map(Some); }
        if self.clause == "column generation expression" {
            return Err(SqlError::at("42P17", "cannot use whole-row variable in column generation expression".to_string(), at)
                .with_detail("This would cause the generated column to depend on its own value.".to_string()));
        }
        let oid = match whole.kind { RowKind::Table(oid) if oid != 0 => oid, _ => 2249 };
        // A table's row type keeps the table's names whatever aliases the FROM item gave.
        let names = self.engine.filter(|_| oid != 2249).and_then(|db| db.row_fields(oid))
            .map(|f| f.into_iter().map(|p| p.0).collect::<Vec<_>>())
            .filter(|n| n.len() == slots.len())
            .unwrap_or_else(|| slots.iter().filter_map(|&i| scope.columns.get(i)).map(|c| c.name.clone()).collect());
        if let (Some(i), Some(db)) = (whole.present, self.engine) { db.reached(scope.columns.len().saturating_sub(i))?; }
        let present = match whole.present {
            Some(i) => Kind::Column(i),
            None => Kind::Const(Value::Bool(true)),
        };
        let mut args = vec![Bound::new(present, Type::Bool, at)];
        for i in slots { args.push(self.slot_at(i, at)?); }
        Ok(Some(Bound::new(Kind::Call(crate::rows::whole_name(table, &names), args), Type::Named(oid), at)))
    }

    /// Whether values of `ty` have fields.
    pub fn composite(&self, ty: Type) -> bool {
        matches!(ty, Type::Named(_)) && (ty.oid() == 2249 || self.engine.map_or(false, |db| db.row_fields(ty.oid()).is_some()))
    }

    /// The fields of a composite value, for `(row).*`.
    pub fn fields(&self, row: &Bound) -> Result<Vec<(String, Bound)>, SqlError> {
        if let Kind::Call(name, parts) = &row.kind {
            if let Some((_, names)) = crate::rows::whole_parts(name) {
                return Ok(names.map(String::from).zip(parts.iter().skip(1).cloned()).collect());
            }
            if name == "#row" {
                return Ok(parts.iter().enumerate().map(|(i, b)| (crate::rows::positional(i), b.clone())).collect());
            }
        }
        let declared = match &row.kind {
            // Several OUT parameters make an unnamed row type.
            Kind::User(..) => self.engine.and_then(|db| db.output_fields(row)),
            Kind::Extra(slot) if row.ty.oid() == 2249 => self.srfs.iter().find(|(s,_)| s == slot)
                .map(|(_,f)| f.record.clone()),
            _ => None,
        };
        match declared.or_else(|| self.engine.and_then(|db| db.row_columns(row.ty.oid()))) {
            Some(fields) => Ok(fields.into_iter().enumerate().map(|(i, f)| {
                let b = Bound::new(Kind::Call(format!("#attr{}", i), vec![row.clone()]), f.ty, row.pos);
                (f.name, self.engine.map_or_else(|| b.clone(), |db| db.shown_in(b.clone(), f.domain)))
            }).collect()),
            // A `record` that a function returns has no fields outside FROM.
            None if matches!(row.kind,Kind::User(..)) && row.ty.oid() == 2249 =>
                Err(SqlError::new("42809", "record type has not been registered".to_string())),
            None => Err(SqlError::at("42809", format!("type {} is not composite", row.ty.name()), row.pos)),
        }
    }

    /// `(row).field`.
    fn field(&mut self, row: Bound, field: &str) -> Result<Bound, SqlError> {
        let composite = matches!(row.ty, Type::Named(_));
        let fields = if composite { self.fields(&row).ok() } else { None };
        if let Some((_, b)) = fields.iter().flatten().find(|(name, _)| name == field) { return Ok(b.clone()); }
        let entry = match &row.kind {
            Kind::Call(name, _) => crate::rows::whole_parts(name).map(|p| p.0),
            _ => None,
        };
        Err(match entry {
            Some(entry) => SqlError::at(codes::UNDEFINED_COLUMN, format!("column {}.{} does not exist", entry, field), row.pos),
            None if !composite => SqlError::at("42809", format!(
                "column notation .{} applied to type {}, which is not a composite type", field, row.ty.name()), row.pos),
            None if row.ty.oid() == 2249 => SqlError::at(codes::UNDEFINED_COLUMN,
                format!("could not identify column \"{}\" in record data type", field), row.pos),
            None => SqlError::at(codes::UNDEFINED_COLUMN, format!("column \"{}\" not found in data type {}", field,
                self.engine.map_or_else(|| row.ty.name().to_string(), |db| db.type_name(row.ty))), row.pos),
        })
    }

    /// The scope's column at `index`, as `*` expands it or a name resolves to it.
    pub fn column_at(&mut self, index: usize, at: usize) -> Result<Bound, SqlError> {
        self.reads(index);
        self.slot_at(index, at)
    }

    /// A stored query depends on the columns that it reads one by one, but
    /// not on those of a whole row.
    fn reads(&self, index: usize) {
        if let (Some(db), Some(column)) = (self.engine, self.scope.and_then(|s| s.columns.get(index))) {
            if let Some(origin) = column.origin { db.note_read(origin); }
        }
    }

    fn slot_at(&mut self, index: usize, at: usize) -> Result<Bound, SqlError> {
        let scope = match self.scope {
            Some(scope) => scope,
            None => return Err(SqlError::at(codes::UNDEFINED_COLUMN, String::from("no table to take columns from"), at)),
        };
        let column = match scope.columns.get(index) {
            Some(c) => c,
            None => return Err(SqlError::at(codes::UNDEFINED_COLUMN, String::from("column index out of range"), at)),
        };
        scope.allowed(index, at)?;
        if let Some(db) = self.engine { db.reached(scope.columns.len().saturating_sub(index))?; }
        if let (Some(db),Some((oid,n)))=(self.engine,column.origin) {
            if !db.defining_view.get() && !db.sec().admin(db.relation_role()) && (oid>=16384 || oid==crate::grants::SUBSCRIPTIONS) {
                if let Some(t)=db.tables.of(oid).or_else(||db.virtuals.get(&crate::namespace::key(11,"pg_subscription"))) {
                    db.table_right(t,"select",&[usize::try_from(n).unwrap_or(0).saturating_sub(1)])?;
                }
            }
        }
        // A catalog's `oid`, `name` and `reg*` columns compare as a table's do.
        let wire = column.wire.or_else(|| {
            let (table,attribute) = column.origin.filter(|o| o.0 < 16384)?;
            let oid = crate::system::wire(table,attribute)?.0;
            if crate::vectors::label(oid).is_some() { return Some(oid); }
            let (id,array) = crate::builtin_domains::of_wire(oid)?;
            (crate::builtin_domains::base(id,array) == column.ty).then_some(oid)
        });
        let kind = match wire { Some(oid) => Kind::WireColumn(index,oid), None => Kind::Column(index) };
        Ok(Bound { kind, ty: column.ty, typmod: column.typmod, pos: at })
    }

    /// Requires a boolean, converting a string literal; PostgreSQL's `coerce_to_boolean`.
    pub fn require_bool(&mut self, b: Bound, what: &str) -> Result<Bound, SqlError> {
        match b.ty {
            Type::Bool => Ok(b),
            Type::Unknown => self.coerce_implicit(b, Type::Bool),
            other => Err(SqlError::at(
                codes::DATATYPE_MISMATCH,
                format!("argument of {} must be type boolean, not type {}", what, other.name()),
                b.pos,
            )),
        }
    }

    /// Converts `b` to `to` if PostgreSQL would in this context. `None` means no such cast.
    /// String literals are converted on the spot, so their errors point at the literal.
    pub fn try_coerce(
        &mut self,
        b: Bound,
        to: Type,
        max_length: Option<usize>,
        coercion: Coercion,
        pos: usize,
    ) -> Result<Option<Bound>, SqlError> {
        let stringy = matches!(to.element().unwrap_or(to), Type::Text | Type::Varchar | Type::Bpchar);
        let mut b = if stringy && coercion != Coercion::Implicit { worded(b) } else { b };
        if b.ty != to {
            if let Some(found) = self.user_conversion(&b, to, coercion, pos)? { return Ok(found); }
        }
        if matches!(to.element().unwrap_or(to),Type::Named(_)) && b.ty != to {
            if let Some(db) = self.engine {
                if !Self::reaches(db, b.ty, to, coercion) { return Ok(None); }
                if let Kind::Const(v) = &b.kind {
                    let value = if coercion == Coercion::Explicit { db.named_cast(to,v) } else { db.named_value(to,v) }
                        .map_err(|e| e.or_at(b.pos))?;
                    if b.ty == Type::Unknown { db.note_literal_type(to); }
                    return Ok(Some(Bound::new(Kind::Const(value),to,pos)));
                }
                if let Kind::Param(n) = b.kind {
                    if b.ty == Type::Unknown { db.infer(n,to.oid(),b.pos)?; }
                }
            }
            let mut args = vec![b];
            // A written cast cuts strings that an assignment refuses.
            if coercion == Coercion::Explicit { args.push(Bound::new(Kind::Const(Value::Bool(true)),Type::Bool,pos)); }
            return Ok(Some(Bound::new(Kind::Call("#named".to_string(),args),to,pos)));
        }
        let typmod = typmod_of(to, max_length);
        // An integer becomes the rightmost bits, not the first ones.
        if to == Type::Bit && matches!(b.ty, Type::Int4 | Type::Int8) && coercion == Coercion::Explicit {
            if let Some(n) = max_length.and_then(|n| i32::try_from(n).ok()) {
                let (from, n) = (b.ty, Bound::new(Kind::Const(Value::Int4(n)), Type::Int4, pos));
                let call = crate::scalar::bind(self, "#extint_bit", vec![b, n], vec![from, Type::Int4], to, pos)?;
                return Ok(Some(Bound { typmod, ..call }));
            }
        }
        let scalar = to.element().unwrap_or(to);
        let truncate = if coercion == Coercion::Explicit && (timed(scalar)
            || matches!(scalar, Type::Varchar | Type::Bpchar | Type::Numeric | Type::Bit | Type::Varbit | Type::Interval)) { max_length } else { None };
        if b.ty == Type::Unknown {
            if let (Kind::Param(n), Some(engine)) = (&b.kind, self.engine) {
                engine.infer(*n, to.oid(), b.pos)?;
                b.ty = to;
            }
            if let Kind::Const(value) = &b.kind {
                let value = match value {
                    Value::Text(s) if to == Type::Interval && max_length.is_some() => {
                        let style = match self.engine {
                            Some(db) => db.clock()?.zone.style().intervals,
                            None => types::Intervals::Postgres,
                        };
                        types::parse_interval_of(s, typmod, style).map_err(|e| e.or_at(b.pos))?
                    }
                    // xmloption decides whether it has to be a document. A rebound
                    // DEFAULT was checked when it was made.
                    Value::Text(s) if scalar == Type::Xml => match self.engine {
                        Some(db) => types::parse_in(to, s, db.clock()?),
                        None => parse_text(to, s),
                    }.map_err(|e| e.or_at(b.pos))?,
                    Value::Text(s) if to.temporal().is_some() || to == Type::Timetz || to.element().is_some() || to.family().is_some() => {
                        // A DEFAULT is rebound without an engine. Literals that
                        // depend on the session wait until it's known.
                        match self.engine {
                            Some(db) => {
                                let value = types::parse_in(to, s, db.clock()?).map_err(|e| e.or_at(b.pos))?;
                                db.note_literal(to, s, b.pos)?;
                                value
                            }
                            None => match types::settled(to, s).map_err(|e| e.or_at(b.pos))? {
                                Some(value) => value,
                                None => return Ok(Some(Bound { kind: Kind::Cast { operand: Box::new(b), truncate, clamped: false }, ty: to, typmod, pos })),
                            },
                        }
                    }
                    // A user's configuration is found by the catalog, which a rebound DEFAULT
                    // has only when it runs.
                    Value::Text(s) if matches!(to, Type::Regconfig | Type::Regdictionary) => match self.engine {
                        Some(db) => {
                            let kept = to == Type::Regconfig && db.rebinding();
                            let value = if kept { db.kept_configuration(s) } else { db.search_object(to, s) }.map_err(|e| e.or_at(b.pos))?;
                            if to == Type::Regconfig { db.note_configuration(s, b.pos)?; }
                            value
                        }
                        None => match parse_text(to, s) {
                            Ok(value) => value,
                            Err(_) => {
                                // A stored text, which keeps what it named.
                                let call = if to == Type::Regdictionary { "#ts:i:regdictionary_kept" } else { crate::literals::KEPT_CONFIGURATION };
                                return Ok(Some(Bound::new(Kind::Call(call.to_string(), vec![Bound { ty: Type::Text, ..b }]), to, pos)));
                            }
                        },
                    },
                    Value::Text(s) => {
                        let value = parse_text(to, s).map_err(|e| e.or_at(b.pos))?;
                        if let Some(db) = self.engine {
                            crate::search::note_literal(db, &value, s, b.pos);
                        }
                        value
                    }
                    other => other.clone(),
                };
                let value = match (value, truncate) {
                    (Value::Array(t,a),Some(n)) => crate::arrays::typmod(t,&a,n,true)?,
                    (Value::Number(x), Some(n)) => {
                        let (p,s) = precision(n);
                        Value::Number(x.coerce(p,s)?)
                    }
                    (Value::Bpchar(s), Some(n)) => types::bpchar(&s, n, true)?,
                    (Value::Text(s), Some(n)) => Value::Text(s.chars().take(n).collect()),
                    (Value::Bit(s), Some(n)) => Value::Bit(types::fit_bits(&s, n, false, true)?),
                    (Value::Varbit(s), Some(n)) => Value::Varbit(types::fit_bits(&s, n, true, true)?),
                    (Value::Timetz(t), Some(_)) => Value::timetz(types::temporal_modify(&t.0, typmod)?, t.1),
                    (Value::Temporal(t), Some(_)) => Value::Temporal(types::temporal_modify(&t, typmod)?),
                    (v, _) => v,
                };
                return Ok(Some(Bound { kind: Kind::Const(value), ty: to, typmod, pos }));
            }
        }
        if let Kind::NumericLiteral(text) = &b.kind {
            if matches!(to,Type::Float4 | Type::Float8) {
                let value = parse_text(to, text)?;
                return Ok(Some(Bound { kind: Kind::Const(value), ty: to, typmod, pos }));
            }
        }
        if matches!(to, Type::Regconfig | Type::Regdictionary) && b.ty.is_text() {
            return Ok(Some(Bound::new(Kind::Call(named_input(to), vec![b]), to, pos)));
        }
        // A number is named by the database that runs the cast.
        if matches!(to, Type::Regconfig | Type::Regdictionary) && matches!(b.ty, Type::Int2 | Type::Int4 | Type::Int8) && cast_allowed(b.ty, to, coercion) {
            let text = Bound::new(Kind::Cast { operand: Box::new(b), truncate: None, clamped: false }, Type::Text, pos);
            return Ok(Some(Bound::new(Kind::Call(named_input(to), vec![text]), to, pos)));
        }
        if b.ty == to && truncate.is_none() {
            return Ok(Some(Bound { typmod: if max_length.is_some() { typmod } else { b.typmod }, pos, ..b }));
        }
        if b.ty != to && !cast_allowed(b.ty, to, coercion) {
            return Ok(None);
        }
        Ok(Some(Bound { kind: Kind::Cast { operand: Box::new(b), truncate, clamped: false }, ty: to, typmod, pos }))
    }

    /// An implicit conversion the caller already knows exists.
    pub fn coerce_implicit(&mut self, b: Bound, to: Type) -> Result<Bound, SqlError> {
        let (from, pos) = (b.ty, b.pos);
        match self.try_coerce(b, to, None, Coercion::Implicit, pos)? {
            Some(b) => Ok(b),
            None => Err(SqlError::at(
                codes::DATATYPE_MISMATCH,
                format!("cannot convert type {} to {}", from.name(), to.name()),
                pos,
            )),
        }
    }

    /// An explicit cast, `x::type` or `CAST(x AS type)`.
    fn cast(&mut self, b: Bound, to: Type, max_length: Option<usize>, at: usize, pos: usize) -> Result<Bound, SqlError> {
        // A cast of a pseudo-type's NULL leaves the pseudo-type.
        let b = match &b.kind {
            Kind::Call(name,args) if name.starts_with("#pseudo") => args.first().cloned().unwrap_or(b),
            _ => b,
        };
        let b = match to {
            Type::Text => named(b),
            Type::Int4 | Type::Int8 => crate::builtin_domains::numbered(b),
            _ => b,
        };
        let from = self.label(&b);
        // `x::oid::int8`: the value stays, but is no `oid` any more.
        let seen = b.wire().or_else(|| crate::builtin::wire(&b).map(|w| w.0));
        // A `"char"` has its code as an integer, and is no other type's text.
        if seen == Some(18) && !to.is_text() {
            if to == Type::Int4 { return Ok(Bound::new(Kind::Call("cast_charcode".to_string(),vec![b]),to,pos)); }
            return Err(SqlError::at(codes::CANNOT_COERCE,
                format!("cannot cast type \"char\" to {}", self.engine.map_or_else(|| to.name().to_string(), |db| db.type_name(to))), at));
        }
        let vector = matches!(seen,Some(22|30));
        if vector && to == Type::Text { return Ok(Bound::new(Kind::Call("vector_text".to_string(),vec![b]),to,pos)); }
        let relabels = b.ty == to && (vector || seen.map_or(false,crate::builtin_domains::is_wire));
        if relabels || to == Type::Text && b.wire().is_some() {
            return Ok(Bound::new(Kind::Cast { operand: Box::new(b), truncate: None, clamped: false },to,pos));
        }
        // A `ROW(...)` of the wrong width is refused here, where PostgreSQL points.
        if let (Kind::Call(name, items), Some(db)) = (&b.kind, self.engine) {
            if name == "#row" && b.ty.oid() == 2249 {
                if let Some(fields) = db.row_fields(to.oid()).filter(|f| f.len() != items.len()) {
                    let detail = if items.len() < fields.len() { "few" } else { "many" };
                    return Err(SqlError::at(codes::CANNOT_COERCE,
                        format!("cannot cast type record to {}", db.type_name(to)), at)
                        .with_detail(format!("Input has too {} columns.", detail)));
                }
            }
        }
        match self.try_coerce(b, to, max_length, Coercion::Explicit, pos)? {
            Some(b) => Ok(b),
            None => Err(SqlError::at(
                codes::CANNOT_COERCE,
                format!("cannot cast type {} to {}", from, self.engine.map_or_else(|| to.name().to_string(), |db| db.type_name(to))),
                at,
            )),
        }
    }

    /// A parameter of no type yet that goes into the domain `domain` is of the
    /// domain, as PostgreSQL reports it; its values have the base type `ty`.
    fn infer_domain(&self, b: &mut Bound, domain: u32, ty: Type) -> Result<(), SqlError> {
        if domain == 0 || b.ty != Type::Unknown || crate::builtin_domains::is(domain) { return Ok(()); }
        let (Some(db),Kind::Param(n)) = (self.engine,&b.kind) else { return Ok(()); };
        let Some((own,_)) = db.user_parameter(domain) else { return Ok(()); };
        // An array column of a domain over a single value takes the domain's array.
        let array = ty.element().is_some() && own.element().is_none();
        let oid = if array { domain.saturating_add(1) } else { domain };
        db.infer(*n,oid,b.pos)?;
        b.ty = ty;
        Ok(())
    }

    /// Converts a value for a column in `INSERT` or `UPDATE`.
    pub fn assign(&mut self, b: Bound, column: &ColumnDef) -> Result<Bound, SqlError> {
        self.assign_what(b, column, "expression")
    }

    /// The clause, as an error names all the expressions of its kind.
    fn clauses(&self) -> &'static str {
        match self.clause {
            "trigger WHEN condition" => "trigger WHEN conditions",
            "index expression" => "index expressions",
            "index predicate" => "index predicates",
            "partition key expression" => "partition key expressions",
            "column generation expression" => "column generation expressions",
            other => other,
        }
    }

    /// The type of `b` as an error names it.
    pub(crate) fn label(&self, b: &Bound) -> String { self.label_of(b.ty, b.wire()) }

    fn label_of(&self, ty: Type, wire: Option<u32>) -> String {
        match (self.engine, wire) {
            (Some(db), Some(oid)) => db.column_label(oid),
            (Some(db), None) => db.type_name(ty),
            (None, _) => ty.name().to_string(),
        }
    }

    /// `assign` of what an error calls `what`.
    pub(crate) fn assign_what(&mut self, b: Bound, column: &ColumnDef, what: &str) -> Result<Bound, SqlError> {
        let mut b = b;
        self.infer_domain(&mut b,column.domain,column.ty)?;
        let (ty, wire, pos) = (b.ty, b.wire(), b.pos);
        let coerced = if crate::builtin_domains::is(column.domain) {
            self.builtin_coerce(b, column.domain, column.ty.element().is_some(), false)?
        } else {
            let b = self.based(b,column.domain,column.ty,false)?;
            self.try_coerce(b, column.ty, column.max_length, Coercion::Assignment, pos)?
        };
        match coerced {
            Some(b) => Ok(b),
            None => Err(SqlError::at(
                codes::DATATYPE_MISMATCH,
                format!(
                    "column \"{}\" is of type {} but {} is of type {}",
                    column.name,
                    self.engine.map(|db| db.declared_type(column.ty, column.domain))
                        .or_else(|| crate::builtin_domains::full_label(column.domain, column.ty.element().is_some()))
                        .unwrap_or_else(|| column.ty.name().to_string()),
                    what,
                    self.label_of(ty, wire)
                ),
                pos,
            ).with_hint("You will need to rewrite or cast the expression.".to_string())),
        }
    }

    pub(super) fn binary(&mut self, op: &BinaryOp, l: Bound, r: Bound, at: usize, pos: usize) -> Result<Bound, SqlError> {
        if !matches!(op, BinaryOp::And | BinaryOp::Or) {
            if let Some(found) = self.user_operator(op.symbol(), Some(&l), &r, at)? { return Ok(found); }
            let named = |t: Type| matches!(t, Type::Named(_));
            if (named(l.ty) || named(r.ty)) && self.engine.map_or(false, |db| !db.objects.casts.is_empty()) {
                let (a, b) = (l.clone(), r.clone());
                return match self.builtin_binary(op, l, r, at, pos) {
                    Err(e) if e.code == "42883" => self.binary_through_casts(op, a, b, at, pos, e),
                    other => other,
                };
            }
        }
        self.builtin_binary(op, l, r, at, pos)
    }

    /// `LIKE`, `ILIKE` and the operators that they stand for.
    fn like(&mut self, a: Bound, p: Bound, escape: Option<&Expr>, negated: bool, case_insensitive: bool, at: usize, pos: usize)
        -> Result<Bound, SqlError> {
        let symbol = match (negated, case_insensitive) {
            (false, false) => "~~",
            (true, false) => "!~~",
            (false, true) => "~~*",
            (true, true) => "!~~*",
        };
        if !case_insensitive && matches!((a.ty, p.ty), (Type::Bytea, Type::Bytea | Type::Unknown) | (Type::Unknown, Type::Bytea)) {
            let a = self.coerce_implicit(a, Type::Bytea)?;
            let p = self.coerce_implicit(p, Type::Bytea)?;
            let escape = match escape {
                Some(e) => {
                    let b = self.bind(e)?;
                    if !matches!(b.ty, Type::Bytea | Type::Unknown) { return Err(not_exist_function("like_escape", &[p, b], at)); }
                    Some(Box::new(self.coerce_implicit(b, Type::Bytea)?))
                }
                None => None,
            };
            return Ok(Bound::new(Kind::Like { operand: Box::new(a), pattern: Box::new(p), escape, negated, case_insensitive }, Type::Bool, pos));
        }
        if !a.ty.is_text() || !p.ty.is_text() {
            return Err(not_exist_operator(a.ty, symbol, p.ty, at));
        }
        // A citext operand folds case, unless the pattern has a type of its own.
        let folded = a.ty == Type::Citext && matches!(p.ty, Type::Citext | Type::Unknown | Type::Text);
        // LIKE has its own bpchar operator, which keeps the padding.
        let a = if a.ty == Type::Bpchar { a } else { self.coerce_implicit(a, Type::Text)? };
        let p = self.coerce_implicit(p, Type::Text)?;
        let escape = match escape {
            Some(e) => {
                let b = self.bind(e)?;
                if !b.ty.is_text() {
                    return Err(not_exist_function("like_escape", &[p, b], at));
                }
                Some(Box::new(self.coerce_implicit(b, Type::Text)?))
            }
            None => None,
        };
        Ok(Bound::new(Kind::Like {
            operand: Box::new(a), pattern: Box::new(p), escape, negated, case_insensitive: case_insensitive || folded,
        }, Type::Bool, pos))
    }

    pub(super) fn builtin_binary(&mut self, op: &BinaryOp, l: Bound, r: Bound, at: usize, pos: usize)
        -> Result<Bound, SqlError> {
        // A comparison or pattern written with an extension's schema is bound as
        // the plain operator. The other extension operators check the schema
        // where they are bound.
        let plain;
        let op = match op {
            BinaryOp::Other(s) => match crate::extension_schemas::typed_operator(self.engine, s, l.ty, r.ty) {
                Some(local) => { plain = crate::operator_call::binary_op(local); &plain }
                None => op,
            },
            _ => op,
        };
        let cmp = |c: CmpOp| Some(c);
        let comparison = match op {
            BinaryOp::Eq => cmp(CmpOp::Eq),
            BinaryOp::NotEq => cmp(CmpOp::NotEq),
            BinaryOp::Lt => cmp(CmpOp::Lt),
            BinaryOp::LtEq => cmp(CmpOp::LtEq),
            BinaryOp::Gt => cmp(CmpOp::Gt),
            BinaryOp::GtEq => cmp(CmpOp::GtEq),
            _ => None,
        };
        if let Some(found) = crate::geometry::operator(self, op.symbol(), &l, &r, at)? { return Ok(found); }
        if let Some(found) = crate::hstore_ext::operator(self, op.symbol(), &l, &r, at)? { return Ok(found); }
        if let Some(found) = crate::ltree_ext::operator(self, op.symbol(), &l, &r, at)? { return Ok(found); }
        if let symbol @ ("~~" | "!~~" | "~~*" | "!~~*") = op.symbol() {
            return self.like(l, r, None, symbol.starts_with('!'), symbol.ends_with('*'), at, pos);
        }
        if l.ty.is_text() && r.ty.is_text() {
            // The operators of the pattern classes compare bytes, as the ordinary ones do here.
            let c = match op.symbol() {
                "~<~" => Some(CmpOp::Lt),
                "~<=~" => Some(CmpOp::LtEq),
                "~>~" => Some(CmpOp::Gt),
                "~>=~" => Some(CmpOp::GtEq),
                _ => None,
            };
            if let Some(c) = c { return self.compare(c, op.symbol(), l, r, at); }
            if op.symbol() == "^@" {
                return crate::scalar::bind(self, "#extstarts_with", vec![l, r], vec![Type::Text; 2], Type::Bool, at);
            }
        }
        let db = self.engine;
        let family = |t: Type| db.map_or_else(|| t.family(),|db| db.range_family(t));
        // A view stored by an older version may hold what is refused now.
        let strict = db.map_or(true,|db| !db.rebinding());
        if let Some((params,ty)) = crate::extras::operator(op.symbol(),l.ty,r.ty,strict,&family) {
            let name = match (op.symbol(),params.as_slice()) {
                ("||",[Type::Array(_),Type::Array(_)]) => "array_cat",
                ("||",[Type::Array(_),_]) => "array_append",
                ("||",[_,Type::Array(_)]) => "array_prepend",
                _ => op.symbol(),
            };
            return crate::scalar::bind(self,&format!("#ext{}",name),vec![l,r],params,ty,at);
        }
        if matches!(op.symbol(),"@>" | "<@" | "&&" | "<<" | ">>" | "&<" | "&>" | "-|-") && family(l.ty).or(family(r.ty)).is_some() {
            return Err(not_exist_operator(l.ty,op.symbol(),r.ty,at));
        }
        if let Some(found) = crate::search::operator(self, op.symbol(), &l, &r, at)? { return Ok(found); }
        if let Some(found) = crate::extensions::operator(self, op.symbol(), &l, &r, at)? { return Ok(found); }
        let symbol = match op.symbol() {
            "~" if l.ty == Type::Citext => "~*",
            "!~" if l.ty == Type::Citext => "!~*",
            other => other,
        };
        if symbol != op.symbol() {
            if let Some((params,ty)) = crate::scalar::operator(symbol,l.ty,r.ty) {
                return crate::scalar::bind(self,symbol,vec![l,r],params,ty,at);
            }
        }
        if let Some((params,ty)) = crate::scalar::operator(op.symbol(),l.ty,r.ty) {
            return crate::scalar::bind(self,op.symbol(),vec![l,r],params,ty,at);
        }
        if let Some(c) = comparison {
            return self.compare(c, op.symbol(), l, r, at);
        }
        match op {
            BinaryOp::And | BinaryOp::Or => {
                let what = if *op == BinaryOp::And { "AND" } else { "OR" };
                let l = self.require_bool(l, what)?;
                let r = self.require_bool(r, what)?;
                let kind = if *op == BinaryOp::And {
                    Kind::And(Box::new(l), Box::new(r))
                } else {
                    Kind::Or(Box::new(l), Box::new(r))
                };
                Ok(Bound::new(kind, Type::Bool, pos))
            }
            BinaryOp::Add => self.arithmetic(ArithmeticOp::Add, "+", l, r, at, pos),
            BinaryOp::Sub => self.arithmetic(ArithmeticOp::Sub, "-", l, r, at, pos),
            BinaryOp::Mul => self.arithmetic(ArithmeticOp::Mul, "*", l, r, at, pos),
            BinaryOp::Div => self.arithmetic(ArithmeticOp::Div, "/", l, r, at, pos),
            BinaryOp::Mod => self.arithmetic(ArithmeticOp::Mod, "%", l, r, at, pos),
            BinaryOp::Pow => {
                let (l, r) = self.unknowns_as_numbers("^", l, r, at)?;
                if !l.ty.is_numeric() || !r.ty.is_numeric() {
                    return Err(not_exist_operator(l.ty, "^", r.ty, at));
                }
                if (l.ty == Type::Numeric || r.ty == Type::Numeric) && l.ty != Type::Float8 && r.ty != Type::Float8 {
                    return crate::functions::bind(self, "power", vec![l,r], at);
                }
                let l = self.coerce_implicit(l, Type::Float8)?;
                let r = self.coerce_implicit(r, Type::Float8)?;
                Ok(Bound::new(Kind::Pow(Box::new(l), Box::new(r)), Type::Float8, pos))
            }
            BinaryOp::Concat => {
                self.char_joined(&l,&r,at)?;
                // Text joins with anything but an array.
                if !l.ty.is_text() && !r.ty.is_text() || l.ty.element().is_some() || r.ty.element().is_some() {
                    return Err(not_exist_operator(l.ty, "||", r.ty, at));
                }
                let l = self.to_text(l)?;
                let r = self.to_text(r)?;
                Ok(Bound::new(Kind::Concat(Box::new(l), Box::new(r)), Type::Text, pos))
            }
            other => Err(not_exist_operator(l.ty, other.symbol(), r.ty, at)),
        }
    }

    /// Converts an operand of `||` to text, as `textanycat` does with an explicit cast.
    fn to_text(&mut self, b: Bound) -> Result<Bound, SqlError> {
        let b = named(b);
        let (from, pos) = (b.ty, b.pos);
        match self.try_coerce(b, Type::Text, None, Coercion::Explicit, pos)? {
            Some(b) => Ok(b),
            None => Err(SqlError::at(
                codes::CANNOT_COERCE,
                format!("cannot cast type {} to text", from.name()),
                pos,
            )),
        }
    }

    /// PostgreSQL can't choose among `||` of text for a `"char"`. A definition
    /// that an older version stored keeps what it had.
    fn char_joined(&self, l: &Bound, r: &Bound, at: usize) -> Result<(), SqlError> {
        let wire = |b: &Bound| b.wire().or_else(|| crate::builtin::wire(b).map(|w| w.0));
        let is_char = |b: &Bound| b.ty == Type::Text && wire(b) == Some(18);
        let text = |b: &Bound| matches!(b.ty, Type::Text | Type::Varchar | Type::Bpchar | Type::Unknown);
        if !(is_char(l) && text(r) || is_char(r) && text(l)) || self.engine.map_or(true, |db| db.rebinding()) { return Ok(()); }
        let mut e = not_exist_operator(l.ty, "||", r.ty, at);
        let label = |b: &Bound| wire(b).and_then(crate::builtin_domains::shown)
            .map_or_else(|| b.ty.name().to_string(), str::to_string);
        e.code = codes::AMBIGUOUS_FUNCTION;
        e.message = format!("operator is not unique: {} || {}", label(l), label(r));
        e.hint = Some("Could not choose a best candidate operator. You might need to add explicit type casts.".to_string());
        Err(e)
    }

    /// Gives a string literal the type of the other operand of an arithmetic operator.
    fn unknowns_as_numbers(&mut self, symbol: &str, l: Bound, r: Bound, at: usize) -> Result<(Bound, Bound), SqlError> {
        match (l.ty, r.ty) {
            (Type::Unknown, Type::Unknown) => Err(SqlError::at(
                codes::AMBIGUOUS_FUNCTION,
                format!("operator is not unique: unknown {} unknown", symbol),
                at,
            )),
            (Type::Unknown, other) if other.is_numeric() => Ok((self.coerce_implicit(l, other)?, r)),
            (other, Type::Unknown) if other.is_numeric() => {
                let r = self.coerce_implicit(r, other)?;
                Ok((l, r))
            }
            _ => Ok((l, r)),
        }
    }

    fn arithmetic(
        &mut self,
        op: ArithmeticOp,
        symbol: &str,
        l: Bound,
        r: Bound,
        at: usize,
        pos: usize,
    ) -> Result<Bound, SqlError> {
        use Type::*;
        if l.ty == Lsn || r.ty == Lsn { return self.log_position(op, symbol, l, r, at, pos); }
        // Against `money` an unknown literal is money too, except as a factor.
        let literal = if op == ArithmeticOp::Mul { Float8 } else { Money };
        let (l, r) = match (l.ty, r.ty) {
            (Money, Unknown) => { let r = self.coerce_implicit(r, literal)?; (l, r) }
            (Unknown, Money) => (self.coerce_implicit(l, literal)?, r),
            _ => self.unknowns_as_numbers(symbol, l, r, at)?,
        };
        if l.ty == Money || r.ty == Money { return self.money(op, symbol, l, r, at, pos); }
        let result = match (l.ty,r.ty) {
            (Float4,Float4) => Float4,
            (Float4,t) | (t,Float4) if t.is_numeric() => Float8,
            (a,b) if a.is_numeric() && b.is_numeric() => unify(a,b).unwrap_or(a),
            // Either one could become the interval.
            (Time,Time) | (Date,Unknown) | (Unknown,Date) if op == ArithmeticOp::Add => {
                let mut e = SqlError::at("42725",format!("operator is not unique: {} + {}",l.ty.name(),r.ty.name()),at);
                e.hint = Some("Could not choose a best candidate operator. You might need to add explicit type casts.".to_string());
                return Err(e);
            }
            _ => return Err(not_exist_operator(l.ty,symbol,r.ty,at)),
        };
        if op == ArithmeticOp::Mod && matches!(result,Float4 | Float8) {
            return Err(not_exist_operator(l.ty, symbol, r.ty, at));
        }
        let l = self.coerce_implicit(l, result)?;
        let r = self.coerce_implicit(r, result)?;
        Ok(Bound::new(Kind::Arith(op, Box::new(l), Box::new(r)), result, pos))
    }

    /// The operators of `pg_lsn`: the bytes between two positions, and a
    /// position moved by a number of bytes.
    fn log_position(&mut self, op: ArithmeticOp, symbol: &str, l: Bound, r: Bound, at: usize, pos: usize)
        -> Result<Bound, SqlError> {
        use Type::*;
        let number = |t: Type| matches!(t, Int2 | Int4 | Int8 | Numeric);
        let (left, right, ty) = match (op, l.ty, r.ty) {
            (ArithmeticOp::Sub, Lsn | Unknown, Lsn | Unknown) => (Lsn, Lsn, Numeric),
            (ArithmeticOp::Add | ArithmeticOp::Sub, Lsn, t) if t == Unknown || number(t) => (Lsn, Numeric, Lsn),
            (ArithmeticOp::Add, t, Lsn) if t == Unknown || number(t) => (Numeric, Lsn, Lsn),
            _ => return Err(not_exist_operator(l.ty, symbol, r.ty, at)),
        };
        let l = self.coerce_implicit(l, left)?;
        let r = self.coerce_implicit(r, right)?;
        Ok(Bound::new(Kind::Arith(op, Box::new(l), Box::new(r)), ty, pos))
    }

    /// The operators of `money`: with itself, and scaled by a number.
    fn money(&mut self, op: ArithmeticOp, symbol: &str, l: Bound, r: Bound, at: usize, pos: usize)
        -> Result<Bound, SqlError> {
        use Type::*;
        // There is no `numeric` operator, so it becomes double precision.
        let factor = |t: Type| matches!(t, Int2 | Int4 | Int8 | Float4 | Float8 | Numeric);
        let ty = match (op, l.ty, r.ty) {
            (ArithmeticOp::Add | ArithmeticOp::Sub, Money, Money) => Money,
            (ArithmeticOp::Div, Money, Money) => Float8,
            (ArithmeticOp::Mul | ArithmeticOp::Div, Money, t) if factor(t) => Money,
            (ArithmeticOp::Mul, t, Money) if factor(t) => Money,
            _ => return Err(not_exist_operator(l.ty, symbol, r.ty, at)),
        };
        let l = if l.ty == Numeric { self.coerce_implicit(l, Float8)? } else { l };
        let r = if r.ty == Numeric { self.coerce_implicit(r, Float8)? } else { r };
        Ok(Bound::new(Kind::Arith(op, Box::new(l), Box::new(r)), ty, pos))
    }

    /// Resolves the operand types of a comparison, PostgreSQL's way.
    pub(super) fn comparison_operands(&mut self, l: Bound, r: Bound, symbol: &str, at: usize) -> Result<(Bound, Bound), SqlError> {
        use Type::*;
        if matches!(l.ty, Json | JsonPath | Xml | Snapshot | TxidSnapshot) || matches!(r.ty, Json | JsonPath | Xml | Snapshot | TxidSnapshot) {
            return Err(not_exist_operator(l.ty,symbol,r.ty,at));
        }
        if l.ty.element() == Some(Xml) && r.ty.element() == Some(Xml) {
            return Err(SqlError::new("42883", "could not identify an equality operator for type xml".to_string()));
        }
        // A literal beside an `oid`, `name` or `reg*` value is read as one.
        let (l, r) = if r.ty == Unknown {
            let r = self.beside(&l, r)?;
            (l, r)
        } else if l.ty == Unknown {
            let l = self.beside(&r, l)?;
            (l, r)
        } else { (l, r) };
        // A search configuration or dictionary beside a number is its OID.
        let named = |t: Type| matches!(t, Regconfig | Regdictionary);
        let number = |t: Type| matches!(t, Int2 | Int4 | Int8);
        let (l, r) = if named(l.ty) && number(r.ty) { (self.object_number(l)?, r) }
            else if number(l.ty) && named(r.ty) { let r = self.object_number(r)?; (l, r) }
            else { (l, r) };
        match (l.ty, r.ty) {
            (Unknown, Unknown) => {
                let l = self.coerce_implicit(l, Text)?;
                let r = self.coerce_implicit(r, Text)?;
                Ok((l, r))
            }
            (Unknown, other) => Ok((self.coerce_implicit(l, other)?, r)),
            (other, Unknown) => {
                let r = self.coerce_implicit(r, other)?;
                Ok((l, r))
            }
            (Bpchar, Bpchar) | (Citext, Citext) | (Bit, Varbit) | (Varbit, Bit) => Ok((l, r)),
            (a, b) if a.is_text() && b.is_text() => Ok((self.coerce_implicit(l, Text)?, self.coerce_implicit(r, Text)?)),
            (a,b) if a == b => Ok((l,r)),
            (Xid,Int4) | (Int4,Xid) => Ok((l,r)),
            // A `record` compares with any row.
            (a,b) if (a == Named(2249) || b == Named(2249)) && self.composite(a) && self.composite(b) => Ok((l,r)),
            (Cidr,Inet) => Ok((self.coerce_implicit(l,Inet)?,r)),
            (Inet,Cidr) => Ok((l,self.coerce_implicit(r,Inet)?)),
            (a,b) if a.temporal().is_some() && implicit_cast(a,b) => Ok((clamped(self.coerce_implicit(l,b)?),r)),
            (a,b) if b.temporal().is_some() && implicit_cast(b,a) => Ok((l,clamped(self.coerce_implicit(r,a)?))),
            (a, b) if a.is_numeric() && b.is_numeric() => {
                let target = if matches!(a,Float4 | Float8) || matches!(b,Float4 | Float8) {
                    Float8
                } else if a == Numeric || b == Numeric {
                    Numeric
                } else {
                    return Ok((l, r));
                };
                let l = self.coerce_implicit(l, target)?;
                let r = self.coerce_implicit(r, target)?;
                Ok((l, r))
            }
            (a, b) => {
                let mut error = not_exist_operator(a, symbol, b, at);
                // Only the database knows what a user type is called.
                if let Some(db) = self.engine.filter(|_| matches!(a, Named(_)) || matches!(b, Named(_))) {
                    error.message = format!("operator does not exist: {} {} {}", db.type_name(a), symbol, db.type_name(b));
                }
                Err(error)
            }
        }
    }

    pub(crate) fn compare(&mut self, op: CmpOp, symbol: &str, l: Bound, r: Bound, at: usize) -> Result<Bound, SqlError> {
        let pos = l.pos.min(at);
        let (l, r) = self.comparison_operands(l, r, symbol, at)?;
        // Transaction ids wrap around, so they have equality and no order.
        if (l.ty == Type::Xid || r.ty == Type::Xid) && !matches!(op, CmpOp::Eq | CmpOp::NotEq) {
            return Err(not_exist_operator(l.ty,symbol,r.ty,at));
        }
        Ok(Bound::new(Kind::Cmp(op, Box::new(l), Box::new(r)), Type::Bool, pos))
    }

    pub(crate) fn array_expr(&mut self, args: &[Expr], target: Option<Type>, at: usize) -> Result<Bound,SqlError> {
        if args.is_empty() && target.is_none() {
            return Err(SqlError::at("42P18","cannot determine type of empty array".to_string(),at));
        }
        let mut values = Vec::new();
        for arg in args {
            if let ExprKind::Function { name,args,.. } = &arg.kind {
                if name == "array" {
                    values.push(self.array_expr(args,target,arg.position)?);
                    continue;
                }
            }
            values.push(self.bind(arg)?);
        }
        let nested = values.iter().any(|b| b.ty.element().is_some());
        if target.is_none() {
            let order: Vec<usize> = (0..values.len()).collect();
            self.common_domain(&mut values,&order,"ARRAY")?;
        }
        let ty = match target {
            None => self.branches(&values,"ARRAY")?,
            Some(t) if nested => t.array(),
            Some(t) => t,
        };
        let mut items = Vec::new();
        for v in values {
            items.push(if target.is_some() { self.cast(v,ty,None,at,at)? } else { self.coerce_implicit(v,ty)? });
        }
        let name = if nested { "#matrix" } else { "array" };
        Ok(Bound::new(Kind::Call(name.to_string(),items),ty.array(),at))
    }

    /// A call of the user function that overload resolution chose. Pack after
    /// it: STRICT tests the array itself, so a null element must not
    /// short-circuit an expanded call.
    pub fn pinned_call(&mut self, pin: &crate::literals::Pin, args: Vec<Bound>, at: usize) -> Result<Bound,SqlError> {
        let args = if pin.order.is_empty() { args } else {
            pin.order.iter().filter_map(|i| i.and_then(|i| args.get(i).cloned())).collect()
        };
        let mut bound = Vec::new();
        for (arg,&t) in args.into_iter().zip(&pin.arguments) { bound.push(self.coerce_implicit(arg,t)?); }
        if let (Some(i),Some(last)) = (pin.pack,pin.arguments.last()) {
            let items = bound.split_off(i.min(bound.len()));
            bound.push(Bound::new(Kind::Call("array".to_string(),items),last.array(),at));
        }
        Ok(Bound::new(Kind::User(pin.oid,bound),pin.result,at))
    }

    fn set_target(&mut self, f: crate::srf::Function, ty: Type, pos: usize) -> Result<Bound,SqlError> {
        if self.in_aggregate || self.in_window {
            let what = if self.in_aggregate { "aggregate" } else { "window" };
            return Err(SqlError::at("0A000",format!("{} function calls cannot contain set-returning function calls",what),pos));
        }
        if !matches!(self.clause,"SELECT"|"ORDER BY"|"GROUP BY") {
            return Err(SqlError::at("0A000",format!("set-returning functions are not allowed in {}",self.clause),pos));
        }
        if let Some((slot,_)) = self.srfs.iter().find(|(_,old)|old.name==f.name && old.args==f.args && old.user==f.user) {
            return Ok(Bound::new(Kind::Extra(*slot),ty,pos));
        }
        let slot = self.extra;
        self.extra = slot.saturating_add(1);
        self.srfs.push((slot,f));
        Ok(Bound::new(Kind::Extra(slot),ty,pos))
    }

    fn check_srf(&self, old: usize, clause: &str) -> Result<(),SqlError> {
        if let Some((_,f)) = self.srfs.get(old) {
            return Err(SqlError::at("0A000",format!("set-returning functions are not allowed in {}",clause),f.pos));
        }
        Ok(())
    }

    /// A prefix operator that isn't a user's, on a bound operand.
    pub(super) fn builtin_unary(&mut self, op: &UnaryOp, b: Bound, at: usize, pos: usize) -> Result<Bound, SqlError> {
        match op {
            UnaryOp::Not => {
                let b = self.require_bool(b, "NOT")?;
                Ok(Bound::new(Kind::Not(Box::new(b)), Type::Bool, pos))
            }
            UnaryOp::Minus | UnaryOp::Plus => {
                let symbol = if *op == UnaryOp::Minus { "-" } else { "+" };
                if b.ty == Type::Unknown {
                    return Err(SqlError::at("42725", format!("operator is not unique: {} unknown", symbol), at)
                        .with_hint("Could not choose a best candidate operator. You might need to add explicit type casts.".to_string()));
                }
                // The minus of interval takes a time.
                let b = if b.ty == Type::Time && *op == UnaryOp::Minus { self.coerce_implicit(b, Type::Interval)? } else { b };
                if !b.ty.is_numeric() && b.ty != Type::Interval {
                    return Err(not_exist_prefix(symbol, b.ty, at));
                }
                if *op == UnaryOp::Plus {
                    return Ok(Bound { pos, ..b });
                }
                let ty = b.ty;
                Ok(Bound::new(Kind::Neg(Box::new(b)), ty, pos))
            }
            UnaryOp::Other(symbol) if symbol == "~" && matches!(b.ty,Type::Int2 | Type::Int4 | Type::Int8 |
                Type::Inet | Type::Cidr | Type::Macaddr | Type::Macaddr8 |
                Type::Bit | Type::Varbit) => {
                let ty = match b.ty { Type::Cidr => Type::Inet, Type::Varbit => Type::Bit, t => t };
                let b = if b.ty == Type::Varbit { self.coerce_implicit(b, ty)? } else { b };
                crate::scalar::bind(self,"#ext~",vec![b],vec![ty],ty,at)
            }
            UnaryOp::Other(symbol) if b.ty.geo().is_some() => crate::geometry::prefix(symbol,b,at),
            UnaryOp::Other(symbol) if matches!(symbol.as_str(),"%%" | "%#") && matches!(b.ty,Type::Hstore | Type::Unknown) =>
                crate::hstore_ext::prefix(self,symbol,b,at),
            UnaryOp::Other(symbol) if symbol == "!!" && matches!(b.ty,Type::TsQuery | Type::Unknown) =>
                crate::search::negation(self,b,at),
            UnaryOp::Other(symbol) if symbol == "@" && b.ty.is_numeric() =>
                Ok(Bound::new(Kind::Func(Func::Abs,vec![b.clone()]),b.ty,pos)),
            UnaryOp::Other(symbol) if matches!(symbol.as_str(),"|/" | "||/") && (b.ty.is_numeric() || b.ty == Type::Unknown) =>
                crate::scalar::bind(self,&format!("#ext{}",symbol),vec![b],vec![Type::Float8],Type::Float8,at),
            UnaryOp::Other(symbol) => Err(not_exist_prefix(symbol, b.ty, at)),
        }
    }

    fn function(&mut self, name: &str, args: &[Expr], star: bool, distinct: bool, builtin: bool, at: usize, pos: usize, opts: &sql::Options) -> Result<Bound, SqlError> {
        if let Some(written) = name.strip_prefix(sql::WRITTEN) {
            // Only a user's own function answers to such a name.
            let called = written.rsplit('\0').next().unwrap_or(written);
            if self.engine.map_or(false, |db| db.has_user_function(called)) {
                return self.function(written,args,star,distinct,builtin,at,pos,opts);
            }
            let mut types = Vec::new();
            for a in args { types.push(self.bind(a)?.ty.name().to_string()); }
            let shown = if builtin { format!("pg_catalog.{}", written) } else { written.replace('\0', ".") };
            return Err(crate::call_names::no_match(&shown,args,&types,at));
        }
        if let (Some(&(_, symbol, ty)), [arg], false) = (crate::operators::PREFIX.iter().find(|p| p.0 == name), args,
            star || self.engine.map_or(false, |db| db.has_user_function(name))) {
            // The function behind a prefix operator, called by its name.
            let b = self.bind(arg)?;
            let given = b.ty.name().to_string();
            let b = self.coerce_implicit(b, ty).map_err(|_| crate::call_names::no_match(name,args,&[given],at))?;
            return self.builtin_unary(&crate::operators::unary_op(symbol), b, at, pos);
        }
        if let Some(pin) = self.engine.map_or_else(||crate::literals::Pin::read(name).filter(|p|p.operator != 0 && p.oid < 16384),|db|db.fitting_operator(name)) {
            let args = args.iter().map(|e| self.bind(e)).collect::<Result<Vec<_>,_>>()?;
            if let Some(db) = self.engine { db.operator_used(&pin,at)?; }
            return self.pinned_operator(&pin,args,at);
        }
        if let Some(pin) = self.engine.map_or_else(||crate::literals::Pin::read(name),|db|db.fitting(name)) {
            let args = args.iter().map(|e| self.bind(e)).collect::<Result<Vec<_>,_>>()?;
            if let (Some(db),true) = (self.engine,pin.operator != 0) { db.operator_used(&pin,at)?; }
            return self.pinned_call(&pin,args,at);
        }
        if args.iter().any(|a| crate::call_names::label(a).is_some()) && !name.contains('\0')
            && (builtin || !self.engine.map_or(false,|db| db.has_user_function(name))) {
            if let Some(positional) = crate::builtin_names::positional(name,args,at)? {
                return self.function(name,&positional,star,distinct,builtin,at,pos,opts).or_else(|e| {
                    if e.code != "42883" || e.position != Some(at) { return Err(e); }
                    let mut types = Vec::new();
                    for a in args { types.push(self.bind(a)?.ty.name().to_string()); }
                    Err(crate::call_names::no_match(name,args,&types,at))
                });
            }
        }
        if let (Some(place), [Expr { kind: ExprKind::Scalar(q), .. }]) = (name.strip_prefix("#item"), args) {
            return self.assigned_cell(place, q, at);
        }
        if name=="random" && args.is_empty() && matches!(self.clause,
            "column generation expression"|"index expression"|"index predicate"|"partition key expression") {
            return Err(crate::stored::volatility_error(self.clause));
        }
        if name == "merge_action" && args.is_empty() && !star {
            // Only MERGE's RETURNING scope carries the action column.
            if let Some(scope) = self.scope {
                if let Some(&slot) = scope.entry(None,"#merge",at).ok().flatten().as_ref().and_then(|s|s.first()) {
                    return self.column_at(slot,at);
                }
            }
            return Err(SqlError::at("42601","MERGE_ACTION() can only be used in the RETURNING list of a MERGE command".to_string(),at));
        }
        if name == "row" {
            let mut fields = Vec::new();
            for e in args {
                // `ROW(NEW.*)`, where no FROM item has the name.
                if let ExprKind::Column { table: Some(t), name } = &e.kind {
                    if let (sql::WHOLE_ROW, Some(db)) = (name.as_str(), self.engine) {
                        if self.scope.map_or(Ok(None), |s| s.entry(None, t, e.position))?.is_none() {
                            let star = db.local_star(t)?;
                            if !star.is_empty() {
                                fields.extend(star.into_iter().map(|f| f.1));
                                continue;
                            }
                        }
                    }
                }
                let b = self.bind(e)?;
                // `ROW(t.*)` holds t's columns, unlike `f(t.*)`.
                match &b.kind {
                    Kind::Call(call, parts) if crate::rows::whole_parts(call).is_some()
                        && matches!(&e.kind, ExprKind::Column { name, .. } if name == sql::WHOLE_ROW) =>
                    {
                        for p in parts.iter().skip(1) {
                            if let Kind::Column(i) | Kind::WireColumn(i, _) = p.kind { self.reads(i); }
                        }
                        fields.extend(parts.iter().skip(1).cloned());
                    }
                    _ => fields.push(b),
                }
            }
            return Ok(Bound::new(Kind::Call("#row".to_string(),fields),Type::Named(2249),pos));
        }
        if let Some(path) = name.strip_prefix("#put\0") { return self.put(path, args, at); }
        if let (Some(part), [arg]) = (crate::stored_fields::Part::read(name), args) {
            let row = self.bind(arg)?;
            return Ok(part.of(row));
        }
        if let (Some(field), [arg]) = (name.strip_prefix("#field"), args) {
            let mut row = self.bind(arg)?;
            row.pos = crate::record_call::origin(arg);
            let again = if self.callable_as_field(field) { Some(row.clone()) } else { None };
            if let Some(db) = self.engine { db.note_field(at, field, &row); }
            return match (self.field(row, field), again) {
                (Err(missing), Some(row)) => self.field_call(row,field,at)?.ok_or(missing),
                (found, _) => found,
            };
        }
        if matches!(name,"enum_first"|"enum_last"|"enum_range") {
            let values = args.iter().map(|e| self.bind(e)).collect::<Result<Vec<_>,_>>()?;
            if let (Some(db),Some(first)) = (self.engine,values.first()) {
                let ty = first.ty;
                if let Some(crate::named::Named { kind:crate::named::Data::Enum(_),.. }) = db.objects.types.get(&ty.oid()) {
                    let out = if name == "enum_range" { ty.array() } else { ty };
                    return Ok(Bound::new(Kind::Call(format!("#{}",name),values),out,pos));
                }
            }
        }
        if name == "array" { return self.array_expr(args,None,at); }
        if name == "\0variadic" || name.starts_with("\0named:") {
            if let [arg] = args { return self.bind(arg); }
            return Err(SqlError::new("42601","invalid VARIADIC argument".to_string()));
        }
        let over = opts.over.is_some();
        let stats = crate::stats::pair(name);
        let mine = self.engine.map_or(false,|db| db.has_aggregate(name));
        let aggregate = mine || opts.within || stats.is_some() || matches!(name, "every" | "array_agg" | "range_agg" | "range_intersect_agg" |
            "bit_and" | "bit_or" | "bit_xor" | "count" | "sum" | "min" | "max" | "avg" | "string_agg" | "xmlagg" | "bool_or" | "bool_and" | "any_value"
            | "stddev" | "stddev_pop" | "stddev_samp" | "variance" | "var_pop" | "var_samp"
            ) || crate::json_sql::aggregate(name).is_some();
        let old = self.srfs.len();
        if over {
            if self.in_aggregate {
                return Err(SqlError::at("42803","aggregate function calls cannot contain window function calls".to_string(),at));
            }
            if self.in_window { return Err(SqlError::at("42P20","window function calls cannot be nested".to_string(),at)); }
            if !matches!(self.clause,"SELECT"|"ORDER BY"|"DISTINCT ON") {
                return Err(SqlError::at("42P20",format!("window functions are not allowed in {}",self.clauses()),at));
            }
            self.in_window = true;
        }
        if aggregate && self.in_aggregate {
            return Err(SqlError::at(
                codes::GROUPING_ERROR,
                String::from("aggregate function calls cannot be nested"),
                at,
            ));
        }
        let was_in_aggregate = self.in_aggregate;
        self.in_aggregate = was_in_aggregate || (aggregate && !over);
        let json = makes_json(name);
        let mut bound = Vec::new();
        for arg in args {
            match self.bind(arg) {
                Ok(b) => bound.push(if json && !distinct { spelled(b) } else { b }),
                Err(e) => {
                    self.in_aggregate = was_in_aggregate;
                    return Err(e);
                }
            }
        }
        self.row_argument = match bound.as_slice() {
            [b] if self.composite(b.ty) => Some((at,b.clone())),
            _ => None,
        };
        let mut order = Vec::new();
        for key in &opts.order {
            let b = self.bind(&key.expr)?;
            if distinct && !bound.contains(&b) {
                return Err(SqlError::at("42P10","in an aggregate with DISTINCT, ORDER BY expressions must appear in argument list".to_string(),leftmost(&key.expr)));
            }
            order.push(crate::SortKey { bound:b, descending:key.descending, nulls_first:key.nulls_first.unwrap_or(key.descending) });
        }
        let filter = if let Some(e) = &opts.filter {
            let prev = self.clause;
            self.clause = "FILTER";
            let b = self.bind(e)?;
            self.clause = prev;
            Some(self.require_bool(b,"FILTER")?)
        } else { None };
        self.in_aggregate = was_in_aggregate;
        if name == "coalesce" { self.check_srf(old,"COALESCE")?; }
        if over && distinct { return Err(SqlError::at("0A000","DISTINCT is not implemented for window functions".to_string(),at)); }
        if over && !order.is_empty() { return Err(SqlError::at("0A000","aggregate ORDER BY is not implemented for window functions".to_string(),at)); }
        if !aggregate && filter.is_some() && over {
            return Err(SqlError::at("0A000","FILTER is not implemented for non-aggregate window functions".to_string(),at));
        }
        if !aggregate && !over && (filter.is_some() || !order.is_empty()) {
            let what = if filter.is_some() { "FILTER" } else { "ORDER BY" };
            return Err(SqlError::at("42809",format!("{} specified, but {} is not an aggregate function",what,name),at));
        }
        if name.starts_with("#get") || name.starts_with("#set") {
            // INSERT's subscripts start from no value.
            if let (Some(ty), Some(ExprKind::Null), Some(base)) = (self.target, args.first().map(|a| &a.kind), bound.first_mut()) {
                *base = Bound::new(Kind::Const(Value::Null), ty, base.pos);
            }
            if bound.first().map_or(false, |b| b.ty == Type::Jsonb) { return self.json_subscript(name, bound, at); }
        }
        if let Some(found) = crate::geometry::subscript(name,&bound,at) { return found; }
        if bound.first().is_some_and(|b| b.ty.geo().is_some()) {
            if let Some(found) = self.geo_assign(name,bound.clone(),at) { return found; }
        }
        if let Some(found) = crate::hstore_ext::subscript(self,name,&bound,at)? { return Ok(found); }
        let part = name.starts_with("#get") || name.starts_with("#set");
        if part && bound.first().map_or(false,|b| b.ty.element().is_some()) {
            // Whatever could be assigned to an integer is a subscript.
            let last = if name.starts_with("#set") { bound.len().saturating_sub(1) } else { bound.len() };
            for sub in bound.iter_mut().take(last).skip(1) {
                if matches!(sub.ty,Type::Int4 | Type::Int2 | Type::Unknown) { continue; }
                let pos = sub.pos;
                *sub = self.try_coerce(sub.clone(),Type::Int4,None,Coercion::Assignment,pos)?
                    .ok_or_else(|| SqlError::at("42804","array subscript must have type integer".to_string(),pos))?;
            }
        }
        let fixed = part && bound.first().map_or(false,|b| b.ty != Type::Unknown && b.ty.element().is_none());
        // The name type exposes zero-based byte subscripts (pg_dump).
        if name=="#geti" && bound.len()==2 {
            if let Some(i) = bound.first().and_then(|b| b.kind.column_slot()) {
                let wire = self.scope.and_then(|s| s.columns.get(i)).and_then(|c| c.origin)
                    .and_then(|(id,n)| crate::system::wire(id,n));
                if matches!(wire,Some((19,_))) {
                    return Ok(Bound::new(Kind::Call("catalog_byte".to_string(),bound),Type::Text,pos));
                }
            }
        }
        if let (true,Some(b)) = (fixed,bound.first()) {
            return Err(SqlError::at("42804",format!("cannot subscript type {} because it does not support subscripting",self.engine.map_or_else(|| b.ty.name().to_string(),|db| db.type_name(b.ty))),b.pos));
        }
        if let (true,Some(a),Some(new)) = (name.starts_with("#set"),bound.first(),bound.last()) {
            let expected = if name.chars().skip(4).any(|c| c != 'i') { a.ty } else { a.ty.element().unwrap_or(a.ty) };
            let how = Coercion::Assignment;
            let fitted = if part && a.ty.element().is_some() && !matches!(new.ty,Type::Unknown) && new.ty != expected { self.try_coerce(new.clone(),expected,None,how,at)? }
                else { Some(new.clone()) };
            if fitted.is_none() {
                let target = a.kind.column_slot().and_then(|i| self.scope.and_then(|s| s.columns.get(i))).map_or("",|c| c.name.as_str());
                return Err(SqlError::at(codes::DATATYPE_MISMATCH,format!("subscripted assignment to \"{}\" requires type {} but expression is of type {}",
                    target,self.engine.map_or_else(|| expected.name().to_string(),|db| db.type_name(expected)),self.label(new)),at)
                    .with_hint("You will need to rewrite or cast the expression.".to_string()));
            }
            if let (Some(fitted),Some(last)) = (fitted,bound.last_mut()) { *last = fitted; }
        }
        if let Some(symbol) = name.strip_prefix("#any").or_else(|| name.strip_prefix("#all")) {
            self.beside_any(&mut bound)?;
            self.quantified_operands(symbol, &mut bound, at)?;
            if bound.get(1).map_or(false, |b| b.ty != Type::Unknown && b.ty.element().is_none()) {
                return Err(SqlError::at("42809", "op ANY/ALL (array) requires array on right side".to_string(), at));
            }
            if let [left, array] = bound.as_slice() {
                if let Some(element) = array.ty.element().filter(|_| !crate::operator_call::is_comparison(symbol) || self.has_operator(symbol)) {
                    let all = name.starts_with("#all");
                    if let Some(found) = self.user_quantified(symbol, left.clone(), array.clone(), element, all, at)? {
                        return Ok(found);
                    }
                }
            }
            if let [left, array] = bound.as_mut_slice() {
                let element = array.ty.element().unwrap_or(Type::Unknown);
                if element.temporal().is_some() && implicit_cast(left.ty,element) {
                    *left = clamped(self.coerce_implicit(left.clone(),element)?);
                } else if left.ty.temporal().is_some() && implicit_cast(element,left.ty) {
                    *array = clamped(self.coerce_implicit(array.clone(),left.ty.array())?);
                }
            }
        }
        if !star && !aggregate && !over {
            if let Some(found) = crate::ranges_user::call(self,name,&bound,at)? { return Ok(found); }
        }
        // A user aggregate, or the user function that its name also has.
        let mut user = None;
        if let Some(db) = self.engine.filter(|_| mine) {
            if db.user_call(name,&bound,builtin)? {
                if opts.within {
                    bound.extend(order.iter().map(|k| k.bound.clone()));
                    return Err(not_exist_function(name,&bound,at));
                }
                let call = db.bind_user(self, name, args, bound.clone(), at, false)?;
                match call.kind {
                    Kind::User(oid,values) if db.objects.aggregates.contains_key(&oid) => {
                        if !star && values.is_empty() {
                            return Err(SqlError::at("42809",
                                format!("{}(*) must be used to call a parameterless aggregate function",name),at));
                        }
                        user = Some((db,oid,values,call.ty));
                    }
                    kind => {
                        let call = Bound { kind, ..call };
                        return Ok(db.inlined(&call,self.clause,at).unwrap_or(call));
                    }
                }
            }
        }
        if !star && !aggregate && !over {
            if let Some(db) = self.engine {
                if db.user_call(name,&bound,builtin)? {
                    let call = db.bind_user(self, name, args, bound, at, false)?;
                    if !db.returns_set(&call) { return Ok(db.inlined(&call,self.clause,at).unwrap_or(call)); }
                    let ty = call.ty;
                    let fields = db.output_fields(&call);
                    let domain = db.called(&call)?.results.first().filter(|_| fields.is_none()).map_or(0,|d| d.domain);
                    let target = self.set_target(crate::srf::Function::listed(call,at,fields),ty,pos)?;
                    return Ok(db.shown_in(target,domain));
                }
            }
        }
        // Only user functions have parameter names.
        if args.iter().any(|a| crate::call_names::label(a).is_some()) {
            let types: Vec<String> = bound.iter().map(|b| match (b.ty,self.engine) {
                (Type::Named(_),Some(db)) => db.type_name(b.ty),
                _ => b.ty.name().to_string(),
            }).collect();
            return Err(crate::call_names::no_match(name, args, &types, at));
        }
        if !star && !aggregate && !over {
            if let Some(call) = crate::extensions::call(self,name,&mut bound,at)? { return Ok(call); }
            if let Some(call) = crate::search::call(self,name,&mut bound,at)? { return Ok(call); }
        }
        if star && name != "count" && user.is_none() {
            return Err(not_exist_function(name, &[], at));
        }
        if aggregate {
            let mut separator = None;
            if crate::json_sql::aggregate(name).map_or(false, |a| a.1) {
                if bound.len() != 2 { return Err(not_exist_function(name, &bound, at)); }
                separator = bound.pop();
            }
            if name == "string_agg" {
                if bound.len() != 2 || !bound.iter().all(|a| a.ty.is_text() || a.ty == Type::Bytea) {
                    return Err(not_exist_function(name, &bound, at));
                }
                if let Some(sep) = bound.pop() {
                    let ty = if bound.first().map(|a| a.ty) == Some(Type::Bytea) { Type::Bytea } else { Type::Text };
                    separator = Some(self.coerce_implicit(sep, ty)?);
                }
            }
            let mut direct = None;
            let mut mine = None;
            let (func,arg,ty) = if let Some((db,oid,mut values,ty)) = user {
                let types: Vec<Type> = values.iter().map(|v| v.ty).collect();
                mine = Some(std::sync::Arc::new(db.aggregate_call(oid,&types,at)?));
                if distinct {
                    for v in &values {
                        if !order.iter().any(|k| k.bound == *v) {
                            order.push(crate::SortKey { bound:v.clone(), descending:false, nulls_first:false });
                        }
                    }
                }
                let arg = if values.len() > 1 {
                    Some(Bound::new(Kind::Call("#row".to_string(),values),Type::Named(2249),at))
                } else { values.pop() };
                (AggFunc::User,arg,ty)
            } else if opts.within {
                let k = order.first_mut().ok_or_else(crate::scalar::bad)?;
                let op = match name {
                    "mode" if bound.is_empty() => "mode",
                    "percentile_cont" => "percentile_cont", "percentile_disc" => "percentile_disc",
                    "rank" => "rank", "dense_rank" => "dense_rank", "cume_dist" => "cume_dist", "percent_rank" => "percent_rank",
                    _ => return Err(not_exist_function(name,&bound,at)),
                };
                if op != "mode" {
                    if bound.len() != 1 { return Err(not_exist_function(name,&bound,at)); }
                    let v = bound.pop().ok_or_else(crate::scalar::bad)?;
                    direct = Some(self.coerce_implicit(v,if op.starts_with("percentile") { Type::Float8 } else { k.bound.ty })?);
                }
                if op == "percentile_cont" { k.bound = self.coerce_implicit(k.bound.clone(),Type::Float8)?; }
                let ty = match op {
                    "rank"|"dense_rank" => Type::Int8, "cume_dist"|"percent_rank" => Type::Float8, _ => k.bound.ty,
                };
                (AggFunc::Ordered(op),Some(k.bound.clone()),ty)
            } else if let Some(op) = stats {
                if bound.len() != 2 { return Err(not_exist_function(name,&bound,at)); }
                let x = bound.pop().ok_or_else(crate::scalar::bad)?;
                let y = bound.pop().ok_or_else(crate::scalar::bad)?;
                separator = Some(self.coerce_implicit(x,Type::Float8)?);
                (AggFunc::FloatStats(op),Some(self.coerce_implicit(y,Type::Float8)?),
                    if op == "regr_count" { Type::Int8 } else { Type::Float8 })
            } else {
                if matches!(name,"sum" | "avg" | "bit_and" | "bit_or" | "bit_xor" | "stddev" | "stddev_pop" | "stddev_samp"
                    | "variance" | "var_pop" | "var_samp") && bound.iter().any(nominal) {
                    return Err(not_exist_function(name,&bound,at));
                }
                self.aggregate_signature(name, star, bound, at)?
            };
            if distinct && matches!(func,AggFunc::Any | AggFunc::Collect | AggFunc::StringAgg | AggFunc::XmlAgg | AggFunc::JsonArray(..) | AggFunc::JsonObject(..)) {
                for b in arg.iter().chain(separator.iter()) {
                    if !order.iter().any(|k| k.bound == *b) {
                        order.push(crate::SortKey { bound:b.clone(), descending:false, nulls_first:false });
                    }
                }
            }
            if let Some(a) = arg.as_ref().filter(|_| distinct) { crate::geometry::equality(a.ty,a.pos)?; }
            let spec = AggSpec { func, arg, ty, separator, distinct, filter, order, direct, user: mine };
            let seen = spec.arg.as_ref().filter(|_| spec.user.is_none()).and_then(crate::builtin_domains::bound_member);
            if let Some(w) = &opts.over {
                let value = self.window_call(name,Vec::new(),Some(spec),w,at)?;
                return self.relabel(name,value,seen);
            }
            // An aggregate with exclusively outer variables belongs to
            // that level. Rebind there so input ordinals are relative to it.
            if let (Some(db),Some(scope)) = (self.engine,self.scope) {
                if let Some(outer) = &scope.outer {
                    let width = scope.columns.len().saturating_sub(outer.columns.len());
                    let mut reads = std::collections::BTreeSet::new();
                    for b in spec.arg.iter().chain(spec.separator.iter()).chain(spec.filter.iter())
                        .chain(spec.order.iter().map(|k|&k.bound)) {
                        b.read_columns(scope.columns.len(),&mut reads);
                    }
                    if !reads.is_empty() && reads.iter().all(|i|*i>=width) {
                        let mut parent = Binder::query(db,Some(outer),"SELECT");
                        parent.aggregates_allowed = true;
                        parent.raised = Some(Vec::new());
                        parent.function(name,args,star,distinct,builtin,at,pos,opts)?;
                        let lift = match (parent.aggregates.pop(),parent.raised.and_then(|mut r| r.pop())) {
                            (Some(spec),_) => Lift::Next(spec,at),
                            (None,Some(further)) => Lift::Beyond(Box::new(further)),
                            (None,None) => return Err(crate::scalar::bad()),
                        };
                        return Ok(Bound::new(Kind::OuterAgg(self.lift(db,lift)?),ty,pos));
                    }
                }
            }
            if !self.aggregates_allowed {
                return Err(SqlError::at(
                    codes::GROUPING_ERROR,
                    format!("aggregate functions are not allowed in {}",self.clauses()),
                    at,
                ));
            }
            // Each new one is compared with all before it.
            if self.aggregates.len() > 100 { if let Some(db) = self.engine { db.check_cancel()?; } }
            let index = match self.aggregates.iter().position(|a| a == &spec) {
                Some(i) => i,
                None => {
                    self.aggregates.push(spec);
                    self.aggregates.len().saturating_sub(1)
                }
            };
            let value = Bound::new(Kind::Agg(index), ty, pos);
            return self.relabel(name,value,seen);
        }
        if distinct {
            return Err(SqlError::at("42809", format!("DISTINCT specified, but {} is not an aggregate function", name), at));
        }
        if let Some(w) = &opts.over {
            // `lag(name, 1, text)` is text: the default decides with the value.
            let seen = match (bound.first().and_then(crate::builtin_domains::bound_member),bound.get(2).and_then(crate::builtin_domains::bound_member)) {
                (Some(Member::Domain(18 | 19,_)),Some(Member::Plain(_))) => None,
                (seen,_) => seen,
            };
            let value = self.window_call(name,bound,None,w,at)?;
            return self.relabel(name,value,seen);
        }
        if crate::window::builtin(name) {
            return Err(SqlError::at("42809",format!("window function {} requires an OVER clause",name),at));
        }
        if name == "grouping" && !bound.is_empty() {
            if !self.aggregates_allowed || self.in_aggregate { return Err(SqlError::at("42803",format!("grouping operations are not allowed in {}",self.clause),at)); }
            if bound.len() > 31 { return Err(SqlError::at("54023","GROUPING must have fewer than 32 arguments".to_string(),at)); }
            self.grouping.extend(bound.iter().cloned());
            return Ok(Bound::new(Kind::Grouping(bound),Type::Int4,pos));
        }
        if name == "pg_typeof" && bound.len() == 1 {
            let b = bound.pop().ok_or_else(crate::scalar::bad)?;
            let columns = self.scope.map_or(&[][..],|s| s.columns.as_slice());
            let domain = match (self.engine,args.first()) { (Some(db),Some(e)) => db.domain_of(&b,e,columns), _ => 0 };
            let b = if domain == 0 || matches!(b.kind,Kind::WireColumn(..)) && crate::builtin_domains::is(domain) { b } else {
                let (ty,at) = (b.ty,b.pos);
                Bound::new(Kind::Call(format!("#declared{}",domain),vec![b]),ty,at)
            };
            return Ok(Bound::new(Kind::TypeOf(Box::new(b)),Type::Text,pos));
        }
        let (space,local) = crate::extension_schemas::split(name);
        if !star && !aggregate && !over && crate::tablefunc::is_name(local)
            && self.engine.map_or(true,|db| db.extension_reached(crate::tablefunc::NAME,space)) {
            if let Some(found) = crate::tablefunc::find(local,&bound) {
                let (f,ty) = crate::tablefunc::in_list(self,found,bound,at)?;
                return self.set_target(f,ty,pos);
            }
        }
        let outputs = crate::srf::has_outputs(name);
        if crate::srf::supported(name) || outputs || space.is_some() && crate::hstore_ext::SETS.contains(&local)
            && self.engine.map_or(false,|db| db.extension_reached("hstore",space)) {
            let (mut f,cols) = crate::srf::resolve(self,name,bound,name,at)?;
            // `unnest(regclass[])` gives a `regclass`.
            let own = match cols.as_slice() { [one] if !outputs => one.wire.and_then(crate::builtin_domains::of_wire), _ => None };
            let ty = match cols.as_slice() {
                [one] if !outputs => one.ty,
                _ if outputs => {
                    // Several OUT parameters make one record per row.
                    f.record = cols.into_iter().map(|c| crate::rows::Field { name: c.name,ty: c.ty,modifier: None,domain: 0 }).collect();
                    Type::Named(2249)
                }
                _ => return Err(not_exist_function(name,&[],at)),
            };
            let b = self.set_target(f,ty,pos)?;
            let Some((id,array)) = own else { return Ok(b); };
            let kept = b.clone();
            return Ok(self.builtin_coerce(b,id,array,true)?.unwrap_or(kept));
        }
        if matches!(name, "concat" | "concat_ws" | "format" | "quote_literal" | "quote_nullable") {
            bound = bound.into_iter().map(named).collect();
        }
        if name == "array_to_string" { bound = bound.into_iter().map(worded_items).collect(); }
        let db = self.engine;
        if name == "pg_column_size" && bound.len() == 1 {
            let call = bound.first().map_or_else(String::new,|b| crate::column_size::call(db,b));
            if let (Some(db),Some(scope)) = (db,self.scope) { bound.extend(crate::column_size::place(db,scope,bound.first(),pos)); }
            return Ok(Bound::new(Kind::Call(call,bound),Type::Int4,pos));
        }
        let family = |t: Type| db.map_or_else(|| t.family(),|db| db.range_family(t));
        if let Some((params,ty)) = crate::extras::signature(name,&bound,&family) {
            return crate::scalar::bind(self,&format!("#ext{}",name),bound,params,ty,at);
        }
        if let Some(ty) = crate::builtin::signature(name,bound.len()) {
            if let Some(db) = db { db.type_arguments(name,&mut bound)?; }
            if name == "pg_partition_root" { bound = crate::builtin::relation_args(self.engine,bound)?; }
            if name.starts_with("brin_") {
                // The index is a `regclass`; the block number beside it isn't.
                bound = crate::builtin::first_named(self.engine,"regclass",bound)?;
            }
            return Ok(Bound::new(Kind::Call(name.to_string(),bound),ty,pos));
        }
        if crate::utility::takes_relation(name) { bound = crate::builtin::first_named(self.engine,"regclass",bound)?; }
        if name == "pg_basetype" { bound = crate::builtin::first_named(self.engine,"regtype",bound)?; }
        match (name, bound.len()) {
            ("lower", 1) | ("upper", 1) | ("length", 1) => {
                let arg = bound.pop();
                let arg = match arg {
                    Some(a) if a.ty.is_text() => self.coerce_implicit(a, Type::Text)?,
                    Some(a) => return Err(not_exist_function(name, &[a], at)),
                    None => return Err(not_exist_function(name, &[], at)),
                };
                let (func, ty) = match name {
                    "lower" => (Func::Lower, Type::Text),
                    "upper" => (Func::Upper, Type::Text),
                    _ => (Func::Length, Type::Int4),
                };
                Ok(Bound::new(Kind::Func(func, vec![arg]), ty, pos))
            }
            ("abs", 1) => {
                let arg = match bound.pop() {
                    Some(a) if a.ty == Type::Unknown => self.coerce_implicit(a, Type::Float8)?,
                    Some(a) if a.ty.is_numeric() && !nominal(&a) => a,
                    Some(a) => return Err(not_exist_function(name, &[a], at)),
                    None => return Err(not_exist_function(name, &[], at)),
                };
                let ty = arg.ty;
                Ok(Bound::new(Kind::Func(Func::Abs, vec![arg]), ty, pos))
            }
            ("nextval" | "currval", 1) | ("lastval", 0) | ("setval", 2 | 3) | ("pg_get_serial_sequence", 2) => {
                if matches!(name,"nextval"|"currval"|"setval") {
                    if let (Some(db),Some(e),Some(b))=(self.engine,args.first(),bound.first_mut()) {
                        db.stored_literal("regclass",e,b)?;
                    }
                }
                let mut args = Vec::new();
                for (i,b) in bound.into_iter().enumerate() {
                    let ty = match (name,i) {
                        ("setval" | "nextval" | "currval",0) if b.ty == Type::Int8 => Type::Int8,
                        ("setval",1) => Type::Int8,
                        ("setval",2) => Type::Bool,
                        _ => Type::Text,
                    };
                    args.push(self.coerce_implicit(b,ty)?);
                }
                let ty = if name == "pg_get_serial_sequence" { Type::Text } else { Type::Int8 };
                Ok(Bound::new(Kind::Call(name.to_string(), args), ty, pos))
            }
            ("txid_current" | "pg_current_xact_id" | "txid_current_if_assigned" | "pg_current_xact_id_if_assigned", 0) =>
                Ok(Bound::new(Kind::Call(name.to_string(), Vec::new()), if name.starts_with("txid") { Type::Int8 } else { Type::Xid8 }, pos)),
            ("pg_current_snapshot" | "txid_current_snapshot", 0) => Ok(Bound::new(Kind::Call(name.to_string(), Vec::new()),
                if name.starts_with("txid") { Type::TxidSnapshot } else { Type::Snapshot }, pos)),
            ("pg_xact_status" | "txid_status", 1) => {
                let mut args = Vec::new();
                for b in bound { args.push(self.coerce_implicit(b, if name == "txid_status" { Type::Int8 } else { Type::Xid8 })?); }
                Ok(Bound::new(Kind::Call(name.to_string(), args), Type::Text, pos))
            }
            ("pg_cancel_backend", 1) | ("pg_terminate_backend", 1 | 2) => {
                let func = if name == "pg_cancel_backend" { "pg_cancel_backend" } else { "pg_terminate_backend" };
                let mut args = Vec::new();
                for (i, arg) in bound.into_iter().enumerate() {
                    args.push(self.coerce_implicit(arg, if i == 0 { Type::Int4 } else { Type::Int8 })?);
                }
                Ok(Bound::new(Kind::Func(Func::Replication(func), args), Type::Bool, pos))
            }
            ("pg_reload_conf", 0) => Ok(Bound::new(Kind::Func(Func::Replication("pg_reload_conf"), Vec::new()), Type::Bool, pos)),
            ("pg_create_restore_point", 1) |
            ("pg_switch_wal" | "pg_is_in_recovery" | "pg_promote" | "pg_last_wal_receive_lsn" | "pg_last_wal_replay_lsn"
                | "pg_last_xact_replay_timestamp" | "pg_current_wal_lsn" | "pg_current_wal_insert_lsn" | "pg_current_wal_flush_lsn"
                | "rattledb_replication_status", 0)
            | ("pg_create_physical_replication_slot" | "pg_drop_replication_slot" | "pg_walfile_name", 1) => {
                let (func, ty) = match name {
                    "pg_is_in_recovery" => ("pg_is_in_recovery", Type::Bool),
                    "pg_switch_wal" => ("pg_switch_wal", Type::Lsn),
                    "pg_create_restore_point" => ("pg_create_restore_point", Type::Lsn),
                    "pg_promote" => ("pg_promote", Type::Bool),
                    "pg_last_wal_receive_lsn" => ("pg_last_wal_receive_lsn", Type::Lsn),
                    "pg_last_wal_replay_lsn" => ("pg_last_wal_replay_lsn", Type::Lsn),
                    "pg_last_xact_replay_timestamp" => ("pg_last_xact_replay_timestamp", Type::Timestamptz),
                    "pg_current_wal_lsn" => ("pg_current_wal_lsn", Type::Lsn),
                    "pg_current_wal_insert_lsn" => ("pg_current_wal_insert_lsn", Type::Lsn),
                    "pg_current_wal_flush_lsn" => ("pg_current_wal_flush_lsn", Type::Lsn),
                    "pg_walfile_name" => ("pg_walfile_name", Type::Text),
                    "pg_create_physical_replication_slot" => ("pg_create_physical_replication_slot", Type::Lsn),
                    "pg_drop_replication_slot" => ("pg_drop_replication_slot", Type::Lsn),
                    _ => ("rattledb_replication_status", Type::Text),
                };
                if bound.len() == 1 {
                    let arg = bound.pop().ok_or_else(|| not_exist_function(name, &[], at))?;
                    bound.push(self.coerce_implicit(arg, if name == "pg_walfile_name" { Type::Lsn } else { Type::Text })?);
                }
                Ok(Bound::new(Kind::Func(Func::Replication(func), bound), ty, pos))
            }
            ("version", 0) => Ok(Bound::new(Kind::Func(Func::Version, Vec::new()), Type::Text, pos)),
            ("coalesce", n) | ("greatest", n) | ("least", n) if n > 0 => {
                let context = match name {
                    "coalesce" => "COALESCE",
                    "greatest" => "GREATEST",
                    _ => "LEAST",
                };
                let order: Vec<usize> = (0..bound.len()).collect();
                self.common_domain(&mut bound,&order,context)?;
                let ty = self.branches(&bound, context)?;
                let of = ty.element().unwrap_or(ty);
                if name != "coalesce" && of.unordered() {
                    return Err(SqlError::new("42883", format!("could not identify a comparison function for type {}", ty.name())));
                }
                let mut coerced = Vec::new();
                for b in bound {
                    coerced.push(self.coerce_implicit(b, ty)?);
                }
                let kind = match name {
                    "coalesce" => Kind::Coalesce(coerced),
                    "greatest" => Kind::Extreme { args: coerced, greatest: true },
                    _ => Kind::Extreme { args: coerced, greatest: false },
                };
                Ok(Bound::new(kind, ty, pos))
            }
            ("nullif", 2) => {
                let r = bound.pop();
                let l = bound.pop();
                let (l, r) = match (l, r) {
                    (Some(l), Some(r)) => (l, r),
                    _ => return Err(not_exist_function(name, &[], at)),
                };
                let l = self.nullif_left(l,&r)?;
                let (l, r) = self.comparison_operands(l, r, "=", at)?;
                // The result is the value before it was cast for `=`.
                let ty = match &l.kind { Kind::Cast { operand, clamped: true, .. } => operand.ty, _ => l.ty };
                Ok(Bound::new(Kind::NullIf { value: Box::new(l), other: Box::new(r) }, ty, pos))
            }
            ("num_nulls" | "num_nonnulls", 1..) =>
                Ok(Bound::new(Kind::Call(name.to_string(), bound), Type::Int4, pos)),
            ("overlaps", _) => crate::overlaps::bind(self, bound, builtin, at),
            _ => crate::functions::bind(self, name, bound, at),
        }
    }

    /// `not_exist_function`, with the names of the user's types.
    pub(crate) fn no_function(&self, name: &str, args: &[Bound], at: usize) -> SqlError {
        let mut e = not_exist_function(name,args,at);
        if let (Some(db),true) = (self.engine,args.iter().any(|a| matches!(a.ty,Type::Named(_)))) {
            let types: Vec<String> = args.iter().map(|a| if matches!(a.ty,Type::Named(_)) { db.type_name(a.ty) } else { seen_type(a) }).collect();
            e.message = format!("function {}({}) does not exist",name,types.join(", "));
        }
        e
    }

    /// Give what `name` returns the type that it has for an argument which
    /// clients see as `seen`: `max(oid)` is an `oid`, `array_agg(name)` a
    /// `name[]` and `lag(regclass)` a `regclass`.
    fn relabel(&mut self, name: &str, value: Bound, seen: Option<Member>) -> Result<Bound, SqlError> {
        let Some(Member::Domain(id,array)) = seen else { return Ok(value); };
        let (id,array) = match name {
            "any_value" | "mode" | "percentile_disc" | "first_value" | "last_value" | "nth_value" | "lag" | "lead" => (id,array),
            // The `reg*` types have only `oid`'s.
            "min" | "max" if !array && !crate::builtin_domains::textual(id) => (26,false),
            "array_agg" if !array => (id,true),
            _ => return Ok(value),
        };
        let kept = value.clone();
        Ok(self.builtin_coerce(value,id,array,true)?.unwrap_or(kept))
    }

    fn aggregate_signature(
        &mut self,
        name: &str,
        star: bool,
        mut args: Vec<Bound>,
        at: usize,
    ) -> Result<(AggFunc, Option<Bound>, Type), SqlError> {
        if star {
            return Ok((AggFunc::CountStar, None, Type::Int8));
        }
        if args.len() != 1 {
            return Err(not_exist_function(name, &args, at));
        }
        let arg = match args.pop() {
            Some(a) => a,
            None => return Err(not_exist_function(name, &[], at)),
        };
        use Type::*;
        match name {
            "stddev" | "stddev_pop" | "stddev_samp" | "variance" | "var_pop" | "var_samp"
                if matches!(arg.ty, Float4 | Float8) => {
                    let op = match name {
                        "stddev_pop" => "stddev_pop", "stddev"|"stddev_samp" => "stddev_samp",
                        "var_pop" => "var_pop", _ => "var_samp",
                    };
                    Ok((AggFunc::FloatStats(op),Some(self.coerce_implicit(arg,Float8)?),Float8))
                }
            "stddev" | "stddev_pop" | "stddev_samp" | "variance" | "var_pop" | "var_samp"
                if matches!(arg.ty, Int2 | Int4 | Int8 | Numeric) => {
                    use numeric::Aggregate::*;
                    let op = match name {
                        "stddev_pop" => StddevPop, "stddev" | "stddev_samp" => StddevSamp,
                        "var_pop" => VarPop, _ => VarSamp,
                    };
                    Ok((AggFunc::Stats(op),Some(arg),Numeric))
                }
            _ if crate::json_sql::aggregate(name).is_some() => {
                let (b, object, strict, unique) = crate::json_sql::aggregate(name).ok_or_else(crate::scalar::bad)?;
                let f = if object { AggFunc::JsonObject(b, strict, unique) } else { AggFunc::JsonArray(b, strict) };
                Ok((f,Some(arg),if b { Jsonb } else { Json }))
            }
            "count" => Ok((AggFunc::Count, Some(arg), Int8)),
            "array_agg" if arg.ty != Unknown => {
                let ty = arg.ty.array();
                Ok((AggFunc::Collect,Some(arg),ty))
            }
            "range_agg" | "range_intersect_agg" if self.engine.map_or_else(|| arg.ty.family(),|db| db.range_family(arg.ty)).is_some() => {
                let ty = arg.ty;
                let multi = self.engine.map_or_else(|| ty.family(),|db| db.range_family(ty)).map_or(ty,|f| f.1);
                let (op,out) = if name == "range_agg" { ("range_agg",multi) }
                    else { ("range_intersect_agg",ty) };
                Ok((AggFunc::Ranges(op),Some(arg),out))
            }
            "bit_and" | "bit_or" | "bit_xor" if matches!(arg.ty,Int2 | Int4 | Int8 | Bit | Varbit) => {
                let arg = if arg.ty == Varbit { self.coerce_implicit(arg,Bit)? } else { arg };
                let ty = arg.ty;
                let op = match name { "bit_and" => "&", "bit_or" => "|", _ => "#" };
                Ok((AggFunc::Bits(op),Some(arg),ty))
            }
            "string_agg" if arg.ty == Bytea => Ok((AggFunc::StringAgg,Some(arg),Bytea)),
            "string_agg" => Ok((AggFunc::StringAgg, Some(self.coerce_implicit(arg, Text)?), Text)),
            "xmlagg" if matches!(arg.ty, Type::Xml | Type::Unknown) =>
                Ok((AggFunc::XmlAgg, Some(self.coerce_implicit(arg, Type::Xml)?), Type::Xml)),
            "every" | "bool_and" | "bool_or" if matches!(arg.ty, Unknown | Bool) => {
                let func = if name != "bool_or" { AggFunc::BoolAnd } else { AggFunc::BoolOr };
                Ok((func, Some(self.coerce_implicit(arg, Bool)?), Bool))
            }
            "any_value" if arg.ty == Unknown => Err(SqlError::new(codes::DATATYPE_MISMATCH,
                "could not determine polymorphic type because input has type unknown".to_string())),
            "any_value" => { let ty = arg.ty; Ok((AggFunc::Any, Some(arg), ty)) }
            "sum" if arg.ty == Money => Ok((AggFunc::Sum, Some(arg), Money)),
            // `time` is cast to `interval`.
            "sum" | "avg" if matches!(arg.ty, Interval | Time) => {
                let func = if name == "avg" { AggFunc::Avg } else { AggFunc::Sum };
                Ok((func, Some(self.coerce_implicit(arg, Interval)?), Interval))
            }
            "sum" | "avg" => {
                let ty = match arg.ty {
                    Int2 | Int4 => Int8,
                    Float4 => Float4,
                    Int8 | Numeric => Numeric,
                    Float8 => Float8,
                    Unknown => {
                        return Err(SqlError::at(
                            codes::AMBIGUOUS_FUNCTION,
                            format!("function {}(unknown) is not unique", name),
                            at,
                        ))
                    }
                    _ => return Err(not_exist_function(name, &[arg], at)),
                };
                if name == "avg" {
                    Ok((AggFunc::Avg, Some(arg), if matches!(ty,Float4 | Float8) { Float8 } else { Numeric }))
                } else {
                    Ok((AggFunc::Sum, Some(arg), ty))
                }
            }
            "min" | "max" => {
                let func = if name == "min" { AggFunc::Min } else { AggFunc::Max };
                let arg = match arg.ty {
                    Int2 | Float4 | Money | Array(_) | Inet | Int4 | Int8 | Float8 | Numeric | Text | Bpchar | Citext | Date | Timestamp | Timestamptz | Interval | Time | Timetz | Tid | Lsn | Xid8 => arg,
                    Cidr => self.coerce_implicit(arg,Inet)?,
                    Varchar | Unknown => self.coerce_implicit(arg, Text)?,
                    Named(_) if self.engine.map_or(false,|db| db.is_enum(arg.ty)) => arg,
                    _ => return Err(not_exist_function(name, &[arg], at)),
                };
                let ty = arg.ty;
                Ok((func, Some(arg), ty))
            }
            _ => Err(not_exist_function(name, &[arg], at)),
        }
    }
}

/// How PostgreSQL's transformColumnRef reads a NUL-joined qualifier: `table`,
/// `schema.table`, or `database.schema.table` naming the current database.
/// The schema is `Some(None)` when no such schema exists.
pub(crate) fn qualifier<'a>(engine: Option<&crate::Engine>, table: &'a str, last: &str, at: usize)
    -> Result<(Option<Option<u32>>, &'a str), SqlError> {
    let parts: Vec<&'a str> = table.split('\0').collect();
    let list = || format!("{}.{}", parts.join("."), last);
    match parts.as_slice() {
        [t] => Ok((None, *t)),
        [s, t] => Ok((Some(engine.and_then(|db| db.space_id(s))), *t)),
        [d, s, t] => {
            if engine.map_or(true, |db| db.settings.database.as_str() != *d) {
                return Err(SqlError::at(codes::FEATURE_NOT_SUPPORTED,
                    format!("cross-database references are not implemented: {}", list()), at));
            }
            Ok((Some(engine.and_then(|db| db.space_id(s))), *t))
        }
        _ => Err(SqlError::at(codes::SYNTAX_ERROR,
            format!("improper qualified name (too many dotted names): {}", list()), at)),
    }
}

/// As the table of a column: the column's name is its place in the row.
/// No client can write a name with a NUL.
pub(crate) const SLOT: &str = "\0slot";

pub(crate) fn missing_from(table: &str, at: usize) -> SqlError {
    SqlError::at(codes::UNDEFINED_TABLE, format!("missing FROM-clause entry for table \"{}\"", table), at)
}

/// The type of an integer literal: `integer` if it fits, else `bigint`, else `numeric`.
fn number_literal(text: &str, pos: usize) -> Bound {
    let integral = !text.contains(|c| c == '.' || c == 'e' || c == 'E')
        || text.starts_with("0x")
        || text.starts_with("0X")
        || text.starts_with("-0x")
        || text.starts_with("-0X");
    if integral {
        if let Ok(Value::Int8(n)) = parse_text(Type::Int8, text) {
            return match i32::try_from(n) {
                Ok(small) => Bound::new(Kind::Const(Value::Int4(small)), Type::Int4, pos),
                Err(_) => Bound::new(Kind::Const(Value::Int8(n)), Type::Int8, pos),
            };
        }
    }
    Bound::new(Kind::NumericLiteral(text.replace('_', "")), Type::Numeric, pos)
}

/// The type that stays when `next` comes after `first` among the branches of
/// an expression or of a set operation, if both are strings: `varchar` and
/// `char` convert to `text` and back, so the first of them stays. Which one it
/// is matters: a `char` ignores blanks at its end when it is compared.
fn lasting(first: Type, next: Type) -> Option<Type> {
    match (first,next) {
        (Type::Varchar | Type::Bpchar, Type::Text | Type::Varchar | Type::Bpchar | Type::Citext) => Some(first),
        (Type::Citext, Type::Varchar) => Some(next),
        (Type::Citext, Type::Bpchar) => Some(first),
        _ => None,
    }
}

/// The type a set of expressions share, as PostgreSQL's `select_common_type` finds it.
pub(crate) fn common_type(bounds: &[Bound], context: &str) -> Result<Type, SqlError> { shared_type(bounds,context,true) }

/// `common_type`, or with `first` off `text` for strings of several types.
fn shared_type(bounds: &[Bound], context: &str, first: bool) -> Result<Type, SqlError> {
    let mut result: Option<Type> = None;
    for b in bounds {
        if b.ty == Type::Unknown {
            continue;
        }
        result = match result {
            None => Some(b.ty),
            Some(t) => match (if first { lasting(t, b.ty) } else { None }).or_else(|| unify(t, b.ty)) {
                Some(u) => Some(u),
                None => {
                    return Err(SqlError::at(
                        codes::DATATYPE_MISMATCH,
                        format!("{} types {} and {} cannot be matched", context, t.name(), b.ty.name()),
                        b.pos,
                    ))
                }
            },
        };
    }
    Ok(result.unwrap_or(Type::Text))
}
