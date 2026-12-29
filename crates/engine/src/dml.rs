//! INSERT, UPDATE and DELETE: binding targets and assignments, then changing rows, indexes and constraints.

use super::*;

/// The defaults of a table's columns that a statement has bound, by column.
#[derive(Default)]
pub(crate) struct Defaults {
    kept: std::collections::BTreeMap<usize,Bound>,
    /// For a view, where its columns lead to.
    stored: Vec<Option<views::Stored>>,
}

/// Whether `e` is a `record.*`, which stands for several values.
fn whole_record(e: &sql::Expr) -> bool {
    matches!(&e.kind,ExprKind::Column { table: Some(_), name } if name == sql::WHOLE_ROW)
}

/// SELECT produces typed rows before assignments, defaults and index edits.
pub(crate) enum InsertPlan {
    Values(Vec<Vec<Bound>>),
    Select(query::Plan, Vec<Bound>),
}

impl Engine {
    pub(crate) fn input_table(&self,id:u32) -> Result<&Table,SqlError> {
        self.tables.values().chain(self.virtuals.values()).find(|t|t.oid==id).ok_or_else(no_transaction)
    }

    /// Find a table that the statement reads, writes or refers to. While it
    /// defines something with it, nobody else changes the table.
    pub(crate) fn lookup(&self, name: &QualifiedName) -> Result<&Table, SqlError> {
        let t = self.find_table(name)?;
        if t.oid >= 16384 {
            if let Ok(tx) = self.tx() { tx.refer(t.oid,&t.name)?; }
        }
        Ok(t)
    }

    /// Find a table that the statement changes. It has yet to lock it: with a
    /// weaker lock first, two such statements would wait for each other.
    pub(crate) fn find_table(&self, name: &QualifiedName) -> Result<&Table, SqlError> {
        if let Some(s)=&name.schema {
            // Stored view inputs were resolved to OIDs at definition time.
            if let Some(id)=self.space_id(s).filter(|_|self.view_role.get().is_none()) { self.require(id,"schema",s,"usage").map_err(|e|e.or_at(name.position))?; }
        }
        let key = namespace::key(self.resolve_schema(name),&name.name);
        match self.tables.get(&key).or_else(|| self.virtuals.get(&key).filter(|t| !self.extension_hidden(&t.name))) {
            Some(t) => Ok(t),
            None => Err(SqlError::at(
                codes::UNDEFINED_TABLE,
                format!("relation \"{}\" does not exist", namespace::display_name(name)),
                name.position,
            )),
        }
    }

