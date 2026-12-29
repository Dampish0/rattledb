//! SELECT analysis and in-memory execution.

use super::*;
use bind::AggSpec;
use std::sync::{Arc, Mutex};

pub(super) mod parallel;
mod passing;
pub(crate) use passing::Given;
mod sink;
mod vector;
mod first;
mod mates;
mod ranked;
mod gathered;
mod ends;
mod sift;
pub(crate) mod unread;
pub(crate) mod answers;
mod groups;
pub(crate) mod point;

/// A CTE is evaluated at first use, once per invocation of its enclosing
/// query. The defining name's offset identifies it even under shadowing.
type CachedRows = Arc<Mutex<Option<Vec<Row>>>>;

/// How far the names of the query that's being bound reach out of it.
#[derive(Default)]
pub(crate) struct Reach {
    /// The least distance of a column's slot from the end of its row. Outer
    /// columns come last at every level, so the distance tells their level.
    near: Option<usize>,
    /// The CTEs that are read, by position.
    ctes: BTreeSet<usize>,
    /// The CTEs in scope whose rows depend on no outer row.
    fixed: BTreeSet<usize>,
    /// The aggregates of outer queries in the subquery that's being bound.
    /// The queries in its FROM, WITH and UNION share them.
    lifts: Vec<bind::Lift>,
    /// How often each `WITH` query in scope has been named, by position.
    named: BTreeMap<usize, usize>,
    /// The queries inside it that have been bound or copied so far.
    weight: usize,
    /// Whether plans keep the names of their columns, for EXPLAIN.
    naming: bool,
}

impl Reach {
    /// Make this a new one. What is outside of all queries adds up otherwise.
    pub fn renew(&mut self) {
        let Reach { near, ctes, fixed, lifts, named, weight, naming: _ } = self;
        *near = None;
        if !ctes.is_empty() { ctes.clear(); }
        if !fixed.is_empty() { fixed.clear(); }
        if !lifts.is_empty() { lifts.clear(); }
        if !named.is_empty() { named.clear(); }
        *weight = 0;
    }
}

fn nearest(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) { (Some(x), Some(y)) => Some(x.min(y)), (x, y) => x.or(y) }
}

/// The identity of a query that reads nothing of the queries around it, so
/// that one execution serves a whole statement. It says nothing about what
/// the query computes, so all are equal.
/// The second part is how many queries it holds, itself included.
#[derive(Debug, Clone, Copy)]
pub(super) struct Fixed(pub(super) Option<u64>, usize);

impl PartialEq for Fixed {
    fn eq(&self, _: &Fixed) -> bool { true }
}

/// The values of a subquery or a list that `IN` tests.
#[derive(Default)]
pub(crate) struct Members {
    keys: crate::hashing::Set,
    null: bool,
}

impl Members {
    pub fn add(&mut self, engine: &Execution, v: &Value) -> Result<(), SqlError> {
        if v.is_null() { self.null = true; return Ok(()); }
        let bytes = self.keys.add(v);
        engine.engine.memory.keep(bytes.saturating_add(KEY))
    }

    /// Whether `v` is one of them; `None` if NULLs leave it open.
    pub fn contains(&self, v: &Value) -> Option<bool> {
        if self.keys.is_empty() && !self.null { return Some(false); }
        if v.is_null() { return None; }
        if self.keys.has(v) { Some(true) } else if self.null { None } else { Some(false) }
    }
}

/// Something that several threads read, with a count that only one of them
/// changes: every row takes it and gives it back, and threads that did that
/// with the same count would wait for each other.
pub(crate) type Mine<T> = Arc<Arc<T>>;

/// The results of a statement's [`Fixed`] subqueries, which PostgreSQL
/// computes in its InitPlans and hashed SubPlans.
#[derive(Default)]
pub(crate) struct Memo {
    pub(super) rows: BTreeMap<u64, Arc<Vec<Row>>>,
    members: BTreeMap<u64, Mine<Members>>,
    /// Of the lists in [`crate::in_list`]; `None` for one to compare with.
    pub(super) lists: BTreeMap<u64, Arc<Option<Members>>>,
    /// The rows of a query as keys; `None` if one holds a NULL.
    tuples: BTreeMap<u64, Arc<Option<BTreeSet<Vec<u8>>>>>,
    pub(super) matches: BTreeMap<u64, correlated::Seen>,
    /// Of the subqueries that read the row around them.
    answers: BTreeMap<u64, answers::Remembered>,
}
pub(crate) type SharedMemo = Arc<Mutex<Memo>>;

/// What an execution shares with its copies, made when it's first needed: an
/// expression such as `x + 1` needs none of it.
pub(crate) struct Later<T>(std::sync::OnceLock<T>);

impl<T: Default> Later<T> {
    pub fn get(&self) -> &T { self.0.get_or_init(T::default) }
}

impl<T: Default> Default for Later<T> {
    fn default() -> Self { Later(std::sync::OnceLock::new()) }
}

impl<T> From<T> for Later<T> {
    fn from(value: T) -> Self { Later(std::sync::OnceLock::from(value)) }
}

impl<T: Clone + Default> Clone for Later<T> {
    fn clone(&self) -> Self { Later::from(self.get().clone()) }
}

impl Memo {
    /// What another thread needs to answer `IN`, `EXISTS` and subqueries with
    /// one row as this one does.
    pub(super) fn answers(&self) -> Memo {
        let mut memo = Memo::default();
        for (id, m) in &self.members { memo.members.insert(*id, Arc::new(Arc::clone(m))); }
        for (id, seen) in &self.matches {
            if let correlated::Seen::Known(k) = seen { memo.matches.insert(*id, correlated::Seen::Known(Arc::new(Arc::clone(k)))); }
        }
        for (id, rows) in &self.rows {
            if rows.len() <= 1 { memo.rows.insert(*id, Arc::new(rows.to_vec())); }
        }
        memo
    }
}

/// How deeply queries, set operations and views nest in one plan. The
/// session's stack is checked as well, since the cost of a level varies.
const MAX_PLANS: usize = 600;

/// Which of the rows of a FROM list a query needs.
#[derive(Clone,Copy,PartialEq)]
pub(crate) enum Need {
    /// Perhaps only the first of them.
    First,
    /// All, in the order that they always have.
    All,
    /// All, in any order.
    Any,
}

#[derive(Clone)]
pub(crate) struct Execution<'a> {
    pub engine: &'a Engine,
    /// The grouping expressions that the current grouping set doesn't have.
    pub missing: Vec<Bound>,
    /// If there are any, those that it has and that aren't just a column.
    pub present: Vec<Bound>,
    pub outer: Row,
    /// EXPLAIN only shows the plan: no sub-query runs for it.
    pub planning: bool,
    /// For the joins of the FROM list that is being read.
    pub need: Need,
    working: BTreeMap<usize,Arc<Vec<Row>>>,
    work_budget: Option<Arc<Mutex<usize>>>,
    /// With the outer aggregates where it was defined, if it reads any.
    ctes: BTreeMap<usize, (&'a Plan, &'a [Value], CachedRows, Option<Arc<Row>>)>,
    memo: Later<SharedMemo>,
    /// See [`crate::held`]. Every evaluation takes off what it puts on.
    pub(crate) held: Later<std::rc::Rc<std::cell::RefCell<Vec<Value>>>>,
}

