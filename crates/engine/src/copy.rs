//! COPY FROM shares INSERT constraints and one store mark across all frames.
use super::*;
use std::sync::{Arc, atomic::AtomicBool};

fn twice(name: &str) -> SqlError { SqlError::new("42701",format!("column \"{}\" specified more than once",name)) }

fn unreferenced(option: &str, name: &str) -> SqlError {
    SqlError::new("42P10",format!("{} column \"{}\" not referenced by COPY",option,name))
}

fn absent(name: &str, table: Option<&str>) -> SqlError {
    SqlError::new("42703",match table {
        Some(table) => format!("column \"{}\" of relation \"{}\" does not exist",name,table),
        None => format!("column \"{}\" does not exist",name),
    })
}

/// Which of the fields a FORCE option names.
fn forced(table: &Table, slots: &[usize], names: &Option<Vec<sql::Ident>>, option: &str) -> Result<Vec<bool>, SqlError> {
    let mut flags = vec![false; slots.len()];
    let Some(names) = names else { return Ok(flags); };
    if names.is_empty() { flags.fill(true); }
    for id in names {
        let i = table.column_index(&id.name).ok_or_else(|| absent(&id.name,Some(&table.name)))?;
        if table.columns.get(i).map_or(false,|c| c.generated.is_some()) { return Err(generated(&id.name)); }
        let flag = slots.iter().position(|&s| s == i).and_then(|f| flags.get_mut(f)).ok_or_else(|| unreferenced(option,&id.name))?;
        if *flag { return Err(twice(&id.name)); }
        *flag = true;
    }
    Ok(flags)
}

fn generated(name:&str) -> SqlError {
    SqlError::new("42P10",format!("column \"{}\" is a generated column",name))
        .with_detail("Generated columns cannot be used in COPY.".to_string())
}

/// What the binder calls the WHERE clause of COPY FROM.
pub(super) const FILTER: &str = "COPY FROM WHERE conditions";

/// What sends a COPY to the serialized path when its private write was refused.
fn refused() -> SqlError { SqlError::new("25006","cannot execute a write in a snapshot reader".to_string()) }

pub struct CopyTarget {
    mark: store::Mark,
    announced: u64,
    queued: constraint_triggers::QueueMark,
    /// The places in the statement's notifications and large objects.
    session: (crate::signals::Mark,u64),
    events: trigger::Events,
    defaults: Vec<Option<Bound>>,
    /// The defaults of the columns that the data gives, under the DEFAULT
    /// option. A column without one has none here.
    marked: Vec<Option<Bound>>,
    filter: Option<Bound>,
    /// Gives back what the notices about skipped rows take.
    _memory: crate::memory::Scope,
    pub fields: std::sync::Arc<Fields>,
    slots: Vec<usize>,
    pub invalid_field: Option<usize>,
    /// The line of the next row and its length.
    pub place: (usize,usize),
    /// How many rows there are up to the next one, and in all of the data.
    pub count: (usize,usize),
    /// What the transaction had staged when the COPY began.
    staged: usize,
    /// Whether rows are written together.
    gathers: bool,
    /// Whether an error in a key names the line without its text.
    pub bare: bool,
}

/// What a row of the data has, for whoever makes values of it, in any thread.
pub struct Fields {
    pub columns: Vec<(String, Type)>,
    pub force_null: Vec<bool>,
    pub force_not_null: Vec<bool>,
    modifiers: Vec<Option<usize>>,
    domains: Vec<u32>,
    /// Whether the data may ask for the field's default.
    marked: Vec<bool>,
}

/// What rows are made with, in any thread.
pub struct Plan {
    pub fields: Arc<Fields>,
    pub maker: crate::Maker,
}

impl Plan {
    /// Whether these would have made the same rows.
    pub fn same(&self, fields: &Fields, maker: &crate::Maker) -> bool { self.fields.same(fields) && self.maker.same(maker) }
}

/// PostgreSQL's COPY writes the rows it gathered once this much text waits.
pub const COPY_TEXT: usize = 65_535;

/// A thread is worth its start for so many pieces of the data.
const PIECES: usize = 6;