    pub(crate) fn bind_insert(&self, s: &Insert) -> Result<InsertPlan, SqlError> {
        let table = self.writable(&s.table)?;
        let targets = self.output_columns(table, s)?;
        let spread;
        let source = match &s.source {
            InsertSource::Values(rows) if rows.iter().flatten().any(whole_record) => {
                spread = InsertSource::Values(rows.iter().map(|r| self.spread_record(r)).collect::<Result<_,_>>()?);
                &spread
            }
            other => other,
        };

        let n=match source {
            InsertSource::Values(rows)=>rows.first().map_or(0,|r|r.len()),
            InsertSource::DefaultValues=>0,
            _=>targets.len(),
        };
        if !matches!(source,InsertSource::Select(_)) {
            self.table_right(table,"insert",targets.get(..n).unwrap_or(&targets))?;
        }
        // Bind every row before inserting any, as PostgreSQL analyzes the whole statement first.
        let mut bound_rows: Vec<Vec<Bound>> = Vec::new();
        match source {
            InsertSource::Select(select) => {
                let mut plan = self.plan_branch(select, None, None, false)?;
                self.table_right(table,"insert",targets.get(..plan.targets.len()).unwrap_or(&targets))?;
                if let Some(extra) = plan.targets.get(targets.len()) {
                    let e = SqlError::new(codes::SYNTAX_ERROR,String::from("INSERT has more expressions than target columns"));
                    return Err(if extra.bound.pos == usize::MAX { e } else { e.or_at(extra.bound.pos) });
                }
                if let Some(id) = s.columns.as_ref().and_then(|cols| cols.get(plan.targets.len())) {
                    return Err(SqlError::at(codes::SYNTAX_ERROR,
                        String::from("INSERT has more target columns than expressions"), id.position));
                }
                let mut binder = Binder::query(self, None, "INSERT");
                let mut projection = Vec::new();
                let stored = self.leads(table,"INSERT")?;
                for (i, column) in table.columns.iter().enumerate() {
                    let written = views::stored_in(&stored,i,column);
                    let parts: Vec<usize> = targets.iter().enumerate().filter(|&(n, &slot)| slot == i && s.places.get(n).is_some_and(|p| p.is_some()))
                        .map(|(n, _)| n).collect();
                    if !parts.is_empty() && !self.override_identity(written, s.overriding)? {
                        let whole = binder.gathered(column, &s.places, &parts, &mut plan.targets)?;
                        projection.push(binder.assign(whole, column)?);
                        continue;
                    }
                    let source = targets.iter().position(|&slot| slot == i)
                        .and_then(|n| plan.targets.get_mut(n).map(|t| (n, t)));
                    if source.is_some() && self.override_identity(written, s.overriding)? {
                        projection.push(bind_default(written,None)?);
                    } else if let Some((n, target)) = source {
                        // Only unknown literals and parameters borrow the destination
                        // type. Other coercions must happen after DISTINCT and LIMIT.
                        let b = &mut target.bound;
                        if b.ty == Type::Unknown { *b = binder.assign(b.clone(), column)?; }
                        // A `regclass` goes into a string as its name, a vector as its text.
                        let wire = b.wire().or_else(|| target.wire.map(|w| w.0)).or_else(|| builtin::wire(b).map(|w| w.0))
                            .filter(|&oid| matches!(oid,22 | 30) || builtin_domains::is_wire(oid));
                        let kind = match wire { Some(oid) => Kind::WireColumn(n,oid), None => Kind::Column(n) };
                        projection.push(binder.assign(Bound::new(kind, b.ty, b.pos), column)?);
                    } else {
                        projection.push(self.default_below(&stored,i,column)?);
                    }
                }
                return Ok(InsertPlan::Select(plan, projection));
            }
            InsertSource::DefaultValues => {
                let stored = self.leads(table,"INSERT")?;
                let mut row = Vec::new();
                for (i,column) in table.columns.iter().enumerate() {
                    row.push(self.default_below(&stored,i,column)?);
                }
                bound_rows.push(row);
            }
            InsertSource::Values(rows) => {
                let first_len = rows.first().map_or(0, |r| r.len());
                let mut defaults = self.defaults(table)?;
                bound_rows.reserve(rows.len());
                for values in rows {
                    if values.len() != first_len {
                        let position = values.first().map_or(0, leftmost);
                        return Err(SqlError::at(
                            codes::SYNTAX_ERROR,
                            String::from("VALUES lists must all be the same length"),
                            position,
                        ));
                    }
                    let row = self.insert_row_bounds(table, None, "VALUES", values, &targets,
                        s.columns.as_deref(), s.overriding, &mut defaults)?;
                    bound_rows.push(row);
                }
            }
        }

        Ok(InsertPlan::Values(bound_rows))
    }

    /// A VALUES row with each `record.*` of PL/pgSQL, such as `NEW.*`,
    /// written out field by field.
    fn spread_record(&self, values: &[sql::Expr]) -> Result<Vec<sql::Expr>,SqlError> {
        let mut out = Vec::new();
        for e in values {
            let fields = match &e.kind {
                ExprKind::Column { table: Some(table), .. } if whole_record(e) =>
                    self.local_star(table)?.into_iter().map(|(name, _)| (table.clone(), name)).collect(),
                _ => Vec::new(),
            };
            if fields.is_empty() { out.push(e.clone()); }
            for (table, name) in fields {
                out.push(sql::Expr { kind: ExprKind::Column { table: Some(table), name }, ..e.clone() });
            }
        }
        Ok(out)
    }

    /// The columns given values, in the order the values come.
    pub(crate) fn insert_targets(&self, table: &Table, columns: Option<&[sql::Ident]>) -> Result<Vec<usize>,SqlError> {
        let Some(columns) = columns else { return Ok((0..table.columns.len()).collect()); };
        let mut targets: Vec<usize> = Vec::new();
        for ident in columns {
            let index = match table.column_index(&ident.name) {
                Some(i) => i,
                None => {
                    return Err(SqlError::at(
                        codes::UNDEFINED_COLUMN,
                        format!("column \"{}\" of relation \"{}\" does not exist", ident.name, table.name),
                        ident.position,
                    ))
                }
            };
            if targets.contains(&index) {
                return Err(SqlError::at(
                    codes::DUPLICATE_COLUMN,
                    format!("column \"{}\" specified more than once", ident.name),
                    ident.position,
                ));
            }
            targets.push(index);
        }
        Ok(targets)
    }

    /// The default of the column in `slot`, bound once for all rows of a statement.
    fn kept_default(&self, column: &ColumnDef, slot: usize, kept: &mut Defaults) -> Result<Bound,SqlError> {
        if let Some(b) = kept.kept.get(&slot) { return Ok(b.clone()); }
        let b = self.default_below(&kept.stored,slot,column)?;
        kept.kept.insert(slot,b.clone());
        Ok(b)
    }

    /// For the rows that one statement inserts into `table`.
    pub(crate) fn defaults(&self, table: &Table) -> Result<Defaults,SqlError> {
        Ok(Defaults { stored: self.leads(table,"INSERT")?,..Defaults::default() })
    }

