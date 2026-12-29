//! MERGE: a source-driven join with the target, then one action per joined
//! row. Each action kind the command names is an ordinary INSERT, UPDATE or
//! DELETE queue (`trigger::Events`), so triggers, constraints, indexes,
//! generated columns, row security and view rewriting are those statements'.
//!
//! All rows are decided (and existing ones locked) against the statement's
//! snapshot before any is written, as `modify` does for UPDATE and DELETE.

use super::*;
use sql::{Merge, MergeAction, MergeMatch};
use partitions::Spot;
use trigger::Events;

/// Slots of the three action kinds, in BEFORE STATEMENT order.
const INSERT: usize = 0;
const UPDATE: usize = 1;
const DELETE: usize = 2;
const COMMANDS: [&str; 3] = ["INSERT", "UPDATE", "DELETE"];

enum Action {
    /// The whole tuple, with defaults.
    Insert(Vec<Bound>),
    Update(Vec<(usize,Bound)>),
    Delete,
    Nothing,
}

impl Action {
    fn kind(&self) -> Option<usize> {
        match self {
            Action::Insert(_) => Some(INSERT),
            Action::Update(_) => Some(UPDATE),
            Action::Delete => Some(DELETE),
            Action::Nothing => None,
        }
    }
}

struct Clause {
    matched: MergeMatch,
    condition: Option<Bound>,
    action: Action,
}

/// Bound expressions all read one row layout: the target's columns, then
/// the source's, with NULLs for the side that a row lacks.
struct MergePlan {
    table: Table,
    /// Source columns.
    width: usize,
    inputs: Vec<join::Input>,
    on: Bound,
    clauses: Vec<Clause>,
    /// Reads the layout above followed by `merge_action()`.
    projection: Option<query::Plan>,
    /// Columns named by INSERT and by UPDATE actions, for column triggers.
    written: [Vec<String>;2],
    /// What the target's columns and then the source's are called.
    names: Vec<join::shown::Name>,
}

impl MergePlan {
    fn uses(&self, kind: usize) -> bool { self.clauses.iter().any(|c|c.action.kind() == Some(kind)) }

    fn has_source_clause(&self) -> bool {
        self.clauses.iter().any(|c|c.matched == MergeMatch::NotMatchedBySource && c.action.kind().is_some())
    }

    /// Every expression that reads a row before the write.
    fn reads(&self) -> Vec<&Bound> {
        let mut list = vec![&self.on];
        for c in &self.clauses {
            list.extend(c.condition.iter());
            match &c.action {
                Action::Insert(values) => list.extend(values.iter()),
                Action::Update(set) => list.extend(set.iter().map(|(_,b)|b)),
                _ => {}
            }
        }
        list
    }
}

/// A decided edit, applied after every row has been decided.
struct Edit {
    kind: usize,
    tid: Option<Spot>,
    old: Option<Row>,
    new: Option<Row>,
    /// The source columns and the action's name, for RETURNING.
    extra: Row,
    /// See [`trigger::Viewed`].
    under: Option<Row>,
}

/// How to find the target rows that a source row may match: by an index in
/// each table that holds such rows.
struct Lookup {
    /// The table and the index, as OIDs and as EXPLAIN names them, and what
    /// the index's first columns have to be.
    parts: Vec<(u32,u32,String,Vec<access::Asked>)>,
}

/// The mutable state of one MERGE's decision pass.
#[derive(Default)]
struct State {
    /// Target rows seen so far.
    targets: Vec<(Option<Spot>,Row)>,
    /// For those that have one: the row of a view below. See [`trigger::Viewed`].
    under: BTreeMap<usize,Row>,
    /// Targets an action already changes.
    touched: BTreeSet<usize>,
    /// Targets that had their action after they left the join.
    left: BTreeSet<usize>,
    edits: Vec<Edit>,
    using: [Option<policies::Filter>;3],
    select: Option<policies::Filter>,
}

pub(super) fn second_time() -> SqlError {
    let mut e = SqlError::new("21000","MERGE command cannot affect row a second time".to_string());
    e.hint = Some("Ensure that not more than one source row matches any one target row.".to_string());
    e
}

