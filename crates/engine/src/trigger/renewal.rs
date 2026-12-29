//! An UPDATE of many rows. Several threads find the rows and
//! make the new ones, which go on as one block of encoded bytes for each
//! thread. They are locked together, and written as one edit. Whatever looks
//! at single rows, such as a row trigger or RETURNING, goes the other way. So
//! do rows whose new keys could clash in a unique index: one by one, they show
//! which one is the first to find its key taken, or that none does.
use super::*;
use bind::Kind;
use query::parallel;
use std::collections::BTreeSet;
use store::{locks, Packed, PlainIndex, Tid, Turning};

/// Fewer rows in the table gain nothing.
const LEAST: usize = 64;
/// Fewer rows that get other keys go one by one, unless they are a good part
/// of the table: each has its own leaf of the index, and one edit for all of
/// them would copy that twice.
const TURNED: usize = 5000;
const SHARE: usize = 64;
/// So many rows are enough work for one more thread.
const HELPED: usize = 4096;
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
    /// The indexes with a column that is set.
    turns: &'a [Turning],
    /// How the rows are locked.
    mode: u8,
}

/// A CHECK constraint: its name and its condition.
pub type Check = (String,Bound);

/// A new row, and the values that the old one had in the columns that are set.
type Remade = (Row,Vec<(usize,Value)>);

/// The rows of FROM, and how to find those that go with a row.
type Joined<'a> = (&'a join::Lookup<'a>,&'a [Row]);

/// What an UPDATE needs that goes this way: the checks of the table, the new
/// values, of which those are computed that are the same for every row, and
/// the indexes in which it may change keys.
pub type Plain = (Vec<Check>,Vec<(usize,Bound)>,Vec<Turning>);

