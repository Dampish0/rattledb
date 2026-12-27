//! Unicode normalization (UAX #15) and the assigned characters, for the version
//! that PostgreSQL 17 has: `normalize`, `is_normalized` and `unicode_assigned`.
//! The data is in `normalize_data`.
use crate::normalize_data::{ASSIGNED, CANONICAL, CLASSES, COMPATIBLE};
use crate::{check, error, Result};
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub const VERSION: &str = "15.1";

const S: u32 = 0xAC00;
const L: u32 = 0x1100;
const V: u32 = 0x1161;
const T: u32 = 0x11A7;

/// One of the four forms.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Form {
    /// Whether what looks alike becomes alike, as in NFKC and NFKD.
    compatible: bool,
    /// Whether characters are put together again, as in NFC and NFKC.
    composed: bool,
}

impl Form {
    pub fn parse(name: &str) -> Result<Form> {
        let (compatible, composed) = match name.to_ascii_lowercase().as_str() {
            "nfc" => (false, true),
            "nfd" => (false, false),
            "nfkc" => (true, true),
            "nfkd" => (true, false),
            _ => return Err(error("22023", &format!("invalid normalization form: {}", name))),
        };
        Ok(Form { compatible, composed })
    }
}

struct Tables {
    canonical: BTreeMap<u32, Vec<u32>>,
    compatible: BTreeMap<u32, Vec<u32>>,
    classes: BTreeMap<u32, u8>,
    pairs: BTreeMap<(u32, u32), u32>,
    /// The first and the last character of each run.
    assigned: BTreeMap<u32, u32>,
}

fn hex(s: &str) -> u32 { u32::from_str_radix(s, 16).unwrap_or(0) }

fn run(s: &str) -> (u32, u32) {
    match s.split_once('-') { Some((a, b)) => (hex(a), hex(b)), None => (hex(s), hex(s)) }
}

fn list(s: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for part in s.split(',') { out.push(hex(part)); }
    out
}

fn build() -> Tables {
    let mut t = Tables { canonical: BTreeMap::new(), compatible: BTreeMap::new(), classes: BTreeMap::new(),
        pairs: BTreeMap::new(), assigned: BTreeMap::new() };
    for chunk in CANONICAL {
        for item in chunk.split(' ') {
            if let Some((c, parts)) = item.split_once('=') {
                let parts = list(parts);
                if let [a, b] = parts.as_slice() { t.pairs.insert((*a, *b), hex(c)); }
                t.canonical.insert(hex(c), parts);
            } else if let Some((c, parts)) = item.split_once(':') {
                t.canonical.insert(hex(c), list(parts));
            }
        }
    }
    for chunk in COMPATIBLE {
        for item in chunk.split(' ') {
            if let Some((c, parts)) = item.split_once(':') { t.compatible.insert(hex(c), list(parts)); }
        }
    }
    for chunk in CLASSES {
        for item in chunk.split(' ') {
            let Some((range, class)) = item.split_once(':') else { continue; };
            let (a, b) = run(range);
            for c in a..=b { t.classes.insert(c, hex(class) as u8); }
        }
    }
    for chunk in ASSIGNED {
        for item in chunk.split(' ') {
            let (a, b) = run(item);
            t.assigned.insert(a, b);
        }
    }
    t
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(build)
}

impl Tables {
    fn class(&self, c: u32) -> u8 { self.classes.get(&c).copied().unwrap_or(0) }

    /// Adds the parts of `c` to `out`, down to those that have none.
    fn take_apart(&self, c: u32, compatible: bool, out: &mut Vec<u32>) {
        if c < 0xA0 { out.push(c); return; }
        let mut left = vec![c];
        while let Some(c) = left.pop() {
            let s = c.wrapping_sub(S);
            if s < 11172 {
                out.push(L.saturating_add(s / 588));
                out.push(V.saturating_add(s % 588 / 28));
                if s % 28 != 0 { out.push(T.saturating_add(s % 28)); }
                continue;
            }
            let parts = self.canonical.get(&c).or_else(|| if compatible { self.compatible.get(&c) } else { None });
            match parts {
                Some(parts) => { for p in parts.iter().rev() { left.push(*p); } }
                None => out.push(c),
            }
        }
    }

