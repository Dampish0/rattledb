//! Queries whose rows go into a table, and whose long values can go there
//! as they are stored: `INSERT ... SELECT` and `CREATE TABLE ... AS` over one
//! table. To unpack a long value and to pack it again, or to try that in vain, takes most of the time
//! of such a copy, and nobody looks at it in between.
//!
//! A row of the answer has an empty text for such a value, and the value
//! itself beside it. Whoever has to look at it after all puts it back with
//! [`Kept::restore`].
use super::*;
use store::Kept;

/// A new row, and the values that it gets as they are stored.
pub(crate) type Given = (Row,Option<Kept>);

/// How a query's rows are read.
struct Passage<'a> {
    plan: &'a Plan,
    table: &'a Table,
    path: &'a access::Path<'a>,
    /// The columns that pass, each with the one of the new row that gets it.
    columns: Vec<(usize,usize)>,
}

impl Table {
    /// Which columns the keys and conditions of its indexes read. None if
    /// that isn't plain to see.
    pub(crate) fn keying(&self) -> Option<Vec<bool>> {
        let mut read = vec![false; self.columns.len()];
        for x in &self.indexes {
            for &i in x.keys.iter().chain(&x.extra.include) { if let Some(r) = read.get_mut(i) { *r = true; } }
            for (_,b) in x.extra.expressions.values().chain(&x.extra.predicate) { if !mark_columns(b,&mut read) { return None; } }
        }
        Some(read)
    }
}

/// Whether the values of a column can be packed.
fn packable(ty: Type) -> bool { matches!(ty,Type::Text | Type::Varchar | Type::Bytea | Type::Json | Type::Jsonb) }

/// Whether every value of this column is one of that column.
fn fits(from: &ColumnDef, to: &ColumnDef) -> bool {
    packable(from.ty) && match (from.max_length,to.max_length) {
        (_,None) => true,
        (Some(most),Some(room)) => from.ty == to.ty && most <= room,
        (None,Some(_)) => false,
    }
}

impl Plan {
    /// Its rows, for `target`: its own columns are those of the new row, or
    /// `bound` makes the new row of them. `read` are the columns of the new
    /// row that somebody looks at. None, and nothing has happened, if there
    /// is nothing to pass on or if this isn't plain enough to see.
    pub(crate) fn passing(&self, db: &Engine, bound: Option<&[Bound]>, target: &Table, read: &[bool]) -> Result<Option<Vec<Given>>,SqlError> {
        if !db.tx()?.has_long() || !self.passes() { return Ok(None); }
        let Some((table,only)) = self.base(db)? else { return Ok(None); };
        if table.oid < 16384 || counters::is_local(table.oid) || table.columns.len() != self.width
            || table.columns.iter().any(|c| c.ty.element().unwrap_or(c.ty) == Type::Regconfig) { return Ok(None); }
        let Some((columns,own)) = self.passed_columns(table,bound,target,read) else { return Ok(None); };
        let sources: Vec<usize> = columns.iter().map(|c| c.0).collect();
        if sources.is_empty() || !db.tx()?.packs(table.oid,&sources)? { return Ok(None); }
        let who = self.inputs.first().and_then(|i| i.principal()).ok_or_else(no_transaction)?;
        for input in &self.inputs { input.access(db)?; }
        if db.row_filter_as(table,"select",false,who)?.is_some() { return Ok(None); }
        let engine = Execution::new(db);
        let mut path = self.path(&engine,table,only,&[])?;
        path.settle(&engine,table)?;
        if !path.only(own) { return Ok(None); }
        let (index,known) = path.reads();
        let shared = path.whole() && self.filter.iter().chain(self.targets.iter().map(|t| &t.bound)).all(|b| db.portable(b));
        let extra = if shared { parallel::helpers(&engine,table,known) } else { 0 };
        let passage = Passage { plan: self,table,path: &path,columns };
        let mut all = Vec::new();
        let divided = parallel::divided(&engine,table,index,extra,&|e: &Execution,turn: &parallel::Turn| {
            let mut own = Vec::new();
            let result = passage.collect(e,Some(turn),&mut own);
            (result,own)
        },|own: Vec<Given>| { all.extend(own); Ok(()) })?;
        if !divided { passage.collect(&engine,None,&mut all)?; }
        Ok(Some(all))
    }

    /// Whether it gives a row for each row of one table that passes its
    /// condition, and calls nothing that could write in between.
    fn passes(&self) -> bool {
        self.plain() && self.limit.is_none() && !self.with_ties && self.extra == 0 && !self.lifted && self.group.is_empty()
            && self.aggregates.is_empty() && self.having.is_none() && self.group_srfs.is_empty() && self.handed.is_empty()
            && self.inputs.iter().all(|i| i.system_columns() == 0) && !self.may_call() && !self.may_write_large()
    }

    /// The columns that pass, as in [`Passage`], and those that have to be
    /// read for something else.
    fn passed_columns(&self, table: &Table, bound: Option<&[Bound]>, target: &Table, read: &[bool]) -> Option<(Vec<(usize,usize)>,Vec<bool>)> {
        // What the new row takes from the list as it is, and what it computes.
        let mut used = vec![false; self.targets.len()];
        let mut taken = Vec::new();
        match bound {
            None => for n in 0..self.targets.len() { taken.push((n,n)); },
            Some(bound) => for (n,b) in bound.iter().enumerate() {
                match b.kind.column_slot() {
                    Some(from) => taken.push((from,n)),
                    None => if !mark_columns(b,&mut used) { return None; },
                }
            },
        }
        let mut own = vec![false; table.columns.len()];
        for f in &self.filter { if !mark_columns(f,&mut own) { return None; } }
        for (n,t) in self.targets.iter().enumerate() {
            if t.bound.kind.column_slot().is_some() && used.get(n) != Some(&true) { continue; }
            if !mark_columns(&t.bound,&mut own) { return None; }
        }
        let mut columns = Vec::new();
        for (from,to) in taken {
            let Some(i) = self.targets.get(from)?.bound.kind.column_slot() else { continue; };
            if read.get(to) == Some(&false) && fits(table.columns.get(i)?,target.columns.get(to)?) { columns.push((i,to)); }
            else { *own.get_mut(i)? = true; }
        }
        columns.retain(|c| own.get(c.0) == Some(&false));
        columns.sort_unstable();
        Some((columns,own))
    }
}

impl Passage<'_> {
    fn collect(&self, engine: &Execution, turn: Option<&parallel::Turn>, out: &mut Vec<Given>) -> Result<(),SqlError> {
        let db = engine.engine;
        let tx = db.tx()?;
        let mut getter = tx.getter(self.table.oid)?;
        self.path.sifted(db,self.table,false,None,|_,tid,row| {
            if turn.map_or(false,|t| t.over()) { return Ok(false); }
            db.check_cancel()?;
            if let Some(f) = &self.plan.filter { if !holds(engine,f,row,&[])? { return Ok(true); } }
            let kept = getter.keep(tid,&self.columns,row)?;
            if kept.is_none() {
                if !getter.read(tid,&[],row)? { return Err(no_transaction()); }
                self.table.complete(row);
            }
            let mut new = Row::with_capacity(self.plan.targets.len());
            for t in &self.plan.targets { new.push(eval(engine,&t.bound,row,&[])?); }
            db.memory.add(memory::row_bytes(&new).saturating_add(kept.as_ref().map_or(0,|k| k.size())))?;
            out.push((new,kept));
            Ok(true)
        })
    }
}
