//! Sorts result rows by the keys worked out for them.
//!
//! The rows of a large result lie all over memory, and a sort reads each
//! many times. So what decides most comparisons, the start of the first key,
//! is copied into one compact list, and that is sorted; the rows are read
//! only where it doesn't tell them apart. The start of a number is all of it,
//! and then the second key's start is copied as well.
use super::*;

/// Fewer rows than this are sorted as they are.
const FEW: usize = 64;

/// What of one key is copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Part {
    /// Whether the key is NULL and where NULLs go: 0, 1 or 2.
    class: u8,
    /// Ordered like the key, though different keys may share one.
    start: u64,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    first: Part,
    /// Always the same if the first key's start isn't all of it.
    second: Part,
    place: u32,
}

/// How the first keys can be shortened, which needs all of one kind.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind { Text, Whole, Number, Float, Time, Other }

fn kind_of(v: &Value) -> Kind {
    match v {
        Value::Text(_) => Kind::Text,
        Value::Int2(_) | Value::Int4(_) | Value::Int8(_) => Kind::Whole,
        Value::Number(_) => Kind::Number,
        Value::Float8(_) => Kind::Float,
        // Those of one column are all of one type.
        Value::Temporal(_) => Kind::Time,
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

/// A float in the order that SQL has: NaN is the greatest, and the zeros are equal.
pub(super) fn ranked(f: f64) -> u64 {
    if f.is_nan() { return u64::MAX; }
    let bits = if f == 0.0 { 0 } else { f.to_bits() };
    if bits >> 63 == 1 { !bits } else { bits | (1u64 << 63) }
}

/// Whether two keys with the same start are equal.
fn exact(kind: Kind) -> bool { matches!(kind,Kind::Whole | Kind::Float) }

fn part(value: Option<&Value>,key: &SortKey,kind: Kind) -> Part {
    let start = match value {
        None | Some(Value::Null) => return Part { class: if key.nulls_first { 0 } else { 2 },start: 0 },
        _ if kind == Kind::Other => return Part { class: 1,start: 0 },
        Some(Value::Text(s)) => start_of(s),
        Some(Value::Int4(n)) => shifted(i64::from(*n)),
        Some(Value::Int8(n)) => shifted(*n),
        Some(Value::Int2(n)) => shifted(i64::from(*n)),
        Some(Value::Number(n)) => n.start(),
        Some(Value::Float8(f)) => ranked(*f),
        Some(Value::Temporal(t)) => t.start(),
        Some(_) => 0,
    };
    Part { class: 1,start: if key.descending { !start } else { start } }
}

/// Rows to sort, and where the keys of one are: in these columns of it, or
/// else they are all that it has.
struct Rows<'a> {
    all: Vec<&'a [Value]>,
    slots: Option<&'a [usize]>,
}

impl Rows<'_> {
    fn key<'r>(&self,row: &'r [Value],n: usize) -> Option<&'r Value> { key_of(row,self.slots,n) }

    fn compare(&self,a: usize,b: usize,keys: &[SortKey]) -> Ordering {
        match (self.all.get(a),self.all.get(b)) {
            (Some(a),Some(b)) => compare_at(a,b,keys,self.slots),
            _ => Ordering::Equal,
        }
    }
}

/// The key at `n` of a row that has its keys in the columns `slots`, or has
/// nothing but keys.
#[inline]
pub(super) fn key_of<'r>(row: &'r [Value],slots: Option<&[usize]>,n: usize) -> Option<&'r Value> {
    match slots { Some(slots) => row.get(*slots.get(n)?), None => row.get(n) }
}

/// `compare_keys` for rows that have their keys in the columns `slots`, if
/// those are given.
#[inline]
pub(super) fn compare_at(a: &[Value],b: &[Value],keys: &[SortKey],slots: Option<&[usize]>) -> Ordering {
    let Some(slots) = slots else { return compare_keys(a,b,keys); };
    for (key,&slot) in keys.iter().zip(slots) {
        let (Some(x),Some(y)) = (a.get(slot),b.get(slot)) else { return Ordering::Equal; };
        let order = compare_keys(std::slice::from_ref(x),std::slice::from_ref(y),std::slice::from_ref(key));
        if order != Ordering::Equal { return order; }
    }
    Ordering::Equal
}

