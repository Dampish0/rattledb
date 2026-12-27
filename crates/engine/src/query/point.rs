//! Reads of one row by the whole of a unique key, as in
//! `SELECT name FROM t WHERE id = $1`. Most of what a statement does besides
//! the look into the index and the table is the same each time. So the first
//! execution notes here what the later ones need of the plan, and those only
//! need a snapshot and the values of the parameters.
//!
//! A point is part of a kept plan and holds as long as that: the definitions,
//! the settings and the user are those of the execution that made it, which
//! was allowed to read the table.
use super::*;
use bind::CmpOp;
use store::{Found, SnapshotGuard};

/// The types of parameters that a point takes, which every caller has to turn
/// into the values of just these types.
const TAKEN: [u32;6] = [20,21,23,25,1043,2950];
/// The types that it shows: `Settings::format` has the text of their values,
/// and nothing else decides it.
const SHOWN: [u32;17] = [16,17,20,21,23,25,114,700,701,1042,1043,1082,1114,1184,1700,2950,3802];
/// Longer rows go the usual way, which counts the memory that they take.
const LONGEST: usize = 65536;

/// Where the value of a key column comes from.
enum From {
    /// A parameter, by its place, for a column of this type.
    Given(usize,Type),
    Fixed(Value),
}

/// The values of all columns of a unique key.
pub(crate) struct Key(Vec<From>);

pub struct Point {
    table: u32,
    index: u32,
    key: Key,
    /// The parameter that LIMIT names, if it does.
    limit: Option<usize>,
    wanted: Vec<bool>,
    /// The column of the table behind each one of the result.
    shown: Vec<usize>,
    /// What the rows have in columns that they were stored without.
    absent: Vec<Value>,
    columns: Option<Vec<Column>>,
}

/// What a point found.
pub enum Hit {
    /// Nothing that it could tell: run the statement as usual.
    Unsure,
    Nothing,
    /// The row of the table. `Point::values` has those of the result.
    Row(Vec<Value>),
}

impl Point {
    /// The point that `plan` is, if it is one. The plan has just run.
    #[inline(never)]
    pub(crate) fn of(engine: &Engine, plan: &Plan) -> Option<Point> {
        if !plan.plain() || plan.pulled || plan.lifted || !plan.outer_slots.is_empty() || plan.extra != 0
            || !plan.group.is_empty() || !plan.aggregates.is_empty() || plan.having.is_some() || !plan.group_srfs.is_empty()
            || plan.with_ties || !plan.handed.is_empty() || !plan.within.is_empty() || engine.statements_active() { return None; }
        let types = engine.params.as_ref()?.types();
        if !types.iter().all(|t| TAKEN.contains(t)) { return None; }
        let limit = match plan.limit.as_ref().map(|b| &b.kind) {
            None => None,
            Some(Kind::Const(Value::Int8(1..) | Value::Int4(1..))) => None,
            Some(Kind::Param(n)) => Some(n.checked_sub(1)?),
            Some(_) => return None,
        };
        let input = plan.inputs.first()?;
        let (table,only) = input.base(engine).ok()??;
        if table.oid < 16384 || counters::is_local(table.oid) || table.view.is_some() || table.part.key.is_some()
            || table.part.heirs && !only || input.system_columns() != 0 { return None; }
        if engine.row_filter_as(table,"select",false,input.principal()?).ok()?.is_some() { return None; }
        let terms = access::terms(plan.filter.as_ref());
        let (index,key) = table.indexes.iter().find_map(|i| Some((i.oid,Key::of(engine,i,&terms,&types)?)))?;
        let columns = engine.result_columns(plan);
        let mut wanted = vec![false; table.columns.len()];
        let mut shown = Vec::new();
        for (target,column) in plan.targets.iter().zip(&columns) {
            let (Kind::Column(n) | Kind::WireColumn(n,_)) = &target.bound.kind else { return None; };
            if !SHOWN.contains(&column.type_oid) { return None; }
            *wanted.get_mut(*n)? = true;
            shown.push(*n);
        }
        let absent = (0..table.columns.len()).map(|n| table.missing_value(n).cloned().unwrap_or(Value::Null)).collect();
        Some(Point { table: table.oid,index,key,limit,wanted,shown,absent,columns: Some(columns) })
    }

