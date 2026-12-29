//! Groups and totals straight from packed columns (see [`columns::Packed`]).
//!
//! Where one column alone says which group a row is in, a table has the group
//! of each of its numbers, or of each text of its list. A row whose number
//! was met before then takes one look into the table, whatever stands between
//! the number and the group: an expression, or the other side of a join.
//! Numbers that are new go the usual way, and the table learns from that.
//!
//! What all rows of a block or of a twig come to was counted when they were
//! packed. If that's all that a query asks for, nobody looks at the rows.
use super::*;
use columns::{Packed, Part, Slice, Sums, UNKNOWN};
use store::Whole;

/// Numbers this far from one another have no table together.
const SPAN: usize = 1 << 18;

/// Whoever hopes to do without the rows gives up after so many.
const PATIENCE: usize = 40_000;

/// The groups of the numbers of a column, or of the places in a list of texts.
#[derive(Default)]
pub(super) struct Direct {
    /// Which list it is, with its longer forms.
    line: Option<columns::Line>,
    /// What the first one is the group of.
    base: i64,
    /// [`UNKNOWN`] for a number that nobody has met. 0 if its rows don't count.
    groups: Vec<u32>,
    /// The same for rows without a value.
    none: u32,
    /// How many rows with each text, and without one, nobody has added to
    /// their groups yet.
    often: Vec<u32>,
    nulls: i64,
    /// How many these are at the most, so that none of them gets too large.
    owed: usize,
}

impl Direct {
    /// Makes it reach from `low` to `high`. Returns how many bytes more it
    /// takes then, or None if that's too far.
    fn reach(&mut self, low: i64, high: i64) -> Option<usize> {
        let (mut from,mut to) = (low,high);
        if !self.groups.is_empty() {
            from = from.min(self.base);
            to = to.max(self.base.saturating_add(i64::try_from(self.groups.len()).ok()?.saturating_sub(1)));
        }
        let size = usize::try_from(to.checked_sub(from)?).ok()?.checked_add(1)?;
        if size == self.groups.len() { return Some(0); }
        if size > SPAN { return None; }
        let more = size.saturating_sub(self.groups.len());
        if !self.groups.is_empty() && from < self.base {
            let mut groups = vec![UNKNOWN; usize::try_from(self.base.checked_sub(from)?).ok()?];
            groups.append(&mut self.groups);
            self.groups = groups;
        }
        self.base = from;
        self.groups.resize(size,UNKNOWN);
        Some(more.saturating_mul(std::mem::size_of::<u32>()))
    }

    fn bytes(&self) -> usize { self.groups.len().saturating_add(self.often.len()).saturating_mul(std::mem::size_of::<u32>()) }

    fn learn(&mut self, number: Option<i64>, group: u32) {
        let Some(n) = number else { self.none = group; return; };
        if let Some(g) = n.checked_sub(self.base).and_then(|n| usize::try_from(n).ok()).and_then(|n| self.groups.get_mut(n)) { *g = group; }
    }
}

/// Where the values of an aggregate come from.
enum Source {
    /// Only how many rows there are matters.
    Rows,
    /// The same number of units of this scale for each row.
    Same(u32,i64),
    Slice(Slice),
    /// Products between these bounds.
    Product(Slice,Slice,i64,i64),
    Column(Arc<Column>),
}

/// What an aggregate adds, and of which of the rows if not of all.
struct Take { source: Source, mask: Option<Bits> }

/// What the numbers of a column come to in all rows that are asked for.
struct Come { scale: u32, sum: i128, count: i64, low: i64, high: i64 }

impl Come {
    fn of(p: &Packed) -> Option<Come> {
        if !p.numbers() || p.absent() || p.ty() == Type::Unknown { return None; }
        let ((sum,count),(low,high)) = (p.total(),p.range());
        Some(Come { scale: p.scale(),sum,count,low,high })
    }

    fn of_part(part: Option<&Part>) -> Option<Come> {
        let Some(Part::Packed(s)) = part else { return None; };
        if !s.numbers() || s.ty() == Type::Unknown { return None; }
        let (sum,count,low,high) = s.total()?;
        Some(Come { scale: s.scale(),sum,count,low,high })
    }
}