/// The order of two rows, those with equal keys as they came. `whole` if the
/// entries hold all of the keys.
fn order(a: &Entry,b: &Entry,rows: &Rows,keys: &[SortKey],whole: bool) -> Ordering {
    let short = a.first.cmp(&b.first).then(a.second.cmp(&b.second));
    if short != Ordering::Equal { return short; }
    let long = if whole { Ordering::Equal } else { rows.compare(a.place as usize,b.place as usize,keys) };
    long.then(a.place.cmp(&b.place))
}

/// Notes the kind of `v` as that of the keys so far, or that they differ.
fn join_kind(kind: &mut Option<Kind>,v: Option<&Value>) {
    let Some(v) = v.filter(|v| !v.is_null()) else { return; };
    let this = kind_of(v);
    match kind {
        None => *kind = Some(this),
        Some(k) if *k != this => *k = Kind::Other,
        Some(_) => {}
    }
}

/// The copied starts of the keys of some rows, in the order of the rows, and
/// what is known about them.
struct Starts {
    /// The kinds of the first two keys.
    kinds: (Kind,Kind),
    /// The entries hold all of the keys.
    whole: bool,
    entries: Vec<Entry>,
}

/// `None` if there are too few rows for it to be worth it.
fn starts(rows: &Rows,keys: &[SortKey]) -> Option<Starts> {
    let first = keys.first()?;
    if rows.all.len() < FEW || u32::try_from(rows.all.len()).is_err() { return None; }
    // A row is far from the last one in memory, so each is read just once:
    // as if all keys were of the kind of the first one that isn't NULL.
    let (mut kind,mut next_kind) = (None,None);
    for row in &rows.all {
        if kind.is_none() { join_kind(&mut kind,rows.key(row,0)); }
        if next_kind.is_none() { join_kind(&mut next_kind,rows.key(row,1)); }
        if kind.is_some() && (next_kind.is_some() || keys.len() < 2) { break; }
    }
    let (mut kind,mut next_kind) = (kind.unwrap_or(Kind::Other),next_kind.unwrap_or(Kind::Other));
    loop {
        let next = keys.get(1).filter(|_| exact(kind));
        let (mut met,mut next_met) = (Some(kind),Some(next_kind));
        let mut entries = Vec::with_capacity(rows.all.len());
        let mut place = 0u32;
        for row in &rows.all {
            let own = rows.key(row,0);
            join_kind(&mut met,own);
            let second = match next {
                Some(key) => {
                    let own = rows.key(row,1);
                    join_kind(&mut next_met,own);
                    part(own,key,next_kind)
                }
                None => Part { class: 0,start: 0 },
            };
            entries.push(Entry { first: part(own,first,kind),second,place });
            place = place.saturating_add(1);
        }
        let (met,next_met) = (met.unwrap_or(Kind::Other),next_met.unwrap_or(Kind::Other));
        if met == kind && next_met == next_kind {
            let whole = exact(kind) && (keys.len() == 1 || keys.len() == 2 && exact(next_kind));
            return Some(Starts { kinds: (kind,next_kind),whole,entries });
        }
        // Then no start says anything about keys of kinds that differ. A
        // kind only changes to that, so this ends.
        kind = met;
        next_kind = next_met;
    }
}

/// The places of the rows with these keys in their order, equal ones as they
/// came. `None` if they are too few for it to be worth it.
fn places(rows: &[&Row],keys: &[SortKey]) -> Option<Vec<u32>> {
    let rows = Rows { all: rows.iter().map(|r| r.as_slice()).collect(),slots: None };
    let Starts { whole,mut entries,.. } = starts(&rows,keys)?;
    entries.sort_by(|a,b| order(a,b,&rows,keys,whole));
    Some(entries.iter().map(|e| e.place).collect())
}

/// All keys of rows that were sorted, in a short form that tells whether two
/// are equal. Nobody has to look into the rows for that any more.
pub(super) struct Sorted {
    kinds: (Kind,Kind),
    entries: Vec<Entry>,
}