    /// Bind one VALUES row to the whole tuple, filling defaults, which the
    /// rows of a statement share in `defaults`. `scope` is the source that
    /// MERGE's INSERT action may refer to.
    pub(crate) fn insert_row_bounds(&self, table: &Table, scope: Option<&Scope>, clause: &'static str,
        values: &[sql::Expr], targets: &[usize], columns: Option<&[sql::Ident]>, overriding: Option<bool>,
        defaults: &mut Defaults) -> Result<Vec<Bound>,SqlError> {
        let mut binder = Binder::query(self, scope, clause);
        let mut exprs: Vec<Option<Bound>> = Vec::new();
        for (i, e) in values.iter().enumerate() {
            if matches!(e.kind, ExprKind::Default) {
                exprs.push(None);
            } else {
                binder.target = targets.get(i).and_then(|&n| table.columns.get(n)).map(|c| c.ty);
                exprs.push(Some(binder.bind(e).map_err(|mut error| {
                    // The parser's array in `a[1]` has no name here.
                    if let Some(rest) = error.message.strip_prefix("subscripted assignment to \"\"") {
                        let name = targets.get(i).and_then(|&n| table.columns.get(n)).map_or("",|c| c.name.as_str());
                        error.message = format!("subscripted assignment to \"{}\"{}",name,rest);
                    }
                    error
                })?));
            }
        }
        if let Some(extra) = values.get(targets.len()) {
            return Err(SqlError::at(
                codes::SYNTAX_ERROR,
                String::from("INSERT has more expressions than target columns"),
                leftmost(extra),
            ));
        }
        if let Some(columns) = columns {
            if let Some(ident) = columns.get(values.len()) {
                return Err(SqlError::at(
                    codes::SYNTAX_ERROR,
                    String::from("INSERT has more target columns than expressions"),
                    ident.position,
                ));
            }
        }
        let mut given: Vec<Option<Bound>> = vec![None; table.columns.len()];
        for (expr, &index) in exprs.into_iter().zip(targets.iter()) {
            let column = match table.columns.get(index) {
                Some(c) => c,
                None => continue,
            };
            let b = match expr {
                Some(_) if self.override_identity(views::stored_in(&defaults.stored,index,column), overriding)? =>
                    bind_default(views::stored_in(&defaults.stored,index,column),None)?,
                Some(b) => binder.assign(b, column)?,
                None => self.kept_default(column,index,defaults)?,
            };
            if let Some(slot) = given.get_mut(index) {
                *slot = Some(b);
            }
        }
        let mut row = Vec::with_capacity(given.len());
        for (index, slot) in given.into_iter().enumerate() {
            match slot {
                Some(b) => row.push(b),
                None => match table.columns.get(index) {
                    Some(column) => row.push(self.kept_default(column,index,defaults)?),
                    None => {}
                },
            }
        }
        Ok(row)
    }

    /// Materialize the source first, including when reading the target itself.
    pub(crate) fn insert(&mut self, s: &Insert) -> Result<QueryResult, SqlError> {
        if let Some(rel) = self.ruled(&s.table,rules::INSERT)? { return self.rewrite(rel,rules::Original::Insert(s)); }
        self.insert_bound(s, &self.bind_insert(s)?)
    }

    pub(crate) fn insert_bound(&mut self, s: &Insert, plan: &InsertPlan) -> Result<QueryResult, SqlError> {
        let single = matches!(plan,InsertPlan::Values(rows) if rows.len() <= 1);
        self.writing(single,|db| db.insert_rows(s,plan))
    }