/// After so many rows a COPY knows about how much room the others take.
const TYPICAL: usize = 1000;

impl Fields {
    fn of(table: &Table, slots: &[usize], force: (Vec<bool>,Vec<bool>), marked: Vec<bool>) -> Fields {
        let columns = || slots.iter().filter_map(|&i| table.columns.get(i));
        Fields {
            columns: columns().map(|c| (c.name.clone(),c.ty)).collect(),
            force_null: force.0,
            force_not_null: force.1,
            modifiers: columns().map(|c| c.max_length).collect(),
            domains: columns().map(|c| c.domain).collect(),
            marked,
        }
    }

    /// Whether both make the same of the data. A field may have another name.
    fn same(&self, other: &Fields) -> bool {
        self.columns.iter().map(|c| c.1).eq(other.columns.iter().map(|c| c.1)) && self.force_null == other.force_null
            && self.force_not_null == other.force_not_null && self.modifiers == other.modifiers && self.domains == other.domains
            && !self.marked.contains(&true) && !other.marked.contains(&true)
    }

    /// Whether this field's text goes to `copy_row` as it is, because the
    /// type's input function needs the catalog (`oid`, `regclass`, an enum, a
    /// composite type).
    pub fn unparsed(&self,field: usize) -> bool {
        self.named(field).is_some() || self.domains.get(field).map_or(false,|&id| builtin_domains::is(id))
    }

    /// The field's type if CREATE TYPE made it, or if it is an array of such.
    fn named(&self,field: usize) -> Option<Type> {
        self.columns.get(field).map(|c| c.1).filter(|ty| matches!(ty.element().unwrap_or(*ty),Type::Named(_)))
    }

    /// A field's value with its column's length or precision applied.
    pub fn fit(&self,field: usize,mut value: Value) -> Result<Value,SqlError> {
        apply_modifier(&mut value,self.modifiers.get(field).copied().flatten())?;
        Ok(value)
    }

    /// Whether the data may ask for this field's default.
    pub fn defaulted(&self,field: usize) -> bool { self.marked.get(field) == Some(&true) }

    /// Whether any thread can make values of a row: their types need nothing
    /// of the session, and no catalog. `plain` types ask for no more.
    pub fn portable(&self) -> bool { self.columns.iter().all(|&(_,ty)| query::parallel::plain(ty)) }

    /// Whether a value of the field in the binary format is what the engine
    /// keeps, without its help.
    pub fn direct(&self) -> bool { self.portable() && self.domains.iter().all(|&id| id == 0) }

    /// The type that this field's binary form is read as.
    pub fn wire(&self,field: usize) -> u32 {
        let Some(&(_,ty)) = self.columns.get(field) else { return 0; };
        self.domains.get(field).and_then(|&id| builtin_domains::column_wire(id,ty)).unwrap_or_else(|| ty.oid())
    }
}

impl CopyTarget {
    /// The line of the row that failed, if it was read before the last one.
    pub fn failed(&self) -> Option<usize> { self.events.failed() }
}

/// COPY names no position for a table that it can't find.
fn unplaced(mut e: SqlError) -> SqlError { e.position = None; e }

/// The types whose text depends on nothing but the value and the settings:
/// boolean, bytea, the numbers, the strings, json, dates and times, uuid.
const SIMPLE: &[u32] = &[16,17,20,21,23,25,114,700,701,1042,1043,1082,1083,1114,1184,1186,1266,1700,2950,3802];
/// How many leaves of the image a part of a table has, and the most parts.
const LEAVES: usize = 16;
const MOST: usize = 16_384;

/// What COPY TO sends.
pub enum Copied {
    All(QueryResult),
    Table(CopyRows),
}

/// The rows of a stored table as one snapshot has them. They are read a part
/// at a time while they are sent, by any thread.
pub struct CopyRows {
    pub columns: Vec<Column>,
    table: Table,
    /// Where each of `columns` is in a row.
    slots: Vec<usize>,
    /// The columns of the table that are among them.
    keep: Vec<bool>,
    view: store::SnapshotGuard,
    parts: usize,
    settings: Settings,
    cancel: Option<Arc<AtomicBool>>,
}