impl Sorted {
    pub fn len(&self) -> usize { self.entries.len() }

    /// Puts the keys of other rows after these. `None` if they can't be
    /// compared with them.
    pub fn followed(mut self,other: Sorted) -> Option<Sorted> {
        let before = u32::try_from(self.entries.len()).ok()?;
        u32::try_from(self.entries.len().checked_add(other.entries.len())?).ok()?;
        if self.kinds != other.kinds { return None; }
        self.entries.extend(other.entries.into_iter().map(|e| Entry { place: e.place.saturating_add(before),..e }));
        Some(self)
    }

    /// Whether the keys from `from` up to `to` of row `n` are those of the row before it.
    #[inline]
    pub fn equal(&self,n: usize,from: usize,to: usize) -> bool {
        let (Some(a),Some(b)) = (n.checked_sub(1).and_then(|n| self.entries.get(n)),self.entries.get(n)) else { return false; };
        (from > 0 || to < 1 || a.first == b.first) && (from > 1 || to < 2 || a.second == b.second)
    }
}

/// `rows` in the order of `places`, each of which is there once.
fn arranged<T>(rows: Vec<T>,places: &[u32]) -> Vec<T> {
    let mut taken: Vec<Option<T>> = rows.into_iter().map(Some).collect();
    let mut sorted = Vec::with_capacity(taken.len());
    for &place in places {
        if let Some(row) = taken.get_mut(place as usize).and_then(Option::take) { sorted.push(row); }
    }
    sorted
}

/// Sort `rows`, each with its keys behind it, keeping equal ones in order.
pub(super) fn sort(mut rows: Vec<(Row,Row)>,keys: &[SortKey]) -> Vec<(Row,Row)> {
    let found = {
        let all: Vec<&Row> = rows.iter().map(|r| &r.1).collect();
        places(&all,keys)
    };
    match found {
        Some(found) => arranged(rows,&found),
        None => {
            rows.sort_by(|a,b| compare_keys(&a.1,&b.1,keys));
            rows
        }
    }
}

/// The same for the rows of a window. Their keys are in the columns `slots`,
/// if that is given. `known` has what this gave for parts of the rows that
/// were sorted before. Returns the keys if they have a short form.
pub(super) fn sort_window(rows: &mut Vec<window::Input>,keys: &[SortKey],slots: Option<&[usize]>,known: Option<Sorted>) -> Option<Sorted> {
    let known = known.filter(|k| k.len() == rows.len());
    let found = {
        let all = Rows { all: if known.is_some() { Vec::new() } else { rows.iter().map(|r| if slots.is_some() { r.row.as_slice() } else { r.keys.as_slice() }).collect() },slots };
        let made = match known {
            Some(k) => Some(Starts { kinds: k.kinds,whole: true,entries: k.entries }),
            None => starts(&all,keys),
        };
        made.map(|mut made| {
            let whole = made.whole;
            made.entries.sort_by(|a,b| order(a,b,&all,keys,whole));
            made
        })
    };
    let Some(mut found) = found else {
        rows.sort_by(|a,b| if slots.is_some() { compare_at(&a.row,&b.row,keys,slots) } else { compare_keys(&a.keys,&b.keys,keys) });
        return None;
    };
    let places: Vec<u32> = found.entries.iter().map(|e| e.place).collect();
    *rows = arranged(std::mem::take(rows),&places);
    if !found.whole { return None; }
    let mut place = 0u32;
    for e in found.entries.iter_mut() {
        e.place = place;
        place = place.saturating_add(1);
    }
    Some(Sorted { kinds: found.kinds,entries: found.entries })
}

/// The first rows of a sort whose other rows nobody asked for. They come one
/// after the other, and most of those that are too late never have to be kept.
pub(super) struct Top {
    /// How many rows are asked for, at least one.
    size: usize,
    /// The keys of the last of the first `size` rows so far.
    last: Option<Row>,
}

impl Top {
    pub fn new(size: usize) -> Top { Top { size, last: None } }

    pub fn last(&self) -> Option<&Row> { self.last.as_ref() }

