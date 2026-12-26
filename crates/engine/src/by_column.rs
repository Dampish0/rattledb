//! Conditions on the columns of one table, tested on arrays of their values
//! (see the crate `columns`) instead of row by row.
//!
//! What an array can tell is a comparison with a constant, membership in a
//! list, whether there is a value, and for text anything that depends on
//! nothing else, which is then found out once for each different text. The
//! answer is the same as that of the condition on the row; where that isn't
//! certain, the row has to be asked.
use super::*;
use bind::CmpOp;
use columns::{Column, Data, Maker};
use std::collections::BTreeSet;
use std::sync::Arc;

/// A smaller table isn't worth the preparations.
const WORTH: usize = 512;

/// The columns of a table that something needs as arrays.
pub(crate) struct Arrays {
    /// In ascending order.
    slots: Vec<usize>,
    /// What rows have that are older than the column. None if no array holds it.
    defaults: Vec<(usize,Option<Column>)>,
}

/// These columns for some rows.
pub(crate) struct Loaded<'a> {
    pub rows: usize,
    slots: &'a [usize],
    columns: Vec<Option<Arc<Column>>>,
}

impl Arrays {
    pub fn new(table: &Table, slots: BTreeSet<usize>) -> Arrays {
        let mut defaults = Vec::new();
        for &slot in &slots {
            let Some(value) = table.missing_value(slot) else { continue; };
            let mut maker = Maker::new();
            maker.value(value);
            defaults.push((slot,maker.done()));
        }
        Arrays { slots: slots.into_iter().collect(),defaults }
    }

    pub fn load(&self, batch: &mut store::Batch) -> Result<Loaded<'_>,SqlError> {
        let mut columns = batch.columns(&self.slots)?;
        for (slot,default) in &self.defaults {
            let Ok(at) = self.slots.binary_search(slot) else { continue; };
            let Some(column) = columns.get_mut(at) else { continue; };
            if !column.as_ref().map_or(false,|c| c.absent) { continue; }
            *column = column.as_ref().and_then(|c| c.filled(default.as_ref()?)).map(Arc::new);
        }
        let rows = match columns.iter().flatten().next() {
            Some(c) => c.len(),
            None => batch.count()?,
        };
        Ok(Loaded { rows,slots: &self.slots,columns })
    }
}

impl Loaded<'_> {
    pub fn get(&self, slot: usize) -> Option<&Arc<Column>> {
        self.columns.get(self.slots.binary_search(&slot).ok()?)?.as_ref()
    }
}

/// Whether arrays hold values of this type.
pub(crate) fn fits(ty: Type) -> bool {
    number(ty) || matches!(ty,Type::Bool | Type::Date | Type::Time | Type::Timestamp | Type::Timestamptz | Type::Float8
        | Type::Text | Type::Varchar | Type::Bpchar)
}

/// Numbers that are compared by their value whichever of the types they have.
pub(crate) fn number(ty: Type) -> bool { matches!(ty,Type::Int2 | Type::Int4 | Type::Int8 | Type::Numeric) }

/// Whether a cast changes nothing that an array shows.
pub(crate) fn widens(from: Type, to: Type) -> bool {
    matches!((from,to),(Type::Varchar,Type::Text) | (Type::Int2,Type::Int4 | Type::Int8 | Type::Numeric)
        | (Type::Int4,Type::Int8 | Type::Numeric) | (Type::Int8,Type::Numeric))
}

/// The column of the table, one of the first `width` of the row, that `b` is.
pub(crate) fn slot(b: &Bound, width: usize) -> Option<usize> {
    match &b.kind {
        Kind::Cast { operand, truncate: None } if widens(operand.ty,b.ty) => slot(operand,width),
        kind => kind.column_slot().filter(|n| *n < width && fits(b.ty)),
    }
}

/// The value of `b` if it's the same for all rows of the table.
pub(crate) fn constant(engine: &Execution, b: &Bound, outer: &[Value], width: usize) -> Option<Value> {
    match b.kind.column_slot() {
        Some(n) => outer.get(n.checked_sub(width)?).cloned(),
        None => access::literal(engine,b,b.ty),
    }
}