fn layout(target: &[Value], source: &[Value]) -> Row {
    let mut row = target.to_vec();
    row.extend_from_slice(source);
    row
}

impl Engine {
    fn merge_target(&self, s: &Merge) -> Result<&Table,SqlError> {
        let name = &s.table.name;
        let refused = |kind: &str| SqlError::new("0A000",format!("cannot execute MERGE on relation \"{}\"",name.name))
            .with_detail(format!("This operation is not supported for {}.",kind));
        if self.objects.sequences.contains_key(&namespace::key(self.resolve_schema(name),&name.name)) {
            return Err(refused("sequences"));
        }
        if self.lookup(name)?.view.as_ref().map_or(false,|v|v.materialized) { return Err(refused("materialized views")); }
        let table = self.writable(name)?;
        if self.has_rules(table.oid) {
            return Err(SqlError::new("0A000",format!("cannot execute MERGE on relation \"{}\"",name.name))
                .with_detail("MERGE is not supported for relations with rules.".to_string()));
        }
        Ok(table)
    }

    fn bind_merge(&self, s: &Merge) -> Result<MergePlan,SqlError> {
        let table = self.merge_target(s)?;
        let mut done = Vec::new();
        for clause in &s.clauses {
            if done.contains(&clause.matched) {
                return Err(SqlError::new("42601","unreachable WHEN clause specified after unconditional WHEN clause".to_string()));
            }
            if clause.condition.is_none() { done.push(clause.matched); }
        }
        let width = table.columns.len();
        // MERGE's join carries no system columns of its target.
        let mut full = Scope::table(table,&sql::TableRef { system_columns:0, ..s.table.clone() })?;
        // Of two relations that may not be read, PostgreSQL names the target.
        let (source,inputs) = join::bind_from(self,&Scope::default(),&s.from,None).map_err(|e| {
            if e.code != "42501" { return e; }
            self.table_right(table,"select",&[]).err().unwrap_or(e)
        })?;
        let name = s.table.alias.as_ref().unwrap_or(&table.name);
        if source.names.contains_key(name) {
            return Err(SqlError::new("42712",format!("name \"{}\" specified more than once",name))
                .with_detail("The name is used both as MERGE target table and data source.".to_string()));
        }
        let source_width = source.columns.len();
        let source_visible: Vec<usize> = source.visible.iter().map(|i|i.saturating_add(width)).collect();
        full.append(source)?;
        let mut binder = Binder::query(self,Some(&full),"JOIN conditions");
        let on = binder.bind(&s.on)?;
        let mut on = binder.require_bool(on,"JOIN/ON")?;
        quals::order(self,&mut on,full.columns.len(),&|| vec![0,width],quals::Place::On(sql::JoinKind::Inner));
        access::fold(self,&mut on);
        // NOT MATCHED sees only the source, NOT MATCHED BY SOURCE only the target.
        let source_only = full.without(0..width);
        let target_only = full.without(width..full.columns.len());
        let mut clauses = Vec::new();
        let mut written = [Vec::new(),Vec::new()];
        for clause in &s.clauses {
            let scope = match clause.matched {
                MergeMatch::Matched => &full,
                MergeMatch::NotMatchedByTarget => &source_only,
                MergeMatch::NotMatchedBySource => &target_only,
            };
            let condition = match &clause.condition {
                Some(e) => {
                    let mut binder = Binder::query(self,Some(scope),"MERGE WHEN conditions");
                    let b = binder.bind(e)?;
                    Some(binder.require_bool(b,"WHEN")?)
                }
                None => None,
            };
            let action = match &clause.action {
                MergeAction::Nothing => Action::Nothing,
                MergeAction::Delete => {
                    self.table_right(table,"delete",&[])?;
                    Action::Delete
                }
                MergeAction::Update(list) => {
                    let (_,set) = self.assignments(table,scope,list,&None)?;
                    written[1].extend(list.iter().map(|a|a.column.name.clone()));
                    Action::Update(set)
                }
                MergeAction::Insert { columns, overriding, values } => {
                    let targets = self.insert_targets(table,columns.as_deref())?;
                    let row = match values {
                        Some(values) => {
                            let given = targets.get(..values.len()).unwrap_or(&targets);
                            self.table_right(table,"insert",given)?;
                            written[0].extend(given.iter().filter_map(|&i|table.columns.get(i)).map(|c|c.name.clone()));
                            self.insert_row_bounds(table,Some(scope),"VALUES",values,&targets,columns.as_deref(),*overriding,&mut self.defaults(table)?)?
                        }
                        None => {
                            self.table_right(table,"insert",&[])?;
                            {
                                let stored = self.leads(table,"INSERT")?;
                                table.columns.iter().enumerate().map(|(i,c)|self.default_below(&stored,i,c)).collect::<Result<_,_>>()?
                            }
                        }
                    };
                    Action::Insert(row)
                }
            };
            clauses.push(Clause { matched: clause.matched, condition, action });
        }
        // Each action may assign a column that another one does.
        for names in &mut written {
            let mut once: Vec<String> = Vec::new();
            for n in names.drain(..) {
                if !once.contains(&n) { once.push(n); }
            }
            *names = once;
        }
        let projection = if s.returning.is_empty() { None } else {
            let mut scope = full.clone();
            let action = scope.columns.len();
            scope.columns.push(join::Slot { wire: None, name: "#merge_action".to_string(), table: String::new(),
                ty: Type::Text, typmod: -1, origin: None, domain: 0 });
            scope.names.insert("#merge".to_string(),vec![action]);
            // `*` lists the source's columns before the target's.
            let mut visible = source_visible;
            visible.extend(full.visible.iter().copied().filter(|&i|i<width));
            scope.visible = visible;
            let mut select = Select::default();
            select.items = s.returning.clone();
            Some(self.between_writes(table,|| self.merge_returning(&select,scope))?)
        };
        Ok(MergePlan { names: join::shown::names(&full), table: table.clone(), width: source_width, inputs, on, clauses, projection, written })
    }

