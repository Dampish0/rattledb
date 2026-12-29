//! An UPDATE that gives every row the same value in columns that the stored
//! rows don't have yet, since ADD COLUMN left them as they were. To the
//! statement those rows all look the same. So it is evaluated once, and the
//! value goes to the table's definition, where ADD COLUMN keeps the one that
//! they had until now. Rows that have the column already get new versions.
//! In any doubt the statement goes the ordinary way, also to fail.
use super::*;
use bind::Kind;
use renewal::Found;
use std::collections::BTreeSet;
use store::{locks, Feature, Tid};

/// In a table of fewer rows, new versions cost less than a new definition,
/// which every session has to read.
const LEAST: usize = 1000;
/// How often to try for the lock, a millisecond apart.
const TRIES: usize = 10;

/// What the statement comes to.
pub struct Fill {
    /// The new values, by column.
    values: Vec<(usize,Value)>,
    /// The new versions of the rows that have such a column.
    found: Option<Found>,
    /// How many rows have none.
    count: usize,
}

impl Events {
    /// Whether this UPDATE can go this way. Then the table is locked, and the
    /// definitions are the transaction's own from here on.
    pub fn fills(&self, db: &Engine, table: &Table, filter: Option<&Bound>, values: &[(usize,Bound)]) -> Result<Option<Fill>,SqlError> {
        let grown = table.grown();
        // This rules out nearly every other UPDATE.
        if values.is_empty() || values.iter().any(|v| v.0 < grown) { return Ok(None); }
        if !self.alike(db,table,LEAST)? { return Ok(None); }
        let mut values = values.to_vec();
        for (_,b) in values.iter_mut() { access::settle(db,b); }
        if !values.iter().all(|(_,b)| db.portable(b) && !matches!(&b.kind,Kind::Call(name,_) if name.starts_with("#ext#set")))
            || !filter.map_or(true,|f| db.portable(f)) { return Ok(None); }
        let set: BTreeSet<usize> = values.iter().map(|v| v.0).collect();
        let mut read: BTreeSet<usize> = filter.iter().copied().chain(values.iter().map(|(_,b)| b)).flat_map(constraints::references).collect();
        let Some(checks) = self.touched_checks(db,table,&set)? else { return Ok(None); };
        for (_,test) in &checks { read.extend(constraints::references(test)); }
        let Some(&low) = set.iter().chain(&read).min() else { return Ok(None); };
        if low < grown || !apart(db,table,&set) { return Ok(None); }
        // An error is one that the first row brings, or no row at all.
        let Ok(Some(new)) = shared(db,table,filter,&values,&checks,low) else { return Ok(None); };
        let last = set.iter().next_back().copied().unwrap_or(low);
        let total = db.tx()?.about(table.oid).unwrap_or(0);
        let Some(others) = db.tx()?.longer_rows(table.oid,low,total / 4)? else { return Ok(None); };
        // A row that has only some of the columns would show the new values
        // of the others, whether the filter holds for it or not.
        if last > low {
            for tid in &others {
                if db.tx()?.get(table.oid,*tid)?.map_or(true,|r| r.len() <= last) { return Ok(None); }
            }
        }
        let renewed = if others.is_empty() { None } else {
            match self.renews(db,table,filter,&values)? { Some(r) => Some(r), None => return Ok(None) }
        };
        if !self.seize(db,table)? { return Ok(None); }
        let found = match &renewed {
            Some((checks,values)) => {
                let engine = Execution::new(db);
                Some(Renewal::of(self,table,filter,values,checks).pick(&engine,&others)?)
            }
            None => None,
        };
        Ok(Some(Fill { values: new, found, count: total.saturating_sub(others.len()) }))
    }

    /// Whether this is an UPDATE that does nothing but to give rows new
    /// values, in a table of `least` rows at least that this transaction can
    /// lock and hasn't changed.
    pub(super) fn alike(&self, db: &Engine, table: &Table, least: usize) -> Result<bool,SqlError> {
        if self.op != "UPDATE" || self.route.is_some() || self.instead || self.router.is_some() || self.named != table.oid
            || self.keep.0 || self.keep.1 || self.projection.is_some() || !self.checks.is_empty() || !self.triggers.is_empty()
            || !private_ddl::lockable(table) || db.preceded(table) || !db.settled_alone(table.oid)? { return Ok(false); }
        let tx = db.tx()?;
        Ok(tx.private_writer() && tx.ssi_session().is_none() && tx.as_committed(table.oid)
            && tx.about(table.oid).unwrap_or(0) >= least && tx.may_alter(table.oid))
    }

    /// The table's CHECKs that read one of the columns `set`. None if one of
    /// them has to be tested otherwise.
    pub(super) fn touched_checks(&self, db: &Engine, table: &Table, set: &BTreeSet<usize>) -> Result<Option<Vec<renewal::Check>>,SqlError> {
        let mut checks = Vec::new();
        for rule in &table.rules {
            let constraints::Test::Check(expr) = &rule.test else { continue; };
            let test: Bound = (*self.bounds.get(db,table,rule.oid,expr)?).clone();
            if constraints::references(&test).is_disjoint(set) {
                // Rows that are against it fail in any UPDATE.
                if !rule.valid { return Ok(None); }
                continue;
            }
            if !db.portable(&test) { return Ok(None); }
            checks.push((rule.name.clone(),test));
        }
        Ok(Some(checks))
    }

