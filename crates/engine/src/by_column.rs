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
use columns::{Bits, Column, Data, Maker, Packed, Part, Slice};
use columns::sweep::Check;
use std::collections::BTreeSet;
use std::sync::Arc;
mod input;
pub(crate) use input::{limits, read, Cell, Input, Learned, Names};

/// A smaller table isn't worth the preparations.
const WORTH: usize = 512;

/// The rows that a test left are only put together if they are at most one of
/// so many, and if the batch has more rows than that.
const FEW: usize = 3;
const SHORT: usize = 256;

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
    columns: Vec<Option<Held>>,
    /// Which rows of the batch these are, if not all.
    picked: Option<Vec<u32>>,
    start: usize,
    /// Columns that these rows have from elsewhere.
    others: Vec<(usize,Arc<Column>)>,
    /// What expressions over single columns gave so far.
    learned: &'a RefCell<Learned>,
}

/// One column, and what an expression reads of it once it was needed.
struct Held { part: Part, made: RefCell<Option<Arc<Column>>> }

impl Arrays {
    /// The columns to ask [`store::Txn::batches`] for.
    pub fn wanted(&self) -> &[usize] { &self.slots }

    /// Which of them a column is.
    pub fn place(&self, slot: usize) -> Option<usize> { self.slots.binary_search(&slot.checked_sub(self.start)?).ok() }

    pub fn new(table: &Table, slots: BTreeSet<usize>) -> Arrays {
        // What is known of texts that are read anyway needs no array.
        let slots: BTreeSet<usize> = slots.iter().copied().filter(|n| store::column_of(*n) == *n || !slots.contains(&store::column_of(*n))).collect();
        let mut defaults = Vec::new();
        for &slot in &slots {
            let Some(value) = table.missing_value(store::column_of(slot)) else { continue; };
            let mut maker = Maker::new();
            maker.value(value);
            defaults.push((slot,maker.done().and_then(|c| about(slot,c))));
        }
        Arrays { slots: slots.into_iter().collect(),defaults,start: 0 }
    }

    /// The same for rows in which other columns come before the table's.
    /// Only those of `slots` that are the table's are read from it.
    pub fn after(start: usize, table: &Table, slots: &BTreeSet<usize>) -> Arrays {
        let own = slots.iter().filter_map(|n| n.checked_sub(start)).filter(|n| store::column_of(*n) < table.columns.len()).collect();
        Arrays { start,..Arrays::new(table,own) }
    }

    /// Rows of which nothing is known but one column.
    pub fn alone<'a>(&'a self, slot: usize, column: Column, learned: &'a RefCell<Learned>) -> Loaded<'a> {
        Loaded { rows: column.len(),slots: &self.slots,columns: Vec::new(),picked: None,start: self.start,others: vec![(slot,Arc::new(column))],learned }
    }

    pub fn load<'a>(&'a self, batch: &mut store::Batch, learned: &'a RefCell<Learned>) -> Result<Loaded<'a>,SqlError> {
        let mut parts = batch.columns(&self.slots)?;
        for (slot,default) in &self.defaults {
            let Ok(at) = self.slots.binary_search(slot) else { continue; };
            let Some(part) = parts.get_mut(at) else { continue; };
            let column = match part {
                Some(Part::Made(c)) if c.absent => c.clone(),
                Some(Part::Packed(s)) if s.absent() => Arc::new(s.column()),
                _ => continue,
            };
            *part = if column.absent { default.as_ref().and_then(|d| column.filled(d)).map(|c| Part::Made(Arc::new(c))) } else { Some(Part::Made(column)) };
        }
        let mut columns = Vec::with_capacity(parts.len());
        for part in parts { columns.push(part.map(|part| Held { part,made: RefCell::new(None) })); }
        Ok(Loaded { rows: batch.count(),slots: &self.slots,columns,picked: None,start: self.start,others: Vec::new(),learned })
    }
}

/// What the array `slot` has of a column.
fn about(slot: usize, column: Column) -> Option<Column> {
    if store::column_of(slot) == slot { Some(column) } else { column.lengths(slot >= store::BYTES) }
}

