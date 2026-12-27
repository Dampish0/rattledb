//! What `CREATE FUNCTION` and `DO` check in a body while they read it: the
//! syntax of the SQL inside it, the variables and labels that it names, and
//! what `RETURN` may give. A call reads the body without these checks.
use super::*;

/// What a routine returns, as far as `RETURN` cares.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Returns {
    Void,
    Procedure,
    Value,
    /// OUT parameters, which hold the result.
    Out,
    Set,
    /// A set, from OUT parameters or `RETURNS TABLE`.
    SetOut,
}

/// The routine whose body is checked.
pub struct Subject<'a> {
    pub name: &'a str,
    /// The database, which names in the SQL may be qualified with.
    pub database: &'a str,
    pub returns: Returns,
    /// The variables that the body starts with.
    pub names: Vec<String>,
}

/// The type of a declared variable, to be looked up by the engine.
pub struct Typed {
    pub at: usize,
    pub line: usize,
    pub spec: String,
}

/// A block or a loop.
struct Scope {
    label: String,
    is_loop: bool,
    /// The variables, and whether each is a constant.
    names: Vec<(String, bool)>,
}

pub(super) struct Check {
    name: String,
    database: String,
    returns: Returns,
    scopes: Vec<Scope>,
    typed: Vec<Typed>,
}

/// Which form of `RETURN` a statement is.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Form { Plain, Next, Query }

/// Read a body and check it. The types of its variables are left to the caller.
pub fn parse_checked(src: &str, subject: Subject) -> Result<(Program, Vec<Typed>)> {
    let mut p = Cursor::new(src)?;
    p.check = Some(Check {
        name: subject.name.to_string(), database: subject.database.to_string(), returns: subject.returns, typed: Vec::new(),
        scopes: vec![Scope { label: subject.name.to_string(), is_loop: false, names: subject.names.into_iter().map(|n| (n, false)).collect() }],
    });
    let program = p.program()?;
    let typed = p.check.map(|c| c.typed).unwrap_or_default();
    Ok((program, typed))
}

