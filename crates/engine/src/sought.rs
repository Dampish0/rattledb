//! Which rows a statement will look for by a key, as far as its text says so.
//! The session loads their pages before it has the store to itself
//! (`Store::look_ahead`). Nothing depends on it, so it only knows the usual
//! form: one table, and conditions with `=` joined by AND.
use super::*;
use sql::{BinaryOp, Expr, ExprKind};

/// Rows of a table by the first columns of an index.
pub struct Sought {
    pub table: u32,
    pub index: u32,
    pub spec: btree::Spec,
    pub key: Vec<u8>,
}

impl Schema {
    /// The rows that `stmt` looks for with its parameters `given`.
    pub fn sought(&self, stmt: &Statement, given: &[Value]) -> Option<Sought> {
        let (table,filter) = match stmt {
            Statement::Update(s) if s.from.is_empty() => (&s.table,s.filter.as_ref()?),
            Statement::Delete(s) if s.from.is_empty() => (&s.table,s.filter.as_ref()?),
            Statement::Select(s) if s.ctes.is_empty() && s.set.is_none() => match s.from.as_slice() {
                [only] if only.joins.is_empty() => (&only.first,s.filter.as_ref()?),
                _ => return None,
            },
            _ => return None,
        };
        if table.nested.is_some() || table.derived.is_some() || table.function.is_some() || !table.rows_from.is_empty() { return None; }
        let table = self.0.find_table(&table.name).ok()?;
        if table.oid < 16384 || table.view.is_some() || table.part.key.is_some() { return None; }
        let mut terms = Vec::new();
        let mut left = vec![filter];
        while let Some(e) = left.pop() {
            match &e.kind {
                ExprKind::Binary { op: BinaryOp::And, left: a, right: b } => { left.push(a); left.push(b); }
                ExprKind::Binary { op: BinaryOp::Eq, left: a, right: b } => {
                    if let Some(n) = column(table,a) { terms.push((n,&**b)); }
                    if let Some(n) = column(table,b) { terms.push((n,&**a)); }
                }
                _ => {}
            }
        }
        if terms.is_empty() { return None; }
        let mut best: Option<(&index::Index,Vec<Value>)> = None;
        for index in table.indexes.iter() {
            if index.extra.invalid || index.extra.access.is_some() || index.extra.predicate.is_some() { continue; }
            let mut key = Vec::new();
            for (n,c) in index.keys.iter().zip(&index.spec.columns) {
                let Some(v) = terms.iter().filter(|(of,_)| of == n).find_map(|(_,e)| constant(e,c.ty,given)) else { break; };
                key.push(v);
            }
            if key.len() > best.as_ref().map_or(0,|(_,k)| k.len()) { best = Some((index,key)); }
        }
        let (index,key) = best?;
        let key = btree::encode(index.spec.columns.get(..key.len())?,key.as_slice()).ok()?;
        Some(Sought { table: table.oid,index: index.oid,spec: index.spec.clone(),key })
    }
}

fn column(table: &Table, e: &Expr) -> Option<usize> {
    match &e.kind { ExprKind::Column { name, .. } => table.column_index(name), _ => None }
}

/// The value of a constant or a parameter for a key column of type `ty`.
fn constant(e: &Expr, ty: Type, given: &[Value]) -> Option<Value> {
    let whole = matches!(ty,Type::Int2 | Type::Int4 | Type::Int8);
    let value = match &e.kind {
        ExprKind::Number(n) if whole => Value::Int8(n.parse().ok()?),
        ExprKind::String(s) if whole => Value::Int8(s.trim().parse().ok()?),
        ExprKind::String(s) if matches!(ty,Type::Text | Type::Varchar) => Value::Text(s.as_str().into()),
        ExprKind::Param(n) => given.get(n.checked_sub(1)?)?.clone(),
        _ => return None,
    };
    if value.is_null() { return None; }
    access::compatible(value,ty)
}
