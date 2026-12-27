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
use columns::Column;
use std::collections::BTreeSet;

/// How deeply an expression may nest.
const DEEP: usize = 8;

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
        let read = db.tx()?.batches(self.table.oid,|batch| {
            db.check_cancel()?;
            if over() { return Ok(false); }
            let mut keep = Vec::new();
            if missed < MISSES || missed.saturating_mul(2) < tried {
                tried = tried.saturating_add(1);
                if !self.sift(engine,batch,&learned,&mut keep,sink)? { missed = missed.saturating_add(1); }
            } else {
                keep.resize(batch.count()?,true);
            }
            for (n,keep) in keep.iter().enumerate() {
                if !*keep { continue; }
                batch.row(n,self.wanted,&mut row)?;
                self.table.complete(&mut row);
                sink.take(engine,self.outer,&mut row)?;
            }
            seen = seen.saturating_add(i64::try_from(keep.len()).unwrap_or(i64::MAX));
            Ok(true)
        });
        if !read? { return Ok(false); }
        db.counters.scan(self.table.oid,None,crate::settings::micros().unwrap_or(0));
        db.counters.tuples(self.table.oid,None,seen,0);
        Ok(true)
    }

    /// Says in `keep` which rows of the batch may be needed. False if the
    /// arrays can't tell that of all of them.
    fn sift(&self, engine: &Execution, batch: &mut store::Batch, learned: &RefCell<Learned>, keep: &mut Vec<bool>, sink: &Sink) -> Result<bool,SqlError> {
        let from = self.arrays.load(batch,learned)?;
        keep.resize(from.rows,true);
        let sure = by_column::every(&self.tests,engine,&from,keep);
        if !keep.iter().any(|k| *k) { return Ok(true); }
        // A row that the filter may yet fail on has to get there.
        if !sure { return Ok(false); }
        let Some(keys) = self.values(engine,&from,keep) else { return Ok(false); };
        if let Some(last) = sink.bound() {
            if !self.before(engine,&keys,last,keep) { return Ok(false); }
        }
        // More than enough of the batch's own rows: only the first ones count.
        let mut rows: Vec<usize> = keep.iter().enumerate().filter(|k| *k.1).map(|k| k.0).collect();
        if rows.len() > self.size.saturating_mul(2) {
            rows.sort_by(|a,b| self.order(&keys,*a,*b));
            for n in rows.iter().skip(self.size) { if let Some(k) = keep.get_mut(*n) { *k = false; } }
        }
        Ok(true)
    }

    fn values(&self, engine: &Execution, from: &Loaded, keep: &[bool]) -> Option<Vec<Arc<Column>>> {
        let mut keys = Vec::with_capacity(self.keys.len());
        for (k,_) in &self.keys { keys.push(k.values(engine,from,keep)?); }
        Some(keys)
    }

    /// Keeps the rows that come before one with the sort keys `last`. False
    /// if the arrays can't tell; then it leaves `keep` alone.
    fn before(&self, engine: &Execution, keys: &[Arc<Column>], last: &[Value], keep: &mut Vec<bool>) -> bool {
        let mut passed = vec![false; keep.len()];
        // The rows whose keys up to here are those of `last`.
        let mut tied = keep.clone();
        for ((c,(_,key)),value) in keys.iter().zip(&self.keys).zip(last) {
            let mut less = tied.clone();
            if value.is_null() {
                c.keep_there(&mut less,false);
                if key.nulls_first { for l in &mut less { *l = false; } }
                c.keep_there(&mut tied,true);
            } else {
                let test = |op| Test::valued(0,key.bound.ty,op,value.clone());
                let (Some(first),Some(same)) = (test(if key.descending { CmpOp::Gt } else { CmpOp::Lt }),test(CmpOp::Eq)) else { return false; };
                let mut nulls = tied.clone();
                c.keep_there(&mut nulls,true);
                if !first.sift(engine,c,&mut less) || !same.sift(engine,c,&mut tied) { return false; }
                if key.nulls_first { for (l,n) in less.iter_mut().zip(nulls) { *l |= n; } }
            }
            for (p,l) in passed.iter_mut().zip(less) { *p |= l; }
            if !tied.iter().any(|t| *t) { break; }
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
