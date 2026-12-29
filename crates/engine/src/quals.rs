//! The order in which the conditions of a WHERE, ON or HAVING are tested.
//!
//! PostgreSQL tests those that belong to one scan or join from the cheapest to
//! the dearest, and those of equal cost as they were written
//! (`order_qual_clauses`). An equality that it keeps with others about the same
//! column goes behind its equals. The order decides what a query costs, and
//! also which errors a client sees: in `100 / i > 1 AND j = 6` only the rows
//! with that `j` are divided by.
//!
//! What a condition costs is what PostgreSQL's planner charges for its
//! operators and functions (`pg_proc.procost`), whatever they cost here.
use super::*;
use crate::bind::{Bound, CmpOp, Kind};
use sql::JoinKind;

/// `cpu_operator_cost`: one operator or function of cost 1.
const UNIT: f64 = 0.0025;
/// Below this cost, which is 10 operators, a leakproof condition is tested
/// ahead of a policy.
pub(crate) const OPEN: f64 = 0.025;
/// A correlated `EXISTS` for one row.
const ASKED: f64 = 4.0;
/// Another subquery that has to run for each row.
const RUN: f64 = 40.0;
/// One of those that reads no table.
const COMPUTED: f64 = 0.015;
/// From how many constants on PostgreSQL hashes the list of an `IN`.
const HASHED: usize = 9;
/// How many elements it expects of an array that it doesn't know.
const ELEMENTS: usize = 10;
/// The place of conditions that become a join with their subquery.
const LAST: usize = usize::MAX;

/// Where a condition stands.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Place { Where, Having, On(JoinKind) }

/// Puts the conditions that `filter` joins by AND in the order in which they
/// are tested. The first `own` columns of a row are the query's own; `starts`
/// gives the first column of each of its relations.
pub(crate) fn arrange(engine: &Engine, filter: &mut Option<Bound>, own: usize, starts: &dyn Fn() -> Vec<usize>, place: Place) {
    if let Some(b) = filter { order(engine,b,own,starts,place); }
}

/// The same for a condition that is there.
pub(crate) fn order(engine: &Engine, filter: &mut Bound, own: usize, starts: &dyn Fn() -> Vec<usize>, place: Place) {
    if !matches!(filter.kind,Kind::And(..) | Kind::Not(_)) { return; }
    if access::terms(Some(filter)).iter().any(|t| divisible(t)) { rebuild(filter,&[]); }
    let terms = access::terms(Some(filter));
    if terms.len() < 2 { return; }
    let starts = starts();
    let mut ranks = Vec::with_capacity(terms.len());
    for (at,t) in terms.iter().enumerate() {
        ranks.push((Rank::of(engine,t,own,&starts,place),at));
    }
    let mut sorted = true;
    let mut last: Option<&Rank> = None;
    for (rank,_) in &ranks {
        if last.map_or(false,|l| l.compare(rank).is_gt()) { sorted = false; }
        last = Some(rank);
    }
    if sorted { return; }
    ranks.sort_by(|a,b| a.0.compare(&b.0));
    let order: Vec<usize> = ranks.iter().map(|(_,at)| *at).collect();
    rebuild(filter,&order);
}

/// Moves the conditions of a HAVING that read only what a group's rows have in
/// common to the WHERE, behind its own. PostgreSQL does so too: the other
/// groups are then never made, and no aggregate fails for one of them.
pub(crate) fn lower(having: &mut Option<Bound>, filter: &mut Option<Bound>) {
    let movable = |b: &Bound| join::repeatable(b) && !b.can_call();
    if !access::terms(having.as_ref()).into_iter().any(movable) { return; }
    let Some(whole) = having.take() else { return; };
    let mut moved: Vec<Bound> = filter.take().into_iter().collect();
    let mut kept = Vec::new();
    for t in split(whole) { if movable(&t) { moved.push(t); } else { kept.push(t); } }
    *filter = all(moved);
    *having = all(kept);
}

