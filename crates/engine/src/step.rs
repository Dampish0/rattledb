//! Statements of a transaction that are about one row by the whole of a unique
//! key, as in `UPDATE t SET n = n + $1 WHERE id = $2`. Like [`query::point`],
//! which reads such a row outside a transaction, this notes at the first
//! execution what the later ones need of the plan.
//!
//! An `Update` is only made for a table where nothing hangs on a changed row
//! but the row itself: no trigger, foreign key, policy, generated column or
//! domain, no partitions or children, and no index on a column that it sets.
//! What it sets is computed without a function or a subquery, so computing it
//! twice does no harm. That is why whatever is out of the ordinary, an error
//! among it, sends the statement the usual way, which says the rest.
//!
//! An `Insert` is the same for `INSERT INTO t VALUES (...)` with one row. Its
//! defaults may take a number from a sequence, so nothing is computed twice:
//! once it has begun, it finishes the statement or fails with its error.
use super::*;
use bind::{Bound,Kind};
use query::point::{Hit,Key,List,Point};
use store::{Seen,locks};

/// The most bytes of rows that `Engine::select_list` gathers.
const LONG: usize = 1 << 20;

pub(crate) struct Update {
    table: u32,
    index: u32,
    key: Key,
    /// The conditions of the table's CHECK constraints.
    checks: Vec<Bound>,
}

/// Whether an expression has only parts that read the row and the parameters.
fn simple(b: &Bound) -> bool {
    matches!(b.kind,Kind::Const(_) | Kind::Param(_) | Kind::NumericLiteral(_) | Kind::Column(_) | Kind::WireColumn(..) | Kind::Cast { .. }
        | Kind::Arith(..) | Kind::Neg(_) | Kind::Cmp(..) | Kind::Distinct { .. } | Kind::Concat(..) | Kind::Not(_) | Kind::And(..) | Kind::Or(..)
        | Kind::IsNull { .. } | Kind::IsBool { .. } | Kind::Case { .. } | Kind::Coalesce(_) | Kind::Extreme { .. } | Kind::NullIf { .. })
        && b.children().iter().all(|b| simple(b))
}

impl Update {
    /// The short form of a plan that has just run, if it has one.
    #[inline(never)]
    pub(crate) fn of(engine: &Engine, s: &sql::Update, filter: Option<&Bound>, values: &[(usize,Bound)]) -> Option<Update> {
        if !s.from.is_empty() || !s.returning.is_empty() || !s.handed.is_empty() || s.table.system_columns != 0 || engine.statements_active() { return None; }
        let table = engine.lookup(&s.table.name).ok()?;
        if table.oid < 16384 || counters::is_local(table.oid) || table.view.is_some() || !table.generated.is_empty()
            || table.part.key.is_some() || table.part.parent.is_some() || table.part.heirs { return None; }
        if table.columns.iter().any(|c| c.domain != 0 || matches!(c.ty.element().unwrap_or(c.ty),Type::Named(_))) { return None; }
        if engine.objects.triggers.values().any(|(t,_)| t.table_oid == table.oid) || !engine.above(table).is_empty()
            || engine.checked_keys(table,"UPDATE").ok()? || engine.protected_as(table,engine.relation_role()) { return None; }
        let set = |n: usize| values.iter().any(|(i,_)| *i == n);
        for x in &table.indexes {
            if x.extra.invalid || x.extra.access.is_some() || x.extra.predicate.is_some() || !x.extra.expressions.is_empty()
                || x.keys.iter().chain(&x.extra.include).any(|&n| n == index::EXPR || set(n)) { return None; }
        }
        if !values.iter().all(|(_,b)| simple(b)) { return None; }
        let mut checks = Vec::new();
        for rule in &table.rules {
            match &rule.test {
                constraints::Test::Check(expr) => checks.push(engine.row_check(rule.oid,table,expr).ok().filter(simple)?),
                constraints::Test::Foreign(_) => return None,
                _ => {}
            }
        }
        let types = engine.params.as_ref()?.types();
        let terms = access::terms(filter);
        let (index,key) = table.indexes.iter().find_map(|i| Some((i.oid,Key::of(engine,i,&terms,&types)?)))?;
        Some(Update { table: table.oid,index,key,checks })
    }

