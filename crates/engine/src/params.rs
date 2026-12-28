//! Parse analysis shares a parameter type vector between all binders in a
//! statement (including subqueries). Execute supplies values separately.
use super::*;
use std::sync::{Arc, Mutex};
use std::sync::atomic::AtomicBool;

pub(super) struct Parameters {
    oids: Mutex<Vec<u32>>,
    values: Vec<Value>,
    /// How many of them `$n` may name, where that's known.
    count: Option<usize>,
    /// Where the statement's plan is, or goes. The statement that takes it is
    /// the one that these are for, not one inside of it.
    kept: Option<Arc<Kept>>,
    /// The values are the engine's own already, of types that nobody defined.
    ready: bool,
}

/// The plan of a prepared statement, from one execution to the next. Its owner
/// starts a new one when definitions, the settings or the user change.
#[derive(Default)]
pub struct Kept {
    holds: Mutex<Holds>,
    /// Whether the plan is the read of one row by its key, once it has run.
    point: std::sync::OnceLock<Option<crate::query::point::Point>>,
    /// Whether it is the read of rows by a list of keys, once it has run.
    list: std::sync::OnceLock<Option<crate::query::point::List>>,
    /// Whether it is an update of one row by its key, once it has run.
    update: std::sync::OnceLock<Option<crate::step::Update>>,
    /// Whether it is an insert of one row that nothing else hangs on, once it
    /// has run.
    insert: std::sync::OnceLock<Option<crate::step::Insert>>,
}

#[derive(Default, Clone)]
enum Holds {
    #[default]
    Empty,
    Plan(Arc<functions_user::Prepared>),
    /// Every execution has to bind the statement itself.
    Unfit,
}

impl Kept {
    /// Whether the plan can serve again, as far as is known.
    pub fn lasts(&self) -> bool { !matches!(*self.slot(),Holds::Unfit) }

    fn slot(&self) -> std::sync::MutexGuard<'_,Holds> { self.holds.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Find out once whether the plan, which has just run, reads one row.
    fn note(&self, engine: &Engine) {
        if self.point.get().is_some() { return; }
        let Holds::Plan(plan) = self.slot().clone() else { return; };
        if let functions_user::Prepared::Update(s,filter,values) = &*plan {
            self.update.get_or_init(|| crate::step::Update::of(engine,s,filter.as_ref(),values));
        }
        if let functions_user::Prepared::Insert(s,InsertPlan::Values(rows)) = &*plan {
            self.insert.get_or_init(|| match rows.as_slice() { [row] => crate::step::Insert::of(engine,s,row), _ => None });
        }
        self.point.get_or_init(|| match &*plan {
            functions_user::Prepared::Select(plan) => crate::query::point::Point::of(engine,plan),
            _ => None,
        });
        if let (functions_user::Prepared::Select(plan),None) = (&*plan,self.point()) {
            self.list.get_or_init(|| crate::query::point::List::of(engine,plan));
        }
    }

    /// Give up what the next execution finds out again.
    pub fn slim(&mut self) {
        self.point = Default::default();
        self.list = Default::default();
        self.update = Default::default();
        self.insert = Default::default();
    }

    /// The plan as the read of one row, if it has run and is that.
    pub fn point(&self) -> Option<&crate::query::point::Point> { self.point.get().and_then(Option::as_ref) }

    /// The plan as the read of rows by a list of keys, if it has run and is that.
    pub fn list(&self) -> Option<&crate::query::point::List> { self.list.get().and_then(Option::as_ref) }

    /// Whether it has run and is the update of one row by its key.
    pub fn updates_one(&self) -> bool { matches!(self.update.get(),Some(Some(_))) }

    /// Whether it has run and is a plain insert of one row.
    pub fn inserts_one(&self) -> bool { matches!(self.insert.get(),Some(Some(_))) }
}

#[derive(Clone)]
pub struct Description {
    pub parameters: Vec<u32>,
    pub columns: Option<Vec<Column>>,
}

/// The two extra wire types use wider engine values until the corresponding
/// column types land. Their wire widths must survive a direct projection.
pub(super) fn wire_alias(name: &str) -> Option<u32> {
    match name {
        "oid" => Some(26),
        "name" => Some(19),
        _ => None,
    }
}

