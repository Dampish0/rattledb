//! FROM namespaces and joins, by lookup of equal values or else as nested loops. Physical slots for qualified names
//! survive USING. A separate list describes unqualified references and star order.

use super::*;
use sql::{JoinCondition, JoinKind, TableRef};
use system::Sought;
use query::parallel::{self, Turn};
use lookup::{equal, Gate, Held, Met, Pairing, Rows};
pub(crate) use lookup::Lookup;
pub(super) use beside::beside;

mod beside;
mod implied;
mod lookup;
pub(super) mod order;
pub(super) mod samples;
pub(super) mod sooner;
pub(super) mod shown;
pub(super) mod target;

/// The name of a column that a stored definition doesn't know. Only the
/// whole row of its table has it.
pub(crate) const UNSEEN: &str = "\0new";

#[derive(Clone)]
pub(crate) struct Slot {
    /// Some computed columns have a PostgreSQL wire type distinct
    /// from their text representation in the executor.
    pub wire: Option<u32>,
    pub name: String,
    pub table: String,
    pub ty: Type,
    pub typmod: i32,
    pub origin: Option<(u32, i16)>,
    /// The user's domain that the column has or is an array of, or 0.
    pub domain: u32,
}

/// What a FROM item's name denotes where it is used as a value.
#[derive(Clone, Copy)]
pub(crate) enum RowKind {
    /// A table or view row, of the relation's row type.
    Table(u32),
    /// A subquery, CTE, join alias or function row: `record`.
    Record,
    /// A function with one scalar column: that column.
    Scalar,
}

/// A FROM item as a whole-row value.
#[derive(Clone, Copy)]
pub(crate) struct Whole {
    pub kind: RowKind,
    /// The hidden slot that is true where the item is not the padded side of
    /// an outer join; `None` where it is never padded.
    pub present: Option<usize>,
}

#[derive(Clone, Default)]
pub(crate) struct Scope {
    /// Each named FROM item as a value.
    rows: BTreeMap<String, Whole>,
    pub plan_depth: usize,
    pub columns: Vec<Slot>,
    pub visible: Vec<usize>,
    pub(super) names: BTreeMap<String, Vec<usize>>,
    /// FROM entries out of reach here, by reference or real name: the
    /// entry's reference name, and whether LATERAL would make it visible.
    hidden: BTreeMap<String, (String, bool)>,
    pub outer: Option<Box<Scope>>,
    pub ctes: BTreeMap<String, (usize, Vec<Slot>)>,
    /// Each base table's slot range and primary key slots, by position, so
    /// same-named tables of two schemas keep their own keys.
    primary: Vec<(usize, usize, Vec<usize>)>,
    /// Unaliased relations by reference name: schema and relation OID, which
    /// `schema.table.column` matches as PostgreSQL's refnameNamespaceItem does.
    relations: BTreeMap<String, (u32, u32)>,
    /// Further unaliased relations with a taken reference name but another
    /// OID (`FROM public.t, s.t`), reachable only through their schema.
    twins: Vec<(String, u32, Vec<usize>)>,
    /// Reference names that more than one unaliased relation uses.
    ambiguous: BTreeSet<String>,
    /// Real name to alias of aliased FROM items, for PostgreSQL's hint.
    aliased: BTreeMap<String, String>,
    /// The row locks of the query whose FROM clause is being bound.
    pub locks: Vec<sql::RowLock>,
    /// The clause that may read outer columns, but not those whose distance
    /// from the end of `columns` is in this range. Queries inside keep it.
    barred: Option<(&'static str, usize, usize)>,
}

impl Scope {
    /// Place outer slots after this query's own slots. Lookup walks out only
    /// after failing locally, so an inner alias shadows the whole outer table.
    pub fn enclose(&mut self, outer: Option<&Scope>, hidden: Option<&Scope>) {
        if let Some(h) = hidden {
            for (key, entry) in &h.hidden { self.hidden.insert(key.clone(), entry.clone()); }
            for (real, alias) in &h.aliased { self.hidden.insert(real.clone(), (alias.clone(), true)); }
            for name in h.names.keys() { self.hidden.insert(name.clone(), (name.clone(), true)); }
        }
        if let Some(s) = outer {
            self.columns.extend(s.columns.iter().cloned());
            self.outer = Some(Box::new(s.clone()));
            self.barred = s.barred;
        }
    }

    /// How many of the columns are this query's own.
    fn own(&self) -> usize { self.columns.len().saturating_sub(self.outer.as_ref().map_or(0, |o| o.columns.len())) }

    /// Where the columns of the table that a statement changes start, and those
    /// of its other relations, if it has any.
    pub fn halves(&self, target: usize) -> Vec<usize> { if self.names.len() < 2 { vec![0] } else { vec![0,target] } }

    /// The scope of a clause that is evaluated once for all rows, as LIMIT is.
    pub fn barring(&self, clause: &'static str) -> Scope {
        let n = self.columns.len();
        Scope { barred: Some((clause, n.saturating_sub(self.own()), n)), ..self.clone() }
    }

    /// 42P10 if the column is one that the clause may not read.
    pub fn allowed(&self, slot: usize, at: usize) -> Result<(), SqlError> {
        let distance = self.columns.len().saturating_sub(slot);
        match self.barred {
            Some((clause, above, last)) if distance > above && distance <= last => Err(SqlError::at(codes::INVALID_COLUMN_REFERENCE,
                format!("argument of {} must not contain variables", clause), at)),
            _ => Ok(()),
        }
    }

    /// The scope of a set operation's LIMIT, which sees no result column.
    pub fn outside(&self) -> Scope { self.without(0..self.own()) }

    pub fn table(t: &Table, r: &TableRef) -> Result<Scope, SqlError> {
        let mut scope = Scope::default();
        let name = r.alias.as_ref().unwrap_or(&t.name).clone();
        let mut columns = Vec::new();
        for (i, c) in t.columns.iter().enumerate() {
            let seen = if r.known.is_empty() { c.name.clone() } else { r.known.get(i).map_or_else(|| UNSEEN.to_string(), |n| n.clone()) };
            let wire = crate::builtin_domains::column_wire(c.domain,c.ty);
            columns.push(Slot { wire,
                name: seen, table: name.clone(), ty: c.ty, typmod: c.typmod(),
                origin: Some((t.oid, column_number(i))), domain: crate::builtin_domains::user(c.domain),
            });
        }
        let system: Vec<Slot> = if system_columns::carried(t,r.system_columns) {
            system_columns::slots(t.oid,&name)
        } else { Vec::new() };
        scope.primary.push((0, t.columns.len().saturating_add(system.len()), t.primary_key.clone()));
        if r.alias.is_none() { scope.relations.insert(name.clone(), (t.schema, t.oid)); }
        scope.add(name.clone(), r, columns)?;
        if !r.known.is_empty() {
            let columns = &scope.columns;
            scope.visible.retain(|&i| columns.get(i).map_or(false, |c| c.name != UNSEEN));
        }
        // After `add`, so that neither `*` nor the FROM entry lists them.
        scope.columns.extend(system);
        scope.set_kind(&name, RowKind::Table(system::relations::row_type(t.oid)));
        Ok(scope)
    }

    fn set_kind(&mut self, name: &str, kind: RowKind) {
        if let Some(whole) = self.rows.get_mut(name) { whole.kind = kind; }
    }

    pub(super) fn add(&mut self, name: String, r: &TableRef, mut columns: Vec<Slot>) -> Result<(), SqlError> {
        if r.columns.len() > columns.len() {
            return Err(SqlError::new(codes::INVALID_COLUMN_REFERENCE, format!(
                "table \"{}\" has {} columns available but {} columns specified", name, columns.len(), r.columns.len())));
        }
        for (c, a) in columns.iter_mut().zip(r.columns.iter()) { c.name = a.name.clone(); }
        if name != r.name.name {
            self.hidden.insert(r.name.name.clone(), (name.clone(), false));
            if !name.is_empty() { self.aliased.insert(r.name.name.clone(), name.clone()); }
        }
        self.visible = (0..columns.len()).collect();
        if !name.is_empty() {
            self.rows.insert(name.clone(), Whole { kind: RowKind::Record, present: None });
            self.names.insert(name, self.visible.clone());
        }
        self.columns = columns;
        Ok(())
    }

    /// The same row layout with the slots in `gone` out of reach by name,
    /// as MERGE's `WHEN NOT MATCHED` clauses hide one side of its join.
    pub(super) fn without(&self, gone: std::ops::Range<usize>) -> Scope {
        let mut scope = self.clone();
        scope.visible.retain(|i| !gone.contains(i));
        let names: Vec<String> = self.names.iter()
            .filter(|(_, slots)| slots.iter().all(|i| gone.contains(i))).map(|(n, _)| n.clone()).collect();
        for name in names {
            scope.names.remove(&name);
            scope.relations.remove(&name);
            scope.rows.remove(&name);
            scope.hidden.insert(name.clone(), (name, false));
        }
        scope
    }

    /// Append the namespace of an independent input and adjust its slot numbers.
    pub(super) fn append(&mut self, rhs: Scope) -> Result<(), SqlError> {
        let offset = self.columns.len();
        let shift = |i: usize| i.saturating_add(offset);
        for (name, slots) in rhs.names {
            if self.names.contains_key(&name) {
                // Two unaliased relations may share a name if they differ (PostgreSQL's
                // checkNameSpaceConflicts); the name alone is then ambiguous.
                match (self.relations.get(&name), rhs.relations.get(&name)) {
                    (Some(a), Some(b)) if a.1 != b.1 => {
                        self.twins.push((name.clone(), b.0, slots.into_iter().map(shift).collect()));
                        self.ambiguous.insert(name);
                        continue;
                    }
                    _ => return Err(SqlError::new("42712", format!("table name \"{}\" specified more than once", name))),
                }
            }
            if let Some(r) = rhs.relations.get(&name) { self.relations.insert(name.clone(), *r); }
            if let Some(w) = rhs.rows.get(&name) {
                self.rows.insert(name.clone(), Whole { kind: w.kind, present: w.present.map(shift) });
            }
            self.names.insert(name, slots.into_iter().map(shift).collect());
        }
        for (name, schema, slots) in rhs.twins {
            self.twins.push((name, schema, slots.into_iter().map(shift).collect()));
        }
        self.ambiguous.extend(rhs.ambiguous);
        self.aliased.extend(rhs.aliased);
        for (start, end, slots) in rhs.primary {
            self.primary.push((shift(start), shift(end), slots.into_iter().map(shift).collect()));
        }
        self.columns.extend(rhs.columns);
        self.hidden.extend(rhs.hidden);
        self.visible.extend(rhs.visible.into_iter().map(shift));
        Ok(())
    }

    /// The same scope where a primary key counts only if all of its columns
    /// are among `keys`.
    pub fn identified(&self, keys: &[&Bound]) -> Scope {
        let mut scope = self.clone();
        scope.primary.retain(|(_,_,pk)| pk.iter().all(|i| keys.iter().any(|b| b.kind.column_slot() == Some(*i))));
        scope
    }

    /// Whether `slot` belongs to a table whose whole primary key is grouped.
    pub fn dependent(&self, slot: usize, group: &[Bound]) -> bool {
        self.primary.iter().find(|(start, end, _)| *start <= slot && slot < *end).map_or(false, |(_, _, pk)| !pk.is_empty() &&
            pk.iter().all(|i| group.iter().any(|b| b.kind.column_slot() == Some(*i))))
    }

    pub fn star(&self, table: &str, at: usize) -> Result<Vec<usize>, SqlError> {
        self.entry(None, table, at)?.ok_or_else(|| self.missing(table, at))
    }

    /// The slots of the FROM entry a qualifier names, searching outward like
    /// PostgreSQL's refnameNamespaceItem. `schema` is `Some` for `schema.table`,
    /// holding `None` if that schema does not exist; it then matches only an
    /// unaliased relation of that schema.
    pub fn entry(&self, schema: Option<Option<u32>>, table: &str, at: usize) -> Result<Option<Vec<usize>>, SqlError> {
        if let Some(local) = self.local_entry(schema, table, at)? { return Ok(Some(local)); }
        match &self.outer {
            Some(outer) => {
                let offset = self.columns.len().saturating_sub(outer.columns.len());
                Ok(outer.entry(schema, table, at)?.map(|v| v.into_iter().map(|i| offset.saturating_add(i)).collect()))
            }
            None => Ok(None),
        }
    }

    /// [`Scope::entry`] with the entry's value as a whole row.
    pub fn whole(&self, schema: Option<Option<u32>>, table: &str, at: usize) -> Result<Option<(Vec<usize>, Whole)>, SqlError> {
        if let Some(slots) = self.local_entry(schema, table, at)? {
            // A second relation of a taken name has only its slots to go by.
            let whole = match self.rows.get(table) {
                Some(w) if self.names.get(table) == Some(&slots) => *w,
                _ => Whole { kind: slots.first().and_then(|&i| self.columns.get(i)).and_then(|c| c.origin)
                    .map_or(RowKind::Record, |(oid, _)| RowKind::Table(system::relations::row_type(oid))), present: None },
            };
            return Ok(Some((slots, whole)));
        }
        let Some(outer) = &self.outer else { return Ok(None); };
        let offset = self.columns.len().saturating_sub(outer.columns.len());
        let shift = |i: usize| offset.saturating_add(i);
        Ok(outer.whole(schema, table, at)?.map(|(slots, w)|
            (slots.into_iter().map(shift).collect(), Whole { kind: w.kind, present: w.present.map(shift) })))
    }

    fn local_entry(&self, schema: Option<Option<u32>>, table: &str, at: usize) -> Result<Option<Vec<usize>>, SqlError> {
        Ok(match schema {
            None if self.ambiguous.contains(table) => return Err(SqlError::at("42P09",
                format!("table reference \"{}\" is ambiguous", table), at)),
            None => self.names.get(table).cloned(),
            Some(None) => None,
            Some(Some(id)) => {
                let mut found = None;
                if self.relations.get(table).map_or(false, |r| r.0 == id) { found = self.names.get(table).cloned(); }
                for (name, space, slots) in &self.twins {
                    if name == table && *space == id { found = Some(slots.clone()); }
                }
                found
            }
        })
    }

    /// A hidden slot that says whether an outer join padded the FROM items
    /// `names`, for those whose whole row would otherwise be a row of NULLs.
    fn mark(&mut self, names: &[String]) -> bool {
        let slot = self.columns.len();
        let mut used = false;
        for name in names {
            if let Some(w) = self.rows.get_mut(name) {
                if w.present.is_none() && !matches!(w.kind, RowKind::Scalar) {
                    w.present = Some(slot);
                    used = true;
                }
            }
        }
        if used {
            self.columns.push(Slot { wire: None, name: "\0present".to_string(), table: String::new(),
                ty: Type::Bool, typmod: -1, origin: None, domain: 0 });
        }
        used
    }

    /// PostgreSQL's errorMissingRTE for a reference to `table` that matched
    /// no entry: find the entry it names at any level, then hint at its
    /// alias if that is visible here, else say it is out of reach and, if
    /// LATERAL would reach it, say so.
    pub fn missing(&self, table: &str, at: usize) -> SqlError {
        let mut found = None;
        let mut level = Some(self);
        while let Some(scope) = level {
            if scope.names.contains_key(table) || scope.twins.iter().any(|t| t.0 == table) {
                found = Some((table.to_string(), false));
            } else if let Some(alias) = scope.aliased.get(table) {
                found = Some((alias.clone(), false));
            } else if let Some(entry) = scope.hidden.get(table) {
                found = Some(entry.clone());
            }
            if found.is_some() { break; }
            level = scope.outer.as_deref();
        }
        let (refname, lateral) = match found { Some(f) => f, None => return bind::missing_from(table, at) };
        let mut e = SqlError::at(codes::UNDEFINED_TABLE,
            format!("invalid reference to FROM-clause entry for table \"{}\"", table), at);
        if refname != table && self.entry(None, &refname, at).ok().flatten().is_some() {
            e.hint = Some(format!("Perhaps you meant to reference the table alias \"{}\".", refname));
            return e;
        }
        e.detail = Some(format!("There is an entry for table \"{}\", but it cannot be referenced from this part of the query.", refname));
        if lateral { e.hint = Some("To reference that table, you must mark this subquery with LATERAL.".to_string()); }
        e
    }

    pub fn find(&self, table: Option<&str>, name: &str, at: usize) -> Result<Option<usize>, SqlError> {
        self.find_in(None, table, name, at)
    }

    /// A column by optional qualifier; `schema` as for `entry`.
    pub fn find_in(&self, schema: Option<Option<u32>>, table: Option<&str>, name: &str, at: usize) -> Result<Option<usize>, SqlError> {
        let slots = match table {
            Some(t) => self.entry(schema, t, at)?.ok_or_else(|| self.missing(t, at))?,
            None => self.visible.clone(),
        };
        let mut found = None;
        for i in slots {
            if self.columns.get(i).map_or(false, |c| c.name == name) {
                if found.is_some() {
                    return Err(SqlError::at(codes::AMBIGUOUS_COLUMN, format!("column reference \"{}\" is ambiguous", name), at));
                }
                found = Some(i);
            }
        }
        if found.is_none() && table.is_none() {
            if let Some(outer) = &self.outer {
                let offset = self.columns.len().saturating_sub(outer.columns.len());
                return Ok(outer.find(None, name, at)?.map(|i| offset.saturating_add(i)));
            }
        }
        Ok(found)
    }

