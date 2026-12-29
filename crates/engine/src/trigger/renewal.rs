//! An UPDATE of many rows whose keys stay. Several threads find the rows and
//! make the new ones, which go on as one block of encoded bytes for each
//! thread. They are locked together, and written as one edit. Whatever looks
//! at single rows, such as a row trigger or RETURNING, goes the other way.
use super::*;
use bind::Kind;
use query::parallel;
use std::collections::BTreeSet;
use store::{locks, Packed, Tid};

/// Fewer rows in the table gain nothing.
const LEAST: usize = 64;
/// What a row takes beside its bytes.
const ENTRY: usize = 48;

/// What the statement does with a row.
pub struct Renewal<'a> {
    table: &'a Table,
    visible: &'a Visibility,
    filter: Option<&'a Bound>,
    values: &'a [(usize,Bound)],
    checks: &'a [Check],
    /// The columns with long values that nothing here reads or sets. They go
    /// into the new rows as they are stored. Empty if there are none.
    idle: Vec<bool>,
}

/// A CHECK constraint: its name and its condition.
pub type Check = (String,Bound);

/// The rows of FROM, and how to find those that go with a row.
type Joined<'a> = (&'a join::Lookup<'a>,&'a [Row]);

/// The new rows, and what waiting for others has changed about them.
pub struct Found {
    packed: Vec<Packed>,
    /// Rows that are something else by now.
    except: BTreeSet<Tid>,
    instead: Packed,
}

impl Found {
    /// Rows that nobody else could change meanwhile.
    pub(super) fn of(packed: Packed) -> Found { Found { packed: vec![packed], except: BTreeSet::new(), instead: Packed::default() } }
}

impl Events {
    /// Whether an UPDATE of these columns can go this way. Returns the checks
    /// of the table then, and the new values, of which those are computed that
    /// are the same for every row.
    pub fn renews(&self, db: &Engine, table: &Table, filter: Option<&Bound>, values: &[(usize,Bound)])
        -> Result<Option<(Vec<Check>,Vec<(usize,Bound)>)>,SqlError> {
        if self.op != "UPDATE" || self.route.is_some() || self.instead || self.partitioned() || self.named != table.oid
            || self.keep.0 || self.keep.1 || self.projection.is_some() || self.reads && !self.checks.is_empty()
            || self.triggers.iter().any(|(t,_)| t.row) || !self.simple(table) { return Ok(None); }
        let tx = db.tx()?;
        if tx.about(table.oid).unwrap_or(0) < LEAST || !tx.takes_renewal(table.oid) || db.notes(table.oid)? { return Ok(None); }
        // Its keys were checked if no transaction before this wrote them. An
        // earlier change of this one may still wait for its check.
        if self.foreign && tx.pending() { return Ok(None); }
        let mut values = values.to_vec();
        for (_,b) in values.iter_mut() { access::settle(db,b); }
        // A subscript is assigned to the value that is there.
        if !values.iter().all(|(_,b)| db.portable(b) && !matches!(&b.kind,Kind::Call(name,_) if name.starts_with("#ext#set"))) { return Ok(None); }
        if filter.map_or(false,Bound::writes_large) { return Ok(None); }
        let set = |i: usize| values.iter().any(|v| v.0 == i);
        for x in &table.indexes {
            if x.extra.access.is_some() || x.extra.predicate.is_some() || !x.extra.expressions.is_empty() || x.extra.invalid
                || x.unique() != x.spec.unique || x.keys.iter().chain(&x.extra.include).any(|&i| set(i)) { return Ok(None); }
        }
        let mut checks = Vec::new();
        let named = |names: &[String]| names.iter().any(|n| table.column_index(n).map_or(true,set));
        for rule in &table.rules {
            match &rule.test {
                constraints::Test::Check(expr) => {
                    let test: Bound = (*self.bounds.get(db,table,rule.oid,expr)?).clone();
                    if !db.portable(&test) { return Ok(None); }
                    checks.push((rule.name.clone(),test));
                }
                constraints::Test::Foreign(f) => if named(&f.columns) { return Ok(None); },
            }
        }
        if self.foreign && db.incoming(&table.key()).iter().any(|(_,_,f)| named(&f.keys)) { return Ok(None); }
        Ok(Some((checks,values)))
    }

