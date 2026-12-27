//! `(value).field` in stored expressions. A table is loaded and written
//! without the catalog of types, so what the field is goes into the stored
//! call's name: its number, the composite type that has it, and its own type.
//! Renaming a field then needs no change; dropping one moves the numbers.

use super::*;
use crate::named::Data;
use crate::sequence::{Dependent, Found};

const PART: &str = "#part";

/// `#partNUMBER/OWNER/[]/TYPE`, with the type as `plpgsql::TypePin` writes it.
pub(super) struct Part {
    pub number: usize,
    /// The composite type.
    owner: u32,
    ty: Type,
    domain: u32,
}

impl Part {
    pub fn read(name: &str) -> Option<Part> {
        let mut words = name.strip_prefix(PART)?.splitn(4, '/');
        let number = words.next()?.parse().ok()?;
        let owner = words.next()?.parse().ok()?;
        let array = words.next()? == "[]";
        let pin = plpgsql::TypePin::read(words.next()?)?;
        let (ty, domain) = if pin.oid == 0 { (pin.base?.0, 0) } else { pin.value(array) };
        Some(Part { number, owner, ty, domain })
    }

    /// Whether it's a field of the type `id`.
    pub fn is_of(&self, id: u32) -> bool { self.owner == id }

    /// The field of the value `row`.
    pub fn of(&self, row: Bound) -> Bound {
        let pos = row.pos;
        let b = Bound::new(Kind::Call(format!("#attr{}", self.number), vec![row]), self.ty, pos);
        match builtin_domains::column_wire(self.domain, self.ty) {
            Some(oid) if builtin_domains::is(self.domain) => builtin_domains::shown_as(b, oid),
            _ => b,
        }
    }
}

impl Engine {
    /// Note what the field `name` of the value `row` is, for the definition
    /// that's being written.
    pub(super) fn note_field(&self, at: usize, name: &str, row: &Bound) {
        let Type::Named(owner) = row.ty else { return; };
        // A table's own row has its columns, whose places the table keeps itself.
        if matches!(&row.kind, Kind::Call(call, _) if rows::whole_parts(call).is_some()) { return; }
        if !matches!(self.objects.types.get(&owner).map(|t| &t.kind), Some(Data::Composite(_))) && self.tables.of(owner).is_none() { return; }
        let Some((number, f)) = self.row_columns(owner).and_then(|all| all.into_iter().enumerate().find(|(_, f)| f.name == name)) else { return; };
        let array = f.ty.element().is_some();
        let pin = self.type_pin(f.ty, f.domain).unwrap_or(plpgsql::TypePin { oid: 0, base: Some((f.ty, f.modifier)) });
        self.keep_field(at, name, format!("{}{}/{}/{}/{}", PART, number, owner, if array { "[]" } else { "" }, pin.write().trim_matches('"')));
    }

    /// Put the numbers of fields in `e` for their names.
    pub(super) fn pin_fields(&self, e: &mut sql::Expr, bind: &impl Fn(&sql::Expr, literals::Session) -> Result<Bound, SqlError>) {
        if !names_field(e) { return; }
        let Ok((_, found)) = self.noting(true, || bind(e, Some(self))) else { return; };
        let mut fields = found.into_fields();
        replace(e, &mut fields, 0);
    }

    /// What needs the attributes that `a` drops from the composite type `id`.
    pub(super) fn attribute_users(&self, id: u32, a: &sql::TypeAction) -> Vec<Found> {
        let changes = match a { sql::TypeAction::Attributes(all) => all.as_slice(), one => std::slice::from_ref(one) };
        let fields = self.row_columns(id).unwrap_or_default();
        let mut found = Vec::new();
        for change in changes {
            let sql::TypeAction::DropAttribute(name, ..) = change else { continue; };
            let Some(number) = fields.iter().position(|f| f.name == *name) else { continue; };
            let on = format!("column {} of composite type {}", name, self.reg_name(2206, id));
            found.extend(self.field_users(id, number, &on).into_iter().map(|(_, f)| f));
        }
        found
    }

    /// The definitions that read the field `number` of the type `id`, each
    /// with its table.
    pub(super) fn field_users(&self, id: u32, number: usize, on: &str) -> Vec<(u32, Found)> {
        let mut found = Vec::new();
        for t in self.tables.values() {
            let table = self.reg_name(2205, t.oid);
            for c in &t.columns {
                if c.generated.as_ref().map_or(false, |e| reads(e, id, number)) {
                    found.push((t.oid, Found { what: Dependent::Column { table: t.oid, column: c.name.clone() },
                        label: format!("column {} of table {}", c.name, table), on: on.to_string() }));
                }
                if c.default.as_ref().map_or(false, |e| reads(e, id, number)) {
                    found.push((t.oid, Found { what: Dependent::Default { table: t.oid, column: c.name.clone() },
                        label: format!("default value for column {} of table {}", c.name, table), on: on.to_string() }));
                }
            }
            for r in &t.rules {
                if let constraints::Test::Check(e) = &r.test {
                    if reads(e, id, number) {
                        found.push((t.oid, Found { what: Dependent::Check { table: t.oid, rule: r.name.clone() },
                            label: format!("constraint {} on table {}", r.name, table), on: on.to_string() }));
                    }
                }
            }
            for x in &t.indexes {
                if x.extra.expressions.values().chain(x.extra.predicate.iter()).any(|(e, _)| reads(e, id, number)) {
                    found.push((t.oid, Found { what: Dependent::Index { table: t.oid, oid: x.oid },
                        label: format!("index {}", self.reg_name(2205, x.oid)), on: on.to_string() }));
                }
            }
            if t.part.key.iter().flat_map(|k| &k.parts).any(|p| p.expr.as_ref().map_or(false, |(e, _)| reads(e, id, number))) {
                found.push((t.oid, Found { what: Dependent::Partitioned { table: t.oid }, label: format!("table {}", table), on: on.to_string() }));
            }
            let part = |name: &str| Part::read(name).map_or(false, |p| p.owner == id && p.number == number);
            if t.view.as_ref().and_then(|v| self.view_reads(t.oid, v)).map_or(false, |facts| facts.fields().iter().any(|f| part(&f.2))) {
                let label = format!("{} {}", t.kind(), table);
                let mut views = vec![(t.oid, label.clone(), on.to_string())];
                views.extend(self.view_dependents(t.oid, label, None));
                for (oid, label, on) in views {
                    if found.iter().any(|(_, f)| f.label == label) { continue; }
                    found.push((oid, Found { what: Dependent::View { oid }, label, on }));
                }
            }
        }
        found
    }
}