    fn using(&self, slots: &[usize], name: &str, side: &str) -> Result<usize, SqlError> {
        let mut found = None;
        for &i in slots {
            if self.columns.get(i).map_or(false, |c| c.name == name) {
                if found.is_some() {
                    return Err(SqlError::new(codes::AMBIGUOUS_COLUMN,
                        format!("common column name \"{}\" appears more than once in {} table", name, side)));
                }
                found = Some(i);
            }
        }
        found.ok_or_else(|| SqlError::new(codes::UNDEFINED_COLUMN,
            format!("column \"{}\" specified in USING clause does not exist in {} table", name, side)))
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Source {
    Changed(String),
    /// A transition table of the running trigger.
    Transition(String),
    Prior(u32,u32,u8,bool),
    /// A table that the statement is writing, as it was before.
    Before(u32,u32,u8,changes::Image,bool),
    Sequence(u32),
    Function(srf::Zip),
    Lateral(Box<query::Plan>),
    Cte(usize),
    // Pin both the input and the principal selected at its rewrite layer,
    // what its rows carry of the system columns, and whether ONLY keeps
    // the rows of its partitions out.
    Table(u32,u32,u8,bool),
    /// A table with `TABLESAMPLE`, and what the plan calls it.
    Sample(Box<sample::Sample>,String),
    Derived(Box<query::Plan>),
    /// A joined table in parentheses.
    Nested(Box<Input>),
}

impl Source {
    fn bind(engine: &Engine, r: &TableRef, hidden: &Scope) -> Result<(Scope, Source), SqlError> {
        if let Some(item) = &r.nested {
            let env = Scope { plan_depth: hidden.plan_depth, ctes: hidden.ctes.clone(), locks: hidden.locks.clone(), ..Scope::default() };
            // With a LATERAL item inside, it sees what is left of it, and runs for each such row.
            let lateral = hidden.own() > 0 && has_lateral(item);
            // What it can't refer to is there to tell the error.
            let around = if lateral || !hidden.hidden.is_empty() { Some(hidden) } else { hidden.outer.as_deref() };
            let (scope,mut inputs) = bind_from(engine,&env,std::slice::from_ref(&**item),around)?;
            let mut input = inputs.pop().ok_or_else(no_transaction)?;
            input.lateral = lateral;
            return Ok((scope,Source::Nested(Box::new(input))));
        }
        if let Some((expr,ord)) = &r.function {
            let name = r.alias.as_ref().unwrap_or(&r.name.name).clone();
            let mut f = srf::Zip { parts: Vec::new(), ord: *ord };
            let mut columns = Vec::new();
            let outer = crate::record_call::outer_definitions(r,*ord)?;
            for (i,e) in std::iter::once(expr).chain(r.rows_from.iter()).enumerate() {
                let alias = if r.rows_from.is_empty() { name.clone() } else { column_name(e) };
                let definitions = match r.item_columns.get(i) {
                    Some(own) if outer.is_empty() => own.clone(),
                    _ => outer.clone(),
                };
                let (func,mut cols) = srf::bind(engine,hidden,e,&alias,&definitions)?;
                f.parts.push((func,cols.len()));
                for c in &mut cols { c.table = name.clone(); }
                columns.extend(cols);
            }
            if *ord { columns.push(Slot { wire: None, name:"ordinality".to_string(),table:name.clone(),ty:Type::Int8,typmod:-1,origin:None,domain:0 }); }
            let kind = srf::row_kind(&f.parts);
            let mut scope = Scope::default();
            scope.add(name.clone(),r,columns)?;
            engine.note_function(expr.position,&scope.columns);
            scope.set_kind(&name, kind);
            return Ok((scope,Source::Function(f)));
        }
        if let Some(s) = &r.derived {
            let locks = handed(&hidden.locks,r);
            let around = if r.lateral { Some(hidden) } else { hidden.outer.as_deref() };
            let bound = |s: &sql::Select| {
                if !r.lateral { return engine.plan(s,around,Some(hidden)); }
                let (mut plan, lifts) = engine.lifting(|| engine.plan(s,around,Some(hidden)))?;
                for lift in lifts {
                    plan.outer_slots.push(match lift {
                        bind::Lift::Next(_,at) => return Err(SqlError::at("42803",
                            "aggregate functions are not allowed in FROM clause of their own query level".to_string(),at)),
                        bind::Lift::Beyond(next) => bind::OuterSlot::Passed(engine.lift(*next)?),
                    });
                }
                Ok(plan)
            };
            let plan = if locks.is_empty() || cursors::is_values(s) { bound(s)? } else {
                let mut locked = (**s).clone();
                locked.locks.extend(locks);
                let mut plan = bound(&locked)?;
                if s.locks.is_empty() { plan.pull(); }
                plan
            };
            let name = r.alias.clone().unwrap_or_default();
            // Another role read these columns, so the one here needs no right to.
            let foreign = r.derived.as_ref().map_or(false, |q| q.principal.is_some());
            let columns = plan.targets.iter().map(|t| Slot { wire: t.seen(),
                name: t.name.clone(), table: name.clone(), ty: t.bound.ty, typmod: t.bound.typmod,
                origin: t.origin.filter(|_| !foreign), domain: t.domain,
            }).collect();
            let mut scope = Scope::default();
            scope.add(name, r, columns)?;
            return Ok((scope, if r.lateral { Source::Lateral(Box::new(plan)) } else { Source::Derived(Box::new(plan)) }));
        }
        let not_sampled = || Err(SqlError::at("0A000",
            "TABLESAMPLE clause can only be applied to tables and materialized views".to_string(), r.name.position));
        if r.sample.is_some() && r.name.schema.is_none() && (hidden.ctes.contains_key(&r.name.name)
            || engine.changes.try_borrow().map_err(|_|no_transaction())?.results.contains_key(&r.name.name)) {
            return not_sampled();
        }
        if r.name.schema.is_none() {
            if let Some((id, slots)) = hidden.ctes.get(&r.name.name) {
                let name = r.alias.as_ref().unwrap_or(&r.name.name).clone();
                let mut scope = Scope::default();
                let mut columns = slots.clone();
                for c in &mut columns { c.table = name.clone(); }
                scope.add(name, r, columns)?;
                engine.reached_cte(*id)?;
                return Ok((scope, Source::Cte(*id)));
            }
        }
        if r.name.schema.is_none() {
            let frame = engine.changes.try_borrow().map_err(|_|no_transaction())?;
            if let Some((cols,_)) = frame.results.get(&r.name.name) {
                frame.used.try_borrow_mut().map_err(|_|no_transaction())?.insert(r.name.name.clone());
                let name = r.alias.as_ref().unwrap_or(&r.name.name).clone();
                let mut scope = Scope::default();
                let mut columns = cols.clone().ok_or_else(||SqlError::at("0A000",
                    format!("WITH query \"{}\" does not have a RETURNING clause",r.name.name),r.name.position))?;
                for c in &mut columns { c.table = name.clone(); }
                scope.add(name,r,columns)?;
                return Ok((scope,Source::Changed(r.name.name.clone())));
            }
        }
        if let Some(scope) = engine.transition_scope(r)? { return Ok((scope,Source::Transition(r.name.name.clone()))); }
        let space = engine.resolve_schema(&r.name);
        let key = namespace::key(space,&r.name.name);
        if let Some(seq) = engine.objects.sequences.get(&key) {
            if r.sample.is_some() { return not_sampled(); }
            if !engine.defining_view.get() && !engine.allowed(engine.relation_role(),seq.id,"sequence","select","",false) {
                return Err(roles::denied(format!("permission denied for sequence {}",seq.name)));
            }
            let name = r.alias.as_ref().unwrap_or(&r.name.name).clone();
            let columns = [("last_value",Type::Int8),("log_cnt",Type::Int8),("is_called",Type::Bool)]
                .into_iter().map(|(col,ty)| Slot { wire: None, name:col.to_string(),table:name.clone(),ty,typmod:-1,origin:None,domain:0 }).collect();
            let mut scope = Scope::default();
            if r.alias.is_none() { scope.relations.insert(name.clone(),(space,seq.id)); }
            scope.add(name,r,columns)?;
            return Ok((scope,Source::Sequence(seq.id)));
        }
        let t = engine.lookup(&r.name)?;
        let mut scope = Scope::table(t,r)?;
        for (slot,c) in scope.columns.iter_mut().zip(&t.columns) {
            if slot.wire.is_none() { slot.wire = engine.domain_wire(c.domain,c.ty); }
        }
        let system = if system_columns::carried(t,r.system_columns) { r.system_columns } else { 0 };
        if let Some(clause) = &r.sample {
            if t.view.as_ref().map_or(false, |v| !v.materialized) { return not_sampled(); }
            let who = if engine.defining_view.get() { engine.uid() } else {
                engine.table_right(t,"select",&[])?;
                engine.has_rows(t)?;
                engine.relation_role()
            };
            let sample = engine.bind_sample(hidden,r,t,clause,who,system)?;
            let name = r.alias.clone().unwrap_or_else(|| t.name.clone());
            return Ok((scope,Source::Sample(Box::new(sample),name)));
        }
        if engine.defining_view.get() {
            return Ok((scope,Source::Table(t.oid,engine.uid(),system,r.only)));
        }
        engine.table_right(t,"select",&[])?;
        if let Some(v) = &t.view {
            if !v.materialized {
                let locks = handed(&hidden.locks,r);
                if !locks.is_empty() { engine.table_right(t,"update",&[])?; }
                return Ok((scope,Source::Derived(Box::new(engine.expand_locked(t.oid,v,locks)?))));
            }
            engine.has_rows(t)?;
        }
        // A partitioned table has no rows of its own.
        let empty = r.only && t.part.key.is_some();
        let only = r.only && t.part.heirs;
        if !empty && engine.changes.try_borrow().map_err(|_|no_transaction())?.reads((t.oid,only))? {
            return Ok((scope,Source::Prior(t.oid,engine.relation_role(),system,only)));
        }
        if let Some(image) = if empty { None } else { engine.image((t.oid,only),system)? } {
            return Ok((scope,Source::Before(t.oid,engine.relation_role(),system,image,only)));
        }
        Ok((scope,Source::Table(t.oid,engine.relation_role(),system,r.only)))
    }

    fn lateral(&self) -> bool {
        matches!(self, Source::Lateral(_) | Source::Function(_)) || matches!(self, Source::Nested(input) if input.lateral)
    }

    /// Marks what it reads of the row that it runs for.
    fn reads_around(&self, around: &mut [bool]) -> bool {
        match self {
            Source::Derived(plan) | Source::Lateral(plan) => plan.reads_around(around),
            Source::Nested(input) => input.reads_around(0,around),
            Source::Function(f) => f.parts.iter().all(|(f,_)| f.table.is_none()
                && f.arguments().iter().all(|b| query::unread::mark_deep(b,around))),
            Source::Sample(..) => false,
            _ => true,
        }
    }

    /// Whether it has the same rows for every outer row of the statement.
    fn steady(&self, e: &Execution) -> bool {
        match self {
            Source::Table(..) => true,
            Source::Derived(plan) => plan.alone() && !plan.pulled,
            Source::Nested(input) => !input.lateral && input.steady(e),
            Source::Cte(id) => e.steady_cte(*id),
            _ => false,
        }
    }

    /// Whether the rows around it say which rows it has, until the statement
    /// ends. See [`query::answers`].
    fn lasting(&self, e: &Execution, ctes: &mut Vec<usize>) -> bool {
        match self {
            Source::Table(id,who,..) | Source::Before(id,who,..) | Source::Prior(id,who,..) => {
                // A system view tells what goes on now.
                if *id < FIRST_USER && system::is_view(*id) { return false; }
                let Ok(table) = e.engine.input_table(*id) else { return false; };
                match e.engine.row_filter_as(table,"select",false,*who) {
                    Ok(None) => true,
                    Ok(Some(filter)) => filter.lasting(e),
                    Err(_) => false,
                }
            }
            Source::Function(f) => f.parts.iter().all(|(f,_)| query::answers::dependable_rows(e,f,ctes)),
            Source::Derived(plan) | Source::Lateral(plan) => plan.lasting(e,ctes),
            Source::Nested(input) => input.lasting(e,ctes),
            Source::Cte(id) => e.dependable_cte(*id,ctes),
            Source::Changed(_) | Source::Transition(_) | Source::Sequence(_) | Source::Sample(..) => false,
        }
    }

    /// How many parts a row of it has.
    fn leaves(&self) -> usize {
        match self {
            Source::Nested(input) => input.leaves(),
            Source::Derived(plan) | Source::Lateral(plan) if plan.pulled => plan.leaves(),
            _ => 1,
        }
    }

    /// Its rows with their parts. See [`Input::tracked`].
    fn tracked(&self,e:&Execution,outer:&[Value],at:usize,filter:Option<&Bound>,load:Load,keep:Keep) -> Result<Tracked,SqlError> {
        Ok(match self {
            Source::Nested(input) => input.tracked(e,outer,outer,at,None,load,keep)?,
            Source::Derived(plan) if plan.pulled => plan.tracked(e,if plan.alone() { &[] } else { outer },at,load,keep)?,
            Source::Lateral(plan) if plan.pulled => plan.tracked(e,outer,at,load,keep)?,
            Source::Table(id,..) if *id >= FIRST_USER =>
                load(at,filter)?.into_iter().map(|(spot,row)| (vec![Some((Some(spot),row.clone()))],row)).collect(),
            // A sample keeps the rows that it chooses by where they are.
            Source::Sample(sample,_) if sample.table >= FIRST_USER => {
                let drawn = e.engine.draw_sample(e,sample,outer)?;
                load(at,None)?.into_iter().filter(|((part,tid),_)| drawn.keeps(*part,tid.0,u64::from(tid.1)))
                    .map(|(spot,row)| (vec![Some((Some(spot),row.clone()))],row)).collect()
            }
            _ => self.rows(e,outer)?.into_iter().map(|row| (vec![Some((None,row.clone()))],row)).collect(),
        })
    }

    /// The row that these parts make, if they still do.
    fn again(&self,e:&Execution,outer:&[Value],parts:&[Part]) -> Result<Option<Row>,SqlError> {
        if parts.iter().all(Option::is_none) { return Ok(None); }
        match self {
            Source::Nested(input) => input.rejoin(e,outer,outer,parts),
            Source::Derived(plan) if plan.pulled => plan.again(e,if plan.alone() { &[] } else { outer },parts),
            Source::Lateral(plan) if plan.pulled => plan.again(e,outer,parts),
            _ => Ok(parts.first().and_then(|p| p.as_ref()).map(|p| p.1.clone())),
        }
    }

    fn rows(&self, engine: &Execution, outer: &[Value]) -> Result<Vec<Row>, SqlError> {
        match self {
            Source::Changed(name) => {
                let frame = engine.engine.changes.try_borrow().map_err(|_|no_transaction())?;
                Ok(frame.results.get(name).ok_or_else(no_transaction)?.1.clone())
            }
            Source::Transition(name) => engine.engine.transitions.rows(name),
            Source::Prior(id,who,system,only) => {
                let db = engine.engine;
                let table = db.input_table(*id)?;
                let filter = db.row_filter_as(table,"select",false,*who)?;
                let prior = db.changes.try_borrow().map_err(|_|no_transaction())?.prior.get(&(*id,*only)).ok_or_else(no_transaction)?.clone();
                let mut rows = Vec::new();
                for row in prior {
                    db.check_cancel()?;
                    if let Some(f) = &filter { if !f.passes(db,&row)? { continue; } }
                    let mut row = row;
                    if *system != 0 { system_columns::absent(&mut row); }
                    rows.push(row);
                }
                Ok(rows)
            }
            Source::Sequence(oid) => {
                let db = engine.engine;
                let seq = db.objects.sequences.values().find(|s| s.id==*oid).ok_or_else(no_transaction)?;
                let c = seq.live(&db.tx()?)?;
                Ok(vec![vec![Value::Int8(c.value),Value::Int8(c.log),Value::Bool(c.called)]])
            }
            Source::Function(f) => {
                let rows = f.rows(engine,outer)?;
                engine.hold(memory::rows_bytes(&rows))?;
                Ok(rows)
            }
            Source::Lateral(plan) if plan.outer_slots.is_empty() => plan.execute(engine,outer),
            Source::Lateral(plan) => plan.execute(&plan.beneath(engine,&[])?,outer),
            Source::Cte(id) => engine.cte(*id),
            Source::Before(id,who,system,image,only) => {
                let Some(before) = image.rows()? else { return Source::Table(*id,*who,*system,*only).rows(engine,outer); };
                let db = engine.engine;
                let table = db.input_table(*id)?;
                let filter = db.row_filter_as(table,"select",false,*who)?;
                let mut rows = Vec::new();
                for row in before.iter() {
                    db.check_cancel()?;
                    if let Some(f) = &filter { if !f.passes(db,row)? { continue; } }
                    let mut row = row.clone();
                    // Another reference may have asked for the system columns.
                    if *system == 0 { row.truncate(table.columns.len()); }
                    engine.charge(&row)?;
                    rows.push(row);
                }
                Ok(rows)
            }
            Source::Table(id,who,system,only) => {
                let mut rows = Vec::new();
                let db = engine.engine;
                let table = db.input_table(*id)?;
                if table.oid < 16384 {
                    let mut rows = db.system_rows(table)?;
                    if *system != 0 { system_columns::computed(table,&mut rows); }
                    return Ok(rows);
                }
                let filter=db.row_filter_as(table,"select",false,*who)?;
                for part in db.members(table,*only) {
                    let stored = part.scan(&db.tx()?, db.cancel.as_deref())?;
                    for (tid, mut row) in stored {
                        db.check_cancel()?;
                        if let Some(f)=&filter { if !f.passes(db,&row)? { continue; } }
                        system_columns::extend(&db.tx()?,part.table,*system,tid,&mut row)?;
                        engine.charge(&row)?;
                        rows.push(row);
                    }
                }
                Ok(rows)
            }
            Source::Sample(sample,_) => engine.engine.sample_rows(engine,sample,outer),
            // Without LATERAL it still sees the queries around this one.
            Source::Derived(plan) => plan.execute(engine, if plan.alone() { &[] } else { outer }),
            Source::Nested(input) => scan(engine,std::slice::from_ref(&**input),outer,None,0,Vec::new()),
        }
    }
}

impl Source {
    /// The catalog table that it is, if nothing asks for the places of its rows.
    fn catalog<'a>(&self,engine:&'a Engine) -> Result<Option<&'a Table>,SqlError> {
        let Source::Table(id,_,0,_) = self else { return Ok(None); };
        Ok(Some(engine.input_table(*id)?).filter(|t| t.oid < FIRST_USER))
    }

    /// Its rows, of which a catalog table can leave out what isn't `sought`.
    fn rows_for(&self,engine:&Execution,outer:&[Value],sought:&Sought,wanted:&[bool]) -> Result<Vec<Row>,SqlError> {
        if let Some(table) = self.catalog(engine.engine)? { return engine.engine.catalog_rows(table,sought); }
        let Source::Table(id,who,system,only) = self else { return self.rows(engine,outer); };
        if *id < FIRST_USER || engine.engine.protected_as(engine.engine.input_table(*id)?,*who) { return self.rows(engine,outer); }
        let (mut table,policy) = reading(engine,(*id,*who,*system,*only),Vec::new(),wanted)?;
        table.path.settle(engine,table.table)?;
        table.rows(engine,policy.as_ref())
    }

    /// The rows for which every one of `terms` can be true, which are
    /// `repeatable` and read them as if they followed `skip` other columns. An index can find
    /// the rows of a table. See [`Input::reads`] for `wanted`.
    fn narrowed(&self,engine:&Execution,outer:&[Value],terms:&[&Bound],width:usize,skip:usize,mut sought:Sought,wanted:&[bool]) -> Result<Vec<Row>,SqlError> {
        if terms.is_empty() { return self.rows_for(engine,outer,&sought,wanted); }
        let mut places = vec![0; skip];
        places.extend(0..width);
        let own: Vec<Bound> = terms.iter().filter_map(|t| {
            let mut t = (*t).clone();
            relocate(&mut t,&places).then_some(t)
        }).collect();
        if own.len() < terms.len() { return passing(engine,self.rows(engine,outer)?,skip,terms); }
        let tests: Vec<&Bound> = own.iter().collect();
        let Source::Table(id,who,system,only) = self else {
            let rows = match self.sifted(engine,outer,&own)? { Some(rows) => rows, None => self.rows(engine,outer)? };
            return passing(engine,rows,0,&tests);
        };
        let table = engine.engine.input_table(*id)?;
        if table.oid < FIRST_USER {
            sought.join(Sought::of_terms(engine,table,&tests,&[]));
            return passing(engine,self.rows_for(engine,outer,&sought,&[])?,0,&tests);
        }
        let (mut table,policy) = reading(engine,(*id,*who,*system,*only),own,wanted)?;
        table.path.settle(engine,table.table)?;
        table.rows(engine,policy.as_ref())
    }

    /// The sub-query that it is, if it can run without some of its rows.
    fn sieve<'a>(&'a self,engine:&'a Execution,outer:&[Value]) -> Option<&'a query::Plan> {
        match self {
            Source::Derived(plan) => Some(&**plan),
            // For each row around it, its rows are better computed once.
            Source::Cte(id) if outer.is_empty() => engine.single_cte(*id),
            _ => None,
        }
    }

    /// The rows of a sub-query without some for which one of `terms`, which
    /// read them alone, isn't true. None if it can't make use of any.
    fn sifted(&self,engine:&Execution,outer:&[Value],terms:&[Bound]) -> Result<Option<Vec<Row>>,SqlError> {
        let Some(whole) = self.sieve(engine,outer) else { return Ok(None); };
        let Some(plan) = whole.sifted(engine.engine,terms) else { return Ok(None); };
        plan.execute(engine,if whole.alone() { &[] } else { outer }).map(Some)
    }

    /// About how many rows a sub-query reads of its largest table.
    fn size(&self,engine:&Execution) -> usize {
        match self {
            Source::Table(id,..) => engine.engine.input_table(*id).ok().and_then(|t| samples::size(engine.engine,t).ok().flatten()).unwrap_or(0),
            Source::Derived(plan) => plan.size(engine),
            Source::Nested(input) => input.size(engine),
            Source::Cte(id) => engine.single_cte(*id).map_or(0,|plan| plan.size(engine)),
            _ => 0,
        }
    }

    /// Whether it is a table with stored rows, for which `narrowed` has the
    /// same rows as `reading`.
    fn is_stored(&self) -> bool { matches!(self,Source::Table(id,..) if *id >= FIRST_USER) }

    /// How `narrowed` reads a stored table.
    /// `all` says that every row is needed.
    fn reading<'a>(&self,engine:&Execution<'a>,terms:&[&Bound],width:usize,skip:usize,wanted:&[bool],all:bool) -> Result<(Reading<'a>,Option<policies::Filter>),SqlError> {
        let Source::Table(id,who,system,only) = self else { return Err(no_transaction()); };
        let mut places = vec![0; skip];
        places.extend(0..width);
        let mut own = Vec::new();
        for t in terms {
            let mut t = (*t).clone();
            if !relocate(&mut t,&places) { return Err(no_transaction()); }
            own.push(t);
        }
        let (mut table,policy) = reading(engine,(*id,*who,*system,*only),own,wanted)?;
        if all { table.path.settle(engine,table.table)?; }
        Ok((table,policy))
    }
}

