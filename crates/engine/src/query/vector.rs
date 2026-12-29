//! Groups and aggregates of one table from arrays of its columns (see the
//! crate `columns`), where the query is plain enough: conditions that arrays
//! can tell (see [`by_column`]), groups by columns, and counts, sums,
//! averages and extremes of columns or of sums and products of them.
//!
//! The table can also be the side of a join that asks for the rows of the
//! other one, see [`Mates`]. The columns of both are then there as arrays.
//!
//! Whatever some rows have that no array holds, a number that is too long
//! for one, say, sends just these rows through the [`Sink`] one by one. What
//! the arrays came to until then goes there first, so that groups come in
//! the order of their first rows and floating-point numbers are added in
//! the order of the rows.
use super::*;
use super::mates::{Kinds, Mates};
use super::sink::{weight, Group, Shape, Sink};
use bind::AggFunc;
use by_column::{Arrays, Input, Learned, Loaded, Test};
use by_column::Names;
use columns::{Bits, Column, Data, Numbers, Seed, Slots, Sums};
use eval::totals::{plain, plus, Total};
use crate::hashing;
use std::collections::BTreeSet;
mod direct;
mod hands;
mod sweeping;

/// More columns to group by don't come this way.
const KEYS: usize = 16;

/// Numbers from `-BEFORE` to `DENSE - BEFORE` find their group without a hash,
/// and larger ones if there are so many groups that no more than `HOLES`
/// places in the list belong to one.
const DENSE: usize = 1 << 16;
const BEFORE: i64 = 1024;
const HOLES: usize = 8;

/// If there are no more than so many groups of larger numbers, those that came
/// last are found without looking for them.
const RECENT: usize = 1024;

/// Where such a number is among [`RECENT`] others. Two can have one place.
#[inline]
fn near(x: i64) -> usize { ((x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize }

/// It takes so many groups to look for those that a sort puts first.
const MANY: usize = 256;

/// How deeply an expression may nest.
const DEEP: usize = 8;

/// So many failures are no reason to stop trying.
const MISSES: usize = 8;

/// The groups of the texts in so many shared lists are remembered.
const LISTS: usize = 64;

/// What is done with an argument's values.
#[derive(Clone,Copy,PartialEq)]
enum Work { Rows, Count, Sum, Float, Moments, Least, Most, Values, Distinct }

/// An aggregate, or what one branch of its `CASE` adds to it.
struct Aggregate<'s> {
    /// Which one of the query's it is.
    of: usize,
    work: Work,
    input: Option<Input<'s>>,
    /// The type of the argument.
    ty: Type,
}

/// A query that reads one table by columns.
pub(super) struct Vector<'s> {
    plan: &'s Plan,
    table: &'s Table,
    outer: &'s [Value],
    /// The columns of a row that later steps read.
    wanted: &'s [bool],
    tests: Vec<Test<'s>>,
    /// What to group by.
    keys: Vec<Input<'s>>,
    aggregates: Vec<Aggregate<'s>>,
    arrays: Arrays,
    /// What each row is joined to.
    mates: Option<Mates<'s>>,
    /// How many groups are asked for, if the sort decides which and dropping
    /// the others can't hide an error.
    first: Option<usize>,
    /// The columns of a group's row that anything still reads, if each one is
    /// a key. The row is then made from the key when it's needed.
    known: Option<Vec<(usize,Type)>>,
    /// The column that alone tells the group of a row.
    way: Option<usize>,
}

/// The totals of all groups for one aggregate. The first is that of the rows
/// that don't count, the others follow in the order of the groups.
///
/// Decimal numbers can show different numbers of places. The last part of
/// `Sum` and `Whole` then has how many each total shows.
enum Totals {
    Count(Vec<i64>),
    Sum(Sums,Vec<u8>),
    Float(Vec<(f64,i64)>),
    Moments(Vec<crate::stats::Moments>),
    Whole(Vec<Option<i64>>,Vec<u8>),
    Real(Vec<Option<f64>>),
    Word(Vec<Option<Vec<u8>>>),
    /// All values of each group, for a percentile.
    Reals(Vec<Vec<f64>>),
    Wholes(Vec<Vec<i64>>),
    /// The different values of each group. Texts have numbers of their own.
    Distinct(Seed,Vec<Numbers>,Names),
}

/// Whether the least or the greatest number so far stays that whatever rows
/// of the batch count, as none of them has a better one.
fn idle(a: &Aggregate, totals: &Totals, scale: Option<u32>, from: &Loaded) -> bool {
    let (Totals::Whole(v,shown),Some(Input::Slot(n))) = (totals,&a.input) else { return false; };
    let (Some(Some(had)),Some(columns::Part::Packed(s))) = (v.get(1),from.part(*n)) else { return false; };
    if !shown.is_empty() || !s.numbers() || s.ty() == Type::Unknown || scale != Some(s.scale()) { return false; }
    let (low,high) = s.bounds();
    if a.work == Work::Most { high <= *had } else { low >= *had }
}

impl Totals {
    fn of(a: &Aggregate) -> Totals {
        match a.work {
            Work::Rows | Work::Count => Totals::Count(vec![0]),
            Work::Sum => { let mut sums = Sums::default(); sums.grow(); Totals::Sum(sums,Vec::new()) }
            Work::Values => if a.ty == Type::Float8 { Totals::Reals(vec![Vec::new()]) } else { Totals::Wholes(vec![Vec::new()]) },
            Work::Float => Totals::Float(vec![(0.0,0)]),
            Work::Distinct => { let seed = Seed::new(); Totals::Distinct(seed,vec![Numbers::seeded(seed,false)],Names::default()) }
            Work::Moments => Totals::Moments(vec![Default::default()]),
            Work::Least | Work::Most => match a.ty {
                Type::Float8 => Totals::Real(vec![None]),
                Type::Text | Type::Varchar => Totals::Word(vec![None]),
                _ => Totals::Whole(vec![None],Vec::new()),
            },
        }
    }

    fn grow(&mut self) {
        match self {
            Totals::Count(v) => v.push(0),
            Totals::Sum(v,shown) => {
                v.grow();
                if !shown.is_empty() { shown.push(0); }
            }
            Totals::Float(v) => v.push((0.0,0)),
            Totals::Moments(v) => v.push(Default::default()),
            Totals::Whole(v,shown) => {
                v.push(None);
                if !shown.is_empty() { shown.push(0); }
            }
            Totals::Real(v) => v.push(None),
            Totals::Word(v) => v.push(None),
            Totals::Reals(v) => v.push(Vec::new()),
            Totals::Wholes(v) => v.push(Vec::new()),
            Totals::Distinct(seed,v,_) => v.push(Numbers::seeded(*seed,v.len() == 1)),
        }
    }

    /// Whether it can add the values of this column.
    fn takes(&self, c: &Column) -> bool {
        if c.ty == Type::Unknown { return true; }
        match self {
            Totals::Count(_) => true,
            Totals::Sum(..) | Totals::Whole(..) => c.units().is_some(),
            Totals::Wholes(_) => c.scale == 0 && c.whole().is_some(),
            Totals::Float(_) | Totals::Real(_) | Totals::Moments(_) | Totals::Reals(_) => matches!(c.data,Data::Float(_)),
            Totals::Word(_) => matches!(c.data,Data::Words(_)),
            Totals::Distinct(..) => c.units().is_some() || c.ty == Type::Text && matches!(c.data,Data::Words(_)),
        }
    }

