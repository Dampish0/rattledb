//! Queries that need nothing but numbers of packed columns, as a
//! [`columns::sweep::Sweep`]: comparisons with constants, groups told by one
//! column, and totals of columns or of products of two.
//!
//! The sweep knows no groups, only the numbers of the column that tells them.
//! What these mean, an expression over the column or the other side of a join,
//! is found out once for each number at the end, as if the numbers were rows.
//! Twigs whose columns aren't packed, or don't fit, are read as before.
use super::*;
use super::hands;
use columns::sweep::{Add, Amount, Moments, Outcome, Sweep};
use columns::sweep;
use columns::{Maker, Packed};
use store::{Hints, Whole};

/// The numbers of the groups, or those that are counted once, are this far
/// from one another at the most.
const SPAN: usize = 1 << 18;

/// The first twigs that say which types and scales the columns have.
const SAMPLES: usize = 4;

/// A sweep and what the engine has to know of its totals.
struct Drawn {
    sweep: Sweep,
    /// The scale of the numbers of each [`Add`], if it matters.
    scales: Vec<Option<u32>>,
    /// Which aggregate has each total. The others have nothing of their own.
    owners: Vec<usize>,
}

/// An amount, the scale of its numbers, and the rows that it's for.
struct Drawing { amount: Amount, scale: Option<u32>, mask: Option<Vec<Vec<sweep::Check>>>, rest: Option<i64> }

impl<'s> Vector<'s> {
    /// Reads the table by a sweep into `sink`, with other threads if it is
    /// worth that. False if it has to be read in another way; then nothing has happened.
    pub fn sweep(&self, engine: &Execution, sink: &mut Sink) -> Result<bool,SqlError> {
        if !self.sweeps() { return Ok(false); }
        let db = engine.engine;
        let Some(twigs) = db.tx()?.twigs(self.table.oid)? else { return Ok(false); };
        let mut hints = Hints::default();
        let mut first = None;
        for n in 0..twigs.len().min(SAMPLES) {
            db.check_cancel()?;
            first = twigs.whole(n,self.arrays.wanted(),&mut hints);
            if first.is_some() { break; }
        }
        let Some(first) = first else { return Ok(false); };
        let extra = parallel::helpers(engine,self.table,None);
        let Some(drawn) = self.drawn(&first,extra != 0) else { return Ok(false); };
        drop(first);
        let crew = parallel::Crew::hired(extra,db.settings.whole("max_parallel_workers"));
        let Drawn { sweep,scales,owners } = drawn;
        let Some((sweep,parts)) = hands::all(engine,sweep,twigs.clone(),self.arrays.wanted(),crew.size())? else { return Ok(false); };
        drop(crew);
        let (mut left,mut rows,mut meters,mut all) = (Vec::new(),0usize,Vec::new(),None::<columns::sweep::Swept>);
        for part in parts {
            let (swept,more,meter) = part.apart(&mut left);
            rows = rows.saturating_add(more);
            meters.push(meter);
            match &mut all { Some(all) => if !all.unite(&sweep,swept) { return Ok(false); }, None => all = Some(swept) }
        }
        let Some(swept) = all else { return Ok(false); };
        // Totals of one thread are those of the rows in their order.
        if extra == 0 && !left.is_empty() && self.aggregates.iter().any(|a| a.work == Work::Moments) { return Ok(false); }
        let Some(found) = self.meant(engine,&sweep,swept.finish(&sweep),&scales,&owners,left.is_empty() && !sink.filled && sink.waiting.is_none())? else { return Ok(false); };
        drop(meters);
        let mut next = Some(found);
        if !left.is_empty() {
            left.sort();
            self.read(engine,sink,&|| false,None,Some((&twigs,&left)))?;
            for n in &left { rows = rows.saturating_add(twigs.rows(*n)); }
            if let (Some(mine),Some(found)) = (&mut sink.waiting,next.take()) { next = self.unite(engine,mine,found)?; }
        }
        db.counters.scan(self.table.oid,None,crate::settings::micros().unwrap_or(0));
        db.counters.tuples(self.table.oid,None,i64::try_from(rows).unwrap_or(i64::MAX),0);
        if let Some(next) = next {
            if let Some(mut mine) = sink.waiting.take() { self.flush(engine,&mut mine,sink)?; }
            sink.waiting = Some(next);
        }
        Ok(true)
    }