    /// The table that it reads.
    pub fn table(&self) -> u32 { self.table }

    /// The index whose key it has.
    pub(crate) fn index(&self) -> u32 { self.index }

    /// The columns of the result, which there always are.
    pub fn columns(&self) -> &Option<Vec<Column>> { &self.columns }

    /// Look for the row in `image`. `given` are the values of the parameters.
    pub fn read(&self, image: &SnapshotGuard, given: &[Value]) -> Hit {
        if let Some(n) = self.limit {
            if !matches!(given.get(n),Some(Value::Int8(1..))) { return Hit::Unsure; }
        }
        let Some(key) = self.key.given(given) else { return Hit::Unsure; };
        match image.by_key(self.table,self.index,&key,&self.wanted,LONGEST) {
            Ok(Found::Nothing) => Hit::Nothing,
            Ok(Found::Row(row)) => Hit::Row(row),
            // The usual way finds the same error, and says what it is about.
            Ok(Found::Long) | Err(_) => Hit::Unsure,
        }
    }

    /// The values that the result has of `row`, in order.
    pub fn values<'a>(&'a self, row: &'a [Value]) -> impl Iterator<Item=&'a Value> + 'a {
        self.shown.iter().map(move |&n| row.get(n).or_else(|| self.absent.get(n)).unwrap_or(&Value::Null))
    }
}

impl Key {
    /// Where the key of `index` comes from, if `terms` make each of its columns
    /// equal to a value and say nothing else, and no two rows have the same key.
    pub(crate) fn of(engine: &Engine, index: &index::Index, terms: &[&Bound], types: &[u32]) -> Option<Key> {
        if index.extra.invalid || index.extra.access.is_some() || index.extra.predicate.is_some() || !index.extra.expressions.is_empty()
            || !index.spec.unique || terms.len() != index.spec.columns.len() || terms.is_empty() { return None; }
        let mut key = Vec::new();
        for (i,column) in index.spec.columns.iter().enumerate() {
            key.push(terms.iter().find_map(|term| {
                let Kind::Cmp(CmpOp::Eq,a,b) = &term.kind else { return None; };
                let value = if index.matches(i,a) { b } else if index.matches(i,b) { a } else { return None; };
                source(engine,value,column.ty,types)
            })?);
        }
        Some(Key(key))
    }

    /// The key where the parameters are `given`. None if one of its values is
    /// NULL or can't be compared.
    pub(crate) fn given(&self, given: &[Value]) -> Option<Vec<Value>> {
        let mut key = Vec::with_capacity(self.0.len());
        for from in &self.0 {
            let value = match from {
                From::Fixed(v) => v.clone(),
                From::Given(n,ty) => access::compatible(given.get(*n)?.clone(),*ty)?,
            };
            if value.is_null() { return None; }
            key.push(value);
        }
        Some(key)
    }
}

fn source(engine: &Engine, b: &Bound, ty: Type, types: &[u32]) -> Option<From> {
    let whole = |t: Type| matches!(t,Type::Int2 | Type::Int4 | Type::Int8);
    let text = |t: Type| matches!(t,Type::Text | Type::Varchar);
    match &b.kind {
        Kind::Param(n) => {
            let n = n.checked_sub(1)?;
            let given = parameter_type(*types.get(n)?).ok()?;
            let fits = whole(given) && whole(ty) || text(given) && text(ty) || given == Type::Uuid && ty == Type::Uuid;
            fits.then_some(From::Given(n,ty))
        }
        Kind::Const(_) | Kind::NumericLiteral(_) if whole(ty) || text(ty) => {
            let value = access::literal(&Execution::new(engine),b,ty)?;
            let same = types::type_of(&value) == ty || matches!(value,Value::Text(_)) && text(ty);
            same.then_some(From::Fixed(value))
        }
        _ => None,
    }
}

impl Engine {
    /// Count a read by `point` that found a row or didn't.
    pub fn count_point(&self, point: &Point, found: bool) {
        let rows = i64::from(found);
        self.counters.scan(point.table,Some(point.index),settings::micros().unwrap_or(0));
        self.counters.tuples(point.table,Some(point.index),rows,rows);
        self.counters.flush(true);
    }
}