/// How to read the rows of a stored table for which some terms can be true.
struct Reading<'a> {
    table: &'a Table,
    path: access::Path<'a>,
    /// The terms, which read the table's columns.
    terms: Vec<Bound>,
    /// What the terms read of a row, if that can rule it out before the rest is decoded.
    early: Option<Vec<bool>>,
    system: u8,
    /// How many rows it has, if something else than the terms says that.
    expected: Option<usize>,
}

/// `which` is what [`Source::Table`] says. Only rows that the policies let
/// through count, if there are any.
fn reading<'a>(engine:&Execution<'a>,which:(u32,u32,u8,bool),terms:Vec<Bound>,wanted:&[bool]) -> Result<(Reading<'a>,Option<policies::Filter>),SqlError> {
    let (id,who,system,only) = which;
    let db = engine.engine;
    let table = db.input_table(id)?;
    let all = terms.iter().cloned().reduce(|a,b| Bound::new(Kind::And(Box::new(a),Box::new(b)),Type::Bool,0));
    let policy = db.row_filter_as(table,"select",false,who)?;
    let mut path = access::Path::over(engine,table,all.as_ref(),&[],only)?;
    if policy.is_none() { path.wanted = wanted.to_vec(); }
    let mut reads = vec![false; table.columns.len()];
    let early = policy.is_none() && system == 0 && !terms.is_empty() && terms.iter().all(|t| query::mark_columns(t,&mut reads));
    Ok((Reading { table,path,terms,early: early.then_some(reads),system,expected: None },policy))
}

impl Reading<'_> {
    fn each(&self,engine:&Execution,policy:Option<&policies::Filter>,emit:Emit) -> Result<(),SqlError> {
        let db = engine.engine;
        let terms: Vec<&Bound> = self.terms.iter().collect();
        let passes = |row: &mut Row| -> Result<bool,SqlError> { may_pass(engine,&terms,row) };
        let ahead = policy.map_or(Vec::new(),|f| f.ahead(db,&terms,self.table.columns.len()));
        let tests = self.early.as_ref().filter(|_| self.path.whole() && self.path.reads().0.is_none())
            .and_then(|_| by_column::Tests::of(engine,self.table,&terms,&[]));
        let kept = |batch: &mut store::Batch| match &tests {
            Some(t) => t.kept(engine,batch),
            None => Err(no_transaction()),
        };
        let sieve = access::Sieve { reads: self.early.clone().unwrap_or_default(),passes: &passes,
            kept: tests.as_ref().map(|t| (t.wanted(),&kept as &dyn Fn(&mut store::Batch) -> Result<(Vec<bool>,bool),SqlError>)) };
        self.path.sifted(db,self.table,!db.objects.functions.is_empty(),self.early.as_ref().map(|_| &sieve),|part,tid,row| {
            db.check_cancel()?;
            if !may_pass(engine,&ahead,row)? { return Ok(true); }
            if let Some(f) = policy { if !f.passes(db,row)? { return Ok(true); } }
            if self.system != 0 { system_columns::extend(&db.tx()?,part,self.system,tid,row)?; }
            if may_pass(engine,&terms,row)? { emit(row) } else { Ok(true) }
        })
    }

    /// How many rows of it to reckon with. If an index finds few, it has
    /// counted them. How many remain otherwise isn't known where there are
    /// terms. Then what is read for them has to be small beside the rows that
    /// are read anyway.
    fn at_least(&self,engine:&Execution) -> Result<usize,SqlError> {
        if let Some(n) = self.expected { return Ok(n); }
        let rows = samples::size(engine.engine,self.table)?.unwrap_or(0);
        if self.terms.is_empty() { return Ok(rows); }
        if self.path.many && self.terms.len() == 1 { return Ok(rows / 4); }
        let guess = rows / (PROBE * 8);
        // Below that the joins go on in the same way whatever it is.
        if guess < MANY { return Ok(guess); }
        Ok(self.path.few_of(engine,rows).map_or(guess,|n| n.min(guess)))
    }

    /// How many threads may help to read it.
    fn helpers(&self,engine:&Execution,policy:Option<&policies::Filter>) -> usize {
        if policy.is_some() || self.system != 0 || !self.path.whole() || !self.terms.iter().all(|t| engine.engine.portable(t)) { return 0; }
        parallel::helpers(engine,self.table,self.path.reads().1)
    }

    /// All of the rows.
    fn rows(&self,engine:&Execution,policy:Option<&policies::Filter>) -> Result<Vec<Row>,SqlError> {
        Ok(self.up_to(engine,policy,usize::MAX)?.unwrap_or_default())
    }

    /// All of the rows, if there are no more than `most`.
    fn up_to(&self,engine:&Execution,policy:Option<&policies::Filter>,most:usize) -> Result<Option<Vec<Row>>,SqlError> {
        let mut rows = Vec::new();
        let mark = engine.engine.memory.mark();
        let count = std::sync::atomic::AtomicUsize::new(0);
        let fits = || count.fetch_add(1,std::sync::atomic::Ordering::Relaxed) < most;
        let shared = parallel::divided(engine,self.table,self.path.reads().0,self.helpers(engine,policy),&|e: &Execution,turn: &Turn| {
            let mut own = Vec::new();
            let result = self.each(e,None,&mut |row| {
                if turn.over() || !fits() { return Ok(false); }
                e.charge(row)?;
                own.push(std::mem::take(row));
                Ok(true)
            });
            (result,own)
        },|own| {
            if rows.is_empty() { rows = own; } else { rows.extend(own); }
            Ok(())
        })?;
        if !shared {
            self.each(engine,policy,&mut |row| {
                if !fits() { return Ok(false); }
                engine.charge(row)?;
                rows.push(std::mem::take(row));
                Ok(true)
            })?;
        }
        if count.into_inner() <= most { return Ok(Some(rows)); }
        drop(rows);
        engine.engine.memory.release(mark);
        Ok(None)
    }
}

/// Those of `terms` that read only columns before `end`, taken out.
fn within<'a>(terms: &mut Vec<(&'a Bound,usize,usize)>, end: usize) -> Vec<&'a Bound> {
    let found = terms.iter().filter(|t| t.2 < end).map(|t| t.0).collect();
    terms.retain(|t| t.2 >= end);
    found
}

impl Input {
    /// Mark the columns that its joins read in `wanted`, which says of each of
    /// its columns whether the query around it needs the value. False if that
    /// can't be told.
    fn reads(&self,wanted:&mut [bool]) -> bool {
        if self.first.lateral() || self.steps.iter().any(|s| s.lateral()) { return false; }
        self.steps.iter().all(|s| {
            // What follows are columns of the queries around.
            let width = s.left_width.saturating_add(s.right_width);
            let own = wanted.get_mut(..width).unwrap_or_default();
            s.pairs.iter().flat_map(|p| [&p.0,&p.1]).chain(&s.on).chain(&s.hints).all(|b| query::mark_columns(b,own))
        })
    }

    /// The rows for which `terms` are true, whose columns follow `skip`
    /// others. Each term is applied as soon as no later join could still turn
    /// its columns to NULL. Of the first source, only rows that are `sought`
    /// matter.
    fn narrowed(&self,engine:&Execution,outer:&[Value],terms:Vec<(&Bound,usize,usize)>,skip:usize,sought:Sought,wanted:&[bool]) -> Result<Vec<Row>,SqlError> {
        if self.steps.is_empty() {
            let terms: Vec<&Bound> = terms.iter().map(|t| t.0).collect();
            return self.first.narrowed(engine,outer,&terms,self.width,skip,sought,wanted);
        }
        let mut rows = Vec::new();
        self.each(engine,outer,terms,skip,sought,wanted,None,None,&mut |row| {
            engine.charge(row)?;
            rows.push(std::mem::take(row));
            Ok(true)
        })?;
        Ok(rows)
    }

    /// Which of `terms`, whose columns follow `skip` others, to test of the
    /// first source's rows, and which after each of the joins: as soon as no
    /// later join could still turn their columns to NULL.
    fn spread<'t>(&self,mut terms:Vec<(&'t Bound,usize,usize)>,skip:usize) -> (Vec<&'t Bound>,Vec<Vec<&'t Bound>>) {
        let kept = |n: usize| self.steps.iter().skip(n).all(|s| matches!(s.kind,JoinKind::Inner | JoinKind::Left));
        let mut ready = |n: usize| match self.steps.get(n) {
            None => std::mem::take(&mut terms).into_iter().map(|t| t.0).collect(),
            Some(next) if kept(n) => within(&mut terms,skip.saturating_add(next.left_width)),
            _ => Vec::new(),
        };
        let first = ready(0);
        let mut after = Vec::with_capacity(self.steps.len());
        for n in 1..=self.steps.len() { after.push(ready(n)); }
        (first,after)
    }

    /// The joins after the first that the rows of a stored table can go
    /// through as they are read, if there are about `left` of them.
    /// `tests` is what [`Input::spread`] says to test after each join.
    fn following(&self,db:&Engine,left:usize,tests:&[Vec<&Bound>],skip:usize) -> Result<Vec<&Step>,SqlError> {
        let mut later = Vec::new();
        for (step,terms) in self.steps.iter().zip(tests).skip(1) {
            if !step.streams(db)? || step.by_index(db,left,Also { terms,skip })?.is_some() { break; }
            later.push(step);
        }
        Ok(later)
    }

    /// `narrowed` with the rows one at a time.
    fn each(&self,engine:&Execution,outer:&[Value],terms:Vec<(&Bound,usize,usize)>,skip:usize,sought:Sought,wanted:&[bool],
        share:Option<Share>,part:sooner::Part,emit:Emit) -> Result<(),SqlError> {
        let Some((last,steps)) = self.steps.split_last() else {
            if let Some(tids) = part {
                let first: Vec<&Bound> = terms.iter().map(|t| t.0).collect();
                let (mut table,policy) = self.first.reading(engine,&first,self.width,skip,wanted,false)?;
                table.part(tids);
                return table.each(engine,policy.as_ref(),emit);
            }
            for mut row in self.narrowed(engine,outer,terms,skip,sought,wanted)? { if !emit(&mut row)? { break; } }
            return Ok(());
        };
        let db = engine.engine;
        let width = self.steps.first().map_or(self.width,|s| s.left_width);
        let (first,tests) = self.spread(terms,skip);
        let own = wanted.get(..width).unwrap_or_default();
        let mut rows = Vec::new();
        // How many of the joins the rows have been through.
        let mut done = 0usize;
        // A sub-query that is asked for few keys only needn't compute the rest.
        let mut held = None;
        if self.first.is_stored() {
            if let Some(most) = self.steps.iter().filter_map(|s| s.asks(engine,outer,&s.right)).max() {
                let (mut table,policy) = self.first.reading(engine,&first,width,skip,own,false)?;
                if let Some(tids) = part { table.part(tids); }
                held = table.up_to(engine,policy.as_ref(),most)?;
            }
        }
        match self.steps.first() {
            _ if held.is_some() => rows = held.unwrap_or_default(),
            Some(head) if self.first.is_stored() && head.streams(db)? => {
                let theirs = |s: &Step| wanted.get(s.left_width..s.left_width.saturating_add(s.right_width)).unwrap_or_default();
                let (mut table,policy) = self.first.reading(engine,&first,width,skip,own,share.is_some() && part.is_none())?;
                if let Some(tids) = part { table.part(tids); }
                let later = self.following(db,table.at_least(engine)?,&tests,skip)?;
                done = later.len().saturating_add(1);
                let mut tests = tests.iter().cloned();
                let after: Vec<&Bound> = tests.next().unwrap_or_default();
                let stored = |step: &Step,after: &[&Bound]| -> Result<Option<(Reading,Option<policies::Filter>)>,SqlError> {
                    if !step.right.is_stored() { return Ok(None); }
                    let from = skip.saturating_add(step.left_width);
                    let own = step.beforehand(after,from);
                    step.right.reading(engine,&own,step.right_width,from,theirs(step),share.is_some()).map(Some)
                };
                let other = stored(head,&after)?;
                let gather = |step: &Step,terms: &[&Bound],stored: &Option<(Reading,Option<policies::Filter>)>,gate: &Gate| match stored {
                    Some((table,policy)) => Held::read(engine,gate,table,policy.as_ref()),
                    None => {
                        let rows = match step.sifted(engine,outer,Also { terms,skip },None)? {
                            Some(rows) => rows,
                            None => step.right.rows_for(engine,outer,&Sought::default(),theirs(step))?,
                        };
                        Held::all(engine,gate,rows)
                    }
                };
                let right = |gate: &Gate| gather(head,&after,&other,gate);
                let flow = Flow { left:&table,policy:policy.as_ref(),hash:head,lookups:head,first:!head.right.is_stored(),right:&right,other:other.as_ref(),
                    wanted:theirs(head),after:&after,verify:&after,skip };
                let mut stages = Vec::new();
                for (step,after) in later.into_iter().zip(tests) {
                    let other = stored(step,&after)?;
                    let pairing = Pairing::new(engine,step,theirs(step),&|gate| gather(step,&after,&other,gate))?;
                    stages.push(Stage { pairing,after,skip });
                }
                if done == self.steps.len() { return flow.through(engine,outer,&stages,share,emit); }
                flow.through(engine,outer,&stages,None,&mut |row| {
                    engine.charge(row)?;
                    rows.push(std::mem::take(row));
                    Ok(true)
                })?;
            }
            _ => rows = match part {
                Some(tids) => {
                    let (mut table,policy) = self.first.reading(engine,&first,width,skip,own,false)?;
                    table.part(tids);
                    table.rows(engine,policy.as_ref())?
                }
                None => self.first.narrowed(engine,outer,&first,width,skip,sought,own)?,
            },
        }
        for (n,step) in steps.iter().enumerate().skip(done) {
            rows = step.join(engine,outer,&rows,wanted,Also { terms: tests.get(n).map_or(&[],|t| t.as_slice()),skip })?;
            if let Some(tests) = tests.get(n) { rows = passing(engine,rows,skip,tests)?; }
        }
        let rest = tests.last().map_or(&[][..],|t| t.as_slice());
        last.pass_on(engine,outer,&rows,wanted,Also { terms: rest,skip },&mut |row| if admits(engine,rest,skip,row)? { emit(row) } else { Ok(true) })?;
        Ok(())
    }
}

/// A join whose left side is a stored table, read a row at a time.
struct Flow<'a> {
    left: &'a Reading<'a>,
    policy: Option<&'a policies::Filter>,
    /// The join with the right side's rows at hand.
    hash: &'a Step,
    /// The same join by index lookups on the right side, if it can do that.
    lookups: &'a Step,
    /// Whether to get the right side's rows before any of the left's.
    first: bool,
    right: Rows<'a>,
    /// How `right` reads a stored table.
    other: Option<&'a (Reading<'a>,Option<policies::Filter>)>,
    /// Which of the right side's columns matter.
    wanted: &'a [bool],
    /// What must be true of the rows from `hash`, and of those from
    /// `lookups`. The terms read them as if they followed `skip` others.
    after: &'a [&'a Bound],
    verify: &'a [&'a Bound],
    skip: usize,
}

/// Whether index lookups for `held` rows take less than reading a table of
/// `size` rows.
fn few(held: usize, size: usize) -> bool { held < MANY || size / (PROBE * PROBE) > held }

/// A join that takes the rows of the one before it as they come. The right
/// side is at hand.
struct Stage<'a> {
    pairing: Pairing<'a>,
    /// What must be true of the joined rows, read as if they followed `skip` others.
    after: Vec<&'a Bound>,
    skip: usize,
}

/// Sends a row through `stages`, and what comes out of them to `emit`.
fn staged(stages: &[Stage], mets: &mut [Met], engine: &Execution, outer: &[Value], row: &mut Row, emit: Emit) -> Result<bool,SqlError> {
    let (Some((stage,rest)),Some((met,later))) = (stages.split_first(),mets.split_first_mut()) else { return emit(row); };
    stage.pairing.pair(engine,outer,row,met,&mut |r| {
        if admits(engine,&stage.after,stage.skip,r)? { staged(rest,later,engine,outer,r,&mut *emit) } else { Ok(true) }
    })
}

impl<'a> Flow<'a> {
    /// `run` with more joins after it. The rows come in the order that they
    /// have when each join waits for all rows of the one before.
    fn through(&self,engine:&Execution,outer:&[Value],stages:&[Stage],share:Option<Share>,emit:Emit) -> Result<(),SqlError> {
        if stages.is_empty() { return self.run(engine,outer,share,emit); }
        let fresh = || -> Vec<Met> { stages.iter().map(|_| Met::default()).collect() };
        let all = std::sync::Mutex::new(fresh());
        let spread = |table: &Table,path: &access::Path,job: &Job| match share {
            Some(share) => (share.rows)(table,path,&|e: &Execution,turn: &Turn,emit: Emit| {
                let mut mets = fresh();
                job(e,turn,&mut |row| staged(stages,&mut mets,e,outer,row,&mut *emit))?;
                let mut all = all.lock().map_err(|_| no_transaction())?;
                for (mine,met) in all.iter_mut().zip(mets) { mine.add(met); }
                Ok(())
            }),
            None => Ok(false),
        };
        let portable = stages.iter().all(|s| s.pairing.step.portable(engine.engine,&s.after));
        let mut mets = fresh();
        let mut more = true;
        self.run(engine,outer,portable.then_some(Share { rows: &spread,columns: None }),&mut |row| {
            more = staged(stages,&mut mets,engine,outer,row,&mut *emit)?;
            Ok(more)
        })?;
        if !more { return Ok(()); }
        for (mine,met) in mets.iter_mut().zip(all.into_inner().map_err(|_| no_transaction())?) { mine.add(met); }
        // What the right side of each has left goes through those after it.
        let (mut stages,mut mets) = (stages,mets.as_mut_slice());
        while let Some((stage,rest)) = stages.split_first() {
            let Some((met,later)) = std::mem::take(&mut mets).split_first_mut() else { break; };
            let more = stage.pairing.unmatched(engine,outer,met,&mut |r| {
                if admits(engine,&stage.after,stage.skip,r)? { staged(rest,later,engine,outer,r,&mut *emit) } else { Ok(true) }
            })?;
            if !more { break; }
            stages = rest;
            mets = later;
        }
        Ok(())
    }

    fn waiting(&self,engine:&Execution) -> Result<Pairing<'a>,SqlError> { Pairing::new(engine,self.hash,self.wanted,self.right) }

    fn run(&self,engine:&Execution,outer:&[Value],share:Option<Share>,emit:Emit) -> Result<(),SqlError> {
        let db = engine.engine;
        let probe = if self.first { None } else { self.lookups.probe(db,Also { terms: self.after,skip: self.skip })? };
        if let Some(share) = share { if self.turned(engine,outer,probe.as_ref(),share,&mut *emit)? { return Ok(()); } }
        let mut pairing = if self.first { Some(self.waiting(engine)?) } else { None };
        if let Some(columns) = share.and_then(|s| s.columns).filter(|_| self.meets(self.left,self.policy)) {
            let hashes = match &probe { Some(p) => self.lookups.hashes(db,p,self.left.at_least(engine)?)?, None => true };
            if hashes {
                let all = match pairing.take() { Some(p) => p, None => self.waiting(engine)? };
                if self.met(self.left,&all,columns)? {
                    db.memory.sub(all.lookup.bytes);
                    return Ok(());
                }
                pairing = Some(all);
            }
        }
        if let Some(share) = share {
            if self.divides(engine,probe.as_ref())? {
                let all = match pairing.take() { Some(p) => p, None => self.waiting(engine)? };
                if let Some(met) = self.shared(outer,self.left,&all,share)? {
                    all.unmatched(engine,outer,&met,&mut |r| if admits(engine,self.after,self.skip,r)? { emit(r) } else { Ok(true) })?;
                    return Ok(());
                }
                pairing = Some(all);
            }
        }
        let mut emit = |row: &mut Row,looked_up: bool| -> Result<bool,SqlError> {
            if admits(engine,if looked_up { self.verify } else { self.after },self.skip,row)? { emit(row) } else { Ok(true) }
        };
        let mut met = Met::default();
        // The first rows, until it is clear what to do with them.
        let mut held: Vec<Row> = Vec::new();
        let mut more = true;
        self.left.each(engine,self.policy,&mut |row| {
            if let Some(p) = &pairing {
                more = p.pair(engine,outer,row,&mut met,&mut |r| emit(r,false))?;
                return Ok(more);
            }
            engine.charge(row)?;
            held.push(std::mem::take(row));
            if held.len() % MANY != 0 { return Ok(true); }
            if let Some(p) = &probe { if !self.lookups.hashes(db,p,held.len())? { return Ok(true); } }
            let p = self.waiting(engine)?;
            for a in std::mem::take(&mut held) {
                more = p.pair(engine,outer,&a,&mut met,&mut |r| emit(r,false))?;
                if !more { break; }
            }
            pairing = Some(p);
            Ok(more)
        })?;
        let pairing = match (pairing,&probe) {
            (Some(p),_) => p,
            (None,Some(p)) if !self.lookups.hashes(db,p,held.len())? => {
                self.lookups.look_up(engine,outer,p,&held,self.wanted,&mut |r| emit(r,true))?;
                return Ok(());
            }
            _ => self.waiting(engine)?,
        };
        for a in &held {
            if !more { break; }
            more = pairing.pair(engine,outer,a,&mut met,&mut |r| emit(r,false))?;
        }
        if more { pairing.unmatched(engine,outer,&met,&mut |r| emit(r,false))?; }
        Ok(())
    }

