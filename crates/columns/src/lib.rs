//! One column of some rows as an array of plain numbers or words, and the
//! loops that queries run over such arrays: tests, sums, extremes, and
//! finding each row's group.
//!
//! A row holds its values one after the other, so a query that needs two of
//! twenty columns steps over the others in every row, and looks at the type
//! of each value that it needs. An array has nothing but the values, all of
//! one type, which a processor goes through many at a time.
//!
//! This crate knows neither rows nor queries: `store` fills the arrays from
//! rows, `engine` decides which loops give a query's answer. Whatever doesn't
//! fit an array is refused as a whole, and then the rows answer the query.
mod groups;
pub use groups::{Seed, Slots};
use types::{Type, Value};

/// Marks a row that has no value here: its value is NULL.
const NULL: u8 = 1;
/// The same for a row that is older than the column.
const ABSENT: u8 = 2;

/// Up to this many different words are looked for before a word is added.
const FEW: usize = 16;

/// Strings, each different one mostly once.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Words {
    /// Which word each row has.
    places: Vec<u32>,
    /// Where each word ends in `bytes`; it starts where the one before ends.
    ends: Vec<usize>,
    bytes: Vec<u8>,
}

impl Words {
    /// How many words there are. Two of them can be equal.
    pub fn len(&self) -> usize { self.ends.len() }

    pub fn is_empty(&self) -> bool { self.ends.is_empty() }

    pub fn word(&self, n: usize) -> &[u8] {
        let from = n.checked_sub(1).and_then(|p| self.ends.get(p)).copied().unwrap_or(0);
        let to = self.ends.get(n).copied().unwrap_or(from);
        self.bytes.get(from..to).unwrap_or_default()
    }

    /// Which word each row has. It means nothing for a row without a value.
    pub fn places(&self) -> &[u32] { &self.places }

    fn add(&mut self, word: &[u8]) {
        let mut found = None;
        if self.ends.len() <= FEW {
            for n in 0..self.ends.len() { if self.word(n) == word { found = Some(n); break; } }
        }
        let place = match found {
            Some(n) => n,
            None => self.push(word),
        };
        self.places.push(u32::try_from(place).unwrap_or(u32::MAX));
    }

    /// Adds a word that no row has yet and returns its place.
    pub fn push(&mut self, word: &[u8]) -> usize {
        self.bytes.extend_from_slice(word);
        self.ends.push(self.bytes.len());
        self.ends.len().saturating_sub(1)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Data {
    /// Integers, days, microseconds, 0 and 1 for boolean, or a decimal
    /// number in units of its last place.
    Whole(Vec<i64>),
    Float(Vec<f64>),
    Words(Words),
}

/// The values of one column in some rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    /// The type of all the values; `Unknown` if there are none.
    pub ty: Type,
    /// The places behind the point that each has. Only for `Numeric`.
    pub scale: u32,
    pub data: Data,
    /// What the rows without a value have instead; empty if all have one.
    gaps: Vec<u8>,
    /// Whether rows are older than the column. They have its default then.
    pub absent: bool,
}

/// Collects the values of a column. They have to be of one type.
pub struct Maker {
    made: Column,
    rows: usize,
    fits: bool,
}

impl Default for Maker {
    fn default() -> Maker { Maker::new() }
}

impl Maker {
    pub fn new() -> Maker {
        Maker { made: Column { ty: Type::Unknown,scale: 0,data: Data::Whole(Vec::new()),gaps: Vec::new(),absent: false },rows: 0,fits: true }
    }

    /// Whether the values so far can be one array.
    pub fn fits(&self) -> bool { self.fits }

    /// Something that no array holds.
    pub fn refuse(&mut self) { self.fits = false; }

    /// A NULL, or, if `absent`, a row without anything in this column.
    pub fn gap(&mut self, absent: bool) {
        if self.made.gaps.is_empty() { self.made.gaps.resize(self.rows,0); }
        self.made.gaps.push(if absent { ABSENT } else { NULL });
        self.made.absent |= absent;
        self.rows = self.rows.saturating_add(1);
        match &mut self.made.data {
            Data::Whole(v) => v.push(0),
            Data::Float(v) => v.push(0.0),
            Data::Words(w) => w.places.push(0),
        }
    }

