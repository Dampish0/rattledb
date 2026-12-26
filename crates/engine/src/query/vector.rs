//! Groups and aggregates of one table from arrays of its columns (see the
//! crate `columns`), where the query is plain enough: conditions that arrays
//! can tell (see [`by_column`]), groups by columns, and counts, sums,
//! averages and extremes of columns or of sums and products of them.
//!
//! Whatever some rows have that no array holds, a number that is too long
//! for one, say, sends just these rows through the [`Sink`] one by one. What
//! the arrays came to until then goes there first, so that groups come in
//! the order of their first rows and floating-point numbers are added in
//! the order of the rows.
use super::*;
use super::sink::{weight, Group, Sink};
use bind::AggFunc;
use by_column::{Arrays, Loaded, Test};
use columns::{Column, Data, Math, Seed, Slots, Words};
use eval::totals::{plain, plus, Total};
use std::collections::BTreeSet;

/// More columns to group by don't come this way.
const KEYS: usize = 16;

/// Numbers from `-BEFORE` to `DENSE - BEFORE` find their group without a hash.
const DENSE: usize = 1 << 16;
const BEFORE: i64 = 1024;

/// So many failures are no reason to stop trying.
const MISSES: usize = 8;

/// An aggregate's argument.
enum Input {
    Slot(usize),
    /// A number that is the same for all rows.
    Same(Type,u32,i64),
    Math(Math,Type,Box<Input>,Box<Input>),
}

impl Input {
    fn of(engine: &Execution, b: &Bound, outer: &[Value], width: usize, depth: usize) -> Option<Input> {
        if let Some(n) = by_column::slot(b,width) { return Some(Input::Slot(n)); }
        if !by_column::number(b.ty) || depth == 0 { return None; }
        match &b.kind {
            Kind::Cast { operand, truncate: None } if by_column::widens(operand.ty,b.ty) => Input::of(engine,operand,outer,width,depth.saturating_sub(1)),
            Kind::Arith(op,x,y) if by_column::number(x.ty) && by_column::number(y.ty) => {
                let op = match op {
                    types::ArithmeticOp::Add => Math::Add,
                    types::ArithmeticOp::Sub => Math::Sub,
                    types::ArithmeticOp::Mul => Math::Mul,
                    _ => return None,
                };
                let x = Input::of(engine,x,outer,width,depth.saturating_sub(1))?;
                let y = Input::of(engine,y,outer,width,depth.saturating_sub(1))?;
                Some(Input::Math(op,b.ty,Box::new(x),Box::new(y)))
            }
            _ => {
                let (ty,scale,n) = by_column::whole(&by_column::constant(engine,b,outer,width)?)?;
                by_column::number(ty).then_some(Input::Same(ty,scale,n))
            }
        }
    }

    fn slots(&self, out: &mut BTreeSet<usize>) {
        match self {
            Input::Slot(n) => { out.insert(*n); }
            Input::Same(..) => {}
            Input::Math(_,_,x,y) => { x.slots(out); y.slots(out); }
        }
    }

    /// None if no array can hold it. Whether that is an error, only the rows
    /// themselves can tell.
    fn values(&self, from: &Loaded) -> Option<Arc<Column>> {
        match self {
            Input::Slot(n) => from.get(*n).cloned(),
            Input::Same(ty,scale,n) => Some(Arc::new(Column::repeated(*ty,*scale,*n,from.rows))),
            Input::Math(op,ty,x,y) => {
                let (least,most) = match ty {
                    Type::Int2 => (i64::from(i16::MIN),i64::from(i16::MAX)),
                    Type::Int4 => (i64::from(i32::MIN),i64::from(i32::MAX)),
                    _ => (i64::MIN,i64::MAX),
                };
                let (x,y) = (x.values(from)?,y.values(from)?);
                let mut made = Column::math(*op,&x,&y,least,most)?;
                made.ty = *ty;
                Some(Arc::new(made))
            }
        }
    }
}

