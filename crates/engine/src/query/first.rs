//! The first rows of a table in the order of some columns, where nobody asked
//! for the others: `ORDER BY price DESC LIMIT 20`, say.
//!
//! After the first few batches nearly every row comes too late, and the arrays
//! of the sort keys (see [`by_column`]) tell which do. Only the others are
//! decoded. They go through the [`Sink`] one by one, which decides, so the
//! result is the same as without the arrays, down to the order of equal rows.
use super::*;
use super::sink::Sink;
use bind::CmpOp;
use by_column::{Arrays, Input, Learned, Loaded, Test};
use columns::{Bits, Column};
use std::collections::BTreeSet;

/// How deeply an expression may nest.
const DEEP: usize = 8;

/// With more keys than this their arrays for one batch of rows, which nobody
/// counts, are too much memory.
pub(super) const WIDE: usize = 256;

/// So many failures are no reason to stop trying.
const MISSES: usize = 8;

/// A query that gives the first rows of one table.
pub(super) struct First<'s> {
    table: &'s Table,
    outer: &'s [Value],
    /// The columns of a row that later steps read.
    wanted: &'s [bool],
    tests: Vec<Test<'s>>,
    keys: Vec<(Input<'s>,&'s SortKey)>,
    /// How many rows are asked for.
    size: usize,
    arrays: Arrays,
}

impl<'s> First<'s> {
    /// None if the query is another one, or has something that arrays can't do.
    pub fn of<'p>(engine: &Execution, scan: &'s parallel::Scan<'_,'p>, sink: &RefCell<Sink<'p>>) -> Result<Option<First<'s>>,SqlError> {
        let (plan,table,outer) = (scan.plan,scan.table,scan.outer);
        let width = table.columns.len();
        let Some(size) = scan.shape.top else { return Ok(None); };
        if !scan.path.whole() || scan.path.reads().0.is_some() || !plan.sets.is_empty() || !plan.windows.is_empty() || !plan.srfs.is_empty()
            || plan.width != width || engine.work_budget.is_some() || !engine.missing.is_empty() || scan.test.is_some() != plan.filter.is_some()
            || !by_column::worth(engine,table) { return Ok(None); }
        // A row that isn't decoded can't fail either.
        let bare = sink.try_borrow().map_err(|_| no_transaction())?.bare;
        if !bare && !plan.targets.iter().all(|t| join::quiet(&t.bound)) { return Ok(None); }
        if plan.sort.len() > WIDE { return Ok(None); }
        let mut keys = Vec::with_capacity(plan.sort.len());
        for k in &plan.sort {
            match Input::of(engine,&k.bound,outer,width,DEEP) { Some(input) => keys.push((input,k)), None => return Ok(None) }
        }
        let tests = match &plan.filter {
            Some(f) => match Test::all(engine,f,outer,width) { Some(tests) => tests, None => return Ok(None) },
            None => Vec::new(),
        };
        let mut slots = BTreeSet::new();
        for (k,_) in &keys { k.slots(&mut slots); }
        for t in &tests { t.slots(&mut slots); }
        Ok(Some(First { table,outer,wanted: scan.path.named(table),tests,keys,size,arrays: Arrays::new(table,slots) }))
    }

    /// Reads the table, or the part of it that the engine has, into `sink`.
    /// False if it has to be read in another way; then nothing has happened.
    pub fn run(&self, engine: &Execution, sink: &mut Sink, over: &dyn Fn() -> bool) -> Result<bool,SqlError> {
        let db = engine.engine;
        let learned = RefCell::default();
        let (mut tried,mut missed,mut seen) = (0usize,0usize,0i64);
        let mut row = Vec::new();
        let read = db.tx()?.batches(self.table.oid,self.arrays.wanted(),|batch| {
            db.check_cancel()?;
            if over() { return Ok(false); }
            let mut keep = Bits::all(batch.count());
            if missed < MISSES || missed.saturating_mul(2) < tried {
                tried = tried.saturating_add(1);
                if !self.sift(engine,batch,&learned,&mut keep,sink)? { missed = missed.saturating_add(1); }
            }
            for n in keep.numbers() {
                batch.row(n as usize,self.wanted,&mut row)?;
                self.table.complete(&mut row);
                sink.take(engine,self.outer,&mut row)?;
            }
            seen = seen.saturating_add(i64::try_from(batch.count()).unwrap_or(i64::MAX));
            Ok(true)
        });
        if !read? { return Ok(false); }
        db.counters.scan(self.table.oid,None,crate::settings::micros().unwrap_or(0));
        db.counters.tuples(self.table.oid,None,seen,0);
        Ok(true)
    }

