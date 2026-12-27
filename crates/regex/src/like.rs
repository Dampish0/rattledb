//! LIKE searches fixed-width pieces separated by %. The first possible end
//! of an interior piece leaves the most space for all following pieces.
use crate::{complex, Regex, Result, Work};
use std::collections::HashMap;
use sqlbase::SqlError;

fn escape_char(escape: Option<&str>) -> Result<Option<char>> {
    let mut chars = escape.unwrap_or("\\").chars();
    let first = chars.next();
    if chars.next().is_some() {
        return Err(SqlError::new("22025", String::from("invalid escape string")));
    }
    Ok(first)
}

fn dangling() -> SqlError {
    SqlError::new("22025", String::from("LIKE pattern must not end with escape character"))
}

/// Literal characters before the first unescaped wildcard. For ILIKE the
/// planner must also account for folding when choosing an index range.
pub fn like_prefix(pattern: &str, escape: Option<&str>) -> Result<String> {
    let esc = escape_char(escape)?;
    let mut chars = pattern.chars();
    let mut prefix = String::new();
    while let Some(c) = chars.next() {
        if Some(c) == esc { prefix.push(chars.next().ok_or_else(dangling)?); }
        else if c == '_' || c == '%' { break; }
        else { prefix.push(c); }
    }
    Ok(prefix)
}

fn fold(c: char, insensitive: bool) -> char {
    if insensitive { c.to_ascii_lowercase() } else { c }
}