fn parameter_oid(t: &sql::TypeName) -> Result<u32, SqlError> {
    if let Some(oid) = wire_alias(&t.name) { return Ok(oid); }
    Ok(resolve_type(t)?.0.oid())
}

pub fn parameter_type(oid: u32) -> Result<Type, SqlError> {
    Ok(match oid {
        0 | 705 => Type::Unknown,
        16 => Type::Bool,
        // The vectors are read from their text.
        22 | 30 => Type::Text,
        oid if crate::builtin_domains::is_wire(oid) => match crate::builtin_domains::of_wire(oid) {
            Some((id,array)) => crate::builtin_domains::base(id,array),
            None => Type::Int8,
        },
        20 => Type::Int8,
        23 => Type::Int4,
        25 => Type::Text,
        701 => Type::Float8,
        1042 => Type::Bpchar,
        1043 => Type::Varchar,
        _ => Type::extended(oid).ok_or_else(|| SqlError::new("42704", format!("type with OID {} does not exist", oid)))?,
    })
}

pub(super) fn missing(n: usize, pos: usize) -> SqlError {
    SqlError::at("42P02", format!("there is no parameter ${}", n), pos)
}

pub(super) fn check_cancel(flag: Option<&AtomicBool>) -> Result<(), SqlError> {
    if flag.map_or(false, |f| f.load(std::sync::atomic::Ordering::Relaxed)) {
        return Err(SqlError::new("57014", String::from("canceling statement due to user request")));
    }
    Ok(())
}

impl Parameters {
    pub(super) fn new(oids: Vec<u32>, values: Vec<Value>) -> Parameters {
        Parameters { oids: Mutex::new(oids), values, count: None, kept: None, ready: false }
    }

    /// The same for another engine.
    pub(super) fn copy(&self) -> Parameters {
        let oids = self.oids.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Parameters { oids: Mutex::new(oids), values: self.values.clone(), count: self.count, kept: None, ready: self.ready }
    }

    /// Only the first `n` are for `$n`.
    pub(super) fn counted(mut self, n: usize) -> Parameters {
        self.count = Some(n);
        self
    }

    /// Say that every value that will be read can be taken as it is.
    pub(super) fn readied(&mut self) { self.ready = true; }

    /// Give the parameter `$i+1`, if there is one, another value.
    pub(super) fn set(&mut self, i: usize, value: Value) {
        if let Some(v) = self.values.get_mut(i) { *v = value; }
    }

    pub(super) fn values(&self) -> &[Value] { &self.values }

    pub(super) fn types(&self) -> Vec<u32> { self.oids.lock().unwrap_or_else(|e| e.into_inner()).clone() }

    /// The type of `$i+1`.
    pub(super) fn oid(&self, i: usize) -> Option<u32> {
        self.oids.lock().unwrap_or_else(|e| e.into_inner()).get(i).copied()
    }
}

/// Only relation definitions are needed for Parse. A client can prepare
/// synchronously while another connection has an open write transaction.
pub struct Schema(pub(super) Engine);

impl Schema {
    /// Check the configuration that a login's settings name, against this database.
    pub fn login_configuration(&self, settings: &mut Settings) -> Result<(), SqlError> {
        self.0.login_configuration(settings)
    }

    /// A connection owns all mutable execution state. Only committed
    /// definitions and the handles to shared services cross this boundary.
    pub fn session(&self, store: Store, node: Arc<repl::Node>) -> Engine {
        let mut db = self.0.schema().0;
        db.counters.set_database(store.space());
        db.store = Some(store);
        db.replication = Some(node);
        db.session_stack();
        db
    }

    /// Resolve zone-sensitive literals under the caller's settings even
    /// when Parse uses a catalog snapshot shared across connections.
    pub fn describe_in(&mut self, stmt: &Statement, declared: &[u32], settings: &Settings) -> Result<Description,SqlError> {
        self.0.settings = settings.clone();
        self.0.refresh_identity()?;
        self.describe(stmt,declared)
    }

