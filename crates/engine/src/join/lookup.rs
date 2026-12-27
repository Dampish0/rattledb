//! Finds the rows of one side of a join that can match a row of the other,
//! by the values that a condition says must be equal.
//!
//! The rows that wait keep only the columns that matter, and a hash of those
//! values. A row that asks gets the rows with the same hash, in their order.
//! The join tests its condition for them, so equal hashes prove nothing here.
use super::*;
use crate::hashing::{self,Seed};

/// The hash of a row that equals nothing, because one of its values is NULL.
const NOTHING: u64 = u64::MAX;

/// With so few rows, comparing them costs less than looking them up.
const FEW: usize = 4;

/// The values that must be equal.
#[derive(Clone)]
pub(super) struct Keys<'a> {
    /// Those of a row that asks, and those of one that waits. Both are empty
    /// when no such values are known.
    asks: Vec<&'a Bound>,
    waits: Vec<&'a Bound>,
    /// How many columns come before those of the rows that ask, and before
    /// those of the rows that wait.
    pub before: usize,
    pub skip: usize,
    /// Whether computing a value can fail. The condition might never have
    /// been tested for that row, so then every row is compared.
    fallible: bool,
    /// The only value is a whole number, which is hashed as it is.
    whole: bool,
    seed: Seed,
}

impl<'a> Keys<'a> {
    /// `on`, `pairs` and `hints` read `left` columns followed by `width` of
    /// the right side. The rows of that side wait, or those of the left one
    /// if the join is `turned`.
    pub fn of(e: &Execution, on: Option<&'a Bound>, pairs: &'a [(Bound,Bound,bool)], hints: &'a [Bound], left: usize, width: usize, turned: bool) -> Keys<'a> {
        let all = hashed(e,on,pairs,hints,left,width);
        let fallible = all.iter().any(|(a,b)| !quiet(a) || !quiet(b));
        let whole = if let [(a,b)] = all.as_slice() { hashing::numbered(a.ty) && hashing::numbered(b.ty) } else { false };
        let (lefts,rights): (Vec<&Bound>,Vec<&Bound>) = all.into_iter().unzip();
        let (asks,waits,before,skip) = if turned { (rights,lefts,left,0) } else { (lefts,rights,0,left) };
        Keys { asks,waits,before,skip,fallible,whole,seed: Seed::draw() }
    }

    /// The hash of the only value, if that is this whole number.
    fn number(&self, n: i64) -> u64 { self.seed.number(n as u64).min(NOTHING - 1) }

    /// The hash of `parts`, which read `row` as if it followed `skip` other
    /// columns. `key` is only a buffer.
    fn hash(&self, engine: &Execution, parts: &[&Bound], row: &[Value], skip: usize, key: &mut Vec<u8>) -> Result<u64,SqlError> {
        key.clear();
        let mut shifted = Vec::new();
        for b in parts {
            if let (Kind::Column(i) | Kind::WireColumn(i,_),true) = (&b.kind,engine.missing.is_empty()) {
                if let Some(v) = i.checked_sub(skip).and_then(|i| row.get(i)) {
                    if v.is_null() { return Ok(NOTHING); }
                    if self.whole {
                        if let Some(n) = hashing::whole(v) { return Ok(self.number(n)); }
                    }
                    catalog::encode_key_part(v,key);
                    continue;
                }
            }
            if skip != 0 && shifted.is_empty() {
                shifted.resize(skip,Value::Null);
                shifted.extend_from_slice(row);
            }
            let v = eval(engine,b,if skip == 0 { row } else { &shifted },&[])?;
            if v.is_null() { return Ok(NOTHING); }
            if self.whole {
                if let Some(n) = hashing::whole(&v) { return Ok(self.number(n)); }
            }
            catalog::encode_key_part(&v,key);
        }
        Ok(self.seed.bytes(key).min(NOTHING - 1))
    }

    /// Adds the hash of a row that waits.
    fn note(&self, engine: &Execution, row: &[Value], key: &mut Vec<u8>, hashes: &mut Hashes) -> Result<(),SqlError> {
        if self.waits.is_empty() || hashes.failed { return Ok(()); }
        match self.hash(engine,&self.waits,row,self.skip,key) {
            Ok(h) => hashes.list.push(h),
            Err(_) if self.fallible => *hashes = Hashes { list: Vec::new(),failed: true },
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

/// What a join looks rows up by: see [`equal`]. A condition that may do
/// something is tested for every pair of rows, which a subquery alone is no
/// reason for.
pub(super) fn hashed<'a>(e: &Execution, on: Option<&'a Bound>, pairs: &'a [(Bound,Bound,bool)], hints: &'a [Bound], left: usize, width: usize) -> Vec<(&'a Bound,&'a Bound)> {
    let calls = on.map_or(false,|on| on.can_call() && !query::answers::lasting(e,on,&mut Vec::new()));
    if calls { Vec::new() } else { equal(on,pairs,hints,left,left.saturating_add(width)) }
}

/// Values of the left and of the right side that must be equal.
pub(super) fn equal<'a>(on: Option<&'a Bound>, pairs: &'a [(Bound,Bound,bool)], hints: &'a [Bound], left: usize, end: usize) -> Vec<(&'a Bound,&'a Bound)> {
    let mut all: Vec<(&'a Bound,&'a Bound)> = pairs.iter().map(|(a,b,_)| (a,b)).collect();
    for term in access::terms(on).into_iter().chain(hints) {
        if let Kind::Cmp(bind::CmpOp::Eq,a,b) = &term.kind { all.push((&**a,&**b)); }
    }
    all.into_iter().filter(|(a,b)| hashing::alike(a.ty,b.ty) && repeatable(a) && repeatable(b)).filter_map(|(a,b)| {
        let (x,y) = (span(a)?,span(b)?);
        if x.1 < left && y.0 >= left && y.1 < end { return Some((a,b)); }
        if y.1 < left && x.0 >= left && x.1 < end { return Some((b,a)); }
        None
    }).collect()
}

/// The hashes of the rows that wait, one for each if they have [`Keys`].
#[derive(Default)]
struct Hashes {
    list: Vec<u64>,
    /// Computing a value has failed: there is no list.
    failed: bool,
}

/// What a row goes through before it waits for rows of the other side.
pub(super) struct Gate<'a> {
    keys: Keys<'a>,
    /// What it needs to match anything. Empty where rows without a match matter.
    tests: Vec<&'a Bound>,
    /// Which columns to keep, if not all.
    columns: Option<Vec<usize>>,
    /// How many columns there are.
    width: usize,
}

impl<'a> Gate<'a> {
    /// `wanted` says which of the `width` columns matter; empty for all.
    pub fn of(keys: Keys<'a>, tests: Vec<&'a Bound>, wanted: &[bool], width: usize) -> Gate<'a> {
        let columns: Vec<usize> = wanted.iter().enumerate().filter(|(_,w)| **w).map(|(n,_)| n).collect();
        Gate { keys,tests,columns: (columns.len() < wanted.len()).then_some(columns),width }
    }

