//! An UPDATE that gives every row of a table a new value, `c = a * 2` say. The
//! values are computed from the arrays of the columns, some thousands of rows
//! at a time and in several threads, and stored packed, beside the table's
//! file (store/src/filling.rs). The rows stay as they are, and whoever reads
//! one puts the value in.
//!
//! The values are made before anything is locked. If somebody changed the
//! table in the meantime, they are made again under the lock, which keeps
//! others from writing it until this commits. In any doubt the statement goes
//! the ordinary way: a row that the filter leaves out, a value that the
//! column can't hold, and whatever fails for a row.
use super::*;
use by_column::{limits, sifted, widens, Arrays, Input, Learned, Loaded, Test};
use columns::{Column, Packed};
use query::parallel;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use store::{Feature, FilledColumn, Filling, Twigs};

/// For fewer rows it isn't worth a file.
const LEAST: usize = 5000;
/// More columns than that seldom get new values at once, and each takes
/// one of the places for fills that a table has.
const COLUMNS: usize = 4;
/// How deep an expression that is computed as arrays can go.
const DEEP: usize = 8;

/// A column that gets new values.
struct New<'a> { slot: usize, ty: Type, whole: bool, input: Input<'a> }

/// What to do with the arrays of some rows.
struct Job<'a> {
    arrays: Arrays,
    tests: Vec<Test<'a>>,
    new: Vec<New<'a>>,
    /// Each of these has to leave out all rows with their new values.
    against: Vec<Vec<Test<'a>>>,
}

/// The new values of one twig, for each column.
type Made = (usize,Vec<Filling>);

impl Events {
    /// Do this UPDATE, if it can go this way. False if nothing has happened.
    pub fn arrays(&mut self, db: &Engine, table: &Table, filter: Option<&Bound>, values: &[(usize,Bound)]) -> Result<bool,SqlError> {
        if values.is_empty() || values.len() > COLUMNS || db.explicit && db.prepares() || !self.alike(db,table,LEAST)? { return Ok(false); }
        let mut values = values.to_vec();
        for (_,b) in values.iter_mut() { access::settle(db,b); }
        if !values.iter().all(|(_,b)| db.portable(b)) || !filter.map_or(true,|f| db.portable(f)) { return Ok(false); }
        let slots: Vec<usize> = values.iter().map(|v| v.0).collect();
        let set: BTreeSet<usize> = slots.iter().copied().collect();
        if set.len() != slots.len() || !db.tx()?.takes_fill(table.oid,&slots) || !filling::apart(db,table,&set) { return Ok(false); }
        // Conditions that are true for a new row that a CHECK is against.
        let mut against = Vec::new();
        let Some(checks) = self.touched_checks(db,table,&set)? else { return Ok(false); };
        for (_,check) in &checks { match existing::against(check) { Some(terms) => against.extend(terms), None => return Ok(false) } }
        let engine = Execution::new(db);
        let Some(job) = Job::of(&engine,table,filter,&values,&against) else { return Ok(false); };
        let Some(twigs) = db.tx()?.twigs(table.oid)? else { return Ok(false); };
        // Most of what stands against it shows in the first rows.
        if job.twig(&engine,&twigs,0,&RefCell::default())?.is_none() { return Ok(false); }
        let Some(mut made) = job.all(&engine,table,&twigs)? else { return Ok(false); };
        let mark = twigs.mark();
        drop(twigs);
        if !self.seize(db,table)? { return Ok(false); }
        let writer = || db.batch.try_borrow_mut().map_err(|_| no_transaction());
        writer()?.as_mut().ok_or_else(no_transaction)?.refresh_write()?;
        if !db.tx()?.takes_fill(table.oid,&slots) { return Ok(false); }
        let Some(now) = db.tx()?.twigs(table.oid)? else { return Ok(false); };
        if !now.same(&mark) {
            let Some(again) = job.all(&engine,table,&now)? else { return Ok(false); };
            made = again;
        }
        made.sort_unstable_by_key(|m| m.0);
        let count = (0..now.len()).fold(0usize,|all,n| all.saturating_add(now.rows(n)));
        let mut columns: Vec<FilledColumn> = job.new.iter().map(|new| FilledColumn {
            column: new.slot,
            before: (0..new.slot).map(|i| table.missing_value(i).cloned().unwrap_or(Value::Null)).collect(),
            parts: Vec::with_capacity(made.len()),
        }).collect();
        for (_,parts) in made { for (column,part) in columns.iter_mut().zip(parts) { column.parts.push(part); } }
        drop(now);
        db.store()?.need(Feature::Fills)?;
        if !writer()?.as_mut().ok_or_else(no_transaction)?.lay_fills(table.oid,columns)? { return Ok(false); }
        db.counters.updated_many(table.oid,i64::try_from(count).unwrap_or(0));
        self.count = self.count.saturating_add(count);
        Ok(true)
    }
}

