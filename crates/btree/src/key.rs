//! Prefix-free columns. The NULL marker is independent of payload inversion.

use types::{SqlError, Type, Value};
use crate::{invalid, Tid};
use crate::node::MAX_KEY;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Column {
    pub ty: Type,
    pub desc: bool,
    pub nulls_first: bool,
    /// Whether dates have keys of 4 bytes, and times and timestamps keys of 8,
    /// instead of the 16 that every index had up to 0.6.0. The order is the
    /// same. It holds for a whole tree, from the day it is built.
    pub short: bool,
}

impl Column {
    /// PostgreSQL defaults to NULLS LAST in ascending order and FIRST in descending.
    pub fn new(ty: Type, desc: bool) -> Column {
        Column { ty, desc, nulls_first: desc, short: false }
    }

    /// Whether the keys of a type have a short form.
    pub fn shortens(ty: Type) -> bool {
        matches!(ty, Type::Date | Type::Time | Type::Timestamp | Type::Timestamptz)
    }

    /// The order and the form of the keys as a byte, for the metapage, undo
    /// records and the catalog: 1 descending, 2 NULLs first, 4 short.
    pub fn form(&self) -> u8 {
        u8::from(self.desc) | u8::from(self.nulls_first) << 1 | u8::from(self.short) << 2
    }

    /// The column that `form` describes. None if no build wrote such a byte.
    pub fn formed(ty: Type, form: u8) -> Option<Column> {
        let short = form & 4 != 0;
        if form > 7 || short && !Column::shortens(ty) { return None; }
        Some(Column { ty, desc: form & 1 != 0, nulls_first: form & 2 != 0, short })
    }

    /// Whether both sort alike, whatever their keys look like.
    pub fn sorts_as(&self, other: &Column) -> bool {
        self.ty == other.ty && self.desc == other.desc && self.nulls_first == other.nulls_first
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub name: String,
    pub columns: Vec<Column>,
    pub unique: bool,
}

impl Spec {
    /// Persist the ordering contract independently of the index's current name.
    pub(crate) fn signature(&self) -> Result<Vec<u8>, SqlError> {
        if self.columns.is_empty() || self.columns.len() > 32 {
            return Err(invalid("expected 1 to 32 index columns"));
        }
        let mut bytes = vec![self.unique as u8];
        for col in &self.columns {
            if col.ty == Type::Unknown {
                return Err(invalid("unknown index column type"));
            }
            if col.short && !Column::shortens(col.ty) {
                return Err(invalid("only dates and times have short keys"));
            }
            bytes.extend_from_slice(&col.ty.oid().to_le_bytes());
            bytes.push(col.form());
        }
        Ok(bytes)
    }

    pub fn key(&self, values: &[Value]) -> Result<Vec<u8>, SqlError> {
        self.key_onto(Vec::new(), values)
    }

    /// Whether a page takes a key of so many bytes.
    pub fn fits(len: usize) -> bool { len.saturating_add(6) <= MAX_KEY }

