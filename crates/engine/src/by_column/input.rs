//! What a query computes from the columns of one table, as arrays.
//!
//! Sums, differences and products of numbers are computed as such. `CASE`
//! picks from the arrays of its branches. Anything else that depends on a
//! single column, `date_trunc('month', day)`, say, is found out once for each
//! different value of the column, and remembered for the next rows. The same
//! goes for what depends on several columns and their different values together.
//!
//! No input for some rows means that no array holds its values, or that one
//! of them is an error. Which it is, only the rows themselves can tell.
use super::*;
use crate::hashing::Seed;
use columns::{Math, Slots, Words};
use std::cell::RefCell;
use std::collections::HashMap;

/// So many answers are remembered for one expression.
const MANY: usize = 4096;
/// Longer texts are not remembered.
const LONG: usize = 128;
/// All texts that an expression gives for a batch may take so many bytes.
const HUGE: usize = 1 << 22;
/// More columns than that seldom have the same values in many rows.
const COLUMNS: usize = 4;
/// The most branches of a `CASE`.
const WHENS: usize = 32;
/// For so many tests and lists of texts together the answers are remembered.
const LISTS: usize = 64;

/// One value as an array takes it.
#[derive(Clone)]
pub(crate) enum Cell {
    Null,
    Whole(Type,u32,i64),
    Float(f64),
    Word(Vec<u8>),
}

impl Cell {
    pub fn of(value: &Value) -> Option<Cell> {
        Some(match value {
            Value::Null => Cell::Null,
            Value::Float8(x) => Cell::Float(*x),
            Value::Text(s) => Cell::Word(s.as_bytes().to_vec()),
            Value::Bpchar(_) => return None,
            v => { let (ty,scale,n) = super::whole(v)?; Cell::Whole(ty,scale,n) }
        })
    }

    pub fn put(&self, maker: &mut Maker) {
        match self {
            Cell::Null => maker.gap(false),
            Cell::Whole(ty,scale,n) => maker.whole(*ty,*scale,*n),
            Cell::Float(x) => maker.float(*x),
            Cell::Word(w) => maker.word(Type::Text,w),
        }
    }

    pub fn size(&self) -> usize { if let Cell::Word(w) = self { w.len() } else { 0 } }
}

/// The answers that one thread has found so far.
#[derive(Default)]
pub(crate) struct Learned(Vec<Known>,Vec<Passed>);

/// Whether a lesser, an equal and a greater text than this one pass.
type Than = ((bool,bool,bool),Vec<u8>);

/// What a test said of the texts in a list that many rows share.
pub(crate) struct Passed {
    /// Where the test is, and which list it is, with its longer forms.
    of: usize,
    line: columns::Line,
    /// The comparison with a text that it was then. The bound of the first
    /// rows changes, and a new one can be at the same address.
    than: Option<Than>,
    pub all: Vec<bool>,
    /// The places of those that pass, or of the others if they are fewer, and
    /// whether they are those. For the first `counted` of `all`.
    pub few: Vec<u32>,
    pub others: bool,
    pub counted: usize,
    /// The same for a test that is asked only about texts that rows have.
    pub each: Vec<Option<bool>>,
    /// Whether a NULL doesn't pass for certain.
    pub null: Option<bool>,
}

struct Known {
    /// Where the expression is, which tells it from the others.
    of: usize,
    numbers: HashMap<i64,Cell,Seed>,
    words: HashMap<Vec<u8>,Cell,Seed>,
    null: Option<Cell>,
    /// The latest numbers whose answer is a number, too, and these answers.
    quick: Quick,
    /// A row that has nothing but the column.
    row: Row,
    /// The scale that the numbers of each column have. `1.5` and `1.50`
    /// aren't the same text.
    scales: Vec<u32>,
    /// What several columns have, as numbers, and the answers.
    joint: Joint,
}

/// Numbers with their answers, each at the place that its last bits say.
#[derive(Default)]
struct Quick {
    /// Empty before the first one.
    list: Vec<(i64,i64)>,
    /// What all answers are.
    kind: Option<(Type,u32)>,
    /// Whether one was something else, and nothing goes this way any more.
    off: bool,
}

/// How many numbers it has: enough for the days of two years. A power of two.
const QUICK: usize = 1024;

/// A place without a number has this one, which never gets there.
const NEVER: i64 = i64::MIN;

