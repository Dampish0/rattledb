//! One execution of a prepared statement whose messages have all arrived:
//! Bind, perhaps Describe, Execute and Sync, for the portal without a name and
//! without a limit. Most clients send just that, in one piece. It is read
//! where it lies, so nothing of it has to be copied first.
//!
//! Everything else gives None, also what is wrong with a message. `decode`
//! then takes the messages one by one.
use super::*;

/// Format codes, all of them 0 or 1.
#[derive(Clone, Copy, Default)]
pub struct Codes<'a>(&'a [u8]);

impl Codes<'_> {
    pub fn count(&self) -> usize { self.0.len() / 2 }

    /// Whether value `i` is binary. One code is for all values.
    pub fn binary(&self, i: usize) -> bool {
        let i = if self.0.len() == 2 { 0 } else { i };
        self.0.get(i.saturating_mul(2).saturating_add(1)) == Some(&1)
    }

    /// The codes as a `RowDescription` takes them.
    pub fn list(&self) -> Vec<i16> { (0..self.count()).map(|i| i16::from(self.binary(i))).collect() }
}

/// The values of a Bind message, in order. None is NULL.
#[derive(Clone, Copy)]
pub struct Values<'a> {
    rest: &'a [u8],
    left: usize,
}

impl<'a> Values<'a> {
    pub fn count(&self) -> usize { self.left }
}

impl<'a> Iterator for Values<'a> {
    type Item = Option<&'a [u8]>;

    fn next(&mut self) -> Option<Option<&'a [u8]>> {
        self.left = self.left.checked_sub(1)?;
        let (value, rest) = value(self.rest)?;
        self.rest = rest;
        Some(value)
    }
}

pub struct Single<'a> {
    pub statement: &'a str,
    pub formats: Codes<'a>,
    pub values: Values<'a>,
    pub results: Codes<'a>,
    pub describe: bool,
    /// The bytes of its messages before Sync.
    pub length: usize,
}

/// The body of the message at the start of `bytes`, if it has this tag and is
/// all there, and what comes after it.
fn message(bytes: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&first, after) = bytes.split_first()?;
    if first != tag { return None; }
    let length = usize::try_from(read_u32(after)?).ok()?;
    if length > 1 << 24 { return None; }
    Some((after.get(4..length)?, after.get(length..)?))
}

fn word(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let (&high, rest) = bytes.split_first()?;
    let (&low, rest) = rest.split_first()?;
    Some((usize::from(u16::from_be_bytes([high, low])), rest))
}

fn codes(bytes: &[u8]) -> Option<(Codes<'_>, &[u8])> {
    let (count, rest) = word(bytes)?;
    let codes = rest.get(..count.checked_mul(2)?)?;
    if codes.chunks(2).any(|c| !matches!(c, [0, 0 | 1])) { return None; }
    Some((Codes(codes), rest.get(codes.len()..)?))
}

fn value(bytes: &[u8]) -> Option<(Option<&[u8]>, &[u8])> {
    let length = read_u32(bytes)?;
    let rest = bytes.get(4..)?;
    if length == u32::MAX { return Some((None, rest)); }
    let length = usize::try_from(length).ok()?;
    Some((Some(rest.get(..length)?), rest.get(length..)?))
}

pub fn single(bytes: &[u8]) -> Option<Single<'_>> {
    let (body, rest) = message(bytes, b'B')?;
    let (&portal, body) = body.split_first()?;
    if portal != 0 { return None; }
    let (statement, body) = split_cstring(body)?;
    let statement = std::str::from_utf8(statement).ok()?;
    let (formats, body) = codes(body)?;
    let (left, body) = word(body)?;
    if formats.count() > 1 && formats.count() != left { return None; }
    let values = Values { rest: body, left };
    let mut body = body;
    for _ in 0..left { body = value(body)?.1; }
    let (results, body) = codes(body)?;
    if !body.is_empty() { return None; }
    let (describe, rest) = match message(rest, b'D') {
        Some((what, rest)) if what == b"P\0" => (true, rest),
        Some(_) => return None,
        None => (false, rest),
    };
    let (what, rest) = message(rest, b'E')?;
    if what != [0u8; 5] { return None; }
    if !message(rest, b'S')?.0.is_empty() { return None; }
    Some(Single { statement, formats, values, results, describe, length: bytes.len().checked_sub(rest.len())? })
}

