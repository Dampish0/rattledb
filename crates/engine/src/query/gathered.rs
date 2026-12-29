//! The different whole numbers that a subquery returns, for `EXISTS` and
//! `IN` to look up, read from the arrays of its table's columns (see
//! [`by_column`]) without making its rows.
use super::*;
use by_column::{Arrays, Input, Test};
use columns::{Bits, Numbers};
use std::collections::BTreeSet;

/// How deeply an expression may nest.
const DEEP: usize = 8;

/// So many of them are left to the way that counts every byte.
const MOST: usize = 2_000_000;

/// What a query selects from one table.
struct Gatherer<'s> {
    table: &'s Table,
    tests: Vec<Test<'s>>,
    input: Input<'s>,
    arrays: Arrays,
}

/// The numbers, and whether there is a NULL among them.
#[derive(Default)]
pub(crate) struct Gathered {
    pub numbers: Numbers,
    pub null: bool,
}

impl Gatherer<'_> {
    /// `None` if a row has something that arrays can't tell.
    fn run(&self, e: &Execution, over: &dyn Fn() -> bool) -> Result<Option<Gathered>,SqlError> {
        let db = e.engine;
        let mut found = Gathered { numbers: Numbers::large(),null: false };
        let learned = RefCell::default();
        let (mut seen,mut sure) = (0i64,true);
        let read = db.tx()?.batches(self.table.oid,self.arrays.wanted(),|batch| {
            db.check_cancel()?;
            if over() { return Ok(false); }
            let mut from = self.arrays.load(batch,&learned)?;
            let mut bits = Bits::all(from.rows);
            seen = seen.saturating_add(i64::try_from(from.rows).unwrap_or(i64::MAX));
            sure = by_column::every(&self.tests,e,&from,&mut bits);
            if !sure || !bits.any() { return Ok(sure); }
            let keep = from.pick(&bits);
            let before = found.numbers.len();
            if let Input::Slot(n) = &self.input {
                if let Some(columns::Part::Packed(s)) = from.part(*n) { if s.numbers() && s.ty() != Type::Unknown { found.numbers.expect(s.range().0,s.range().1); } }
            }
            sure = self.input.values(e,&from,&keep).map_or(false,|c| {
                if c.ty == Type::Unknown { found.null = true; return true; }
                let (Some(values),true) = (c.whole(),c.scale == 0) else { return false; };
                let gaps = c.has_gaps();
                for (n,(k,x)) in keep.iter().zip(values).enumerate() {
                    if !*k { continue; }
                    if gaps && !c.there(n) { found.null = true; } else { found.numbers.insert(*x); }
                }
                true
            });
            db.memory.add(found.numbers.len().saturating_sub(before).saturating_mul(eval::WHOLE))?;
            sure = sure && found.numbers.len() <= MOST;
            Ok(sure)
        })?;
        if !read || !sure { return Ok(None); }
        db.counters.scan(self.table.oid,None,crate::settings::micros().unwrap_or(0));
        db.counters.tuples(self.table.oid,None,seen,0);
        Ok(Some(found))
    }
}

impl Plan {
    /// The different values of the only thing that it selects, if that's a
    /// whole number and all it does is to filter one large table. `None` if
    /// its rows have to be made to find out. The memory that they take is
    /// counted until the caller gives it back.
    pub(crate) fn gathered(&self, e: &Execution) -> Result<Option<Gathered>,SqlError> {
        let db = e.engine;
        let [target] = self.targets.as_slice() else { return Ok(None); };
        if !crate::hashing::numbered(target.bound.ty) || !self.plain() || self.limit.is_some() || self.with_ties || self.extra != 0 || self.lifted
            || !self.group.is_empty() || !self.aggregates.is_empty() || self.having.is_some() || !self.group_srfs.is_empty()
            || !self.handed.is_empty() || self.inputs.iter().any(|i| i.system_columns() != 0) || !e.missing.is_empty() { return Ok(None); }
        for input in &self.inputs { input.access(db)?; }
        let Some((table,only)) = self.base(db)? else { return Ok(None); };
        if table.columns.len() != self.width || counters::is_local(table.oid) || !by_column::worth(e,table) { return Ok(None); }
        let path = self.path(e,table,only,&[])?;
        if !path.whole() || path.reads() != (None,None) { return Ok(None); }
        let who = self.inputs.first().and_then(|i| i.principal()).ok_or_else(no_transaction)?;
        if db.row_filter_as(table,"select",false,who)?.is_some() { return Ok(None); }
        let tests = match &self.filter {
            Some(f) => match Test::all(e,f,&[],self.width) { Some(tests) => tests, None => return Ok(None) },
            None => Vec::new(),
        };
        let Some(input) = Input::of(e,&target.bound,&[],self.width,DEEP) else { return Ok(None); };
        let mut slots = BTreeSet::new();
        for t in &tests { t.slots(&mut slots); }
        input.slots(&mut slots);
        let gatherer = Gatherer { table,tests,input,arrays: Arrays::new(table,slots) };
        // Other threads can't evaluate everything that a test may hold.
        if db.portable(&target.bound) && self.filter.iter().all(|f| db.portable(f)) {
            let mut all = Some(Gathered { numbers: Numbers::large(),null: false });
            let done = parallel::divided(e,table,None,parallel::helpers(e,table,None),&|e: &Execution,turn: &parallel::Turn| {
                match gatherer.run(e,&|| turn.over()) { Ok(found) => (Ok(()),found), Err(error) => (Err(error),None) }
            },|part: Option<Gathered>| {
                all = match (all.take(),part) {
                    (Some(mut a),Some(b)) => {
                        db.memory.sub(a.numbers.join(b.numbers).saturating_mul(eval::WHOLE));
                        a.null = a.null || b.null;
                        Some(a)
                    }
                    _ => None,
                };
                Ok(())
            })?;
            if done { return Ok(all.filter(|a| a.numbers.len() <= MOST)); }
        }
        gatherer.run(e,&|| false)
    }
}
