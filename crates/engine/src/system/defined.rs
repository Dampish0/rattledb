//! Rows of the system views that are queries over other catalogs. Their
//! texts are in `syscat::views`.
use super::*;

/// The schema `pg_catalog`, the only one where names in the texts are
/// looked up: a user's function or operator can't get in between.
const CATALOG: u32 = 11;

impl Engine {
    /// Adds the rows of the view that `rows` is for, if it has a text.
    pub(super) fn defined_rows(&self, rows: &mut Rows) -> Result<(), SqlError> {
        let Some(text) = syscat::views::text(rows.table.schema, &rows.table.name) else { return Ok(()); };
        let depth = self.view_depth.get();
        if depth >= 16 { return Err(SqlError::new("54001", "stack depth limit exceeded".to_string())); }
        let Some(Statement::Select(query)) = sql::parse_stored(text)?.pop() else { return Err(no_transaction()); };
        let path = Some(std::sync::Arc::new(vec![CATALOG]));
        self.view_depth.set(depth.saturating_add(1));
        let plan = self.under_path(&path, || self.noting(false, || self.stored(None, || self.plan(&query, None, None))));
        self.view_depth.set(depth);
        let plan = (plan?.0).0;
        for row in plan.execute(&query::Execution::new(self), &[])? {
            let mut fields = Vec::new();
            for (column, value) in plan.targets.iter().zip(row) {
                let ty = rows.table.columns.iter().find(|c| c.name == column.name).map_or(column.bound.ty, |c| c.ty);
                fields.push((column.name.as_str(), fitted(ty, value)?));
            }
            rows.push(&fields);
        }
        Ok(())
    }
}

/// The value as the view's column has it: the texts leave out most casts.
fn fitted(ty: Type, value: Value) -> Result<Value, SqlError> {
    if value.is_null() || types::type_of(&value) == ty { return Ok(value); }
    match types::format_text(&value) {
        Some(text) => types::parse_text(ty, &text),
        None => Ok(Value::Null),
    }
}