    fn insert_rows(&mut self, s: &Insert, plan: &InsertPlan) -> Result<QueryResult, SqlError> {
        let written:Vec<_>=match &s.columns {
            Some(cols)=>cols.iter().map(|c|c.name.clone()).collect(),
            None=>{
                let n=match (&s.source,plan) {
                    (InsertSource::Values(rows),_)=>rows.first().map_or(0,|r|r.len()),
                    (_,InsertPlan::Select(p,_))=>p.targets.len(),
                    _=>0,
                };
                self.writable(&s.table)?.columns.iter().take(n).map(|c|c.name.clone()).collect()
            }
        };
        let asks = match plan {
            InsertPlan::Values(rows) => rows.iter().flatten().any(Bound::can_call),
            InsertPlan::Select(..) => true,
        };
        if asks && self.preceded(self.writable(&s.table)?) { self.will_look()?; }
        let conflict = self.bind_conflict(s)?;
        let projection = self.returning(&conflict::target(s),&[],&s.returning)?;
        let system = projection.as_ref().map_or(0,|p| p.system_columns());
        if system == 2 {
            let table = self.writable(&s.table)?;
            if system_columns::carried(table,system) { self.tx()?.placed(table.oid)?; }
        }
        let projection = self.hand_on(&s.table,projection,&s.handed)?;
        let mut events = self.projected_events(&s.table,"INSERT",&written,projection,Vec::new(),conflict.as_ref())?;
        let mut update = if let Some(c) = s.conflict.as_ref().filter(|c| !c.assignments.is_empty()) {
            let cols: Vec<_> = c.assignments.iter().map(|a| a.column.name.clone()).collect();
            Some(self.projected_events(&s.table,"UPDATE",&cols,None,Vec::new(),conflict.as_ref()).map_err(|mut e| {
                if let Some(rest) = e.message.strip_prefix("cannot update column ") { e.message = format!("cannot insert into column {}",rest); }
                e
            })?)
        } else { None };
        let listed = match plan {
            InsertPlan::Values(rows) => self.as_before(|| given::listed(&Execution::new(self),rows))?,
            InsertPlan::Select(..) => None,
        };
        let together = conflict.is_none() && match plan {
            InsertPlan::Values(rows) => rows.len() > 1 && events.gathers_selected(self,rows)?,
            InsertPlan::Select(_,bound) => events.gathers_selected(self,std::slice::from_ref(bound))?,
        };
        // What a query or an expression calls before a row is written may write.
        if together {
            match plan {
                InsertPlan::Values(rows) => for row in listed.as_ref().unwrap_or(rows) { self.insert_waiting(&mut events,row,&[],None)?; },
                InsertPlan::Select(plan,bound) => {
                    let passed = self.beside_rows(true,|| match events.unread(self)? {
                        Some(read) => plan.passing(self,Some(bound),events.target(self)?,&read),
                        None => Ok(None),
                    })?;
                    if let Some(rows) = passed {
                        for (input,kept) in rows { self.insert_waiting(&mut events,bound,&input,kept)?; }
                    } else {
                        for input in self.beside_rows(true,|| plan.execute(&Execution::new(self),&[]))? { self.insert_waiting(&mut events,bound,&input,None)?; }
                    }
                }
            }
            events.flush(self)?;
            return events.finish_insert(self,update);
        }
        let mut affected = BTreeSet::new();
        // SELECT freezes its input before the first write. Evaluate defaults
        // per candidate, so a failed insert consumes only values it reached.
        let mut insert = |db: &mut Engine, bound: &[Bound], input: &[Value]| -> Result<(),SqlError> {
            db.check_cancel()?;
            let row = db.new_row(bound,input)?;
            events.insert(db,row,conflict.as_ref(),update.as_mut(),&mut affected)
        };
        match plan {
            InsertPlan::Values(rows) => for row in listed.as_ref().unwrap_or(rows) { insert(self,row,&[])?; },
            InsertPlan::Select(plan,bound) => {
                for input in self.beside_rows(true,|| plan.execute(&Execution::new(self),&[]))? { insert(self,bound,&input)?; }
            }
        }
        events.finish_insert(self,update)
    }

    /// The values of a row to insert.
    fn new_row(&self, bound: &[Bound], input: &[Value]) -> Result<Row,SqlError> {
        let make = || {
            let execution = Execution::new(self);
            crate::eval::each(&execution,bound.iter(),input,&[])
        };
        if bound.iter().any(Bound::can_call) { self.beside_rows(true,make) } else { make() }
    }

    /// Make a row that waits to be written together with others. It gets the
    /// values of `kept` as they are.
    fn insert_waiting(&mut self, events: &mut trigger::Events, bound: &[Bound], input: &[Value], kept: Option<store::Kept>) -> Result<(),SqlError> {
        self.check_cancel()?;
        let done = match self.new_row(bound,input) {
            Ok(row) => {
                let size = crate::memory::row_bytes(&row).saturating_add(kept.as_ref().map_or(0,|k| k.size()));
                {
                    let share = events.share(self);
                    events.gather(self,0,size,share,(row,kept))
                }
            }
            Err(e) => Err(e),
        };
        match done {
            Ok(_) => Ok(()),
            Err(e) => {
                // An error in a row before this one comes first.
                events.flush(self)?;
                Err(e)
            }
        }
    }

    pub(crate) fn bind_update(&self, s: &Update) -> Result<(Option<Bound>, Vec<(usize, Bound)>), SqlError> {
        let table = self.lookup(&s.table.name)?;
        let scope = self.dml_scope(&s.table,&s.from)?;
        self.assignments(table,&scope,&s.assignments,&s.filter)
    }

    pub(crate) fn dml_scope(&self, target: &sql::TableRef, from: &[sql::FromItem]) -> Result<Scope,SqlError> {
        let mut scope = Scope::table(self.writable(&target.name)?,target)?;
        let (source,_) = join::bind_from(self,&Scope::default(),from,None)?;
        scope.append(source)?;
        Ok(scope)
    }

