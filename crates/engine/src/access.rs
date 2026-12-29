//! Shared access path selection for SELECT, UPDATE, DELETE and EXPLAIN.
//! Bounds only discard impossible matches. Recheck the complete SQL predicate.
use super::*;
use bind::CmpOp;
use btree::{Bound as Edge, Direction};
use index::Index;
use store::Tid;

#[derive(Default)]
pub(super) struct Path<'a> {
    pub index: Option<&'a Index>,
    pub ordered: bool,
    pub backward: bool,
    pub used: Vec<usize>,
    /// It reads all, since at least a quarter of the rows are asked for by a
    /// condition that an index could have answered.
    pub many: bool,
    /// The LIKE terms a btree serves by a key range, which stay in the filter.
    pub like: Vec<crate::like_range::Range>,
    spans: Vec<(Endpoint, Endpoint)>,
    /// A bitmap probe of a hash, GIN or GiST index.
    pub probe: Option<methods::Probe>,
    /// For a partitioned table, whose own storage is empty: the partitions
    /// that can hold a match, and how to read each.
    pub parts: Vec<(&'a Table, Path<'a>)>,
    /// How the rows it reads become rows of the table that was named.
    pub lens: inherit::Lens,
    /// A constant in the filter lets no row pass.
    pub nothing: bool,
    /// Which columns the rows of the table itself, not of `parts`, have to
    /// give. The others may be NULL. Empty for all.
    pub wanted: Vec<bool>,
    /// The places of the rows, if the index has been read already.
    known: Option<Vec<Tid>>,
    /// Where they are if they are few, in the order they are stored.
    few: Option<Vec<Tid>>,
    /// The only places where a row can match, as `ctid` is compared with them.
    pub at: Option<Vec<Tid>>,
    /// Those places come from the statement itself, which knows that there may
    /// be nothing.
    sure: bool,
}

/// Tells which rows are of no use before the rest of their columns is decoded.
pub(super) struct Sieve<'a> {
    /// The columns that `passes` reads.
    pub reads: Vec<bool>,
    /// It gets a row in which only those have to be right. It has to say the
    /// same whenever it is asked, and must not write.
    pub passes: &'a dyn Fn(&mut Row) -> Result<bool, SqlError>,
    /// What `passes` tests, as far as arrays of the columns can tell.
    /// See [`by_column::Tests::kept`].
    pub kept: Option<(&'a [usize], &'a dyn Fn(&mut store::Batch) -> Result<(Vec<bool>, bool), SqlError>)>,
}

/// What `reads` says about the columns of `table`, if it does for all.
fn named<'a>(table: &Table, reads: &'a [bool]) -> &'a [bool] { reads.get(..table.columns.len()).unwrap_or(&[]) }

/// What a column has to be equal to when rows are looked up for another row.
#[derive(Clone,PartialEq)]
pub(super) enum Operand {
    /// The value that the other row has at this place.
    Slot(usize),
    /// The same value for every row, and the operand that it was computed from.
    Known(Value,Bound),
}

/// A column that has to be equal to a value, its type, and what the value is.
#[derive(Clone,PartialEq)]
pub(super) struct Asked {
    pub column: usize,
    pub ty: Type,
    pub operand: Operand,
}

impl Asked {
    /// Where the other row has the value, if that is where it comes from.
    pub fn slot(&self) -> Option<usize> { if let Operand::Slot(n) = self.operand { Some(n) } else { None } }

    /// What the column is compared with, as an expression.
    pub fn written(&self) -> Bound {
        match &self.operand {
            Operand::Slot(n) => Bound::new(Kind::Column(*n),self.ty,0),
            Operand::Known(_,b) => b.clone(),
        }
    }
}

/// What `term` asks of a column of `table` if it is `column = value` with a
/// value that is the same for every row. `place` says which column of the
/// table one that the term reads is.
pub(super) fn fixed(engine: &Execution, table: &Table, term: &Bound, place: &dyn Fn(usize) -> Option<usize>) -> Option<Asked> {
    let Kind::Cmp(CmpOp::Eq,a,b) = &term.kind else { return None; };
    let (column,other) = match (column(a),column(b)) {
        (Some(n),None) => (place(n)?,b),
        (None,Some(n)) => (place(n)?,a),
        _ => return None,
    };
    let ty = table.columns.get(column)?.ty;
    Some(Asked { column,ty,operand: Operand::Known(literal(engine,other,ty)?,(**other).clone()) })
}

/// A table that holds rows of the one that was named, the index to look for
/// them in, and what its first key columns have to be, in their order.
pub(super) type Led<'a> = (&'a Table, &'a Index, Vec<Asked>);

/// For every table that holds rows of `table`, the index that tells most
/// about a row for which all of `asked` is true. None if one has no such index.
/// One that asks nothing of the other row would find the same rows for each,
/// so it doesn't count. `own` are conditions that the table's rows have to
/// fulfil besides.
pub(super) fn led<'a>(engine: &'a Engine, table: &'a Table, asked: &[Asked], own: &[Bound], only: bool) -> Option<Vec<Led<'a>>> {
    if asked.is_empty() || !only && table.part.heirs { return None; }
    let tables = if only { vec![table] } else { engine.leaves(table) };
    let own: Vec<&Bound> = own.iter().collect();
    let equal: Vec<usize> = asked.iter().map(|a| a.column).collect();
    let mut all = Vec::with_capacity(tables.len());
    for t in tables {
        // One that can find only one row is best, then one with more columns,
        // then the one whose first column was asked for first.
        let mut best: Option<((bool,usize,std::cmp::Reverse<usize>),Led<'a>)> = None;
        for x in &t.indexes {
            if x.extra.invalid || x.extra.access.is_some() || !x.covers(engine,&own,&equal) { continue; }
            let mut keys = Vec::new();
            for key in &x.keys {
                // A value that is the same for all rows makes their own no matter.
                let mut of = asked.iter().filter(|a| a.column == *key);
                let Some(a) = of.clone().find(|a| a.slot().is_none()).or_else(|| of.next()) else { break; };
                keys.push(a.clone());
            }
            if !keys.iter().any(|a| a.slot().is_some()) { continue; }
            let Some(place) = x.keys.first().and_then(|key| asked.iter().position(|a| a.column == *key)) else { continue; };
            let rank = (x.spec.unique && keys.len() == x.keys.len(),keys.len(),std::cmp::Reverse(place));
            if best.as_ref().map_or(true,|(other,_)| rank > *other) { best = Some((rank,(t,x,keys))); }
        }
        all.push(best?.1);
    }
    Some(all)
}

/// The start of the keys to look for, if `row` has the values. None if no
/// row can have them: one is NULL, or no value of the column's type is equal.
pub(super) fn wanted_key(asked: &[Asked], row: &[Value]) -> Option<Row> {
    let mut key = Vec::with_capacity(asked.len());
    for a in asked {
        let v = match &a.operand { Operand::Slot(n) => row.get(*n)?, Operand::Known(v,_) => v };
        if v.is_null() { return None; }
        key.push(compatible(v.clone(),a.ty)?);
    }
    Some(key)
}

/// The parts of a condition of which one has to be true as a whole: of an OR,
/// or of a list of rows. Empty if it is neither.
fn alternatives(b: &Bound) -> Vec<&Bound> {
    match &b.kind {
        Kind::Or(..) => {
            let (mut found,mut stack) = (Vec::new(),vec![b]);
            while let Some(b) = stack.pop() {
                match &b.kind { Kind::Or(x,y) => { stack.push(y); stack.push(x); } _ => found.push(b) }
            }
            found
        }
        Kind::InList { tests, negated: false, .. } if tests.iter().any(|t| matches!(t.kind,Kind::And(..))) => tests.iter().collect(),
        _ => Vec::new(),
    }
}

/// How many entries of the indexes that could serve a condition are counted at
/// first, and how many times as many when no index has fewer.
const HEAT: usize = 64;
const LONGER: usize = 8;

/// One of the ways to read a table by an index that don't give an order.
struct Rival<'a> {
    path: Path<'a>,
    /// How much it says about the rows.
    weight: usize,
    eq: bool,
}

