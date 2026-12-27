//! Interpret only procedural nodes. Each SQL expression is a one-column SELECT.
use super::*;
use parser::{Body, Decl, Iter, Op, Query, Stmt, Subscript};
use std::sync::Arc;
mod cursor;

enum Flow { Next, Return, Jump(bool, String) }

pub(super) struct Frame<'a, S: Spi> {
    pub spi: &'a mut S,
    vars: Vec<Var>,
    output: &'a [(String, Type)],
    rows: Vec<Vec<Value>>,
    count: usize,
    pub stacked: Option<SqlError>,
    signature: &'a str,
    set: bool,
    trigger: bool,
    /// The column definition list of the call, for a `record` result.
    columns: &'a [crate::Expected],
    /// Declarations of bound cursors, by their variable's index.
    bound: Vec<(usize, Arc<parser::Bound>)>,
    /// The line of the statement in progress.
    line: usize,
    /// Whether a variable was given another name.
    aliased: bool,
}

/// The label of the variables of a block, a loop or a routine.
fn labelled(name: &str) -> Option<Arc<String>> {
    if name.is_empty() { None } else { Some(Arc::new(name.to_string())) }
}

pub fn execute<S: Spi>(spi: &mut S, program: &Program, vars: Vec<Var>, routine: &Routine,
                       signature: &str) -> Result<Vec<Vec<Value>>> {
    let before = spi.clash(program.1);
    let result = execute_block(spi, program, vars, routine, signature);
    spi.clash(before);
    result
}

fn execute_block<S: Spi>(spi: &mut S, program: &Program, mut vars: Vec<Var>, routine: &Routine,
                         signature: &str) -> Result<Vec<Vec<Value>>> {
    vars.push(Var::new("found", Type::Bool, Value::Bool(false)));
    let mut f = Frame { spi, vars, output: &routine.outputs, rows: Vec::new(), count: 0,
        stacked: None, signature, set: routine.set, trigger: routine.trigger, columns: &routine.columns,
        bound: Vec::new(), line: 0, aliased: false };
    if !matches!(f.step(&program.0)?, Flow::Return) && !routine.set {
        if routine.trigger || routine.outputs.iter().any(|o| o.0.is_empty()) {
            return Err(err("2F005", if routine.trigger { "control reached end of trigger procedure without RETURN" }
                else { "control reached end of function without RETURN" }));
        }
        f.emit("")?;
    }
    Ok(f.rows)
}

fn assign(spi: &impl Spi, v: &mut Var, from: Type, value: &Value) -> Result<()> {
    if v.constant { return Err(err("22005", &format!("variable \"{}\" is declared CONSTANT", v.name))); }
    if v.required && value.is_null() {
        return Err(err("22004", &format!("null value cannot be assigned to variable \"{}\" declared NOT NULL", v.name)));
    }
    if v.fields.is_some() { return spi.assign_row(v,from,value); }
    let assigned = match if v.domain != 0 { spi.input(v.domain,v.ty.element().is_some(),value)? } else { None } {
        Some(converted) => converted,
        None => {
            let coerced = spi.coerce(value,from,v.ty,v.modifier)?;
            if v.domain != 0 { spi.domain(v.domain,&coerced)?; }
            coerced
        }
    };
    v.value = assigned;
    Ok(())
}

/// Whether the rows of a query come from a command that writes.
fn writes(text: &str) -> bool {
    // Almost all start with one of these, and need no look at the rest.
    let start = text.trim_start();
    let end = start.bytes().position(|b| !b.is_ascii_alphabetic()).unwrap_or(start.len());
    let apart = !start.as_bytes().get(end).map_or(false, |b| b.is_ascii_digit() || matches!(*b, b'_' | b'$') || !b.is_ascii());
    if apart && ["select", "values", "table"].iter().any(|w| start.get(..end).map_or(false, |s| s.eq_ignore_ascii_case(w))) {
        return false;
    }
    let Ok(p) = parser::Cursor::new(text) else { return true; };
    if p.word(0) != "with" { return !matches!(p.word(0), "select" | "values" | "table" | "("); }
    // The statement after the common table expressions counts, whose names
    // are after WITH, RECURSIVE or a comma.
    let mut depth = 0usize;
    let mut last = "with";
    for n in 1.. {
        let word = p.word(n);
        match word {
            "" => break,
            "(" => depth = depth.saturating_add(1),
            ")" => depth = depth.saturating_sub(1),
            _ if depth > 0 || matches!(last, "with" | "recursive" | ",") => {}
            "insert" | "update" | "delete" | "merge" => return true,
            "select" | "values" | "table" => return false,
            _ => {}
        }
        last = word;
    }
    false
}