    /// `run` for an inner join of few rows to a large table: they are hashed,
    /// and the table's rows look for them. The joined rows come in the order
    /// of that table. False, and nothing has happened, if it isn't such a join.
    fn turned(&self,engine:&Execution,outer:&[Value],probe:Option<&Probe>,share:Share,emit:Emit) -> Result<bool,SqlError> {
        let db = engine.engine;
        let Some((other,policy)) = self.other else { return Ok(false); };
        let Some(size) = self.hash.turns(db,self.left,other)? else { return Ok(false); };
        let Some(held) = self.left.up_to(engine,self.policy,size / PROBE)? else { return Ok(false); };
        if held.is_empty() { return Ok(true); }
        if let Some(p) = probe {
            if few(held.len(),size) {
                self.lookups.look_up(engine,outer,p,&held,self.wanted,&mut |r| if admits(engine,self.verify,self.skip,r)? { emit(r) } else { Ok(true) })?;
                return Ok(true);
            }
        }
        let pairing = Pairing::turned(engine,self.hash,held)?;
        if let Some(columns) = share.columns.filter(|_| self.meets(other,policy.as_ref())) {
            if self.met(other,&pairing,columns)? {
                db.memory.sub(pairing.lookup.bytes);
                return Ok(true);
            }
        }
        let divides = self.hash.portable(db,self.after) && other.helpers(engine,policy.as_ref()) > 0;
        if !divides || self.shared(outer,other,&pairing,share)?.is_none() {
            let mut met = Met::default();
            other.each(engine,policy.as_ref(),&mut |row| {
                pairing.pair(engine,outer,row,&mut met,&mut |r| if admits(engine,self.after,self.skip,r)? { emit(r) } else { Ok(true) })
            })?;
        }
        db.memory.sub(pairing.lookup.bytes);
        Ok(true)
    }

    /// Whether the rows of `asking` might be joined by columns.
    fn meets(&self,asking:&Reading,policy:Option<&policies::Filter>) -> bool {
        matches!(self.hash.kind,JoinKind::Inner | JoinKind::Left) && self.hash.marks.is_empty() && self.hash.hints.is_empty()
            && policy.is_none() && asking.system == 0 && asking.path.whole() && asking.path.reads().0.is_none()
            && Pairing::exact(self.hash,None,false).is_some()
    }

    /// Has `columns` join the rows of `asking` to those of `pairing`, if it can.
    fn met(&self,asking:&Reading,pairing:&Pairing,columns:&Meet) -> Result<bool,SqlError> {
        let Some(ask) = pairing.asks() else { return Ok(false); };
        let (mine,theirs) = if pairing.is_turned() { (self.hash.left_width,0) } else { (0,self.hash.left_width) };
        // Terms that read both sides or can fail are part of the filter, which is the caller's.
        columns(&Meeting { table: asking.table,wanted: asking.path.named(asking.table),ask,mine,theirs,checks: &[],
            keeps: self.hash.kind == JoinKind::Left,waiting: pairing })
    }

    /// Whether several threads can read the left side and join its rows, which
    /// needs all of the right side's: is that worth it?
    fn divides(&self,engine:&Execution,probe:Option<&Probe>) -> Result<bool,SqlError> {
        let db = engine.engine;
        if !self.hash.portable(db,self.after) || self.left.helpers(engine,self.policy) == 0 { return Ok(false); }
        let Some(probe) = probe else { return Ok(true); };
        self.lookups.hashes(db,probe,self.left.at_least(engine)?)
    }

    /// Joins the rows of `left` to `pairing`. None when there are no threads for it.
    fn shared(&self,outer:&[Value],left:&Reading,pairing:&Pairing,share:Share) -> Result<Option<Met>,SqlError> {
        let (after,skip) = (self.after,self.skip);
        let all = std::sync::Mutex::new(Met::default());
        let done = (share.rows)(left.table,&left.path,&|e: &Execution,turn: &Turn,emit: Emit| {
            let mut met = Met::default();
            left.each(e,None,&mut |row| {
                if turn.over() { return Ok(false); }
                pairing.pair(e,outer,row,&mut met,&mut |r| if admits(e,after,skip,r)? { emit(r) } else { Ok(true) })
            })?;
            all.lock().map_err(|_| no_transaction())?.add(met);
            Ok(())
        })?;
        if !done { return Ok(None); }
        Ok(Some(all.into_inner().map_err(|_| no_transaction())?))
    }
}

/// Terms that are tested when a step has joined, which read the joined rows as
/// if they followed `skip` others. An index can look for what they ask of the
/// right side of an inner join.
#[derive(Clone,Copy,Default)]
struct Also<'t> {
    terms: &'t [&'t Bound],
    skip: usize,
}

/// Index lookups of the right side's rows, by values of the left's.
struct Probe<'a> {
    table: &'a Table,
    parts: Vec<access::Led<'a>>,
    system: u8,
}

