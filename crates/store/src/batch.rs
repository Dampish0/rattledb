//! Rows that lie next to one another, by column.
//!
//! A leaf of the committed image never changes, so the arrays made from its
//! rows are kept with it for the next query, as long as memory isn't short.
//! A row is only decoded when somebody asks for it.
use crate::codec::{self, Folded, Input};
use crate::leaves::{Haste, Hints, Leaf, Made, Pages, RowEntry, Run, Whole};
use crate::{corrupt, SnapshotGuard, SqlError, Tid, Txn};
use columns::{Maker, Part};
use std::sync::Arc;
use types::{Type, Value};

/// Some rows of one relation, those of one leaf or of several.
pub struct Batch<'a> {
    run: Run<'a>,
    /// One of the leaves by its number, its first row, and its rows.
    open: Option<(usize,usize,Arc<Vec<RowEntry>>)>,
}

impl Batch<'_> {
    /// The columns that [`Txn::batches`] was asked for. None for one that no
    /// array holds.
    pub fn columns(&self, wanted: &[usize]) -> Result<Vec<Option<Part>>,SqlError> {
        self.run.columns(wanted,|leaf,wanted| {
            let made = Leaf::gather(leaf,wanted,true)?;
            leaf.keep(wanted,&made);
            Ok(made)
        })
    }

    /// How many rows there are.
    pub fn count(&self) -> usize { self.run.rows() }

    /// Whether `apart` would give more than one.
    pub fn divides(&self) -> bool { self.run.len() > 1 }

    /// The same rows in smaller batches, while `visit` returns true.
    pub fn apart<F>(&self, mut visit: F) -> Result<bool,SqlError> where F: FnMut(&mut Batch) -> Result<bool,SqlError> {
        let mut n = 0usize;
        while let Some(run) = self.run.one(n) {
            if !visit(&mut Batch { run,open: None })? { return Ok(false); }
            n = n.saturating_add(1);
        }
        Ok(true)
    }

    /// Decodes the columns `keep` of row `n`, or all if that's empty, into `row`.
    pub fn row(&mut self, n: usize, keep: &[bool], row: &mut Vec<Value>) -> Result<Tid,SqlError> {
        let (tid,(_,_,bytes)) = self.entry(n)?;
        codec::decode_into(bytes.as_slice(),keep,row)?;
        Ok(*tid)
    }

    /// Row `n` as it is stored.
    fn entry(&mut self, n: usize) -> Result<&RowEntry,SqlError> {
        if !self.open.as_ref().map_or(false,|(_,from,rows)| n >= *from && n.saturating_sub(*from) < rows.len()) {
            // Most ask for one row after the other.
            let (mut at,mut from) = self.open.as_ref().filter(|o| n >= o.1).map_or((0,0),|o| (o.0,o.1));
            let leaf = loop {
                let leaf = self.run.leaf(at).ok_or_else(corrupt)?;
                let next = from.saturating_add(leaf.count());
                if n < next { break leaf; }
                at = at.saturating_add(1);
                from = next;
            };
            self.open = Some((at,from,Leaf::load(leaf,true)?));
        }
        let (_,from,rows) = self.open.as_ref().ok_or_else(corrupt)?;
        rows.get(n.saturating_sub(*from)).ok_or_else(corrupt)
    }
}

/// Where `packs` looks into a relation, and at how many rows there.
const SPOTS: usize = 8;
const LOOKS: usize = 16;

/// Has all rows visited.
fn never(_: &Whole) -> Result<bool,SqlError> { Ok(false) }

/// The rows of a relation as a statement sees them, some thousands of
/// neighbours at a time. Several threads can share them and take turns.
#[derive(Clone)]
pub struct Twigs { view: SnapshotGuard, rel: u32 }

/// Says whether [`Twigs`] are the same as before.
pub struct TwigsMark(Option<Pages<RowEntry>>);

impl Twigs {
    pub fn len(&self) -> usize { self.view.pages(self.rel).map_or(0,|p| p.twig_count()) }

    pub fn is_empty(&self) -> bool { self.len() == 0 }

    /// The columns `wanted`, in ascending order, of the rows with number `n`,
    /// if all of them are packed.
    pub fn whole(&self, n: usize, wanted: &[usize], hints: &mut Hints) -> Option<Whole> { self.view.pages(self.rel)?.whole(n,wanted,hints) }

    /// The addresses of the rows with number `n`.
    pub fn addresses(&self, n: usize) -> Result<Arc<crate::Tids>,SqlError> { self.view.pages(self.rel).ok_or_else(corrupt)?.addresses(n) }

    /// Which of them begin a part of a packed column of theirs, for `Packed::of`.
    pub fn edges(&self, n: usize) -> Vec<usize> { self.view.pages(self.rel).map_or(Vec::new(),|p| p.edges(n)) }