/// Whether the condition says nothing about a row's values but whether it
/// passes, not even by an error. It may read only the first `own` columns.
pub(crate) fn leakproof(b: &Bound, own: usize) -> bool {
    let fits = match &b.kind {
        Kind::Const(_) | Kind::Param(_) | Kind::NumericLiteral(_) | Kind::Stable(..) => return true,
        Kind::Column(n) | Kind::WireColumn(n,_) => return *n < own,
        Kind::Cmp(_,x,y) => silent(x.ty) && silent(y.ty),
        Kind::InList { tests,.. } => crate::in_list::array(tests).is_none(),
        Kind::And(..) | Kind::Or(..) | Kind::Not(_) | Kind::IsNull { .. } | Kind::IsBool { .. } => true,
        Kind::Cast { operand, truncate: None, .. } => matches!((operand.ty,b.ty),(Type::Varchar,Type::Text)),
        _ => false,
    };
    fits && b.children().into_iter().all(|c| leakproof(c,own))
}

/// Whether PostgreSQL marks the type's comparisons as leakproof.
fn silent(ty: Type) -> bool {
    matches!(ty,Type::Bool | Type::Int2 | Type::Int4 | Type::Int8 | Type::Float4 | Type::Float8 | Type::Text | Type::Varchar | Type::Bpchar
        | Type::Date | Type::Time | Type::Timetz | Type::Timestamp | Type::Timestamptz | Type::Interval | Type::Uuid | Type::Bytea)
}

/// Whether the condition is several, as `NOT (a OR b)` is.
fn divisible(b: &Bound) -> bool {
    matches!(&b.kind,Kind::Not(x) if matches!(x.kind,Kind::Or(..) | Kind::Not(_)))
}

/// The conditions of `whole`, in order.
fn split(whole: Bound) -> Vec<Bound> {
    let mut found = Vec::new();
    let mut pending = vec![whole];
    while let Some(b) = pending.pop() {
        let Bound { kind,ty,typmod,pos } = b;
        let not = |x: Box<Bound>| { let pos = x.pos; Bound::new(Kind::Not(x),Type::Bool,pos) };
        match kind {
            Kind::And(x,y) => { pending.push(*y); pending.push(*x); }
            Kind::Not(x) if matches!(x.kind,Kind::Or(..) | Kind::Not(_)) => match x.kind {
                Kind::Or(x,y) => { pending.push(not(y)); pending.push(not(x)); }
                Kind::Not(x) => pending.push(*x),
                _ => {}
            },
            kind => found.push(Bound { kind,ty,typmod,pos }),
        }
    }
    found
}

/// The conditions joined by AND again, as a tree of little height.
fn all(mut terms: Vec<Bound>) -> Option<Bound> {
    while terms.len() > 1 {
        let mut next = Vec::with_capacity(terms.len() / 2 + 1);
        let mut rest = terms.into_iter();
        while let Some(x) = rest.next() {
            next.push(match rest.next() {
                Some(y) => { let pos = x.pos; Bound::new(Kind::And(Box::new(x),Box::new(y)),Type::Bool,pos) }
                None => x,
            });
        }
        terms = next;
    }
    terms.pop()
}

/// Makes `filter` anew from its conditions, those numbered in `order` first.
fn rebuild(filter: &mut Bound, order: &[usize]) {
    let whole = std::mem::replace(filter,Bound::new(Kind::Const(Value::Null),Type::Bool,0));
    let mut left: Vec<Option<Bound>> = split(whole).into_iter().map(Some).collect();
    let mut terms = Vec::with_capacity(left.len());
    for at in order { if let Some(b) = left.get_mut(*at).and_then(Option::take) { terms.push(b); } }
    for b in left { if let Some(b) = b { terms.push(b); } }
    if let Some(b) = all(terms) { *filter = b; }
}

/// What decides a condition's place.
struct Rank {
    /// First those that read no row, then those of each relation, which its
    /// scan tests, then those of several, then those that a join replaces.
    group: usize,
    cost: f64,
    /// Whether PostgreSQL makes an equivalence class of it.
    class: bool,
}