    /// The RETURNING columns, after checking the whole statement.
    pub(super) fn merge_columns(&self, s: &Merge) -> Result<Option<Vec<Column>>,SqlError> {
        Ok(self.bind_merge(s)?.projection.map(|p|self.result_columns(&p)))
    }

    pub(super) fn explain_merge(&self, lines: &mut Vec<String>, s: &Merge) -> Result<(),SqlError> {
        let plan = self.bind_merge(s)?;
        let alias = s.table.alias.as_deref().unwrap_or(&plan.table.name);
        explain::node(lines,0,&format!("Merge on {}",explain::part(&plan.table,alias,&plan.table,0,false)));
        explain::node(lines,6,match (plan.uses(INSERT),plan.has_source_clause()) {
            (true,true) => "Nested Loop Full Join",
            (true,false) => "Nested Loop Left Join",
            (false,true) => "Nested Loop Right Join",
            (false,false) => "Nested Loop",
        });
        let width = plan.table.columns.len();
        let source = plan.names.get(width..).unwrap_or_default();
        let probe = self.merge_probe(&plan,alias,s.table.only);
        // The terms that the index answers; the others are tested on the pairs.
        let sought = |t: &Bound| match (&probe,&t.kind) {
            (Some(p),Kind::Cmp(bind::CmpOp::Eq,a,b)) => match (access::column(a),access::column(b)) {
                (Some(x),Some(y)) => p.parts.iter().all(|(_,_,_,asked)|
                    asked.iter().any(|k| x.min(y) == k.column && k.slot().is_some_and(|slot| x.max(y) == width.saturating_add(slot)))),
                _ => false,
            },
            _ => false,
        };
        let mut tested = Vec::new();
        for t in access::terms(Some(&plan.on)) { if !sought(t) { tested.push(join::shown::text(self,&plan.names,t)); } }
        if let Some(line) = join::shown::all_of("        Join Filter",tested) { lines.push(line); }
        let name = |n: usize| plan.names.get(n).cloned().unwrap_or_default();
        let how = join::shown::How { stream: false,share: false,free: None,locked: false,lead: None };
        join::shown::place(lines,12,join::shown::drawn(&Execution::planning(self),&plan.inputs,None,source,how)?);
        match &probe {
            Some(p) => {
                let many = p.parts.len() > 1;
                if many { explain::node(lines,12,"Append"); }
                let depth = if many { 18 } else { 12 };
                for (_,_,label,asked) in &p.parts {
                    explain::node(lines,depth,label);
                    let equal = asked.iter().map(|k| {
                        let from = name(width.saturating_add(k.slot().unwrap_or(usize::MAX)));
                        format!("({} = {}.{})",name(k.column).1,from.0,from.1)
                    }).collect();
                    let cond = join::shown::all_of("  Index Cond",equal);
                    if let Some(cond) = &cond { lines.push(format!("{}{}"," ".repeat(depth),cond)); }
                }
            }
            None => {
                let path = access::Path::over(&Execution::new(self),&plan.table,None,&[],s.table.only)?;
                explain::scan(self,lines,12,&plan.table,alias,&path,None,s.table.only);
            }
        }
        Ok(())
    }