    /// How to take all rows of `table` from arrays, if they wait for one
    /// whole number and nothing is tested before.
    fn arrayed(&self, engine: &Execution, table: &Reading) -> Option<Arrayed> {
        let [Bound { kind: Kind::Column(n) | Kind::WireColumn(n,_),.. }] = self.keys.waits.as_slice() else { return None; };
        if !self.keys.whole || !self.tests.is_empty() || !table.terms.is_empty() || table.system != 0 || self.width != table.table.columns.len()
            || !table.path.whole() || table.path.reads() != (None,None) || engine.budgeted() || !engine.missing.is_empty()
            || counters::is_local(table.table.oid) || !by_column::worth(engine,table.table) { return None; }
        let key = n.checked_sub(self.keys.skip)?;
        let own = match &self.columns { Some(own) => own.clone(), None => (0..self.width).collect() };
        let key = own.iter().position(|n| *n == key)?;
        Some(Arrayed { arrays: by_column::Arrays::new(table.table,own.iter().copied().collect()),own,key })
    }

    /// Whether other threads can do this.
    fn portable(&self, db: &Engine) -> bool { self.tests.iter().chain(&self.keys.waits).copied().all(|b| db.portable(b)) }

    /// Takes the row out, unless it can't match anything.
    fn take(&self, engine: &Execution, row: &mut Row, key: &mut Vec<u8>, held: &mut Held) -> Result<bool,SqlError> {
        if !admits(engine,&self.tests,self.keys.skip,row)? { return Ok(false); }
        self.keys.note(engine,row,key,&mut held.hashes)?;
        match &self.columns {
            None => {
                held.cells.extend(row.drain(..).take(self.width));
                held.wide = self.width;
            }
            Some(own) => {
                for &n in own { held.cells.push(row.get_mut(n).map_or(Value::Null,|v| std::mem::replace(v,Value::Null))); }
                held.wide = own.len();
            }
        }
        held.count = held.count.saturating_add(1);
        // As many cells for every row, however many this one had.
        held.cells.resize(held.count.saturating_mul(held.wide),Value::Null);
        Ok(true)
    }
}