    pub(crate) fn assignments(&self, table: &Table, scope: &Scope, list: &[sql::Assignment], condition: &Option<sql::Expr>)
        -> Result<(Option<Bound>, Vec<(usize,Bound)>),SqlError> {
        let filter = match condition {
            Some(e) => {
                let mut binder = Binder::query(self, Some(&scope), "WHERE");
                let b = binder.bind(e)?;
                let mut filter = binder.require_bool(b, "WHERE")?;
                quals::order(self,&mut filter,scope.columns.len(),&|| scope.halves(table.columns.len()),quals::Place::Where);
                access::fold(self,&mut filter);
                Some(filter)
            }
            None => None,
        };
        let mut binder = Binder::query(self, Some(&scope), "UPDATE");
        let mut values: Vec<Option<Bound>> = Vec::new();
        for assignment in list {
            if matches!(&assignment.value.kind, ExprKind::Function { name, .. } if name.starts_with("#put\0"))
                && table.column_index(&assignment.column.name).is_none() {
                return Err(unknown_part(table,&assignment.column));
            }
            if matches!(assignment.value.kind, ExprKind::Default) {
                values.push(None);
            } else {
                values.push(Some(binder.bind(&assignment.value)?));
            }
        }
        let stored = if list.is_empty() { Vec::new() } else { self.leads(table,"UPDATE")? };
        let mut assignments: Vec<(usize, Bound)> = Vec::new();
        for (assignment, value) in list.iter().zip(values) {
            let column = &assignment.column;
            let (index, def) = match table.column_index(&column.name).and_then(|i| table.columns.get(i).map(|c| (i, c))) {
                Some(found) => found,
                None if system_columns::is_name(&column.name) => {
                    return Err(SqlError::at("0A000",
                        format!("cannot assign to system column \"{}\"", column.name), column.position))
                }
                None => return Err(SqlError::at(
                    codes::UNDEFINED_COLUMN,
                    format!("column \"{}\" of relation \"{}\" does not exist", column.name, table.name),
                    column.position,
                )),
            };
            // DEFAULT stands for the view's own default, or NULL without one,
            // and is a value like any other for the table.
            if let Some(below) = stored.get(index).and_then(|s| s.as_ref()) {
                if below.column.generated.is_some() { return Err(stored::write_error(&below.column,false)); }
                if below.column.identity == Some(true) { return Err(sequence::identity_error(&below.column,false)); }
            }
            let b = match value {
                Some(_) if def.generated.is_some() => return Err(stored::write_error(def,false)),
                Some(_) if def.identity == Some(true) => return Err(sequence::identity_error(def,false)),
                Some(b) => binder.assign(b, def)?,
                None => self.column_default(def)?,
            };
            assignments.push((index, b));
        }
        let mut assigned = BTreeMap::new();
        for (index, b) in &assignments {
            let partial = matches!(&b.kind,Kind::Call(name,_) if name.starts_with("#ext#set"));
            if assigned.insert(*index,partial).map_or(false, |prev| !prev || !partial) {
                let name = table.columns.get(*index).map_or("", |c| c.name.as_str());
                return Err(SqlError::new(
                    codes::SYNTAX_ERROR,
                    format!("multiple assignments to same column \"{}\"", name),
                ));
            }
        }

        if !assignments.is_empty() {
            self.table_right(table,"update",&assignments.iter().map(|(i,_)|*i).collect::<Vec<_>>())?;
        }
        Ok((filter, assignments))
    }

    pub(crate) fn update(&mut self, s: &Update) -> Result<QueryResult, SqlError> { self.update_at(s,false) }

    /// `at`: the filter is the address of the row that a cursor is on.
    pub(crate) fn update_at(&mut self, s: &Update, at: bool) -> Result<QueryResult, SqlError> {
        if let Some(rel) = self.ruled(&s.table.name,rules::UPDATE)? { return self.rewrite(rel,rules::Original::Update(s)); }
        let (filter, assignments) = self.bind_update(s)?;
        self.update_found(s, &filter, &assignments, at)
    }

    pub(crate) fn update_bound(&mut self, s: &Update, filter: &Option<Bound>, assignments: &[(usize, Bound)]) -> Result<QueryResult, SqlError> {
        self.update_found(s,filter,assignments,false)
    }

    fn update_found(&mut self, s: &Update, filter: &Option<Bound>, assignments: &[(usize, Bound)], at: bool) -> Result<QueryResult, SqlError> {
        let columns: Vec<_> = s.assignments.iter().map(|a| a.column.name.clone()).collect();
        self.modify(&s.table,&s.from,(filter,at),Some(assignments),&columns,&s.returning,&s.handed)
    }