impl<'a> Execution<'a> {
    pub fn new(engine: &'a Engine) -> Execution<'a> { Self::with(engine, Later::default()) }

    /// For a plan that is only shown.
    pub fn planning(engine: &'a Engine) -> Execution<'a> { Execution { planning:true, ..Self::new(engine) } }

    /// The same for a FROM list of which `need` are needed.
    pub fn needing(&self, need: Need) -> Execution<'a> { Execution { need, ..self.clone() } }

    /// An execution that shares the subquery results of others.
    pub fn sharing(engine: &'a Engine, memo: SharedMemo) -> Execution<'a> { Self::with(engine, Later::from(memo)) }

    fn with(engine: &'a Engine, memo: Later<SharedMemo>) -> Execution<'a> {
        Execution { held: Default::default(), memo, engine, planning:false, need:Need::First, outer:Vec::new(), work_budget:None, working: BTreeMap::new(),missing: Vec::new(), present: Vec::new(), ctes: BTreeMap::new() }
    }

    /// The same, with an allowance of its own for the rows it makes.
    pub(super) fn within(&self, bytes: usize) -> Execution<'a> {
        let mut e = self.clone();
        e.work_budget = Some(Arc::new(Mutex::new(bytes)));
        e
    }

    /// Whether a CTE has the same rows however often it is read.
    pub(super) fn steady_cte(&self, id: usize) -> bool {
        !self.working.contains_key(&id) && self.ctes.get(&id).map_or(false,|c| c.0.alone() && !c.0.inline)
    }

    pub(super) fn memo(&self) -> Result<std::sync::MutexGuard<'_, Memo>, SqlError> {
        self.memo.get().lock().map_err(|_| no_transaction())
    }

    /// How many rows a `WITH` query has that is read as a whole anyway: those
    /// of the last turn for a recursion that goes on. None if that isn't known
    /// before it is read.
    pub(super) fn cte_rows(&self, id: usize) -> Result<Option<usize>, SqlError> {
        if let Some(rows) = self.working.get(&id) { return Ok(Some(rows.len())); }
        if self.planning || !self.steady_cte(id) { return Ok(None); }
        let Some((_, _, cache, _)) = self.ctes.get(&id) else { return Ok(None); };
        let cache = cache.clone();
        let count = || cache.lock().map(|rows| rows.as_ref().map(Vec::len)).map_err(|_| no_transaction());
        if let Some(n) = count()? { return Ok(Some(n)); }
        let mark = self.engine.memory.mark();
        self.cte(id)?;
        self.engine.memory.release(mark);
        count()
    }

    /// Whether each row that it keeps counts for the limit of a recursion.
    pub(crate) fn budgeted(&self) -> bool { self.work_budget.is_some() }

    /// Count a row that the statement keeps. A branching recursive join can
    /// exhaust memory in one iteration, before the UNION node sees its first
    /// row, so producers are charged against its own budget too.
    #[inline]
    pub fn charge(&self,row: &[Value]) -> Result<(),SqlError> {
        if let Some(budget) = &self.work_budget {
            // The measure that recursion's limit was chosen for.
            let bytes = row.iter().fold(64usize,|size,v| {
                let extra = match v { Value::Text(t) => t.len(), _ => memory::value_bytes(v,0) };
                size.saturating_add(96).saturating_add(extra)
            });
            let mut left = budget.lock().map_err(|_| recursion_limit())?;
            *left = left.checked_sub(bytes).ok_or_else(recursion_limit)?;
        }
        self.engine.memory.add(memory::row_bytes(row))
    }

    /// Count `bytes` of something other than a row that a statement keeps.
    #[inline]
    pub fn hold(&self, bytes: usize) -> Result<(),SqlError> { self.engine.memory.add(bytes) }

    /// Run `plan` and count its result as kept to the end of the statement.
    fn cached(&self, plan: &Plan, outer: &[Value]) -> Result<Vec<Row>,SqlError> {
        let mark = self.engine.memory.mark();
        let rows = plan.execute(self,outer)?;
        self.engine.memory.release(mark);
        self.engine.memory.keep(memory::rows_bytes(&rows))?;
        Ok(rows)
    }

    pub fn cte(&self, id: usize) -> Result<Vec<Row>, SqlError> {
        if let Some(rows) = self.working.get(&id) {
            self.hold(memory::rows_bytes(rows))?;
            return Ok(rows.as_ref().clone());
        }
        let error = || SqlError::new(codes::INTERNAL_ERROR, String::from("CTE unavailable"));
        let (plan, outer, cache, lifted) = self.ctes.get(&id).ok_or_else(error)?;
        let mut there = None;
        if let Some(values) = lifted {
            let mut e = self.clone();
            e.outer = values.as_ref().clone();
            there = Some(e);
        }
        let e = there.as_ref().unwrap_or(self);
        if plan.inline { return plan.execute(e,outer); }
        if let Some(rows) = &*cache.lock().map_err(|_| error())? {
            self.hold(memory::rows_bytes(rows))?;
            return Ok(rows.clone());
        }
        let rows = e.cached(plan,outer)?;
        self.hold(memory::rows_bytes(&rows))?;
        *cache.lock().map_err(|_| error())? = Some(rows.clone());
        Ok(rows)
    }
}

/// GROUP BY prefers input columns, ORDER BY prefers output names. Positions
/// refer to the target list after star expansion.
fn resolve_key(binder: &mut Binder, e: &sql::Expr, targets: &[Target]) -> Result<Bound, SqlError> {
    let clause = binder.clause;
    if let ExprKind::Number(text) = &e.kind {
        if let Ok(n) = text.parse::<i32>() {
            let t = usize::try_from(n).ok().and_then(|n| n.checked_sub(1)).and_then(|i| targets.get(i));
            let t = t.ok_or_else(|| SqlError::at(
                codes::INVALID_COLUMN_REFERENCE, format!("{} position {} is not in select list", clause, n), e.position,
            ))?;
            return copied(binder, &t.bound);
        }
    }
    if matches!(e.kind, ExprKind::Number(_) | ExprKind::String(_) | ExprKind::Bool(_) | ExprKind::Null) {
        return Err(SqlError::at(codes::SYNTAX_ERROR, format!("non-integer constant in {}", clause), e.position));
    }
    if let ExprKind::Column { table: None, name } = &e.kind {
        if clause == "GROUP BY" && binder.scope.map_or(false, |s| s.columns.iter().any(|c| &c.name == name)) {
            return binder.bind(e);
        }
        let mut matches = targets.iter().filter(|t| &t.name == name);
        if let Some(first) = matches.next() {
            if matches.any(|t| t.bound != first.bound) {
                return Err(SqlError::at(codes::AMBIGUOUS_COLUMN, format!("{} \"{}\" is ambiguous", clause, name), e.position));
            }
            return copied(binder, &first.bound);
        }
    }
    binder.bind(e)
}

/// A second copy of a select list's expression.
fn copied(binder: &Binder, b: &Bound) -> Result<Bound, SqlError> {
    let weight = held::weight(b);
    if weight > 0 { if let Some(db) = binder.engine { db.weigh(weight)?; } }
    Ok(b.clone())
}

fn check_key(b: &Bound,srfs:&[(usize,srf::Function)]) -> Result<(), SqlError> {
    if matches!(b.kind, Kind::Extra(i) if !srfs.iter().any(|(slot,_)|i==*slot)) {
        return Err(SqlError::at("42P20","window functions are not allowed in GROUP BY".to_string(),b.pos));
    }
    if matches!(b.kind, Kind::Agg(_)) {
        return Err(SqlError::at(codes::GROUPING_ERROR, String::from("aggregate functions are not allowed in GROUP BY"), b.pos));
    }
    for c in b.children() { check_key(c,srfs)?; }
    Ok(())
}

/// Stop at an entire grouped expression before checking any column beneath it.
fn check_group(b: &Bound, keys: &[Bound], scope: &Scope, width: usize, offset: Option<usize>) -> Result<(), SqlError> {
    if offset.is_none() && keys.contains(b) { return Ok(()); }
    match &b.kind {
        // A whole row is grouped as such, or through its table's primary key.
        Kind::Call(name, parts) if crate::rows::whole_parts(name).is_some() => {
            let first = parts.get(1).and_then(|p| match p.kind {
                Kind::Column(i) | Kind::WireColumn(i, _) => i.checked_sub(offset.unwrap_or(0)).filter(|&i| i < width),
                _ => None,
            });
            return match (first, crate::rows::whole_parts(name)) {
                (Some(slot), Some((table, _))) if !scope.dependent(slot, keys) => Err(SqlError::at(codes::GROUPING_ERROR,
                    if offset.is_some() { format!("subquery uses ungrouped column \"{}.*\" from outer query", table) }
                    else { format!("column \"{}.*\" must appear in the GROUP BY clause or be used in an aggregate function", table) },
                    b.pos)),
                _ => Ok(()),
            };
        }
        // The columns after the first say where the row is, which nobody wrote.
        Kind::Call(name, parts) if name.starts_with(column_size::CALL) => {
            return parts.first().map_or(Ok(()), |b| check_group(b, keys, scope, width, offset));
        }
        Kind::WireColumn(i,_) | Kind::Column(i) => {
            let slot = match i.checked_sub(offset.unwrap_or(0)) {
                Some(index) if index < width => index,
                _ => return Ok(()),
            };
            if let Some(c) = scope.columns.get(slot) {
                if scope.dependent(slot, keys) || keys.iter().any(|k| k.kind.column_slot() == Some(slot)) {
                    return Ok(());
                }
                let message = if offset.is_some() {
                    format!("subquery uses ungrouped column \"{}.{}\" from outer query", c.table, c.name)
                } else {
                    format!("column \"{}.{}\" must appear in the GROUP BY clause or be used in an aggregate function", c.table, c.name)
                };
                return Err(SqlError::at(codes::GROUPING_ERROR, message, b.pos));
            }
        }
        Kind::ArrayQuery(plan) | Kind::Scalar(plan) | Kind::Exists(plan) | Kind::Quantified { plan, .. } => {
            plan.check_outer(keys, scope, width, offset.unwrap_or(0))?;
        }
        Kind::Rows { plan: Some(plan), .. } => plan.check_outer(keys, scope, width, offset.unwrap_or(0))?,
        _ => {}
    }
    for c in b.children() { check_group(c, keys, scope, width, offset)?; }
    Ok(())
}

impl Plan {
    /// A plan that gives `targets` of the rows of `inputs` that pass `filter`.
    pub(super) fn reading(inputs: Vec<join::Input>, width: usize, filter: Option<Bound>, targets: Vec<Target>) -> Plan {
        Plan { pulled:false,marks:Vec::new(),group_srfs:Vec::new(),lifted:false,outer_slots:Vec::new(),with_ties:false,inputs,ctes:Vec::new(),
            recursive:None,inline:false,once:false,traits:Traits(None),fixed:Fixed(None,1),id:Fixed(None,1),set:None,width,targets,filter,group:Vec::new(),sets:Vec::new(),
            windows:Vec::new(),srfs:Vec::new(),extra:0,aggregates:Vec::new(),having:None,sort:Vec::new(),distinct:None,limit:None,offset:None,handed:Vec::new(),within:Vec::new(),names:Vec::new() }
    }

    /// Give the rows of a view the types of its columns. The query of one that
    /// an older version stored can have another string type by now.
    pub(super) fn declared(mut self, engine: &Engine, columns: &[ColumnDef]) -> Result<Plan,SqlError> {
        let string = |ty: Type| matches!(ty.element().unwrap_or(ty),Type::Text | Type::Varchar | Type::Bpchar);
        let differs = |t: &Target, c: &ColumnDef| t.bound.ty != c.ty && string(t.bound.ty) && string(c.ty);
        if !self.targets.iter().zip(columns).any(|(t,c)| differs(t,c)) { return Ok(self); }
        if self.set.is_some() || self.distinct.is_some() {
            let targets = self.targets.iter().enumerate().map(|(i,t)| Target {
                bound: Bound { kind: Kind::Column(i), ..t.bound.clone() }, ..t.clone()
            }).collect();
            let fixed = std::mem::replace(&mut self.fixed,Fixed(None,1));
            let width = self.targets.len();
            self = Plan { fixed, ..Plan::reading(vec![join::Input::derived(self)],width,None,targets) };
        }
        let mut binder = Binder::query(engine,None,"SELECT");
        for (t,c) in self.targets.iter_mut().zip(columns) {
            if differs(t,c) { t.bound = binder.coerce_implicit(t.bound.clone(),c.ty)?; }
        }
        Ok(self)
    }

    /// What the first source carries of the system columns, as a DML
    /// statement's RETURNING plan has its target first.
    pub(crate) fn system_columns(&self) -> u8 { self.inputs.first().map_or(0,join::Input::system_columns) }

    /// Inner columns and outer columns share an evaluation row. Only slots
    /// in the enclosing query's range are subject to its grouping rules.
    fn check_outer(&self, keys: &[Bound], scope: &Scope, width: usize, base: usize) -> Result<(), SqlError> {
        let offset = Some(base.saturating_add(self.width));
        let check = |b: &Bound| check_group(b, keys, scope, width, offset);
        for t in &self.targets { check(&t.bound)?; }
        for k in &self.sort { check(&k.bound)?; }
        for b in &self.group { check(b)?; }
        if let Some(b) = &self.filter { check(b)?; }
        if let Some(b) = &self.having { check(b)?; }
        for b in self.limit.iter().chain(&self.offset) { check(b)?; }
        for w in &self.windows { for b in w.expressions() { check(b)?; } }
        for spec in &self.aggregates {
            if let Some(b) = &spec.arg { check(b)?; }
            if let Some(b) = &spec.separator { check(b)?; }
        }
        for input in &self.inputs {
            for (on, slots) in input.predicates() {
                check_group(on, keys, scope, width, Some(base.saturating_add(slots)))?;
            }
        }
        if let Some(set) = &self.set {
            set.left.check_outer(keys, scope, width, base)?;
            set.right.check_outer(keys, scope, width, base)?;
            for row in &set.rows { row.check_outer(keys, scope, width, base)?; }
        }
        Ok(())
    }
}

/// DISTINCT ON may permute its leading keys. Once an unrelated sort key
/// occurs, every ON expression must already be accounted for.
fn bind_distinct(
    binder: &mut Binder, s: &Select, targets: &[Target], sort: &mut Vec<SortKey>,
) -> Result<Option<Vec<usize>>, SqlError> {
    let expressions = match &s.distinct {
        Some(keys) => keys,
        None => return Ok(None),
    };
    if expressions.is_empty() {
        for (k, item) in sort.iter().zip(s.order_by.iter()) {
            if !targets.iter().any(|t| t.bound == k.bound) {
                return Err(SqlError::at(codes::INVALID_COLUMN_REFERENCE,
                    String::from("for SELECT DISTINCT, ORDER BY expressions must appear in select list"), leftmost(&item.expr)));
            }
        }
        for t in targets { crate::geometry::equality(t.bound.ty,t.bound.pos)?; }
        return Ok(Some(Vec::new()));
    }
    binder.clause = "DISTINCT ON";
    let mut keys = Vec::new();
    for e in expressions {
        let key = resolve_key(binder, e, targets)?;
        crate::geometry::equality(key.ty,key.pos)?;
        keys.push(key);
    }
    let mut indices = Vec::new();
    let mut skipped = false;
    let mismatch = |e: &sql::Expr| SqlError::at(codes::INVALID_COLUMN_REFERENCE,
        String::from("SELECT DISTINCT ON expressions must match initial ORDER BY expressions"), leftmost(e));
    for (i, k) in sort.iter().enumerate() {
        // Sorting by the same value once more changes nothing.
        if sort.iter().take(i).any(|earlier| earlier.bound == k.bound) {
            continue;
        }
        match keys.iter().zip(expressions.iter()).find(|(b, _)| **b == k.bound) {
            Some((_, e)) if skipped => return Err(mismatch(e)),
            Some(_) => indices.push(i),
            None => skipped = true,
        }
    }
    for (bound, e) in keys.into_iter().zip(expressions.iter()) {
        if !sort.iter().any(|k| k.bound == bound) {
            if skipped { return Err(mismatch(e)); }
            indices.push(sort.len());
            sort.push(SortKey { bound, descending: false, nulls_first: false });
        }
    }
    Ok(Some(indices))
}

/// The bytes of a key's place in a tree, besides the key.
pub(crate) const KEY: usize = 48;

/// Why a view that only DELETE can write is refused.
pub(super) const NO_COLUMNS: &str = "Views that have no updatable columns are not automatically updatable.";

/// What a plan that runs more than once needn't ask itself again. A copy
/// knows nothing, since it may be about to change.
#[derive(Debug)]
pub(super) struct Traits(Option<Box<Trait>>);

#[derive(Debug)]
struct Trait {
    /// Whether it may write large objects, and whether it calls anything.
    large: bool,
    calls: bool,
    /// The columns that it reads of its input, as `columns_read` says.
    reads: Vec<bool>,
    /// Whether the filter has sub-queries.
    queries: bool,
    /// The columns that a filter reads which can be tested while the rest of
    /// the row isn't decoded.
    tested: Option<Vec<bool>>,
}

impl Clone for Traits { fn clone(&self) -> Traits { Traits(None) } }

/// They follow from the rest of the plan.
impl PartialEq for Traits { fn eq(&self, _: &Traits) -> bool { true } }

/// A group retains one representative row. Binding proves every non-aggregate
/// expression has the same value throughout the group.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Plan {
    /// The rows are locked with those of the query around it.
    pub(super) pulled: bool,
    pub(super) marks: Vec<join::RowMark>,
    pub(super) inputs: Vec<join::Input>,
    ctes: Vec<(usize, Plan)>,
    recursive: Option<Recursive>,
    inline: bool,
    /// Whether one place in a FROM list is all that reads this WITH query.
    once: bool,
    traits: Traits,
    pub(super) fixed: Fixed,
    /// Tells the queries of a statement apart.
    pub(super) id: Fixed,
    set: Option<Box<SetPlan>>,
    pub(super) width: usize,
    pub(super) targets: Vec<Target>,
    pub(super) filter: Option<Bound>,
    group: Vec<Bound>,
    sets: Vec<Vec<usize>>,
    windows: Vec<window::Call>,
    srfs: Vec<(usize,srf::Function)>,
    group_srfs: Vec<(usize,srf::Function)>,
    /// Whether it reads an aggregate of a query further out.
    pub lifted: bool,
    pub outer_slots: Vec<bind::OuterSlot>,
    extra: usize,
    aggregates: Vec<AggSpec>,
    having: Option<Bound>,
    pub(super) sort: Vec<SortKey>,
    distinct: Option<Vec<usize>>,
    with_ties: bool,
    limit: Option<Bound>,
    offset: Option<Bound>,
    /// Lists to evaluate one after the other over a row of `targets`. Only a
    /// RETURNING list has any. See [`sql::Handed`].
    pub(super) handed: Vec<Plan>,
    /// Comparisons that the query around it makes with the numbers of the
    /// only window call. Rows for which one isn't true may be left out.
    within: Vec<(bind::CmpOp,Bound)>,
    /// What the columns that it reads are called, if it is only to be shown.
    names: Vec<join::shown::Name>,
}

/// Mark the columns that `b` reads in `read`. False if that isn't plain to
/// see, as with a sub-query, which can read them too.
///
/// This one doesn't look into sub-queries. [`mark_all`] does.
pub(super) fn mark_columns(b: &Bound, read: &mut [bool]) -> bool {
    if b.plan().is_some() || matches!(b.kind, Kind::Rows { .. }) { return false; }
    if let Some(i) = b.kind.column_slot() {
        if let Some(read) = read.get_mut(i) { *read = true; }
    }
    b.children().into_iter().all(|x| mark_columns(x, read))
}

/// Like [`mark_columns`] for a condition whose subqueries are
/// [`correlated::settled`], if the rest of it is repeatable and calls nothing.
fn mark_known(b: &Bound, read: &mut [bool]) -> bool {
    if matches!(b.kind, Kind::Scalar(_)) { return true; }
    if !steady(b) || b.writes_large() || matches!(b.kind, Kind::Rows { .. }) { return false; }
    if let Some(i) = b.kind.column_slot() {
        if let Some(read) = read.get_mut(i) { *read = true; }
    }
    b.children().into_iter().all(|x| mark_known(x, read))
}

/// Like [`mark_columns`], also for what `EXISTS` and `IN` read of the row.
fn mark_all(b: &Bound, read: &mut [bool]) -> bool {
    match &b.kind {
        Kind::Exists(plan) | Kind::Quantified { plan, .. } => if !plan.mark_around(read) { return false; },
        _ => if b.plan().is_some() || matches!(b.kind, Kind::Rows { .. }) { return false; },
    }
    if let Some(i) = b.kind.column_slot() {
        if let Some(read) = read.get_mut(i) { *read = true; }
    }
    b.children().into_iter().all(|x| mark_all(x, read))
}

impl Plan {
    /// Marks what this sub-query reads of the row around it. False if that
    /// isn't plain to see.
    fn mark_around(&self, read: &mut [bool]) -> bool {
        if self.alone() { return true; }
        if !self.one_block() || self.base_input().is_none() { return false; }
        let mut pending: Vec<&Bound> = self.targets.iter().map(|t| &t.bound).chain(&self.filter).chain(&self.limit).collect();
        while let Some(b) = pending.pop() {
            if let Some(plan) = b.plan() { if !plan.alone() { return false; } }
            if let Some(read) = b.kind.column_slot().and_then(|i| i.checked_sub(self.width)).and_then(|i| read.get_mut(i)) { *read = true; }
            pending.extend(b.children());
        }
        true
    }

    /// Whether it only filters the rows of its FROM list and makes one row
    /// of each, up to its LIMIT.
    pub(super) fn one_block(&self) -> bool {
        self.joins_only() && self.marks.is_empty() && !self.pulled && !self.lifted && !self.with_ties && self.outer_slots.is_empty()
            && self.windows.is_empty() && self.srfs.is_empty() && self.group_srfs.is_empty() && self.group.is_empty() && self.sets.is_empty()
            && self.aggregates.is_empty() && self.having.is_none() && self.distinct.is_none() && self.offset.is_none()
    }

    /// Whether it does nothing but read one table: nobody can tell if it runs
    /// although no row needs its answer.
    pub(super) fn only_reads(&self) -> bool {
        self.joins_only() && self.base_input().is_some() && self.srfs.is_empty() && self.group_srfs.is_empty() && self.windows.is_empty()
            && self.targets.iter().map(|t| &t.bound).chain(&self.filter).chain(&self.group).chain(&self.having).chain(&self.limit).chain(&self.offset)
                .chain(self.sort.iter().map(|k| &k.bound)).all(tidy)
            && self.aggregates.iter().all(|a| a.user.is_none() && a.arg.iter().chain(&a.direct).chain(&a.separator).chain(&a.filter)
                .chain(a.order.iter().map(|k| &k.bound)).all(tidy))
    }

    pub(super) fn unlimited(&self) -> bool { self.limit.is_none() }

    /// Whether it wants the first rows in some order, `most` at most and the
    /// same number each time.
    pub(super) fn wants_first(&self, engine: &Execution, most: i64) -> bool {
        if self.sort.is_empty() || self.offset.is_some() || self.with_ties || self.distinct.is_some() { return false; }
        let limit = self.limit.as_ref().and_then(|b| access::literal(engine,b,Type::Int8));
        matches!(limit,Some(Value::Int8(n)) if n <= most)
    }

    /// Whether its LIMIT leaves at least one of the rows that there are, as
    /// [`Plan::for_exists`] has it.
    pub(super) fn leaves_one(&self) -> bool {
        self.limit.as_ref().map_or(true, |b| matches!(b.kind, Kind::Const(Value::Int8(n)) if n > 0))
    }

    /// The only source, if it is a stored table.
    fn base_input(&self) -> Option<&join::Input> {
        match self.inputs.as_slice() { [input] if input.stored() => Some(input), _ => None }
    }

    /// The slots of its row that its list reads.
    pub(crate) fn listed(&self) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();
        for t in &self.targets { t.bound.read_columns(self.width, &mut out); }
        out
    }

    pub(crate) fn row_width(&self) -> usize { self.width }

    /// How many queries it holds, itself included.
    pub(crate) fn weight(&self) -> usize { self.fixed.1 }

    /// The expression that this works out, if it does nothing else.
    pub(super) fn expression(&self) -> Option<&Bound> {
        let [t] = self.targets.as_slice() else { return None; };
        let more = self.filter.is_some() || self.limit.is_some() || self.offset.is_some() || self.distinct.is_some() || self.with_ties
            || !self.marks.is_empty() || !self.sets.is_empty() || !self.group_srfs.is_empty() || !self.handed.is_empty() || self.extra != 0;
        (!more && self.tableless()).then_some(&t.bound)
    }

    /// The first thing that it selects.
    pub(super) fn leading(&self) -> Option<&Bound> { self.targets.first().map(|t| &t.bound) }