impl CopyRows {
    /// How many parts there are. One after the other they are all rows in
    /// the order of the table.
    pub fn parts(&self) -> usize { self.parts }

    pub fn read(&self, part: usize, each: &mut dyn FnMut(&[Value]) -> Result<(),SqlError>) -> Result<(),SqlError> {
        store::Txn::part_reader(self.view.clone(),part,self.parts).visit_wanted(self.table.oid,&self.keep,|_,row| {
            params::check_cancel(self.cancel.as_deref())?;
            self.table.complete(row);
            each(row)?;
            Ok(true)
        })
    }

    /// The columns of a row in the order of `columns`.
    pub fn fields<'a>(&'a self, row: &'a [Value]) -> impl Iterator<Item=&'a Value> {
        self.slots.iter().map(move |&i| row.get(i).unwrap_or(&Value::Null))
    }

    pub fn format(&self, v: &Value) -> Option<String> { self.settings.format(v) }
}

impl Engine {
    /// The table and the columns that COPY FROM writes, or the error that it
    /// owes before it asks for data.
    fn copy_slots(&self, name: &QualifiedName, list: &Option<Vec<sql::Ident>>) -> Result<(&Table,Vec<usize>), SqlError> {
        self.known_schema(name)?;
        let table = self.writable(name).map_err(unplaced)?;
        let mut slots = Vec::new();
        if let Some(list) = list {
            for id in list {
                let i = table.column_index(&id.name).ok_or_else(|| absent(&id.name,Some(&table.name)))?;
                if table.columns.get(i).map_or(false,|c|c.generated.is_some()) { return Err(generated(&id.name)); }
                if slots.contains(&i) { return Err(twice(&id.name)); }
                slots.push(i);
            }
        } else {
            slots.extend(table.columns.iter().enumerate().filter(|(_,c)|c.generated.is_none()).map(|(i,_)|i));
        }
        self.table_right(table,"insert",&slots)?;
        if self.settings.read_only() && table.schema != temporary::TEMP {
            return Err(SqlError::new("25006","cannot execute COPY FROM in a read-only transaction".to_string()));
        }
        if self.protected(table) { return Err(SqlError::new("0A000","COPY FROM not supported with row-level security".to_string())); }
        Ok((table,slots))
    }

    /// The columns that each row of COPY FROM has a field for. All that can
    /// be wrong with the statement is reported here.
    pub fn copy_names(&mut self, name: &QualifiedName, list: &Option<Vec<sql::Ident>>, spec: &sql::CopyStatement) -> Result<Vec<String>, SqlError> {
        let (table,slots) = self.copy_slots(name,list)?;
        self.copy_filter(name,table,spec)?;
        forced(table,&slots,&spec.force_not_null,"FORCE_NOT_NULL")?;
        forced(table,&slots,&spec.force_null,"FORCE_NULL")?;
        Ok(slots.iter().filter_map(|&i| table.columns.get(i)).map(|c| c.name.clone()).collect())
    }

    fn copy_filter(&self, name: &QualifiedName, table: &Table, spec: &sql::CopyStatement) -> Result<Option<Bound>, SqlError> {
        let Some(expr) = &spec.filter else { return Ok(None); };
        let r = sql::TableRef { sample: None, column_types:Vec::new(), item_columns: Vec::new(), lateral:false, rows_from:Vec::new(), name: name.clone(), alias:None,
            function:None, derived:None, columns:Vec::new(), system_columns:0, known: Vec::new(), only: false, nested: None };
        let scope = Scope::table(table,&r)?;
        let mut binder = Binder::query(self,Some(&scope),FILTER);
        let bound = binder.bind(expr)?;
        let bound = binder.require_bool(bound,"WHERE")?;
        let read = constraints::references(&bound);
        if let Some(c) = read.iter().filter_map(|&i| table.columns.get(i)).find(|c| c.generated.is_some()) {
            return Err(SqlError::new("42P10","generated columns are not supported in COPY FROM WHERE conditions".to_string())
                .with_detail(format!("Column \"{}\" is a generated column.",c.name)));
        }
        Ok(Some(bound))
    }

