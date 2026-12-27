//! `pg_lsn`, a position in the write-ahead log: 64 bits, written as two
//! hexadecimal halves. Its arithmetic is with `numeric`, as PostgreSQL's
//! `pg_lsn.c` has it.
use crate::{codes, ArithmeticOp, Numeric, SqlError, Value};

fn out_of_range() -> SqlError {
    SqlError::new(codes::INVALID_PARAMETER_VALUE, String::from("pg_lsn out of range"))
}

fn half(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 8 || !s.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    u64::from_str_radix(s, 16).ok()
}

/// One to eight digits on each side of the slash, and nothing else.
pub fn parse(input: &str) -> Option<u64> {
    let (high, low) = input.split_once('/')?;
    Some(half(high)? << 32 | half(low)?)
}

pub fn format(n: u64) -> String { format!("{:X}/{:X}", n >> 32, n as u32) }

/// The bytes between two positions, which may be negative.
pub fn difference(a: u64, b: u64) -> Result<Value, SqlError> {
    Numeric::parse(&(i128::from(a) - i128::from(b)).to_string()).map(Value::Number)
}

/// The position with this number, rounded to a whole byte.
pub fn from_numeric(n: &Numeric) -> Result<Value, SqlError> {
    if !n.is_finite() {
        return Err(SqlError::new(codes::FEATURE_NOT_SUPPORTED,
            format!("cannot convert {} to pg_lsn", if n.is_nan() { "NaN" } else { "infinity" })));
    }
    n.round(0)?.to_string().parse::<u64>().map(Value::Lsn).map_err(|_| out_of_range())
}

/// A position moved by a number of bytes.
fn moved(at: u64, by: &Numeric, back: bool) -> Result<Value, SqlError> {
    if by.is_nan() {
        return Err(SqlError::new(codes::FEATURE_NOT_SUPPORTED, String::from(
            if back { "cannot subtract NaN from pg_lsn" } else { "cannot add NaN to pg_lsn" })));
    }
    let at = Numeric::parse(&at.to_string())?;
    from_numeric(&if back { at.sub(by)? } else { at.add(by)? })
}

/// The operators with a `pg_lsn` operand.
pub fn arithmetic(op: ArithmeticOp, a: &Value, b: &Value) -> Result<Value, SqlError> {
    match (op, a, b) {
        (ArithmeticOp::Sub, Value::Lsn(a), Value::Lsn(b)) => difference(*a, *b),
        (ArithmeticOp::Add, Value::Lsn(at), Value::Number(n)) | (ArithmeticOp::Add, Value::Number(n), Value::Lsn(at)) =>
            moved(*at, n, false),
        (ArithmeticOp::Sub, Value::Lsn(at), Value::Number(n)) => moved(*at, n, true),
        _ => Err(SqlError::new(codes::UNDEFINED_FUNCTION, format!("operator does not exist: pg_lsn {} pg_lsn", op.symbol()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_form() {
        assert!(parse("16/b374d848") == Some(0x16_B374_D848));
        assert!(parse("FFFFFFFF/FFFFFFFF") == Some(u64::MAX));
        assert!(format(0x16_B374_D848) == "16/B374D848");
        assert!(format(0) == "0/0");
        for bad in ["", "/", "1/", "/1", "0/1 ", " 0/1", "-1/0", "+1/0", "000000001/0", "G/0", "1/2/3"] {
            assert!(parse(bad).is_none());
        }
    }

    #[test]
    fn number_form() {
        let n = |s: &str| Numeric::parse(s).unwrap();
        assert!(from_numeric(&n("1.5")).ok() == Some(Value::Lsn(2)));
        assert!(from_numeric(&n("18446744073709551615")).ok() == Some(Value::Lsn(u64::MAX)));
        assert!(from_numeric(&n("18446744073709551616")).is_err());
        assert!(from_numeric(&n("-1")).is_err());
        assert!(from_numeric(&n("NaN")).is_err());
        assert!(moved(16, &n("17"), true).is_err());
        assert!(moved(16, &n("16"), true).ok() == Some(Value::Lsn(0)));
    }
}
