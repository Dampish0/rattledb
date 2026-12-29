//! Decode durations without flattening calendar months or days into seconds.
//! Limit literal length before tokenizing. Each summand is bounded by an
//! i64 whole part times at most one week in microseconds, so i128 suffices.

use super::*;

pub(super) fn interval(m: i128, d: i128, t: i128) -> Res<Temporal> {
    if m < i32::MIN as i128 || m > i32::MAX as i128 || d < i32::MIN as i128 ||
        d > i32::MAX as i128 || t < i64::MIN as i128 || t > i64::MAX as i128 {
        return Err(range(Interval));
    }
    let v = Temporal(I(m as i32,d as i32,t as i64));
    if v.isfinite() { Ok(v) } else { Err(range(Interval)) }
}

/// SQL make_interval. The seconds argument can include a fraction.
pub fn make_interval(years: i32, months: i32, weeks: i32, days: i32,
                     hours: i32, minutes: i32, seconds: f64) -> Res<Temporal> {
    let us = (seconds * SECOND as f64).round_ties_even();
    if !us.is_finite() || us < i64::MIN as f64 || us >= -(i64::MIN as f64) {
        return Err(range(Interval));
    }
    interval(years as i128 * 12 + months as i128, weeks as i128 * 7 + days as i128,
        hours as i128 * HOUR as i128 + minutes as i128 * MINUTE as i128 + us as i128)
}

fn overflow(src: &str) -> SqlError {
    SqlError::new("22015",format!("interval field value out of range: \"{}\"",src))
}

pub(super) fn unit(s: &str) -> &str {
    match s {
        "millennia" | "millenniums" | "mil" | "mils" => "millennium",
        "centuries" | "cent" | "c" => "century",
        "decades" | "dec" | "decs" => "decade",
        "years" | "y" | "yr" | "yrs" => "year",
        "months" | "mon" | "mons" => "month",
        "weeks" | "w" => "week",
        "days" | "d" => "day",
        "hours" | "h" | "hr" | "hrs" => "hour",
        "minutes" | "m" | "min" | "mins" => "minute",
        "seconds" | "s" | "sec" | "secs" => "second",
        "millisecond" | "ms" | "msec" | "msecs" => "milliseconds",
        "microsecond" | "us" | "usec" | "usecs" => "microseconds",
        "j" | "jd" => "julian",
        "qtr" => "quarter",
        _ => s,
    }
}

struct Parts<'a> {
    src: &'a str,
    years: i128,
    months: i128,
    days: i128,
    time: i128,
    seen: u32,
    /// There was a time of day such as `10:20`.
    clock: bool,
    /// The minus of the first field is for all of them.
    negative: bool,
}

fn unsigned(s: &str) -> &str {
    s.strip_prefix('-').or_else(|| s.strip_prefix('+')).unwrap_or(s)
}

