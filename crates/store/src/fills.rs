//! Values that one statement gave to a column of many rows, kept beside them.
//!
//! An UPDATE that changes every row of a table would write each of them
//! again: a hundred bytes for a new value of four. A fill has the new values
//! alone, packed by column, with the addresses of their rows. The rows stay as
//! they are, in their pages and in the image, and whoever reads one has it put
//! together (`compose`).
//!
//! Fills of a table are numbered, and a row says after which of them it was
//! written (codec.rs, version five): the others apply to it, in the order of
//! their numbers. A row without a number was there before all of them. So a
//! place that a later row takes is no place of a fill any more, and to put a
//! row together twice changes nothing.
use crate::codec::{self, Input};
use crate::{corrupt, SqlError, Tid};
use columns::{Packed, Slice};
use std::sync::Arc;
use types::{Type, Value};

/// The most bytes that one packed value takes in a row, whatever its type.
const VALUE: usize = 32;

/// The fills of a table in the order of their numbers.
pub(crate) type Fills = Arc<Vec<Arc<Fill>>>;

/// Addresses of rows in rising order.
#[derive(Default, Debug, PartialEq)]
pub struct Tids {
    /// Each page with the place of its first row.
    pages: Vec<(u32,u32)>,
    slots: Vec<u16>,
}

impl Tids {
    /// Add one behind the others. False if it doesn't come after them.
    pub fn push(&mut self, tid: Tid) -> bool {
        match self.pages.last() {
            Some((page,_)) if *page == tid.0 => if self.slots.last().is_some_and(|s| *s >= tid.1) { return false; },
            Some((page,_)) if *page > tid.0 => return false,
            _ => {
                let Ok(from) = u32::try_from(self.slots.len()) else { return false; };
                self.pages.push((tid.0,from));
            }
        }
        self.slots.push(tid.1);
        true
    }

    pub fn len(&self) -> usize { self.slots.len() }

    pub fn is_empty(&self) -> bool { self.slots.is_empty() }

    /// The number of the page on which row `n` is, among those here.
    fn page(&self, n: usize) -> usize { self.pages.partition_point(|p| p.1 as usize <= n).saturating_sub(1) }

    pub fn get(&self, n: usize) -> Option<Tid> { Some((self.pages.get(self.page(n))?.0,*self.slots.get(n)?)) }

    /// How many come before `tid`, or with `along` up to it.
    pub fn before(&self, tid: Tid, along: bool) -> usize {
        let at = self.pages.partition_point(|p| p.0 < tid.0);
        let Some((page,from)) = self.pages.get(at).map(|p| (p.0,p.1 as usize)) else { return self.len(); };
        if page != tid.0 { return from; }
        let to = self.pages.get(at.saturating_add(1)).map_or(self.len(),|p| p.1 as usize);
        let slots = self.slots.get(from..to).unwrap_or(&[]);
        from.saturating_add(slots.partition_point(|s| *s < tid.1 || along && *s == tid.1))
    }

    /// Each page with the slots of its rows.
    pub(crate) fn pages(&self) -> impl Iterator<Item = (u32,&[u16])> {
        let ends = self.pages.iter().skip(1).map(|p| p.1 as usize).chain(std::iter::once(self.len()));
        self.pages.iter().zip(ends).map(|(p,to)| (p.0,self.slots.get(p.1 as usize..to).unwrap_or(&[])))
    }

    /// About how many bytes it takes.
    pub fn weight(&self) -> usize { self.slots.capacity().saturating_mul(2).saturating_add(self.pages.capacity().saturating_mul(8)) }
}

/// The new values of some neighbouring rows.
pub struct Chunk {
    pub(crate) tids: Arc<Tids>,
    pub(crate) values: Arc<Packed>,
}

impl Chunk {
    /// None if these don't go together, or for values that no row can take
    /// from an array.
    pub fn new(tids: Arc<Tids>, values: Arc<Packed>) -> Option<Chunk> {
        let plain = values.numbers() || matches!(values.ty(),Type::Float8);
        (plain && !tids.is_empty() && tids.len() == values.len()).then_some(Chunk { tids, values })
    }