/// What is done with an argument's values.
#[derive(Clone,Copy,PartialEq)]
enum Work { Rows, Count, Sum, Float, Least, Most }

struct Aggregate {
    work: Work,
    input: Option<Input>,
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
    /// The columns to group by.
    keys: Vec<usize>,
    aggregates: Vec<Aggregate>,
    arrays: Arrays,
}

/// The totals of all groups for one aggregate. The first is that of the rows
/// that don't count, the others follow in the order of the groups.
enum Totals {
    Count(Vec<i64>),
    Sum(Vec<(i128,i64)>),
    Float(Vec<(f64,i64)>),
    Whole(Vec<Option<i64>>),
    Real(Vec<Option<f64>>),
    Word(Vec<Option<Vec<u8>>>),
}

impl Totals {
    fn of(a: &Aggregate) -> Totals {
        match a.work {
            Work::Rows | Work::Count => Totals::Count(vec![0]),
            Work::Sum => Totals::Sum(vec![(0,0)]),
            Work::Float => Totals::Float(vec![(0.0,0)]),
            Work::Least | Work::Most => match a.ty {
                Type::Float8 => Totals::Real(vec![None]),
                Type::Text | Type::Varchar => Totals::Word(vec![None]),
                _ => Totals::Whole(vec![None]),
            },
        }
    }

    fn grow(&mut self) {
        match self {
            Totals::Count(v) => v.push(0),
            Totals::Sum(v) => v.push((0,0)),
            Totals::Float(v) => v.push((0.0,0)),
            Totals::Whole(v) => v.push(None),
            Totals::Real(v) => v.push(None),
            Totals::Word(v) => v.push(None),
        }
    }

    /// Whether it can add the values of this column.
    fn takes(&self, c: &Column) -> bool {
        if c.ty == Type::Unknown { return true; }
        match self {
            Totals::Count(_) => true,
            Totals::Sum(_) | Totals::Whole(_) => matches!(c.data,Data::Whole(_)),
            Totals::Float(_) | Totals::Real(_) => matches!(c.data,Data::Float(_)),
            Totals::Word(_) => matches!(c.data,Data::Words(_)),
        }
    }

