//! PostgreSQL numeric values. Only the public operations check storage limits.
//! Intermediate results (notably aggregates) can need twice the precision.
mod aggregate;
mod arithmetic;
pub use aggregate::{Accumulator, Aggregate};
mod functions;
mod format;
mod format_input;
mod math;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod tests;
mod template;
mod text;
mod units;
mod wire;

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use sqlbase::SqlError;

const BASE: i32 = 10000;
const MAX_SCALE: i32 = 16383;
const MAX_WEIGHT: i32 = 32767;

fn error(code: &'static str, message: &str) -> SqlError {
    SqlError::new(code, message.to_string())
}

fn overflow() -> SqlError {
    error("22003", "value overflows numeric format")
}

// The discriminants also order the key prefixes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    MinusInf,
    Negative,
    Zero,
    Positive,
    PlusInf,
    Nan,
}

use Kind::*;

/// Most significant group first. The first group multiplies 10000^weight.
/// Neither end contains zero groups, so only dscale is irrelevant to equality.
#[derive(Clone, Debug)]
pub struct Numeric {
    weight: i32,
    dscale: i32,
    digits: Digits,
}

/// The digit groups that a `Numeric` holds without memory of its own.
const FEW: usize = 6;

/// The kind of a number and its groups of digits. Up to 24 digits lie in the
/// value itself: a table of ordinary numbers is then read without touching
/// other memory. Cloning a longer number shares its groups, which never
/// change. The kind is in here because there is room for it.
#[derive(Clone, Debug)]
enum Digits {
    Few(Kind, u8, [u16; FEW]),
    Many(Kind, Arc<Vec<u16>>),
}

impl Digits {
    fn new(kind: Kind, groups: &[u16]) -> Self {
        if groups.len() > FEW { return Digits::Many(kind, Arc::new(groups.to_vec())); }
        let mut few = [0u16; FEW];
        for (to, from) in few.iter_mut().zip(groups) { *to = *from; }
        Digits::Few(kind, groups.len() as u8, few)
    }
}

impl Numeric {
    fn empty(kind: Kind) -> Self {
        Self { weight: 0, dscale: 0, digits: Digits::Few(kind, 0, [0; FEW]) }
    }

    #[inline]
    fn kind(&self) -> Kind {
        match &self.digits { Digits::Few(kind, ..) | Digits::Many(kind, _) => *kind }
    }

    #[inline]
    fn digits(&self) -> &[u16] {
        match &self.digits {
            Digits::Few(_, n, groups) => groups.get(..usize::from(*n)).unwrap_or_default(),
            Digits::Many(_, groups) => groups.as_slice(),
        }
    }

    /// The same digits with another kind.
    fn with_kind(&self, kind: Kind) -> Self {
        let digits = match &self.digits {
            Digits::Few(_, n, groups) => Digits::Few(kind, *n, *groups),
            Digits::Many(_, groups) => Digits::Many(kind, groups.clone()),
        };
        Self { weight: self.weight, dscale: self.dscale, digits }
    }

    fn zero(scale: i32) -> Self {
        Self { dscale: scale, ..Self::empty(Zero) }
    }

    /// The number with these groups, which may begin or end with zeros.
    fn finite(neg: bool, weight: i32, dscale: i32, digits: &[u16]) -> Self {
        let skip = digits.iter().take_while(|d| **d == 0).count();
        let end = digits.iter().rposition(|d| *d != 0).map_or(0, |i| i.saturating_add(1));
        let kept = digits.get(skip..end).unwrap_or_default();
        if kept.is_empty() {
            return Self::zero(dscale);
        }
        Self {
            weight: weight - skip as i32,
            dscale,
            digits: Digits::new(if neg { Negative } else { Positive }, kept),
        }
    }

    fn checked(self) -> Result<Self, SqlError> {
        if self.weight > MAX_WEIGHT || self.dscale > MAX_SCALE {
            return Err(overflow());
        }
        Ok(self)
    }

    fn digit(&self, index: usize) -> i32 {
        self.digits().get(index).copied().unwrap_or(0) as i32
    }

    fn at(&self, weight: i32) -> i32 {
        if weight > self.weight { 0 } else { self.digit((self.weight - weight) as usize) }
    }

