//! Reuse SQL token boundaries for strings, comments and quoted names.
use super::*;
use sql::lexer::{tokenize, Token, TokenKind as K};
use std::sync::Arc;
mod cursor;
mod check;
pub use check::{parse_checked, Returns, Subject, Typed};
use check::Form;

/// The parser's place in a body. (Not an SQL cursor.)
pub struct Cursor<'a> {
    pub src: &'a str,
    tokens: Vec<Token>,
    pub i: usize,
    /// Set while a new routine's body is read.
    check: Option<check::Check>,
}

impl<'a> Cursor<'a> {
    pub fn new(src: &'a str) -> Result<Self> {
        Ok(Self { src, tokens: tokenize(src)?, i: 0, check: None })
    }

    pub fn at(&self, i: usize) -> usize {
        self.tokens.get(i).map_or(self.src.len(), |t| t.start)
    }

    /// Where the token at `i` ends.
    pub fn end_of(&self, i: usize) -> usize {
        self.tokens.get(i).map_or(self.src.len(), |t| t.end)
    }

    /// Go to the first token at or after the byte `at`.
    pub fn seek(&mut self, at: usize) {
        while self.i < self.tokens.len() && self.at(self.i) < at { self.i = self.i.saturating_add(1); }
    }

    pub fn kind(&self) -> &K {
        self.tokens.get(self.i).map_or(&K::Eof, |t| &t.kind)
    }

    pub fn part(&self, start: usize, end: usize) -> String {
        self.src.get(self.at(start)..self.at(end)).unwrap_or("").trim().to_string()
    }

    /// The word or symbol `n` tokens ahead.
    pub fn word(&self, n: usize) -> &str { self.token(self.i.saturating_add(n)) }

    fn token(&self, i: usize) -> &str {
        let t = match self.tokens.get(i) {
            Some(t) => t,
            None => return "",
        };
        match &t.kind {
            K::Word { text, quoted: false } | K::Op(text) => text,
            K::Word { .. } | K::String(_) | K::Number(_) | K::Param(_) => "?",
            K::Eof => "",
            _ => self.src.get(t.start..t.end).unwrap_or(""),
        }
    }

    pub fn bump(&mut self) { self.i = self.i.saturating_add(1); }
    pub fn eat(&mut self, s: &str) -> bool {
        if self.word(0) != s { return false; }
        self.bump();
        true
    }

    pub fn bad(&self) -> SqlError { self.wrong("syntax error", self.i) }

    pub fn need(&mut self, s: &str) -> Result<()> {
        if self.eat(s) { Ok(()) } else { Err(self.bad()) }
    }

    /// The OID of a large object, which its statements write as a number.
    pub fn large_object_id(&mut self) -> Result<u32> {
        let found = match self.kind() {
            K::Number(n) => n.parse::<u32>().ok(),
            _ => None,
        };
        let id = found.ok_or_else(|| self.bad())?;
        self.bump();
        Ok(id)
    }

    pub fn id(&mut self) -> Result<String> {
        let s = match self.kind() {
            K::Word { text, .. } => text.clone(),
            K::Param(n) => format!("${}", n),
            _ => return Err(self.bad()),
        };
        self.bump();
        Ok(s)
    }

    pub fn qualified(&mut self) -> Result<String> {
        let mut s = self.id()?;
        if self.eat(".") { s = format!("{}.{}", s, self.id()?); }
        Ok(s)
    }

    /// A name that may be written as a string, as in `LANGUAGE 'plpgsql'`.
    pub fn name_or_string(&mut self) -> Result<String> {
        if let K::String(_) = self.kind() { return self.string(); }
        self.id()
    }

    pub fn string(&mut self) -> Result<String> {
        if let K::String(s) = self.kind() {
            let v = s.clone();
            self.bump();
            return Ok(v);
        }
        Err(self.bad())
    }

    /// Ignore delimiters within nested expressions and, but for a semicolon,
    /// SQL CASE.
    pub fn until(&mut self, stops: &[&str]) -> String {
        let start = self.i;
        let (mut depth, mut cases) = (0usize, 0usize);
        while self.word(0) != "" {
            let w = self.word(0);
            if depth == 0 && (cases == 0 || w == ";") && stops.contains(&w) { break; }
            match w {
                "(" | "[" => depth = depth.saturating_add(1),
                ")" | "]" => depth = depth.saturating_sub(1),
                "case" => cases = cases.saturating_add(1),
                "end" => cases = cases.saturating_sub(1),
                _ => {}
            }
            self.bump();
        }
        self.part(start, self.i)
    }

