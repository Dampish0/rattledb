//! Numbers the rows of one table: `row_number()`, `rank()` and `dense_rank()`
//! where that is the query's only window call.
//!
//! What decides the order of two rows, their partition, the sort keys and
//! which one came first, is put together as one number for each row. Sorting
//! those numbers takes a fraction of the time that sorting rows does, and
//! neighbours tell where a partition or a group of equal rows ends. Only then
//! are the rows made, from the arrays of their columns (see [`by_column`]):
//! those that the query around this one can need, if it says which numbers it
//! asks for.
use super::*;
use super::sink::Sink;
use bind::CmpOp;
use by_column::{Arrays, Input, Names, Test};
use columns::{Bits, Column, Data, Part, Seed};
use window::Rank;

/// How deeply an expression may nest.
const DEEP: usize = 8;

pub(super) struct Ranked<'s> {
    plan: &'s Plan,
    call: &'s window::Call,
    rank: Rank,
    table: &'s Table,
    outer: &'s [Value],
    tests: Vec<Test<'s>>,
    keys: Vec<Input<'s>>,
    /// The columns that the result is made of, or the sort of it.
    wanted: Vec<usize>,
    arrays: Arrays,
}

/// The values of one sort key as numbers in their order.
#[derive(Default)]
struct Codes {
    list: Vec<i64>,
    /// Which rows have a value. Empty if all do.
    there: Vec<bool>,
    /// The type and scale of the numbers, once there are any.
    kind: Option<(Kinds,u32)>,
    /// The texts, whose places the numbers are until `settle`.
    names: Names,
    /// What a NULL and the greatest value become, and the least value.
    low: i64,
    span: u128,
}

#[derive(Clone,Copy,PartialEq)]
enum Kinds { Number, Float, Word }

impl Codes {
    /// Adds the rows in `keep` of a batch. False if they can't be compared
    /// with the others as numbers.
    fn add(&mut self, c: &Column, keep: &[bool], seed: &Seed) -> bool {
        let gaps = c.ty == Type::Unknown || c.has_gaps();
        if gaps && self.there.is_empty() { self.there.resize(self.list.len(),true); }
        if gaps || !self.there.is_empty() {
            for (n,k) in keep.iter().enumerate() { if *k { self.there.push(c.ty != Type::Unknown && c.there(n)); } }
        }
        if c.ty == Type::Unknown {
            for k in keep { if *k { self.list.push(0); } }
            return true;
        }
        let kind = match &c.data { Data::Whole(_) | Data::Loose(..) => Kinds::Number, Data::Float(_) => Kinds::Float, Data::Words(_) => Kinds::Word };
        let (had,scale) = *self.kind.get_or_insert((kind,c.scale));
        if had != kind { return false; }
        match &c.data {
            Data::Whole(v) | Data::Loose(v,_) => {
                let by = if c.scale > scale {
                    let Some(by) = columns::power(c.scale.saturating_sub(scale)) else { return false; };
                    for x in &mut self.list { let Some(n) = x.checked_mul(by) else { return false; }; *x = n; }
                    self.kind = Some((kind,c.scale));
                    1
                } else {
                    let Some(by) = columns::power(scale.saturating_sub(c.scale)) else { return false; };
                    by
                };
                for (n,(x,k)) in v.iter().zip(keep).enumerate() {
                    if !*k { continue; }
                    let x = if gaps && !c.there(n) { 0 } else { *x };
                    let Some(x) = x.checked_mul(by) else { return false; };
                    self.list.push(x);
                }
            }
            Data::Float(v) => {
                for (x,k) in v.iter().zip(keep) { if *k { self.list.push((sorting::ranked(*x) ^ (1u64 << 63)) as i64); } }
            }
            Data::Words(words) => {
                let mut places: Vec<i64> = vec![-1; words.len()];
                for (n,k) in keep.iter().enumerate() {
                    if !*k { continue; }
                    if gaps && !c.there(n) { self.list.push(0); continue; }
                    let at = words.places().get(n).copied().unwrap_or(0) as usize;
                    let Some(place) = places.get_mut(at) else { return false; };
                    if *place < 0 { *place = i64::try_from(self.names.place(seed,words.word(at))).unwrap_or(0); }
                    self.list.push(*place);
                }
            }
        }
        true
    }

