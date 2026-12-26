//! What a query computes from the columns of one table, as arrays.
//!
//! Sums, differences and products of numbers are computed as such. `CASE`
//! picks from the arrays of its branches. Anything else that depends on a
//! single column, `date_trunc('month', day)`, say, is found out once for each
//! different value of the column, and remembered for the next rows.
//!
//! No input for some rows means that no array holds its values, or that one
//! of them is an error. Which it is, only the rows themselves can tell.
use super::*;
use crate::hashing::Seed;
use columns::Math;
use std::cell::RefCell;
use std::collections::HashMap;

/// So many answers are remembered for one expression.
const MANY: usize = 4096;
/// Longer texts are not remembered.
const LONG: usize = 128;
/// All texts that an expression gives for a batch may take so many bytes.
const HUGE: usize = 1 << 22;
/// The most branches of a `CASE`.
const WHENS: usize = 32;

/// One value as an array takes it.
#[derive(Clone)]
pub(crate) enum Cell {
    Null,
    Whole(Type,u32,i64),
    Float(f64),
    Word(Vec<u8>),
}

impl Cell {
    fn of(value: &Value) -> Option<Cell> {
        Some(match value {
            Value::Null => Cell::Null,
            Value::Float8(x) => Cell::Float(*x),
            Value::Text(s) => Cell::Word(s.as_bytes().to_vec()),
            Value::Bpchar(_) => return None,
            v => { let (ty,scale,n) = super::whole(v)?; Cell::Whole(ty,scale,n) }
        })
    }

    fn put(&self, maker: &mut Maker) {
        match self {
            Cell::Null => maker.gap(false),
            Cell::Whole(ty,scale,n) => maker.whole(*ty,*scale,*n),
            Cell::Float(x) => maker.float(*x),
            Cell::Word(w) => maker.word(Type::Text,w),
        }
    }

    fn size(&self) -> usize { if let Cell::Word(w) = self { w.len() } else { 0 } }
}

/// The answers that one thread has found so far.
#[derive(Default)]
pub(crate) struct Learned(Vec<Known>);

struct Known {
    /// Where the expression is, which tells it from the others.
    of: usize,
    numbers: HashMap<i64,Cell,Seed>,
    words: HashMap<Vec<u8>,Cell,Seed>,
    null: Option<Cell>,
    /// A row that has nothing but the column.
    row: Row,
}

impl Learned {
    fn known(&mut self, b: &Bound, width: usize) -> Option<&mut Known> {
        let of = std::ptr::from_ref(b).addr();
        let at = match self.0.iter().position(|k| k.of == of) {
            Some(at) => at,
            None => {
                self.0.push(Known { of,numbers: HashMap::default(),words: HashMap::default(),null: None,row: vec![Value::Null; width] });
                self.0.len().saturating_sub(1)
            }
        };
        self.0.get_mut(at)
    }
}

impl Known {
    fn asked(&mut self, engine: &Execution, b: &Bound, slot: usize, value: Value) -> Option<Cell> {
        if let Some(place) = self.row.get_mut(slot) { *place = value; }
        // An error belongs to a row that gets this far.
        Cell::of(&eval(engine,b,&self.row,&[]).ok()?)
    }
}

/// A condition and what holds where it is the first that is true.
pub(crate) struct Branch<'b> { tests: Vec<Test<'b>>, value: Input<'b> }