    pub fn expr(&mut self, stops: &[&str]) -> Result<String> {
        let s = self.until(stops);
        if s.is_empty() { Err(self.bad()) } else { Ok(s) }
    }

    fn targets(&mut self) -> Result<Vec<String>> {
        let mut v = vec![self.target()?];
        while self.eat(",") { v.push(self.target()?); }
        Ok(v)
    }

    /// The name of a variable that gets a value.
    fn target(&mut self) -> Result<String> {
        let start = self.i;
        let name = self.qualified()?;
        self.check_target(&name, start)?;
        Ok(name)
    }

    /// The variables of a loop over rows, which may turn out to be its own.
    fn row_targets(&mut self) -> Result<Vec<String>> {
        let mut v = vec![self.qualified()?];
        while self.eat(",") { v.push(self.qualified()?); }
        Ok(v)
    }
}

/// The variable whose type `spec`, as `v%TYPE`, copies: its name, a field or
/// the name in the block of that name, and whether it's an array of them.
pub(super) fn same_type(spec: &str) -> Option<(String, Option<String>, bool)> {
    if !spec.contains('%') { return None; }
    let mut p = Cursor::new(spec).ok()?;
    let base = p.id().ok()?;
    let field = if p.eat(".") { Some(p.id().ok()?) } else { None };
    if !(p.eat("%") && p.eat("type")) { return None; }
    Some((base, field, !p.word(0).is_empty()))
}

/// The outermost block, and what the options before it say about names.
pub struct Program(pub(super) Stmt, pub(super) Clash);
pub(super) type Body = Vec<Stmt>;
pub(super) struct Stmt(pub usize, pub Op);

pub(super) struct Decl {
    pub name: String, pub spec: String, pub constant: bool, pub required: bool, pub init: String,
    /// Set for a cursor declared with its query.
    pub cursor: Option<Arc<Bound>>,
    /// The variable that `ALIAS FOR` gives another name.
    pub alias: String,
}
/// `CURSOR (args) FOR query`: each argument is a name and a type.
pub(super) struct Bound {
    pub args: Vec<(String, String)>, pub scroll: Option<bool>, pub query: String,
}
pub(super) enum Open {
    Bound(Vec<(Option<String>, String)>),
    Query(Option<bool>, Query),
}
/// The expressions are the counts; `None` is `ALL`.
pub(super) enum Direction {
    Forward(Option<String>),
    Backward(Option<String>),
    Absolute(String),
    Relative(String),
}
pub(super) enum Iter {
    While(String),
    Range(String, bool, String, String, String),
    Query(Vec<String>, Query),
    Array(String, usize, String),
}
#[derive(Default)]
pub(super) struct Query {
    pub text: String, pub dynamic: bool, pub args: Vec<String>,
    pub into: Vec<String>, pub strict: bool,
}
pub(super) enum Subscript {
    Index(String),
    Slice(String, String),
}

pub(super) enum Op {
    Block(String, Vec<Decl>, Body, Vec<(Vec<String>, Body)>),
    Assign(String, Vec<Subscript>, String),
    /// The names, the rest of the path as text, and the value.
    Place(Vec<String>, String, String),
    Branch(Option<String>, Vec<(String, Body)>, Option<Body>),
    Loop(String, Iter, Body),
    Jump(bool, String, String),
    Return(bool, String),
    Sql(Query, bool, bool),
    Diagnostics(bool, Vec<(String, String)>),
    Open(String, Open),
    /// `MOVE` when there are no targets.
    Fetch(String, Direction, Vec<String>),
    Close(String),
    Raise(String),
    Assert(String, String),
    /// `COMMIT` or, with false, `ROLLBACK`; then whether it has `AND CHAIN`.
    End(bool, bool),
    /// `CALL` or a nested `DO`, as text.
    Call(String),
    Null,
}

pub fn parse(src: &str) -> Result<Program> { Cursor::new(src)?.program() }

const ROWS: &str = "loop variable of loop over rows must be a record variable or list of scalar variables";

