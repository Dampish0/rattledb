//! `regoper` and `regoperator`: an operator by its name alone, and one by its
//! name and the types of its operands.
use super::*;
use system::quote;

/// `text` cut at each `mark` that is outside quotes and brackets.
fn split(text: &str, mark: char) -> Vec<&str> {
    let (mut parts, mut from, mut quoted, mut depth) = (Vec::new(), 0usize, false, 0usize);
    for (at, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '(' | '[' if !quoted => depth = depth.saturating_add(1),
            ')' | ']' if !quoted => depth = depth.saturating_sub(1),
            c if c == mark && !quoted && depth == 0 => {
                parts.push(text.get(from..at).unwrap_or(""));
                from = at.saturating_add(mark.len_utf8());
            }
            _ => {}
        }
    }
    parts.push(text.get(from..).unwrap_or(""));
    parts
}

/// A name as an identifier reads: in lower case unless it is quoted.
fn identifier(s: &str) -> String {
    let s = s.trim();
    match s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => s.to_ascii_lowercase(),
    }
}

fn unread(what: &str) -> SqlError { SqlError::new("22P02", format!("expected a {}", what)) }

impl Engine {
    /// The body of a routine without the pins of its user operators. One that
    /// the search_path doesn't find is written with its schema, unless that
    /// would change its precedence.
    pub(super) fn printed_body(&self, f: &plpgsql::Routine) -> String {
        if !f.sql_body { return f.body.clone(); }
        let body = self.configurations_shown(&f.body);
        if !body.contains(sql::lexer::OPERATOR_PIN) { return body; }
        self.unpinned(&body).unwrap_or(body)
    }

    fn unpinned(&self, text: &str) -> Option<String> {
        use sql::lexer::TokenKind;
        const FIXED: [&str; 12] = ["+", "-", "*", "/", "%", "^", "=", "<>", "<", ">", "<=", ">="];
        let tokens = sql::lexer::tokenize(text).ok()?;
        let (mut out, mut at) = (String::new(), 0usize);
        let mut last: Option<usize> = None;
        for (i, token) in tokens.iter().enumerate() {
            let pin = match &token.kind {
                TokenKind::Word { text, quoted: true } => text.strip_prefix(sql::lexer::OPERATOR_PIN),
                _ => None,
            };
            let Some(pin) = pin else {
                out.push_str(text.get(at..token.start)?);
                last = Some(out.len());
                out.push_str(text.get(token.start..token.end)?);
                at = token.end;
                continue;
            };
            // The pin has a space on either side.
            at = token.end.saturating_add(usize::from(text.get(token.end..)?.starts_with(' ')));
            let (symbol, call) = pin.split_once(':')?;
            let before = i.checked_sub(1).and_then(|n| tokens.get(n)).map(|t| &t.kind);
            if FIXED.contains(&symbol) || !matches!(before, Some(TokenKind::Op(_))) { continue; }
            let id = literals::Pin::read(&format!("{}{}", sql::lexer::PIN, call))?.operator;
            let o = self.objects.operators.get(&id)?;
            if self.operators_called(None, symbol).iter().any(|f| f.0 == id) { continue; }
            out.truncate(last?);
            out.push_str(&format!("OPERATOR({}.{})", quote(self.space_name(o.schema)), o.name));
        }
        out.push_str(text.get(at..)?);
        Some(out)
    }

    /// The operators that a name can mean, the first of equal operands by the
    /// search path: OID, left and right type.
    fn operators_called(&self, schema: Option<&str>, symbol: &str) -> Vec<(u32, u32, u32)> {
        let path = match schema {
            Some(name) => self.space_id(name).into_iter().collect(),
            None => self.session_path(true),
        };
        let mut found: Vec<(u32, u32, u32)> = Vec::new();
        for space in path {
            let own = self.objects.operators.iter().filter(|(_, o)| o.schema == space && o.name == symbol)
                .map(|(&oid, o)| (oid, operators::sig(&o.def.left), operators::sig(&o.def.right)));
            let mut here: Vec<_> = own.collect();
            if space == 11 { here.extend(builtin_rows::operators_named(symbol)); }
            for (oid, left, right) in here {
                if !found.iter().any(|f| f.1 == left && f.2 == right) { found.push((oid, left, right)); }
            }
        }
        found
    }