/// `table` once the fields of the composite type `id` have moved: `shape`
/// has the old number of each. `None` if nothing in it says otherwise.
pub(super) fn moved(table: &Table, id: u32, shape: &[Option<usize>]) -> Result<Option<Table>, SqlError> {
    let mut t = table.clone();
    let mut changed = false;
    for c in &mut t.columns {
        if c.ty != Type::Named(id) { continue; }
        for e in c.default.iter_mut().chain(c.generated.iter_mut()) { changed |= reorder(e, shape); }
    }
    let mut pending = t.stored_trees();
    while let Some(e) = pending.pop() {
        if let ExprKind::Function { name, .. } = &mut e.kind {
            if let Some(part) = Part::read(name).filter(|p| p.owner == id) {
                let to = shape.iter().position(|from| *from == Some(part.number)).ok_or_else(no_transaction)?;
                if to != part.number {
                    let rest = name.split_once('/').map(|x| x.1.to_string()).unwrap_or_default();
                    *name = format!("{}{}/{}", PART, to, rest);
                    changed = true;
                }
            }
        }
        if let ExprKind::Cast { operand, type_name } = &mut e.kind {
            if type_name.dimensions == 0 && !type_name.name.ends_with("[]") && stored_types::pin_of(&type_name.name).map_or(false, |p| p.oid == id) {
                changed |= reorder(operand, shape);
            }
        }
        views::children(e, &mut pending, &mut Vec::new());
    }
    if !changed { return Ok(None); }
    t.rebind()?;
    Ok(Some(t))
}

/// Give `ROW(...)` that becomes a value of the type its new fields.
fn reorder(e: &mut sql::Expr, shape: &[Option<usize>]) -> bool {
    let position = e.position;
    let ExprKind::Function { name, args, .. } = &mut e.kind else { return false; };
    if name != "row" { return false; }
    let old = std::mem::take(args);
    for from in shape {
        args.push(from.and_then(|i| old.get(i).cloned()).unwrap_or(sql::Expr { kind: ExprKind::Null, position, height: 1 }));
    }
    true
}

/// Whether the definition of `t` reads a field of the composite type `id`, or makes a value of it.
pub(super) fn uses(t: &Table, id: u32) -> bool {
    let mut t = t.clone();
    let mut pending = t.stored_trees();
    while let Some(e) = pending.pop() {
        if matches!(&e.kind, ExprKind::Function { name, .. } if Part::read(name).map_or(false, |p| p.owner == id)) { return true; }
        if matches!(&e.kind, ExprKind::Cast { type_name, .. } if stored_types::pin_of(&type_name.name).map_or(false, |p| p.oid == id)) { return true; }
        views::children(e, &mut pending, &mut Vec::new());
    }
    false
}

fn names_field(e: &mut sql::Expr) -> bool {
    let mut pending = vec![e];
    while let Some(e) = pending.pop() {
        if matches!(&e.kind, ExprKind::Function { name, .. } if name.starts_with("#field")) { return true; }
        views::children(e, &mut pending, &mut Vec::new());
    }
    false
}

fn reads(e: &sql::Expr, id: u32, number: usize) -> bool {
    let mut e = e.clone();
    let mut pending = vec![&mut e];
    while let Some(e) = pending.pop() {
        if let ExprKind::Function { name, .. } = &e.kind {
            if Part::read(name).map_or(false, |p| p.owner == id && p.number == number) { return true; }
        }
        views::children(e, &mut pending, &mut Vec::new());
    }
    false
}

/// Take the notes in the order that binding made them: the value's own
/// fields come before the field of the value.
fn replace(e: &mut sql::Expr, fields: &mut Vec<(usize, String, String)>, depth: usize) {
    if depth > 1000 { return; }
    let mut children = Vec::new();
    views::children(e, &mut children, &mut Vec::new());
    for child in children { replace(child, fields, depth.saturating_add(1)); }
    let at = e.position;
    let ExprKind::Function { name, .. } = &mut e.kind else { return; };
    let Some(field) = name.strip_prefix("#field") else { return; };
    let Some(n) = fields.iter().position(|(pos, f, _)| *pos == at && f == field) else { return; };
    *name = fields.remove(n).2;
}
