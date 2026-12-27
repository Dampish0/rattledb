//! What the body of an SQL-standard function uses: PostgreSQL records each
//! column of a table that it reads or writes, or the table if it's none.
//! It's worked out from the stored body, which is bound again for it.
use super::*;
use plpgsql::Routine;
use sequence::{Dependent,Found,Gone};

/// The columns used of each relation, counted from 1.
type Reads = BTreeMap<u32,BTreeSet<i16>>;

impl Engine {
    /// The relations that the body of `f` uses. A quoted body has none, as in
    /// PostgreSQL. A body that can't be bound now tells no columns.
    pub(super) fn body_reads(&self,f: &Routine) -> Reads {
        let mut found = Reads::new();
        if !f.sql_body { return found; }
        for &oid in f.body_bindings.iter().flatten() {
            if self.tables.of(oid).is_some() { found.entry(oid).or_default(); }
        }
        if found.is_empty() { return found; }
        if let Ok(all) = self.body_columns(f) {
            for (oid,column) in all { found.entry(oid).or_default().insert(column); }
        }
        found
    }

    fn body_columns(&self,f: &Routine) -> Result<BTreeSet<(u32,i16)>,SqlError> {
        let mut db = self.schema().0;
        db.stack = self.stack;
        db.settings = self.settings.clone();
        db.sql_arguments = true;
        // It's the body that uses them; what the caller may do is no matter.
        db.defining_view.set(true);
        let vars = self.argument_vars(f);
        db.parameters(&vars);
        let mut all = BTreeSet::new();
        for (mut statement,ids) in sql::parse_stored(&f.body)?.into_iter().zip(&f.body_bindings) {
            let (_,facts) = db.noting(true,|| {
                let saved = db.begin_bindings(Some(ids.as_slice()),true)?;
                let result = db.bind_body(f,&mut statement);
                db.end_bindings(saved,result)
            })?;
            all.extend(facts.reads().iter().copied());
            db.written_columns(&statement,&mut all,0)?;
        }
        Ok(all)
    }

    /// Bind one statement of a body as `CREATE FUNCTION` does, in its order.
    fn bind_body(&self,f: &Routine,statement: &mut Statement) -> Result<(),SqlError> {
        self.routine_inputs(statement,&f.known)?;
        self.analyze(statement)?;
        let from = match &*statement {
            Statement::Update(s) => &s.from,
            Statement::Delete(s) => &s.from,
            Statement::Merge(s) => &s.from,
            _ => return Ok(()),
        };
        join::bind_from(self,&Scope::default(),from,None)?;
        Ok(())
    }

    /// Add the columns that a statement writes. Binding notes those it reads.
    fn written_columns(&self,statement: &Statement,all: &mut BTreeSet<(u32,i16)>,depth: usize) -> Result<(),SqlError> {
        if depth > 16 { return Ok(()); }
        let mut names: Vec<&str> = Vec::new();
        // An INSERT without a list fills the columns from the left.
        let mut count = 0usize;
        let table = match statement {
            Statement::With(ctes,body) => {
                for change in ctes.iter().filter_map(|c| c.change.as_ref()) { self.written_columns(change,all,depth.saturating_add(1))?; }
                return self.written_columns(body,all,depth.saturating_add(1));
            }
            Statement::Insert(s) => {
                match (&s.columns,&s.source) {
                    (Some(columns),_) => names.extend(columns.iter().map(|c| c.name.as_str())),
                    (None,InsertSource::Values(rows)) => count = rows.first().map_or(0,Vec::len),
                    (None,InsertSource::Select(q)) => count = self.plan(q,None,None).map_or(0,|p| self.result_columns(&p).len()),
                    (None,InsertSource::DefaultValues) => {}
                }
                // DO UPDATE has the whole new row at hand, as EXCLUDED.
                if s.conflict.as_ref().map_or(false,|c| !c.assignments.is_empty()) { count = usize::MAX; }
                &s.table
            }
            Statement::Update(s) => {
                names.extend(s.assignments.iter().map(|a| a.column.name.as_str()));
                &s.table.name
            }
            // PostgreSQL records only what a MERGE reads.
            _ => return Ok(()),
        };
        let t = self.lookup(table)?;
        for (i,c) in t.columns.iter().enumerate() {
            if i < count || names.contains(&c.name.as_str()) { all.insert((t.oid,column_number(i))); }
        }
        Ok(())
    }

    /// The functions whose bodies use a column of a table, by OID.
    pub(super) fn column_routines(&self,table: &Table,column: &str) -> Vec<(u32,String)> {
        let Some(i) = table.column_index(column) else { return Vec::new(); };
        let number = column_number(i);
        self.objects.functions.iter()
            .filter(|(_,f)| f.sql_body && f.body_bindings.iter().flatten().any(|&x| x == table.oid))
            .filter(|(_,f)| self.body_reads(f).get(&table.oid).map_or(false,|c| c.contains(&number)))
            .map(|(&id,_)| (id,self.routine_label(id))).collect()
    }

    /// What depends on a relation, `root`, through its row type or a
    /// function's body, each with the place that its OID gives it in a report.
    /// The views that read it are `dependents`' to find.
    pub(super) fn relation_users(&self,oid: u32,root: &str,gone: &Gone) -> Result<Vec<(u32,Found)>,SqlError> {
        let ty = format!("type {}",self.reg_name(2206,oid));
        let mut out = Vec::new();
        let mut at = 0u32;
        for mut f in self.dependents_of(&[oid],gone)? {
            let direct = f.on == ty;
            if direct && matches!(f.what,Dependent::View { .. }) { continue; }
            if let (true,Dependent::Function { id }) = (direct,&f.what) {
                at = *id;
                let typed = self.objects.functions.get(id).map_or(false,|r| r.args.iter().map(|a| a.ty)
                    .chain(r.outputs.iter().map(|o| o.1)).any(|t| t.element().unwrap_or(t) == Type::Named(oid)));
                if !typed { f.on = root.to_string(); }
            }
            out.push((at,f));
        }
        Ok(out)
    }
}