impl Rank {
    fn of(engine: &Engine, b: &Bound, own: usize, starts: &[usize], place: Place) -> Rank {
        let mut read = Read::default();
        read.add(engine,b,own,starts);
        // PostgreSQL reads `x = x` as `x IS NOT NULL`.
        let same = if place == Place::Having || read.changes { None } else { equality(b).filter(|(x,y)| x == y && !x.ty.unordered()) };
        let cost = cost(engine,same.map_or(b,|(x,_)| x),own);
        if place == Place::Having {
            return Rank { group: usize::from(read.any || read.groups || read.changes),cost,class: false };
        }
        let relations = starts.len().max(1);
        let single = !read.unknown && read.first == read.last || relations == 1;
        // On the side that an outer join pads, a condition belongs to the scan.
        let (side,equal) = match place {
            Place::On(JoinKind::Left) => (single && read.any && read.first == 1,true),
            Place::On(JoinKind::Right) => (single && read.any && read.first == 0,true),
            Place::On(JoinKind::Full) => (false,true),
            _ => (single,false),
        };
        // No scan here tests what calls a user's function, so that waits for
        // the equality that finds the pairs of rows.
        let side = side && (relations == 1 || join::repeatable(b));
        let paired = !single && linked(b,own,starts);
        let group = if place == Place::Where && joins(b) { LAST }
            else if !read.any && !read.unknown && !read.changes { 0 }
            else if side { read.first.saturating_add(1) }
            else if paired { relations.saturating_add(1) }
            else { relations.saturating_add(2) };
        Rank { group,cost,class: (side || !equal) && read.any && !read.changes && class(b) }
    }

    fn compare(&self, other: &Rank) -> std::cmp::Ordering {
        self.group.cmp(&other.group).then(self.cost.total_cmp(&other.cost)).then(self.class.cmp(&other.class))
    }
}

/// What a condition reads.
#[derive(Default)]
struct Read {
    /// Whether it reads a column of the query, and of which relations.
    any: bool,
    first: usize,
    last: usize,
    /// Whether a subquery in it may read any of them.
    unknown: bool,
    /// Whether it reads an aggregate.
    groups: bool,
    /// Whether it may give something else each time.
    changes: bool,
}

impl Read {
    fn add(&mut self, engine: &Engine, b: &Bound, own: usize, starts: &[usize]) {
        match &b.kind {
            Kind::Column(n) | Kind::WireColumn(n,_) => {
                if *n >= own { return; }
                let mut at = 0usize;
                for (i,start) in starts.iter().enumerate() { if start <= n { at = i; } }
                if !self.any || at < self.first { self.first = at; }
                if !self.any || at > self.last { self.last = at; }
                self.any = true;
                return;
            }
            Kind::Agg(_) | Kind::Extra(_) | Kind::Grouping(_) => self.groups = true,
            Kind::User(id,_) => self.changes |= settled(engine,*id) == "volatile",
            _ => match b.plan() {
                Some(plan) => self.unknown |= !plan.alone(),
                None => self.changes |= !query::steady(b),
            },
        }
        // The rows that a subquery is compared with are in `children`, and so
        // is what a value is computed from once.
        for c in b.children() { self.add(engine,c,own,starts); }
    }
}

/// `volatile`, `stable` or `immutable`, as the function was declared.
fn settled(engine: &Engine, id: u32) -> &str {
    engine.objects.functions.get(&id).map_or("volatile",|f| f.volatility.as_str())
}

/// The two sides of an equality, however it is written.
fn equality(b: &Bound) -> Option<(&Bound,&Bound)> {
    match &b.kind {
        Kind::Cmp(CmpOp::Eq,x,y) => Some((&**x,&**y)),
        Kind::Not(b) => match &b.kind { Kind::Cmp(CmpOp::NotEq,x,y) => Some((&**x,&**y)), _ => None },
        Kind::InList { tests,negated: false,.. } => match tests.as_slice() { [t] => equality(t), _ => None },
        _ => None,
    }
}

/// Whether PostgreSQL keeps the condition in an equivalence class: an equality
/// of a type that has an order, but for `b = true`, which is `b`.
pub(crate) fn class(b: &Bound) -> bool {
    equality(b).map_or(false,|(x,y)| !x.ty.unordered() && !y.ty.unordered() && !flag(x) && !flag(y) && x != y)
}

fn flag(b: &Bound) -> bool { matches!(b.kind,Kind::Const(Value::Bool(_))) }

/// Whether the condition can find the rows of one relation for those of
/// another, as the key of a hash join does.
fn linked(b: &Bound, own: usize, starts: &[usize]) -> bool {
    let Some((x,y)) = equality(b) else { return false; };
    match (home(x,own,starts),home(y,own,starts)) { (Some(a),Some(b)) => a != b, _ => false }
}