impl<S: Spi> Frame<'_, S> {
    pub fn expr(&mut self, sql: &str) -> Result<Var> {
        let (ty, value) = self.work_out(sql)?;
        Ok(Var::new("", ty, value))
    }

    /// The type and value of an expression.
    fn work_out(&mut self, sql: &str) -> Result<(Type, Value)> {
        self.renew();
        self.spi.value(sql, &self.vars)
    }

    /// Bring the copies that stand for `ALIAS FOR` names up to date.
    fn renew(&mut self) {
        if !self.aliased { return; }
        for i in 0..self.vars.len() {
            let of = self.vars.get(i).map_or(0, |v| v.alias);
            let Some(original) = of.checked_sub(1).and_then(|n| self.vars.get(n)) else { continue; };
            let (value, fields) = (original.value.clone(), original.fields.clone());
            if let Some(v) = self.vars.get_mut(i) {
                v.value = value;
                v.fields = fields;
            }
        }
    }

    /// Where the variable `name` of the block, loop or routine `label` is.
    fn place_in(vars: &[Var], label: &str, name: &str) -> Option<usize> {
        let i = vars.iter().rposition(|v| v.name == name && v.label.as_ref().map_or(false, |l| l.as_str() == label))?;
        Some(vars.get(i)?.alias.checked_sub(1).unwrap_or(i))
    }

    /// A field that's assigned makes the row be there.
    fn filled(&mut self, name: &str) {
        let Some((row, _)) = name.split_once('.') else { return; };
        if let Ok(v) = Self::var(&mut self.vars, row) {
            if v.fields.is_some() { v.present(true); }
        }
    }

    /// Where the variable `name`, or the one that it's another name for, is.
    fn place_of(vars: &[Var], name: &str) -> Option<usize> {
        let numbered = name.strip_prefix('$').and_then(|s| s.parse::<usize>().ok()).and_then(|i| i.checked_sub(1));
        let i = match numbered { Some(i) => i, None => vars.iter().rposition(|v| v.name == name)? };
        Some(vars.get(i)?.alias.checked_sub(1).unwrap_or(i))
    }

    fn test(&mut self, sql: &str) -> Result<bool> {
        if sql.is_empty() || sql == "true" { return Ok(true); }
        let (ty, value) = self.work_out(sql)?;
        if let Value::Bool(b) = value { return Ok(b); }
        Ok(types::cast(&value, ty, Type::Bool)? == Value::Bool(true))
    }

    fn integer(&mut self, sql: &str, part: &str) -> Result<i32> {
        let v = self.expr(sql)?;
        match types::cast(&v.value, v.ty, Type::Int4)? {
            Value::Int4(n) => Ok(n),
            _ => Err(err("22004", &format!("{} of FOR loop cannot be null", part))),
        }
    }

    fn bound(&mut self, text: &str) -> Result<Option<i32>> {
        if text.is_empty() { return Ok(None); }
        let x = self.expr(text)?;
        match self.spi.coerce(&x.value,x.ty,Type::Int4,None)? {
            Value::Int4(i) => Ok(Some(i)),
            _ => Err(err("22004","array subscript in assignment must not be null")),
        }
    }

    /// Evaluate each subscript once. As in SQL, one colon makes the
    /// entire target a slice and a bare index i then means 1:i.
    fn assign_array(&mut self, name: &str, subs: &[Subscript], text: &str) -> Result<()> {
        let ty = Self::var(&mut self.vars,name)?.ty;
        let Some(element) = ty.element() else {
            // As for the column of a table, which knows jsonb and the like.
            let mut path = String::new();
            for sub in subs {
                path.push_str(&match sub {
                    Subscript::Index(i) => format!("[{}]", i),
                    Subscript::Slice(lo, hi) => format!("[{}:{}]", lo, hi),
                });
            }
            return self.assign_place(name, &path, text);
        };
        let mut indices = Vec::new();
        let mut ranges = Vec::new();
        for sub in subs {
            match sub {
                Subscript::Index(s) => {
                    let i = self.bound(s)?.ok_or_else(|| err("42601","missing array subscript"))?;
                    indices.push(i);
                    ranges.push((Some(1),Some(i)));
                }
                Subscript::Slice(lo,hi) => ranges.push((self.bound(lo)?,self.bound(hi)?)),
            }
        }
        let x = self.expr(text)?;
        let v = Self::var(&mut self.vars,name)?;
        let empty = types::Array::empty();
        let result = if indices.len() == subs.len() {
            let item = types::arrays::item(self.spi.coerce(&x.value,x.ty,element,v.modifier)?);
            if v.domain == 0 && !v.constant {
                if let Value::Array(_,a) = &mut v.value {
                    if Arc::get_mut(a).map_or(false,|a| a.put(&indices,&item)) {
                        self.filled(name);
                        return Ok(());
                    }
                }
            }
            let a = match &v.value { Value::Array(_,a) => a.as_ref(), _ => &empty };
            a.assign(&indices,item)?
        } else {
            let source = self.spi.coerce(&x.value,x.ty,ty,v.modifier)?;
            let a = match &v.value { Value::Array(_,a) => a.as_ref(), _ => &empty };
            match source {
                Value::Array(_,source) => a.assign_slice(&ranges,&source)?,
                // Nothing changes, but a NULL array becomes an empty one.
                _ => a.clone(),
            }
        };
        assign(self.spi,v,ty,&Value::Array(element,std::sync::Arc::new(result)))?;
        self.filled(name);
        Ok(())
    }

    /// Do `a := a || x` without a copy of the array, if this is one.
    fn append(&mut self, name: &str, text: &str) -> Result<bool> {
        if self.aliased || !text.contains(name) { return Ok(false); }
        let Some(at) = Self::place_of(&self.vars, name) else { return Ok(false); };
        let fit = self.vars.get(at).map_or(false, |v| matches!(v.value, Value::Array(..)) && v.domain == 0 && v.modifier.is_none() && !v.constant);
        if !fit { return Ok(false); }
        self.spi.append(text, &mut self.vars, at)
    }

    /// Assign to a part of a variable, or of a field when it has fields.
    fn assign_part(&mut self, names: &[String], path: &str, text: &str) -> Result<()> {
        let names = match names {
            [label, name, ..] if Self::place_of(&self.vars, label).is_none() && Self::place_in(&self.vars, label, name).is_some() =>
                names.get(1..).unwrap_or_default(),
            _ => names,
        };
        let [first, rest @ ..] = names else { return Ok(()); };
        let whole = names.join(".");
        let unknown = || err("42601", &format!("\"{}\" is not a known variable", whole));
        let var = Self::var(&mut self.vars, first).map_err(|_| unknown())?;
        if var.fields.is_none() && !rest.is_empty() { return Err(unknown()); }
        let (base, rest) = match (var.fields.is_some(), rest) {
            (true, [field, rest @ ..]) => (format!("{}.{}", first, field), rest),
            _ => (first.clone(), rest),
        };
        if rest.is_empty() && path.is_empty() {
            let x = self.expr(text)?;
            assign(self.spi, Self::var(&mut self.vars, &base)?, x.ty, &x.value)?;
            self.filled(&base);
            return Ok(());
        }
        let mut full = String::new();
        for name in rest { full.push_str(&format!(".\"{}\"", name.replace('"', "\"\""))); }
        full.push_str(path);
        self.assign_place(&base, &full, text)
    }

    /// Assign `text` to what `path` names in the variable or field `base`.
    fn assign_place(&mut self, base: &str, path: &str, text: &str) -> Result<()> {
        Self::var(&mut self.vars, base)?;
        self.renew();
        let found = self.spi.place(base, path, text, &self.vars)?;
        let ty = found.columns.first().map_or(Type::Unknown, |c| c.1);
        let value = found.rows.into_iter().next().and_then(|r| r.into_iter().next()).unwrap_or(Value::Null);
        assign(self.spi, Self::var(&mut self.vars, base)?, ty, &value)?;
        self.filled(base);
        Ok(())
    }

    fn var<'b>(vars: &'b mut [Var], name: &str) -> Result<&'b mut Var> {
        let mut path = name.splitn(2, '.');
        let base = path.next().unwrap_or("");
        let place = Self::place_of(vars, base);
        if let (None, Some((label, own))) = (place, name.split_once('.')) {
            if let Some(v) = Self::place_in(vars, label, own).and_then(|i| vars.get_mut(i)) { return Ok(v); }
        }
        let v = place.and_then(|i| vars.get_mut(i)).ok_or_else(|| err("42601", &format!("\"{}\" is not a known variable", base)))?;
        if let Some(field) = path.next() {
            if v.ty.oid() == 2249 && v.fields.as_ref().map_or(false, Vec::is_empty) {
                return Err(err("55000", &format!("record \"{}\" is not assigned yet", base)));
            }
            return v.fields.as_mut().and_then(|fs| fs.iter_mut().find(|f| f.name == field))
                .ok_or_else(|| err("42703", &format!("record \"{}\" has no field \"{}\"", base, field)));
        }
        Ok(v)
    }

    fn found(&mut self, yes: bool) {
        if let Ok(v) = Self::var(&mut self.vars, "found") { v.value = Value::Bool(yes); }
    }

    /// The fields of the result, if the function returns one composite value.
    fn row_result(&self) -> Option<(Type, Vec<Var>)> {
        let [(_, ty)] = self.output else { return None; };
        Some((*ty, self.spi.fields(*ty)?))
    }

    /// Whether the function returns `record`, whose columns the caller gives.
    fn record_output(&self) -> bool {
        matches!(self.output, [(name, ty)] if name.is_empty() && ty.oid() == 2249)
    }

    /// `RETURN` and `RETURN NEXT` of a function that returns `record`.
    fn emit_record(&mut self, name: &str, text: &str) -> Result<()> {
        let variable = self.vars.iter().rev().find(|v| v.name == name).filter(|v| v.fields.is_some());
        let named = variable.is_some();
        let value = match variable {
            Some(v) => {
                if self.set && v.ty.oid() == 2249 && v.fields.as_ref().map_or(false, Vec::is_empty) {
                    return Err(err("55000", &format!("record \"{}\" is not assigned yet", name))
                        .with_detail("The tuple structure of a not-yet-assigned record is indeterminate.".to_string()));
                }
                if v.fields.as_ref().map_or(false, Vec::is_empty) { Value::Null } else { v.whole() }
            }
            None => self.expr(text)?.value,
        };
        let row = match value {
            Value::Null => Value::Null,
            Value::Record(oid, parts, names) if self.columns.is_empty() => Value::Record(oid, parts, names),
            Value::Record(_, parts, _) => {
                let message = if self.set && named { "wrong record type supplied in RETURN NEXT" }
                    else { "returned record type does not match expected record type" };
                let parts: Vec<(Type, Value)> = *parts;
                match self.shaped(parts) {
                    Ok(row) => row,
                    Err(detail) => {
                        let mut error = err("42804", message).with_detail(detail);
                        if !self.set {
                            error.context = Some(format!("PL/pgSQL function {} while casting return value to function's return type",
                                self.signature));
                        }
                        return Err(error);
                    }
                }
            }
            _ => return Err(err("42804", "cannot return non-composite value from function returning composite type")),
        };
        self.rows.push(vec![row]);
        Ok(())
    }

    /// `RETURN QUERY` of a function that returns `record`.
    fn return_records(&mut self, result: Rows) -> Result<()> {
        let mismatch = |detail: String| err("42804", "structure of query does not match function result type").with_detail(detail);
        if !self.columns.is_empty() {
            let types: Vec<(Type, Value)> = result.columns.iter().map(|c| (c.1, Value::Null)).collect();
            self.shaped(types).map_err(mismatch)?;
        }
        let names = std::sync::Arc::new(result.columns.iter().map(|c| c.0.clone()).collect::<Vec<_>>());
        for values in result.rows {
            let parts: Vec<(Type, Value)> = result.columns.iter().map(|c| c.1).zip(values).collect();
            let row = if self.columns.is_empty() {
                Value::record(2249, parts, Some(names.clone()))
            } else {
                self.shaped(parts).map_err(mismatch)?
            };
            self.rows.push(vec![row]);
        }
        Ok(())
    }

    /// The row that the caller's column definition list takes, or the DETAIL
    /// that says why `parts` is not one. Only a type of the very same kind
    /// passes: PL/pgSQL converts nothing here.
    fn shaped(&self, parts: Vec<(Type, Value)>) -> std::result::Result<Value, String> {
        if parts.len() != self.columns.len() {
            return Err(format!("Number of returned columns ({}) does not match expected column count ({}).",
                parts.len(), self.columns.len()));
        }
        let mut out = Vec::new();
        for (i, ((ty, value), want)) in parts.into_iter().zip(self.columns).enumerate() {
            let refused = || format!("Returned type {} does not match expected type {} in column {}.",
                ty.name(), want.shown, i.saturating_add(1));
            if ty != want.ty { return Err(refused()); }
            // A value that the modifier would change is not of that type.
            if want.modifier.is_some() && !value.is_null() {
                if self.spi.coerce(&value, ty, ty, want.modifier).ok().as_ref() != Some(&value) { return Err(refused()); }
            }
            if want.domain != 0 && self.spi.domain(want.domain, &value).is_err() { return Err(refused()); }
            out.push((want.ty, value));
        }
        let names: Vec<String> = self.columns.iter().map(|c| c.name.clone()).collect();
        Ok(Value::record(2249, out, Some(names.into())))
    }

    fn emit(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            if self.set && self.output.iter().any(|o| o.0.is_empty()) { return Ok(()); }
            let mut row = Vec::new();
            // The output itself: a loop or DECLARE of the same name only
            // hides it, and they come after the parameters.
            for (name, _) in self.output {
                row.push(match self.vars.iter().find(|v| v.name == *name) {
                    Some(v) => v.whole(),
                    None => Self::var(&mut self.vars, name)?.whole(),
                });
            }
            self.rows.push(row);
            return Ok(());
        }
        if self.record_output() { return self.emit_record(&text.to_ascii_lowercase(), text); }
        let named = |v: &Var| v.name.len() == text.len() && v.name.bytes().zip(text.bytes()).all(|(a, b)| a == b.to_ascii_lowercase());
        let record = self.vars.iter().rev().find(|v| named(v)).filter(|v| v.fields.is_some());
        if self.trigger {
            // The row that the trigger passes on, field by field.
            if let Some(v) = record {
                if let (false, Some(fields)) = (v.value.is_null(), v.fields.as_ref()) {
                    self.rows.push(fields.iter().map(|f| f.value.clone()).collect());
                }
                return Ok(());
            }
            if text.eq_ignore_ascii_case("null") { return Ok(()); }
            match self.expr(text)?.value {
                Value::Record(_, parts, _) => self.rows.push((*parts).into_iter().map(|p| p.1).collect()),
                Value::Null => {}
                _ => return Err(err("42804", "cannot return non-composite value from function returning composite type")),
            }
            return Ok(());
        }
        let (value, from) = match record {
            Some(v) => (v.whole(), v.ty),
            None => { let (ty, value) = self.work_out(text)?; (value, ty) }
        };
        let to = self.output.first().map_or(from, |o| o.1);
        if !value.is_null() && !matches!(value, Value::Record(..)) && self.row_result().is_some() && from != Type::Unknown {
            return Err(err("42804", "cannot return non-composite value from function returning composite type"));
        }
        let value = self.spi.coerce(&value, from, to, None).map_err(|e| {
            if self.set { return e; }
            e.within(|| format!("PL/pgSQL function {} while casting return value to function's return type", self.signature))
        })?;
        self.rows.push(vec![value]);
        Ok(())
    }

    /// `RETURN QUERY`: the columns are the outputs, or the fields of the one
    /// composite output.
    fn return_query(&mut self, result: Rows) -> Result<()> {
        if self.record_output() { return self.return_records(result); }
        let row = self.row_result();
        let expected: Vec<(String, Type)> = match &row {
            Some((_, fields)) => fields.iter().map(|f| (f.name.clone(), f.ty)).collect(),
            None => self.output.to_vec(),
        };
        let mismatch = |detail: String| err("42804", "structure of query does not match function result type").with_detail(detail);
        if result.columns.len() != expected.len() {
            return Err(mismatch(format!("Number of returned columns ({}) does not match expected column count ({}).",
                result.columns.len(), expected.len())));
        }
        for (i, (got, want)) in result.columns.iter().zip(&expected).enumerate() {
            if got.1 != want.1 {
                return Err(mismatch(format!("Returned type {} does not match expected type {} in column {}.",
                    got.1.name(), want.1.name(), i.saturating_add(1))));
            }
        }
        match row {
            Some((ty, fields)) => self.rows.extend(result.rows.into_iter().map(|values|
                vec![Value::record(ty.oid(), fields.iter().map(|f| f.ty).zip(values).collect(), None)])),
            None => self.rows.extend(result.rows),
        }
        Ok(())
    }

    /// `name type`, where the type may be that of a variable: `v%TYPE`.
    fn declare(&self, name: &str, spec: &str) -> Result<Var> {
        if let Some((base, field, array)) = parser::same_type(spec) {
            let found = match (self.vars.iter().rev().find(|v| v.name == base), field) {
                (Some(v), Some(field)) => v.fields.as_ref().and_then(|f| f.iter().find(|f| f.name == field)),
                (None, Some(field)) => Self::place_in(&self.vars, &base, &field).and_then(|i| self.vars.get(i)),
                (v, None) => v,
            };
            if let Some(v) = found {
                let mut copy = v.clone();
                copy.name = name.to_string();
                copy.alias = 0;
                copy.label = None;
                copy.constant = false;
                copy.required = false;
                if array {
                    copy.ty = copy.ty.array();
                    copy.fields = None;
                } else if let Some(fields) = &mut copy.fields {
                    for f in fields { f.value = Value::Null; }
                }
                copy.value = Value::Null;
                return Ok(copy);
            }
        }
        self.spi.declare(name, spec)
    }

    fn body(&mut self, body: &Body) -> Result<Flow> {
        for s in body {
            self.spi.check()?;
            let flow = self.step(s)?;
            if !matches!(flow, Flow::Next) { return Ok(flow); }
        }
        Ok(Flow::Next)
    }

    fn block(&mut self, label: &str, decls: &[Decl], body: &Body, handlers: &[(Vec<String>, Body)]) -> Result<Flow> {
        let label = labelled(label);
        for decl in decls {
            if !decl.alias.is_empty() {
                let of = Self::place_of(&self.vars, &decl.alias);
                let Some((i, original)) = of.and_then(|i| Some((i, self.vars.get(i)?))) else {
                    return Err(err("42704", &format!("variable \"{}\" does not exist", decl.alias)));
                };
                let mut v = original.clone();
                v.name = decl.name.clone();
                v.alias = i.saturating_add(1);
                v.label = label.clone();
                self.vars.push(v);
                self.aliased = true;
                continue;
            }
            let mut v = self.declare(&decl.name, &decl.spec)?;
            v.required = decl.required;
            if !decl.init.is_empty() {
                let set = self.expr(&decl.init).and_then(|x| {
                    // Unlike an assignment, this doesn't read a row from text.
                    if v.fields.is_some() && !matches!(x.value, Value::Null | Value::Record(..)) {
                        return Err(err("42804", "cannot assign non-composite value to a record variable"));
                    }
                    assign(self.spi, &mut v, x.ty, &x.value)
                });
                set.map_err(|e| e.within(|| format!("PL/pgSQL function {} line {} during statement block local variable initialization",
                    self.signature, self.line)))?;
            } else if v.required {
                return Err(err("23502", &format!("variable \"{}\" must have a default value, since it's declared NOT NULL", v.name)));
            }
            v.constant = decl.constant;
            v.label = label.clone();
            if let Some(cursor) = &decl.cursor { self.bound.push((self.vars.len(), cursor.clone())); }
            self.vars.push(v);
        }
        if handlers.is_empty() { return self.body(body); }
        let mark = self.spi.mark()?;
        self.spi.nest(Nest::Subtransaction, true);
        let done = self.body(body);
        self.spi.nest(Nest::Subtransaction, false);
        let e = match done { Ok(flow) => return Ok(flow), Err(e) => e };
        // Variables retain their values. Undo the database before the handler.
        self.spi.rollback(mark)?;
        for (conds, handler) in handlers {
            if conds.iter().any(|c| errors::matches(c, e.state())) {
                self.vars.push(Var::text("sqlstate", e.state()));
                self.vars.push(Var::text("sqlerrm", &e.message));
                let prev = self.stacked.replace(e);
                let result = self.body(handler);
                self.stacked = prev;
                return result;
            }
        }
        Err(e)
    }

    fn query(&mut self, q: &Query) -> Result<Rows> { Ok(self.query_kind(q)?.0) }

    /// The rows of `q`, and whether it's a command that writes.
    fn query_kind(&mut self, q: &Query) -> Result<(Rows, bool)> {
        self.renew();
        if !q.dynamic { return Ok((self.spi.query(&q.text, &self.vars, false)?, writes(&q.text))); }
        let text = types::format_text(&self.expr(&q.text)?.value)
            .ok_or_else(|| err("22004", "query string argument of EXECUTE is null"))?;
        let mut args = Vec::new();
        for arg in &q.args { args.push(self.expr(arg)?); }
        Ok((self.spi.query(&text, &args, true)?, writes(&text)))
    }

    /// `CALL` assigns each output parameter to the variable in its place.
    fn call(&mut self, text: &str) -> Result<()> {
        let (rows, names) = self.spi.call(text, &self.vars)?;
        let Some(row) = rows.rows.first() else { return Ok(()); };
        for ((name, value), column) in names.iter().zip(row).zip(&rows.columns) {
            assign(self.spi, Self::var(&mut self.vars, name)?, column.1, value)?;
            self.filled(name);
        }
        Ok(())
    }

    fn into(&mut self, names: &[String], cols: &[(String, Type)], row: &[Value]) -> Result<()> {
        if let [name] = names {
            let v = Self::var(&mut self.vars, name)?;
            let anonymous = v.ty.oid() == 2249;
            if let Some(fields) = &mut v.fields {
                // `record` takes the columns of each query anew.
                if anonymous {
                    *fields = cols.iter().map(|(n,t)| Var::new(n,*t,Value::Null)).collect();
                }
                for (i,f) in fields.iter_mut().enumerate() {
                    assign(self.spi, f, cols.get(i).map_or(Type::Unknown, |c| c.1), row.get(i).unwrap_or(&Value::Null))?;
                }
                // Without a row it's one of NULLs.
                v.present(!cols.is_empty());
                return Ok(());
            }
        }
        for (i,name) in names.iter().enumerate() {
            assign(self.spi, Self::var(&mut self.vars, name)?, cols.get(i).map_or(Type::Unknown, |c| c.1), row.get(i).unwrap_or(&Value::Null))?;
        }
        Ok(())
    }

    fn sql(&mut self, q: &Query, ret: bool, perform: bool) -> Result<()> {
        let (result, writes) = self.query_kind(q)?;
        self.count = result.count;
        if !q.dynamic || ret { self.found(self.count > 0); }
        if ret {
            let (signature,line) = (self.signature,self.line);
            self.return_query(result).map_err(|mut e| {
                if !q.dynamic {
                    e.context = Some(format!("SQL statement \"{}\"\nPL/pgSQL function {} line {} at RETURN QUERY",q.text.trim(),signature,line));
                }
                e
            })?;
        }
        else if !q.into.is_empty() {
            if q.strict && result.rows.is_empty() { return Err(err("P0002", "query returned no rows")); }
            if result.rows.len() > 1 && (q.strict || !q.dynamic && writes) {
                let mut e = err("P0003", "query returned more than one row");
                if !q.dynamic { e = e.with_hint("Make sure the query returns a single row, or use LIMIT 1.".to_string()); }
                return Err(e);
            }
            self.into(&q.into, &result.columns, result.rows.first().map_or(&[], |r| r.as_slice()))?;
        } else if !perform && !q.dynamic && !result.columns.is_empty() {
            let mut e = err("42601", "query has no destination for result data");
            if !writes { e = e.with_hint("If you want to discard the results of a SELECT, use PERFORM instead.".to_string()); }
            return Err(e);
        }
        Ok(())
    }

    /// FOREACH snapshots the expression once. Consecutive runs of the
    /// flat buffer form slices with the original trailing lower bounds.
    fn foreach(&mut self, label: &str, body: &Body, name: &str, rank: usize, sql: &str) -> Result<Flow> {
        let input = self.expr(sql)?;
        let (element,a) = match input.value {
            Value::Array(t,a) => (t,a),
            Value::Null => return Err(err("22004","FOREACH expression must not be null")),
            _ => return Err(err("42804",&format!("FOREACH expression must yield an array, not type {}",input.ty.name()))),
        };
        let dims = a.shape();
        if rank > dims.len() {
            return Err(err("2202E",&format!("slice dimension ({}) is out of the valid range 0..{}",rank,dims.len())));
        }
        let array = Self::var(&mut self.vars,name)?.ty.element().is_some();
        if rank > 0 && !array { return Err(err("42804","FOREACH ... SLICE loop variable must be of an array type")); }
        if rank == 0 && array { return Err(err("42804","FOREACH loop variable must not be of an array type")); }
        let shape: Vec<_> = dims.iter().skip(dims.len().saturating_sub(rank)).copied().collect();
        let mut width = 1usize;
        for &(len,_) in &shape {
            width = width.checked_mul(len as usize).ok_or_else(|| err("54000","array size exceeds the maximum allowed"))?;
        }
        let mut items = a.unnest();
        let mut ran = false;
        while let Some(first) = items.next() {
            self.spi.check()?;
            let (ty,value) = if rank == 0 {
                (element,first.clone().unwrap_or(Value::Null))
            } else {
                let mut values = vec![first.clone()];
                values.extend(items.by_ref().take(width.saturating_sub(1)).cloned());
                (input.ty,Value::Array(element,std::sync::Arc::new(types::Array::new(shape.clone(),values)?)))
            };
            assign(self.spi,Self::var(&mut self.vars,name)?,ty,&value)?;
            ran = true;
            match self.body(body)? {
                Flow::Next => {}
                Flow::Jump(exit,l) if l.is_empty() || l == label => if exit { break; },
                flow => { self.found(true); return Ok(flow); }
            }
        }
        self.found(ran);
        Ok(Flow::Next)
    }

    /// Run `body` for each of the rows.
    fn rows_loop(&mut self, label: &str, names: &[String], rows: Rows, body: &Body) -> Result<Flow> {
        let Rows { columns, rows, .. } = rows;
        let bytes = self.spi.hold(&rows)?;
        let done = self.rows_of(label,names,&columns,rows,body);
        self.spi.release(bytes);
        done
    }

    fn rows_of(&mut self, label: &str, names: &[String], columns: &[(String,Type)], rows: Vec<Vec<Value>>, body: &Body)
        -> Result<Flow> {
        let mut ran = false;
        if rows.is_empty() { self.into(names, columns, &[])?; }
        for row in rows {
            self.spi.check()?;
            self.into(names, columns, &row)?;
            ran = true;
            match self.body(body)? {
                Flow::Next => {}
                Flow::Jump(exit, l) if l.is_empty() || l == label => if exit { break; },
                flow => { self.found(true); return Ok(flow); }
            }
        }
        self.found(ran);
        Ok(Flow::Next)
    }

    fn iteration(&mut self, label: &str, iter: &Iter, body: &Body) -> Result<Flow> {
        let mut range = None;
        match iter {
            Iter::Range(name, reverse, a, b, by) => {
                let start = self.integer(a, "lower bound")?;
                let end = self.integer(b, "upper bound")?;
                let step = self.integer(by, "BY value")?;
                if step <= 0 { return Err(err("22023", "BY value of FOR loop must be greater than zero")); }
                let mut v = Var::new(name, Type::Int4, Value::Null);
                v.label = labelled(label);
                self.vars.push(v);
                range = Some((Some(start), end, if *reverse { -step } else { step }));
            }
            Iter::Query(names, q) => {
                if !q.dynamic {
                    if let Some((name,index,args)) = self.loop_cursor(&q.text)? {
                        return self.cursor_loop(label,names,body,&name,index,&args);
                    }
                }
                let (r, writes) = self.query_kind(q)?;
                self.spi.portal();
                if !writes { return self.rows_loop(label, names, r, body); }
                self.spi.nest(Nest::WritingLoop, true);
                let done = self.rows_loop(label, names, r, body);
                self.spi.nest(Nest::WritingLoop, false);
                return done;
            }
            Iter::Array(name,rank,sql) => return self.foreach(label,body,name,*rank,sql),
            Iter::While(_) => {}
        }
        let mut ran = false;
        loop {
            self.spi.check()?;
            if let Iter::While(cond) = iter { if !self.test(cond)? { break; } }
            if let Some((next,end,step)) = &mut range {
                let n = match *next { Some(n) => n, None => break };
                if if *step < 0 { n < *end } else { n > *end } { break; }
                if let Some(v) = self.vars.last_mut() { v.value = Value::Int4(n); }
                *next = n.checked_add(*step);
            }
            ran = true;
            match self.body(body)? {
                Flow::Next => {}
                Flow::Jump(exit, l) if l.is_empty() || l == label => if exit { break; },
                flow => { if range.is_some() { self.found(true); } return Ok(flow); }
            }
        }
        // `LOOP` and `WHILE` leave FOUND alone.
        if range.is_some() { self.found(ran); }
        Ok(Flow::Next)
    }

    fn step(&mut self, s: &Stmt) -> Result<Flow> {
        self.renew();
        let n = self.vars.len();
        self.line = s.0;
        let kept = self.rows.len();
        let mut result = self.op(&s.1);
        // `RETURN NEXT` and `RETURN QUERY` add to the result. A statement
        // around others sees their rows again, which only counts them high.
        if matches!(s.1,Op::Return(..) | Op::Sql(_,true,_)) {
            if let Some(added) = self.rows.get(kept..) {
                if let Err(e) = self.spi.hold(added) { result = Err(e); }
            }
        }
        self.vars.truncate(n);
        self.bound.retain(|b| b.0 < n);
        result.map_err(|mut e| {
            e = e.within(|| {
                let op = match s.1 {
                    Op::Raise(_) => "RAISE", Op::Assert(..) => "ASSERT", Op::Assign(..) | Op::Place(..) => "assignment",
                    Op::Return(next,_) => if next { "RETURN NEXT" } else { "RETURN" },
                    Op::Branch(ref subject,..) => if subject.is_some() { "CASE" } else { "IF" },
                    Op::Loop(_, ref iter, _) => match iter {
                        Iter::While(cond) => if cond == "true" { "LOOP" } else { "WHILE" },
                        Iter::Range(..) => "FOR with integer loop variable",
                        Iter::Query(_, q) => if q.dynamic { "FOR over EXECUTE statement" } else { "FOR over SELECT rows" },
                        Iter::Array(..) => "FOREACH over array",
                    },
                    Op::Jump(exit,..) => if exit { "EXIT" } else { "CONTINUE" },
                    Op::Diagnostics(stacked,_) => if stacked { "GET STACKED DIAGNOSTICS" } else { "GET DIAGNOSTICS" },
                    Op::Block(..) => "statement block", Op::Open(..) => "OPEN", Op::Close(_) => "CLOSE",
                    Op::Fetch(_,_,ref into) => if into.is_empty() { "MOVE" } else { "FETCH" },
                    Op::Sql(_,true,_) => "RETURN QUERY", Op::Sql(_,_,true) => "PERFORM",
                    Op::Sql(ref q,..) if q.dynamic => "EXECUTE",
                    Op::End(true,_) => "COMMIT", Op::End(false,_) => "ROLLBACK", Op::Call(_) => "CALL",
                    _ => "SQL statement",
                };
                format!("PL/pgSQL function {} line {} at {}", self.signature, s.0, op)
            });
            e.position = None;
            e
        })
    }

    fn op(&mut self, op: &Op) -> Result<Flow> {
        match op {
            Op::Null => {}
            Op::End(commit, chain) => self.spi.turn(*commit, *chain)?,
            Op::Call(text) => self.call(text)?,
            Op::Open(name, open) => self.open(name, open)?,
            Op::Fetch(name, direction, into) => self.fetch(name, direction, into)?,
            Op::Close(name) => self.close(name)?,
            Op::Assign(_, _, s) | Op::Place(_, _, s) if s.is_empty() => return Err(err("42601", "assignment source returned 0 columns")),
            Op::Assign(n, subs, s) if !subs.is_empty() => self.assign_array(n,subs,s)?,
            Op::Assign(n, _, s) if self.append(n, s)? => {}
            Op::Assign(n, _, s) => {
                let x = self.expr(s)?;
                assign(self.spi, Self::var(&mut self.vars, n)?, x.ty, &x.value)?;
                self.filled(n);
            }
            Op::Place(names, path, s) => self.assign_part(names, path, s)?,
            Op::Block(label, decls, body, handlers) => {
                return match self.block(label, decls, body, handlers)? {
                    Flow::Jump(true, l) if !l.is_empty() && *label == l => Ok(Flow::Next),
                    flow => Ok(flow),
                };
            }
            Op::Branch(subject, arms, other) => {
                let simple = subject.as_ref().filter(|s| !s.is_empty());
                if let Some(s) = simple {
                    let mut v = self.expr(s)?;
                    v.name = "__case_operand".to_string();
                    self.vars.push(v);
                }
                for (cond, body) in arms {
                    let yes = if simple.is_some() { self.test(&format!("__case_operand IN ({})", cond))? }
                        else { self.test(cond)? };
                    if yes { return self.body(body); }
                }
                if let Some(body) = other { return self.body(body); }
                if subject.is_some() {
                    return Err(err("20000", "case not found").with_hint("CASE statement is missing ELSE part.".to_string()));
                }
            }
            Op::Jump(exit, label, cond) => if self.test(cond)? { return Ok(Flow::Jump(*exit, label.clone())); },
            Op::Loop(label, iter, body) => return self.iteration(label, iter, body),
            Op::Return(next, text) => {
                if *next || !self.set { self.emit(text)?; }
                if !next { return Ok(Flow::Return); }
            }
            Op::Sql(q, ret, perform) => self.sql(q, *ret, *perform)?,
            Op::Raise(s) => self.raise(s)?,
            Op::Assert(cond, msg) => if self.spi.asserts() && !self.test(cond)? {
                let m = if msg.is_empty() { None } else { types::format_text(&self.expr(msg)?.value) };
                return Err(err("P0004", m.as_deref().unwrap_or("assertion failed")));
            }
            Op::Diagnostics(stacked, pairs) => {
                for (name,key) in pairs {
                    if *stacked {
                        let value = self.diagnostic(key)?;
                        assign(self.spi, Self::var(&mut self.vars, name)?, Type::Text, &Value::Text(value))?;
                    } else if key == "row_count" {
                        let n = i64::try_from(self.count).unwrap_or(i64::MAX);
                        assign(self.spi, Self::var(&mut self.vars, name)?, Type::Int8, &Value::Int8(n))?;
                    } else { return Err(err("42601", "unrecognized GET DIAGNOSTICS item")); }
                }
            }
        }
        Ok(Flow::Next)
    }
}