impl Probe<'_> {
    /// What reads the rows of each of the `parts`.
    fn getters<'t>(&self, tx: &'t store::Txn) -> Result<Vec<store::Getter<'t>>,SqlError> {
        self.parts.iter().map(|(table,_,_)| tx.getter(table.oid)).collect()
    }

    /// `wanted` is empty or says which of the right side's columns matter.
    fn find(&self, db: &Engine, tx: &store::Txn, getters: &mut [store::Getter], left: &[Value], wanted: &[bool],
        mut found: impl FnMut(partitions::Spot,Row) -> Result<(),SqlError>) -> Result<(),SqlError> {
        for ((table,index,asked),getter) in self.parts.iter().zip(getters) {
            let Some(values) = access::wanted_key(asked,left) else { continue; };
            let key = btree::Bound::Included(&values);
            tx.range(index.oid,key,key,btree::Direction::Forward,|_,tid| {
                db.check_cancel()?;
                let mut row = access::fetch_with(getter,table,tid,wanted)?;
                system_columns::extend(tx,table,self.system,tid,&mut row)?;
                found((table.oid,tid),row)?;
                Ok(true)
            })?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Step {
    kind: JoinKind,
    right: Source,
    left_width: usize,
    right_width: usize,
    on: Option<Bound>,
    pairs: Vec<(Bound, Bound, bool)>,
    /// The sides that have a presence slot, in the order [`Scope::mark`] added them.
    marks: Vec<Side>,
    /// What else has to hold for a row to be of use, but isn't tested here:
    /// computing it can fail. It only leads to the rows worth comparing.
    hints: Vec<Bound>,
    /// Whether `right` was bound without the left side, as that of a RIGHT or
    /// FULL JOIN is, whatever `kind` is simplified to.
    alone: bool,
}

/// An input of a join.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Side { Left, Right }

fn sides(b: &Bound,width: usize) -> u8 {
    if let Kind::Column(i) | Kind::WireColumn(i,_) = b.kind { return if i < width { 1 } else { 2 }; }
    if let Kind::Stable(..) = b.kind { return 0; }
    b.children().iter().fold(0,|mask,c| mask | sides(c,width))
}

impl Step {
    fn bind(engine: &Engine, scope: &mut Scope, outer: Option<&Scope>, rhs: Scope, right: Source, join: &sql::Join) -> Result<Step, SqlError> {
        let mut step = Step {
            kind: join.kind, right, left_width: scope.columns.len(),
            right_width: rhs.columns.len(), on: None, pairs: Vec::new(), marks: Vec::new(), hints: Vec::new(),
            alone: matches!(join.kind, JoinKind::Right | JoinKind::Full),
        };
        let left = scope.visible.clone();
        let right: Vec<usize> = rhs.visible.iter().map(|i| i.saturating_add(step.left_width)).collect();
        let before: Vec<String> = scope.names.keys().cloned().collect();
        let added: Vec<String> = rhs.names.keys().cloned().collect();
        scope.append(rhs)?;
        step.merge(engine, scope, outer, &left, &right, join)?;
        // The presence slots follow the merged USING columns.
        for (side, padded, names) in [
            (Side::Left, matches!(join.kind, JoinKind::Right | JoinKind::Full), &before),
            (Side::Right, matches!(join.kind, JoinKind::Left | JoinKind::Full), &added),
        ] {
            if padded && scope.mark(names) { step.marks.push(side); }
        }
        Ok(step)
    }

    /// Whether the right side has rows of its own for each row on the left.
    fn lateral(&self) -> bool { !self.alone && self.right.lateral() }

    /// Bind the join condition and, for USING, the columns it merges.
    fn merge(&mut self, engine: &Engine, scope: &mut Scope, outer: Option<&Scope>, left: &[usize], right: &[usize],
        join: &sql::Join) -> Result<(), SqlError> {
        let step = self;
        let names: Vec<String> = match &join.condition {
            JoinCondition::Cross => return Ok(()),
            JoinCondition::On(e) => {
                let mut on_scope = scope.clone();
                on_scope.enclose(outer, None);
                let mut binder = Binder::query(engine, Some(&on_scope), "JOIN conditions");
                let b = binder.bind(e)?;
                step.on = Some(binder.require_bool(b, "JOIN/ON")?);
                let (left,own) = (step.left_width,scope.columns.len());
                quals::arrange(engine,&mut step.on,own,&|| vec![0,left],quals::Place::On(join.kind));
                if join.kind == JoinKind::Full && !access::terms(step.on.as_ref()).iter().any(|b| match &b.kind {
                    Kind::Const(Value::Bool(_)) => true,
                    Kind::Cmp(bind::CmpOp::Eq,a,b) => {
                        let x = sides(a,step.left_width);
                        let y = sides(b,step.left_width);
                        (x == 1 && y == 2) || (x == 2 && y == 1)
                    }
                    _ => false,
                }) {
                    return Err(SqlError::new("0A000","FULL JOIN is only supported with merge-joinable or hash-joinable join conditions".to_string()));
                }
                return Ok(());
            }
            JoinCondition::Using(ids) => ids.iter().map(|id| id.name.clone()).collect(),
            JoinCondition::Natural => {
                let mut names = Vec::new();
                for &i in left {
                    if let Some(c) = scope.columns.get(i) {
                        if right.iter().any(|&k| scope.columns.get(k).map_or(false, |r| r.name == c.name)) {
                            names.push(c.name.clone());
                        }
                    }
                }
                names
            }
        };
        let mut used = BTreeSet::new();
        let mut visible = Vec::new();
        for name in names {
            let a = scope.using(left, &name, "left")?;
            let b = scope.using(right, &name, "right")?;
            if !used.insert(a) {
                return Err(SqlError::new(codes::DUPLICATE_COLUMN,
                    format!("column name \"{}\" appears more than once in USING clause", name)));
            }
            used.insert(b);
            // These are this query's own columns, but the scope has no outer ones yet.
            let reach = engine.reach_now()?;
            let mut binder = Binder::query(engine,Some(scope), "JOIN/USING");
            let x = binder.column_at(a, join.table.name.position)?;
            let y = binder.column_at(b, join.table.name.position)?;
            engine.unreach(reach)?;
            let ty = bind::common_type(&[x.clone(), y.clone()], "JOIN/USING")?;
            // The column of one side stands for both if it has their type: with
            // the other's, a length of its own no longer holds.
            let same = x.ty == y.ty;
            let slot = match join.kind {
                JoinKind::Full => None,
                JoinKind::Right if y.ty == ty && (same || y.typmod == -1) => Some(b),
                JoinKind::Inner | JoinKind::Left if x.ty == ty && (same || x.typmod == -1) => Some(a),
                _ => None,
            };
            // The merged column can be a `char`, which ignores blanks at its
            // end. But `=` compares a `char` and a `text` as `text`.
            if ty == Type::Bpchar && !same {
                let (l,r) = binder.comparison_operands(x.clone(),y.clone(),"=",join.table.name.position)?;
                let equals = Bound::new(Kind::Cmp(bind::CmpOp::Eq,Box::new(l),Box::new(r)),Type::Bool,0);
                step.on = Some(match step.on.take() {
                    Some(on) => Bound::new(Kind::And(Box::new(on),Box::new(equals)),Type::Bool,0),
                    None => equals,
                });
            }
            step.pairs.push((binder.coerce_implicit(x, ty)?, binder.coerce_implicit(y, ty)?, slot.is_none()));
            match slot {
                Some(i) => visible.push(i),
                None => {
                    let domain = |i: usize| scope.columns.get(i).map_or(0,|c| c.domain);
                    let domain = if domain(a) == domain(b) { domain(a) } else { 0 };
                    visible.push(scope.columns.len());
                    scope.columns.push(Slot { wire: None, name, table: String::new(), ty, typmod: -1, origin: None, domain });
                }
            }
        }
        visible.extend(scope.visible.iter().copied().filter(|i| !used.contains(i)));
        scope.visible = visible;
        Ok(())
    }

    /// Direct equalities can drive the right relation. Keep the full
    /// join predicate for residuals, NULLs and USING projections. Columns of
    /// it that are equal to one value for all rows stand beside those of the
    /// left one: `u.site = 1 AND u.id = p.owner` is one key of `(site, id)`.
    fn probe<'a>(&self, engine: &'a Engine, also: Also) -> Result<Option<Probe<'a>>, SqlError> {
        if self.on.as_ref().map_or(false, Bound::can_call) && !engine.objects.functions.is_empty() { return Ok(None); }
        if !matches!(self.kind, JoinKind::Left | JoinKind::Inner) { return Ok(None); }
        let (table,who,system,only) = match &self.right {
            Source::Table(id,who,system,only) => (engine.input_table(*id)?,*who,*system,*only),
            _ => return Ok(None),
        };
        if engine.protected_as(table,who) { return Ok(None); }
        let mut pairs: Vec<_> = self.pairs.iter().map(|(a, b, _)| (a, b)).collect();
        for term in access::terms(self.on.as_ref()) {
            if let Kind::Cmp(bind::CmpOp::Eq, a, b) = &term.kind { pairs.push((a, b)); }
        }
        let mut asked = Vec::new();
        for (a, b) in pairs {
            let (Some(x), Some(y)) = (access::column(a), access::column(b)) else { continue; };
            let slot = x.min(y);
            if slot >= self.left_width { continue; }
            let Some(column) = x.max(y).checked_sub(self.left_width) else { continue; };
            if let Some(c) = table.columns.get(column) { asked.push(access::Asked { column,ty: c.ty,operand: access::Operand::Slot(slot) }); }
        }
        if !asked.is_empty() {
            let e = Execution::new(engine);
            let start = also.skip.saturating_add(self.left_width);
            let own = |n: usize| n.checked_sub(self.left_width);
            let beside = |n: usize| n.checked_sub(start);
            for t in access::terms(self.on.as_ref()) { asked.extend(access::fixed(&e,table,t,&own)); }
            if self.kind == JoinKind::Inner { for t in also.terms { asked.extend(access::fixed(&e,table,t,&beside)); } }
        }
        let partial = !asked.is_empty() && engine.leaves(table).iter().any(|t| t.indexes.iter().any(|x| x.extra.predicate.is_some()));
        let mut own = Vec::new();
        if partial {
            // What the table's own rows have to fulfil may allow a partial index.
            let mut add = |terms: &[&Bound],start: usize| {
                let places: Vec<usize> = (0..start.saturating_add(self.right_width)).map(|n| n.saturating_sub(start)).collect();
                for t in terms {
                    if !span(t).map_or(false,|(a,b)| a >= start && b < places.len()) { continue; }
                    let mut t = (*t).clone();
                    if relocate(&mut t,&places) { own.push(t); }
                }
            };
            add(&access::terms(self.on.as_ref()),self.left_width);
            if self.kind == JoinKind::Inner { add(also.terms,also.skip.saturating_add(self.left_width)); }
        }
        Ok(access::led(engine,table,&asked,&own,only).map(|parts| Probe { table,parts,system }))
    }

    /// The index to look for the right side's rows in, for about `left`
    /// rows. None if it is better to read all of them, or there is no other way.
    fn by_index<'a>(&self, db: &'a Engine, left: usize, also: Also) -> Result<Option<Probe<'a>>, SqlError> {
        let Some(p) = self.probe(db,also)? else { return Ok(None); };
        Ok(if self.hashes(db,&p,left)? { None } else { Some(p) })
    }

    /// How many rows the right side `other` has, if the join may be worth
    /// turning: few rows of `left` wait then for those of a large table.
    /// Where there are terms, only reading tells how many rows are left. That
    /// is in vain if there are too many.
    fn turns(&self, db: &Engine, left: &Reading, other: &Reading) -> Result<Option<usize>, SqlError> {
        if self.kind != JoinKind::Inner || !other.path.whole() || self.on.as_ref().is_some_and(Bound::can_call) { return Ok(None); }
        let about = |table: &Table| Ok::<usize,SqlError>(samples::size(db,table)?.unwrap_or(0));
        let (mine,size) = (about(left.table)?,about(other.table)?);
        let worth = if left.terms.is_empty() { size / PROBE } else { size.saturating_mul(PROBE) };
        if size < parallel::LARGE || mine > worth { return Ok(None); }
        let keys = equal(self.on.as_ref(),&self.pairs,&self.hints,self.left_width,self.left_width.saturating_add(self.right_width));
        Ok((!keys.is_empty() && keys.iter().all(|(a,b)| quiet(a) && quiet(b))).then_some(size))
    }

    /// Those of `after`, tested when it has joined, that only the right side
    /// has to pass, whose columns begin `from`. Of an inner join, it needs only
    /// the rows that can.
    fn beforehand<'t>(&self, after: &[&'t Bound], from: usize) -> Vec<&'t Bound> {
        if self.kind != JoinKind::Inner { return Vec::new(); }
        let to = from.saturating_add(self.right_width);
        after.iter().copied().filter(|t| span(t).is_some_and(|(a,b)| a >= from && b < to)).collect()
    }

    /// Whether other threads can join its rows and test `after` of them.
    fn portable(&self, db: &Engine, after: &[&Bound]) -> bool {
        self.pairs.iter().flat_map(|p| [&p.0,&p.1]).chain(&self.on).chain(&self.hints).chain(after.iter().copied()).all(|b| db.portable(b))
    }

    /// Whether reading the whole table once is less work than `probe` for
    /// each of `left` rows. The rows come in the same order either way.
    fn hashes(&self, db: &Engine, probe: &Probe, left: usize) -> Result<bool, SqlError> {
        if left < MANY { return Ok(false); }
        Ok(self.instead(db,probe)?.map_or(false,|rows| rows <= left.saturating_mul(PROBE)))
    }

    /// How many rows there are to read if the table is hashed instead of
    /// using `probe`. None if that isn't possible.
    fn instead(&self, db: &Engine, probe: &Probe) -> Result<Option<usize>, SqlError> {
        let [(table,_,_)] = probe.parts.as_slice() else { return Ok(None); };
        if self.on.as_ref().map_or(false,Bound::can_call) { return Ok(None); }
        let keys = equal(self.on.as_ref(),&self.pairs,&[],self.left_width,self.left_width.saturating_add(self.right_width));
        if keys.is_empty() || !keys.iter().all(|(a,b)| quiet(a) && quiet(b)) { return Ok(None); }
        samples::size(db,table)
    }

    /// Whether `probe`, which has found `read` rows for the first `done` of
    /// `all` rows, will find at least `size` more, as many as the table has:
    /// reading that once is less work then. The first rows may not be like the
    /// others, so a sample of the table has to say the same.
    fn finds_too_many(&self, db: &Engine, probe: &Probe, size: usize, read: usize, done: usize, all: usize) -> Result<bool, SqlError> {
        let [(table,index,asked)] = probe.parts.as_slice() else { return Ok(false); };
        let left = all.saturating_sub(done);
        if read.checked_div(done).unwrap_or(0).saturating_mul(left) < size { return Ok(false); }
        let each = samples::repeats(db,table,index,asked.len())?.and_then(|r| r.get(asked.len().saturating_sub(1)).copied());
        Ok(each.map_or(false,|each| each * left as f64 >= size as f64))
    }

    /// `wanted` says which columns of the joined rows matter.
    fn join(&self, engine: &Execution, outer: &[Value], left: &[Row], wanted: &[bool], also: Also) -> Result<Vec<Row>, SqlError> {
        let mut rows = Vec::new();
        self.pass_on(engine,outer,left,wanted,also,&mut |row| {
            engine.charge(row)?;
            rows.push(std::mem::take(row));
            Ok(true)
        })?;
        Ok(rows)
    }

    /// `join` with the rows one at a time.
    fn pass_on(&self, engine: &Execution, outer: &[Value], left: &[Row], wanted: &[bool], also: Also, emit: Emit) -> Result<bool, SqlError> {
        // A lateral function sees each left row before the join filter runs.
        if self.lateral() {
            for row in left {
                let mut context = row.clone();
                context.extend_from_slice(outer);
                // The rows of one row on the left are dropped after its join.
                let mark = engine.engine.memory.mark();
                let right = self.right.rows(engine, &context)?;
                engine.engine.memory.release(mark);
                if !self.execute(engine,outer,std::slice::from_ref(row),right,emit)? { return Ok(false); }
            }
            return Ok(true);
        }
        let end = self.left_width.saturating_add(self.right_width);
        let own = wanted.get(self.left_width..end).unwrap_or_default();
        match self.by_index(engine.engine,left.len(),also)? {
            Some(p) => self.look_up(engine,outer,&p,left,own,emit),
            None => {
                let sought = if matches!(self.kind,JoinKind::Left | JoinKind::Inner) { self.sought(engine,left,&self.right)? } else { Sought::default() };
                let keys = self.keys(engine,outer,left,&self.right)?;
                let right = match self.sifted(engine,outer,also,keys)? { Some(rows) => rows, None => self.right.rows_for(engine,outer,&sought,own)? };
                self.execute(engine,outer,left,right,emit)
            }
        }
    }

    /// The rows of a sub-query on the right side that have what the condition
    /// and `also` ask of it alone, and pass `keys`. None if it isn't one, or
    /// has to compute all of its rows for that.
    fn sifted(&self, engine: &Execution, outer: &[Value], also: Also, keys: Option<Vec<Bound>>) -> Result<Option<Vec<Row>>,SqlError> {
        if self.right.sieve(engine,outer).is_none() { return Ok(None); }
        let from = also.skip.saturating_add(self.left_width);
        let mut own = shown::apart(&self.beforehand(also.terms,from),from,self.right_width).0;
        if matches!(self.kind,JoinKind::Left | JoinKind::Inner) {
            own.extend(shown::apart(&self.one_sided().1,self.left_width,self.right_width).0);
        }
        own.extend(keys.into_iter().flatten());
        self.right.sifted(engine,outer,&own)
    }

    /// The columns of `source`, a sub-query on the right side, that have to be
    /// equal to something of the left side, if it can leave out the rows with
    /// other values before it groups or sorts them: `JOIN (SELECT page, max(at)
    /// FROM revisions GROUP BY page) r ON r.page = p.id`.
    fn links<'t>(&'t self, engine: &Execution, outer: &[Value], source: &Source) -> Vec<(&'t Bound,Bound)> {
        if !matches!(self.kind,JoinKind::Left | JoinKind::Inner) || self.on.as_ref().map_or(false,Bound::can_call) { return Vec::new(); }
        let Some(plan) = source.sieve(engine,outer) else { return Vec::new(); };
        equal(self.on.as_ref(),&self.pairs,&[],self.left_width,self.left_width.saturating_add(self.right_width)).into_iter().filter_map(|(a,b)| {
            if !quiet(a) || !in_list::keyed(a.ty,b.ty) { return None; }
            access::column(b)?;
            let mut theirs = b.clone();
            let mut places = vec![0; self.left_width];
            places.extend(0..self.right_width);
            if !relocate(&mut theirs,&places) { return None; }
            let test = Bound::new(Kind::Cmp(bind::CmpOp::Eq,Box::new(theirs.clone()),Box::new(Bound::new(Kind::Const(Value::Null),a.ty,0))),Type::Bool,0);
            plan.takes(&test).then_some((a,theirs))
        }).collect()
    }

    /// Of how many rows on the left at most the values are worth to be known
    /// before a sub-query on the right runs. None if it has no use for them.
    fn asks(&self, engine: &Execution, outer: &[Value], source: &Source) -> Option<usize> {
        if self.links(engine,outer,source).is_empty() { return None; }
        let size = source.size(engine);
        (size >= given::LEAST).then_some((size / given::SHARE).min(ASKED))
    }

    /// That the rows of the sub-query `source` on the right side have values
    /// that the rows `left` ask for. None if it has no use for that.
    fn keys(&self, engine: &Execution, outer: &[Value], left: &[Row], source: &Source) -> Result<Option<Vec<Bound>>,SqlError> {
        if self.asks(engine,outer,source).map_or(true,|most| left.len() > most) { return Ok(None); }
        let mut lists = Vec::new();
        for (a,theirs) in self.links(engine,outer,source) {
            let mut seen = std::collections::HashSet::new();
            let mut tests = Vec::new();
            for row in left {
                let v = eval(engine,a,row,&[])?;
                // It is equal to nothing.
                if v.is_null() { continue; }
                let mut key = Vec::new();
                catalog::encode_key_part(&v,&mut key);
                if !seen.insert(key) { continue; }
                tests.push(Bound::new(Kind::Cmp(bind::CmpOp::Eq,Box::new(theirs.clone()),Box::new(Bound::new(Kind::Const(v),a.ty,0))),Type::Bool,0));
            }
            lists.push(if tests.is_empty() { given::among(&[],Vec::new(),0) } else { in_list::list(tests,false,0) });
        }
        Ok(Some(lists))
    }

    /// Whether a stored left side can be read while the joined rows go on.
    /// The rows wanted of a catalog depend on all of the left side.
    fn streams(&self, db: &Engine) -> Result<bool, SqlError> {
        Ok(!self.lateral() && self.right.catalog(db)?.is_none() && !self.on.as_ref().map_or(false,Bound::writes_large))
    }

    /// The terms of the condition that read one side only: those of the left
    /// side, then those of the right one. They leave rows out before any are paired.
    fn one_sided(&self) -> (Vec<&Bound>,Vec<&Bound>) {
        let (mut left,mut right) = (Vec::new(),Vec::new());
        let end = self.left_width.saturating_add(self.right_width);
        for term in access::terms(self.on.as_ref()) {
            let Some((first,last)) = span(term).filter(|_| repeatable(term)) else { continue; };
            if last < self.left_width { left.push(term); }
            else if first >= self.left_width && last < end { right.push(term); }
        }
        (left,right)
    }

    /// Join each row of `left` to those that `probe` finds. An index whose
    /// first columns have few values finds far too many. Once it has given as
    /// many rows as the table has, the rest of `left` waits for one read of
    /// the whole table, so this never takes much more than the better way. It
    /// does so sooner if that many are sure to come and all of them are needed:
    /// an index with more columns has a key's rows in another order.
    fn look_up(&self, engine: &Execution, outer: &[Value], probe: &Probe, left: &[Row], wanted: &[bool], emit: Emit) -> Result<bool, SqlError> {
        let tx = engine.engine.tx()?;
        let (mut found,mut joined) = (Vec::new(),Vec::new());
        let own = self.one_sided().0;
        let mut getters = probe.getters(&tx)?;
        let (mut most,mut read) = (self.instead(engine.engine,probe)?.map(|rows| rows.max(MANY)),0usize);
        let sorted = probe.parts.iter().all(|(_,index,asked)| asked.len() == index.keys.len());
        let sooner = engine.need == query::Need::Any || engine.need == query::Need::All && sorted;
        let mut due = most.filter(|rows| sooner && *rows >= parallel::LARGE).map_or(usize::MAX,|rows| rows / TRIED);
        for (n,row) in left.iter().enumerate() {
            engine.engine.check_cancel()?;
            if read >= due {
                due = read.saturating_mul(2);
                if let Some(size) = most { if self.finds_too_many(engine.engine,probe,size,read,n,left.len())? { read = usize::MAX; } }
            }
            if most.is_some_and(|most| read > most) {
                if let Some(pairing) = self.hashed(engine,outer,wanted)? {
                    let mut met = Met::default();
                    for a in left.get(n..).unwrap_or_default() { if !pairing.pair(engine,outer,a,&mut met,emit)? { return Ok(false); } }
                    engine.engine.memory.sub(pairing.lookup.bytes);
                    return Ok(true);
                }
                most = None;
            }
            // What happens to a joined row can take a while and read more:
            // not while the index is being read.
            if admits(engine,&own,0,row)? {
                probe.find(engine.engine, &tx, &mut getters, row, wanted, |_, right| { found.push(right); Ok(()) })?;
            }
            read = read.saturating_add(found.len());
            let mut any = false;
            for right in found.drain(..) {
                joined.clear();
                joined.extend_from_slice(row);
                joined.extend(right);
                if self.combined(engine,outer,&mut joined,None)? {
                    any = true;
                    if !emit(&mut joined)? { return Ok(false); }
                }
            }
            if self.kind == JoinKind::Left && !any {
                if let Some(mut r) = self.padded(engine,outer,row,Side::Right)? { if !emit(&mut r)? { return Ok(false); } }
            }
        }
        Ok(true)
    }

    /// All rows of the right side, ready to be asked for. None if there isn't
    /// enough memory for them.
    fn hashed(&self, engine: &Execution, outer: &[Value], wanted: &[bool]) -> Result<Option<Pairing<'_>>, SqlError> {
        let mark = engine.engine.memory.mark();
        let all = match self.right.rows_for(engine,outer,&Sought::default(),wanted) {
            Ok(rows) => Pairing::with(engine,self,rows),
            Err(e) => Err(e),
        };
        match all {
            Ok(pairing) => Ok(Some(pairing)),
            Err(e) if e.code == "53200" => { engine.engine.memory.release(mark); Ok(None) }
            Err(e) => Err(e),
        }
    }

    /// What the rows `left` ask of `source`, a catalog table whose columns
    /// follow theirs. Rows without a match among `left` must not matter.
    fn sought(&self, engine: &Execution, left: &[Row], source: &Source) -> Result<Sought,SqlError> {
        let mut sought = Sought::default();
        let Some(table) = source.catalog(engine.engine)? else { return Ok(sought); };
        // With many rows most of the table is wanted anyway.
        if left.len() > MANY || self.on.as_ref().map_or(false,Bound::can_call) { return Ok(sought); }
        for (a,b) in equal(self.on.as_ref(),&self.pairs,&[],self.left_width,self.left_width.saturating_add(self.right_width)) {
            // A value that can't be computed might not be asked for.
            if !quiet(a) { continue; }
            let Some(at) = access::column(b).and_then(|n| n.checked_sub(self.left_width)) else { continue; };
            if !table.columns.get(at).map_or(false,|c| c.ty == b.ty) { continue; }
            let mut values = Vec::with_capacity(left.len());
            for row in left { values.push(eval(engine,a,row,&[])?); }
            sought.add(table,at,values);
        }
        Ok(sought)
    }

    /// A padded row has already failed the match test and only needs the merged
    /// and presence columns. `padded` is the side that is all NULLs.
    fn combine(&self, engine: &Execution, outer: &[Value], mut row: Row, padded: Option<Side>) -> Result<Option<Row>, SqlError> {
        Ok(self.combined(engine,outer,&mut row,padded)?.then_some(row))
    }

    /// `combine` in place. False if the row fails the test.
    fn combined(&self, engine: &Execution, outer: &[Value], row: &mut Row, padded: Option<Side>) -> Result<bool, SqlError> {
        if padded.is_none() {
            if let Some(on) = &self.on {
                let width = row.len();
                row.extend_from_slice(outer);
                if !holds(engine, on, row, &[])? { return Ok(false); }
                row.truncate(width);
            }
        }
        self.complete(engine,row,padded)
    }

    /// `combined` for a row that is known to pass ON.
    fn complete(&self, engine: &Execution, row: &mut Row, padded: Option<Side>) -> Result<bool, SqlError> {
        for (a, b, merge) in &self.pairs {
            let x = eval(engine, a, row, &[])?;
            let y = eval(engine, b, row, &[])?;
            if padded.is_none() && types::compare(&x, &y)? != Some(Ordering::Equal) { return Ok(false); }
            if *merge { row.push(if x.is_null() { y } else { x }); }
        }
        for side in &self.marks { row.push(Value::Bool(padded != Some(*side))); }
        Ok(true)
    }

    /// Join at most one row of each side.
    fn once(&self,e:&Execution,outer:&[Value],left:Option<Row>,right:Option<Row>) -> Result<Option<Row>,SqlError> {
        if let (Some(a),Some(b)) = (&left,&right) {
            let mut row = a.clone();
            row.extend_from_slice(b);
            if let Some(row) = self.combine(e,outer,row,None)? { return Ok(Some(row)); }
        }
        match (left,right) {
            (Some(a),_) if matches!(self.kind,JoinKind::Left | JoinKind::Full) => self.padded(e,outer,&a,Side::Right),
            (_,Some(b)) if matches!(self.kind,JoinKind::Right | JoinKind::Full) => self.padded(e,outer,&b,Side::Left),
            _ => Ok(None),
        }
    }

    /// A row that matches nothing, with NULLs for `side`.
    fn padded(&self,e:&Execution,outer:&[Value],row:&[Value],side:Side) -> Result<Option<Row>,SqlError> {
        let mut out = Vec::new();
        if side == Side::Left { out.resize(self.left_width,Value::Null); }
        out.extend_from_slice(row);
        if side == Side::Right { out.extend(std::iter::repeat(Value::Null).take(self.right_width)); }
        self.combine(e,outer,out,Some(side))
    }

    /// Join `left`, whose rows have `before` parts, to the right side.
    fn tracked(&self,e:&Execution,outer:&[Value],left:Tracked,before:usize,at:usize,load:Load,keep:Keep) -> Result<Tracked,SqlError> {
        let db = e.engine;
        let mut out = Vec::new();
        if self.lateral() {
            for one in left {
                let mut context = one.1.clone();
                context.extend_from_slice(outer);
                let mark = e.engine.memory.mark();
                let right = self.right.tracked(e,&context,at,None,load,keep)?;
                e.engine.memory.release(mark);
                self.paired(e,outer,vec![one],right,before,&mut out)?;
            }
            return Ok(out);
        }
        let stored = matches!(&self.right,Source::Table(id,..) if *id >= FIRST_USER);
        let probe = if stored { self.probe(db,Also::default())? } else { None };
        let Some(probe) = probe else {
            let right = self.right.tracked(e,outer,at,None,load,keep)?;
            self.paired(e,outer,left,right,before,&mut out)?;
            return Ok(out);
        };
        let tx = db.tx()?;
        let mut getters = probe.getters(&tx)?;
        for (parts,row) in &left {
            db.check_cancel()?;
            let start = out.len();
            probe.find(db,&tx,&mut getters,row,&[],|spot,right| {
                if !keep(at,&right)? { return Ok(()); }
                let mut joined = row.clone();
                joined.extend_from_slice(&right);
                if let Some(r) = self.combine(e,outer,joined,None)? {
                    e.charge(&r)?;
                    let mut p = parts.clone();
                    p.push(Some((Some(spot),right)));
                    out.push((p,r));
                }
                Ok(())
            })?;
            if out.len() == start && self.kind == JoinKind::Left {
                if let Some(r) = self.padded(e,outer,row,Side::Right)? {
                    let mut p = parts.clone();
                    p.push(None);
                    out.push((p,r));
                }
            }
        }
        Ok(out)
    }

    fn paired(&self,e:&Execution,outer:&[Value],left:Tracked,right:Tracked,before:usize,out:&mut Tracked) -> Result<(),SqlError> {
        let (rights,rows): (Vec<Vec<Part>>,Vec<Row>) = right.into_iter().unzip();
        let lookup = Lookup::new(e,self.on.as_ref(),&self.pairs,&self.hints,self.left_width,self.right_width,&rows)?;
        let mut key = Vec::new();
        let mut matched = vec![false; rows.len()];
        for (parts,row) in &left {
            e.engine.check_cancel()?;
            let mut found = false;
            for n in lookup.of(e,row,&mut key)? {
                let (Some(b),Some(more),Some(hit)) = (rows.get(n),rights.get(n),matched.get_mut(n)) else { continue; };
                e.engine.check_cancel()?;
                let mut joined = row.clone();
                joined.extend_from_slice(b);
                if let Some(r) = self.combine(e,outer,joined,None)? {
                    found = true;
                    *hit = true;
                    e.charge(&r)?;
                    let mut p = parts.clone();
                    p.extend(more.iter().cloned());
                    out.push((p,r));
                }
            }
            if !found && matches!(self.kind,JoinKind::Left | JoinKind::Full) {
                if let Some(r) = self.padded(e,outer,row,Side::Right)? {
                    let mut p = parts.clone();
                    p.extend(std::iter::repeat(None).take(self.right.leaves()));
                    out.push((p,r));
                }
            }
        }
        if matches!(self.kind,JoinKind::Right | JoinKind::Full) {
            for ((b,more),hit) in rows.iter().zip(rights).zip(matched) {
                if hit { continue; }
                if let Some(r) = self.padded(e,outer,b,Side::Left)? {
                    let mut p: Vec<Part> = Vec::new();
                    p.extend(std::iter::repeat(None).take(before));
                    p.extend(more);
                    out.push((p,r));
                }
            }
        }
        e.engine.memory.sub(lookup.bytes);
        Ok(())
    }

    /// Join rows that are all at hand.
    fn execute(&self, engine: &Execution, outer: &[Value], left: &[Row], right: Vec<Row>, emit: Emit) -> Result<bool, SqlError> {
        let pairing = Pairing::with(engine,self,right)?;
        let mut met = Met::default();
        for a in left { if !pairing.pair(engine,outer,a,&mut met,emit)? { return Ok(false); } }
        pairing.unmatched(engine,outer,&met,emit)
    }
}

/// Takes a row, which is in a buffer that is used again: what it wants to
/// hold on to, it has to take out. False when it needs no more of them.
pub(super) type Emit<'a> = &'a mut dyn FnMut(&mut Row) -> Result<bool,SqlError>;

/// Passes on the rows that come of one part of a table: that of the engine it gets.
pub(super) type Job<'a> = dyn Fn(&Execution,&Turn,Emit) -> Result<(),SqlError> + Sync + 'a;

/// Lets several threads do a job, each for a part of the table. Their rows
/// go where those of an [`Emit`] go. False if there are no threads for it,
/// and then nothing has happened.
pub(super) type Spread<'a> = dyn Fn(&Table,&access::Path,&Job) -> Result<bool,SqlError> + 'a;

/// Does all of a join by columns and what comes after it. False if that isn't
/// possible, and then nothing has happened.
pub(super) type Meet<'a> = dyn Fn(&Meeting) -> Result<bool,SqlError> + 'a;

/// What a join can have its caller do instead of getting row after row.
#[derive(Clone,Copy)]
pub(super) struct Share<'a> {
    pub rows: &'a Spread<'a>,
    pub columns: Option<&'a Meet<'a>>,
}

/// A join whose only condition is that two columns have the same whole
/// number. The rows of one side wait, those of a stored table ask for them.
#[derive(Clone,Copy)]
pub(super) struct Meeting<'a> {
    pub table: &'a Table,
    /// Which columns of the table matter, empty for all.
    pub wanted: &'a [bool],
    /// Its column with the number.
    pub ask: usize,
    /// Where the table's columns begin in a joined row, and where those of
    /// the rows that wait do.
    pub mine: usize,
    pub theirs: usize,
    /// Conditions on joined rows that nobody tests later.
    pub checks: &'a [&'a Bound],
    /// Whether a row that finds none is joined to NULLs.
    pub keeps: bool,
    waiting: &'a Pairing<'a>,
}

