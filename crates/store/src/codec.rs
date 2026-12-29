//! Rows are self-describing. Version two adds the writing transaction's id
//! after the version byte; version one rows still decode. Version five has the
//! number of the last fill of its table after that (fills.rs). Preserve float bits and decimal
//! scale exactly, including values that compare equal as SQL keys.
use crate::corrupt;
use std::sync::Arc;
use types::{Numeric, SqlError, Type, Value};

fn large() -> SqlError {
    SqlError::new("54000", "row field or column count exceeds format limit".to_string())
}

/// Encode a row independently of the heap tuple size limit.
pub fn encode_row(row: &[Value]) -> Result<Vec<u8>, SqlError> {
    let mut out = vec![1];
    out.extend_from_slice(&u32::try_from(row.len()).map_err(|_| large())?.to_le_bytes());
    encode(out,row)
}

/// A table row, stamped with the transaction that wrote it: its `xmin`.
/// The writer's id takes the place of the value count, so the row is no
/// longer than in version one and the values run to its end.
pub(crate) fn encode_stamped(row: &[Value], xmin: u32) -> Result<Vec<u8>, SqlError> {
    let mut out = Vec::with_capacity(room(row));
    out.push(2);
    out.extend_from_slice(&xmin.to_le_bytes());
    encode(out,row)
}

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
pub fn unstamped_row(row: &[Value]) -> Result<Vec<u8>, SqlError> { encode_stamped(row, 0) }

/// The same after other rows in `out`.
pub(crate) fn add_unstamped(mut out: Vec<u8>, row: &[Value]) -> Result<Vec<u8>, SqlError> {
    out.extend_from_slice(&[2, 0, 0, 0, 0]);
    encode(out,row)
}

/// One more value of the row at the end of `out`.
pub(crate) fn add_value(out: Vec<u8>, value: &Value) -> Result<Vec<u8>, SqlError> { encode(out,std::slice::from_ref(value)) }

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

fn encode(mut out: Vec<u8>, row: &[Value]) -> Result<Vec<u8>, SqlError> {
    for v in row {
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
        let field = match input.byte().ok()? {
            0 => Field::Null,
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