    /// Before each value: false if it doesn't fit those before it.
    fn starts(&mut self, ty: Type, scale: u32) -> bool {
        if self.made.ty == Type::Unknown {
            self.made.ty = ty;
            self.made.scale = scale;
            let n = self.rows;
            match ty {
                Type::Float8 => self.made.data = Data::Float(vec![0.0; n]),
                Type::Text | Type::Bpchar => self.made.data = Data::Words(Words { places: vec![0; n],..Words::default() }),
                _ => {}
            }
        }
        if self.made.ty != ty || self.made.scale != scale { self.fits = false; }
        if !self.fits { return false; }
        if !self.made.gaps.is_empty() { self.made.gaps.push(0); }
        self.rows = self.rows.saturating_add(1);
        true
    }

    pub fn whole(&mut self, ty: Type, scale: u32, value: i64) {
        if !self.starts(ty,scale) { return; }
        if let Data::Whole(v) = &mut self.made.data { v.push(value); } else { self.fits = false; }
    }

    pub fn float(&mut self, value: f64) {
        if !self.starts(Type::Float8,0) { return; }
        if let Data::Float(v) = &mut self.made.data { v.push(value); } else { self.fits = false; }
    }

    /// A string of the type `Text`, or `Bpchar`, whose spaces at the end
    /// don't count and are left out.
    pub fn word(&mut self, ty: Type, word: &[u8]) {
        if !self.starts(ty,0) { return; }
        if let Data::Words(w) = &mut self.made.data { w.add(if ty == Type::Bpchar { trimmed(word) } else { word }); } else { self.fits = false; }
    }

    /// A value in the format in which clients get it, for the types whose
    /// rows are stored like that.
    pub fn sent(&mut self, ty: Type, bytes: &[u8]) {
        let whole = match (ty,bytes) {
            (Type::Numeric,_) => {
                match decimal(bytes) { Some((scale,n)) => self.whole(ty,scale,n), None => self.fits = false }
                return;
            }
            (Type::Int2,[a,b]) => i64::from(i16::from_be_bytes([*a,*b])),
            (Type::Date,[a,b,c,d]) => i64::from(i32::from_be_bytes([*a,*b,*c,*d])),
            (Type::Time | Type::Timestamp | Type::Timestamptz,[a,b,c,d,e,f,g,h]) => i64::from_be_bytes([*a,*b,*c,*d,*e,*f,*g,*h]),
            _ => { self.fits = false; return; }
        };
        self.whole(ty,0,whole);
    }

    pub fn value(&mut self, value: &Value) {
        match value {
            Value::Null => self.gap(false),
            Value::Bool(b) => self.whole(Type::Bool,0,i64::from(*b)),
            Value::Int2(n) => self.whole(Type::Int2,0,i64::from(*n)),
            Value::Int4(n) => self.whole(Type::Int4,0,i64::from(*n)),
            Value::Int8(n) => self.whole(Type::Int8,0,*n),
            Value::Float8(x) => self.float(*x),
            Value::Text(s) => self.word(Type::Text,s.as_bytes()),
            Value::Bpchar(s) => self.word(Type::Bpchar,s.as_bytes()),
            Value::Number(_) | Value::Temporal(_) => {
                let ty = types::type_of(value);
                match types::send(value) { Ok(bytes) => self.sent(ty,&bytes), Err(_) => self.fits = false }
            }
            _ => self.fits = false,
        }
    }

