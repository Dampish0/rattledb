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

/// Rows that a statement goes through to change them, or to compare new ones
/// with them (`Schema::sweeps`).
pub struct Sweep {
    /// The tables that have the rows.
    pub tables: Vec<u32>,
    /// The tables that these are joined with, if they are. A join changes about
    /// as many rows as the smaller side has.
    pub joined: Option<Vec<u32>>,
    /// Only the rows with this key.
    pub key: Option<Sought>,
}

/// A list of keys up to this length asks for single rows.
const LISTED: usize = 1000;

/// So many queries are looked into for the tables of a join.
const NESTED: usize = 64;

impl Schema {
    /// What `stmt` goes through to change rows, as far as its text says so:
    /// nothing if it asks for single rows, only adds some, or only reads.
    pub fn sweeps(&self, stmt: &Statement, given: &[Value]) -> Vec<Sweep> {
        let mut found = Vec::new();
        let mut named: Vec<&sql::Cte> = Vec::new();
        let mut parts = vec![stmt];
        while let Some(part) = parts.pop() {
            match part {
                Statement::Explain(e) if e.analyze => parts.push(&e.statement),
                Statement::With(ctes,main) => {
                    parts.push(&**main);
                    parts.extend(ctes.iter().filter_map(|c| c.change.as_deref()));
                    named.extend(ctes);
                }
                Statement::Update(s) => found.extend(self.sweep(part,&s.table,&s.from,s.filter.as_ref(),given,&named)),
                Statement::Delete(s) => found.extend(self.sweep(part,&s.table,&s.from,s.filter.as_ref(),given,&named)),
                Statement::Merge(s) => found.extend(self.sweep(part,&s.table,&s.from,None,given,&named)),
                Statement::Insert(s) if s.conflict.is_some() => if let sql::InsertSource::Select(q) = &s.source {
                    found.push(Sweep { tables: self.read_by(&q.from,&named),joined: None,key: None });
                },
                _ => {}
            }
        }
        found
    }

    fn sweep(&self, stmt: &Statement, table: &sql::TableRef, from: &[sql::FromItem], filter: Option<&Expr>, given: &[Value], named: &[&sql::Cte])
        -> Option<Sweep> {
        let of = self.0.find_table(&table.name).ok()?;
        if !from.is_empty() {
            return Some(Sweep { tables: self.stored(of,table.only),joined: Some(self.read_by(from,named)),key: None });
        }
        if filter.map_or(false,|f| singles(of,f)) { return None; }
        Some(Sweep { tables: self.stored(of,table.only),joined: None,key: self.sought(stmt,given) })
    }

    /// The tables with the rows of `table`.
    fn stored(&self, table: &Table, only: bool) -> Vec<u32> { self.0.below(table,only).iter().map(|t| t.oid).collect() }

    /// The tables that a FROM clause reads, in subqueries too.
    fn read_by(&self, from: &[sql::FromItem], named: &[&sql::Cte]) -> Vec<u32> {
        let mut found = Vec::new();
        let mut left = vec![from];
        for _ in 0..NESTED {
            let Some(items) = left.pop() else { break; };
            for t in items.iter().flat_map(|item| item.tables()) {
                if let Some(q) = &t.derived { left.push(&q.from); continue; }
                if t.function.is_some() || !t.rows_from.is_empty() { continue; }
                let cte = named.iter().find(|c| t.name.schema.is_none() && c.name.name == t.name.name);
                if let Some(c) = cte { left.push(&c.query.from); }
                else if let Ok(of) = self.0.find_table(&t.name) { found.extend(self.stored(of,t.only)); }
            }
        }
        found
    }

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

/// Whether a condition asks for the row of a cursor, or for those with one of
/// some unique keys.
fn singles(table: &Table, filter: &Expr) -> bool {
    let key = |e: &Expr| column(table,e).map_or(false,|n| table.indexes.iter().any(|i| i.unconditional() && i.keys.as_slice() == [n]));
    let mut left = vec![filter];
    while let Some(e) = left.pop() {
        let one = match &e.kind {
            ExprKind::Binary { op: BinaryOp::And, left: a, right: b } => { left.push(a); left.push(b); false }
            ExprKind::InList { operand, list, negated: false } => list.len() <= LISTED && key(operand),
            ExprKind::Function { name, args, .. } if name == "#any=" => args.first().map_or(false,|a| key(a)),
            ExprKind::Column { table: Some(t), .. } => t == crate::current_of::MARK,
            _ => false,
        };
        if one { return true; }
    }
    false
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
