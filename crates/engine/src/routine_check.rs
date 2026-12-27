//! What `CREATE FUNCTION` and `DO` check in a body before anything runs: a
//! PL/pgSQL body as its compiler does, and an SQL body by planning its
//! statements and comparing the last one with the declared result.
//! `check_function_bodies = off` turns it off for the former.
use super::*;
use bind::{Bound, Coercion, Kind};
use plpgsql::{Declared, Returns, Subject, Var};
use sql::Statement;

/// What the last statement of a body gives.
pub(super) enum Final {
    Rows(Vec<Column>),
    Nothing,
    /// It uses something that isn't supported, which a call reports.
    Unknown,
}

/// `e`, whose position is one in the string that starts at the byte `at` of
/// the statement `src`, at its place in the statement.
fn placed(mut e: SqlError, src: &str, at: usize) -> SqlError {
    e.position = e.position.and_then(|p| place(src.get(at..)?, p)).and_then(|p| at.checked_add(p));
    e
}

/// Where the byte `p` of the value of the string that `literal` starts with is
/// written. `None` if an escape stands for something else than itself.
fn place(literal: &str, p: usize) -> Option<usize> {
    if let Some(rest) = literal.strip_prefix('$') {
        return rest.find('$')?.checked_add(2)?.checked_add(p);
    }
    let bytes = literal.as_bytes();
    let (mut i, escapes) = match bytes {
        [b'\'', ..] => (1usize, false),
        [b'e' | b'E', b'\'', ..] => (2usize, true),
        _ => return None,
    };
    for _ in 0..p {
        let next = bytes.get(i.checked_add(1)?).copied();
        let two = match bytes.get(i)? {
            b'\'' if next == Some(b'\'') => true,
            b'\'' => return None,
            b'\\' if escapes => {
                if next.map_or(true, |n| n.is_ascii_alphanumeric()) { return None; }
                true
            }
            _ => false,
        };
        i = i.checked_add(if two { 2 } else { 1 })?;
    }
    Some(i)
}

/// An error in the body of `f`, which the statement `src` creates. The body
/// `RETURN x` is kept as `SELECT x`.
pub(super) fn in_body(mut e: SqlError, f: &plpgsql::Routine, src: &str) -> SqlError {
    if !f.sql_body { return placed(e, src, f.body_at); }
    let same = src.get(f.body_at..).is_some_and(|s| s.starts_with(f.body.as_str()));
    let before = if same { 0 } else { "SELECT ".len() };
    e.position = e.position.and_then(|p| p.saturating_sub(before).checked_add(f.body_at));
    e
}

/// The names that a routine's body starts with.
fn variables(f: &plpgsql::Routine) -> Vec<String> {
    let mut names = vec!["found".to_string()];
    for (i, a) in f.args.iter().enumerate() {
        names.push(format!("${}", i.saturating_add(1)));
        if !a.name.is_empty() { names.push(a.name.clone()); }
    }
    for (name, _) in &f.outputs { if !name.is_empty() { names.push(name.clone()); } }
    let more: &[&str] = if f.trigger {
        &["new", "old", "tg_name", "tg_when", "tg_level", "tg_op", "tg_relid", "tg_relname", "tg_table_name", "tg_table_schema", "tg_nargs", "tg_argv"]
    } else if f.event { &["tg_event", "tg_tag"] } else { &[] };
    for name in more { names.push(name.to_string()); }
    names
}

fn returns(f: &plpgsql::Routine) -> Returns {
    let out = f.table_result || f.args.iter().any(|a| a.mode == "out" || a.mode == "inout");
    if f.set { return if out { Returns::SetOut } else { Returns::Set }; }
    if out { return Returns::Out; }
    if f.procedure { return Returns::Procedure; }
    if f.event || f.outputs.is_empty() && !f.trigger { Returns::Void } else { Returns::Value }
}

impl Engine {
    /// The program of a `DO` in the statement `src`, where an error has its
    /// position.
    pub(super) fn block_program(&self, body: &str, src: &str) -> Result<plpgsql::Program, SqlError> {
        // Nothing before the body of a `DO` but its language has quotes.
        let at = src.find(['\'', '$']).unwrap_or(0);
        self.checked_program("inline_code_block", body, src, at, Returns::Void, vec!["found".to_string()])
    }

    fn checked_program(&self, name: &str, body: &str, src: &str, at: usize, returns: Returns, names: Vec<String>)
        -> Result<plpgsql::Program, SqlError> {
        let subject = Subject { name, database: &self.settings.database, returns, names };
        let (program, types) = plpgsql::parse_checked(body, subject).map_err(|e| placed(e, src, at))?;
        for t in &types {
            let Err(mut e) = self.declare_var("", &t.spec) else { continue; };
            if e.code == "0A000" { continue; }
            if matches!(e.code, "42P01" | "42703") {
                e.position = None;
                e.context = Some(format!("compilation of PL/pgSQL function \"{}\" near line {}", name, t.line));
                return Err(e);
            }
            e.position = Some(t.at);
            return Err(placed(e, src, at));
        }
        Ok(program)
    }

