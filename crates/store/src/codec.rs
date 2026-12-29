//! Rows are self-describing. Version two adds the writing transaction's id
//! after the version byte; version one rows still decode. Version five has the
//! number of the last fill of its table after that (fills.rs). Preserve float bits and decimal
//! scale exactly, including values that compare equal as SQL keys.
use crate::corrupt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use types::{Numeric, SqlError, Type, Value};

fn large() -> SqlError {
    SqlError::new("54000", "row field or column count exceeds format limit".to_string())
}

/// Encode a row independently of the heap tuple size limit.
pub fn encode_row(row: &[Value]) -> Result<Vec<u8>, SqlError> {
    let mut out = vec![1];
    out.extend_from_slice(&u32::try_from(row.len()).map_err(|_| large())?.to_le_bytes());
    encode(out,row,None)
}

/// A table row, stamped with the transaction that wrote it: its `xmin`.
/// The writer's id takes the place of the value count, so the row is no
/// longer than in version one and the values run to its end. Long values are
/// packed, except in the columns for which `plain` is true.
pub(crate) fn encode_stamped(row: &[Value], xmin: u32, plain: &[bool]) -> Result<Vec<u8>, SqlError> {
    stamped(row,xmin,Way { plain,was: &[] })
}

/// The same for a row that takes the place of `old`. A long value that is
/// still the same stays packed as it is there, which saves most of the time.
pub(crate) fn encode_over(row: &[Value], xmin: u32, plain: &[bool], old: &[u8]) -> Result<Vec<u8>, SqlError> {
    stamped(row,xmin,Way { plain,was: &packed_of(old) })
}

/// Whether `encode_over` can gain something.
pub(crate) fn lengthy(row: &[Value]) -> bool {
    row.iter().any(|v| match v {
        Value::Text(s) => s.len() >= LONG,
        Value::Bytea(b) => b.len() >= LONG,
        Value::Json(_) | Value::Jsonb(_) => true,
        _ => false,
    })
}

/// How many bytes the value of a column takes that is packed.
pub(crate) fn folded_size(row: &[u8], column: usize) -> Option<usize> {
    packed_of(row).get(column)?.as_ref().map(|f| f.bytes.len())
}

/// The packed values of a row, by column. None from where that can't be told.
fn packed_of(row: &[u8]) -> Vec<Option<Folded<'_>>> {
    let mut found = Vec::new();
    let Ok((mut input,count)) = values_of(row) else { return found; };
    for _ in 0..count {
        let Ok(tag) = input.byte() else { break; };
        if tag == FOLDED {
            let Ok(f) = Folded::read(&mut input) else { break; };
            found.push(Some(f));
        } else {
            if !matches!(skip(&mut input,tag),Ok(true)) { break; }
            found.push(None);
        }
    }
    found
}

/// Where the values of a row begin, and how many there are at most.
pub(crate) fn values_of(row: &[u8]) -> Result<(Input<'_>,usize), SqlError> {
    let mut input = Input(row);
    let count = match input.byte()? {
        1 => input.word()? as usize,
        2 => { input.word()?; input.0.len() }
        5 => { input.long()?; input.0.len() }
        _ => return Err(corrupt()),
    };
    Ok((input,count))
}

/// What to do with the long values of a row.
#[derive(Clone,Copy)]
struct Way<'a> {
    /// The columns where they aren't packed.
    plain: &'a [bool],
    /// The packed ones of the row that was there before.
    was: &'a [Option<Folded<'a>>],
}

fn stamped(row: &[Value], xmin: u32, way: Way) -> Result<Vec<u8>, SqlError> {
    let mut out = Vec::with_capacity(room(row));
    out.push(2);
    out.extend_from_slice(&xmin.to_le_bytes());
    let mut out = encode(out,row,Some(way))?;
    // A row is kept for long, and packing leaves a good deal unused.
    if out.capacity().saturating_sub(out.len()) > SPARE { out.shrink_to_fit(); }
    Ok(out)
}

/// So many bytes behind a row are given back.
const SPARE: usize = 1000;

/// About how long an encoded row gets, so that it seldom has to move while it
/// grows.
fn room(row: &[Value]) -> usize {
    row.iter().fold(5usize, |n, v| n.saturating_add(match v {
        Value::Text(s) | Value::Bpchar(s) => s.len().saturating_add(5),
        Value::Null | Value::Bool(_) => 1,
        _ => 9,
    }))
}

/// A new row for `Txn::insert_encoded`, which puts the writer's id in its
/// place. Any thread can make one: it takes no transaction.
pub fn unstamped_row(row: &[Value]) -> Result<Vec<u8>, SqlError> { encode_stamped(row, 0, &[]) }

/// The same after other rows in `out`.
pub(crate) fn add_unstamped(mut out: Vec<u8>, row: &[Value], plain: &[bool]) -> Result<Vec<u8>, SqlError> {
    out.extend_from_slice(&[2, 0, 0, 0, 0]);
    encode(out,row,Some(Way { plain,was: &[] }))
}

/// `add_unstamped` for a row that has the values of `old`, a stored row, in
/// the columns `idle`, whatever `row` says of them. Their bytes are taken as
/// they are. False, and nothing added, if they aren't all to be found.
pub(crate) fn add_spliced(mut out: Vec<u8>, row: &[Value], plain: &[bool], old: &[u8], idle: &[bool]) -> Result<(Vec<u8>,bool), SqlError> {
    let start = out.len();
    out.extend_from_slice(&[2, 0, 0, 0, 0]);
    let (mut input,count) = values_of(old)?;
    let end = idle.iter().rposition(|i| *i).map_or(0,|n| n.saturating_add(1));
    if end > count || end > row.len() { out.truncate(start); return Ok((out,false)); }
    for (n,value) in row.iter().enumerate() {
        let mut stored: &[u8] = &[];
        if n < end && !input.0.is_empty() {
            let from = input.0;
            let tag = input.byte()?;
            if skip(&mut input,tag)? { stored = from.get(..from.len().saturating_sub(input.0.len())).unwrap_or_default(); }
        }
        if idle.get(n) != Some(&true) && (n >= end || !stored.is_empty()) {
            out = add_value(out,value,plain.get(n) == Some(&true))?;
        } else if stored.is_empty() {
            out.truncate(start);
            return Ok((out,false));
        } else { out.extend_from_slice(stored); }
    }
    Ok((out,true))
}

/// One more value of the table row at the end of `out`.
pub(crate) fn add_value(out: Vec<u8>, value: &Value, plain: bool) -> Result<Vec<u8>, SqlError> {
    encode(out,std::slice::from_ref(value),Some(Way { plain: &[plain],was: &[] }))
}

/// Where a stored row has a long value for a column of a new one, packed or not.
pub(crate) struct Span { pub(crate) column: usize, pub(crate) from: usize, pub(crate) to: usize }