fn fixed<F: FnMut() -> bool>(text: &[char], at: usize, part: &[Option<char>], work: &mut Work<F>)
    -> Result<bool> {
    for (i, item) in part.iter().enumerate() {
        work.tick()?;
        match text.get(at + i) {
            Some(c) if item.is_none() || *item == Some(*c) => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// KMP avoids rescanning nearly matching literal prefixes after a percent.
fn literal<F: FnMut() -> bool>(text: &[char], at: usize, part: &[Option<char>], work: &mut Work<F>)
    -> Result<Option<usize>> {
    let mut failure = vec![0usize; part.len()];
    let mut matched = 0;
    for i in 1..part.len() {
        work.tick()?;
        while matched > 0 && part.get(matched) != part.get(i) {
            matched = failure.get(matched - 1).copied().unwrap_or(0);
        }
        if part.get(matched) == part.get(i) { matched += 1; }
        if let Some(slot) = failure.get_mut(i) { *slot = matched; }
    }
    matched = 0;
    for i in at..text.len() {
        work.tick()?;
        let c = text.get(i).copied();
        while matched > 0 && part.get(matched) != Some(&c) {
            matched = failure.get(matched - 1).copied().unwrap_or(0);
        }
        if part.get(matched) == Some(&c) { matched += 1; }
        if matched == part.len() { return Ok(Some(i + 1)); }
    }
    Ok(None)
}

/// Shift-And tracks all partial matches of a piece containing internal _.
/// Sparse character masks keep storage linear. Bound the number of machine
/// words per input character independently of the size of the SQL datum.
fn mixed<F: FnMut() -> bool>(text: &[char], at: usize, part: &[Option<char>], work: &mut Work<F>)
    -> Result<Option<usize>> {
    if part.len() > 16384 { return Err(complex()); }
    let words = (part.len() + 63) / 64;
    let mut wild = vec![0u64; words];
    let mut states = vec![0u64; words];
    let mut masks: HashMap<(char, usize), u64> = HashMap::new();
    for (i, item) in part.iter().enumerate() {
        work.tick()?;
        let bit = 1u64 << (i % 64);
        match item {
            Some(c) => {
                let key = (*c, i / 64);
                let old = masks.get(&key).copied().unwrap_or(0);
                masks.insert(key, old | bit);
            }
            None => {
                if let Some(slot) = wild.get_mut(i / 64) { *slot |= bit; }
            }
        }
    }
    let target = 1u64 << (part.len().saturating_sub(1) % 64);
    for i in at..text.len() {
        let c = text.get(i).copied().ok_or_else(complex)?;
        let mut carry = 1;
        for (j, state) in states.iter_mut().enumerate() {
            work.tick()?;
            let mask = masks.get(&(c, j)).copied().unwrap_or(0) | wild.get(j).copied().unwrap_or(0);
            let old = *state;
            *state = ((old << 1) | carry) & mask;
            carry = old >> 63;
        }
        if states.last().copied().unwrap_or(0) & target != 0 { return Ok(Some(i + 1)); }
    }
    Ok(None)
}

fn seek<F: FnMut() -> bool>(text: &[char], at: usize, part: &[Option<char>], work: &mut Work<F>)
    -> Result<Option<usize>> {
    let mut left = 0;
    let mut right = part.len();
    while left < right && part.get(left) == Some(&None) { left += 1; }
    while right > left && part.get(right - 1) == Some(&None) { right -= 1; }
    if at + part.len() > text.len() { return Ok(None); }
    if left == right { return Ok(Some(at + left)); }
    let middle = part.get(left..right).ok_or_else(complex)?;
    let found = if middle.iter().any(|c| c.is_none()) {
        mixed(text, at + left, middle, work)?
    } else {
        literal(text, at + left, middle, work)?
    };
    if let Some(end) = found {
        let last = end + (part.len() - right);
        if last <= text.len() { return Ok(Some(last)); }
    }
    Ok(None)
}

/// A pattern whose only special character is %. The pieces between them have
/// to be in the text one after the other, and the text's own search finds them.
fn pieces(text: &str, pattern: &str) -> bool {
    let Some((start, others)) = pattern.split_once('%') else { return text == pattern; };
    let Some(mut rest) = text.strip_prefix(start) else { return false; };
    let mut others = others;
    while let Some((piece, more)) = others.split_once('%') {
        match rest.split_once(piece) {
            Some((_, behind)) => rest = behind,
            None => return false,
        }
        others = more;
    }
    rest.ends_with(others)
}

/// A LIKE pattern without `_`, prepared for many texts. The pieces between
/// its `%` are compared as bytes: no character's bytes are found inside
/// another's, so that says the same as comparing characters.
#[derive(Clone, Debug)]
pub struct Search {
    /// What a text has to begin with, and to end with. Without any `%` the
    /// first is all of it.
    first: Vec<u8>,
    last: Vec<u8>,
    /// What comes between them, one after the other.
    middle: Vec<Vec<u8>>,
    open: bool,
    insensitive: bool,
}

/// A piece of up to this many bytes is found by comparing one number for
/// each byte of the text.
const SHORT: usize = 8;

/// The end of the first place where `piece` is in `text`.
fn sought(text: &[u8], piece: &[u8]) -> Option<usize> {
    if piece.len() > SHORT {
        let (text,piece) = (std::str::from_utf8(text).ok()?,std::str::from_utf8(piece).ok()?);
        return text.find(piece).and_then(|n| n.checked_add(piece.len()));
    }
    let (want,mask) = short(piece);
    let mut last = 0u64;
    for (n,b) in text.iter().enumerate() {
        last = last << 8 | u64::from(*b);
        if last & mask == want && n.saturating_add(1) >= piece.len() { return n.checked_add(1); }
    }
    piece.is_empty().then_some(0)
}

/// The bytes of a short piece as a number, and which bits it has.
fn short(piece: &[u8]) -> (u64,u64) {
    let (mut want,mut mask) = (0u64,0u64);
    for b in piece {
        want = want << 8 | u64::from(*b);
        mask = mask << 8 | 0xff;
    }
    (want,mask)
}

impl Search {
    /// None if only [`like`] can tell what the pattern means.
    pub fn new(pattern: &str, escape: Option<&str>, insensitive: bool) -> Option<Search> {
        let esc = escape_char(escape).ok()?;
        let mut parts = Vec::new();
        let mut part = String::new();
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            if Some(c) == esc { part.push(fold(chars.next()?,insensitive)); }
            else if c == '_' { return None; }
            else if c == '%' { parts.push(std::mem::take(&mut part).into_bytes()); }
            else { part.push(fold(c,insensitive)); }
        }
        let last = part.into_bytes();
        if parts.is_empty() { return Some(Search { first: last,last: Vec::new(),middle: Vec::new(),open: false,insensitive }); }
        let first = parts.remove(0);
        parts.retain(|p| !p.is_empty());
        Some(Search { first,last,middle: parts,open: true,insensitive })
    }

    /// Whether a text matches, whose letters are small if case doesn't matter.
    fn one(&self, text: &[u8]) -> bool {
        if !self.open { return text == self.first.as_slice(); }
        if self.first.first().map_or(false,|b| text.first() != Some(b)) { return false; }
        let Some(mut rest) = text.strip_prefix(self.first.as_slice()) else { return false; };
        for piece in &self.middle {
            let Some(behind) = sought(rest,piece).and_then(|n| rest.get(n..)) else { return false; };
            rest = behind;
        }
        // Most texts end with another letter, which is seen at once.
        self.last.last().map_or(true,|b| rest.last() == Some(b) && rest.ends_with(&self.last))
    }

    /// Whether each of some texts matches, or, if `negated`, doesn't. They
    /// lie one behind the other in `bytes`, and `ends` says where each ends.
    pub fn all(&self, bytes: &[u8], ends: &[usize], negated: bool) -> Vec<bool> {
        let small;
        let bytes = if self.insensitive { small = bytes.to_ascii_lowercase(); small.as_slice() } else { bytes };
        if let (true,true,[piece]) = (self.first.is_empty(),self.last.is_empty(),self.middle.as_slice()) {
            if piece.len() <= SHORT { return within(bytes,ends,piece,negated); }
        }
        let mut out = Vec::with_capacity(ends.len());
        let mut from = 0usize;
        for end in ends {
            out.push(self.one(bytes.get(from..*end).unwrap_or_default()) != negated);
            from = *end;
        }
        out
    }
}

/// Which texts have `piece` in them: one search through all of them, as most
/// texts are short and most don't have it.
fn within(bytes: &[u8], ends: &[usize], piece: &[u8], negated: bool) -> Vec<bool> {
    let mut out = vec![negated; ends.len()];
    let (want,mask) = short(piece);
    let mut last = 0u64;
    // The text that the search is in, where it begins, and the others.
    let (mut at,mut from,mut others) = (0usize,0usize,ends.iter());
    let mut end = others.next().copied().unwrap_or(0);
    for (n,b) in bytes.iter().enumerate() {
        last = last << 8 | u64::from(*b);
        if last & mask != want { continue; }
        while n >= end {
            from = end;
            at = at.saturating_add(1);
            match others.next() { Some(e) => end = *e, None => return out }
        }
        if n.saturating_add(1) >= from.saturating_add(piece.len()) {
            if let Some(o) = out.get_mut(at) { *o = !negated; }
        }
    }
    out
}

/// LIKE (false) or ILIKE (true). None selects backslash and Some("") disables escaping.
pub fn like<F: FnMut() -> bool>(text: &str, pattern: &str, escape: Option<&str>,
    insensitive: bool, cancel: F) -> Result<bool> {
    let esc = escape_char(escape)?;
    let mut work = Work { cancel, until_check: 0, budget: 0 };
    work.tick()?;
    if !pattern.chars().any(|c| c == '_' || Some(c) == esc) {
        return Ok(if insensitive { pieces(&text.to_ascii_lowercase(), &pattern.to_ascii_lowercase()) }
            else { pieces(text, pattern) });
    }
    let mut subject = Vec::new();
    for c in text.chars() { work.tick()?; subject.push(fold(c, insensitive)); }
    let mut chars = pattern.chars();
    let mut at = 0;
    let mut anchored = true;
    loop {
        let mut part = Vec::new();
        let mut bad = false;
        let mut more = false;
        while let Some(c) = chars.next() {
            work.tick()?;
            if Some(c) == esc {
                if let Some(x) = chars.next() { part.push(Some(fold(x, insensitive))); }
                else { bad = true; break; }
            } else if c == '%' { more = true; break; }
            else if c == '_' { part.push(None); }
            else { part.push(Some(fold(c, insensitive))); }
        }
        if anchored {
            if !fixed(&subject, at, &part, &mut work)? { return Ok(false); }
            at += part.len();
        } else if !more && !bad {
            if at + part.len() > subject.len() { return Ok(false); }
            return fixed(&subject, subject.len() - part.len(), &part, &mut work);
        } else {
            let prev = at;
            at = match seek(&subject, at, &part, &mut work)? {
                Some(end) => end,
                None => return Ok(false),
            };
            if bad && prev < subject.len() && part.iter().all(|c| c.is_none()) {
                return Err(dangling());
            }
        }
        if bad { return if at < subject.len() { Err(dangling()) } else { Ok(false) }; }
        if !more { return Ok(at == subject.len()); }
        anchored = false;
    }
}

/// Translate SQL SIMILAR TO into an anchored ARE. The two optional escape-quote
/// separators give the outer pieces shortest and the middle piece longest preference.
pub fn similar_to_escape(pattern: &str, escape: Option<&str>) -> Result<String> {
    let esc = escape_char(escape)?;
    let mut chars = pattern.chars();
    let mut out = String::from("^(?:");
    let mut brackets = 0usize;
    let mut initial = false;
    let mut quotes = 0;
    while let Some(c) = chars.next() {
        if Some(c) == esc {
            if let Some(x) = chars.next() {
                if brackets == 0 && x == '"' {
                    quotes += 1;
                    match quotes {
                        1 => out.push_str("){1,1}?("),
                        2 => out.push_str("){1,1}(?:"),
                        _ => return Err(SqlError::new("2200C", String::from(
                            "SQL regular expression may not contain more than two escape-double-quote separators"))),
                    }
                } else { out.push('\\'); out.push(x); }
            }
            initial = false;
        } else if c == '[' {
            brackets += 1;
            initial = true;
            out.push(c);
        } else if brackets > 0 {
            if c == ']' && !initial { brackets -= 1; }
            if c == '\\' { out.push('\\'); }
            initial = initial && c == '^';
            out.push(c);
        } else {
            match c {
                '%' => out.push_str(".*"),
                '_' => out.push('.'),
                '(' => out.push_str("(?:"),
                '\\' | '.' | '^' | '$' => { out.push('\\'); out.push(c); }
                _ => out.push(c),
            }
        }
    }
    out.push_str(")$");
    Ok(out)
}

/// SQL SIMILAR TO with the same escape convention as LIKE.
pub fn similar_to<F: FnMut() -> bool>(text: &str, pattern: &str, escape: Option<&str>, cancel: F)
    -> Result<bool> {
    Regex::compile(&similar_to_escape(pattern, escape)?, "")?.on(text, cancel)?.regexp_like()
}

/// SQL substring(text similar pattern escape escape).
pub fn substring_similar<F: FnMut() -> bool>(text: &str, pattern: &str, escape: Option<&str>, cancel: F)
    -> Result<Option<String>> {
    Regex::compile(&similar_to_escape(pattern, escape)?, "")?.on(text, cancel)?.substring()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_patterns() {
        let cases: [(&str, &str, bool); 12] = [
            ("abc", "abc", true),
            ("abc", "a%", true),
            ("abc", "%c", true),
            ("abc", "%b%", true),
            ("abc", "a_c", true),
            ("abc", "a_", false),
            ("abc", "", false),
            ("", "%", true),
            ("aaab", "%ab", true),
            ("mississippi", "%iss%ppi", true),
            ("a%c", "a\\%c", true),
            ("abc", "a\\%c", false),
        ];
        for (text, pattern, expected) in cases {
            assert!(like(text, pattern, None, false, || false) == Ok(expected));
        }
        // Prepared for all of the texts at once, it says the same.
        let texts = ["","abc","a%c","aaab","mississippi","77","7","x77","77x","7x7","n1770","\u{e4}7\u{fc}7","ABC","a\u{fc}bA\u{fc}Bc","0123456789abcdef"];
        let (mut bytes,mut ends) = (Vec::new(),Vec::new());
        for t in texts { bytes.extend_from_slice(t.as_bytes()); ends.push(bytes.len()); }
        for pattern in ["","%","%%","abc","a%","%c","%b%","%77%","%7%7%","7%7","%ab","%iss%ppi","%iss%iss%iss%","a\\%c","%\\%%","%\u{fc}%","%\u{fc}B%","%123456789%","%12345678%","%9abcdef","77%77","%a%b%c%"] {
            for insensitive in [false,true] {
                let Some(search) = Search::new(pattern,None,insensitive) else { panic!("{}",pattern); };
                let want: Vec<bool> = texts.iter().map(|t| like(t,pattern,None,insensitive,|| false) == Ok(true)).collect();
                assert!(search.all(&bytes,&ends,false) == want, "{}", pattern);
                assert!(search.all(&bytes,&ends,true).iter().zip(&want).all(|(a,b)| a != b), "{}", pattern);
            }
        }
        assert!(Search::new("a_",None,false).is_none() && Search::new("a\\",None,false).is_none() && Search::new("a",Some("xy"),false).is_none());
        assert!(Search::new("a\\%",Some(""),false).map(|s| s.all(b"a\\ba",&[3,4],false)) == Some(vec![true,false]));
        // PostgreSQL raises the escape error only if input remains.
        assert!(like("a", "a\\", None, false, || false) == Ok(false));
        assert!(like("ab", "a\\", None, false, || false).is_err());
    }
}