    /// An index on a target column that ON equates with a source column,
    /// and that source column. Without NOT MATCHED BY SOURCE only the rows
    /// it returns are needed.
    fn merge_probe(&self, plan: &MergePlan, alias: &str, only: bool) -> Option<Lookup> {
        if plan.table.view.is_some() || plan.has_source_clause() { return None; }
        let width = plan.table.columns.len();
        let mut asked = Vec::new();
        for term in access::terms(Some(&plan.on)) {
            let Kind::Cmp(bind::CmpOp::Eq,a,b) = &term.kind else { continue; };
            let (Some(x),Some(y)) = (access::column(a),access::column(b)) else { continue; };
            let (column,Some(slot)) = (x.min(y),x.max(y).checked_sub(width)) else { continue; };
            if let Some(c) = plan.table.columns.get(column) { asked.push(access::Asked { column,ty: c.ty,operand: access::Operand::Slot(slot) }); }
        }
        let led = access::led(self,&plan.table,&asked,&[],only)?;
        let many = led.len() > 1;
        Some(Lookup { parts: led.into_iter().enumerate().map(|(n,(t,x,asked))| (t.oid,x.oid,
            format!("Index Scan using {} on {}",x.spec.name,explain::part(&plan.table,alias,t,n,many)),asked)).collect() })
    }