    /// Finds out how many bits the numbers need: the result.
    fn settle(&mut self) -> u32 {
        if self.names.count() > 0 {
            let mut order: Vec<usize> = (0..self.names.count()).collect();
            let names = &self.names;
            order.sort_by(|a,b| names.word(*a).cmp(names.word(*b)));
            let mut ranks = vec![0i64; order.len()];
            for (rank,n) in order.into_iter().enumerate() { if let Some(r) = ranks.get_mut(n) { *r = rank as i64; } }
            for x in &mut self.list { *x = usize::try_from(*x).ok().and_then(|n| ranks.get(n)).copied().unwrap_or(0); }
        }
        let (mut low,mut high) = (i64::MAX,i64::MIN);
        if self.there.is_empty() {
            for x in &self.list { low = low.min(*x); high = high.max(*x); }
        } else {
            for (x,there) in self.list.iter().zip(&self.there) { if *there { low = low.min(*x); high = high.max(*x); } }
        }
        if low > high { low = 0; high = 0; }
        self.low = low;
        self.span = i128::from(high).wrapping_sub(i128::from(low)) as u128;
        // A NULL is one more.
        let most = self.span.saturating_add(u128::from(!self.there.is_empty()));
        128u32.saturating_sub(most.leading_zeros())
    }

    /// The number of row `n` among those of all rows, from 0 on.
    #[inline]
    fn code(&self, n: usize, x: i64, key: &SortKey) -> u128 {
        let nulls = !self.there.is_empty();
        if nulls && self.there.get(n) == Some(&false) { return if key.nulls_first { 0 } else { self.span.wrapping_add(1) }; }
        let up = i128::from(x).wrapping_sub(i128::from(self.low)) as u128;
        let code = if key.descending { self.span.wrapping_sub(up) } else { up };
        code.wrapping_add(u128::from(nulls && key.nulls_first))
    }
}

/// What was read: for each row the batch and its place there, and of each
/// batch the columns that rows are made of.
#[derive(Default)]
struct Read {
    codes: Vec<Codes>,
    rows: Vec<(u32,u32)>,
    batches: Vec<Vec<Part>>,
    /// What it has counted as held.
    bytes: usize,
    seen: i64,
}