impl<'a> Rival<'a> {
    /// The one that reads the fewest rows. If one knows all that another
    /// does, that one is better. Otherwise their entries are counted, a few of
    /// each at first, until one has no more.
    fn first(engine: &Execution, table: &Table, all: Vec<Rival<'a>>) -> Option<Rival<'a>> {
        let mut kept: Vec<Rival<'a>> = Vec::new();
        for r in all {
            if r.path.used.is_empty() || kept.iter().any(|k| k.weight >= r.weight && r.path.used.iter().all(|n| k.path.used.contains(n))) { continue; }
            kept.retain(|k| !(r.weight >= k.weight && k.path.used.iter().all(|n| r.path.used.contains(n))));
            kept.push(r);
        }
        let mut best = 0usize;
        for (n,r) in kept.iter().enumerate() { if kept.get(best).map_or(false,|b| r.weight > b.weight) { best = n; } }
        if kept.len() > 1 { if let Some(n) = Self::race(engine,table,&kept) { best = n; } }
        (best < kept.len()).then(|| kept.swap_remove(best))
    }

    fn race(engine: &Execution, table: &Table, all: &[Rival]) -> Option<usize> {
        let tx = engine.engine.tx().ok()?;
        let rows = join::samples::size(engine.engine,table).ok()??;
        // What a serializable transaction only counts would count as read.
        if rows < given::LEAST || tx.ssi_session().is_some() { return None; }
        let mut most = HEAT;
        while most < rows / given::SHARE {
            let mut found: Option<(usize,usize)> = None;
            for (n,r) in all.iter().enumerate() {
                let limit = found.map_or(most,|f| f.0.saturating_sub(1));
                if let Some(count) = r.path.entries(&tx,limit) { found = Some((count,n)); }
            }
            if let Some((_,n)) = found { return Some(n); }
            most = most.saturating_mul(LONGER);
        }
        None
    }
}

struct Endpoint {
    key: Row,
    inclusive: bool,
}

impl Endpoint {
    fn new(prefix: &[Value], end: Option<(Value, bool)>) -> Endpoint {
        let mut key = prefix.to_vec();
        let mut inclusive = true;
        if let Some((v, inc)) = end {
            key.push(v);
            inclusive = inc;
        }
        Endpoint { key, inclusive }
    }

    fn edge(&self) -> Edge<'_> {
        if self.key.is_empty() { Edge::Unbounded }
        else if self.inclusive { Edge::Included(&self.key) }
        else { Edge::Excluded(&self.key) }
    }
}

/// The terms with the values of parameters in their place, if the table has a
/// partial index: `state = $1` can imply its predicate `state = 'open'`. The
/// path is for one execution, so they are constants. None if nothing changes.
fn supplied(engine: &Execution, table: &Table, terms: &[&Bound]) -> Option<Vec<Bound>> {
    if table.indexes.iter().all(|x| x.extra.predicate.is_none()) { return None; }
    let mut any = false;
    let mut out = Vec::with_capacity(terms.len());
    for term in terms {
        let mut term: Bound = (*term).clone();
        if let Kind::Cmp(_,a,b) = &mut term.kind {
            for side in [a,b] {
                let mut side = &mut **side;
                if let Kind::Cast { operand, .. } = &mut side.kind { side = &mut **operand; }
                let Kind::Param(n) = side.kind else { continue; };
                let Ok(v) = engine.engine.parameter_value(n,side.pos) else { continue; };
                side.kind = Kind::Const(v);
                any = true;
            }
        }
        out.push(term);
    }
    any.then_some(out)
}

/// Flatten conjunctions only. An OR arm alone never implies a safe restriction.
pub fn terms(filter: Option<&Bound>) -> Vec<&Bound> {
    let mut result = Vec::new();
    let mut stack: Vec<_> = filter.into_iter().collect();
    while let Some(b) = stack.pop() {
        if let Kind::And(a, c) = &b.kind {
            stack.push(c);
            stack.push(a);
        } else {
            result.push(b);
        }
    }
    result
}

pub fn column(b: &Bound) -> Option<usize> {
    match &b.kind {
        Kind::Cast { operand, truncate: None, .. } if operand.ty == Type::Varchar && b.ty == Type::Text => {
            operand.kind.column_slot()
        }
        kind => kind.column_slot(),
    }
}

/// Only exact conversions are safe for endpoints, especially strict inequalities.
pub fn compatible(value: Value, ty: Type) -> Option<Value> {
    match (value, ty) {
        (Value::Int2(v), Type::Int4) => Some(Value::Int4(v as i32)),
        (Value::Int2(v), Type::Int8) => Some(Value::Int8(v as i64)),
        (Value::Int4(v), Type::Int2) => i16::try_from(v).ok().map(Value::Int2),
        (Value::Int8(v), Type::Int2) => i16::try_from(v).ok().map(Value::Int2),
        (Value::Int4(v), Type::Int8) => Some(Value::Int8(v as i64)),
        (Value::Int8(v), Type::Int4) => i32::try_from(v).ok().map(Value::Int4),
        (v, _) => Some(v),
    }
}

/// The engine replans per execution (including Execute of a portal).
/// Fold only row-independent operands. Leave failures for ordinary SQL
/// evaluation so short circuiting and empty relations keep working.
fn constant(b: &Bound) -> bool {
    match &b.kind {
        Kind::Const(_) | Kind::NumericLiteral(_) => true,
        Kind::Func(bind::Func::Replication(_),_) => false,
        Kind::Call(name,_) if crate::signals::volatile(name) || crate::file_functions::outside(name) || crate::extensions::volatile(name)
            || crate::search::volatile(name) => false,
        Kind::Call(name,_) if matches!(name.as_str(),"pg_sleep"|"clock_timestamp"|"random"|"random_normal"|"setseed"|"#extgen_random_uuid"|"set_config"|"nextval"|"setval"|"currval"|"lastval"|"txid_current"|"pg_current_xact_id"|"txid_current_if_assigned"|"pg_current_xact_id_if_assigned"|"pg_stat_reset"|"pg_stat_reset_single_table_counters"|"pg_stat_reset_shared"|"pg_stat_force_next_flush"|"pg_stat_statements_reset") => false,
        Kind::Call(..) | Kind::Func(..) | Kind::Arith(..) | Kind::Cast { .. } |
        Kind::Neg(_) | Kind::Pow(..) | Kind::Concat(..) => b.children().iter().all(|c| constant(c)),
        _ => false,
    }
}