/// The column that tells the group of a row, if one alone does.
pub(super) fn way(table: &Table, keys: &[Input], mates: Option<&Mates>) -> Option<usize> {
    let slot = match (keys,mates) {
        ([Input::Slot(n) | Input::Each(n,..)],None) => *n,
        ([],Some(m)) if m.groups() && m.simple() => m.asks(),
        _ => return None,
    };
    // The length of a text.
    if store::column_of(slot) != slot { return Some(slot); }
    let own = slot.checked_sub(mates.map_or(0,|m| m.start()))?;
    // `1.5` and `1.50` are one number, but not one text.
    (table.columns.get(own)?.ty != Type::Numeric).then_some(slot)
}

impl Found {
    /// The table for the numbers of these rows. None if there can't be one.
    fn direct(&mut self, engine: &Execution, s: &Slice) -> Result<Option<usize>,SqlError> {
        let line = s.dictionary().map(|d| d.line());
        let at = self.direct.iter().position(|d| match (&d.line,line) {
            (Some(a),Some(b)) => Arc::ptr_eq(a,b),
            (None,None) => true,
            _ => false,
        });
        if at.is_none() && self.direct.len() >= LISTS { self.forget(engine); }
        let at = at.unwrap_or(self.direct.len());
        if at >= self.direct.len() { self.direct.push(Direct { line: line.cloned(),none: UNKNOWN,..Direct::default() }); }
        let (low,high) = match s.dictionary() {
            Some(d) => (0,i64::try_from(d.words().len()).unwrap_or(i64::MAX).saturating_sub(1)),
            None => s.range(),
        };
        let Some(bytes) = self.direct.get_mut(at).filter(|_| low <= high).and_then(|d| d.reach(low,high)) else { return Ok(None); };
        engine.hold(bytes)?;
        Ok(Some(at))
    }

    /// Gives the tables back, which only help to find groups for more rows,
    /// after adding what they have counted.
    pub(super) fn forget(&mut self, engine: &Execution) {
        let mut bytes = 0usize;
        for mut d in std::mem::take(&mut self.direct) {
            bytes = bytes.saturating_add(d.bytes());
            pay(&mut d,&mut self.totals);
        }
        engine.engine.memory.sub(bytes);
    }
}

impl<'s> Vector<'s> {
    /// Adds the rows of a batch that passed the tests by the table of their
    /// groups. `bits` has all rows, `left` those that `from` has by now.
    /// False if it can't, and then nothing has happened to them.
    pub(super) fn straight(&self, engine: &Execution, batch: &mut store::Batch, learned: &RefCell<Learned>, from: &Loaded, bits: &Bits, left: &[bool],
        reader: &mut Reader) -> Result<bool,SqlError> {
        let Some(Part::Packed(s)) = self.way.and_then(|slot| from.part(slot)) else { return Ok(false); };
        if s.dictionary().is_none() && !s.numbers() || matches!(s.ty(),Type::Unknown | Type::Numeric) { return Ok(false); }
        let mut takes = Vec::with_capacity(self.aggregates.len());
        for (at,(a,totals)) in self.aggregates.iter().zip(&reader.found.totals).enumerate() {
            let Some(take) = self.take(engine,a,from,left) else { return Ok(false); };
            if !self.agrees(at,a,&take.source,totals,&reader.found) { return Ok(false); }
            takes.push(take);
        }
        let Some(at) = reader.found.direct(engine,s)? else { return Ok(false); };
        let rows = from.picked();
        let mut groups = std::mem::take(&mut reader.groups);
        for again in [false,true] {
            let Some(d) = reader.found.direct.get(at) else { return Ok(false); };
            if s.grouped(&d.groups,d.base,d.none,bits,rows,&mut groups) { break; }
            if again { return Ok(false); }
            let mut unknown = Vec::new();
            for (n,g) in groups.iter().enumerate() {
                if *g != UNKNOWN { continue; }
                let n = u32::try_from(n).unwrap_or(u32::MAX);
                unknown.push(match rows { Some(rows) => rows.get(n as usize).copied().unwrap_or(u32::MAX), None => n });
            }
            if !self.learn(engine,batch,learned,s,unknown,at,reader)? { return Ok(false); }
        }
        // From here on nothing can go wrong but what is an error.
        for (at,((a,totals),take)) in self.aggregates.iter().zip(&mut reader.found.totals).zip(&takes).enumerate() {
            let ids = match &take.mask { Some(m) => { m.grouped(&groups,&mut reader.masked); &reader.masked } None => &groups };
            match (&mut *totals,&take.source) {
                (_,Source::Column(c)) => { engine.hold(totals.add(c,ids,a.work == Work::Most)?)?; }
                (Totals::Count(totals),_) => for g in ids { if let Some(t) = totals.get_mut(*g as usize) { *t = t.wrapping_add(1); } },
                (Totals::Sum(sums,_),Source::Same(_,x)) => sums.add_same(ids,*x),
                (Totals::Sum(sums,_),Source::Slice(s)) => if !sums.add_slice(ids,s,rows) { return Err(scalar::bad()); },
                (Totals::Sum(sums,_),Source::Product(x,y,least,most)) => if !sums.add_products(ids,x,y,rows,*least,*most) { return Err(scalar::bad()); },
                _ => return Err(scalar::bad()),
            }
            if let (Some(scale),Some(had)) = (Vector::scale(a,&take.source),reader.found.scales.get_mut(self.wide().saturating_add(at))) { *had = Some(scale); }
        }
        reader.groups = groups;
        Ok(true)
    }

