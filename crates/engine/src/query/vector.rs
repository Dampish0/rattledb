//! Groups and aggregates of one table from arrays of its columns (see the
//! crate `columns`), where the query is plain enough: conditions that arrays
//! can tell (see [`by_column`]), groups by columns, and counts, sums,
//! averages and extremes of columns or of sums and products of them.
//!
//! The table can also be the side of a join that asks for the rows of the
//! other one, see [`Mates`]. The columns of both are then there as arrays.
//!
//! Whatever some rows have that no array holds, a number that is too long
//! for one, say, sends just these rows through the [`Sink`] one by one. What
//! the arrays came to until then goes there first, so that groups come in
//! the order of their first rows and floating-point numbers are added in
//! the order of the rows.
use super::*;
use super::mates::{Kinds, Mates};
use super::sink::{weight, Group, Shape, Sink};
use bind::AggFunc;
use by_column::{Arrays, Input, Learned, Loaded, Test};
use by_column::Names;
use columns::{Column, Data, Seed, Slots};
use eval::totals::{plain, plus, Total};
use std::collections::BTreeSet;

/// More columns to group by don't come this way.
const KEYS: usize = 16;

/// Numbers from `-BEFORE` to `DENSE - BEFORE` find their group without a hash.
const DENSE: usize = 1 << 16;
const BEFORE: i64 = 1024;

/// How deeply an expression may nest.
const DEEP: usize = 8;

/// So many failures are no reason to stop trying.
const MISSES: usize = 8;

/// What is done with an argument's values.
#[derive(Clone,Copy,PartialEq)]
enum Work { Rows, Count, Sum, Float, Moments, Least, Most, Values }

/// An aggregate, or what one branch of its `CASE` adds to it.
struct Aggregate<'s> {
    /// Which one of the query's it is.
    of: usize,
    work: Work,
    input: Option<Input<'s>>,
    /// The type of the argument.
    ty: Type,
}

/// A query that reads one table by columns.
pub(super) struct Vector<'s> {
    plan: &'s Plan,
    table: &'s Table,
    outer: &'s [Value],
    /// The columns of a row that later steps read.
    wanted: &'s [bool],
    tests: Vec<Test<'s>>,
    /// What to group by.
    keys: Vec<Input<'s>>,
    aggregates: Vec<Aggregate<'s>>,
    arrays: Arrays,
    /// What each row is joined to.
    mates: Option<Mates<'s>>,
}

/// The totals of all groups for one aggregate. The first is that of the rows
/// that don't count, the others follow in the order of the groups.
///
/// Decimal numbers can show different numbers of places. The last part of
/// `Sum` and `Whole` then has how many each total shows.
enum Totals {
    Count(Vec<i64>),
    Sum(Vec<(i128,i64)>,Vec<u8>),
    Float(Vec<(f64,i64)>),
    Moments(Vec<crate::stats::Moments>),
    Whole(Vec<Option<i64>>,Vec<u8>),
    Real(Vec<Option<f64>>),
    Word(Vec<Option<Vec<u8>>>),
    /// All values of each group, for a percentile.
    Reals(Vec<Vec<f64>>),
    Wholes(Vec<Vec<i64>>),
}

impl Totals {
    fn of(a: &Aggregate) -> Totals {
        match a.work {
            Work::Rows | Work::Count => Totals::Count(vec![0]),
            Work::Sum => Totals::Sum(vec![(0,0)],Vec::new()),
            Work::Values => if a.ty == Type::Float8 { Totals::Reals(vec![Vec::new()]) } else { Totals::Wholes(vec![Vec::new()]) },
            Work::Float => Totals::Float(vec![(0.0,0)]),
            Work::Moments => Totals::Moments(vec![Default::default()]),
            Work::Least | Work::Most => match a.ty {
                Type::Float8 => Totals::Real(vec![None]),
                Type::Text | Type::Varchar => Totals::Word(vec![None]),
                _ => Totals::Whole(vec![None],Vec::new()),
            },
        }
    }