    /// Whether this is a list of expressions that reads no table, as in
    /// `SELECT f(1), 2`, so that nothing is being read when it calls `f`.
    pub(super) fn tableless(&self) -> bool {
        self.inputs.is_empty() && self.ctes.is_empty() && self.recursive.is_none() && self.set.is_none() && self.srfs.is_empty()
            && self.group.is_empty() && self.windows.is_empty() && self.aggregates.is_empty() && !self.lifted
            && self.having.is_none() && self.sort.is_empty()
            && !self.targets.iter().map(|t| &t.bound).chain(&self.filter).chain(&self.limit).chain(&self.offset).any(Bound::queries)
    }

    pub(super) fn read_only(&self) -> Option<&'static str> {
        if self.distinct.is_some() { return Some("Views containing DISTINCT are not automatically updatable."); }
        if !self.windows.is_empty() { return Some("Views that return window functions are not automatically updatable."); }
        if !self.srfs.is_empty() { return Some("Views that return set-returning functions are not automatically updatable."); }
        if !self.group.is_empty() || !self.sets.is_empty() { return Some("Views containing GROUP BY are not automatically updatable."); }
        if self.having.is_some() { return Some("Views containing HAVING are not automatically updatable."); }
        if self.set.is_some() { return Some("Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable."); }
        if !self.ctes.is_empty() { return Some("Views containing WITH are not automatically updatable."); }
        if self.limit.is_some() || self.offset.is_some() { return Some("Views containing LIMIT or OFFSET are not automatically updatable."); }
        if !self.aggregates.is_empty() { return Some("Views that return aggregate functions are not automatically updatable."); }
        if self.inputs.len() != 1 { return Some("Views that do not select from a single table or view are not automatically updatable."); }
        if !self.targets.iter().any(|t| matches!(t.bound.kind,Kind::Column(_) | Kind::WireColumn(..))) {
            return Some(NO_COLUMNS);
        }
        None
    }

    /// Whether PostgreSQL's usual plan for this shape can be read backwards,
    /// which decides whether a cursor without SCROLL may fetch backwards. A
    /// sort on top can; joins, grouping, windows and set operations can't.
    pub(super) fn backward(&self) -> bool {
        if !self.marks.is_empty() || !self.windows.is_empty() || self.recursive.is_some() { return false; }
        if let Some(set) = &self.set {
            return self.sort.is_empty() && set.all && matches!(set.op,sql::SetOp::Union)
                && set.left.backward() && set.right.backward() && set.rows.iter().all(Plan::backward);
        }
        if !self.sort.is_empty() { return true; }
        if self.distinct.is_some() || !self.group.is_empty() || !self.sets.is_empty() || !self.aggregates.is_empty()
            || self.having.is_some() || !self.srfs.is_empty() || !self.group_srfs.is_empty() { return false; }
        // EXISTS and IN subqueries usually become semi-joins.
        let joined = access::terms(self.filter.as_ref()).iter().any(|term| match &term.kind {
            Kind::Exists(_) => true,
            Kind::Quantified { all, .. } => !*all,
            Kind::Rows { all, .. } => *all == Some(false),
            Kind::Not(x) => matches!(x.kind,Kind::Exists(_)),
            _ => false,
        });
        match self.inputs.as_slice() {
            [input] if !joined => input.backward(),
            _ => false,
        }
    }

    /// Has it test by itself what it can of `outer`, the condition of the query
    /// around it. True if there was any. See [`sift`].
    fn push_filter(&mut self, outer: &Bound) -> bool {
        let terms = access::terms(Some(outer));
        self.within = self.ranked(terms.iter().copied());
        self.sift(&terms)
    }

    /// Puts the conditions in the order in which they are tested.
    fn arrange(&mut self, engine: &Engine) {
        let Plan { filter,inputs,width,.. } = self;
        quals::arrange(engine,filter,*width,&|| join::starts(inputs),quals::Place::Where);
    }

    /// Makes `b`, which reads the columns of its result, compute them from its
    /// sources. False if one of them isn't the same each time.
    fn beneath_list(&self, b: &mut Bound) -> bool {
        if let Some(i) = b.kind.column_slot() {
            let Some(t) = self.targets.get(i).filter(|t| repeatable(&t.bound)) else { return false; };
            *b = t.bound.clone();
            return true;
        }
        matches!(b.kind,Kind::Stable(..)) || inherit::inner(b).into_iter().all(|c| self.beneath_list(c))
    }

    /// Whether it leaves out by itself the rows for which `b`, which reads
    /// its result, isn't true. See [`sift`].
    pub(super) fn tests_itself(&self, b: &Bound) -> bool {
        let mut b = b.clone();
        self.beneath_list(&mut b) && access::terms(self.filter.as_ref()).into_iter().any(|t| *t == b)
    }

    /// How `terms` limit what `row_number()` and its like give. Those numbers
    /// only grow in a partition, so the rest of it isn't needed then.
    fn ranked<'t>(&self, terms: impl Iterator<Item = &'t Bound>) -> Vec<(bind::CmpOp,Bound)> {
        let mut found = Vec::new();
        let [call] = self.windows.as_slice() else { return found; };
        if call.ranks().is_none() || self.distinct.is_some() || self.limit.is_some() || self.offset.is_some() || !self.srfs.is_empty()
            || !self.marks.is_empty() || self.set.is_some() || self.targets.iter().any(|t| t.bound.can_call()) { return found; }
        let slot = call.at();
        let numbers = |b: &Bound| b.kind.column_slot().and_then(|i| self.targets.get(i)).map_or(false,|t| matches!(t.bound.kind,Kind::Extra(n) if n == slot));
        let fixed = |b: &Bound| matches!(b.kind,Kind::Const(_) | Kind::Param(_) | Kind::NumericLiteral(_));
        for term in terms.take(32) {
            let Kind::Cmp(op,a,b) = &term.kind else { continue; };
            if numbers(a) && fixed(b) { found.push((*op,Bound::clone(b))); }
            else if numbers(b) && fixed(a) { found.push((by_column::reversed(*op),Bound::clone(a))); }
        }
        found
    }

    /// EXISTS only needs the presence of a row. Its target expressions are
    /// never evaluated, but a global aggregate still produces its empty group.
    pub fn for_exists(&mut self) {
        self.targets.clear();
        if self.offset.is_none() {
            self.sort.clear();
            self.distinct = None;
            if self.limit.is_none() {
                self.limit = Some(Bound { kind: Kind::Const(Value::Int8(1)), ty: Type::Int8, typmod: -1, pos: 0 });
            }
        }
    }

    fn project(&self, engine: &Execution, row: &[Value], finished: &[Value]) -> Result<(Row, Row), SqlError> {
        let values = eval::each(engine, self.targets.iter().map(|t| &t.bound), row, finished)?;
        Ok((values, self.sort_keys(engine, row, finished)?))
    }

    fn sort_keys(&self, engine: &Execution, row: &[Value], finished: &[Value]) -> Result<Row, SqlError> {
        let mut keys = Vec::with_capacity(self.sort.len());
        for k in &self.sort { keys.push(eval(engine, &k.bound, row, finished)?); }
        Ok(keys)
    }

    /// `generate_series` if this query reads nothing else.
    fn series(&self) -> Option<&srf::Function> {
        match (self.inputs.as_slice(),&self.set) { ([input],None) => input.series(), _ => None }
    }

    /// Adds what `row` gives to `output`, which needs no more than `enough` rows.
    fn emit(&self, db: &Execution, row: &[Value], finished: &mut Row, output: &mut Vec<(Row,Row)>, enough: usize) -> Result<(),SqlError> {
        if self.srfs.is_empty() {
            let item = self.project(db,row,finished)?;
            db.charge(&item.0)?;
            output.push(item);
            return Ok(());
        }
        let mut sets = Vec::new();
        for (slot,f) in &self.srfs { sets.push((*slot,f.lazy(db,row,finished)?)); }
        while output.len() < enough {
            db.engine.check_cancel()?;
            let mut more = false;
            for (slot,rows) in sets.iter_mut() {
                let v = rows.next(db.engine)?;
                more |= v.is_some();
                window::put(finished,*slot,v.unwrap_or(Value::Null))?;
            }
            if !more { break; }
            let item = self.project(db,row,finished)?;
            db.charge(&item.0)?;
            output.push(item);
        }
        Ok(())
    }

    /// `inner` if it is part of a query with other tables: then its sort keys
    /// say whose they are.
    pub fn explain(&self, engine: &Engine, lines: &mut Vec<String>, inner: bool) -> Result<(), SqlError> {
        let mut depth = 0;
        if self.limit.is_some() || self.offset.is_some() {
            explain::node(lines, depth, "Limit");
            depth += 6;
        }
        let base = self.base(engine)?;
        let mut path = match base { Some((t,only)) => self.path(&Execution::planning(engine),t,only,&[])?, None => access::Path::default() };
        if let Some((t,_)) = base.filter(|(t,_)| t.oid >= 16384 && self.limit.is_none()) { path.settle(&Execution::planning(engine),t)?; }
        let planning = Execution::planning(engine);
        let mut lead = if self.sort.is_empty() || path.ordered || self.limit.is_none() { None } else {
            let around = vec![Value::Null; self.width];
            // One that isn't known yet asks for some rows.
            let count = |b: &Option<Bound>,name: &str| eval_limit(&planning,b,&around,name).ok().flatten();
            let shape = self.shape(true,count(&self.offset,"OFFSET").unwrap_or(0),count(&self.limit,"LIMIT").unwrap_or(1));
            self.lead(&planning,&[],shape)?
        };
        let presorted = lead.as_ref().map(|l| (l.keys(),l.sorts()));
        if base.is_some() { if let Some(lead) = lead.take() { path = lead.into_path(); } }
        if presorted.map_or(!self.sort.is_empty() && !path.ordered,|p| p.1) {
            let own = |b: &Bound| match base {
                Some((table,_)) if !inner || self.names.is_empty() => explain::expression(engine,table,b,sql::MAX_HEIGHT),
                _ => join::shown::text(engine,&self.names,b),
            };
            let plain = !self.names.is_empty() && self.sets.is_empty() && self.windows.is_empty() && self.srfs.is_empty();
            if base.is_some() || plain { explain::sort(lines, depth, &own, &self.sort, presorted.map(|p| p.0)); }
            else { explain::node(lines, depth, "Sort"); }
            depth += 6;
        }
        if !self.srfs.is_empty() { explain::node(lines, depth, "ProjectSet"); depth += 6; }
        if !self.windows.is_empty() { explain::node(lines, depth, "WindowAgg"); depth += 6; }
        if base.is_some() && self.explain_ends(&planning,lines,depth)? { return Ok(()); }
        if !self.sets.is_empty() {
            explain::node(lines, depth, if self.group.is_empty() { "Aggregate" } else { "HashAggregate" });
            depth += 6;
        }
        if let Some((table,only)) = base {
            let plain = !self.sets.is_empty() || !self.windows.is_empty() || !self.srfs.is_empty() ||
                self.targets.iter().all(|t| t.bound.kind.column_slot().is_some());
            if !plain { depth = explain::computed(lines,depth,table,&path); }
            explain::scan(engine, lines, depth, &self.around(table), join::shown::alias(&self.names,&table.name), &path, self.filter.as_ref(), only);
        } else if self.inputs.is_empty() {
            match &self.set {
                Some(set) if set.values => explain::node(lines, depth, "Values Scan on \"*VALUES*\""),
                Some(set) => set.explain(engine, lines, depth)?,
                None => explain::node(lines, depth, "Result"),
            }
        } else {
            let (stream,share,free) = self.asks(engine, self.shape(!self.sort.is_empty(), 0, if self.limit.is_some() { 1 } else { usize::MAX }));
            let how = join::shown::How { stream, share, free, locked: !self.marks.is_empty(), lead: lead.as_ref() };
            join::shown::place(lines, depth, join::shown::drawn(&Execution::planning(engine), &self.inputs, self.filter.as_ref(), &self.names, how)?);
        }
        Ok(())
    }

    /// `table`, which this reads, with the columns of the queries around it
    /// after its own, as a condition names them.
    fn around<'t>(&self, table: &'t Table) -> std::borrow::Cow<'t,Table> {
        let mut seen = std::borrow::Cow::Borrowed(table);
        for (outer,name) in self.names.iter().skip(self.width) {
            let Some(mut column) = table.columns.first().cloned() else { break; };
            column.name = if outer.is_empty() { name.clone() } else { format!("{}.{}",outer,name) };
            seen.to_mut().columns.push(column);
        }
        seen
    }

    /// Only a plain base relation can pass its ordering through projection.
    pub(super) fn base<'a>(&self, engine: &'a Engine) -> Result<Option<(&'a Table,bool)>, SqlError> {
        match self.inputs.as_slice() {
            [input] => input.base(engine),
            _ => Ok(None),
        }
    }

    pub(super) fn path<'a>(&self, engine: &Execution<'a>, table: &'a Table, only: bool, outer: &[Value]) -> Result<access::Path<'a>, SqlError> {
        let ordered = self.limit.is_some() && self.sets.is_empty() && self.windows.is_empty() && self.srfs.is_empty();
        access::Path::beside(engine, table, self.filter.as_ref(), if ordered { &self.sort } else { &[] }, only, self.width, outer)
    }

    /// Whether its rows come from its own FROM list and nowhere else.
    pub(super) fn joins_only(&self) -> bool { self.set.is_none() && self.recursive.is_none() && self.ctes.is_empty() }

    /// The expressions of a query over no table, such as `SELECT nextval('s')`.
    pub(super) fn without_table(&self) -> Option<Vec<&Bound>> {
        if !self.joins_only() || !self.inputs.is_empty() || !self.windows.is_empty() || !self.srfs.is_empty()
            || !self.group_srfs.is_empty() || !self.aggregates.is_empty() { return None; }
        Some(self.targets.iter().map(|t| &t.bound).chain(&self.filter).chain(&self.group).chain(&self.having)
            .chain(&self.limit).chain(&self.offset).collect())
    }

    /// Whether it reads nothing of the queries around it.
    pub fn alone(&self) -> bool { self.fixed.0.is_some() }

    /// The values of a subquery that depends on no outer row, to be looked up.
    pub fn members(&self, engine: &Execution, from: Type, ty: Type) -> Result<Option<Mine<Members>>, SqlError> {
        let Some(id) = self.fixed.0 else { return Ok(None); };
        if let Some(found) = engine.memo()?.members.get(&id) { return Ok(Some(found.clone())); }
        let mut members = Members::default();
        let mark = engine.engine.memory.mark();
        // A number stays the same as one of this type.
        let same = crate::hashing::numbered(from) && (ty == from || ty == Type::Int8) && self.targets.first().map_or(false,|t| t.bound.ty == from);
        let asked = engine.memo()?.rows.contains_key(&id);
        let gathered = if same && !asked { self.gathered(engine)? } else { None };
        engine.engine.memory.release(mark);
        if let Some(g) = gathered {
            members.null = g.null;
            engine.engine.memory.keep(members.keys.take(g.numbers))?;
            let members = Arc::new(Arc::new(members));
            engine.memo()?.members.insert(id, members.clone());
            return Ok(Some(members));
        }
        // The choice of a path may have asked for them already.
        let known = engine.memo()?.rows.get(&id).cloned();
        let rows = match known { Some(rows) => rows, None => Arc::new(self.execute(engine,&[])?) };
        engine.engine.memory.release(mark);
        for r in rows.iter() {
            let v = types::cast_in(r.first().unwrap_or(&Value::Null), from, ty, engine.engine.clock()?)?;
            members.add(engine, &v)?;
        }
        let members = Arc::new(Arc::new(members));
        engine.memo()?.members.insert(id, members.clone());
        Ok(Some(members))
    }

    /// Whether the query returns the row that `cells` holds, by the pairs of
    /// expressions in `keys`; `None` if the rows have to be compared.
    pub fn row_member(&self, engine: &Execution, cells: &[Value], keys: &[(Bound, Bound)]) -> Result<Option<bool>, SqlError> {
        let Some(id) = self.fixed.0 else { return Ok(None); };
        let known = engine.memo()?.tuples.get(&id).cloned();
        let known = match known {
            Some(known) => known,
            None => {
                let mut found = Some(BTreeSet::new());
                for r in self.subquery(engine, &[], &[])?.iter() {
                    let mut input = vec![Value::Null; cells.len()];
                    input.extend(r.iter().cloned());
                    let key = tuple_key(engine, keys.iter().map(|k| &k.1), &input)?;
                    let (Some(all), Some(key)) = (&mut found, key) else { found = None; break; };
                    engine.engine.memory.keep(key.len().saturating_add(KEY))?;
                    all.insert(key);
                }
                let known = Arc::new(found);
                engine.memo()?.tuples.insert(id, known.clone());
                known
            }
        };
        let Some(rows) = known.as_ref() else { return Ok(None); };
        Ok(tuple_key(engine, keys.iter().map(|k| &k.0), cells)?.map(|key| rows.contains(&key)))
    }

    pub fn subquery(&self,engine:&Execution,row:&[Value],aggregates:&[Value]) -> Result<Arc<Vec<Row>>,SqlError> {
        if let Some(id) = self.fixed.0 {
            if let Some(rows) = engine.memo()?.rows.get(&id) { return Ok(rows.clone()); }
            let rows = Arc::new(engine.cached(self,&[])?);
            engine.memo()?.rows.insert(id,rows.clone());
            return Ok(rows);
        }
        let beneath = if self.outer_slots.is_empty() { None } else { Some(self.beneath(engine,aggregates)?) };
        let outer = beneath.as_ref().map_or(&[][..],|e| e.outer.as_slice());
        let asked = match self.recall(engine,row,outer)? { answers::Asked::Known(rows) => return Ok(rows), asked => asked };
        // The caller reads the rows of a correlated subquery and drops them,
        // unless they answer other rows as well.
        let mark = engine.engine.memory.mark();
        let rows = Arc::new(self.execute(beneath.as_ref().unwrap_or(engine),row)?);
        engine.engine.memory.release(mark);
        self.remember(engine,asked,row,outer,&rows)?;
        Ok(rows)
    }

    /// An execution for this subquery, with the outer aggregates it reads.
    pub(super) fn beneath<'a>(&self,engine:&Execution<'a>,aggregates:&[Value]) -> Result<Execution<'a>,SqlError> {
        let mut nested = engine.clone();
        nested.outer.clear();
        for slot in &self.outer_slots {
            nested.outer.push(match *slot {
                bind::OuterSlot::Own(i) => aggregates.get(i),
                bind::OuterSlot::Passed(i) => engine.outer.get(i),
            }.ok_or_else(scalar::bad)?.clone());
        }
        Ok(nested)
    }

    fn qualify(&self,e:&Execution,outer:&[Value],mut parts:&[join::Part]) -> Result<Option<Row>,SqlError> {
        let mut row = Vec::new();
        for input in &self.inputs {
            let n = input.leaves();
            let own = parts.get(..n).ok_or_else(scalar::bad)?;
            let width = row.len();
            row.extend_from_slice(outer);
            let Some(joined) = input.rejoin(e,outer,&row,own)? else { return Ok(None); };
            row.truncate(width);
            parts = parts.get(n..).ok_or_else(scalar::bad)?;
            row.extend(joined);
        }
        row.extend_from_slice(outer);
        if let Some(f) = &self.filter {
            if !holds(e,f,&row,&[])? { return Ok(None); }
        }
        Ok(Some(row))
    }

    /// Lock the rows below this subquery only when the query around it does,
    /// for those that it returns, if this is as simple as PostgreSQL needs it
    /// to merge the two.
    pub(super) fn pull(&mut self) {
        self.pulled = !self.inputs.is_empty() && self.distinct.is_none() && self.windows.is_empty() && self.srfs.is_empty()
            && self.group_srfs.is_empty() && self.group.is_empty() && self.sets.is_empty() && self.having.is_none()
            && self.set.is_none() && self.recursive.is_none() && self.ctes.is_empty() && self.limit.is_none() && self.offset.is_none()
            && self.aggregates.is_empty() && self.sort.is_empty() && !self.lifted
            && self.targets.iter().all(|t| repeatable(&t.bound));
    }

    pub(super) fn leaves(&self) -> usize { self.inputs.iter().fold(0,|n,i| n.saturating_add(i.leaves())) }

    /// The rows that pass WHERE, with their parts.
    fn candidates(&self,e:&Execution,outer:&[Value],first:usize,load:join::Load,keep:join::Keep) -> Result<join::Tracked,SqlError> {
        let mut rows = Vec::new();
        for (parts,_) in join::beside(e,&self.inputs,outer,self.filter.as_ref(),first,load,keep)? {
            e.engine.check_cancel()?;
            if let Some(row) = self.qualify(e,outer,&parts)? { rows.push((parts,row)); }
        }
        Ok(rows)
    }

    /// This subquery's rows, with the parts of the rows that they come from.
    pub(super) fn tracked(&self,e:&Execution,outer:&[Value],first:usize,load:join::Load,keep:join::Keep) -> Result<join::Tracked,SqlError> {
        let mut out = Vec::new();
        for (parts,row) in self.candidates(e,outer,first,load,keep)? { out.push((parts,self.projected(e,&row)?)); }
        Ok(out)
    }

    pub(super) fn again(&self,e:&Execution,outer:&[Value],parts:&[join::Part]) -> Result<Option<Row>,SqlError> {
        self.qualify(e,outer,parts)?.map(|row| self.projected(e,&row)).transpose()
    }

    fn projected(&self,e:&Execution,row:&[Value]) -> Result<Row,SqlError> {
        eval::each(e,self.targets.iter().map(|t| &t.bound),row,&[])
    }

    /// Lock after sorting but before OFFSET/LIMIT. Preserve the identity
    /// of each part of a joined row, even with duplicate projected rows.
    fn locking(&self,e:&Execution,outer:&[Value],offset:usize,limit:usize) -> Result<Vec<Row>,SqlError> {
        let db = e.engine;
        if db.objects.functions.is_empty() { return self.lock_found(e,outer,offset,limit,None); }
        // A function that the query calls may write to the tables that it locks.
        let mut tables = Vec::new();
        for mark in self.marks.iter().filter(|m| m.mode != 0) {
            tables.extend(db.below(db.input_table(mark.oid)?,mark.only).iter().map(|t| t.oid));
        }
        let command = db.locking_command(tables)?;
        // The rows are locked and read again in the newest view.
        let result = db.in_one_view(|| self.lock_found(e,outer,offset,limit,Some(command)));
        db.journal.end();
        result
    }

    fn lock_found(&self,e:&Execution,outer:&[Value],mut offset:usize,limit:usize,command:Option<u64>) -> Result<Vec<Row>,SqlError> {
        let db = e.engine;
        if db.settings.read_only() {
            return Err(SqlError::new("25006","cannot execute SELECT FOR UPDATE in a read-only transaction".to_string()));
        }
        // Candidates come from the ordinary join strategy, with WHERE
        // bounds driving the first relation's access path. Only rows that
        // survive sorting, OFFSET and LIMIT are locked below.
        let mut filters = Vec::new();
        for mark in &self.marks {
            if mark.oid == 0 { filters.push(None); continue; }
            let t = db.input_table(mark.oid)?;
            let mode = if mark.mode == 0 { locks::ACCESS } else { locks::ROW_SHARE };
            for t in db.below(t,mark.only) { db.tx()?.relation(t.oid,mode,locks::WAIT,&t.name)?; }
            let select = db.row_filter_as(t,"select",false,mark.who)?;
            let update = if mark.mode != 0 { db.row_filter_as(t,"update",false,mark.who)? } else { None };
            filters.push(Some((t,select,update)));
        }
        let keep = |n:usize,row:&Row| -> Result<bool,SqlError> {
            let Some(Some((_,select,update))) = filters.get(n) else { return Err(scalar::bad()); };
            for f in select.iter().chain(update.iter()) { if !f.passes(db,row)? { return Ok(false); } }
            Ok(true)
        };
        let ordered = self.marks.len() == 1 && self.base(db)?.is_some();
        let load = |n:usize,filter:Option<&Bound>| -> Result<Vec<(partitions::Spot,Row)>,SqlError> {
            let Some(Some((t,_,_))) = filters.get(n) else { return Err(scalar::bad()); };
            let only = self.marks.get(n).map_or(false,|m| m.only);
            let path = if ordered { self.path(e,t,only,outer)? } else { access::Path::over(e,t,filter,&[],only)? };
            let mut rows = Vec::new();
            let system = self.marks.get(n).map_or(0,|m| m.system);
            path.scan(db,t,!db.objects.functions.is_empty(),|part,tid,mut row| {
                db.check_cancel()?;
                if keep(n,&row)? {
                    system_columns::extend(&db.tx()?,part,system,tid,&mut row)?;
                    e.charge(&row)?;
                    rows.push(((part.oid,tid),row));
                }
                Ok(true)
            })?;
            Ok(rows)
        };
        let mut ordered = Vec::new();
        for (parts,row) in self.candidates(e,outer,0,&load,&keep)? {
            let mut keys = Vec::new();
            for k in &self.sort { keys.push(eval(e,&k.bound,&row,&[])?); }
            ordered.push((parts,row,keys));
        }
        if !self.sort.is_empty() { ordered.sort_by(|a,b|compare_keys(&a.2,&b.2,&self.sort)); }
        let mut output = Vec::new();
        // The sort keys of the last row returned, for WITH TIES.
        let mut last: Vec<Value> = Vec::new();
        'candidate: for (mut parts,mut row,_) in ordered {
            db.check_cancel()?;
            let mut changed = false;
            for (mark,part) in self.marks.iter().zip(parts.iter_mut()) {
                if mark.mode == 0 { continue; }
                let Some((Some((home,tid)),values)) = part.as_mut() else { continue; };
                let t = db.input_table(mark.oid)?;
                let part = if *home == t.oid { t } else { db.input_table(*home)? };
                if command.map_or(false,|c| db.journal.touched((*home,*tid),c)) { continue 'candidate; }
                let Some((id,replacement)) = db.tx()?.lock_row(part.oid,*tid,mark.mode,mark.how,&part.name)?
                    else { continue 'candidate; };
                if let Some(new) = replacement {
                    let mut new = db.seen(t.oid,part.oid,part.completed(new))?;
                    for op in ["select","update"] {
                        if let Some(f) = db.row_filter_as(t,op,false,mark.who)? {
                            if !f.passes(db,&new)? { continue 'candidate; }
                        }
                    }
                    system_columns::extend(&db.tx()?,part,mark.system,id,&mut new)?;
                    *values = new;
                    changed = true;
                }
            }
            if changed {
                let Some(fresh) = self.qualify(e,outer,&parts)? else { continue; };
                row = fresh;
            }
            if offset != 0 { offset -= 1; continue; }
            if self.with_ties {
                let mut keys = Vec::new();
                for k in &self.sort { keys.push(eval(e,&k.bound,&row,&[])?); }
                // As in PostgreSQL, the row that ends the ties is locked too.
                if output.len() >= limit && compare_keys(&last,&keys,&self.sort) != Ordering::Equal { break; }
                last = keys;
            }
            let mut values = Vec::new();
            for t in &self.targets { values.push(eval(e,&t.bound,&row,&[])?); }
            output.push(values);
            if !self.with_ties && output.len() >= limit { break; }
        }
        Ok(output)
    }

    /// Whether each result row is one row of each table that is scanned.
    pub fn scans_only(&self) -> bool { self.windows.is_empty() && self.srfs.is_empty() && self.aggregates.is_empty() }

    /// Run the plan. Of what it held while it ran, only the result stays
    /// counted.
    pub fn execute(&self, engine: &Execution, outer: &[Value]) -> Result<Vec<Row>, SqlError> {
        let mark = engine.engine.memory.mark();
        let rows = self.produce(engine,outer)?;
        // The rows of one table are counted as they are, and nothing else is.
        if !self.plain() {
            engine.engine.memory.release(mark);
            engine.engine.memory.add(memory::rows_bytes(&rows))?;
        }
        Ok(rows)
    }

    /// Whether something it computes for a row could write: then nothing must
    /// be in the middle of being read.
    fn may_write(&self, db: &Engine) -> bool {
        if let Some(known) = &self.traits.0 { return (known.large || !db.objects.functions.is_empty()) && known.calls; }
        (self.may_write_large() || !db.objects.functions.is_empty()) && self.may_call()
    }

    fn may_write_large(&self) -> bool {
        self.targets.iter().map(|t| &t.bound).chain(self.sort.iter().map(|k| &k.bound)).chain(&self.filter).any(Bound::writes_large)
    }

    /// Note what follows from the plan as it is, before it runs many times.
    pub(super) fn settle_traits(&mut self) {
        let mut reads = vec![false; self.width];
        let tested = self.filter.as_ref().map_or(false,|f| repeatable(f) && !f.can_call() && mark_columns(f,&mut reads));
        self.traits = Traits(Some(Box::new(Trait { large: self.may_write_large(),calls: self.may_call(),reads: self.columns_read(self.width),
            queries: self.filter.as_ref().map_or(false,|f| f.queries()),tested: tested.then_some(reads) })));
    }

    fn may_call(&self) -> bool {
        self.srfs.iter().any(|(_,f)| f.can_call()) || self.targets.iter().any(|t| t.bound.can_call()) || self.sort.iter().any(|k| k.bound.can_call())
            || self.filter.as_ref().map_or(false, Bound::can_call) || self.group.iter().any(Bound::can_call)
            || self.aggregates.iter().any(|a| a.user.is_some() || a.arg.as_ref().map_or(false, Bound::can_call)
                || a.separator.as_ref().map_or(false, Bound::can_call)
                || a.filter.as_ref().map_or(false, Bound::can_call)
                || a.order.iter().any(|k| k.bound.can_call()))
    }

    /// Which of the first `width` columns of its input it reads. Empty for
    /// all of them, and where that isn't plain to see.
    fn columns_read(&self, width: usize) -> Vec<bool> {
        if let Some(known) = self.traits.0.as_ref().filter(|_| width == self.width) { return known.reads.clone(); }
        if self.pulled || !self.marks.is_empty() || !self.srfs.is_empty() || !self.group_srfs.is_empty() { return Vec::new(); }
        let mut pending: Vec<&Bound> = self.targets.iter().map(|t| &t.bound).chain(&self.filter).chain(&self.group).chain(&self.having)
            .chain(self.sort.iter().map(|k| &k.bound)).collect();
        for w in &self.windows { pending.extend(w.expressions()); }
        for a in self.aggregates.iter().chain(self.windows.iter().filter_map(|w| w.agg.as_ref())) {
            if a.user.is_some() { return Vec::new(); }
            pending.extend(a.arg.iter().chain(&a.direct).chain(&a.separator).chain(&a.filter).chain(a.order.iter().map(|k| &k.bound)));
        }
        let mut out = vec![false; width];
        if pending.into_iter().all(|b| mark_all(b, &mut out)) { out } else { Vec::new() }
    }

    /// The table and the places of its columns in a row, if this is nothing
    /// but some columns of all rows of a stored table.
    pub(super) fn stored_columns<'a>(&self, engine: &Execution<'a>) -> Result<Option<(&'a Table,Vec<usize>)>, SqlError> {
        let db = engine.engine;
        if !self.plain() || self.filter.is_some() || self.limit.is_some() || self.with_ties || self.extra != 0 || self.lifted
            || !self.group.is_empty() || !self.aggregates.is_empty() || self.having.is_some() || !self.group_srfs.is_empty()
            || !self.handed.is_empty() || self.inputs.iter().any(|i| i.system_columns() != 0) { return Ok(None); }
        let Some(slots) = self.targets.iter().map(|t| t.bound.kind.column_slot()).collect::<Option<Vec<usize>>>() else { return Ok(None); };
        for input in &self.inputs { input.access(db)?; }
        let Some((table,only)) = self.base(db)? else { return Ok(None); };
        if table.oid < 16384 || counters::is_local(table.oid) || slots.iter().any(|&i| i >= table.columns.len()) { return Ok(None); }
        let path = self.path(engine,table,only,&[])?;
        if !path.whole() || path.reads() != (None,None) { return Ok(None); }
        let who = self.inputs.first().and_then(|i| i.principal()).ok_or_else(no_transaction)?;
        Ok(if db.row_filter_as(table,"select",false,who)?.is_some() { None } else { Some((table,slots)) })
    }

    /// Whether it only filters and projects the rows of one table.
    fn plain(&self) -> bool {
        self.inputs.len() == 1 && self.inputs.first().map_or(false,join::Input::stored) && self.ctes.is_empty()
            && self.recursive.is_none() && self.set.is_none() && self.marks.is_empty() && self.sets.is_empty()
            && self.windows.is_empty() && self.srfs.is_empty() && self.sort.is_empty() && self.distinct.is_none()
            && self.offset.is_none()
    }

    /// Whether the order in which it gets the rows of its FROM list says
    /// nothing about the result but how groups and equal sort keys follow
    /// each other.
    fn any_order(&self) -> bool {
        let sorted = !self.sort.is_empty() && self.distinct.is_none();
        self.windows.is_empty() && self.srfs.is_empty() && self.group_srfs.is_empty() && !self.lifted
            && if self.sets.is_empty() { sorted } else { self.aggregates.iter().all(|a| eval::merges(a) && a.func != bind::AggFunc::Any) }
    }

    /// What is done with the rows of the FROM list, which come in no useful
    /// order if `sort`.
    fn shape(&self, sort: bool, offset: usize, limit: usize) -> sink::Shape {
        let grouped = !self.sets.is_empty();
        let early = !self.with_ties && !grouped && self.windows.is_empty() && !sort && self.distinct.is_none();
        // Volatile targets such as nextval must see the final order and
        // only the rows surviving OFFSET and LIMIT. For plain scans keep
        // the input until then, unless sorting itself needs a volatile key.
        let late = (sort || offset != 0) && !grouped && self.distinct.is_none()
            && self.windows.is_empty() && self.srfs.is_empty()
            && self.targets.iter().any(|t| !repeatable(&t.bound))
            && self.sort.iter().all(|k| repeatable(&k.bound));
        let enough = if early { offset.saturating_add(limit) } else { usize::MAX };
        sink::Shape { late,enough,sort,
            top: (sort && limit != usize::MAX && !self.with_ties && !grouped && self.distinct.is_none()
                && self.windows.is_empty() && self.srfs.is_empty()).then(|| offset.saturating_add(limit)),
            first: self.first_groups(sort,offset,limit).filter(|_| self.quiet_list()) }
    }

    /// Of groups, too, only the first may matter in the end.
    fn first_groups(&self, sort: bool, offset: usize, limit: usize) -> Option<usize> {
        (sort && limit != usize::MAX && !self.with_ties && !self.sets.is_empty() && self.distinct.is_none()
            && self.windows.is_empty() && self.srfs.is_empty()).then(|| offset.saturating_add(limit))
    }

    fn quiet_list(&self) -> bool { self.targets.iter().all(|t| matches!(t.bound.kind,Kind::Agg(_)) || join::quiet(&t.bound)) }

    /// How it asks for the rows of a join: whether one at a time, whether
    /// several threads can take them, and whether they may come in another
    /// order: then in which part of the work.
    fn asks(&self, db: &Engine, shape: sink::Shape) -> (bool,bool,Option<f64>) {
        let stream = self.demand(shape).is_none() && !self.may_write(db);
        let loose = self.windows.is_empty() && self.srfs.is_empty() && self.group_srfs.is_empty() && !self.lifted;
        let free = if shape.enough != usize::MAX { None } else if self.any_order() { Some(join::FREE) } else { loose.then_some(join::LOOSE) };
        (stream,stream && parallel::divides(self,shape,db),free)
    }

    /// How to get the first rows of a sort without reading all of them.
    fn lead<'a>(&self, engine: &Execution<'a>, outer: &[Value], shape: sink::Shape) -> Result<Option<join::sooner::Lead<'a>>, SqlError> {
        let Some(need) = shape.top else { return Ok(None); };
        if self.set.is_some() || self.recursive.is_some() || self.inputs.is_empty() || !self.marks.is_empty() || !self.asks(engine.engine,shape).0 { return Ok(None); }
        join::sooner::lead(engine,&self.inputs,outer,self.filter.as_ref(),&self.sort,need)
    }

    /// The first rows of a sort, if an index tells soon which they are. None
    /// if it doesn't, or not soon enough: then nothing has happened.
    fn sooner(&self, engine: &Execution, outer: &[Value], shape: sink::Shape) -> Result<Option<sink::Sink<'_>>, SqlError> {
        let (Some(need),Some(lead)) = (shape.top,self.lead(engine,outer,shape)?) else { return Ok(None); };
        let mark = engine.engine.memory.mark();
        let mut sink = sink::Sink::new(self,shape,outer);
        let found = lead.parts(engine,&mut |tids,edge| {
            join::stream_part(engine,&self.inputs,outer,self.filter.as_ref(),self.columns_read(self.width),&lead,tids,&mut |row| sink.take(engine,outer,row))?;
            Ok(edge.map_or(false,|(edge,whole)| sink.settled(need,edge,whole)))
        })?;
        if found { return Ok(Some(sink)); }
        drop(sink);
        engine.engine.memory.release(mark);
        Ok(None)
    }

    /// The CTE whose rows it passes on, of which it may need only the first.
    fn demand(&self, shape: sink::Shape) -> Option<usize> {
        let early = !self.with_ties && self.sets.is_empty() && self.windows.is_empty() && !shape.sort && self.distinct.is_none();
        if early && self.filter.is_none() && self.srfs.is_empty() && self.inputs.len() == 1 { self.inputs.first().and_then(join::Input::simple_cte) } else { None }
    }

    fn produce(&self, engine: &Execution, outer: &[Value]) -> Result<Vec<Row>, SqlError> {
        engine.engine.stack.check()?;
        // A subquery sees NULL in the columns that the grouping set around it lacks.
        let masked: Row;
        let outer = if engine.missing.is_empty() { outer } else {
            masked = outer.iter().enumerate().map(|(n,v)| {
                let lacks = engine.missing.iter().any(|b| matches!(&b.kind,Kind::Column(i) | Kind::WireColumn(i,_) if *i == n));
                if lacks { Value::Null } else { v.clone() }
            }).collect();
            &masked
        };
        let mut nested;
        let engine = if self.ctes.is_empty() && engine.missing.is_empty() {
            engine
        } else {
            nested = engine.clone();
            nested.missing.clear();
            nested.present.clear();
            for (id, plan) in &self.ctes {
                let lifted = plan.lifted.then(|| Arc::new(engine.outer.clone()));
                nested.ctes.insert(*id, (plan, outer, Arc::new(Mutex::new(None)), lifted));
            }
            &nested
        };
        if let Some(rec) = &self.recursive {
            return rec.execute(self.set.as_ref().ok_or_else(scalar::bad)?,engine,outer,usize::MAX);
        }
        for input in &self.inputs { input.access(engine.engine)?; }
        let mut around = Vec::new();
        if self.limit.is_some() || self.offset.is_some() {
            around.resize(self.width,Value::Null);
            around.extend_from_slice(outer);
        }
        let offset = eval_limit(engine, &self.offset, &around, "OFFSET")?.unwrap_or(0);
        let limit = eval_limit(engine, &self.limit, &around, "LIMIT")?.unwrap_or(usize::MAX);
        if limit == 0 { return Ok(Vec::new()); }
        if !self.marks.is_empty() { return self.locking(engine,outer,offset,limit); }
        let grouped = !self.sets.is_empty();
        let mut contexts = Vec::new();
        for set in &self.sets {
            let mut context = engine.clone();
            context.missing = self.group.iter().enumerate().filter(|(_,key)| !set.iter().any(|&i| self.group.get(i) == Some(*key))).map(|(_,b)| b.clone()).collect();
            if !context.missing.is_empty() {
                context.present = set.iter().filter_map(|&i| self.group.get(i))
                    .filter(|b| !matches!(b.kind,Kind::Column(_) | Kind::WireColumn(..))).cloned().collect();
            }
            contexts.push(context);
        }
        let kept = match self.matching(engine,outer)? { Some(rows) => Some(rows), None => self.ends(engine,outer)?.map(Arc::new) };
        let base = if kept.is_some() { None } else { self.base(engine.engine)? };
        let mut path = match base { Some((t,only)) => self.path(engine,t,only,outer)?, None => access::Path::default() };
        let sort = !self.sort.is_empty() && !path.ordered;
        let shape = self.shape(sort,offset,limit);
        let first = self.first_groups(sort,offset,limit);
        let quiet = self.quiet_list();
        let sooner = if kept.is_none() { self.sooner(engine,outer,shape)? } else { None };
        let ready = sooner.is_some();
        let sink = RefCell::new(match sooner { Some(sink) => sink, None => sink::Sink::new(self,shape,outer) });
        let mut take = |row: &mut Row| sink.try_borrow_mut().map_err(|_| no_transaction())?.take(engine,outer,row);
        if ready {
            // They are there already.
        } else if let Some(rows) = kept {
            for row in rows.iter() { if !take(&mut row.clone())? { break; } }
        } else if let Some((table,_)) = base {
            let system = self.inputs.first().map_or(0,join::Input::system_columns);
            if table.oid < 16384 {
                // The places of rows count all of them.
                let sought = if system != 0 { system::Sought::default() }
                    else { system::Sought::of_terms(engine,table,&access::terms(self.filter.as_ref()),outer) };
                let mut rows = engine.engine.catalog_rows(table,&sought)?;
                if system != 0 { system_columns::computed(table,&mut rows); }
                for mut row in rows { if !take(&mut row)? { break; } }
            } else {
                let calls = self.may_write(engine.engine);
                let who=self.inputs.first().and_then(|i|i.principal()).ok_or_else(no_transaction)?;
                let policy=engine.engine.row_filter_as(table,"select",false,who)?;
                let calls = calls || policy.as_ref().map_or(false,|f| f.can_call());
                if policy.is_none() && path.parts.is_empty() { path.wanted = self.columns_read(table.columns.len()); }
                if shape.enough == usize::MAX && !calls { path.settle(engine,table)?; }
                // The filter alone is tested on rows that aren't decoded any further.
                let mut reads = vec![false; table.columns.len()];
                let traits = self.traits.0.as_ref().filter(|_| table.columns.len() == self.width);
                let queries = traits.map_or_else(|| self.filter.as_ref().map_or(false,|f| f.queries()),|t| t.queries);
                let known = queries && !calls && policy.is_none() && system == 0 && by_column::worth(engine,table)
                    && self.filter.as_ref().map_or(Ok(false),|f| correlated::settled(engine,f))?;
                let rows = if queries { engine.engine.tx()?.about(table.oid).unwrap_or(0) } else { 0 };
                let every = queries && !calls && shape.enough == usize::MAX && path.whole() && path.reads() == (None,None)
                    && rows >= correlated::LOOKUPS;
                let foretold = every && !known && policy.is_none() && system == 0 && table.columns.len() == self.width && by_column::worth(engine,table) && {
                    let mut own = reads.clone();
                    let told = self.filter.as_ref().map_or(Ok(false),|f| correlated::foretold(engine,f,outer,self.width,rows,&mut own))?;
                    if told { reads = own; }
                    told
                };
                let test = self.filter.as_ref().filter(|f| policy.is_none() && system == 0 && if foretold { true } else if known { mark_known(f,&mut reads) }
                    else if let Some(t) = traits { if let Some(own) = &t.tested { reads.clone_from(own); } t.tested.is_some() }
                    else { repeatable(f) && !f.can_call() && mark_columns(f,&mut reads) });
                if every && !foretold { correlated::expected(engine,self.filter.as_ref(),rows)?; }
                let scan = parallel::Scan { plan: self,shape,table,path: &path,outer,test,reads: &reads };
                if calls || policy.is_some() || system != 0 || !scan.shared(engine,&sink)? {
                    let ahead = policy.as_ref().map_or(Vec::new(),|f| f.ahead(engine.engine,&access::terms(self.filter.as_ref()),table.columns.len()));
                    scan.read(engine,calls,|part,tid,row| {
                        for t in &ahead { if !holds(engine,t,row,&[])? { return Ok(true); } }
                        if let Some(f)=&policy { if !f.passes(engine.engine,row)? { return Ok(true); } }
                        if system != 0 { system_columns::extend(&engine.engine.tx()?,part,system,tid,row)?; }
                        take(row)
                    })?;
                }
            }
        } else if let Some(f) = self.series() {
            if let Some(mut series) = f.series(engine,outer,&[])? {
                while let Some(v) = series.next(engine.engine)? { if !take(&mut vec![v])? { break; } }
            }
        } else {
            let demand = self.demand(shape);
            let (stream,share,free) = self.asks(engine.engine,shape);
            let source = match &self.set {
                Some(set) => set.execute(engine, outer)?,
                None if stream => {
                    let spread = |table: &Table,path: &access::Path,job: &join::Job| parallel::spread(engine,self,shape,outer,table,path,job,&sink);
                    let meet = |m: &join::Meeting| parallel::met(engine,self,shape,outer,m,&sink);
                    let share = share.then_some(join::Share { rows: &spread,columns: grouped.then_some(&meet) });
                    join::stream(engine,&self.inputs,outer,self.filter.as_ref(),self.columns_read(self.width),share,free,&mut take)?;
                    Vec::new()
                }
                None => match demand.and_then(|id| engine.ctes.get(&id)) {
                    Some((plan,base,_,None)) if plan.recursive.is_some() && limit != usize::MAX && engine.working.is_empty() => {
                        let rec = plan.recursive.as_ref().ok_or_else(scalar::bad)?;
                        rec.execute(plan.set.as_ref().ok_or_else(scalar::bad)?,engine,base,offset.saturating_add(limit))?
                    }
                    _ => join::scan(engine, &self.inputs, outer, self.filter.as_ref(), 0, self.columns_read(self.width))?,
                },
            };
            for mut row in source { if !take(&mut row)? { break; } }
        }
        let sink::Sink { groups,mut pending,mut output,sorted,arranged,.. } = sink.into_inner();
        // Their order is the one that people see who don't ask for another.
        let mut ordered = Vec::new();
        for (id,found) in groups.into_iter().enumerate() {
            let mut found = found.list;
            found.sort_by(|a,b| a.0.cmp(&b.0));
            for (_,g) in found { ordered.push((id,g)); }
        }
        let mut top = first.map(sorting::Top::new);
        for (id,g) in ordered {
            engine.engine.check_cancel()?;
            let context = contexts.get(id).ok_or_else(scalar::bad)?;
            let mut finished = Vec::new();
            for (spec,state) in self.aggregates.iter().zip(g.states) {
                finished.push(state.finish(engine,spec,&g.row)?);
            }
            if g.extras.is_empty() { finished.resize(finished.len().saturating_add(self.extra),Value::Null); }
            else { finished.extend(g.extras); }
            if let Some(h) = &self.having {
                if !holds(context,h,&g.row,&finished)? { continue; }
            }
            if let Some(top) = &mut top {
                // Nobody sees the groups that come after the last one asked for.
                if quiet && top.last().is_some() && top.misses(&self.sort_keys(context,&g.row,&finished)?,&self.sort) { continue; }
                self.emit(context,&g.row,&mut finished,&mut output,usize::MAX)?;
                if top.full(output.len()) {
                    let mut bytes = 0usize;
                    for (row,_) in top.cut(&mut output,&self.sort) { bytes = bytes.saturating_add(memory::row_bytes(&row)); }
                    engine.engine.memory.sub(bytes);
                }
            } else if self.windows.is_empty() {
                self.emit(context,&g.row,&mut finished,&mut output,usize::MAX)?;
            } else {
                engine.hold(memory::row_bytes(&g.row).saturating_add(memory::row_bytes(&finished)))?;
                pending.push(window::Input { row:g.row,finished,set:id,keys:Vec::new() });
            }
        }
        if !self.windows.is_empty() {
            if contexts.is_empty() { contexts.push(engine.clone()); }
            // Only the threads that read the rows have arranged them.
            let mut known = (arranged != 0 && arranged == pending.len()).then_some(sorted);
            for call in &self.windows { call.run(&contexts,&mut pending,known.take(),self.extra)?; }
        }
        for mut r in pending {
            self.emit(contexts.get(r.set).unwrap_or(engine),&r.row,&mut r.finished,&mut output,usize::MAX)?;
        }
        if sort {
            output = sorting::sort(output, &self.sort);
            engine.engine.check_cancel()?;
        }
        if let Some(indices) = &self.distinct {
            let mut seen = std::collections::HashSet::new();
            let mut kept = 0usize;
            output.retain(|(row, keys)| {
                let mut key = Vec::new();
                if indices.is_empty() {
                    for v in row { catalog::encode_key_part(v, &mut key); }
                } else {
                    for &i in indices {
                        if let Some(v) = keys.get(i) { catalog::encode_key_part(v, &mut key); }
                    }
                }
                let bytes = key.len().saturating_add(KEY);
                let new = seen.insert(key);
                if new { kept = kept.saturating_add(bytes); }
                new
            });
            engine.hold(kept)?;
        }
        // Peers are determined by the complete ORDER BY tuple, including NULLs.
        let mut count = limit;
        if self.with_ties {
            let end = offset.saturating_add(limit);
            if let Some((_,last)) = output.get(end.saturating_sub(1)) {
                for (_,next) in output.iter().skip(end) {
                    if compare_keys(last,next,&self.sort) != Ordering::Equal { break; }
                    count = count.saturating_add(1);
                }
            }
        }
        let rows = output.into_iter().skip(offset).take(count).map(|(values, _)| values);
        if shape.late {
            return rows.map(|row| {
                engine.engine.check_cancel()?;
                eval::each(engine,self.targets.iter().map(|t| &t.bound),&row,&[])
            }).collect();
        }
        Ok(rows.collect())
    }
}