    pub fn describe(&mut self, stmt: &Statement, declared: &[u32]) -> Result<Description, SqlError> {
        self.0.describe(stmt, declared)
    }
}

impl Engine {
    /// Publish at DDL commit. No row or index contents enter this snapshot.
    pub fn schema(&self) -> Schema {
        Schema(Engine { temporary: Temporary::default(),returned: RefCell::default(),frames: Default::default(),engine_checks: RefCell::default(),edits: 0,reading: Default::default(),view_depth: std::cell::Cell::new(0),tallies: Default::default(),view_role: std::cell::Cell::new(None),cleared: std::cell::Cell::new(false),path: RefCell::default(),
            defining_view: std::cell::Cell::new(false),failed_build: None,exports: None,bindings: RefCell::new(None),literals:RefCell::new(None),reach: RefCell::default(),subplans: std::cell::Cell::new(0),momentary: std::cell::Cell::new(false),
            settings: Settings::new(""), tx_start: 0, stmt_start: 0,
            patterns: Mutex::new(regex::Cache::new(32)), zone_memo: Mutex::new(None),
            spaces: self.spaces.clone(), virtuals: self.virtuals.clone(), started: self.started,
            tables: self.tables.clone(), objects: self.objects.clone(), store: None, replication: None, reserved: self.reserved.clone(), admin: false, changed_catalog:false, counters: self.counters.share(), sequencer: None, manager: None, batch: RefCell::new(None), changes:RefCell::new(changes::Changes::default()),images:RefCell::default(),journal:Default::default(),transitions:Default::default(),event: None,timing:constraints::Timing::default(),savepoints: Vec::new(), explicit: false, implicit_block: false,
            runtime: functions_user::Runtime::default(), stack: functions_user::CallStack::default(), locals: functions_user::Locals::default(), sql_arguments: false, plans: Plans::default(),
            stale: false, dirty: false, params: None, cancel: None, memory: Default::default(),
        })
    }

    pub fn set_cancel(&mut self, flag: Option<Arc<AtomicBool>>) { self.cancel = flag; }

    /// Fail if reading `s` as a value of type `ty` would take more memory than
    /// the statement may have. The readers work in one go, so ask before.
    pub(super) fn weigh_text(&self, ty: Type, s: &str) -> Result<(), SqlError> {
        self.room(memory::read_bytes(ty, s))
    }

    /// The same for a function that splits a text.
    pub(super) fn weigh_call(&self, name: &str, a: &[Value]) -> Result<(), SqlError> {
        self.room(memory::split_bytes(name, a))
    }

    fn room(&self, bytes: usize) -> Result<(), SqlError> {
        if bytes == 0 { return Ok(()); }
        self.check_cancel()?;
        let mark = self.memory.mark();
        self.memory.add(bytes)?;
        self.memory.release(mark);
        Ok(())
    }

    /// The same for the tree of a JSON text.
    pub(super) fn weigh_json(&self, s: &str) -> Result<(), SqlError> { self.weigh_text(Type::Jsonb, s) }

    pub fn check_cancel(&self) -> Result<(), SqlError> {
        if self.settings.expired()? {
            if let Some(flag) = &self.cancel { flag.store(true, std::sync::atomic::Ordering::Relaxed); }
            return Err(SqlError::new("57014", "canceling statement due to statement timeout".to_string()));
        }
        check_cancel(self.cancel.as_deref())
    }