impl<'s> Ranked<'s> {
    /// None if the query is another one, or has something that arrays can't do.
    pub fn of(engine: &Execution, scan: &'s parallel::Scan) -> Option<Ranked<'s>> {
        let (plan,table,outer) = (scan.plan,scan.table,scan.outer);
        let width = table.columns.len();
        let [call] = plan.windows.as_slice() else { return None; };
        let rank = call.ranks()?;
        if !scan.path.whole() || scan.path.reads().0.is_some() || !plan.sets.is_empty() || !plan.srfs.is_empty() || !plan.group_srfs.is_empty()
            || plan.width != width || engine.work_budget.is_some() || !engine.missing.is_empty() || scan.test.is_some() != plan.filter.is_some()
            || !by_column::worth(engine,table) { return None; }
        let mut keys = Vec::new();
        for k in call.order().0 {
            // The array of a `character` has lost its type's name, but not its order.
            keys.push(Input::of(engine,&k.bound,outer,width,DEEP)?);
        }
        let tests = match &plan.filter { Some(f) => Test::all(engine,f,outer,width)?, None => Vec::new() };
        let mut reads = vec![false; width.saturating_add(outer.len())];
        if !plan.targets.iter().map(|t| &t.bound).chain(plan.sort.iter().map(|k| &k.bound)).all(|b| mark_columns(b,&mut reads)) { return None; }
        let wanted: Vec<usize> = reads.iter().take(width).enumerate().filter(|r| *r.1).map(|r| r.0).collect();
        if !wanted.iter().all(|n| table.columns.get(*n).map_or(false,|c| by_column::fits(c.ty) && c.ty != Type::Bpchar)) { return None; }
        let mut slots: BTreeSet<usize> = wanted.iter().copied().collect();
        for k in &keys { k.slots(&mut slots); }
        for t in &tests { t.slots(&mut slots); }
        Some(Ranked { plan,call,rank,table,outer,tests,keys,wanted,arrays: Arrays::new(table,slots) })
    }

    /// Puts the result's rows into `sink`. False if they have to be made in
    /// another way; then nothing has happened.
    pub fn run(&self, engine: &Execution, sink: &mut Sink) -> Result<bool,SqlError> {
        let mut read = Read::default();
        read.codes.resize_with(self.keys.len(),Codes::default);
        let done = self.read(engine,&mut read)? && self.number(engine,&mut read,sink)?;
        engine.engine.memory.sub(read.bytes);
        if done {
            let counters = &engine.engine.counters;
            counters.scan(self.table.oid,None,crate::settings::micros().unwrap_or(0));
            counters.tuples(self.table.oid,None,read.seen,0);
        }
        Ok(done)
    }

    fn read(&self, engine: &Execution, read: &mut Read) -> Result<bool,SqlError> {
        let db = engine.engine;
        let (learned,seed) = (RefCell::default(),Seed::new());
        let mut told = true;
        let all = db.tx()?.batches(self.table.oid,self.arrays.wanted(),|batch| {
            db.check_cancel()?;
            let from = self.arrays.load(batch,&learned)?;
            let mut bits = Bits::all(from.rows);
            read.seen = read.seen.saturating_add(i64::try_from(from.rows).unwrap_or(i64::MAX));
            told = by_column::every(&self.tests,engine,&from,&mut bits);
            if !told { return Ok(false); }
            let count = bits.count();
            if count == 0 { return Ok(true); }
            let keep = bits.list();
            let mut bytes = count.saturating_mul(self.keys.len().saturating_mul(8).saturating_add(8 + 16));
            for (k,codes) in self.keys.iter().zip(read.codes.iter_mut()) {
                let had = codes.names.size();
                told = k.values(engine,&from,&keep).map_or(false,|c| codes.add(&c,&keep,&seed));
                if !told { return Ok(false); }
                bytes = bytes.saturating_add(codes.names.size().saturating_sub(had));
            }
            let mut made = Vec::with_capacity(self.wanted.len());
            for n in &self.wanted {
                let Some(c) = from.part(*n) else { told = false; return Ok(false); };
                bytes = bytes.saturating_add(c.weight());
                made.push(c.clone());
            }
            engine.hold(bytes)?;
            read.bytes = read.bytes.saturating_add(bytes);
            let batch = u32::try_from(read.batches.len()).unwrap_or(u32::MAX);
            for (n,k) in keep.iter().enumerate() { if *k { read.rows.push((batch,n as u32)); } }
            read.batches.push(made);
            Ok(true)
        })?;
        Ok(all && told && u32::try_from(read.rows.len()).is_ok())
    }

    fn number(&self, engine: &Execution, read: &mut Read, sink: &mut Sink) -> Result<bool,SqlError> {
        let db = engine.engine;
        let (keys,split) = self.call.order();
        let mut bits = Vec::with_capacity(keys.len());
        for codes in &mut read.codes { bits.push(codes.settle()); db.check_cancel()?; }
        let own = 64u32.saturating_sub((read.rows.len() as u64).leading_zeros());
        let peers = bits.iter().skip(split).fold(own,|n,b| n.saturating_add(*b));
        let all = bits.iter().take(split).fold(peers,|n,b| n.saturating_add(*b));
        if all > 128 { return Ok(false); }
        let most = self.most(engine);
        let mut numbers = Numbers { rank: self.rank,own,peers,last: None,row: 0,shared: 0,dense: 0 };
        let mut row: Row = vec![Value::Null; self.plan.width];
        row.extend_from_slice(self.outer);
        let mut finished = Vec::new();
        let rows = &read.rows;
        let batches = &read.batches;
        let mut give = |code: u128| -> Result<(),SqlError> {
            let n = numbers.next(code);
            if n > most { return Ok(()); }
            db.check_cancel()?;
            let &(batch,at) = rows.get(numbers.place(code)).ok_or_else(scalar::bad)?;
            let from = batches.get(batch as usize).ok_or_else(scalar::bad)?;
            for (slot,c) in self.wanted.iter().zip(from) {
                if let Some(v) = row.get_mut(*slot) { *v = c.value_at(at as usize).ok_or_else(scalar::bad)?; }
            }
            finished.clear();
            finished.resize(self.plan.extra,Value::Null);
            window::put(&mut finished,self.call.at(),Value::Int8(n))?;
            self.plan.emit(engine,&row,&mut finished,&mut sink.output,usize::MAX)
        };
        // Each key is shifted in below those before it, and then the row's place.
        if all <= 64 {
            let mut list = vec![0u64; rows.len()];
            for ((codes,key),bits) in read.codes.iter().zip(keys).zip(&bits) {
                for (n,(to,x)) in list.iter_mut().zip(&codes.list).enumerate() { *to = to.checked_shl(*bits).unwrap_or(0) | codes.code(n,*x,key) as u64; }
                db.check_cancel()?;
            }
            for (n,to) in list.iter_mut().enumerate() { *to = to.checked_shl(own).unwrap_or(0) | n as u64; }
            list.sort_unstable();
            db.check_cancel()?;
            for code in list { give(u128::from(code))?; }
        } else {
            let mut list = vec![0u128; rows.len()];
            for ((codes,key),bits) in read.codes.iter().zip(keys).zip(&bits) {
                for (n,(to,x)) in list.iter_mut().zip(&codes.list).enumerate() { *to = to.checked_shl(*bits).unwrap_or(0) | codes.code(n,*x,key); }
                db.check_cancel()?;
            }
            for (n,to) in list.iter_mut().enumerate() { *to = to.checked_shl(own).unwrap_or(0) | n as u128; }
            list.sort_unstable();
            db.check_cancel()?;
            for code in list { give(code)?; }
        }
        Ok(true)
    }

    /// The greatest number that the query around this one can need.
    fn most(&self, engine: &Execution) -> i64 {
        let mut most = i64::MAX;
        for (op,b) in &self.plan.within {
            let limit = match (op,access::literal(engine,b,Type::Int8)) {
                (CmpOp::Lt,Some(Value::Int8(n))) => n.saturating_sub(1),
                (CmpOp::LtEq | CmpOp::Eq,Some(Value::Int8(n))) => n,
                _ => continue,
            };
            most = most.min(limit);
        }
        most
    }
}

/// Counts the rows of each partition in their order.
struct Numbers {
    rank: Rank,
    /// How many bits of a row's number are its place, and how many are that or a sort key.
    own: u32,
    peers: u32,
    last: Option<u128>,
    row: i64,
    /// The number that equal rows share, and that without gaps.
    shared: i64,
    dense: i64,
}

impl Numbers {
    fn next(&mut self, code: u128) -> i64 {
        let differs = |last: u128,bits: u32| (last ^ code).checked_shr(bits).unwrap_or(0) != 0;
        if self.last.map_or(true,|last| differs(last,self.peers)) { self.row = 0; self.dense = 0; }
        self.row = self.row.wrapping_add(1);
        if self.row == 1 || self.last.map_or(true,|last| differs(last,self.own)) { self.shared = self.row; self.dense = self.dense.wrapping_add(1); }
        self.last = Some(code);
        match self.rank { Rank::Row => self.row, Rank::Gaps => self.shared, Rank::Dense => self.dense }
    }