/// The only relation that `b` reads.
fn home(b: &Bound, own: usize, starts: &[usize]) -> Option<usize> {
    let mut slots = Vec::new();
    let mut pending = vec![b];
    while let Some(b) = pending.pop() {
        if b.plan().is_some() { return None; }
        if let Kind::Column(n) | Kind::WireColumn(n,_) = &b.kind { if *n < own { slots.push(*n); } }
        pending.extend(b.children());
    }
    let mut found = None;
    for n in slots {
        let at = starts.iter().filter(|s| **s <= n).count();
        if found.map_or(false,|f| f != at) { return None; }
        found = Some(at);
    }
    found
}

/// Whether PostgreSQL makes a join of the condition: `EXISTS` with something of
/// the row around it, or `IN` with a subquery.
fn joins(b: &Bound) -> bool {
    match &b.kind {
        Kind::Not(x) => matches!(&x.kind,Kind::Exists(plan) if !plan.alone()),
        Kind::Exists(plan) => !plan.alone(),
        Kind::Quantified { op: CmpOp::Eq,all: false,.. } | Kind::Rows { all: Some(false),plan: Some(_),.. } => true,
        _ => false,
    }
}

/// What PostgreSQL charges for the condition for each row.
pub(crate) fn cost(engine: &Engine, b: &Bound, own: usize) -> f64 {
    let mut total = 0.0;
    // Each arm of an OR is reckoned by itself.
    let mut arms = vec![b];
    while let Some(b) = arms.pop() {
        match &b.kind {
            Kind::Or(x,y) | Kind::And(x,y) => { arms.push(y); arms.push(x); }
            _ => {
                let mut meter = Meter { engine,own,total: 0.0 };
                meter.add(b);
                total += meter.total;
            }
        }
    }
    total
}

struct Meter<'e> { engine: &'e Engine, own: usize, total: f64 }

