//! `pg_input_is_valid` and `pg_input_error_info`: whether a text is one that a
//! type's input takes, and what it would say if not.
use super::*;

/// The columns of `pg_input_error_info`.
pub(crate) const FIELDS: [&str; 4] = ["message","detail","hint","sql_error_code"];

/// Whether an error is about the text. Being cancelled or out of a resource
/// isn't, and ends the statement.
fn about_input(e: &SqlError) -> bool {
    !["53","54","57","58","XX"].iter().any(|class| e.code.starts_with(class))
}

impl Engine {
    /// The error that the text `s` gives as a value of the type `name` spells,
    /// or `None` if it is one. A name of no type is an error of the call.
    pub(crate) fn input_error(&self,s: &str,name: &str) -> Result<Option<SqlError>,SqlError> {
        // The vector types have no columns, but a text can be one.
        let plain = name.trim().to_ascii_lowercase();
        if let Some(wire) = vectors::wire_of(plain.strip_prefix("pg_catalog.").unwrap_or(&plain)) {
            return match self.vector_value(wire,&Value::Text(s.to_string())) {
                Ok(_) => Ok(None),
                Err(e) if about_input(&e) => Ok(Some(e)),
                Err(e) => Err(e),
            };
        }
        let missing = || SqlError::new("42704",format!("type \"{}\" does not exist",name));
        self.type_expression(name).map_err(|mut e| {
            // A syntax error points into the text of the type.
            if let (false,Err(syntax)) = (name.trim().is_empty(),sql::parse_type(name)) { e.position = syntax.position; }
            e
        })?.ok_or_else(missing)?;
        let written = sql::parse_type(name)?;
        let (ty,max_length,domain) = match self.resolve_column(&written) {
            Ok(found) => found,
            Err(mut e) => match self.relation_type(&written.name) {
                Some(id) => (if written.dimensions > 0 { Type::Array(id) } else { Type::Named(id) },None,0),
                None => { e.position = None; return Err(e); }
            },
        };
        // A column takes a quoted text as the type's input does.
        let text = sql::Expr { kind: sql::ExprKind::String(s.to_string()),position: 0,height: 1 };
        let column = ColumnDef { collation: 0,physical: Default::default(),generated: None,identity: None,small: false,domain,
            name: String::new(),ty,max_length,dimensions: written.dimensions,not_null: false,default: Some(text) };
        let value = match bind_default(&column,Some(self)) {
            Ok(b) => eval(&Execution::new(self),&b,&[],&[]),
            Err(e) => Err(e),
        };
        let checked = match value.and_then(|mut v| apply_modifier(&mut v,max_length).map(|_| v)) {
            Ok(v) if domain != 0 && written.dimensions == 0 => self.check_domain(domain,&v),
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        };
        match checked {
            Ok(()) => Ok(None),
            Err(e) if about_input(&e) => Ok(Some(e)),
            Err(e) => Err(e),
        }
    }

    /// The row of `pg_input_error_info`, all NULL for a valid text.
    pub(crate) fn input_error_row(&self,s: &str,name: &str) -> Result<Row,SqlError> {
        let text = |s: Option<String>| s.map_or(Value::Null,Value::Text);
        Ok(match self.input_error(s,name)? {
            Some(e) => vec![Value::Text(e.message),text(e.detail),text(e.hint),Value::Text(e.code.to_string())],
            None => vec![Value::Null; FIELDS.len()],
        })
    }
}