    /// The scale that matters for the aggregate, if any does.
    fn scale(a: &Aggregate, source: &Source) -> Option<u32> {
        if matches!(a.work,Work::Rows | Work::Count) { return None; }
        match source {
            Source::Rows => None,
            Source::Same(scale,_) => Some(*scale),
            Source::Slice(s) => Some(s.scale()),
            Source::Product(x,y,..) => Some(x.scale().saturating_add(y.scale())),
            Source::Column(c) => if c.ty == Type::Unknown { None } else { Some(c.scale) },
        }
    }

    /// Whether the values fit those that aggregate `at` has.
    fn agrees(&self, at: usize, a: &Aggregate, source: &Source, totals: &Totals, found: &Found) -> bool {
        let had = found.scales.get(self.wide().saturating_add(at)).copied().flatten();
        if let (Some(scale),Some(had)) = (Vector::scale(a,source),had) { if scale != had { return false; } }
        match (source,totals) {
            (Source::Column(c),_) => totals.takes(c),
            (_,Totals::Sum(_,shown)) => shown.is_empty(),
            (_,Totals::Count(_)) => true,
            _ => false,
        }
    }

    /// Where the values of an aggregate are in these rows. None if somebody
    /// has to look at the rows themselves.
    fn take(&self, engine: &Execution, a: &Aggregate, from: &Loaded, left: &[bool]) -> Option<Take> {
        let Some(input) = &a.input else { return Some(Take { source: Source::Rows,mask: None }); };
        if a.work == Work::Values { return None; }
        if matches!(a.work,Work::Rows | Work::Count | Work::Sum) {
            if let Some(source) = packed(input,from) { return Some(Take { source,mask: None }); }
            if let Input::Only(tests,x) = input {
                if let Some(source) = packed(x,from) { return Some(Take { source,mask: Some(only(tests,engine,from,left)?) }); }
            }
        }
        Some(Take { source: Source::Column(input.values(engine,from,left)?),mask: None })
    }

    /// Finds the groups of the rows `unknown` of the batch in the usual way,
    /// for table `at`. They are in the order of the rows, and nobody has
    /// counted anything yet, so new groups come in the order of their first rows.
    fn learn(&self, engine: &Execution, batch: &mut store::Batch, learned: &RefCell<Learned>, s: &Slice, unknown: Vec<u32>, at: usize, reader: &mut Reader) -> Result<bool,SqlError> {
        let mut some = self.arrays.load(batch,learned)?;
        let mut keep = some.only(unknown);
        if let Some(m) = &self.mates {
            if !m.meet(engine,self.plan.width,self.outer,&mut some,&mut keep,&mut reader.joined,&mut reader.kinds) { return Ok(false); }
        }
        let key = match self.keys.first() {
            Some(k) => match k.values(engine,&some,&keep) { Some(c) if !matches!(c.data,Data::Float(_)) => c, _ => return Ok(false) },
            None => Arc::new(reader.kinds.column()),
        };
        let had = reader.found.scales.first().copied().flatten();
        if key.ty != Type::Unknown {
            if had.map_or(false,|s| s != key.scale) { return Ok(false); }
            if let Some(scale) = reader.found.scales.first_mut() { *scale = Some(key.scale); }
        }
        self.places(engine,&mut |n,row| batch.row(n,self.wanted,row).map(|_| ()),&some,&[key],&keep,reader)?;
        let Some(direct) = reader.found.direct.get_mut(at) else { return Ok(false); };
        for (row,g) in some.picked().unwrap_or_default().iter().zip(&reader.ids) { direct.learn(s.number(*row as usize),*g); }
        Ok(true)
    }