    pub fn done(self) -> Option<Column> { self.fits.then_some(self.made) }
}

/// The word without spaces at its end.
pub fn trimmed(word: &[u8]) -> &[u8] {
    let end = word.iter().rposition(|b| *b != b' ').map_or(0, |n| n.saturating_add(1));
    word.get(..end).unwrap_or_default()
}

/// 10 to the power of `n`, if it's a machine word.
pub fn power(n: u32) -> Option<i64> { 10i64.checked_pow(n) }

/// A number in the format of PostgreSQL's `numeric_send` as its scale and
/// the units of its last place. None if they are too many for a machine
/// word, and for NaN and the infinities.
pub fn decimal(sent: &[u8]) -> Option<(u32,i64)> {
    let mut words = sent.chunks_exact(2).map(|w| match w { [a,b] => u16::from_be_bytes([*a,*b]), _ => 0 });
    let groups = i32::from(words.next()?);
    let weight = i32::from(words.next()? as i16);
    let negative = match words.next()? { 0 => false, 0x4000 => true, _ => return None };
    let scale = u32::from(words.next()?);
    if scale > 16 { return None; }
    let mut n = 0i64;
    for group in words { n = n.checked_mul(10_000)?.checked_add(i64::from(group))?; }
    if n == 0 { return Some((scale,0)); }
    // The last group counts 10000^(weight - groups + 1).
    let shift = weight.checked_sub(groups)?.checked_add(1)?.checked_mul(4)?.checked_add(scale as i32)?;
    let by = power(shift.unsigned_abs())?;
    let n = if shift >= 0 { n.checked_mul(by)? } else if n % by == 0 { n / by } else { return None; };
    Some((scale,if negative { n.checked_neg()? } else { n }))
}

/// `n` as a value of the type `ty`, in units of the last of `scale` places.
pub fn value(ty: Type, scale: u32, n: i64) -> Option<Value> {
    Some(match ty {
        Type::Bool => Value::Bool(n != 0),
        Type::Int2 => Value::Int2(i16::try_from(n).ok()?),
        Type::Int4 => Value::Int4(i32::try_from(n).ok()?),
        Type::Int8 => Value::Int8(n),
        Type::Numeric => Value::Number(types::Numeric::of_units(i128::from(n),scale)),
        Type::Date => types::receive(ty,&i32::try_from(n).ok()?.to_be_bytes()).ok()?,
        Type::Time | Type::Timestamp | Type::Timestamptz => types::receive(ty,&n.to_be_bytes()).ok()?,
        _ => return None,
    })
}

/// What [`Column::math`] can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Math { Add, Sub, Mul }

impl Column {
    pub fn len(&self) -> usize {
        match &self.data { Data::Whole(v) => v.len(), Data::Float(v) => v.len(), Data::Words(w) => w.places.len() }
    }

    pub fn is_empty(&self) -> bool { self.len() == 0 }

    /// A column of computed values. The rows without one are those that
    /// `a` or `b` lack.
    pub fn computed(ty: Type, scale: u32, values: Vec<i64>, a: &Column, b: &Column) -> Column {
        let gaps = match (a.gaps.is_empty(),b.gaps.is_empty()) {
            (true,_) => b.gaps.clone(),
            (_,true) => a.gaps.clone(),
            _ => a.gaps.iter().zip(&b.gaps).map(|(x,y)| x | y).collect(),
        };
        let mut values = values;
        // `sum` relies on it.
        for (v,g) in values.iter_mut().zip(&gaps) { if *g != 0 { *v = 0; } }
        Column { ty,scale,data: Data::Whole(values),gaps,absent: a.absent || b.absent }
    }

    /// The column with the only value of `default` in the rows that are older
    /// than the column. None if no array holds both.
    pub fn filled(&self, default: &Column) -> Option<Column> {
        let mut out = self.clone();
        if out.ty == Type::Unknown {
            out.ty = default.ty;
            out.scale = default.scale;
            match &default.data {
                Data::Whole(_) => {}
                Data::Float(_) => out.data = Data::Float(vec![0.0; self.len()]),
                Data::Words(_) => out.data = Data::Words(Words { places: vec![0; self.len()],..Words::default() }),
            }
        }
        if out.ty != default.ty || out.scale != default.scale { return None; }
        let gaps = std::mem::take(&mut out.gaps);
        match (&mut out.data,&default.data) {
            (Data::Whole(v),Data::Whole(d)) => {
                let d = *d.first()?;
                for (x,g) in v.iter_mut().zip(&gaps) { if *g == ABSENT { *x = d; } }
            }
            (Data::Float(v),Data::Float(d)) => {
                let d = *d.first()?;
                for (x,g) in v.iter_mut().zip(&gaps) { if *g == ABSENT { *x = d; } }
            }
            (Data::Words(v),Data::Words(d)) => {
                let d = u32::try_from(v.push(d.word(0))).ok()?;
                for (x,g) in v.places.iter_mut().zip(&gaps) { if *g == ABSENT { *x = d; } }
            }
            _ => return None,
        }
        out.absent = false;
        if gaps.iter().any(|g| *g == NULL) { out.gaps = gaps.iter().map(|g| if *g == ABSENT { 0 } else { *g }).collect(); }
        Some(out)
    }

