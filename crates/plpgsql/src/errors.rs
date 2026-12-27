//! Match exact and class conditions. OTHERS excludes cancellation and ASSERT.
use super::*;
use parser::Cursor;
use run::Frame;

/// The SQLSTATE of the condition `name`, or `name` itself.
fn code(name: &str) -> &str { crate::conditions::code(name).unwrap_or(name) }

pub fn matches(name: &str, state: &str) -> bool {
    if name == "others" { return !matches!(state, "57014" | "P0004"); }
    let of = |c: &str| c == state || c.ends_with("000") && c.get(..2) == state.get(..2);
    of(code(name)) || crate::conditions::other(name) == state
}

impl<S: Spi> Frame<'_, S> {
    pub fn diagnostic(&self, key: &str) -> Result<String> {
        let e = self.stacked.as_ref().ok_or_else(|| err("0Z002", "GET STACKED DIAGNOSTICS cannot be used outside an exception handler"))?;
        Ok(match key {
            "returned_sqlstate" => e.state().to_string(),
            "message_text" => e.message.clone(),
            "schema_name" => e.object.as_ref().map(|o| o.schema.clone()).unwrap_or_default(),
            "table_name" => e.object.as_ref().map(|o| o.table.clone()).unwrap_or_default(),
            "constraint_name" => e.object.as_ref().map(|o| o.constraint.clone()).unwrap_or_default(),
            "column_name" => e.object.as_ref().map(|o| o.column.clone()).unwrap_or_default(),
            "pg_datatype_name" => e.object.as_ref().map(|o| o.datatype.clone()).unwrap_or_default(),
            "pg_exception_detail" => e.detail.clone().unwrap_or_default(),
            "pg_exception_hint" => e.hint.clone().unwrap_or_default(),
            "pg_exception_context" => e.context.clone().unwrap_or_default(),
            _ => String::new(),
        })
    }

    pub fn raise(&mut self, sql: &str) -> Result<()> {
        if sql.is_empty() {
            return Err(self.stacked.clone().unwrap_or_else(|| err("0Z002", "RAISE without parameters cannot be used outside an exception handler")));
        }
        let mut p = Cursor::new(sql)?;
        let level = match p.word(0) {
            "debug" => "DEBUG", "log" => "LOG", "info" => "INFO", "notice" => "NOTICE",
            "warning" => "WARNING", "exception" => "EXCEPTION", _ => "",
        };
        if !level.is_empty() { p.bump(); }
        let exception = level.is_empty() || level == "EXCEPTION";
        let mut e = err(if exception { "P0001" } else if level == "WARNING" { "01000" } else { "00000" }, "");
        if p.eat("sqlstate") { e.custom_code = Some(p.string()?); }
        else if matches!(p.kind(), sql::lexer::TokenKind::String(_)) {
            let fmt = p.string()?;
            let mut chars = fmt.chars().peekable();
            while let Some(c) = chars.next() {
                if c != '%' { e.message.push(c); }
                else if chars.peek() == Some(&'%') { chars.next(); e.message.push('%'); }
                else {
                    p.need(",")?;
                    let v = self.expr(&p.expr(&[",","using"])?)?;
                    e.message.push_str(self.spi.format(&v.value).as_deref().unwrap_or("<NULL>"));
                }
            }
        } else if p.word(0) != "using" {
            e.message = p.id()?;
            e.custom_code = Some(code(&e.message).to_string());
        }
        if p.eat("using") {
            loop {
                let key = p.id()?;
                p.eat(":");
                p.need("=")?;
                let v = self.expr(&p.expr(&[","])?)?;
                let s = self.spi.format(&v.value).ok_or_else(|| err("22004", "RAISE statement option cannot be null"))?;
                match key.as_str() {
                    "message" => e.message = s,
                    "errcode" => e.custom_code = Some(code(&s).to_string()),
                    "detail" => e.detail = Some(s),
                    "hint" => e.hint = Some(s),
                    "schema" => e.object_mut().schema = s,
                    "table" => e.object_mut().table = s,
                    "constraint" => e.object_mut().constraint = s,
                    "column" => e.object_mut().column = s,
                    "datatype" => e.object_mut().datatype = s,
                    _ => return Err(p.bad()),
                }
                if !p.eat(",") { break; }
            }
        }
        p.need("")?;
        if !crate::conditions::is_state(e.state()) {
            return Err(err("42704", &format!("unrecognized exception condition \"{}\"", e.state())));
        }
        if e.message.is_empty() { e.message = e.state().to_string(); }
        if exception { return Err(e); }
        self.spi.notice(level, e);
        Ok(())
    }
}