impl Parts<'_> {
    fn bad(&self) -> SqlError { syntax(Interval,self.src) }

    fn sign(&self, word: &str) -> i128 { if self.negative || word.starts_with('-') { -1 } else { 1 } }

    /// Whether the time is more microseconds than an interval holds.
    fn long(&self) -> bool { self.time < i64::MIN as i128 || self.time > i64::MAX as i128 }

    fn mark(&mut self, mask: u32) -> Res<()> {
        if self.seen & mask != 0 { return Err(self.bad()); }
        self.seen |= mask;
        Ok(())
    }

    fn add(&mut self, raw: &str, name: &str) -> Res<()> {
        let (a,b) = unsigned(raw).split_once('.').unwrap_or((unsigned(raw),""));
        if (a.is_empty() && b.is_empty()) || !a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit()) {
            return Err(self.bad());
        }
        let sign = self.sign(raw);
        let n = if a.is_empty() { 0 } else {
            let v = a.parse::<u64>().map_err(|_| overflow(self.src))?;
            if v > (1u64 << 63) { return Err(overflow(self.src)); }
            v as i128 * sign
        };
        let f = if b.is_empty() { 0.0 } else {
            format!("0.{}",b).parse::<f64>().map_err(|_| self.bad())? * sign as f64
        };
        let (bit,scale) = match unit(name) {
            "millennium" => (0,12000), "century" => (1,1200), "decade" => (2,120),
            "year" => (3,12), "month" => (4,1), "week" => (5,7), "day" => (6,1),
            "hour" => (7,HOUR), "minute" => (8,MINUTE), "second" => (9,SECOND),
            "milliseconds" => (10,1000), "microseconds" => (11,1),
            _ => return Err(self.bad()),
        };
        // PostgreSQL finds a sum that is too large before a repeated unit.
        // But it reads from the end, so a time of day before the unit is only repeated.
        let again = self.seen & (1 << bit) != 0;
        if again && self.clock && bit > 6 { return Err(self.bad()); }
        self.seen |= 1 << bit;
        let whole = n * scale as i128;
        let frac = f * scale as f64;
        if bit < 4 {
            self.years += n * (scale as i128 / 12);
            self.months += frac.round_ties_even() as i128;
        } else if bit <= 6 {
            let remainder = if bit == 4 {
                self.months += whole;
                frac * 30.0
            } else {
                self.days += whole;
                frac
            };
            self.days += remainder as i128;
            self.time += (remainder.fract() * DAY as f64).round_ties_even() as i128;
        } else {
            // Unit-labelled seconds round only when strictly beyond a half.
            let extra = if bit == 9 && frac.fract().abs() == 0.5 {
                frac as i128
            } else { frac.round_ties_even() as i128 };
            self.time += whole + extra;
        }
        let wide = |v: i128| v < i32::MIN as i128 || v > i32::MAX as i128;
        let alone = if bit < 4 { n * (scale as i128 / 12) } else if bit <= 6 { whole } else { 0 };
        if wide(alone) || wide(self.years) || wide(self.months) || wide(self.days) || self.long() { return Err(overflow(self.src)); }
        if again { return Err(self.bad()); }
        Ok(())
    }

    fn standard(&mut self, s: &str, q: &str) -> Res<()> {
        let mut words = s.split_whitespace().peekable();
        while let Some(word) = words.next() {
            let raw = unsigned(word);
            let sign = self.sign(word);
            if raw.contains(':') {
                self.clock = true;
                let us = parse::clock(raw,None,q == "minute to second").ok_or_else(|| self.bad())?;
                if us < 0 { return Err(overflow(self.src)); }
                self.time += sign * us;
                if self.long() { return Err(overflow(self.src)); }
                self.mark(7 << 7)?;
            } else if let Some((a,b)) = raw.split_once('-') {
                let m = b.parse::<i32>().map_err(|_| self.bad())?;
                if m < 0 || m > 11 { return Err(overflow(self.src)); }
                self.mark(3 << 3)?;
                let y = a.parse::<i64>().map_err(|_| self.bad())?;
                self.months += sign * (y as i128 * 12 + m as i128);
            } else {
                let (v,u) = if let Some(p) = word.find(|c: char| c.is_ascii_alphabetic()) {
                    (word.get(..p).ok_or_else(|| self.bad())?, word.get(p..).ok_or_else(|| self.bad())?)
                } else {
                    let u = match words.peek() {
                        Some(next) if next.contains(':') => "day",
                        // `1 2` HOUR or DAY TO HOUR: the last number counts hours.
                        Some(next) if matches!(q,"hour" | "day to hour") && !next.starts_with(|c: char| c.is_ascii_alphabetic()) => "day",
                        Some(_) => words.next().ok_or_else(|| self.bad())?,
                        None => q.split_whitespace().last().unwrap_or("second"),
                    };
                    (word,u)
                };
                self.add(v,u)?;
            }
        }
        Ok(())
    }

    fn iso(&mut self, mut s: &str, time: bool) -> Res<()> {
        let names = if time { ["hour","minute","second"] } else { ["year","month","day"] };
        if !s.bytes().any(|b| b.is_ascii_alphabetic()) {
            let sep = if time { ':' } else { '-' };
            let width = if time { 6 } else { 8 };
            if s.split('.').next().unwrap_or("").len() == width && !s.contains(sep) {
                for (i,u) in names.iter().enumerate() {
                    let p = if i == 0 { width-4 } else if i == 1 { 2 } else { s.len() };
                    self.add(s.get(..p).ok_or_else(|| self.bad())?,u)?;
                    s = s.get(p..).ok_or_else(|| self.bad())?;
                }
            } else {
                for (i,word) in s.split(sep).enumerate() {
                    self.add(word,names.get(i).ok_or_else(|| self.bad())?)?;
                }
            }
            return Ok(());
        }
        while !s.is_empty() {
            let p = s.find(|c: char| c.is_ascii_alphabetic()).ok_or_else(|| self.bad())?;
            let u = match (s.as_bytes().get(p),time) {
                (Some(b'y'),false) => "year", (Some(b'm'),false) => "month",
                (Some(b'w'),false) => "week", (Some(b'd'),false) => "day",
                (Some(b'h'),true) => "hour", (Some(b'm'),true) => "minute",
                (Some(b's'),true) => "second", _ => return Err(self.bad()),
            };
            self.add(s.get(..p).ok_or_else(|| self.bad())?,u)?;
            s = s.get(p+1..).ok_or_else(|| self.bad())?;
        }
        Ok(())
    }
}