    /// Check the body of the new routine `f`, which the statement `src`
    /// creates. The routine is there already, so that it may call itself.
    /// `last` is what a body without quotes gives, which was planned already.
    pub(super) fn check_body(&mut self, f: &plpgsql::Routine, src: &str, last: Option<Final>) -> Result<(), SqlError> {
        if self.settings.current("check_function_bodies")?.as_deref() == Some("off") { return Ok(()); }
        if f.language == "plpgsql" {
            let settings = self.settings.clone();
            let found = match self.options_config(f) {
                Ok(()) => self.checked_program(&f.name, &f.body, src, f.body_at, returns(f), variables(f)).map(drop),
                Err(e) => Err(e),
            };
            self.settings = settings;
            return found;
        }
        let last = match last {
            Some(last) => last,
            None => {
                let statements = sql::parse_in(&f.body, Some(&self.settings.database)).map_err(|e| in_body(e, f, src))?;
                // The types of a polymorphic body are known when it's called.
                if f.args.iter().any(|a| a.declared.poly != 0) { return Ok(()); }
                let settings = self.settings.clone();
                let params = self.params.take();
                let locals = std::mem::take(&mut self.locals);
                let arguments = self.sql_arguments;
                let found = self.plan_statements(f, &statements);
                self.settings = settings;
                self.params = params;
                self.locals = locals;
                self.sql_arguments = arguments;
                found.map_err(|e| if e.position.is_some() { in_body(e, f, src) } else { within(e, &f.name) })?
            }
        };
        self.check_final(f, last).map_err(|e| within(e, &f.name))
    }

    /// Give this session the settings that the new routine `f` runs with.
    fn options_config(&mut self, f: &plpgsql::Routine) -> Result<(), SqlError> {
        let mut config = f.config.clone();
        routine_options::merge(&mut config, &f.options)?;
        self.enter_config(&config)
    }

    /// The input arguments of `f` as variables that are NULL.
    pub(super) fn argument_vars(&self, f: &plpgsql::Routine) -> Vec<Var> {
        let label = std::sync::Arc::new(f.name.clone());
        f.args.iter().filter(|a| a.mode != "out").map(|a| {
            let mut v = self.typed_var(&a.name, a.ty, a.declared.domain, Value::Null);
            v.label = Some(label.clone());
            v
        }).collect()
    }

    /// Plan every statement of an SQL body without running any.
    fn plan_statements(&mut self, f: &plpgsql::Routine, statements: &[Statement]) -> Result<Final, SqlError> {
        self.options_config(f)?;
        self.sql_arguments = true;
        let vars = self.argument_vars(f);
        self.parameters(&vars);
        let mut last = Final::Nothing;
        for stmt in statements {
            last = match self.plan_statement(stmt) {
                Err(e) if e.code == "0A000" => Final::Unknown,
                // Who may do it only matters when it runs.
                Err(e) if e.code == "42501" => if silent(stmt) { Final::Nothing } else { Final::Unknown },
                found => found?,
            };
        }
        Ok(last)
    }

    fn plan_statement(&self, stmt: &Statement) -> Result<Final, SqlError> {
        let from = match stmt {
            Statement::Update(s) => Some(&s.from),
            Statement::Delete(s) => Some(&s.from),
            Statement::Merge(s) => Some(&s.from),
            Statement::Select(_) | Statement::Insert(_) | Statement::With(..) | Statement::Call(_)
                | Statement::Explain(_) | Statement::DeclareCursor(_) => None,
            Statement::TableAs(_, _, _, query, _) => {
                self.plan(query, None, None)?;
                return Ok(Final::Nothing);
            }
            _ => return Ok(Final::Nothing),
        };
        let columns = self.analyze(stmt)?;
        // The plan of a change leaves its joined sources to the scan.
        if let Some(from) = from { join::bind_from(self, &Scope::default(), from, None)?; }
        Ok(final_of(stmt, columns))
    }