    pub fn len(&self) -> usize { self.tids.len() }

    pub fn is_empty(&self) -> bool { self.tids.is_empty() }
}

/// What one statement wrote into one column.
pub struct Fill {
    /// Later fills of the table have higher numbers.
    pub(crate) number: u32,
    /// The transaction that wrote it, which is the `xmin` of the rows then.
    pub(crate) xmin: u32,
    pub(crate) column: usize,
    /// What the columns before this one are in a row that was stored without
    /// them, each as a row has it.
    before: Vec<Vec<u8>>,
    pub(crate) chunks: Vec<Arc<Chunk>>,
}

impl Fill {
    /// `before` has a value for each column before `column`; only those count
    /// that a row can lack. None if the chunks aren't in order.
    pub fn new(number: u32, xmin: u32, column: usize, before: &[Value], chunks: Vec<Arc<Chunk>>) -> Option<Fill> {
        let mut all = Vec::with_capacity(before.len());
        for v in before { all.push(codec::add_value(Vec::new(),v,true).ok()?); }
        Fill::known(number,xmin,column,all,chunks)
    }

    /// The same for values as rows have them.
    pub(crate) fn known(number: u32, xmin: u32, column: usize, before: Vec<Vec<u8>>, chunks: Vec<Arc<Chunk>>) -> Option<Fill> {
        if number == 0 || before.len() != column { return None; }
        for (a,b) in chunks.iter().zip(chunks.iter().skip(1)) {
            if a.tids.get(a.len().checked_sub(1)?)? >= b.tids.get(0)? { return None; }
        }
        Some(Fill { number, xmin, column, before, chunks })
    }

    /// The same as another transaction writes it.
    pub(crate) fn written_by(&self, xmin: u32) -> Fill {
        Fill { number: self.number, xmin, column: self.column, before: self.before.clone(), chunks: self.chunks.clone() }
    }

    pub(crate) fn before(&self) -> &[Vec<u8>] { &self.before }

    /// How many rows it is about.
    pub fn rows(&self) -> usize { self.chunks.iter().fold(0,|n,c| n.saturating_add(c.len())) }

    /// About how many bytes it takes in memory.
    pub(crate) fn weight(&self) -> usize { self.chunks.iter().fold(0,|n,c| n.saturating_add(c.tids.weight()).saturating_add(c.values.weight()).saturating_add(64)) }

    /// No row gets longer than by this.
    pub(crate) fn growth(&self) -> usize { self.before.iter().fold(VALUE,|n,b| n.saturating_add(b.len())).saturating_add(4) }

    /// The place of the first row that comes after `tid`.
    fn after(&self, tid: Tid) -> Seat {
        let chunk = self.chunks.partition_point(|c| c.tids.get(c.len().saturating_sub(1)).is_some_and(|last| last <= tid));
        Seat { chunk, at: self.chunks.get(chunk).map_or(0,|c| c.tids.before(tid,true)) }
    }

    /// The place of the row at `tid`, or of the first one after it.
    fn from(&self, tid: Tid) -> Seat {
        let chunk = self.chunks.partition_point(|c| c.tids.get(c.len().saturating_sub(1)).is_some_and(|last| last < tid));
        Seat { chunk, at: self.chunks.get(chunk).map_or(0,|c| c.tids.before(tid,false)) }
    }

    /// What it has for the row at `tid`.
    pub(crate) fn value(&self, tid: Tid) -> Option<Value> {
        let chunk = self.chunks.partition_point(|c| c.tids.get(c.len().saturating_sub(1)).is_some_and(|last| last < tid));
        let chunk = self.chunks.get(chunk)?;
        let at = chunk.tids.before(tid,false);
        if chunk.tids.get(at)? != tid { return None; }
        Slice::new(&chunk.values,0,chunk.len(),0).value_at(at)
    }
}

/// A place in a fill: that of a row, or behind the last one of a chunk.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Seat { pub chunk: usize, pub at: usize }

/// Goes through the rows of a fill together with those of the image.
pub(crate) struct Through<'a> { fill: &'a Fill, seat: Seat }