fn stable(b: &Bound) -> bool {
    if matches!(&b.kind, Kind::Call(name,_) if matches!(name.as_str(),
        "now"|"current_date"|"current_time"|"localtime"|"localtimestamp"|"statement_timestamp"|
        "transaction_timestamp"|"current_timestamp"|"pg_trigger_depth")) { return true; }
    b.children().iter().any(|c| stable(c))
}

/// Whether a constant operand has the same value in every later statement,
/// whatever the clock, the settings and the session's state are then. Most
/// functions count as if they hadn't: they only cost a new plan.
fn lasting(b: &Bound) -> bool {
    let timed = |b: &Bound| b.ty.element().unwrap_or(b.ty).temporal().is_some();
    let own = match &b.kind {
        Kind::Const(_) | Kind::NumericLiteral(_) => true,
        Kind::Call(name,_) => name == "array" || name == "#matrix",
        Kind::Func(f,_) => matches!(f,bind::Func::Lower | bind::Func::Upper | bind::Func::Length | bind::Func::Abs),
        _ => !timed(b) && !b.children().into_iter().any(timed) && !volatility::stable(b),
    };
    own && b.children().into_iter().all(lasting)
}

/// Compute what has the same value for every row of the statement.
pub(super) fn settle(engine: &Engine,arg: &mut Bound) {
    if matches!(arg.kind,Kind::Const(_) | Kind::Column(_) | Kind::WireColumn(..) | Kind::Param(_)) || !constant(arg) { return; }
    if let Ok(v) = eval(&Execution::new(engine),arg,&[],&[]) {
        if !lasting(arg) { engine.momentary.set(true); }
        arg.kind = if stable(arg) { Kind::Stable(Box::new(arg.clone()),v) } else { Kind::Const(v) };
    }
}

pub fn fold(engine: &Engine,b: &mut Bound) {
    match &mut b.kind {
        Kind::And(x,y) => { fold(engine,x); fold(engine,y); }
        // The array of `= ANY`.
        Kind::InList { tests,.. } if crate::in_list::array(tests).is_some() => {
            if let Some(Kind::Call(_,args)) = tests.first_mut().map(|t| &mut t.kind) {
                if let Some(array) = args.get_mut(1) { settle(engine,array); }
            }
        }
        Kind::Call(name,args) if methods::folds(name) => {
            for arg in args.iter_mut() {
                settle(engine,arg);
            }
        }
        Kind::Cmp(_,x,y) => {
            for arg in [x,y] {
                settle(engine,arg);
            }
        }
        _ => {}
    }
}

pub(super) fn literal(engine: &Execution, b: &Bound, ty: Type) -> Option<Value> {
    let mut base = b;
    while let Kind::Neg(inner) | Kind::Cast { operand: inner, .. } = &base.kind { base = inner; }
    if !matches!(base.kind, Kind::Stable(..) | Kind::Const(_) | Kind::NumericLiteral(_) | Kind::Param(_)) { return None; }
    // The plan for an unknown value is the one for any value; it never runs.
    if let Kind::Param(n) = base.kind { if engine.engine.valueless(n) { return Some(Value::Null); } }
    let v = eval(engine, b, &[], &[]).ok()?;
    compatible(v, ty)
}

pub(super) fn comparison(engine: &Execution, b: &Bound, index:&Index, i: usize, ty: Type) -> Option<(CmpOp, Value)> {
    use CmpOp::*;
    if let Kind::Cmp(op, a, c) = &b.kind {
        if index.matches(i,a) { return Some((*op, literal(engine, c, ty)?)); }
        if index.matches(i,c) {
            let reverse = match op { Lt => Gt, Gt => Lt, LtEq => GtEq, GtEq => LtEq, other => *other };
            return Some((reverse, literal(engine, a, ty)?));
        }
    }
    None
}

/// A comparison of a date or timestamp key with a value of another such type:
/// the operator and the first and last key for which it can hold.
fn nearby(engine: &Execution, b: &Bound, index: &Index, i: usize, ty: Type) -> Option<(CmpOp, Value, Value)> {
    use CmpOp::*;
    let Kind::Cmp(op, x, y) = &b.kind else { return None; };
    let key = |b: &Bound| match &b.kind {
        Kind::Cast { operand, truncate: None, .. } if operand.ty == ty && index.matches(i, operand) => Some(b.ty),
        _ => None,
    };
    let (op, other, value) = match (key(x), key(y)) {
        (Some(other), _) => (*op, other, y),
        (_, Some(other)) => (match op { Lt => Gt, Gt => Lt, LtEq => GtEq, GtEq => LtEq, other => *other }, other, x),
        _ => return None,
    };
    if op == NotEq { return None; }
    let (first, last) = given::instants(engine.engine, &literal(engine, value, other)?, other, ty)?;
    Some((op, first, last))
}

fn direction(index: &Index, sort: &[SortKey], skip: usize) -> Option<bool> {
    if sort.is_empty() || sort.len() > index.keys.len().saturating_sub(skip) { return None; }
    for reverse in [false, true] {
        let keys = index.spec.columns.iter().enumerate().skip(skip);
        if sort.iter().zip(keys).all(|(s, (i, c))| index.matches(i,&s.bound)
            && (s.descending != c.desc) == reverse && (s.nulls_first != c.nulls_first) == reverse) {
            return Some(reverse);
        }
    }
    None
}

/// From how many rows of one key on it is worth asking whether a good part of
/// the table has it.
const COMMON: usize = 2048;

/// How many rows `Path::stored_order` gathers at most.
pub(super) const SHORT_READ: usize = 256;

/// How many keys or rows are looked for together.
pub(super) const TOGETHER: usize = 128;

/// How many rows a LIMIT asks for, as `Path::fewer` guesses.
const SOONER: usize = 16;

/// How many times as few rows a search has to find to be better than an order.
const SEARCHED: usize = 8;