    /// The new tuple of an UPDATE: `old` with each SET value, read from `input`.
    pub(crate) fn assigned(&self, execution: &Execution, values: &[(usize,Bound)], old: &Row, input: &[Value]) -> Result<Row,SqlError> {
        let mut row = old.clone();
        for (i,b) in values {
            // Only the array base sees earlier assignments. Subscripts
            // and values still read the old tuple and joined source.
            let slot = row.get_mut(*i).ok_or_else(no_transaction)?;
            if let Kind::Call(name,args) = &b.kind {
                if name.starts_with("#ext#set") {
                    let mut parts = vec![slot.clone()];
                    for a in args.iter().skip(1) { parts.push(eval(&execution,a,input,&[])?); }
                    *slot = scalar::apply(self,name,&parts,b.ty)?;
                    continue;
                }
            }
            *slot = eval(&execution,b,input,&[])?;
        }
        Ok(row)
    }

    /// Materialize both inputs before edits. The first matching source row
    /// supplies SET and RETURNING, and each target TID is visited once.
    pub(crate) fn modify(&mut self, target: &sql::TableRef, from: &[sql::FromItem], filter: (&Option<Bound>,bool),
        assignments: Option<&[(usize,Bound)]>, columns: &[String], returning: &[SelectItem], handed: &[sql::Handed]) -> Result<QueryResult,SqlError> {
        self.writing(false,|db| db.modify_rows(target,from,filter,assignments,columns,returning,handed))
    }