/// Gets the rows that wait, through a gate.
pub(super) type Rows<'a> = &'a dyn Fn(&Gate) -> Result<Held,SqlError>;

/// Rows that wait and can be taken from the arrays of their columns.
struct Arrayed {
    arrays: by_column::Arrays,
    /// The columns that are kept, and which of these has the number to join by.
    own: Vec<usize>,
    key: usize,
}

/// Rows that wait: `count` of them, each with `wide` cells. They lie one
/// after the other, so that a row is found without looking up where it is.
#[derive(Default)]
pub(super) struct Held {
    cells: Vec<Value>,
    wide: usize,
    count: usize,
    hashes: Hashes,
}

impl Held {
    #[inline]
    fn row(&self, n: usize) -> Option<&[Value]> {
        let start = n.checked_mul(self.wide)?;
        if n < self.count { self.cells.get(start..start.checked_add(self.wide)?) } else { None }
    }

    /// Rows that are counted already.
    pub fn all(engine: &Execution, gate: &Gate, rows: Vec<Row>) -> Result<Held,SqlError> {
        let (mut held,mut key) = (Held::default(),Vec::new());
        for mut row in rows {
            engine.engine.check_cancel()?;
            gate.take(engine,&mut row,&mut key,&mut held)?;
        }
        Ok(held)
    }

    /// Adds the rows that [`Reading::each`] would give, from the arrays of the
    /// columns. False if there are none for some of them; what was added then
    /// has to go. `over` says that nobody needs the rest.
    fn load(&mut self, engine: &Execution, gate: &Gate, table: &Table, from: &Arrayed, over: &dyn Fn() -> bool) -> Result<bool,SqlError> {
        let db = engine.engine;
        let (mut sure,mut bytes) = (true,0usize);
        let learned = std::cell::RefCell::default();
        self.wide = from.own.len();
        let read = db.tx()?.batches(table.oid,from.arrays.wanted(),|batch| {
            db.check_cancel()?;
            if over() { return Ok(false); }
            let rows = from.arrays.load(batch,&learned)?;
            let columns: Vec<_> = from.own.iter().filter_map(|n| rows.get(*n)).collect();
            // A `character` isn't there as the row has it.
            sure = columns.len() == from.own.len() && !columns.iter().any(|c| c.ty == Type::Bpchar);
            let mut more = 0usize;
            for n in 0..rows.rows {
                if !sure { return Ok(false); }
                let start = self.cells.len();
                for c in &columns { match c.value_at(n) { Some(v) => self.cells.push(v), None => sure = false } }
                let row = self.cells.get(start..).unwrap_or_default();
                more = more.saturating_add(memory::row_bytes(row));
                self.hashes.list.push(match row.get(from.key) {
                    None | Some(Value::Null) => NOTHING,
                    Some(v) => match hashing::whole(v) { Some(n) => gate.keys.number(n), None => { sure = false; NOTHING } }
                });
            }
            self.count = self.count.saturating_add(rows.rows);
            bytes = bytes.saturating_add(more);
            db.memory.add(more)?;
            Ok(sure)
        })?;
        if !read || !sure {
            db.memory.sub(bytes);
            return Ok(false);
        }
        db.counters.scan(table.oid,None,crate::settings::micros().unwrap_or(0));
        db.counters.tuples(table.oid,None,i64::try_from(self.count).unwrap_or(i64::MAX),0);
        Ok(true)
    }