    /// The columns that COPY TO quotes in every row.
    pub fn copy_quoted(&self, spec: &sql::CopyStatement, columns: &[Column]) -> Result<Vec<bool>, SqlError> {
        let mut quoted = vec![false; columns.len()];
        let Some(names) = &spec.force_quote else { return Ok(quoted); };
        if names.is_empty() { quoted.fill(true); }
        let table = match &spec.source {
            sql::CopySource::Table(name,_) => Some(self.lookup(name)?),
            sql::CopySource::Query(_) | sql::CopySource::Change(_) => None,
        };
        for id in names {
            if let Some(table) = table {
                let c = table.column_index(&id.name).and_then(|i| table.columns.get(i)).ok_or_else(|| absent(&id.name,Some(&table.name)))?;
                if c.generated.is_some() { return Err(generated(&id.name)); }
            }
            let slot = columns.iter().position(|c| c.name == id.name).and_then(|i| quoted.get_mut(i))
                .ok_or_else(|| if table.is_some() { unreferenced("FORCE_QUOTE",&id.name) } else { absent(&id.name,None) })?;
            if *slot { return Err(twice(&id.name)); }
            *slot = true;
        }
        Ok(quoted)
    }

    /// Tells the client about rows that ON_ERROR ignore leaves out. Each
    /// counts as memory of the statement, which holds them until it ends.
    pub fn copy_notice(&self, message: String, context: Option<String>) -> Result<(), SqlError> {
        if !self.settings.hears("NOTICE") { return Ok(()); }
        let text = message.len().saturating_add(context.as_ref().map_or(0,|c| c.len()));
        self.memory.keep(text.saturating_add(std::mem::size_of::<SqlError>()).saturating_add(64))?;
        let mut error = SqlError::new("00000",message);
        error.context = context;
        self.inform(error);
        Ok(())
    }

    pub fn copy_target(&mut self, name: &QualifiedName, list: &Option<Vec<sql::Ident>>, spec: &sql::CopyStatement) -> Result<CopyTarget, SqlError> {
        let (table,slots) = self.copy_slots(name,list)?;
        let filter = self.copy_filter(name,table,spec)?;
        let force_null = forced(table,&slots,&spec.force_null,"FORCE_NULL")?;
        let force_not_null = forced(table,&slots,&spec.force_not_null,"FORCE_NOT_NULL")?;
        let mut marked = Vec::new();
        if spec.default.is_some() {
            for c in slots.iter().filter_map(|&i| table.columns.get(i)) {
                let b = self.column_default(c)?;
                marked.push(if matches!(b.kind,Kind::Const(Value::Null)) { None } else { Some(b) });
            }
        }
        let mut defaults = Vec::new();
        for (i,c) in table.columns.iter().enumerate() {
            defaults.push(if slots.contains(&i) { None } else { Some(self.column_default(c)?) });
        }
        let fields = Fields::of(table,&slots,(force_null,force_not_null),marked.iter().map(|d| d.is_some()).collect());
        let written:Vec<_>=slots.iter().filter_map(|&i|table.columns.get(i)).map(|c|c.name.clone()).collect();
        let mark = self.tx()?.mark();
        let staged = self.tx()?.staged_bytes();
        let announced = exclusion::mark(self);
        let queued = self.timing.queue_mark();
        let session = (self.temporary.signals.mark(),self.temporary.large.mark());
        self.dirty = true;
        // A BEFORE STATEMENT trigger may have written before it failed, or
        // caught the refusal of a write.
        let events = match self.writing(false,|db| db.events(name, "INSERT", &written)) {
            Ok(events) if !self.snapshot_denied() => events,
            result => {
                self.undo_copy(mark,announced,queued,session)?;
                return Err(result.err().unwrap_or_else(refused));
            }
        };
        let settled = defaults.iter().chain(&marked).chain(std::iter::once(&filter)).flatten().all(|b| trigger::settled(b));
        let gathers = settled && events.gathers(self)?;
        let bare = gathers || events.scatters();
        let fields = std::sync::Arc::new(fields);
        Ok(CopyTarget { place: (0,0), count: (0,0), staged, gathers, bare, mark, announced, queued, session, events, defaults, marked, filter, _memory: crate::memory::scope(&self.memory), fields, slots,invalid_field: None })
    }