impl Meeting<'_> {
    /// How many rows wait.
    pub fn count(&self) -> usize { self.waiting.count() }

    /// How many columns they have.
    pub fn width(&self) -> usize { self.waiting.width() }

    /// The number of a row that waits. None if it is NULL.
    pub fn number(&self, n: usize) -> Option<i64> { self.waiting.number(n) }

    /// Where these rows have the column `slot` of the joined one.
    pub fn place(&self, slot: usize) -> Option<usize> { self.waiting.place(slot.checked_sub(self.theirs)?) }

    /// The value at such a place of a row that waits.
    #[inline]
    pub fn cell(&self, n: usize, place: usize) -> Option<&Value> { self.waiting.cell(n,place) }

    /// Writes a row that waits into a joined row.
    pub fn put(&self, n: usize, out: &mut Row) { self.waiting.write(n,out,self.theirs); }
}

/// One source's share of a joined row: where the row is stored, unless it
/// can't be locked, and its values. None where an outer join padded it.
pub(super) type Part = Option<(Option<partitions::Spot>,Row)>;

/// Joined rows and the parts that they are made of.
pub(super) type Tracked = Vec<(Vec<Part>,Row)>;

/// The rows of a table that the policies let through, by the place of its row
/// mark. The condition can drive the scan.
pub(super) type Load<'a> = &'a dyn Fn(usize,Option<&Bound>) -> Result<Vec<(partitions::Spot,Row)>,SqlError>;

/// Whether the policies let a row of that table through.
pub(super) type Keep<'a> = &'a dyn Fn(usize,&Row) -> Result<bool,SqlError>;

/// Tables below are the system catalogs, which have no stored rows.
pub(super) const FIRST_USER: u32 = 16384;

/// In which part of the written order's work another one has to do it, where
/// the order of the rows doesn't matter. What a join costs is only a guess,
/// and so is how many rows a filter leaves.
pub(super) const FREE: f64 = 0.75;

/// The same where the statement asks for no order, but people may be used to
/// the one that they see. Only a plan that is far too slow is worth another.
pub(super) const LOOSE: f64 = 0.2;

/// Up to how many rows of a join's left side choose the rows of a catalog.
const MANY: usize = 1000;

/// How many rows of a table can be read and hashed in the time that finding
/// one through an index takes.
const PROBE: usize = 4;

/// Which part of a table's rows an index has to find before it is asked
/// whether the others are better found by reading the table.
const TRIED: usize = 16;

/// How many rows of a join's left side say at most which rows a sub-query on
/// the right side has to compute.
const ASKED: usize = 10_000;

/// The name of a locking clause.
pub(super) fn strength(c: &sql::RowLock) -> &'static str {
    match c.strength { 0 => "FOR KEY SHARE", 1 => "FOR SHARE", 2 => "FOR NO KEY UPDATE", _ => "FOR UPDATE" }
}

/// Whether a locking clause is about this FROM entry.
fn applies(c: &sql::RowLock, r: &TableRef) -> bool {
    c.targets.is_empty() || c.targets.iter().any(|id| &id.name == r.alias.as_ref().unwrap_or(&r.name.name))
}

/// The locks that a query puts on everything in a subquery or view.
fn handed(locks: &[sql::RowLock], r: &TableRef) -> Vec<sql::RowLock> {
    locks.iter().filter(|c| applies(c,r)).map(|c| sql::RowLock { targets: Vec::new(), ..c.clone() }).collect()
}

/// Collect columns that aren't NULL in any row for which `b` is true.
pub(super) fn settled(b: &Bound, out: &mut BTreeSet<usize>) {
    match &b.kind {
        Kind::And(x,y) => { settled(x,out); settled(y,out); }
        Kind::Or(x,y) => {
            let (mut left,mut right) = (BTreeSet::new(),BTreeSet::new());
            settled(x,&mut left);
            settled(y,&mut right);
            out.extend(left.intersection(&right).copied());
        }
        Kind::IsNull { operand, negated: true } | Kind::IsBool { operand, value: Some(_), negated: false } => carried(operand,out),
        Kind::Not(x) => carried(x,out),
        Kind::InList { tests, .. } => if let Some(test) = tests.first() {
            // Each compares the same operand, on the left.
            if let Kind::Cmp(_,x,_) = &test.kind { carried(x,out); }
            else if let (Some((x,_)),Kind::InList { negated: false, .. }) = (crate::in_list::array(tests),&b.kind) { carried(x,out); }
        },
        Kind::Quantified { left, all: false, .. } => carried(left,out),
        _ => carried(b,out),
    }
}

/// Collect columns that make `b` NULL when they are.
fn carried(b: &Bound, out: &mut BTreeSet<usize>) {
    match &b.kind {
        Kind::Column(i) | Kind::WireColumn(i,_) => { out.insert(*i); }
        Kind::Cast { operand, .. } | Kind::Neg(operand) => carried(operand,out),
        Kind::Cmp(_,x,y) | Kind::Arith(_,x,y) | Kind::Like { operand: x, pattern: y, .. } => { carried(x,out); carried(y,out); }
        _ => {}
    }
}

#[derive(Debug,Clone,PartialEq)]
pub(super) struct RowMark {
    pub only: bool,
    pub system: u8,
    pub oid:u32,
    pub who:u32,
    pub mode:u8,
    pub how:u8,
}

/// Each comma-separated item has an independent ON namespace.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Input {
    first: Source,
    steps: Vec<Step>,
    /// How many columns its rows have.
    pub(super) width: usize,
    /// Whether it is a parenthesized join that reads the rows left of it.
    lateral: bool,
}

impl Input {
    /// The rows of a query, which reads nothing around it.
    pub(super) fn derived(plan: query::Plan) -> Input {
        let width = plan.targets.len();
        Input { first: Source::Derived(Box::new(plan)),steps: Vec::new(),width,lateral: false }
    }

    /// Whether this is one table and nothing joined to it.
    pub(super) fn stored(&self) -> bool { self.steps.is_empty() && matches!(self.first,Source::Table(..)) }

    /// Whether this is one source that can be read backwards, with no join.
    pub(super) fn backward(&self) -> bool {
        self.steps.is_empty() && match &self.first {
            Source::Derived(plan) | Source::Lateral(plan) => plan.backward(),
            _ => true,
        }
    }

    pub fn access(&self,db:&Engine) -> Result<(),SqlError> {
        for src in std::iter::once(&self.first).chain(self.steps.iter().map(|s|&s.right)) {
            if let Source::Nested(input) = src { input.access(db)?; }
            let read = match src {
                Source::Table(id,_,_,only) => Some((id,*only)),
                Source::Sample(s,_) => Some((&s.table,s.only)),
                _ => None,
            };
            if let Some((id,only)) = read {
                if *id >= 16384 {
                    let table = db.input_table(*id)?;
                    for t in db.below(table,only) { db.tx()?.relation(t.oid,locks::ACCESS,locks::WAIT,&t.name)?; }
                }
            }
        }
        Ok(())
    }

    /// The joined row that `parts` make, after some of them were replaced by
    /// the rows' newer versions. None when they don't join any more.
    /// `left` is the row of the inputs before it with `outer`, for a first
    /// source that is lateral.
    pub fn rejoin(&self,e:&Execution,outer:&[Value],left:&[Value],parts:&[Part]) -> Result<Option<Row>,SqlError> {
        let n = self.first.leaves();
        let mut row = self.first.again(e,if self.first.lateral() { left } else { outer },parts.get(..n).ok_or_else(no_transaction)?)?;
        let mut rest = parts.get(n..).ok_or_else(no_transaction)?;
        for step in &self.steps {
            let n = step.right.leaves();
            let now = rest.get(..n).ok_or_else(no_transaction)?;
            rest = rest.get(n..).ok_or_else(no_transaction)?;
            let right = if step.lateral() {
                let mut context = row.clone().unwrap_or_else(|| vec![Value::Null; step.left_width]);
                context.extend_from_slice(outer);
                step.right.again(e,&context,now)?
            } else { step.right.again(e,outer,now)? };
            row = step.once(e,outer,row,right)?;
        }
        Ok(row)
    }

    /// The joined rows as ordinary execution finds them, each with the parts
    /// it is made of. `first` is the place of the first of them among the
    /// query's row marks. `around` is what the first source reads if it is
    /// lateral, `outer` what everything else does.
    fn tracked(&self,e:&Execution,outer:&[Value],around:&[Value],first:usize,filter:Option<&Bound>,load:Load,keep:Keep) -> Result<Tracked,SqlError> {
        // Without a row that WHERE drops, an outer join could make another.
        let filter = filter.filter(|_| !self.steps.iter().any(|s| matches!(s.kind,JoinKind::Right | JoinKind::Full)));
        let mut done = self.first.tracked(e,around,first,filter,load,keep)?;
        let mut before = self.first.leaves();
        for step in &self.steps {
            done = step.tracked(e,outer,done,before,first.saturating_add(before),load,keep)?;
            before = before.saturating_add(step.right.leaves());
        }
        Ok(done)
    }

    /// How many parts a row of it has.
    pub fn leaves(&self) -> usize {
        self.steps.iter().fold(self.first.leaves(),|n,s| n.saturating_add(s.right.leaves()))
    }

    /// Turn outer joins into simpler ones where a padded row can't get through,
    /// because `held` has columns that aren't NULL in any row that does.
    pub fn reduce(&mut self,mut held:BTreeSet<usize>) {
        for step in self.steps.iter_mut().rev() {
            let (left,end) = (step.left_width,step.left_width.saturating_add(step.right_width));
            let (on_left,on_right) = (held.iter().any(|&i| i < left),held.iter().any(|&i| i >= left && i < end));
            step.kind = match step.kind {
                JoinKind::Left if on_right => JoinKind::Inner,
                JoinKind::Right if on_left => JoinKind::Inner,
                JoinKind::Full if on_left && on_right => JoinKind::Inner,
                JoinKind::Full if on_left => JoinKind::Left,
                JoinKind::Full if on_right => JoinKind::Right,
                kind => kind,
            };
            let mut matched = BTreeSet::new();
            if let Some(on) = &step.on { settled(on,&mut matched); }
            for (a,b,_) in &step.pairs { carried(a,&mut matched); carried(b,&mut matched); }
            let mut right: BTreeSet<usize> = held.iter().copied().collect();
            if matches!(step.kind,JoinKind::Inner | JoinKind::Left) { right.extend(matched.iter().copied()); }
            if matches!(step.kind,JoinKind::Inner | JoinKind::Right) { held.extend(matched); }
            held.retain(|&i| i < left);
            if let Source::Nested(input) = &mut step.right {
                input.reduce(right.into_iter().filter(|&i| i < end).filter_map(|i| i.checked_sub(left)).collect());
            }
        }
        if let Source::Nested(input) = &mut self.first { input.reduce(held); }
    }

    /// What the locking clauses do to each part of a row, in the order of
    /// `leaves`. `padded` is whether an outer join around it can leave it out.
    pub fn marks(&self,db:&Engine,item:&sql::FromItem,clauses:&[sql::RowLock],padded:bool,out:&mut Vec<RowMark>)
        -> Result<(),SqlError> {
        // `bind_from` has put parentheses around a join with a LATERAL item.
        if let (Source::Nested(input),true,false) = (&self.first,self.steps.is_empty(),item.joins.is_empty()) {
            return input.marks(db,item,clauses,padded,out);
        }
        let sources = std::iter::once(&self.first).chain(self.steps.iter().map(|s|&s.right));
        let refs = std::iter::once(&item.first).chain(item.joins.iter().map(|j|&j.table));
        for (n,(src,r)) in sources.zip(refs).enumerate() {
            let own = n.checked_sub(1).and_then(|i| self.steps.get(i)).map_or(false,|s| matches!(s.kind,JoinKind::Left | JoinKind::Full));
            let padded = padded || own || self.steps.iter().skip(n).any(|s| matches!(s.kind,JoinKind::Right | JoinKind::Full));
            let alias = r.alias.as_ref().unwrap_or(&r.name.name);
            let named = clauses.iter().find_map(|c| c.targets.iter().find(|id| &id.name == alias).map(|id| (c,id)));
            let refuse = |what:&str| named.map_or(Ok(()),|(c,id)|
                Err(SqlError::at("0A000",format!("{} cannot be applied to {}",strength(c),what),id.position)));
            if let (Source::Nested(input),Some(item)) = (src,&r.nested) {
                if r.alias.is_some() { refuse("a join")?; }
                input.marks(db,item,clauses,padded,out)?;
                continue;
            }
            // The parser writes `(a JOIN b) j` as a subquery, with its star where the join begins.
            let join = r.derived.as_ref().map_or(false,|s| matches!(s.items.as_slice(),
                [SelectItem::Wildcard { position }] if *position == r.name.position));
            if join { refuse("a join")?; }
            let wanted: Vec<&sql::RowLock> = clauses.iter().filter(|c| applies(c,r)).collect();
            let lockable = match src {
                Source::Function(_) => { refuse("a function")?; false }
                Source::Cte(_) | Source::Changed(_) => { refuse("a WITH query")?; false }
                Source::Transition(_) => { refuse("a named tuplestore")?; false }
                Source::Nested(_) => false,
                _ => !wanted.is_empty(),
            };
            if let (true,true,Some(c)) = (lockable,padded,wanted.iter().max_by_key(|c| c.strength)) {
                return Err(SqlError::new("0A000",format!("{} cannot be applied to the nullable side of an outer join",strength(c))));
            }
            let mut mark = RowMark { oid:0,who:0,mode:0,how:locks::WAIT,system:0,only:false };
            match src {
                Source::Derived(plan) | Source::Lateral(plan) if plan.pulled => { out.extend(plan.marks.iter().cloned()); continue; }
                Source::Sequence(oid) if lockable => {
                    return Err(SqlError::new("42809",format!("cannot lock rows in sequence \"{}\"",db.reg_name(2205,*oid))));
                }
                Source::Prior(..) | Source::Before(..) if lockable => {
                    return Err(SqlError::new("0A000","row locking of a table that the same statement writes is not supported".to_string()));
                }
                Source::Table(..) | Source::Sample(..) => {
                    let (oid,who,system,only) = match src {
                        Source::Table(oid,who,system,only) => (oid,who,system,only),
                        Source::Sample(s,_) => (&s.table,&s.who,&s.system,&s.only),
                        _ => return Err(no_transaction()),
                    };
                    if lockable && db.overlaps(*oid)? {
                        return Err(SqlError::new("0A000","row locking of a table that the same statement writes is not supported".to_string()));
                    }
                    let t = db.input_table(*oid)?;
                    if lockable {
                        db.table_right_as(*who,t,"update",&[])?;
                        if t.view.is_some() {
                            return Err(SqlError::new("42809",format!("cannot lock rows in materialized view \"{}\"",t.name)));
                        }
                    }
                    if *oid >= FIRST_USER {
                        mark = RowMark { oid:*oid,who:*who,mode:0,how:locks::WAIT,system:*system,only:*only };
                        for c in &wanted {
                            mark.mode = mark.mode.max(match c.strength {
                                0 => locks::KEY_SHARE, 1 => locks::SHARE, 2 => locks::NO_KEY, _ => locks::UPDATE,
                            });
                            if c.nowait { mark.how = locks::NOWAIT; }
                            else if c.skip && mark.how == locks::WAIT { mark.how = locks::SKIP; }
                        }
                    }
                }
                _ => {}
            }
            out.push(mark);
        }
        Ok(())
    }

    pub fn plain(&self) -> bool {
        self.steps.is_empty() && matches!(self.first,Source::Table(..) | Source::Cte(_))
    }

    /// `generate_series` if this is nothing else.
    pub fn series(&self) -> Option<&srf::Function> {
        match &self.first { Source::Function(f) if self.steps.is_empty() => f.only_series(), _ => None }
    }

    pub fn simple_cte(&self) -> Option<usize> {
        if self.steps.is_empty() {
            if let Source::Cte(id) = self.first { return Some(id); }
        }
        None
    }


    /// DML projections bind against an existing target. They never scan
    /// this input, so no additional SELECT or view expansion is needed.
    pub fn target(table:&Table,who:u32,system:u8) -> Self {
        let system = if system_columns::carried(table,system) { system } else { 0 };
        Self { first:Source::Table(table.oid,who,system,false), steps:Vec::new(),width:0,lateral:false }
    }

    /// What the first source's rows carry of the system columns.
    pub fn system_columns(&self) -> u8 {
        match &self.first { Source::Table(_,_,system,_) => *system, _ => 0 }
    }

    pub fn principal(&self) -> Option<u32> {
        match &self.first { Source::Table(_,who,..) => Some(*who), _ => None }
    }

    /// Whether one of its queries may compute what nobody reads. Looks at the
    /// first level only, for it is asked for each statement.
    pub fn computes(&self) -> bool {
        self.sources().any(|s| match s {
            Source::Derived(plan) | Source::Lateral(plan) => plan.computes(),
            Source::Nested(input) => input.computes(),
            _ => false,
        })
    }

    /// Whether it holds a query, or names one of a WITH list.
    pub fn queries(&self) -> bool {
        self.sources().any(|s| match s {
            Source::Derived(_) | Source::Lateral(_) | Source::Cte(_) => true,
            Source::Nested(input) => input.queries(),
            _ => false,
        })
    }

    fn sources(&self) -> impl Iterator<Item = &Source> { std::iter::once(&self.first).chain(self.steps.iter().map(|s| &s.right)) }

    /// Marks what its first source reads of the items before it.
    pub fn reads_left(&self, left: &mut [bool]) -> bool { !self.first.lateral() || self.first.reads_around(left) }

    /// Whether reading its rows changes nothing.
    pub fn idle(&self, db: &Engine) -> bool {
        self.sources().all(|s| match s {
            Source::Derived(plan) | Source::Lateral(plan) => plan.idle(db),
            Source::Nested(input) => input.idle(db),
            Source::Function(_) | Source::Changed(_) | Source::Sequence(_) => false,
            _ => true,
        })
    }

    /// Marks what it reads of the row around the query, where the items before
    /// it have `before` columns. See [`query::unread`].
    pub fn reads_around(&self, before: usize, around: &mut [bool]) -> bool {
        self.steps.iter().all(|s| {
            let all = s.pairs.iter().flat_map(|p| [&p.0,&p.1]).chain(&s.on).chain(&s.hints).collect();
            query::unread::mark_beyond(all,s.left_width.saturating_add(s.right_width),around)
        }) && std::iter::once((before,self.first.lateral(),&self.first)).chain(self.steps.iter().map(|s| (s.left_width,s.lateral(),&s.right))).all(|(left,lateral,s)| {
            if !lateral { return s.reads_around(around); }
            let mut all = vec![false; left];
            all.extend_from_slice(around);
            if !s.reads_around(&mut all) { return false; }
            for (to,from) in around.iter_mut().zip(all.into_iter().skip(left)) { *to |= from; }
            true
        })
    }

    /// The columns that are asked of each source, if `read` are those that the
    /// query reads of the whole.
    fn asked(&self, mut read: Vec<bool>) -> Vec<Vec<bool>> {
        read.resize(self.width,true);
        for s in &self.steps {
            let end = s.left_width.saturating_add(s.right_width);
            let plain = s.pairs.iter().flat_map(|p| [&p.0,&p.1]).chain(&s.on).chain(&s.hints)
                .all(|b| query::unread::mark_deep(b,read.get_mut(..end).unwrap_or_default()));
            if !plain { read.fill(true); }
            if !s.lateral() { continue; }
            if let Some(left) = read.get_mut(..s.left_width) { if !s.right.reads_around(left) { left.fill(true); } }
        }
        let first = self.steps.first().map_or(self.width,|s| s.left_width);
        std::iter::once((0,first)).chain(self.steps.iter().map(|s| (s.left_width,s.right_width)))
            .map(|(at,width)| read.get(at..at.saturating_add(width)).map_or_else(|| vec![true; width],|own| own.to_vec())).collect()
    }

    /// Stop its queries from computing what isn't in `read`.
    pub fn leave_out(&mut self, db: &Engine, read: Vec<bool>) {
        if !self.queries() { return; }
        let asked = self.asked(read);
        for (source,own) in std::iter::once(&mut self.first).chain(self.steps.iter_mut().map(|s| &mut s.right)).zip(asked) {
            match source {
                Source::Derived(plan) | Source::Lateral(plan) => plan.shorten(db,&own),
                Source::Nested(input) => input.leave_out(db,own),
                _ => {}
            }
        }
    }

    /// Looks for the places that name a `WITH` query.
    pub fn find(&self, found: &mut query::unread::Found, read: Vec<bool>) {
        for (source,own) in self.sources().zip(self.asked(read)) {
            match source {
                Source::Cte(id) if *id == found.id => found.add(&own),
                Source::Derived(plan) | Source::Lateral(plan) => plan.find(found),
                Source::Nested(input) => input.find(found,own),
                _ => {}
            }
        }
    }