impl Cursor<'_> {
    /// The error `what` at the token `i`.
    pub(super) fn wrong(&self, what: &str, i: usize) -> SqlError {
        let s = self.part(i, i.saturating_add(1));
        let mut e = if s.is_empty() { err("42601", &format!("{} at end of input", what)) }
            else { err("42601", &format!("{} at or near \"{}\"", what, s)) };
        e.position = Some(self.at(i));
        e
    }

    fn refused(&self, code: &'static str, message: &str, i: usize) -> SqlError {
        let mut e = err(code, message);
        e.position = Some(self.at(i));
        e
    }

    /// The line of the token `i`, counted from 1.
    pub(super) fn line_of(&self, i: usize) -> usize {
        self.src.get(..self.at(i)).unwrap_or("").bytes().filter(|b| *b == b'\n').count().saturating_add(1)
    }

    /// `e`, which has no place in the text but was found near this line.
    fn near(&self, mut e: SqlError) -> SqlError {
        if let Some(check) = &self.check {
            e.context = Some(format!("compilation of PL/pgSQL function \"{}\" near line {}", check.name, self.line_of(self.i)));
        }
        e
    }

    /// An SQL expression up to one of `stops`, the last of which is the one
    /// that an error calls missing.
    pub(super) fn sql_expr(&mut self, stops: &[&str]) -> Result<String> {
        let start = self.i;
        let s = self.until(stops);
        if s.is_empty() { return Err(self.wrong("missing expression", self.i)); }
        self.check_sql(start, stops, true, None)?;
        Ok(s)
    }

    /// Check the SQL between the token `start` and this one. An expression is
    /// what can follow SELECT. `hole` are the tokens of an INTO clause, which
    /// isn't part of the statement.
    pub(super) fn check_sql(&self, start: usize, stops: &[&str], expression: bool, hole: Option<(usize, usize)>) -> Result<()> {
        let Some(check) = &self.check else { return Ok(()); };
        let mut depth = 0usize;
        for i in start..self.i {
            match self.token(i) {
                "(" | "[" => depth = depth.saturating_add(1),
                ")" | "]" if depth == 0 => return Err(self.wrong("mismatched parentheses", i)),
                ")" | "]" => depth = depth.saturating_sub(1),
                ";" if depth > 0 => return Err(self.wrong("mismatched parentheses", i)),
                ";" => return Err(self.unfinished(stops, i)),
                _ => {}
            }
        }
        if self.word(0).is_empty() && !stops.is_empty() {
            if depth > 0 { return Err(self.wrong("mismatched parentheses", self.i)); }
            return Err(if expression { self.unfinished(stops, self.i) } else { self.wrong("unexpected end of function definition", self.i) });
        }
        let from = self.at(start);
        let mut text = if expression { "SELECT ".to_string() } else { String::new() };
        let prefix = text.len();
        match hole {
            Some((a, b)) => {
                text.push_str(self.src.get(from..self.at(a)).unwrap_or(""));
                // Everything after it keeps its place.
                text.push_str(&" ".repeat(self.at(b).saturating_sub(self.at(a))));
                text.push_str(self.src.get(self.at(b)..self.at(self.i)).unwrap_or(""));
            }
            None => text.push_str(self.src.get(from..self.at(self.i)).unwrap_or("")),
        }
        match sql::parse_in(text.trim_end(), Some(&check.database)) {
            // What isn't supported is refused when it runs, if ever.
            Err(mut e) if e.code != "0A000" => {
                e.position = e.position.map(|p| from.saturating_add(p.saturating_sub(prefix)));
                Err(e)
            }
            _ => Ok(()),
        }
    }

    fn unfinished(&self, stops: &[&str], i: usize) -> SqlError {
        let stop = stops.last().copied().unwrap_or(";").to_ascii_uppercase();
        self.refused("42601", &format!("missing \"{}\" at end of SQL expression", stop), i)
    }

    /// Enter a block or a loop.
    pub(super) fn enter(&mut self, label: &str, is_loop: bool) {
        if let Some(check) = &mut self.check {
            check.scopes.push(Scope { label: label.to_string(), is_loop, names: Vec::new() });
        }
    }

    pub(super) fn leave(&mut self) {
        if let Some(check) = &mut self.check { check.scopes.pop(); }
    }

    /// Declare the variable `name`, which was written at the token `i`.
    pub(super) fn declared(&mut self, name: &str, constant: bool, i: usize) -> Result<()> {
        let twice = self.check.as_ref().and_then(|c| c.scopes.last())
            .map_or(false, |s| s.names.iter().any(|(n, _)| n == name));
        if twice { return Err(self.wrong("duplicate declaration", i)); }
        self.add(name, constant);
        Ok(())
    }

    /// Add a variable to the innermost block or loop.
    pub(super) fn add(&mut self, name: &str, constant: bool) {
        if let Some(scope) = self.check.as_mut().and_then(|c| c.scopes.last_mut()) { scope.names.push((name.to_string(), constant)); }
    }

    /// The type `spec` of a variable, written at the token `i`. One that's
    /// taken from another variable needs no lookup.
    pub(super) fn typed(&mut self, spec: &str, i: usize) {
        if spec.contains('%') {
            if self.is_variable(&self.name_at(i)) { return; }
            if let Some((label, Some(name), _)) = super::same_type(spec) {
                if self.is_labelled(&label, &name) { return; }
            }
        }
        let (at, line) = (self.at(i), self.line_of(i));
        if let Some(check) = &mut self.check { check.typed.push(Typed { at, line, spec: spec.to_string() }); }
    }

    fn is_variable(&self, name: &str) -> bool {
        self.check.as_ref().map_or(false, |c| c.scopes.iter().any(|s| s.names.iter().any(|(n, _)| n == name)))
    }

    /// Whether the block or routine `label` declares `name`.
    fn is_labelled(&self, label: &str, name: &str) -> bool {
        self.check.as_ref().map_or(false, |c| c.scopes.iter().any(|s| s.label == label && s.names.iter().any(|(n, _)| n == name)))
    }

    /// Refuse to give another name to a variable that doesn't exist.
    pub(super) fn check_original(&self, name: &str, i: usize) -> Result<()> {
        if self.check.is_none() || self.is_variable(name) { return Ok(()); }
        Err(self.refused("42704", &format!("variable \"{}\" does not exist", name), i))
    }

    /// Refuse to assign to `name` if there is no such variable or it can't
    /// change. The name was written at the token `i`.
    pub(super) fn check_target(&self, name: &str, i: usize) -> Result<()> {
        let Some(check) = &self.check else { return Ok(()); };
        let mut path = name.split('.');
        let (base, field) = (path.next().unwrap_or(""), path.next());
        for scope in check.scopes.iter().rev() {
            for (known, constant) in scope.names.iter().rev() {
                if known != base { continue; }
                if *constant { return Err(self.refused("22005", &format!("variable \"{}\" is declared CONSTANT", known), i)); }
                return Ok(());
            }
            if field.is_none() || scope.label != base { continue; }
            if let Some((own, constant)) = scope.names.iter().rev().find(|(n, _)| Some(n.as_str()) == field) {
                if *constant { return Err(self.refused("22005", &format!("variable \"{}\" is declared CONSTANT", own), i)); }
                return Ok(());
            }
        }
        Err(self.refused("42601", &format!("\"{}\" is not a known variable", name), i))
    }

    /// The variables of a loop, written from the token `i` on. `refusal` is
    /// what it says about one that doesn't exist.
    pub(super) fn check_loop_targets(&self, names: &[String], i: usize, refusal: &str) -> Result<()> {
        for name in names {
            let base = name.split('.').next().unwrap_or("");
            if self.check.is_some() && !self.is_variable(base)
                && !self.check.as_ref().map_or(false, |c| c.scopes.iter().any(|s| s.label == base)) {
                return Err(self.refused("42601", refusal, i));
            }
            self.check_target(name, i)?;
        }
        Ok(())
    }

    /// Whether the source of a loop, from the token `i` on, is a cursor.
    pub(super) fn is_cursor(&self, i: usize) -> bool {
        let next = self.token(i.saturating_add(1));
        self.is_variable(&self.name_at(i)) && (next == "(" || i.saturating_add(1) == self.i)
            && !matches!(self.token(i), "select" | "with" | "values" | "table" | "(")
    }

    /// Check an `EXIT` or `CONTINUE` at the token `start`, whose label is the
    /// token before this one.
    pub(super) fn check_jump(&self, exit: bool, label: &str, start: usize) -> Result<()> {
        let Some(check) = &self.check else { return Ok(()); };
        let word = if exit { "EXIT" } else { "CONTINUE" };
        if label.is_empty() {
            if check.scopes.iter().any(|s| s.is_loop) { return Ok(()); }
            return Err(self.refused("42601", &if exit { "EXIT cannot be used outside a loop, unless it has a label".to_string() }
                else { "CONTINUE cannot be used outside a loop".to_string() }, start));
        }
        let i = self.i.saturating_sub(1);
        match check.scopes.iter().rev().find(|s| s.label == label) {
            None => Err(self.refused("42601", &format!("there is no label \"{}\" attached to any block or loop enclosing this statement", label), i)),
            Some(scope) if !exit && !scope.is_loop =>
                Err(self.refused("42601", &format!("block label \"{}\" cannot be used in {}", label, word), i)),
            Some(_) => Ok(()),
        }
    }

    fn misused(&self, message: &str, i: usize) -> Result<()> { Err(self.refused("42804", message, i)) }

    /// The name at the token `i`, with or without quotes.
    fn name_at(&self, i: usize) -> String {
        match self.tokens.get(i).map(|t| &t.kind) {
            Some(K::Word { text, .. }) => text.clone(),
            Some(K::Param(n)) => format!("${}", n),
            _ => String::new(),
        }
    }

    /// Check the rest of a `RETURN` at the token `start`, without reading it.
    pub(super) fn check_return(&mut self, form: Form, start: usize) -> Result<()> {
        let Some(returns) = self.check.as_ref().map(|c| c.returns) else { return Ok(()); };
        let set = matches!(returns, Returns::Set | Returns::SetOut);
        let bare = self.word(0) == ";";
        match form {
            Form::Query if !set => return self.misused("cannot use RETURN QUERY in a non-SETOF function", start),
            Form::Query => return Ok(()),
            Form::Next if !set => return self.misused("cannot use RETURN NEXT in a non-SETOF function", start),
            Form::Next if returns == Returns::SetOut => {
                return if bare { Ok(()) } else { self.misused("RETURN NEXT cannot have a parameter in function with OUT parameters", self.i) };
            }
            Form::Plain if set => {
                if bare { return Ok(()); }
                return self.misused("RETURN cannot have a parameter in function returning set", self.i)
                    .map_err(|e: SqlError| e.with_hint("Use RETURN NEXT or RETURN QUERY.".to_string()));
            }
            Form::Plain => match returns {
                _ if bare && returns != Returns::Value => return Ok(()),
                Returns::Void => return self.misused("RETURN cannot have a parameter in function returning void", self.i),
                Returns::Procedure => return Err(self.refused("42601", "RETURN cannot have a parameter in a procedure", self.i)),
                Returns::Out => return self.misused("RETURN cannot have a parameter in function with OUT parameters", self.i),
                _ => {}
            },
            Form::Next => {}
        }
        let here = self.i;
        self.sql_expr(&[";"])?;
        self.i = here;
        Ok(())
    }

    /// Check the condition `name` of `EXCEPTION WHEN` or `RAISE`.
    pub(super) fn check_condition(&self, name: &str) -> Result<()> {
        if self.check.is_none() || crate::conditions::code(name).is_some() { return Ok(()); }
        Err(self.near(err("42704", &format!("unrecognized exception condition \"{}\"", name))))
    }

    /// Check the SQLSTATE in the token before this one.
    pub(super) fn check_state(&self, state: &str) -> Result<()> {
        if self.check.is_none() || crate::conditions::is_state(state) { return Ok(()); }
        Err(self.wrong("invalid SQLSTATE code", self.i.saturating_sub(1)))
    }

    /// Check the rest of a `RAISE`, without reading it.
    pub(super) fn check_raise(&mut self) -> Result<()> {
        if self.check.is_none() || self.word(0) == ";" { return Ok(()); }
        let start = self.i;
        if matches!(self.word(0), "debug" | "log" | "info" | "notice" | "warning" | "exception") { self.bump(); }
        if let K::String(_) = self.kind() {
            let format = self.string()?;
            let mut given = 0usize;
            while self.eat(",") {
                self.sql_expr(&[",", "using", ";"])?;
                given = given.saturating_add(1);
            }
            let wanted = format.replace("%%", "").bytes().filter(|b| *b == b'%').count();
            if given != wanted {
                let many = if given > wanted { "many" } else { "few" };
                return Err(self.near(err("42601", &format!("too {} parameters specified for RAISE", many))));
            }
        } else if self.eat("sqlstate") {
            let state = self.string()?;
            self.check_state(&state)?;
        } else if self.word(0) != "using" {
            let name = self.id()?;
            self.check_condition(&name)?;
        }
        if self.eat("using") {
            loop {
                let option = self.i;
                let known = matches!(self.word(0), "message" | "errcode" | "detail" | "hint" | "schema" | "table" | "constraint" | "column" | "datatype");
                if !known { return Err(self.wrong("unrecognized RAISE statement option", option)); }
                self.bump();
                if !self.assignment()? { return Err(self.wrong("syntax error, expected \"=\"", self.i)); }
                self.sql_expr(&[",", ";"])?;
                if !self.eat(",") { break; }
            }
        }
        if self.word(0) != ";" { return Err(self.bad()); }
        self.i = start;
        Ok(())
    }
}