impl<'a> Path<'a> {
    /// How to read `table`, with its partitions unless `only`. The rows of
    /// several partitions come in no order.
    pub fn over(engine: &Execution<'a>, table: &'a Table, filter: Option<&Bound>, sort: &[SortKey], only: bool) -> Result<Path<'a>, SqlError> {
        Self::beside(engine,table,filter,sort,only,usize::MAX,&[])
    }

    /// The same where the filter's columns from `width` on are those of the
    /// queries around, whose values are `outer`.
    pub fn beside(engine: &Execution<'a>, table: &'a Table, filter: Option<&Bound>, sort: &[SortKey], only: bool, width: usize, outer: &[Value]) -> Result<Path<'a>, SqlError> {
        if terms(filter).iter().any(|b| matches!(b.kind, Kind::Const(Value::Bool(false) | Value::Null))) {
            return Ok(Path { nothing: true, ..Path::default() });
        }
        if table.part.key.is_none() && (only || !table.part.heirs) && sort.is_empty() {
            if let [term] = terms(filter).as_slice() {
                if let Some(path) = Path::single(engine,table,term) { return Ok(path); }
            }
        }
        let tests = given::tests(engine,Some(table),filter,width,outer)?;
        let known = tests.all();
        if known.iter().enumerate().any(|(n,b)| tests.sure(n) && matches!(b.kind,Kind::Const(Value::Bool(false)))) {
            return Ok(Path { nothing: true, ..Path::default() });
        }
        let at = addressed(engine,table,width,&known);
        let divided = !only && (table.part.heirs || table.part.key.is_some());
        if let Some((term,at)) = at.as_ref().filter(|_| !divided) {
            return Ok(Path { at: Some(at.clone()), used: vec![*term], ..Path::default() });
        }
        if !only && table.part.heirs {
            let members = engine.engine.members(table,false);
            if members.len() > 1 {
                let mut parts = Vec::new();
                for m in members {
                    let written: Vec<Bound> = tests.written.iter().map(|b| inherit::mapped(&m.lens,b)).collect();
                    let known: Vec<Bound> = known.iter().map(|b| inherit::mapped(&m.lens,b)).collect();
                    let path = match &at {
                        Some((term,at)) => Path { at: Some(at.clone()), used: vec![*term], ..Path::default() },
                        None => Path::choose(engine,m.table,&written.iter().collect::<Vec<_>>(),&known.iter().collect::<Vec<_>>(),&[]),
                    };
                    parts.push((m.table,Path { lens:m.lens,..path }));
                }
                return Ok(Path { parts, ..Path::default() });
            }
        }
        if only || table.part.key.is_none() {
            let path = Path::choose(engine,table,&tests.written,&known,sort);
            if engine.planning || !outer.is_empty() || !tests.written.iter().any(|b| correlated::asks(b)) { return Ok(path); }
            let rows = join::samples::size(engine.engine,table)?.unwrap_or(0);
            if rows < given::LEAST { return Ok(path); }
            // What else is known of the rows may find few already.
            let worth = path.few_of(engine,rows).map_or(rows,|n| n.saturating_mul(join::order::FOUND as usize));
            for (n,b) in tests.written.iter().enumerate() {
                let Some(list) = correlated::listed(engine,b,width.min(table.columns.len()),worth,rows / given::SHARE)? else { continue; };
                if matches!(list.kind,Kind::Const(_)) { return Ok(Path { nothing: true, ..Path::default() }); }
                let known: Vec<&Bound> = known.iter().enumerate().map(|(i,b)| if i == n { &list } else { *b }).collect();
                return Ok(Path::choose(engine,table,&tests.written,&known,sort));
            }
            return Ok(path);
        }
        let mut parts = Vec::new();
        for t in engine.engine.matching(engine,table,&tests.certain())? {
            let path = match &at {
                Some((term,at)) => Path { at: Some(at.clone()), used: vec![*term], ..Path::default() },
                None => Path::choose(engine,t,&tests.written,&known,&[]),
            };
            parts.push((t,path));
        }
        Ok(Path { parts, ..Path::default() })
    }

    /// The statement got the places in its filter from what it read before.
    pub fn assured(&mut self) {
        self.sure = true;
        for (_,p) in &mut self.parts { p.sure = true; }
    }

    /// The tables that it reads in place of the one that the statement names.
    pub fn divided(&self) -> impl Iterator<Item=&'a Table> + '_ { self.parts.iter().map(|(t,_)| *t) }

    /// Whether it looks up one key that one of the terms `asked` gives.
    pub fn looks_up(&self, asked: &BTreeSet<usize>) -> bool {
        if !self.parts.is_empty() { return self.parts.iter().all(|(_,p)| p.looks_up(asked)); }
        self.index.is_some() && self.probe.is_none() && !self.gathers() && self.used.iter().any(|n| asked.contains(n))
    }

    /// What `choose` finds where `term`, the whole filter, makes the first
    /// column of an index equal to a value, as in `WHERE id = $1`. None if it
    /// takes more to tell.
    fn single(engine: &Execution, table: &'a Table, term: &Bound) -> Option<Path<'a>> {
        if !matches!(term.kind, Kind::Cmp(CmpOp::Eq,..)) { return None; }
        for index in &table.indexes {
            if index.extra.invalid || index.extra.access.is_some() { continue; }
            if index.extra.predicate.is_some() { return None; }
            let first = index.spec.columns.first()?;
            let Some((_, value)) = comparison(engine,term,index,0,first.ty) else {
                // Another kind of value may still give the index a range.
                if nearby(engine,term,index,0,first.ty).is_some() { return None; }
                continue;
            };
            let key = [value];
            return Some(Path { index: Some(index), used: vec![0],
                spans: vec![(Endpoint::new(&key,None),Endpoint::new(&key,None))], ..Path::default() });
        }
        None
    }

    /// Whether at most one row can have the key of `span` in `index`, for one
    /// who reads what is committed. A transaction's own changes may repeat a
    /// key until they are checked.
    fn alone(tx: &Txn, index: &Index, (lo,hi): &(Endpoint,Endpoint)) -> bool {
        index.unique() && !index.extra.invalid && !tx.private_writer() && tx.read_view()
            && lo.inclusive && hi.inclusive && lo.key.len() == index.spec.columns.len() && lo.key == hi.key
            && !lo.key.iter().any(Value::is_null)
    }

    /// `written` are the terms as the statement has them, `tests` the same
    /// with the values that are known.
    fn choose(engine: &Execution, table: &'a Table, written: &[&Bound], tests: &[&Bound], sort: &[SortKey]) -> Path<'a> {
        let given = supplied(engine,table,written);
        let filled: Vec<&Bound>;
        let written = match &given { Some(terms) => { filled = terms.iter().collect(); filled.as_slice() } None => written };
        let mut best = Path::default();
        // Whether the best btree path has an equality or IN prefix.
        let mut best_eq = false;
        let mut most = 0usize;
        // Those that don't give the order that is asked for.
        let mut rivals: Vec<Rival> = Vec::new();
        for index in &table.indexes {
            if index.extra.invalid || index.extra.access.is_some() || !index.implied(engine.engine,written) { continue; }
            let mut path = Path { index: Some(index), ..Path::default() };
            let mut prefix = Vec::new();
            for (i,c) in index.spec.columns.iter().enumerate() {
                let mut eq = None;
                let mut low = None;
                let mut high = None;
                let mut list = None;
                let mut likes = Vec::new();
                let mut there = false;
                for (n, b) in tests.iter().enumerate() {
                    use CmpOp::*;
                    match &b.kind {
                        Kind::IsNull { operand, negated: true } if index.matches(i,operand) => there = true,
                        Kind::IsNull { operand, negated: false } if index.matches(i,operand) => {
                            eq = Some((n, Value::Null));
                        }
                        Kind::InList { tests, negated: false, .. } => {
                            let mut values = BTreeMap::new();
                            let found = crate::in_list::tests(engine, tests);
                            // An array without a value that can be equal.
                            if found.as_ref().is_some_and(|t| t.is_empty()) && crate::in_list::array(tests).is_some_and(|(x, _)| index.matches(i, x)) {
                                list = Some((n, values));
                                continue;
                            }
                            for test in found.iter().flat_map(|t| t.iter()) {
                                if let Some((Eq, value)) = comparison(engine, test, index,i, c.ty) {
                                    if let Ok(k) = btree::encode(&[*c], &[value.clone()]) {
                                        values.insert(k, value);
                                        continue;
                                    }
                                }
                                values.clear();
                                break;
                            }
                            if !values.is_empty() { list = Some((n, values)); }
                        }
                        Kind::Like { .. } => if let Some(range) = crate::like_range::range(engine,index,i,c.ty,n,b) {
                            match &range.upper {
                                None if range.exact => eq = Some((n, range.value(c.ty,&range.lower))),
                                upper => {
                                    let start = Some((n, (range.value(c.ty,&range.lower), true)));
                                    let end = upper.as_ref().map(|u| (n, (range.value(c.ty,u), false)));
                                    if c.desc { high = start; low = end; } else { low = start; high = end; }
                                }
                            }
                            likes.push(range);
                        },
                        _ => {
                            if let Some((op, v)) = comparison(engine, b, index,i, c.ty) {
                                match op {
                                    Eq => eq = Some((n, v)),
                                    NotEq => {}
                                    _ => {
                                        let end = Some((n, (v, matches!(op, LtEq | GtEq))));
                                        if matches!(op, Gt | GtEq) != c.desc { low = end; } else { high = end; }
                                    }
                                }
                            } else if let Some((op, first, last)) = nearby(engine, b, index, i, c.ty) {
                                let first = matches!(op, Eq | Gt | GtEq).then_some((n, (first, true)));
                                let last = matches!(op, Eq | Lt | LtEq).then_some((n, (last, true)));
                                let (start, end) = if c.desc { (last, first) } else { (first, last) };
                                low = low.or(start);
                                high = high.or(end);
                            }
                        }
                    }
                }
                path.like.append(&mut likes);
                if let Some((n, v)) = eq {
                    path.used.push(n);
                    prefix.push(v);
                    continue;
                }
                if let Some((n, values)) = list {
                    path.used.push(n);
                    if values.is_empty() {
                        let none = || Endpoint::new(&prefix, Some((Value::Null, false)));
                        path.spans.push((none(), none()));
                    }
                    for (_, v) in values {
                        path.spans.push((Endpoint::new(&prefix, Some((v.clone(), true))),
                            Endpoint::new(&prefix, Some((v, true)))));
                    }
                } else {
                    if let Some((n, _)) = &low { path.used.push(*n); }
                    // One LIKE gives both ends.
                    if let Some((n, _)) = &high { if !path.used.contains(n) { path.used.push(*n); } }
                    let (mut low, mut high) = (low.map(|x| x.1), high.map(|x| x.1));
                    // Whoever wants the first rows doesn't want to pass by all that are NULL.
                    if there && !sort.is_empty() {
                        let end = if c.nulls_first { &mut low } else { &mut high };
                        if end.is_none() { *end = Some((Value::Null, false)); }
                    }
                    path.spans.push((Endpoint::new(&prefix, low), Endpoint::new(&prefix, high)));
                }
                break;
            }
            if path.spans.is_empty() {
                path.spans.push((Endpoint::new(&prefix, None), Endpoint::new(&prefix, None)));
            }
            let eq = !prefix.is_empty() || path.spans.len() > 1;
            if let Some(back) = direction(index, sort, 0).or_else(|| direction(index, sort, prefix.len())) {
                path.ordered = true;
                path.backward = back;
                if back { path.spans.reverse(); }
            }
            let depth = prefix.len().saturating_add(usize::from(path.used.len() > prefix.len()));
            let weight = path.used.len();
            let also = Path::rows_of_keys(engine,index,tests,depth).map(|(used,keys)| {
                let weight = used.len().max(keys.first().map_or(0,Vec::len));
                let mut path = Path { index: Some(index), used, ..Path::default() };
                path.spans = keys.iter().map(|k| (Endpoint::new(k,None),Endpoint::new(k,None))).collect();
                if let Some(back) = direction(index,sort,0) {
                    path.ordered = true;
                    path.backward = back;
                    if back { path.spans.reverse(); }
                }
                Rival { path,weight,eq: true }
            });
            for r in std::iter::once(Rival { path,weight,eq }).chain(also) {
                if !r.path.ordered { rivals.push(r); continue; }
                if (true, r.weight) > (best.ordered, most) {
                    most = r.weight;
                    best = r.path;
                    best_eq = r.eq;
                }
            }
        }
        if let Some(narrow) = Rival::first(engine,table,rivals) {
            if !best.ordered || narrow.path.fewer(engine,table,&best) {
                best = narrow.path;
                best_eq = narrow.eq;
            }
        }
        // Like PostgreSQL, an access method index serving a term beats a
        // btree path that only bounds a range and provides no order. One that
        // provides it gives way to few rows.
        if best.ordered || !best_eq {
            // BRIN, as PostgreSQL plans it, gives way to any btree path.
            if let Some((index,probe,used)) = methods::probe(engine,table,written,tests).filter(|p| best.index.is_none() || !methods::brin(p.0)) {
                let path = Path { index: Some(index), used, probe: Some(probe), ..Path::default() };
                if !best.ordered || best.counted(engine,SHORT_READ).is_none() && path.fewer(engine,table,&best) { return path; }
            }
        }
        best
    }

    /// The keys of `index` that `(a = 1 AND b = 2) OR (a = 3 AND b = 4)`, or
    /// a list of such rows, asks for, with the terms that say so. Only if they
    /// are longer than `depth` columns, what the terms say one by one.
    fn rows_of_keys(engine: &Execution, index: &Index, tests: &[&Bound], depth: usize) -> Option<(Vec<usize>,Vec<Row>)> {
        let equal = |terms: &[&Bound], i: usize, ty: Type| terms.iter().enumerate().find_map(|(n,b)| match comparison(engine,b,index,i,ty) {
            Some((CmpOp::Eq,v)) => Some((n,v)),
            _ => None,
        });
        let mut best: Option<(Vec<usize>,Vec<Row>)> = None;
        for (n,b) in tests.iter().enumerate() {
            let arms = alternatives(b);
            if arms.is_empty() { continue; }
            let mut used = vec![n];
            let mut common = Vec::new();
            for (i,c) in index.spec.columns.iter().enumerate() {
                let found = equal(tests,i,c.ty);
                if let Some((n,_)) = &found { if !used.contains(n) { used.push(*n); } }
                common.push(found.map(|f| f.1));
            }
            let mut length = index.spec.columns.len();
            let mut keys = Vec::with_capacity(arms.len());
            for arm in arms {
                let own = terms(Some(arm));
                let mut key = Vec::new();
                for (i,c) in index.spec.columns.iter().enumerate().take(length) {
                    let Some(v) = common.get(i).cloned().flatten().or_else(|| equal(&own,i,c.ty).map(|f| f.1)) else { break; };
                    key.push(v);
                }
                length = length.min(key.len());
                if length <= depth { break; }
                keys.push(key);
            }
            if length <= depth || best.as_ref().map_or(false,|(_,k)| k.first().map_or(0,Vec::len) >= length) { continue; }
            // One key stands for all that begin with it, so that no row comes twice.
            let columns = index.spec.columns.get(..length)?;
            let mut sorted = BTreeMap::new();
            for mut key in keys {
                key.truncate(length);
                sorted.insert(btree::encode(columns,&key).ok()?,key);
            }
            best = Some((used,sorted.into_values().collect()));
        }
        best
    }

    /// Whether to read these rows and sort them rather than to follow
    /// `ordered`, whose order lets a LIMIT stop early. If `m` of `n` rows
    /// match, the first match is about `n / m` rows away, or at the far end if
    /// chance has it. So few matches are better read all.
    fn fewer(&self, engine: &Execution, table: &Table, ordered: &Path) -> bool {
        let Ok(tx) = engine.engine.tx() else { return false; };
        // What a serializable transaction only counts would count as read.
        if tx.ssi_session().is_some() { return false; }
        let most = join::samples::size(engine.engine,table).ok().flatten().map_or(0,|n| n.saturating_mul(SOONER).isqrt()).max(SHORT_READ);
        // A search fetches and tests each of them again, and sorts the rest.
        let most = if self.probe.is_some() { most / SEARCHED } else { most };
        let Some(rows) = self.entries(&tx,most) else { return false; };
        ordered.entries(&tx,rows).is_none()
    }

    /// How many rows it probably reads of a table of `rows`, if an index
    /// says that they are few: it counts a small part of the table at most.
    pub fn few_of(&self, engine: &Execution, rows: usize) -> Option<usize> {
        self.counted(engine,rows.saturating_mul(SOONER).isqrt().max(SHORT_READ))
    }

    /// The same if they are `most` at most.
    pub fn counted(&self, engine: &Execution, most: usize) -> Option<usize> {
        if self.nothing { return Some(0); }
        if let Some(at) = &self.at { return Some(at.len()); }
        if !self.parts.is_empty() || self.used.is_empty() { return None; }
        let tx = engine.engine.tx().ok()?;
        // What a serializable transaction only counts would count as read.
        if tx.ssi_session().is_some() { return None; }
        self.entries(&tx,most)
    }

    /// Whether its index has more than `most` rows with the values that its
    /// one range begins with, whatever the ends of that are.
    pub fn crowded(&self, engine: &Engine, most: usize) -> Result<bool, SqlError> {
        let (Some(index),[(lo,hi)]) = (self.index,self.spans.as_slice()) else { return Ok(false); };
        let key: Row = lo.key.iter().zip(&hi.key).take_while(|(a,b)| a == b).map(|(a,_)| a.clone()).collect();
        let key = Endpoint { key, inclusive: true };
        let mut found = 0usize;
        let tx = engine.tx()?;
        // What a serializable transaction only counts would count as read.
        if tx.ssi_session().is_some() { return Ok(true); }
        tx.range(index.oid,key.edge(),key.edge(),Direction::Forward,|_,_| {
            found = found.saturating_add(1);
            Ok(found <= most)
        })?;
        Ok(found > most)
    }

    /// Whether an index other than a btree finds the rows for which `term` is
    /// true, and these are few.
    pub fn searches(engine: &Execution, table: &Table, term: &Bound) -> Result<bool, SqlError> {
        if table.part.key.is_some() || table.part.heirs { return Ok(false); }
        let Some((index,probe,used)) = methods::probe(engine,table,&[term],&[term]).filter(|p| !methods::brin(p.0)) else { return Ok(false); };
        let path = Path { index: Some(index), used, probe: Some(probe), ..Path::default() };
        let rows = join::samples::size(engine.engine,table)?.unwrap_or(0);
        Ok(path.few_of(engine,rows).is_some())
    }

    /// How many entries of the index it reads, if they are `most` at most.
    fn entries(&self, tx: &Txn, most: usize) -> Option<usize> {
        let index = self.index?;
        if let Some(probe) = &self.probe { return probe.entries(tx,index.oid,most); }
        let mut count = 0usize;
        for (lo, hi) in &self.spans {
            tx.range(index.oid, lo.edge(), hi.edge(), Direction::Forward, |_, _| {
                count = count.saturating_add(1);
                Ok(count <= most)
            }).ok()?;
            if count > most { return None; }
        }
        Some(count)
    }

    /// `visit` also gets the table that the row is stored in. `calls` says
    /// that it may write through the transaction.
    pub fn scan<F>(&self, engine: &Engine, table: &Table, calls: bool, mut visit: F) -> Result<(), SqlError>
    where F: FnMut(&Table, Tid, Row) -> Result<bool, SqlError> {
        self.sifted(engine, table, calls, None, |t, tid, row| visit(t, tid, std::mem::take(row)))
    }

    /// Whether it reads all of one stored table, or rows of it whose places
    /// it knows, and gives them as they are: several threads can read a part each.
    pub fn whole(&self) -> bool {
        (self.index.is_none() || self.known.is_some()) && self.at.is_none() && self.parts.is_empty() && !self.nothing && self.lens.is_none()
    }

    /// Whether `whole` can be true, now or after `settle`: not if it looks up
    /// one key.
    pub fn spacious(&self) -> bool { self.index.is_none() || self.gathers() }

    /// Read only the rows at these places, which it has found already.
    pub fn found(&mut self, tids: Vec<Tid>) {
        self.at = Some(tids);
        self.sure = true;
    }

    /// The same instead of all that it was to read.
    pub fn replace(&mut self, tids: Vec<Tid>) {
        *self = Path { wanted: std::mem::take(&mut self.wanted), ..Path::default() };
        self.found(tids);
    }

    /// The index that it uses, and how many rows it reads if it knows that.
    pub fn reads(&self) -> (Option<u32>,Option<usize>) { (self.index.map(|i| i.oid),self.known.as_ref().map(Vec::len)) }

    /// Read these columns only. False if this one can't say so for the
    /// tables that it reads.
    pub fn only(&mut self, read: Vec<bool>) -> bool {
        let can = self.parts.is_empty() && self.lens.is_none() && self.wanted.is_empty();
        if can { self.wanted = read; }
        can
    }

    /// The columns of a row that are wanted, for the store. Empty for all.
    pub fn named(&self, table: &Table) -> &[bool] { named(table,&self.wanted) }

    /// Makes up its mind about a long range of an index, for a query that
    /// needs all the rows whatever their order and tests the whole condition
    /// itself. Reading a good part of a table by an index takes longer than
    /// reading it all. For less, `whole` is true afterwards.
    pub fn settle(&mut self, engine: &Execution, table: &Table) -> Result<(), SqlError> {
        if self.ordered || self.probe.is_some() || self.lens.is_some() || !self.parts.is_empty() { return Ok(()); }
        let Some(index) = self.index else { return Ok(()); };
        let tx = engine.engine.tx()?;
        let rows = tx.about(table.oid).unwrap_or(0);
        // The rows that a serializable transaction reads this way count one by one.
        if rows < query::parallel::LARGE || tx.ssi_session().is_some() { return Ok(()); }
        if !self.gathers() {
            // One value of a column can be that of half the table, as the
            // largest customer's number is.
            let Some((key,_)) = self.spans.first() else { return Ok(()); };
            let known = index.extra.predicate.is_some() || index.spec.unique && key.key.len() >= index.keys.len();
            if !known && self.entries(&tx,COMMON).is_none() && join::samples::common(engine.engine,table,index,&key.key)? {
                self.index = None;
                self.spans.clear();
                self.used.clear();
                self.many = true;
            }
            return Ok(());
        }
        let mut tids = self.places(engine.engine, &tx, index, rows / 4)?;
        if tids.len() > rows / 4 {
            self.index = None;
            self.spans.clear();
            self.used.clear();
            self.many = true;
        } else if tids.len() > SHORT_READ {
            engine.hold(tids.len().saturating_mul(std::mem::size_of::<Tid>()))?;
            self.known = Some(tids);
        } else {
            tids.sort();
            self.few = Some(tids);
        }
        Ok(())
    }

    /// Whether it follows an index in the order that was asked for.
    pub fn follows(&self) -> bool { self.ordered && self.index.is_some() && self.probe.is_none() && self.parts.is_empty() && self.at.is_none() && !self.nothing }

    /// Where the first rows are in its order: one more than `most`, if there
    /// are more.
    pub fn leading(&self, engine: &Engine, most: usize) -> Result<Vec<Tid>, SqlError> {
        let mut tids = Vec::new();
        let Some(index) = self.index else { return Ok(tids); };
        let tx = engine.tx()?;
        let direction = if self.backward { Direction::Backward } else { Direction::Forward };
        for (lo, hi) in &self.spans {
            tx.range(index.oid, lo.edge(), hi.edge(), direction, |_, tid| {
                tids.push(tid);
                Ok(tids.len() <= most)
            })?;
            if tids.len() > most { break; }
        }
        Ok(tids)
    }

    /// Counts a scan of its index that found `rows`, for `pg_stat_*_tables`.
    pub fn count(&self, engine: &Engine, table: &Table, rows: usize) {
        let index = self.index.map(|i| i.oid);
        let rows = i64::try_from(rows).unwrap_or(i64::MAX);
        engine.counters.scan(table.oid, index, crate::settings::micros().unwrap_or(0));
        engine.counters.tuples(table.oid, index, rows, rows);
    }

    /// Where the rows of the spans of `index` are, in that order. It stops
    /// when there are more than `most`.
    fn places(&self, engine: &Engine, tx: &Txn, index: &Index, most: usize) -> Result<Vec<Tid>, SqlError> {
        let mut tids = Vec::new();
        let mut single = self.spans.len() > 1;
        for span in &self.spans { single = single && Self::alone(tx, index, span); }
        for spans in self.spans.chunks(TOGETHER) {
            engine.check_cancel()?;
            if tids.len() > most { break; }
            if single {
                let keys: Vec<&[Value]> = spans.iter().map(|(lo,_)| lo.key.as_slice()).collect();
                if let Some(found) = tx.by_keys(index.oid, &keys)? {
                    tids.extend(found.into_iter().flatten());
                    continue;
                }
            }
            for (lo, hi) in spans {
                tx.range(index.oid, lo.edge(), hi.edge(), Direction::Forward, |_, tid| {
                    tids.push(tid);
                    Ok(tids.len() <= most)
                })?;
                if tids.len() > most { break; }
            }
        }
        Ok(tids)
    }

    /// `scan` where `visit` has no use for the rows that don't pass `sieve`.
    /// It may get them all the same. The next row goes where the last one was,
    /// so it takes out what it wants to hold on to.
    pub fn sifted<F>(&self, engine: &Engine, table: &Table, calls: bool, sieve: Option<&Sieve>, mut visit: F) -> Result<(), SqlError>
    where F: FnMut(&Table, Tid, &mut Row) -> Result<bool, SqlError> {
        if self.nothing { return Ok(()); }
        let sieve = sieve.filter(|s| !calls && self.parts.is_empty() && self.index.is_none() && self.at.is_none() && !named(table,&s.reads).is_empty()
            && (s.kept.is_some() || s.reads != self.wanted));
        let own = [(table,self)];
        let parts: Vec<(&Table,&Path)> = if self.parts.is_empty() { own.to_vec() } else { self.parts.iter().map(|(t,p)| (*t,p)).collect() };
        // An invoked function can write through this transaction. Release
        // all scan borrows and freeze the input before calling it.
        if calls {
            let mut rows = Vec::new();
            for (t,path) in parts {
                path.read(engine, t, None, |tid, row| {
                    engine.check_cancel()?;
                    rows.push((t, tid, inherit::through(&path.lens,std::mem::take(row))));
                    Ok(true)
                })?;
            }
            for (t, tid, mut row) in rows { if !visit(t, tid, &mut row)? { break; } }
            return Ok(());
        }
        for (t,path) in parts {
            let mut more = true;
            path.read(engine, t, sieve, |tid, row| {
                if path.lens.is_some() { *row = inherit::through(&path.lens,std::mem::take(row)); }
                more = visit(t, tid, row)?;
                Ok(more)
            })?;
            if !more { break; }
        }
        Ok(())
    }

    /// Counts one scan and the rows it returned for `pg_stat_*_tables`.
    fn read<F>(&self, engine: &Engine, table: &Table, sieve: Option<&Sieve>, mut visit: F) -> Result<(), SqlError>
    where F: FnMut(Tid, &mut Row) -> Result<bool, SqlError> {
        // PostgreSQL doesn't count these.
        if let Some(at) = &self.at { return self.read_at(engine, table, at, visit); }
        let index = self.index.map(|i| i.oid);
        engine.counters.scan(table.oid, index, crate::settings::micros().unwrap_or(0));
        let mut seen: i64 = 0;
        let mut dropped: i64 = 0;
        let result = self.read_rows(engine, table, sieve, &mut dropped, |tid, row| {
            seen = seen.saturating_add(1);
            visit(tid, row)
        });
        let seen = seen.saturating_add(dropped);
        // PostgreSQL reads an unordered range through a bitmap, which counts
        // fetched heap tuples on the table but not on the index. A hash, GIN
        // or GiST probe is always a bitmap scan: the index reads one entry
        // per distinct heap tuple it hands back, and fetches none itself.
        let bitmap = self.probe.is_some() || self.index.is_some() && !self.ordered
            && self.spans.iter().any(|(lo, hi)| !(lo.inclusive && hi.inclusive && lo.key == hi.key));
        engine.counters.tuples(table.oid, index, seen, if bitmap { 0 } else { seen });
        result
    }

    /// The rows that are at one of these places.
    fn read_at<F>(&self, engine: &Engine, table: &Table, at: &[Tid], mut visit: F) -> Result<(), SqlError>
    where F: FnMut(Tid, &mut Row) -> Result<bool, SqlError> {
        let wanted = named(table, &self.wanted);
        let configurations = configured(table);
        let tx = engine.tx()?;
        let mut getter = tx.getter(table.oid)?;
        let mut row = Vec::new();
        for &tid in at.get(tx.share(at.len())).unwrap_or_default() {
            engine.check_cancel()?;
            if !getter.read(tid, wanted, &mut row)? {
                if !self.sure { tx.vacant(table.oid)?; }
                continue;
            }
            table.complete(&mut row);
            engine.name_configurations(&configurations, &mut row);
            if !visit(tid, &mut row)? { break; }
        }
        Ok(())
    }

    /// The rows of a short read whose order nobody asked for, in the order
    /// they are stored. PostgreSQL gives them like that too, from a table or
    /// bitmap scan, and programs come to rely on it. A longer read stays in
    /// index order, so that a LIMIT can still stop it early.
    fn stored_order(&self, engine: &Engine, tx: &Txn, index: &Index) -> Result<Option<Vec<Tid>>, SqlError> {
        if self.few.is_some() { return Ok(self.few.clone()); }
        if self.ordered || !self.gathers() { return Ok(None); }
        let mut tids = self.places(engine, tx, index, SHORT_READ)?;
        if tids.len() > SHORT_READ { return Ok(None); }
        tids.sort();
        Ok(Some(tids))
    }

    /// Whether the index read covers more than one key.
    fn gathers(&self) -> bool {
        self.spans.len() > 1
            || self.spans.iter().any(|(lo, hi)| !(lo.inclusive && hi.inclusive && lo.key == hi.key))
    }

    /// `dropped` counts the rows that only the sieve saw.
    fn read_rows<F>(&self, engine: &Engine, table: &Table, sieve: Option<&Sieve>, dropped: &mut i64, mut visit: F) -> Result<(), SqlError>
    where F: FnMut(Tid, &mut Row) -> Result<bool, SqlError> {
        let configurations = configured(table);
        let complete = |row: &mut Row| {
            table.complete(row);
            engine.name_configurations(&configurations, row);
        };
        let mut visit = |tid: Tid, row: &mut Row| {
            complete(row);
            visit(tid, row)
        };
        let wanted = named(table, &self.wanted);
        let tx = engine.tx()?;
        let index = match self.index {
            None => return match sieve {
                None => tx.visit_wanted(table.oid, wanted, &mut visit),
                Some(sieve) => {
                    let mut passes = |row: &mut Row| {
                        engine.check_cancel()?;
                        complete(row);
                        let passes = (sieve.passes)(row)?;
                        if !passes { *dropped = dropped.saturating_add(1); }
                        Ok(passes)
                    };
                    let reads = named(table, &sieve.reads);
                    if let Some((columns, kept)) = sieve.kept {
                        let (mut others, mut tested, mut passed) = (0i64, 0usize, 0usize);
                        let mut row = Vec::new();
                        let found = tx.batches(table.oid, columns, |batch| {
                            engine.check_cancel()?;
                            let (keep, sure) = kept(batch)?;
                            for (n, keep) in keep.into_iter().enumerate() {
                                if !keep { others = others.saturating_add(1); continue; }
                                // Where most rows pass, reading them twice is the slower way.
                                if !sure && passed <= tested / 4 {
                                    tested = tested.saturating_add(1);
                                    batch.row(n, reads, &mut row)?;
                                    if !passes(&mut row)? { continue; }
                                    passed = passed.saturating_add(1);
                                }
                                let tid = batch.row(n, wanted, &mut row)?;
                                if !visit(tid, &mut row)? { return Ok(false); }
                            }
                            Ok(true)
                        })?;
                        if found {
                            *dropped = dropped.saturating_add(others);
                            return Ok(());
                        }
                    }
                    tx.sift(table.oid, reads, wanted, &mut passes, &mut visit)
                }
            },
            Some(index) => index,
        };
        if self.probe.is_some() { tx.read_relation(table.oid)?; }
        let mut getter = tx.getter(table.oid)?;
        let mut row = Vec::new();
        let mut visit = |getter: &mut store::Getter<'_>, tid: Tid| {
            if !getter.read(tid, wanted, &mut row)? { return Err(dangling()); }
            visit(tid, &mut row)
        };
        if let Some(tids) = &self.known {
            read_all(engine, &mut getter, tids.get(tx.share(tids.len())).unwrap_or_default(), &mut visit)?;
            return Ok(());
        }
        if let Some(probe) = &self.probe {
            for tid in probe.tids(engine,&tx,index.oid)? { if !visit(&mut getter, tid)? { break; } }
            return Ok(());
        }
        let direction = if self.backward { Direction::Backward } else { Direction::Forward };
        if let Some(tids) = self.stored_order(engine, &tx, index)? { return read_all(engine, &mut getter, &tids, &mut visit); }
        for span in &self.spans {
            engine.check_cancel()?;
            let (lo, hi) = span;
            let alone = Self::alone(&tx, index, span);
            let mut more = true;
            tx.range(index.oid, lo.edge(), hi.edge(), direction, |_, tid| {
                more = visit(&mut getter, tid)?;
                Ok(more && !alone)
            })?;
            if !more { break; }
        }
        Ok(())
    }
}