    /// Whether the numbers of one column say all of a group's row that anybody reads.
    fn sweeps(&self) -> bool {
        let simple = self.mates.as_ref().map_or(true,|m| m.simple());
        if !simple || !self.tests.iter().all(|t| t.harmless()) { return false; }
        if self.mates.is_none() && self.keys.is_empty() { return true; }
        let Some(way) = self.telling() else { return false; };
        self.known.is_some() || reread(self.plan).iter().all(|n| *n == way || self.mates.as_ref().map_or(false,|m| m.theirs(*n)))
    }

    /// The column whose number says which group a row is in, or whether it is in the only one.
    fn telling(&self) -> Option<usize> {
        match &self.mates { Some(m) if self.wide() == 0 => Some(m.asks()), _ => self.way }
    }

    fn drawn(&self, first: &Whole, helped: bool) -> Option<Drawn> {
        let column = |slot: usize| self.arrays.place(slot).and_then(|n| first.columns.get(n).map(|p| (n,&**p)));
        let way = match self.telling() { Some(slot) => Some(column(slot).filter(|(_,p)| p.numbers() && p.ty() != Type::Numeric)?.0), None => None };
        let (mut adds,mut scales,mut owners) = (Vec::new(),Vec::new(),Vec::new());
        let mut before: Option<(usize,Drawing,Work)> = None;
        for (at,a) in self.aggregates.iter().enumerate() {
            let d = match &a.input {
                None => Drawing { amount: Amount::Same(1),scale: None,mask: None,rest: None },
                Some(input) => drawing(a,input,&column)?,
            };
            // Two branches of one CASE, of which the second has the same
            // number for all of the other rows.
            if let (Some((_,had,Work::Sum)),Some(last)) = (&before,at.checked_sub(1)) {
                let other = self.aggregates.get(last).map_or(false,|b| b.of == a.of);
                if let (true,Some([first]),Some([same,rest]),Amount::Same(x)) = (other,had.mask.as_deref(),d.mask.as_deref(),d.amount) {
                    if rest.is_empty() && had.rest.is_none() && had.scale == d.scale && first.len() == same.len() {
                        if let Some(Add { rest,.. }) = adds.last_mut() { *rest = Some(x); }
                        before = None;
                        continue;
                    }
                }
            }
            let work = match a.work {
                Work::Rows | Work::Count => sweep::Work::Count,
                Work::Sum => sweep::Work::Sum,
                Work::Least => sweep::Work::Least,
                Work::Most => sweep::Work::Most,
                Work::Moments if way.is_none() => sweep::Work::Moments(if helped { Moments::Exact } else { Moments::Running }),
                Work::Distinct if way.is_none() => sweep::Work::Distinct,
                _ => return None,
            };
            adds.push(Add { work,amount: d.amount,mask: d.mask.clone(),rest: d.rest });
            scales.push(d.scale);
            owners.push(at);
            before = Some((at,d,a.work));
        }
        let checks = Test::checks(&self.tests,&column)?;
        let columns = first.columns.iter().map(|p| (p.ty(),p.scale())).collect();
        Some(Drawn { sweep: Sweep { columns,checks,way,adds,limit: SPAN },scales,owners })
    }

    /// Which of the numbers at `list` name groups that can be among the first
    /// of the result, if each number is a group. They are in order, but for
    /// the first place, which is that of NULL.
    fn leading(&self, list: &[usize], owners: &[usize], totals: &[Result<Totals,sweep::Total>]) -> Option<Vec<bool>> {
        let named: Vec<usize> = self.known.iter().flatten().map(|k| k.0).collect();
        if self.mates.is_some() || self.telling().map_or(true,|slot| named != [slot]) { return None; }
        let order = self.order(list,&mut owners.iter().filter_map(|at| self.aggregates.get(*at)).zip(totals.iter().filter_map(|t| t.as_ref().ok())))?;
        let next = self.next();
        let Some(k) = next.first() else { return self.cut(&order,None); };
        let by = |a: usize,b: usize| {
            let null = |n: usize| list.get(n) == Some(&1);
            match (null(a),null(b)) {
                (false,false) => if k.descending { b.cmp(&a) } else { a.cmp(&b) },
                (x,y) => if k.nulls_first { y.cmp(&x) } else { x.cmp(&y) },
            }
        };
        self.cut(&order,Some(&by))
    }