    /// The same value in `rows` rows.
    pub fn repeated(ty: Type, scale: u32, value: i64, rows: usize) -> Column {
        Column { ty,scale,data: Data::Whole(vec![value; rows]),gaps: Vec::new(),absent: false }
    }

    /// No value in any of `rows` rows.
    pub fn nothing(rows: usize) -> Column {
        Column { ty: Type::Unknown,scale: 0,data: Data::Whole(vec![0; rows]),gaps: vec![NULL; rows],absent: false }
    }

    /// The column with values only in the rows of `keep`.
    pub fn only(&self, keep: &[bool]) -> Column {
        let mut out = self.clone();
        if out.gaps.is_empty() { out.gaps.resize(self.len(),0); }
        for (g,k) in out.gaps.iter_mut().zip(keep) { if !*k { *g = NULL; } }
        // `sum` relies on it.
        if let Data::Whole(v) = &mut out.data { for (x,k) in v.iter_mut().zip(keep) { if !*k { *x = 0; } } }
        out
    }

    /// The values that each part has in its own rows, which no other part
    /// has. The rest of the `rows` rows has none. None if no array holds them
    /// together.
    pub fn chosen<C: AsRef<Column>>(parts: &[(C,Vec<bool>)], rows: usize) -> Option<Column> {
        let mut out = Column::nothing(rows);
        for (part,own) in parts {
            let part = part.as_ref();
            if part.ty == Type::Unknown { continue; }
            if out.ty == Type::Unknown {
                out.ty = part.ty;
                out.scale = part.scale;
                match &part.data {
                    Data::Whole(_) => {}
                    Data::Float(_) => out.data = Data::Float(vec![0.0; rows]),
                    Data::Words(_) => out.data = Data::Words(Words { places: vec![0; rows],..Words::default() }),
                }
            }
            if out.ty != part.ty || out.scale != part.scale { return None; }
            let mut taken = own.clone();
            part.keep_there(&mut taken,false);
            match (&mut out.data,&part.data) {
                (Data::Whole(to),Data::Whole(v)) => for ((x,y),k) in to.iter_mut().zip(v).zip(&taken) { if *k { *x = *y; } },
                (Data::Float(to),Data::Float(v)) => for ((x,y),k) in to.iter_mut().zip(v).zip(&taken) { if *k { *x = *y; } },
                (Data::Words(to),Data::Words(v)) => {
                    let first = u32::try_from(to.len()).ok()?;
                    for n in 0..v.len() { to.push(v.word(n)); }
                    for ((x,y),k) in to.places.iter_mut().zip(&v.places).zip(&taken) { if *k { *x = y.checked_add(first)?; } }
                }
                _ => return None,
            }
            for (g,k) in out.gaps.iter_mut().zip(&taken) { if *k { *g = 0; } }
        }
        if out.gaps.iter().all(|g| *g == 0) { out.gaps = Vec::new(); }
        Some(out)
    }

    /// The numbers, if that is what it has.
    pub fn whole(&self) -> Option<&[i64]> { if let Data::Whole(v) = &self.data { Some(v) } else { None } }

    /// About how many bytes it takes.
    pub fn weight(&self) -> usize {
        let data = match &self.data {
            Data::Whole(v) => v.len().saturating_mul(8),
            Data::Float(v) => v.len().saturating_mul(8),
            Data::Words(w) => w.places.len().saturating_mul(4).saturating_add(w.ends.len().saturating_mul(8)).saturating_add(w.bytes.len()),
        };
        data.saturating_add(self.gaps.len()).saturating_add(std::mem::size_of::<Column>())
    }

    /// Whether some rows may lack a value.
    pub fn has_gaps(&self) -> bool { !self.gaps.is_empty() }