    /// Refuse a last statement that doesn't give the declared result.
    fn check_final(&mut self, f: &plpgsql::Routine, last: Final) -> Result<(), SqlError> {
        let ([(_, first), ..], [declared, ..]) = (f.outputs.as_slice(), f.results.as_slice()) else { return Ok(()); };
        if f.trigger || f.event { return Ok(()); }
        let (first, declared) = (*first, declared.clone());
        let record = f.procedure || f.outputs.len() > 1;
        let label = if record { "record".to_string() } else { self.declared_label(first, &declared) };
        let mismatch = |detail: String| Err(SqlError::new("42P13", format!("return type mismatch in function declared to return {}", label))
            .with_detail(detail));
        let columns = match last {
            Final::Rows(columns) => columns,
            Final::Nothing => return mismatch("Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.".to_string()),
            Final::Unknown => return Ok(()),
        };
        if !record && first.oid() == 2249 { return Ok(()); }
        let fields: Vec<(Type, u32)> = if record {
            f.outputs.iter().zip(&f.results).map(|((_, ty), d)| (*ty, d.domain)).collect()
        } else if self.has_fields(first) {
            self.row_columns(first.oid()).unwrap_or_default().iter().map(|c| (c.ty, c.domain)).collect()
        } else {
            let [column] = columns.as_slice() else { return mismatch("Final statement must return exactly one column.".to_string()); };
            if self.assignable(column.type_oid, first, declared.domain)? { return Ok(()); }
            return mismatch(format!("Actual return type is {}.", self.column_label(column.type_oid)));
        };
        if let ([column], false) = (columns.as_slice(), f.procedure) {
            // One column may hold the whole row.
            let whole = if record { Type::Named(2249) } else { first };
            let row = column.type_oid == 2249 || self.has_fields(Type::Named(column.type_oid));
            if row && self.assignable(column.type_oid, whole, 0)? { return Ok(()); }
        }
        for (i, column) in columns.iter().enumerate() {
            let Some(&(ty, domain)) = fields.get(i) else { return mismatch("Final statement returns too many columns.".to_string()); };
            if self.assignable(column.type_oid, ty, domain)? { continue; }
            let wanted = self.declared_label(ty, &Declared { domain, ..Declared::default() });
            return mismatch(format!("Final statement returns {} instead of {} at column {}.", self.column_label(column.type_oid), wanted, i.saturating_add(1)));
        }
        if columns.len() < fields.len() { return mismatch("Final statement returns too few columns.".to_string()); }
        Ok(())
    }

    /// The type of a column or value of the type `ty`, or of the domain
    /// `domain` over it, as an error names it.
    pub(super) fn declared_type(&self, ty: Type, domain: u32) -> String {
        let array = domain != 0 && ty.element().is_some() && self.user_parameter(domain).map_or(true, |(own, _)| own.element().is_none());
        self.declared_label(ty, &Declared { domain, array, ..Declared::default() })
    }

    pub(super) fn column_label(&self, oid: u32) -> String {
        if let Some((ty, domain)) = self.user_parameter(oid) {
            return self.declared_label(ty, &Declared { domain, array: domain != 0 && ty.element().is_some(), ..Declared::default() });
        }
        builtin::format_type(oid, None).or_else(|| self.type_label(oid)).unwrap_or_else(|| "???".to_string())
    }

    /// Whether a value of the type `oid` can be assigned to one of the type
    /// `to`, or of the domain `domain` over it.
    fn assignable(&self, oid: u32, to: Type, domain: u32) -> Result<bool, SqlError> {
        let array = to.element().is_some();
        let built_in = builtin_domains::is(domain);
        if built_in && oid == builtin_domains::wire_oid(domain, array) { return Ok(true); }
        let from = match self.user_parameter(oid) {
            Some((ty, _)) => ty,
            None => match parameter_type(oid) { Ok(ty) => ty, Err(_) => return Ok(true) },
        };
        if from == to && !built_in || from == Type::Unknown { return Ok(true); }
        if let (Type::Named(2249), Type::Named(id)) | (Type::Named(id), Type::Named(2249)) = (from, to) {
            return Ok(id == 2249 || self.has_fields(Type::Named(id)));
        }
        let mut binder = Binder::query(self, None, "RETURN");
        let value = Bound::new(Kind::Param(1), from, 0);
        if built_in { return Ok(binder.builtin_coerce(value, domain, array, false)?.is_some()); }
        if let Some(found) = binder.user_conversion(&value, to, Coercion::Assignment, 0)? { return Ok(found.is_some()); }
        if matches!(to.element().unwrap_or(to), Type::Named(_)) { return Ok(from == to); }
        Ok(binder.try_coerce(value, to, None, Coercion::Assignment, 0)?.is_some())
    }
}

/// What `stmt`, whose result has these columns, gives as the last of a body.
pub(super) fn final_of(stmt: &Statement, columns: Option<Vec<Column>>) -> Final {
    let query = matches!(stmt, Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
        | Statement::Merge(_) | Statement::With(..));
    match columns { Some(columns) if query => Final::Rows(columns), _ => Final::Nothing }
}

/// Whether `stmt` changes rows without giving any.
fn silent(stmt: &Statement) -> bool {
    match stmt {
        Statement::Insert(s) => s.returning.is_empty(),
        Statement::Update(s) => s.returning.is_empty(),
        Statement::Delete(s) => s.returning.is_empty(),
        Statement::Merge(s) => s.returning.is_empty(),
        _ => false,
    }
}

fn within(mut e: SqlError, name: &str) -> SqlError {
    e.context = Some(format!("SQL function \"{}\"", name));
    e
}