    /// Adds the values of rows whose groups `ids` says.
    fn add(&mut self, c: &Column, ids: &[u32], most: bool) -> Result<(),SqlError> {
        // Nothing but NULLs.
        if c.ty == Type::Unknown { return Ok(()); }
        let gaps = c.has_gaps();
        match (self,&c.data) {
            (Totals::Count(totals),_) => {
                for (n,g) in ids.iter().enumerate() {
                    if gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { *t = t.wrapping_add(1); }
                }
            }
            (Totals::Sum(totals),Data::Whole(v)) => {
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
            (Totals::Whole(totals),Data::Whole(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) {
                        let better = match t { None => true, Some(old) => if most { *x > *old } else { *x < *old } };
                        if better { *t = Some(*x); }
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
            _ => return Err(scalar::bad()),
        }
        Ok(())
    }

    /// `add` where all rows in `keep` are of one group. False if it's no faster.
    fn sweep(&mut self, c: &Column, keep: &[bool], most: bool) -> bool {
        match (self,&c.data) {
            (Totals::Count(v),_) => { if let Some(t) = v.get_mut(1) { *t = t.wrapping_add(c.count(keep)); } }
            (Totals::Sum(v),Data::Whole(_)) => {
                if let Some(t) = v.get_mut(1) { *t = (t.0.wrapping_add(c.sum(keep)),t.1.wrapping_add(c.count(keep))); }
            }
            (Totals::Whole(v),Data::Whole(_)) => {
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
            Totals::Sum(v) => { let (sum,count) = v.get(g).copied().unwrap_or((0,0)); Total::Sum(sum,scale,count) }
            Totals::Float(v) => { let (sum,count) = v.get(g).copied().unwrap_or((0.0,0)); Total::Float(sum,count) }
            Totals::Whole(v) => Total::Best(match v.get(g).copied().flatten() {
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

/// Texts by which rows are grouped, each with a number.
#[derive(Default)]
struct Names { slots: Slots, words: Words }

impl Names {
    fn place(&mut self, seed: &Seed, word: &[u8]) -> usize {
        let hash = seed.bytes(word);
        let mut from = hash as usize;
        while let Some(n) = self.slots.next(hash,&mut from) { if self.words.word(n) == word { return n; } }
        self.slots.add(hash);
        self.words.push(word)
    }
}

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
}

impl<'s> Vector<'s> {
    /// None if the query has something that arrays can't do.
    pub fn of(engine: &Execution, scan: &'s parallel::Scan) -> Option<Vector<'s>> {
        let (plan,table,outer) = (scan.plan,scan.table,scan.outer);
        let width = table.columns.len();
        let [set] = plan.sets.as_slice() else { return None; };
        if !scan.path.whole() || scan.path.reads().0.is_some() || scan.shape.enough != usize::MAX || !plan.group_srfs.is_empty()
            || plan.width != width || engine.work_budget.is_some() || !engine.missing.is_empty() || scan.test.is_some() != plan.filter.is_some()
            || set.len() > KEYS || !by_column::worth(engine,table) { return None; }
        let mut keys = Vec::new();
        for i in set {
            let b = plan.group.get(*i)?;
            keys.push(by_column::slot(b,width).filter(|_| b.ty != Type::Float8)?);
        }
        if !plan.group.iter().all(|b| by_column::slot(b,width).is_some()) { return None; }
        let mut aggregates = Vec::new();
        for spec in &plan.aggregates {
            if !plain(spec) { return None; }
            let ty = spec.arg.as_ref().map_or(Type::Unknown,|b| b.ty);
            let work = match spec.func {
                AggFunc::CountStar => Work::Rows,
                AggFunc::Count => Work::Count,
                AggFunc::Sum | AggFunc::Avg if by_column::number(ty) => Work::Sum,
                AggFunc::Sum | AggFunc::Avg if ty == Type::Float8 => Work::Float,
                AggFunc::Min if ty != Type::Bpchar => Work::Least,
                AggFunc::Max if ty != Type::Bpchar => Work::Most,
                AggFunc::BoolAnd if ty == Type::Bool => Work::Least,
                AggFunc::BoolOr if ty == Type::Bool => Work::Most,
                _ => return None,
            };
            let input = match &spec.arg {
                Some(b) if work != Work::Rows => Some(Input::of(engine,b,outer,width,8)?),
                None if work != Work::Rows => return None,
                _ => None,
            };
            aggregates.push(Aggregate { work,input,ty });
        }
        let tests = match &plan.filter { Some(f) => Test::all(engine,f,outer,width)?, None => Vec::new() };
        let mut slots: BTreeSet<usize> = keys.iter().copied().collect();
        for t in &tests { t.slots(&mut slots); }
        for a in &aggregates { if let Some(input) = &a.input { input.slots(&mut slots); } }
        Some(Vector { plan,table,outer,wanted: scan.path.named(table),tests,keys,aggregates,arrays: Arrays::new(table,slots) })
    }

    /// Reads the table, or the part of it that the engine has, into `sink`.
    /// False if it has to be read in another way; then nothing has happened.
    pub fn run(&self, engine: &Execution, sink: &mut Sink, over: &dyn Fn() -> bool) -> Result<bool,SqlError> {
        let db = engine.engine;
        let mut reader = Reader { found: self.fresh(),tried: 0,missed: 0,ids: Vec::new(),key: Vec::new(),row: Vec::new() };
        let mut seen = 0i64;
        let read = db.tx()?.batches(self.table.oid,|batch| {
            db.check_cancel()?;
            if over() { return Ok(false); }
            let rows = self.batch(engine,batch,&mut reader,sink)?;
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
        found.names.resize_with(self.keys.len(),Names::default);
        found.scales.resize(self.keys.len().saturating_add(self.aggregates.len()),None);
        // Without keys there is one group, whatever the rows are.
        if self.keys.is_empty() {
            for t in &mut found.totals { t.grow(); }
            found.firsts.push((Vec::new(),Vec::new()));
        }
        found
    }

    /// Returns how many rows the batch has.
    fn batch(&self, engine: &Execution, batch: &mut store::Batch, reader: &mut Reader, sink: &mut Sink) -> Result<usize,SqlError> {
        let mut keep = Vec::new();
        if reader.missed < MISSES || reader.missed.saturating_mul(2) < reader.tried {
            reader.tried = reader.tried.saturating_add(1);
            let from = self.arrays.load(batch)?;
            keep.resize(from.rows,true);
            let sure = by_column::every(&self.tests,engine,&from,&mut keep);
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
            sink.take(engine,self.outer,&mut reader.row)?;
        }
        Ok(keep.len())
    }

    /// Adds the rows in `keep` to their groups. False if it can't, and then
    /// nothing has happened to them.
    fn add(&self, engine: &Execution, batch: &mut store::Batch, from: &Loaded, keep: &[bool], reader: &mut Reader, sink: &mut Sink) -> Result<bool,SqlError> {
        let mut keys = Vec::with_capacity(self.keys.len());
        for n in &self.keys {
            match from.get(*n) { Some(c) if !matches!(c.data,Data::Float(_)) => keys.push(c.clone()), _ => return Ok(false) }
        }
        let mut inputs = Vec::with_capacity(self.aggregates.len());
        for (a,totals) in self.aggregates.iter().zip(&reader.found.totals) {
            let Some(input) = &a.input else { inputs.push(None); continue; };
            match input.values(from) { Some(c) if totals.takes(&c) => inputs.push(Some(c)), _ => return Ok(false) }
        }
        let scales: Vec<Option<u32>> = keys.iter().map(Some).chain(inputs.iter().map(|c| c.as_ref()))
            .map(|c| c.filter(|c| c.ty != Type::Unknown).map(|c| c.scale)).collect();
        if reader.found.scales.iter().zip(&scales).any(|(a,b)| a.is_some() && b.is_some() && a != b) {
            // Rare enough, one hopes, for not converting anything.
            self.flush(engine,&mut reader.found,sink)?;
            reader.missed = reader.missed.saturating_add(1);
        }
        for (a,b) in reader.found.scales.iter_mut().zip(scales) { if a.is_none() { *a = b; } }
        self.places(engine,batch,&keys,keep,reader)?;
        for ((a,input),totals) in self.aggregates.iter().zip(&inputs).zip(reader.found.totals.iter_mut()) {
            let most = a.work == Work::Most;
            match input {
                Some(c) => if !self.keys.is_empty() || !totals.sweep(c,keep,most) { totals.add(c,&reader.ids,most)?; },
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
                    Data::Whole(v) => v.get(n).copied().unwrap_or(0) as u64,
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
            let mut states = Vec::with_capacity(self.aggregates.len());
            for (at,((spec,a),totals)) in self.plan.aggregates.iter().zip(&self.aggregates).zip(old.totals.iter_mut()).enumerate() {
                let scale = old.scales.get(self.keys.len().saturating_add(at)).copied().flatten().unwrap_or(0);
                states.push(AggState::of_total(spec,totals.total(n.saturating_add(1),a.ty,scale)?)?);
            }
            sink.adopt(engine,key,Group { extras: Vec::new(),row,states })?;
        }
        Ok(())
    }

    /// Whether no row was added since the last time.
    fn idle(&self, found: &Found) -> bool {
        self.keys.is_empty() && found.totals.iter().all(|t| matches!(t,Totals::Count(v) if v.iter().all(|n| *n == 0)))
            || !self.keys.is_empty() && found.firsts.is_empty()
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