    /// Keeps only rows that have a value, or, if `without`, that have none.
    pub fn keep_there(&self, keep: &mut [bool], without: bool) {
        if self.gaps.is_empty() {
            if without { for k in keep { *k = false; } }
            return;
        }
        for (k,g) in keep.iter_mut().zip(&self.gaps) { *k &= (*g != 0) == without; }
    }

    /// Keeps only rows whose number is one of `low` to `high`.
    pub fn keep_between(&self, keep: &mut [bool], low: i64, high: i64) {
        let Data::Whole(v) = &self.data else { return; };
        for (k,x) in keep.iter_mut().zip(v) { *k &= low <= *x && *x <= high; }
        self.keep_there(keep,false);
    }

    /// Keeps only rows whose number is another one.
    pub fn keep_but(&self, keep: &mut [bool], value: i64) {
        let Data::Whole(v) = &self.data else { return; };
        for (k,x) in keep.iter_mut().zip(v) { *k &= *x != value; }
        self.keep_there(keep,false);
    }

    /// Keeps only rows whose number is one of `values`, which are in order,
    /// or, if `not`, isn't.
    pub fn keep_among(&self, keep: &mut [bool], values: &[i64], not: bool) {
        let Data::Whole(v) = &self.data else { return; };
        for (k,x) in keep.iter_mut().zip(v) { if *k { *k = values.binary_search(x).is_ok() != not; } }
        self.keep_there(keep,false);
    }

    /// Keeps only rows whose number is less than `value`, equal to it, or
    /// more, as `less`, `equal` and `more` say. NaN is more than all others.
    pub fn keep_order(&self, keep: &mut [bool], value: f64, less: bool, equal: bool, more: bool) {
        let Data::Float(v) = &self.data else { return; };
        for (k,x) in keep.iter_mut().zip(v) {
            *k &= if *x < value { less } else if *x == value { equal } else if *x > value { more }
                else if !x.is_nan() { less } else if value.is_nan() { equal } else { more };
        }
        self.keep_there(keep,false);
    }

    /// Keeps only the rows of the words that `passes` has for each word.
    pub fn keep_words(&self, keep: &mut [bool], passes: &[bool]) {
        let Data::Words(w) = &self.data else { return; };
        for (k,p) in keep.iter_mut().zip(&w.places) { *k &= passes.get(*p as usize).copied().unwrap_or(false); }
        self.keep_there(keep,false);
    }

    /// The sums, differences or products of the numbers of two columns. None
    /// if one isn't from `least` to `most`, or if either has no numbers.
    /// A product has the places behind the point of both.
    pub fn math(op: Math, a: &Column, b: &Column, least: i64, most: i64) -> Option<Column> {
        let (x,y) = (a.whole()?,b.whole()?);
        let mut out = Vec::with_capacity(x.len());
        // Whatever went wrong shows at the end, which leaves the loops short.
        let mut bad = x.len() != y.len();
        let scale = if op == Math::Mul { a.scale.checked_add(b.scale)? } else { a.scale.max(b.scale) };
        if op == Math::Mul {
            for (x,y) in x.iter().zip(y) {
                let (n,over) = x.overflowing_mul(*y);
                bad |= over || n < least || n > most;
                out.push(n);
            }
        } else {
            let (p,q) = (power(scale.saturating_sub(a.scale))?,power(scale.saturating_sub(b.scale))?);
            for (x,y) in x.iter().zip(y) {
                let (x,one) = x.overflowing_mul(p);
                let (y,two) = y.overflowing_mul(q);
                let (n,over) = if op == Math::Add { x.overflowing_add(y) } else { x.overflowing_sub(y) };
                bad |= one || two || over || n < least || n > most;
                out.push(n);
            }
        }
        (!bad).then(|| Column::computed(if a.ty == Type::Unknown { b.ty } else { a.ty },scale,out,a,b))
    }

    /// How many of the rows in `keep` have a value.
    pub fn count(&self, keep: &[bool]) -> i64 {
        let mut n = 0i64;
        if self.gaps.is_empty() {
            for k in keep { n = n.wrapping_add(i64::from(*k)); }
        } else {
            for (k,g) in keep.iter().zip(&self.gaps) { n = n.wrapping_add(i64::from(*k && *g == 0)); }
        }
        n
    }