/// A value as an array would hold it: its type, scale and number.
pub(crate) fn whole(value: &Value) -> Option<(Type,u32,i64)> {
    let mut maker = Maker::new();
    maker.value(value);
    let column = maker.done()?;
    Some((column.ty,column.scale,*column.whole()?.first()?))
}

/// One condition. The number after a scale counts units of the last place.
pub(crate) enum Test<'b> {
    Never,
    /// There is a value, or, if true, there is none.
    There(usize,bool),
    Number(usize,CmpOp,Type,u32,i64),
    /// One of the numbers, in order, or, if true, none of them.
    Among(usize,Type,u32,Vec<i64>,bool),
    Float(usize,CmpOp,f64),
    Word(usize,CmpOp,Type,Vec<u8>),
    /// Something about a text, evaluated in a row of so many columns.
    Each(usize,&'b Bound,usize),
    Either(Vec<Test<'b>>,Vec<Test<'b>>),
}

fn reversed(op: CmpOp) -> CmpOp {
    use CmpOp::*;
    match op { Lt => Gt, Gt => Lt, LtEq => GtEq, GtEq => LtEq, other => other }
}

impl<'b> Test<'b> {
    pub fn of(engine: &Execution, b: &'b Bound, outer: &[Value], width: usize) -> Option<Test<'b>> {
        if let Some(n) = slot(b,width) { return (b.ty == Type::Bool).then_some(Test::Number(n,CmpOp::Eq,Type::Bool,0,1)); }
        let found = match &b.kind {
            Kind::Not(x) if x.ty == Type::Bool => slot(x,width).map(|n| Test::Number(n,CmpOp::Eq,Type::Bool,0,0)),
            Kind::IsNull { operand, negated } => slot(operand,width).map(|n| Test::There(n,!*negated)),
            Kind::Cmp(op,x,y) => match (slot(x,width),slot(y,width)) {
                (Some(n),None) => Test::compared(engine,n,x.ty,*op,y,outer,width),
                (None,Some(n)) => Test::compared(engine,n,y.ty,reversed(*op),x,outer,width),
                _ => None,
            },
            Kind::InList { tests, negated, .. } => Test::among(engine,tests,*negated,outer,width),
            Kind::Or(x,y) => Test::all(engine,x,outer,width).zip(Test::all(engine,y,outer,width)).map(|(x,y)| Test::Either(x,y)),
            _ => None,
        };
        found.or_else(|| Test::each(b,outer,width))
    }

    /// Tests that together say what `b` does.
    pub fn all(engine: &Execution, b: &'b Bound, outer: &[Value], width: usize) -> Option<Vec<Test<'b>>> {
        access::terms(Some(b)).into_iter().map(|t| Test::of(engine,t,outer,width)).collect()
    }

    fn compared(engine: &Execution, n: usize, ty: Type, op: CmpOp, other: &Bound, outer: &[Value], width: usize) -> Option<Test<'b>> {
        Some(match constant(engine,other,outer,width)? {
            Value::Null => Test::Never,
            Value::Float8(x) if ty == Type::Float8 => Test::Float(n,op,x),
            Value::Text(s) if matches!(ty,Type::Text | Type::Varchar) => Test::Word(n,op,Type::Text,s.into_bytes()),
            Value::Bpchar(s) if ty == Type::Bpchar => Test::Word(n,op,ty,columns::trimmed(s.as_bytes()).to_vec()),
            v => {
                let (kind,scale,number_) = whole(&v)?;
                if kind != ty && !(number(kind) && number(ty)) { return None; }
                Test::Number(n,op,kind,scale,number_)
            }
        })
    }

    fn among(engine: &Execution, tests: &[Bound], not: bool, outer: &[Value], width: usize) -> Option<Test<'b>> {
        // What an array of `<> ALL` has besides its values, no list says.
        if not && in_list::array(tests).is_some() { return None; }
        let (mut at,mut found) = (None,Vec::new());
        for t in in_list::tests(engine,tests)?.iter() {
            let Kind::Cmp(CmpOp::Eq,x,item) = &t.kind else { return None; };
            let n = slot(x,width)?;
            if at.map_or(false,|(m,ty)| m != n || ty != x.ty) { return None; }
            at = Some((n,x.ty));
            match constant(engine,item,outer,width)? {
                // NOT IN is never true beside a NULL.
                Value::Null if not => return Some(Test::Never),
                Value::Null => {}
                v => {
                    let v = whole(&v)?;
                    if v.0 != x.ty && !(number(v.0) && number(x.ty)) { return None; }
                    found.push(v);
                }
            }
        }
        let Some((n,ty)) = at else { return if not { None } else { Some(Test::Never) }; };
        let scale = found.iter().map(|v| v.1).max().unwrap_or(0);
        let mut values = Vec::with_capacity(found.len());
        for v in found { values.push(v.2.checked_mul(columns::power(scale.saturating_sub(v.1))?)?); }
        values.sort();
        Some(Test::Among(n,ty,scale,values,not))
    }