    fn grow(&mut self) {
        match self {
            Totals::Count(v) => v.push(0),
            Totals::Sum(v,shown) => {
                v.push((0,0));
                if !shown.is_empty() { shown.push(0); }
            }
            Totals::Float(v) => v.push((0.0,0)),
            Totals::Moments(v) => v.push(Default::default()),
            Totals::Whole(v,shown) => {
                v.push(None);
                if !shown.is_empty() { shown.push(0); }
            }
            Totals::Real(v) => v.push(None),
            Totals::Word(v) => v.push(None),
            Totals::Reals(v) => v.push(Vec::new()),
            Totals::Wholes(v) => v.push(Vec::new()),
        }
    }

    /// Whether it can add the values of this column.
    fn takes(&self, c: &Column) -> bool {
        if c.ty == Type::Unknown { return true; }
        match self {
            Totals::Count(_) => true,
            Totals::Sum(..) | Totals::Whole(..) => c.units().is_some(),
            Totals::Wholes(_) => c.scale == 0 && c.whole().is_some(),
            Totals::Float(_) | Totals::Real(_) | Totals::Moments(_) | Totals::Reals(_) => matches!(c.data,Data::Float(_)),
            Totals::Word(_) => matches!(c.data,Data::Words(_)),
        }
    }

    /// Adds the values of rows whose groups `ids` says.
    fn add(&mut self, c: &Column, ids: &[u32], most: bool) -> Result<(),SqlError> {
        // Nothing but NULLs.
        if c.ty == Type::Unknown { return Ok(()); }
        let gaps = c.has_gaps();
        self.loosen(c);
        match (self,&c.data) {
            (Totals::Count(totals),_) => {
                for (n,g) in ids.iter().enumerate() {
                    if gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { *t = t.wrapping_add(1); }
                }
            }
            (Totals::Sum(totals,shown),Data::Whole(v) | Data::Loose(v,_)) => {
                if !shown.is_empty() {
                    for (n,g) in ids.iter().enumerate() {
                        if *g == 0 || !c.there(n) { continue; }
                        if let Some(s) = shown.get_mut(*g as usize) { *s = (*s).max(c.places(n) as u8); }
                    }
                }
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if gaps && !c.there(n) { continue; }
                    // Not even all rows there can be make an i128 overflow.
                    if let Some(t) = totals.get_mut(*g as usize) { *t = (t.0.wrapping_add(i128::from(*x)),t.1.wrapping_add(1)); }
                }
            }
            (Totals::Float(totals),Data::Float(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) {
                        *t = (if t.1 == 0 { *x } else { plus(t.0,*x)? },t.1.wrapping_add(1));
                    }
                }
            }
            (Totals::Moments(totals),Data::Float(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { t.add_two(*x,*x)?; }
                }
            }
            (Totals::Whole(totals,shown),Data::Whole(v) | Data::Loose(v,_)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) {
                        let better = match t { None => true, Some(old) => if most { *x > *old } else { *x < *old } };
                        if better {
                            *t = Some(*x);
                            if let Some(s) = shown.get_mut(*g as usize) { *s = c.places(n) as u8; }
                        }
                    }
                }
            }
            (Totals::Real(totals),Data::Float(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) {
                        let better = match t { None => true, Some(old) => if most { above(*x,*old) } else { above(*old,*x) } };
                        if better { *t = Some(*x); }
                    }
                }
            }
            (Totals::Word(totals),Data::Words(words)) => {
                for (n,(g,place)) in ids.iter().zip(words.places()).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    let x = words.word(*place as usize);
                    if let Some(t) = totals.get_mut(*g as usize) {
                        match t {
                            Some(old) if if most { x > old.as_slice() } else { x < old.as_slice() } => {
                                old.clear();
                                old.extend_from_slice(x);
                            }
                            Some(_) => {}
                            None => *t = Some(x.to_vec()),
                        }
                    }
                }
            }
            (Totals::Reals(totals),Data::Float(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { t.push(*x); }
                }
            }
            (Totals::Wholes(totals),Data::Whole(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { t.push(*x); }
                }
            }
            _ => return Err(scalar::bad()),
        }
        Ok(())
    }

    /// Begins to note the places that numbers show, if those of `c` differ.
    /// All before them had the column's scale.
    fn loosen(&mut self, c: &Column) {
        if !matches!(c.data,Data::Loose(..)) { return; }
        let (count,shown) = match self { Totals::Sum(v,shown) => (v.len(),shown), Totals::Whole(v,shown) => (v.len(),shown), _ => return };
        if shown.is_empty() { shown.resize(count,0); }
    }

    /// `add` where all rows in `keep` are of one group. False if it's no faster.
    fn sweep(&mut self, c: &Column, keep: &[bool], most: bool) -> bool {
        self.loosen(c);
        match (self,&c.data) {
            (Totals::Count(v),_) => { if let Some(t) = v.get_mut(1) { *t = t.wrapping_add(c.count(keep)); } }
            (Totals::Sum(v,shown),Data::Whole(_) | Data::Loose(..)) => {
                if let Some(s) = shown.get_mut(1) { *s = (*s).max(if c.count(keep) == 0 { 0 } else { c.most(keep) as u8 }); }
                if let Some(t) = v.get_mut(1) { *t = (t.0.wrapping_add(c.sum(keep)),t.1.wrapping_add(c.count(keep))); }
            }
            (Totals::Whole(v,shown),Data::Whole(_)) if shown.is_empty() => {
                let (Some(t),Some((low,high))) = (v.get_mut(1),c.extremes(keep)) else { return true; };
                let x = if most { high } else { low };
                *t = Some(match t { None => x, Some(old) => if most { x.max(*old) } else { x.min(*old) } });
            }
            _ => return false,
        }
        true
    }

    /// The total of group `g`, whose numbers have the scale `scale`.
    fn total(&mut self, g: usize, ty: Type, scale: u32) -> Result<Total,SqlError> {
        Ok(match self {
            Totals::Count(v) => Total::Count(v.get(g).copied().unwrap_or(0)),
            Totals::Sum(v,shown) => {
                let (sum,count) = v.get(g).copied().unwrap_or((0,0));
                Total::Sum(sum,scale,shown.get(g).map_or(scale,|s| u32::from(*s)),count)
            }
            Totals::Reals(v) => Total::Values(crate::stats::Values::Real(v.get_mut(g).map(std::mem::take).unwrap_or_default())),
            Totals::Wholes(v) => Total::Values(crate::stats::Values::Whole(v.get_mut(g).map(std::mem::take).unwrap_or_default())),
            Totals::Float(v) => { let (sum,count) = v.get(g).copied().unwrap_or((0.0,0)); Total::Float(sum,count) }
            Totals::Moments(v) => Total::Moments(v.get_mut(g).map(std::mem::take).unwrap_or_default()),
            Totals::Whole(v,shown) => Total::Best(match v.get(g).copied().flatten() {
                Some(n) if !shown.is_empty() => columns::shown(i128::from(n),scale,shown.get(g).map_or(scale,|s| u32::from(*s))).ok_or_else(scalar::bad)?,
                Some(n) => columns::value(ty,scale,n).ok_or_else(scalar::bad)?,
                None => Value::Null,
            }),
            Totals::Real(v) => Total::Best(v.get(g).copied().flatten().map_or(Value::Null,Value::Float8)),
            Totals::Word(v) => Total::Best(match v.get_mut(g).and_then(|w| w.take()) {
                Some(w) => Value::Text(String::from_utf8(w).map_err(|_| scalar::bad())?),
                None => Value::Null,
            }),
        })
    }
}