    pub fn projection(&mut self) -> Option<&mut query::Plan> {
        if self.steps.is_empty() {
            if let Source::Derived(p) = &mut self.first { return Some(p); }
        }
        None
    }
    /// About how many rows it reads of its largest table.
    pub fn size(&self, engine: &Execution) -> usize { self.sources().map(|s| s.size(engine)).max().unwrap_or(0) }

    /// The one table this reads, and whether without its partitions.
    pub fn base<'a>(&self, engine: &'a Engine) -> Result<Option<(&'a Table,bool)>, SqlError> {
        if self.steps.is_empty() {
            if let Source::Table(id,_,_,only) = &self.first { return Ok(Some((engine.input_table(*id)?,*only))); }
        }
        Ok(None)
    }

    /// Whether it has the same rows for every outer row of the statement.
    pub fn steady(&self, e: &Execution) -> bool {
        self.first.steady(e) && self.steps.iter().all(|s| {
            let width = s.left_width.saturating_add(s.right_width);
            s.right.steady(e) && s.on.as_ref().map_or(true,|on| correlated::local(on,width))
                && s.pairs.iter().all(|(a,b,_)| correlated::local(a,width) && correlated::local(b,width))
        })
    }

    /// The same for the rows around it. See [`query::answers`].
    pub fn lasting(&self, e: &Execution, ctes: &mut Vec<usize>) -> bool {
        self.sources().all(|s| s.lasting(e,ctes)) && self.steps.iter().all(|s| {
            s.pairs.iter().flat_map(|p| [&p.0,&p.1]).chain(&s.on).chain(&s.hints).all(|b| query::answers::lasting(e,b,ctes))
        })
    }

    pub fn predicates(&self) -> Vec<(&Bound, usize)> {
        let mut result = Vec::new();
        for step in &self.steps {
            if let Some(on) = &step.on {
                result.push((on, step.left_width.saturating_add(step.right_width)));
            }
        }
        result
    }
}

/// Whether a parenthesized join may read the rows left of it: it holds a
/// LATERAL subquery, or a function whose arguments can name something outside
/// it. The parser bounds how deep it nests.
fn has_lateral(item: &sql::FromItem) -> bool {
    let mut own = BTreeSet::new();
    range_names(item,&mut own);
    reads_outside(item,&own)
}

/// The names by which the tables inside `item` are known.
fn range_names<'a>(item: &'a sql::FromItem, out: &mut BTreeSet<&'a str>) {
    for r in std::iter::once(&item.first).chain(item.joins.iter().map(|j| &j.table)) {
        match &r.nested {
            Some(nested) => range_names(nested,out),
            None => { out.insert(r.alias.as_deref().unwrap_or(&r.name.name)); }
        }
    }
}

fn reads_outside(item: &sql::FromItem, own: &BTreeSet<&str>) -> bool {
    std::iter::once(&item.first).chain(item.joins.iter().map(|j| &j.table)).any(|r|
        r.lateral && r.derived.is_some() || r.nested.as_deref().is_some_and(|n| reads_outside(n,own))
            || r.function.iter().map(|f| &f.0).chain(r.rows_from.iter()).any(|call| names_outside(call,own)))
}

/// Whether `call` has a column reference that no name in `own` qualifies, or a
/// subquery, which may hold one.
fn names_outside(call: &sql::Expr, own: &BTreeSet<&str>) -> bool {
    let mut call = call.clone();
    let mut pending = vec![&mut call];
    let mut queries = Vec::new();
    while let Some(e) = pending.pop() {
        if let ExprKind::Column { table, .. } = &e.kind {
            if !table.as_deref().is_some_and(|t| own.contains(t)) { return true; }
        }
        views::children(e,&mut pending,&mut queries);
        if !queries.is_empty() { return true; }
    }
    false
}

/// The right side of a RIGHT or FULL join, which LATERAL can't let read the
/// left side. `context` holds that left side, `left`, to tell the error.
fn bind_preserved(engine: &Engine, r: &TableRef, left: &Scope, outer: Option<&Scope>, context: &Scope)
    -> Result<(Scope, Source), SqlError> {
    let mut alone = Scope { plan_depth: left.plan_depth, ctes: left.ctes.clone(), ..Scope::default() };
    alone.enclose(outer,None);
    alone.locks = context.locks.clone();
    Source::bind(engine,r,&alone).map_err(|e| {
        if e.code != "42P01" || Source::bind(engine,r,context).is_err() { return e; }
        // The table is there, on the left, so it isn't missing.
        let message = e.message.replace("missing FROM-clause", "invalid reference to FROM-clause");
        let mut refused = SqlError { code: codes::INVALID_COLUMN_REFERENCE, message, ..e };
        refused.detail = Some("The combining JOIN type must be INNER or LEFT for a LATERAL reference.".to_string());
        refused.hint = None;
        refused
    })
}

pub(super) fn bind_from(engine: &Engine, env: &Scope, from: &[sql::FromItem], outer: Option<&Scope>) -> Result<(Scope, Vec<Input>), SqlError> {
    let mut scope = Scope::default();
    scope.plan_depth = env.plan_depth;
    scope.ctes = env.ctes.clone();
    let mut inputs = Vec::new();
    for item in from {
        // Each item copies the names before it, so thousands take a while.
        engine.check_cancel()?;
        // A LATERAL item of a join sees the FROM items before the join too. Bound
        // as one parenthesized join, it runs for each of their rows.
        let wrapped;
        let item = if !scope.columns.is_empty() && !item.joins.is_empty() && has_lateral(item) {
            let first = TableRef { sample: None, column_types: Vec::new(), item_columns: Vec::new(), lateral: false, rows_from: Vec::new(),
                function: None, derived: None, nested: Some(Box::new(item.clone())), name: item.first.name.clone(), alias: None,
                columns: Vec::new(), system_columns: item.first.system_columns, known: Vec::new(), only: false };
            wrapped = sql::FromItem { first, joins: Vec::new() };
            &wrapped
        } else { item };
        let mut context = scope.clone();
        context.enclose(outer,None);
        context.locks = env.locks.clone();
        let (mut local, first) = Source::bind(engine, &item.first, &context)?;
        local.plan_depth = env.plan_depth;
        local.ctes = env.ctes.clone();
        for (real, alias) in &scope.aliased { local.hidden.insert(real.clone(), (alias.clone(), false)); }
        for name in scope.names.keys() { local.hidden.insert(name.clone(), (name.clone(), false)); }
        let mut steps = Vec::new();
        for join in &item.joins {
            engine.check_cancel()?;
            let mut context = local.clone();
            context.enclose(outer,None);
            context.locks = env.locks.clone();
            let (rhs, right) = if matches!(join.kind,JoinKind::Right | JoinKind::Full) {
                bind_preserved(engine,&join.table,&local,outer,&context)?
            } else { Source::bind(engine, &join.table, &context)? };
            steps.push(Step::bind(engine, &mut local, outer, rhs, right, join)?);
        }
        let width = local.columns.len();
        scope.append(local)?;
        inputs.push(Input { first, steps, width, lateral: false });
    }
    Ok((scope, inputs))
}

/// Whether a call only computes a value from its arguments: the operators,
/// and functions that joins often use.
fn computes(name: &str) -> bool {
    !name.starts_with('#') && !name.chars().any(|c| c.is_alphanumeric() || c == '_')
        || matches!(name,"abs" | "btrim" | "ceil" | "date_part" | "date_trunc" | "extract" | "floor" | "left" | "ltrim" | "md5" | "mod"
            | "replace" | "right" | "round" | "rtrim" | "split_part" | "substr" | "substring" | "to_char" | "trunc")
}

/// Whether `b` always gives the same value for the same row. Computing it can fail.
pub(super) fn repeatable(b: &Bound) -> bool { repeatable_with(b,&|_| false) }

/// The same if the parts that `given` names are.
pub(super) fn repeatable_with(b: &Bound, given: &dyn Fn(&Bound) -> bool) -> bool {
    if given(b) { return true; }
    let fits = match &b.kind {
        Kind::NumericLiteral(_) | Kind::Arith(..) | Kind::Neg(_) | Kind::Concat(..) | Kind::Case { .. } | Kind::Coalesce(_)
        | Kind::NullIf { .. } | Kind::Extreme { .. } | Kind::Like { .. } | Kind::Cmp(..) | Kind::Distinct { .. } | Kind::And(..) | Kind::Or(..)
        | Kind::Not(_) | Kind::IsNull { .. } | Kind::IsBool { .. } | Kind::InList { .. }
        | Kind::Func(bind::Func::Lower | bind::Func::Upper | bind::Func::Length | bind::Func::Abs | bind::Func::Builtin(_),_) => true,
        Kind::Cast { operand, .. } => !matches!(operand.ty,Type::Named(_)) && !matches!(b.ty,Type::Named(_)),
        Kind::Call(name,_) if computes(name) || name == crate::in_list::ANY => true,
        Kind::Const(_) | Kind::Param(_) | Kind::Column(_) | Kind::WireColumn(..) | Kind::Stable(..) => return true,
        _ => false,
    };
    fits && b.children().into_iter().all(|c| repeatable_with(c,given))
}

/// Whether `b` can be evaluated early, on rows the statement would otherwise
/// have dropped: it always gives the same value, and it cannot fail.
pub(super) fn quiet(b: &Bound) -> bool {
    let fits = match &b.kind {
        Kind::Const(_) | Kind::Param(_) | Kind::Column(_) | Kind::WireColumn(..) | Kind::Cmp(..) | Kind::Distinct { .. }
        | Kind::And(..) | Kind::Or(..) | Kind::Not(_) | Kind::IsNull { .. } | Kind::IsBool { .. } | Kind::InList { .. } => true,
        Kind::Stable(..) => return true,
        Kind::Call(name,_) if name == crate::in_list::ANY => true,
        Kind::Cast { operand, .. } => matches!((operand.ty,b.ty),
            (Type::Int2,Type::Int4 | Type::Int8) | (Type::Int4,Type::Int8) | (Type::Varchar | Type::Bpchar,Type::Text)),
        _ => false,
    };
    fits && b.children().into_iter().all(quiet)
}

/// The first and the last column that `b` reads itself.
fn span(b: &Bound) -> Option<(usize,usize)> {
    if let Kind::Column(i) | Kind::WireColumn(i,_) = b.kind { return Some((i,i)); }
    // It has its value already, whatever that was computed from.
    if let Kind::Stable(..) = b.kind { return None; }
    b.children().into_iter().filter_map(span).reduce(|x,y| (x.0.min(y.0),x.1.max(y.1)))
}

/// Whether terms that are evaluated early let `row` pass. One that fails
/// does, whatever the next ones say: a later join may drop the row, or else the
/// whole filter reports it.
fn may_pass(engine: &Execution, terms: &[&Bound], row: &[Value]) -> Result<bool,SqlError> {
    // Making a `tsvector` can give a NOTICE, which the whole filter then gives.
    let said = terms.iter().any(|t| matches!(&t.kind,Kind::Call(name,_) if crate::search::symbol(name).is_some())).then(|| engine.engine.notice_count());
    let passed = passes(engine,terms,row)?;
    if let Some(n) = said.filter(|_| passed) { engine.engine.forget_notices(n); }
    Ok(passed)
}

fn passes(engine: &Execution, terms: &[&Bound], row: &[Value]) -> Result<bool,SqlError> {
    for term in terms {
        match holds(engine,term,row,&[]) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) if correlated::final_error(&e) => return Err(e),
            Err(_) => return Ok(true),
        }
    }
    Ok(true)
}

/// The first column of each relation of a FROM clause.
pub(super) fn starts(inputs: &[Input]) -> Vec<usize> {
    let mut found = Vec::new();
    let mut at = 0usize;
    for input in inputs {
        found.push(at);
        for s in &input.steps { found.push(at.saturating_add(s.left_width)); }
        at = at.saturating_add(input.width);
    }
    found
}

/// Whether every term can be true for `row`, read as if it followed `skip`
/// other columns.
fn admits(engine: &Execution, terms: &[&Bound], skip: usize, row: &[Value]) -> Result<bool,SqlError> {
    if terms.is_empty() { return Ok(true); }
    let mut shifted = Vec::new();
    if skip != 0 {
        shifted.resize(skip,Value::Null);
        shifted.extend_from_slice(row);
    }
    let row = if skip == 0 { row } else { &shifted };
    may_pass(engine,terms,row)
}

/// The rows for which every term can be true, each read as if it followed
/// `skip` other columns.
fn passing(engine: &Execution, rows: Vec<Row>, skip: usize, terms: &[&Bound]) -> Result<Vec<Row>,SqlError> {
    if terms.is_empty() { return Ok(rows); }
    let mut kept = Vec::new();
    for row in rows {
        engine.engine.check_cancel()?;
        if admits(engine,terms,skip,&row)? { kept.push(row); }
    }
    Ok(kept)
}

/// The rows of `inputs` side by side, after `ahead` columns that the caller
/// has not filled in yet. Parts of `filter` leave rows out as soon as their
/// columns are there; the caller still has to apply all of it.
pub(super) fn scan(engine: &Execution, inputs: &[Input], outer: &[Value], filter: Option<&Bound>, ahead: usize, wanted: Vec<bool>) -> Result<Vec<Row>, SqlError> {
    arranged(engine,inputs,outer,filter,ahead,wanted,None,None,None,None)
}

/// `scan` with the rows one at a time, some while the tables are being read.
/// `emit` must not call functions that could write. `free` if it needs all
/// rows and they may come in another order: in which part of the work.
pub(super) fn stream(engine: &Execution, inputs: &[Input], outer: &[Value], filter: Option<&Bound>, wanted: Vec<bool>, share: Option<Share>, free: Option<f64>, emit: Emit) -> Result<(), SqlError> {
    arranged(engine,inputs,outer,filter,0,wanted,share,free,None,Some(emit)).map(|_| ())
}

/// `stream` for some rows only of the table that `lead` begins with.
pub(super) fn stream_part(engine: &Execution, inputs: &[Input], outer: &[Value], filter: Option<&Bound>, wanted: Vec<bool>, lead: &sooner::Lead, tids: &[btree::Tid], emit: Emit) -> Result<(), SqlError> {
    arranged(engine,inputs,outer,filter,0,wanted,None,None,Some((lead,tids)),Some(emit)).map(|_| ())
}

/// The rows that don't go to `emit`: all or none.
fn arranged(engine: &Execution, inputs: &[Input], outer: &[Value], filter: Option<&Bound>, ahead: usize, mut wanted: Vec<bool>,
    share: Option<Share>, free: Option<f64>, lead: Option<(&sooner::Lead,&[btree::Tid])>, emit: Option<Emit>) -> Result<Vec<Row>, SqlError> {
    let need = match (&emit,free) {
        (None,_) => query::Need::All,
        (Some(_),Some(part)) if lead.is_none() => if part == FREE { query::Need::Any } else { query::Need::All },
        _ => query::Need::First,
    };
    let own;
    let engine = if engine.need == need { engine } else { own = engine.needing(need); &own };
    let total = inputs.iter().fold(ahead,|n,i| n.saturating_add(i.width));
    let tests = implied::tests(engine,inputs,filter,total,ahead,outer)?;
    // For a single table, the caller's own test of the filter comes right after.
    let alone = inputs.len() == 1 && inputs.iter().all(|i| i.steps.is_empty());
    let all = tests.all();
    let Some(found) = usable(engine,inputs,outer.is_empty() && lead.is_none(),&tests,&all,alone,ahead,total)? else { return Ok(Vec::new()); };
    let terms: Vec<&Bound> = found.iter().filter_map(|n| all.get(*n).copied()).collect();
    let mut start = ahead;
    for input in inputs {
        let end = start.saturating_add(input.width);
        if !wanted.get_mut(start..end).map_or(false,|own| input.reads(own)) { wanted = Vec::new(); }
        start = end;
    }
    let written: Vec<&Input> = inputs.iter().collect();
    let part = lead.map(|l| l.1);
    let apart = if emit.is_some() && lead.map_or(free.is_some(),|(l,_)| l.order.is_some()) { divided(engine.engine,inputs,alone,ahead) } else { None };
    let Arrangement { inputs,terms,order,checks } = arrangement(engine,inputs,terms,&apart,free.unwrap_or(FREE),lead.map(|l| l.0),ahead)?;
    let Some(order) = order else { return joined(engine,&written,outer,&terms,ahead,&wanted,share,part,emit); };
    let Moved { places,taken,terms: elsewhere } = moved_to(inputs,&order,&terms,ahead,total);
    let mut moved = vec![true; wanted.len()];
    for (&place,&read) in places.iter().zip(&wanted) {
        if let Some(m) = moved.get_mut(place) { *m = read; }
    }
    let elsewhere: Vec<&Bound> = elsewhere.iter().collect();
    let back = |row: &mut Row| {
        let mut back = Vec::with_capacity(total);
        for &place in &places {
            back.push(row.get_mut(place).map_or(Value::Null,|v| std::mem::replace(v,Value::Null)));
        }
        *row = back;
    };
    let Some(emit) = emit else {
        let mut rows = joined(engine,&taken,outer,&elsewhere,ahead,&moved,None,part,None)?;
        for row in &mut rows {
            engine.engine.check_cancel()?;
            back(row);
        }
        return Ok(rows);
    };
    // An ON condition on two tables that can fail is tested by nobody else.
    let told = match &apart { Some(a) => a.terms.iter().all(|t| quiet(t) || checks.iter().any(|c| c == t)), None => true };
    let place = |at: usize| places.iter().position(|p| *p == at);
    let meet = |m: &Meeting| match (share.and_then(|s| s.columns),place(m.mine),place(m.theirs)) {
        (Some(columns),Some(mine),Some(theirs)) if told => columns(&Meeting { mine,theirs,checks: &checks,..*m }),
        _ => Ok(false),
    };
    let spread = |table: &Table,path: &access::Path,job: &Job| match share {
        Some(share) => (share.rows)(table,path,&|e: &Execution,turn: &Turn,emit: Emit| job(e,turn,&mut |row| {
            back(row);
            if all_true(e,&checks,row)? { emit(row) } else { Ok(true) }
        })),
        None => Ok(false),
    };
    joined(engine,&taken,outer,&elsewhere,ahead,&moved,Some(Share { rows: &spread,columns: Some(&meet) }),part,Some(&mut |row| {
        back(row);
        if all_true(engine,&checks,row)? { emit(row) } else { Ok(true) }
    }))
}

/// Which of `all` the joins can test before the caller does, by number.
/// None if a condition that asks for no row says that there is none. `once` if
/// the query doesn't run for each row of another one.
fn usable(engine: &Execution, inputs: &[Input], once: bool, tests: &given::Tests, all: &[&Bound], alone: bool, ahead: usize, total: usize) -> Result<Option<Vec<usize>>,SqlError> {
    let mut found = Vec::new();
    // A term that has to wait may fail or do something for rows that a later
    // one would drop. Those that can't fail are worth it all the same.
    let mut waiting: Vec<(usize,usize)> = Vec::new();
    for (n,t) in all.iter().copied().enumerate() {
        let reach = span(t);
        // Nothing is read if a condition that asks for no row says so.
        if reach.is_none() && repeatable(t) && tests.sure(n) && matches!(holds(engine,t,&[],&[]),Ok(false)) { return Ok(None); }
        if alone && !quiet(t) { if reach.map_or(false,|(_,b)| b < ahead) { continue; } else { break; } }
        if !alone && !repeatable(t) && !(once && searched(engine,inputs,t,ahead)?) { waiting.push(reach.unwrap_or((ahead,total))); continue; }
        let Some((a,b)) = reach.filter(|(a,b)| *a >= ahead && *b < total) else { continue; };
        if quiet(t) || !waiting.iter().any(|(x,y)| *x <= b && a <= *y) { found.push(n); }
    }
    Ok(Some(found))
}

