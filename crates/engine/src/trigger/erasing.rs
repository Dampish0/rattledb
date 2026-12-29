//! A DELETE of a large part of a table that nothing looks at row by row.
//! Several threads find the rows, which are locked together, and so are their
//! keys. They go as one edit, for which their addresses are enough.
use super::*;
use query::parallel;
use std::collections::BTreeSet;
use store::{locks::{self, Claim, Resource}, Erasure, Keyed, Tid};

/// Fewer rows go like those of any other DELETE.
const LEAST: usize = 1000;
/// Nor does it pay to look through all of a table for less than this share of
/// it: most leaves, of some 100 rows each, would lose none.
const SHARE: usize = 64;
/// How often it waits for a lock that somebody else has before it takes the
/// rest one by one.
const PATIENCE: usize = 20;

/// What the statement needs to know of the table.
pub struct Erasing<'a> {
    table: &'a Table,
    filter: Option<&'a Bound>,
    /// The columns that the filter reads.
    reads: Vec<bool>,
    keys: Keys,
}

/// The indexes of a table, and which of them are unique.
pub struct Keys { rel: u32, all: Vec<Keyed>, unique: Vec<u32> }

impl Events {
    /// Whether a DELETE can go this way.
    pub fn erases<'a>(&self, db: &Engine, table: &'a Table, filter: Option<&'a Bound>) -> Result<Option<Erasing<'a>>,SqlError> {
        if self.op != "DELETE" || self.route.is_some() || self.instead || self.partitioned() || self.named != table.oid || !self.idle() { return Ok(None); }
        let tx = db.tx()?;
        if tx.about(table.oid).unwrap_or(0) < LEAST || !tx.takes_erasure(table.oid) || db.notes(table.oid)? { return Ok(None); }
        if filter.map_or(false,|f| f.writes_large() || !db.portable(f)) { return Ok(None); }
        let mut reads = vec![false; table.columns.len()];
        if filter.map_or(false,|f| !query::mark_columns(f,&mut reads)) { return Ok(None); }
        let (mut keys,mut unique) = (Vec::with_capacity(table.indexes.len()),Vec::new());
        for x in &table.indexes {
            if x.extra.access.is_some() || x.extra.predicate.is_some() || !x.extra.expressions.is_empty() || x.extra.invalid
                || x.unique() != x.spec.unique { return Ok(None); }
            keys.push((x.oid,x.keys.iter().map(|&i| (i,missing(table,i))).collect()));
            if x.unique() { unique.push(x.oid); }
        }
        Ok(Some(Erasing { table,filter,reads,keys: Keys { rel: table.oid,all: keys,unique } }))
    }

    /// Delete the rows, which are locked together with their keys.
    pub fn erase(&mut self, db: &mut Engine, gone: Arc<Erasure>) -> Result<(),SqlError> {
        let (table,mut slot) = db.writer(&self.table)?;
        let count = slot.as_mut().ok_or_else(no_transaction)?.erase_rows(gone)?;
        drop(slot);
        db.counters.deleted_many(table.oid,i64::try_from(count).unwrap_or(0));
        self.count = self.count.saturating_add(count);
        Ok(())
    }
}

impl<'a> Erasing<'a> {
    /// Whether so many rows are enough for it.
    pub fn pays(&self, db: &Engine, count: usize) -> Result<bool,SqlError> {
        Ok(count >= LEAST && count.saturating_mul(SHARE) >= db.tx()?.about(self.table.oid).unwrap_or(0))
    }

    /// The places of the rows, in rising order.
    pub fn find(&self, engine: &Execution, plan: &mut access::Path) -> Result<Vec<Tid>,SqlError> {
        // Without a column that it needs, a reader gives them all.
        let wanted = plan.wanted.clone();
        let mut reads = self.reads.clone();
        if !reads.contains(&true) { if let Some(first) = reads.first_mut() { *first = true; } }
        plan.only(reads);
        let found = self.places(engine,plan);
        plan.wanted = wanted;
        let mut tids = found?;
        if !tids.is_sorted() { tids.sort_unstable(); }
        Ok(tids)
    }

    fn places(&self, engine: &Execution, plan: &access::Path) -> Result<Vec<Tid>,SqlError> {
        let (index,known) = plan.reads();
        let extra = parallel::helpers(engine,self.table,known);
        let mut all: Vec<Tid> = Vec::new();
        let divided = parallel::divided(engine,self.table,index,extra,&|e: &Execution,turn: &parallel::Turn| {
            let mut own = Vec::new();
            let result = self.look(e,plan,&mut own,&|| turn.over());
            (result,own)
        },|own: Vec<Tid>| { if all.is_empty() { all = own; } else { all.extend_from_slice(&own); } Ok(()) })?;
        if !divided { self.look(engine,plan,&mut all,&|| false)?; }
        Ok(all)
    }

