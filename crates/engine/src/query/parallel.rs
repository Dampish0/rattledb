//! Reads a large table with several threads.
//!
//! Each thread reads a part of the table's committed image and does all that
//! the query does with a row: tests it, groups it, or makes a row of the
//! result. It has an engine of its own without definitions or a store, so it
//! only gets queries whose expressions compute with nothing but built-in
//! types. The results are put together in the order of the parts, so they are
//! the same as one thread's, down to the order of rows that nobody asked for.
//! Only sums of floating-point numbers may differ in their last digits.
use super::*;
use bind::AggFunc;
use sink::{Shape, Sink};
use std::sync::atomic::{AtomicUsize, Ordering as Memory};

/// A table with fewer rows isn't worth a thread. Three times as many are
/// worth another one, and so on.
pub(crate) const LARGE: usize = 20_000;

/// The threads that help all queries of the server now.
static HELPING: AtomicUsize = AtomicUsize::new(0);

/// The right to run some helpers, given back at the end.
pub struct Crew(usize);

impl Crew {
    /// How many they are.
    pub fn size(&self) -> usize { self.0 }

    /// As many of `wanted` as `limit` and the processors leave over.
    pub(crate) fn hired(wanted: usize, limit: usize) -> Crew {
        // Every statement with a plan asks, and the system takes a while to say.
        static CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let cores = *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1,|n| n.get()));
        Crew::of(wanted.min(cores.saturating_sub(1)),limit)
    }

    /// As many of `wanted` as `limit` leaves over.
    fn of(wanted: usize, limit: usize) -> Crew {
        let before = HELPING.fetch_add(wanted,Memory::Relaxed);
        let given = limit.saturating_sub(before).min(wanted);
        HELPING.fetch_sub(wanted.saturating_sub(given),Memory::Relaxed);
        Crew(given)
    }
}

impl Drop for Crew {
    fn drop(&mut self) { HELPING.fetch_sub(self.0,Memory::Relaxed); }
}

/// How many helpers a table of `rows` rows is worth.
fn worth(rows: usize) -> usize {
    let (mut n,mut size) = (0usize,LARGE);
    while rows >= size && n < 64 {
        n = n.saturating_add(1);
        size = size.saturating_mul(3);
    }
    n
}

/// Whether a helper's engine knows all there is to know about the type.
pub(crate) fn plain(t: Type) -> bool {
    matches!(t.element().unwrap_or(t),Type::Bool | Type::Bytea | Type::Int2 | Type::Int4 | Type::Int8 | Type::Float4 | Type::Float8
        | Type::Numeric | Type::Text | Type::Varchar | Type::Bpchar | Type::Date | Type::Time | Type::Timetz | Type::Timestamp
        | Type::Timestamptz | Type::Interval | Type::Uuid | Type::Json | Type::Jsonb | Type::Unknown)
}

impl Engine {
    /// Whether a helper can evaluate `b`.
    pub(crate) fn portable(&self, b: &Bound) -> bool { join::repeatable(b) && self.self_contained(b) }

    /// The same if helpers get the values of the parts that `given` names.
    pub(crate) fn portable_with(&self, b: &Bound, given: &dyn Fn(&Bound) -> bool) -> bool { join::repeatable_with(b,given) && self.self_contained(b) }

    fn self_contained(&self, b: &Bound) -> bool {
        plain(b.ty) && match &b.kind {
            Kind::Stable(..) => true,
            Kind::Param(n) => self.built_in_parameter(*n),
            _ => b.children().into_iter().all(|c| self.self_contained(c)),
        }
    }