    /// Whether a row that comes now with `row` as its keys is too late. One
    /// that is equal to the last is, as equal ones stay in order.
    pub fn misses(&self,row: &[Value],keys: &[SortKey]) -> bool {
        self.last.as_ref().map_or(false,|last| compare_keys(row,last,keys) != Ordering::Less)
    }

    /// `misses` for a row that has its keys in the columns `slots`.
    pub fn misses_at(&self,row: &[Value],keys: &[SortKey],slots: &[usize]) -> bool {
        let Some(last) = &self.last else { return false; };
        for ((key,&slot),y) in keys.iter().zip(slots).zip(last) {
            let Some(x) = row.get(slot) else { return false; };
            let order = compare_keys(std::slice::from_ref(x),std::slice::from_ref(y),std::slice::from_ref(key));
            if order != Ordering::Equal { return order != Ordering::Less; }
        }
        true
    }

    /// Whether there are enough rows for `cut` to be worth it.
    pub fn full(&self,rows: usize) -> bool { rows >= self.size.saturating_mul(2).saturating_add(FEW) }

    /// Sort `rows` and leave the first of them. Returns the others.
    pub fn cut(&mut self,rows: &mut Vec<(Row,Row)>,keys: &[SortKey]) -> Vec<(Row,Row)> {
        *rows = sort(std::mem::take(rows),keys);
        let rest = rows.split_off(self.size.min(rows.len()));
        self.last = rows.last().map(|r| r.1.clone());
        rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(descending: bool,nulls_first: bool) -> SortKey {
        SortKey { bound: Bound { kind: crate::Kind::Const(Value::Null),ty: Type::Text,typmod: -1,pos: 0 },descending,nulls_first }
    }

    fn places(rows: &[(Row,Row)]) -> Vec<Row> { rows.iter().map(|r| r.0.clone()).collect() }

    /// The short comparison never changes the order that the keys have.
    #[test]
    fn it_sorts_like_the_keys_compare() {
        let words = ["","a","ab","abcdefgh","abcdefghi","abcdefgha","b","é","\u{1}","zzzzzzzzz","zzzzzzzz"];
        let mut n = 12345u64;
        for kind in 0..7 {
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
                        (1,2) => Value::Float8(if pick % 2 == 0 { f64::NAN } else { -0.0 }),
                        (2,2) => Value::Float8(if pick % 2 == 0 { f64::INFINITY } else { f64::NEG_INFINITY }),
                        (_,2) => Value::Float8(number as f64 / 3.0),
                        (_,4) => {
                            let text = ["0","1","-1","1.5","1.50","-1.5","10000","9999","0.0001","-0.0001","123456789012","123456789013",
                                "-123456789012","-123456789013","1234567890123456789","1234567890123456788","NaN","Infinity","-Infinity"];
                            types::Numeric::parse(text[pick % text.len()]).map_or(Value::Null,Value::Number)
                        }
                        (_,5) => Value::Int2(number as i16),
                        (_,6) => {
                            let text = ["1 day","24:00:00","-1 day","1 month","30 days","170000000 years","-170000000 years","1 us"];
                            types::parse_text(Type::Interval,text[pick % text.len()]).unwrap_or(Value::Null)
                        }
                        (_,_) => Value::Bool(number > 0),
                    };
                    rows.push((vec![Value::Int4(i)],vec![v,if pick % 11 == 0 { Value::Null } else { Value::Int4((pick % 3) as i32) }]));
                }
                let keys = [key(descending,nulls_first),key(!descending,false)];
                let mut plain = rows.clone();
                plain.sort_by(|a,b| compare_keys(&a.1,&b.1,&keys));
                for size in [1,3,100,400] {
                    let mut top = Top::new(size);
                    let mut kept = Vec::new();
                    for row in rows.clone() {
                        if top.misses(&row.1,&keys) { continue; }
                        kept.push(row);
                        if top.full(kept.len()) { top.cut(&mut kept,&keys); }
                    }
                    // The numbers of the rows, as a NaN isn't equal to itself.
                    assert!(places(&sort(kept,&keys)).get(..size) == places(&plain).get(..size));
                }
                assert!(places(&sort(rows,&keys)) == places(&plain));
            }
        }
    }
}