    /// The rows of a stored table.
    pub fn read(engine: &Execution, gate: &Gate, table: &Reading, policy: Option<&policies::Filter>) -> Result<Held,SqlError> {
        if !gate.portable(engine.engine) { return Held::all(engine,gate,table.rows(engine,policy)?); }
        let fill = |e: &Execution,row: &mut Row,key: &mut Vec<u8>,held: &mut Held| -> Result<bool,SqlError> {
            if gate.take(e,row,key,held)? {
                if let Some(row) = held.count.checked_sub(1).and_then(|n| held.row(n)) { e.charge(row)?; }
            }
            Ok(true)
        };
        let light = if policy.is_none() { gate.arrayed(engine,table) } else { None };
        let mut held = Held::default();
        let shared = parallel::divided(engine,table.table,table.path.reads().0,table.helpers(engine,policy),&|e: &Execution,turn: &Turn| {
            if let Some(from) = &light {
                let mut own = Held::default();
                match own.load(e,gate,table.table,from,&|| turn.over()) {
                    Ok(true) => return (Ok(()),own),
                    Ok(false) => {}
                    Err(error) => return (Err(error),Held::default()),
                }
            }
            let (mut own,mut key) = (Held::default(),Vec::new());
            let result = table.each(e,None,&mut |row| if turn.over() { Ok(false) } else { fill(e,row,&mut key,&mut own) });
            (result,own)
        },|own| {
            held.add(own);
            Ok(())
        })?;
        if !shared {
            if let Some(from) = &light {
                if held.load(engine,gate,table.table,from,&|| false)? { return Ok(held); }
                held = Held::default();
            }
            let mut key = Vec::new();
            table.each(engine,policy,&mut |row| fill(engine,row,&mut key,&mut held))?;
        }
        Ok(held)
    }

    /// Puts other rows after these.
    fn add(&mut self, other: Held) {
        if self.count == 0 { *self = other; return; }
        if other.count == 0 { return; }
        self.cells.extend(other.cells);
        self.count = self.count.saturating_add(other.count);
        if self.hashes.failed || other.hashes.failed { self.hashes = Hashes { list: Vec::new(),failed: true }; }
        else { self.hashes.list.extend(other.hashes.list); }
    }
}

/// The place that a free slot names, and that of a row that no other follows.
const NONE: u32 = u32::MAX;

/// Finds those of some rows that can match a row of the other side.
pub(crate) struct Lookup<'a> {
    keys: Keys<'a>,
    /// How many rows there are.
    count: usize,
    /// The first half of a hash and the first row that has it, at the first
    /// slot that was free from where the hash's last bits point. The number of
    /// slots is a power of two, and at least a third of them are free.
    slots: Vec<(u32,u32)>,
    /// For each row the next one with the same hash. Empty if there are none.
    next: Vec<u32>,
    /// What it has counted as held.
    pub bytes: usize,
}