impl Engine {
    pub(super) fn plan(&self, s: &Select, outer: Option<&Scope>, hidden: Option<&Scope>) -> Result<Plan, SqlError> {
        self.plan_branch(s, outer, hidden, true)
    }

    pub(super) fn plan_branch(&self, s: &Select, outer: Option<&Scope>, hidden: Option<&Scope>, resolve_unknown: bool) -> Result<Plan, SqlError> {
        self.plan_query(s,outer,hidden,resolve_unknown,None,None)
    }

    /// RETURNING checks each referenced column. An automatic view rewrite
    /// binds its mapping first and checks the actual read/write sets later.
    pub(super) fn target_plan(&self,s:&Select,table:&Table,mapping:bool) -> Result<Plan,SqlError> {
        self.plan_query(s,None,None,true,Some((table,mapping)),None)
    }

    /// MERGE's RETURNING reads a namespace the caller built (target and
    /// source in one row), so there is no FROM list to bind.
    pub(super) fn merge_returning(&self,s:&Select,namespace:Scope) -> Result<Plan,SqlError> {
        self.plan_query(s,None,None,true,None,Some(namespace))
    }

    /// A plan that is to be shown.
    pub(super) fn named_plan(&self, s: &Select) -> Result<Plan,SqlError> {
        self.reaching()?.naming = true;
        let plan = self.plan(s,None,None);
        self.reaching()?.naming = false;
        plan
    }