    /// How other threads can make rows of this COPY ready to be written, if
    /// nothing has to look at them one by one.
    pub fn copy_maker(&self, target: &CopyTarget) -> Result<Option<crate::Maker>, SqlError> {
        if !target.gathers || target.filter.is_some() || !target.fields.direct() || target.fields.marked.contains(&true) { return Ok(None); }
        target.events.maker(self,&target.slots,&target.defaults)
    }

    /// How rows of a COPY FROM can be made ready while its data still comes,
    /// and what they are. It only looks. Whether the rows can be used shows
    /// when the COPY has its table: see `Plan::same`.
    pub fn copy_early(&self, name: &QualifiedName, list: &Option<Vec<sql::Ident>>, spec: &sql::CopyStatement)
        -> Result<Option<Plan>, SqlError> {
        if spec.ignore || spec.filter.is_some() || spec.default.is_some() { return Ok(None); }
        let (table,slots) = self.copy_slots(name,list)?;
        if table.view.is_some() || self.objects.triggers.values().any(|(t,_)| t.table_oid == table.oid && t.row) { return Ok(None); }
        let mut defaults = Vec::new();
        for (i,c) in table.columns.iter().enumerate() {
            defaults.push(if slots.contains(&i) { None } else { Some(self.column_default(c)?) });
        }
        let fields = Fields::of(table,&slots,(forced(table,&slots,&spec.force_null,"FORCE_NULL")?,
            forced(table,&slots,&spec.force_not_null,"FORCE_NOT_NULL")?),Vec::new());
        if !fields.direct() { return Ok(None); }
        Ok(crate::Maker::of(table,&slots,&defaults)?.map(|maker| Plan { fields: Arc::new(fields),maker }))
    }

    /// Has a COPY FROM of about `size` bytes write whole pages, if the table
    /// and the transaction allow it.
    pub fn copy_layer(&self, target: &CopyTarget, maker: &mut crate::Maker, size: usize) -> Result<(), SqlError> {
        maker.lay_by(target.events.layer(self,size)?);
        Ok(())
    }

    /// The threads that may help a COPY FROM of so many pieces. They make the
    /// pages of rows that are ready, too.
    pub fn copy_helpers(&mut self, target: &CopyTarget, pieces: usize) -> Result<crate::Crew, SqlError> {
        let worth = if target.fields.portable() { pieces / PIECES } else { 0 };
        let crew = crate::Crew::hired(worth.min(self.settings.whole("max_parallel_workers_per_gather")),self.settings.whole("max_parallel_workers"));
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.helpers = crew.size();
        Ok(crew)
    }

    /// Writes rows that are ready. False if they have to go one by one, and
    /// then nothing has been written. `count` is as in `CopyTarget`.
    pub fn copy_ready(&mut self, target: &mut CopyTarget, ready: crate::Ready, count: (usize,usize)) -> Result<bool, SqlError> {
        if !target.events.write_ready(self,ready)? { return Ok(false); }
        if self.snapshot_denied() { return Err(refused()); }
        if count.0 >= TYPICAL { self.tx()?.foresee(target.staged,count.0,count.1)?; }
        Ok(true)
    }

    /// Roll back every frame, including writes already evicted from the pool.
    pub fn rollback_copy(&mut self, target: &CopyTarget) -> Result<(), SqlError> {
        self.undo_copy(target.mark,target.announced,target.queued,target.session)
    }

    fn undo_copy(&mut self, mark: store::Mark, announced: u64, queued: constraint_triggers::QueueMark,
        session: (crate::signals::Mark,u64)) -> Result<(), SqlError> {
        let tx = self.tx()?;
        let private = tx.read_view() && !tx.defining();
        drop(tx);
        self.stale |= !private;
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.rollback_to(mark)?;
        exclusion::rewind(self,announced);
        self.timing.rewind_queue(queued);
        self.temporary.signals.rewind(session.0);
        self.temporary.large.rewind(session.1);
        self.memory.clear();
        Ok(())
    }