    pub(super) fn result_type(&self, b: &Bound) -> (u32, i16) {
        let own = self.type_oid(b.ty);
        if let Some(t) = self.objects.types.get(&own) {
            if matches!(t.kind,named::Data::Enum(_)) { return (own,4); }
        }
        if matches!(&b.kind, Kind::Call(name,_) if matches!(name.as_str(),"setseed"|"pg_sleep"|"pg_stat_reset"|"pg_stat_clear_snapshot"|"pg_stat_force_next_flush"|"pg_stat_reset_single_table_counters"|"pg_stat_reset_shared"|"brin_desummarize_range")) { return (2278,4); }
        if matches!(&b.kind, Kind::Call(name,_) if crate::signals::void(name) || matches!(name.as_str(),"lo_put" | "pg_sleep_for" | "pg_sleep_until")) { return (2278,4); }
        if let Kind::User(oid, _) = b.kind {
            if self.objects.functions.get(&oid).map_or(false, |f| f.outputs.is_empty()) { return (2278, 4); }
        }
        if let Some(oid) = b.wire() {
            return (oid,if crate::builtin_domains::is_wire(oid) { crate::builtin_domains::size(oid) } else { -1 });
        }
        if let Kind::Param(n) = b.kind {
            if let Some(p) = &self.params {
                let oids = p.oids.lock().unwrap_or_else(|e| e.into_inner());
                match oids.get(n.saturating_sub(1)).copied() {
                    Some(oid) if crate::builtin_domains::is_wire(oid) => return (oid,crate::builtin_domains::size(oid)),
                    _ => {}
                }
            }
        }
        (own, b.ty.size())
    }

    /// The parameter that a statement writes as `$n`.
    pub(super) fn numbered_parameter(&self, n: usize, pos: usize) -> Result<Bound, SqlError> {
        if self.params.as_ref().and_then(|p| p.count).is_some_and(|count| n > count) { return Err(missing(n,pos)); }
        self.parameter(n,pos)
    }

    pub(super) fn parameter(&self, n: usize, pos: usize) -> Result<Bound, SqlError> {
        let p = self.params.as_ref().ok_or_else(|| missing(n,pos))?;
        let i = n.checked_sub(1).filter(|_| n <= 65535).ok_or_else(|| missing(n,pos))?;
        let mut oids = p.oids.lock().unwrap_or_else(|e| e.into_inner());
        if n > oids.len() { oids.resize(n, 0); }
        let oid = *oids.get(i).ok_or_else(|| missing(n,pos))?;
        let ty = match self.user_parameter(oid) { Some((ty,_)) => ty, None => parameter_type(oid)? };
        Ok(Bound::new(Kind::Param(n),ty,pos))
    }

    pub(super) fn infer(&self, n: usize, oid: u32, pos: usize) -> Result<(), SqlError> {
        let p = self.params.as_ref().ok_or_else(|| missing(n,pos))?;
        let mut oids = p.oids.lock().unwrap_or_else(|e| e.into_inner());
        let slot = oids.get_mut(n.saturating_sub(1)).ok_or_else(|| missing(n,pos))?;
        if *slot != 0 && *slot != 705 && *slot != oid {
            return Err(SqlError::at("42P08", format!("inconsistent types deduced for parameter ${}", n), pos));
        }
        *slot = oid;
        Ok(())
    }

    /// Give parameters of unknown type in a call of a built-in function the
    /// types that it declares there. Of several, `text` goes first, as for
    /// PostgreSQL; others stay unknown.
    pub(super) fn type_arguments(&self, name: &str, args: &mut [Bound]) -> Result<(), SqlError> {
        let open = |b: &Bound| if b.ty == Type::Unknown { match b.kind { Kind::Param(n) => Some(n), _ => None } } else { None };
        if !args.iter().any(|b| open(b).is_some()) { return Ok(()); }
        let Some(forms) = syscat::signatures::FUNCTIONS.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')) else { return Ok(()); };
        let forms: Vec<Vec<u32>> = forms.split(' ').filter_map(|f| f.split(':').next())
            .map(|f| f.split(',').filter_map(|t| t.parse().ok()).collect::<Vec<u32>>()).filter(|f| f.len() == args.len()).collect();
        for (i,b) in args.iter_mut().enumerate() {
            let Some(n) = open(b) else { continue; };
            let types: BTreeSet<u32> = forms.iter().filter_map(|f| f.get(i).copied()).collect();
            let only = if types.len() == 1 { types.first().copied() } else { None };
            let Some(oid) = types.get(&25).copied().or(only) else { continue; };
            let Ok(ty) = parameter_type(oid) else { continue; };
            self.infer(n,oid,b.pos)?;
            b.ty = ty;
        }
        Ok(())
    }

    /// Whether parameter `n` has no value: EXPLAIN (GENERIC_PLAN) plans without.
    pub(super) fn valueless(&self, n: usize) -> bool {
        self.params.as_ref().map_or(false, |p| p.values.get(n.saturating_sub(1)).is_none())
    }

