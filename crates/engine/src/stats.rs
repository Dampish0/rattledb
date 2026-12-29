//! Floating point moments and ordered-set final functions.
use super::*;

pub fn pair(name: &str) -> Option<&'static str> {
    ["corr","covar_pop","covar_samp","regr_avgx","regr_avgy","regr_count",
     "regr_intercept","regr_r2","regr_slope","regr_sxx","regr_sxy","regr_syy"]
        .into_iter().find(|&s| s == name)
}

/// Corrected sums of products avoid subtracting two nearly equal squares.
/// PostgreSQL accumulates the independent variable in the second argument.
#[derive(Clone, Default)]
pub struct Moments {
    n: i64,
    x: f64,
    y: f64,
    xx: f64,
    yy: f64,
    xy: f64,
}

impl Moments {
    pub fn add(&mut self, op: &str, y: Value, x: Value) -> Result<(), SqlError> {
        let y = match y { Value::Float8(v) => v, _ => return Ok(()) };
        let x = match x { Value::Float8(v) => v, _ if pair(op).is_none() => y, _ => return Ok(()) };
        self.add_two(y,x)
    }

    #[inline]
    pub fn add_two(&mut self, y: f64, x: f64) -> Result<(), SqlError> {
        let old = self.n as f64;
        self.n = self.n.saturating_add(1);
        let n = self.n as f64;
        let finite = self.x.is_finite() && self.y.is_finite() && x.is_finite() && y.is_finite();
        self.x += x;
        self.y += y;
        if old > 0.0 {
            let a = x * n - self.x;
            let b = y * n - self.y;
            let scale = 1.0 / (n * old);
            self.xx += a * a * scale;
            self.yy += b * b * scale;
            self.xy += a * b * scale;
        } else {
            if !x.is_finite() { self.xx = f64::NAN; self.xy = f64::NAN; }
            if !y.is_finite() { self.yy = f64::NAN; self.xy = f64::NAN; }
        }
        if finite && [self.x,self.y,self.xx,self.xy,self.yy].iter().any(|v| v.is_infinite()) {
            return Err(SqlError::new("22003","value out of range: overflow".to_string()));
        }
        Ok(())
    }

    /// So many numbers, their sum, and that of the squares of their distances from the mean.
    pub fn known(n: i64, sum: f64, squares: f64) -> Moments { Moments { n,x: sum,y: sum,xx: squares,yy: squares,xy: squares } }

    /// `add_two` for the same number twice, which gives the same bits.
    #[inline]
    pub fn add_one(&mut self, x: f64) -> Result<(), SqlError> {
        let n = self.n.saturating_add(1) as f64;
        let sum = self.x + x;
        let a = x * n - sum;
        let more = a * a * (1.0 / (n * self.n as f64));
        let (xx,xy,yy) = (self.xx + more,self.xy + more,self.yy + more);
        // What isn't finite, and the first number, go the long way.
        if self.n == 0 || !(sum.is_finite() && xx.is_finite() && xy.is_finite() && yy.is_finite()) { return self.add_two(x,x); }
        self.n = self.n.saturating_add(1);
        self.x = sum;
        self.y += x;
        (self.xx,self.xy,self.yy) = (xx,xy,yy);
        Ok(())
    }

    /// Parallel form of the corrected sum-of-products update.
    pub fn merge(&mut self, rhs: &Moments) -> Result<(),SqlError> {
        if rhs.n == 0 { return Ok(()); }
        if self.n == 0 { *self = rhs.clone(); return Ok(()); }
        let a = self.n as f64;
        let b = rhs.n as f64;
        let dx = self.x/a - rhs.x/b;
        let dy = self.y/a - rhs.y/b;
        let scale = a*b/(a+b);
        self.n = self.n.checked_add(rhs.n).ok_or_else(scalar::bad)?;
        self.xx += rhs.xx + dx*dx*scale;
        self.xy += rhs.xy + dx*dy*scale;
        self.yy += rhs.yy + dy*dy*scale;
        self.x += rhs.x;
        self.y += rhs.y;
        Ok(())
    }