    /// Writes a row, unless the WHERE clause or a trigger drops it. A field
    /// that is `None` gets its column's default.
    pub fn copy_row(&mut self, target: &mut CopyTarget, values: Vec<Option<Value>>) -> Result<bool, SqlError> {
        self.check_cancel()?;
        self.copy_settle()?;
        let mut row = vec![Value::Null; target.defaults.len()];
        let mut open = Vec::new();
        for (field,(&i, value)) in target.slots.iter().zip(values).enumerate() {
            let Some(mut value) = value else {
                open.push((field,i));
                continue;
            };
            if let Some(ty) = target.fields.named(field) {
                target.invalid_field = Some(field);
                value = self.named_value(ty,&value)?;
                target.invalid_field = None;
            }
            if let Some(&id) = target.fields.domains.get(field) {
                if id != 0 {
                    target.invalid_field = Some(field);
                    if builtin_domains::is(id) {
                        let array = target.fields.columns.get(field).map_or(false,|(_,ty)| ty.element().is_some());
                        value = self.builtin_value(id,array,&value)?;
                    } else {
                        self.check_domain(id,&value)?;
                    }
                    target.invalid_field = None;
                }
            }
            if let Some(slot) = row.get_mut(i) { *slot = value; }
        }
        // A field's error comes before the defaults, whose functions may have
        // effects.
        for (slot, default) in row.iter_mut().zip(&target.defaults) {
            if let Some(b) = default { *slot = eval(&Execution::new(self), b, &[], &[])?; }
        }
        for (field,i) in open {
            if let (Some(slot),Some(Some(b))) = (row.get_mut(i),target.marked.get(field)) { *slot = eval(&Execution::new(self), b, &[], &[])?; }
        }
        if let Some(b) = &target.filter {
            if !holds(&Execution::new(self),b,&row,&[])? {
                return if self.snapshot_denied() { Err(refused()) } else { Ok(false) };
            }
        }
        let (line,size) = target.place;
        let written = if target.gathers { target.events.gather(self,line,size,(crate::trigger::COPY_ROWS,COPY_TEXT),(row,None))? } else { target.events.write(self,None,None,Some(row))? };
        // A trigger may have caught the refusal.
        if self.snapshot_denied() { return Err(refused()); }
        let (done,all) = target.count;
        if done >= TYPICAL && !target.events.waits() { self.tx()?.foresee(target.staged,done,all)?; }
        Ok(written)
    }

    /// Index entries of ready rows may still wait.
    fn copy_settle(&mut self) -> Result<(),SqlError> {
        match self.batch.get_mut() { Some(tx) => tx.settle_pairs(),None => Ok(()) }
    }

    pub fn copy_finish(&mut self, target: &mut CopyTarget) -> Result<(),SqlError> {
        self.copy_settle()?;
        target.events.flush(self)?;
        if let Some(tx) = self.batch.get_mut() { tx.helpers = 0; }
        target.events.fire(self)?;
        if self.snapshot_denied() { return Err(refused()); }
        self.memory.clear();
        Ok(())
    }

    /// Run the statement of a COPY (INSERT … RETURNING …) TO.
    pub(super) fn copy_change(&mut self, statement: &Statement) -> Result<QueryResult, SqlError> {
        let body = match statement { Statement::With(_, body) => body, other => other };
        let returns = match body {
            Statement::Insert(s) => !s.returning.is_empty(),
            Statement::Update(s) => !s.returning.is_empty(),
            Statement::Delete(s) => !s.returning.is_empty(),
            Statement::Merge(s) => !s.returning.is_empty(),
            _ => true,
        };
        self.check_rules_in_copy(body, returns)?;
        if !returns { return Err(SqlError::new("0A000", String::from("COPY query must have a RETURNING clause"))); }
        self.run(statement)
    }