    /// An engine that can evaluate portable expressions in another thread,
    /// over part `part` of `of` of what `view` has.
    fn helper(&self, view: store::SnapshotGuard, part: usize, of: usize, memory: memory::Meter) -> Engine {
        // Random numbers of its own, so that none waits for another.
        let mut settings = self.settings.clone();
        settings.prng = Default::default();
        Engine { temporary: Temporary::default(),returned: RefCell::default(),frames: Default::default(),engine_checks: RefCell::default(),samples: Default::default(),edits: 0,reading: Default::default(),
            view_depth: std::cell::Cell::new(0),tallies: Default::default(),view_role: std::cell::Cell::new(None),cleared: std::cell::Cell::new(false),path: RefCell::default(),
            defining_view: std::cell::Cell::new(false),failed_build: None,exports: None,bindings: RefCell::new(None),literals: RefCell::new(None),reach: RefCell::default(),subplans: std::cell::Cell::new(0),momentary: std::cell::Cell::new(false),
            settings,tx_start: self.tx_start,stmt_start: self.stmt_start,
            patterns: Mutex::new(regex::Cache::new(32)),zone_memo: Mutex::new(None),
            spaces: Default::default(),virtuals: self.virtuals.clone(),started: self.started,
            tables: Default::default(),objects: Default::default(),store: None,replication: None,reserved: BTreeSet::new(),admin: false,changed_catalog: false,
            counters: counters::Counters::default(),sequencer: None, manager: None, batch: RefCell::new(Some(Txn::part_reader(view,part,of))),changes: RefCell::new(changes::Changes::default()),
            images: RefCell::default(),journal: Default::default(),transitions: Default::default(),event: None,timing: constraints::Timing::default(),savepoints: Vec::new(),
            explicit: false,implicit_block: false,runtime: functions_user::Runtime::default(),stack: functions_user::CallStack::default(),
            locals: functions_user::Locals::default(),sql_arguments: false,plans: Plans::default(),stale: false,dirty: false,
            params: self.params.as_ref().map(params::Parameters::copy),cancel: self.cancel.clone(),memory: Arc::new(memory) }
    }
}

/// The scan of a stored table that is all of a query's FROM list.
pub(super) struct Scan<'s,'p> {
    pub plan: &'p Plan,
    pub shape: Shape,
    pub table: &'s Table,
    pub path: &'s access::Path<'s>,
    pub outer: &'s [Value],
    /// The filter, if it may be tested before a row's other columns are
    /// decoded, and the columns that it reads.
    pub test: Option<&'s Bound>,
    pub reads: &'s [bool],
}

/// What a thread did.
struct Done<T> {
    result: Result<(),SqlError>,
    made: T,
    /// The rows that it read.
    seen: i64,
    /// Counts the bytes that `made` holds.
    memory: Arc<memory::Meter>,
}

/// Which part a thread reads.
pub(crate) struct Turn<'a> {
    part: usize,
    /// The first part that failed. Its error is the one that one thread would
    /// have come to, so the parts after it needn't go on.
    failed: &'a AtomicUsize,
}

impl Turn<'_> {
    /// Whether nobody needs its rows any more.
    pub fn over(&self) -> bool { self.failed.load(Memory::Relaxed) < self.part }

    fn take<T>(&self, db: Engine, memo: SharedMemo, table: u32, work: &Work<T>) -> Done<T> {
        let (result,made) = work(&Execution::sharing(&db,memo),self);
        if result.is_err() { self.failed.fetch_min(self.part,Memory::Relaxed); }
        Done { result,made,seen: db.counters.read_of(table),memory: db.memory.clone() }
    }
}