    /// The row that is to replace `old`. None where something is wrong with it.
    fn replacing(&self, engine: &Engine, table: &Table, values: &[(usize,Bound)], old: &Row) -> Option<Row> {
        let execution = Execution::new(engine);
        let new = engine.assigned(&execution,values,old,old).ok()?;
        let new = check_row(table,new,&Visibility::default()).ok()?;
        for b in &self.checks {
            if matches!(eval(&execution,b,&new,&[]),Err(_) | Ok(Value::Bool(false))) { return None; }
        }
        Some(new)
    }
}

/// Whether a new row of `table` needs only what `Table::insert` does.
fn plain(engine: &Engine, table: &Table) -> Option<()> {
    if table.oid < 16384 || counters::is_local(table.oid) || table.view.is_some() || !table.generated.is_empty()
        || table.part.key.is_some() || table.part.parent.is_some() { return None; }
    if engine.objects.triggers.values().any(|(t,_)| t.table_oid == table.oid) || !engine.above(table).is_empty()
        || engine.checked_keys(table,"INSERT").ok()? || engine.protected_as(table,engine.relation_role()) { return None; }
    let odd = |x: &index::Index| x.extra.invalid || x.extra.options.exclude || x.extra.options.mode.is_some()
        || x.extra.predicate.is_some() || !x.extra.expressions.is_empty();
    if table.indexes.iter().any(odd) { None } else { Some(()) }
}

/// What a kept INSERT of one row needs besides its values.
pub(crate) struct Insert {
    table: u32,
    /// The table's CHECK constraints, by name.
    checks: Vec<(String,Bound)>,
    /// The columns of an enum type, whose values are looked up.
    enums: Vec<usize>,
    /// What its errors may show.
    visible: Visibility,
    /// What RETURNING computes, and how the result describes it.
    returning: Option<(Vec<Bound>,Vec<Column>)>,
}

impl Insert {
    /// The short form of an insert of `row` that has just run, if it has one.
    #[inline(never)]
    pub(crate) fn of(engine: &Engine, s: &sql::Insert, row: &[Bound]) -> Option<Insert> {
        if s.conflict.is_some() || !s.handed.is_empty() || s.system_columns != 0 || engine.statements_active() { return None; }
        let table = engine.lookup(&s.table).ok()?;
        plain(engine,table)?;
        if row.len() != table.columns.len() || row.iter().any(Bound::can_call) { return None; }
        let mut enums = Vec::new();
        for (i,c) in table.columns.iter().enumerate() {
            if c.domain != 0 { return None; }
            if let Type::Named(id) = c.ty.element().unwrap_or(c.ty) {
                if !matches!(engine.objects.types.get(&id).map(|n| &n.kind),Some(named::Data::Enum(_))) { return None; }
                enums.push(i);
            }
        }
        let mut checks = Vec::new();
        for rule in &table.rules {
            if let constraints::Test::Check(expr) = &rule.test {
                checks.push((rule.name.clone(),engine.row_check(rule.oid,table,expr).ok().filter(|b| !b.can_call())?));
            }
        }
        let written: Vec<String> = match (&s.columns,&s.source) {
            (Some(list),_) => list.iter().map(|c| c.name.clone()).collect(),
            (None,InsertSource::Values(rows)) => table.columns.iter().take(rows.first().map_or(0,Vec::len)).map(|c| c.name.clone()).collect(),
            _ => Vec::new(),
        };
        let returning = if s.returning.is_empty() { None } else {
            let mut list = Select::default();
            list.items = s.returning.clone();
            list.from.push(sql::FromItem { first: conflict::target(s), joins: Vec::new() });
            let plan = engine.target_plan(&list,table,false).ok()?;
            if plan.system_columns() != 0 || plan.targets.iter().any(|t| t.bound.can_call()) { return None; }
            let columns = engine.result_columns(&plan);
            Some((plan.targets.into_iter().map(|t| t.bound).collect(),columns))
        };
        Some(Insert { table: table.oid,checks,enums,visible: engine.visibility(table,&written),returning })
    }
}