/// Values of several columns together, each once.
#[derive(Default)]
struct Joint {
    seed: columns::Seed,
    slots: Slots,
    /// Of each: which of its values are NULL, as bits, and their numbers.
    keys: Vec<u64>,
    cells: Vec<Cell>,
    names: Vec<Names>,
}

impl Joint {
    fn held(&self, hash: u64, key: &[u64]) -> Option<usize> {
        let mut from = hash as usize;
        while let Some(n) = self.slots.next(hash,&mut from) {
            let start = n.checked_mul(key.len())?;
            if self.keys.get(start..start.checked_add(key.len())?) == Some(key) { return Some(n); }
        }
        None
    }
}

/// Different texts, each with a number.
#[derive(Default)]
pub(crate) struct Names { slots: Slots, words: Words }

impl Names {
    pub fn place(&mut self, seed: &columns::Seed, word: &[u8]) -> usize {
        let hash = seed.bytes(word);
        let mut from = hash as usize;
        while let Some(n) = self.slots.next(hash,&mut from) { if self.words.word(n) == word { return n; } }
        self.slots.add(hash);
        self.words.push(word)
    }

    pub fn count(&self) -> usize { self.words.len() }
    pub fn word(&self, n: usize) -> &[u8] { self.words.word(n) }

    /// How many bytes the texts have.
    pub fn size(&self) -> usize { self.words.size() }
}

impl Learned {
    /// For the test at this address, which must stay there unless it is a
    /// comparison with a text, `than`.
    pub fn passed(&mut self, of: usize, line: &columns::Line, than: Option<((bool,bool,bool),&[u8])>) -> Option<&mut Passed> {
        let at = self.1.iter().position(|p| p.of == of && Arc::ptr_eq(&p.line,line));
        // A table whose lists are all of their own needs no more than the last ones.
        if at.is_none() && self.1.len() >= LISTS { self.1.clear(); }
        let at = at.unwrap_or(self.1.len());
        if at >= self.1.len() { self.1.push(Passed { of,line: line.clone(),than: None,all: Vec::new(),few: Vec::new(),others: false,counted: 0,each: Vec::new(),null: None }); }
        let found = self.1.get_mut(at)?;
        if found.than.as_ref().map(|t| (t.0,t.1.as_slice())) != than {
            *found = Passed { of,line: line.clone(),than: than.map(|t| (t.0,t.1.to_vec())),all: Vec::new(),few: Vec::new(),others: false,counted: 0,each: Vec::new(),null: None };
        }
        Some(found)
    }