impl Meter<'_> {
    fn charge(&mut self, cost: f64) { self.total += cost * UNIT; }

    fn parts(&mut self, parts: &[Bound]) -> bool {
        let mut constant = true;
        for b in parts { constant &= self.add(b); }
        constant
    }

    /// Adds what `b` costs, in the order in which PostgreSQL adds it up, since
    /// a sum of `real` numbers depends on that. True if the value is known
    /// before the first row is read, so that it costs nothing.
    fn add(&mut self, b: &Bound) -> bool {
        let before = self.total;
        let known = match &b.kind {
            Kind::Const(_) | Kind::NumericLiteral(_) | Kind::Param(_) => return true,
            Kind::Stable(b,_) => { self.add(b); false }
            Kind::Column(_) | Kind::WireColumn(..) | Kind::Agg(_) | Kind::OuterAgg(_) | Kind::Extra(_) | Kind::Grouping(_) | Kind::Held(..) => false,
            Kind::TypeOf(x) => { self.charge(1.0); self.add(x); false }
            Kind::ArrayQuery(plan) | Kind::Scalar(plan) => { self.query(plan,RUN); false }
            Kind::Exists(plan) => { self.query(plan,ASKED); false }
            Kind::Quantified { left,op,all,plan,.. } => {
                let hashed = plan.alone() && matches!((op,all),(CmpOp::Eq,false) | (CmpOp::NotEq,true));
                self.add(left);
                if hashed { self.charge(1.0); } else { self.total += if plan.without_table().is_some() { COMPUTED } else { RUN }; }
                false
            }
            Kind::Rows { left,test,all,plan,.. } => {
                let known = self.parts(left);
                match (all,plan) {
                    (Some(_),Some(plan)) if plan.alone() => for _ in left { self.charge(1.0); },
                    (_,Some(plan)) => { self.query(plan,RUN); self.add(test); }
                    _ => { self.add(test); }
                }
                known && plan.is_none()
            }
            Kind::Cast { operand,truncate,.. } => {
                self.charge(conversion(operand,b));
                if truncate.is_some() { self.charge(1.0); }
                self.add(operand)
            }
            Kind::Cmp(_,x,y) if flag(x) || flag(y) => { let x = self.add(x); self.add(y) && x }
            Kind::Cmp(_,x,y) => { self.charge(1.0); let known = self.side(x,y.ty); self.side(y,x.ty) && known }
            Kind::Arith(_,x,y) => { self.charge(1.0); let known = self.term(x,y.ty); self.term(y,x.ty) && known }
            Kind::Pow(x,y) | Kind::Concat(x,y) | Kind::Distinct { left: x,right: y,.. } | Kind::NullIf { value: x,other: y } => {
                self.charge(1.0);
                let x = self.add(x);
                self.add(y) && x
            }
            Kind::Neg(x) => { self.charge(1.0); self.add(x) }
            Kind::Not(x) | Kind::IsNull { operand: x,.. } | Kind::IsBool { operand: x,.. } => self.add(x),
            Kind::And(x,y) | Kind::Or(x,y) => { let x = self.add(x); self.add(y) && x }
            Kind::InList { tests,.. } => self.list(tests),
            Kind::Like { operand,pattern,escape,.. } => {
                self.charge(1.0);
                let mut known = self.add(operand);
                known &= self.add(pattern);
                if let Some(e) = escape { known &= self.add(e); }
                known
            }
            Kind::Case { .. } => { let mut known = true; for c in b.children() { known &= self.add(c); } known }
            Kind::Coalesce(args) => {
                // Nothing after the first constant is ever evaluated.
                for a in args {
                    if matches!(a.kind,Kind::Const(Value::Null)) { continue; }
                    if self.add(a) { break; }
                }
                args.iter().find(|a| !matches!(a.kind,Kind::Const(Value::Null))).map_or(true,|a| Meter::fixed(a))
            }
            Kind::Extreme { args,.. } => { self.charge(1.0); self.parts(args) }
            Kind::Func(f,args) => {
                self.charge(1.0);
                self.parts(args) && !matches!(f,bind::Func::Replication(_))
            }
            Kind::Call(name,args) => {
                if let ([x,array],true) = (args.as_slice(),name.starts_with(crate::in_list::ANY)) { self.any(x,array,1.0) }
                else { self.charge(price(name,args)); self.parts(args) && !unsettled(name) }
            }
            Kind::User(id,args) => {
                self.charge(self.engine.objects.functions.get(id).map_or(100.0,|f| f64::from(system::routine_cost(f))));
                self.parts(args) && settled(self.engine,*id) == "immutable"
            }
            // PostgreSQL has two conditions there, each with the value.
            Kind::Once { values,test } => {
                self.parts(values);
                self.add(access::terms(Some(test)).first().copied().unwrap_or(test));
                false
            }
            Kind::Quantify { left,array,test,.. } => {
                let mut each = Meter { engine: self.engine,own: self.own,total: 0.0 };
                each.add(test);
                self.any(left,array,each.total / UNIT)
            }
        };
        let known = known && query::steady(b) && !volatility::stable(b);
        if known { self.total = before; }
        known
    }

    /// Whether it is a constant as it stands.
    fn fixed(b: &Bound) -> bool { matches!(b.kind,Kind::Const(_) | Kind::NumericLiteral(_) | Kind::Param(_)) }

    /// An operand of an operator, next to one of the type `other`. For some
    /// types PostgreSQL has an operator that takes both as they are, and for
    /// others a cast that the engine does without.
    fn side(&mut self, b: &Bound, other: Type) -> bool {
        let whole = |t: Type| matches!(t,Type::Int2 | Type::Int4 | Type::Int8);
        let real = |t: Type| matches!(t,Type::Float4 | Type::Float8);
        if whole(b.ty) && (other == Type::Numeric || real(other)) || b.ty == Type::Numeric && real(other) {
            let before = self.total;
            self.charge(1.0);
            let known = self.add(b);
            if known { self.total = before; }
            return known;
        }
        match &b.kind {
            Kind::Cast { operand,truncate: None, .. } if matches!((operand.ty,b.ty),(Type::Float4,Type::Float8)
                | (Type::Date,Type::Timestamp | Type::Timestamptz) | (Type::Timestamp,Type::Timestamptz)) => self.add(operand),
            _ => self.add(b),
        }
    }

    /// An operand of arithmetic, for which whole numbers get one type here.
    fn term(&mut self, b: &Bound, other: Type) -> bool {
        match &b.kind {
            Kind::Cast { operand,truncate: None, .. } if matches!((operand.ty,b.ty),(Type::Int2,Type::Int4 | Type::Int8) | (Type::Int4,Type::Int8)) => self.add(operand),
            _ => self.side(b,other),
        }
    }

    fn query(&mut self, plan: &query::Plan, cost: f64) {
        if plan.alone() { return; }
        self.total += if plan.without_table().is_some() { COMPUTED } else { cost };
    }

    /// `x IN (…)`. The constants become an array, the others are arms of an OR.
    fn list(&mut self, tests: &[Bound]) -> bool {
        if let Some((x,array)) = crate::in_list::array(tests) { return self.any(x,array,1.0); }
        let mut constants = 0usize;
        let mut known = true;
        let mut first = None;
        for t in tests {
            let Kind::Cmp(CmpOp::Eq,x,item) = &t.kind else { known &= self.add(t); continue; };
            let mut own = Meter { engine: self.engine,own: self.own,total: 0.0 };
            if own.add(item) {
                constants = constants.saturating_add(1);
                first.get_or_insert((x,item.ty));
            } else {
                known = false;
                self.add(t);
            }
        }
        if let Some((x,ty)) = first {
            self.elements(constants,1.0);
            known &= self.side(x,ty);
        }
        known
    }

    /// `x = ANY (array)`.
    fn any(&mut self, x: &Bound, array: &Bound, cost: f64) -> bool {
        let mut own = Meter { engine: self.engine,own: self.own,total: 0.0 };
        let fixed = own.add(array);
        let length = match &array.kind {
            Kind::Call(name,items) if name == "array" => items.len(),
            Kind::Const(Value::Array(_,items)) => items.unnest().len(),
            _ => ELEMENTS,
        };
        if fixed { self.elements(length,cost); } else { self.charge(cost * 0.5 * length as f64); }
        let x = self.add(x);
        self.total += own.total;
        fixed && x
    }

    /// A comparison with so many constants, of which half are looked at.
    fn elements(&mut self, count: usize, cost: f64) {
        if count == 1 { self.charge(cost); }
        else if count >= HASHED { self.charge(1.0); self.charge(cost); }
        else { self.charge(cost * 0.5 * count as f64); }
    }
}