/// See `Getter::keep`. Each of `columns` is one of the stored row and the one
/// of the new row that gets its value.
pub(crate) fn spans(bytes: &[u8], columns: &[(usize,usize)], row: &mut [Value]) -> Result<Option<Vec<Span>>, SqlError> {
    let (mut input,count) = values_of(bytes)?;
    let end = columns.last().map_or(0,|c| c.0.saturating_add(1));
    if end > count { return Ok(None); }
    let mut spans = Vec::new();
    for n in 0..end {
        if input.0.is_empty() { return Ok(None); }
        let start = input.0;
        let tag = input.byte()?;
        if !skip(&mut input,tag)? { return Ok(None); }
        if !columns.iter().any(|c| c.0 == n) { continue; }
        let size = start.len().saturating_sub(input.0.len());
        let Some(slot) = row.get_mut(n) else { return Ok(None); };
        if !passes(tag,size) {
            *slot = single(start.get(..size).unwrap_or_default())?;
            continue;
        }
        *slot = Value::Text(String::new());
        let from = bytes.len().saturating_sub(start.len());
        for &(_,column) in columns.iter().filter(|c| c.0 == n) { spans.push(Span { column,from,to: from.saturating_add(size) }); }
    }
    Ok(Some(spans))
}

/// The one value that `stored` has.
pub(crate) fn single(stored: &[u8]) -> Result<Value, SqlError> {
    if let [FOLDED,rest @ ..] = stored { return Folded::read(&mut Input(rest))?.value(); }
    let mut row = vec![2, 0, 0, 0, 0];
    row.extend_from_slice(stored);
    decode_row(&row)?.pop().ok_or_else(corrupt)
}

/// Whether a new row can get a value of so many bytes with its tag as it is
/// stored: a packed one, or one of a type that is packed and so long that it
/// would have been, had that saved enough.
fn passes(tag: u8, size: usize) -> bool { tag == FOLDED || size > LONG && matches!(tag,6 | 15 | 16 | 22) }

/// Whether one of these columns of a stored row has a value that `passes`.
pub(crate) fn long_in(bytes: &[u8], columns: &[usize]) -> Result<bool, SqlError> {
    let (mut input,count) = values_of(bytes)?;
    let end = columns.iter().max().map_or(0,|n| n.saturating_add(1));
    for n in 0..end.min(count) {
        if input.0.is_empty() { break; }
        let tag = input.byte()?;
        let left = input.0.len();
        if tag == FOLDED && columns.contains(&n) { return Ok(true); }
        if !skip(&mut input,tag)? { break; }
        if passes(tag,left.saturating_sub(input.0.len())) && columns.contains(&n) { return Ok(true); }
    }
    Ok(false)
}

/// Which of the long values that aren't packed are tried once more on their way
/// into new rows. As a rule somebody has tried them all in vain. But one from
/// before 0.7.0 or of a column that stays plain may pack after all. So one of
/// some is tried, and once that gains something, all others are.
#[derive(Default)]
pub(crate) struct Retry { passed: usize, gains: bool }

impl Retry {
    fn turn(&mut self) -> bool {
        let turn = self.gains || self.passed % 16 == 0;
        self.passed = self.passed.wrapping_add(1);
        turn
    }
}

/// `encode_stamped` for a row that gets some of its values from `kept`.
pub(crate) fn encode_kept(row: &[Value], xmin: u32, plain: &[bool], kept: &crate::Kept, retry: &mut Retry) -> Result<Vec<u8>, SqlError> {
    let mut out = Vec::with_capacity(room(row).saturating_add(kept.size()));
    out.push(2);
    out.extend_from_slice(&xmin.to_le_bytes());
    for (n,value) in row.iter().enumerate() {
        let plain = plain.get(n) == Some(&true);
        match kept.at(n) {
            Some(bytes) if bytes.first() != Some(&FOLDED) && !plain && retry.turn() => {
                let start = out.len();
                out = add_value(out,&single(bytes)?,false)?;
                if out.get(start) == Some(&FOLDED) { retry.gains = true; }
            }
            Some(bytes) => out.extend_from_slice(bytes),
            None => out = add_value(out,value,plain)?,
        }
    }
    if out.capacity().saturating_sub(out.len()) > SPARE { out.shrink_to_fit(); }
    Ok(out)
}

/// The tag of a packed value: then its own tag, the length of its bytes, that
/// of the packed ones as `pack` makes them, and those.
pub(crate) const FOLDED: u8 = 61;

/// Shorter values aren't worth the time. PostgreSQL has the same limit.
pub const LONG: usize = 2000;

/// No value has more bytes than this.
const MOST: usize = 0x3fff_ffff;

/// Set in the own tag of a text whose characters take one byte each.
const NARROW: u8 = 0x80;

/// Whether this process has packed a value yet.
static FOLDS: AtomicBool = AtomicBool::new(false);

/// Whether rows made by this process may have packed values. Then the
/// directory has to say so before one of them gets there: `Txn::declare`.
pub(crate) fn folded() -> bool { FOLDS.load(Ordering::Acquire) }

/// Whether this process has tried to pack a value in vain.
static FAILS: AtomicBool = AtomicBool::new(false);

pub(crate) fn failed() -> bool { FAILS.load(Ordering::Relaxed) }

/// Add a long value packed, if that saves an eighth. False, and nothing added, if not.
/// `was` is what the row had there before.
fn fold(out: &mut Vec<u8>, tag: u8, bytes: &[u8], was: Option<&Folded>) -> Result<bool, SqlError> {
    if bytes.len() < LONG || bytes.len() > MOST { return Ok(false); }
    if let Some(w) = was.filter(|w| w.tag == tag && w.length == bytes.len() && pack::packs(w.bytes,bytes)) {
        out.extend_from_slice(&[FOLDED,if w.letters.is_some() { tag | NARROW } else { tag }]);
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&u32::try_from(w.bytes.len()).map_err(|_| large())?.to_le_bytes());
        out.extend_from_slice(w.bytes);
        FOLDS.store(true,Ordering::Release);
        return Ok(true);
    }
    let start = out.len();
    let narrow = if tag == 6 && bytes.is_ascii() { NARROW } else { 0 };
    out.extend_from_slice(&[FOLDED,tag | narrow]);
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    let place = out.len();
    out.extend_from_slice(&[0; 4]);
    let from = out.len();
    if !pack::pack(bytes,bytes.len().saturating_sub(bytes.len() / 8),out) {
        out.truncate(start);
        if !FAILS.load(Ordering::Relaxed) { FAILS.store(true,Ordering::Relaxed); }
        return Ok(false);
    }
    let size = u32::try_from(out.len().saturating_sub(from)).map_err(|_| large())?;
    out.get_mut(place..from).ok_or_else(corrupt)?.copy_from_slice(&size.to_le_bytes());
    FOLDS.store(true,Ordering::Release);
    Ok(true)
}

/// A packed value as a row has it.
pub(crate) struct Folded<'a> {
    /// The tag that it would have as it is.
    pub(crate) tag: u8,
    /// How many bytes it has then.
    pub(crate) length: usize,
    /// How many characters a text has, if that can be told.
    pub(crate) letters: Option<usize>,
    bytes: &'a [u8],
}