    /// What tells these rows from any others. Unlike `self` it holds no
    /// image, into which a transaction couldn't put changes any more.
    pub fn mark(&self) -> TwigsMark { TwigsMark(self.view.pages(self.rel).cloned()) }

    /// Whether these are the very rows that `mark` was made for.
    pub fn same(&self, mark: &TwigsMark) -> bool {
        matches!((self.view.pages(self.rel),&mark.0),(Some(a),Some(b)) if a.same(b))
    }

    /// How many rows have number `n`.
    pub fn rows(&self, n: usize) -> usize { self.view.pages(self.rel).map_or(0,|p| p.rows_of(n)) }

    /// Visits the rows with these numbers as [`Txn::batches`] does.
    pub fn batches<F>(&self, list: &[usize], wanted: &[usize], mut visit: F) -> Result<(),SqlError>
    where F: FnMut(&mut Batch) -> Result<bool,SqlError> {
        self.view.pages(self.rel).ok_or_else(corrupt)?.some_runs(list,wanted,&mut |run| visit(&mut Batch { run,open: None }))
    }
}

impl Txn {
    /// All rows of a relation. None if they aren't there in that form. This
    /// counts as reading all of them.
    pub fn twigs(&self, rel: u32) -> Result<Option<Twigs>,SqlError> {
        if self.temp.contains(rel) || self.part.is_some() { return Ok(None); }
        let Some(view) = self.sight(rel)?.filter(|view| !view.is_live()) else { return Ok(None); };
        self.read_relation(rel)?;
        Ok(Some(Twigs { view: view.clone(),rel }))
    }

    /// Whether rows here and there in a relation have a long value in one of
    /// these columns that a new row can get as it is stored.
    pub fn packs(&self, rel: u32, columns: &[usize]) -> Result<bool,SqlError> {
        let Some(twigs) = self.twigs(rel)? else { return Ok(false); };
        let (all,mut found,mut last) = (twigs.len(),false,None);
        for k in 0..SPOTS {
            let at = all.saturating_mul(k) / SPOTS;
            if at >= all || last == Some(at) { continue; }
            last = Some(at);
            twigs.batches(&[at],&[],|batch| {
                for n in 0..batch.count().min(LOOKS) {
                    if codec::long_in(batch.entry(n)?.1.2.as_slice(),columns)? { found = true; break; }
                }
                Ok(false)
            })?;
            if found { break; }
        }
        Ok(found)
    }

    /// Visits all rows of a relation in batches, while `visit` returns true.
    /// It can ask each for the columns `wanted`, which are in ascending
    /// order. False, and no visit, if they aren't there in that form.
    pub fn batches<F>(&self, rel: u32, wanted: &[usize], visit: F) -> Result<bool,SqlError>
    where F: FnMut(&mut Batch) -> Result<bool,SqlError> { self.stretched(rel,wanted,Haste::Some,&mut never,visit) }

    /// The same, but some thousands of neighbouring rows whose columns are
    /// packed are shown to `whole` first. If that says true, they are done.
    /// `brief` is for a visitor who has no use for more rows than a few, and
    /// for whom nobody should pack any.
    pub fn stretches<F>(&self, rel: u32, wanted: &[usize], brief: bool, whole: &mut dyn FnMut(&Whole) -> Result<bool,SqlError>, visit: F) -> Result<bool,SqlError>
    where F: FnMut(&mut Batch) -> Result<bool,SqlError> { self.stretched(rel,wanted,if brief { Haste::Brief } else { Haste::All },whole,visit) }

    fn stretched<F>(&self, rel: u32, wanted: &[usize], haste: Haste, whole: &mut dyn FnMut(&Whole) -> Result<bool,SqlError>, mut visit: F) -> Result<bool,SqlError>
    where F: FnMut(&mut Batch) -> Result<bool,SqlError> {
        if self.temp.contains(rel) { return Ok(false); }
        let Some(view) = self.sight(rel)?.filter(|view| !view.is_live()) else { return Ok(false); };
        self.read_relation(rel)?;
        let (part,of) = self.part.unwrap_or((0,1));
        view.runs(rel,part,of,wanted,haste,whole,|run| visit(&mut Batch { run,open: None }))?;
        Ok(true)
    }
}

/// Beside a table's columns, arrays can have what is known of a text without
/// a look at it, which may be packed: added to the number of a column, this
/// gives how many characters its texts have ...
pub const LETTERS: usize = 0x100_0000;
/// ... and this how many bytes.
pub const BYTES: usize = 0x200_0000;

/// The table's column that a column of arrays is about.
pub fn column_of(slot: usize) -> usize { slot % LETTERS }