/// What the cast of `from` to the type of `to` costs.
fn conversion(from: &Bound, to: &Bound) -> f64 {
    let cut = if to.typmod >= 0 && to.typmod != from.typmod && matches!(to.ty,Type::Numeric | Type::Bpchar | Type::Timestamp | Type::Timestamptz) { 1.0 } else { 0.0 };
    match (from.ty.element(),to.ty.element()) {
        (Some(a),Some(b)) if a != b => {
            let length = match &from.kind { Kind::Call(name,items) if name == "array" => items.len(), _ => ELEMENTS };
            changed(a,b) * length as f64
        }
        (Some(_),Some(_)) => 0.0,
        (Some(_),None) | (None,Some(_)) if from.ty != Type::Unknown => 2.0,
        _ => changed(from.ty,to.ty) + cut,
    }
}

fn changed(from: Type, to: Type) -> f64 {
    let string = |t: Type| matches!(t,Type::Text | Type::Varchar | Type::Bpchar);
    if from == to || from == Type::Unknown { return 0.0; }
    match (string(from),string(to)) {
        (true,true) => if from == Type::Bpchar { 1.0 } else { 0.0 },
        // Through the text form: one function writes it, another reads it.
        (true,false) | (false,true) => 2.0,
        _ => match (from,to) {
            (Type::Json,Type::Jsonb) | (Type::Jsonb,Type::Json) => 2.0,
            (Type::Named(_),_) | (_,Type::Named(_)) => 2.0,
            _ => 1.0,
        },
    }
}