impl<'a> Job<'a> {
    /// None if arrays can't hold one of the columns or say what an expression does.
    fn of(engine: &Execution, table: &Table, filter: Option<&'a Bound>, values: &'a [(usize,Bound)], against: &'a [Bound]) -> Option<Job<'a>> {
        let width = table.columns.len();
        let tests = match filter { Some(f) => Test::all(engine,f,&[],width)?, None => Vec::new() };
        let mut slots = BTreeSet::new();
        for t in &tests { t.slots(&mut slots); }
        let mut new = Vec::with_capacity(values.len());
        for (slot,b) in values {
            let column = table.columns.get(*slot)?;
            let held = matches!(column.ty,Type::Bool | Type::Int2 | Type::Int4 | Type::Int8 | Type::Numeric | Type::Float8 | Type::Date | Type::Time
                | Type::Timestamp | Type::Timestamptz);
            if !held || column.max_length.is_some() || column.small && column.ty != Type::Int2 || b.ty != column.ty { return None; }
            let input = Input::of(engine,b,&[],width,DEEP)?;
            input.slots(&mut slots);
            new.push(New { slot: *slot,ty: column.ty,whole: column.not_null,input });
        }
        let mut checks = Vec::with_capacity(against.len());
        for b in against {
            let tests = Test::all(engine,b,&[],width)?;
            for t in &tests { t.slots(&mut slots); }
            checks.push(tests);
        }
        Some(Job { arrays: Arrays::new(table,slots),tests,new,against: checks })
    }

    /// The new values of all rows, in any order.
    fn all(&self, engine: &Execution, table: &Table, twigs: &Twigs) -> Result<Option<Vec<Made>>,SqlError> {
        let (next,refused) = (AtomicUsize::new(0),AtomicBool::new(false));
        let some = |e: &Execution, own: &mut Vec<Made>| -> Result<(),SqlError> {
            let learned = RefCell::new(Learned::default());
            while !refused.load(Ordering::Relaxed) {
                let n = next.fetch_add(1,Ordering::Relaxed);
                if n >= twigs.len() { break; }
                match self.twig(e,twigs,n,&learned)? {
                    Some(parts) => {
                        e.engine.memory.add(parts.iter().fold(0,|all,p| p.weight().saturating_add(all)))?;
                        own.push((n,parts));
                    }
                    None => refused.store(true,Ordering::Relaxed),
                }
            }
            Ok(())
        };
        let mut made = Vec::with_capacity(twigs.len());
        let shared = parallel::divided(engine,table,None,parallel::helpers(engine,table,None),&|e: &Execution,_: &parallel::Turn| {
            let mut own = Vec::new();
            let result = some(e,&mut own);
            (result,own)
        },|own| { made.extend(own); Ok(()) })?;
        let counters = &engine.engine.counters;
        if !shared {
            counters.scan(table.oid,None,crate::settings::micros().unwrap_or(0));
            some(engine,&mut made)?;
        }
        let read = made.iter().fold(0usize,|all,m| all.saturating_add(twigs.rows(m.0)));
        counters.tuples(table.oid,None,i64::try_from(read).unwrap_or(0),0);
        Ok(if made.len() == twigs.len() { Some(made) } else { None })
    }

    /// The new values of the rows with number `n`. None if one of them is
    /// left out, or needs a closer look.
    fn twig(&self, engine: &Execution, twigs: &Twigs, n: usize, learned: &RefCell<Learned>) -> Result<Option<Vec<Filling>>,SqlError> {
        let mut parts: Vec<Vec<Arc<Column>>> = self.new.iter().map(|_| Vec::new()).collect();
        let mut fits = true;
        twigs.batches(&[n],self.arrays.wanted(),|batch| {
            engine.engine.check_cancel()?;
            let mut from = self.arrays.load(batch,learned)?;
            fits = self.some(engine,&mut from,&mut parts).is_some();
            Ok(fits)
        })?;
        if !fits { return Ok(None); }
        let (tids,edges) = (twigs.addresses(n)?,twigs.edges(n));
        let mut all = Vec::with_capacity(parts.len());
        for (new,parts) in self.new.iter().zip(&parts) {
            let made = Packed::of(parts,&edges,&mut None).filter(|p| new.holds(p)).and_then(|p| Filling::new(n,tids.clone(),p));
            match made { Some(part) => all.push(part), None => return Ok(None) }
        }
        Ok(Some(all))
    }

    /// The new values of these rows, behind `parts`.
    fn some(&self, engine: &Execution, from: &mut Loaded, parts: &mut [Vec<Arc<Column>>]) -> Option<()> {
        let mut keep = vec![true; from.rows];
        if !self.tests.is_empty() && !(sifted(&self.tests,engine,from,&mut keep) && keep.iter().all(|k| *k)) { return None; }
        for (new,out) in self.new.iter().zip(parts.iter_mut()) {
            let mut made = Arc::unwrap_or_clone(new.input.values(engine,from,&keep)?).settled();
            if made.ty != Type::Unknown && made.ty != new.ty {
                // An array shows no cast that changes nothing about a number.
                if !widens(made.ty,new.ty) { return None; }
                made.ty = new.ty;
            }
            out.push(Arc::new(made));
        }
        if self.against.is_empty() { return Some(()); }
        // From here on the rows have their new values.
        for (new,out) in self.new.iter().zip(parts.iter()) { from.with(new.slot,Column::clone(out.last()?)); }
        for tests in &self.against {
            keep.fill(true);
            if !sifted(tests,engine,from,&mut keep) || keep.iter().any(|k| *k) { return None; }
        }
        Some(())
    }
}

impl New<'_> {
    /// Whether the column can have all of these values.
    fn holds(&self, values: &Packed) -> bool {
        if self.whole && values.there() < values.len() { return false; }
        if !values.numbers() || values.there() == 0 { return true; }
        let ((least,most),(low,high)) = (limits(self.ty),values.range());
        least <= low && high <= most
    }
}
