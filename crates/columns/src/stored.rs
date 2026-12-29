//! A packed column of numbers as bytes that a file keeps. What a query keeps
//! in memory (`Packed::write`) changes with it; this doesn't.
//!
//! One byte for the type, the places behind the point (4), the number of rows
//! (4), one byte that says whether some have no value, the least number (8),
//! and how many bytes each distance from it takes (1): 0 if there is none, 1,
//! 2, 3, 4, or 8 for the numbers themselves. Then one bit for each row, set if
//! it has no value, if that byte said so, and then the rows. All numbers have
//! their lowest byte first.
use super::packed::Codes;
use super::{Column, Data, Packed, NULL};
use std::sync::Arc;
use types::Type;

/// The numbers that types have in a file. None of them may change.
const TYPES: [(u8,Type);11] = [(0,Type::Unknown),(1,Type::Bool),(2,Type::Int2),(3,Type::Int4),(4,Type::Int8),(5,Type::Numeric),
    (6,Type::Float8),(7,Type::Date),(8,Type::Time),(9,Type::Timestamp),(10,Type::Timestamptz)];

/// No file has more rows than that in one column.
const MOST: usize = 1 << 24;

fn take<const N: usize>(from: &mut &[u8]) -> Option<[u8;N]> {
    let (head,rest) = from.split_first_chunk::<N>()?;
    *from = rest;
    Some(*head)
}

impl Packed {
    /// The column behind `out`. None if it isn't one of numbers, or if rows can
    /// be older than it.
    pub fn store(&self, mut out: Vec<u8>) -> Option<Vec<u8>> {
        if self.absent() || self.dictionary().is_some() || self.len() > MOST { return None; }
        let ty = TYPES.iter().find(|t| t.1 == self.ty())?.0;
        let (low,high) = self.range();
        let holes = self.there() < self.len();
        let width = match &self.codes {
            _ if self.there() == 0 => 0,
            Codes::Float(_) | Codes::Eight(_) => 8,
            _ if low == high => 0,
            Codes::One(_) => 1u8,
            Codes::Two(_) => 2,
            Codes::Three(_) => 3,
            Codes::Four(_) => 4,
        };
        out.reserve(self.len().saturating_mul(usize::from(width)).saturating_add(self.len() / 8).saturating_add(20));
        out.push(ty);
        out.extend_from_slice(&self.scale().to_le_bytes());
        out.extend_from_slice(&u32::try_from(self.len()).ok()?.to_le_bytes());
        out.push(u8::from(holes));
        out.extend_from_slice(&(if low > high { 0 } else { low }).to_le_bytes());
        out.push(width);
        if holes {
            for some in self.holes().chunks(8) {
                let mut bits = 0u8;
                for (n,g) in some.iter().enumerate() { if *g != 0 { bits |= 1u8.wrapping_shl(n as u32); } }
                out.push(bits);
            }
        }
        if width == 0 { return Some(out); }
        match &self.codes {
            Codes::One(v) => out.extend_from_slice(v),
            Codes::Two(v) => for n in v { out.extend_from_slice(&n.to_le_bytes()); },
            Codes::Three(s) => for n in s.some(0,self.len()) { let [a,b,c,_] = n.to_le_bytes(); out.extend_from_slice(&[a,b,c]); },
            Codes::Four(v) => for n in v { out.extend_from_slice(&n.to_le_bytes()); },
            Codes::Eight(v) => for n in v { out.extend_from_slice(&n.to_le_bytes()); },
            Codes::Float(v) => for n in v { out.extend_from_slice(&n.to_le_bytes()); },
        }
        Some(out)
    }

    /// What `store` wrote, all of `from`. None if it is anything else.
    pub fn stored(mut from: &[u8]) -> Option<Packed> {
        let from = &mut from;
        let [kind] = take(from)?;
        let ty = TYPES.iter().find(|t| t.0 == kind)?.1;
        let scale = u32::from_le_bytes(take(from)?);
        let rows = usize::try_from(u32::from_le_bytes(take(from)?)).ok().filter(|n| *n <= MOST)?;
        let [holes] = take(from)?;
        let low = i64::from_le_bytes(take(from)?);
        let [width] = take(from)?;
        let mut gaps = Vec::new();
        if holes != 0 {
            let (bits,rest) = from.split_at_checked(rows.div_ceil(8))?;
            *from = rest;
            gaps.reserve(rows);
            for n in 0..rows { gaps.push(if bits.get(n / 8)?.wrapping_shr((n % 8) as u32) & 1 != 0 { NULL } else { 0 }); }
        }
        if from.len() != rows.checked_mul(usize::from(width))? { return None; }
        let up = |n: u64| low.wrapping_add(n as i64);
        let data = match (ty,width) {
            (Type::Float8,8) => Data::Float(from.as_chunks::<8>().0.iter().map(|b| f64::from_le_bytes(*b)).collect()),
            (Type::Float8,0) => Data::Float(vec![0.0;rows]),
            (Type::Float8,_) => return None,
            (_,0) => Data::Whole(vec![low;rows]),
            (_,1) => Data::Whole(from.iter().map(|b| up(u64::from(*b))).collect()),
            (_,2) => Data::Whole(from.as_chunks::<2>().0.iter().map(|b| up(u64::from(u16::from_le_bytes(*b)))).collect()),
            (_,3) => Data::Whole(from.as_chunks::<3>().0.iter().map(|[a,b,c]| up(u64::from(u32::from_le_bytes([*a,*b,*c,0])))).collect()),
            (_,4) => Data::Whole(from.as_chunks::<4>().0.iter().map(|b| up(u64::from(u32::from_le_bytes(*b)))).collect()),
            (_,8) => Data::Whole(from.as_chunks::<8>().0.iter().map(|b| i64::from_le_bytes(*b)).collect()),
            _ => return None,
        };
        let made = Column { ty,scale,data,gaps,absent: false };
        Packed::of(&[Arc::new(made)],&[0],&mut None).filter(Packed::sound)
    }