/// `1y2mon` with a space where the next number starts. Only after the units
/// that are also words of a date: `10ms5us` stays wrong, as in PostgreSQL.
fn apart(s: &str) -> String {
    let mut out = String::new();
    let mut word = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() && matches!(word.as_str(),"d" | "h" | "m" | "s" | "y" | "mon" | "dec") { out.push(' '); }
        if c.is_ascii_alphabetic() { word.push(c); } else { word.clear(); }
        out.push(c);
    }
    out
}

/// Parse an interval with a SQL field qualifier such as "day" or "hour to second".
/// An empty qualifier selects the full interval range.
pub fn parse_interval(src: &str, qualifier: &str) -> Res<Temporal> { parse_interval_as(src,qualifier,Intervals::Postgres) }

/// The same under an IntervalStyle. With the SQL standard's a leading minus is
/// for every field, unless a later one has a sign too.
pub fn parse_interval_as(src: &str, qualifier: &str, style: Intervals) -> Res<Temporal> {
    if src.len() > 128 || qualifier.len() > 32 { return Err(syntax(Interval,src)); }
    // Only the ISO 8601 form is read as it stands.
    let lower = src.trim().to_ascii_lowercase();
    let text = if lower.starts_with('p') { lower } else { apart(&parse::spaced(&lower)) };
    let q = qualifier.trim().to_ascii_lowercase();
    let mut p = Parts { src,years:0,months:0,days:0,time:0,seen:0,clock:false,negative:false };
    let s = text.as_str();
    if matches!(s,"infinity" | "+infinity" | "-infinity") { return infinite(Interval,s.starts_with('-')); }
    if let Some(iso) = s.strip_prefix('p').filter(|_| src.trim_start().starts_with(['p','P'])) {
        if let Some((a,b)) = iso.split_once('t') {
            if !a.is_empty() { p.iso(a,false)?; }
            if b.is_empty() { p.seen |= 1; } else { p.iso(b,true)?; }
        } else { p.iso(iso,false)?; }
    } else {
        let body = s.strip_prefix('@').unwrap_or(s).trim();
        let mut words = body.split_whitespace();
        p.negative = style == Intervals::Standard && words.next().map_or(false,|w| w.starts_with('-'))
            && !words.any(|w| w.starts_with(['-','+']));
        if let Some(v) = body.strip_suffix("ago") {
            p.standard(v,&q)?;
            p.years = -p.years;
            p.months = -p.months;
            p.days = -p.days;
            p.time = -p.time;
        } else { p.standard(body,&q)?; }
    }
    if p.seen == 0 { return Err(p.bad()); }
    // As in PostgreSQL, a field that is too large by itself is one mistake and
    // years that are too many months are another.
    let wide = |v: i128| v < i32::MIN as i128 || v > i32::MAX as i128;
    if wide(p.years) || wide(p.months) { return Err(overflow(src)); }
    p.months += p.years * 12;
    if wide(p.months) { return Err(range(Interval)); }
    match q.as_str() {
        "year" | "year to month" | "month" => {
            if q == "year" { p.months = p.months / 12 * 12; }
            p.days = 0;
            p.time = 0;
        }
        "day" => p.time = 0,
        "hour" | "day to hour" => p.time = p.time / HOUR as i128 * HOUR as i128,
        "minute" | "day to minute" | "hour to minute" => p.time = p.time / MINUTE as i128 * MINUTE as i128,
        "" | "second" | "day to second" | "hour to second" | "minute to second" => {}
        _ => return Err(p.bad()),
    }
    interval(p.months,p.days,p.time).map_err(|_| overflow(src))
}