/// Whether `t` is a search, as `@@` is, that an index other than a btree finds
/// few rows for. A test like that can take long for each row. So it waits for
/// the joins to leave rows out, unless hardly any are read because of it.
fn searched(engine: &Execution, inputs: &[Input], t: &Bound, ahead: usize) -> Result<bool,SqlError> {
    if !matches!(&t.kind,Kind::Call(name,_) if methods::folds(name)) || !query::repeatable(t) { return Ok(false); }
    let Some((low,high)) = span(t) else { return Ok(false); };
    let mut start = ahead;
    for input in inputs {
        let end = start.saturating_add(input.width);
        if low >= end { start = end; continue; }
        if low < start || input.lateral { return Ok(false); }
        let mut source = &input.first;
        let mut from = start;
        let mut to = start.saturating_add(input.steps.first().map_or(input.width,|s| s.left_width));
        for s in &input.steps {
            let own = low >= start.saturating_add(s.left_width);
            // A later join could still turn its columns to NULL.
            if !matches!(s.kind,JoinKind::Inner) && (own || s.kind != JoinKind::Left) { return Ok(false); }
            if !own { continue; }
            source = &s.right;
            from = start.saturating_add(s.left_width);
            to = from.saturating_add(s.right_width);
        }
        let Source::Table(id,..) = source else { return Ok(false); };
        if low < from || high >= to || *id < FIRST_USER { return Ok(false); }
        let places: Vec<usize> = (0..to).map(|n| n.saturating_sub(from)).collect();
        let mut t = t.clone();
        return Ok(relocate(&mut t,&places) && access::Path::searches(engine,engine.engine.input_table(*id)?,&t)?);
    }
    Ok(false)
}

/// The tables of `inputs`, if they may be worth another order than the
/// written one. Only for a caller who doesn't mind the order of the rows.
fn divided<'a>(db: &Engine, inputs: &'a [Input], alone: bool, ahead: usize) -> Option<order::Apart<'a>> {
    if ahead == 0 && !alone { order::apart(db,inputs) } else { None }
}

/// What is joined, and how.
struct Arrangement<'a> {
    inputs: &'a [Input],
    terms: Vec<&'a Bound>,
    /// The order to join them in, if not the written one.
    order: Option<Vec<usize>>,
    /// The caller doesn't test the ON conditions again. Those on two tables
    /// are part of a join, and these others are tested at the end.
    checks: Vec<&'a Bound>,
}

fn arrangement<'a>(engine: &Execution, inputs: &'a [Input], terms: Vec<&'a Bound>, apart: &'a Option<order::Apart<'a>>, gain: f64, lead: Option<&sooner::Lead>, ahead: usize) -> Result<Arrangement<'a>,SqlError> {
    if let Some(a) = apart {
        let all: Vec<&Bound> = terms.iter().copied().chain(a.terms.iter().copied()).collect();
        let order = match lead { Some(l) => l.order.clone(),None => order::better(engine,&a.inputs,&all,gain)? };
        if let Some(order) = order {
            let checks = a.terms.iter().copied().filter(|t| within_one(&a.inputs,t)).collect();
            return Ok(Arrangement { inputs: &a.inputs,terms: all,order: Some(order),checks });
        }
    }
    let order = linked(inputs,&terms,ahead);
    Ok(Arrangement { inputs,terms,order,checks: Vec::new() })
}

/// Inputs in another order than the written one.
struct Moved<'a> {
    /// Where each column is meanwhile.
    places: Vec<usize>,
    taken: Vec<&'a Input>,
    /// The terms, which read the columns there.
    terms: Vec<Bound>,
}

fn moved_to<'a>(inputs: &'a [Input], order: &[usize], terms: &[&Bound], ahead: usize, total: usize) -> Moved<'a> {
    let mut places: Vec<usize> = (0..total).collect();
    let mut taken = Vec::new();
    let mut next = ahead;
    for &n in order {
        let Some(input) = inputs.get(n) else { continue; };
        let start = inputs.iter().take(n).fold(ahead,|n,i| n.saturating_add(i.width));
        for place in places.iter_mut().skip(start).take(input.width) {
            *place = next;
            next = next.saturating_add(1);
        }
        taken.push(input);
    }
    let terms = terms.iter().filter_map(|t| {
        let mut t = (*t).clone();
        relocate(&mut t,&places).then_some(t)
    }).collect();
    Moved { places,taken,terms }
}

fn all_true(engine: &Execution, terms: &[&Bound], row: &[Value]) -> Result<bool,SqlError> {
    for t in terms { if !holds(engine,t,row,&[])? { return Ok(false); } }
    Ok(true)
}

/// Whether `b` reads only one of `inputs`.
fn within_one(inputs: &[Input], b: &Bound) -> bool {
    let Some((low,high)) = span(b) else { return false; };
    let mut start = 0usize;
    for input in inputs {
        let end = start.saturating_add(input.width);
        if low < end { return low >= start && high < end; }
        start = end;
    }
    false
}

/// The order to join `inputs` in when the written one would pair all rows of
/// two inputs although another input has an equality with what is there:
/// `FROM a, b, c WHERE a.x = c.x AND c.y = b.y`. `None` for the written one.
fn linked(inputs: &[Input], terms: &[&Bound], ahead: usize) -> Option<Vec<usize>> {
    // What is lateral reads the inputs before it, at their places.
    if inputs.len() < 3 || inputs.iter().any(|i| i.first.lateral() || i.steps.iter().any(|s| s.lateral())) { return None; }
    let input_of = |b: &Bound| -> Option<usize> {
        let (low,high) = span(b)?;
        let mut end = ahead;
        for (n,input) in inputs.iter().enumerate() {
            let start = end;
            end = end.saturating_add(input.width);
            if low < end { return (low >= start && high < end).then_some(n); }
        }
        None
    };
    let mut links = Vec::new();
    for t in terms {
        if let Kind::Cmp(bind::CmpOp::Eq,a,b) = &t.kind {
            if let (true,Some(x),Some(y)) = (hashing::alike(a.ty,b.ty),input_of(a),input_of(b)) { links.push((x,y)); }
        }
    }
    let mut order = vec![0];
    while order.len() < inputs.len() {
        let mut next = None;
        for n in 0..inputs.len() {
            if order.contains(&n) { continue; }
            if links.iter().any(|&(x,y)| x == n && order.contains(&y) || y == n && order.contains(&x)) { next = Some(n); break; }
            if next.is_none() { next = Some(n); }
        }
        order.push(next?);
    }
    if order.iter().enumerate().all(|(i,&n)| i == n) { None } else { Some(order) }
}

/// Whether `b` says that two values are equal and computing them can fail.
fn hint(b: &Bound) -> bool {
    match &b.kind {
        Kind::Cmp(bind::CmpOp::Eq,x,y) => !quiet(b) && repeatable(x) && repeatable(y),
        _ => false,
    }
}

/// Make a `repeatable` expression read its columns at their new places.
/// False if it can't.
pub(super) fn relocate(b: &mut Bound, places: &[usize]) -> bool {
    match &mut b.kind {
        Kind::Stable(..) => true,
        Kind::Column(i) | Kind::WireColumn(i,_) => match places.get(*i) {
            Some(&place) => { *i = place; true }
            None => false,
        },
        _ => {
            for x in inherit::inner(b) { if !relocate(x,places) { return false; } }
            true
        }
    }
}

/// A term and the first and the last column that it reads.
type Placed<'a> = (&'a Bound,usize,usize);

/// The terms of a filter that no input has been able to test yet.
struct Terms<'a> {
    terms: Vec<Placed<'a>>,
    hints: Vec<Placed<'a>>,
}

/// What becomes possible with one more input.
struct Ready<'a> {
    terms: Vec<Placed<'a>>,
    /// Those of them that read more inputs than the new one and can fail. A
    /// join condition must not fail for rows that a later term drops.
    shaky: Vec<&'a Bound>,
    /// For [`Step::hints`].
    guides: Vec<Bound>,
}

impl<'a> Terms<'a> {
    fn new(terms: &[&'a Bound]) -> Terms<'a> {
        let (mut plain,mut hints) = (Vec::new(),Vec::new());
        for t in terms {
            let Some((a,b)) = span(t) else { continue; };
            if hint(t) { hints.push((*t,a,b)); } else { plain.push((*t,a,b)); }
        }
        Terms { terms: plain,hints }
    }

    /// The new input has the columns from `left` to before `width`.
    fn ready(&mut self,left: usize,width: usize) -> Ready<'a> {
        let mut terms: Vec<Placed> = self.terms.iter().filter(|t| t.2 < width).copied().collect();
        self.terms.retain(|t| t.2 >= width);
        terms.extend(self.hints.iter().filter(|t| t.1 >= left && t.2 < width).copied());
        let shaky = terms.iter().filter(|t| t.1 < left && !quiet(t.0)).map(|t| t.0).collect();
        let guides = self.hints.iter().filter(|t| t.1 < left && t.2 < width).map(|t| t.0.clone()).collect();
        self.hints.retain(|t| t.2 >= width);
        Ready { terms,shaky,guides }
    }
}

impl Input {
    fn inner(&self,terms:&[Placed],right:Source,left:usize,own:bool) -> Step {
        let on = terms.iter().filter(|t| (own || t.1 < left) && quiet(t.0)).map(|t| t.0.clone())
            .reduce(|a,b| Bound::new(Kind::And(Box::new(a),Box::new(b)),Type::Bool,0));
        Step { kind:JoinKind::Inner,right,left_width:left,right_width:self.width,on,pairs:Vec::new(),marks:Vec::new(),hints:Vec::new(),alone:false }
    }

    /// The join of the `left` columns before it to this input, whose rows the
    /// caller has.
    fn paired_up(&self,terms:&[Placed],guides:Vec<Bound>,left:usize) -> Step {
        let mut step = self.inner(terms,Source::Cte(0),left,false);
        step.hints = guides;
        step
    }

    /// The same by index lookups, which test everything there is.
    fn looked_up(&self,terms:&[Placed],left:usize) -> Option<Step> {
        match &self.first {
            Source::Table(id,who,system,only) if self.steps.is_empty() => Some(self.inner(terms,Source::Table(*id,*who,*system,*only),left,true)),
            _ => None,
        }
    }
}

/// The join of an input to what is there before it.
struct Joint<'a> {
    /// With the rows of the input at hand.
    step: Step,
    /// The same by index lookups, if the input is one table.
    lookups: Option<Step>,
    terms: Vec<Placed<'a>>,
    /// See [`Ready::shaky`].
    shaky: Vec<&'a Bound>,
}

impl<'a> Joint<'a> {
    fn of(input: &Input, ready: Ready<'a>, left: usize) -> Joint<'a> {
        let Ready { terms,shaky,guides } = ready;
        Joint { step: input.paired_up(&terms,guides,left),lookups: input.looked_up(&terms,left),terms,shaky }
    }

    /// See [`Step::by_index`].
    fn by_index<'e>(&self, db: &'e Engine, rows: usize) -> Result<Option<Probe<'e>>,SqlError> {
        self.lookups.as_ref().map_or(Ok(None),|l| l.by_index(db,rows,Also::default()))
    }

    /// The terms on the new input alone, which it is read with.
    fn own(&self) -> Vec<Placed<'a>> { self.terms.iter().filter(|t| t.1 >= self.step.left_width).copied().collect() }

    /// What is left to test after index lookups.
    fn unsure(&self) -> Vec<&'a Bound> { self.terms.iter().filter(|t| !quiet(t.0)).map(|t| t.0).collect() }
}

/// Whether [`chained`] can join `inputs`, but for index lookups.
fn chains(db: &Engine, inputs: &[&Input], ahead: usize) -> Result<bool,SqlError> {
    let Some((source,others)) = inputs.split_first() else { return Ok(false); };
    if ahead != 0 || others.is_empty() || !source.steps.is_empty() || !source.first.is_stored() { return Ok(false); }
    for input in others { if input.first.lateral() || input.first.catalog(db)?.is_some() { return Ok(false); } }
    Ok(true)
}

/// The joins of [`chained`], for about `rows` rows of the first of `inputs`.
/// `terms` are those without its own. None if index lookups might be better
/// for a join after the first.
fn chain<'t,'i>(engine: &Execution, inputs: &[&'i Input], terms: &mut Terms<'t>, rows: usize) -> Result<Option<Vec<(&'i Input,Joint<'t>)>>,SqlError> {
    let db = engine.engine;
    let mut joints: Vec<(&'i Input,Joint<'t>)> = Vec::new();
    let mut left = inputs.first().map_or(0,|i| i.width);
    for input in inputs.iter().copied().skip(1) {
        let width = left.saturating_add(input.width);
        let joint = Joint::of(input,terms.ready(left,width),left);
        if !joints.is_empty() && joint.by_index(db,rows)?.is_some() { return Ok(None); }
        // It needs the rows before it to know which of its own to compute.
        if input.steps.is_empty() && joint.step.asks(engine,&[],&input.first).is_some_and(|most| rows <= most) { return Ok(None); }
        joints.push((input,joint));
        left = width;
    }
    Ok(Some(joints))
}

/// `joined` where the first input is a stored table: its rows go through the
/// joins as they are read. False, and nothing has happened, if that isn't
/// possible, or if index lookups might be better for a join after the first.
fn chained(engine: &Execution, inputs: &[&Input], outer: &[Value], terms: &[&Bound], ahead: usize, wanted: &[bool],
    share: Option<Share>, part: sooner::Part, emit: Emit) -> Result<bool, SqlError> {
    let db = engine.engine;
    let Some(source) = inputs.first() else { return Ok(false); };
    if !chains(db,inputs,ahead)? { return Ok(false); }
    let mut terms = Terms::new(terms);
    let first: Vec<&Bound> = terms.ready(0,source.width).terms.iter().map(|t| t.0).collect();
    let (mut table,policy) = source.first.reading(engine,&first,source.width,0,wanted.get(..source.width).unwrap_or_default(),share.is_some() && part.is_none())?;
    if let Some(tids) = part { table.part(tids); }
    let Some(joints) = chain(engine,inputs,&mut terms,table.at_least(engine)?)? else { return Ok(false); };
    let theirs = |step: &Step| wanted.get(step.left_width..step.left_width.saturating_add(step.right_width)).unwrap_or_default();
    let right = |input: &Input,joint: &Joint,gate: &Gate| -> Result<Held,SqlError> {
        let (step,own) = (&joint.step,joint.own());
        if input.steps.is_empty() && input.first.is_stored() {
            let own: Vec<&Bound> = own.iter().map(|t| t.0).collect();
            let (table,policy) = input.first.reading(engine,&own,input.width,step.left_width,theirs(step),true)?;
            return Held::read(engine,gate,&table,policy.as_ref());
        }
        Held::all(engine,gate,input.narrowed(engine,outer,own,step.left_width,Sought::default(),theirs(step))?)
    };
    let Some(((input,joint),later)) = joints.split_first() else { return Ok(false); };
    let mut stages = Vec::new();
    for (input,joint) in later {
        let pairing = Pairing::new(engine,&joint.step,theirs(&joint.step),&|gate| right(input,joint,gate))?;
        stages.push(Stage { pairing,after: joint.shaky.clone(),skip: 0 });
    }
    let (step,unsure) = (&joint.step,joint.unsure());
    let other = if input.steps.is_empty() && input.first.is_stored() {
        let own: Vec<&Bound> = joint.own().iter().map(|t| t.0).collect();
        Some(input.first.reading(engine,&own,input.width,step.left_width,theirs(step),share.is_some())?)
    } else { None };
    let flow = Flow { left:&table,other:other.as_ref(),policy:policy.as_ref(),hash:step,lookups:joint.lookups.as_ref().unwrap_or(step),first:joint.lookups.is_none(),
        right:&|gate| right(input,joint,gate),wanted:theirs(step),after:&joint.shaky,verify:&unsure,skip:0 };
    flow.through(engine,outer,&stages,share,emit)?;
    Ok(true)
}

/// `scan` in the order given, with the `terms` that are `repeatable` and read
/// only columns of `inputs`. With `emit`, the rows go there one at a time,
/// and they may be those for a `part` of the first table's.
fn joined(engine: &Execution, inputs: &[&Input], outer: &[Value], terms: &[&Bound], ahead: usize, wanted: &[bool],
    share: Option<Share>, part: sooner::Part, mut emit: Option<Emit>) -> Result<Vec<Row>, SqlError> {
    if let Some(emit) = emit.as_mut() {
        if chained(engine,inputs,outer,terms,ahead,wanted,share,part,&mut **emit)? { return Ok(Vec::new()); }
    }
    let mut terms = Terms::new(terms);
    let mut rows = vec![vec![Value::Null; ahead]];
    let mut left = ahead;
    for (i, input) in inputs.iter().enumerate() {
        let width = left.saturating_add(input.width);
        let mut last = if i.saturating_add(1) == inputs.len() { emit.take() } else { None };
        let ready = terms.ready(left,width);
        // Functions on the right of a comma can reference earlier inputs.
        if input.first.lateral() && (i > 0 || !outer.is_empty()) {
            let all: Vec<&Bound> = ready.terms.iter().map(|t| t.0).chain(&ready.guides).collect();
            let mut product = Vec::new();
            for a in &rows {
                let mut context = a.get(ahead..).unwrap_or_default().to_vec();
                context.extend_from_slice(outer);
                let mark = engine.engine.memory.mark();
                let mut part = input.first.rows(engine,&context)?;
                for step in &input.steps {
                    part = step.join(engine, outer, &part, &[], Also::default())?;
                }
                engine.engine.memory.release(mark);
                for b in part {
                    let mut row = a.clone();
                    row.extend(b);
                    if let Some(emit) = last.as_mut() {
                        if admits(engine,&all,0,&row)? && !emit(&mut row)? { return Ok(Vec::new()); }
                        continue;
                    }
                    engine.charge(&row)?;
                    product.push(row);
                }
            }
            rows = passing(engine,product,0,&all)?;
            left = width;
            continue;
        }
        if i == 0 && ahead == 0 {
            if let Some(emit) = last {
                input.each(engine,outer,ready.terms,0,Sought::default(),wanted.get(..width).unwrap_or_default(),share,part,emit)?;
                return Ok(Vec::new());
            } else {
                let own = wanted.get(..width).unwrap_or_default();
                if part.is_some() {
                    input.each(engine,outer,ready.terms,0,Sought::default(),own,None,part,&mut |row| {
                        engine.charge(row)?;
                        rows.push(std::mem::take(row));
                        Ok(true)
                    })?;
                } else { rows = input.narrowed(engine,outer,ready.terms,0,Sought::default(),own)?; }
            }
            left = width;
            continue;
        }
        let joint = Joint::of(input,ready,left);
        let (step,shaky) = (&joint.step,&joint.shaky);
        let own_wanted = wanted.get(left..width).unwrap_or_default();
        if let Some(lookups) = joint.lookups.as_ref().filter(|_| i > 0) {
            if lookups.by_index(engine.engine,rows.len(),Also::default())?.is_some() {
                let unsure = joint.unsure();
                if let Some(emit) = last.as_mut() {
                    lookups.pass_on(engine,outer,&rows,wanted,Also::default(),&mut |row| if admits(engine,&unsure,0,row)? { emit(row) } else { Ok(true) })?;
                    return Ok(Vec::new());
                }
                rows = passing(engine,lookups.join(engine,outer,&rows,wanted,Also::default())?,0,&unsure)?;
                left = width;
                continue;
            }
        }
        let chosen = input.steps.iter().all(|s| matches!(s.kind,JoinKind::Inner | JoinKind::Left));
        let sought = if chosen { step.sought(engine,&rows,&input.first)? } else { Sought::default() };
        let keys = if input.steps.is_empty() { step.keys(engine,outer,&rows,&input.first)? } else { None };
        let part = match keys {
            None => input.narrowed(engine,outer,joint.own(),left,sought,own_wanted)?,
            Some(keys) => {
                let own: Vec<&Bound> = joint.own().iter().map(|t| t.0).collect();
                let own: Vec<Bound> = shown::apart(&own,left,input.width).0.into_iter().chain(keys).collect();
                let part = match input.first.sifted(engine,outer,&own)? { Some(rows) => rows, None => input.first.rows(engine,outer)? };
                passing(engine,part,left,&joint.own().iter().map(|t| t.0).collect::<Vec<_>>())?
            }
        };
        if let Some(emit) = last.as_mut() {
            step.execute(engine,outer,&rows,part,&mut |row| if admits(engine,shaky,0,row)? { emit(row) } else { Ok(true) })?;
            return Ok(Vec::new());
        }
        let mut next = Vec::new();
        step.execute(engine,outer,&rows,part,&mut |row| {
            if admits(engine,shaky,0,row)? {
                engine.charge(row)?;
                next.push(std::mem::take(row));
            }
            Ok(true)
        })?;
        rows = next;
        left = width;
    }
    // Nothing in FROM is one row.
    if let Some(emit) = emit { for row in &mut rows { emit(row)?; } }
    Ok(rows)
}