/// `procost` of what a bound call stands for, in `cpu_operator_cost`.
fn price(name: &str, args: &[Bound]) -> f64 {
    let name = crate::search::called(name).unwrap_or(name);
    if let Some(rest) = name.strip_prefix('#') {
        return if rest.starts_with("ext") || rest.starts_with("geo") || rest.starts_with("domain") { 1.0 } else { 0.0 };
    }
    if name == "array" { return 0.0; }
    if name.starts_with("regout_") { return 2.0; }
    if let Some(kind) = name.strip_prefix("cast_") {
        let from = args.first().map_or(Type::Unknown,|a| a.ty);
        if kind == "oid" && from == Type::Int4 { return 0.0; }
        return if matches!(from,Type::Text | Type::Varchar) { 2.0 } else { 1.0 };
    }
    match name {
        "pg_table_is_visible" | "pg_type_is_visible" | "pg_function_is_visible" | "pg_operator_is_visible" | "pg_opclass_is_visible"
        | "pg_opfamily_is_visible" | "pg_conversion_is_visible" | "pg_statistics_obj_is_visible" | "pg_ts_parser_is_visible"
        | "pg_ts_dict_is_visible" | "pg_ts_config_is_visible" | "pg_ts_template_is_visible" | "pg_collation_is_visible"
        | "has_any_column_privilege" | "pg_relation_is_updatable" | "pg_column_is_updatable" | "pg_get_replica_identity_index" => 10.0,
        "obj_description" | "col_description" | "shobj_description" | "table_to_xml" | "query_to_xml" | "cursor_to_xml" | "schema_to_xml"
        | "database_to_xml" | "table_to_xmlschema" | "query_to_xmlschema" | "cursor_to_xmlschema" | "schema_to_xmlschema"
        | "database_to_xmlschema" | "table_to_xml_and_xmlschema" | "query_to_xml_and_xmlschema" | "schema_to_xml_and_xmlschema"
        | "database_to_xml_and_xmlschema" | "pg_collation_actual_version" | "pg_database_collation_actual_version"
        | "ts_headline" | "to_tsvector" | "to_tsquery" | "plainto_tsquery" | "phraseto_tsquery" | "websearch_to_tsquery"
        | "json_to_tsvector" | "jsonb_to_tsvector" | "ts_match_tt" | "ts_match_tq" => 100.0,
        _ => 1.0,
    }
}

/// Whether the call depends on the clock, the session or a setting, so that
/// PostgreSQL leaves it to the execution.
fn unsettled(name: &str) -> bool {
    matches!(name,"now" | "current_date" | "current_time" | "localtime" | "localtimestamp" | "statement_timestamp" | "transaction_timestamp"
        | "current_timestamp" | "current_user" | "session_user" | "user" | "current_role" | "current_catalog" | "current_schema"
        | "current_schemas" | "current_database" | "current_setting" | "pg_backend_pid" | "pg_trigger_depth")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(n: i32) -> Bound { Bound::new(Kind::Const(Value::Int4(n)),Type::Int4,0) }
    fn column(n: usize) -> Bound { Bound::new(Kind::Column(n),Type::Int4,0) }
    fn compared(op: CmpOp, x: Bound, y: Bound) -> Bound { Bound::new(Kind::Cmp(op,Box::new(x),Box::new(y)),Type::Bool,0) }

    #[test]
    fn a_tree_keeps_its_order() {
        for n in 1..20 {
            let terms: Vec<Bound> = (0..n).map(|i| compared(CmpOp::Lt,column(i),number(1))).collect();
            let Some(whole) = all(terms.clone()) else { panic!("none"); };
            assert!(split(whole) == terms);
        }
    }

    #[test]
    fn not_or_is_two_conditions() {
        let a = compared(CmpOp::Lt,column(0),number(1));
        let b = compared(CmpOp::Lt,column(1),number(1));
        let or = Bound::new(Kind::Or(Box::new(a.clone()),Box::new(b.clone())),Type::Bool,0);
        let not = |b: Bound| Bound::new(Kind::Not(Box::new(b)),Type::Bool,0);
        assert!(split(not(or)) == vec![not(a.clone()),not(b)]);
        assert!(split(not(not(a.clone()))) == vec![a]);
    }

    #[test]
    fn numeric_comparisons_are_not_leakproof() {
        assert!(leakproof(&compared(CmpOp::Eq,column(0),number(1)),1));
        assert!(!leakproof(&compared(CmpOp::Eq,column(1),number(1)),1));
        let wide = Bound::new(Kind::Column(0),Type::Numeric,0);
        assert!(!leakproof(&compared(CmpOp::Eq,wide.clone(),wide),1));
    }
}