    /// Lock the table, if that takes no waiting, and make its definition the
    /// transaction's own.
    pub(super) fn seize(&self, db: &Engine, table: &Table) -> Result<bool,SqlError> {
        let define = |on: bool| -> Result<(),SqlError> {
            db.batch.try_borrow_mut().map_err(|_| no_transaction())?.as_mut().ok_or_else(no_transaction)?.define_privately(on);
            Ok(())
        };
        define(true)?;
        let parts = db.parts(table);
        for n in 0..TRIES {
            if n > 0 { std::thread::sleep(std::time::Duration::from_millis(1)); }
            db.check_cancel()?;
            if db.tx()?.try_alter(table.oid,&parts,&table.name)? { return Ok(true); }
        }
        define(false)?;
        Ok(false)
    }

    /// Write what `fills` found.
    pub fn fill(&mut self, db: &mut Engine, fill: Fill) -> Result<(),SqlError> {
        // The rows first: their new versions are made with the old definition.
        if let Some(found) = fill.found { self.renew(db,found)?; }
        let mut table = db.tables.get(&self.table).ok_or_else(no_transaction)?.clone();
        let grown = table.grown();
        db.store()?.need(Feature::Fills)?;
        let xid = db.tx()?.row_xid()?;
        for (i,value) in fill.values {
            let at = i.checked_sub(grown).ok_or_else(no_transaction)?;
            *table.settings.filled.get_mut(at).ok_or_else(no_transaction)? = value;
            *table.settings.fillers.get_mut(at).ok_or_else(no_transaction)? = xid;
        }
        db.invalidate();
        table.save(db.batch.get_mut().as_mut().ok_or_else(no_transaction)?)?;
        let oid = table.oid;
        db.tables.remove(&self.table);
        db.tables.insert(table.key(),table);
        db.counters.updated_many(oid,i64::try_from(fill.count).unwrap_or(0));
        self.count = self.count.saturating_add(fill.count);
        Ok(())
    }
}

/// Whether nothing but the rows holds the values of these columns, and
/// nothing is made of them.
pub(super) fn apart(db: &Engine, table: &Table, set: &BTreeSet<usize>) -> bool {
    let reads = |b: &Bound| !constraints::references(b).is_disjoint(set);
    if table.generated.iter().any(|(i,b)| set.contains(i) || reads(b)) { return false; }
    for i in set {
        // Definitions are read before the types that users made.
        if table.columns.get(*i).map_or(true,|c| c.domain != 0 || c.generated.is_some() || !query::parallel::plain(c.ty)) { return false; }
    }
    for x in &table.indexes {
        if x.keys.iter().chain(&x.extra.include).any(|i| set.contains(i))
            || x.extra.expressions.values().chain(x.extra.predicate.iter()).any(|(_,b)| reads(b)) { return false; }
    }
    let named = |names: &[String]| names.iter().any(|n| table.column_index(n).map_or(true,|i| set.contains(&i)));
    !table.rules.iter().any(|r| matches!(&r.test,constraints::Test::Foreign(f) if named(&f.columns)))
        && !db.incoming(&table.key()).iter().any(|(_,_,f)| named(&f.keys))
}

/// The new values for a row that has only the first `low` columns. None if
/// the statement leaves such rows alone or has to refuse one.
fn shared(db: &Engine, table: &Table, filter: Option<&Bound>, values: &[(usize,Bound)], checks: &[renewal::Check], low: usize)
    -> Result<Option<Vec<(usize,Value)>>,SqlError> {
    let engine = Execution::new(db);
    // Nothing reads the columns before.
    let mut row = table.completed(vec![Value::Null; low]);
    if let Some(f) = filter { if !holds(&engine,f,&row,&[])? { return Ok(None); } }
    let mut new = Vec::with_capacity(values.len());
    for (i,b) in values {
        let column = table.columns.get(*i).ok_or_else(no_transaction)?;
        let mut value = eval(&engine,b,&row,&[])?;
        apply_modifier(&mut value,column.max_length)?;
        if column.not_null && value.is_null() || column.small && matches!(value,Value::Int4(n) if i16::try_from(n).is_err())
            || store::encode_row(std::slice::from_ref(&value))?.len() > alter::LASTING { return Ok(None); }
        new.push((*i,value));
    }
    for (i,value) in &new { *row.get_mut(*i).ok_or_else(no_transaction)? = value.clone(); }
    for (_,test) in checks { if matches!(eval(&engine,test,&row,&[])?,Value::Bool(false)) { return Ok(None); } }
    Ok(Some(new))
}

impl<'a> Renewal<'a> {
    /// Make the new versions of these rows, which nobody else can change.
    fn pick(&self, engine: &Execution, tids: &[Tid]) -> Result<Found,SqlError> {
        let db = engine.engine;
        let mut packed = store::Packed::of(&self.table().plain());
        for tid in tids {
            db.check_cancel()?;
            let row = db.tx()?.get(self.table().oid,*tid)?.ok_or_else(no_transaction)?;
            if let Some(new) = self.made(engine,self.table().completed(row),&[])? { renewal::keep(engine,&mut packed,*tid,&new)?; }
        }
        Ok(Found::of(packed))
    }
}

impl Engine {
    /// Whether a statement stands by itself, so that no other one goes on
    /// with the definitions that it found: no function called it, it's not
    /// part of a WITH, and no cursor is open. In a transaction block the
    /// table has to be the transaction's own already, or others would wait
    /// until COMMIT where PostgreSQL lets them go on.
    fn settled_alone(&self, table: u32) -> Result<bool,SqlError> {
        if self.stack.nested() || self.reading.nested || self.commanded() || self.temporary.cursors.any() { return Ok(false); }
        Ok(!self.explicit && !self.implicit_block || self.tx()?.has_alone(table))
    }
}
