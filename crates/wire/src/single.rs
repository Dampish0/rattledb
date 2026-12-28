//! One execution of a prepared statement whose messages have all arrived:
//! Bind, perhaps Describe, and Execute, for the portal without a name and
//! without a limit, and then Sync or the Bind of the next one. Most clients send
//! just that, in one piece. It is read where it lies, so nothing of it has to
//! be copied first. A simple query is read the same way.
//!
//! Everything else gives None, also what is wrong with a message. `decode`
//! then takes the messages one by one.
use super::*;

/// Format codes, all of them 0 or 1.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Codes<'a>(&'a [u8]);

impl Codes<'_> {
    pub fn count(&self) -> usize { self.0.len() / 2 }

    /// Whether value `i` is binary. One code is for all values.
    pub fn binary(&self, i: usize) -> bool {
        let i = if self.0.len() == 2 { 0 } else { i };
        self.0.get(i.saturating_mul(2).saturating_add(1)) == Some(&1)
    }

    /// The one code for all values.
    pub fn all(binary: bool) -> Codes<'static> { Codes(if binary { &[0, 1] } else { &[0, 0] }) }

    /// Whether all values are binary, or none is. None if they differ. Many
    /// drivers name the one format that they want for all of a result.
    pub fn uniform(&self) -> Option<bool> {
        let first = self.binary(0);
        if self.0.chunks(2).all(|c| (c.get(1) == Some(&1)) == first) { Some(first) } else { None }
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

#[derive(Clone, Copy)]
pub struct Single<'a> {
    pub statement: &'a str,
    pub formats: Codes<'a>,
    pub values: Values<'a>,
    pub results: Codes<'a>,
    pub describe: bool,
    /// Whether Sync ends it.
    pub sync: bool,
    /// The bytes of its messages, with Sync.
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
    // The next Bind ends the portal just as Sync does. After anything else it
    // may be asked for once more.
    let (sync, rest) = match rest.first()? {
        b'B' if rest.get(5) == Some(&0) => (false, rest),
        _ => match message(rest, b'S')? { ([], rest) => (true, rest), _ => return None },
    };
    Some(Single { statement, formats, values, results, describe, sync, length: bytes.len().checked_sub(rest.len())? })
}

/// The text of the simple query that `bytes` begin with, and the length of its
/// message.
pub fn query(bytes: &[u8]) -> Option<(&str, usize)> {
    let (body, rest) = message(bytes, b'Q')?;
    let (0, text) = body.split_last()? else { return None; };
    if text.contains(&0) { return None; }
    Some((std::str::from_utf8(text).ok()?, bytes.len().checked_sub(rest.len())?))
}

/// Whether `bytes` are the beginning of what `single` or `query` reads, and the
/// rest is still to come.
pub fn cut(bytes: &[u8]) -> bool {
    let mut rest = bytes;
    for _ in 0..4 {
        let Some(tag) = rest.first() else { return !bytes.is_empty(); };
        if !matches!(tag, b'B' | b'D' | b'E' | b'S' | b'Q') { return false; }
        let Some(length) = rest.get(1..).and_then(read_u32) else { return true; };
        let Some(length) = usize::try_from(length).ok().filter(|n| *n >= 4).and_then(|n| n.checked_add(1)) else { return false; };
        let Some(after) = rest.get(length..) else { return true; };
        if matches!(tag, b'S' | b'Q') { return false; }
        rest = after;
    }
    false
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
    fn tells_whether_all_formats_are_the_same() {
        for (bytes, same) in [
            (&[][..], Some(false)), (&[0, 0], Some(false)), (&[0, 1], Some(true)), (&[0, 0, 0, 0], Some(false)),
            (&[0, 1, 0, 1, 0, 1], Some(true)), (&[0, 0, 0, 1], None), (&[0, 1, 0, 1, 0, 0], None),
        ] {
            assert!(Codes(bytes).uniform() == same, "{:?}", bytes);
        }
    }

    #[test]
    fn reads_a_whole_execution() {
        for describe in [false, true] {
            let mut parts = vec![(b'B', BIND)];
            if describe { parts.push((b'D', b"P\0")); }
            parts.push((b'E', &[0; 5]));
            parts.push((b'S', b""));
            assert!(!cut(&[]) && !cut(&all(&parts)));
            let mut bytes = all(&parts);
            let length = bytes.len();
            for n in 0..length {
                let some = bytes.get(..n).unwrap_or(&[]);
                assert!(single(some).is_none() && cut(some) == (n > 0), "{}", n);
            }
            bytes.extend_from_slice(b"Bxy");
            let Some(s) = single(&bytes) else { panic!("not read") };
            assert!(s.statement == "st" && s.describe == describe && s.sync && s.length == length);
            assert!(s.values.count() == 2 && s.formats.binary(1) && s.results.binary(0) && s.results.list() == [1]);
            assert!(s.values.collect::<Vec<_>>() == [Some(&[7u8, 8][..]), None]);
        }
    }

    #[test]
    fn the_next_bind_ends_an_execution() {
        let mut bytes = all(&[(b'B', BIND), (b'E', &[0; 5])]);
        let length = bytes.len();
        assert!(single(&bytes).is_none() && cut(&bytes));
        bytes.extend_from_slice(&all(&[(b'B', BIND)]));
        assert!(single(&bytes).map(|s| (s.sync, s.length)) == Some((false, length)) && cut(&bytes));
        // One for a portal with a name leaves this one as it is.
        assert!(single(&all(&[(b'B', BIND), (b'E', &[0; 5]), (b'B', b"p\0st\0\0\0\0\0\0\0")])).is_none());
    }

    #[test]
    fn reads_a_simple_query() {
        let mut bytes = all(&[(b'Q', b"select 1\0")]);
        for n in 0..bytes.len() {
            let some = bytes.get(..n).unwrap_or(&[]);
            assert!(query(some).is_none() && cut(some) == (n > 0), "{}", n);
        }
        let length = bytes.len();
        bytes.extend_from_slice(b"Q\0");
        assert!(query(&bytes) == Some(("select 1", length)) && !cut(&bytes));
        for body in [&b""[..], b"select 1", b"select\0 1\0", b"\xff\0"] { assert!(query(&all(&[(b'Q', body)])).is_none()); }
        assert!(!cut(b"P\0") && !cut(b"B\0\0\0\x03"));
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