impl Loaded<'_> {
    fn held(&self, slot: usize) -> Option<&Held> {
        self.columns.get(self.slots.binary_search(&slot.checked_sub(self.start)?).ok()?)?.as_ref()
    }

    pub fn get(&self, slot: usize) -> Option<Arc<Column>> {
        if let Some((_,c)) = self.others.iter().find(|o| o.0 == slot) { return Some(c.clone()); }
        if store::column_of(slot) != slot && self.held(slot).is_none() {
            // The texts themselves are here instead.
            return about(slot,Column::clone(&*self.get(store::column_of(slot))?)).map(Arc::new);
        }
        let held = self.held(slot)?;
        if let (Part::Made(c),None) = (&held.part,&self.picked) { return Some(c.clone()); }
        let mut made = held.made.try_borrow_mut().ok()?;
        if let Some(c) = &*made { return Some(c.clone()); }
        let column = Arc::new(match (&held.part,&self.picked) {
            (Part::Made(c),Some(rows)) => c.picked(rows),
            (Part::Packed(s),Some(rows)) => s.picked(rows),
            (Part::Made(c),None) => Column::clone(c),
            (Part::Packed(s),None) => s.column(),
        });
        *made = Some(column.clone());
        Some(column)
    }

    /// The column that tells whether there is a value: the texts themselves
    /// if they are here instead of what is known of them.
    fn near(&self, slot: usize) -> usize {
        let own = store::column_of(slot);
        if own != slot && self.held(slot).is_none() { own } else { slot }
    }

    /// The column as it is stored, for the rows of the whole batch.
    pub fn part(&self, slot: usize) -> Option<&Part> { self.held(slot).map(|h| &h.part) }

    /// The packed form of a column, if these are all rows of the batch.
    fn slice(&self, slot: usize) -> Option<&Slice> {
        if self.picked.is_some() || self.others.iter().any(|o| o.0 == slot) { return None; }
        match &self.held(slot)?.part { Part::Packed(s) => Some(s), Part::Made(_) => None }
    }

    /// Lets go of all rows but those in `keep`, if few enough are left for
    /// that to be less work than to compute something for the others too.
    /// Returns which of the rows that it has then are kept.
    pub fn pick(&mut self, keep: &Bits) -> Vec<bool> {
        if self.picked.is_some() || self.rows < SHORT { return keep.list(); }
        let count = keep.count();
        if count > self.rows / FEW { return keep.list(); }
        self.only(keep.numbers())
    }

    /// Lets go of all rows but these, which are in order. All rows were there until now.
    pub fn only(&mut self, rows: Vec<u32>) -> Vec<bool> {
        for (_,c) in &mut self.others { *c = Arc::new(c.picked(&rows)); }
        for held in self.columns.iter_mut().flatten() { *held.made.get_mut() = None; }
        self.rows = rows.len();
        self.picked = Some(rows);
        vec![true; self.rows]
    }

    /// Which rows of the batch these are, if not all.
    pub fn picked(&self) -> Option<&[u32]> { self.picked.as_deref() }

    /// Which row of the batch the row `n` of these is.
    pub fn row(&self, n: usize) -> usize {
        match &self.picked { Some(rows) => rows.get(n).map_or(usize::MAX,|n| *n as usize), None => n }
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
        Kind::Cast { operand, truncate: None, .. } if widens(operand.ty,b.ty) => slot(operand,width),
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
    /// An `EXISTS` for the rows with a number that the statement knows by
    /// now, or, if true, for the others.
    Known(usize,query::Mine<correlated::Known>,bool),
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
            Kind::Exists(_) | Kind::Not(_) if correlated::asks(b) => correlated::numbered(engine,b,width).map(|(n,known,not)| Test::Known(n,known,not)),
            Kind::Not(x) if x.ty == Type::Bool => slot(x,width).map(|n| Test::Number(n,CmpOp::Eq,Type::Bool,0,0)),
            Kind::IsNull { operand, negated } => slot(operand,width).map(|n| {
                // Nobody has to unpack a text for it.
                Test::There(if matches!(operand.ty,Type::Text | Type::Varchar) { n.saturating_add(store::BYTES) } else { n },!*negated)
            }),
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

    /// Whether it only compares what a column has, which gives no error.
    pub fn harmless(&self) -> bool {
        match self {
            Test::Each(..) | Test::Made(..) | Test::Pair(..) => false,
            Test::Either(x,y) => x.iter().chain(y).all(|t| t.harmless()),
            _ => true,
        }
    }

    pub fn slots(&self, out: &mut BTreeSet<usize>) {
        match self {
            Test::Never => {}
            Test::There(n,_) | Test::Number(n,..) | Test::Coarse(n,..) | Test::Among(n,..) | Test::Float(n,..) | Test::Word(n,..)
                | Test::Words(n,..) | Test::Like(n,..) | Test::Each(n,..) | Test::Known(n,..) => { out.insert(*n); }
            Test::Either(x,y) => for t in x.iter().chain(y) { t.slots(out); },
            Test::Made(x,_) => x.slots(out),
            Test::Pair(_,x,y) => { x.slots(out); y.slots(out); }
        }
    }

    /// Keeps only the rows that pass. False if the arrays can't tell. Then
    /// some of the others may be kept too.
    pub fn keep(&self, engine: &Execution, from: &Loaded, keep: &mut Bits) -> bool {
        let n = match self {
            Test::Never => { keep.clear(); return true; }
            Test::Either(x,y) => {
                let mut other = keep.clone();
                let sure = every(x,engine,from,keep);
                let sure = every(y,engine,from,&mut other) && sure;
                keep.join(&other);
                return sure;
            }
            Test::Made(x,test) => return keep.through(&mut |keep| match x.values(engine,from,keep) { Some(c) => test.sift(engine,&c,keep), None => false }),
            Test::Pair(op,x,y) => return keep.through(&mut |keep| {
                let (Some(x),Some(y)) = (x.values(engine,from,keep),y.values(engine,from,keep)) else { return false; };
                paired(&x,&y,keep,*op)
            }),
            Test::There(n,_) | Test::Number(n,..) | Test::Coarse(n,..) | Test::Among(n,..) | Test::Float(n,..) | Test::Word(n,..)
                | Test::Words(n,..) | Test::Like(n,..) | Test::Each(n,..) | Test::Known(n,..) => *n,
        };
        let n = if matches!(self,Test::There(..)) { from.near(n) } else { n };
        if let Some(sure) = from.slice(n).and_then(|s| self.narrowly(s,keep)) { return sure; }
        if let Some(sure) = self.listed(engine,from,n,keep) { return sure; }
        match from.get(n) { Some(column) => keep.through(&mut |keep| self.sift(engine,&column,keep)), None => false }
    }

    /// `sift` for packed numbers. None if it is about something else.
    fn narrowly(&self, s: &Slice, keep: &mut Bits) -> Option<bool> {
        if let Test::There(_,without) = self { s.keep_there(keep,*without); return Some(true); }
        if s.ty() == Type::Unknown { return None; }
        let fits = |ty: Type| s.numbers() && (s.ty() == ty || number(s.ty()) && number(ty));
        match self {
            Test::Number(_,op,ty,scale,n) => {
                if !fits(*ty) { return Some(false); }
                match span(*op,*scale,*n,s.scale()) {
                    Span::Between(low,high) => s.keep_between(keep,low,high),
                    Span::But(n) => s.keep_but(keep,n),
                    Span::All => s.keep_there(keep,false),
                }
            }
            Test::Coarse(_,op,scale,n) => {
                if !fits(Type::Numeric) || s.scale() > *scale { return Some(false); }
                match beyond(*op,*scale,*n,s.scale()) {
                    Span::Between(low,high) => s.keep_between(keep,low,high),
                    Span::But(n) => s.keep_but(keep,n),
                    Span::All => s.keep_there(keep,false),
                }
            }
            Test::Among(_,ty,scale,values,not) => {
                if !fits(*ty) { return Some(false); }
                if s.scale() == *scale { s.keep_among(keep,values,*not); } else { s.keep_among(keep,&scaled(values,*scale,s.scale()),*not); }
            }
            _ => return None,
        }
        Some(true)
    }

    /// The same test for a [`columns::sweep::Sweep`] over columns that all have the
    /// type and the scale of those that `column` gives, with their places. None if it
    /// is about something else than numbers.
    pub fn check<'p>(&self, column: &dyn Fn(usize) -> Option<(usize,&'p Packed)>) -> Option<Check> {
        let of = |n: usize,ty: Type| column(n).filter(|(_,p)| p.numbers() && p.ty() != Type::Unknown && (p.ty() == ty || number(p.ty()) && number(ty)));
        let spanned = |at: usize,span: Span| match span {
            Span::Between(low,high) => if low <= high { Check::Between(at,low,high) } else { Check::Never },
            Span::But(n) => Check::But(at,n),
            Span::All => Check::There(at,false),
        };
        Some(match self {
            Test::Never => Check::Never,
            Test::There(n,without) => Check::There(column(*n).or_else(|| column(store::column_of(*n)))?.0,*without),
            Test::Number(n,op,ty,scale,x) => { let (at,p) = of(*n,*ty)?; spanned(at,span(*op,*scale,*x,p.scale())) }
            Test::Coarse(n,op,scale,x) => { let (at,p) = of(*n,Type::Numeric).filter(|(_,p)| p.scale() <= *scale)?; spanned(at,beyond(*op,*scale,*x,p.scale())) }
            Test::Among(n,ty,scale,values,not) => {
                let (at,p) = of(*n,*ty)?;
                Check::Among(at,if p.scale() == *scale { values.clone() } else { scaled(values,*scale,p.scale()) },*not)
            }
            Test::Either(x,y) => Check::Either(Test::checks(x,column)?,Test::checks(y,column)?),
            _ => return None,
        })
    }

    pub fn checks<'p>(tests: &[Test], column: &dyn Fn(usize) -> Option<(usize,&'p Packed)>) -> Option<Vec<Check>> {
        let mut list = Vec::with_capacity(tests.len());
        for t in tests { list.push(t.check(column)?); }
        Some(list)
    }

    /// Whether the numbers of a packed column are such that no row passes.
    pub fn rejects<'p>(&self, column: &dyn Fn(usize) -> Option<&'p Packed>) -> bool {
        let Test::Number(n,op,ty,scale,x) = self else { return false; };
        let Some(p) = column(*n).filter(|p| p.numbers() && !p.absent() && (p.ty() == *ty || number(p.ty()) && number(*ty))) else { return false; };
        let (least,most) = p.range();
        match span(*op,*scale,*x,p.scale()) {
            Span::Between(low,high) => low > high || low > most || high < least,
            Span::But(x) => least == x && most == x,
            Span::All => false,
        }
    }

    /// How many rows of a packed column pass, from how often it has each
    /// text. None if that doesn't say it.
    pub fn often<'p>(&self, column: &dyn Fn(usize) -> Option<&'p Packed>, learned: &RefCell<Learned>) -> Option<i64> {
        let (n,ty) = match self { Test::Word(n,_,ty,_) | Test::Words(n,ty,..) => (*n,*ty), Test::Like(n,..) => (*n,Type::Text), _ => return None };
        let p = column(n).filter(|p| p.ty() == ty && !p.absent())?;
        let (often,list) = (p.often()?,p.dictionary()?);
        let mut learned = learned.try_borrow_mut().ok()?;
        let passed = learned.passed(std::ptr::from_ref(self).addr(),list.line(),match self { Test::Word(_,op,_,word) => Some((sides(*op),word.as_slice())), _ => None })?;
        if passed.all.len() < list.words().len() { passed.all = self.passing(list.words())?; }
        if passed.counted != passed.all.len() {
            let pass = passed.all.iter().filter(|p| **p).count();
            passed.others = pass > passed.all.len() / 2;
            passed.counted = passed.all.len();
            passed.few.clear();
            for (n,p) in passed.all.iter().enumerate() { if *p != passed.others { passed.few.push(u32::try_from(n).ok()?); } }
        }
        let mut rows = 0usize;
        for n in &passed.few { rows = rows.saturating_add(usize::from(often.get(*n as usize).copied().unwrap_or(0))); }
        i64::try_from(if passed.others { p.there().saturating_sub(rows) } else { rows }).ok()
    }

    /// `sift` for texts from a list that many rows share. What the test says
    /// of each is remembered. None if it is about something else.
    fn listed(&self, engine: &Execution, from: &Loaded, n: usize, keep: &mut Bits) -> Option<bool> {
        let ty = match self { Test::Word(_,_,ty,_) | Test::Words(_,ty,..) => *ty, Test::Like(..) | Test::Each(..) => Type::Text, _ => return None };
        let slice = from.slice(n);
        let column = if slice.is_some() && !matches!(self,Test::Each(..)) { None } else { Some(from.get(n)?) };
        let (own,list) = match (&column,slice) {
            (Some(c),_) => (c.ty,match &c.data { Data::Words(w) => w.shared()?.clone(), _ => return None }),
            (None,Some(s)) => (s.ty(),s.dictionary()?.clone()),
            (None,None) => return None,
        };
        if own != ty { return Some(false); }
        let words = list.words();
        let mut learned = from.learned.try_borrow_mut().ok()?;
        let passed = learned.passed(std::ptr::from_ref(self).addr(),list.line(),match self { Test::Word(_,op,_,word) => Some((sides(*op),word.as_slice())), _ => None })?;
        if let (Test::Each(at,b,width),Some(c)) = (self,&column) {
            let Data::Words(places) = &c.data else { return None; };
            let mut row = vec![Value::Null; *width];
            // What a NULL gives can be true too.
            if c.has_gaps() {
                if passed.null.is_none() { passed.null = Some(matches!(holds(engine,b,&row,&[]),Ok(false))); }
                if passed.null != Some(true) { return Some(false); }
            }
            if passed.each.len() < words.len() { passed.each.resize(words.len(),None); }
            for n in keep.numbers() {
                let n = n as usize;
                if !c.there(n) { keep.remove(n); continue; }
                let place = places.places().get(n)?;
                let known = passed.each.get_mut(*place as usize)?;
                if known.is_none() {
                    let (Ok(word),Some(slot)) = (std::str::from_utf8(words.word(*place as usize)),row.get_mut(*at)) else { return Some(false); };
                    *slot = Value::Text(word.to_string());
                    // An error belongs to a row that gets this far.
                    let Ok(passes) = holds(engine,b,&row,&[]) else { return Some(false); };
                    *known = Some(passes);
                }
                if *known != Some(true) { keep.remove(n); }
            }
            return Some(true);
        }
        if passed.all.len() < words.len() { passed.all = self.passing(words)?; }
        match (slice,&column) {
            (Some(s),_) => s.keep_words(keep,&passed.all),
            (None,Some(c)) => { keep.through(&mut |keep| { c.keep_words(keep,&passed.all); true }); }
            (None,None) => return None,
        }
        Some(true)
    }

    /// Which of the words pass. None if the test isn't about words by themselves.
    fn passing(&self, words: &columns::Words) -> Option<Vec<bool>> {
        let mut passes = Vec::with_capacity(words.len());
        match self {
            Test::Word(_,op,_,word) => {
                let (less,equal,more) = sides(*op);
                if less == more {
                    for n in 0..words.len() { passes.push((words.word(n) == word.as_slice()) == equal); }
                    return Some(passes);
                }
                for n in 0..words.len() {
                    passes.push(match words.word(n).cmp(word.as_slice()) {
                        std::cmp::Ordering::Less => less,
                        std::cmp::Ordering::Equal => equal,
                        std::cmp::Ordering::Greater => more,
                    });
                }
            }
            Test::Words(_,_,list,not) => {
                for n in 0..words.len() {
                    let word = words.word(n);
                    passes.push(list.binary_search_by(|w| w.as_slice().cmp(word)).is_ok() != *not);
                }
            }
            Test::Like(_,search,not) => {
                let (bytes,ends) = words.all();
                return Some(search.all(bytes,ends,*not));
            }
            _ => return None,
        }
        Some(passes)
    }

    /// The same for the column that a test is about.
    pub fn sift(&self, engine: &Execution, column: &Column, keep: &mut [bool]) -> bool {
        if let Test::There(_,without) = self { column.keep_there(keep,*without); return true; }
        if let Test::Known(_,known,not) = self {
            // NULL equals nothing, so no row exists for it.
            if column.ty == Type::Unknown { if !*not { keep.fill(false); } return true; }
            let Some(numbers) = column.whole().filter(|_| crate::hashing::numbered(column.ty)) else { return false; };
            let gaps = column.has_gaps();
            for (n,(k,x)) in keep.iter_mut().zip(numbers).enumerate() {
                if *k { *k = (known.meets(*x) && (!gaps || column.there(n))) != *not; }
            }
            return true;
        }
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
                limited(column,keep,span(*op,*scale,*n,column.scale));
            }
            Test::Coarse(_,op,scale,n) => {
                if column.units().is_none() || !number(column.ty) || column.scale > *scale { return false; }
                limited(column,keep,beyond(*op,*scale,*n,column.scale));
            }
            Test::Among(_,ty,scale,values,not) => {
                if column.units().is_none() || column.ty != *ty && !(number(column.ty) && number(*ty)) { return false; }
                if column.scale == *scale { column.keep_among(keep,values,*not); return true; }
                column.keep_among(keep,&scaled(values,*scale,column.scale),*not);
            }
            Test::Float(_,op,x) => {
                if !matches!(column.data,Data::Float(_)) { return false; }
                let (less,equal,more) = sides(*op);
                column.keep_order(keep,*x,less,equal,more);
            }
            Test::Word(_,_,ty,_) | Test::Words(_,ty,..) => {
                let Data::Words(words) = &column.data else { return false; };
                if column.ty != *ty { return false; }
                let Some(passes) = self.passing(words) else { return false; };
                column.keep_words(keep,&passes);
            }
            Test::Like(..) => {
                let Data::Words(words) = &column.data else { return false; };
                if column.ty != Type::Text { return false; }
                let Some(passes) = self.passing(words) else { return false; };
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

/// Keeps the rows that pass all of the tests, as [`Test::keep`] does. After a
/// test that couldn't tell because of an error, the next ones have no say: one
/// of them might leave out the row that the error belongs to.
pub(crate) fn every(tests: &[Test], engine: &Execution, from: &Loaded, keep: &mut Bits) -> bool {
    let mut sure = true;
    for t in tests {
        if t.keep(engine,from,keep) { continue; }
        sure = false;
        if !t.harmless() { break; }
    }
    sure
}

/// The same for rows of which some computed values are for.
pub(crate) fn sifted(tests: &[Test], engine: &Execution, from: &Loaded, keep: &mut [bool]) -> bool {
    let mut bits = Bits::of(keep);
    let sure = every(tests,engine,from,&mut bits);
    bits.write(keep);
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

/// Numbers in units of the scale `from`, in units of `to`. One between two
/// units is nobody's.
fn scaled(values: &[i64], from: u32, to: u32) -> Vec<i64> {
    let mut own = Vec::with_capacity(values.len());
    for v in values { if let (n,true) = units(*v,from,to) { own.extend(i64::try_from(n).ok()); } }
    own
}

/// For which numbers a comparison holds.
enum Span {
    /// From the first to the second, or none if that is less.
    Between(i64,i64),
    But(i64),
    All,
}

/// The numbers in units of the scale `own` that compare with `n` units of
/// `scale` like that.
fn span(op: CmpOp, scale: u32, n: i64, own: u32) -> Span {
    let (n,exact) = units(n,scale,own);
    let (least,most) = (i128::from(i64::MIN),i128::from(i64::MAX));
    let (low,high) = match op {
        CmpOp::Eq => if exact { (n,n) } else { (1,0) },
        CmpOp::NotEq => return match i64::try_from(n) { Ok(n) if exact => Span::But(n), _ => Span::All },
        CmpOp::Lt => (least,if exact { n.saturating_sub(1) } else { n }),
        CmpOp::LtEq => (least,n),
        CmpOp::Gt => (n.saturating_add(1),most),
        CmpOp::GtEq => (if exact { n } else { n.saturating_add(1) },most),
    };
    match (i64::try_from(low.max(least)),i64::try_from(high.min(most))) {
        (Ok(low),Ok(high)) => Span::Between(low,high),
        _ => Span::Between(1,0),
    }
}

/// The same for a number between `n` units and the next one, where `own` is
/// no more than `scale`.
fn beyond(op: CmpOp, scale: u32, n: i64, own: u32) -> Span {
    match op {
        CmpOp::Eq => Span::Between(1,0),
        CmpOp::NotEq => Span::All,
        CmpOp::Lt | CmpOp::LtEq => span(CmpOp::LtEq,scale,n,own),
        CmpOp::Gt | CmpOp::GtEq => span(CmpOp::Gt,scale,n,own),
    }
}

fn limited(column: &Column, keep: &mut [bool], span: Span) {
    match span {
        Span::Between(low,high) => column.keep_between(keep,low,high),
        Span::But(n) => column.keep_but(keep,n),
        Span::All => column.keep_there(keep,false),
    }
}

/// Those of a scan's conditions that arrays can tell.
pub(crate) struct Tests<'b> {
    arrays: Arrays,
    list: Vec<Test<'b>>,
    /// Whether these are all of them.
    whole: bool,
    learned: RefCell<Learned>,
}

impl<'b> Tests<'b> {
    /// None if there are none, or not enough rows. `outer` follows the
    /// columns of the table in the rows for which the terms are meant.
    pub fn of(engine: &Execution, table: &Table, terms: &[&'b Bound], outer: &[Value]) -> Option<Tests<'b>> {
        if !worth(engine,table) { return None; }
        let mut list = Vec::new();
        for t in terms {
            match Test::of(engine,t,outer,table.columns.len()) {
                Some(t) => list.push(t),
                // It can fail for a row that a later one would leave out.
                None if !join::quiet(t) => break,
                None => {}
            }
        }
        if list.is_empty() { return None; }
        let mut slots = BTreeSet::new();
        for t in &list { t.slots(&mut slots); }
        Some(Tests { arrays: Arrays::new(table,slots),whole: list.len() == terms.len(),list,learned: RefCell::default() })
    }

    /// The columns that they read.
    pub fn wanted(&self) -> &[usize] { self.arrays.wanted() }

    /// Which rows pass, and whether that is certain. If it isn't, those that
    /// are left out don't pass all the same.
    pub fn kept(&self, engine: &Execution, batch: &mut store::Batch) -> Result<(Vec<bool>,bool),SqlError> {
        let found = self.arrays.load(batch,&self.learned)?;
        let mut keep = Bits::all(found.rows);
        let sure = every(&self.list,engine,&found,&mut keep) && self.whole;
        Ok((keep.list(),sure))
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
            limited(&c,&mut keep,span(op,scale,n,c.scale));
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
            limited(&c,&mut keep,beyond(op,1,-5,c.scale));
            assert!(keep.iter().map(|k| if *k { 'x' } else { '.' }).collect::<String>() == rows);
        }
        let mut fine = Maker::new();
        for n in [i64::MIN,-5,5,i64::MAX] { fine.whole(Type::Numeric,16,n); }
        let Some(f) = fine.done() else { panic!("refused"); };
        let mut keep = [true; 4];
        limited(&f,&mut keep,span(CmpOp::Lt,0,i64::MAX,f.scale));
        assert!(keep == [true; 4]);
        limited(&f,&mut keep,span(CmpOp::Eq,0,i64::MAX,f.scale));
        assert!(keep == [false; 4]);
    }
}