/// Give `visit` the rows at `tids`, one after the other, until it has enough.
fn read_all(engine: &Engine, getter: &mut store::Getter<'_>, tids: &[Tid], visit: &mut dyn FnMut(&mut store::Getter<'_>, Tid) -> Result<bool, SqlError>) -> Result<(), SqlError> {
    for tids in tids.chunks(TOGETHER) {
        engine.check_cancel()?;
        ahead(getter,tids)?;
        for &tid in tids {
            engine.check_cancel()?;
            if !visit(getter, tid)? { return Ok(()); }
        }
    }
    Ok(())
}

/// Look for the rows that `getter` reads next together, if that pays.
pub(super) fn ahead(getter: &mut store::Getter<'_>, tids: &[Tid]) -> Result<(), SqlError> {
    // Rows of the same page follow each other in memory as it is.
    let apart = tids.windows(2).filter(|w| matches!(w,[a,b] if a.0 != b.0)).count();
    if apart > tids.len() / 2 { getter.expect(tids)?; }
    Ok(())
}

/// The columns whose values name a text search configuration.
fn configured(table: &Table) -> Vec<usize> {
    table.columns.iter().enumerate()
        .filter(|(_, c)| c.ty.element().unwrap_or(c.ty) == types::Type::Regconfig).map(|(n, _)| n).collect()
}