    /// Whether each of its numbers is one that its type has.
    pub fn sound(&self) -> bool {
        let (low,high) = self.range();
        self.dictionary().is_some() || !self.numbers() || low > high
            || super::value(self.ty(),self.scale(),low).is_some() && super::value(self.ty(),self.scale(),high).is_some()
    }
}

impl Column {
    /// The same with nothing said of rows that are older than the column: they
    /// have no value.
    pub fn settled(mut self) -> Column {
        for g in &mut self.gaps { if *g != 0 { *g = NULL; } }
        self.absent = false;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Maker;
    use types::Value;

    fn packed(values: &[Value]) -> Packed {
        let mut maker = Maker::new();
        for v in values { maker.value(v); }
        let Some(p) = maker.done().and_then(|c| Packed::of(&[Arc::new(c)],&[0],&mut None)) else { panic!("not packed"); };
        p
    }

    #[test]
    fn stored_and_read_again() {
        let number = |units: i128| Value::Number(types::Numeric::of_units(units,2));
        let spans: [i64;8] = [0,1,200,60_000,10_000_000,3_000_000_000,i64::MAX / 2,7];
        for rows in [1usize,7,8,9,300] {
            for holes in [0usize,1,3] {
                let made = |f: &dyn Fn(i64) -> Value| -> Vec<Value> {
                    (0..rows).map(|n| if holes == 1 || holes == 3 && n % 3 == 0 { Value::Null } else { f(n as i64) }).collect()
                };
                let mut all = Vec::new();
                for span in spans {
                    let at = |n: i64| if n % 2 == 0 { -5 } else { (span / 300) * n - 5 };
                    all.push(made(&|n| Value::Int8(at(n))));
                    // Decimals with more digits stay apart.
                    if span < 1 << 40 { all.push(made(&|n| number(i128::from(at(n))))); }
                }
                all.push(made(&|n| Value::Int4(if n == 0 { i32::MIN } else { i32::MAX })));
                all.push(made(&|n| Value::Int2(n as i16)));
                all.push(made(&|n| Value::Bool(n % 2 == 0)));
                all.push(made(&|n| Value::Float8([1.5,-0.0,f64::INFINITY,1e-300][n as usize % 4])));
                for values in all {
                    let before = packed(&values);
                    let Some(bytes) = before.store(vec![9]) else { panic!("not stored"); };
                    let Some(after) = Packed::stored(&bytes[1..]) else { panic!("not read"); };
                    assert!(after.len() == rows && after.there() == before.there() && after.ty() == before.ty());
                    let slice = crate::Slice::new(&Arc::new(after),0,rows,0);
                    for (n,v) in values.iter().enumerate() {
                        let read = slice.value_at(n);
                        // Zero has a sign, which `==` doesn't see.
                        assert!(read.as_ref() == Some(v) && format!("{:?}",read) == format!("{:?}",Some(v)));
                    }
                    // No part of it is taken for the whole.
                    for cut in 1..bytes.len().min(60) { assert!(Packed::stored(&bytes[1..cut]).is_none()); }
                }
            }
        }
    }

    #[test]
    fn numbers_out_of_range_are_refused() {
        let Some(mut bytes) = packed(&[Value::Int8(i64::MAX - 1),Value::Int8(5)]).store(Vec::new()) else { panic!("not stored"); };
        assert!(Packed::stored(&bytes).is_some());
        // The same numbers can't be integers of four bytes.
        if let Some(b) = bytes.first_mut() { *b = 3; }
        assert!(Packed::stored(&bytes).is_none());
        assert!(Packed::stored(&[]).is_none() && Packed::stored(&[77;40]).is_none());
    }
}