impl<'a> Through<'a> {
    pub(crate) fn new(fill: &'a Fill) -> Through<'a> { Through { fill, seat: Seat::default() } }

    /// Take the rows up to `last`, of which there are `count` if it is about
    /// all of them. Where the first of them is, and how many it has.
    pub(crate) fn upto(&mut self, last: Tid, count: usize) -> (Seat,usize) {
        let from = self.seat;
        if let Some(chunk) = self.fill.chunks.get(from.chunk) {
            let to = from.at.saturating_add(count);
            if count != 0 && chunk.tids.get(to.saturating_sub(1)) == Some(last) {
                self.seat = if to >= chunk.len() { Seat { chunk: from.chunk.saturating_add(1), at: 0 } } else { Seat { chunk: from.chunk, at: to } };
                return (from,count);
            }
        }
        let to = self.fill.after(last);
        let mut n = to.at;
        for c in self.fill.chunks.get(from.chunk..to.chunk).unwrap_or(&[]) { n = n.saturating_add(c.len()); }
        self.seat = to;
        (from,n.saturating_sub(from.at))
    }
}

/// Finds the values of a fill for rows in rising order.
pub(crate) struct Finder<'a> {
    fill: &'a Fill,
    chunk: usize,
    /// The chunk's values, if there is one.
    values: Option<Slice>,
    at: usize,
    /// The page that row `at` is on, among those of the chunk.
    page: usize,
}

impl<'a> Finder<'a> {
    pub(crate) fn new(fill: &'a Fill, seat: Seat) -> Finder<'a> {
        let mut new = Finder { fill, chunk: seat.chunk, values: None, at: seat.at, page: 0 };
        new.open();
        new
    }

    fn open(&mut self) {
        let chunk = self.fill.chunks.get(self.chunk);
        self.values = chunk.map(|c| Slice::new(&c.values,0,c.len(),0));
        self.page = chunk.map_or(0,|c| c.tids.page(self.at));
    }

    /// What the fill has for the row at `tid`, which comes after all that
    /// this was asked for before.
    pub(crate) fn next(&mut self, tid: Tid) -> Option<Value> {
        loop {
            let tids = &self.fill.chunks.get(self.chunk)?.tids;
            let Some(slot) = tids.slots.get(self.at) else {
                self.chunk = self.chunk.saturating_add(1);
                self.at = 0;
                self.open();
                continue;
            };
            while tids.pages.get(self.page.saturating_add(1)).is_some_and(|p| p.1 as usize <= self.at) { self.page = self.page.saturating_add(1); }
            let here = (tids.pages.get(self.page)?.0,*slot);
            if here > tid { return None; }
            let at = self.at;
            self.at = at.saturating_add(1);
            if here == tid { return self.values.as_ref()?.value_at(at); }
        }
    }
}

/// A new value for a row.
pub(crate) struct Patch<'a> { pub fill: &'a Fill, pub value: Value }

/// Puts a row together behind `out`: what is stored, with the new values of
/// `patches`, whose columns rise. All of them have a higher number than the
/// row, and there is one at least.
pub(crate) fn compose(mut out: Vec<u8>, bytes: &[u8], patches: &[Patch]) -> Result<Vec<u8>,SqlError> {
    let last = patches.iter().map(|p| p.fill).max_by_key(|f| f.number).ok_or_else(corrupt)?;
    out = codec::add_numbered(out,last.xmin,last.number);
    let start = out.len();
    let values = codec::values(bytes)?;
    // What is still to be looked at, and the column that it begins with. All
    // before it is in `out`, up to `copied`.
    let (mut input,mut at) = (Input(values),0usize);
    let mut copied = values;
    for patch in patches {
        let column = patch.fill.column;
        while at < column && !input.0.is_empty() {
            let tag = input.byte()?;
            if !codec::skip(&mut input,tag)? { out.truncate(start); return decoded(out,bytes,patches); }
            at = at.saturating_add(1);
        }
        let len = copied.len().checked_sub(input.0.len()).ok_or_else(corrupt)?;
        out.extend_from_slice(copied.get(..len).ok_or_else(corrupt)?);
        // It was stored without these.
        while at < column {
            out.extend_from_slice(patch.fill.before.get(at).ok_or_else(corrupt)?);
            at = at.saturating_add(1);
        }
        if !input.0.is_empty() {
            let tag = input.byte()?;
            if !codec::skip(&mut input,tag)? { out.truncate(start); return decoded(out,bytes,patches); }
        }
        at = at.saturating_add(1);
        copied = input.0;
        out = codec::add_value(out,&patch.value,true)?;
    }
    out.extend_from_slice(copied);
    Ok(out)
}