    /// The same behind what `out` has.
    pub fn key_onto(&self, out: Vec<u8>, values: &[Value]) -> Result<Vec<u8>, SqlError> {
        if values.len() != self.columns.len() {
            return Err(invalid("wrong number of index columns"));
        }
        let from = out.len();
        let key = encode_onto(out, &self.columns, values)?;
        let size = key.len().saturating_sub(from).saturating_add(6);
        if size > MAX_KEY {
            return Err(SqlError::new("54000", format!(
                "index row size {} exceeds btree version 4 maximum {} for index \"{}\"",
                size, MAX_KEY, self.name)));
        }
        Ok(key)
    }
}

/// Encode a leading tuple (possibly all columns), without the TID suffix.
pub fn encode(columns: &[Column], values: &[Value]) -> Result<Vec<u8>, SqlError> { encode_onto(Vec::new(), columns, values) }

/// What `encode` gives for one whole number in a rising column, and how many of
/// these bytes it is. None for other columns, and if it doesn't fit.
#[inline]
pub fn whole(column: &Column, n: i64) -> Option<([u8; 9], usize)> {
    if column.desc { return None; }
    let (bits, size) = match column.ty {
        Type::Int2 => ((i16::try_from(n).ok()? ^ i16::MIN) as u16 as u64, 2u32),
        Type::Int4 => ((i32::try_from(n).ok()? ^ i32::MIN) as u32 as u64, 4),
        Type::Int8 => ((n ^ i64::MIN) as u64, 8),
        _ => return None,
    };
    let [a, b, c, d, e, f, g, h] = bits.wrapping_shl(64u32.wrapping_sub(size.wrapping_mul(8))).to_be_bytes();
    Some(([1, a, b, c, d, e, f, g, h], size.wrapping_add(1) as usize))
}

/// A value of one of the most common types, as a stored row has it.
pub enum Plain<'a> {
    Null, Bool(bool), Int2(i16), Int4(i32), Int8(i64), Text(&'a [u8]), Bytea(&'a [u8]), Uuid(&'a [u8; 16]),
    /// The days of a date.
    Date(i32),
    /// The microseconds of a time or a timestamp of this type.
    Stamp(Type, i64),
}

/// Puts what `encode` gives for this value of one column behind `out`. False,
/// with nothing added, if the column has another type, or a long key for a time.
#[inline]
pub fn plain_onto(out: &mut Vec<u8>, column: &Column, value: &Plain<'_>) -> bool {
    let start = out.len();
    match (column.ty, value) {
        (_, Plain::Null) => {
            out.push(if column.nulls_first { 0 } else { 2 });
            return true;
        }
        (Type::Bool, Plain::Bool(v)) => out.extend_from_slice(&[1, u8::from(*v)]),
        (Type::Int2, Plain::Int2(n)) => {
            let [a, b] = (*n ^ i16::MIN).to_be_bytes();
            out.extend_from_slice(&[1, a, b]);
        }
        (Type::Int4, Plain::Int4(n)) => {
            let [a, b, c, d] = (*n ^ i32::MIN).to_be_bytes();
            out.extend_from_slice(&[1, a, b, c, d]);
        }
        (Type::Date, Plain::Date(n)) if column.short => {
            let [a, b, c, d] = (*n ^ i32::MIN).to_be_bytes();
            out.extend_from_slice(&[1, a, b, c, d]);
        }
        (ty, Plain::Stamp(of, n)) if column.short && ty == *of => {
            let [a, b, c, d, e, f, g, h] = (*n ^ i64::MIN).to_be_bytes();
            out.extend_from_slice(&[1, a, b, c, d, e, f, g, h]);
        }
        (Type::Int8, Plain::Int8(n)) => {
            let [a, b, c, d, e, f, g, h] = (*n ^ i64::MIN).to_be_bytes();
            out.extend_from_slice(&[1, a, b, c, d, e, f, g, h]);
        }
        (Type::Text | Type::Varchar, Plain::Text(s)) | (Type::Bytea, Plain::Bytea(s)) => {
            out.push(1);
            bytes_key(out, s);
        }
        (Type::Uuid, Plain::Uuid(v)) => {
            out.push(1);
            out.extend_from_slice(v.as_slice());
        }
        _ => return false,
    }
    if column.desc {
        for b in out.iter_mut().skip(start.saturating_add(1)) { *b = !*b; }
    }
    true
}

/// The same behind what `out` has.
fn encode_onto(mut out: Vec<u8>, columns: &[Column], values: &[Value]) -> Result<Vec<u8>, SqlError> {
    if values.len() > columns.len() {
        return Err(invalid("too many index columns"));
    }
    for (col, value) in columns.iter().zip(values.iter()) {
        let room = match value {
            Value::Text(s) => s.len().saturating_mul(2).saturating_add(3),
            Value::Ltree(p) => p.as_str().len().saturating_add(2),
            Value::Hstore(h) => h.size().saturating_mul(2).saturating_add(h.len().saturating_mul(8)).saturating_add(12),
            Value::Bit(b) | Value::Varbit(b) => b.bytes().len().saturating_mul(2).saturating_add(7),
            _ => 52,
        };
        out.try_reserve(room).map_err(|_| SqlError::new("53200", "out of memory".to_string()))?;
        if value.is_null() {
            out.push(if col.nulls_first { 0 } else { 2 });
            continue;
        }
        out.push(1);
        let start = out.len();
        match (col.ty, value) {
            (Type::Bool, Value::Bool(v)) => out.push(*v as u8),
            (Type::Int4, Value::Int4(v)) =>
                out.extend_from_slice(&((*v as u32) ^ (1u32 << 31)).to_be_bytes()),
            (Type::Int8, Value::Int8(v)) =>
                out.extend_from_slice(&((*v as u64) ^ (1u64 << 63)).to_be_bytes()),
            (Type::Money, Value::Money(v)) =>
                out.extend_from_slice(&((*v as u64) ^ (1u64 << 63)).to_be_bytes()),
            (Type::Float8, Value::Float8(v)) => {
                let sign = 1u64 << 63;
                let bits = if v.is_nan() { u64::MAX } else if *v == 0.0 { sign }
                    else if *v < 0.0 { !v.to_bits() } else { v.to_bits() ^ sign };
                out.extend_from_slice(&bits.to_be_bytes());
            }
            (Type::Text | Type::Varchar, Value::Text(s)) | (Type::Bpchar, Value::Bpchar(s)) => {
                let text = if col.ty == Type::Bpchar { s.trim_end_matches(' ') } else { s.as_str() };
                bytes_key(&mut out, text.as_bytes());
            }
            // Folded, so that a unique index ignores case as `=` does.
            (Type::Citext, Value::Citext(s)) => bytes_key(&mut out, s.to_ascii_lowercase().as_bytes()),
            (Type::Named(id),Value::Enum(oid,rank,_)) if id == *oid => out.extend_from_slice(&rank.to_be_bytes()),
            (Type::Regconfig | Type::Regdictionary, Value::Enum(_,oid,_)) => out.extend_from_slice(&oid.to_be_bytes()),
            (Type::TsVector, Value::TsVector(v)) => v.key(&mut out),
            (Type::TsQuery, Value::TsQuery(v)) => v.key(&mut out),
            (Type::Numeric, Value::Number(n)) => out.extend_from_slice(&n.key()),
            (ty, Value::Temporal(t)) if ty == types::type_of(value) => match t.short_key() {
                Some((key, size)) if col.short => out.extend_from_slice(key.get(..size).unwrap_or(&key)),
                _ => out.extend_from_slice(&t.key()),
            },
            (Type::Timetz, Value::Timetz(t)) => {
                let (utc, west) = types::timetz_key(&t.0, &t.1);
                out.extend_from_slice(&(utc ^ i128::MIN).to_be_bytes());
                out.extend_from_slice(&(west ^ i32::MIN).to_be_bytes());
            }
            (Type::Jsonb, Value::Jsonb(j)) => out.extend_from_slice(&j.key()),
            (Type::Int2,Value::Int2(x)) => out.extend_from_slice(&(*x ^ i16::MIN).to_be_bytes()),
            (Type::Float4,Value::Float4(v)) => {
                let sign = 1u32 << 31;
                let bits = if v.is_nan() { u32::MAX } else if *v == 0.0 { sign }
                    else if *v < 0.0 { !v.to_bits() } else { v.to_bits() ^ sign };
                out.extend_from_slice(&bits.to_be_bytes());
            }
            (Type::Bytea,Value::Bytea(b)) => bytes_key(&mut out,b),
            (Type::Uuid,Value::Uuid(v)) => out.extend_from_slice(&v.key()),
            (Type::Inet,Value::Inet(v)) | (Type::Cidr,Value::Cidr(v)) => out.extend_from_slice(&v.key()),
            (Type::Macaddr,Value::Macaddr(v)) => out.extend_from_slice(&v.key()),
            (Type::Lsn,Value::Lsn(v)) | (Type::Xid8,Value::Xid8(v)) => out.extend_from_slice(&v.to_be_bytes()),
            (Type::Macaddr8,Value::Macaddr8(v)) => out.extend_from_slice(&v.key()),
            // PostgreSQL's order: the bytes, then the shorter string first.
            (Type::Bit | Type::Varbit,Value::Bit(b) | Value::Varbit(b)) => {
                bytes_key(&mut out,b.bytes());
                out.extend_from_slice(&(b.len() as u32).to_be_bytes());
            }
            (Type::Hstore,Value::Hstore(h)) => out.extend_from_slice(&h.sort_key()),
            (Type::Ltree,Value::Ltree(p)) => out.extend_from_slice(&p.sort_key()),
            (Type::Tid,Value::Tid(block,line)) => {
                out.extend_from_slice(&block.to_be_bytes());
                out.extend_from_slice(&line.to_be_bytes());
            }
            (ty,Value::Range(t,v)) if ty == *t => match types::spans::user_parts(v) {
                // Bound by bound, in the order of the subtype's own keys: the
                // order of `range::Range`.
                Some(parts) => {
                    for (lo,hi,flags) in parts {
                        let Some(flags) = flags else { out.push(1); continue; };
                        out.push(2);
                        for (bound,lower,inclusive) in [(lo,true,flags.starts_with('[')),(hi,false,flags.ends_with(']'))] {
                            let Some(x) = bound else { out.push(if lower { 0 } else { 2 }); continue; };
                            out.push(1);
                            let column = Column { ty: types::type_of(x), desc: false, nulls_first: false, short: false };
                            let key = encode(std::slice::from_ref(&column),std::slice::from_ref(x))?;
                            out.extend_from_slice(&key);
                            out.push(u8::from(inclusive != lower));
                        }
                    }
                    out.push(0);
                }
                None => out.extend_from_slice(&v.key(t.multi())),
            },
            (ty,Value::Array(t,a)) if ty.element() == Some(*t) => {
                // Scalar keys are prefix-free. The end marker sorts before
                // either scalar marker, then rank, lengths and lower bounds.
                let col = Column::new(*t,false);
                for v in a.unnest() {
                    if let Some(x) = v {
                        out.extend_from_slice(&encode(&[col],std::slice::from_ref(x))?);
                    } else { out.push(2); }
                }
                out.push(0);
                out.push(a.shape().len() as u8);
                for (n,_) in a.shape() { out.extend_from_slice(&n.to_be_bytes()); }
                for (_,lo) in a.shape() { out.extend_from_slice(&(*lo ^ i32::MIN).to_be_bytes()); }
            }
            // Field by field, NULL after every value and a shorter row first:
            // the order of `types::ops::compare`.
            (Type::Named(_),Value::Record(_,fields,_)) => {
                for (_,x) in fields.iter() {
                    if x.is_null() { out.push(2); continue; }
                    let column = Column::new(types::type_of(x),false);
                    out.extend_from_slice(&encode(std::slice::from_ref(&column),std::slice::from_ref(x))?);
                }
                out.push(0);
            }
            _ => return Err(SqlError::new("42804", "wrong index key type".to_string())),
        }
        if col.desc {
            for b in out.iter_mut().skip(start) {
                *b = !*b;
            }
        }
    }
    Ok(out)
}

/// Escape embedded zeros so a terminator sorts before any continuation.
fn bytes_key(out: &mut Vec<u8>, text: &[u8]) {
    // Hardly any text has one.
    if !text.contains(&0) {
        out.extend_from_slice(text);
        return out.extend_from_slice(&[0, 0]);
    }
    for &b in text {
        out.push(b);
        if b == 0 { out.push(255); }
    }
    out.extend_from_slice(&[0, 0]);
}

pub(crate) use crate::suffix::{physical, unpack};