    /// The operands' types as `regoperator` reads them, and what is before them.
    fn operator_operands<'s>(&self, s: &'s str) -> Result<(&'s str, u32, u32), SqlError> {
        let open = split(s, '(').first().map_or(s.len(), |name| name.len());
        // `split` counts a bracket before it looks for the mark.
        let open = s.char_indices().filter(|&(at, c)| c == '(' && at <= open
            && s.get(..at).unwrap_or("").matches('"').count() % 2 == 0).map(|(at, _)| at).next()
            .ok_or_else(|| unread("left parenthesis"))?;
        let name = s.get(..open).unwrap_or("");
        let list = s.get(open.saturating_add(1)..).unwrap_or("").trim_end().strip_suffix(')')
            .ok_or_else(|| unread("right parenthesis"))?;
        let mut types = Vec::new();
        if !list.trim().is_empty() {
            for part in split(list, ',') {
                let part = part.trim();
                if part.is_empty() { return Err(unread("type name")); }
                types.push(if part.eq_ignore_ascii_case("none") { 0 }
                    else { self.type_expression(part)?.ok_or_else(|| self.unfound(2206, part))?.0 });
            }
        }
        match types.as_slice() {
            [left, right] => Ok((name, *left, *right)),
            [_] => Err(SqlError::new("42P02", "missing argument".to_string())
                .with_hint("Use NONE to denote the missing argument of a unary operator.".to_string())),
            _ => Err(SqlError::new("54023", "too many arguments".to_string())
                .with_hint("Provide two argument types for operator.".to_string())),
        }
    }

    /// The operator that `s` names as the type `kind` reads it.
    pub(super) fn operator_oid(&self, kind: u32, s: &str) -> Result<u32, SqlError> {
        let (name, operands) = if kind == 2204 {
            let (name, left, right) = self.operator_operands(s)?;
            (name, Some((left, right)))
        } else { (s, None) };
        let parts = split(name, '.');
        let (schema, symbol) = match parts.as_slice() {
            [symbol] => (None, symbol.trim()),
            [schema, symbol] => (Some(identifier(schema)), symbol.trim()),
            [database, schema, symbol] if self.sec().databases.get(&self.sec().database)
                .is_some_and(|d| d.name == identifier(database)) => (Some(identifier(schema)), symbol.trim()),
            [_, _, _] => return Err(SqlError::new("0A000", format!("cross-database references are not implemented: {}", name))),
            _ => return Err(SqlError::new("42601", format!("improper qualified name (too many dotted names): {}", name))),
        };
        if symbol.is_empty() { return Err(SqlError::new("42602", "invalid name syntax".to_string())); }
        let found = self.operators_called(schema.as_deref(), symbol);
        let missing = || SqlError::new("42883", format!("operator does not exist: {}", s));
        match (operands, found.as_slice()) {
            (Some((left, right)), all) => all.iter().find(|f| f.1 == left && f.2 == right).map(|f| f.0).ok_or_else(missing),
            (None, []) => Err(missing()),
            (None, [one]) => Ok(one.0),
            (None, _) => Err(SqlError::new("42725", format!("more than one operator named {}", s))),
        }
    }

    /// The schema and the name of an operator.
    fn operator_place(&self, oid: u32) -> Option<(u32, String)> {
        match self.objects.operators.get(&oid) {
            Some(o) => Some((o.schema, o.name.clone())),
            None => builtin_rows::operator_symbol(oid).map(|name| (11, name.to_string())),
        }
    }

    /// An operator as `regoper` prints it, with its schema unless its name
    /// alone finds it.
    pub(super) fn operator_name(&self, oid: u32) -> Option<String> {
        let (schema, name) = self.operator_place(oid)?;
        if matches!(self.operators_called(None, &name).as_slice(), [one] if one.0 == oid) { return Some(name); }
        Some(format!("{}.{}", quote(self.space_name(schema)), name))
    }

    /// An operator with the types of its operands, as `regoperator` prints it.
    pub(super) fn operator_signature(&self, oid: u32) -> Option<String> {
        let (schema, name) = self.operator_place(oid)?;
        let (left, right) = match self.objects.operators.get(&oid) {
            Some(o) => (operators::sig(&o.def.left), operators::sig(&o.def.right)),
            None => builtin_rows::operators_named(&name).into_iter().find(|f| f.0 == oid).map(|f| (f.1, f.2))?,
        };
        let shown = if self.operator_visible(oid) == Some(true) { name } else { format!("{}.{}", quote(self.space_name(schema)), name) };
        let ty = |id: u32| if id == 0 { "NONE".to_string() } else { self.reg_name(2206, id) };
        Some(format!("{}({},{})", shown, ty(left), ty(right)))
    }
}