    fn pair(&self, a: u32, b: u32) -> Option<u32> {
        let (l, v) = (a.wrapping_sub(L), b.wrapping_sub(V));
        if l < 19 && v < 21 { return Some(S.saturating_add(l.saturating_mul(588)).saturating_add(v.saturating_mul(28))); }
        let (s, t) = (a.wrapping_sub(S), b.wrapping_sub(T));
        if s < 11172 && s % 28 == 0 && t > 0 && t < 28 { return Some(a.saturating_add(t)); }
        self.pairs.get(&(a, b)).copied()
    }

    /// Puts together what NFC does. `s` is in canonical order.
    fn put_together(&self, s: &[u32]) -> Vec<u32> {
        let mut out: Vec<u32> = Vec::new();
        // The place of the last character that others can join, and the class of
        // the one before the next, or -1 right after it.
        let mut start: Option<usize> = None;
        let mut last = -1;
        for &c in s {
            let class = i32::from(self.class(c));
            let joined = match start {
                Some(at) if last < class => out.get(at).and_then(|a| self.pair(*a, c)).map(|x| (at, x)),
                _ => None,
            };
            if let Some((at, x)) = joined {
                if let Some(place) = out.get_mut(at) { *place = x; }
                continue;
            }
            if class == 0 { start = Some(out.len()); last = -1; } else { last = class; }
            out.push(c);
        }
        out
    }
}

pub fn normalize(s: &str, form: Form) -> Result<String> {
    if s.is_ascii() { return Ok(s.to_string()); }
    let t = tables();
    let mut parts: Vec<u32> = Vec::new();
    for c in s.chars() { t.take_apart(c as u32, form.compatible, &mut parts); }
    // Marks after a character go in the order of their classes.
    let mut ordered: Vec<u32> = Vec::new();
    let mut marks: Vec<(u8, u32)> = Vec::new();
    for c in parts {
        let class = t.class(c);
        if class != 0 { marks.push((class, c)); continue; }
        marks.sort_by_key(|m| m.0);
        for m in marks.drain(..) { ordered.push(m.1); }
        ordered.push(c);
    }
    marks.sort_by_key(|m| m.0);
    for m in marks { ordered.push(m.1); }
    if form.composed { ordered = t.put_together(&ordered); }
    let mut out = String::new();
    for c in ordered { out.push(char::from_u32(c).unwrap_or('\u{fffd}')); }
    check(out.len())?;
    Ok(out)
}

/// Whether every character has a meaning in this version of Unicode.
pub fn assigned(s: &str) -> bool {
    let t = tables();
    s.chars().all(|c| {
        let c = c as u32;
        t.assigned.range(..=c).next_back().is_some_and(|(_, last)| c <= *last)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(s: &str, name: &str) -> String { normalize(s, Form::parse(name).unwrap()).unwrap() }

    #[test]
    fn the_four_forms_differ() {
        assert!(form("\u{e9}", "NFD") == "e\u{301}");
        assert!(form("e\u{301}", "nfc") == "\u{e9}");
        assert!(form("\u{fb01}\u{e9}", "NFKC") == "fi\u{e9}");
        assert!(form("\u{fb01}\u{e9}", "NFKD") == "fie\u{301}");
        assert!(form("\u{fb01}", "NFC") == "\u{fb01}");
        // Marks are sorted by class, and one that another blocks stays.
        assert!(form("a\u{301}\u{323}", "NFC") == "\u{1ea1}\u{301}");
        assert!(form("a\u{300}\u{301}", "NFC") == "\u{e0}\u{301}");
        assert!(form("\u{212b}", "NFC") == "\u{c5}");
        assert!(form("\u{958}", "NFC") == "\u{915}\u{93c}");
        assert!(Form::parse("nfx").is_err());
    }

    #[test]
    fn syllables_are_computed() {
        assert!(form("\u{d55c}", "NFD") == "\u{1112}\u{1161}\u{11ab}");
        assert!(form("\u{1112}\u{1161}\u{11ab}", "NFC") == "\u{d55c}");
        assert!(form("\u{ac00}\u{11a7}", "NFC") == "\u{ac00}\u{11a7}");
    }

    #[test]
    fn unassigned_characters_are_known() {
        assert!(assigned("abc \u{e9} \u{2ffc}"));
        assert!(!assigned("a\u{378}"));
        assert!(!assigned("\u{10ffff}"));
    }
}
