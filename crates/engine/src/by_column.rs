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
mod input;
pub(crate) use input::{read, Cell, Input, Learned, Names};

/// A smaller table isn't worth the preparations.
const WORTH: usize = 512;

/// The columns of a table that something needs as arrays.
pub(crate) struct Arrays {
    /// In ascending order.
    slots: Vec<usize>,
    /// What rows have that are older than the column. None if no array holds it.
    defaults: Vec<(usize,Option<Column>)>,
    /// Where the table's columns begin in the rows that expressions read.
    start: usize,
}

/// These columns for some rows.
pub(crate) struct Loaded<'a> {
    pub rows: usize,
    slots: &'a [usize],
    columns: Vec<Option<Arc<Column>>>,
    start: usize,
    /// Columns that these rows have from elsewhere.
    others: Vec<(usize,Arc<Column>)>,
    /// What expressions over single columns gave so far.
    learned: &'a RefCell<Learned>,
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
        Arrays { slots: slots.into_iter().collect(),defaults,start: 0 }
    }

    /// The same for rows in which other columns come before the table's.
    /// Only those of `slots` that are the table's are read from it.
    pub fn after(start: usize, table: &Table, slots: &BTreeSet<usize>) -> Arrays {
        let own = slots.iter().filter_map(|n| n.checked_sub(start)).filter(|n| *n < table.columns.len()).collect();
        Arrays { start,..Arrays::new(table,own) }
    }

    pub fn load<'a>(&'a self, batch: &mut store::Batch, learned: &'a RefCell<Learned>) -> Result<Loaded<'a>,SqlError> {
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
        Ok(Loaded { rows,slots: &self.slots,columns,start: self.start,others: Vec::new(),learned })
    }
}

impl Loaded<'_> {
    pub fn get(&self, slot: usize) -> Option<&Arc<Column>> {
        if let Some((_,c)) = self.others.iter().find(|o| o.0 == slot) { return Some(c); }
        self.columns.get(self.slots.binary_search(&slot.checked_sub(self.start)?).ok()?)?.as_ref()
    }

    /// Adds a column that isn't the table's.
    pub fn with(&mut self, slot: usize, column: Column) { self.others.push((slot,Arc::new(column))); }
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
        None if matches!(b.kind,Kind::Scalar(_)) => correlated::given(engine,b),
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

/// A number with more places than a machine word holds: how many of them it
/// does hold, the units of the last one that lie below the number, and
/// whether they are the number because the other places are zeros.
fn below(value: &Value) -> Option<(u32,i64,bool)> {
    let Value::Number(n) = value else { return None; };
    let text = n.to_string();
    let (digits,negative) = match text.strip_prefix('-') { Some(d) => (d,true), None => (text.as_str(),false) };
    let (whole,part) = digits.split_once('.')?;
    let least = part.trim_end_matches('0').len();
    for scale in (0..part.len().min(17)).rev() {
        // Without zeros at the end more numbers are close to it.
        if scale > least { continue; }
        if let Ok(n) = format!("{}{}",whole,part.get(..scale)?).parse::<i64>() {
            let exact = part.get(scale..)?.bytes().all(|b| b == b'0');
            return Some((u32::try_from(scale).ok()?,if negative { n.checked_neg()?.checked_sub(i64::from(!exact))? } else { n },exact));
        }
    }
    None
}

/// One condition. The number after a scale counts units of the last place.
pub(crate) enum Test<'b> {
    Never,
    /// There is a value, or, if true, there is none.
    There(usize,bool),
    Number(usize,CmpOp,Type,u32,i64),
    /// The same with a number between these units and the next, for columns
    /// that have no more places than this scale. Others can have that number.
    Coarse(usize,CmpOp,u32,i64),
    /// One of the numbers, in order, or, if true, none of them.
    Among(usize,Type,u32,Vec<i64>,bool),
    Float(usize,CmpOp,f64),
    Word(usize,CmpOp,Type,Vec<u8>),
    /// One of the words, in order, or, if true, none of them.
    Words(usize,Type,Vec<Vec<u8>>,bool),
    /// Like the pattern, or, if true, not.
    Like(usize,regex::Search,bool),
    /// Something about a text, evaluated in a row of so many columns.
    Each(usize,&'b Bound,usize),
    Either(Vec<Test<'b>>,Vec<Test<'b>>),
    /// What the test says of a column is so of this.
    Made(Box<Input<'b>>,Box<Test<'b>>),
    /// A comparison of two things that are no constants.
    Pair(CmpOp,Box<Input<'b>>,Box<Input<'b>>),
}