/// Whether `a` is greater than `b`; NaN is greater than all others.
fn above(a: f64, b: f64) -> bool { a > b || a.is_nan() && !b.is_nan() }

/// The groups so far.
struct Found {
    seed: Seed,
    slots: Slots,
    /// For each group which of its keys are NULL, as bits, and their numbers.
    keys: Vec<u64>,
    names: Vec<Names>,
    /// The groups of small numbers, where they are the only key. 0 for none.
    dense: Vec<u32>,
    /// The key of each group as the sink has it, and its first row.
    firsts: Vec<(Vec<u8>,Row)>,
    totals: Vec<Totals>,
    /// The scale that the numbers of each key and then of each aggregate have.
    scales: Vec<Option<u32>>,
}

/// What one reader has of the query.
struct Reader {
    found: Found,
    /// How many batches it tried, and for how many that was in vain.
    tried: usize,
    missed: usize,
    ids: Vec<u32>,
    key: Vec<u64>,
    row: Row,
    /// Which row each one of the batch is joined to, and what is known of these.
    joined: Vec<u32>,
    kinds: Kinds,
}

impl<'s> Vector<'s> {
    /// None if the query has something that arrays can't do.
    pub fn of(engine: &Execution, scan: &'s parallel::Scan) -> Option<Vector<'s>> {
        let plan = scan.plan;
        if !scan.path.whole() || scan.path.reads().0.is_some() || plan.width != scan.table.columns.len()
            || scan.test.is_some() != plan.filter.is_some() { return None; }
        Vector::over(engine,plan,scan.shape,scan.table,scan.path.named(scan.table),scan.outer,None)
    }

    /// The same for a join.
    pub fn met(engine: &Execution, plan: &'s Plan, shape: Shape, outer: &'s [Value], meeting: &'s join::Meeting<'s>) -> Result<Option<Vector<'s>>,SqlError> {
        if plan.width != meeting.table.columns.len().saturating_add(meeting.width()) || !by_column::worth(engine,meeting.table) { return Ok(None); }
        let Some(mates) = Mates::of(engine,meeting)? else { return Ok(None); };
        let made = Vector::over(engine,plan,shape,meeting.table,meeting.wanted,outer,Some(mates));
        let Some(mut made) = made else { return Ok(None); };
        // Now it is clear which columns of the other side matter.
        let there = match &mut made.mates { Some(m) => m.fill(engine)?, None => false };
        Ok(there.then_some(made))
    }

