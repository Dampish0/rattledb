//! The row type of a table or view as the type of columns elsewhere: which
//! column has one, and what follows when the relation's columns change.

use super::*;

impl Engine {
    /// The row type that `t` names, for a definition that's going to store it.
    pub(super) fn held_row(&self, t: &sql::TypeName) -> Result<Option<(Type, Option<usize>, u32)>, SqlError> {
        // A catalog's row type has no lasting description.
        let Some(id) = self.relation_type(&t.name).filter(|&id| id >= 16384) else { return Ok(None); };
        let Some(row) = self.tables.of(id) else { return Ok(None); };
        if row.schema == temporary::TEMP {
            return Err(SqlError::at("0A000", "storing the row type of a temporary table is not supported".to_string(), t.position));
        }
        self.change_table(row, locks::MAINTAIN, false)?;
        Ok(Some((if t.dimensions > 0 { Type::Array(id) } else { Type::Named(id) }, None, 0)))
    }

    /// The first column that stores rows of the relation `id`. PostgreSQL
    /// finds those with an array of them first.
    fn row_holder(&self, id: u32) -> Option<String> {
        let mut found: Option<((bool, u32), String)> = None;
        for t in self.tables.values() {
            if t.kind() == "view" { continue; }
            for c in &t.columns {
                let at = (c.ty.element().is_none(), t.oid);
                if found.as_ref().map_or(false, |f| f.0 <= at) || !self.holds(c.ty, c.domain, id, 0) { continue; }
                found = Some((at, format!("{}.{}", t.name, c.name)));
            }
        }
        found.map(|f| f.1)
    }

    /// Refuse a change that gives the rows of `t` other values while columns
    /// store such rows.
    pub(super) fn row_fixed(&self, t: &Table) -> Result<(), SqlError> {
        let Some(column) = self.row_holder(t.oid) else { return Ok(()); };
        Err(SqlError::new("0A000", format!("cannot alter table \"{}\" because column \"{}\" uses its row type", t.name, column)))
    }

    /// Refuse a column of the type `ty` in `t` if its values have rows of `t`.
    pub(super) fn not_in_itself(&self, t: &Table, ty: Type, domain: u32) -> Result<(), SqlError> {
        if !self.holds(ty, domain, t.oid, 0) { return Ok(()); }
        Err(SqlError::new("42P16", format!("composite type {} cannot be made a member of itself", t.name)))
    }

    /// Follow a change of the columns of the relation `id`, which were `before`.
    pub(super) fn row_reshaped(&mut self, id: u32, before: &[String]) -> Result<(), SqlError> {
        let Some(t) = self.tables.of(id) else { return Ok(()); };
        let shape: Vec<Option<usize>> = t.columns.iter().map(|c| before.iter().position(|b| *b == c.name)).collect();
        if shape.len() == before.len() && shape.iter().enumerate().all(|(i, from)| *from == Some(i)) { return Ok(()); }
        self.rewrite_holders(id, None, Some(shape))
    }

    /// `row_reshaped` for a table that has just got its last column.
    pub(super) fn row_grew(&mut self, id: u32) -> Result<(), SqlError> {
        let mut before = self.tables.of(id).map(Table::column_names).unwrap_or_default();
        before.pop();
        self.row_reshaped(id, &before)
    }

    /// The views whose text names the field `old` of a value of the type
    /// `id`, with their text for its new name.
    pub(super) fn field_readers(&self, id: u32, old: &str, new: &str) -> Vec<(u32, String)> {
        let mut found = Vec::new();
        for t in self.tables.values() {
            let Some(v) = &t.view else { continue; };
            if !v.source.to_lowercase().contains(&old.to_lowercase()) { continue; }
            let Some(facts) = self.view_reads(t.oid, v) else { continue; };
            let at: BTreeSet<usize> = facts.fields().iter()
                .filter(|(_, name, part)| name == old && stored_fields::Part::read(part).map_or(false, |p| p.is_of(id))).map(|f| f.0).collect();
            if at.is_empty() { continue; }
            let Ok(tokens) = sql::lexer::tokenize(&v.source) else { continue; };
            let mut text = String::new();
            let mut from = 0;
            for token in &tokens {
                // `(row).*` names no field.
                if !at.contains(&token.start) || !matches!(token.kind, sql::lexer::TokenKind::Word { .. }) { continue; }
                text.push_str(v.source.get(from..token.start).unwrap_or_default());
                text.push_str(&system::quote(new));
                // What's around the query still calls its column by the old name.
                if facts.labels().contains(&token.start) { text.push_str(&format!(" AS {}", system::quote(old))); }
                from = token.end;
            }
            if from == 0 { continue; }
            text.push_str(v.source.get(from..).unwrap_or_default());
            found.push((t.oid, text));
        }
        found
    }

    /// Give the views that `field_readers` found their new text, now that the
    /// field `old` of `on` has its new name.
    pub(super) fn follow_field(&mut self, readers: Vec<(u32, String)>, on: &str, old: &str) -> Result<(), SqlError> {
        for (oid, source) in readers {
            let Some(mut t) = self.tables.of(oid).cloned() else { continue; };
            let label = format!("{} {}", t.kind(), self.reg_name(2205, oid));
            let Some(v) = &mut t.view else { continue; };
            v.source = source;
            // A query around the field may use its name as that of a column.
            if self.expand(oid, v).is_err() {
                return Err(SqlError::new("0A000", format!("cannot rename column \"{}\" of {} because {} uses it", old, on, label)));
            }
            self.keep_table(t)?;
        }
        Ok(())
    }

    /// A `ROW(...)` in a stored definition lacks the fields that its type got
    /// after the definition was written: they are empty.
    pub(super) fn widen_row(&self, row: &mut Bound, to: Type) {
        if !self.rebinding() { return; }
        let pos = row.pos;
        let Kind::Call(name, items) = &mut row.kind else { return; };
        if name != "#row" { return; }
        let Some(fields) = matches!(to, Type::Named(_)).then(|| self.row_fields(to.oid())).flatten() else { return; };
        for (_, ty) in fields.iter().skip(items.len()) { items.push(Bound::new(Kind::Const(Value::Null), *ty, pos)); }
    }

    /// The OID of `ty` for clients and catalogs. The array type of a
    /// relation's row type has one of its own.
    pub(crate) fn type_oid(&self, ty: Type) -> u32 {
        match ty {
            Type::Array(n) if n >= 16384 && !self.objects.types.contains_key(&n) && self.tables.of(n).is_some() => system::row_array(n),
            t => t.oid(),
        }
    }

    /// The relation whose row type's array type has this OID.
    pub(crate) fn row_array_of(&self, oid: u32) -> Option<&Table> {
        self.tables.of(oid & 0x3fff_ffff).filter(|t| system::row_array(t.oid) == oid)
    }
}

impl Table {
    pub(super) fn column_names(&self) -> Vec<String> { self.columns.iter().map(|c| c.name.clone()).collect() }
}
