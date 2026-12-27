//! Operands that are worth one value for a whole read of a table, although
//! no constant stands there: `$1 + 1`, a stable function, `(SELECT max(id)
//! FROM t)`, a column of the query around a sub-query. They are computed
//! before the read, so that an index or the bounds of partitions can use
//! them. The filter still tests every row that is read as it is written.
use super::*;
use std::borrow::Cow;

/// When the value of an expression is there. Of two parts the lesser counts.
#[derive(Clone,Copy,PartialEq,Eq,PartialOrd,Ord)]
enum State {
    /// It can differ from row to row.
    Varies,
    /// When the plan runs; EXPLAIN only shows it.
    Later,
    Now,
}

/// The conjuncts of a filter, each as written and with its values.
pub(super) struct Tests<'f> {
    pub written: Vec<&'f Bound>,
    pub known: Vec<Cow<'f,Bound>>,
    /// Those whose value isn't there yet, which stand for any value.
    later: BTreeSet<usize>,
}

impl<'f> Tests<'f> {
    /// Whether the value of term `n` is there.
    pub fn sure(&self, n: usize) -> bool { !self.later.contains(&n) }

    pub fn all(&self) -> Vec<&Bound> { self.known.iter().map(|b| &**b).collect() }

    /// Those that say which rows there can be.
    pub fn certain(&self) -> Vec<&Bound> {
        self.known.iter().enumerate().filter(|(n,_)| !self.later.contains(n)).map(|(_,b)| &**b).collect()
    }
}

/// How many rows a table has for which the values of a query are worth
/// looking up, and which part of them that may be at most.
const LEAST: usize = 1000;
const SHARE: usize = 8;

/// Where a filter is evaluated.
struct Place<'e,'a> {
    engine: &'e Execution<'a>,
    /// The table to be read, if there is only one.
    table: Option<&'e Table>,
    /// The query's own columns, before those of the queries around it.
    width: usize,
    outer: &'e [Value],
}

/// The conjuncts of `filter`, whose own columns are those before `width`.
/// `outer` holds the values of the columns after them.
pub(super) fn tests<'f>(engine: &Execution, table: Option<&Table>, filter: Option<&'f Bound>, width: usize, outer: &[Value]) -> Result<Tests<'f>,SqlError> {
    let written = access::terms(filter);
    let at = Place { engine,table,width,outer };
    let mut known = Vec::with_capacity(written.len());
    let mut later = BTreeSet::new();
    for (n,b) in written.iter().enumerate() {
        let b: &'f Bound = b;
        if let Some(list) = at.selected(b)? { known.push(Cow::Owned(list)); continue; }
        if !at.wanted(b) { known.push(Cow::Borrowed(b)); continue; }
        let mut b = b.clone();
        if at.fill(&mut b)? { later.insert(n); }
        known.push(Cow::Owned(b));
    }
    Ok(Tests { written,known,later })
}

/// The rows of a VALUES list whose queries are answered as the table is before
/// the first of them is written. None if no row after the first has a query.
/// What isn't the same for the whole statement stays for the row's turn.
pub(super) fn listed(engine: &Execution, rows: &[Vec<Bound>]) -> Result<Option<Vec<Vec<Bound>>>,SqlError> {
    if !rows.iter().skip(1).any(|r| r.iter().any(|b| asks(engine,b))) { return Ok(None); }
    let at = Place { engine,table: None,width: 0,outer: &[] };
    let mut rows = rows.to_vec();
    for b in rows.iter_mut().skip(1).flatten() { at.answer(b)?; }
    Ok(Some(rows))
}

/// Whether `b` itself is a query that reads something, or a function that sees
/// what its caller does. `(SELECT nextval('s'))` keeps to its row's turn.
fn inquires(engine: &Execution, b: &Bound) -> bool {
    match &b.kind {
        Kind::ArrayQuery(plan) | Kind::Scalar(plan) | Kind::Exists(plan) | Kind::Quantified { plan, .. } | Kind::Rows { plan: Some(plan), .. } =>
            plan.without_table().map_or(true, |own| own.into_iter().any(|x| asks(engine,x))),
        Kind::User(oid,_) => engine.engine.objects.functions.get(oid).is_some_and(|f| f.volatility == "stable"),
        _ => false,
    }
}

fn asks(engine: &Execution, b: &Bound) -> bool {
    if matches!(b.kind,Kind::Const(_) | Kind::NumericLiteral(_) | Kind::Param(_)) { return false; }
    inquires(engine,b) || b.children().into_iter().any(|c| asks(engine,c))
}