/// Reads the part of a table that the engine has into a sink, until the
/// function says that nobody needs it any more.
type ByColumns<'a,'p> = dyn Fn(&Execution,&mut Sink<'p>,&dyn Fn() -> bool) -> Result<bool,SqlError> + Sync + 'a;

/// Adds what the rows of the next part came to.
type Adding<'a,'p> = dyn Fn(&Execution,&mut Sink<'p>,Sink<'p>) -> Result<(),SqlError> + 'a;

/// What a thread does with the part of the table that its engine reads.
pub(crate) type Work<'a,T> = dyn Fn(&Execution,&Turn) -> (Result<(),SqlError>,T) + Sync + 'a;

/// How many threads may help to read a stored table, or `rows` rows of it.
/// Finding one takes about as long as reading two in a row.
pub(crate) fn helpers(engine: &Execution, table: &Table, rows: Option<usize>) -> usize {
    allowed(engine,table,rows,"max_parallel_workers_per_gather")
}

/// `helpers` with the setting that limits them.
fn allowed(engine: &Execution, table: &Table, rows: Option<usize>, limit: &str) -> usize {
    let db = engine.engine;
    let Some(rows) = rows.map(|n| n.saturating_mul(2)).or_else(|| db.tx().ok().and_then(|tx| tx.about(table.oid))) else { return 0; };
    if rows < LARGE || engine.work_budget.is_some() || counters::is_local(table.oid)
        || table.columns.iter().any(|c| c.ty.element().unwrap_or(c.ty) == Type::Regconfig) { return 0; }
    db.settings.whole(limit).min(match table.settings.options.iter().find(|o| o.0 == "parallel_workers") {
        Some((_,n)) => n.parse().unwrap_or(0),
        None => worth(rows),
    })
}

/// Has up to `extra` threads help to do `work` for all of the table, or for
/// what `index` has found of it. `merge` gets what they made in the order of
/// the parts. False if there are no threads for it, and then nothing has happened.
pub(crate) fn divided<T: Send>(engine: &Execution, table: &Table, index: Option<u32>, extra: usize, work: &Work<T>, merge: impl FnMut(T) -> Result<(),SqlError>)
    -> Result<bool,SqlError> {
    let counters = &engine.engine.counters;
    let mut seen = None;
    let done = dealt(engine,table,extra,work,merge,|| counters.scan(table.oid,index,crate::settings::micros().unwrap_or(0)),&mut seen);
    if let Some(n) = seen { counters.tuples(table.oid,index,n,0); }
    done
}

/// `divided` for the whole table to build an index, whose caller tells the
/// statistics about the scan.
pub(crate) fn maintained<T: Send>(engine: &Execution, table: &Table, work: &Work<T>, merge: impl FnMut(T) -> Result<(),SqlError>) -> Result<bool,SqlError> {
    dealt(engine,table,allowed(engine,table,None,"max_parallel_maintenance_workers"),work,merge,|| (),&mut None)
}

/// The threads that may help to write a table anew.
pub(crate) fn maintainers(engine: &Execution, table: &Table) -> Crew {
    Crew::hired(allowed(engine,table,None,"max_parallel_maintenance_workers"),engine.engine.settings.whole("max_parallel_workers"))
}

/// Does what `divided` says between `begin` and setting `read`, the number
/// of rows that were read.
fn dealt<T: Send>(engine: &Execution, table: &Table, extra: usize, work: &Work<T>, mut merge: impl FnMut(T) -> Result<(),SqlError>,
    begin: impl FnOnce(), read: &mut Option<i64>) -> Result<bool,SqlError> {
    if extra == 0 { return Ok(false); }
    let db = engine.engine;
    let crew = Crew::hired(extra,db.settings.whole("max_parallel_workers"));
    if crew.0 == 0 { return Ok(false); }
    let view = {
        let tx = db.tx()?;
        tx.read_relation(table.oid)?;
        tx.seen_from()?
    };
    let Some(view) = view else { return Ok(false); };
    begin();
    let (mut seen,mut error) = (0i64,None);
    for part in each(engine,table.oid,&view,crew.0.saturating_add(1),work) {
        seen = seen.saturating_add(part.seen);
        if error.is_some() { continue; }
        let held = part.memory.total();
        drop(part.memory);
        if let Err(e) = part.result.and_then(|_| engine.hold(held)).and_then(|_| merge(part.made)) { error = Some(e); }
    }
    *read = Some(seen);
    match error { Some(e) => Err(e), None => Ok(true) }
}

/// Does `work` for each part in a thread of its own, the first one in this.
fn each<T: Send>(engine: &Execution, table: u32, view: &store::SnapshotGuard, parts: usize, work: &Work<T>) -> Vec<Done<T>> {
    let mut done = Vec::new();
    let db = engine.engine;
    // A copy for each thread, so that none waits for another at every row.
    let memo = || engine.memo().map_or_else(|_| SharedMemo::default(),|m| Arc::new(Mutex::new(m.answers())));
    let failed = AtomicUsize::new(usize::MAX);
    let failed = &failed;
    std::thread::scope(|s| {
        let mut started = Vec::new();
        let mut meters = db.memory.divide(parts);
        for part in 1..parts {
            let (helper,known) = (db.helper(view.clone(),part,parts,meters.pop().unwrap_or_default()),memo());
            started.push(std::thread::Builder::new().stack_size(functions_user::SESSION_STACK)
                .spawn_scoped(s,move || Turn { part,failed }.take(helper,known,table,work)).ok());
        }
        done.push(Turn { part: 0,failed }.take(db.helper(view.clone(),0,parts,meters.pop().unwrap_or_default()),memo(),table,work));
        let mut part = 0usize;
        for thread in started {
            part = part.saturating_add(1);
            // Without a thread of its own, the part is read here.
            done.push(match thread.and_then(|t| t.join().ok()) {
                Some(d) => d,
                None => Turn { part,failed }.take(db.helper(view.clone(),part,parts,Default::default()),memo(),table,work),
            });
        }
    });
    done
}

/// Whether helpers can do all that a query does with a row of its FROM list.
pub(super) fn divides(p: &Plan, shape: Shape, db: &Engine) -> bool { p.filter.iter().all(|b| db.portable(b)) && divides_passing(p,shape,db) }

/// The same for what it does with the rows that pass its filter.
fn divides_passing(p: &Plan, shape: Shape, db: &Engine) -> bool {
    if shape.enough != usize::MAX || !p.srfs.is_empty() || !p.group_srfs.is_empty() || p.lifted
        || !p.group.iter().all(|b| db.portable(b)) { return false; }
    if !p.sets.is_empty() {
        return p.aggregates.iter().all(|a| eval::merges(a) && plain(a.ty)
            && a.arg.iter().chain(&a.separator).chain(&a.filter).all(|b| db.portable(b)));
    }
    !p.windows.is_empty() || p.sort.iter().all(|k| db.portable(&k.bound))
        && (shape.late || p.targets.iter().all(|t| db.portable(&t.bound)))
}

/// Has several threads do `job` for the table, with a sink for each whose
/// rows `sink` gets in the end.
pub(super) fn spread<'p>(engine: &Execution, plan: &'p Plan, shape: Shape, outer: &[Value], table: &Table, path: &access::Path, job: &join::Job,
    sink: &RefCell<Sink<'p>>) -> Result<bool,SqlError> {
    let (index,rows) = path.reads();
    divided(engine,table,index,helpers(engine,table,rows),&|e: &Execution,turn: &Turn| {
        let mut own = Sink::new(plan,shape,outer);
        let result = job(e,turn,&mut |row| own.take(e,outer,row)).and_then(|()| own.arrange(e));
        (result,own)
    },|own| sink.try_borrow_mut().map_err(|_| no_transaction())?.merge(engine,own))
}