    fn look(&self, engine: &Execution, plan: &access::Path, own: &mut Vec<Tid>, over: &dyn Fn() -> bool) -> Result<(),SqlError> {
        let mut held = 0usize;
        plan.sifted(engine.engine,self.table,false,None,|_,tid,row| {
            if over() { return Ok(false); }
            engine.engine.check_cancel()?;
            if let Some(f) = self.filter { if !holds(engine,f,row,&[])? { return Ok(true); } }
            if own.len() == own.capacity() {
                let more = own.len().max(LEAST);
                own.reserve_exact(more);
                // Twice: they are put together in the end.
                let size = more.saturating_mul(2 * std::mem::size_of::<Tid>());
                held = held.saturating_add(size);
                engine.engine.memory.add(size)?;
            }
            own.push(tid);
            Ok(true)
        })
    }

    /// Lock the rows. Those that others have changed since are looked at again
    /// as they are now. Returns where the rows are that have to go.
    pub fn lock(&self, engine: &Execution, mut tids: Vec<Tid>) -> Result<Vec<Tid>,SqlError> {
        let db = engine.engine;
        let (rel,name) = (self.table.oid,&self.table.name);
        if let Some(rows) = db.tx()?.wanted(rel,&tids)? {
            // In order: whoever has the row that this waits for may still get
            // those behind it.
            let (mut next,mut waits) = (0usize,0usize);
            while next < tids.len() {
                db.check_cancel()?;
                let many = waits < PATIENCE && tids.len().saturating_sub(next) >= LEAST;
                waits = waits.saturating_add(1);
                let claimed = if many { db.tx()?.claim_rows(&rows,next)? } else { None };
                next = match claimed { Some(n) => n, None => db.tx()?.lock_free_rows(rel,&tids,next,locks::UPDATE)? };
                // What became of the row that this waits for shows below.
                if let Some(busy) = tids.get(next) { db.tx()?.lock_row(rel,*busy,locks::UPDATE,locks::WAIT,name)?; }
                next = next.saturating_add(1);
            }
        }
        let changed = db.tx()?.outrun(rel,&tids)?;
        if changed.is_empty() { return Ok(tids); }
        let (mut except,mut instead) = (BTreeSet::new(),Vec::new());
        for tid in changed.into_iter().filter_map(|n| tids.get(n)) {
            db.check_cancel()?;
            let Some((at,row)) = db.tx()?.lock_row(rel,*tid,locks::UPDATE,locks::WAIT,name)? else { except.insert(*tid); continue; };
            let Some(row) = row else { continue; };
            except.insert(*tid);
            let row = self.table.completed(row);
            if self.filter.map_or(Ok(true),|f| holds(engine,f,&row,&[]))? { instead.push(at); }
        }
        tids.retain(|t| !except.contains(t));
        tids.extend(instead);
        tids.sort_unstable();
        tids.dedup();
        Ok(tids)
    }

    /// What is needed once the rows are locked.
    pub fn keys(self) -> Keys { self.keys }
}

/// What a row from before ADD COLUMN has in that column.
pub(super) fn missing(table: &Table, column: usize) -> Value {
    column.checked_sub(table.grown()).and_then(|n| table.settings.filled.get(n)).cloned().unwrap_or(Value::Null)
}

impl Keys {
    /// Lock the keys of these rows, too: whoever wants one waits until this
    /// transaction ends.
    pub fn lock(self, db: &Engine, tids: Vec<Tid>, helpers: usize) -> Result<Arc<Erasure>,SqlError> {
        let crew = parallel::Crew::hired(helpers,db.settings.whole("max_parallel_workers"));
        let gone = db.tx()?.erasure(self.rel,tids,self.all,crew.size())?;
        give_up(db,&gone,&self.unique)?;
        Ok(gone)
    }
}

/// Lock the keys that these rows have in the indexes `unique`.
pub(super) fn give_up(db: &Engine, gone: &Arc<Erasure>, unique: &[u32]) -> Result<(),SqlError> {
    let (mut waits,mut had) = (0usize,BTreeSet::new());
    loop {
        db.check_cancel()?;
        let claim = if waits < PATIENCE { db.tx()?.claim_keys(gone,unique,&had)? } else { Claim::Singly };
        waits = waits.saturating_add(1);
        match claim {
            Claim::Done => return Ok(()),
            Claim::Busy(all) => if let Some(key) = all.into_iter().next() {
                db.tx()?.lock_key(&key)?;
                had.insert(key);
            },
            Claim::Singly => {
                let all: Vec<Resource> = db.tx()?.keys_apart(gone,unique)?;
                let mut next = 0usize;
                while next < all.len() {
                    db.check_cancel()?;
                    next = db.tx()?.lock_free_keys(&all,next)?;
                    if let Some(busy) = all.get(next) { db.tx()?.lock_key(busy)?; }
                    next = next.saturating_add(1);
                }
                return Ok(());
            }
        }
    }
}
