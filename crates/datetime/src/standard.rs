//! The datetime items of SQL/JSON paths: reading them with a template as
//! strictly as the SQL standard asks for, converting and comparing them, and
//! writing them in ISO 8601.

use super::*;
use super::template::{nodes, Node};
use super::template_input::{read, Read};

/// A date, time or timestamp with the zone it is written in. A time with a
/// zone is a time with time zone; a timestamp with time zone always has one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Zoned { pub value: Temporal, pub zone: Option<Zone> }

/// What a text without a template can look like, in the order it is tried.
const ISO: [&str;13] = ["yyyy-mm-dd","HH24:MI:SS.USTZ","HH24:MI:SSTZ","HH24:MI:SS.US","HH24:MI:SS",
    "yyyy-mm-dd HH24:MI:SS.USTZ","yyyy-mm-dd HH24:MI:SSTZ","yyyy-mm-dd\"T\"HH24:MI:SS.USTZ","yyyy-mm-dd\"T\"HH24:MI:SSTZ",
    "yyyy-mm-dd HH24:MI:SS.US","yyyy-mm-dd HH24:MI:SS","yyyy-mm-dd\"T\"HH24:MI:SS.US","yyyy-mm-dd\"T\"HH24:MI:SS"];

/// Which of date, time and zone a template has fields for.
fn holds(parts: &[Node<'_>]) -> (bool,bool,bool) {
    let (mut dated,mut timed,mut zoned) = (false,false,false);
    for part in parts {
        let Node::Field(f) = part else { continue; };
        match f.key {
            "FX" => {}
            "TZ" | "TZH" | "TZM" | "OF" => zoned = true,
            "A.M." | "P.M." | "AM" | "PM" | "HH" | "HH12" | "HH24" | "MI" | "SS" | "MS" | "US" | "FF1" | "FF2" | "FF3" | "FF4"
                | "FF5" | "FF6" | "SSSS" | "SSSSS" => timed = true,
            _ => dated = true,
        }
    }
    (dated,timed,zoned)
}

/// The error for a value that only a session's zone can convert.
fn needs_zone(from: &str, to: &str) -> SqlError {
    SqlError::new("0A000",format!("cannot convert value from {} to {} without time zone usage",from,to))
        .with_hint("Use *_tz() function for time zone support.".to_string())
}

impl Zoned {
    /// A value that has no zone.
    pub fn plain(value: Temporal) -> Zoned { Zoned { value,zone: None } }

    /// Reads `text` with a template. Every part of the template has to be
    /// there, separators have to be the same, and nothing may follow.
    pub fn read(text: &str, fmt: &str) -> Res<Zoned> {
        let parts = nodes(fmt,true)?;
        let (dated,timed,zoned) = holds(&parts);
        let Read { day,time,fields: f } = read(text,parts,true)?;
        let local = day.saturating_mul(DAY).saturating_add(time);
        let zone = if !zoned || !timed { None } else {
            let seconds = if f.zone_sign != 0 { f.zone_sign*(f.zone_hour*3600 + f.zone_minute*60) }
                else if let Some(z) = f.zone { z.local_offset(i128::from(local))/SECOND }
                else {
                    let ty = if dated { "timestamptz" } else { "timetz" };
                    return Err(SqlError::new("22007",format!("missing time zone in input string for type {}",ty)));
                };
            Some(Zone::east(i32::try_from(seconds).unwrap_or(0))?)
        };
        let value = match (dated,timed) {
            (true,true) => match zone {
                Some(z) => local_stamp(Timestamptz,day,time,z)?,
                None => local_stamp(Timestamp,day,time,Zone::UTC)?,
            },
            (true,false) if zoned => return Err(err("22007","datetime format is zoned but not timed")),
            (true,false) => date(day).map_err(|_| SqlError::new("22008",format!("date out of range: \"{}\"",text)))?,
            (false,true) => Temporal(T(time)),
            (false,false) => return Err(err("22007","datetime format is not dated and not timed")),
        };
        let value = if timed && f.precision != 0 { temporal_modify(&value,f.precision)? } else { value };
        Ok(Zoned { value,zone })
    }

    /// Whether a template has a field for the zone.
    pub fn template_zoned(fmt: &str) -> bool {
        nodes(fmt,true).map_or(false,|parts| holds(&parts).2)
    }

    /// Reads one of the ISO 8601 forms; `None` for anything else.
    pub fn read_iso(text: &str) -> Option<Zoned> {
        ISO.iter().find_map(|fmt| Zoned::read(text,fmt).ok())
    }

    /// The type's name in SQL.
    pub fn type_name(self) -> &'static str {
        if self.value.kind() == Time && self.zone.is_some() { "time with time zone" } else { self.value.kind().name() }
    }

    /// The type's short name, for messages.
    fn short(self) -> &'static str {
        match self.value.kind() {
            Date => "date",
            Time if self.zone.is_some() => "timetz",
            Time => "time",
            Timestamp => "timestamp",
            Timestamptz => "timestamptz",
            Interval => "interval",
        }
    }

    /// ISO 8601, in the value's own zone.
    pub fn iso(self) -> String {
        let zone = self.zone.unwrap_or(Zone::UTC);
        if self.value.kind() == Time {
            let mut out = self.value.format(Zone::UTC);
            if self.zone.is_some() {
                let offset = zone.text();
                out.push_str(&offset);
                if !offset.contains(':') { out.push_str(":00"); }
            }
            return out;
        }
        self.value.xsd(zone)
    }

    /// The value as another type, `zoned` for a time with time zone. `None`
    /// if the types have nothing in common. Only with a `session` can a zone
    /// be added or taken away.
    pub fn convert(self, kind: Kind, zoned: bool, session: Option<Session>) -> Res<Option<Zoned>> {
        let to = match kind {
            Date => "date",
            Time if zoned => "timetz",
            Time => "time",
            Timestamp => "timestamp",
            Timestamptz => "timestamptz",
            Interval => return Ok(None),
        };
        let from = self.value.kind();
        if self.short() == to { return Ok(Some(self)); }
        match (from,kind) {
            (Time,Date | Timestamp | Timestamptz) | (Date,Time) | (Interval,_) => return Ok(None),
            (Timestamp,Time) if zoned => return Ok(None),
            (Date,Timestamp) | (Timestamp,Date) | (Timestamp,Time) =>
                return Ok(self.value.cast(kind,Zone::UTC)?.map(Zoned::plain)),
            _ => {}
        }
        let session = session.ok_or_else(|| needs_zone(self.short(),to))?;
        Ok(match (from,kind) {
            (Time,_) => Some(Zoned { value: self.value,zone: if zoned { Some(self.value.timetz_zone(session)) } else { None } }),
            (_,Timestamptz) => self.value.cast(kind,session.zone)?.map(|value| Zoned { value,zone: Some(value.timetz_zone(session)) }),
            (_,Time) if zoned => self.value.cast(kind,session.zone)?
                .map(|value| Zoned { value,zone: Some(self.value.timetz_zone(session)) }),
            _ => self.value.cast(kind,session.zone)?.map(Zoned::plain),
        })
    }

    /// Rounded to `digits` decimals of a second.
    pub fn rounded(self, digits: i32) -> Res<Zoned> {
        Ok(Zoned { value: temporal_modify(&self.value,digits.clamp(0,6))?,zone: self.zone })
    }

    /// The order of two values, which can be of different types: `None` for
    /// a time and a date.
    pub fn compare(self, other: Zoned, session: Option<Session>) -> Res<Option<Ordering>> {
        let (a,b) = (self.value,other.value);
        if (a.kind() == Time) != (b.kind() == Time) || a.kind() == Interval || b.kind() == Interval { return Ok(None); }
        if a.kind() == Time {
            if self.zone.is_none() && other.zone.is_none() { return Ok(Some(a.span().cmp(&b.span()))); }
            let zone = |x: Zoned| -> Res<i32> {
                if let Some(z) = x.zone { return Ok(z.seconds()); }
                Ok(x.value.timetz_zone(session.ok_or_else(|| needs_zone("time","timetz"))?).seconds())
            };
            let (east,west) = (zone(self)?,zone(other)?);
            let utc = |t: Temporal, z: i32| t.span() - i128::from(z)*i128::from(SECOND);
            // Of two equal instants the one further west is the greater.
            return Ok(Some(utc(a,east).cmp(&utc(b,west)).then(west.cmp(&east))));
        }
        if !a.isfinite() || !b.isfinite() { return Ok(Some(a.infinity().cmp(&b.infinity()))); }
        let instants = a.kind() == Timestamptz || b.kind() == Timestamptz;
        let at = |x: Zoned| -> Res<i128> {
            let local = if x.value.kind() == Date { x.value.span()*i128::from(DAY) } else { x.value.span() };
            if !instants || x.value.kind() == Timestamptz { return Ok(local); }
            let session = session.ok_or_else(|| needs_zone(x.short(),"timestamptz"))?;
            Ok(local - i128::from(session.zone.local_offset(local)))
        };
        Ok(Some(at(self)?.cmp(&at(other)?)))
    }
}