    /// Whether what was counted when the rows were packed may be all that the
    /// query needs of them. One thread is enough then.
    pub fn brief(&self) -> bool {
        if self.mates.is_some() { return false; }
        let rows = self.aggregates.iter().all(|a| a.input.is_none());
        match (self.keys.as_slice(),self.tests.as_slice()) {
            ([],[]) => self.aggregates.iter().all(|a| match &a.input {
                Some(Input::Slot(_)) => matches!(a.work,Work::Count | Work::Sum | Work::Least | Work::Most) && !matches!(a.ty,Type::Float8 | Type::Text | Type::Varchar),
                Some(_) => false,
                None => true,
            }),
            ([],[Test::Word(..) | Test::Words(..) | Test::Like(..)]) => rows,
            ([Input::Slot(_)],[]) => rows && self.texts(),
            _ => false,
        }
    }

    /// Whether the groups are the texts of a column.
    fn texts(&self) -> bool { self.way.and_then(|n| self.table.columns.get(n)).map_or(false,|c| matches!(c.ty,Type::Text | Type::Varchar)) }

    /// `run` for a [`Vector::brief`] query. False if the rows are needed for
    /// too much of the table; then nothing has happened.
    pub fn glance(&self, engine: &Execution, sink: &mut Sink) -> Result<bool,SqlError> {
        let mark = engine.engine.memory.mark();
        if self.read(engine,sink,&|| false,Some(PATIENCE),None)? { return Ok(true); }
        engine.engine.memory.release(mark);
        Ok(false)
    }

    /// Adds many rows by what was counted when they were packed. False if
    /// that doesn't say enough, and then nothing has happened.
    pub(super) fn stretch(&self, engine: &Execution, whole: &Whole, learned: &RefCell<Learned>, found: &mut Found) -> Result<bool,SqlError> {
        if self.mates.is_some() { return Ok(false); }
        let column = |slot: usize| self.arrays.place(slot).and_then(|n| whole.columns.get(n)).map(|p| &**p);
        for t in &self.tests {
            if t.rejects(&column) { return Ok(true); }
            // It could fail for a row.
            if !t.harmless() { break; }
        }
        if self.keys.is_empty() {
            let rows = match self.tests.as_slice() {
                [] => return Ok(self.tallied(found,whole.rows,&|slot| column(slot).and_then(Come::of))),
                [t] if self.aggregates.iter().all(|a| a.input.is_none()) => t.often(&column,learned),
                _ => None,
            };
            let Some(rows) = rows else { return Ok(false); };
            for t in &mut found.totals { if let Totals::Count(t) = t { if let Some(t) = t.get_mut(1) { *t = t.wrapping_add(rows); } } }
            return Ok(true);
        }
        if !self.tests.is_empty() || !self.texts() || self.aggregates.iter().any(|a| a.input.is_some()) { return Ok(false); }
        let Some(p) = self.way.and_then(column).filter(|p| !p.absent()) else { return Ok(false); };
        let (Some(often),Some(list)) = (p.often(),p.dictionary()) else { return Ok(false); };
        let Some(d) = found.direct.iter_mut().find(|d| d.line.as_ref().map_or(false,|l| Arc::ptr_eq(l,list.line()))) else { return Ok(false); };
        // A group that is new has to come in the order of its first row.
        let nulls = whole.rows.saturating_sub(p.there());
        if nulls != 0 && d.none == UNKNOWN || often.len() > d.groups.len() { return Ok(false); }
        // Only [`UNKNOWN`] has the first bit.
        let mut unknown = 0u32;
        for (n,g) in often.iter().zip(&d.groups) { unknown |= (*g >> 31) & u32::from(*n != 0); }
        if unknown != 0 { return Ok(false); }
        engine.engine.check_cancel()?;
        if d.owed.saturating_add(whole.rows) > u32::MAX as usize { pay(d,&mut found.totals); }
        if d.often.len() < often.len() {
            engine.hold(often.len().saturating_sub(d.often.len()).saturating_mul(std::mem::size_of::<u32>()))?;
            d.often.resize(often.len(),0);
        }
        d.owed = d.owed.saturating_add(whole.rows);
        for (all,n) in d.often.iter_mut().zip(often) { *all = all.wrapping_add(u32::from(*n)); }
        d.nulls = d.nulls.wrapping_add(i64::try_from(nulls).unwrap_or(0));
        Ok(true)
    }