    /// The type that the client or the context has given `$n`, or 0.
    pub(super) fn declared_oid(&self, n: usize) -> u32 {
        self.params.as_ref().and_then(|p| p.oids.lock().unwrap_or_else(|e| e.into_inner()).get(n.saturating_sub(1)).copied()).unwrap_or(0)
    }

    pub(super) fn parameter_value(&self, n: usize, pos: usize) -> Result<Value, SqlError> {
        let p = self.params.as_ref().ok_or_else(|| missing(n,pos))?;
        let i = n.saturating_sub(1);
        let value = p.values.get(i).ok_or_else(|| missing(n,pos))?;
        if p.ready { return Ok(value.clone()); }
        let oid = p.oids.lock().unwrap_or_else(|e| e.into_inner()).get(i).copied().unwrap_or(0);
        self.client_value(oid,value)
    }

    /// Whether no definition of this database matters for the value of `$n`.
    pub(super) fn built_in_parameter(&self, n: usize) -> bool {
        self.params.as_ref().and_then(|p| p.oid(n.saturating_sub(1)))
            .map_or(false,|oid| self.user_parameter(oid).is_none() && crate::builtin_domains::of_wire(oid).is_none())
    }

    /// A value of the type `oid` as the engine keeps it. One from a client is
    /// still text or bytes; one that a routine passed down has its type
    /// already.
    pub fn client_value(&self, oid: u32, value: &Value) -> Result<Value, SqlError> {
        let Some((ty,domain)) = self.user_parameter(oid) else {
            return match (crate::builtin_domains::of_wire(oid),value) {
                (Some((id,array)),Value::Text(_)) => self.builtin_value(id,array,value),
                _ => Ok(value.clone()),
            };
        };
        let value = match value {
            Value::Bytea(bytes) if matches!(self.objects.types.get(&oid).map(|t| &t.kind),Some(named::Data::Composite(_))) =>
                self.named_value(ty,&types::record(oid,bytes)?)?,
            Value::Bytea(bytes) if matches!(ty,Type::Named(_)) && self.range_family(ty).is_some() => self.range_receive(ty,bytes)?,
            Value::Bytea(bytes) if matches!(ty,Type::Named(_)) => {
                let s = types::utf8(bytes)?;
                self.named_value(ty,&Value::Text(s.to_string()))?
            }
            Value::Text(_) if matches!(ty.element().unwrap_or(ty),Type::Named(_)) => self.named_value(ty,value)?,
            Value::Text(s) if ty != Type::Text => {
                self.weigh_text(ty, s)?;
                types::parse_in(ty,s,self.clock()?)?
            }
            // A client's binary value of a domain is one of its base type.
            Value::Bytea(bytes) if domain != 0 && ty != Type::Bytea => types::receive(ty,bytes)?,
            _ => value.clone(),
        };
        self.check_typed(domain,ty,&value)?;
        Ok(value)
    }

    /// The value type and domain of a parameter of a user type: `None` for a
    /// built-in one.
    pub(super) fn user_parameter(&self, oid: u32) -> Option<(Type,u32)> {
        if oid == 2249 { return Some((Type::Named(oid),0)); }
        if oid < 16384 { return None; }
        let of = |id: u32| match self.objects.types.get(&id).map(|t| &t.kind) {
            Some(named::Data::Domain(d)) => Some((d.ty,id)),
            Some(_) => Some((Type::Named(id),0)),
            None => None,
        };
        if let Some(found) = of(oid) { return Some(found); }
        if self.row_columns(oid).is_some() { return Some((Type::Named(oid),0)); }
        if let Some(t) = self.row_array_of(oid) { return Some((Type::Array(t.oid),0)); }
        let element = oid.checked_sub(1)?;
        if let Some((ty,domain)) = of(element) { return Some((ty.array(),domain)); }
        self.row_columns(element).map(|_| (Type::Array(element),0))
    }