/// The columns `wanted`, in ascending order, of the rows.
pub(crate) fn gather(rows: &[RowEntry], wanted: &[usize]) -> Result<Vec<Made>,SqlError> {
    let (own,sizes) = wanted.split_at(wanted.partition_point(|w| *w < LETTERS));
    let mut all = gathered(rows,own)?;
    for size in sizes { all.push(measured(rows,*size)?); }
    Ok(all)
}

/// The lengths of a column's texts.
fn measured(rows: &[RowEntry], slot: usize) -> Result<Made,SqlError> {
    let (column,letters) = (column_of(slot),slot < BYTES);
    let mut maker = Maker::new();
    for (_,(_,_,bytes)) in rows {
        let (mut input,count) = codec::values_of(bytes.as_slice())?;
        let mut at = 0usize;
        while at < column && at < count && !input.0.is_empty() {
            let tag = input.byte()?;
            if !codec::skip(&mut input,tag)? { return Ok(None); }
            at = at.saturating_add(1);
        }
        if at < column || at >= count || input.0.is_empty() { maker.gap(true); continue; }
        let size = match input.byte()? {
            0 => { maker.gap(false); continue; }
            6 => {
                let len = input.word()? as usize;
                let text = input.take(len)?;
                if letters { characters(text) } else { len }
            }
            codec::FOLDED => {
                let folded = Folded::read(&mut input)?;
                match folded.letters.filter(|_| letters) {
                    _ if folded.tag != 6 => return Ok(None),
                    Some(n) => n,
                    None if letters => characters(&folded.open()?),
                    None => folded.length,
                }
            }
            _ => return Ok(None),
        };
        maker.whole(Type::Int4,0,i64::from(i32::try_from(size).map_err(|_| corrupt())?));
    }
    Ok(maker.done().map(Arc::new))
}

/// How many characters a text has: the bytes that follow the first one of a character are 10xxxxxx.
fn characters(text: &[u8]) -> usize { text.iter().filter(|b| **b & 0xc0 != 0x80).count() }

fn gathered(rows: &[RowEntry], wanted: &[usize]) -> Result<Vec<Made>,SqlError> {
    let mut makers: Vec<Maker> = Vec::with_capacity(wanted.len());
    for _ in wanted { makers.push(Maker::new()); }
    if !wanted.is_empty() {
        for (_,(_,_,bytes)) in rows { split(bytes.as_slice(),wanted,&mut makers)?; }
    }
    Ok(makers.into_iter().map(|m| m.done().map(Arc::new)).collect())
}

/// Gives the values of one row to the makers of their columns.
fn split(bytes: &[u8], wanted: &[usize], makers: &mut [Maker]) -> Result<(),SqlError> {
    let mut input = Input(bytes);
    let count = match input.byte()? {
        1 => input.word()? as usize,
        2 => { input.word()?; usize::MAX }
        5 => { input.long()?; usize::MAX }
        _ => return Err(corrupt()),
    };
    let mut at = 0usize;
    for (slot,maker) in wanted.iter().zip(makers.iter_mut()) {
        while at < *slot && at < count && !input.0.is_empty() {
            let tag = input.byte()?;
            // This one, and those behind it, would have to be decoded.
            if !codec::skip(&mut input,tag)? { return refuse(wanted,makers,at); }
            at = at.saturating_add(1);
        }
        if at < *slot || at >= count || input.0.is_empty() { maker.gap(true); continue; }
        let tag = input.byte()?;
        at = at.saturating_add(1);
        if !one(&mut input,tag,maker)? { return refuse(wanted,makers,at); }
    }
    Ok(())
}

/// No arrays for the columns from `at` on.
fn refuse(wanted: &[usize], makers: &mut [Maker], at: usize) -> Result<(),SqlError> {
    for (slot,maker) in wanted.iter().zip(makers.iter_mut()) { if *slot >= at { maker.refuse(); } }
    Ok(())
}

/// The unpacked words of one array have no more bytes than this.
const WORDS: usize = 16 << 20;