/// What a short update has done, or has to do.
enum Next {
    /// It is the usual way's.
    Usual,
    /// No row has the key.
    None,
    /// Whether the row has changed since the statement began, where it is,
    /// what it is to be, and its key in each index.
    Write(bool,store::Tid,Row,Vec<(u32,Row)>),
}

impl Engine {
    /// Whether a look into its image is all that the running statement needs
    /// to read a row of `table` by a key. The table is locked in `mode` then.
    fn beside(tx: &Txn, table: &Table, mode: u8) -> Result<bool,SqlError> {
        if !tx.looks_up() { return Ok(false); }
        tx.relation(table.oid,mode,locks::WAIT,&table.name)?;
        Ok(true)
    }

    fn sought(&self, index: u32, table: u32, found: usize) {
        let found = i64::try_from(found).unwrap_or(i64::MAX);
        self.counters.scan(table,Some(index),settings::micros().unwrap_or(0));
        self.counters.tuples(table,Some(index),found,found);
    }

    fn replacement(&self, step: &Update, filter: Option<&Bound>, values: &[(usize,Bound)]) -> Result<Next,SqlError> {
        let (Some(table),Some(params)) = (self.tables.of(step.table),&self.params) else { return Ok(Next::Usual); };
        let Some(key) = step.key.given(params.values()) else { return Ok(Next::Usual); };
        let tx = self.tx()?;
        if !tx.private_writer() { return Ok(Next::Usual); }
        if !Self::beside(&tx,table,locks::ROW_EXCLUSIVE)? { return Ok(Next::Usual); }
        let Some(seen) = tx.seen_by_key(table.oid,step.index,&key)? else { return Ok(Next::Usual); };
        let Some(seen): Option<Seen> = seen else {
            self.sought(step.index,table.oid,0);
            return Ok(Next::None);
        };
        self.check_cancel()?;
        // As the usual way does for an update that keeps all keys.
        let locked = tx.lock_seen(table.oid,&seen,locks::NO_KEY,locks::WAIT,&table.name)?;
        let (changed,place,old) = match locked {
            Some((id,Some(row))) => (true,Some(id),table.completed(row)),
            Some((id,None)) => (false,Some(id),table.completed(seen.row()?)),
            None => (true,None,Row::new()),
        };
        let kept = match (place,filter) {
            (None,_) => false,
            (_,Some(f)) if changed => holds(&Execution::new(self),f,&old,&[])?,
            _ => true,
        };
        let Some(place) = place.filter(|_| kept) else {
            self.sought(step.index,table.oid,1);
            return Ok(Next::None);
        };
        self.memory.add(crate::memory::row_bytes(&old).saturating_mul(2))?;
        let Some(new) = step.replacing(self,table,values,&old) else { return Ok(Next::Usual); };
        let keyed = table.keyed(self,&new)?;
        let keys = table.physical_keys(&keyed,|_| true)?;
        drop(keyed);
        self.sought(step.index,table.oid,1);
        Ok(Next::Write(changed,place,new,keys))
    }

    /// Run a kept UPDATE the short way. None if it has to go the usual one,
    /// for which this has at most taken locks that it takes as well.
    pub(crate) fn update_one(&mut self, step: &Update, filter: Option<&Bound>, values: &[(usize,Bound)]) -> Result<Option<QueryResult>,SqlError> {
        let count = match self.replacement(step,filter,values)? {
            Next::Usual => return Ok(None),
            Next::None => 0,
            Next::Write(changed,tid,row,keys) => {
                let plain = self.tables.of(step.table).map(|t| t.plain()).unwrap_or_default();
                let tx = self.batch.get_mut().as_mut().ok_or_else(no_transaction)?;
                // The place of a row that others have changed is one in a
                // newer image than the statement's.
                if changed { tx.refresh_write()?; }
                tx.keep_plain(step.table,plain);
                let now = tx.rewrite(step.table,tid,&row,keys)?;
                let near = now.0 == tid.0;
                self.counters.updated(step.table,near,near);
                1
            }
        };
        Ok(Some(QueryResult::command(format!("UPDATE {}",count))))
    }