/// The same for a row with a value whose end only a decoder finds.
fn decoded(mut out: Vec<u8>, bytes: &[u8], patches: &[Patch]) -> Result<Vec<u8>,SqlError> {
    let mut row = codec::decode_row(bytes)?;
    for patch in patches {
        for n in row.len()..patch.fill.column {
            let mut one = vec![2,0,0,0,0];
            one.extend_from_slice(patch.fill.before.get(n).ok_or_else(corrupt)?);
            row.push(codec::decode_row(&one)?.pop().ok_or_else(corrupt)?);
        }
        match row.get_mut(patch.fill.column) { Some(v) => *v = patch.value.clone(), None => row.push(patch.value.clone()) }
    }
    // Nothing gets packed here: that would need its own feature bit.
    for v in &row { out = codec::add_value(out,v,true)?; }
    Ok(out)
}

/// What the row at `tid` is after the fills of its table, which are in the
/// order of their numbers. None if it is what is stored.
pub(crate) fn overlaid(tid: Tid, bytes: &[u8], fills: &[Arc<Fill>]) -> Result<Option<Vec<u8>>,SqlError> {
    let known = codec::number(bytes)?;
    if fills.last().is_none_or(|f| f.number <= known) { return Ok(None); }
    let mut patches: Vec<Patch> = Vec::new();
    for fill in fills {
        if fill.number <= known { continue; }
        let Some(value) = fill.value(tid) else { continue; };
        patch(&mut patches,Patch { fill, value });
    }
    if patches.is_empty() { return Ok(None); }
    compose(Vec::with_capacity(bytes.len().saturating_add(VALUE)),bytes,&patches).map(Some)
}

/// Does the same for rows whose addresses rise, one after the other.
pub(crate) struct Over<'a> {
    fills: &'a [Arc<Fill>],
    finders: Vec<Finder<'a>>,
}