    fn reaching(&self) -> Result<std::cell::RefMut<'_, Reach>, SqlError> {
        self.reach.try_borrow_mut().map_err(|_| no_transaction())
    }

    /// Bind a subquery, and return the aggregates of outer queries in it.
    pub(crate) fn lifting(&self, bind: impl FnOnce() -> Result<Plan, SqlError>) -> Result<(Plan, Vec<bind::Lift>), SqlError> {
        let around = std::mem::take(&mut self.reaching()?.lifts);
        let plan = bind();
        let lifts = std::mem::replace(&mut self.reaching()?.lifts, around);
        Ok((plan?, lifts))
    }

    /// Note an aggregate of an outer query, and say which it is.
    pub(crate) fn lift(&self, lift: bind::Lift) -> Result<usize, SqlError> {
        let mut r = self.reaching()?;
        r.lifts.push(lift);
        Ok(r.lifts.len().saturating_sub(1))
    }

    /// Note a column by its slot's distance from the end of its row.
    pub(super) fn reached(&self, distance: usize) -> Result<(), SqlError> {
        let mut r = self.reaching()?;
        r.near = nearest(r.near, Some(distance));
        Ok(())
    }

    pub(super) fn reached_cte(&self, id: usize) -> Result<(), SqlError> {
        let mut r = self.reaching()?;
        if !r.fixed.contains(&id) { r.ctes.insert(id); }
        let times = r.named.entry(id).or_insert(0);
        *times = times.saturating_add(1);
        Ok(())
    }

    pub(super) fn reach_now(&self) -> Result<Option<usize>, SqlError> { Ok(self.reaching()?.near) }

    pub(super) fn unreach(&self, near: Option<usize>) -> Result<(), SqlError> {
        self.reaching()?.near = near;
        Ok(())
    }

    /// Count `more` queries as part of the one that's being bound.
    fn weigh(&self, more: usize) -> Result<(), SqlError> {
        let mut r = self.reaching()?;
        r.weight = r.weight.saturating_add(more);
        held::too_heavy(r.weight)
    }

    /// Bind a query with the rights of the role that it names, if any.
    fn plan_query(&self,s: &Select,outer: Option<&Scope>,hidden: Option<&Scope>,
        resolve_unknown: bool,target:Option<(&Table,bool)>,preset:Option<Scope>) -> Result<Plan,SqlError> {
        let Some(p) = &s.principal else { return self.plan_reaching(s,outer,hidden,resolve_unknown,target,preset); };
        let role = self.view_role.replace(Some(p.role));
        let cleared = self.cleared.replace(p.cleared);
        let plan = self.under_path(&p.path,|| self.plan_reaching(s,outer,hidden,resolve_unknown,target,preset));
        self.cleared.set(cleared);
        self.view_role.set(role);
        plan
    }

    /// Bind a query and find out whether it reads anything of those around it.
    fn plan_reaching(&self,s: &Select,outer: Option<&Scope>,hidden: Option<&Scope>,
        resolve_unknown: bool,target:Option<(&Table,bool)>,preset:Option<Scope>) -> Result<Plan,SqlError> {
        let (saved, before) = {
            let mut r = self.reaching()?;
            let lifts = std::mem::take(&mut r.lifts);
            let before = lifts.len();
            let named = std::mem::take(&mut r.named);
            let fixed = if outer.is_some() || hidden.is_some() { r.fixed.clone() } else { BTreeSet::new() };
            let naming = r.naming;
            (std::mem::replace(&mut *r, Reach { near: None, ctes: BTreeSet::new(), fixed, lifts, named, weight: 0, naming }), before)
        };
        let plan = self.plan_body(s,outer,hidden,resolve_unknown,target,preset);
        let mut r = self.reaching()?;
        let mut inner = std::mem::replace(&mut *r, saved);
        r.lifts = std::mem::take(&mut inner.lifts);
        r.named = std::mem::take(&mut inner.named);
        let mut plan = plan?;
        plan.lifted = r.lifts.len() > before;
        let near = inner.near.filter(|&n| n <= outer.map_or(0,|s| s.columns.len()));
        for c in &s.ctes { inner.ctes.remove(&c.name.position); }
        let weight = inner.weight.saturating_add(1);
        plan.fixed.1 = weight;
        r.weight = r.weight.saturating_add(weight);
        let id = self.subplans.get().wrapping_add(1);
        self.subplans.set(id);
        plan.id = Fixed(Some(id),1);
        if near.is_none() && inner.ctes.is_empty() && !plan.lifted {
            plan.fixed.0 = Some(id);
        }
        r.near = nearest(r.near, near);
        r.ctes.extend(inner.ctes);
        Ok(plan)
    }

    fn plan_body(&self,s: &Select,outer: Option<&Scope>,hidden: Option<&Scope>,
        resolve_unknown: bool,target:Option<(&Table,bool)>,preset:Option<Scope>) -> Result<Plan,SqlError> {
        let depth = hidden.map_or(0,|s| s.plan_depth).max(outer.map_or(0,|s| s.plan_depth));
        if depth >= MAX_PLANS {
            return Err(SqlError::new("54001","stack depth limit exceeded".to_string()));
        }
        self.stack.check()?;
        let mut env = hidden.cloned().unwrap_or_default();
        env.plan_depth = depth + 1;
        env.locks = s.locks.clone();
        if hidden.is_none() {
            if let Some(scope) = outer { env.ctes = scope.ctes.clone(); }
        }
        let mut ctes = Vec::new();
        let mut shadowed = Vec::new();
        let mut names = BTreeSet::new();
        for c in &s.ctes {
            let at = c.name.position;
            if !names.insert(c.name.name.clone()) {
                return Err(SqlError::at("42712", format!("WITH query name \"{}\" specified more than once", c.name.name), at));
            }
            let (plan,slots) = self.bind_cte(c,outer,&env)?;
            env.ctes.insert(c.name.name.clone(), (at, slots));
            {
                let mut r = self.reaching()?;
                if plan.fixed.0.is_some() { r.fixed.insert(at); } else { r.fixed.remove(&at); }
                // A query around this one, of another text, can have one at the same place.
                shadowed.push((at,r.named.remove(&at),c.materialized));
            }
            ctes.push((at, plan));
        }
        let returning = preset.is_some();
        let whole = !returning && target.is_none();
        let (mut namespace, mut inputs) = if let Some(scope)=preset {
            (scope,Vec::new())
        } else if let Some((table,mapping))=target {
            let [item, extra @ ..]=s.from.as_slice() else { return Err(no_transaction()); };
            let mut scope=Scope::table(table,&item.first)?;
            if mapping { for c in &mut scope.columns { c.origin=None; } }
            let (sources,mut inputs) = join::bind_from(self,&env,extra,None)?;
            scope.append(sources)?;
            inputs.insert(0,join::Input::target(table,self.relation_role(),item.first.system_columns));
            (scope,inputs)
        } else { join::bind_from(self, &env, &s.from, outer)? };
        let mut set = None;
        let mut targets = Vec::new();
        if let Some(compound) = &s.set {
            let (branches, columns) = self.plan_set(compound, outer, Some(&env))?;
            set = Some(Box::new(branches));
            targets = columns;
            for (i, t) in targets.iter().enumerate() {
                namespace.visible.push(i);
                namespace.columns.push(join::Slot { wire: t.seen(),
                    name: t.name.clone(), table: String::new(), ty: t.bound.ty, typmod: t.bound.typmod, origin: None, domain: t.domain,
                });
            }
        }
        let width = namespace.columns.len();
        namespace.enclose(outer, hidden);
        let scope = Some(&namespace);
        let mut binder = Binder::query(self, scope, if returning { "RETURNING" } else { "SELECT" });
        binder.aggregates_allowed = !returning;
        for (id,w) in &s.windows {
            if binder.named.iter().any(|(k,_)| k.name == id.name) {
                return Err(SqlError::at("42P20",format!("window \"{}\" is already defined",id.name),id.position));
            }
            let def = binder.resolve_window(w)?;
            binder.named.push((id.clone(),def));
        }
        for item in &s.items {
            match item {
                SelectItem::Wildcard { position } | SelectItem::TableWildcard { position, .. } => {
                    // `new.*`, where `new` is a record variable and no FROM item.
                    if let SelectItem::TableWildcard { table, .. } = item {
                        let (schema, name) = bind::qualifier(Some(self), table, "*", *position)?;
                        if schema.is_none() && scope.map_or(Ok(None), |s| s.entry(None, name, *position))?.is_none() {
                            let fields = self.local_star(name)?;
                            if !fields.is_empty() {
                                targets.extend(fields.into_iter().map(|(name, bound)| Target { bound, name, origin:None, domain:0, wire:None, collation: 100 }));
                                continue;
                            }
                        }
                    }
                    let scope = match if s.from.is_empty() && !returning { None } else { scope } {
                        Some(scope) => scope,
                        None => {
                            return Err(match item {
                                SelectItem::TableWildcard { table, .. } => SqlError::at(
                                    codes::UNDEFINED_TABLE,
                                    format!("missing FROM-clause entry for table \"{}\"",
                                        bind::qualifier(Some(self), table, "*", *position)?.1),
                                    *position,
                                ),
                                _ => SqlError::at(
                                    codes::SYNTAX_ERROR,
                                    String::from("SELECT * with no tables specified is not valid"),
                                    *position,
                                ),
                            })
                        }
                    };
                    let slots = match item {
                        SelectItem::TableWildcard { table, .. } => {
                            let (schema, name) = bind::qualifier(Some(self), table, "*", *position)?;
                            scope.entry(schema, name, *position)?.ok_or_else(|| scope.missing(name, *position))?
                        }
                        _ => scope.visible.clone(),
                    };
                    self.note_star(*position, scope, &slots);
                    for i in slots {
                        if let Some(column) = scope.columns.get(i) {
                            if column.name == join::UNSEEN { continue; }
                            let bound = binder.column_at(i, *position)?;
                            let wire = column.origin.and_then(|(id,n)| system::wire(id,n)).or_else(|| column_wire(&bound));
                            let collation = self.derived_collation(None,&bound,&collations::Read { columns: &namespace.columns, aggregates: &binder.aggregates, windows: &binder.windows });
                            targets.push(Target { bound, name: column.name.clone(), origin: column.origin,domain: column.domain,wire,collation });
                        }
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    if let ExprKind::Function { name,args,.. } = &expr.kind {
                        if name == "#field*" {
                            let row = binder.bind(args.first().ok_or_else(no_transaction)?)?;
                            let fields = binder.fields(&row)?;
                            self.note_spread(expr.position, fields.iter().map(|f| f.0.clone()).collect());
                            for (name, bound) in fields {
                                self.note_field(expr.position, &name, &row);
                                let wire = builtin::wire(&bound).or_else(|| column_wire(&bound));
                                targets.push(Target { bound, name, origin:None, domain:0, wire, collation: 100 });
                            }
                            continue;
                        }
                        if alias.is_none() && name.starts_with("#field") { self.note_label(expr.position); }
                    }
                    let bound = binder.bind(expr)?;
                    let bound = if resolve_unknown && bound.ty == Type::Unknown { binder.coerce_implicit(bound, Type::Text)? } else { bound };
                    let origin = match bound.kind {
                        Kind::Column(i) | Kind::WireColumn(i,_) if !matches!(expr.kind,ExprKind::Cast { .. }) => namespace.columns.get(i).and_then(|c| c.origin),
                        _ => None,
                    };
                    let domain = self.domain_of(&bound,expr,&namespace.columns);
                    let name = match (alias, &bound.kind) {
                        (Some(a), _) => a.clone(),
                        (None, Kind::Scalar(plan)) => plan.targets.first().map_or_else(|| column_name(expr), |t| t.name.clone()),
                        _ => column_name(expr),
                    };
                    let wire = match &bound.kind {
                        Kind::Scalar(plan) => plan.targets.first().and_then(|t| t.wire),
                        Kind::Case { whens,else_result: Some(other) } if whens.iter().all(|(_,v)| matches!(v.kind,Kind::Const(Value::Null))) => {
                            match other.kind {
                                Kind::Column(i) => namespace.columns.get(i).and_then(|c| c.origin).and_then(|(id,n)| system::wire(id,n)),
                                _ => None,
                            }
                        }
                        _ => origin.and_then(|(id,n)| system::wire(id,n)).or_else(|| builtin::wire(&bound))
                            .or_else(|| column_wire(&bound)),
                    };
                    let collation = self.derived_collation(Some(expr),&bound,&collations::Read { columns: &namespace.columns, aggregates: &binder.aggregates, windows: &binder.windows });
                    targets.push(Target { bound, name, origin,domain,wire,collation });
                }
            }
        }

        let filter = match &s.filter {
            Some(e) => {
                let mut where_binder = Binder::query(self, scope, "WHERE");
                let b = where_binder.bind(e)?;
                Some(where_binder.require_bool(b, "WHERE")?)
            }
            None => None,
        };

        binder.clause = "HAVING";
        let having = match &s.having {
            Some(e) => {
                let b = binder.bind(e)?;
                Some(binder.require_bool(b, "HAVING")?)
            }
            None => None,
        };
        binder.clause = "ORDER BY";
        let mut sort = Vec::new();
        for item in &s.order_by {
            let bound = resolve_key(&mut binder, &item.expr, &targets)?;
            if bound.ty.unordered() {
                let mut e = SqlError::at("42883",format!("could not identify an ordering operator for type {}",bound.ty.name()),item.expr.position);
                e.hint = Some("Use an explicit ordering operator or modify the query.".to_string());
                return Err(e);
            }
            if set.is_some() && bound.kind.column_slot().is_none() {
                return Err(SqlError::at(codes::FEATURE_NOT_SUPPORTED,
                    String::from("invalid UNION/INTERSECT/EXCEPT ORDER BY clause"), leftmost(&item.expr)));
            }
            sort.push(SortKey {
                bound,
                descending: item.descending,
                nulls_first: item.nulls_first.unwrap_or(item.descending),
            });
        }
        binder.clause = "GROUP BY";
        binder.aggregates_allowed = false;
        let mut group = Vec::new();
        for e in &s.group_by {
            let b = resolve_key(&mut binder, e, &targets)?;
            check_key(&b,&binder.srfs)?;
            crate::geometry::equality(b.ty,b.pos)?;
            group.push(b);
        }
        binder.aggregates_allowed = true;
        let distinct = bind_distinct(&mut binder, s, &targets, &mut sort)?;
        let unset;
        let around = if s.set.is_some() { unset = namespace.outside(); &unset } else { &namespace };
        let offset = match &s.offset {
            Some(e) => Some(bind_limit(self, around, e, "OFFSET")?),
            None => None,
        };
        let limit = match &s.limit {
            Some(e) => Some(bind_limit(self, around, e, "LIMIT")?),
            None => None,
        };
        let mut sets = Vec::new();
        let mut seen = BTreeSet::new();
        for raw in &s.sets {
            let mut set = Vec::new();
            for &i in raw {
                let key = group.get(i).ok_or_else(scalar::bad)?;
                let k = group.iter().position(|b| b == key).ok_or_else(scalar::bad)?;
                if !set.contains(&k) { set.push(k); }
            }
            set.sort();
            if !s.group_distinct || seen.insert(set.clone()) { sets.push(set); }
        }
        for arg in &binder.grouping {
            if !group.contains(arg) {
                return Err(SqlError::at("42803","arguments to GROUPING must be grouping expressions of the associated query level".to_string(),arg.pos));
            }
        }
        let aggregates = binder.aggregates;
        let windows = binder.windows;
        let mut slots = BTreeSet::new();
        let mut pending:Vec<_> = group.iter().collect();
        while let Some(b) = pending.pop() {
            if let Kind::Extra(i) = b.kind { slots.insert(i); }
            pending.extend(b.children());
        }
        let mut srfs = Vec::new();
        let mut group_srfs = Vec::new();
        for (i,f) in binder.srfs {
            if slots.contains(&i) { group_srfs.push((i,f)); }
            else { srfs.push((i,f)); }
        }
        let extra = binder.extra;
        if !s.locks.is_empty() {
            let first = s.locks.first().map_or("FOR UPDATE",join::strength);
            if cursors::is_values(s) { return Err(SqlError::new("0A000",format!("{} cannot be applied to VALUES",first))); }
            let reason = if set.is_some() { "UNION/INTERSECT/EXCEPT" } else if distinct.is_some() { "DISTINCT clause" }
                else if !s.group_by.is_empty() || !s.sets.is_empty() { "GROUP BY clause" } else if having.is_some() { "HAVING clause" }
                else if !aggregates.is_empty() { "aggregate functions" } else if !windows.is_empty() { "window functions" }
                else if !srfs.is_empty() { "set-returning functions in the target list" } else { "" };
            if !reason.is_empty() { return Err(SqlError::new("0A000",format!("{} is not allowed with {}",first,reason))); }
            for c in &s.locks {
                for id in &c.targets {
                    if !namespace.names.contains_key(&id.name) {
                        return Err(SqlError::at("42P01",format!("relation \"{}\" in {} clause not found in FROM clause",id.name,join::strength(c)),id.position));
                    }
                }
            }
        }
        if !aggregates.is_empty() || !sets.is_empty() || having.is_some() {
            if sets.is_empty() { sets.push(Vec::new()); }
            // A primary key says what a table's other columns are only where
            // every grouping set has it. Older versions let views through.
            let keys: Vec<&Bound> = group.iter().enumerate().filter(|(n,_)| sets.iter().all(|s| s.contains(n))).map(|(_,b)| b).collect();
            let identified;
            let namespace = if sets.len() < 2 || self.rebinding() { &namespace } else { identified = namespace.identified(&keys); &identified };
            for w in &windows {
                for b in w.expressions() { check_group(b,&group,namespace,width,None)?; }
            }
            for (_,f) in &srfs {
                for b in f.arguments() { check_group(b,&group,namespace,width,None)?; }
            }
            for a in &aggregates {
                if let Some(b) = &a.direct { check_group(b,&group,namespace,width,None)?; }
            }
            for t in &targets { check_group(&t.bound, &group, namespace, width, None)?; }
            for k in &sort { check_group(&k.bound, &group, namespace, width, None)?; }
            if let Some(h) = &having { check_group(h, &group, namespace, width, None)?; }
        }
        let (mut filter,mut having) = (filter,having);
        if let Some(b) = &mut filter { correlated::part(self,b,namespace.columns.len()); }
        if !group.is_empty() && s.sets.len() < 2 { quals::lower(&mut having,&mut filter); }
        let nowhere = || Vec::new();
        quals::arrange(self,&mut having,width,&nowhere,quals::Place::Having);
        quals::arrange(self,&mut filter,width,&|| join::starts(&inputs),quals::Place::Where);
        if let Some(b) = &mut filter { access::fold(self,b); }
        if let ([input],Some(f)) = (inputs.as_mut_slice(),filter.as_ref()) {
            if let Some(p) = input.projection() { if p.push_filter(f) { p.arrange(self); } }
        }
        let mut marks = Vec::new();
        if !s.locks.is_empty() {
            let mut held = BTreeSet::new();
            if let Some(f) = &filter { join::settled(f,&mut held); }
            let mut before = 0usize;
            for (input,item) in inputs.iter_mut().zip(&s.from) {
                let end = before.saturating_add(input.width);
                input.reduce(held.range(before..end).filter_map(|i| i.checked_sub(before)).collect());
                before = end;
                input.marks(self,item,&s.locks,false,&mut marks)?;
            }
            if marks.iter().all(|m| m.mode == 0) { marks.clear(); }
        }
        let names = if self.reaching()?.naming { join::shown::names(&namespace) } else { Vec::new() };
        let mut plan = Plan { names,pulled:false,marks,group_srfs,lifted:false,outer_slots:Vec::new(),with_ties:s.with_ties, inputs, ctes, recursive:None, inline:false, once:false, traits:Traits(None), fixed:Fixed(None,1), id:Fixed(None,1), set, width, targets, filter, group, sets, windows, srfs, extra, aggregates, having, sort, distinct, limit, offset, handed:Vec::new(), within:Vec::new() };
        let mut named = Vec::new();
        if !shadowed.is_empty() {
            let mut r = self.reaching()?;
            for (at,before,materialized) in shadowed {
                let uses = match before { Some(n) => r.named.insert(at,n), None => r.named.remove(&at) };
                named.push((at,uses.unwrap_or(0),materialized));
            }
        }
        // What an UPDATE or a MERGE assigns isn't part of this plan.
        if whole { plan.leave_out(self,&named); }
        Ok(plan)
    }

    pub(super) fn result_columns(&self, plan: &Plan) -> Vec<Column> {
        plan.handed.last().unwrap_or(plan).targets.iter().map(|t| {
            let (type_oid, type_size) = t.wire.unwrap_or_else(|| self.result_type(&t.bound));
            Column {
                name: t.name.clone(), type_oid, type_size,
                type_modifier: t.bound.typmod,
                table_oid: t.origin.map_or(0, |o| o.0),
                column_number: t.origin.map_or(0, |o| o.1),
            }
        }).collect()
    }

    /// Rows in text format, with names for the `reg*` types and vectors.
    pub(super) fn text_rows(&self, columns: &[Column], values: &[Row]) -> Vec<Vec<Option<String>>> {
        values.iter().map(|r| {
            let mut out = format_row(r,&self.settings);
            for ((col,v),formatted) in columns.iter().zip(r).zip(&mut out) {
                if matches!(col.type_oid,22|30) { *formatted = system::vector_text(v); }
                if let Value::Int8(n) = v {
                    if matches!(col.type_oid,24|2202|2203|2204|2205|2206|4089|4096|4191) {
                        *formatted = Some(self.reg_shown(col.type_oid,*n as u32));
                    }
                }
                // An array of `reg*` prints each element's name.
                if matches!(v,Value::Array(..)) && builtin_domains::of_wire(col.type_oid).map_or(false,|(id,_)| id != 26 && !builtin_domains::textual(id)) {
                    if let Ok(names) = self.builtin_names(col.type_oid,v) { *formatted = self.settings.format(&names); }
                }
            }
            out
        }).collect()
    }

    pub(super) fn select(&self, s: &Select) -> Result<QueryResult, SqlError> { self.select_as(s,self.params.is_some()) }

    /// The answer in text, with the values beside it if the client may want
    /// them in binary and their text is not enough for that.
    pub(super) fn select_as(&self, s: &Select, binary: bool) -> Result<QueryResult, SqlError> {
        // COPY reaches here outside of `run`.
        let _memory = memory::scope(&self.memory);
        let plan = self.plan(s, None, None)?;
        self.select_by(&plan,binary)
    }

    pub(super) fn select_by(&self, plan: &Plan, binary: bool) -> Result<QueryResult, SqlError> {
        let values = self.beside_rows(!plan.tableless(), || plan.execute(&Execution::new(self), &[]))?;
        self.answer_with(plan,values,binary)
    }

    /// The result of `plan` with these rows.
    pub(super) fn answer_with(&self, plan: &Plan, values: Vec<Row>, binary: bool) -> Result<QueryResult, SqlError> {
        let columns = self.result_columns(plan);
        let rows = self.text_rows(&columns, &values);
        self.memory.add(memory::text_bytes(&rows))?;
        let tag = format!("SELECT {}", rows.len());
        let typed_rows = if binary && columns.iter().any(|c| c.type_oid >= 16384 || c.type_oid == 2249 || Type::extended(c.type_oid).is_some() || builtin_domains::converted_parameter(c.type_oid) == Some(false) || builtin_domains::element_parameter(c.type_oid).is_some()) {
            values
        } else { Vec::new() };
        Ok(QueryResult { columns: Some(columns), rows, typed_rows, tag, notices: Vec::new() })
    }
}