    /// Convert table COPY TO to a projection, preserving order and column names.
    /// The binary format needs the values too. A table that is stored as it
    /// is shown isn't read yet.
    pub fn copy_source(&self, source: &sql::CopySource, binary: bool) -> Result<Copied, SqlError> {
        match source {
            sql::CopySource::Query(q) => self.select_as(q,binary).map(Copied::All),
            sql::CopySource::Change(_) => Err(SqlError::new("0A000", String::from("statement needs a session"))),
            sql::CopySource::Table(name, list) => {
                self.known_schema(name)?;
                let only = self.lookup(name).map_err(unplaced)?.part.heirs;
                let mut query = Select::default();
                let first = sql::TableRef { sample: None, column_types:Vec::new(), item_columns: Vec::new(), lateral: false, rows_from: Vec::new(), function: None, name: name.clone(), alias: None, columns: Vec::new(), derived: None, system_columns:0, known: Vec::new(), only, nested: None };
                query.from.push(sql::FromItem { first, joins: Vec::new() });
                let table = self.lookup(name)?;
                if table.part.key.is_some() {
                    let mut e = SqlError::new("42809",format!("cannot copy from partitioned table \"{}\"",table.name));
                    e.hint = Some("Try the COPY (SELECT ...) TO variant.".to_string());
                    return Err(e);
                }
                if let Some(list) = list {
                    let mut seen = BTreeSet::new();
                    for id in list {
                        if table.columns.iter().any(|c|c.name==id.name && c.generated.is_some()) { return Err(generated(&id.name)); }
                        if !seen.insert(id.name.clone()) {
                            return Err(twice(&id.name));
                        }
                        let kind = ExprKind::Column { table: None, name: id.name.clone() };
                        let expr = sql::Expr { kind, position: id.position, height: 1 };
                        query.items.push(SelectItem::Expr { expr, alias: None });
                    }
                } else {
                    for c in table.columns.iter().filter(|c|c.generated.is_none()) {
                        let kind = ExprKind::Column { table:None,name:c.name.clone() };
                        let expr = sql::Expr { kind,position:name.position,height:1 };
                        query.items.push(SelectItem::Expr {expr,alias:None});
                    }
                }
                // As in `select_as`.
                let _memory = memory::scope(&self.memory);
                let plan = self.plan(&query,None,None)?;
                if let Some(rows) = self.copy_rows(&plan)? { return Ok(Copied::Table(rows)); }
                self.select_by(&plan,binary).map(Copied::All)
            }
        }
    }

    /// The rows of this plan, if they are those of a stored table and their
    /// columns print without knowing more than the settings.
    fn copy_rows(&self, plan: &query::Plan) -> Result<Option<CopyRows>, SqlError> {
        let columns = self.result_columns(plan);
        if !columns.iter().all(|c| SIMPLE.contains(&c.type_oid)) { return Ok(None); }
        let engine = crate::Execution::new(self);
        let Some((table,slots)) = plan.stored_columns(&engine)? else { return Ok(None); };
        let view = {
            let tx = self.tx()?;
            tx.read_relation(table.oid)?;
            tx.seen_from()?
        };
        let Some(view) = view else { return Ok(None); };
        let keep = (0..table.columns.len()).map(|n| slots.contains(&n)).collect();
        // Large enough to be worth a turn, small enough to wait in memory.
        let parts = (view.leaf_count(table.oid) / LEAVES).clamp(1,MOST);
        self.counters.scan(table.oid,None,crate::settings::micros().unwrap_or(0));
        Ok(Some(CopyRows { columns,table: table.clone(),slots,keep,view,parts,settings: self.settings.clone(),cancel: self.cancel.clone() }))
    }

    /// The threads that may help to send these rows.
    pub fn copy_senders(&self, rows: &CopyRows) -> crate::Crew {
        crate::Crew::hired(query::parallel::helpers(&crate::Execution::new(self),&rows.table,None),self.settings.whole("max_parallel_workers"))
    }

    /// Tells the statistics how many rows were read.
    pub fn copy_sent(&self, rows: &CopyRows, count: usize) {
        self.counters.tuples(rows.table.oid,None,i64::try_from(count).unwrap_or(i64::MAX),0);
    }
}