/// Locked rows that are ready to be written, or where they are if they are too
/// few for this way.
pub enum Locked { Found(Found), Made(Arc<store::Renewal>), Few(Vec<Tid>) }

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
    /// Whether an UPDATE of these columns can go this way, and leaves all keys
    /// alone.
    pub fn renews(&self, db: &Engine, table: &Table, filter: Option<&Bound>, values: &[(usize,Bound)])
        -> Result<Option<(Vec<Check>,Vec<(usize,Bound)>)>,SqlError> {
        Ok(self.rekeys(db,table,filter,values)?.filter(|p| p.2.is_empty()).map(|p| (p.0,p.1)))
    }

    /// Whether an UPDATE of these columns can go this way.
    pub fn rekeys(&self, db: &Engine, table: &Table, filter: Option<&Bound>, values: &[(usize,Bound)]) -> Result<Option<Plain>,SqlError> {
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
        let mut turns = Vec::new();
        for x in &table.indexes {
            if x.extra.access.is_some() || x.extra.predicate.is_some() || !x.extra.expressions.is_empty() || x.extra.invalid
                || x.extra.include.iter().any(|&i| set(i)) { return Ok(None); }
            if !x.keys.iter().any(|&i| set(i)) { continue; }
            // A deferrable constraint is checked row by row, some later.
            if x.unique() != x.spec.unique { return Ok(None); }
            let index = PlainIndex { index: x.oid,columns: x.keys.clone(),spec: x.spec.clone(),clash: (x.unique(),x.extra.options.nulls_equal) };
            turns.push(Turning { index,missing: x.keys.iter().map(|&i| erasing::missing(table,i)).collect() });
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
        Ok(Some((checks,values,turns)))
    }

    /// Write what `Renewal::ready` gave.
    pub fn turn(&mut self, db: &mut Engine, ready: Locked, turns: &[Turning]) -> Result<(),SqlError> {
        let new = match ready {
            Locked::Found(found) if turns.is_empty() => return self.renew(db,found),
            // With the rows that others have changed, as they are now.
            Locked::Found(found) => {
                let (table,_) = db.writer(&self.table)?;
                made(&Execution::new(db),&table,found,turns)?.ok_or_else(no_transaction)?
            }
            Locked::Made(new) => new,
            Locked::Few(_) => return Err(no_transaction()),
        };
        let (table,mut slot) = db.writer(&self.table)?;
        let (count,changed) = slot.as_mut().ok_or_else(no_transaction)?.put_renewal(table.oid,new)?;
        drop(slot);
        db.counters.updated_some(table.oid,i64::try_from(count).unwrap_or(0),i64::try_from(changed).unwrap_or(0));
        self.count = self.count.saturating_add(count);
        Ok(())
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

/// The edit that all of it makes.
fn made(engine: &Execution, table: &Table, found: Found, turns: &[Turning]) -> Result<Option<Arc<store::Renewal>>,SqlError> {
    let db = engine.engine;
    let keys = table.indexes.iter().map(|x| (x.oid,x.keys.clone())).collect();
    // A thread takes about as long to start as it does for so many rows.
    let count = found.packed.iter().fold(0usize,|n,p| n.saturating_add(p.count()));
    let crew = parallel::Crew::hired(parallel::helpers(engine,table,None).min(count / HELPED),db.settings.whole("max_parallel_workers"));
    let new = db.tx()?.renewal(table.oid,(found.packed,&found.except,found.instead),keys,turns,crew.size());
    new
}

impl<'a> Renewal<'a> {
    pub fn of(events: &'a Events, table: &'a Table, filter: Option<&'a Bound>, values: &'a [(usize,Bound)], checks: &'a [Check])
        -> Renewal<'a> {
        Renewal { table,visible: &events.visible,filter,values,checks,idle: Vec::new(),turns: &[],mode: locks::NO_KEY }
    }

    /// The rows get other keys in these indexes, and are locked like that.
    pub fn turning(self, turns: &'a [Turning], mode: u8) -> Renewal<'a> { Renewal { turns,mode,..self } }

    /// Whether so many rows are enough for new keys.
    fn pays(&self, db: &Engine, count: usize) -> Result<bool,SqlError> {
        Ok(count >= TURNED || count.saturating_mul(SHARE) >= db.tx()?.about(self.table.oid).unwrap_or(0))
    }

    /// Whether the plan knows already that there are too few.
    pub fn few(&self, db: &Engine, plan: &access::Path) -> Result<bool,SqlError> {
        match plan.reads().1 { Some(n) if !self.turns.is_empty() => Ok(!self.pays(db,n)?), _ => Ok(false) }
    }

    /// Find the rows, make the new ones and lock what they need. None if they
    /// have to go one by one.
    pub fn ready(&self, engine: &Execution, plan: &access::Path, from: Joined) -> Result<Option<Locked>,SqlError> {
        let alone = self.turns.iter().any(|t| t.index.clash.0);
        let packed = match self.find(engine,plan,from) {
            // An earlier row may find its key taken, which comes first.
            Err(e) if alone && e.code.starts_with("23") => return Ok(None),
            packed => packed?,
        };
        let count = packed.iter().fold(0usize,|n,p| n.saturating_add(p.count()));
        if !self.turns.is_empty() && !self.pays(engine.engine,count)? {
            let mut tids: Vec<Tid> = packed.iter().flat_map(Packed::tids).collect();
            tids.sort_unstable();
            return Ok(Some(Locked::Few(tids)));
        }
        let found = self.lock(engine,packed,from)?;
        if self.turns.is_empty() { return Ok(Some(Locked::Found(found))); }
        if found.instead.odd() || found.packed.iter().any(Packed::odd) { return Ok(None); }
        if !found.except.is_empty() { return Ok(if alone { None } else { Some(Locked::Found(found)) }); }
        let Some(new) = made(engine,self.table,found,self.turns)? else { return Ok(None); };
        if alone {
            let db = engine.engine;
            let ordered = plan.reads().0.is_none();
            if !db.tx()?.renewal_fits(&new,ordered)? { return Ok(None); }
            for (index,gone) in new.given_up() { erasing::give_up(db,&gone,&[index])?; }
            if !db.tx()?.claim_turned(&new,ordered)? { return Ok(None); }
        }
        Ok(Some(Locked::Made(new)))
    }

    /// Leave alone what nobody needs of the rows. `plan` doesn't read it then.
    pub fn leave(&mut self, plan: &mut access::Path) -> Result<(),SqlError> {
        // It also saves trying again to pack what can't be packed.
        if !self.table.plain().is_empty() { return Ok(()); }
        let mut read = vec![false; self.table.columns.len()];
        for b in self.filter.iter().copied().chain(self.values.iter().map(|v| &v.1)).chain(self.checks.iter().map(|c| &c.1)) {
            if !query::mark_columns(b,&mut read) { return Ok(()); }
        }
        for i in self.values.iter().map(|v| &v.0).chain(self.turns.iter().flat_map(|t| &t.index.columns)) { if let Some(r) = read.get_mut(*i) { *r = true; } }
        for (r,c) in read.iter_mut().zip(&self.table.columns) { *r |= !matches!(c.ty,Type::Text | Type::Varchar | Type::Bytea | Type::Json | Type::Jsonb); }
        let idle: Vec<bool> = read.iter().map(|r| !r).collect();
        if idle.contains(&true) && plan.only(read) { self.idle = idle; }
        Ok(())
    }

    /// Make the new row for this one and add it to `own`.
    fn put(&self, engine: &Execution, getter: &mut store::Getter, own: &mut Packed, tid: Tid, row: Row) -> Result<(),SqlError> {
        let made = self.remade(engine,row,&self.idle);
        if self.idle.is_empty() {
            return match made? { Some(new) => self.keep(engine,own,tid,&new), None => Ok(()) };
        }
        match made {
            Ok(None) => return Ok(()),
            Ok(Some(new)) => if let Some(old) = getter.stored(tid)? {
                if let Some(size) = own.splice(tid,&new.0,old,&self.idle)? {
                    let more = self.turn(own,tid,&new);
                    return engine.engine.memory.add(size.saturating_add(ENTRY).saturating_add(more));
                }
            },
            // The message may show what wasn't read.
            Err(_) => {}
        }
        let mut row = Row::new();
        if !getter.read(tid,&[],&mut row)? { return Err(no_transaction()); }
        match self.remade(engine,self.table.completed(row),&[])? { Some(new) => self.keep(engine,own,tid,&new), None => Ok(()) }
    }

    /// Encode a row, and count what it takes.
    fn keep(&self, engine: &Execution, packed: &mut Packed, tid: Tid, new: &Remade) -> Result<(),SqlError> {
        keep(engine,packed,tid,&new.0)?;
        match self.turn(packed,tid,new) { 0 => Ok(()), more => engine.engine.memory.add(more) }
    }

    /// Note the keys of a row that change. Returns what they take: the pairs of
    /// a thread are put in order and together, for the image and for the file.
    fn turn(&self, packed: &mut Packed, tid: Tid, new: &Remade) -> usize {
        if self.turns.is_empty() { return 0; }
        match packed.turn(self.turns,tid,&new.1,&new.0) { 0 => 0, size => size.saturating_mul(3).saturating_add(ENTRY) }
    }

    pub(super) fn table(&self) -> &'a Table { self.table }

    /// Put the values of the SET list into a row, which goes on with those of
    /// FROM. None if the filter is against it. The columns `idle` weren't read.
    pub(super) fn made(&self, engine: &Execution, row: Row, idle: &[bool]) -> Result<Option<Row>,SqlError> { Ok(self.remade(engine,row,idle)?.map(|r| r.0)) }

    /// The same with the values that it had in the columns that are set, if
    /// any index has one of them.
    fn remade(&self, engine: &Execution, mut row: Row, idle: &[bool]) -> Result<Option<Remade>,SqlError> {
        if let Some(f) = self.filter { if !holds(engine,f,&row,&[])? { return Ok(None); } }
        // All of them read the old row.
        let mut new = Vec::with_capacity(self.values.len());
        for (_,b) in self.values { new.push(eval(engine,b,&row,&[])?); }
        row.truncate(self.table.columns.len());
        let mut replaced = Vec::with_capacity(if self.turns.is_empty() { 0 } else { new.len() });
        for ((i,_),value) in self.values.iter().zip(new) {
            let old = std::mem::replace(row.get_mut(*i).ok_or_else(no_transaction)?,value);
            if !self.turns.is_empty() { replaced.push((*i,old)); }
        }
        let row = crate::visibility::check_row_but(self.table,row,self.visible,idle)?;
        for (name,test) in self.checks {
            if matches!(eval(engine,test,&row,&[])?,Value::Bool(false)) { return Err(engine.engine.breaks(self.table,name,&row,self.visible)); }
        }
        Ok(Some((row,replaced)))
    }

    /// The new row for the first row of FROM that goes with this one.
    fn joined(&self, engine: &Execution, row: Row, from: Joined, key: &mut Vec<u8>) -> Result<Option<Remade>,SqlError> {
        let (lookup,sources) = from;
        for source in lookup.of(engine,&row,key)?.filter_map(|n| sources.get(n)) {
            let mut input = row.clone();
            input.extend(source.iter().cloned());
            if let Some(new) = self.remade(engine,input,&[])? { return Ok(Some(new)); }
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
            own.arrange();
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
            else if let Some(new) = self.joined(engine,row,from,&mut key)? { self.keep(engine,&mut own,tid,&new)?; }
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
            next = db.tx()?.lock_free_rows(rel,&tids,next,self.mode)?;
            // What became of the row that this waits for shows below.
            if let Some(busy) = tids.get(next) { db.tx()?.lock_row(rel,*busy,self.mode,locks::WAIT,name)?; }
            next = next.saturating_add(1);
        }
        let mut key = Vec::new();
        let changed = db.tx()?.outrun(rel,&tids)?;
        for tid in changed.into_iter().filter_map(|n| tids.get(n)) {
            db.check_cancel()?;
            let now = db.tx()?.lock_row(rel,*tid,self.mode,locks::WAIT,name)?;
            let Some((at,row)) = now else { except.insert(*tid); continue; };
            let Some(row) = row else { continue; };
            except.insert(*tid);
            if let Some(new) = self.joined(engine,self.table.completed(row),from,&mut key)? { self.keep(engine,&mut instead,at,&new)?; }
        }
        Ok(Found { packed,except,instead })
    }
}

/// Encode a row, and count what it takes.
pub(super) fn keep(engine: &Execution, packed: &mut Packed, tid: Tid, row: &Row) -> Result<(),SqlError> {
    let size = packed.push(tid,row)?;
    engine.engine.memory.add(size.saturating_add(ENTRY))
}