    fn each(b: &'b Bound, outer: &[Value], width: usize) -> Option<Test<'b>> {
        let all = width.saturating_add(outer.len());
        let mut reads = vec![false; all];
        if !query::mark_columns(b,&mut reads) || b.can_call() || !join::repeatable(b) { return None; }
        let mut read = reads.iter().enumerate().filter(|r| *r.1).map(|r| r.0);
        let n = read.next().filter(|n| *n < width)?;
        (read.next().is_none() && textual(b,n)).then_some(Test::Each(n,b,all))
    }

    pub fn slots(&self, out: &mut BTreeSet<usize>) {
        match self {
            Test::Never => {}
            Test::There(n,_) | Test::Number(n,..) | Test::Among(n,..) | Test::Float(n,..) | Test::Word(n,..) | Test::Each(n,..) => { out.insert(*n); }
            Test::Either(x,y) => for t in x.iter().chain(y) { t.slots(out); },
        }
    }

    /// Keeps only the rows that pass. False if the arrays can't tell. Then
    /// some of the others may be kept too.
    pub fn keep(&self, engine: &Execution, from: &Loaded, keep: &mut [bool]) -> bool {
        let n = match self {
            Test::Never => { for k in keep { *k = false; } return true; }
            Test::Either(x,y) => {
                let mut other = keep.to_vec();
                let sure = every(x,engine,from,keep);
                let sure = every(y,engine,from,&mut other) && sure;
                for (k,o) in keep.iter_mut().zip(other) { *k |= o; }
                return sure;
            }
            Test::There(n,_) | Test::Number(n,..) | Test::Among(n,..) | Test::Float(n,..) | Test::Word(n,..) | Test::Each(n,..) => *n,
        };
        let Some(column) = from.get(n) else { return false; };
        if let Test::There(_,without) = self { column.keep_there(keep,*without); return true; }
        // There is no value in any row. No comparison is true then, but what
        // else is asked about a text can be.
        if column.ty == Type::Unknown {
            let Test::Each(_,b,width) = self else { column.keep_there(keep,false); return true; };
            let Ok(passed) = holds(engine,b,&vec![Value::Null; *width],&[]) else { return false; };
            if !passed { column.keep_there(keep,false); }
            return true;
        }
        match self {
            Test::Number(_,op,ty,scale,n) => {
                if column.whole().is_none() || column.ty != *ty && !(number(column.ty) && number(*ty)) { return false; }
                limited(column,keep,*op,*scale,*n);
            }
            Test::Among(_,ty,scale,values,not) => {
                if column.whole().is_none() || column.ty != *ty && !(number(column.ty) && number(*ty)) { return false; }
                if column.scale == *scale { column.keep_among(keep,values,*not); return true; }
                let mut own = Vec::with_capacity(values.len());
                // A number between two units is nobody's.
                for v in values { if let (n,true) = units(*v,*scale,column.scale) { own.extend(i64::try_from(n).ok()); } }
                column.keep_among(keep,&own,*not);
            }
            Test::Float(_,op,x) => {
                if !matches!(column.data,Data::Float(_)) { return false; }
                let (less,equal,more) = sides(*op);
                column.keep_order(keep,*x,less,equal,more);
            }
            Test::Word(_,op,ty,word) => {
                let Data::Words(words) = &column.data else { return false; };
                if column.ty != *ty { return false; }
                let (less,equal,more) = sides(*op);
                let mut passes = Vec::with_capacity(words.len());
                for n in 0..words.len() {
                    passes.push(match words.word(n).cmp(word.as_slice()) {
                        std::cmp::Ordering::Less => less,
                        std::cmp::Ordering::Equal => equal,
                        std::cmp::Ordering::Greater => more,
                    });
                }
                column.keep_words(keep,&passes);
            }
            Test::Each(at,b,width) => {
                let Data::Words(words) = &column.data else { return false; };
                if column.ty != Type::Text { return false; }
                let mut row = vec![Value::Null; *width];
                let mut passes = Vec::with_capacity(words.len());
                for n in 0..words.len() {
                    let (Ok(word),Some(slot)) = (std::str::from_utf8(words.word(n)),row.get_mut(*at)) else { return false; };
                    *slot = Value::Text(word.to_string());
                    // An error belongs to a row that gets this far.
                    let Ok(passed) = holds(engine,b,&row,&[]) else { return false; };
                    passes.push(passed);
                }
                // What a NULL gives can be true too.
                if column.has_gaps() {
                    if let Some(slot) = row.get_mut(*at) { *slot = Value::Null; }
                    if !matches!(holds(engine,b,&row,&[]),Ok(false)) { return false; }
                }
                column.keep_words(keep,&passes);
            }
            _ => return false,
        }
        true
    }
}

/// Whether column `n` is a plain text everywhere in `b`.
fn textual(b: &Bound, n: usize) -> bool {
    if b.kind.column_slot() == Some(n) { return matches!(b.kind,Kind::Column(_)) && matches!(b.ty,Type::Text | Type::Varchar); }
    b.children().into_iter().all(|c| textual(c,n))
}

/// Keeps the rows that pass all of the tests, as [`Test::keep`] does.
pub(crate) fn every(tests: &[Test], engine: &Execution, from: &Loaded, keep: &mut [bool]) -> bool {
    let mut sure = true;
    for t in tests { sure = t.keep(engine,from,keep) && sure; }
    sure
}

/// For which outcomes of a comparison the operator holds.
fn sides(op: CmpOp) -> (bool,bool,bool) {
    match op {
        CmpOp::Eq => (false,true,false),
        CmpOp::NotEq => (true,false,true),
        CmpOp::Lt => (true,false,false),
        CmpOp::LtEq => (true,true,false),
        CmpOp::Gt => (false,false,true),
        CmpOp::GtEq => (false,true,true),
    }
}

/// `n` units of the scale `from` in units of `to`, rounded down, and whether
/// that is exact.
fn units(n: i64, from: u32, to: u32) -> (i128,bool) {
    let n = i128::from(n);
    // No scale is above 16.
    let by = 10i128.checked_pow(from.abs_diff(to)).unwrap_or(1);
    if to >= from { return (n.saturating_mul(by),true); }
    (n.div_euclid(by),n.rem_euclid(by) == 0)
}

fn limited(column: &Column, keep: &mut [bool], op: CmpOp, scale: u32, n: i64) {
    let (n,exact) = units(n,scale,column.scale);
    let (least,most) = (i128::from(i64::MIN),i128::from(i64::MAX));
    let (low,high) = match op {
        CmpOp::Eq => if exact { (n,n) } else { (1,0) },
        CmpOp::NotEq => {
            match i64::try_from(n) { Ok(n) if exact => column.keep_but(keep,n), _ => column.keep_there(keep,false) }
            return;
        }
        CmpOp::Lt => (least,if exact { n.saturating_sub(1) } else { n }),
        CmpOp::LtEq => (least,n),
        CmpOp::Gt => (n.saturating_add(1),most),
        CmpOp::GtEq => (if exact { n } else { n.saturating_add(1) },most),
    };
    let (low,high) = (low.max(least),high.min(most));
    let (Ok(low),Ok(high)) = (i64::try_from(low),i64::try_from(high)) else {
        for k in keep { *k = false; }
        return;
    };
    column.keep_between(keep,low,high);
}

/// Those of a scan's conditions that arrays can tell.
pub(crate) struct Tests<'b> {
    arrays: Arrays,
    list: Vec<Test<'b>>,
    /// Whether these are all of them.
    whole: bool,
}

