//! Finds the rows of one side of a join that can match a row of the other,
//! by the values that a condition says must be equal.
//!
//! The rows that wait keep only the columns that matter, and a hash of those
//! values. A row that asks gets the rows with the same hash, in their order.
//! The join tests its condition for them, so equal hashes prove nothing here.
use super::*;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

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
    /// Clients can't choose values with equal hashes without knowing it.
    seed: RandomState,
}

impl<'a> Keys<'a> {
    /// `on`, `pairs` and `hints` read `left` columns followed by `width` of
    /// the right side. The rows of that side wait, or those of the left one
    /// if the join is `turned`.
    pub fn of(on: Option<&'a Bound>, pairs: &'a [(Bound,Bound,bool)], hints: &'a [Bound], left: usize, width: usize, turned: bool) -> Keys<'a> {
        let all = if on.map_or(false,Bound::can_call) { Vec::new() } else { equal(on,pairs,hints,left,left.saturating_add(width)) };
        let fallible = all.iter().any(|(a,b)| !quiet(a) || !quiet(b));
        let (lefts,rights): (Vec<&Bound>,Vec<&Bound>) = all.into_iter().unzip();
        let (asks,waits,before,skip) = if turned { (rights,lefts,left,0) } else { (lefts,rights,0,left) };
        Keys { asks,waits,before,skip,fallible,seed: RandomState::new() }
    }

    /// The hash of `parts`, which read `row` as if it followed `skip` other
    /// columns. `key` is only a buffer.
    fn hash(&self, engine: &Execution, parts: &[&Bound], row: &[Value], skip: usize, key: &mut Vec<u8>) -> Result<u64,SqlError> {
        key.clear();
        let mut shifted = Vec::new();
        for b in parts {
            if let (Kind::Column(i) | Kind::WireColumn(i,_),true) = (&b.kind,engine.missing.is_empty()) {
                if let Some(v) = i.checked_sub(skip).and_then(|i| row.get(i)) {
                    if v.is_null() { return Ok(NOTHING); }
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
            catalog::encode_key_part(&v,key);
        }
        let mut hasher = self.seed.build_hasher();
        hasher.write(key);
        Ok(hasher.finish().min(NOTHING - 1))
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

/// Values of the left and of the right side that must be equal.
pub(super) fn equal<'a>(on: Option<&'a Bound>, pairs: &'a [(Bound,Bound,bool)], hints: &'a [Bound], left: usize, end: usize) -> Vec<(&'a Bound,&'a Bound)> {
    let mut all: Vec<(&'a Bound,&'a Bound)> = pairs.iter().map(|(a,b,_)| (a,b)).collect();
    for term in access::terms(on).into_iter().chain(hints) {
        if let Kind::Cmp(bind::CmpOp::Eq,a,b) = &term.kind { all.push((&**a,&**b)); }
    }
    all.into_iter().filter(|(a,b)| a.ty == b.ty && repeatable(a) && repeatable(b)).filter_map(|(a,b)| {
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
}

impl<'a> Gate<'a> {
    /// `wanted` says which of the columns matter; empty for all.
    pub fn of(keys: Keys<'a>, tests: Vec<&'a Bound>, wanted: &[bool]) -> Gate<'a> {
        let columns: Vec<usize> = wanted.iter().enumerate().filter(|(_,w)| **w).map(|(n,_)| n).collect();
        Gate { keys,tests,columns: (columns.len() < wanted.len()).then_some(columns) }
    }

    /// Whether other threads can do this.
    fn portable(&self, db: &Engine) -> bool { self.tests.iter().chain(&self.keys.waits).copied().all(|b| db.portable(b)) }

    /// Takes the row out, unless it can't match anything.
    fn take(&self, engine: &Execution, row: &mut Row, key: &mut Vec<u8>, held: &mut Held) -> Result<bool,SqlError> {
        if !admits(engine,&self.tests,self.keys.skip,row)? { return Ok(false); }
        self.keys.note(engine,row,key,&mut held.hashes)?;
        held.rows.push(match &self.columns {
            None => std::mem::take(row),
            Some(own) => own.iter().map(|&n| row.get_mut(n).map_or(Value::Null,|v| std::mem::replace(v,Value::Null))).collect(),
        });
        Ok(true)
    }
}

/// Gets the rows that wait, through a gate.
pub(super) type Rows<'a> = &'a dyn Fn(&Gate) -> Result<Held,SqlError>;

/// Rows that wait.
#[derive(Default)]
pub(super) struct Held {
    rows: Vec<Row>,
    hashes: Hashes,
}

impl Held {
    /// Rows that are counted already.
    pub fn all(engine: &Execution, gate: &Gate, rows: Vec<Row>) -> Result<Held,SqlError> {
        let (mut held,mut key) = (Held::default(),Vec::new());
        for mut row in rows {
            engine.engine.check_cancel()?;
            gate.take(engine,&mut row,&mut key,&mut held)?;
        }
        Ok(held)
    }

    /// The rows of a stored table.
    pub fn read(engine: &Execution, gate: &Gate, table: &Reading, policy: Option<&policies::Filter>) -> Result<Held,SqlError> {
        if !gate.portable(engine.engine) { return Held::all(engine,gate,table.rows(engine,policy)?); }
        let fill = |e: &Execution,row: &mut Row,key: &mut Vec<u8>,held: &mut Held| -> Result<bool,SqlError> {
            if gate.take(e,row,key,held)? {
                if let Some(row) = held.rows.last() { e.charge(row)?; }
            }
            Ok(true)
        };
        let mut held = Held::default();
        let shared = parallel::divided(engine,table.table,table.path.reads().0,table.helpers(engine,policy),&|e: &Execution,turn: &Turn| {
            let (mut own,mut key) = (Held::default(),Vec::new());
            let result = table.each(e,None,&mut |row| if turn.over() { Ok(false) } else { fill(e,row,&mut key,&mut own) });
            (result,own)
        },|own| {
            held.add(own);
            Ok(())
        })?;
        if !shared {
            let mut key = Vec::new();
            table.each(engine,policy,&mut |row| fill(engine,row,&mut key,&mut held))?;
        }
        Ok(held)
    }

    /// Puts other rows after these.
    fn add(&mut self, other: Held) {
        if self.rows.is_empty() { *self = other; return; }
        self.rows.extend(other.rows);
        if self.hashes.failed || other.hashes.failed { self.hashes = Hashes { list: Vec::new(),failed: true }; }
        else { self.hashes.list.extend(other.hashes.list); }
    }
}

/// Finds those of some rows that can match a row of the other side.
pub(crate) struct Lookup<'a> {
    keys: Keys<'a>,
    /// How many rows there are.
    count: usize,
    /// The rows, by some bits of their hashes, and where those of each value
    /// of these bits begin.
    order: Vec<(u64,usize)>,
    starts: Vec<usize>,
    /// What it has counted as held.
    pub bytes: usize,
}

impl<'a> Lookup<'a> {
    /// For all `rows` of the right side. See [`Keys::of`].
    pub fn new(engine: &Execution, on: Option<&'a Bound>, pairs: &'a [(Bound,Bound,bool)], hints: &'a [Bound], left: usize, width: usize, rows: &[Row]) -> Result<Lookup<'a>,SqlError> {
        let keys = Keys::of(on,pairs,hints,left,width,false);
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
        if count <= FEW || hashes.failed { keys.asks.clear(); }
        if keys.asks.is_empty() { return Ok(Lookup { keys,count,order: Vec::new(),starts: Vec::new(),bytes: 0 }); }
        let buckets = count.checked_next_power_of_two().unwrap_or(1);
        let bytes = count.saturating_mul(std::mem::size_of::<(u64,usize)>()).saturating_add(buckets.saturating_mul(std::mem::size_of::<usize>()));
        engine.hold(bytes)?;
        // First where each bucket ends. Filling them from behind leaves
        // where they begin, and the rows in their order.
        let mut starts = vec![0usize; buckets.saturating_add(1)];
        for &h in &hashes.list {
            if h == NOTHING { continue; }
            if let Some(n) = starts.get_mut(bucket(h,buckets)) { *n = n.saturating_add(1); }
        }
        let mut sum = 0usize;
        for n in &mut starts {
            sum = sum.saturating_add(*n);
            *n = sum;
        }
        let mut order = vec![(NOTHING,0usize); sum];
        for (n,&h) in hashes.list.iter().enumerate().rev() {
            if h == NOTHING { continue; }
            if let Some(end) = starts.get_mut(bucket(h,buckets)) {
                *end = end.saturating_sub(1);
                if let Some(place) = order.get_mut(*end) { *place = (h,n); }
            }
        }
        Ok(Lookup { keys,count,order,starts,bytes })
    }

    /// The places of the rows that `row` of the other side has to be compared
    /// with. `key` is only a buffer.
    pub fn of(&self, engine: &Execution, row: &[Value], key: &mut Vec<u8>) -> Result<Places<'_>,SqlError> {
        let every = Places { every: 0..self.count,same: [].iter(),hash: NOTHING };
        if self.keys.asks.is_empty() { return Ok(every); }
        let hash = match self.keys.hash(engine,&self.keys.asks,row,self.keys.before,key) {
            Err(_) if self.keys.fallible => return Ok(every),
            hash => hash?,
        };
        let n = bucket(hash,self.starts.len().saturating_sub(1));
        let same = match (self.starts.get(n),self.starts.get(n.saturating_add(1))) {
            (Some(&a),Some(&b)) if hash != NOTHING => self.order.get(a..b).unwrap_or_default(),
            _ => &[],
        };
        Ok(Places { every: 0..0,same: same.iter(),hash })
    }
}

/// Which of `buckets`, a power of two, a hash belongs to.
fn bucket(hash: u64, buckets: usize) -> usize { hash as usize & buckets.saturating_sub(1) }

/// See [`Lookup::of`].
pub(crate) struct Places<'b> {
    every: std::ops::Range<usize>,
    same: std::slice::Iter<'b,(u64,usize)>,
    hash: u64,
}

impl Iterator for Places<'_> {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        while let Some(&(h,n)) = self.same.next() {
            if h == self.hash { return Some(n); }
        }
        self.every.next()
    }
}

