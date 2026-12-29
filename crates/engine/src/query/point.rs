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
use store::{Field, Found, Sight, SnapshotGuard};
use std::sync::OnceLock;

/// The types of parameters that a point takes, which every caller has to turn
/// into the values of just these types.
const TAKEN: [u32;6] = [20,21,23,25,1043,2950];
/// The types of arrays that a list takes besides.
const ARRAYS: [u32;3] = [1005,1007,1016];
/// The types that it shows: `Settings::format` has the text of their values,
/// and nothing else decides it.
const SHOWN: [u32;17] = [16,17,20,21,23,25,114,700,701,1042,1043,1082,1114,1184,1700,2950,3802];
/// Longer rows go the usual way, which counts the memory that they take.
const LONGEST: usize = 65536;
/// How many keys a list may have. The usual way may read all of the table
/// instead of a good part of it, which is never less than this.
const MOST: usize = 1024;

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
    /// The index's column and the parameter for it, if it is one whole number.
    whole: Option<(btree::Column,usize)>,
    /// How a client hears of the columns. See `Point::head()`.
    heads: [OnceLock<Vec<u8>>;2],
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
        let types = engine.params.as_ref()?.types();
        if !types.iter().all(|t| TAKEN.contains(t)) { return None; }
        let limit = match plan.limit.as_ref().map(|b| &b.kind) {
            None => None,
            Some(Kind::Const(Value::Int8(1..) | Value::Int4(1..))) => None,
            Some(Kind::Param(n)) => Some(n.checked_sub(1)?),
            Some(_) => return None,
        };
        let table = Point::alone(engine,plan)?;
        let terms = access::terms(plan.filter.as_ref());
        let (index,key,column) = table.indexes.iter().find_map(|i| Some((i.oid,Key::of(engine,i,&terms,&types)?,i.spec.columns.first().copied()?)))?;
        let whole = match key.0.as_slice() { [From::Given(n,Type::Int2 | Type::Int4 | Type::Int8)] => Some((column,*n)), _ => None };
        Point::shows(engine,plan,table,Point { table: table.oid,index,key,limit,wanted: Vec::new(),shown: Vec::new(),absent: Vec::new(),columns: None,whole,heads: Default::default() })
    }

    /// The table that `plan` reads, if it does nothing but choose rows of it by
    /// a condition, and everybody may see them.
    fn alone<'a>(engine: &'a Engine, plan: &Plan) -> Option<&'a Table> {
        if !plan.plain() || plan.pulled || plan.lifted || !plan.outer_slots.is_empty() || plan.extra != 0
            || !plan.group.is_empty() || !plan.aggregates.is_empty() || plan.having.is_some() || !plan.group_srfs.is_empty()
            || plan.with_ties || !plan.handed.is_empty() || !plan.within.is_empty() || engine.statements_active() { return None; }
        let input = plan.inputs.first()?;
        let (table,only) = input.base(engine).ok()??;
        if table.oid < 16384 || counters::is_local(table.oid) || table.view.is_some() || table.part.key.is_some()
            || table.part.heirs && !only || input.system_columns() != 0 { return None; }
        if engine.row_filter_as(table,"select",false,input.principal()?).ok()?.is_some() { return None; }
        Some(table)
    }

    /// `point` with what the result of `plan` has of a row.
    fn shows(engine: &Engine, plan: &Plan, table: &Table, point: Point) -> Option<Point> {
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
        Some(Point { wanted,shown,absent,columns: Some(columns),..point })
    }

    /// The table that it reads.
    pub fn table(&self) -> u32 { self.table }

    /// The index whose key it has.
    pub(crate) fn index(&self) -> u32 { self.index }

    /// The columns of the result, which there always are.
    pub fn columns(&self) -> &Option<Vec<Column>> { &self.columns }

    /// Where a session keeps how it tells its client of the columns, all of
    /// them as text or all of them binary, so that it needn't be put together
    /// for every read.
    pub fn head(&self, binary: bool) -> &OnceLock<Vec<u8>> {
        let [text, binaries] = &self.heads;
        if binary { binaries } else { text }
    }

    /// The table and the index.
    pub fn place(&self) -> (u32,u32) { (self.table,self.index) }

    /// The parameter that is the whole key, if that is one whole number and
    /// nothing else has to be known. `show` takes it.
    pub fn whole(&self) -> Option<usize> { if self.limit.is_some() { None } else { self.whole.map(|(_,n)| n) } }

    /// Give `each` the values of the result for the row with the key `n`, in
    /// order. False if it wasn't found at once or has values of other types
    /// than `Field` knows. Then `read` tells, and `each` may have been called.
    pub fn show(&self, image: &SnapshotGuard, n: i64, each: &mut dyn FnMut(Field<'_>) -> bool) -> bool {
        let Some((key,size)) = self.encoded(n) else { return false; };
        image.show_by_key(self.table,self.index,key.get(..size).unwrap_or(&[]),&self.shown,LONGEST,
            &mut |i,field| self.fill(i,field,each)).is_some()
    }

    /// Look for the rows with the keys `all` at once, for `show_one`.
    pub fn sights(&self, image: &SnapshotGuard, all: &mut dyn Iterator<Item = i64>) -> Vec<Sight> {
        let mut keys = Vec::new();
        for n in all { keys.push(self.encoded(n)); }
        image.rows_by_key(self.table,self.index,&keys)
    }

    /// `show` for a row that was looked for before.
    pub fn show_one(&self, sight: &Sight, each: &mut dyn FnMut(Field<'_>) -> bool) -> bool {
        sight.show(&self.shown,LONGEST,&mut |i,field| self.fill(i,field,each)).is_some()
    }

    fn encoded(&self, n: i64) -> Option<([u8; 9],usize)> { self.whole.as_ref().and_then(|(column,_)| btree::whole(column,n)) }

    /// Give `each` the value `i` of the result, which is the column's default
    /// if the row was stored before there was such a column.
    fn fill(&self, i: usize, field: Option<Field<'_>>, each: &mut dyn FnMut(Field<'_>) -> bool) -> bool {
        each(match field {
            Some(field) => field,
            None => match self.shown.get(i).and_then(|n| self.absent.get(*n)) {
                None | Some(Value::Null) => Field::Null,
                Some(Value::Bool(b)) => Field::Bool(*b),
                Some(Value::Int2(n)) => Field::Int2(*n),
                Some(Value::Int4(n)) => Field::Int4(*n),
                Some(Value::Int8(n)) => Field::Int8(*n),
                Some(Value::Text(s)) => Field::Text(s),
                Some(_) => return false,
            },
        })
    }

    /// Look for the row in `image`. `given` are the values of the parameters.
    pub fn read(&self, image: &SnapshotGuard, given: &[Value]) -> Hit {
        let Some(key) = self.keyed(given) else { return Hit::Unsure; };
        Point::hit(image.by_key(self.table,self.index,&key,&self.wanted,LONGEST))
    }

    /// Look for the row as `tx` sees it, which may have changed it.
    pub(crate) fn read_own(&self, tx: &store::Txn, given: &[Value]) -> Hit {
        let Some(key) = self.keyed(given) else { return Hit::Unsure; };
        match tx.seen_by_key(self.table,self.index,&key) {
            Ok(Some(Some(seen))) => Point::hit(seen.found(&self.wanted,LONGEST)),
            Ok(Some(None)) => Hit::Nothing,
            Ok(None) | Err(_) => Hit::Unsure,
        }
    }

    fn keyed(&self, given: &[Value]) -> Option<Vec<Value>> {
        if self.key.0.is_empty() { return None; }
        if let Some(n) = self.limit {
            if !matches!(given.get(n),Some(Value::Int8(1..))) { return None; }
        }
        self.key.given(given)
    }

    fn hit(found: Result<Found,SqlError>) -> Hit {
        match found {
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

/// Reads of the rows whose key is one of several whole numbers, as in
/// `SELECT name FROM t WHERE id = ANY ($1)` or `WHERE id IN ($1, $2)`. It holds
/// as long as a point does.
pub struct List {
    /// What there is to say but for the keys. It finds nothing by itself.
    point: Point,
    /// The type of the index's column.
    ty: Type,
    keys: Keys,
}

enum Keys {
    /// The elements of the only parameter.
    Array,
    /// Each one by itself.
    Each(Vec<From>),
}

impl List {
    /// The list that `plan` is, if it is one. The plan has just run.
    #[inline(never)]
    pub(crate) fn of(engine: &Engine, plan: &Plan) -> Option<List> {
        let types = engine.params.as_ref()?.types();
        if plan.limit.is_some() || !types.iter().all(|t| TAKEN.contains(t) || ARRAYS.contains(t)) { return None; }
        let table = Point::alone(engine,plan)?;
        let terms = access::terms(plan.filter.as_ref());
        let [term] = terms.as_slice() else { return None; };
        let Kind::InList { tests,negated: false,.. } = &term.kind else { return None; };
        let (index,ty,keys) = table.indexes.iter().find_map(|i| {
            let [column] = i.spec.columns.as_slice() else { return None; };
            // Only an index in ascending order has such keys.
            if !i.unconditional() || btree::whole(column,0).is_none() { return None; }
            Some((i.oid,column.ty,Keys::of(engine,i,tests,column.ty,&types)?))
        })?;
        let point = Point { table: table.oid,index,key: Key(Vec::new()),limit: None,wanted: Vec::new(),shown: Vec::new(),absent: Vec::new(),
            columns: None,whole: None,heads: Default::default() };
        Some(List { point: Point::shows(engine,plan,table,point)?,ty,keys })
    }

    /// The table, the index and the columns of the result.
    pub fn point(&self) -> &Point { &self.point }

    /// Whether the only parameter is an array with the keys.
    pub fn array(&self) -> bool { matches!(self.keys,Keys::Array) }

    /// The keys where the parameters are `given`, if they aren't an array.
    /// NULL equals nothing.
    pub fn keys(&self, given: &[Option<i64>]) -> Option<Vec<i64>> {
        let Keys::Each(all) = &self.keys else { return None; };
        let mut keys = Vec::with_capacity(all.len());
        for from in all {
            match from {
                From::Given(n,_) => keys.extend(*given.get(*n)?),
                From::Fixed(v) => keys.push(number(v)?),
            }
        }
        Some(keys)
    }

    /// The keys where the parameters have these values.
    pub fn named(&self, given: &[Value]) -> Option<Vec<i64>> {
        if self.array() {
            return match given {
                [Value::Null] => Some(Vec::new()),
                [Value::Array(_,all)] => {
                    let mut keys = Vec::new();
                    for v in all.unnest().flatten() { keys.push(number(v)?); }
                    Some(keys)
                }
                _ => None,
            };
        }
        let mut all = Vec::with_capacity(given.len());
        for v in given { all.push(if v.is_null() { None } else { Some(number(v)?) }); }
        self.keys(&all)
    }

    /// Give `each` the rows with `keys` that `image` has, in the order in which
    /// the usual way reads them, and say how many there were. After None that
    /// way has to answer; `each` may have been called.
    pub fn read(&self, image: &SnapshotGuard, keys: Vec<i64>, each: &mut dyn FnMut(&[Value]) -> bool) -> Option<usize> {
        self.read_own(&store::Txn::reader(image.clone()),keys,each)
    }

    /// `read` for the rows that `tx` sees.
    pub(crate) fn read_own(&self, tx: &store::Txn, mut keys: Vec<i64>, each: &mut dyn FnMut(&[Value]) -> bool) -> Option<usize> {
        keys.sort_unstable();
        keys.dedup();
        if keys.len() > MOST { return None; }
        let mut values = Vec::with_capacity(keys.len());
        for n in keys {
            // No row has a key that is out of the column's range.
            let value = match self.ty {
                Type::Int2 => i16::try_from(n).ok().map(Value::Int2),
                Type::Int4 => i32::try_from(n).ok().map(Value::Int4),
                _ => Some(Value::Int8(n)),
            };
            values.extend(value);
        }
        let mut tids = Vec::with_capacity(values.len());
        for some in values.chunks(access::TOGETHER) {
            let wanted: Vec<&[Value]> = some.iter().map(std::slice::from_ref).collect();
            tids.extend(tx.by_keys(self.point.index,&wanted).ok()??.into_iter().flatten());
        }
        if tids.len() <= access::SHORT_READ { tids.sort_unstable(); }
        let mut getter = tx.getter(self.point.table).ok()?;
        let mut row = Vec::new();
        for tids in tids.chunks(access::TOGETHER) {
            access::ahead(&mut getter,tids).ok()?;
            for tid in tids {
                if !getter.read(*tid,&self.point.wanted,&mut row).ok()? || !each(&row) { return None; }
            }
        }
        Some(tids.len())
    }
}

/// The whole number that `v` is.
fn number(v: &Value) -> Option<i64> {
    match v {
        Value::Int2(n) => Some(i64::from(*n)),
        Value::Int4(n) => Some(i64::from(*n)),
        Value::Int8(n) => Some(*n),
        _ => None,
    }
}

impl Keys {
    /// Where the keys come from, if `tests` make the only column of `index`,
    /// which has the type `ty`, equal to one of them.
    fn of(engine: &Engine, index: &index::Index, tests: &[Bound], ty: Type, types: &[u32]) -> Option<Keys> {
        if let Some((x,items)) = crate::in_list::array(tests) {
            let array = matches!(items.kind,Kind::Param(1)) && matches!(types,[t] if ARRAYS.contains(t));
            return if array && index.matches(0,bare(x)) { Some(Keys::Array) } else { None };
        }
        let mut keys = Vec::with_capacity(tests.len());
        for test in tests {
            let Kind::Cmp(CmpOp::Eq,x,value) = &test.kind else { return None; };
            if !index.matches(0,bare(x)) { return None; }
            keys.push(source(engine,value,ty,types)?);
        }
        Some(Keys::Each(keys))
    }
}

/// What `b` makes a wider whole number of, or `b`.
fn bare(b: &Bound) -> &Bound {
    match &b.kind {
        Kind::Cast { operand,truncate: None, .. } if matches!((operand.ty,b.ty),(Type::Int2,Type::Int4 | Type::Int8) | (Type::Int4,Type::Int8)) => operand,
        _ => b,
    }
}

impl Key {
    /// Where the key of `index` comes from, if `terms` make each of its columns
    /// equal to a value and say nothing else, and no two rows have the same key.
    pub(crate) fn of(engine: &Engine, index: &index::Index, terms: &[&Bound], types: &[u32]) -> Option<Key> {
        if !index.unconditional() || terms.len() != index.spec.columns.len() || terms.is_empty() { return None; }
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
    /// Whether there are counters for a point at `place`.
    pub fn counts_point(&self, place: (u32,u32)) -> bool { self.counters.table(place.0).is_some() && self.counters.index(place.1).is_some() }

    /// Count `reads` of a point by its `place` until `now`, of which so many
    /// found a row.
    pub fn count_point(&self, place: (u32,u32), reads: i64, found: i64, now: i64) {
        self.counters.lookups(place.0,place.1,reads,found,now);
        self.counters.flush(true);
    }
}