    /// Write the rows that `Renewal::lock` gave.
    pub fn renew(&mut self, db: &mut Engine, found: Found) -> Result<(),SqlError> {
        let (table,mut slot) = db.writer(&self.table)?;
        let keys = table.indexes.iter().map(|x| (x.oid,x.keys.clone())).collect();
        let count = slot.as_mut().ok_or_else(no_transaction)?.renew_rows(table.oid,found.packed,&found.except,found.instead,keys)?;
        drop(slot);
        db.counters.updated_many(table.oid,i64::try_from(count).unwrap_or(0));
        self.count = self.count.saturating_add(count);
        Ok(())
    }
}

impl<'a> Renewal<'a> {
    pub fn of(events: &'a Events, table: &'a Table, filter: Option<&'a Bound>, values: &'a [(usize,Bound)], checks: &'a [Check])
        -> Renewal<'a> {
        Renewal { table,visible: &events.visible,filter,values,checks,idle: Vec::new() }
    }

    /// Leave alone what nobody needs of the rows. `plan` doesn't read it then.
    pub fn leave(&mut self, plan: &mut access::Path) -> Result<(),SqlError> {
        // It also saves trying again to pack what can't be packed.
        if !self.table.plain().is_empty() { return Ok(()); }
        let mut read = vec![false; self.table.columns.len()];
        for b in self.filter.iter().copied().chain(self.values.iter().map(|v| &v.1)).chain(self.checks.iter().map(|c| &c.1)) {
            if !query::mark_columns(b,&mut read) { return Ok(()); }
        }
        for (i,_) in self.values { if let Some(r) = read.get_mut(*i) { *r = true; } }
        for (r,c) in read.iter_mut().zip(&self.table.columns) { *r |= !matches!(c.ty,Type::Text | Type::Varchar | Type::Bytea | Type::Json | Type::Jsonb); }
        let idle: Vec<bool> = read.iter().map(|r| !r).collect();
        if idle.contains(&true) && plan.only(read) { self.idle = idle; }
        Ok(())
    }

    /// Make the new row for this one and add it to `own`.
    fn put(&self, engine: &Execution, getter: &mut store::Getter, own: &mut Packed, tid: Tid, row: Row) -> Result<(),SqlError> {
        let made = self.made(engine,row,&self.idle);
        if self.idle.is_empty() {
            return match made? { Some(new) => keep(engine,own,tid,&new), None => Ok(()) };
        }
        match made {
            Ok(None) => return Ok(()),
            Ok(Some(new)) => if let Some(old) = getter.stored(tid)? {
                if let Some(size) = own.splice(tid,&new,old,&self.idle)? { return engine.engine.memory.add(size.saturating_add(ENTRY)); }
            },
            // The message may show what wasn't read.
            Err(_) => {}
        }
        let mut row = Row::new();
        if !getter.read(tid,&[],&mut row)? { return Err(no_transaction()); }
        match self.made(engine,self.table.completed(row),&[])? { Some(new) => keep(engine,own,tid,&new), None => Ok(()) }
    }

    pub(super) fn table(&self) -> &'a Table { self.table }

    /// Put the values of the SET list into a row, which goes on with those of
    /// FROM. None if the filter is against it. The columns `idle` weren't read.
    pub(super) fn made(&self, engine: &Execution, mut row: Row, idle: &[bool]) -> Result<Option<Row>,SqlError> {
        if let Some(f) = self.filter { if !holds(engine,f,&row,&[])? { return Ok(None); } }
        // All of them read the old row.
        let mut new = Vec::with_capacity(self.values.len());
        for (_,b) in self.values { new.push(eval(engine,b,&row,&[])?); }
        row.truncate(self.table.columns.len());
        for ((i,_),value) in self.values.iter().zip(new) { *row.get_mut(*i).ok_or_else(no_transaction)? = value; }
        let row = crate::visibility::check_row_but(self.table,row,self.visible,idle)?;
        for (name,test) in self.checks {
            if matches!(eval(engine,test,&row,&[])?,Value::Bool(false)) { return Err(engine.engine.breaks(self.table,name,&row,self.visible)); }
        }
        Ok(Some(row))
    }