impl<'b> Tests<'b> {
    /// None if there are none, or not enough rows. `outer` follows the
    /// columns of the table in the rows for which the terms are meant.
    pub fn of(engine: &Execution, table: &Table, terms: &[&'b Bound], outer: &[Value]) -> Option<Tests<'b>> {
        if !worth(engine,table) { return None; }
        let mut list = Vec::new();
        for t in terms { list.extend(Test::of(engine,t,outer,table.columns.len())); }
        if list.is_empty() { return None; }
        let mut slots = BTreeSet::new();
        for t in &list { t.slots(&mut slots); }
        Some(Tests { arrays: Arrays::new(table,slots),whole: list.len() == terms.len(),list })
    }

    /// Which rows pass, and whether that is certain. If it isn't, those that
    /// are left out don't pass all the same.
    pub fn kept(&self, engine: &Execution, batch: &mut store::Batch) -> Result<(Vec<bool>,bool),SqlError> {
        let found = self.arrays.load(batch)?;
        let mut keep = vec![true; found.rows];
        let sure = every(&self.list,engine,&found,&mut keep) && self.whole;
        Ok((keep,sure))
    }
}

/// Whether the table has enough rows, and all of them in the store.
pub(crate) fn worth(engine: &Execution, table: &Table) -> bool {
    table.oid >= 16384 && !table.columns.iter().any(|c| c.ty.element().unwrap_or(c.ty) == Type::Regconfig)
        && engine.engine.tx().ok().and_then(|tx| tx.about(table.oid)).map_or(false,|n| n >= WORTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_between_two_units() {
        let mut maker = Maker::new();
        for n in [-2i64,-1,0,1,2] { maker.whole(Type::Int8,0,n); }
        maker.gap(false);
        let Some(c) = maker.done() else { panic!("refused"); };
        let kept = |op: CmpOp, scale: u32, n: i64| {
            let mut keep = [true; 6];
            limited(&c,&mut keep,op,scale,n);
            keep.iter().map(|k| if *k { 'x' } else { '.' }).collect::<String>()
        };
        // -0.5, 1.0 and numbers that no unit reaches.
        assert!(kept(CmpOp::Lt,1,-5) == "xx....");
        assert!(kept(CmpOp::LtEq,1,-5) == "xx....");
        assert!(kept(CmpOp::Gt,1,-5) == "..xxx.");
        assert!(kept(CmpOp::GtEq,1,-5) == "..xxx.");
        assert!(kept(CmpOp::Eq,1,-5) == "......");
        assert!(kept(CmpOp::NotEq,1,-5) == "xxxxx.");
        assert!(kept(CmpOp::Eq,1,10) == "...x..");
        assert!(kept(CmpOp::NotEq,1,10) == "xxx.x.");
        assert!(kept(CmpOp::Lt,1,10) == "xxx...");
        assert!(kept(CmpOp::GtEq,1,10) == "...xx.");
        assert!(kept(CmpOp::Lt,0,i64::MIN) == "......");
        assert!(kept(CmpOp::Gt,0,i64::MAX) == "......");
        assert!(kept(CmpOp::LtEq,0,i64::MAX) == "xxxxx.");
        let mut fine = Maker::new();
        for n in [i64::MIN,-5,5,i64::MAX] { fine.whole(Type::Numeric,16,n); }
        let Some(f) = fine.done() else { panic!("refused"); };
        let mut keep = [true; 4];
        limited(&f,&mut keep,CmpOp::Lt,0,i64::MAX);
        assert!(keep == [true; 4]);
        limited(&f,&mut keep,CmpOp::Eq,0,i64::MAX);
        assert!(keep == [false; 4]);
    }
}