impl<'a> Over<'a> {
    pub(crate) fn new(fills: &'a [Arc<Fill>]) -> Over<'a> { Over { fills, finders: Vec::new() } }

    pub(crate) fn row(&mut self, tid: Tid, bytes: &[u8]) -> Result<Option<Vec<u8>>,SqlError> {
        let Some(last) = self.fills.last() else { return Ok(None); };
        let known = codec::number(bytes)?;
        if last.number <= known { return Ok(None); }
        if self.finders.is_empty() { self.finders = self.fills.iter().map(|f| Finder::new(f,f.from(tid))).collect(); }
        let mut patches: Vec<Patch> = Vec::new();
        for (fill,finder) in self.fills.iter().zip(&mut self.finders) {
            if fill.number <= known { continue; }
            if let Some(value) = finder.next(tid) { patch(&mut patches,Patch { fill, value }); }
        }
        if patches.is_empty() { return Ok(None); }
        compose(Vec::with_capacity(bytes.len().saturating_add(VALUE)),bytes,&patches).map(Some)
    }
}

/// Add one that is later than the others.
pub(crate) fn patch<'a>(patches: &mut Vec<Patch<'a>>, new: Patch<'a>) {
    match patches.binary_search_by_key(&new.fill.column,|p| p.fill.column) {
        Ok(n) => if let Some(p) = patches.get_mut(n) { *p = new; },
        Err(n) => patches.insert(n.min(patches.len()),new),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use columns::Maker;

    /// The values of these rows for `column`, as many in a chunk as `each`.
    pub(crate) fn fill(number: u32, column: usize, before: &[Value], rows: &[(Tid,Value)], each: usize) -> Arc<Fill> {
        let mut chunks = Vec::new();
        for some in rows.chunks(each) {
            let (mut tids,mut maker) = (Tids::default(),Maker::new());
            for (tid,v) in some { assert!(tids.push(*tid)); maker.value(v); }
            let made = maker.done().and_then(|c| Packed::of(&[Arc::new(c)],&[0],&mut None));
            let Some(chunk) = made.and_then(|v| Chunk::new(Arc::new(tids),Arc::new(v))) else { panic!("no chunk"); };
            chunks.push(Arc::new(chunk));
        }
        let Some(fill) = Fill::new(number,900 + number,column,before,chunks) else { panic!("no fill"); };
        Arc::new(fill)
    }

    #[test]
    fn addresses_are_found() {
        let mut tids = Tids::default();
        let all: Vec<Tid> = (0..2000u32).filter(|n| n % 7 != 3).map(|n| (n / 60 * 2,(n % 60 + 1) as u16)).collect();
        for t in &all { assert!(tids.push(*t) && !tids.push(*t)); }
        assert!(!tids.push((0,1)) && tids.len() == all.len());
        for (n,t) in all.iter().enumerate() {
            assert!(tids.get(n) == Some(*t) && tids.before(*t,false) == n && tids.before(*t,true) == n + 1);
            // On a page that has none.
            assert!(tids.before((t.0 + 1,1),true) == all.partition_point(|a| a.0 <= t.0));
        }
        assert!(tids.get(all.len()).is_none() && tids.before((u32::MAX,1),false) == all.len());
    }

    #[test]
    fn rows_take_the_values_that_are_newer() {
        let old = [Value::Int4(1),Value::Text("one".to_string())];
        let of = |n: u32,column: usize,v: Value| fill(n,column,&vec![Value::Int8(77); column],&[((3,4),v)],1);
        let all = [of(1,1,Value::Int4(5)),of(2,4,Value::Bool(true)),of(3,1,Value::Null)];
        let stored = [crate::encode_row(&old),codec::encode_stamped(&old,41,&[])];
        for bytes in stored {
            let Ok(bytes) = bytes else { panic!("not encoded"); };
            let mut now = old.to_vec();
            for n in 0..=all.len() {
                match n {
                    1 => now = vec![Value::Int4(1),Value::Int4(5)],
                    2 => now.extend([Value::Int8(77),Value::Int8(77),Value::Bool(true)]),
                    3 => if let Some(v) = now.get_mut(1) { *v = Value::Null; },
                    _ => {}
                }
                let Ok(made) = overlaid((3,4),&bytes,&all[..n]) else { panic!("corrupt"); };
                assert!(made.is_some() == (n != 0));
                let row = made.unwrap_or(bytes.clone());
                assert!(crate::decode_row(&row) == Ok(now.clone()));
                assert!(n == 0 || codec::stamp(&row) == Ok(900 + n as u32) && codec::number(&row) == Ok(n as u32));
                // Once more changes nothing, and what is left makes it the last one.
                assert!(overlaid((3,4),&row,&all[..n]) == Ok(None));
                if let (Ok(Some(a)),Ok(b)) = (overlaid((3,4),&row,&all),overlaid((3,4),&bytes,&all)) { assert!(Some(a) == b); }
                assert!(overlaid((3,5),&bytes,&all) == Ok(None));
            }
        }
        // A composite value has no length in front of it.
        let odd = [Value::Record(2249,Box::new(vec![(Type::Int4,Value::Int4(6))]),Default::default()),Value::Int4(2)];
        if let Ok(bytes) = codec::encode_stamped(&odd,7,&[]) {
            let Ok(Some(row)) = overlaid((3,4),&bytes,&all) else { panic!("corrupt"); };
            let Ok(row) = crate::decode_row(&row) else { panic!("corrupt"); };
            assert!(row.len() == 5 && row.first() == odd.first() && row.get(1) == Some(&Value::Null));
        }
    }
}