pub(crate) fn reversed(op: CmpOp) -> CmpOp {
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
            Kind::Like { operand, pattern, escape, negated, case_insensitive } => Test::like(engine,operand,pattern,escape.as_deref(),*negated,*case_insensitive,outer,width),
            Kind::Or(x,y) => Test::all(engine,x,outer,width).zip(Test::all(engine,y,outer,width)).map(|(x,y)| Test::Either(x,y)),
            _ => None,
        };
        found.or_else(|| Test::each(b,outer,width)).or_else(|| Test::made(engine,b,outer,width))
    }

    fn made(engine: &Execution, b: &'b Bound, outer: &[Value], width: usize) -> Option<Test<'b>> {
        if let Kind::Cmp(op,x,y) = &b.kind {
            let against = |x: &'b Bound,op,y| match Test::compared(engine,0,x.ty,op,y,outer,width)? {
                Test::Never => Some(Test::Never),
                test => Some(Test::Made(Box::new(Input::of(engine,x,outer,width,8)?),Box::new(test))),
            };
            let found = against(x,*op,y).or_else(|| against(y,reversed(*op),x)).or_else(|| {
                if x.ty != y.ty && !(number(x.ty) && number(y.ty)) || matches!(x.ty,Type::Float8 | Type::Text | Type::Varchar | Type::Bpchar) { return None; }
                Some(Test::Pair(*op,Box::new(Input::of(engine,x,outer,width,8)?),Box::new(Input::of(engine,y,outer,width,8)?)))
            });
            if found.is_some() { return found; }
        }
        if b.ty != Type::Bool { return None; }
        Some(Test::Made(Box::new(Input::each(b,outer,width)?),Box::new(Test::Number(0,CmpOp::Eq,Type::Bool,0,1))))
    }

    /// Tests that together say what `b` does.
    pub fn all(engine: &Execution, b: &'b Bound, outer: &[Value], width: usize) -> Option<Vec<Test<'b>>> {
        access::terms(Some(b)).into_iter().map(|t| Test::of(engine,t,outer,width)).collect()
    }

    fn compared(engine: &Execution, n: usize, ty: Type, op: CmpOp, other: &Bound, outer: &[Value], width: usize) -> Option<Test<'b>> {
        Test::valued(n,ty,op,constant(engine,other,outer,width)?)
    }

    /// The comparison of column `n`, which has the type `ty`, with `value`.
    pub fn valued(n: usize, ty: Type, op: CmpOp, value: Value) -> Option<Test<'b>> {
        Some(match value {
            Value::Null => Test::Never,
            Value::Float8(x) if ty == Type::Float8 => Test::Float(n,op,x),
            Value::Text(s) if matches!(ty,Type::Text | Type::Varchar) => Test::Word(n,op,Type::Text,s.into_bytes()),
            Value::Bpchar(s) if ty == Type::Bpchar => Test::Word(n,op,ty,columns::trimmed(s.as_bytes()).to_vec()),
            v => {
                let Some((kind,scale,number_)) = whole(&v) else {
                    let (scale,n_,exact) = below(&v).filter(|_| number(ty))?;
                    if exact { return Some(Test::Number(n,op,Type::Numeric,scale,n_)); }
                    // The constant lies between this unit and the next.
                    return Some(Test::Coarse(n,op,scale,n_));
                };
                if kind != ty && !(number(kind) && number(ty)) { return None; }
                Test::Number(n,op,kind,scale,number_)
            }
        })
    }

    fn among(engine: &Execution, tests: &[Bound], not: bool, outer: &[Value], width: usize) -> Option<Test<'b>> {
        // What an array of `<> ALL` has besides its values, no list says.
        if not && in_list::array(tests).is_some() { return None; }
        let (mut at,mut found,mut words) = (None,Vec::new(),Vec::new());
        for t in in_list::tests(engine,tests)?.iter() {
            let Kind::Cmp(CmpOp::Eq,x,item) = &t.kind else { return None; };
            let n = slot(x,width)?;
            if at.map_or(false,|(m,ty)| m != n || ty != x.ty) { return None; }
            at = Some((n,x.ty));
            match constant(engine,item,outer,width)? {
                // NOT IN is never true beside a NULL.
                Value::Null if not => return Some(Test::Never),
                Value::Null => {}
                Value::Text(s) if matches!(x.ty,Type::Text | Type::Varchar) => words.push(s.into_bytes()),
                Value::Bpchar(s) if x.ty == Type::Bpchar => words.push(columns::trimmed(s.as_bytes()).to_vec()),
                v => {
                    let v = whole(&v)?;
                    if v.0 != x.ty && !(number(v.0) && number(x.ty)) { return None; }
                    found.push(v);
                }
            }
        }
        let Some((n,ty)) = at else { return if not { None } else { Some(Test::Never) }; };
        if matches!(ty,Type::Text | Type::Varchar | Type::Bpchar) {
            words.sort();
            return Some(Test::Words(n,if ty == Type::Bpchar { ty } else { Type::Text },words,not));
        }
        let scale = found.iter().map(|v| v.1).max().unwrap_or(0);
        let mut values = Vec::with_capacity(found.len());
        for v in found { values.push(v.2.checked_mul(columns::power(scale.saturating_sub(v.1))?)?); }
        values.sort();
        Some(Test::Among(n,ty,scale,values,not))
    }

    /// None if the pattern isn't the same for all rows, or has more than
    /// texts and `%`.
    fn like(engine: &Execution, operand: &Bound, pattern: &Bound, escape: Option<&Bound>, not: bool, insensitive: bool, outer: &[Value], width: usize) -> Option<Test<'b>> {
        let n = slot(operand,width).filter(|_| matches!(operand.ty,Type::Text | Type::Varchar))?;
        let Value::Text(pattern) = constant(engine,pattern,outer,width)? else { return None; };
        let escape = match escape {
            Some(e) => match constant(engine,e,outer,width)? { Value::Text(e) => Some(e), _ => return None },
            None => None,
        };
        Some(Test::Like(n,regex::Search::new(&pattern,escape.as_deref(),insensitive)?,not))
    }

    fn each(b: &'b Bound, outer: &[Value], width: usize) -> Option<Test<'b>> {
        let (n,all) = input::single(b,outer,width)?;
        textual(b,n).then_some(Test::Each(n,b,all))
    }

    pub fn slots(&self, out: &mut BTreeSet<usize>) {
        match self {
            Test::Never => {}
            Test::There(n,_) | Test::Number(n,..) | Test::Coarse(n,..) | Test::Among(n,..) | Test::Float(n,..) | Test::Word(n,..)
                | Test::Words(n,..) | Test::Like(n,..) | Test::Each(n,..) => { out.insert(*n); }
            Test::Either(x,y) => for t in x.iter().chain(y) { t.slots(out); },
            Test::Made(x,_) => x.slots(out),
            Test::Pair(_,x,y) => { x.slots(out); y.slots(out); }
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
            Test::Made(x,test) => return match x.values(engine,from,keep) { Some(c) => test.sift(engine,&c,keep), None => false },
            Test::Pair(op,x,y) => {
                let (Some(x),Some(y)) = (x.values(engine,from,keep),y.values(engine,from,keep)) else { return false; };
                return paired(&x,&y,keep,*op);
            }
            Test::There(n,_) | Test::Number(n,..) | Test::Coarse(n,..) | Test::Among(n,..) | Test::Float(n,..) | Test::Word(n,..)
                | Test::Words(n,..) | Test::Like(n,..) | Test::Each(n,..) => *n,
        };
        match from.get(n) { Some(column) => self.sift(engine,column,keep), None => false }
    }

    /// The same for the column that a test is about.
    pub fn sift(&self, engine: &Execution, column: &Column, keep: &mut [bool]) -> bool {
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
                if column.units().is_none() || column.ty != *ty && !(number(column.ty) && number(*ty)) { return false; }
                limited(column,keep,*op,*scale,*n);
            }
            Test::Coarse(_,op,scale,n) => {
                if column.units().is_none() || !number(column.ty) || column.scale > *scale { return false; }
                beyond(column,keep,*op,*scale,*n);
            }
            Test::Among(_,ty,scale,values,not) => {
                if column.units().is_none() || column.ty != *ty && !(number(column.ty) && number(*ty)) { return false; }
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
                if less == more {
                    for n in 0..words.len() { passes.push((words.word(n) == word.as_slice()) == equal); }
                    column.keep_words(keep,&passes);
                    return true;
                }
                for n in 0..words.len() {
                    passes.push(match words.word(n).cmp(word.as_slice()) {
                        std::cmp::Ordering::Less => less,
                        std::cmp::Ordering::Equal => equal,
                        std::cmp::Ordering::Greater => more,
                    });
                }
                column.keep_words(keep,&passes);
            }
            Test::Words(_,ty,list,not) => {
                let Data::Words(words) = &column.data else { return false; };
                if column.ty != *ty { return false; }
                let mut passes = Vec::with_capacity(words.len());
                for n in 0..words.len() {
                    let word = words.word(n);
                    passes.push(list.binary_search_by(|w| w.as_slice().cmp(word)).is_ok() != *not);
                }
                column.keep_words(keep,&passes);
            }
            Test::Like(_,search,not) => {
                let Data::Words(words) = &column.data else { return false; };
                if column.ty != Type::Text { return false; }
                let (bytes,ends) = words.all();
                column.keep_words(keep,&search.all(bytes,ends,*not));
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

/// Keeps the rows for which the numbers of two columns compare like that.
/// False if they aren't of one type, or too long with the places of both.
fn paired(a: &Column, b: &Column, keep: &mut [bool], op: CmpOp) -> bool {
    a.keep_there(keep,false);
    b.keep_there(keep,false);
    if a.ty == Type::Unknown || b.ty == Type::Unknown { return true; }
    let (Some(x),Some(y)) = (a.units(),b.units()) else { return false; };
    let scale = a.scale.max(b.scale);
    let (Some(p),Some(q)) = (columns::power(scale.saturating_sub(a.scale)),columns::power(scale.saturating_sub(b.scale))) else { return false; };
    if a.ty != b.ty && !(number(a.ty) && number(b.ty)) { return false; }
    let (less,equal,more) = sides(op);
    for (k,(x,y)) in keep.iter_mut().zip(x.iter().zip(y)) {
        // No product of two machine words is longer than two of them.
        let (x,y) = (i128::from(*x).wrapping_mul(i128::from(p)),i128::from(*y).wrapping_mul(i128::from(q)));
        *k &= if x < y { less } else if x > y { more } else { equal };
    }
    true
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

/// The same for a number between `n` units and the next one, where the column
/// has no more places than `scale`.
fn beyond(column: &Column, keep: &mut [bool], op: CmpOp, scale: u32, n: i64) {
    match op {
        CmpOp::Eq => { for k in keep { *k = false; } }
        CmpOp::NotEq => column.keep_there(keep,false),
        CmpOp::Lt | CmpOp::LtEq => limited(column,keep,CmpOp::LtEq,scale,n),
        CmpOp::Gt | CmpOp::GtEq => limited(column,keep,CmpOp::Gt,scale,n),
    }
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
        let learned = RefCell::default();
        let found = self.arrays.load(batch,&learned)?;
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
    fn numbers_next_to_long_ones() {
        let of = |s: &str| types::parse_text(Type::Numeric,s).ok().and_then(|v| below(&v));
        assert!(of("5000.12345678901234567") == Some((15,5_000_123_456_789_012_345,false)));
        assert!(of("-5000.12345678901234567") == Some((15,-5_000_123_456_789_012_346,false)));
        assert!(of("5000.02500000000000000") == Some((3,5_000_025,true)));
        assert!(of("-12.00000000000000000000") == Some((0,-12,true)));
        assert!(of("0.00000000000000000001") == Some((16,0,false)));
        assert!(of("99999999999999999999.5").is_none());
    }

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
        // Something between -0.5 and -0.4, which no number of the column is.
        for (op,rows) in [(CmpOp::Lt,"xx...."),(CmpOp::LtEq,"xx...."),(CmpOp::Gt,"..xxx."),(CmpOp::GtEq,"..xxx."),(CmpOp::Eq,"......"),(CmpOp::NotEq,"xxxxx.")] {
            let mut keep = [true; 6];
            beyond(&c,&mut keep,op,1,-5);
            assert!(keep.iter().map(|k| if *k { 'x' } else { '.' }).collect::<String>() == rows);
        }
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