impl Cursor<'_> {
    fn program(&mut self) -> Result<Program> {
        sql::lexer::check_reserved(&self.tokens)?;
        let clash = self.compiler_options()?;
        let root = self.statement(0)?;
        if !matches!(root.1, Op::Block(..)) { return Err(self.bad()); }
        self.eat(";");
        self.need("")?;
        Ok(Program(root, clash))
    }

    /// `#variable_conflict use_column` and the like before the outermost
    /// block. The last one of a kind counts. `#option dump` and
    /// `#print_strict_params` only change what is said to a developer.
    fn compiler_options(&mut self) -> Result<Clash> {
        let mut clash = Clash::Unsaid;
        while self.eat("#") {
            if self.eat("option") {
                self.need("dump")?;
            } else if self.eat("print_strict_params") {
                if !self.eat("on") { self.need("off")?; }
            } else if self.eat("variable_conflict") {
                clash = if self.eat("use_variable") { Clash::Variable } else if self.eat("use_column") { Clash::Column }
                    else { self.need("error")?; Clash::Error };
            } else {
                return Err(self.bad());
            }
        }
        Ok(clash)
    }

    fn body(&mut self, depth: usize) -> Result<Body> {
        let mut body = Vec::new();
        while !matches!(self.word(0), "end" | "else" | "elsif" | "elseif" | "exception" | "when" | "") {
            // There is no empty statement.
            if self.word(0) == ";" { return Err(self.bad()); }
            body.push(self.statement(depth)?);
            self.need(";")?;
        }
        Ok(body)
    }

    fn statement(&mut self, depth: usize) -> Result<Stmt> {
        if depth >= 128 { return Err(err("54001", "stack depth limit exceeded")); }
        let line = self.line_of(self.i);
        let label = if self.eat("<<") { let l = self.id()?; self.need(">>")?; l } else { String::new() };
        Ok(Stmt(line, self.op(depth.saturating_add(1), label)?))
    }

    fn block(&mut self, d: usize, label: String) -> Result<Op> {
        let mut decls = Vec::new();
        self.enter(&label, false);
        if self.eat("declare") {
            while self.word(0) != "begin" {
                let at = self.i;
                let name = self.id()?;
                if self.word(0) == "alias" && self.word(1) == "for" {
                    self.bump();
                    self.bump();
                    let of = self.i;
                    let alias = self.id()?;
                    self.check_original(&alias, of)?;
                    self.need(";")?;
                    self.declared(&name, false, at)?;
                    decls.push(Decl { name, spec: String::new(), constant: false, required: false, init: String::new(), cursor: None, alias });
                    continue;
                }
                let constant = self.eat("constant");
                if let Some(cursor) = self.cursor_declaration()? {
                    self.need(";")?;
                    self.declared(&name, constant, at)?;
                    decls.push(Decl { name, spec: "refcursor".to_string(), constant, required: false,
                        init: String::new(), cursor: Some(Arc::from(cursor)), alias: String::new() });
                    continue;
                }
                let of = self.i;
                let spec = self.expr(&["not", ":", "=", "default", ";"])?;
                self.typed(&spec, of);
                let required = self.eat("not");
                if required { self.need("null")?; }
                let init = if self.eat("default") || self.assignment()? { self.sql_expr(&[";"])? } else { String::new() };
                self.need(";")?;
                self.declared(&name, constant, at)?;
                decls.push(Decl { name, spec, constant, required, init, cursor: None, alias: String::new() });
            }
        }
        self.need("begin")?;
        let body = self.body(d)?;
        let mut handlers = Vec::new();
        if self.eat("exception") {
            for name in ["sqlstate", "sqlerrm"] { self.add(name, true); }
            self.need("when")?;
            loop {
                let mut conditions = Vec::new();
                loop {
                    let condition = if self.eat("sqlstate") {
                        let state = self.string()?;
                        self.check_state(&state)?;
                        state
                    } else {
                        let name = self.id()?;
                        if name != "others" { self.check_condition(&name)?; }
                        name
                    };
                    conditions.push(condition);
                    if !self.eat("or") { break; }
                }
                self.need("then")?;
                handlers.push((conditions, self.body(d)?));
                if !self.eat("when") { break; }
            }
        }
        self.need("end")?;
        self.leave();
        if !label.is_empty() { self.eat(&label); }
        Ok(Op::Block(label, decls, body, handlers))
    }

    /// The value of an assignment. That there is none only shows when it runs.
    fn assigned(&mut self) -> Result<String> {
        if self.word(0) == ";" { return Ok(String::new()); }
        self.sql_expr(&[";"])
    }

    fn assignment(&mut self) -> Result<bool> {
        if self.eat(":") { self.need("=")?; return Ok(true); }
        Ok(self.eat("="))
    }

    fn branch(&mut self, d: usize) -> Result<Op> {
        let case = self.eat("case");
        let subject = if case {
            let start = self.i;
            let s = self.until(&["when"]);
            if !s.is_empty() { self.check_sql(start, &["when"], true, None)?; }
            self.need("when")?;
            Some(s)
        } else { self.need("if")?; None };
        let mut arms = Vec::new();
        loop {
            let cond = self.sql_expr(&["then"])?;
            self.need("then")?;
            arms.push((cond, self.body(d)?));
            if !(if case { self.eat("when") } else { self.eat("elsif") || self.eat("elseif") }) { break; }
        }
        let other = if self.eat("else") { Some(self.body(d)?) } else { None };
        self.need("end")?;
        self.need(if case { "case" } else { "if" })?;
        Ok(Op::Branch(subject, arms, other))
    }

    fn iteration(&mut self, d: usize, label: String) -> Result<Op> {
        // The variables that belong to the loop.
        let mut own = Vec::new();
        let iter = if self.eat("foreach") {
            let at = self.i;
            let name = self.qualified()?;
            self.check_loop_targets(std::slice::from_ref(&name), at, "loop variable of FOREACH must be a known variable or list of variables")?;
            let slice = if self.eat("slice") {
                let n = self.part(self.i,self.i.saturating_add(1)).parse::<usize>().map_err(|_| self.bad())?;
                self.bump();
                n
            } else { 0 };
            self.need("in")?;
            self.need("array")?;
            Iter::Array(name,slice,self.sql_expr(&["loop"])?)
        } else if self.eat("for") {
            let at = self.i;
            let names = self.row_targets()?;
            self.need("in")?;
            let rev = self.eat("reverse");
            if self.word(0) == "execute" {
                self.check_loop_targets(&names, at, ROWS)?;
                Iter::Query(names, self.dynamic("loop")?)
            } else {
                let start = self.i;
                let lo = self.until(&["..", "loop"]);
                if lo.is_empty() { return Err(self.wrong("missing expression", start)); }
                if self.word(0) == ".." {
                    self.check_sql(start, &["loop"], true, None)?;
                    self.bump();
                    let hi = self.sql_expr(&["by", "loop"])?;
                    let by = if self.eat("by") { self.sql_expr(&["loop"])? } else { "1".to_string() };
                    let name = names.first().cloned().ok_or_else(|| self.bad())?;
                    own.push(name.clone());
                    Iter::Range(name, rev, lo, hi, by)
                } else {
                    if self.is_cursor(start) { own.extend(names.iter().cloned()); } else {
                        self.check_loop_targets(&names, at, ROWS)?;
                        self.check_sql(start, &["loop"], false, None)?;
                    }
                    Iter::Query(names, Query { text: lo, ..Query::default() })
                }
            }
        } else if self.eat("while") { Iter::While(self.sql_expr(&["loop"])?) }
        else { Iter::While("true".to_string()) };
        self.need("loop")?;
        self.enter(&label, true);
        for name in &own { self.add(name, false); }
        let body = self.body(d)?;
        self.leave();
        self.need("end")?;
        self.need("loop")?;
        if !label.is_empty() { self.eat(&label); }
        Ok(Op::Loop(label, iter, body))
    }

    fn dynamic(&mut self, end: &str) -> Result<Query> {
        self.need("execute")?;
        let mut q = Query { text: self.sql_expr(&["into","using",end])?, dynamic: true, ..Query::default() };
        loop {
            if self.eat("into") {
                q.strict = self.eat("strict");
                q.into = self.targets()?;
            } else if self.eat("using") {
                loop {
                    q.args.push(self.sql_expr(&[",","into",end])?);
                    if !self.eat(",") { break; }
                }
            } else { break; }
        }
        Ok(q)
    }

    fn sql(&mut self, ret: bool) -> Result<Op> {
        let perform = self.eat("perform");
        if self.word(0) == "execute" { return Ok(Op::Sql(self.dynamic(";")?, ret, false)); }
        let start = self.i;
        // The INTO of these commands is not the variable list.
        if self.eat("insert") || self.eat("merge") { self.eat("into"); }
        self.until(&["into",";"]);
        let mut q = Query { text: self.part(start, self.i), ..Query::default() };
        let hole = self.i;
        if self.eat("into") {
            q.strict = self.eat("strict");
            q.into = self.targets()?;
            let end = self.i;
            q.text = format!("{} {}", q.text, self.until(&[";"]));
            self.check_sql(start, &[";"], perform, Some((hole, end)))?;
        } else { self.check_sql(start, &[";"], perform, None)?; }
        if perform { q.text = format!("SELECT {}", q.text); }
        Ok(Op::Sql(q, ret, perform))
    }

    fn op(&mut self, d: usize, label: String) -> Result<Op> {
        match self.word(0) {
            "declare" | "begin" => self.block(d, label),
            "if" | "case" => self.branch(d),
            "foreach" | "for" | "while" | "loop" => self.iteration(d, label),
            "exit" | "continue" => {
                let start = self.i;
                let exit = self.eat("exit");
                if !exit { self.bump(); }
                let l = if matches!(self.word(0), "when" | ";") { String::new() } else { self.id()? };
                self.check_jump(exit, &l, start)?;
                let cond = if self.eat("when") { self.sql_expr(&[";"])? } else { String::new() };
                Ok(Op::Jump(exit, l, cond))
            }
            "return" => {
                let start = self.i;
                self.bump();
                if self.eat("query") {
                    self.check_return(Form::Query, start)?;
                    return self.sql(true);
                }
                let next = self.eat("next");
                self.check_return(if next { Form::Next } else { Form::Plain }, start)?;
                Ok(Op::Return(next, self.until(&[";"])))
            }
            "raise" => { self.bump(); self.check_raise()?; Ok(Op::Raise(self.until(&[";"]))) }
            "assert" => {
                self.bump();
                let cond = self.sql_expr(&[",",";"])?;
                let msg = if self.eat(",") { self.sql_expr(&[";"])? } else { String::new() };
                Ok(Op::Assert(cond, msg))
            }
            "get" => {
                self.bump();
                let stacked = self.eat("stacked");
                self.eat("current");
                self.need("diagnostics")?;
                let mut pairs = Vec::new();
                loop {
                    let name = self.target()?;
                    if !self.assignment()? { return Err(self.bad()); }
                    pairs.push((name, self.id()?));
                    if !self.eat(",") { break; }
                }
                Ok(Op::Diagnostics(stacked, pairs))
            }
            "null" => { self.bump(); Ok(Op::Null) }
            "open" | "fetch" | "move" | "close" if !matches!(self.word(1), ":" | "=" | "[" | ".") => {
                match self.word(0) {
                    "open" => self.open_statement(),
                    "close" => { self.bump(); Ok(Op::Close(self.qualified()?)) }
                    _ => self.fetch_statement(),
                }
            }
            "commit" | "rollback" if !matches!(self.word(1), ":" | "=" | "[" | ".") => {
                let commit = self.eat("commit");
                if !commit { self.bump(); }
                let mut chain = false;
                if self.eat("and") {
                    chain = !self.eat("no");
                    self.need("chain")?;
                }
                Ok(Op::End(commit, chain))
            }
            "call" | "do" if !matches!(self.word(1), ":" | "=" | "[" | ".") => {
                let start = self.i;
                let text = self.until(&[";","into"]);
                if self.word(0) == "into" { return Err(self.bad()); }
                self.check_sql(start, &[";"], false, None)?;
                Ok(Op::Call(text))
            }
            _ if matches!(self.word(1), ":" | "=" | "." | "[") => {
                let start = self.i;
                let target = self.target()?;
                let mut subs = Vec::new();
                while self.eat("[") {
                    let lo = self.until(&[":","]"]);
                    if self.eat(":") {
                        subs.push(Subscript::Slice(lo,self.until(&["]"])));
                    } else if lo.is_empty() { return Err(self.bad()); }
                    else { subs.push(Subscript::Index(lo)); }
                    self.need("]")?;
                }
                if self.word(0) == "." {
                    // More than a field or an element: a path of both.
                    self.i = start;
                    let mut names = vec![self.id()?];
                    while self.eat(".") { names.push(self.id()?); }
                    let path = self.until(&[":","=",";"]);
                    if !self.assignment()? { return Err(self.bad()); }
                    return Ok(Op::Place(names, path, self.assigned()?));
                }
                if !self.assignment()? { return Err(self.bad()); }
                Ok(Op::Assign(target, subs, self.assigned()?))
            }
            _ => self.sql(false),
        }
    }
}