/// Intermediate types are fixed pairwise. Unknown constants acquire the
/// selected type in the leaf, before execution, preserving error locations.
#[derive(Debug, Clone, PartialEq)]
struct SetPlan {
    op: sql::SetOp,
    all: bool,
    left: Plan,
    right: Plan,
    /// The further rows of a VALUES list.
    rows: Vec<Plan>,
    /// Whether it is a VALUES list, which is computed as a whole.
    values: bool,
    types: Vec<Type>,
}

impl Engine {
    fn plan_set(&self, s: &sql::Compound, outer: Option<&Scope>, hidden: Option<&Scope>)
        -> Result<(SetPlan, Vec<Target>), SqlError> {
        let mut left = self.plan_branch(&s.left,outer,hidden,false)?;
        let mut right = self.plan_branch(&s.right,outer,hidden,false)?;
        let mut rows = Vec::new();
        for row in s.rows.iter().flatten() {
            self.check_cancel()?;
            let planned = self.plan_branch(row,outer,hidden,false)?;
            self.memory.keep(std::mem::size_of::<Plan>().saturating_add(planned.targets.len().saturating_mul(2 * std::mem::size_of::<Target>())))?;
            rows.push(planned);
            // A list may be long; only the queries in it count.
            let mut r = self.reaching()?;
            r.weight = r.weight.saturating_sub(1);
        }
        let name = if s.rows.is_some() { "VALUES" } else { s.op.name() };
        let width = left.targets.len();
        for arm in std::iter::once(&right).chain(&rows) {
            if arm.targets.len() == width { continue; }
            let pos = arm.targets.first().map_or(0, |t| t.bound.pos);
            return Err(SqlError::at(codes::SYNTAX_ERROR, if s.rows.is_some() { "VALUES lists must all be the same length".to_string() }
                else { format!("each {} query must have the same number of columns", name) }, pos));
        }
        let mut types = Vec::new();
        let mut targets = Vec::new();
        let mut binder = Binder::query(self, None, "set operation");
        for i in 0..width {
            let mut column: Vec<&mut Target> = [&mut left, &mut right].into_iter().chain(&mut rows)
                .filter_map(|arm| arm.targets.get_mut(i)).collect();
            let bounds: Vec<Bound> = column.iter().map(|t| t.bound.clone()).collect();
            let wire = arms_wire(&column,name)?;
            // The arms' collation, unless they name two that differ.
            let collation = column.iter().map(|t| t.collation).reduce(collations::merged).unwrap_or(0);
            let ty = bind::common_type(&bounds, name)?;
            let domain = column.iter().map(|t| t.domain).reduce(|a,b| if a == b { a } else { 0 }).unwrap_or(0);
            let (mut typmod, mut pos, mut called) = (-1, 0, String::new());
            for (n,t) in column.iter_mut().enumerate() {
                if n == 0 {
                    typmod = t.bound.typmod;
                    pos = t.bound.pos;
                    called = t.name.clone();
                }
                if t.bound.typmod != typmod || bounds.first().map_or(true, |b| b.ty != t.bound.ty) { typmod = -1; }
                if let Some((id,array)) = wire.filter(|_| t.wire != wire).and_then(|w| builtin_domains::of_wire(w.0)) {
                    if let Some(b) = binder.builtin_coerce(t.bound.clone(),id,array,false)? { t.bound = b; }
                }
                if t.bound.ty == Type::Unknown { t.bound = binder.coerce_implicit(t.bound.clone(), ty)?; }
            }
            if !(s.all && s.op == sql::SetOp::Union) { crate::geometry::equality(ty,pos)?; }
            types.push(ty);
            let bound = Bound { kind: Kind::Column(i), ty, typmod, pos };
            targets.push(Target { bound, name: called, origin: None,domain,wire,collation });
        }
        Ok((SetPlan { op: s.op, all: s.all, left, right, rows, values: s.rows.is_some(), types }, targets))
    }
}