    fn low(&self) -> i32 {
        self.weight + 1 - self.digits().len() as i32
    }

    // Decimal exponent of the leading nonzero digit. Zero has no such digit.
    fn exponent(&self) -> i32 {
        self.weight * 4 + match self.digit(0) {
            1000.. => 3,
            100.. => 2,
            10.. => 1,
            _ => 0,
        }
    }

    fn negative(&self) -> bool {
        matches!(self.kind(), MinusInf | Negative)
    }

    fn abs_cmp(&self, rhs: &Self) -> Ordering {
        if self.is_zero() || rhs.is_zero() {
            return rhs.is_zero().cmp(&self.is_zero());
        }
        self.weight.cmp(&rhs.weight).then_with(|| self.digits().cmp(rhs.digits()))
    }

    /// True for ordinary numbers, including zero.
    /// Base-10000 digit groups stored, as PostgreSQL's `ndigits`.
    pub fn digit_count(&self) -> usize { self.digits().len() }

    pub fn is_finite(&self) -> bool {
        matches!(self.kind(), Negative | Zero | Positive)
    }

    /// NaN compares equal to itself and above both infinities.
    pub fn is_nan(&self) -> bool {
        self.kind() == Nan
    }

    /// All input spellings of signed zero represent the same value.
    pub fn is_zero(&self) -> bool {
        self.kind() == Zero
    }

    /// SQL scale returns NULL on special values.
    pub fn scale(&self) -> Option<i32> {
        if self.is_finite() { Some(self.dscale) } else { None }
    }

    /// Fewest fractional places that preserve this value.
    pub fn min_scale(&self) -> Option<i32> {
        self.scale()?;
        let mut scale = (-4 * self.low()).max(0);
        let mut last = self.digits().last().copied().unwrap_or(0);
        while scale > 0 && last % 10 == 0 {
            scale -= 1;
            last /= 10;
        }
        Some(scale)
    }

    /// Remove trailing fractional zeroes without changing the significand.
    pub fn trim_scale(&self) -> Self {
        Self { dscale: self.min_scale().unwrap_or(0), ..self.clone() }
    }

    /// Widen int2 and int4 to int8 before calling this exact constructor.
    pub fn from_i64(n: i64) -> Self {
        let mut x = n.unsigned_abs();
        // Five groups hold any bigint. Zeros in front are dropped.
        let mut digits = [0u16; 5];
        for d in digits.iter_mut().rev() {
            *d = (x % 10000) as u16;
            x /= 10000;
        }
        Self::finite(n < 0, 4, 0, &digits)
    }

    /// Unary minus, preserving display scale.
    pub fn neg(&self) -> Self {
        let kind = match self.kind() {
            MinusInf => PlusInf,
            PlusInf => MinusInf,
            Negative => Positive,
            Positive => Negative,
            k => k,
        };
        self.with_kind(kind)
    }

    /// Absolute value, preserving display scale.
    pub fn abs(&self) -> Self {
        if self.negative() { self.neg() } else { self.clone() }
    }

    /// Sign as numeric, including NaN for NaN.
    pub fn sign(&self) -> Self {
        match self.kind() {
            Nan | Zero => Self::empty(self.kind()),
            _ => Self::from_i64(if self.negative() { -1 } else { 1 }),
        }
    }
}

impl PartialEq for Numeric {
    fn eq(&self, rhs: &Self) -> bool {
        self.kind() == rhs.kind() && self.weight == rhs.weight && self.digits() == rhs.digits()
    }
}

impl Eq for Numeric {}

impl Ord for Numeric {
    fn cmp(&self, rhs: &Self) -> Ordering {
        if self.kind() != rhs.kind() {
            return (self.kind() as u8).cmp(&(rhs.kind() as u8));
        }
        if self.negative() { rhs.abs_cmp(self) } else { self.abs_cmp(rhs) }
    }
}

impl PartialOrd for Numeric {
    fn partial_cmp(&self, rhs: &Self) -> Option<Ordering> {
        Some(self.cmp(rhs))
    }
}

impl Hash for Numeric {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.kind() as u8).hash(state);
        self.weight.hash(state);
        self.digits().hash(state);
    }
}