    /// The groups that the numbers mean, with their totals, or only those that
    /// matter for the result if they are `all` that there are. None if arrays
    /// can't tell that.
    fn meant(&self, engine: &Execution, sweep: &Sweep, mut out: Outcome, scales: &[Option<u32>], owners: &[usize], all: bool) -> Result<Option<Found>,SqlError> {
        let mut reader = self.reader(None);
        let mut totals = Vec::with_capacity(out.totals.len());
        for t in std::mem::take(&mut out.totals) {
            totals.push(match t {
                sweep::Total::Count(v) => Ok(Totals::Count(v)),
                sweep::Total::Sum(v) => Ok(Totals::Sum(v,Vec::new())),
                sweep::Total::Best(v) => Ok(Totals::Whole(v,Vec::new())),
                other => Err(other),
            });
        }
        // Which group each number belongs to. The first one is that of no rows.
        let mut places = vec![1u32; out.rows.len().saturating_sub(1)];
        if let (Some(slot),Some((ty,_))) = (self.telling(),sweep.way.and_then(|n| sweep.columns.get(n))) {
            places.fill(0);
            let (mut maker,mut list) = (Maker::new(),Vec::new());
            for (n,rows) in out.rows.iter().enumerate().skip(1) { if *rows != 0 { list.push(n); } }
            if let Some(chosen) = Some(&list).filter(|_| all).and_then(|l| self.leading(l,owners,&totals)) {
                let mut chosen = chosen.iter();
                list.retain(|_| chosen.next() == Some(&true));
            }
            for n in &list { match out.number(*n) { Some(x) => maker.whole(*ty,0,x), None => maker.gap(false) } }
            let Some(numbers) = maker.done() else { return Ok(None); };
            if !list.is_empty() {
                if !self.named_by(engine,slot,numbers,&mut reader)? { return Ok(None); }
                for (n,g) in list.iter().zip(&reader.ids) { if let Some(p) = places.get_mut(n.saturating_sub(1)) { *p = *g; } }
            }
        }
        let mut found = reader.found;
        for ((at,total),scale) in owners.iter().zip(totals).zip(scales) {
            let (Some(a),Some(mine)) = (self.aggregates.get(*at),found.totals.get_mut(*at)) else { return Ok(None); };
            match (total,&mut *mine) {
                (Ok(theirs),_) => mine.unite(theirs,&places,a.work == Work::Most)?,
                (Err(sweep::Total::Moments(n,sum,squares)),Totals::Moments(v)) => if let Some(m) = v.get_mut(1) { *m = crate::stats::Moments::known(n,sum,squares); },
                (Err(sweep::Total::Distinct(list)),Totals::Distinct(_,v,_)) => {
                    engine.hold(list.len().saturating_mul(eval::WHOLE))?;
                    if let Some(set) = v.get_mut(1) { for x in list { set.insert(x); } }
                }
                _ => return Ok(None),
            }
            if let (Some(scale),Some(had)) = (scale,found.scales.get_mut(self.wide().saturating_add(*at))) { *had = Some(*scale); }
        }
        Ok(Some(found))
    }

    /// Finds the group of each of these numbers for `reader.ids` as if they
    /// were rows, 0 for those whose rows don't count. False if arrays can't tell.
    fn named_by(&self, engine: &Execution, slot: usize, numbers: Column, reader: &mut Reader) -> Result<bool,SqlError> {
        let learned = RefCell::default();
        let mut some = self.arrays.alone(slot,numbers,&learned);
        let mut keep = vec![true; some.rows];
        if let Some(m) = &self.mates {
            if !m.meet(engine,self.plan.width,self.outer,&mut some,&mut keep,&mut reader.joined,&mut reader.kinds) { return Ok(false); }
        }
        if self.wide() == 0 {
            reader.ids.clear();
            for k in &keep { reader.ids.push(u32::from(*k)); }
            return Ok(true);
        }
        let key = match self.keys.first() {
            Some(k) => match k.values(engine,&some,&keep) { Some(c) if !matches!(c.data,Data::Float(_)) => c, _ => return Ok(false) },
            None => Arc::new(reader.kinds.column()),
        };
        if key.ty != Type::Unknown { if let Some(scale) = reader.found.scales.first_mut() { *scale = Some(key.scale); } }
        let Some(numbers) = some.get(slot) else { return Ok(false); };
        let own = slot.checked_sub(self.mates.as_ref().map_or(0,|m| m.start()));
        let mut whole = |n: usize,row: &mut Row| -> Result<(),SqlError> {
            row.clear();
            row.resize(self.table.columns.len(),Value::Null);
            if let Some(cell) = own.and_then(|n| row.get_mut(n)) { *cell = numbers.value_at(n).ok_or_else(scalar::bad)?; }
            Ok(())
        };
        self.places(engine,&mut whole,&some,&[key],&keep,reader)?;
        Ok(true)
    }
}