    /// The first clause of this kind whose condition holds.
    fn merge_choose<'a>(&self, plan: &'a MergePlan, matched: MergeMatch, row: &[Value])
        -> Result<Option<&'a Action>,SqlError> {
        for c in plan.clauses.iter().filter(|c|c.matched == matched) {
            match &c.condition {
                Some(b) if !holds(&Execution::new(self),b,row,&[])? => {}
                _ => return Ok(Some(&c.action)),
            }
        }
        Ok(None)
    }

    fn merge_values(&self, values: &[Bound], row: &[Value]) -> Result<Row,SqlError> {
        let execution = Execution::new(self);
        values.iter().map(|b|eval(&execution,b,row,&[])).collect()
    }

    fn merge_matches(&self, plan: &MergePlan, row: &[Value]) -> Result<bool,SqlError> {
        holds(&Execution::new(self),&plan.on,row,&[])
    }

    /// Decide what happens to target row `i`, joined with `source` (all
    /// NULLs for NOT MATCHED BY SOURCE). False means that a concurrent
    /// commit took the row away, so the pair never joined.
    fn merge_existing(&mut self, plan: &MergePlan, actions: &[Option<Events>;3], state: &mut State, i: usize, source: &[Value],
        matched: MergeMatch) -> Result<bool,SqlError> {
        // The row of the statement's snapshot stays as it is: other source
        // rows join that one. A newer version counts for this pair only.
        let Some((spot,mut old)) = state.targets.get(i).cloned() else { return Err(no_transaction()); };
        let mut tid = spot;
        // The mode of the row lock held so far.
        let mut held = None;
        loop {
            let row = layout(&old,source);
            let Some(action) = self.merge_choose(plan,matched,&row)? else { return Ok(true); };
            let Some(kind) = action.kind() else { return Ok(true); };
            if state.touched.contains(&i) { return Err(second_time()); }
            if let Some((oid,t)) = tid {
                let events = actions.get(kind).and_then(Option::as_ref).ok_or_else(no_transaction)?;
                events.free(self,(oid,t),true)?;
            }
            if let Some(Some(f)) = state.using.get(kind) {
                if let Some(name) = f.refusal(self,&old)? {
                    return Err(policies::target_refused(&name,&plan.table.name));
                }
            }
            if let Some(spot) = tid { actions.get(kind).and_then(Option::as_ref).ok_or_else(no_transaction)?.refuse(self,spot)?; }
            if let Some((oid,t)) = spot {
                let events = actions.get(kind).and_then(Option::as_ref).ok_or_else(no_transaction)?;
                let stored = if plan.table.view.is_some() { events.stored(self)? } else { self.members(&plan.table,false) };
                let key_change = match action {
                    Action::Update(set) => stored.iter().any(|m| m.table.indexes.iter().any(|ix|
                        ix.unique() && ix.eligible() && set.iter().any(|(c,_)| events.beneath(*c).map_or(false,|c| ix.keys.contains(&m.slot(c)))))),
                    _ => true,
                };
                let mode = if key_change { locks::UPDATE } else { locks::NO_KEY };
                // The newer version's action may need a stronger lock.
                if held.map_or(true,|h| h != mode && mode == locks::UPDATE) {
                    let part = if oid == plan.table.oid { &plan.table } else { self.trigger_table(oid)? };
                    let Some((id,replacement)) = self.tx()?.lock_row(oid,t,mode,locks::WAIT,&part.name)?
                        else { return Ok(false); };
                    held = Some(mode);
                    tid = Some((oid,id));
                    if let Some(newer) = replacement {
                        let Some(newer) = events.shown(self,oid,part.completed(newer))? else { return Ok(false); };
                        old = newer;
                        if let Some(f) = &state.select {
                            if !f.passes(self,&old)? { return Ok(false); }
                        }
                        if matched == MergeMatch::Matched && !self.merge_matches(plan,&layout(&old,source))? {
                            // The row lives on outside the join: PostgreSQL gives it the
                            // NOT MATCHED BY SOURCE action before the source row's.
                            if plan.has_source_clause() {
                                let none = vec![Value::Null;plan.width];
                                self.merge_existing(plan,actions,state,i,&none,MergeMatch::NotMatchedBySource)?;
                                state.left.insert(i);
                            }
                            return Ok(false);
                        }
                        // WHEN conditions are decided on the newest version.
                        continue;
                    }
                }
            }
            let (new,name) = match action {
                Action::Update(set) => (Some(self.assigned(&Execution::new(self),set,&old,&row)?),"UPDATE"),
                _ => (None,"DELETE"),
            };
            let mut extra = source.to_vec();
            extra.push(Value::Text(name.to_string()));
            state.touched.insert(i);
            let under = state.under.remove(&i);
            state.edits.push(Edit { kind, tid, old: Some(old), new, extra, under });
            return Ok(true);
        }
    }

    /// PostgreSQL's hint for a view that no rewrite or trigger can update.
    fn merge_events(&mut self, s: &Merge, plan: &MergePlan, kind: usize) -> Result<Events,SqlError> {
        let command = COMMANDS.get(kind).copied().ok_or_else(no_transaction)?;
        let columns = plan.written.get(kind).map_or(&[][..],|c|c.as_slice());
        // INSERT reads target rows only through RETURNING, which decides
        // whether SELECT policies check the new row.
        let reads = if kind == INSERT { Vec::new() } else { plan.reads() };
        self.projected_events(&s.table.name,command,columns,plan.projection.clone(),reads,None).map_err(|mut e| {
            if e.code == "55000" && plan.table.view.is_some() && e.hint.as_ref().map_or(true,|h| h.contains(" DO INSTEAD rule")) {
                let action = ["inserting into","updating","deleting from"].get(kind).copied().unwrap_or("updating");
                e.hint = Some(format!("To enable {} the view using MERGE, provide an INSTEAD OF {} trigger.",action,command));
            }
            if let Some(rest) = e.message.strip_prefix("cannot insert into column ").or_else(|| e.message.strip_prefix("cannot update column ")) {
                e.message = format!("cannot merge into column {}",rest);
            }
            e
        })
    }

    /// INSTEAD OF triggers must cover every action of the command, or none.
    fn merge_view_check(&self, plan: &MergePlan) -> Result<(),SqlError> {
        if plan.table.view.is_none() { return Ok(()); }
        let (mut instead,mut other) = (false,false);
        for kind in [INSERT,UPDATE,DELETE] {
            if !plan.uses(kind) { continue; }
            let command = COMMANDS.get(kind).copied().unwrap_or("");
            if self.objects.triggers.values().any(|(t,_)|t.enabled != b'D' && t.instead && t.table_oid == plan.table.oid &&
                t.events.iter().any(|e|e == command)) { instead = true; } else { other = true; }
        }
        if instead && other {
            let mut e = SqlError::new("0A000",format!("cannot merge into view \"{}\"",plan.table.name))
                .with_detail("MERGE is not supported for views with INSTEAD OF triggers for some actions but not all.".to_string());
            e.hint = Some("To enable merging into the view, either provide a full set of INSTEAD OF triggers or drop the existing INSTEAD OF triggers.".to_string());
            return Err(e);
        }
        Ok(())
    }

    pub(super) fn merge(&mut self, s: &Merge) -> Result<QueryResult,SqlError> {
        self.writing(false,|db| {
            db.images.get_mut().merge = true;
            db.merge_rows(s)
        })
    }

    fn merge_rows(&mut self, s: &Merge) -> Result<QueryResult,SqlError> {
        let plan = self.bind_merge(s)?;
        self.merge_view_check(&plan)?;
        if self.preceded(&plan.table) { self.will_look()?; }
        let mut actions: [Option<Events>;3] = [None,None,None];
        for (kind,slot) in actions.iter_mut().enumerate() {
            if plan.uses(kind) { *slot = Some(self.merge_events(s,&plan,kind)?); }
        }
        let table = &plan.table;
        let width = table.columns.len();
        let mut state = State::default();
        let mut selected = BTreeSet::new();
        for b in plan.reads() { b.read_columns(width,&mut selected); }
        if let Some(p) = &plan.projection {
            for t in &p.targets { t.bound.read_columns(width,&mut selected); }
        }
        // DO NOTHING counts as reading, as it does in PostgreSQL.
        let reads = !selected.is_empty() || plan.clauses.iter().any(|c| matches!(c.action,Action::Nothing));
        if table.view.is_some() {
            for events in actions.iter_mut().flatten() { events.merging(self,reads)?; }
        } else {
            if reads { state.select = self.row_filter(table,"select",false)?; }
            for (kind,command) in [(UPDATE,"update"),(DELETE,"delete")] {
                if plan.uses(kind) {
                    let filter = self.row_filter(table,command,false)?;
                    if let Some(slot) = state.using.get_mut(kind) { *slot = filter; }
                }
            }
        }
        if table.view.is_none() { self.lock_parts(table,self.below(table,s.table.only).into_iter())?; }
        let back = self.go_back()?;
        let found = self.merge_pairs(&plan,s.table.only,&actions,&mut state);
        self.go_on(back)?;
        found?;
        let Some(main) = actions.iter().position(Option::is_some) else {
            let mut result = QueryResult::command("MERGE 0".to_string());
            result.columns = plan.projection.as_ref().map(|p|self.result_columns(p));
            return Ok(result);
        };
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.refresh_write()?;
        for edit in state.edits {
            self.check_cancel()?;
            let mut events = actions.get_mut(edit.kind).and_then(Option::take).ok_or_else(no_transaction)?;
            events.under(edit.under);
            events.joined(self,edit.tid,edit.old,edit.new,&edit.extra)?;
            if let Some(Some(first)) = actions.get_mut(main) { first.absorb(&mut events); }
            *actions.get_mut(edit.kind).ok_or_else(no_transaction)? = Some(events);
        }
        Events::finish_merge(self,actions,main)
    }

    /// Find the pairs of rows and decide what happens to each.
    fn merge_pairs(&mut self, plan: &MergePlan, only: bool, actions: &[Option<Events>;3], state: &mut State) -> Result<(),SqlError> {
        let table = &plan.table;
        let width = table.columns.len();
        let sources = join::scan(&Execution::new(self),&plan.inputs,&[],None,0,Vec::new())?;
        let probe = self.merge_probe(plan,"",only);
        if probe.is_none() {
            let rows = if let Some(view) = &table.view {
                match actions.iter().flatten().next() {
                    Some(events) => events.view_rows(self)?,
                    None => self.expand(table.oid,view)?.execute(&Execution::new(self),&[])?
                        .into_iter().map(|r|(None,r,None)).collect(),
                }
            } else {
                let mut rows = Vec::new();
                for part in self.members(table,only) {
                    rows.extend(part.scan(&self.tx()?,self.cancel.as_deref())?.into_iter().map(|(t,r)|(Some((part.table.oid,t)),r,None)));
                }
                rows
            };
            for (tid,row,under) in rows {
                if self.unseen(tid)? { continue; }
                if let Some(f) = &state.select { if !f.passes(self,&row)? { continue; } }
                if let Some(under) = under { state.under.insert(state.targets.len(),under); }
                state.targets.push((tid,row));
            }
        }
        let mut found = BTreeMap::new();
        let mut joined = BTreeSet::new();
        let nulls = vec![Value::Null;width];
        for source in &sources {
            self.check_cancel()?;
            let candidates: Vec<usize> = match &probe {
                Some(p) => {
                    let mut ids = Vec::new();
                    let tx = self.tx()?;
                    for (table,index,_,asked) in &p.parts {
                        let Some(values) = access::wanted_key(asked,source) else { continue; };
                        let key = btree::Bound::Included(&values);
                        tx.range(*index,key,key,btree::Direction::Forward,|_,tid| { ids.push((*table,tid)); Ok(true) })?;
                    }
                    drop(tx);
                    let mut list = Vec::new();
                    for tid in ids {
                        if let Some(&i) = found.get(&tid) { list.push(i); continue; }
                        if self.unseen(Some(tid))? { continue; }
                        let part = self.trigger_table(tid.0)?;
                        let row = self.tx()?.get(tid.0,tid.1)?.map(|r| part.completed(r)).ok_or_else(no_transaction)?;
                        if let Some(f) = &state.select { if !f.passes(self,&row)? { continue; } }
                        found.insert(tid,state.targets.len());
                        list.push(state.targets.len());
                        state.targets.push((Some(tid),row));
                    }
                    list
                }
                None => (0..state.targets.len()).collect(),
            };
            let mut matched = false;
            for i in candidates {
                self.check_cancel()?;
                let Some((_,row)) = state.targets.get(i) else { continue; };
                if !self.merge_matches(plan,&layout(row,source))? { continue; }
                if self.merge_existing(plan,actions,state,i,source,MergeMatch::Matched)? {
                    matched = true;
                    joined.insert(i);
                }
            }
            if matched { continue; }
            let row = layout(&nulls,source);
            if let Some(Action::Insert(values)) = self.merge_choose(plan,MergeMatch::NotMatchedByTarget,&row)? {
                let new = self.merge_values(values,&row)?;
                let mut extra = source.clone();
                extra.push(Value::Text("INSERT".to_string()));
                state.edits.push(Edit { kind: INSERT, tid: None, old: None, new: Some(new), extra, under: None });
            }
        }
        if plan.has_source_clause() {
            let none = vec![Value::Null;plan.width];
            for i in 0..state.targets.len() {
                self.check_cancel()?;
                if joined.contains(&i) || state.left.contains(&i) { continue; }
                self.merge_existing(plan,actions,state,i,&none,MergeMatch::NotMatchedBySource)?;
            }
        }
        Ok(())
    }
}