    fn modify_rows(&mut self, target: &sql::TableRef, from: &[sql::FromItem], filter: (&Option<Bound>,bool),
        assignments: Option<&[(usize,Bound)]>, columns: &[String], returning: &[SelectItem], handed: &[sql::Handed]) -> Result<QueryResult,SqlError> {
        // A row that a cursor is on stays the one, wherever it moves.
        let (filter,at) = filter;
        let op = if assignments.is_some() { "UPDATE" } else { "DELETE" };
        let projection = self.returning(target,from,returning)?;
        let projection = self.hand_on(&target.name,projection,handed)?;
        let reads = filter.iter().chain(assignments.into_iter().flatten().map(|(_,b)| b)).collect();
        if self.preceded(self.writable(&target.name)?) { self.will_look()?; }
        let mut events = self.projected_events(&target.name,op,columns,projection,reads,None)?;
        let table = self.lookup(&target.name)?;
        let execution = Execution::new(self);
        let (_,mut inputs) = join::bind_from(self,&Scope::default(),from,None)?;
        let mut pending = Vec::new();
        let system = if system_columns::carried(table,target.system_columns) { target.system_columns } else { 0 };
        let mut blank = vec![Value::Null; table.columns.len()];
        if system != 0 { system_columns::absent(&mut blank); }
        let ahead = blank.len();
        // What the joined tables are read by may say something of the target.
        let more = if from.is_empty() { None } else { join::target::narrowed(&execution,&inputs,filter.as_ref(),ahead)? };
        let mut plan = self.finding(|| access::Path::over(&execution,table,more.as_ref().or(filter.as_ref()),&[],target.only))?;
        if at { plan.assured(); }
        self.lock_parts(table,plan.divided())?;
        let calls = filter.as_ref().map_or(false, Bound::can_call) ||
            assignments.map_or(false, |a| a.iter().any(|(_,b)| b.can_call()));
        let policy = self.row_filter_as(table,op,false,self.relation_role())?;
        let read = if events.reads { self.row_filter_as(table,"select",false,self.relation_role())? } else { None };
        let calls = calls || policy.iter().chain(&read).any(|f| f.can_call());
        // Only a call can write through the transaction that a scan reads.
        let calls = calls && (!self.objects.functions.is_empty() || filter.as_ref().map_or(false, Bound::writes_large)
            || assignments.map_or(false, |a| a.iter().any(|(_,b)| b.writes_large())));
        // The target's row as the statement's expressions read it.
        let read_row = |old: &Row, part: &Table, tid: Option<store::Tid>| -> Result<Row,SqlError> {
            let mut input = old.clone();
            if system != 0 {
                match tid {
                    Some(id) => system_columns::extend(&self.tx()?,part,system,id,&mut input)?,
                    None => system_columns::absent(&mut input),
                }
            }
            Ok(input)
        };
        let all = filter.iter().chain(assignments.into_iter().flatten().map(|(_,b)| b))
            .map(|b| (ahead,b)).chain(events.returned(table.columns.len())).collect();
        query::unread::leave_out(self,&mut inputs,all);
        let asked = if from.is_empty() || at || table.view.is_some() { None } else {
            self.finding(|| join::target::sources(&execution,table,&inputs,filter.as_ref(),ahead,&mut plan))?
        };
        let turned = asked.is_some();
        let sources = match asked {
            Some(rows) => rows,
            None => {
                let mut rows = self.finding(|| join::scan(&execution,&inputs,&[],filter.as_ref(),ahead,Vec::new()))?;
                for row in &mut rows { row.drain(..ahead.min(row.len())); }
                rows
            }
        };
        let width = sources.first().map_or(0,Vec::len);
        if !turned && !from.is_empty() && !at && table.view.is_none() {
            let found = self.finding(|| join::target::found(&execution,table,filter.as_ref(),ahead,target.only,&plan,&sources))?;
            if let Some(tids) = found { plan.replace(tids); }
        }
        let lookup = join::Lookup::new(&execution,filter.as_ref(),&[],&[],ahead,width,&sources)?;
        let mut key = Vec::new();
        let tables = self.members(table,target.only);
        // A row of a view is locked as the row of the table below it.
        let below: BTreeMap<u32,inherit::Member> = events.stored(self)?.into_iter().map(|t| (t.table.oid,t)).collect();
        let key_change = assignments.map_or(true,|values|tables.iter().chain(below.values()).any(|m| m.table.indexes.iter().any(|ix|
            ix.unique() && ix.eligible() && values.iter().any(|(i,_)|events.beneath(*i).map_or(false,|i| ix.keys.contains(&m.slot(i)))))));
        let mode = if key_change { locks::UPDATE } else { locks::NO_KEY };
        if let Some(values) = assignments.filter(|_| !calls && !at && system == 0 && policy.is_none() && read.is_none() && below.is_empty()) {
            if from.is_empty() && tables.len() == 1 {
                if let Some(fill) = events.fills(self,table,filter.as_ref(),values)? {
                    self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.refresh_write()?;
                    events.fill(self,fill)?;
                    return events.finish(self);
                }
                if events.arrays(self,table,filter.as_ref(),values)? { return events.finish(self); }
            }
            let checks = if tables.len() == 1 && plan.spacious() { events.rekeys(self,table,filter.as_ref(),values)? } else { None };
            if let Some((checks,values,turns)) = checks {
                self.finding(|| plan.settle(&execution,table))?;
                if plan.whole() {
                    let wanted = plan.wanted.clone();
                    let mut renewal = trigger::Renewal::of(&events,table,filter.as_ref(),&values,&checks).turning(&turns,mode);
                    let alone = matches!(sources.as_slice(),[s] if s.is_empty());
                    if alone { renewal.leave(&mut plan)?; }
                    let ready = if renewal.few(self,&plan)? { None } else { self.finding(|| renewal.ready(&execution,&plan,(&lookup,&sources)))? };
                    plan.wanted = wanted;
                    match ready {
                        Some(trigger::Locked::Few(tids)) => if alone { plan.found(tids); },
                        Some(ready) => {
                            self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.refresh_write()?;
                            events.turn(self,ready,&turns)?;
                            return events.finish(self);
                        }
                        None => {}
                    }
                }
            }
        }
        if assignments.is_none() && from.is_empty() && tables.len() == 1 && !calls && !at && system == 0 && policy.is_none() && read.is_none()
            && below.is_empty() && plan.spacious() {
            if let Some(erasing) = events.erases(self,table,filter.as_ref())? {
                self.finding(|| plan.settle(&execution,table))?;
                if plan.whole() {
                    let helpers = query::parallel::helpers(&execution,table,None);
                    let tids = self.finding(|| erasing.find(&execution,&mut plan))?;
                    if erasing.pays(self,tids.len())? {
                        let tids = self.finding(|| erasing.lock(&execution,tids))?;
                        let keys = erasing.keys();
                        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.refresh_write()?;
                        let gone = self.finding(|| keys.lock(self,tids,helpers))?;
                        events.erase(self,gone)?;
                        return events.finish(self);
                    }
                    plan.found(tids);
                }
            }
        }
        if assignments.is_none() && policy.is_none() && read.is_none() && below.is_empty() {
            // Nobody has to see the rest of a row to delete it.
            if let Some(mut own) = events.forgets(self,table) {
                if filter.as_ref().map_or(true,|f| query::mark_columns(f,&mut own)) { plan.only(own); }
            }
        }
        let ahead = policy.as_ref().or(read.as_ref()).map_or(Vec::new(),|f| f.ahead(self,&access::terms(filter.as_ref()),table.columns.len()));
        let mut collect = |part:&Table,home:u32,tid:Option<store::Tid>,old:Row,under:Option<Row>| -> Result<bool,SqlError> {
            // A row that a statement of the same WITH wrote is out of reach.
            if let Some(t) = tid {
                if matches!(self.written(home,t)?,commands::Written::Same | commands::Written::Unseen) { return Ok(true); }
            }
            for t in &ahead { if !holds(&execution,t,&old,&[])? { return Ok(true); } }
            for f in policy.iter().chain(read.iter()) { if !f.passes(self,&old)? { return Ok(true); } }
            self.check_cancel()?;
            let target = read_row(&old,part,tid)?;
            for source in lookup.of(&execution,&target,&mut key)?.filter_map(|n| sources.get(n)) {
                self.check_cancel()?;
                let mut input = target.clone();
                input.extend(source.iter().cloned());
                if let Some(f) = filter {
                    if !holds(&execution,f,&input,&[])? { continue; }
                }
                // Keep joined sources and subqueries at the statement cut.
                // Only the target follows the row ID across a blocking wait.
                let mut old = old.clone();
                let mut tid = tid;
                if let Some(t) = tid {
                    if !events.free(self,(home,t),true)? { return Ok(true); }
                    let held = below.get(&home).map_or(part,|m| m.table);
                    let Some((id,replacement)) = self.tx()?.lock_row(held.oid,t,mode,locks::WAIT,&held.name)?
                        else { return Ok(true); };
                    tid = Some(id);
                    if let Some(row) = replacement {
                        let Some(row) = events.shown(self,home,held.completed(row))? else { return Ok(true); };
                        old = row;
                        for f in policy.iter().chain(read.iter()) { if !f.passes(self,&old)? { return Ok(true); } }
                        input = read_row(&old,part,tid)?;
                        input.extend(source.iter().cloned());
                        if let Some(f) = filter.as_ref().filter(|_| !at) {
                            if !holds(&execution,f,&input,&[])? { continue; }
                        }
                    }
                }
                let new = match assignments {
                    Some(values) => Some(self.assigned(&execution,values,&old,&input)?),
                    None => None,
                };
                self.memory.add(crate::memory::row_bytes(&old).saturating_add(crate::memory::row_bytes(source))
                    .saturating_add(under.as_ref().map_or(0,|r| crate::memory::row_bytes(r)))
                    .saturating_add(new.as_ref().map_or(0,|r| crate::memory::row_bytes(r))))?;
                pending.push((tid.map(|id| (home,id)),old,new,source.clone(),under));
                break;
            }
            Ok(true)
        };
        self.finding(|| {
            if table.view.is_none() { return plan.scan(self,table,calls,|part,tid,row| collect(part,part.oid,Some(tid),row,None)); }
            for (spot,row,under) in events.view_rows(self)? {
                let Some((home,tid)) = spot else { collect(table,0,None,row,under)?; continue; };
                collect(table,home,Some(tid),row,None)?;
            }
            Ok(())
        })?;
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.refresh_write()?;
        if assignments.is_none() && events.removes(self,pending.iter().map(|p| p.0))? {
            events.remove_all(self,pending.into_iter().filter_map(|(spot,old,..)| spot.map(|(_,tid)| (tid,old))).collect())?;
            return events.finish(self);
        }
        for (tid,old,new,source,under) in pending {
            events.under(under);
            events.joined(self,tid,Some(old),new,&source)?;
        }
        events.finish(self)
    }