    /// Adds the values of rows whose groups `ids` says. Returns how many
    /// more bytes they take, if that isn't known before.
    fn add(&mut self, c: &Column, ids: &[u32], most: bool) -> Result<usize,SqlError> {
        // Nothing but NULLs.
        if c.ty == Type::Unknown { return Ok(0); }
        let gaps = c.has_gaps();
        let (mut news,mut bytes) = (0usize,0usize);
        self.loosen(c);
        match (self,&c.data) {
            (Totals::Count(totals),_) => {
                for (n,g) in ids.iter().enumerate() {
                    if gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { *t = t.wrapping_add(1); }
                }
            }
            (Totals::Sum(totals,shown),Data::Whole(_) | Data::Loose(..)) => {
                if !shown.is_empty() {
                    for (n,g) in ids.iter().enumerate() {
                        if *g == 0 || !c.there(n) { continue; }
                        if let Some(s) = shown.get_mut(*g as usize) { *s = (*s).max(c.places(n) as u8); }
                    }
                }
                totals.add(ids,c);
            }
            (Totals::Float(totals),Data::Float(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) {
                        *t = (if t.1 == 0 { *x } else { plus(t.0,*x)? },t.1.wrapping_add(1));
                    }
                }
            }
            (Totals::Moments(totals),Data::Float(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { t.add_one(*x)?; }
                }
            }
            (Totals::Whole(totals,shown),Data::Whole(v) | Data::Loose(v,_)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) {
                        let better = match t { None => true, Some(old) => if most { *x > *old } else { *x < *old } };
                        if better {
                            *t = Some(*x);
                            if let Some(s) = shown.get_mut(*g as usize) { *s = c.places(n) as u8; }
                        }
                    }
                }
            }
            (Totals::Real(totals),Data::Float(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) {
                        let better = match t { None => true, Some(old) => if most { above(*x,*old) } else { above(*old,*x) } };
                        if better { *t = Some(*x); }
                    }
                }
            }
            (Totals::Word(totals),Data::Words(words)) => {
                for (n,(g,place)) in ids.iter().zip(words.places()).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    let x = words.word(*place as usize);
                    if let Some(t) = totals.get_mut(*g as usize) {
                        match t {
                            Some(old) if if most { x > old.as_slice() } else { x < old.as_slice() } => {
                                old.clear();
                                old.extend_from_slice(x);
                            }
                            Some(_) => {}
                            None => *t = Some(x.to_vec()),
                        }
                    }
                }
            }
            (Totals::Reals(totals),Data::Float(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { t.push(*x); }
                }
            }
            (Totals::Wholes(totals),Data::Whole(v)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { t.push(*x); }
                }
            }
            (Totals::Distinct(_,totals,_),Data::Whole(v) | Data::Loose(v,_)) => {
                for (n,(g,x)) in ids.iter().zip(v).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    if let Some(t) = totals.get_mut(*g as usize) { news = news.saturating_add(usize::from(t.insert(*x))); }
                }
            }
            (Totals::Distinct(seed,totals,names),Data::Words(words)) => {
                let before = names.size();
                let mut known = vec![i64::MIN; words.len()];
                for (n,(g,place)) in ids.iter().zip(words.places()).enumerate() {
                    if *g == 0 || gaps && !c.there(n) { continue; }
                    let Some(x) = known.get_mut(*place as usize) else { return Err(scalar::bad()); };
                    if *x == i64::MIN { *x = names.place(seed,words.word(*place as usize)) as i64; }
                    if let Some(t) = totals.get_mut(*g as usize) { news = news.saturating_add(usize::from(t.insert(*x))); }
                }
                bytes = names.size().saturating_sub(before);
            }
            _ => return Err(scalar::bad()),
        }
        Ok(news.saturating_mul(eval::WHOLE).saturating_add(bytes))
    }

    /// Begins to note the places that numbers show, if those of `c` differ.
    /// All before them had the column's scale.
    fn loosen(&mut self, c: &Column) {
        if !matches!(c.data,Data::Loose(..)) { return; }
        let scale = c.scale as u8;
        match self {
            Totals::Sum(v,shown) if shown.is_empty() => for n in 0..v.len() { shown.push(if v.get(n).1 == 0 { 0 } else { scale }); },
            Totals::Whole(v,shown) if shown.is_empty() => for t in v.iter() { shown.push(if t.is_none() { 0 } else { scale }); },
            _ => {}
        }
    }

    /// `add` where all rows in `keep` are of one group. False if it's no faster.
    fn sweep(&mut self, c: &Column, keep: &[bool], most: bool) -> Result<bool,SqlError> {
        self.loosen(c);
        match (self,&c.data) {
            (Totals::Count(v),_) => { if let Some(t) = v.get_mut(1) { *t = t.wrapping_add(c.count(keep)); } }
            (Totals::Sum(v,shown),Data::Whole(_) | Data::Loose(..)) => {
                if let Some(s) = shown.get_mut(1) { *s = (*s).max(if c.count(keep) == 0 { 0 } else { c.most(keep) as u8 }); }
                v.put(1,c.sum(keep),c.count(keep));
            }
            (Totals::Whole(v,shown),Data::Whole(_)) if shown.is_empty() => {
                let (Some(t),Some((low,high))) = (v.get_mut(1),c.extremes(keep)) else { return Ok(true); };
                let x = if most { high } else { low };
                *t = Some(match t { None => x, Some(old) => if most { x.max(*old) } else { x.min(*old) } });
            }
            (Totals::Reals(v),Data::Float(more)) if more.len() == keep.len() && !c.has_gaps() && keep.iter().all(|k| *k) => {
                if let Some(t) = v.get_mut(1) { t.extend_from_slice(more); }
            }
            (Totals::Wholes(v),Data::Whole(more)) if more.len() == keep.len() && !c.has_gaps() && keep.iter().all(|k| *k) => {
                if let Some(t) = v.get_mut(1) { t.extend_from_slice(more); }
            }
            (Totals::Moments(v),Data::Float(more)) if more.len() == keep.len() && !c.has_gaps() && keep.iter().all(|k| *k) => {
                if let Some(t) = v.get_mut(1) { for x in more { t.add_one(*x)?; } }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The total of group `g`, whose numbers have the scale `scale`.
    fn total(&mut self, engine: &Execution, g: usize, ty: Type, scale: u32) -> Result<Total,SqlError> {
        Ok(match self {
            Totals::Distinct(_,v,names) => {
                let mut found = eval::Known::default();
                let Some(set) = v.get_mut(g).map(std::mem::take) else { return Ok(Total::Different(found)); };
                if hashing::numbered(ty) { found.adopt(set); return Ok(Total::Different(found)); }
                // Rows that are read one by one know them by their keys.
                let text = matches!(ty,Type::Text | Type::Varchar);
                for n in set.list() {
                    engine.engine.check_cancel()?;
                    let value = if text { Value::Text(String::from_utf8(names.word(n as usize).to_vec()).map_err(|_| scalar::bad())?) }
                        else { columns::value(ty,scale,n).ok_or_else(scalar::bad)? };
                    engine.hold(found.add(&value,&Value::Null).unwrap_or(0))?;
                }
                engine.engine.memory.sub(set.len().saturating_mul(eval::WHOLE));
                Total::Different(found)
            }
            Totals::Count(v) => Total::Count(v.get(g).copied().unwrap_or(0)),
            Totals::Sum(v,shown) => {
                let (sum,count) = v.get(g);
                Total::Sum(sum,scale,shown.get(g).map_or(scale,|s| u32::from(*s)),count)
            }
            Totals::Reals(v) => Total::Values(crate::stats::Values::Real(v.get_mut(g).map(std::mem::take).unwrap_or_default())),
            Totals::Wholes(v) => Total::Values(crate::stats::Values::Whole(v.get_mut(g).map(std::mem::take).unwrap_or_default())),
            Totals::Float(v) => { let (sum,count) = v.get(g).copied().unwrap_or((0.0,0)); Total::Float(sum,count) }
            Totals::Moments(v) => Total::Moments(v.get_mut(g).map(std::mem::take).unwrap_or_default()),
            Totals::Whole(v,shown) => Total::Best(match v.get(g).copied().flatten() {
                Some(n) if !shown.is_empty() => columns::shown(i128::from(n),scale,shown.get(g).map_or(scale,|s| u32::from(*s))).ok_or_else(scalar::bad)?,
                Some(n) => columns::value(ty,scale,n).ok_or_else(scalar::bad)?,
                None => Value::Null,
            }),
            Totals::Real(v) => Total::Best(v.get(g).copied().flatten().map_or(Value::Null,Value::Float8)),
            Totals::Word(v) => Total::Best(match v.get_mut(g).and_then(|w| w.take()) {
                Some(w) => Value::Text(String::from_utf8(w).map_err(|_| scalar::bad())?),
                None => Value::Null,
            }),
        })
    }
}

impl Totals {
    /// Whether [`Totals::unite`] can add the totals of `other`.
    fn unites(&self, other: &Totals) -> bool {
        match (self,other) {
            (Totals::Count(_),Totals::Count(_)) | (Totals::Float(_),Totals::Float(_)) | (Totals::Real(_),Totals::Real(_)) => true,
            (Totals::Sum(_,a),Totals::Sum(_,b)) | (Totals::Whole(_,a),Totals::Whole(_,b)) => a.is_empty() && b.is_empty(),
            _ => false,
        }
    }

    /// Adds the totals of rows that come after its own. `places` says which
    /// group each group of `other` is here.
    fn unite(&mut self, other: Totals, places: &[u32], most: bool) -> Result<(),SqlError> {
        match (self,other) {
            (Totals::Count(all),Totals::Count(more)) => {
                for (g,x) in places.iter().zip(more.iter().skip(1)) {
                    if let Some(t) = all.get_mut(*g as usize) { *t = t.wrapping_add(*x); }
                }
            }
            (Totals::Sum(all,_),Totals::Sum(more,_)) => all.unite(&more,places),
            (Totals::Float(all),Totals::Float(more)) => {
                for (g,x) in places.iter().zip(more.iter().skip(1)) {
                    if x.1 == 0 { continue; }
                    if let Some(t) = all.get_mut(*g as usize) { *t = (if t.1 == 0 { x.0 } else { plus(t.0,x.0)? },t.1.wrapping_add(x.1)); }
                }
            }
            (Totals::Whole(all,_),Totals::Whole(more,_)) => {
                for (g,x) in places.iter().zip(more.iter().skip(1)) {
                    let (Some(x),Some(t)) = (x,all.get_mut(*g as usize)) else { continue; };
                    *t = Some(match t { None => *x, Some(old) => if most { (*old).max(*x) } else { (*old).min(*x) } });
                }
            }
            (Totals::Real(all),Totals::Real(more)) => {
                for (g,x) in places.iter().zip(more.iter().skip(1)) {
                    let (Some(x),Some(t)) = (x,all.get_mut(*g as usize)) else { continue; };
                    let better = match t { None => true, Some(old) => if most { above(*x,*old) } else { above(*old,*x) } };
                    if better { *t = Some(*x); }
                }
            }
            _ => return Err(scalar::bad()),
        }
        Ok(())
    }
}

/// Whether `a` is greater than `b`; NaN is greater than all others.
fn above(a: f64, b: f64) -> bool { a > b || a.is_nan() && !b.is_nan() }

/// The groups so far.
pub(super) struct Found {
    seed: Seed,
    slots: Slots,
    /// For each group which of its keys are NULL, as bits, and their numbers.
    keys: Vec<u64>,
    names: Vec<Names>,
    /// The groups of small numbers, where they are the only key. 0 for none.
    dense: Vec<u32>,
    /// Whether some number, the only key, isn't among these though its group is there.
    strays: bool,
    /// The latest groups of other numbers, at the places that [`near`] says.
    recent: Vec<(i64,u32)>,
    /// The groups of the texts in a list that many rows share, if a text is
    /// the only key: which list it is, and each text's group, 0 for none yet.
    texts: Vec<(columns::Line,Vec<u32>)>,
    /// The groups of the numbers or texts of the column that tells them.
    direct: Vec<direct::Direct>,
    /// The key of each group as the sink has it, and its first row. Both are
    /// empty where the numbers in `keys` say all of it.
    firsts: Vec<(Vec<u8>,Row)>,
    totals: Vec<Totals>,
    /// The scale that the numbers of each key and then of each aggregate have.
    scales: Vec<Option<u32>>,
}

/// Writes the row with this number of those that are looked at.
type Fetch<'a> = dyn FnMut(usize,&mut Row) -> Result<(),SqlError> + 'a;

/// What one reader has of the query.
struct Reader {
    found: Found,
    /// How many batches it tried, and for how many that was in vain.
    tried: usize,
    missed: usize,
    /// The same for batches of several leaves, which are divided then.
    large: (usize,usize),
    ids: Vec<u32>,
    /// The same as [`Vector::straight`] finds them, and for some of the rows.
    groups: Vec<u32>,
    masked: Vec<u32>,
    key: Vec<u64>,
    row: Row,
    /// How many more rows it looks at before it gives up, if it only hopes to
    /// do without them, and whether it did.
    patience: Option<usize>,
    over: bool,
    /// Which row each one of the batch is joined to, and what is known of these.
    joined: Vec<u32>,
    kinds: Kinds,
}

/// The columns that something still reads of a group's row.
fn reread(plan: &Plan) -> BTreeSet<usize> {
    let mut read = BTreeSet::new();
    for b in plan.targets.iter().map(|t| &t.bound).chain(&plan.having).chain(plan.sort.iter().map(|k| &k.bound)).chain(&plan.group)
        .chain(plan.aggregates.iter().flat_map(|a| a.direct.iter())) { b.read_columns(plan.width,&mut read); }
    for w in &plan.windows { for b in w.expressions() { b.read_columns(plan.width,&mut read); } }
    read
}

/// The keys as columns of the table, if they are whole numbers, dates or texts and
/// nothing reads another column of a group's row.
fn named(plan: &Plan, table: &Table, keys: &[Input]) -> Option<Vec<(usize,Type)>> {
    let mut known = Vec::with_capacity(keys.len());
    for k in keys {
        let Input::Slot(n) = k else { return None; };
        let ty = table.columns.get(*n)?.ty;
        if !hashing::numbered(ty) && !matches!(ty,Type::Date | Type::Text | Type::Varchar) { return None; }
        known.push((*n,ty));
    }
    if known.is_empty() { return None; }
    reread(plan).iter().all(|n| known.iter().any(|k| k.0 == *n)).then_some(known)
}

impl<'s> Vector<'s> {
    /// None if the query has something that arrays can't do.
    pub fn of(engine: &Execution, scan: &'s parallel::Scan) -> Option<Vector<'s>> {
        let plan = scan.plan;
        if !scan.path.whole() || scan.path.reads().0.is_some() || plan.width != scan.table.columns.len()
            || scan.test.is_some() != plan.filter.is_some() { return None; }
        Vector::over(engine,plan,scan.shape,scan.table,scan.path.named(scan.table),scan.outer,None)
    }

    /// The same for a join.
    pub fn met(engine: &Execution, plan: &'s Plan, shape: Shape, outer: &'s [Value], meeting: &'s join::Meeting<'s>) -> Result<Option<Vector<'s>>,SqlError> {
        if plan.width != meeting.table.columns.len().saturating_add(meeting.width()) || !by_column::worth(engine,meeting.table) { return Ok(None); }
        let Some(mates) = Mates::of(engine,meeting)? else { return Ok(None); };
        let made = Vector::over(engine,plan,shape,meeting.table,meeting.wanted,outer,Some(mates));
        let Some(mut made) = made else { return Ok(None); };
        // Now it is clear which columns of the other side matter.
        let there = match &mut made.mates { Some(m) => m.fill(engine,plan.width,outer)?, None => false };
        Ok(there.then_some(made))
    }

    fn over(engine: &Execution, plan: &'s Plan, shape: Shape, table: &'s Table, wanted: &'s [bool], outer: &'s [Value], mates: Option<Mates<'s>>) -> Option<Vector<'s>> {
        let (width,mut mates) = (plan.width,mates);
        let [set] = plan.sets.as_slice() else { return None; };
        if shape.enough != usize::MAX || !plan.group_srfs.is_empty() || engine.work_budget.is_some() || !engine.missing.is_empty()
            || set.len() > KEYS || plan.aggregates.len() > first::WIDE || !by_column::worth(engine,table) { return None; }
        let mut keys = Vec::new();
        for i in set {
            let b = plan.group.get(*i)?;
            if let Some(m) = &mut mates { if m.key(b,outer,width) { continue; } }
            if b.ty == Type::Float8 { return None; }
            keys.push(Input::of(engine,b,outer,width,DEEP)?);
        }
        // It sees only one row of the group.
        if set.len() != plan.group.len() { return None; }
        let mut aggregates = Vec::new();
        for (of,spec) in plan.aggregates.iter().enumerate() {
            if !plain(spec) { return None; }
            let ty = spec.arg.as_ref().map_or(Type::Unknown,|b| b.ty);
            let work = match spec.func {
                AggFunc::Count if eval::unique(spec) => if matches!(ty,Type::Float8 | Type::Bpchar) { return None; } else { Work::Distinct },
                AggFunc::CountStar => Work::Rows,
                AggFunc::Count => Work::Count,
                AggFunc::Sum | AggFunc::Avg if by_column::number(ty) => Work::Sum,
                AggFunc::Sum | AggFunc::Avg if ty == Type::Float8 => Work::Float,
                AggFunc::FloatStats(op) if crate::stats::pair(op).is_none() => Work::Moments,
                AggFunc::Min if ty != Type::Bpchar => Work::Least,
                AggFunc::Max if ty != Type::Bpchar => Work::Most,
                AggFunc::Ordered(_) => Work::Values,
                AggFunc::BoolAnd if ty == Type::Bool => Work::Least,
                AggFunc::BoolOr if ty == Type::Bool => Work::Most,
                _ => return None,
            };
            let Some(b) = spec.arg.as_ref().filter(|_| work != Work::Rows) else {
                if work != Work::Rows { return None; }
                let input = match &spec.filter { Some(f) => Some(Input::Same(Type::Bool,0,1).filtered(engine,f,outer,width)?), None => None };
                aggregates.push(Aggregate { of,work,input,ty });
                continue;
            };
            // The branches of a CASE can have different scales. The sum has
            // the greatest of those that it has numbers of.
            let list = if work == Work::Sum && ty == Type::Numeric && spec.filter.is_none() { Input::apart(engine,b,outer,width,DEEP) } else { None };
            for input in match list.filter(|l| !l.is_empty()) { Some(list) => list, None => vec![Input::of(engine,b,outer,width,DEEP)?] } {
                let input = match &spec.filter { Some(f) => input.filtered(engine,f,outer,width)?, None => input };
                aggregates.push(Aggregate { of,work,input: Some(input),ty });
            }
        }
        let mut tests = Vec::new();
        let checks = mates.as_ref().map_or(&[][..],|m| m.checks());
        for t in access::terms(plan.filter.as_ref()).into_iter().chain(checks.iter().copied()) {
            if let Some(m) = &mut mates { if m.term(t,outer,width) { continue; } }
            tests.push(Test::of(engine,t,outer,width)?);
        }
        let mut slots = BTreeSet::new();
        for k in &keys { k.slots(&mut slots); }
        for t in &tests { t.slots(&mut slots); }
        for a in &aggregates { if let Some(input) = &a.input { input.slots(&mut slots); } }
        if let Some(m) = &mut mates {
            // Before a row's mate is known, only what its own columns tell can be tested.
            let (own,both) = tests.into_iter().partition(|t| m.apart(t));
            tests = own;
            m.later = both;
            slots.insert(m.asks());
            m.needs(&slots);
        }
        let arrays = Arrays::after(mates.as_ref().map_or(0,|m| m.start()),table,&slots);
        let after = |b: &Bound| matches!(b.kind,Kind::Agg(_)) || join::quiet(b);
        let first = shape.first.filter(|_| plan.having.is_none() && plan.sort.iter().all(|k| after(&k.bound)));
        let known = if mates.is_none() { named(plan,table,&keys) } else { None };
        let way = direct::way(table,&keys,mates.as_ref());
        Some(Vector { plan,table,outer,wanted,tests,keys,aggregates,arrays,mates,first,known,way })
    }

    /// How many keys tell the groups apart. What is grouped by of the other
    /// side of a join is one.
    fn wide(&self) -> usize { self.keys.len().saturating_add(usize::from(self.mates.as_ref().map_or(false,Mates::groups))) }

    /// Reads the table, or the part of it that the engine has, into `sink`.
    /// False if it has to be read in another way; then nothing has happened.
    pub fn run(&self, engine: &Execution, sink: &mut Sink, over: &dyn Fn() -> bool) -> Result<bool,SqlError> { self.read(engine,sink,over,None,None) }

    fn reader(&self, patience: Option<usize>) -> Reader {
        Reader { found: self.fresh(),tried: 0,missed: 0,large: (0,0),ids: Vec::new(),groups: Vec::new(),masked: Vec::new(),
            key: Vec::new(),row: Vec::new(),patience,over: false,joined: Vec::new(),kinds: Kinds::default() }
    }

    /// `run`, but if it has patience for so many rows, it returns false once
    /// it needs more of them, and nothing has happened then. It can also read
    /// only some twigs, and then others tell the statistics.
    fn read(&self, engine: &Execution, sink: &mut Sink, over: &dyn Fn() -> bool, patience: Option<usize>, some: Option<(&store::Twigs,&[usize])>) -> Result<bool,SqlError> {
        let db = engine.engine;
        let reader = RefCell::new(self.reader(patience));
        let learned = RefCell::default();
        let seen = std::cell::Cell::new(0i64);
        let saw = |rows: usize| seen.set(seen.get().saturating_add(i64::try_from(rows).unwrap_or(i64::MAX)));
        let mut whole = |whole: &store::Whole| -> Result<bool,SqlError> {
            // These may have been packed just now, which takes some time.
            db.check_cancel()?;
            if !self.stretch(engine,whole,&learned,&mut reader.try_borrow_mut().map_err(|_| scalar::bad())?.found)? { return Ok(false); }
            saw(whole.rows);
            Ok(true)
        };
        let visit = |batch: &mut store::Batch| {
            db.check_cancel()?;
            if over() { return Ok(false); }
            let mut reader = reader.try_borrow_mut().map_err(|_| scalar::bad())?;
            let rows = self.batch(engine,batch,&learned,&mut reader,sink)?;
            saw(rows);
            if let Some(left) = reader.patience {
                reader.patience = left.checked_sub(rows);
                reader.over |= reader.patience.is_none();
            }
            Ok(!reader.over)
        };
        let read = match some {
            Some((twigs,list)) => { twigs.batches(list,self.arrays.wanted(),visit)?; true }
            None => db.tx()?.stretches(self.table.oid,self.arrays.wanted(),patience.is_some(),&mut whole,visit)?,
        };
        let mut reader = reader.into_inner();
        reader.found.forget(engine);
        if !read || reader.over { return Ok(false); }
        let seen = seen.get();
        if some.is_none() {
            db.counters.scan(self.table.oid,None,crate::settings::micros().unwrap_or(0));
            db.counters.tuples(self.table.oid,None,seen,0);
        }
        sink.waiting = Some(reader.found);
        Ok(true)
    }

    /// Adds what the rows of the next part came to in `other`.
    pub fn join<'p>(&self, engine: &Execution, sink: &mut Sink<'p>, other: Sink<'p>) -> Result<(),SqlError> {
        let mut other = other;
        let mut next = other.waiting.take();
        if !other.filled {
            // The first groups stay arrays as long as they fit together.
            let Some(theirs) = next.take() else { return Ok(()); };
            let Some(mine) = &mut sink.waiting else { sink.waiting = Some(theirs); return Ok(()); };
            next = self.unite(engine,mine,theirs)?;
            if next.is_none() { return Ok(()); }
        }
        if let Some(mut mine) = sink.waiting.take() { self.flush(engine,&mut mine,sink)?; }
        if other.filled { sink.merge(engine,other)?; }
        sink.waiting = next;
        Ok(())
    }

    /// Hands the groups that still wait over to `sink`, or those of them that
    /// can be among the first of the result.
    pub fn settle(&self, engine: &Execution, sink: &mut Sink) -> Result<(),SqlError> {
        let Some(mut found) = sink.waiting.take() else { return Ok(()); };
        let chosen = if sink.filled { None } else { self.chosen(&found) };
        self.hand(engine,&mut found,chosen,sink)
    }

    /// Which groups can be among the first in the order of the sort's first
    /// key, if that's a count or a sum. Where many are equal there, the next
    /// keys decide as far as they are what the groups are named by. None if
    /// all have to be asked.
    fn chosen(&self, found: &Found) -> Option<Vec<bool>> {
        // The first total is that of the rows that don't count.
        let all: Vec<usize> = (1..=found.firsts.len()).collect();
        let order = self.order(&all,&mut self.aggregates.iter().zip(&found.totals))?;
        let next = self.next();
        let by = |a: usize,b: usize| compared(found,&next,a,b);
        self.cut(&order,if next.is_empty() { None } else { Some(&by) })
    }

    /// The groups' numbers for the first key of the sort, turned so that the
    /// least is the first. The groups are those whose totals are at `places`.
    fn order<'a>(&self, places: &[usize], all: &mut dyn Iterator<Item = (&'a Aggregate,&'a Totals)>) -> Option<Vec<i64>> {
        let (count,key) = (self.first?,self.plan.sort.first()?);
        if count == 0 || places.len() < count.saturating_mul(4).max(MANY) { return None; }
        let Kind::Agg(of) = &key.bound.kind else { return None; };
        let mut order = None;
        for (a,totals) in all {
            // All totals must have a value, so that none of the groups that
            // are left out would have made one fail.
            let mut values = Vec::with_capacity(places.len());
            let mut missing = false;
            match totals {
                Totals::Count(v) => for n in places { values.push(*v.get(*n)?); },
                Totals::Sum(v,_) => for n in places {
                    let (sum,rows) = v.get(*n);
                    values.push(i64::try_from(sum).ok()?);
                    missing |= rows == 0;
                },
                Totals::Whole(..) | Totals::Real(_) | Totals::Word(_) | Totals::Float(_) => {}
                _ => return None,
            }
            if a.of != *of { continue; }
            // Several of them make one sum, and only without a NULL is it in this order.
            if order.is_some() { return None; }
            match (totals,self.plan.aggregates.get(a.of)?.func) {
                (Totals::Count(_),AggFunc::Count | AggFunc::CountStar) => {}
                (Totals::Sum(..),AggFunc::Sum) if !missing => {}
                _ => return None,
            }
            order = Some(values);
        }
        let mut order = order?;
        // The bits the other way round are the numbers in the opposite order.
        if key.descending { for x in &mut order { *x = !*x; } }
        Some(order)
    }

    /// Which of the groups with these numbers can be among the first.
    /// `next` compares two that have the same.
    fn cut(&self, order: &[i64], next: Option<&dyn Fn(usize,usize) -> Ordering>) -> Option<Vec<bool>> {
        let mut sorted = order.to_vec();
        let last = self.first?.saturating_sub(1);
        if last >= sorted.len() { return None; }
        sorted.select_nth_unstable(last);
        let bound = *sorted.get(last)?;
        let mut out = Vec::with_capacity(order.len());
        for x in order { out.push(*x <= bound); }
        let less = order.iter().filter(|x| **x < bound).count();
        let mut same = Vec::new();
        for (n,x) in order.iter().enumerate() { if *x == bound { same.push(n); } }
        let last = last.saturating_sub(less);
        let Some(next) = next.filter(|_| same.len() > last.saturating_add(1)) else { return Some(out); };
        let (_,pivot,rest) = same.select_nth_unstable_by(last,|a,b| next(*a,*b));
        for n in rest { if next(*n,*pivot) == Ordering::Greater { if let Some(o) = out.get_mut(*n) { *o = false; } } }
        Some(out)
    }

    /// The sort's keys after the first one, up to the first that isn't one of
    /// the columns that name a group.
    fn next(&self) -> Vec<Next> {
        let mut out = Vec::new();
        for k in self.plan.sort.iter().skip(1) {
            let Kind::Column(n) = &k.bound.kind else { break; };
            let Some(at) = self.known.iter().flatten().position(|(slot,_)| slot == n) else { break; };
            let Some((_,ty)) = self.known.iter().flatten().nth(at) else { break; };
            // Texts compare by bytes, all others as their numbers do.
            out.push(Next { at,text: matches!(ty,Type::Text | Type::Varchar),descending: k.descending,nulls_first: k.nulls_first });
        }
        out
    }

    /// Adds the groups of rows that come after those of `all`. Returns them
    /// if they don't fit together, and then nothing has happened.
    fn unite(&self, engine: &Execution, all: &mut Found, more: Found) -> Result<Option<Found>,SqlError> {
        let wide = self.wide().saturating_add(1);
        // Each thread numbers the mates' keys in its own way.
        if wide < 2 || self.mates.as_ref().map_or(false,Mates::groups) || !all.totals.iter().zip(&more.totals).all(|(a,b)| a.unites(b))
            || all.scales.iter().zip(&more.scales).any(|(a,b)| a.is_some() && b.is_some() && a != b) { return Ok(Some(more)); }
        let mut more = more;
        for (a,b) in all.scales.iter_mut().zip(&more.scales) { if a.is_none() { *a = *b; } }
        more.forget(engine);
        let mut places = Vec::with_capacity(more.firsts.len());
        let mut key = Vec::with_capacity(wide);
        for (numbers,(name,row)) in more.keys.chunks_exact(wide).zip(std::mem::take(&mut more.firsts)) {
            engine.engine.check_cancel()?;
            key.clear();
            key.extend_from_slice(numbers);
            let nulls = key.first().copied().unwrap_or(0);
            // Each has its own numbers for the texts.
            for (at,((x,mine),theirs)) in key.iter_mut().skip(1).zip(&mut all.names).zip(&more.names).enumerate() {
                if theirs.count() != 0 && !nth(nulls,at) { *x = mine.place(&all.seed,theirs.word(*x as usize)) as u64; }
            }
            let near = all.near(&key);
            let (known,hash) = all.find(near,&key);
            places.push(match known {
                Some(g) => {
                    engine.engine.memory.sub(self.weight(&name,&row).saturating_add(self.spelt(numbers,&more.names)));
                    g
                }
                None => {
                    let g = all.begin(name,row,&key,hash)?;
                    all.settle(near,&key,g);
                    g
                }
            });
        }
        for ((a,mine),theirs) in self.aggregates.iter().zip(&mut all.totals).zip(more.totals) { mine.unite(theirs,&places,a.work == Work::Most)?; }
        Ok(None)
    }

    /// The bytes that a group takes.
    fn weight(&self, key: &[u8], row: &[Value]) -> usize {
        match &self.known {
            // It has its row and its key later.
            Some(known) => weight(&[],&[],self.aggregates.len()).saturating_add(known.len().saturating_mul(9))
                .saturating_add(self.plan.width.saturating_add(self.outer.len()).saturating_mul(std::mem::size_of::<Value>())),
            None => weight(key,row,self.aggregates.len()),
        }
    }

    /// The bytes that the texts among the key's `numbers` take in the group's
    /// row and key, if both are made later.
    fn spelt(&self, numbers: &[u64], names: &[Names]) -> usize {
        let mut bytes = 0usize;
        for (at,((_,ty),x)) in self.known.iter().flatten().zip(numbers.iter().skip(1)).enumerate() {
            if !matches!(ty,Type::Text | Type::Varchar) { continue; }
            if let Some(names) = names.get(at) { bytes = bytes.saturating_add(names.word(*x as usize).len().saturating_mul(2)); }
        }
        bytes
    }

    /// The key and the row of group `n`, if its numbers say all of it.
    fn made(&self, found: &Found, n: usize) -> Result<Option<(Vec<u8>,Row)>,SqlError> {
        let Some(known) = &self.known else { return Ok(None); };
        let wide = known.len().saturating_add(1);
        let start = n.saturating_mul(wide);
        let numbers = found.keys.get(start..start.saturating_add(wide)).ok_or_else(scalar::bad)?;
        let nulls = numbers.first().copied().unwrap_or(0);
        let mut row = vec![Value::Null; self.plan.width];
        let mut key = Vec::with_capacity(known.len().saturating_mul(9));
        for (at,((slot,ty),x)) in known.iter().zip(numbers.iter().skip(1)).enumerate() {
            let value = if nth(nulls,at) { Value::Null } else if matches!(ty,Type::Text | Type::Varchar) {
                Value::Text(String::from_utf8(found.names.get(at).ok_or_else(scalar::bad)?.word(*x as usize).to_vec()).map_err(|_| scalar::bad())?)
            } else { columns::value(*ty,0,*x as i64).ok_or_else(scalar::bad)? };
            catalog::encode_key_part(&value,&mut key);
            if let Some(cell) = row.get_mut(*slot) { *cell = value; }
        }
        row.extend_from_slice(self.outer);
        Ok(Some((key,row)))
    }

    fn fresh(&self) -> Found {
        let mut found = Found { seed: Seed::new(),slots: Slots::default(),keys: Vec::new(),names: Vec::new(),dense: Vec::new(),strays: false,recent: Vec::new(),texts: Vec::new(),direct: Vec::new(),
            firsts: Vec::new(),totals: self.aggregates.iter().map(Totals::of).collect(),scales: Vec::new() };
        found.names.resize_with(self.wide(),Names::default);
        found.scales.resize(self.wide().saturating_add(self.aggregates.len()),None);
        // Without keys there is one group, whatever the rows are.
        if self.wide() == 0 {
            for t in &mut found.totals { t.grow(); }
            found.firsts.push((Vec::new(),Vec::new()));
        }
        found
    }

    /// Returns how many rows the batch has.
    fn batch(&self, engine: &Execution, batch: &mut store::Batch, learned: &RefCell<Learned>, reader: &mut Reader, sink: &mut Sink) -> Result<usize,SqlError> {
        let count = batch.count();
        if batch.divides() {
            if reader.large.1 < MISSES || reader.large.1.saturating_mul(2) < reader.large.0 {
                reader.large.0 = reader.large.0.saturating_add(1);
                if self.told(engine,batch,learned,reader,sink,&mut Vec::new())? { return Ok(count); }
                if reader.patience.is_some() { reader.over = true; return Ok(count); }
                reader.large.1 = reader.large.1.saturating_add(1);
            }
            // One row that needs a closer look shouldn't cost all others the same.
            batch.apart(|batch| { self.batch(engine,batch,learned,reader,sink)?; Ok(true) })?;
            return Ok(count);
        }
        let mut keep = Vec::new();
        if reader.missed < MISSES || reader.missed.saturating_mul(2) < reader.tried {
            reader.tried = reader.tried.saturating_add(1);
            if self.told(engine,batch,learned,reader,sink,&mut keep)? { return Ok(count); }
            if reader.patience.is_some() { reader.over = true; return Ok(count); }
            reader.missed = reader.missed.saturating_add(1);
        } else {
            keep.resize(count,true);
        }
        self.flush(engine,&mut reader.found,sink)?;
        for (n,keep) in keep.iter().enumerate() {
            if !*keep { continue; }
            batch.row(n,self.wanted,&mut reader.row)?;
            self.table.complete(&mut reader.row);
            if let Some(m) = &self.mates {
                let Some(mut row) = m.find(&reader.row).map(|mate| m.joined(&reader.row,mate,self.plan.width)) else { continue; };
                if m.passes(engine,&row)? { sink.take(engine,self.outer,&mut row)?; }
                continue;
            }
            sink.take(engine,self.outer,&mut reader.row)?;
        }
        Ok(keep.len())
    }

    /// Adds the rows of the batch to their groups. False if it can't, and then
    /// `keep` has the rows that somebody has to look at.
    fn told(&self, engine: &Execution, batch: &mut store::Batch, learned: &RefCell<Learned>, reader: &mut Reader, sink: &mut Sink, keep: &mut Vec<bool>) -> Result<bool,SqlError> {
        let mut from = self.arrays.load(batch,learned)?;
        let mut bits = Bits::all(from.rows);
        let sure = by_column::every(&self.tests,engine,&from,&mut bits);
        let count = bits.count();
        if count == 0 { return Ok(true); }
        if sure && self.mates.is_none() && self.keys.is_empty() && self.aggregates.iter().all(|a| a.input.is_none()) {
            // Nobody asks for more of the rows than how many there are.
            for totals in &mut reader.found.totals {
                if let Totals::Count(t) = totals { if let Some(t) = t.get_mut(1) { *t = t.wrapping_add(i64::try_from(count).unwrap_or(i64::MAX)); } }
            }
            return Ok(true);
        }
        if sure && count == from.rows && self.mates.is_none() && self.keys.is_empty() && self.swept(&mut reader.found,&from) { return Ok(true); }
        let done = sure && {
            let mut left = from.pick(&bits);
            if self.way.is_some() && self.straight(engine,batch,learned,&from,&bits,&left,reader)? { return Ok(true); }
            let met = self.mates.as_ref().map_or(true,|m| m.meet(engine,self.plan.width,self.outer,&mut from,&mut left,&mut reader.joined,&mut reader.kinds));
            met && (self.mates.is_some() && !left.iter().any(|k| *k) || self.add(engine,batch,&from,&left,reader,sink)?)
        };
        if !done { *keep = bits.list(); }
        Ok(done)
    }

    /// Adds the rows in `keep` to their groups. False if it can't, and then
    /// nothing has happened to them.
    fn add(&self, engine: &Execution, batch: &mut store::Batch, from: &Loaded, keep: &[bool], reader: &mut Reader, sink: &mut Sink) -> Result<bool,SqlError> {
        let mut keys = Vec::with_capacity(self.keys.len());
        for k in &self.keys {
            match k.values(engine,from,keep) { Some(c) if !matches!(c.data,Data::Float(_)) => keys.push(c), _ => return Ok(false) }
        }
        if let Some(m) = self.mates.as_ref().filter(|m| m.groups()) {
            keys.push(Arc::new(reader.kinds.column()));
        }
        let mut inputs = Vec::with_capacity(self.aggregates.len());
        for (at,(a,totals)) in self.aggregates.iter().zip(&reader.found.totals).enumerate() {
            let Some(input) = &a.input else { inputs.push(None); continue; };
            if self.keys.is_empty() && self.mates.is_none() && idle(a,totals,reader.found.scales.get(at).copied().flatten(),from) { inputs.push(None); continue; }
            match input.values(engine,from,keep) { Some(c) if totals.takes(&c) => inputs.push(Some(c)), _ => return Ok(false) }
        }
        // The numbers so far may have another scale that these fit as well.
        for (c,had) in keys.iter_mut().map(Some).chain(inputs.iter_mut().map(|c| c.as_mut())).zip(&reader.found.scales) {
            let (Some(c),Some(had)) = (c,had) else { continue; };
            if c.scale == *had || c.ty != Type::Numeric { continue; }
            let made = c.at(*had).flatten();
            if let Some(made) = made { *c = Arc::new(made); }
        }
        // Counting doesn't care.
        let counts = self.aggregates.iter().map(|a| matches!(a.work,Work::Rows | Work::Count));
        let scales: Vec<Option<u32>> = keys.iter().map(Some).chain(inputs.iter().zip(counts).map(|(c,counts)| c.as_ref().filter(|_| !counts)))
            .map(|c| c.filter(|c| c.ty != Type::Unknown).map(|c| c.scale)).collect();
        if reader.found.scales.iter().zip(&scales).any(|(a,b)| a.is_some() && b.is_some() && a != b) {
            if reader.patience.is_some() { reader.over = true; return Ok(true); }
            // Rare enough, one hopes, for not converting anything.
            self.flush(engine,&mut reader.found,sink)?;
            reader.missed = reader.missed.saturating_add(1);
        }
        for (a,b) in reader.found.scales.iter_mut().zip(scales) { if a.is_none() { *a = b; } }
        for (a,input) in self.aggregates.iter().zip(&inputs) {
            if let (Work::Values,Some(c)) = (a.work,input) {
                engine.hold(usize::try_from(c.count(keep)).unwrap_or(0).saturating_mul(std::mem::size_of::<f64>()))?;
            }
        }
        // One group needs no list of groups, unless its values are looked at one by one.
        if keys.is_empty() { reader.ids.clear(); } else { self.places(engine,&mut |n,row| batch.row(n,self.wanted,row).map(|_| ()),from,&keys,keep,reader)?; }
        for ((a,input),totals) in self.aggregates.iter().zip(&inputs).zip(reader.found.totals.iter_mut()) {
            let most = a.work == Work::Most;
            match input {
                Some(c) => if !keys.is_empty() || !totals.sweep(c,keep,most)? {
                    if reader.ids.is_empty() { for k in keep { reader.ids.push(u32::from(*k)); } }
                    engine.hold(totals.add(c,&reader.ids,most)?)?;
                },
                // Or nothing in these rows changes it.
                None => if let Totals::Count(totals) = totals {
                    if keys.is_empty() {
                        let count = i64::try_from(keep.iter().filter(|k| **k).count()).unwrap_or(i64::MAX);
                        if let Some(t) = totals.get_mut(1) { *t = t.wrapping_add(count); }
                        continue;
                    }
                    for g in &reader.ids { if let Some(t) = totals.get_mut(*g as usize) { *t = t.wrapping_add(1); } }
                },
            }
        }
        Ok(true)
    }

    /// Finds the group of each row for `reader.ids`, 0 for those that aren't
    /// in `keep`. `whole` writes the row with a number, for a new group.
    fn places(&self, engine: &Execution, whole: &mut Fetch, from: &Loaded, keys: &[Arc<Column>], keep: &[bool], reader: &mut Reader) -> Result<(),SqlError> {
        reader.ids.clear();
        // Most rows have one number whose group was seen before.
        let alone = match keys { [c] if c.ty != Type::Unknown => c.units().map(|v| (v,c.has_gaps().then_some(c))), _ => None };
        // Or one text from a list that many rows share.
        let listed = match keys { [c] => match &c.data { Data::Words(w) => w.shared().map(|list| (c,w,list)), _ => None }, _ => None };
        let table = listed.as_ref().map(|(_,_,list)| {
            let at = reader.found.texts.iter().position(|t| Arc::ptr_eq(&t.0,list.line()));
            if at.is_none() && reader.found.texts.len() >= LISTS { reader.found.texts.clear(); }
            let at = at.unwrap_or(reader.found.texts.len());
            if at >= reader.found.texts.len() { reader.found.texts.push((list.line().clone(),Vec::new())); }
            if let Some(t) = reader.found.texts.get_mut(at) { if t.1.len() < list.words().len() { t.1.resize(list.words().len(),0); } }
            at
        });
        if let (Some((c,words,_)),Some((_,groups))) = (&listed,table.and_then(|at| reader.found.texts.get(at))) {
            for (k,place) in keep.iter().zip(words.places()) { reader.ids.push(if *k { groups.get(*place as usize).copied().unwrap_or(0) } else { 0 }); }
            if c.has_gaps() { for (n,id) in reader.ids.iter_mut().enumerate() { if !c.there(n) { *id = 0; } } }
        } else if let Some((v,gaps)) = &alone {
            let dense = reader.found.dense.as_slice();
            for (k,x) in keep.iter().zip(*v) { reader.ids.push(if *k { dense.get(x.wrapping_add(BEFORE) as usize).copied().unwrap_or(0) } else { 0 }); }
            if let Some(c) = gaps { for (n,id) in reader.ids.iter_mut().enumerate() { if !c.there(n) { *id = 0; } } }
        } else { reader.ids.resize(keep.len(),0); }
        // The number of each word among all that were seen, once it's needed.
        let mut names: Vec<Vec<u64>> = Vec::with_capacity(keys.len());
        for c in keys { names.push(match &c.data { Data::Words(w) if listed.is_none() => vec![u64::MAX; w.len()], _ => Vec::new() }); }
        for (n,k) in keep.iter().enumerate() {
            if !*k || reader.ids.get(n).map_or(false,|g| *g != 0) { continue; }
            // An earlier row may have brought its group since.
            if let (Some((c,words,_)),Some(at)) = (&listed,table) {
                if c.there(n) {
                    let place = words.places().get(n).copied().unwrap_or(0) as usize;
                    let known = reader.found.texts.get(at).and_then(|t| t.1.get(place)).copied().unwrap_or(0);
                    if known != 0 { if let Some(id) = reader.ids.get_mut(n) { *id = known; } continue; }
                }
            }
            if let Some((v,gaps)) = &alone {
                let at = v.get(n).copied().unwrap_or(0).wrapping_add(BEFORE) as usize;
                let g = reader.found.dense.get(at).copied().unwrap_or(0);
                if g != 0 && gaps.map_or(true,|c| c.there(n)) { if let Some(id) = reader.ids.get_mut(n) { *id = g; } continue; }
                if let Some((x,g)) = reader.found.recent.get(near(v.get(n).copied().unwrap_or(0))) {
                    if *g != 0 && Some(x) == v.get(n) && gaps.map_or(true,|c| c.there(n)) { if let Some(id) = reader.ids.get_mut(n) { *id = *g; } continue; }
                }
            }
            reader.key.clear();
            reader.key.push(0);
            let mut nulls = 0u64;
            for (at,((c,names),all)) in keys.iter().zip(names.iter_mut()).zip(reader.found.names.iter_mut()).enumerate() {
                if !c.there(n) || c.ty == Type::Unknown { nulls |= 1u64 << at; reader.key.push(0); continue; }
                reader.key.push(match &c.data {
                    Data::Whole(v) | Data::Loose(v,_) => v.get(n).copied().unwrap_or(0) as u64,
                    Data::Words(words) => {
                        let place = words.places().get(n).copied().unwrap_or(0) as usize;
                        if listed.is_some() { all.place(&reader.found.seed,words.word(place)) as u64 } else { match names.get_mut(place) {
                            Some(name) => {
                                if *name == u64::MAX { *name = all.place(&reader.found.seed,words.word(place)) as u64; }
                                *name
                            }
                            None => return Err(scalar::bad()),
                        } }
                    }
                    Data::Float(_) => return Err(scalar::bad()),
                });
            }
            if let Some(first) = reader.key.first_mut() { *first = nulls; }
            let dense = reader.found.near(&reader.key);
            let (known,hash) = reader.found.find(dense,&reader.key);
            let g = match known {
                Some(g) => g,
                None => self.group(engine,whole,from.row(n),n,hash,reader)?,
            };
            reader.found.settle(dense,&reader.key,g);
            if dense.is_some() {} else if let (true,[0,x]) = (alone.is_some() && reader.found.firsts.len() <= RECENT,reader.key.as_slice()) {
                let x = *x as i64;
                if reader.found.recent.is_empty() { reader.found.recent.resize(RECENT,(0,0)); }
                if let Some(slot) = reader.found.recent.get_mut(near(x)) { *slot = (x,g); }
            }
            if let (Some((c,words,_)),Some(at)) = (&listed,table) {
                let place = words.places().get(n).copied().unwrap_or(0) as usize;
                if let Some(known) = reader.found.texts.get_mut(at).filter(|_| c.there(n)).and_then(|t| t.1.get_mut(place)) { *known = g; }
            }
            if let Some(id) = reader.ids.get_mut(n) { *id = g; }
        }
        Ok(())
    }

    /// Adds the group of row `at` of the batch, whose key `reader` has. It is
    /// row `n` of those that are left.
    fn group(&self, engine: &Execution, whole: &mut Fetch, at: usize, n: usize, hash: Option<u64>, reader: &mut Reader) -> Result<u32,SqlError> {
        if self.known.is_some() {
            engine.hold(self.weight(&[],&[]).saturating_add(self.spelt(&reader.key,&reader.found.names)))?;
            return reader.found.begin(Vec::new(),Vec::new(),&reader.key,hash);
        }
        let mut row = Vec::new();
        whole(at,&mut row)?;
        self.table.complete(&mut row);
        if let Some(m) = &self.mates { row = m.joined(&row,reader.joined.get(n).copied().ok_or_else(scalar::bad)?,self.plan.width); }
        row.extend_from_slice(self.outer);
        let mut key = Vec::new();
        for i in self.plan.sets.first().into_iter().flatten() {
            let b = self.plan.group.get(*i).ok_or_else(scalar::bad)?;
            catalog::encode_key_part(&eval(engine,b,&row,&[])?,&mut key);
        }
        engine.hold(self.weight(&key,&row))?;
        reader.found.begin(key,row,&reader.key,hash)
    }

    /// Hands all groups over to `sink` and begins anew.
    fn flush(&self, engine: &Execution, found: &mut Found, sink: &mut Sink) -> Result<(),SqlError> {
        self.hand(engine,found,None,sink)
    }

    /// Does that for the groups in `chosen` and forgets the others.
    fn hand(&self, engine: &Execution, found: &mut Found, chosen: Option<Vec<bool>>, sink: &mut Sink) -> Result<(),SqlError> {
        if found.scales.iter().all(|s| s.is_none()) && found.firsts.iter().all(|f| f.0.is_empty()) && self.idle(found) { return Ok(()); }
        let mut old = std::mem::replace(found,self.fresh());
        old.forget(engine);
        for (n,(key,row)) in std::mem::take(&mut old.firsts).into_iter().enumerate() {
            engine.engine.check_cancel()?;
            if chosen.as_ref().map_or(false,|c| c.get(n) == Some(&false)) { continue; }
            let (key,row) = match self.made(&old,n)? { Some(made) => made, None => (key,row) };
            let mut states: Vec<AggState> = Vec::with_capacity(self.plan.aggregates.len());
            for (at,(a,totals)) in self.aggregates.iter().zip(old.totals.iter_mut()).enumerate() {
                let spec = self.plan.aggregates.get(a.of).ok_or_else(scalar::bad)?;
                let scale = old.scales.get(self.wide().saturating_add(at)).copied().flatten().unwrap_or(0);
                let state = AggState::of_total(spec,totals.total(engine,n.saturating_add(1),a.ty,scale)?)?;
                match states.get_mut(a.of) { Some(all) => all.merge(spec,&state)?, None => states.push(state) }
            }
            sink.adopt(engine,key,Group { extras: Vec::new(),row,states })?;
        }
        Ok(())
    }

    /// Whether no row was added since the last time.
    fn idle(&self, found: &Found) -> bool {
        self.wide() == 0 && found.totals.iter().all(|t| matches!(t,Totals::Count(v) if v.iter().all(|n| *n == 0)))
            || self.wide() != 0 && found.firsts.is_empty()
    }
}

/// A key of a sort that is one of the keys of the groups.
struct Next {
    /// Which one.
    at: usize,
    text: bool,
    descending: bool,
    nulls_first: bool,
}

/// How two groups compare by some of their keys.
fn compared(found: &Found, by: &[Next], a: usize, b: usize) -> Ordering {
    let wide = found.names.len().saturating_add(1);
    let number = |g: usize,at: usize| found.keys.get(g.saturating_mul(wide).saturating_add(at)).copied().unwrap_or(0);
    for k in by {
        let at = k.at.saturating_add(1);
        let (x,y) = (number(a,at),number(b,at));
        let order = match (nth(number(a,0),k.at),nth(number(b,0),k.at)) {
            (true,true) => Ordering::Equal,
            (true,false) => if k.nulls_first { Ordering::Less } else { Ordering::Greater },
            (false,true) => if k.nulls_first { Ordering::Greater } else { Ordering::Less },
            (false,false) => {
                let order = match found.names.get(k.at) {
                    Some(names) if k.text => names.word(x as usize).cmp(names.word(y as usize)),
                    _ => (x as i64).cmp(&(y as i64)),
                };
                if k.descending { order.reverse() } else { order }
            }
        };
        if order != Ordering::Equal { return order; }
    }
    Ordering::Equal
}

/// Whether bit `n` is set.
fn nth(bits: u64, n: usize) -> bool { u32::try_from(n).ok().and_then(|n| bits.checked_shr(n)).map_or(false,|b| b & 1 != 0) }

/// The number of the group that is the `n`th.
fn numbered(n: usize) -> Result<u32,SqlError> {
    u32::try_from(n.saturating_add(1)).map_err(|_| SqlError::new("54000","too many groups".to_string()))
}

impl Found {
    /// Where the group of a number that is the only key is in `dense`, or would be.
    fn near(&self, key: &[u64]) -> Option<usize> {
        let [0,x] = key else { return None; };
        (*x as i64).checked_add(BEFORE).and_then(|x| usize::try_from(x).ok()).filter(|x| *x < DENSE.max(self.firsts.len().saturating_mul(HOLES)))
    }

    /// The group of a key whose place `near` gave, and the key's hash if that was needed.
    fn find(&mut self, near: Option<usize>, key: &[u64]) -> (Option<u32>,Option<u64>) {
        if let Some(x) = near {
            let g = self.dense.get(x).copied().unwrap_or(0);
            if g != 0 { return (Some(g),None); }
            // All such numbers are there.
            if !self.strays { return (None,None); }
        }
        // Those that came without a hash get one now.
        for old in self.keys.chunks_exact(key.len().max(1)).skip(self.slots.len()) {
            let mut hash = self.seed.start();
            for k in old { hash = self.seed.add(hash,*k); }
            self.slots.add(hash);
        }
        let mut hash = self.seed.start();
        for k in key { hash = self.seed.add(hash,*k); }
        (self.held(hash,key),Some(hash))
    }

    /// Notes the group of a key in the place that `near` gave.
    fn settle(&mut self, near: Option<usize>, key: &[u64], g: u32) {
        let Some(x) = near else { self.strays |= matches!(key,[0,_]); return; };
        if self.dense.len() <= x { self.dense.resize(x.saturating_add(1),0); }
        if let Some(slot) = self.dense.get_mut(x) { *slot = g; }
    }

    /// Adds a group without any rows. Returns its number.
    fn begin(&mut self, key: Vec<u8>, row: Row, numbers: &[u64], hash: Option<u64>) -> Result<u32,SqlError> {
        let n = self.firsts.len();
        self.firsts.push((key,row));
        self.keys.extend_from_slice(numbers);
        for t in &mut self.totals { t.grow(); }
        // Without it, `find` makes up for it.
        if let Some(hash) = hash { if self.slots.len() == n { self.slots.add(hash); } }
        numbered(n)
    }

    fn held(&self, hash: u64, key: &[u64]) -> Option<u32> {
        let mut from = hash as usize;
        while let Some(n) = self.slots.next(hash,&mut from) {
            let start = n.checked_mul(key.len())?;
            if self.keys.get(start..start.checked_add(key.len())?) == Some(key) { return u32::try_from(n.checked_add(1)?).ok(); }
        }
        None
    }
}