    /// The sum of the numbers of the rows in `keep`.
    pub fn sum(&self, keep: &[bool]) -> i128 {
        let Data::Whole(v) = &self.data else { return 0; };
        // Two sums, of the upper halves and of the lower ones. Neither can
        // overflow, and the processor adds several numbers at once. A row
        // without a value has a 0.
        let (mut high,mut low) = (0i64,0i64);
        for (k,x) in keep.iter().zip(v) {
            let x = *x & i64::from(*k).wrapping_neg();
            high = high.wrapping_add(x >> 32);
            low = low.wrapping_add(x & 0xffff_ffff);
        }
        (i128::from(high) << 32).wrapping_add(i128::from(low))
    }

    /// The least and the greatest number of the rows in `keep`.
    pub fn extremes(&self, keep: &[bool]) -> Option<(i64,i64)> {
        let Data::Whole(v) = &self.data else { return None; };
        let (mut least,mut most,mut any) = (i64::MAX,i64::MIN,false);
        if self.gaps.is_empty() {
            for (k,x) in keep.iter().zip(v) {
                any |= *k;
                least = least.min(if *k { *x } else { i64::MAX });
                most = most.max(if *k { *x } else { i64::MIN });
            }
        } else {
            for ((k,x),g) in keep.iter().zip(v).zip(&self.gaps) {
                let k = *k && *g == 0;
                any |= k;
                least = least.min(if k { *x } else { i64::MAX });
                most = most.max(if k { *x } else { i64::MIN });
            }
        }
        any.then_some((least,most))
    }