fn row_key(row: &[Value]) -> Vec<u8> {
    let mut key = Vec::new();
    for value in row { catalog::encode_key_part(value, &mut key); }
    key
}

/// Which arm of a set operation `plan` is: where it starts, and how many set
/// operations nest in it. It is the same however often the query is planned.
fn arm_key(plan: &Plan) -> (usize,usize) {
    fn height(plan: &Plan) -> usize {
        plan.set.as_ref().map_or(0,|s| [&s.left,&s.right].into_iter().chain(&s.rows).map(height).max().unwrap_or(0).saturating_add(1))
    }
    (plan.targets.first().map_or(0,|t| t.bound.pos), height(plan))
}

impl SetPlan {
    /// The operation, with the plan of every arm below it.
    fn explain(&self, engine: &Engine, lines: &mut Vec<String>, mut depth: usize) -> Result<(), SqlError> {
        let all = if self.all { " All" } else { "" };
        let above = match self.op {
            sql::SetOp::Union => (!self.all).then(|| "HashAggregate".to_string()),
            sql::SetOp::Intersect => Some(format!("HashSetOp Intersect{}",all)),
            sql::SetOp::Except => Some(format!("HashSetOp Except{}",all)),
        };
        if let Some(label) = above { explain::node(lines, depth, &label); depth = depth.saturating_add(6); }
        explain::node(lines, depth, "Append");
        let depth = depth.saturating_add(6);
        for arm in [&self.left,&self.right].into_iter().chain(&self.rows) { self.member(arm, engine, lines, depth)?; }
        Ok(())
    }

    /// One arm. A union within a union adds its arms to the same list.
    fn member(&self, arm: &Plan, engine: &Engine, lines: &mut Vec<String>, depth: usize) -> Result<(), SqlError> {
        if let Some(set) = &arm.set {
            if self.op == sql::SetOp::Union && set.op == sql::SetOp::Union && (set.all || !self.all)
                && arm.sort.is_empty() && arm.limit.is_none() && arm.offset.is_none() {
                for inner in [&set.left,&set.right].into_iter().chain(&set.rows) { self.member(inner, engine, lines, depth)?; }
                return Ok(());
            }
        }
        let at = lines.len();
        arm.explain(engine, lines, false)?;
        let mut own: Vec<String> = lines.drain(at..).collect();
        if let Ok(tallies) = engine.tallies.try_borrow() {
            if let (Some(counts),Some(top)) = (tallies.as_ref(),own.first_mut()) {
                let rows = counts.get(&arm_key(arm)).copied().unwrap_or(0);
                top.push_str(&format!(" (actual rows={} loops=1)",rows));
            }
        }
        // The arm's lines were drawn as a plan of their own.
        for (n,line) in own.into_iter().enumerate() {
            let lead = if n == 0 { "->  " } else { "    " };
            lines.push(format!("{}{}{}"," ".repeat(depth.saturating_sub(4)),lead,line));
        }
        Ok(())
    }