/// Has `run` read the table, or each of several threads its part of it if
/// the work `divides`. It says false if there is another way to go, and so does this.
fn by_columns<'p>(engine: &Execution, plan: &'p Plan, shape: Shape, outer: &[Value], table: &Table, divides: bool, sink: &RefCell<Sink<'p>>,
    run: &ByColumns<'_,'p>, add: &Adding<'_,'p>) -> Result<bool,SqlError> {
    if divides && divided(engine,table,None,helpers(engine,table,None),&|e: &Execution,turn: &Turn| {
        let mut own = Sink::new(plan,shape,outer);
        let result = run(e,&mut own,&|| turn.over()).and_then(|read| if read { own.arrange(e) } else { Err(no_transaction()) });
        (result,own)
    },|own| add(engine,&mut *sink.try_borrow_mut().map_err(|_| no_transaction())?,own))? { return Ok(true); }
    let mut own = sink.try_borrow_mut().map_err(|_| no_transaction())?;
    run(engine,&mut own,&|| false)
}

/// Groups the rows of a join by columns, for a plan that `divides`. False if
/// it can't, and then nothing has happened.
pub(super) fn met<'p>(engine: &Execution, plan: &'p Plan, shape: Shape, outer: &[Value], meeting: &join::Meeting, sink: &RefCell<Sink<'p>>) -> Result<bool,SqlError> {
    let Some(v) = super::vector::Vector::met(engine,plan,shape,outer,meeting)? else { return Ok(false); };
    if !v.sweep(engine,&mut *sink.try_borrow_mut().map_err(|_| no_transaction())?)?
        && !by_columns(engine,plan,shape,outer,meeting.table,true,sink,&|e,own,over| v.run(e,own,over),&|e,mine,own| v.join(e,mine,own))? { return Ok(false); }
    v.settle(engine,&mut *sink.try_borrow_mut().map_err(|_| no_transaction())?)?;
    Ok(true)
}