    /// The OID by which a `PREPARE` declares a parameter of the type `t`.
    pub fn prepare_oid(&self, t: &sql::TypeName) -> Result<u32, SqlError> {
        if let Ok(oid) = parameter_oid(t) { return Ok(oid); }
        let (ty,_,domain) = match self.resolve_column(t) {
            Ok(found) => found,
            Err(e) => (Type::Named(self.relation_type(&t.name).ok_or(e)?),None,0),
        };
        let ty = if t.dimensions > 0 { ty.array() } else { ty };
        Ok(if domain == 0 { self.type_oid(ty) } else { crate::builtin_domains::wire_oid_or_next(domain,t.dimensions > 0 || ty.element().is_some() && crate::builtin_domains::is(domain)) })
    }

    /// Bind without evaluating even a constant or opening a scan.
    pub fn describe(&mut self, statement: &Statement, declared: &[u32]) -> Result<Description, SqlError> {
        for &oid in declared { if self.user_parameter(oid).is_none() { parameter_type(oid)?; } }
        self.params = Some(Parameters::new(declared.to_vec(), Vec::new()));
        let columns = self.analyze(statement);
        let params = self.params.take().ok_or_else(|| missing(0,0))?;
        let columns = columns?;
        let parameters = params.oids.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for (i, &oid) in parameters.iter().enumerate() {
            if oid == 0 || oid == 705 {
                return Err(SqlError::new("42P18", format!("could not determine data type of parameter ${}", i.saturating_add(1))));
            }
        }
        Ok(Description { parameters, columns })
    }

    pub(super) fn analyze(&self, statement: &Statement) -> Result<Option<Vec<Column>>, SqlError> {
        match statement {
            Statement::Setting { command, name, .. } if command == "show" =>
                return Ok(self.settings.clone().run(command,name,None)?.columns),
            Statement::With(ctes,body) => return self.describe_changes(ctes,body),
            Statement::Call(expr) => return self.call_columns(expr),
            // Plan the query so Parse infers its parameters.
            Statement::DeclareCursor(d) => { self.analyze(&d.query)?; return Ok(None); }
            Statement::Fetch { name, is_move: false, .. } => return Ok(self.temporary.cursors.columns(name)),
            Statement::Select(s) => return Ok(Some(self.result_columns(&self.plan(s, None, None)?))),
            Statement::Explain(e) => {
                self.analyze(&e.statement)?;
                return Ok(Some(explained::columns(e.format)));
            }
            Statement::Insert(s) => {
                if let Some(rel) = self.ruled(&s.table,crate::rules::INSERT)? {
                    if let Some(shown) = self.describe_ruled(crate::rules::Original::Insert(s),rel)? { return Ok(shown); }
                }
                self.bind_insert(s)?;
                self.bind_conflict(s)?;
                return Ok(self.returning(&conflict::target(s), &[], &s.returning)?.map(|p| self.result_columns(&p)));
            }
            Statement::Merge(s) => return self.merge_columns(s),
            Statement::Delete(s) => {
                if let Some(rel) = self.ruled(&s.table.name,crate::rules::DELETE)? {
                    if let Some(shown) = self.describe_ruled(crate::rules::Original::Delete(s),rel)? { return Ok(shown); }
                }
                if current_of::named(&s.filter).is_some() { self.bind_delete(&sql::Delete { filter:None,..s.clone() })?; }
                else { self.bind_delete(s)?; }
                return Ok(self.returning(&s.table, &s.from, &s.returning)?.map(|p| self.result_columns(&p)));
            }
            Statement::Update(s) if crate::sets_convalidated(s) => {
                self.bind_convalidated(self.lookup(&s.table.name)?,s)?;
                return Ok(None);
            }
            Statement::Update(s) => {
                if let Some(rel) = self.ruled(&s.table.name,crate::rules::UPDATE)? {
                    if let Some(shown) = self.describe_ruled(crate::rules::Original::Update(s),rel)? { return Ok(shown); }
                }
                if current_of::named(&s.filter).is_some() { self.bind_update(&sql::Update { filter:None,..s.clone() })?; }
                else { self.bind_update(s)?; }
                return Ok(self.returning(&s.table, &s.from, &s.returning)?.map(|p| self.result_columns(&p)));
            }
            _ => {}
        }
        Ok(None)
    }