    fn rows(&self, engine: &Execution, plan: &Plan, outer: &[Value]) -> Result<Vec<Row>, SqlError> {
        let mut rows = plan.execute(engine, outer)?;
        if let Ok(mut tallies) = engine.engine.tallies.try_borrow_mut() {
            if let Some(counts) = tallies.as_mut() {
                let n = counts.entry(arm_key(plan)).or_insert(0);
                *n = n.saturating_add(rows.len());
            }
        }
        for row in &mut rows {
            for ((v, target), &ty) in row.iter_mut().zip(plan.targets.iter()).zip(self.types.iter()) {
                if target.bound.ty != ty { *v = types::cast_in(v, target.bound.ty, ty, engine.engine.clock()?)?; }
            }
        }
        Ok(rows)
    }

    /// Count right-side occurrences. ALL consumes one occurrence per match,
    /// while DISTINCT visits each left key once, including NULL.
    fn execute(&self, engine: &Execution, outer: &[Value]) -> Result<Vec<Row>, SqlError> {
        let mut left = self.rows(engine, &self.left, outer)?;
        let right = self.rows(engine, &self.right, outer)?;
        let mut seen = BTreeSet::new();
        if self.op == sql::SetOp::Union {
            left.extend(right);
            for row in &self.rows { left.extend(self.rows(engine, row, outer)?); }
            if !self.all {
                let mut kept = Vec::new();
                for row in left {
                    let key = row_key(&row);
                    let bytes = key.len().saturating_add(KEY);
                    if seen.insert(key) { engine.hold(bytes)?; kept.push(row); }
                }
                return Ok(kept);
            }
            return Ok(left);
        }
        let mut counts = BTreeMap::new();
        for row in right {
            let key = row_key(&row);
            engine.hold(key.len().saturating_add(KEY))?;
            let n = counts.entry(key).or_insert(0usize);
            *n = n.saturating_add(1);
        }
        let mut kept = 0usize;
        left.retain(|row| {
            let key = row_key(row);
            kept = kept.saturating_add(key.len()).saturating_add(KEY);
            if !self.all && !seen.insert(key.clone()) { return false; }
            let found = match counts.get_mut(&key) {
                Some(n) if *n > 0 => { *n -= 1; true }
                _ => false,
            };
            found == (self.op == sql::SetOp::Intersect)
        });
        if !self.all { engine.hold(kept)?; }
        Ok(left)
    }
}

/// A recursive reference reads just the previous iteration's working
/// table. SEARCH/CYCLE need the ancestry of a particular parent row.
#[derive(Clone,Debug,PartialEq)]
struct Recursive {
    id: usize,
    search: Option<(bool,Vec<usize>)>,
    cycle: Option<(Vec<usize>,Bound,Bound)>,
}

#[derive(Clone,Default)]
struct Ancestry {
    search: Row,
    path: Row,
    visited: Vec<Vec<u8>>,
}

/// SEARCH BREADTH compares depth first. Depth-first paths compare the
/// records lexicographically, so a parent precedes all its descendants.
fn record(row: &[Value],keys: &[usize],depth: Option<usize>) -> Value {
    let mut fields = Vec::new();
    if let Some(n) = depth { fields.push(Value::Int8(n as i64)); }
    for i in keys { fields.push(row.get(*i).cloned().unwrap_or(Value::Null)); }
    Value::SearchRecord(fields)
}

fn recursion_limit() -> SqlError {
    SqlError::new("53200","recursive query exceeded working memory limit".to_string())
}

impl Recursive {
    fn execute(&self,set: &SetPlan,engine: &Execution,outer: &[Value],limit: usize) -> Result<Vec<Row>,SqlError> {
        let mut db = engine.clone();
        let mut seen = BTreeSet::new();
        let mut results = Vec::new();
        db.work_budget = Some(Arc::new(Mutex::new(128usize * 1024 * 1024)));
        let mut depth = 0usize;
        let track = self.search.is_some() || self.cycle.is_some();
        db.working.insert(self.id,Arc::new(Vec::new()));
        let mark = engine.engine.memory.mark();
        let seed = set.rows(&db,&set.left,outer)?;
        engine.engine.memory.release(mark);
        let mut batches = vec![(Ancestry::default(),seed)];
        while !batches.is_empty() {
            db.engine.check_cancel()?;
            let mut work = Vec::new();
            let mut next = Vec::new();
            for (parent,rows) in batches {
                for mut row in rows {
                    db.engine.check_cancel()?;
                    if !set.all {
                        let key = row_key(&row);
                        let bytes = key.len().saturating_add(KEY);
                        if !seen.insert(key) { continue; }
                        db.hold(bytes)?;
                    }
                    let mut trail = parent.clone();
                    let mut cycle = false;
                    let width = row.len();
                    if let Some((breadth,keys)) = &self.search {
                        if *breadth { row.push(record(&row,keys,Some(depth))); }
                        else {
                            trail.search.push(record(&row,keys,None));
                            row.push(types::arrays::vector(Type::Unknown,trail.search.clone())?);
                        }
                    }
                    if let Some((keys,yes,no)) = &self.cycle {
                        let mut key = Vec::new();
                        for i in keys { catalog::encode_key_part(row.get(*i).ok_or_else(scalar::bad)?,&mut key); }
                        cycle = trail.visited.contains(&key);
                        trail.visited.push(key);
                        trail.path.push(record(&row,keys,None));
                        row.push(eval(engine,if cycle { yes } else { no },outer,&[])?);
                        row.push(types::arrays::vector(Type::Unknown,trail.path.clone())?);
                    }
                    db.charge(&row)?;
                    if !cycle {
                        let base = row.get(..width).ok_or_else(scalar::bad)?.to_vec();
                        if track { next.push((trail,vec![base])); }
                        else { work.push(base); }
                    }
                    results.push(row);
                    if results.len() >= limit { return Ok(results); }
                }
            }
            if !work.is_empty() { next.push((Ancestry::default(),work)); }
            batches = Vec::new();
            for (trail,rows) in next {
                db.working.insert(self.id,Arc::new(rows));
                let mark = db.engine.memory.mark();
                let children = set.rows(&db,&set.right,outer)?;
                db.engine.memory.release(mark);
                if !children.is_empty() { batches.push((trail,children)); }
            }
            depth = depth.saturating_add(1);
        }
        Ok(results)
    }
}

/// The values of `parts` as one key; `None` if one is NULL.
fn tuple_key<'a>(engine: &Execution, parts: impl Iterator<Item = &'a Bound>, input: &[Value]) -> Result<Option<Vec<u8>>, SqlError> {
    let mut key = Vec::new();
    for b in parts {
        let v = eval(engine, b, input, &[])?;
        if v.is_null() { return Ok(None); }
        catalog::encode_key_part(&v, &mut key);
    }
    Ok(Some(key))
}

/// Whether nothing happens when it's evaluated, except that it can fail.
fn tidy(b: &Bound) -> bool { repeatable(b) && !b.can_call() }

pub(crate) fn repeatable(b: &Bound) -> bool {
    steady(b) && b.children().iter().all(|c| repeatable(c))
}

/// Whether this node, its parts aside, gives one value whenever it's evaluated.
pub(crate) fn steady(b: &Bound) -> bool {
    match &b.kind {
        Kind::User(..) | Kind::Func(bind::Func::Replication(_),_) | Kind::Scalar(_) | Kind::ArrayQuery(_) |
        Kind::Quantified { .. } | Kind::Exists(_) | Kind::Rows { plan: Some(_), .. } => false,
        Kind::Call(name,_) if crate::signals::volatile(name) || crate::file_functions::outside(name) || crate::extensions::volatile(name)
            || crate::search::volatile(name) => false,
        Kind::Call(name,_) if matches!(name.as_str(),"pg_sleep"|"clock_timestamp"|"random"|"random_normal"|"setseed"|"#extgen_random_uuid"|"set_config"|"nextval"|"setval"|"currval"|"lastval"|"txid_current"|"pg_current_xact_id"|"txid_current_if_assigned"|"pg_current_xact_id_if_assigned"|"pg_stat_reset"|"pg_stat_reset_single_table_counters"|"pg_stat_reset_shared"|"pg_stat_force_next_flush"|"pg_stat_statements_reset") => false,
        _ => true,
    }
}

fn slots(c: &sql::Cte, plan: &Plan) -> Result<Vec<join::Slot>,SqlError> {
    if c.columns.len() > plan.targets.len() {
        return Err(SqlError::at(codes::INVALID_COLUMN_REFERENCE, format!(
            "WITH query \"{}\" has {} columns available but {} columns specified",
            c.name.name, plan.targets.len(), c.columns.len()), c.name.position));
    }
    let mut slots = Vec::new();
    for (i,t) in plan.targets.iter().enumerate() {
        slots.push(join::Slot { wire: t.seen(),
            name: c.columns.get(i).map_or_else(|| t.name.clone(), |a| a.name.clone()),
            table: c.name.name.clone(), ty:t.bound.ty, typmod:t.bound.typmod,origin:t.origin,domain:t.domain,
        });
    }
    Ok(slots)
}

fn recursive_keys(names: &[sql::Ident],slots: &[join::Slot]) -> Result<Vec<usize>,SqlError> {
    let mut keys = Vec::new();
    for id in names {
        let k = slots.iter().position(|s| s.name == id.name).ok_or_else(||
            SqlError::at("42703",format!("column \"{}\" does not exist",id.name),id.position))?;
        keys.push(k);
    }
    Ok(keys)
}

impl Engine {
    fn bind_cte(&self,c: &sql::Cte,outer: Option<&Scope>,env: &Scope) -> Result<(Plan,Vec<join::Slot>),SqlError> {
        let mut local = env.clone();
        let mut recursive = false;
        if c.recursive {
            let references = |s:&Select| {
                let mut refs = Vec::new();
                for f in &s.from {
                    for r in f.tables() {
                        if r.function.is_none() && r.name.schema.is_none() && r.name.name==c.name.name {
                            refs.push(r.name.position);
                        }
                    }
                }
                refs
            };
            let shape = || SqlError::at("42P19",format!(
                "recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term",c.name.name),c.name.position);
            if let Some(set) = &c.query.set {
                let left = references(&set.left);
                let right = references(&set.right);
                if (!left.is_empty() || !right.is_empty()) && set.op!=sql::SetOp::Union { return Err(shape()); }
                if let Some(&at) = left.first() {
                    return Err(SqlError::at("42P19",format!("recursive reference to query \"{}\" must not appear within its non-recursive term",c.name.name),at));
                }
                if let Some(&at) = right.get(1) {
                    return Err(SqlError::at("42P19",format!("recursive reference to query \"{}\" must not appear more than once",c.name.name),at));
                }
                if !right.is_empty() {
                    for (label,e) in [("ORDER BY",c.query.order_by.first().map(|k|&k.expr)),("OFFSET",c.query.offset.as_ref()),("LIMIT",c.query.limit.as_ref())] {
                        if let Some(expr) = e {
                            return Err(SqlError::at("0A000",format!("{} in a recursive query is not implemented",label),expr.position));
                        }
                    }
                    let seed = self.plan(&set.left,outer,Some(env))?;
                    local.ctes.insert(c.name.name.clone(),(c.name.position,slots(c,&seed)?));
                    recursive = true;
                }
            } else if !references(&c.query).is_empty() { return Err(shape()); }
        }
        let around = if recursive {
            let mut r = self.reaching()?;
            Some((r.near.take(),std::mem::take(&mut r.ctes)))
        } else { None };
        let mut plan = self.plan(&c.query,outer,Some(&local))?;
        if let Some((near,ctes)) = around {
            self.weigh(0)?;
            // That it reads itself doesn't make it depend on what is around it.
            let mut r = self.reaching()?;
            r.ctes.remove(&c.name.position);
            if r.near.is_none() && r.ctes.is_empty() && !plan.lifted { plan.fixed.0 = plan.id.0; }
            r.near = nearest(r.near,near);
            r.ctes.extend(ctes);
        }
        // Pure projections over a base source can be evaluated at each
        // use. Volatile calls and recursive worktables must remain shared.
        plan.inline = c.materialized == Some(false) && !recursive &&
            plan.targets.iter().all(|t| repeatable(&t.bound)) &&
            plan.filter.as_ref().map_or(true,repeatable) && plan.ctes.is_empty() &&
            plan.aggregates.is_empty() && plan.windows.is_empty() && plan.srfs.is_empty() &&
            plan.set.is_none() && plan.sort.is_empty() && plan.inputs.iter().all(join::Input::plain);
        let mut cols = slots(c,&plan)?;
        if recursive {
            let set = plan.set.as_ref().ok_or_else(scalar::bad)?;
            if let Some(a) = set.right.aggregates.first() {
                return Err(SqlError::at("42P19","aggregate functions are not allowed in a recursive query's recursive term".to_string(),
                    set.right.targets.iter().find(|t|matches!(t.bound.kind,Kind::Agg(_))).map_or_else(||
                        a.arg.as_ref().map_or(c.name.position,|b|b.pos),|t|t.bound.pos)));
            }
            for (i,(seed,ty)) in set.left.targets.iter().zip(&set.types).enumerate() {
                if seed.bound.ty!=*ty && seed.bound.ty!=Type::Unknown {
                    let mut e = SqlError::at("42804",format!(
                        "recursive query \"{}\" column {} has type {} in non-recursive term but type {} overall",
                        c.name.name,i.saturating_add(1),seed.bound.ty.name(),ty.name()),seed.bound.pos);
                    e.hint = Some("Cast the output of the non-recursive term to the correct type.".to_string());
                    return Err(e);
                }
            }
            let mut rec = Recursive { id:c.name.position, search:None,cycle:None };
            let generated = |id: &sql::Ident,ty,wire| join::Slot { wire,
                name:id.name.clone(), table:c.name.name.clone(), ty, typmod:-1, origin:None, domain:0,
            };
            if let Some(s) = &c.search {
                rec.search = Some((s.breadth,recursive_keys(&s.keys,&cols)?));
                cols.push(generated(&s.column,Type::Text,Some(if s.breadth { 2249 } else { 2287 })));
            }
            if let Some(cycle) = &c.cycle {
                let (yes,no) = if let Some((y,n)) = &cycle.values {
                    let mut b = Binder::query(self,outer,"CYCLE");
                    let a = b.bind(y)?;
                    let d = b.bind(n)?;
                    let t = bind::common_type(&[a.clone(),d.clone()],"CYCLE")?;
                    (b.coerce_implicit(a,t)?,b.coerce_implicit(d,t)?)
                } else {
                    let mark = |v| Bound::new(Kind::Const(Value::Bool(v)),Type::Bool,cycle.mark.position);
                    (mark(true),mark(false))
                };
                cols.push(generated(&cycle.mark,yes.ty,None));
                rec.cycle = Some((recursive_keys(&cycle.keys,&cols)?,yes,no));
                cols.push(generated(&cycle.path,Type::Text,Some(2287)));
            }
            plan.recursive = Some(rec);
        }
        Ok((plan,cols))
    }
}

/// The wire type of a column of a set operation: the one that all its arms
/// have, or the `oid`, `name` or like type that they share.
fn arms_wire(arms: &[&mut Target],context: &str) -> Result<Option<(u32,i16)>,SqlError> {
    let Some(wire) = arms.iter().find_map(|t| t.wire) else { return Ok(None); };
    if arms.iter().all(|t| t.wire == Some(wire)) { return Ok(Some(wire)); }
    let members: Vec<_> = arms.iter().map(|t| (builtin_domains::member(t.wire.map(|w| w.0),t.bound.ty),t.bound.pos)).collect();
    Ok(builtin_domains::select(&members,context)?.map(|(id,array)| {
        let oid = builtin_domains::wire_oid(id,array);
        (oid,builtin_domains::size(oid))
    }))
}

/// The wire type of a column that is an `oid`, `name` or the like, which the
/// arms of a set operation must agree on to keep.
fn column_wire(b: &Bound) -> Option<(u32,i16)> {
    b.wire().filter(|&oid| builtin_domains::is_wire(oid)).map(|oid| (oid,builtin_domains::size(oid)))
}
