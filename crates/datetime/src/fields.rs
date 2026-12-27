//! SQL field extraction and truncation. Compute numeric directly from the
//! integer storage. date_part independently exposes the floating point result.

use super::*;
use std::borrow::Cow;

/// What a field is as an SQL numeric.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Field {
    /// So many units of the last of so many places.
    Units(i128,u32),
    /// Infinity, or its negative if true.
    Infinite(bool),
}

struct Part {
    field: Field,
    float: f64,
}

impl Field {
    /// Its decimal text including trailing zeros.
    fn text(self) -> String {
        let (n,scale) = match self {
            Field::Units(n,0) => return n.to_string(),
            Field::Units(n,scale) => (n,scale),
            Field::Infinite(negative) => return if negative { "-Infinity" } else { "Infinity" }.to_string(),
        };
        let base = 10i128.pow(scale);
        let mut text = if n < 0 { "-".to_string() } else { String::new() };
        text.push_str(&(n.abs()/base).to_string());
        text.push('.');
        let digits = (n.abs()%base).to_string();
        for _ in digits.len()..scale as usize { text.push('0'); }
        text.push_str(&digits);
        text
    }
}

/// The name of a field in small letters, which it has already as a rule.
fn lowered(name: &str) -> Cow<'_,str> {
    if name.bytes().any(|b| b.is_ascii_uppercase()) { Cow::Owned(name.to_ascii_lowercase()) } else { Cow::Borrowed(name) }
}

fn int(n: i64) -> Part {
    Part { field: Field::Units(n as i128,0), float: n as f64 }
}

fn decimal(n: i128, scale: u32) -> Part {
    Part { field: Field::Units(n,scale), float: n as f64 / 10i128.pow(scale) as f64 }
}

/// PostgreSQL numeric division estimates the quotient from the first
/// base-10000 digits. DAY starts with 864. Midnight also uses scale 28.
fn julian(n: i64, t: i64) -> Part {
    let scale = if t <= 864 { 28 } else if t < 8650000 { 24 } else { 20 };
    let base = 10i128.pow(scale);
    let frac = (t as i128 * base + DAY as i128/2) / DAY as i128;
    let mut p = decimal((n+JULIAN) as i128 * base + frac,scale);
    p.float = (n+JULIAN) as f64 + t as f64 / DAY as f64;
    p
}

fn sql_year(y: i64) -> i64 {
    if y <= 0 { y-1 } else { y }
}

fn isodow(n: i64) -> i64 { (n+5).rem_euclid(7)+1 }

/// The Thursday in this week determines the ISO year.
fn iso(n: i64) -> (i64,i64) {
    let thursday = n + 4 - isodow(n);
    let y = civil(thursday).0;
    (sql_year(y),1+(thursday-days(y,1,1))/7)
}

fn field_error(k: Kind, name: &str, unsupported: bool) -> SqlError {
    let (code,msg) = if unsupported { ("0A000","not supported") } else { ("22023","not recognized") };
    SqlError::new(code,format!("unit \"{}\" {} for type {}",name,msg,k.name()))
}

fn time_unit(s: &str) -> Option<i64> {
    match s {
        "hour" => Some(HOUR), "minute" => Some(MINUTE), "second" => Some(SECOND),
        "milliseconds" => Some(1000), "microseconds" => Some(1), _ => None,
    }
}

fn supported(k: Kind, f: &str) -> Option<bool> {
    Some(match f {
        "year" | "month" | "day" | "quarter" | "century" | "millennium" | "decade" => k != Time,
        "doy" | "dow" | "isodow" | "isoyear" | "week" | "julian" => k != Time && k != Interval,
        "timezone" | "timezone_hour" | "timezone_minute" => k == Timestamptz,
        "epoch" => true,
        _ if time_unit(f).is_some() => k != Date,
        _ => return None,
    })
}