    /// Where the row was before the sort.
    fn place(&self, code: u128) -> usize { (code & 1u128.checked_shl(self.own).unwrap_or(0).wrapping_sub(1)) as usize }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(descending: bool, nulls_first: bool) -> SortKey {
        SortKey { bound: Bound::new(Kind::Column(0),Type::Int8,0),descending,nulls_first }
    }

    /// The codes follow the order of the values, whatever the scales, and
    /// NULLs are at the end that was asked for.
    #[test]
    fn codes_keep_the_order() {
        let mut codes = Codes::default();
        let seed = Seed::new();
        let mut maker = columns::Maker::new();
        for x in [5,-3] { maker.whole(Type::Numeric,0,x); }
        assert!(codes.add(&maker.done().unwrap(),&[true,true],&seed));
        let mut maker = columns::Maker::new();
        maker.whole(Type::Numeric,1,49);
        maker.gap(false);
        maker.whole(Type::Numeric,1,1000);
        assert!(codes.add(&maker.done().unwrap(),&[true,true,false],&seed));
        assert!(codes.settle() == 7);
        let all = |key: &SortKey| codes.list.iter().enumerate().map(|(n,x)| codes.code(n,*x,key)).collect::<Vec<_>>();
        assert!(all(&key(false,false)) == [80,0,79,81]);
        assert!(all(&key(true,true)) == [1,81,2,0]);
        assert!(all(&key(true,false)) == [0,80,1,81]);
    }

    #[test]
    fn texts_and_floats_are_in_order() {
        let seed = Seed::new();
        let mut maker = columns::Maker::new();
        for w in ["b","","ab","b"] { maker.word(Type::Text,w.as_bytes()); }
        let mut codes = Codes::default();
        assert!(codes.add(&maker.done().unwrap(),&[true; 4],&seed));
        assert!(codes.settle() == 2 && codes.list == [2,0,1,2]);
        let mut maker = columns::Maker::new();
        for x in [0.0,f64::NAN,-0.0,f64::NEG_INFINITY,1e300] { maker.float(x); }
        let mut codes = Codes::default();
        assert!(codes.add(&maker.done().unwrap(),&[true; 5],&seed));
        assert!(codes.settle() <= 64);
        let list: Vec<u128> = codes.list.iter().enumerate().map(|(n,x)| codes.code(n,*x,&key(false,false))).collect();
        assert!(list[0] == list[2] && list[3] == 0 && list[1] > list[4] && list[4] > list[0]);
    }

    #[test]
    fn equal_rows_share_a_number() {
        for (rank,expected) in [(Rank::Row,[1,2,3,4,1]),(Rank::Gaps,[1,1,3,4,1]),(Rank::Dense,[1,1,2,3,1])] {
            let mut numbers = Numbers { rank,own: 3,peers: 5,last: None,row: 0,shared: 0,dense: 0 };
            // A partition's bits, two of a sort key and three of the place.
            let codes = [0b0_01_000u128,0b0_01_100,0b0_10_001,0b0_11_010,0b1_00_011];
            assert!(codes.map(|c| numbers.next(c)) == expected);
            assert!(numbers.place(codes[2]) == 1);
        }
    }
}