    pub fn finish(&self, op: &str) -> Value {
        if op == "regr_count" { return Value::Int8(self.n); }
        let n = self.n as f64;
        if n == 0.0 || (op.ends_with("_samp") && n < 2.0) { return Value::Null; }
        let (xx,xy,yy) = (self.xx,self.xy,self.yy);
        Value::Float8(match op {
            "var_pop" => xx / n, "var_samp" => xx / (n - 1.0),
            "stddev_pop" => (xx / n).sqrt(), "stddev_samp" => (xx / (n - 1.0)).sqrt(),
            "covar_pop" => xy / n, "covar_samp" => xy / (n - 1.0),
            "regr_avgx" => self.x / n, "regr_avgy" => self.y / n,
            "regr_sxx" => xx, "regr_sxy" => xy, "regr_syy" => yy,
            _ if xx == 0.0 => return Value::Null,
            "regr_slope" => xy / xx,
            "regr_intercept" => (self.y - self.x * xy / xx) / n,
            "regr_r2" if yy == 0.0 => 1.0,
            "regr_r2" => xy * xy / (xx * yy),
            "corr" if yy != 0.0 => xy / (xx * yy).sqrt(),
            _ => return Value::Null,
        })
    }
}

pub type Item = (Row,Value,Value);

/// The numbers from which a percentile is picked at the end. They needn't be
/// sorted for that, only parted at its place.
#[derive(Clone)]
pub enum Values {
    Real(Vec<f64>),
    /// Integers, days or microseconds.
    Whole(Vec<i64>),
}

/// How doubles are sorted: NaN after all others. -0 comes before 0, to which
/// it is equal, so that the outcome doesn't depend on the order of the rows.
fn ascending(a: &f64, b: &f64) -> Ordering {
    match (a.is_nan(),b.is_nan()) {
        (false,false) => a.total_cmp(b),
        (x,y) => x.cmp(&y),
    }
}

/// From so many values on it's faster to count first how many lie in each of
/// [`PARTS`] equal parts between the least and the greatest.
const LARGE: usize = 1 << 15;
const PARTS: usize = 1 << 12;

/// The parts that have the values of the places `from` to `to`, and how many
/// values are in the parts before them. `None` if those are too many of `all`
/// for the counting to have been of use.
fn parts(counts: &[usize], from: usize, to: usize, all: usize) -> Option<(usize,usize,usize)> {
    let mut before = 0usize;
    let mut first = None;
    for (n,count) in counts.iter().enumerate() {
        let after = before.saturating_add(*count);
        if first.is_none() && from < after { first = Some((n,before)); }
        if to < after {
            let (low,less) = first?;
            return (after.saturating_sub(less) <= all / 4).then_some((low,n,less));
        }
        before = after;
    }
    None
}

/// The part of `x`. No greater number has an earlier one, however it's rounded.
#[inline]
fn part_of(x: f64, least: f64, by: f64) -> usize { (((x - least) * by) as usize).min(PARTS - 1) }

/// The same for whole numbers.
#[inline]
fn whole_part(x: i64, least: i64, by: u32) -> usize { ((x.wrapping_sub(least) as u64).checked_shr(by).unwrap_or(0) as usize).min(PARTS - 1) }

/// The values among which those of the places `from` to `to` are, and how many
/// come before them. `None` if they are few, far apart or not all finite.
fn near_reals(all: &[f64], from: usize, to: usize) -> Option<(Vec<f64>,usize)> {
    if all.len() < LARGE { return None; }
    let (mut least,mut most,mut finite) = (f64::INFINITY,f64::NEG_INFINITY,true);
    for x in all {
        finite &= x.is_finite();
        least = if *x < least { *x } else { least };
        most = if *x > most { *x } else { most };
    }
    let by = PARTS as f64 / (most - least);
    if !finite || !by.is_finite() || by <= 0.0 { return None; }
    let mut counts = vec![0usize; PARTS];
    for x in all { if let Some(c) = counts.get_mut(part_of(*x,least,by)) { *c = c.wrapping_add(1); } }
    let (low,high,before) = parts(&counts,from,to,all.len())?;
    let mut out = Vec::new();
    for x in all {
        let part = part_of(*x,least,by);
        if low <= part && part <= high { out.push(*x); }
    }
    Some((out,before))
}