    pub fn execute_params(&mut self, s: &Statement, oids: &[u32], values: Vec<Value>, kept: Option<Arc<Kept>>) -> Result<QueryResult, SqlError> {
        let plan = kept.clone();
        self.params = Some(Parameters { kept, ..Parameters::new(oids.to_vec(), values) });
        let result = self.execute(s);
        if let (Ok(_),Some(plan)) = (&result,plan) { plan.note(self); }
        self.params = None;
        result
    }

    /// Run a prepared statement by the plan from its last execution, or by a
    /// new one that the next may use. None if it has to be bound as usual.
    pub(super) fn execute_kept(&mut self, s: &Statement) -> Result<Option<QueryResult>, SqlError> {
        let Some(kept) = self.params.as_mut().and_then(|p| p.kept.take()) else { return Ok(None); };
        let slot = kept.slot().clone();
        let plan = match slot {
            Holds::Plan(plan) => plan,
            Holds::Unfit => return Ok(None),
            Holds::Empty => {
                let types = self.params.as_ref().map(Parameters::types);
                self.momentary.set(false);
                let plan = self.prepare_spi(s.clone())?;
                // A plan with the value of `now()` in it is for this time only.
                let lasts = !self.momentary.get() && types == self.params.as_ref().map(Parameters::types);
                *kept.slot() = if lasts { Holds::Plan(plan.clone()) } else { Holds::Unfit };
                plan
            }
        };
        let binary = self.params.is_some();
        Ok(Some(match &*plan {
            functions_user::Prepared::Select(plan) => {
                let _memory = memory::scope(&self.memory);
                let short = match (kept.point(),kept.list()) {
                    (Some(point),_) => self.select_one(plan,point)?,
                    (_,Some(list)) => self.select_list(plan,list)?,
                    _ => None,
                };
                match short { Some(result) => result, None => self.select_by(plan,binary)? }
            }
            functions_user::Prepared::Insert(s,plan) => {
                let short = match (kept.insert.get(),plan) {
                    (Some(Some(step)),InsertPlan::Values(rows)) => match rows.as_slice() { [row] => self.insert_one(step,row)?, _ => None },
                    _ => None,
                };
                match short { Some(result) => result, None => self.insert_bound(s,plan)? }
            }
            functions_user::Prepared::Update(s,filter,values) => {
                let short = match kept.update.get() { Some(Some(step)) => self.update_one(step,filter.as_ref(),values)?, _ => None };
                match short { Some(result) => result, None => self.update_bound(s,filter,values)? }
            }
            functions_user::Prepared::Delete(s,filter) => self.delete_bound(s,filter)?,
            functions_user::Prepared::Command(_) | functions_user::Prepared::Body(_) => {
                *kept.slot() = Holds::Unfit;
                return Ok(None);
            }
        }))
    }

    /// SQL EXECUTE permits expressions and uses assignment coercion.
    pub fn arguments(&self, args: &[sql::Expr], oids: &[u32]) -> Result<Vec<Value>, SqlError> {
        let mut binder = Binder::query(self, None, "EXECUTE");
        let mut values = Vec::new();
        for (i, (expr, &oid)) in args.iter().zip(oids).enumerate() {
            let b = binder.bind(expr)?;
            let (ty,domain) = match self.user_parameter(oid) { Some(found) => found, None => (parameter_type(oid)?,0) };
            let from = binder.label(&b);
            let cast = match crate::builtin_domains::of_wire(oid) {
                Some((id,array)) => binder.builtin_coerce(b,id,array,false)?,
                None => binder.try_coerce(b, ty, None, Coercion::Assignment, expr.position)?,
            };
            let cast = cast
                .ok_or_else(|| SqlError::at("42804", format!("parameter ${} of type {} cannot be coerced to the expected type {}",
                    i.saturating_add(1), from, self.declared_type(ty,domain)), bind::leftmost(expr))
                    .with_hint("You will need to rewrite or cast the expression.".to_string()))?;
            let value = eval(&Execution::new(self), &cast, &[], &[])?;
            self.check_typed(domain, ty, &value)?;
            values.push(value);
        }
        Ok(values)
    }
}