/// Starts a `DataRow` of `count` values, which `put_field` appends. Gives what
/// `end_row` needs.
pub fn start_row(out: &mut Vec<u8>, count: usize) -> usize {
    let start = begin(out, b'D');
    out.extend_from_slice(&count_i16(count).to_be_bytes());
    start
}

/// Appends a value to the row that `start_row` began. None is NULL.
pub fn put_field(out: &mut Vec<u8>, value: Option<&[u8]>) {
    match value {
        Some(bytes) => {
            out.extend_from_slice(&length_i32(bytes.len()).to_be_bytes());
            out.extend_from_slice(bytes);
        }
        None => out.extend_from_slice(&(-1i32).to_be_bytes()),
    }
}

pub fn end_row(out: &mut Vec<u8>, start: usize) { end(out, start); }

#[cfg(test)]
mod tests {
    use super::*;

    fn framed(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    const BIND: &[u8] = b"\0st\0\0\x01\0\x01\0\x02\0\0\0\x02\x07\x08\xff\xff\xff\xff\0\x01\0\x01";

    fn all(parts: &[(u8, &[u8])]) -> Vec<u8> { parts.iter().flat_map(|(tag, body)| framed(*tag, body)).collect() }

    #[test]
    fn reads_a_whole_execution() {
        for describe in [false, true] {
            let mut parts = vec![(b'B', BIND)];
            if describe { parts.push((b'D', b"P\0")); }
            parts.push((b'E', &[0; 5]));
            parts.push((b'S', b""));
            let mut bytes = all(&parts);
            let length = bytes.len();
            for n in 0..length { assert!(single(bytes.get(..n).unwrap_or(&[])).is_none(), "{}", n); }
            bytes.extend_from_slice(b"Bxy");
            let Some(s) = single(&bytes) else { panic!("not read") };
            assert!(s.statement == "st" && s.describe == describe && s.length + 5 == length);
            assert!(s.values.count() == 2 && s.formats.binary(1) && s.results.binary(0) && s.results.list() == [1]);
            assert!(s.values.collect::<Vec<_>>() == [Some(&[7u8, 8][..]), None]);
        }
    }

    #[test]
    fn leaves_the_rest_alone() {
        let end: [(u8, &[u8]); 2] = [(b'E', &[0; 5]), (b'S', b"")];
        let with = |first: (u8, &[u8])| { let mut parts = vec![first]; parts.extend(end); all(&parts) };
        assert!(single(&with((b'B', BIND))).is_some());
        // A named portal, a wrong code, too many codes, bytes too many or too few.
        assert!(single(&with((b'B', b"p\0st\0\0\0\0\0\0\0"))).is_none());
        assert!(single(&with((b'B', b"\0st\0\0\x01\0\x02\0\0\0\0"))).is_none());
        assert!(single(&with((b'B', b"\0st\0\0\x02\0\0\0\0\0\0\0\0"))).is_none());
        assert!(single(&with((b'B', b"\0st\0\0\0\0\0\0\0\0"))).is_none());
        assert!(single(&with((b'B', b"\0st\0\0\0\0\x01\0\0\0\x09a\0\0"))).is_none());
        assert!(single(&with((b'P', BIND))).is_none());
        // A row limit, another portal, and no Sync.
        assert!(single(&all(&[(b'B', BIND), (b'E', b"\0\0\0\0\x01"), (b'S', b"")])).is_none());
        assert!(single(&all(&[(b'B', BIND), (b'D', b"Px\0"), (b'E', &[0; 5]), (b'S', b"")])).is_none());
        assert!(single(&all(&[(b'B', BIND), (b'E', &[0; 5]), (b'H', b"")])).is_none());
    }

    #[test]
    fn writes_a_row() {
        let mut out = Vec::new();
        let start = start_row(&mut out, 2);
        put_field(&mut out, Some(b"ab"));
        put_field(&mut out, None);
        end_row(&mut out, start);
        let mut usual = Vec::new();
        put_data_row(&mut usual, &[Some(b"ab"), None]);
        assert!(out == usual);
    }
}