    pub(crate) fn bind_delete(&self, s: &Delete) -> Result<Option<Bound>, SqlError> {
        let scope = self.dml_scope(&s.table,&s.from)?;
        let filter = match &s.filter {
            Some(e) => {
                let mut binder = Binder::query(self, Some(&scope), "WHERE");
                let b = binder.bind(e)?;
                let mut filter = binder.require_bool(b, "WHERE")?;
                let target = self.writable(&s.table.name)?.columns.len();
                quals::order(self,&mut filter,scope.columns.len(),&|| scope.halves(target),quals::Place::Where);
                access::fold(self,&mut filter);
                Some(filter)
            }
            None => None,
        };
        self.table_right(self.writable(&s.table.name)?,"delete",&[])?;
        Ok(filter)
    }

    pub(crate) fn delete(&mut self, s: &Delete) -> Result<QueryResult, SqlError> { self.delete_at(s,false) }

    /// `at`: the filter is the address of the row that a cursor is on.
    pub(crate) fn delete_at(&mut self, s: &Delete, at: bool) -> Result<QueryResult, SqlError> {
        if let Some(rel) = self.ruled(&s.table.name,rules::DELETE)? { return self.rewrite(rel,rules::Original::Delete(s)); }
        let filter = self.bind_delete(s)?;
        self.modify(&s.table,&s.from,(&filter,at),None,&[],&s.returning,&s.handed)
    }

    pub(crate) fn delete_bound(&mut self, s: &Delete, filter: &Option<Bound>) -> Result<QueryResult, SqlError> {
        self.modify(&s.table,&s.from,(filter,false),None,&[],&s.returning,&s.handed)
    }
}

/// The error for `SET column.part = ...` when there is no such column.
fn unknown_part(table: &Table, column: &sql::Ident) -> SqlError {
    let e = SqlError::at(codes::UNDEFINED_COLUMN,
        format!("column \"{}\" of relation \"{}\" does not exist", column.name, table.name), column.position);
    if column.name != table.name { return e; }
    e.with_hint("SET target columns cannot be qualified with the relation name.".to_string())
}