impl<'a> Lookup<'a> {
    /// For all `rows` of the right side. See [`Keys::of`].
    pub fn new(engine: &Execution, on: Option<&'a Bound>, pairs: &'a [(Bound,Bound,bool)], hints: &'a [Bound], left: usize, width: usize, rows: &[Row]) -> Result<Lookup<'a>,SqlError> {
        let keys = Keys::of(engine,on,pairs,hints,left,width,false);
        let (mut hashes,mut key) = (Hashes::default(),Vec::new());
        if rows.len() > FEW {
            for row in rows {
                engine.engine.check_cancel()?;
                keys.note(engine,row,&mut key,&mut hashes)?;
            }
        }
        Self::over(engine,keys,rows.len(),&hashes)
    }

    fn over(engine: &Execution, mut keys: Keys<'a>, count: usize, hashes: &Hashes) -> Result<Lookup<'a>,SqlError> {
        if count <= FEW || hashes.failed || count >= NONE as usize { keys.asks.clear(); }
        if keys.asks.is_empty() { return Ok(Lookup { keys,count,slots: Vec::new(),next: Vec::new(),bytes: 0 }); }
        let size = count.saturating_add(count / 2).checked_next_power_of_two().unwrap_or(1);
        let bytes = size.saturating_mul(std::mem::size_of::<(u32,u32)>()).saturating_add(count.saturating_mul(std::mem::size_of::<u32>()));
        engine.hold(bytes)?;
        let mut slots = vec![(0u32,NONE); size];
        let mut next = Vec::new();
        let mask = size.saturating_sub(1);
        // From the last row to the first, so that each comes before those that
        // have its hash already.
        for (n,&h) in hashes.list.iter().enumerate().rev() {
            if n % CHECK == 0 { engine.engine.check_cancel()?; }
            if h == NOTHING { continue; }
            let (mark,place) = (half(h),n as u32);
            let mut at = h as usize & mask;
            for _ in 0..size {
                let Some(slot) = slots.get_mut(at) else { break; };
                if slot.1 == NONE { *slot = (mark,place); break; }
                if slot.0 == mark {
                    if next.is_empty() { next.resize(count,NONE); }
                    if let Some(after) = next.get_mut(n) { *after = slot.1; }
                    slot.1 = place;
                    break;
                }
                at = at.saturating_add(1) & mask;
            }
        }
        Ok(Lookup { keys,count,slots,next,bytes })
    }

    /// The places of the rows that `row` of the other side has to be compared
    /// with, in their order. `key` is only a buffer.
    pub fn of(&self, engine: &Execution, row: &[Value], key: &mut Vec<u8>) -> Result<Places<'_>,SqlError> {
        let every = Places { every: 0..self.count,place: NONE,next: &[] };
        if self.keys.asks.is_empty() { return Ok(every); }
        let hash = match self.keys.hash(engine,&self.keys.asks,row,self.keys.before,key) {
            Err(_) if self.keys.fallible => return Ok(every),
            hash => hash?,
        };
        Ok(Places { every: 0..0,place: if hash == NOTHING { NONE } else { self.first(hash) },next: &self.next })
    }

    /// The first row with this hash.
    #[inline]
    fn first(&self, hash: u64) -> u32 {
        let mask = self.slots.len().saturating_sub(1);
        let mut at = hash as usize & mask;
        for _ in 0..self.slots.len() {
            let Some(&(mark,place)) = self.slots.get(at) else { return NONE; };
            if place == NONE || mark == half(hash) { return place; }
            at = at.saturating_add(1) & mask;
        }
        NONE
    }
}

/// After how many rows to look whether the statement was cancelled.
const CHECK: usize = 4096;

/// The bits of a hash that its slot doesn't tell.
#[inline]
fn half(hash: u64) -> u32 { (hash >> 32) as u32 }

/// See [`Lookup::of`].
pub(crate) struct Places<'b> {
    every: std::ops::Range<usize>,
    place: u32,
    next: &'b [u32],
}

impl Iterator for Places<'_> {
    type Item = usize;
    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.place == NONE { return self.every.next(); }
        let place = self.place as usize;
        self.place = self.next.get(place).copied().unwrap_or(NONE);
        Some(place)
    }
}

/// Where the two sides have the whole numbers that a join compares, and
/// nothing else: the column of a row that asks, and the cell of one that waits.
#[derive(Clone,Copy)]
pub(super) struct Exact { ask: usize, wait: usize }

/// One side of a join, waiting for rows of the other: the right one, or the
/// left one of an inner join that is turned.
pub(super) struct Pairing<'a> {
    pub step: &'a Step,
    /// What a row of the other side needs to match anything.
    own: Vec<&'a Bound>,
    rows: Held,
    /// Which columns these are, if not all.
    columns: Option<Vec<usize>>,
    /// How many columns there are.
    width: usize,
    pub lookup: Lookup<'a>,
    exact: Option<Exact>,
    turned: bool,
}

/// What a [`Pairing`] has done with some rows of the other side.
#[derive(Default)]
pub(super) struct Met {
    /// Which of the waiting rows have been joined to something, if that matters.
    matched: Vec<bool>,
    /// The last joined row, for its memory, and how many columns it had.
    joined: Row,
    shape: usize,
    key: Vec<u8>,
}

impl Met {
    pub fn add(&mut self,other: Met) {
        if self.matched.is_empty() { self.matched = other.matched; return; }
        for (mine,hit) in self.matched.iter_mut().zip(other.matched) { *mine |= hit; }
    }
}