/// What an aggregate adds, as a sweep has it. None if that isn't so plain.
fn drawing<'p>(a: &Aggregate, input: &Input, column: &dyn Fn(usize) -> Option<(usize,&'p Packed)>) -> Option<Drawing> {
    let numbers = |n: usize| column(n).filter(|(_,p)| p.numbers() && p.ty() != Type::Unknown);
    let counts = matches!(a.work,Work::Rows | Work::Count);
    match input {
        // A number as a floating-point one, for the only aggregates that ask for it.
        Input::Real(x) if a.work == Work::Moments => return match &**x {
            Input::Slot(n) => { let (at,_) = numbers(*n)?; Some(Drawing { amount: Amount::Column(at),scale: Some(0),mask: None,rest: None }) }
            _ => None,
        },
        _ if a.work == Work::Moments => return None,
        Input::Only(tests,x) => {
            let (amount,scale) = plainly(a.work,x,column)?;
            let mut mask = Vec::with_capacity(tests.len());
            for t in tests {
                if !t.iter().all(|t| t.harmless()) { return None; }
                mask.push(Test::checks(t,column)?);
            }
            return Some(Drawing { amount,scale: scale.filter(|_| !counts),mask: Some(mask),rest: None });
        }
        Input::Choice(_,list) if a.work == Work::Sum => {
            let (x,rest) = match list.as_slice() { [x] => (x,None), [x,y] if y.tests.is_empty() => (x,Some(y)), _ => return None };
            if !x.tests.iter().all(|t| t.harmless()) { return None; }
            let checks = Test::checks(&x.tests,column)?;
            let (amount,scale) = plainly(a.work,&x.value,column)?;
            let Some(y) = rest else { return Some(Drawing { amount,scale,mask: Some(vec![checks]),rest: None }); };
            let (other,places) = plainly(a.work,&y.value,column)?;
            if scale != places { return None; }
            return match (amount,other) {
                (_,Amount::Same(n)) => Some(Drawing { amount,scale,mask: Some(vec![checks]),rest: Some(n) }),
                (Amount::Same(n),_) => Some(Drawing { amount: other,scale,mask: Some(vec![checks,Vec::new()]),rest: Some(n) }),
                _ => None,
            };
        }
        _ => {}
    }
    let (amount,scale) = plainly(a.work,input,column)?;
    Some(Drawing { amount,scale: scale.filter(|_| !counts),mask: None,rest: None })
}

/// The number that each row adds, and its scale.
fn plainly<'p>(work: Work, input: &Input, column: &dyn Fn(usize) -> Option<(usize,&'p Packed)>) -> Option<(Amount,Option<u32>)> {
    let numbers = |n: usize| column(n).filter(|(_,p)| p.numbers() && p.ty() != Type::Unknown);
    match input {
        // To be counted it only has to be there.
        Input::Slot(n) if work == Work::Count => column(*n).map(|(at,_)| (Amount::Column(at),None)),
        Input::Slot(n) => numbers(*n).map(|(at,p)| (Amount::Column(at),Some(p.scale()))),
        Input::Same(_,scale,x) if matches!(work,Work::Rows | Work::Count | Work::Sum) => Some((Amount::Same(*x),Some(*scale))),
        Input::Math(columns::Math::Mul,ty,x,y) if work == Work::Sum => {
            let (Input::Slot(x),Input::Slot(y)) = (&**x,&**y) else { return None; };
            let ((x,p),(y,q)) = (numbers(*x)?,numbers(*y)?);
            let (least,most) = by_column::limits(*ty);
            Some((Amount::Product(x,y,least,most),Some(p.scale().saturating_add(q.scale()))))
        }
        _ => None,
    }
}