fn zoned_error(name: &str, unsupported: bool) -> SqlError {
    let mut e = field_error(Time,name,unsupported);
    e.message = e.message.replace("without","with");
    e
}

/// The fields that a time of day and its zone have.
fn clock_part(f: &str, t: i64, zone: Zone) -> Option<Part> {
    let sec = t%MINUTE;
    let east = zone.0 as i64;
    Some(match f {
        "hour" => int(t/HOUR),
        "minute" => int(t/MINUTE%60),
        "second" => decimal(sec as i128,6),
        "milliseconds" => decimal(sec as i128,3),
        "microseconds" => int(sec),
        "timezone" => int(east),
        "timezone_hour" => int(east/3600),
        "timezone_minute" => int(east/60%60),
        _ => return None,
    })
}

impl Temporal {
    /// SQL extract as (decimal text including trailing zeros, scale).
    /// Infinity has scale zero. None denotes SQL NULL.
    pub fn extract(self, field: &str, zone: Zone) -> Res<Option<(String,u32)>> {
        Ok(self.field(field,zone)?.map(|f| (f.text(),match f { Field::Units(_,scale) => scale, Field::Infinite(_) => 0 })))
    }

    /// SQL extract. None denotes SQL NULL.
    pub fn field(self, field: &str, zone: Zone) -> Res<Option<Field>> {
        Ok(self.part(field,zone)?.map(|p| p.field))
    }

    /// SQL date_part, with the same NULL behavior as extract.
    pub fn date_part(self, field: &str, zone: Zone) -> Res<Option<f64>> {
        // A date is a timestamp here, and an infinite one has no zone either.
        if let D(_) = self.0 {
            let lower = lowered(field);
            if !self.isfinite() && matches!(unit(&lower),"timezone" | "timezone_hour" | "timezone_minute") { return Ok(None); }
        }
        Ok(self.part(field,zone)?.map(|p| p.float))
    }

    /// The fields of a time in its own zone, as `extract` and `date_part` have them.
    pub fn zoned_part(self, field: &str, zone: Zone) -> Res<(String,f64)> {
        let T(t) = self.0 else { return Err(err("42883","expected a time")); };
        let lower = lowered(field);
        let f = unit(&lower);
        let part = if f == "epoch" {
            decimal(t as i128 - zone.0 as i128*SECOND as i128,6)
        } else if time_unit(f).is_some() || matches!(f,"timezone" | "timezone_hour" | "timezone_minute") {
            clock_part(f,t,zone).ok_or_else(|| zoned_error(&lower,true))?
        } else {
            return Err(zoned_error(&lower,supported(Date,f).is_some()));
        };
        Ok((part.field.text(),part.float))
    }

    fn epoch(self) -> Part {
        match self.0 {
            D(d) => int(d as i64*86400 + UNIX/SECOND),
            T(t) => decimal(t as i128,6),
            Ts(t) | Tz(t) => {
                let mut p = decimal(t as i128 + UNIX as i128,6);
                if t.checked_add(UNIX).is_none() {
                    // Above int64 Unix microseconds numeric division first
                    // rounds to four places, then pads to six for output.
                    let seconds = (t as f64 + UNIX as f64) / SECOND as f64;
                    p.float = seconds;
                    let units = (t as i128 + UNIX as i128 + 50) / 100;
                    p.field = Field::Units(units*100,6);
                }
                p
            }
            I(m,d,t) => {
                let seconds = (m/12) as i128 * 31557600 + ((m%12) as i128*30+d as i128)*86400;
                let mut p = decimal(seconds*SECOND as i128+t as i128,6);
                p.float = seconds as f64 + t as f64 / SECOND as f64;
                p
            }
        }
    }