/// The same for whole numbers.
fn near_wholes(all: &[i64], from: usize, to: usize) -> Option<(Vec<i64>,usize)> {
    if all.len() < LARGE { return None; }
    let (mut least,mut most) = (i64::MAX,i64::MIN);
    for x in all {
        least = least.min(*x);
        most = most.max(*x);
    }
    // The highest bits of the distance, as many as there are parts.
    let by = (64 - PARTS.trailing_zeros()).saturating_sub((most.wrapping_sub(least) as u64).leading_zeros());
    let mut counts = vec![0usize; PARTS];
    for x in all { if let Some(c) = counts.get_mut(whole_part(*x,least,by)) { *c = c.wrapping_add(1); } }
    let (low,high,before) = parts(&counts,from,to,all.len())?;
    let mut out = Vec::new();
    for x in all {
        let part = whole_part(*x,least,by);
        if low <= part && part <= high { out.push(*x); }
    }
    Some((out,before))
}

impl Values {
    pub fn of(ty: Type) -> Values { if ty == Type::Float8 { Values::Real(Vec::new()) } else { Values::Whole(Vec::new()) } }

    pub fn add(&mut self, value: &Value) -> Result<(),SqlError> {
        match (self,value) {
            (_,Value::Null) => {}
            (Values::Real(all),Value::Float8(x)) => all.push(*x),
            (Values::Whole(all),v) => all.push(match crate::hashing::whole(v) {
                Some(n) => n,
                None => crate::by_column::whole(v).ok_or_else(scalar::bad)?.2,
            }),
            _ => return Err(scalar::bad()),
        }
        Ok(())
    }

    pub fn join(&mut self, other: &Values) {
        match (self,other) {
            (Values::Real(a),Values::Real(b)) => a.extend_from_slice(b),
            (Values::Whole(a),Values::Whole(b)) => a.extend_from_slice(b),
            _ => {}
        }
    }

    fn len(&self) -> usize { match self { Values::Real(v) => v.len(), Values::Whole(v) => v.len() } }

    /// Those among which the ones of the places `from` to `to` are, and how
    /// many come before them, if that spares looking through all again.
    fn near(&self, from: usize, to: usize) -> Option<(Values,usize)> {
        match self {
            Values::Real(v) => near_reals(v,from,to).map(|(v,n)| (Values::Real(v),n)),
            Values::Whole(v) => near_wholes(v,from,to).map(|(v,n)| (Values::Whole(v),n)),
        }
    }

    /// What would have the place `n` if they were sorted.
    fn at(&mut self, n: usize, ty: Type) -> Option<Value> {
        if n >= self.len() { return None; }
        match self {
            Values::Real(v) => { v.select_nth_unstable_by(n,ascending); v.get(n).copied().map(Value::Float8) }
            Values::Whole(v) => { v.select_nth_unstable(n); columns::value(ty,0,*v.get(n)?) }
        }
    }

    /// The percentile `direct` of values of the type `ty`.
    pub fn percentile(&mut self, op: &str, direct: Value, ty: Type, descending: bool) -> Result<Value,SqlError> {
        let Value::Float8(p) = direct else { return Ok(Value::Null); };
        fraction(p)?;
        let n = self.len();
        if n == 0 { return Ok(Value::Null); }
        let last = n.saturating_sub(1);
        let discrete = (op == "percentile_disc").then(|| discrete(p,n));
        let x = p * last as f64;
        let i = discrete.unwrap_or(x as usize);
        let next = if discrete.is_some() { i } else { i.saturating_add(1).min(last) };
        let place = |i: usize| if descending { last.saturating_sub(i) } else { i };
        let (from,to) = (place(i).min(place(next)),place(i).max(place(next)));
        let (mut some,before) = match self.near(from,to) { Some((v,n)) => (Some(v),n), None => (None,0) };
        let mut get = |i: usize| match &mut some {
            Some(v) => v.at(place(i).saturating_sub(before),ty),
            None => self.at(place(i),ty),
        }.unwrap_or(Value::Null);
        if discrete.is_some() { return Ok(get(i)); }
        let a = get(i);
        if x == i as f64 { return Ok(a); }
        between(a,get(i.saturating_add(1)),x - i as f64)
    }
}