impl<'p> Scan<'_,'p> {
    pub fn read<F>(&self, engine: &Execution, calls: bool, visit: F) -> Result<(),SqlError>
    where F: FnMut(&Table,store::Tid,&mut Row) -> Result<bool,SqlError> {
        let passes = |row: &mut Row| -> Result<bool,SqlError> {
            let Some(f) = self.test else { return Ok(true); };
            row.extend_from_slice(self.outer);
            holds(engine,f,row,&[])
        };
        let terms = access::terms(self.test);
        let tests = if self.path.whole() && self.path.reads().0.is_none() { by_column::Tests::of(engine,self.table,&terms,self.outer) } else { None };
        let kept = |batch: &mut store::Batch| match &tests {
            Some(t) => t.kept(engine,batch),
            None => Err(no_transaction()),
        };
        let sieve = access::Sieve { reads: self.reads.to_vec(),passes: &passes,kept: tests.as_ref().map(|t| (t.wanted(),&kept as &dyn Fn(&mut store::Batch) -> Result<(Vec<bool>,bool),SqlError>)) };
        self.path.sifted(engine.engine,self.table,calls,self.test.map(|_| &sieve),visit)
    }

    /// Whether helpers can test the filter. For `EXISTS` and `IN` they need
    /// the answers of the sub-query, which this thread gets for them.
    fn testable(&self, engine: &Execution) -> Result<bool,SqlError> {
        let db = engine.engine;
        let others: Vec<&Bound> = access::terms(self.plan.filter.as_ref()).into_iter().filter(|t| !db.portable_with(t,&|b| correlated::given(engine,b).is_some())).collect();
        if others.is_empty() { return Ok(true); }
        if helpers(engine,self.table,self.path.reads().1) == 0 || !others.iter().all(|t| correlated::answerable(db,t)) { return Ok(false); }
        let rows = db.tx()?.about(self.table.oid).unwrap_or(0);
        for t in others { if !correlated::answered(engine,t,rows)? { return Ok(false); } }
        Ok(true)
    }

    /// Has `run` read the table, or each thread its part of it, into a sink.
    /// It says false if there is another way to go, and so does this.
    fn by_columns(&self, engine: &Execution, sink: &RefCell<Sink<'p>>, run: &ByColumns<'_,'p>, add: &Adding<'_,'p>) -> Result<bool,SqlError> {
        let divides = divides_passing(self.plan,self.shape,engine.engine) && self.testable(engine)?;
        by_columns(engine,self.plan,self.shape,self.outer,self.table,divides,sink,run,add)
    }

    /// Reads the table by columns or with the help of other threads. False if
    /// it is left to do because neither is possible.
    pub fn shared(&self, engine: &Execution, sink: &RefCell<Sink<'p>>) -> Result<bool,SqlError> {
        if let Some(v) = super::vector::Vector::of(engine,self) {
            // What takes one thread less time than others take to begin.
            let brief = v.brief() && helpers(engine,self.table,None) != 0 && v.glance(engine,&mut *sink.try_borrow_mut().map_err(|_| no_transaction())?)?;
            if brief || v.sweep(engine,&mut *sink.try_borrow_mut().map_err(|_| no_transaction())?)? || self.by_columns(engine,sink,&|e,own,over| v.run(e,own,over),&|e,mine,own| v.join(e,mine,own))? {
                v.settle(engine,&mut *sink.try_borrow_mut().map_err(|_| no_transaction())?)?;
                return Ok(true);
            }
        } else if let Some(f) = super::first::First::of(engine,self,sink)? {
            if self.by_columns(engine,sink,&|e,own,over| f.run(e,own,over),&|e,mine,own| mine.merge(e,own))? { return Ok(true); }
        } else if let Some(r) = super::ranked::Ranked::of(engine,self) {
            // One thread does all of it faster than several could sort whole rows.
            if r.run(engine,&mut *sink.try_borrow_mut().map_err(|_| no_transaction())?)? { return Ok(true); }
        }
        if !self.path.whole() || !divides_passing(self.plan,self.shape,engine.engine) || !self.testable(engine)? { return Ok(false); }
        spread(engine,self.plan,self.shape,self.outer,self.table,self.path,&|e: &Execution,turn: &Turn,emit: join::Emit| self.read(e,false,|_,_,row| {
            if turn.over() { return Ok(false); }
            emit(row)
        }),sink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crew_stays_within_the_limit() {
        let a = Crew::of(2,3);
        let b = Crew::of(2,3);
        let c = Crew::of(2,3);
        assert!((a.0,b.0,c.0) == (2,1,0));
        drop(a);
        assert!(Crew::of(5,3).0 == 2);
    }

    #[test]
    fn larger_tables_are_worth_more() {
        assert!([0,19_999,20_000,59_999,60_000,180_000].map(worth) == [0,0,1,1,2,3]);
    }
}