    /// Says in `keep` which rows of the batch may be needed. False if the
    /// arrays can't tell that of all of them.
    fn sift(&self, engine: &Execution, batch: &mut store::Batch, learned: &RefCell<Learned>, keep: &mut Bits, sink: &Sink) -> Result<bool,SqlError> {
        let mut from = self.arrays.load(batch,learned)?;
        if keep.rows() != from.rows { return Ok(false); }
        let sure = by_column::every(&self.tests,engine,&from,keep);
        if !keep.any() { return Ok(true); }
        // A row that the filter may yet fail on has to get there.
        if !sure { return Ok(false); }
        // A key that is computed can fail, and then has to for any row.
        if self.keys.iter().any(|k| !matches!(k.0,Input::Slot(_))) {
            let list = keep.list();
            for (k,_) in &self.keys { if !matches!(k,Input::Slot(_)) && k.values(engine,&from,&list).is_none() { return Ok(false); } }
        }
        if let Some(last) = sink.bound() {
            if !self.before(engine,&from,last,keep) { return Ok(false); }
        }
        // More than enough of the batch's own rows: only the first ones count.
        if keep.count() <= self.size.saturating_mul(2) { return Ok(true); }
        let left = from.pick(keep);
        let Some(keys) = self.values(engine,&from,&left) else { return Ok(false); };
        let mut rows: Vec<usize> = left.iter().enumerate().filter(|k| *k.1).map(|k| k.0).collect();
        if rows.len() <= self.size { return Ok(true); }
        // Of equal ones the first.
        rows.select_nth_unstable_by(self.size,|a,b| self.order(&keys,*a,*b).then(a.cmp(b)));
        for n in rows.iter().skip(self.size) { keep.remove(from.row(*n)); }
        Ok(true)
    }

    fn values(&self, engine: &Execution, from: &Loaded, keep: &[bool]) -> Option<Vec<Arc<Column>>> {
        let mut keys = Vec::with_capacity(self.keys.len());
        for (k,_) in &self.keys { keys.push(k.values(engine,from,keep)?); }
        Some(keys)
    }

    /// Keeps the rows that come before one with the sort keys `last`. False
    /// if the arrays can't tell; then it leaves `keep` alone.
    fn before(&self, engine: &Execution, from: &Loaded, last: &[Value], keep: &mut Bits) -> bool {
        let mut passed = Bits::none(keep.rows());
        // The rows whose keys up to here are those of `last`.
        let mut tied = keep.clone();
        for ((input,key),value) in self.keys.iter().zip(last) {
            // The packed form of a column often does without a look at the rows.
            let slot = if let Input::Slot(n) = input { Some(*n) } else { None };
            let made = if slot.is_none() { let Some(c) = input.values(engine,from,&tied.list()) else { return false; }; Some(c) } else { None };
            let ask = |test: Test, keep: &mut Bits| match &made { Some(c) => keep.through(&mut |keep| test.sift(engine,c,keep)), None => test.keep(engine,from,keep) };
            let at = slot.unwrap_or(0);
            let mut less = tied.clone();
            if value.is_null() {
                if !ask(Test::There(at,false),&mut less) { return false; }
                if key.nulls_first { less.clear(); }
                if !ask(Test::There(at,true),&mut tied) { return false; }
            } else {
                let test = |op| Test::valued(at,key.bound.ty,op,value.clone());
                let (Some(first),Some(same)) = (test(if key.descending { CmpOp::Gt } else { CmpOp::Lt }),test(CmpOp::Eq)) else { return false; };
                let mut nulls = if key.nulls_first { tied.clone() } else { Bits::none(0) };
                if key.nulls_first && !ask(Test::There(at,true),&mut nulls) { return false; }
                if !ask(first,&mut less) || !ask(same,&mut tied) { return false; }
                if key.nulls_first { less.join(&nulls); }
            }
            passed.join(&less);
            if !tied.any() { break; }
        }
        *keep = passed;
        true
    }

    /// How two rows of a batch follow each other.
    fn order(&self, keys: &[Arc<Column>], a: usize, b: usize) -> Ordering {
        for (c,(_,key)) in keys.iter().zip(&self.keys) {
            let first = if key.nulls_first { Ordering::Less } else { Ordering::Greater };
            let order = match (c.there(a),c.there(b)) {
                (false,false) => Ordering::Equal,
                (false,true) => first,
                (true,false) => first.reverse(),
                (true,true) => if key.descending { c.order(b,a) } else { c.order(a,b) },
            };
            if order != Ordering::Equal { return order; }
        }
        Ordering::Equal
    }
}