/// One value. False if it has to be decoded to find its end.
fn one(input: &mut Input, tag: u8, maker: &mut Maker) -> Result<bool,SqlError> {
    match tag {
        0 => maker.gap(false),
        1 | 2 => maker.whole(Type::Bool,0,i64::from(tag == 2)),
        3 => maker.whole(Type::Int4,0,i64::from(input.word()? as i32)),
        4 => maker.whole(Type::Int8,0,input.long()? as i64),
        5 => maker.float(f64::from_bits(input.long()?)),
        6 | 8..=13 | 20 => {
            let len = input.word()? as usize;
            let bytes = input.take(len)?;
            match tag {
                6 => maker.word(Type::Text,bytes),
                8 => maker.word(Type::Bpchar,bytes),
                9 => maker.sent(Type::Numeric,bytes),
                10 => maker.sent(Type::Date,bytes),
                11 => maker.sent(Type::Time,bytes),
                12 => maker.sent(Type::Timestamp,bytes),
                13 => maker.sent(Type::Timestamptz,bytes),
                _ => maker.sent(Type::Int2,bytes),
            }
        }
        codec::FOLDED => {
            let folded = Folded::read(input)?;
            // What a few pages unpack to need not fit into memory. Then it goes row by row.
            if folded.tag != 6 || maker.size().saturating_add(folded.length) > WORDS { maker.refuse(); } else { maker.word(Type::Text,&folded.open()?); }
        }
        _ => {
            maker.refuse();
            return codec::skip(input,tag);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytes::Bytes;

    fn rows(values: &[Vec<Value>]) -> Vec<RowEntry> {
        let mut out = Vec::new();
        for v in values {
            let Ok(bytes) = crate::encode_row(v) else { panic!("not encoded"); };
            out.push(((1,out.len() as u16),(0,0,Bytes::whole(Arc::new(bytes)))));
        }
        out
    }

    /// Lengths and NULLs are known without the texts, which may be packed.
    #[test]
    fn lengths_of_texts() {
        let long = |c: char| c.to_string().repeat(4000);
        let all = [vec![Value::Int4(1),Value::Text("a\u{e4}".into())],vec![Value::Int4(2),Value::Text(long('b'))],vec![Value::Int4(3),Value::Null],
            vec![Value::Int4(4)],vec![Value::Int4(5),Value::Text(long('\u{20ac}'))]];
        let mut rows = Vec::new();
        for (n,v) in all.iter().enumerate() {
            let Ok(bytes) = crate::unstamped_row(v) else { panic!("not encoded"); };
            rows.push(((1,n as u16),(0,0,Bytes::whole(Arc::new(bytes)))));
        }
        let Ok(made) = gather(&rows,&[0,1,LETTERS + 1,BYTES + 1,BYTES]) else { panic!("corrupt"); };
        let [Some(_),Some(texts),Some(letters),Some(bytes),None] = made.as_slice() else { panic!("not the columns"); };
        assert!(Some(&**letters) == texts.lengths(false).as_ref() && Some(&**bytes) == texts.lengths(true).as_ref());
        assert!(letters.whole() == Some(&[2,4000,0,0,4000][..]) && bytes.whole() == Some(&[3,4000,0,0,12000][..]) && letters.absent);
    }

    #[test]
    fn columns_have_the_values_of_the_rows() {
        let number = |s: &str| types::parse_text(Type::Numeric,s).unwrap_or(Value::Null);
        let day = types::parse_text(Type::Date,"2026-12-26").unwrap_or(Value::Null);
        let all = [
            vec![Value::Int4(-1),Value::Text("a".into()),number("1.50"),day.clone(),Value::Bool(true),Value::Int8(i64::MIN),Value::Float8(0.5)],
            vec![Value::Null,Value::Text("b".into()),number("-0.25"),Value::Null,Value::Bool(false),Value::Int8(7),Value::Null],
            // From before the last columns were added.
            vec![Value::Int4(9),Value::Null],
        ];
        let Ok(made) = gather(&rows(&all),&[0,1,2,3,4,5,6]) else { panic!("corrupt"); };
        assert!(made.len() == 7);
        for (slot,column) in made.iter().enumerate() {
            let mut maker = Maker::new();
            for row in &all { match row.get(slot) { Some(v) => maker.value(v), None => maker.gap(true) } }
            assert!(column.as_deref() == maker.done().as_ref(), "{}", slot);
            assert!(column.is_some());
        }
        // Only some of them, and one that no row has.
        let Ok(some) = gather(&rows(&all),&[1,4,8]) else { panic!("corrupt"); };
        assert!(some.first() == made.get(1) && some.get(1) == made.get(4));
        assert!(some.get(2).and_then(|c| c.as_ref()).map(|c| (c.absent,c.count(&[true; 3]))) == Some((true,0)));
    }

    #[test]
    fn other_types_leave_the_rest_alone() {
        let all = [vec![Value::Int4(1),Value::Bytea(vec![1,2]),Value::Int4(2)],vec![Value::Int4(3),Value::Null,Value::Int8(4)]];
        let Ok(made) = gather(&rows(&all),&[0,1,2]) else { panic!("corrupt"); };
        let there: Vec<bool> = made.iter().map(|c| c.is_some()).collect();
        assert!(there == [true,false,false]);
        assert!(gather(&[((1,1),(0,0,Bytes::whole(Arc::new(vec![7]))))],&[0]).is_err());
    }
}