    /// The new row for the first row of FROM that goes with this one.
    fn joined(&self, engine: &Execution, row: Row, from: Joined, key: &mut Vec<u8>) -> Result<Option<Row>,SqlError> {
        let (lookup,sources) = from;
        for source in lookup.of(engine,&row,key)?.filter_map(|n| sources.get(n)) {
            let mut input = row.clone();
            input.extend(source.iter().cloned());
            if let Some(new) = self.made(engine,input,&[])? { return Ok(Some(new)); }
        }
        Ok(None)
    }

    /// Read the table and make the new rows.
    pub fn find(&self, engine: &Execution, plan: &access::Path, from: Joined) -> Result<Vec<Packed>,SqlError> {
        let alone = from.1.first().map_or(false,|s| s.is_empty()) && from.1.len() == 1;
        let shared = alone && self.filter.map_or(true,|f| engine.engine.portable(f));
        let (index,known) = plan.reads();
        let extra = if shared { parallel::helpers(engine,self.table,known) } else { 0 };
        let mut all = Vec::new();
        let divided = parallel::divided(engine,self.table,index,extra,&|e: &Execution,turn: &parallel::Turn| {
            let mut own = Packed::of(&self.table.plain());
            let tx = match e.engine.tx() { Ok(tx) => tx, Err(error) => return (Err(error),own) };
            let mut getter = match tx.getter(self.table.oid) { Ok(g) => g, Err(error) => return (Err(error),own) };
            let result = plan.sifted(e.engine,self.table,false,None,|_,tid,row| {
                if turn.over() { return Ok(false); }
                self.put(e,&mut getter,&mut own,tid,std::mem::take(row))?;
                Ok(true)
            });
            (result,own)
        },|own| { all.push(own); Ok(()) })?;
        if divided { return Ok(all); }
        let mut own = Packed::of(&self.table.plain());
        let mut key = Vec::new();
        let tx = engine.engine.tx()?;
        let mut getter = tx.getter(self.table.oid)?;
        plan.sifted(engine.engine,self.table,false,None,|_,tid,row| {
            engine.engine.check_cancel()?;
            let row = std::mem::take(row);
            if alone { self.put(engine,&mut getter,&mut own,tid,row)?; }
            else if let Some(new) = self.joined(engine,row,from,&mut key)? { keep(engine,&mut own,tid,&new)?; }
            Ok(true)
        })?;
        Ok(vec![own])
    }

    /// Lock the rows in the order of their addresses. Those that others have
    /// changed since are looked at again as they are now.
    pub fn lock(&self, engine: &Execution, packed: Vec<Packed>, from: Joined) -> Result<Found,SqlError> {
        let db = engine.engine;
        let mut tids: Vec<Tid> = Vec::with_capacity(packed.iter().fold(0usize,|n,p| n.saturating_add(p.count())));
        for some in &packed { tids.extend(some.tids()); }
        tids.sort_unstable();
        let (mut except,mut instead) = (BTreeSet::new(),Packed::of(&self.table.plain()));
        let (rel,name) = (self.table.oid,&self.table.name);
        let mut next = 0usize;
        while next < tids.len() {
            db.check_cancel()?;
            next = db.tx()?.lock_free_rows(rel,&tids,next,locks::NO_KEY)?;
            // What became of the row that this waits for shows below.
            if let Some(busy) = tids.get(next) { db.tx()?.lock_row(rel,*busy,locks::NO_KEY,locks::WAIT,name)?; }
            next = next.saturating_add(1);
        }
        let mut key = Vec::new();
        let changed = db.tx()?.outrun(rel,&tids)?;
        for tid in changed.into_iter().filter_map(|n| tids.get(n)) {
            db.check_cancel()?;
            let now = db.tx()?.lock_row(rel,*tid,locks::NO_KEY,locks::WAIT,name)?;
            let Some((at,row)) = now else { except.insert(*tid); continue; };
            let Some(row) = row else { continue; };
            except.insert(*tid);
            if let Some(new) = self.joined(engine,self.table.completed(row),from,&mut key)? { keep(engine,&mut instead,at,&new)?; }
        }
        Ok(Found { packed,except,instead })
    }
}

/// Encode a row, and count what it takes.
pub(super) fn keep(engine: &Execution, packed: &mut Packed, tid: Tid, row: &Row) -> Result<(),SqlError> {
    let size = packed.push(tid,row)?;
    engine.engine.memory.add(size.saturating_add(ENTRY))
}