    fn known(&mut self, b: &Bound, width: usize) -> Option<&mut Known> {
        let of = std::ptr::from_ref(b).addr();
        let at = match self.0.iter().position(|k| k.of == of) {
            Some(at) => at,
            None => {
                self.0.push(Known { of,numbers: HashMap::default(),words: HashMap::default(),null: None,quick: Quick::default(),row: vec![Value::Null; width],
                    scales: Vec::new(),joint: Joint::default() });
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

    /// The answer for a number of the column in `slot`.
    fn told(&mut self, engine: &Execution, b: &Bound, slot: usize, column: &Column, x: i64) -> Option<Cell> {
        if let Some(cell) = self.numbers.get(&x) { return Some(cell.clone()); }
        let cell = self.asked(engine,b,slot,columns::value(column.ty,column.scale,x)?)?;
        if self.numbers.len() < MANY && cell.size() <= LONG { self.numbers.insert(x,cell.clone()); }
        Some(cell)
    }

    /// The answers for the numbers `v` of the column in `slot`, none of which
    /// is missing. None if one of them isn't a number like the others.
    fn quickly(&mut self, engine: &Execution, b: &Bound, slot: usize, column: &Column, v: &[i64], keep: &[bool]) -> Option<Column> {
        if self.quick.list.is_empty() { self.quick.list.resize(QUICK,(NEVER,0)); }
        let mut out = Vec::with_capacity(v.len());
        for (x,k) in v.iter().zip(keep) {
            if !*k { out.push(0); continue; }
            let at = *x as usize & (QUICK - 1);
            if let Some((y,answer)) = self.quick.list.get(at) { if y == x && *x != NEVER { out.push(*answer); continue; } }
            let Cell::Whole(ty,scale,n) = self.told(engine,b,slot,column,*x)? else { self.quick.off = true; return None; };
            if self.quick.kind.map_or(false,|k| k != (ty,scale)) { self.quick.off = true; return None; }
            self.quick.kind = Some((ty,scale));
            if let Some(place) = self.quick.list.get_mut(at) { *place = (*x,n); }
            out.push(n);
        }
        let (ty,scale) = self.quick.kind?;
        Some(Column::of_whole(ty,scale,out))
    }

    /// Forgets the answers if the columns' numbers have other scales now.
    fn scaled(&mut self, columns: &[&Column]) {
        let same = self.scales.len() == columns.len() && self.scales.iter().zip(columns).all(|(s,c)| c.ty == Type::Unknown || *s == c.scale);
        if same { return; }
        self.scales = columns.iter().map(|c| c.scale).collect();
        self.numbers.clear();
        self.quick = Quick::default();
        self.joint = Joint::default();
        self.joint.names.resize_with(columns.len(),Names::default);
    }
}

/// A condition and what holds where it is the first that is true.
pub(crate) struct Branch<'b> { pub tests: Vec<Test<'b>>, pub value: Input<'b> }

pub(crate) enum Input<'b> {
    Slot(usize),
    /// A number that is the same for all rows.
    Same(Type,u32,i64),
    /// Anything else that is.
    Always(Cell),
    Math(Math,Type,Box<Input<'b>>,Box<Input<'b>>),
    /// An expression over one column, evaluated in a row of so many.
    Each(usize,&'b Bound,usize),
    /// The same over a few columns.
    Several(Vec<usize>,&'b Bound,usize),
    /// A number as a floating-point one.
    Real(Box<Input<'b>>),
    /// How many characters a text has, or, if true, how many bytes.
    Length(bool,Box<Input<'b>>),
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
        Input::made(engine,b,outer,width,depth.saturating_sub(1)).or_else(|| Input::each(b,outer,width)).or_else(|| Input::several(b,outer,width))
    }

    fn made(engine: &Execution, b: &'b Bound, outer: &[Value], width: usize, depth: usize) -> Option<Input<'b>> {
        let two = |op,x: &'b Bound,y: &'b Bound| {
            let x = Input::of(engine,x,outer,width,depth)?;
            let y = Input::of(engine,y,outer,width,depth)?;
            Some(Input::Math(op,b.ty,Box::new(x),Box::new(y)))
        };
        let length = |bytes,x: &'b Bound| {
            if !matches!(x.ty,Type::Text | Type::Varchar) { return None; }
            // It may be known without the texts.
            if let Some(n) = slot(x,width) { return Some(Input::Slot(n.saturating_add(if bytes { store::BYTES } else { store::LETTERS }))); }
            Some(Input::Length(bytes,Box::new(Input::of(engine,x,outer,width,depth)?)))
        };
        match &b.kind {
            Kind::Cast { operand, .. } if b.ty == Type::Float8 && number(operand.ty) =>
                Some(Input::Real(Box::new(Input::of(engine,operand,outer,width,depth)?))),
            Kind::Func(bind::Func::Length,args) => length(false,args.first()?),
            Kind::Cast { operand, truncate: None, .. } if widens(operand.ty,b.ty) => Input::of(engine,operand,outer,width,depth),
            Kind::Arith(op,x,y) if number(b.ty) && number(x.ty) && number(y.ty) => two(match op {
                types::ArithmeticOp::Add => Math::Add,
                types::ArithmeticOp::Sub => Math::Sub,
                types::ArithmeticOp::Mul => Math::Mul,
                _ => return None,
            },x,y),
            Kind::Call(name,args) => match (name.as_str(),args.as_slice()) {
                ("+",[x,y]) if matches!((x.ty,y.ty),(Type::Date,Type::Int4) | (Type::Int4,Type::Date)) => two(Math::Add,x,y),
                ("-",[x,y]) if x.ty == Type::Date && matches!((y.ty,b.ty),(Type::Int4,Type::Date) | (Type::Date,Type::Int4)) => two(Math::Sub,x,y),
                ("char_length" | "character_length",[x]) => length(false,x),
                ("octet_length",[x]) => length(true,x),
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
        while let Kind::Cast { operand, truncate: None, .. } = &b.kind { if widens(operand.ty,b.ty) { b = operand; } else { return None; } }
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

    /// The same for a few columns. Many rows have to have the same values in
    /// all of them for it to help, which shows later.
    fn several(b: &'b Bound, outer: &[Value], width: usize) -> Option<Input<'b>> {
        if !fits(b.ty) || b.ty == Type::Bpchar { return None; }
        let (list,all) = read(b,outer,width)?;
        (list.len() <= COLUMNS && list.iter().all(|n| told(b,*n))).then_some(Input::Several(list,b,all))
    }

    pub fn slots(&self, out: &mut BTreeSet<usize>) {
        match self {
            Input::Several(list,..) => out.extend(list.iter().copied()),
            Input::Real(x) | Input::Length(_,x) => x.slots(out),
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
            Input::Slot(n) => from.get(*n)?,
            Input::Same(ty,scale,n) => Arc::new(Column::repeated(*ty,*scale,*n,from.rows)),
            Input::Always(cell) => {
                let mut maker = Maker::new();
                for _ in 0..from.rows { cell.put(&mut maker); }
                Arc::new(maker.done()?)
            }
            Input::Math(op,ty,x,y) => {
                let (least,most) = limits(*ty);
                let (x,y) = (x.values(engine,from,keep)?,y.values(engine,from,keep)?);
                if [&x,&y].into_iter().any(|c| c.ty == Type::Date && !finite(c,keep)) { return None; }
                let mut made = Column::math(*op,&x,&y,least,most)?;
                if made.ty != Type::Unknown { made.ty = *ty; }
                Arc::new(made)
            }
            Input::Each(n,b,width) => Arc::new(each(engine,from,keep,*n,b,*width)?),
            Input::Several(list,b,width) => Arc::new(several(engine,from,keep,list,b,*width)?),
            Input::Real(x) => Arc::new(x.values(engine,from,keep)?.real()?),
            Input::Length(bytes,x) => Arc::new(x.values(engine,from,keep)?.lengths(*bytes)?),
            Input::Choice(ty,list) => {
                let mut left = keep.to_vec();
                let mut parts = Vec::with_capacity(list.len());
                for b in list {
                    let mut own = left.clone();
                    if !sifted(&b.tests,engine,from,&mut own) { return None; }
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
                    if !sifted(t,engine,from,&mut own) { return None; }
                    for (l,o) in left.iter_mut().zip(&own) { *l &= !*o; }
                }
                if !sifted(last,engine,from,&mut left) { return None; }
                if !left.iter().any(|k| *k) { return Some(Arc::new(Column::nothing(from.rows))); }
                Arc::new(x.values(engine,from,&left)?.only(&left))
            }
        })
    }
}

/// The least and the greatest number that the type has.
pub(crate) fn limits(ty: Type) -> (i64,i64) {
    match ty {
        Type::Int2 => (i64::from(i16::MIN),i64::from(i16::MAX)),
        Type::Int4 => (i64::from(i32::MIN),i64::from(i32::MAX)),
        Type::Date => datetime::DATES,
        _ => (i64::MIN,i64::MAX),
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
    let (list,all) = read(b,outer,width)?;
    if let [n] = list.as_slice() { Some((*n,all)) } else { None }
}

/// The columns that `b` reads, at least one, if its value depends on nothing
/// else, and the width of the row to evaluate it in.
pub(crate) fn read(b: &Bound, outer: &[Value], width: usize) -> Option<(Vec<usize>,usize)> {
    let all = width.saturating_add(outer.len());
    let mut reads = vec![false; all];
    if !query::mark_columns(b,&mut reads) || b.can_call() || !join::repeatable(b) { return None; }
    let list: Vec<usize> = reads.iter().enumerate().filter(|r| *r.1).map(|r| r.0).collect();
    (!list.is_empty() && list.iter().all(|n| *n < width)).then_some((list,all))
}

/// `each` for an expression over the columns `list`.
fn several(engine: &Execution, from: &Loaded, keep: &[bool], list: &[usize], b: &Bound, width: usize) -> Option<Column> {
    let mut held = Vec::with_capacity(list.len());
    for n in list { held.push(from.get(*n)?); }
    let columns: Vec<&Column> = held.iter().map(|c| &**c).collect();
    if columns.iter().any(|c| c.ty != Type::Unknown && match &c.data { Data::Words(_) => c.ty != Type::Text, Data::Whole(_) => false, _ => true }) { return None; }
    let mut learned = from.learned.try_borrow_mut().ok()?;
    let known = learned.known(b,width)?;
    known.scaled(&columns);
    // Too many different values, or too long ones: begin anew.
    if known.joint.cells.len() > MANY || known.joint.names.iter().any(|n| n.size() > HUGE) { known.scales.clear(); known.scaled(&columns); }
    // The number of each word among all that were seen, once it's needed.
    let mut names: Vec<Vec<u64>> = Vec::with_capacity(columns.len());
    for c in &columns { names.push(match &c.data { Data::Words(w) => vec![u64::MAX; w.len()], _ => Vec::new() }); }
    // Where the answer that a row gets is among the words of this batch.
    let mut places: HashMap<usize,Option<u32>,Seed> = HashMap::default();
    let mut key: Vec<u64> = Vec::with_capacity(columns.len().saturating_add(1));
    let (mut maker,mut bytes) = (Maker::new(),0usize);
    for (row,k) in keep.iter().enumerate() {
        if !*k { maker.gap(false); continue; }
        key.clear();
        key.push(0);
        let mut nulls = 0u64;
        for (at,((c,names),all)) in columns.iter().zip(names.iter_mut()).zip(known.joint.names.iter_mut()).enumerate() {
            if c.ty == Type::Unknown || !c.there(row) { nulls |= 1u64 << at; key.push(0); continue; }
            key.push(match &c.data {
                Data::Whole(v) => *v.get(row)? as u64,
                Data::Words(words) => {
                    let place = *words.places().get(row)? as usize;
                    let name = names.get_mut(place)?;
                    if *name == u64::MAX { *name = all.place(&known.joint.seed,words.word(place)) as u64; }
                    *name
                }
                _ => return None,
            });
        }
        *key.first_mut()? = nulls;
        let mut hash = known.joint.seed.start();
        for k in &key { hash = known.joint.seed.add(hash,*k); }
        let n = match known.joint.held(hash,&key) {
            Some(n) => n,
            None => {
                for (n,c) in list.iter().zip(&columns) {
                    let value = if c.ty == Type::Unknown || !c.there(row) { Value::Null } else {
                        match &c.data {
                            Data::Whole(v) => columns::value(c.ty,c.scale,*v.get(row)?)?,
                            Data::Words(words) => Value::Text(std::str::from_utf8(words.word(*words.places().get(row)? as usize)).ok()?.to_string()),
                            _ => return None,
                        }
                    };
                    *known.row.get_mut(*n)? = value;
                }
                // An error belongs to a row that gets this far.
                let cell = Cell::of(&eval(engine,b,&known.row,&[]).ok()?)?;
                known.joint.keys.extend_from_slice(&key);
                known.joint.cells.push(cell);
                known.joint.slots.add(hash)
            }
        };
        let cell = known.joint.cells.get(n)?;
        if let Cell::Word(word) = cell {
            let place = places.entry(n).or_insert(None);
            if place.is_none() { bytes = bytes.saturating_add(word.len()); }
            if bytes > HUGE { return None; }
            maker.known(word,place);
        } else { cell.put(&mut maker); }
    }
    maker.done()
}

/// Whether an array says all about the values of column `n` wherever `b` reads it.
fn told(b: &Bound, n: usize) -> bool {
    if b.kind.column_slot() == Some(n) { return matches!(b.kind,Kind::Column(_)) && fits(b.ty) && !matches!(b.ty,Type::Bpchar | Type::Float8); }
    b.children().into_iter().all(|c| told(c,n))
}

fn each(engine: &Execution, from: &Loaded, keep: &[bool], n: usize, b: &Bound, width: usize) -> Option<Column> {
    let held = from.get(n)?;
    let column: &Column = &held;
    let mut learned = from.learned.try_borrow_mut().ok()?;
    let known = learned.known(b,width)?;
    known.scaled(&[column]);
    if known.null.is_none() && (column.has_gaps() || column.ty == Type::Unknown) { known.null = Some(known.asked(engine,b,n,Value::Null)?); }
    if let (Data::Whole(v),false,false) = (&column.data,column.has_gaps() || column.ty == Type::Unknown,known.quick.off) {
        if let Some(made) = known.quickly(engine,b,n,column,v,keep) { return Some(made); }
    }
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
                    last = Some((x,known.told(engine,b,n,column,x)?));
                }
                let cell = &last.as_ref()?.1;
                bytes = bytes.saturating_add(cell.size());
                cell.put(&mut maker);
            }
            Data::Float(_) | Data::Loose(..) => return None,
        }
        if bytes > HUGE { return None; }
    }
    maker.done()
}