    /// Run a kept INSERT of one row the short way, with the locks, checks and
    /// errors of the usual one and in its order. None if it has to go that
    /// one, before anything has been computed.
    pub(crate) fn insert_one(&mut self, step: &Insert, values: &[Bound]) -> Result<Option<QueryResult>,SqlError> {
        let Some(table) = self.tables.of(step.table) else { return Ok(None); };
        {
            let tx = self.tx()?;
            if !tx.private_writer() { return Ok(None); }
            tx.relation(table.oid,locks::ROW_EXCLUSIVE,locks::WAIT,&table.name)?;
        }
        self.check_cancel()?;
        let execution = Execution::new(self);
        let mut row = Row::with_capacity(values.len());
        for b in values { row.push(eval(&execution,b,&[],&[])?); }
        for &i in &step.enums {
            let (Some(v),Some(c)) = (row.get_mut(i),table.columns.get(i)) else { return Err(no_transaction()); };
            *v = self.named_value(c.ty,v)?;
        }
        let row = check_row(table,row,&step.visible)?;
        for (name,b) in &step.checks {
            if matches!(eval(&execution,b,&row,&[])?,Value::Bool(false)) { return Err(self.breaks(table,name,&row,&step.visible)); }
        }
        let keyed = table.keyed(self,&row)?;
        {
            let mut slot = self.batch.try_borrow_mut().map_err(|_|no_transaction())?;
            let tx = slot.as_mut().ok_or_else(no_transaction)?;
            tx.keep_plain(table.oid,table.plain());
            table.reserve_keys(tx,self,None,Some(&keyed))?;
            table.insert(tx,self,&keyed,&step.visible)?;
        }
        let mut result = QueryResult::command("INSERT 0 1".to_string());
        if let Some((list,columns)) = &step.returning {
            let mut given = Row::with_capacity(list.len());
            for b in list { given.push(eval(&execution,b,&row,&[])?); }
            let text = self.text_rows(columns,std::slice::from_ref(&given));
            self.memory.add(crate::memory::row_bytes(&given).saturating_add(crate::memory::text_bytes(&text)))?;
            result.columns = Some(columns.clone());
            result.rows = text;
            result.typed_rows.push(given);
        }
        Ok(Some(result))
    }

    /// Read the row of `point`, which `plan` is, in a transaction that has
    /// written. None if that takes the usual way.
    pub(crate) fn select_one(&self, plan: &query::Plan, point: &Point) -> Result<Option<QueryResult>,SqlError> {
        let (Some(table),Some(params)) = (self.tables.of(point.table()),&self.params) else { return Ok(None); };
        let row = {
            let tx = self.tx()?;
            if !tx.private_writer() { return Ok(None); }
            if !Self::beside(&tx,table,locks::ACCESS)? { return Ok(None); }
            match point.read_own(&tx,params.values()) {
                Hit::Unsure => return Ok(None),
                Hit::Nothing => None,
                Hit::Row(row) => Some(row),
            }
        };
        self.sought(point.index(),point.table(),usize::from(row.is_some()));
        let rows: Vec<Row> = row.iter().map(|r| point.values(r).cloned().collect()).collect();
        self.answer_with(plan,rows,true).map(Some)
    }

    /// The same for the rows of a list of keys.
    pub(crate) fn select_list(&self, plan: &query::Plan, list: &List) -> Result<Option<QueryResult>,SqlError> {
        let point = list.point();
        let (Some(table),Some(params)) = (self.tables.of(point.table()),&self.params) else { return Ok(None); };
        let Some(keys) = list.named(params.values()) else { return Ok(None); };
        let mut rows: Vec<Row> = Vec::new();
        {
            let tx = self.tx()?;
            if !tx.private_writer() || !Self::beside(&tx,table,locks::ACCESS)? { return Ok(None); }
            let mut bytes = 0usize;
            let found = list.read_own(&tx,keys,&mut |r| {
                let row: Row = point.values(r).cloned().collect();
                bytes = bytes.saturating_add(crate::memory::row_bytes(&row));
                rows.push(row);
                // The usual way counts the memory that more of them take.
                bytes <= LONG
            });
            if found.is_none() { return Ok(None); }
        }
        self.sought(point.index(),point.table(),rows.len());
        self.answer_with(plan,rows,true).map(Some)
    }
}