/// The operands of a term, each with the one that it's compared with.
fn sides(b: &Bound) -> Vec<(&Bound,&Bound)> {
    match &b.kind {
        Kind::Cmp(op,x,y) if *op != bind::CmpOp::NotEq => vec![(&**x,&**y),(&**y,&**x)],
        Kind::Like { operand, pattern, negated: false, .. } => vec![(&**pattern,&**operand)],
        Kind::InList { tests, negated: false, .. } => match crate::in_list::array(tests) {
            Some((x,items)) => vec![(items,x)],
            None => tests.iter().filter_map(|t| if let Kind::Cmp(_,x,y) = &t.kind { Some((&**y,&**x)) } else { None }).collect(),
        },
        Kind::Call(name,args) if methods::folds(name) => match args.as_slice() {
            [x,y] => vec![(x,y),(y,x)],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

impl Place<'_,'_> {
    /// Whether an index or a partition key is made of `b`, or it is an address.
    fn keyed(&self, b: &Bound) -> bool {
        let Some(table) = self.table else { return true; };
        if access::address(table,self.width,b) { return true; }
        if table.part.heirs || table.part.key.is_some() { return true; }
        let bare = match &b.kind { Kind::Cast { operand, .. } => &**operand, _ => b };
        table.indexes.iter().any(|x| (0..x.keys.len()).any(|n| x.matches(n,b) || x.matches(n,bare)))
    }

    /// Whether a value is there that `access::literal` doesn't see itself.
    fn open(&self, b: &Bound) -> bool {
        let mut base = b;
        while let Kind::Neg(inner) | Kind::Cast { operand: inner, .. } = &base.kind { base = inner; }
        match base.kind {
            Kind::Stable(..) | Kind::Const(_) | Kind::NumericLiteral(_) => false,
            Kind::Param(n) => self.engine.engine.valueless(n),
            _ => self.state(b) != State::Varies,
        }
    }

    fn wanted(&self, term: &Bound) -> bool {
        sides(term).into_iter().any(|(b,other)| self.open(b) && self.keyed(other))
    }

    /// `key IN (SELECT …)` as a list of values, if the query finds few beside
    /// the table's rows. The filter looks them up in the same answer.
    fn selected(&self, term: &Bound) -> Result<Option<Bound>,SqlError> {
        let Kind::Quantified { left, op: bind::CmpOp::Eq, ty, all: false, plan } = &term.kind else { return Ok(None); };
        let Some(table) = self.table.filter(|t| t.part.key.is_none() && !t.part.heirs) else { return Ok(None); };
        let rows = self.engine.engine.tx()?.about(table.oid).unwrap_or(0);
        if self.engine.planning || rows < LEAST || !plan.alone() || !self.keyed(left) || !crate::hashing::alike(left.ty,*ty)
            || matches!(ty,Type::Named(_)) || plan.without_table().is_some() { return Ok(None); }
        let found = match plan.subquery(self.engine,&[],&[]) {
            Ok(found) => found,
            Err(e) if correlated::final_error(&e) => return Err(e),
            Err(_) => return Ok(None),
        };
        if found.len() > rows / SHARE { return Ok(None); }
        let from = plan.targets.first().map_or(*ty,|t| t.bound.ty);
        let mut tests = Vec::with_capacity(found.len());
        for row in found.iter() {
            let value = types::cast_in(row.first().unwrap_or(&Value::Null),from,*ty,self.engine.engine.clock()?)?;
            if value.is_null() { continue; }
            let value = Bound::new(Kind::Const(value),*ty,term.pos);
            tests.push(Bound::new(Kind::Cmp(bind::CmpOp::Eq,left.clone(),Box::new(value)),Type::Bool,term.pos));
        }
        if tests.is_empty() { return Ok(None); }
        Ok(Some(crate::in_list::unkept(tests,term.pos)))
    }

    fn state(&self, b: &Bound) -> State {
        let own = match &b.kind {
            Kind::Const(_) | Kind::NumericLiteral(_) | Kind::Stable(..) => return State::Now,
            Kind::Param(n) => return if self.engine.engine.valueless(*n) { State::Later } else { State::Now },
            Kind::Column(i) | Kind::WireColumn(i,_) => return match i.checked_sub(self.width) {
                None => State::Varies,
                Some(n) if n < self.outer.len() => State::Now,
                Some(_) => if self.engine.planning { State::Later } else { State::Varies },
            },
            Kind::Agg(_) | Kind::OuterAgg(_) | Kind::Extra(_) | Kind::Grouping(_) | Kind::TypeOf(_) | Kind::Once { .. } | Kind::Held(..)
            | Kind::Quantify { .. } | Kind::Rows { .. } => return State::Varies,
            Kind::User(oid,_) => match self.engine.engine.objects.functions.get(oid) {
                Some(f) if f.volatility != "volatile" => State::Now,
                _ => return State::Varies,
            },
            Kind::ArrayQuery(plan) | Kind::Scalar(plan) | Kind::Exists(plan) | Kind::Quantified { plan, .. } => {
                if !plan.alone() { return State::Varies; }
                if self.engine.planning { State::Later } else { State::Now }
            }
            _ => if query::steady(b) { State::Now } else { return State::Varies; },
        };
        let mut all = own;
        for c in b.children() {
            all = all.min(self.state(c));
            if all == State::Varies { break; }
        }
        all
    }

    /// Puts the answers of the queries within `b` in their places.
    fn answer(&self, b: &mut Bound) -> Result<(),SqlError> {
        if inquires(self.engine,b) {
            let now = match &b.kind {
                Kind::Rows { left, plan: Some(plan), .. } => plan.alone() && left.iter().all(|x| self.state(x) == State::Now),
                _ => self.state(b) == State::Now,
            };
            if now { return self.settle(b).map(|_| ()); }
        }
        for x in inherit::inner(b) { self.answer(x)?; }
        Ok(())
    }

    /// Puts the value in the place of `b`. True if there is none yet. An
    /// error is left to the row that needs the value, if there is one.
    fn settle(&self, b: &mut Bound) -> Result<bool,SqlError> {
        let later = self.state(b) == State::Later;
        let value = if later { Value::Null } else {
            let mut row = Vec::new();
            if !self.outer.is_empty() {
                row.resize(self.width,Value::Null);
                row.extend_from_slice(self.outer);
            }
            match eval(self.engine,b,&row,&[]) {
                Ok(v) => v,
                Err(e) if correlated::final_error(&e) => return Err(e),
                Err(_) => return Ok(false),
            }
        };
        let original = b.clone();
        b.kind = Kind::Stable(Box::new(original),value);
        Ok(later)
    }

    /// Computes what `term` compares with a key. True if it's not all there.
    fn fill(&self, term: &mut Bound) -> Result<bool,SqlError> {
        let asked: Vec<bool> = sides(term).into_iter().map(|(b,other)| self.open(b) && self.keyed(other)).collect();
        let mut places: Vec<&mut Bound> = match &mut term.kind {
            Kind::Cmp(_,x,y) => vec![&mut **x,&mut **y],
            Kind::Like { pattern, .. } => vec![&mut **pattern],
            Kind::InList { tests, .. } if crate::in_list::array(tests).is_some() => match tests.first_mut().map(|t| &mut t.kind) {
                Some(Kind::Call(_,args)) => args.iter_mut().skip(1).collect(),
                _ => Vec::new(),
            },
            Kind::InList { tests, .. } => tests.iter_mut().filter_map(|t| if let Kind::Cmp(_,_,y) = &mut t.kind { Some(&mut **y) } else { None }).collect(),
            Kind::Call(_,args) => args.iter_mut().collect(),
            _ => Vec::new(),
        };
        let mut later = false;
        for (b,asked) in places.iter_mut().zip(asked) {
            if asked && self.settle(b)? { later = true; }
        }
        Ok(later)
    }
}

/// The ends between which a column of type `ty` has to be for a comparison
/// of it, cast to the type `other`, with `value` to hold. They can be too
/// wide, as the zone's offset changes, but never too narrow.
pub(super) fn instants(engine: &Engine, value: &Value, other: Type, ty: Type) -> Option<(Value,Value)> {
    if !matches!((ty,other),(Type::Date,Type::Timestamp | Type::Timestamptz) | (Type::Timestamp,Type::Timestamptz) | (Type::Timestamptz,Type::Timestamp)) { return None; }
    if value.is_null() { return Some((Value::Null,Value::Null)); }
    let clock = engine.clock().ok()?;
    let to = |v: &Value| types::cast_in(v,other,ty,clock).ok();
    let back = |v: &Value| types::cast_in(v,ty,other,clock).ok();
    let found = to(value)?;
    let (Value::Temporal(at),Value::Temporal(near)) = (value,&found) else { return None; };
    if !at.isfinite() || !near.isfinite() { return Some((found.clone(),found)); }
    if ty == Type::Date {
        let day = |n: i32| near.add_days(n).ok().map(Value::Temporal);
        // The days begin one after the other, `value` within the one found.
        let (first,second,third) = (back(&day(-1)?)?,back(&found)?,back(&day(1)?)?);
        let before = |a: &Value,b: &Value| types::compare(a,b).ok().flatten() == Some(Ordering::Less);
        if before(&first,&second) && !before(value,&second) && before(value,&third) { return Some((found.clone(),found)); }
        return Some((day(-2)?,day(2)?));
    }
    // No zone's offsets differ by more than a day.
    let more = types::cast_in(&Value::Text("25:00".to_string()),Type::Text,Type::Interval,clock).ok()?;
    let Value::Temporal(more) = more else { return None; };
    let zone = engine.settings.zone;
    let (low,high) = (near.sub(more,zone).ok()?,near.add(more,zone).ok()?);
    let same = |a: Value,b: types::Temporal| a == Value::Temporal(b);
    let even = same(to(&Value::Temporal(at.sub(more,zone).ok()?))?,low) && same(to(&Value::Temporal(at.add(more,zone).ok()?))?,high);
    if even { return Some((found.clone(),found)); }
    Some((Value::Temporal(low),Value::Temporal(high)))
}