pub(crate) enum Input<'b> {
    Slot(usize),
    /// A number that is the same for all rows.
    Same(Type,u32,i64),
    /// Anything else that is.
    Always(Cell),
    Math(Math,Type,Box<Input<'b>>,Box<Input<'b>>),
    /// An expression over one column, evaluated in a row of so many.
    Each(usize,&'b Bound,usize),
    /// The value of the first branch whose tests all pass, or NULL.
    Choice(Type,Vec<Branch<'b>>),
    /// The first of these that isn't NULL.
    First(Type,Vec<Input<'b>>),
    /// The value where the tests at the end pass and none of those before
    /// them do. NULL elsewhere.
    Only(Vec<Vec<Test<'b>>>,Box<Input<'b>>),
}

impl<'b> Input<'b> {
    /// None if arrays don't help with it.
    pub fn of(engine: &Execution, b: &'b Bound, outer: &[Value], width: usize, depth: usize) -> Option<Input<'b>> {
        if let Some(n) = slot(b,width) { return Some(Input::Slot(n)); }
        if depth == 0 || !fits(b.ty) { return None; }
        if let Some(v) = constant(engine,b,outer,width) {
            return Some(match Cell::of(&v)? { Cell::Whole(ty,scale,n) => Input::Same(ty,scale,n), cell => Input::Always(cell) });
        }
        Input::made(engine,b,outer,width,depth.saturating_sub(1)).or_else(|| Input::each(b,outer,width))
    }

    fn made(engine: &Execution, b: &'b Bound, outer: &[Value], width: usize, depth: usize) -> Option<Input<'b>> {
        let two = |op,x: &'b Bound,y: &'b Bound| {
            let x = Input::of(engine,x,outer,width,depth)?;
            let y = Input::of(engine,y,outer,width,depth)?;
            Some(Input::Math(op,b.ty,Box::new(x),Box::new(y)))
        };
        match &b.kind {
            Kind::Cast { operand, truncate: None } if widens(operand.ty,b.ty) => Input::of(engine,operand,outer,width,depth),
            Kind::Arith(op,x,y) if number(b.ty) && number(x.ty) && number(y.ty) => two(match op {
                types::ArithmeticOp::Add => Math::Add,
                types::ArithmeticOp::Sub => Math::Sub,
                types::ArithmeticOp::Mul => Math::Mul,
                _ => return None,
            },x,y),
            Kind::Call(name,args) => match (name.as_str(),args.as_slice()) {
                ("+",[x,y]) if matches!((x.ty,y.ty),(Type::Date,Type::Int4) | (Type::Int4,Type::Date)) => two(Math::Add,x,y),
                ("-",[x,y]) if x.ty == Type::Date && matches!((y.ty,b.ty),(Type::Int4,Type::Date) | (Type::Date,Type::Int4)) => two(Math::Sub,x,y),
                _ => None,
            },
            Kind::Case { .. } => Some(Input::Choice(b.ty,Input::branches(engine,b,outer,width,depth)?)),
            Kind::Coalesce(args) => {
                let mut list = Vec::with_capacity(args.len());
                for a in args { list.push(Input::of(engine,a,outer,width,depth)?); }
                Some(Input::First(b.ty,list))
            }
            _ => None,
        }
    }

    fn branches(engine: &Execution, b: &'b Bound, outer: &[Value], width: usize, depth: usize) -> Option<Vec<Branch<'b>>> {
        let Kind::Case { whens, else_result } = &b.kind else { return None; };
        if whens.len() > WHENS { return None; }
        let mut list = Vec::with_capacity(whens.len().saturating_add(1));
        for (when,then) in whens {
            list.push(Branch { tests: Test::all(engine,when,outer,width)?,value: Input::of(engine,then,outer,width,depth)? });
        }
        if let Some(other) = else_result { list.push(Branch { tests: Vec::new(),value: Input::of(engine,other,outer,width,depth)? }); }
        Some(list)
    }

    /// The branches of a `CASE` as inputs of their own, each without a value
    /// where another branch has one. Together they have all values.
    pub fn apart(engine: &Execution, b: &'b Bound, outer: &[Value], width: usize, depth: usize) -> Option<Vec<Input<'b>>> {
        let mut b = b;
        while let Kind::Cast { operand, truncate: None } = &b.kind { if widens(operand.ty,b.ty) { b = operand; } else { return None; } }
        let count = Input::branches(engine,b,outer,width,depth)?.len();
        let mut out = Vec::with_capacity(count);
        for n in 0..count {
            let mut value = None;
            let mut tests = Vec::new();
            for branch in Input::branches(engine,b,outer,width,depth)?.into_iter().take(n.saturating_add(1)) {
                tests.push(branch.tests);
                value = Some(branch.value);
            }
            let value = value?;
            if !matches!(value,Input::Always(Cell::Null)) { out.push(Input::Only(tests,Box::new(value))); }
        }
        Some(out)
    }

    /// The input where a condition holds.
    pub fn filtered(self, engine: &Execution, filter: &'b Bound, outer: &[Value], width: usize) -> Option<Input<'b>> {
        Some(Input::Only(vec![Test::all(engine,filter,outer,width)?],Box::new(self)))
    }

    /// Something that depends on nothing but one column.
    pub fn each(b: &'b Bound, outer: &[Value], width: usize) -> Option<Input<'b>> {
        if !fits(b.ty) || b.ty == Type::Bpchar { return None; }
        let (n,all) = single(b,outer,width)?;
        told(b,n).then_some(Input::Each(n,b,all))
    }

    pub fn slots(&self, out: &mut BTreeSet<usize>) {
        match self {
            Input::Slot(n) | Input::Each(n,..) => { out.insert(*n); }
            Input::Same(..) | Input::Always(_) => {}
            Input::Math(_,_,x,y) => { x.slots(out); y.slots(out); }
            Input::Choice(_,list) => for b in list {
                for t in &b.tests { t.slots(out); }
                b.value.slots(out);
            },
            Input::First(_,list) => for x in list { x.slots(out); },
            Input::Only(tests,x) => {
                for t in tests.iter().flatten() { t.slots(out); }
                x.slots(out);
            }
        }
    }

    /// The values in the rows of `keep`. What the other rows have means nothing.
    pub fn values(&self, engine: &Execution, from: &Loaded, keep: &[bool]) -> Option<Arc<Column>> {
        Some(match self {
            Input::Slot(n) => from.get(*n)?.clone(),
            Input::Same(ty,scale,n) => Arc::new(Column::repeated(*ty,*scale,*n,from.rows)),
            Input::Always(cell) => {
                let mut maker = Maker::new();
                for _ in 0..from.rows { cell.put(&mut maker); }
                Arc::new(maker.done()?)
            }
            Input::Math(op,ty,x,y) => {
                let (least,most) = match ty {
                    Type::Int2 => (i64::from(i16::MIN),i64::from(i16::MAX)),
                    Type::Int4 => (i64::from(i32::MIN),i64::from(i32::MAX)),
                    Type::Date => datetime::DATES,
                    _ => (i64::MIN,i64::MAX),
                };
                let (x,y) = (x.values(engine,from,keep)?,y.values(engine,from,keep)?);
                if [&x,&y].into_iter().any(|c| c.ty == Type::Date && !finite(c,keep)) { return None; }
                let mut made = Column::math(*op,&x,&y,least,most)?;
                if made.ty != Type::Unknown { made.ty = *ty; }
                Arc::new(made)
            }
            Input::Each(n,b,width) => Arc::new(each(engine,from,keep,*n,b,*width)?),
            Input::Choice(ty,list) => {
                let mut left = keep.to_vec();
                let mut parts = Vec::with_capacity(list.len());
                for b in list {
                    let mut own = left.clone();
                    if !every(&b.tests,engine,from,&mut own) { return None; }
                    for (l,o) in left.iter_mut().zip(&own) { *l &= !*o; }
                    if own.iter().any(|k| *k) { parts.push((b.value.values(engine,from,&own)?,own)); }
                }
                Arc::new(joined(*ty,parts,from.rows)?)
            }
            Input::First(ty,list) => {
                let mut left = keep.to_vec();
                let mut parts = Vec::with_capacity(list.len());
                for x in list {
                    if !left.iter().any(|k| *k) { break; }
                    let made = x.values(engine,from,&left)?;
                    let mut own = left.clone();
                    if made.ty == Type::Unknown { for k in &mut own { *k = false; } } else { made.keep_there(&mut own,false); }
                    if parts.is_empty() && own == left { return Some(made); }
                    for (l,o) in left.iter_mut().zip(&own) { *l &= !*o; }
                    parts.push((made,own));
                }
                Arc::new(joined(*ty,parts,from.rows)?)
            }
            Input::Only(tests,x) => {
                let mut left = keep.to_vec();
                let (last,before) = tests.split_last()?;
                for t in before {
                    let mut own = left.clone();
                    if !every(t,engine,from,&mut own) { return None; }
                    for (l,o) in left.iter_mut().zip(&own) { *l &= !*o; }
                }
                if !every(last,engine,from,&mut left) { return None; }
                if !left.iter().any(|k| *k) { return Some(Arc::new(Column::nothing(from.rows))); }
                Arc::new(x.values(engine,from,&left)?.only(&left))
            }
        })
    }
}

/// The parts as one column of the type `ty`.
fn joined(ty: Type, parts: Vec<(Arc<Column>,Vec<bool>)>, rows: usize) -> Option<Column> {
    let mut list = Vec::with_capacity(parts.len());
    for (c,own) in parts {
        // One can see an integer through its cast to a longer type.
        let c = if number(ty) && number(c.ty) && c.ty != ty { let mut c = Column::clone(&c); c.ty = ty; Arc::new(c) } else { c };
        list.push((c,own));
    }
    Column::chosen(&list,rows)
}

/// Whether no day in the rows of `keep` is infinite.
fn finite(c: &Column, keep: &[bool]) -> bool {
    c.extremes(keep).map_or(true,|(low,high)| low > i64::from(i32::MIN) && high < i64::from(i32::MAX))
}

/// The only column that `b` reads, and the width of the row to evaluate it in.
pub(super) fn single(b: &Bound, outer: &[Value], width: usize) -> Option<(usize,usize)> {
    let all = width.saturating_add(outer.len());
    let mut reads = vec![false; all];
    if !query::mark_columns(b,&mut reads) || b.can_call() || !join::repeatable(b) { return None; }
    let mut read = reads.iter().enumerate().filter(|r| *r.1).map(|r| r.0);
    let n = read.next().filter(|n| *n < width)?;
    read.next().is_none().then_some((n,all))
}

/// Whether an array says all about the values of column `n` wherever `b` reads it.
fn told(b: &Bound, n: usize) -> bool {
    if b.kind.column_slot() == Some(n) { return matches!(b.kind,Kind::Column(_)) && fits(b.ty) && !matches!(b.ty,Type::Bpchar | Type::Float8); }
    b.children().into_iter().all(|c| told(c,n))
}

fn each(engine: &Execution, from: &Loaded, keep: &[bool], n: usize, b: &Bound, width: usize) -> Option<Column> {
    let column = from.get(n)?;
    let mut learned = from.learned.try_borrow_mut().ok()?;
    let known = learned.known(b,width)?;
    if known.null.is_none() && (column.has_gaps() || column.ty == Type::Unknown) { known.null = Some(known.asked(engine,b,n,Value::Null)?); }
    let null = known.null.clone().unwrap_or(Cell::Null);
    let mut maker = Maker::new();
    let mut bytes = 0usize;
    // The answer for each word, once it's needed.
    let mut answers: Vec<Option<Cell>> = Vec::new();
    if let Data::Words(words) = &column.data {
        if column.ty != Type::Text { return None; }
        answers.resize(words.len(),None);
    }
    let mut last: Option<(i64,Cell)> = None;
    for (row,k) in keep.iter().enumerate() {
        if !*k { maker.gap(false); continue; }
        if column.ty == Type::Unknown || !column.there(row) {
            bytes = bytes.saturating_add(null.size());
            null.put(&mut maker);
            continue;
        }
        match &column.data {
            Data::Words(words) => {
                let place = *words.places().get(row)? as usize;
                let answer = answers.get_mut(place)?;
                if answer.is_none() {
                    let word = words.word(place);
                    *answer = Some(match known.words.get(word) {
                        Some(cell) => cell.clone(),
                        None => {
                            let cell = known.asked(engine,b,n,Value::Text(std::str::from_utf8(word).ok()?.to_string()))?;
                            if known.words.len() < MANY && word.len() <= LONG && cell.size() <= LONG { known.words.insert(word.to_vec(),cell.clone()); }
                            cell
                        }
                    });
                }
                let cell = answer.as_ref()?;
                bytes = bytes.saturating_add(cell.size());
                cell.put(&mut maker);
            }
            Data::Whole(v) => {
                let x = *v.get(row)?;
                if last.as_ref().map_or(true,|l| l.0 != x) {
                    let found = known.numbers.get(&x).cloned();
                    last = Some((x,match found {
                        Some(cell) => cell,
                        None => {
                            let cell = known.asked(engine,b,n,columns::value(column.ty,column.scale,x)?)?;
                            if known.numbers.len() < MANY && cell.size() <= LONG { known.numbers.insert(x,cell.clone()); }
                            cell
                        }
                    }));
                }
                let cell = &last.as_ref()?.1;
                bytes = bytes.saturating_add(cell.size());
                cell.put(&mut maker);
            }
            Data::Float(_) => return None,
        }
        if bytes > HUGE { return None; }
    }
    maker.done()
}