/// The place that `percentile_disc` takes of `n`.
fn discrete(p: f64, n: usize) -> usize { ((p * n as f64).ceil() as usize).saturating_sub(1) }

/// Fails if `p` isn't a percentile.
fn fraction(p: f64) -> Result<(),SqlError> {
    if p >= 0.0 && p <= 1.0 { return Ok(()); }
    Err(SqlError::new("22003",format!("percentile value {} is not between 0 and 1",types::format_float8(p))))
}

/// The number that lies the part `by` of the way from `a` to `b`.
fn between(a: Value, b: Value, by: f64) -> Result<Value,SqlError> {
    match (a,b) {
        (Value::Float8(a),Value::Float8(b)) => Ok(Value::Float8(a + by * (b - a))),
        _ => Err(scalar::bad()),
    }
}

/// Input is already ordered, including any explicit NULL placement.
pub fn ordered(op: &str, items: &[Item], direct: Value, keys: &[SortKey]) -> Result<Value,SqlError> {
    let n = items.len();
    let get = |i| items.get(i).map(|item: &Item| item.1.clone()).unwrap_or(Value::Null);
    if op == "mode" {
        let (mut run,mut best,mut result) = (0usize,0usize,Value::Null);
        let mut last = Value::Null;
        for (_,v,_) in items {
            run = if types::compare(&last,v)? == Some(Ordering::Equal) { run.saturating_add(1) } else { 1 };
            if run > best { result = v.clone(); best = run; }
            last = v.clone();
        }
        return Ok(result);
    }
    if op.starts_with("percentile") {
        let p = match direct { Value::Float8(p) => p, _ => return Ok(Value::Null) };
        fraction(p)?;
        if n == 0 { return Ok(Value::Null); }
        if op == "percentile_disc" { return Ok(get(discrete(p,n))); }
        let x = p * n.saturating_sub(1) as f64;
        let i = x as usize;
        if x == i as f64 { return Ok(get(i)); }
        return between(get(i),get(i.saturating_add(1)),x - i as f64);
    }
    let mut less = 0i64;
    let mut equal = 0i64;
    let mut dense = 0i64;
    let mut last: Option<&Row> = None;
    for (row,_,_) in items {
        match compare_keys(row,std::slice::from_ref(&direct),keys) {
            Ordering::Less => {
                less = less.saturating_add(1);
                if last.map_or(true,|prev| compare_keys(prev,row,keys) != Ordering::Equal) { dense = dense.saturating_add(1); }
                last = Some(row);
            }
            Ordering::Equal => equal = equal.saturating_add(1),
            Ordering::Greater => break,
        }
    }
    Ok(match op {
        "rank" => Value::Int8(less.saturating_add(1)),
        "dense_rank" => Value::Int8(dense.saturating_add(1)),
        "percent_rank" => Value::Float8(if n == 0 { 0.0 } else { less as f64 / n as f64 }),
        _ => Value::Float8((less as f64 + equal as f64 + 1.0) / (n as f64 + 1.0)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_number_like_the_same_twice() {
        for list in [vec![0.1f64,2.5,-7e9,1e-300,3.0],vec![f64::NAN,1.0],vec![1.0,f64::INFINITY,2.0],vec![5.0],vec![1e200,-1e200,1.0]] {
            let (mut one,mut two) = (Moments::default(),Moments::default());
            for x in list {
                assert!(one.add_one(x).is_ok() == two.add_two(x,x).is_ok());
                for (a,b) in [(one.x,two.x),(one.y,two.y),(one.xx,two.xx),(one.xy,two.xy),(one.yy,two.yy)] { assert!(a.to_bits() == b.to_bits() || a.is_nan() && b.is_nan()); }
                assert!(one.n == two.n);
            }
        }
    }
}