impl<'a> Folded<'a> {
    /// What comes after the tag.
    pub(crate) fn read(input: &mut Input<'a>) -> Result<Folded<'a>, SqlError> {
        let tag = input.byte()?;
        let length = input.word()? as usize;
        let size = input.word()? as usize;
        let own = tag & !NARROW;
        if !matches!(own,6 | 15 | 16 | 22) || own != 6 && own != tag { return Err(corrupt()); }
        Ok(Folded { tag: own,length,letters: (own != tag).then_some(length),bytes: input.take(size)? })
    }

    /// Its bytes. Damaged ones never get more memory than a value may have.
    pub(crate) fn open(&self) -> Result<Vec<u8>, SqlError> {
        if self.length > MOST || !pack::possible(self.bytes.len(),self.length) { return Err(corrupt()); }
        let mut out = vec![0; self.length];
        pack::unpack(self.bytes,&mut out).ok_or_else(corrupt)?;
        Ok(out)
    }

    fn value(&self) -> Result<Value, SqlError> {
        let bytes = self.open()?;
        Ok(match self.tag {
            6 => Value::Text(String::from_utf8(bytes).map_err(|_| corrupt())?),
            22 => Value::Bytea(bytes),
            16 => Value::jsonb(types::Jsonb::decode(&bytes).map_err(|_| corrupt())?),
            _ => types::stored(types::Type::Json,&bytes).map_err(|_| corrupt())?,
        })
    }
}

/// Whether a row says that this transaction wrote it.
pub(crate) fn written_by(row: &[u8], xmin: u32) -> bool {
    matches!(row.first(),Some(2 | 5)) && row.get(1..5) == Some(&xmin.to_le_bytes()[..])
}

/// Put the writer's id into a row that has been encoded without it.
pub(crate) fn mark_writer(bytes: &mut [u8], xmin: u32) -> Result<(), SqlError> {
    bytes.get_mut(1..5).ok_or_else(corrupt)?.copy_from_slice(&xmin.to_le_bytes());
    Ok(())
}

/// A row of a private set for the transaction that puts it into the store.
pub(crate) fn restamp(bytes: &Arc<Vec<u8>>, xmin: u32) -> Result<Arc<Vec<u8>>, SqlError> {
    let mut input = Input(bytes);
    match input.byte()? {
        2 if input.word()? == xmin => return Ok(bytes.clone()),
        5 => {
            if input.word()? == xmin { return Ok(bytes.clone()); }
            let out = add_numbered(Vec::with_capacity(bytes.len()),xmin,input.word()?);
            return Ok(Arc::new([out.as_slice(),input.0].concat()));
        }
        1 | 2 => {}
        _ => return Err(corrupt()),
    }
    let mut out = vec![2];
    out.extend_from_slice(&xmin.to_le_bytes());
    out.extend_from_slice(input.0);
    Ok(Arc::new(out))
}

/// Whether a stored row has more than `n` values.
pub(crate) fn longer(bytes: &[u8], n: usize) -> Result<bool, SqlError> {
    let mut input = Input(bytes);
    match input.byte()? {
        1 => return Ok(input.word()? as usize > n),
        2 => { input.word()?; }
        5 => { input.long()?; }
        _ => return Err(corrupt()),
    }
    for _ in 0..n {
        if input.0.is_empty() { return Ok(false); }
        let tag = input.byte()?;
        if !skip(&mut input, tag)? { return Ok(decode_row(bytes)?.len() > n); }
    }
    Ok(!input.0.is_empty())
}

/// A row written before version two counts as frozen, PostgreSQL's id 2.
pub(crate) const FROZEN_XID: u32 = 2;

/// Takes a whole row or the first tuple of a long one (crate::spill).
pub(crate) fn stamp(bytes: &[u8]) -> Result<u32, SqlError> {
    let mut input = Input(crate::spill::start(bytes));
    match input.byte()? {
        1 => Ok(FROZEN_XID),
        2 | 5 => input.word(),
        _ => Err(corrupt()),
    }
}

/// The head of a row that was written after fill `number` of its table.
pub(crate) fn add_numbered(mut out: Vec<u8>, xmin: u32, number: u32) -> Vec<u8> {
    out.push(5);
    out.extend_from_slice(&xmin.to_le_bytes());
    out.extend_from_slice(&number.to_le_bytes());
    out
}

/// The same row written after fill `number` of its table, if it isn't already.
pub(crate) fn numbered(bytes: &Arc<Vec<u8>>, number: u32) -> Result<Arc<Vec<u8>>, SqlError> {
    let mut input = Input(bytes);
    let xmin = match input.byte()? {
        _ if number == 0 => return Ok(bytes.clone()),
        1 => { input.word()?; FROZEN_XID }
        2 => input.word()?,
        5 => {
            let xmin = input.word()?;
            if input.word()? >= number { return Ok(bytes.clone()); }
            xmin
        }
        _ => return Err(corrupt()),
    };
    let mut out = add_numbered(Vec::with_capacity(input.0.len().saturating_add(9)),xmin,number);
    out.extend_from_slice(input.0);
    Ok(Arc::new(out))
}

/// After which fill of its table a row was written, 0 for one that says
/// nothing. Takes a whole row or the first tuple of a long one.
pub(crate) fn number(bytes: &[u8]) -> Result<u32, SqlError> {
    let mut input = Input(crate::spill::start(bytes));
    match input.byte()? {
        1 | 2 => Ok(0),
        5 => { input.word()?; input.word() }
        _ => Err(corrupt()),
    }
}

/// The values of a row, without its head.
pub(crate) fn values(bytes: &[u8]) -> Result<&[u8], SqlError> {
    let mut input = Input(bytes);
    match input.byte()? {
        1 | 2 => { input.word()?; }
        5 => { input.long()?; }
        _ => return Err(corrupt()),
    }
    Ok(input.0)
}

/// `way` is None where no value may be packed.
fn encode(mut out: Vec<u8>, row: &[Value], way: Option<Way>) -> Result<Vec<u8>, SqlError> {
    for (n,v) in row.iter().enumerate() {
        let folds = way.map_or(false,|w| w.plain.get(n) != Some(&true));
        let was = way.and_then(|w| w.was.get(n)).and_then(Option::as_ref);
        match v {
            Value::Null => out.push(0),
            Value::Bool(b) => out.push(if *b { 2 } else { 1 }),
            Value::Int4(n) => {
                out.push(3);
                out.extend_from_slice(&n.to_le_bytes());
            }
            Value::Int8(n) => {
                out.push(4);
                out.extend_from_slice(&n.to_le_bytes());
            }
            Value::Float8(n) => {
                out.push(5);
                out.extend_from_slice(&n.to_bits().to_le_bytes());
            }
            Value::Xid(x) => {
                out.push(33);
                out.extend_from_slice(&x.to_le_bytes());
            }
            Value::Xid8(n) => {
                out.push(58);
                out.extend_from_slice(&n.to_le_bytes());
            }
            Value::Snapshot(old,s) => {
                out.push(if *old { 60 } else { 59 });
                let bytes = s.send();
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Value::Lsn(n) => {
                out.push(57);
                out.extend_from_slice(&n.to_le_bytes());
            }
            Value::Tid(block,line) => {
                out.push(34);
                out.extend_from_slice(&block.to_le_bytes());
                out.extend_from_slice(&u32::from(*line).to_le_bytes());
            }
            Value::Enum(id,rank,label) => {
                out.push(30);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&rank.to_le_bytes());
                out.extend_from_slice(&u32::try_from(label.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(label.as_bytes());
            }
            // A field of a user type needs the field's type beside it.
            Value::Record(id,fields,_) if fields.iter().any(|(t,_)| matches!(t.element().unwrap_or(*t),types::Type::Named(_))) => {
                out.push(36);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&u32::try_from(fields.len()).map_err(|_| large())?.to_le_bytes());
                for (t,_) in fields.iter() {
                    out.push(u8::from(t.element().is_some()));
                    out.extend_from_slice(&t.element().unwrap_or(*t).oid().to_le_bytes());
                }
                let values: Vec<Value> = fields.iter().map(|f| f.1.clone()).collect();
                let bytes = encode_row(&values)?;
                out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Value::Record(id,..) => {
                let bytes = types::send(v)?;
                out.push(31);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Value::Array(types::Type::Named(id),a) => {
                let bytes = a.send_with(*id,|x| encode_row(std::slice::from_ref(x)))?;
                out.push(32);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Value::Text(s) if folds && s.len() >= LONG && fold(&mut out,6,s.as_bytes(),was)? => {}
            Value::Text(s) | Value::Bpchar(s) => {
                out.push(if matches!(v, Value::Bpchar(_)) { 8 } else { 6 });
                out.extend_from_slice(&u32::try_from(s.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Value::TsVector(_) | Value::TsQuery(_) => {
                let bytes = types::send(v)?;
                out.push(if matches!(v, Value::TsVector(_)) { 37 } else { 38 });
                out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Value::Citext(s) => {
                out.push(35);
                out.extend_from_slice(&u32::try_from(s.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Value::Bit(b) | Value::Varbit(b) => {
                let bytes = b.send();
                out.push(if matches!(v, Value::Bit(_)) { 39 } else { 40 });
                out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Value::Hstore(h) => {
                let bytes = h.send();
                out.push(41);
                out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Value::Ltree(_) | Value::Lquery(_) | Value::Ltxtquery(_) => {
                let bytes = types::send(v)?;
                out.push(match v { Value::Ltree(_) => 54, Value::Lquery(_) => 55, _ => 56 });
                out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Value::Xml(s) => {
                out.push(53);
                out.extend_from_slice(&u32::try_from(s.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Value::Money(n) => {
                out.push(42);
                out.extend_from_slice(&n.to_le_bytes());
            }
            Value::Geo(g) => {
                use types::Type::*;
                let bytes = g.send();
                out.push(match types::Type::of_geo(g.kind()) {
                    Point => 43, Lseg => 44, Path => 45, Rect => 46, Polygon => 47, Line => 48, _ => 49,
                });
                out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            // A user's range: the family's OIDs, then each range's flags and
            // bounds as a row.
            Value::Range(t,s) if matches!(t,types::Type::Named(_)) => {
                let types::spans::Span::User(family,multi,_) = s.as_ref() else { return Err(corrupt()); };
                let parts = types::spans::user_parts(s).ok_or_else(corrupt)?;
                out.push(if *multi { 51 } else { 50 });
                for x in [family.0,family.1,family.2] { out.extend_from_slice(&x.oid().to_le_bytes()); }
                out.extend_from_slice(&u32::try_from(parts.len()).map_err(|_| large())?.to_le_bytes());
                for (lo,hi,flags) in parts {
                    out.push(match flags { None => 0, Some("[]") => 3, Some("[)") => 1, Some("(]") => 2, Some(_) => 4 });
                    let bytes = encode_row(&[lo.cloned().unwrap_or(Value::Null),hi.cloned().unwrap_or(Value::Null)])?;
                    out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                    out.extend_from_slice(&bytes);
                }
            }
            // New tags share a length prefix. Tag 7 remains the legacy decimal.
            other => {
                let tag = match types::type_of(other) {
                    types::Type::Numeric => 9,
                    types::Type::Date => 10,
                    types::Type::Time => 11,
                    types::Type::Timestamp => 12,
                    types::Type::Timestamptz => 13,
                    types::Type::Interval => 14,
                    types::Type::Json => 15,
                    types::Type::Jsonb => 16,
                    types::Type::JsonPath => 17,
                    types::Type::Array(25) => 18,
                    types::Type::Timetz => 19,
                    types::Type::Int2 => 20,
                    types::Type::Float4 => 21,
                    types::Type::Bytea => 22,
                    types::Type::Uuid => 23,
                    types::Type::Inet => 24,
                    types::Type::Cidr => 25,
                    types::Type::Macaddr => 26,
                    types::Type::Macaddr8 => 27,
                    types::Type::Array(_) => 28,
                    t if t.family().is_some() => 29,
                    _ => return Err(corrupt()),
                };
                let bytes = match other {
                    Value::Jsonb(j) => j.encode()?,
                    Value::Range(t,_) => {
                        let mut b = t.oid().to_le_bytes().to_vec();
                        b.extend_from_slice(&types::send(other)?);
                        b
                    }
                    _ => types::send(other)?,
                };
                if folds && matches!(tag,15 | 16 | 22) && fold(&mut out,tag,&bytes,was)? { continue; }
                out.push(tag);
                out.extend_from_slice(&u32::try_from(bytes.len()).map_err(|_| large())?.to_le_bytes());
                out.extend_from_slice(&bytes);
            }
        }
    }
    Ok(out)
}

pub(crate) struct Input<'a>(pub(crate) &'a [u8]);

impl<'a> Input<'a> {
    #[inline]
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], SqlError> {
        let (bytes,rest) = self.0.split_at_checked(n).ok_or_else(corrupt)?;
        self.0 = rest;
        Ok(bytes)
    }

    #[inline]
    pub(crate) fn byte(&mut self) -> Result<u8, SqlError> {
        let (&first,rest) = self.0.split_first().ok_or_else(corrupt)?;
        self.0 = rest;
        Ok(first)
    }

    #[inline]
    pub(crate) fn short(&mut self) -> Result<u16, SqlError> {
        let mut bytes = [0; 2];
        bytes.copy_from_slice(self.take(2)?);
        Ok(u16::from_le_bytes(bytes))
    }

    #[inline]
    pub(crate) fn word(&mut self) -> Result<u32, SqlError> {
        let mut bytes = [0; 4];
        bytes.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(bytes))
    }

    #[inline]
    pub(crate) fn long(&mut self) -> Result<u64, SqlError> {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(bytes))
    }
}

/// Decode exactly one row. Never allocate from an unchecked length.
pub fn decode_row(bytes: &[u8]) -> Result<Vec<Value>, SqlError> {
    decode(bytes,MAX_NESTING,&[])
}

/// Decode a row for a reader that wants some of its values. `keep` is empty
/// for all of them, or says it for every column of the relation. The others
/// are NULL, also those that the row was stored without if it holds
/// everything that is wanted.
pub(crate) fn decode_wanted(bytes: &[u8], keep: &[bool]) -> Result<Vec<Value>, SqlError> {
    decode(bytes,MAX_NESTING,keep)
}

/// A value as a row has it, for a reader that only writes it down.
pub enum Field<'a> {
    Null,
    Bool(bool),
    Int2(i16),
    Int4(i32),
    Int8(i64),
    Text(&'a str),
}

/// `show` gives no text that is longer than this once it is unpacked.
const SHOWN: usize = 1 << 16;

/// Give `each` the values of the columns `shown` in this order, each with its
/// place in `shown`, or None for a column that the row was stored without.
/// None if one has another type than `Field` knows, or if `each` says no.
pub(crate) fn show(bytes: &[u8], shown: &[usize], each: &mut dyn FnMut(usize,Option<Field<'_>>) -> bool) -> Option<()> {
    let mut start = Input(bytes);
    let count = match start.byte().ok()? {
        1 => start.word().ok()? as usize,
        2 => { start.word().ok()?; usize::MAX }
        5 => { start.long().ok()?; usize::MAX }
        _ => return None,
    };
    let (mut input,mut at) = (Input(start.0),0usize);
    for (i,&n) in shown.iter().enumerate() {
        if n < at { (input,at) = (Input(start.0),0); }
        while at < n.min(count) && !input.0.is_empty() {
            let tag = input.byte().ok()?;
            if !skip(&mut input,tag).ok()? { return None; }
            at = at.saturating_add(1);
        }
        if at < n || n >= count || input.0.is_empty() {
            // One of the first kind has as many values as it says.
            if count != usize::MAX && n < count || !each(i,None) { return None; }
            continue;
        }
        let whole;
        let field = match input.byte().ok()? {
            0 => Field::Null,
            FOLDED => {
                let folded = Folded::read(&mut input).ok()?;
                // The caller has room for a row of few bytes.
                if folded.tag != 6 || folded.length > SHOWN { return None; }
                whole = folded.open().ok()?;
                Field::Text(std::str::from_utf8(&whole).ok()?)
            }
            1 => Field::Bool(false),
            2 => Field::Bool(true),
            3 => Field::Int4(input.word().ok()? as i32),
            4 => Field::Int8(input.long().ok()? as i64),
            6 => {
                let size = input.word().ok()? as usize;
                Field::Text(std::str::from_utf8(input.take(size).ok()?).ok()?)
            }
            20 => {
                let size = input.word().ok()? as usize;
                Field::Int2(i16::from_be_bytes(input.take(size).ok()?.try_into().ok()?))
            }
            _ => return None,
        };
        at = at.saturating_add(1);
        if !each(i,Some(field)) { return None; }
    }
    Some(())
}

/// Puts the key that an index of the columns `keys` has for a row behind
/// `out`, as the tree stores it, and says whether one of its values is NULL.
/// `columns` has the types and the order. None, with something left behind
/// `out`, if a value is missing or of another type than most.
pub(crate) fn spell(bytes: &[u8], keys: &[usize], columns: &[btree::Column], out: &mut Vec<u8>) -> Option<bool> {
    use btree::Plain;
    let mut start = Input(bytes);
    let count = match start.byte().ok()? {
        1 => start.word().ok()? as usize,
        2 => { start.word().ok()?; usize::MAX }
        5 => { start.long().ok()?; usize::MAX }
        _ => return None,
    };
    let from = out.len();
    let (mut input,mut at,mut nulls) = (Input(start.0),0usize,false);
    if keys.len() != columns.len() { return None; }
    for (&n,column) in keys.iter().zip(columns) {
        if n < at { (input,at) = (Input(start.0),0); }
        if n >= count { return None; }
        while at < n {
            let tag = input.byte().ok()?;
            if !skip(&mut input,tag).ok()? { return None; }
            at = at.saturating_add(1);
        }
        let value = match input.byte().ok()? {
            0 => { nulls = true; Plain::Null }
            tag @ (1 | 2) => Plain::Bool(tag == 2),
            3 => Plain::Int4(input.word().ok()? as i32),
            4 => Plain::Int8(input.long().ok()? as i64),
            tag @ (6 | 10..=13 | 20 | 22 | 23) => {
                let size = input.word().ok()? as usize;
                let bytes = input.take(size).ok()?;
                match tag {
                    6 => Plain::Text(bytes),
                    10 => Plain::Date(i32::from_be_bytes(bytes.try_into().ok()?)),
                    11 => Plain::Stamp(Type::Time, i64::from_be_bytes(bytes.try_into().ok()?)),
                    12 => Plain::Stamp(Type::Timestamp, i64::from_be_bytes(bytes.try_into().ok()?)),
                    13 => Plain::Stamp(Type::Timestamptz, i64::from_be_bytes(bytes.try_into().ok()?)),
                    20 => Plain::Int2(i16::from_be_bytes(bytes.try_into().ok()?)),
                    22 => Plain::Bytea(bytes),
                    _ => Plain::Uuid(bytes.try_into().ok()?),
                }
            }
            _ => return None,
        };
        at = at.saturating_add(1);
        if !btree::plain_onto(out,column,&value) { return None; }
    }
    btree::Spec::fits(out.len().saturating_sub(from)).then_some(nulls)
}

/// `decode_wanted` into a row that is left from before, whatever it holds.
/// A scan that keeps few of its rows doesn't have to make a new one for each.
pub(crate) fn decode_into(bytes: &[u8], keep: &[bool], row: &mut Vec<Value>) -> Result<(), SqlError> {
    if row.capacity() == 0 { row.reserve(keep.len()); }
    fill(bytes,MAX_NESTING,keep,row)
}

/// Step over a value that starts with `tag`. False for one that has to be
/// decoded to find its end.
#[inline]
pub(crate) fn skip(input: &mut Input, tag: u8) -> Result<bool, SqlError> {
    let size = match tag {
        0..=2 => 0,
        3 | 33 => 4,
        4 | 5 | 34 | 42 | 57 | 58 => 8,
        7 => 20,
        30..=32 => {
            input.take(if tag == 30 { 8 } else { 4 })?;
            input.word()? as usize
        }
        FOLDED => {
            input.take(5)?;
            input.word()? as usize
        }
        6 | 8..=29 | 35 | 37..=41 | 43..=49 | 53..=56 | 59 | 60 => input.word()? as usize,
        _ => return Ok(false),
    };
    input.take(size)?;
    Ok(true)
}

/// How deep composite values and arrays of them may hold one another. The
/// engine allows types 32 levels deep, and each level can also be an array.
const MAX_NESTING: usize = 100;

fn decode(bytes: &[u8],depth: usize,keep: &[bool]) -> Result<Vec<Value>,SqlError> {
    let mut row = Vec::with_capacity(keep.len());
    fill(bytes,depth,keep,&mut row)?;
    Ok(row)
}

/// Put `value` at `n`, which is in the row or right after it.
#[inline]
fn place(row: &mut Vec<Value>, n: usize, value: Value) {
    match row.get_mut(n) {
        Some(slot) => *slot = value,
        None => row.push(value),
    }
}

/// Make the value at `n` a NULL. Mostly it is one already.
#[inline]
fn blank(row: &mut Vec<Value>, n: usize) {
    match row.get_mut(n) {
        Some(Value::Null) => {}
        Some(slot) => *slot = Value::Null,
        None => row.push(Value::Null),
    }
}

fn fill(bytes: &[u8],depth: usize,keep: &[bool],row: &mut Vec<Value>) -> Result<(),SqlError> {
    let mut input = Input(bytes);
    let (count, to_end) = match input.byte()? {
        1 => (input.word()? as usize, false),
        // Each value takes at least a byte, which bounds the count.
        2 => {
            input.word()?;
            (input.0.len(), true)
        }
        5 => {
            input.long()?;
            (input.0.len(), true)
        }
        _ => return Err(corrupt()),
    };
    if count > input.0.len() {
        return Err(corrupt());
    }
    // Nobody asked for anything from here on.
    let end = if keep.is_empty() { usize::MAX } else { keep.iter().rposition(|k| *k).map_or(0,|n| n.saturating_add(1)) };
    let mut seen = 0usize;
    for n in 0..count {
        if n >= end {
            for n in n..keep.len() { blank(row,n); }
            row.truncate(keep.len());
            return Ok(());
        }
        if to_end && input.0.is_empty() {
            break;
        }
        let tag = input.byte()?;
        if keep.get(n) == Some(&false) && skip(&mut input,tag)? {
            blank(row,n);
            seen = n.saturating_add(1);
            continue;
        }
        let value = match tag {
            0 => { blank(row,n); seen = n.saturating_add(1); continue; }
            FOLDED => Folded::read(&mut input)?.value()?,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => {
                let new = input.word()? as i32;
                if let Some(Value::Int4(old)) = row.get_mut(n) { *old = new; seen = n.saturating_add(1); continue; }
                Value::Int4(new)
            }
            4 => {
                let new = input.long()? as i64;
                if let Some(Value::Int8(old)) = row.get_mut(n) { *old = new; seen = n.saturating_add(1); continue; }
                Value::Int8(new)
            }
            6 => {
                let size = input.word()? as usize;
                let text = std::str::from_utf8(input.take(size)?).map_err(|_| corrupt())?;
                match row.get_mut(n) {
                    Some(slot) => slot.write_text(text),
                    None => row.push(Value::Text(text.to_string())),
                }
                seen = n.saturating_add(1);
                continue;
            }
            9 => {
                let size = input.word()? as usize;
                Value::Number(Numeric::recv(input.take(size)?).map_err(|_| corrupt())?)
            }
            5 => Value::Float8(f64::from_bits(input.long()?)),
            8 => {
                let n = input.word()? as usize;
                Value::Bpchar(String::from_utf8(input.take(n)?.to_vec()).map_err(|_| corrupt())?)
            }
            tag @ 54..=56 => {
                let ty = match tag {
                    54 => types::Type::Ltree,
                    55 => types::Type::Lquery,
                    _ => types::Type::Ltxtquery,
                };
                let n = input.word()? as usize;
                types::stored(ty, input.take(n)?).map_err(|_| corrupt())?
            }
            35 => {
                let n = input.word()? as usize;
                Value::Citext(String::from_utf8(input.take(n)?.to_vec()).map_err(|_| corrupt())?)
            }
            7 => {
                let mut raw = [0; 16];
                raw.copy_from_slice(input.take(16)?);
                let scale = input.word()?;
                if scale > 30 { return Err(corrupt()); }
                let s = format!("{}e-{}", i128::from_le_bytes(raw), scale);
                Value::Number(Numeric::parse(&s).map_err(|_| corrupt())?)
            }
            tag @ 10..=27 => {
                use types::Type::*;
                let ty = [Date, Time, Timestamp, Timestamptz, Interval, Json, Jsonb, JsonPath, Array(25), Timetz,
                    Int2, Float4, Bytea, Uuid, Inet, Cidr, Macaddr, Macaddr8]
                    .get((tag - 10) as usize).copied().ok_or_else(corrupt)?;
                let n = input.word()? as usize;
                let b = input.take(n)?;
                if ty == Jsonb {
                    Value::jsonb(types::Jsonb::decode(b).map_err(|_| corrupt())?)
                } else {
                    types::stored(ty, b).map_err(|_| corrupt())?
                }
            }
            tag @ 37..=41 => {
                let ty = match tag {
                    41 => types::Type::Hstore,
                    37 => types::Type::TsVector,
                    38 => types::Type::TsQuery,
                    39 => types::Type::Bit,
                    _ => types::Type::Varbit,
                };
                let n = input.word()? as usize;
                types::stored(ty, input.take(n)?).map_err(|_| corrupt())?
            }
            tag @ 43..=49 => {
                use types::Type::*;
                let ty = [Point, Lseg, Path, Rect, Polygon, Line, Circle].get((tag - 43) as usize).copied().ok_or_else(corrupt)?;
                let n = input.word()? as usize;
                types::stored(ty, input.take(n)?).map_err(|_| corrupt())?
            }
            tag @ (50 | 51) if depth > 0 => {
                let mut oids = [types::Type::Unknown;3];
                for x in &mut oids {
                    let oid = input.word()?;
                    *x = types::Type::scalar(oid).or_else(|| types::Type::extended(oid)).unwrap_or(types::Type::Named(oid));
                }
                let [range,multi,subtype] = oids;
                let count = input.word()? as usize;
                if count > input.0.len() { return Err(corrupt()); }
                let mut parts = Vec::new();
                for _ in 0..count {
                    let flags = match input.byte()? {
                        0 => None, 1 => Some("[)"), 2 => Some("(]"), 3 => Some("[]"), 4 => Some("()"), _ => return Err(corrupt()),
                    };
                    let n = input.word()? as usize;
                    let mut row = decode(input.take(n)?,depth-1,&[])?;
                    let (Some(hi),Some(lo),true) = (row.pop(),row.pop(),row.is_empty()) else { return Err(corrupt()); };
                    parts.push(((!lo.is_null()).then_some(lo),(!hi.is_null()).then_some(hi),flags));
                }
                types::spans::user_value((range,multi,subtype),tag == 51,parts).map_err(|_| corrupt())?
            }
            33 => Value::Xid(input.word()?),
            57 => Value::Lsn(input.long()?),
            58 => Value::Xid8(input.long()?),
            tag @ (59 | 60) => {
                let n = input.word()? as usize;
                Value::Snapshot(tag == 60,Box::new(types::xids::Snapshot::receive(input.take(n)?).ok_or_else(corrupt)?))
            }
            42 => Value::Money(input.long()? as i64),
            53 => {
                let n = input.word()? as usize;
                Value::Xml(String::from_utf8(input.take(n)?.to_vec()).map_err(|_| corrupt())?)
            }
            34 => {
                let block = input.word()?;
                Value::Tid(block,u16::try_from(input.word()?).map_err(|_| corrupt())?)
            }
            30 => {
                let id = input.word()?;
                let rank = input.word()?;
                let n = input.word()? as usize;
                Value::Enum(id,rank,std::str::from_utf8(input.take(n)?).map_err(|_| corrupt())?.into())
            }
            31 => {
                let id = input.word()?;
                let n = input.word()? as usize;
                types::record(id,input.take(n)?).map_err(|_| corrupt())?
            }
            32 if depth > 0 => {
                let id = input.word()?;
                let n = input.word()? as usize;
                let array = types::Array::recv_with(input.take(n)?,id,|bytes| {
                    let mut row = decode(bytes,depth-1,&[])?;
                    match row.pop() {
                        Some(v @ (Value::Enum(oid,..) | Value::Record(oid,..))) if oid == id && row.is_empty() => Ok(v),
                        Some(v @ Value::Range(types::Type::Named(oid),_)) if oid == id && row.is_empty() => Ok(v),
                        _ => Err(corrupt()),
                    }
                })?;
                Value::Array(types::Type::Named(id),std::sync::Arc::new(array))
            }
            36 if depth > 0 => {
                let id = input.word()?;
                let count = input.word()? as usize;
                if count > input.0.len() {
                    return Err(corrupt());
                }
                let mut shape = Vec::new();
                for _ in 0..count {
                    let array = input.byte()? != 0;
                    let oid = input.word()?;
                    let ty = types::Type::scalar(oid).or_else(|| types::Type::extended(oid)).ok_or_else(corrupt)?;
                    shape.push(if array { ty.array() } else { ty });
                }
                let n = input.word()? as usize;
                let values = decode(input.take(n)?,depth-1,&[])?;
                if values.len() != shape.len() {
                    return Err(corrupt());
                }
                Value::record(id,shape.into_iter().zip(values).collect(),None)
            }
            tag @ (28 | 29) => {
                let n = input.word()? as usize;
                let mut b = Input(input.take(n)?);
                let ty = if tag == 29 {
                    types::Type::scalar(b.word()?).filter(|t| t.family().is_some()).ok_or_else(corrupt)?
                } else {
                    let oid = u32::from_be_bytes(b.0.get(8..12).ok_or_else(corrupt)?.try_into().map_err(|_| corrupt())?);
                    types::Type::scalar(oid).ok_or_else(corrupt)?.array()
                };
                types::stored(ty,b.0).map_err(|_| corrupt())?
            }
            _ => return Err(corrupt()),
        };
        place(row,n,value);
        seen = n.saturating_add(1);
    }
    if !input.0.is_empty() {
        return Err(corrupt());
    }
    row.truncate(seen);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `longer` tells the length that `decode_row` finds, whatever the values,
    /// and gets by with bytes that somebody cut.
    #[test]
    fn longer_like_decoded() {
        let numeric = types::parse_text(types::Type::Numeric,"-12.50").unwrap_or(Value::Null);
        let array = types::parse_text(types::Type::Array(25),"{a,NULL}").unwrap_or(Value::Null);
        let all = [Value::Int4(-5),Value::Null,Value::Text("a\u{e9}".into()),numeric,Value::Float8(1.5),array,Value::Bool(true),Value::Int8(7)];
        for len in 0..=all.len() {
            let bytes = encode_row(all.get(..len).unwrap_or(&[])).unwrap_or_default();
            assert!(!bytes.is_empty());
            for n in 0..10 { assert!(matches!(longer(&bytes,n),Ok(l) if l == (len > n)), "{} {}", len, n); }
            for cut in 0..bytes.len() { for n in 0..10 { let _ = longer(bytes.get(..cut).unwrap_or(&[]),n); } }
        }
    }

    /// `show` gives what `decode_row` has, in any order, or nothing at all.
    #[test]
    fn shown_like_decoded() {
        let row = vec![Value::Int4(-5),Value::Null,Value::Text("a\u{e9}".into()),Value::Bool(true),Value::Int8(i64::MIN),Value::Int2(7),
            Value::Bool(false),Value::Text("".into())];
        let bytes = encode_row(&row).unwrap_or_default();
        assert!(!bytes.is_empty());
        let same = |value: &Value, field: &Field<'_>| match (value,field) {
            (Value::Null,Field::Null) => true,
            (Value::Bool(a),Field::Bool(b)) => a == b,
            (Value::Int2(a),Field::Int2(b)) => a == b,
            (Value::Int4(a),Field::Int4(b)) => a == b,
            (Value::Int8(a),Field::Int8(b)) => a == b,
            (Value::Text(a),Field::Text(b)) => a.as_bytes() == b.as_bytes(),
            _ => false,
        };
        for shown in [&[][..],&[0],&[7],&[0,1,2,3,4,5,6,7],&[7,3,3,0,5],&[2,1,6]] {
            let mut seen = Vec::new();
            let all = show(&bytes,shown,&mut |i,field| {
                let good = match (shown.get(i).and_then(|n| row.get(*n)),&field) { (Some(v),Some(f)) => same(v,f), _ => false };
                seen.push((i,good));
                true
            });
            assert!(all.is_some() && seen.len() == shown.len() && seen.iter().enumerate().all(|(n,(i,good))| n == *i && *good));
        }
        // No more than there is, whoever cut the row.
        for n in 0..bytes.len() { let _ = show(bytes.get(..n).unwrap_or(&[]),&[7,0,5],&mut |_,_| true); }
        assert!(show(&bytes,&[0,1],&mut |i,_| i == 0).is_none());
        let other = encode_row(&[Value::Int4(1),Value::Float8(1.5)]).unwrap_or_default();
        assert!(show(&other,&[1],&mut |_,_| true).is_none() && show(&other,&[0],&mut |_,_| true).is_some());
    }

    /// Words that repeat, `size` bytes of them.
    fn text(size: usize) -> String { "All tables of the database, one after the other. ".chars().cycle().take(size).collect() }

    /// Long values come back as they were, whichever way they are read, and take less room.
    #[test]
    fn long_values_are_packed() {
        let json = format!("{{\"text\": \"{}\"}}",text(4000));
        let Ok(jsonb) = types::Jsonb::recv(&[&[1],json.as_bytes()].concat()) else { panic!("no jsonb"); };
        let Ok(plain) = types::stored(types::Type::Json,json.as_bytes()) else { panic!("no json"); };
        let row = vec![Value::Int4(7),Value::Text(text(LONG)),Value::Text(text(50_000).replace('A',"\u{c4}")),Value::Bytea(text(3000).into_bytes()),plain,
            Value::jsonb(jsonb),Value::Text(text(LONG - 1)),Value::Bpchar(text(3000)),Value::Bool(true)];
        let bytes = encode_stamped(&row,41,&[]).unwrap_or_default();
        let whole = encode_row(&row).unwrap_or_default();
        assert!(folded() && bytes.len() < 8000 && whole.len() > 68_000,"{} {}",bytes.len(),whole.len());
        let back = decode_row(&bytes).unwrap_or_default();
        assert!(encode_row(&back).unwrap_or_default() == whole);
        // Columns that nobody wants are stepped over.
        let some = decode_wanted(&bytes,&[false,false,true,false,false,false,false,false,true]).unwrap_or_default();
        assert!(matches!(some.as_slice(),[Value::Null,Value::Null,Value::Text(t),Value::Null,Value::Null,Value::Null,Value::Null,Value::Null,Value::Bool(true)]
            if t.len() > 50_000));
        let mut seen = 0;
        assert!(show(&bytes,&[1,0,2],&mut |i,f| { seen += 1; match (i,f) {
            (0,Some(Field::Text(t))) => t == text(LONG),
            (1,Some(Field::Int4(n))) => n == 7,
            (2,Some(Field::Text(t))) => t.len() > 50_000,
            _ => false,
        } }).is_some() && seen == 3);
        // Those of some columns stay as they are.
        let mut plain = vec![false; 9];
        plain[2] = true;
        let some = encode_stamped(&row,41,&plain).unwrap_or_default();
        assert!(some.len() > 50_000 && some.len() < 60_000 && encode_row(&decode_row(&some).unwrap_or_default()).unwrap_or_default() == whole);
        // The tag of a packed text says whether its characters are bytes.
        let mut input = Input(bytes.get(11..).unwrap_or_default());
        let first = Folded::read(&mut input);
        assert!(matches!(first,Ok(f) if f.tag == 6 && f.length == LONG && f.letters == Some(LONG)));
        assert!(matches!(input.byte(),Ok(FOLDED)) && matches!(Folded::read(&mut input),Ok(f) if f.letters.is_none()));
    }

    /// A new row takes the packed bytes of the old one, if it still has the value.
    #[test]
    fn packed_values_stay() {
        let old = [Value::Int4(1),Value::Text(text(5000)),Value::Null,Value::Bytea(vec![5; 9000]),Value::Text(text(9000))];
        let stored = encode_stamped(&old,41,&[]).unwrap_or_default();
        let new = [Value::Int8(2),Value::Text(text(5000)),Value::Bool(true),Value::Bytea(vec![6; 9000]),Value::Text(text(9001))];
        let over = encode_over(&new,42,&[],&stored).unwrap_or_default();
        assert!(over == encode_stamped(&new,42,&[]).unwrap_or_default());
        // Nobody read the texts.
        let row = [Value::Int8(2),Value::Null,Value::Bool(true),Value::Bytea(vec![6; 9000]),Value::Null];
        let idle = [false,true,false,false,true];
        let Ok((mut bytes,true)) = add_spliced(vec![9,9],&row,&[],&stored,&idle) else { panic!("not spliced"); };
        let mut whole = new.clone();
        whole[4] = Value::Text(text(9000));
        assert!(bytes.split_off(2) == add_unstamped(Vec::new(),&whole,&[]).unwrap_or_default() && bytes == [9,9]);
        // The old row is from before the last column, or is damaged.
        let short = encode_stamped(&old[..4],41,&[]).unwrap_or_default();
        assert!(add_spliced(vec![9,9],&row,&[],&short,&idle) == Ok((vec![9,9],false)));
        for n in 0..stored.len() { let _ = add_spliced(Vec::new(),&row,&[],&stored[..n],&idle); }
        assert!(encode_over(&new,42,&[],&stored[..stored.len() / 2]) == Ok(over));
    }

    /// Where a row has its packed values, also in one that is damaged.
    #[test]
    fn places_of_packed_values() {
        let row = [Value::Int4(1),Value::Text(text(5000)),Value::Null,Value::Bytea(vec![5; 9000]),Value::Text(text(50))];
        let stored = encode_stamped(&row,41,&[]).unwrap_or_default();
        assert!(long_in(&stored,&[1]) == Ok(true) && long_in(&stored,&[4,3]) == Ok(true) && long_in(&stored,&[0,2,4,9]) == Ok(false));
        let mut read = vec![Value::Null; 5];
        let Ok(Some(found)) = spans(&stored,&[(1,7),(2,1),(3,2),(3,8),(4,3)],&mut read) else { panic!("no spans"); };
        assert!(found.iter().map(|s| s.column).collect::<Vec<_>>() == [7,2,8]);
        for s in &found {
            let value = single(stored.get(s.from..s.to).unwrap_or_default());
            assert!(value == Ok(row[if s.column == 7 { 1 } else { 3 }].clone()));
        }
        let empty = Value::Text(String::new());
        assert!(read == [Value::Null,empty.clone(),Value::Null,empty,Value::Text(text(50))]);
        // The row is from before the last column.
        assert!(matches!(spans(&stored,&[(1,1),(5,2)],&mut vec![Value::Null; 6]),Ok(None)));
        for n in 0..stored.len() {
            let part = stored.get(..n).unwrap_or_default();
            let _ = spans(part,&[(1,1),(3,2),(4,3)],&mut read);
            let _ = long_in(part,&[4]);
            let _ = single(part);
        }
    }

    /// Damaged bytes give an error, and never more memory than a value may take.
    #[test]
    fn damaged_packed_values() {
        let bytes = encode_stamped(&[Value::Text(text(5000)),Value::Int4(3)],41,&[]).unwrap_or_default();
        assert!(bytes.get(5) == Some(&FOLDED) && decode_row(&bytes).is_ok());
        for at in 5..bytes.len() {
            for new in [0u8,1,0x7f,0xff] {
                let mut bad = bytes.clone();
                if let Some(b) = bad.get_mut(at) { *b = new; }
                if let Err(e) = decode_row(&bad) { assert!(e.code == "XX001","{}",e.code); }
                let _ = decode_wanted(&bad,&[false,true]);
                let _ = show(&bad,&[1,0],&mut |_,_| true);
            }
            // Where a value ends, the row may too.
            assert!(decode_row(bytes.get(..at).unwrap_or_default()).is_err() || at == 5 || at == bytes.len() - 5);
        }
        // A length that so few bytes can't make, and one that no value has.
        for length in [u32::MAX,1 << 30,1 << 24] {
            let mut bad = bytes.clone();
            if let Some(b) = bad.get_mut(7..11) { b.copy_from_slice(&length.to_le_bytes()); }
            assert!(decode_row(&bad).is_err());
        }
    }

    /// An index build reads times from the row without decoding it, and leaves
    /// the long keys of old indexes to `Spec::key`.
    #[test]
    fn times_are_spelled_as_encoded() {
        let texts = [(Type::Date,["2026-12-29","-infinity","0044-03-15 BC"]),(Type::Time,["00:00","24:00","12:34:56.789"]),
            (Type::Timestamp,["2026-12-29 01:02:03.000004","infinity","0044-03-15 12:00 BC"]),
            (Type::Timestamptz,["1999-12-31 23:59:59+00","-infinity","294276-12-31 00:00+00"])];
        for n in 0..3usize {
            let mut row = vec![Value::Text("before".into()),Value::Null];
            for (ty,all) in &texts {
                match types::parse_text(*ty,all.get(n).copied().unwrap_or_default()) { Ok(v) => row.push(v), Err(e) => panic!("{:?}",e) }
            }
            let bytes = encode_row(&row).unwrap_or_default();
            for form in 0..8u8 {
                let columns: Vec<btree::Column> = texts.iter().filter_map(|(ty,_)| btree::Column::formed(*ty,form)).collect();
                let mut out = vec![7];
                let done = spell(&bytes,&[2,3,4,5],&columns,&mut out);
                if form < 4 { assert!(done.is_none()); continue; }
                let key = btree::encode(&columns,row.get(2..).unwrap_or(&[])).unwrap_or_default();
                assert!(done == Some(false) && out.get(1..) == Some(key.as_slice()) && key.len() == 32);
                for cut in 0..bytes.len() { let _ = spell(bytes.get(..cut).unwrap_or(&[]),&[2,3,4,5],&columns,&mut Vec::new()); }
                // Not the times of another type.
                assert!(spell(&bytes,&[3,3,4,5],&columns,&mut Vec::new()).is_none() && spell(&bytes,&[2,3,5,4],&columns,&mut Vec::new()).is_none());
            }
        }
    }

    #[test]
    fn version_one_decimal() {
        let mut b = vec![1,1,0,0,0,7];
        b.extend_from_slice(&(-12340i128).to_le_bytes());
        b.extend_from_slice(&3u32.to_le_bytes());
        let row = decode_row(&b).unwrap_or_default();
        assert!(row.first().and_then(types::format_text).as_deref() == Some("-12.340"));
    }
}
