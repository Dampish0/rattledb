//! Sorts result rows by the keys worked out for them.
//!
//! The rows of a large result lie all over memory, and a sort reads each
//! many times. So what decides most comparisons, the start of the first key,
//! is copied into one compact list, and that is sorted; the rows are read
//! only where it doesn't tell them apart.
use super::*;

/// Fewer rows than this are sorted as they are.
const FEW: usize = 64;

#[derive(Debug, Clone, Copy)]
struct Entry {
    /// Whether the first key is NULL and where NULLs go: 0, 1 or 2.
    class: u8,
    /// Ordered like the first key, though different keys may share one.
    start: u64,
    place: u32,
}

/// How the first keys can be shortened, which needs all of one kind.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind { Text, Whole, Other }

fn kind_of(v: &Value) -> Kind {
    match v {
        Value::Text(_) => Kind::Text,
        Value::Int4(_) | Value::Int8(_) => Kind::Whole,
        _ => Kind::Other,
    }
}

/// The first eight bytes, a shorter text filled up with zeros.
fn start_of(s: &str) -> u64 {
    let mut out = 0u64;
    let mut left = 8u32;
    for &b in s.as_bytes().iter().take(8) {
        out = out << 8 | u64::from(b);
        left = left.saturating_sub(1);
    }
    if left >= 8 { 0 } else { out << left.saturating_mul(8) }
}

/// A whole number in the order of unsigned ones.
fn shifted(n: i64) -> u64 { (n as u64) ^ (1u64 << 63) }

fn entry(place: u32,first: Option<&Value>,key: &SortKey,kind: Kind) -> Entry {
    let start = match first {
        None | Some(Value::Null) => return Entry { class: if key.nulls_first { 0 } else { 2 },start: 0,place },
        _ if kind == Kind::Other => return Entry { class: 1,start: 0,place },
        Some(Value::Text(s)) => start_of(s),
        Some(Value::Int4(n)) => shifted(i64::from(*n)),
        Some(Value::Int8(n)) => shifted(*n),
        Some(_) => 0,
    };
    Entry { class: 1,start: if key.descending { !start } else { start },place }
}

/// The order of two rows, those with equal keys as they came.
fn order(a: &Entry,b: &Entry,rows: &[(Row,Row)],keys: &[SortKey]) -> Ordering {
    let short = a.class.cmp(&b.class).then(a.start.cmp(&b.start));
    if short != Ordering::Equal { return short; }
    let long = match (rows.get(a.place as usize),rows.get(b.place as usize)) {
        (Some(x),Some(y)) => compare_keys(&x.1,&y.1,keys),
        _ => Ordering::Equal,
    };
    long.then(a.place.cmp(&b.place))
}

/// Sort `rows`, each with its keys behind it, keeping equal ones in order.
pub(super) fn sort(mut rows: Vec<(Row,Row)>,keys: &[SortKey]) -> Vec<(Row,Row)> {
    let first = match keys.first() {
        Some(k) if rows.len() >= FEW && u32::try_from(rows.len()).is_ok() => k,
        _ => {
            rows.sort_by(|a,b| compare_keys(&a.1,&b.1,keys));
            return rows;
        }
    };
    let mut kind = None;
    for (_,k) in &rows {
        let Some(v) = k.first().filter(|v| !v.is_null()) else { continue; };
        let this = kind_of(v);
        if this == Kind::Other || kind.map_or(false,|k| k != this) { kind = Some(Kind::Other); break; }
        kind = Some(this);
    }
    let kind = kind.unwrap_or(Kind::Other);
    let mut entries = Vec::with_capacity(rows.len());
    let mut place = 0u32;
    for (_,k) in &rows {
        entries.push(entry(place,k.first(),first,kind));
        place = place.saturating_add(1);
    }
    entries.sort_by(|a,b| order(a,b,&rows,keys));
    let mut taken: Vec<Option<(Row,Row)>> = rows.into_iter().map(Some).collect();
    let mut sorted = Vec::with_capacity(taken.len());
    for e in &entries {
        if let Some(row) = taken.get_mut(e.place as usize).and_then(Option::take) { sorted.push(row); }
    }
    sorted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(descending: bool,nulls_first: bool) -> SortKey {
        SortKey { bound: Bound { kind: crate::Kind::Const(Value::Null),ty: Type::Text,typmod: -1,pos: 0 },descending,nulls_first }
    }

    /// The short comparison never changes the order that the keys have.
    #[test]
    fn it_sorts_like_the_keys_compare() {
        let words = ["","a","ab","abcdefgh","abcdefghi","abcdefgha","b","é","\u{1}","zzzzzzzzz","zzzzzzzz"];
        let mut n = 12345u64;
        for kind in 0..4 {
            for (descending,nulls_first) in [(false,false),(false,true),(true,false),(true,true)] {
                let mut rows = Vec::new();
                for i in 0..500 {
                    n = n.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let pick = (n >> 33) as usize;
                    let word = Value::Text(words[pick % words.len()].to_string());
                    let number = (pick % 9) as i64 - 4;
                    let v = match (pick % 7,kind) {
                        (0,_) => Value::Null,
                        (_,0) => word,
                        (1,1) => Value::Int8(if pick % 2 == 0 { i64::MAX } else { i64::MIN }),
                        (2,1) => Value::Int8(number),
                        (_,1) => Value::Int4(number as i32),
                        (_,2) => Value::Float8(number as f64),
                        (_,_) => Value::Bool(number > 0),
                    };
                    rows.push((vec![Value::Int4(i)],vec![v,Value::Int4((pick % 3) as i32)]));
                }
                let keys = [key(descending,nulls_first),key(!descending,false)];
                let mut plain = rows.clone();
                plain.sort_by(|a,b| compare_keys(&a.1,&b.1,&keys));
                assert!(sort(rows,&keys) == plain);
            }
        }
    }
}