/// Whether `b` is the `ctid` of a row of `table`, in a query whose own columns
/// are those before `width`.
pub(super) fn address(table: &Table, width: usize, b: &Bound) -> bool {
    b.ty == Type::Tid && b.kind.column_slot().is_some_and(|n| n == table.columns.len() && n < width)
}

/// The term that says where the rows are, and the places in their order.
fn addressed(engine: &Execution, table: &Table, width: usize, tests: &[&Bound]) -> Option<(usize, Vec<Tid>)> {
    for (n, b) in tests.iter().enumerate() {
        let list;
        let any: &[Bound] = match &b.kind {
            Kind::Cmp(CmpOp::Eq, x, y) if address(table,width,x) || address(table,width,y) => std::slice::from_ref(*b),
            Kind::InList { tests, negated: false, .. } => {
                let operand = match crate::in_list::array(tests) {
                    Some((x,_)) => Some(x),
                    None => tests.first().and_then(|t| if let Kind::Cmp(_,x,_) = &t.kind { Some(&**x) } else { None }),
                };
                if !operand.is_some_and(|x| address(table,width,x)) { continue; }
                match crate::in_list::tests(engine,tests) { Some(found) => { list = found; &list } None => continue }
            }
            _ => continue,
        };
        let mut places = BTreeSet::new();
        let mut all = true;
        for t in any {
            let value = match &t.kind {
                Kind::Cmp(CmpOp::Eq, x, y) if address(table,width,x) => literal(engine,y,Type::Tid),
                Kind::Cmp(CmpOp::Eq, x, y) if address(table,width,y) => literal(engine,x,Type::Tid),
                _ => None,
            };
            match value {
                Some(Value::Tid(block,line)) => { places.insert(system_columns::row_at(block,line)); }
                // It equals nothing.
                Some(Value::Null) => {}
                _ => { all = false; break; }
            }
        }
        if all { return Some((n, places.into_iter().collect())); }
    }
    None
}

pub fn fetch(tx: &Txn, table: &Table, tid: Tid) -> Result<Row, SqlError> {
    tx.get_wanted(table.oid, tid, &[])?.map(|row| table.completed(row)).ok_or_else(dangling)
}

/// `fetch` for many rows of the table where only some columns matter: `wanted`
/// is empty or says it of each, and may go on for others that follow them.
pub fn fetch_with(getter: &mut store::Getter, table: &Table, tid: Tid, wanted: &[bool]) -> Result<Row, SqlError> {
    let mut row = Vec::new();
    if !getter.read(tid, named(table, wanted), &mut row)? { return Err(dangling()); }
    Ok(table.completed(row))
}

fn dangling() -> SqlError { SqlError::new("XX001", "dangling index entry".to_string()) }