    fn over(engine: &Execution, plan: &'s Plan, shape: Shape, table: &'s Table, wanted: &'s [bool], outer: &'s [Value], mates: Option<Mates<'s>>) -> Option<Vector<'s>> {
        let (width,mut mates) = (plan.width,mates);
        let [set] = plan.sets.as_slice() else { return None; };
        if shape.enough != usize::MAX || !plan.group_srfs.is_empty() || engine.work_budget.is_some() || !engine.missing.is_empty()
            || set.len() > KEYS || !by_column::worth(engine,table) { return None; }
        let mut keys = Vec::new();
        for i in set {
            let b = plan.group.get(*i)?;
            if let Some(m) = &mut mates { if m.key(b,outer,width) { continue; } }
            if b.ty == Type::Float8 { return None; }
            keys.push(Input::of(engine,b,outer,width,DEEP)?);
        }
        // It sees only one row of the group.
        if set.len() != plan.group.len() { return None; }
        let mut aggregates = Vec::new();
        for (of,spec) in plan.aggregates.iter().enumerate() {
            if !plain(spec) { return None; }
            let ty = spec.arg.as_ref().map_or(Type::Unknown,|b| b.ty);
            let work = match spec.func {
                AggFunc::CountStar => Work::Rows,
                AggFunc::Count => Work::Count,
                AggFunc::Sum | AggFunc::Avg if by_column::number(ty) => Work::Sum,
                AggFunc::Sum | AggFunc::Avg if ty == Type::Float8 => Work::Float,
                AggFunc::FloatStats(op) if crate::stats::pair(op).is_none() => Work::Moments,
                AggFunc::Min if ty != Type::Bpchar => Work::Least,
                AggFunc::Max if ty != Type::Bpchar => Work::Most,
                AggFunc::Ordered(_) => Work::Values,
                AggFunc::BoolAnd if ty == Type::Bool => Work::Least,
                AggFunc::BoolOr if ty == Type::Bool => Work::Most,
                _ => return None,
            };
            let Some(b) = spec.arg.as_ref().filter(|_| work != Work::Rows) else {
                if work != Work::Rows { return None; }
                let input = match &spec.filter { Some(f) => Some(Input::Same(Type::Bool,0,1).filtered(engine,f,outer,width)?), None => None };
                aggregates.push(Aggregate { of,work,input,ty });
                continue;
            };
            // The branches of a CASE can have different scales. The sum has
            // the greatest of those that it has numbers of.
            let list = if work == Work::Sum && ty == Type::Numeric && spec.filter.is_none() { Input::apart(engine,b,outer,width,DEEP) } else { None };
            for input in match list.filter(|l| !l.is_empty()) { Some(list) => list, None => vec![Input::of(engine,b,outer,width,DEEP)?] } {
                let input = match &spec.filter { Some(f) => input.filtered(engine,f,outer,width)?, None => input };
                aggregates.push(Aggregate { of,work,input: Some(input),ty });
            }
        }
        let mut tests = Vec::new();
        let checks = mates.as_ref().map_or(&[][..],|m| m.checks());
        for t in access::terms(plan.filter.as_ref()).into_iter().chain(checks.iter().copied()) {
            if let Some(m) = &mut mates { if m.term(t,outer,width) { continue; } }
            tests.push(Test::of(engine,t,outer,width)?);
        }
        let mut slots = BTreeSet::new();
        for k in &keys { k.slots(&mut slots); }
        for t in &tests { t.slots(&mut slots); }
        for a in &aggregates { if let Some(input) = &a.input { input.slots(&mut slots); } }
        if let Some(m) = &mut mates {
            // Before a row's mate is known, only what its own columns tell can be tested.
            let (own,both) = tests.into_iter().partition(|t| m.apart(t));
            tests = own;
            m.later = both;
            slots.insert(m.asks());
            m.needs(&slots);
        }
        let arrays = Arrays::after(mates.as_ref().map_or(0,|m| m.start()),table,&slots);
        Some(Vector { plan,table,outer,wanted,tests,keys,aggregates,arrays,mates })
    }

    /// How many keys tell the groups apart. What is grouped by of the other
    /// side of a join is one.
    fn wide(&self) -> usize { self.keys.len().saturating_add(usize::from(self.mates.as_ref().map_or(false,Mates::groups))) }

    /// Reads the table, or the part of it that the engine has, into `sink`.
    /// False if it has to be read in another way; then nothing has happened.
    pub fn run(&self, engine: &Execution, sink: &mut Sink, over: &dyn Fn() -> bool) -> Result<bool,SqlError> {
        let db = engine.engine;
        let mut reader = Reader { found: self.fresh(),tried: 0,missed: 0,ids: Vec::new(),key: Vec::new(),row: Vec::new(),
            joined: Vec::new(),kinds: Kinds::default() };
        let learned = RefCell::default();
        let mut seen = 0i64;
        let read = db.tx()?.batches(self.table.oid,|batch| {
            db.check_cancel()?;
            if over() { return Ok(false); }
            let rows = self.batch(engine,batch,&learned,&mut reader,sink)?;
            seen = seen.saturating_add(i64::try_from(rows).unwrap_or(i64::MAX));
            Ok(true)
        });
        if !read? { return Ok(false); }
        db.counters.scan(self.table.oid,None,crate::settings::micros().unwrap_or(0));
        db.counters.tuples(self.table.oid,None,seen,0);
        self.flush(engine,&mut reader.found,sink)?;
        Ok(true)
    }

    fn fresh(&self) -> Found {
        let mut found = Found { seed: Seed::new(),slots: Slots::default(),keys: Vec::new(),names: Vec::new(),dense: Vec::new(),
            firsts: Vec::new(),totals: self.aggregates.iter().map(Totals::of).collect(),scales: Vec::new() };
        found.names.resize_with(self.wide(),Names::default);
        found.scales.resize(self.wide().saturating_add(self.aggregates.len()),None);
        // Without keys there is one group, whatever the rows are.
        if self.wide() == 0 {
            for t in &mut found.totals { t.grow(); }
            found.firsts.push((Vec::new(),Vec::new()));
        }
        found
    }

    /// Returns how many rows the batch has.
    fn batch(&self, engine: &Execution, batch: &mut store::Batch, learned: &RefCell<Learned>, reader: &mut Reader, sink: &mut Sink) -> Result<usize,SqlError> {
        let mut keep = Vec::new();
        if reader.missed < MISSES || reader.missed.saturating_mul(2) < reader.tried {
            reader.tried = reader.tried.saturating_add(1);
            let mut from = self.arrays.load(batch,learned)?;
            keep.resize(from.rows,true);
            let mut sure = by_column::every(&self.tests,engine,&from,&mut keep);
            if let (true,Some(m)) = (sure,&self.mates) { sure = m.meet(engine,self.plan.width,self.outer,&mut from,&mut keep,&mut reader.joined,&mut reader.kinds); }
            if !keep.iter().any(|k| *k) || sure && self.add(engine,batch,&from,&keep,reader,sink)? { return Ok(keep.len()); }
            reader.missed = reader.missed.saturating_add(1);
        } else {
            keep.resize(batch.count()?,true);
        }
        self.flush(engine,&mut reader.found,sink)?;
        for (n,keep) in keep.iter().enumerate() {
            if !*keep { continue; }
            batch.row(n,self.wanted,&mut reader.row)?;
            self.table.complete(&mut reader.row);
            if let Some(m) = &self.mates {
                let Some(mut row) = m.find(&reader.row).map(|mate| m.joined(&reader.row,mate,self.plan.width)) else { continue; };
                if m.passes(engine,&row)? { sink.take(engine,self.outer,&mut row)?; }
                continue;
            }
            sink.take(engine,self.outer,&mut reader.row)?;
        }
        Ok(keep.len())
    }

    /// Adds the rows in `keep` to their groups. False if it can't, and then
    /// nothing has happened to them.
    fn add(&self, engine: &Execution, batch: &mut store::Batch, from: &Loaded, keep: &[bool], reader: &mut Reader, sink: &mut Sink) -> Result<bool,SqlError> {
        let mut keys = Vec::with_capacity(self.keys.len());
        for k in &self.keys {
            match k.values(engine,from,keep) { Some(c) if !matches!(c.data,Data::Float(_)) => keys.push(c), _ => return Ok(false) }
        }
        if let Some(m) = self.mates.as_ref().filter(|m| m.groups()) {
            match reader.kinds.column(&reader.joined,keep) { Some(c) => keys.push(Arc::new(c)), None => return Ok(false) }
        }
        let mut inputs = Vec::with_capacity(self.aggregates.len());
        for (a,totals) in self.aggregates.iter().zip(&reader.found.totals) {
            let Some(input) = &a.input else { inputs.push(None); continue; };
            match input.values(engine,from,keep) { Some(c) if totals.takes(&c) => inputs.push(Some(c)), _ => return Ok(false) }
        }
        // The numbers so far may have another scale that these fit as well.
        for (c,had) in keys.iter_mut().map(Some).chain(inputs.iter_mut().map(|c| c.as_mut())).zip(&reader.found.scales) {
            let (Some(c),Some(had)) = (c,had) else { continue; };
            if c.scale == *had || c.ty != Type::Numeric { continue; }
            let made = c.at(*had).flatten();
            if let Some(made) = made { *c = Arc::new(made); }
        }
        // Counting doesn't care.
        let counts = self.aggregates.iter().map(|a| matches!(a.work,Work::Rows | Work::Count));
        let scales: Vec<Option<u32>> = keys.iter().map(Some).chain(inputs.iter().zip(counts).map(|(c,counts)| c.as_ref().filter(|_| !counts)))
            .map(|c| c.filter(|c| c.ty != Type::Unknown).map(|c| c.scale)).collect();
        if reader.found.scales.iter().zip(&scales).any(|(a,b)| a.is_some() && b.is_some() && a != b) {
            // Rare enough, one hopes, for not converting anything.
            self.flush(engine,&mut reader.found,sink)?;
            reader.missed = reader.missed.saturating_add(1);
        }
        for (a,b) in reader.found.scales.iter_mut().zip(scales) { if a.is_none() { *a = b; } }
        for (a,input) in self.aggregates.iter().zip(&inputs) {
            if let (Work::Values,Some(c)) = (a.work,input) {
                engine.hold(usize::try_from(c.count(keep)).unwrap_or(0).saturating_mul(std::mem::size_of::<f64>()))?;
            }
        }
        self.places(engine,batch,&keys,keep,reader)?;
        for ((a,input),totals) in self.aggregates.iter().zip(&inputs).zip(reader.found.totals.iter_mut()) {
            let most = a.work == Work::Most;
            match input {
                Some(c) => if !keys.is_empty() || !totals.sweep(c,keep,most) { totals.add(c,&reader.ids,most)?; },
                None => if let Totals::Count(totals) = totals {
                    for g in &reader.ids { if let Some(t) = totals.get_mut(*g as usize) { *t = t.wrapping_add(1); } }
                },
            }
        }
        Ok(true)
    }

    /// Finds the group of each row for `reader.ids`, 0 for those that aren't in `keep`.
    fn places(&self, engine: &Execution, batch: &mut store::Batch, keys: &[Arc<Column>], keep: &[bool], reader: &mut Reader) -> Result<(),SqlError> {
        reader.ids.clear();
        if keys.is_empty() {
            for k in keep { reader.ids.push(u32::from(*k)); }
            return Ok(());
        }
        // The number of each word among all that were seen, once it's needed.
        let mut names: Vec<Vec<u64>> = Vec::with_capacity(keys.len());
        for c in keys { names.push(match &c.data { Data::Words(w) => vec![u64::MAX; w.len()], _ => Vec::new() }); }
        for (n,k) in keep.iter().enumerate() {
            if !*k { reader.ids.push(0); continue; }
            reader.key.clear();
            reader.key.push(0);
            let mut nulls = 0u64;
            for (at,((c,names),all)) in keys.iter().zip(names.iter_mut()).zip(reader.found.names.iter_mut()).enumerate() {
                if !c.there(n) || c.ty == Type::Unknown { nulls |= 1u64 << at; reader.key.push(0); continue; }
                reader.key.push(match &c.data {
                    Data::Whole(v) | Data::Loose(v,_) => v.get(n).copied().unwrap_or(0) as u64,
                    Data::Words(words) => {
                        let place = words.places().get(n).copied().unwrap_or(0) as usize;
                        match names.get_mut(place) {
                            Some(name) => {
                                if *name == u64::MAX { *name = all.place(&reader.found.seed,words.word(place)) as u64; }
                                *name
                            }
                            None => return Err(scalar::bad()),
                        }
                    }
                    Data::Float(_) => return Err(scalar::bad()),
                });
            }
            if let Some(first) = reader.key.first_mut() { *first = nulls; }
            let dense = match reader.key.as_slice() {
                [0,x] => (*x as i64).checked_add(BEFORE).and_then(|x| usize::try_from(x).ok()).filter(|x| *x < DENSE),
                _ => None,
            };
            if let Some(g) = dense.and_then(|x| reader.found.dense.get(x)).copied().filter(|g| *g != 0) { reader.ids.push(g); continue; }
            let mut hash = reader.found.seed.start();
            for k in &reader.key { hash = reader.found.seed.add(hash,*k); }
            let g = match reader.found.held(hash,&reader.key) {
                Some(g) => g,
                None => self.group(engine,batch,n,hash,reader)?,
            };
            if let Some(x) = dense {
                if reader.found.dense.len() <= x { reader.found.dense.resize(x.saturating_add(1),0); }
                if let Some(slot) = reader.found.dense.get_mut(x) { *slot = g; }
            }
            reader.ids.push(g);
        }
        Ok(())
    }

    /// Adds the group of row `n`, whose key `reader` has.
    fn group(&self, engine: &Execution, batch: &mut store::Batch, n: usize, hash: u64, reader: &mut Reader) -> Result<u32,SqlError> {
        let mut row = Vec::new();
        batch.row(n,self.wanted,&mut row)?;
        self.table.complete(&mut row);
        if let Some(m) = &self.mates { row = m.joined(&row,reader.joined.get(n).copied().ok_or_else(scalar::bad)?,self.plan.width); }
        row.extend_from_slice(self.outer);
        let mut key = Vec::new();
        for i in self.plan.sets.first().into_iter().flatten() {
            let b = self.plan.group.get(*i).ok_or_else(scalar::bad)?;
            catalog::encode_key_part(&eval(engine,b,&row,&[])?,&mut key);
        }
        engine.hold(weight(&key,&row,self.aggregates.len()))?;
        let found = &mut reader.found;
        found.firsts.push((key,row));
        found.keys.extend_from_slice(&reader.key);
        for t in &mut found.totals { t.grow(); }
        u32::try_from(found.slots.add(hash).saturating_add(1)).map_err(|_| SqlError::new("54000","too many groups".to_string()))
    }

    /// Hands all groups over to `sink` and begins anew.
    fn flush(&self, engine: &Execution, found: &mut Found, sink: &mut Sink) -> Result<(),SqlError> {
        if found.scales.iter().all(|s| s.is_none()) && found.firsts.iter().all(|f| f.0.is_empty()) && self.idle(found) { return Ok(()); }
        let mut old = std::mem::replace(found,self.fresh());
        for (n,(key,row)) in std::mem::take(&mut old.firsts).into_iter().enumerate() {
            engine.engine.check_cancel()?;
            let mut states: Vec<AggState> = Vec::with_capacity(self.plan.aggregates.len());
            for (at,(a,totals)) in self.aggregates.iter().zip(old.totals.iter_mut()).enumerate() {
                let spec = self.plan.aggregates.get(a.of).ok_or_else(scalar::bad)?;
                let scale = old.scales.get(self.wide().saturating_add(at)).copied().flatten().unwrap_or(0);
                let state = AggState::of_total(spec,totals.total(n.saturating_add(1),a.ty,scale)?)?;
                match states.get_mut(a.of) { Some(all) => all.merge(spec,&state)?, None => states.push(state) }
            }
            sink.adopt(engine,key,Group { extras: Vec::new(),row,states })?;
        }
        Ok(())
    }

    /// Whether no row was added since the last time.
    fn idle(&self, found: &Found) -> bool {
        self.wide() == 0 && found.totals.iter().all(|t| matches!(t,Totals::Count(v) if v.iter().all(|n| *n == 0)))
            || self.wide() != 0 && found.firsts.is_empty()
    }
}

impl Found {
    fn held(&self, hash: u64, key: &[u64]) -> Option<u32> {
        let mut from = hash as usize;
        while let Some(n) = self.slots.next(hash,&mut from) {
            let start = n.checked_mul(key.len())?;
            if self.keys.get(start..start.checked_add(key.len())?) == Some(key) { return u32::try_from(n.checked_add(1)?).ok(); }
        }
        None
    }
}