    fn part(self, field: &str, zone: Zone) -> Res<Option<Part>> {
        let k = self.kind();
        let lower = lowered(field);
        let f = unit(&lower);
        match supported(k,f) {
            Some(true) => {}
            Some(false) if k == Timestamp && !self.isfinite() => return Ok(None),
            other => return Err(field_error(k,&lower,other.is_some())),
        }
        if !self.isfinite() {
            if matches!(f,"century" | "decade" | "epoch" | "isoyear" | "julian" | "millennium" | "year")
                || (k == Interval && matches!(f,"day" | "hour")) {
                let neg = self.infinity() < 0;
                return Ok(Some(Part { field: Field::Infinite(neg),
                    float: if neg { f64::NEG_INFINITY } else { f64::INFINITY } }));
            }
            return Ok(None);
        }
        if f == "epoch" { return Ok(Some(self.epoch())); }
        let (n,t) = match self.0 { T(v) => (0,v), _ => self.local(zone) };
        let fixed = match self.0 { Tz(us) => zone.at(us), _ => zone };
        if let Some(part) = clock_part(f,t,fixed) { return Ok(Some(part)); }
        let result = match f {
            "julian" if k == Date => int(n+JULIAN),
            "julian" => julian(n,t),
            _ => {
                let (y,m,d) = match self.0 {
                    I(months,d,_) => (months as i64/12,months as i64%12,d as i64),
                    _ => civil(n),
                };
                int(match f {
                    "year" if k == Interval => y,
                    "year" => sql_year(y),
                    "month" => m,
                    "day" => d,
                    "quarter" if k == Interval => m/3+1,
                    "quarter" => (m-1)/3+1,
                    "decade" if k == Interval => y/10,
                    "decade" => y.div_euclid(10),
                    "century" | "millennium" => {
                        let period = if f == "century" { 100 } else { 1000 };
                        if k == Interval { y/period } else if y > 0 { (y-1)/period+1 }
                        else { y/period-1 }
                    }
                    "isoyear" => iso(n).0,
                    "week" => iso(n).1,
                    "dow" => isodow(n)%7,
                    "isodow" => isodow(n),
                    "doy" => n-days(y,1,1)+1,
                    _ => return Err(field_error(k,&lower,false)),
                })
            }
        };
        Ok(Some(result))
    }

    /// SQL date_trunc on timestamps and intervals. Local boundaries use the supplied zone.
    pub fn date_trunc(self, field: &str, zone: Zone) -> Res<Self> {
        let k = self.kind();
        if !matches!(k,Timestamp | Timestamptz | Interval) {
            return Err(err("42883","expected timestamp or interval"));
        }
        if !self.isfinite() { return Ok(self); }
        let lower = lowered(field);
        let f = unit(&lower);
        let (n,t) = self.local(zone);
        let clock = time_unit(f).map(|u| t/u*u);
        let months = match f {
            "millennium" => 12000, "century" => 1200, "decade" => 120,
            "year" => 12, "quarter" => 3, "month" => 1,
            "week" | "day" => 0,
            _ if clock.is_some() => 0,
            _ => return Err(field_error(k,&lower,matches!(f,"timezone" | "timezone_hour" | "timezone_minute"))),
        };
        if let I(m,d,_) = self.0 {
            if f == "week" {
                return Err(field_error(k,&lower,true).with_detail("Months usually have fractional weeks.".to_string()));
            }
            if months > 0 { return interval((m/months*months) as i128,0,0); }
            return interval(m as i128,d as i128,clock.unwrap_or(0) as i128);
        }
        let (y,m,_) = civil(n);
        let start = match f {
            "millennium" => days((y-1).div_euclid(1000)*1000+1,1,1),
            "century" => days((y-1).div_euclid(100)*100+1,1,1),
            "decade" => days(y.div_euclid(10)*10,1,1),
            "year" => days(y,1,1),
            "quarter" => days(y,(m-1)/3*3+1,1),
            "month" => days(y,m,1),
            "week" => n+1-isodow(n),
            _ => n,
        };
        local_stamp(k,start,clock.unwrap_or(0),zone)
    }
}