impl<'a> Pairing<'a> {
    /// For the rows of the right side, which `rows` gets. `wanted` is for [`Gate::of`].
    pub fn new(engine: &Execution, step: &'a Step, wanted: &[bool], rows: Rows) -> Result<Pairing<'a>,SqlError> {
        let (gate,own) = Self::gate(engine,step,wanted);
        let held = rows(&gate)?;
        Self::over(engine,step,gate,own,held,false)
    }

    /// For `rows` of the right side, which are counted already.
    pub fn with(engine: &Execution, step: &'a Step, rows: Vec<Row>) -> Result<Pairing<'a>,SqlError> {
        let (gate,own) = Self::gate(engine,step,&[]);
        let held = Held::all(engine,&gate,rows)?;
        Self::over(engine,step,gate,own,held,false)
    }

    /// For an inner join, with `rows` of the left side.
    pub fn turned(engine: &Execution, step: &'a Step, rows: Vec<Row>) -> Result<Pairing<'a>,SqlError> {
        let (tests,own) = step.one_sided();
        let keys = Keys::of(engine,step.on.as_ref(),&step.pairs,&step.hints,step.left_width,step.right_width,true);
        let gate = Gate::of(keys,tests,&[],step.left_width);
        let held = Held::all(engine,&gate,rows)?;
        Self::over(engine,step,gate,own,held,true)
    }

    fn gate(engine: &Execution, step: &'a Step, wanted: &[bool]) -> (Gate<'a>,Vec<&'a Bound>) {
        let (own,others) = step.one_sided();
        // The other joins give back the rows of the right side without a match.
        let tests = if matches!(step.kind,JoinKind::Left | JoinKind::Inner) { others } else { Vec::new() };
        let keys = Keys::of(engine,step.on.as_ref(),&step.pairs,&step.hints,step.left_width,step.right_width,false);
        (Gate::of(keys,tests,wanted,step.right_width),own)
    }

    fn over(engine: &Execution, step: &'a Step, gate: Gate<'a>, own: Vec<&'a Bound>, held: Held, turned: bool) -> Result<Pairing<'a>,SqlError> {
        let mut held = held;
        let lookup = Lookup::over(engine,gate.keys,held.count,&held.hashes)?;
        held.hashes = Hashes::default();
        let exact = Self::exact(step,gate.columns.as_deref(),turned);
        Ok(Pairing { step,own,rows: held,columns: gate.columns,width: gate.width,lookup,exact,turned })
    }

    /// Where the rows that wait have this column of theirs, if it is kept.
    pub fn place(&self, column: usize) -> Option<usize> {
        match &self.columns { Some(own) => own.iter().position(|&n| n == column), None => Some(column) }
    }

    /// The value at such a place of row `n`.
    #[inline]
    pub fn cell(&self, n: usize, place: usize) -> Option<&Value> { self.rows.row(n)?.get(place) }

    /// See [`Exact`]. None if the join has to test more than that.
    pub fn exact(step: &Step, columns: Option<&[usize]>, turned: bool) -> Option<Exact> {
        if !step.pairs.is_empty() { return None; }
        let Some(Kind::Cmp(bind::CmpOp::Eq,a,b)) = step.on.as_ref().map(|on| &on.kind) else { return None; };
        if a.ty != b.ty || !hashing::numbered(a.ty) { return None; }
        let (x,y) = (a.kind.column_slot()?,b.kind.column_slot()?);
        let (left,right) = (x.min(y),x.max(y).checked_sub(step.left_width)?);
        if left >= step.left_width || right >= step.right_width { return None; }
        let (ask,wait) = if turned { (right,left) } else { (left,right) };
        Some(Exact { ask,wait: match columns { Some(own) => own.iter().position(|&n| n == wait)?, None => wait } })
    }

    /// The column with the number of a row that asks, if that is all the
    /// condition there is.
    pub fn asks(&self) -> Option<usize> { self.exact.map(|e| e.ask) }

    /// Whether the rows that wait are those of the left side.
    pub fn is_turned(&self) -> bool { self.turned }

    /// How many rows wait, and how many columns they have.
    pub fn count(&self) -> usize { self.rows.count }
    pub fn width(&self) -> usize { self.width }

    /// The number of row `n` in an [`Exact`] join.
    pub fn number(&self, n: usize) -> Option<i64> { hashing::whole(self.rows.row(n)?.get(self.exact?.wait)?) }

    /// Writes row `n` into `out` from `start` on.
    pub fn write(&self, n: usize, out: &mut Row, start: usize) {
        if let Some(row) = self.rows.row(n) { self.put(row,out,start); }
    }

    /// Writes a waiting row as it was into `out`, whose values from `start`
    /// on may be left from a row like it.
    fn put(&self, row: &[Value], out: &mut Row, start: usize) {
        let Some(columns) = &self.columns else { lay(row,out,start); return; };
        let end = start.saturating_add(self.width);
        if out.len() < end { out.resize(end,Value::Null); }
        // What isn't kept of the waiting rows is NULL here from the start.
        for (&n,v) in columns.iter().zip(row) {
            if let Some(place) = out.get_mut(start.saturating_add(n)) { place.refill(v); }
        }
    }

    /// Whether the numbers of an [`Exact`] join are equal. None if that isn't
    /// all, or they aren't numbers.
    #[inline]
    fn same(&self, engine: &Execution, row: &[Value], waiting: &[Value]) -> Option<bool> {
        let exact = self.exact.filter(|_| engine.missing.is_empty())?;
        Some(hashing::whole(row.get(exact.ask)?)? == hashing::whole(waiting.get(exact.wait)?)?)
    }

    /// Join one row of the other side.
    pub fn pair(&self, engine: &Execution, outer: &[Value], row: &[Value], met: &mut Met, emit: Emit) -> Result<bool,SqlError> {
        engine.engine.check_cancel()?;
        let mut found = false;
        let keeps = matches!(self.step.kind,JoinKind::Right | JoinKind::Full);
        if keeps && met.matched.is_empty() { met.matched.resize(self.rows.count,false); }
        if admits(engine,&self.own,self.lookup.keys.before,row)? {
            for n in self.lookup.of(engine,row,&mut met.key)? {
                let Some(b) = self.rows.row(n) else { continue; };
                engine.engine.check_cancel()?;
                let same = self.same(engine,row,b);
                if same == Some(false) { continue; }
                let whole = row.len().saturating_add(self.width);
                // What the last row got after its columns, or a row that isn't one of these.
                if met.joined.len() < whole || met.shape != whole { met.joined.clear(); met.shape = whole; }
                if self.turned {
                    self.put(b,&mut met.joined,0);
                    lay(row,&mut met.joined,self.width);
                } else {
                    lay(row,&mut met.joined,0);
                    self.put(b,&mut met.joined,row.len());
                }
                met.joined.truncate(whole);
                let fits = if same.is_some() { self.step.complete(engine,&mut met.joined,None)? }
                    else { self.step.combined(engine,outer,&mut met.joined,None)? };
                if fits {
                    found = true;
                    if keeps { if let Some(hit) = met.matched.get_mut(n) { *hit = true; } }
                    if !emit(&mut met.joined)? { return Ok(false); }
                }
            }
        }
        if !found && matches!(self.step.kind,JoinKind::Left | JoinKind::Full) {
            if let Some(mut row) = self.step.padded(engine,outer,row,Side::Right)? { return emit(&mut row); }
        }
        Ok(true)
    }

    /// After the last row of the left side, what the right one has left.
    pub fn unmatched(&self, engine: &Execution, outer: &[Value], met: &Met, emit: Emit) -> Result<bool,SqlError> {
        if matches!(self.step.kind,JoinKind::Right | JoinKind::Full) {
            let mut whole = Vec::new();
            for n in 0..self.rows.count {
                if met.matched.get(n) == Some(&true) { continue; }
                let Some(b) = self.rows.row(n) else { continue; };
                self.put(b,&mut whole,0);
                if let Some(mut row) = self.step.padded(engine,outer,&whole,Side::Left)? { if !emit(&mut row)? { return Ok(false); } }
            }
        }
        engine.engine.memory.sub(self.lookup.bytes);
        Ok(true)
    }
}

/// Writes `row` over the values of `out` from `start` on.
fn lay(row: &[Value], out: &mut Row, start: usize) {
    for (n,v) in row.iter().enumerate() {
        match out.get_mut(start.saturating_add(n)) {
            Some(place) => place.refill(v),
            None => out.push(v.clone()),
        }
    }
}