/// One side of a join, waiting for rows of the other: the right one, or the
/// left one of an inner join that is turned.
pub(super) struct Pairing<'a> {
    pub step: &'a Step,
    /// What a row of the other side needs to match anything.
    own: Vec<&'a Bound>,
    rows: Vec<Row>,
    /// Which columns these are, if not all.
    columns: Option<Vec<usize>>,
    /// How many columns there are.
    width: usize,
    pub lookup: Lookup<'a>,
    turned: bool,
}

/// What a [`Pairing`] has done with some rows of the other side.
#[derive(Default)]
pub(super) struct Met {
    /// Which of the waiting rows have been joined to something, if that matters.
    matched: Vec<bool>,
    joined: Row,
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
        let (gate,own) = Self::gate(step,wanted);
        let held = rows(&gate)?;
        Self::over(engine,step,gate,own,held,false)
    }

    /// For `rows` of the right side, which are counted already.
    pub fn with(engine: &Execution, step: &'a Step, rows: Vec<Row>) -> Result<Pairing<'a>,SqlError> {
        let (gate,own) = Self::gate(step,&[]);
        let held = Held::all(engine,&gate,rows)?;
        Self::over(engine,step,gate,own,held,false)
    }

    /// For an inner join, with `rows` of the left side.
    pub fn turned(engine: &Execution, step: &'a Step, rows: Vec<Row>) -> Result<Pairing<'a>,SqlError> {
        let (tests,own) = step.one_sided();
        let keys = Keys::of(step.on.as_ref(),&step.pairs,&step.hints,step.left_width,step.right_width,true);
        let gate = Gate::of(keys,tests,&[]);
        let held = Held::all(engine,&gate,rows)?;
        Self::over(engine,step,gate,own,held,true)
    }

    fn gate(step: &'a Step, wanted: &[bool]) -> (Gate<'a>,Vec<&'a Bound>) {
        let (own,others) = step.one_sided();
        // The other joins give back the rows of the right side without a match.
        let tests = if matches!(step.kind,JoinKind::Left | JoinKind::Inner) { others } else { Vec::new() };
        let keys = Keys::of(step.on.as_ref(),&step.pairs,&step.hints,step.left_width,step.right_width,false);
        (Gate::of(keys,tests,wanted),own)
    }

    fn over(engine: &Execution, step: &'a Step, gate: Gate<'a>, own: Vec<&'a Bound>, held: Held, turned: bool) -> Result<Pairing<'a>,SqlError> {
        let lookup = Lookup::over(engine,gate.keys,held.rows.len(),&held.hashes)?;
        let width = if turned { step.left_width } else { step.right_width };
        Ok(Pairing { step,own,rows: held.rows,columns: gate.columns,width,lookup,turned })
    }

    /// Adds a waiting row to `out` as it was.
    fn put(&self, row: &[Value], out: &mut Row) {
        let Some(columns) = &self.columns else { out.extend_from_slice(row); return; };
        let start = out.len();
        out.resize(start.saturating_add(self.width),Value::Null);
        for (&n,v) in columns.iter().zip(row) {
            if let Some(place) = out.get_mut(start.saturating_add(n)) { *place = v.clone(); }
        }
    }

    /// Join one row of the other side.
    pub fn pair(&self, engine: &Execution, outer: &[Value], row: &[Value], met: &mut Met, emit: Emit) -> Result<bool,SqlError> {
        engine.engine.check_cancel()?;
        let mut found = false;
        let keeps = matches!(self.step.kind,JoinKind::Right | JoinKind::Full);
        if keeps && met.matched.is_empty() { met.matched.resize(self.rows.len(),false); }
        if admits(engine,&self.own,self.lookup.keys.before,row)? {
            for n in self.lookup.of(engine,row,&mut met.key)? {
                let Some(b) = self.rows.get(n) else { continue; };
                engine.engine.check_cancel()?;
                met.joined.clear();
                if self.turned {
                    self.put(b,&mut met.joined);
                    met.joined.extend_from_slice(row);
                } else {
                    met.joined.extend_from_slice(row);
                    self.put(b,&mut met.joined);
                }
                if self.step.combined(engine,outer,&mut met.joined,None)? {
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
            for (n,b) in self.rows.iter().enumerate() {
                if met.matched.get(n) == Some(&true) { continue; }
                whole.clear();
                self.put(b,&mut whole);
                if let Some(mut row) = self.step.padded(engine,outer,&whole,Side::Left)? { if !emit(&mut row)? { return Ok(false); } }
            }
        }
        engine.engine.memory.sub(self.lookup.bytes);
        Ok(true)
    }
}