    /// Whether row `n` has a value.
    pub fn there(&self, n: usize) -> bool { self.gaps.get(n).map_or(true, |g| *g == 0) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(values: &[Option<i64>]) -> Column {
        let mut maker = Maker::new();
        for v in values { match v { Some(n) => maker.whole(Type::Int8,0,*n), None => maker.gap(false) } }
        maker.done().unwrap_or_else(|| Column::repeated(Type::Unknown,0,0,0))
    }

    #[test]
    fn parts_of_columns() {
        let a = numbers(&[Some(1),Some(2),None,Some(4)]);
        let b = Column::repeated(Type::Int8,0,9,4);
        let only = a.only(&[false,true,true,true]);
        assert!(only == numbers(&[None,Some(2),None,Some(4)]) && only.sum(&[true; 4]) == 6);
        let parts = [(Box::new(a.clone()),vec![true,false,true,false]),(Box::new(b),vec![false,true,false,false])];
        assert!(Column::chosen(&parts,4) == Some(numbers(&[Some(1),Some(9),None,None])));
        let finer = [(Box::new(a),vec![true,false,false,false]),(Box::new(Column::repeated(Type::Int8,2,9,4)),vec![false,true,true,true])];
        assert!(Column::chosen(&finer,4) == None);
        assert!(Column::nothing(4).count(&[true; 4]) == 0);
        let words = |list: [&str; 3]| {
            let mut maker = Maker::new();
            for w in list { maker.word(Type::Text,w.as_bytes()); }
            Box::new(maker.done().unwrap_or_else(|| Column::nothing(3)))
        };
        let both = Column::chosen(&[(words(["a","b","a"]),vec![false,true,false]),(words(["x","y","z"]),vec![true,false,true])],3);
        assert!(both.is_some());
        if let Some(Column { data: Data::Words(w), gaps, .. }) = both {
            assert!(gaps.is_empty());
            assert!(w.places().iter().map(|p| w.word(*p as usize)).collect::<Vec<_>>() == [b"x",b"b",b"z"]);
        }
    }

    #[test]
    fn numbers_with_gaps() {
        let c = numbers(&[None,Some(i64::MAX),Some(i64::MAX),None,Some(-3),Some(i64::MIN)]);
        let all = [true; 6];
        assert!(c.len() == 6 && c.has_gaps() && !c.absent);
        assert!(c.count(&all) == 4);
        assert!(c.sum(&all) == i128::from(i64::MAX) * 2 - 3 + i128::from(i64::MIN));
        assert!(c.extremes(&all) == Some((i64::MIN,i64::MAX)));
        assert!(c.extremes(&[true,false,false,true,false,false]).is_none());
        let mut keep = all;
        c.keep_between(&mut keep,-3,0);
        assert!(keep == [false,false,false,false,true,false]);
        let mut keep = all;
        c.keep_but(&mut keep,-3);
        assert!(keep == [false,true,true,false,false,true]);
        let mut keep = all;
        c.keep_among(&mut keep,&[-3,7],false);
        assert!(keep == [false,false,false,false,true,false]);
        let mut keep = all;
        c.keep_among(&mut keep,&[-3,7],true);
        assert!(keep == [false,true,true,false,false,true]);
        let mut keep = all;
        c.keep_there(&mut keep,true);
        assert!(keep == [true,false,false,true,false,false]);
        assert!(!c.there(0) && c.there(1));
    }

    #[test]
    fn math_minds_places_and_limits() {
        let (mut a,mut b) = (numbers(&[Some(150),None,Some(-20)]),numbers(&[Some(3),Some(4),Some(5)]));
        (a.scale,b.scale) = (2,1);
        let all = |op| Column::math(op,&a,&b,i64::MIN,i64::MAX);
        assert!(all(Math::Add).map(|c| (c.scale,c.whole() == Some(&[180i64,0,30][..]),c.there(1))) == Some((2,true,false)));
        assert!(all(Math::Sub).map(|c| (c.scale,c.whole() == Some(&[120i64,0,-70][..]))) == Some((2,true)));
        assert!(all(Math::Mul).map(|c| (c.scale,c.whole() == Some(&[450i64,0,-100][..]))) == Some((3,true)));
        assert!(Column::math(Math::Mul,&a,&b,-100,449).is_none());
        let most = numbers(&[Some(i64::MAX)]);
        assert!(Column::math(Math::Add,&most,&most,i64::MIN,i64::MAX).is_none());
        assert!(Column::math(Math::Mul,&most,&most,i64::MIN,i64::MAX).is_none());
        assert!(Column::math(Math::Sub,&most,&most,i64::MIN,i64::MAX).is_some());
    }

    #[test]
    fn floats_in_order() {
        let mut maker = Maker::new();
        for x in [1.0,f64::NAN,f64::NEG_INFINITY,-0.0] { maker.float(x); }
        maker.gap(false);
        let Some(c) = maker.done() else { panic!("refused"); };
        let kept = |value: f64, less: bool, equal: bool, more: bool| {
            let mut keep = [true; 5];
            c.keep_order(&mut keep,value,less,equal,more);
            keep
        };
        assert!(kept(0.0,true,false,false) == [false,false,true,false,false]);
        assert!(kept(0.0,false,true,true) == [true,true,false,true,false]);
        assert!(kept(f64::NAN,true,false,false) == [true,false,true,true,false]);
        assert!(kept(f64::NAN,false,true,false) == [false,true,false,false,false]);
    }

    #[test]
    fn sums_are_exact() {
        let values: Vec<Option<i64>> = (0..200i64).map(|n| Some(if n % 2 == 0 { i64::MIN + n } else { -n })).collect();
        let want: i128 = values.iter().flatten().map(|n| i128::from(*n)).sum();
        assert!(numbers(&values).sum(&[true; 200]) == want);
    }

    #[test]
    fn words_are_shared() {
        let mut maker = Maker::new();
        maker.gap(true);
        for w in ["a","b","a","","b"] { maker.word(Type::Text,w.as_bytes()); }
        let Some(c) = maker.done() else { panic!("refused"); };
        let Data::Words(w) = &c.data else { panic!("no words"); };
        assert!(c.absent && w.len() == 3 && w.word(0) == b"a" && w.word(1) == b"b" && w.word(2).is_empty());
        let mut keep = [true; 6];
        c.keep_words(&mut keep,&[true,false,false]);
        assert!(keep == [false,true,false,true,false,false]);
        // Many different ones are found all the same.
        let mut maker = Maker::new();
        for n in 0..100 { maker.word(Type::Bpchar,format!("{}  ",n % 50).as_bytes()); }
        let Some(c) = maker.done() else { panic!("refused"); };
        let Data::Words(w) = &c.data else { panic!("no words"); };
        for n in 0..100usize {
            let place = w.places().get(n).copied().unwrap_or(u32::MAX);
            assert!(w.word(place as usize) == (n % 50).to_string().as_bytes());
        }
    }

    #[test]
    fn values_come_back() {
        for text in [("12.30",Type::Numeric),("-7",Type::Int2),("2026-12-26",Type::Date),("2026-12-26 10:11:12.5",Type::Timestamp),("-infinity",Type::Timestamptz)] {
            let Ok(v) = types::parse_text(text.1,text.0) else { panic!("{}",text.0); };
            let mut maker = Maker::new();
            maker.value(&v);
            let Some(c) = maker.done() else { panic!("refused {}",text.0); };
            let n = c.whole().and_then(|v| v.first()).copied().unwrap_or(0);
            assert!(value(c.ty,c.scale,n) == Some(v), "{}", text.0);
        }
    }

    #[test]
    fn older_rows_get_the_default() {
        let mut maker = Maker::new();
        maker.gap(true);
        maker.whole(Type::Int4,0,5);
        maker.gap(false);
        let Some(c) = maker.done() else { panic!("refused"); };
        let Some(f) = c.filled(&Column::repeated(Type::Int4,0,9,1)) else { panic!("refused"); };
        assert!(!f.absent && f.whole() == Some(&[9i64,5,0][..]) && f.there(0) && !f.there(2));
        assert!(c.filled(&Column::repeated(Type::Int8,0,9,1)).is_none());
        // Every row is older.
        let mut maker = Maker::new();
        maker.gap(true);
        maker.gap(true);
        let Some(c) = maker.done() else { panic!("refused"); };
        let mut word = Maker::new();
        word.word(Type::Text,b"new");
        let Some(f) = word.done().and_then(|w| c.filled(&w)) else { panic!("refused"); };
        let Data::Words(w) = &f.data else { panic!("no words"); };
        assert!(!f.has_gaps() && w.places() == [0,0] && w.word(0) == b"new");
    }

    #[test]
    fn mixed_types_are_refused() {
        let mut maker = Maker::new();
        maker.whole(Type::Int4,0,1);
        maker.whole(Type::Int8,0,1);
        assert!(maker.done().is_none());
        let mut maker = Maker::new();
        maker.whole(Type::Numeric,2,1);
        maker.gap(false);
        maker.whole(Type::Numeric,3,1);
        assert!(!maker.fits());
        let mut maker = Maker::new();
        maker.gap(false);
        maker.float(1.5);
        maker.word(Type::Text,b"x");
        assert!(maker.done().is_none());
    }

    #[test]
    fn decimals() {
        let sent = |weight: i16, sign: u16, scale: u16, groups: &[u16]| {
            let mut out = Vec::new();
            for w in [groups.len() as u16,weight as u16,sign,scale] { out.extend_from_slice(&w.to_be_bytes()); }
            for g in groups { out.extend_from_slice(&g.to_be_bytes()); }
            out
        };
        assert!(decimal(&sent(0,0,2,&[12,3400])) == Some((2,1234)));
        assert!(decimal(&sent(0,0x4000,2,&[12,3400])) == Some((2,-1234)));
        assert!(decimal(&sent(1,0,0,&[5])) == Some((0,50_000)));
        assert!(decimal(&sent(1,0,3,&[5])) == Some((3,50_000_000)));
        assert!(decimal(&sent(-1,0,4,&[7])) == Some((4,7)));
        assert!(decimal(&sent(-1,0,3,&[70])) == Some((3,7)));
        assert!(decimal(&sent(0,0,5,&[])) == Some((5,0)));
        // More digits than the scale has, too many of them, and no number.
        assert!(decimal(&sent(-1,0,3,&[71])).is_none());
        assert!(decimal(&sent(4,0,0,&[9999,9999,9999,9999,9999])).is_none());
        assert!(decimal(&sent(9,0,0,&[1])).is_none());
        assert!(decimal(&sent(0,0xc000,0,&[])).is_none());
        assert!(decimal(&[0,1]).is_none());
        assert!(trimmed(b"a b  ") == b"a b" && trimmed(b"   ").is_empty());
    }
}