    /// Adds `rows` rows to the only group by what `come` says of each column.
    /// False if one of the aggregates needs more than that; nothing has
    /// happened then.
    pub(super) fn tallied(&self, found: &mut Found, rows: usize, come: &dyn Fn(usize) -> Option<Come>) -> bool {
        let mut list = Vec::with_capacity(self.aggregates.len());
        for (at,(a,totals)) in self.aggregates.iter().zip(&found.totals).enumerate() {
            let Some(input) = &a.input else { list.push(None); continue; };
            let Input::Slot(n) = input else { return false; };
            let fits = match (a.work,totals) {
                (Work::Count,_) => true,
                (Work::Sum,Totals::Sum(_,shown)) => shown.is_empty(),
                (Work::Least | Work::Most,Totals::Whole(_,shown)) => shown.is_empty(),
                _ => false,
            };
            if !fits { return false; }
            let Some(c) = come(*n) else { return false; };
            let had = found.scales.get(at).copied().flatten();
            if a.work != Work::Count && had.map_or(false,|s| s != c.scale) { return false; }
            list.push(Some(c));
        }
        for (at,((a,totals),come)) in self.aggregates.iter().zip(&mut found.totals).zip(list).enumerate() {
            match (totals,&come) {
                (Totals::Count(t),_) => if let Some(t) = t.get_mut(1) { *t = t.wrapping_add(come.as_ref().map_or(i64::try_from(rows).unwrap_or(0),|c| c.count)); },
                (Totals::Sum(t,_),Some(c)) => t.put(1,c.sum,c.count),
                (Totals::Whole(t,_),Some(c)) if c.count != 0 => if let Some(t) = t.get_mut(1) {
                    let x = if a.work == Work::Most { c.high } else { c.low };
                    *t = Some(match t { None => x, Some(old) => if a.work == Work::Most { x.max(*old) } else { x.min(*old) } });
                },
                _ => {}
            }
            if a.work == Work::Count { continue; }
            if let (Some(c),Some(scale)) = (come,found.scales.get_mut(at)) { *scale = Some(c.scale); }
        }
        true
    }

    /// `tallied` for all rows of a batch.
    pub(super) fn swept(&self, found: &mut Found, from: &Loaded) -> bool { self.tallied(found,from.rows,&|slot| Come::of_part(from.part(slot))) }
}

/// Adds the rows that a table has counted to their groups. All totals count rows then.
fn pay(d: &mut Direct, totals: &mut [Totals]) {
    if d.owed == 0 { return; }
    for t in totals {
        let Totals::Count(t) = t else { continue; };
        for (n,g) in d.often.iter().zip(&d.groups) { if let Some(t) = t.get_mut(*g as usize) { *t = t.wrapping_add(i64::from(*n)); } }
        if let Some(t) = t.get_mut(d.none as usize) { *t = t.wrapping_add(d.nulls); }
    }
    d.often.fill(0);
    d.nulls = 0;
    d.owed = 0;
}

/// What an input is as it is packed. None if it isn't.
fn packed(input: &Input, from: &Loaded) -> Option<Source> {
    let slice = |x: &Input| match x {
        Input::Slot(n) => match from.part(*n)? { Part::Packed(s) if s.numbers() && s.ty() != Type::Unknown && !s.has_gaps() => Some(s.clone()), _ => None },
        _ => None,
    };
    match input {
        Input::Slot(_) => slice(input).map(Source::Slice),
        Input::Same(_,scale,x) => Some(Source::Same(*scale,*x)),
        Input::Math(columns::Math::Mul,ty,x,y) => {
            let (least,most) = by_column::limits(*ty);
            let (x,y) = (slice(x)?,slice(y)?);
            if !Sums::multiplies(&x,&y,least,most) { return None; }
            Some(Source::Product(x,y,least,most))
        }
        _ => None,
    }
}

/// The rows of `left` for which the tests at the end hold and none of those
/// before them do, as [`Input::Only`] has it. None if arrays can't tell.
fn only(tests: &[Vec<Test>], engine: &Execution, from: &Loaded, left: &[bool]) -> Option<Bits> {
    let mut left = Bits::of(left);
    let (last,before) = tests.split_last()?;
    for t in before {
        let mut own = left.clone();
        if !by_column::every(t,engine,from,&mut own) { return None; }
        left.without(&own);
    }
    by_column::every(last,engine,from,&mut left).then_some(left)
}
