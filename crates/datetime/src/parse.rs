//! Decode the civil date, clock and zone separately. SQL date and timestamp
//! without time zone check an explicit displacement but do not apply it.

use super::*;

pub(super) fn syntax(k: Kind, src: &str) -> SqlError {
    let name = match k { Time => "time", Timestamp => "timestamp", _ => k.name() };
    SqlError::new("22007", format!("invalid input syntax for type {}: \"{}\"", name, src))
}

fn field(src: &str) -> SqlError {
    SqlError::new("22008", format!("date/time field value out of range: \"{}\"", src))
}

/// The text in lower case with a space for each character that PostgreSQL only
/// takes as the end of a field: quotes, brackets, commas and other punctuation.
/// A colon and a slash count inside a field, `_` only in the name of a zone.
pub(super) fn spaced(src: &str) -> String {
    let mut out = String::new();
    let mut first = ' ';
    let mut mark = ' ';
    for c in src.trim().to_ascii_lowercase().chars() {
        let kept = match c {
            '+' | '-' | '.' => true,
            ':' => first.is_ascii_alphabetic() || first != ' ' && matches!(mark,' ' | ':' | '+'),
            '/' => first.is_ascii_alphabetic() || first.is_ascii_digit() && matches!(mark,' ' | '/'),
            '_' => first.is_ascii_alphabetic() && mark != ' ',
            _ => !c.is_ascii_punctuation() && !c.is_ascii_whitespace(),
        };
        if !kept {
            out.push(' ');
            first = ' ';
            mark = ' ';
            continue;
        }
        // The T between a date and a time starts a field, and so does a sign
        // after a time.
        if first == ' ' || c == 't' && first.is_ascii_digit() || c == '+' && first.is_ascii_digit() || c == '-' && mark == ':' {
            first = c;
            mark = ' ';
        } else if !c.is_ascii_alphanumeric() && mark == ' ' { mark = c; }
        out.push(c);
    }
    out.trim().to_string()
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
}

fn displacement(s: &str, posix: bool) -> Option<i32> {
    let raw = s.strip_prefix('+').or_else(|| s.strip_prefix('-')).unwrap_or(s);
    let (a,b,c) = if let Some((a,rest)) = raw.split_once(':') {
        let (b,c) = rest.split_once(':').unwrap_or((rest,"0"));
        (a,b,c)
    } else if !posix && (raw.len() == 3 || raw.len() == 4) {
        let p = raw.len() - 2;
        (raw.get(..p)?, raw.get(p..)?, "0")
    } else { (raw,"0","0") };
    if !digits(a) || !digits(b) || !digits(c) { return None; }
    let h = a.parse::<i32>().ok()?;
    let m = b.parse::<i32>().ok()?;
    let sec = c.parse::<i32>().ok()?;
    let max = if posix { 167 } else { 15 };
    if h > max || m > 59 || sec > 59 { return None; }
    Some((h*3600 + m*60 + sec) * if s.starts_with('-') { -1 } else { 1 })
}

/// UTC, GMT or a displacement such as `UTC+3` or `-05:30`, with the POSIX
/// west-positive sign. Named zones are looked up after this.
pub(super) fn fixed(name: &str) -> Option<Zone> {
    let lower = name.trim().to_ascii_lowercase();
    let s = lower.as_str();
    if matches!(s, "utc" | "z") { return Some(Zone::UTC); }
    if s == "gmt" { return Some(Zone::of(0,"GMT",None)); }
    let (raw,label) = if let Some(r) = s.strip_prefix("utc") { (r,"UTC") }
        else if let Some(r) = s.strip_prefix("gmt") { (r,"GMT") }
        else { (s,"") };
    displacement(raw,true).map(|v| Zone::of(-v,label,None))
}

/// A TimeZone setting that is a plain number of hours, like strtod would read it.
pub(super) fn hours(s: &str) -> Option<f64> {
    let body = s.strip_prefix('+').or_else(|| s.strip_prefix('-')).unwrap_or(s);
    if body.is_empty() || !body.bytes().all(|c| c.is_ascii_digit() || c == b'.')
        || !body.bytes().any(|c| c.is_ascii_digit()) { return None; }
    s.strip_prefix('+').unwrap_or(s).parse::<f64>().ok().filter(|v| v.is_finite())
}

impl Zone {

    /// Zone argument of make_timestamptz. Offsets are east-positive and need their sign.
    pub fn parse_iso(name: &str) -> Res<Self> {
        let s = name;
        if s.starts_with(|c: char| c.is_ascii_digit()) {
            return Err(SqlError::new("22023",format!("invalid input syntax for type numeric time zone: \"{}\"",name))
                .with_hint(String::from("Numeric time zones must have \"-\" or \"+\" as first character.")));
        }
        if s.starts_with('+') || s.starts_with('-') {
            return displacement(s,false).map(|v| Zone::of(v,"",None)).ok_or_else(||
                SqlError::new("22023",format!("numeric time zone \"{}\" out of range",name)));
        }
        Zone::parse(name)
    }
}

pub(super) fn literal_zone(s: &str, src: &str, bad: impl FnOnce() -> SqlError) -> Res<Zone> {
    if s.starts_with('+') || s.starts_with('-') {
        // A sign that no number follows is a mistake in the text, not in its value.
        let hours = s.get(1..).unwrap_or("");
        if hours.is_empty() || !hours.bytes().all(|c| c.is_ascii_digit() || c == b':') { return Err(bad()); }
        return displacement(s,false).map(|v| Zone::of(v,"",None)).ok_or_else(|| SqlError::new("22009",
            format!("time zone displacement out of range: \"{}\"", src)));
    }
    Zone::literal(s)
}

fn month(s: &str) -> Option<i64> {
    Some(match s {
        "jan" | "january" => 1, "feb" | "february" => 2, "mar" | "march" => 3,
        "apr" | "april" => 4, "may" => 5, "jun" | "june" => 6, "jul" | "july" => 7,
        "aug" | "august" => 8, "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10, "nov" | "november" => 11, "dec" | "december" => 12,
        _ => return None,
    })
}

/// The words that PostgreSQL's table for dates has, but for `j`, whose number
/// is read with it.
fn meant(s: &str) -> bool {
    month(s).is_some() || matches!(s, "ad" | "allballs" | "am" | "at" | "bc" | "d" | "dow" | "doy" | "dst" | "epoch"
        | "fri" | "friday" | "h" | "infinity" | "isodow" | "isoyear" | "m" | "mm" | "mon" | "monday" | "now" | "on" | "pm"
        | "s" | "sat" | "saturday" | "sun" | "sunday" | "t" | "thu" | "thur" | "thurs" | "thursday" | "today" | "tomorrow"
        | "tue" | "tues" | "tuesday" | "wed" | "wednesday" | "weds" | "y" | "yesterday")
}

fn number(s: &str, k: Kind, src: &str) -> Res<i64> {
    if !digits(s) { return Err(syntax(k,src)); }
    s.parse::<i32>().map(|n| n as i64).map_err(|_| field(src))
}

fn year(s: &str, bc: bool, k: Kind, src: &str) -> Res<i64> {
    let y = number(s,k,src)?;
    if !bc && s.len() <= 2 { return Ok(y + if y < 70 { 2000 } else { 1900 }); }
    if y == 0 { return Err(field(src)); }
    Ok(if bc { 1-y } else { y })
}

fn calendar_day(parts: &[&str], bc: bool, order: Order, k: Kind, src: &str) -> Res<i64> {
    let bad = || syntax(k,src);
    let first = *parts.first().ok_or_else(bad)?;
    let (a,b,c) = match parts.len() {
        1 if digits(first) && (first.len() == 6 || first.len() == 8) => {
            let p = first.len()-4;
            (first.get(..p).ok_or_else(bad)?, first.get(p..p+2).ok_or_else(bad)?,
                first.get(p+2..).ok_or_else(bad)?)
        }
        2 if first.len() >= 3 => {
            let part = *parts.get(1).ok_or_else(bad)?;
            let n = number(part,k,src)?;
            if part.len() != 3 || n < 1 || n > 366 { return Err(bad()); }
            return Ok(days(year(first,bc,k,src)?,1,1) + n - 1);
        }
        3 => (first,*parts.get(1).ok_or_else(bad)?,*parts.get(2).ok_or_else(bad)?),
        _ => return Err(bad()),
    };
    // Three digits can only be a year. DateStyle decides the rest, except
    // that a month's name always leaves the day before the year.
    let named = [(a,b,c),(b,a,c),(c,a,b)].into_iter().find_map(|(name,p,q)| month(name).map(|m| (m,p,q)));
    let (ys,m,ds) = if let Some((m,p,q)) = named {
        if p.len() >= 3 || (order == Order::Ymd && q.len() < 3) { (p,m,q) } else { (q,m,p) }
    } else if a.len() >= 3 || parts.len() == 1 || order == Order::Ymd {
        (a,number(b,k,src)?,c)
    } else if order == Order::Dmy {
        (c,number(b,k,src)?,a)
    } else {
        (c,number(a,k,src)?,b)
    };
    let y = year(ys,bc,k,src)?;
    let d = number(ds,k,src)?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(field(src).with_hint("Perhaps you need a different \"datestyle\" setting.".to_string()));
    }
    if !valid(y,m,d) { return Err(field(src)); }
    Ok(days(y,m,d))
}

/// Keep fractional seconds separate from the whole seconds until rounding.
/// A float conversion of the entire clock loses precision near a half microsecond.
fn fraction(s: &str, unit: i64) -> Option<i64> {
    if s.is_empty() { return Some(0); }
    if !digits(s) { return None; }
    let f = format!("0.{}",s).parse::<f64>().ok()?;
    Some((f * unit as f64).round_ties_even() as i64)
}

/// Returns None for syntax, or a negative value for a field overflow.
/// Interval hours can be larger than i32 even though the result fits i64.
pub(super) fn clock(s: &str, pm: Option<bool>, minute_second: bool) -> Option<i128> {
    let (body,frac) = s.split_once('.').unwrap_or((s,""));
    let (a,b,c) = if let Some((x,y)) = body.split_once(':') {
        match y.split_once(':') {
            Some((v,w)) => (x,v,w),
            None if minute_second || !frac.is_empty() => ("0",x,y),
            None => (x,y,"0"),
        }
    } else if body.len() == 4 || body.len() == 6 {
        (body.get(..2)?,body.get(2..4)?,if body.len() == 6 { body.get(4..)? } else { "0" })
    } else { return None; };
    if !digits(a) || !digits(b) || !digits(c) { return None; }
    let mut h = a.parse::<i64>().unwrap_or(i64::MAX);
    let m = b.parse::<i64>().unwrap_or(i64::MAX);
    let sec = c.parse::<i64>().unwrap_or(i64::MAX);
    if m > 59 || sec > 60 { return Some(-1); }
    if let Some(after) = pm {
        if h > 12 { return Some(-1); }
        h = h%12 + if after { 12 } else { 0 };
    }
    Some(h as i128 * HOUR as i128 + (m*MINUTE + sec*SECOND + fraction(frac,SECOND)?) as i128)
}

/// `1020-05`: a time of day without colons and its offset from UTC. Only its
/// place in the text tells it from a date such as `2026-059`.
fn bare_clock(token: &str) -> bool {
    let Some((front,offset)) = token.split_once('-') else { return false; };
    let (whole,part) = front.split_once('.').unwrap_or((front,"0"));
    digits(whole) && matches!(whole.len(),4 | 6) && digits(part) && digits(offset)
}

/// `1314` or `131415.5`, with or without an offset from UTC.
fn packed_clock(token: &str) -> bool {
    let front = token.split(['+','-']).next().unwrap_or("");
    let (whole,part) = front.split_once('.').unwrap_or((front,"0"));
    digits(whole) && matches!(whole.len(),4 | 6) && digits(part)
}

fn civil_input(k: Kind, src: &str, lower: &str, session: Session) -> Res<Temporal> {
    civil(k,src,lower,session).map(|(t,_,_)| t)
}

/// Decode a civil literal; for time input also report the zone and whether a
/// date was given (its day number), which timetz needs.
fn civil(k: Kind, src: &str, lower: &str, session: Session) -> Res<(Temporal, Option<Zone>, Option<i64>)> {
    let bad = || syntax(k,src);
    let mut fields = Vec::new();
    let mut pm = None;
    let mut bc = None;
    let mut zone = None;
    let mut time = None;
    let mut julian = None;
    // Whether the Julian day gives a part of the day too.
    let mut part = false;
    let mut relative = None;
    // A T between digits separates ISO date and time, unlike the T in October.
    // A word that dates have a meaning for also ends where a digit follows it,
    // as in `t10:20` and `jan5`; any other goes on, as a zone's name.
    let mut normalized = String::new();
    let mut digit = false;
    let mut word = String::new();
    // Only a number or a time of day so far: a letter ends them.
    let mut start = true;
    let mut colon = false;
    // A field such as `feb-28-2026`, which nothing but a space ends.
    let mut lettered = false;
    let mut marked = false;
    for (i,c) in lower.char_indices() {
        let number = c.is_ascii_digit();
        let space = c.is_ascii_whitespace();
        // `j 2451187` is one field.
        if space && word == "j" && lower.get(i.saturating_add(1)..).map_or(false,|s| s.starts_with(|c: char| c.is_ascii_digit())) {
            continue;
        }
        if start && !number { lettered = c.is_ascii_alphabetic(); marked = false; }
        if space { lettered = false; marked = false; }
        marked |= lettered && matches!(c,'-' | '/' | '.');
        if (number || c == '+') && meant(&word) {
            normalized.push(' ');
            word.clear();
            start = true;
        }
        if digit && c == 't' && !marked {
            normalized.push_str(" t ");
            word.clear();
            start = true;
            colon = false;
            digit = false;
            continue;
        }
        let letter = c.is_ascii_alphabetic();
        if letter && digit && start { normalized.push(' '); }
        normalized.push(c);
        if letter && (start || !word.is_empty()) { word.push(c); } else { word.clear(); }
        if space { colon = false; }
        else if start && digit && c == ':' { colon = true; }
        start = space || start && (number || colon && (c == ':' || c == '.'));
        digit = number || colon && c == '.';
    }
    let mut iso = false;
    // Whether the time of day was written as `1020-05`.
    let mut offset = false;
    let mut tokens = normalized.split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty()).peekable();
    while let Some(token) = tokens.next() {
        match token {
            "mon" | "monday" | "tue" | "tues" | "tuesday" | "wed" | "wednesday" |
            "thu" | "thur" | "thurs" | "thursday" | "fri" | "friday" | "sat" |
            "saturday" | "sun" | "sunday" | "at" | "on" => continue,
            "bc" | "ad" if bc.is_none() => { bc = Some(token=="bc"); continue; }
            "am" | "pm" if pm.is_none() => { pm = Some(token=="pm"); continue; }
            "allballs" if time.is_none() => { time = Some("00:00"); continue; }
            "today" | "yesterday" | "tomorrow" if k != Time && relative.is_none() => {
                let day = Temporal(Tz(session.now)).local(session.zone).0;
                relative = Some(day + match token { "yesterday" => -1, "tomorrow" => 1, _ => 0 });
                continue;
            }
            // Summer time of the zone before it.
            "dst" if zone.is_some() => {
                let summer = zone.and_then(|z: Zone| z.fixed_offset()).and_then(|o| o.checked_add(3600));
                zone = Some(Zone::east(summer.ok_or_else(bad)?)?);
                continue;
            }
            // A time of day takes its T only alone or after a Julian day.
            "t" if k == Time && !fields.is_empty() => return Err(bad()),
            "t" if !iso && (k == Time || !fields.is_empty() || julian.is_some()) => { iso = true; continue; }
            _ => {}
        }
        if token.starts_with('+') || token.starts_with('-') || token.starts_with("utc")
            || token.starts_with("gmt") || token == "z" {
            if zone.is_some() { return Err(bad()); }
            zone = Some(literal_zone(token,src,bad)?);
            continue;
        }
        // Any other word that is not a month may be an abbreviation or a zone name.
        if token.starts_with(|c: char| c.is_ascii_alphabetic()) && month(token).is_none()
            && !(token.starts_with('j') && token.get(1..2).map_or(false, |c| digits(c))) {
            // One with more than letters is a date, `jan-5-2026`, until there is one.
            let plain = token.bytes().all(|c| c.is_ascii_alphabetic());
            let dated = fields.len() == 3 || relative.is_some() || julian.is_some()
                || k == Time && (time.is_some() || !tokens.peek().map_or(false,|next| next.contains(':') || next.contains('-')));
            if plain || dated {
                match Zone::literal(token) {
                    Ok(_) if zone.is_some() => return Err(bad()),
                    Ok(z) => { zone = Some(z); continue; }
                    Err(e) if !plain => return Err(e),
                    Err(_) => {}
                }
            }
        }
        if let Some(raw) = token.strip_prefix('j') {
            if raw.starts_with(|c: char| c.is_ascii_digit()) {
                let (a,b) = raw.split_once('.').unwrap_or((raw,""));
                if julian.is_some() { return Err(bad()); }
                julian = Some((number(a,k,src)? - JULIAN, fraction(b,DAY).ok_or_else(bad)?));
                part = !b.is_empty();
                continue;
            }
        }
        let mut word = token;
        if let Some(s) = word.strip_suffix('z') {
            if zone.is_some() { return Err(bad()); }
            zone = Some(Zone::UTC);
            word = s;
        }
        if word.ends_with("am") || word.ends_with("pm") {
            if pm.is_some() { return Err(bad()); }
            pm = Some(word.ends_with("pm"));
            word = word.get(..word.len()-2).ok_or_else(bad)?;
        }
        // In a date immediately followed by +hh:mm the colon belongs to the zone.
        let body = word.split_once('+').map(|x| x.0).unwrap_or(word);
        let last = tokens.peek().map_or(true,|next| matches!(*next,"am" | "pm"));
        // After a date in one piece, `20260228`, the time of day may be so too.
        let packed = k != Time && matches!(fields.as_slice(),[one] if digits(*one) && matches!(one.len(),6 | 8));
        if packed && digits(word) && !packed_clock(word) { return Err(bad()); }
        let bare = time.is_none() && (packed && packed_clock(word) || bare_clock(word))
            && (packed || fields.len() == 3 || julian.is_some() || k == Time && fields.is_empty() && last);
        // `2026.02.28` is a date, `2026.059` only where a date has to come.
        let dotted = body.bytes().filter(|c| *c == b'.').count() == 2;
        if k == Time && word.split_once('-').map_or(false,|(a,b)| digits(a) && b.contains(':')) { return Err(bad()); }
        let is_clock = bare || body.contains(':') || iso || (k == Time && !dotted && !body.contains('-') && !body.contains('/'))
            || ((fields.len() >= 3 || julian.is_some()) && digits(word));
        if let Some(p) = word.find(|c| c == '+' || (is_clock && c == '-')) {
            if zone.is_some() { return Err(bad()); }
            zone = Some(literal_zone(word.get(p..).ok_or_else(bad)?,src,bad)?);
            word = word.get(..p).ok_or_else(bad)?;
        }
        if is_clock {
            if time.is_some() { return Err(bad()); }
            time = Some(word);
            offset = bare;
        } else {
            // After a time of day only the parts of a date by themselves can follow.
            if time.is_some() && word.contains(['-','/','.']) { return Err(bad()); }
            for part in word.split(|c| c == '-' || c == '/' || c == '.') {
                if part.is_empty() || fields.len() == 3 { return Err(bad()); }
                fields.push(part);
            }
        }
    }
    // Without a time of day it makes no difference whether the date exists.
    if k == Time && time.is_none() && !part { return Err(bad()); }
    let dated = relative.is_some() || julian.is_some() || !fields.is_empty();
    let (day,mut t) = if let Some(day) = relative {
        if !fields.is_empty() || julian.is_some() { return Err(bad()); }
        (day,0)
    } else if let Some(pair) = julian {
        // A part of a day and a time of day say the same thing twice.
        if !fields.is_empty() || time.is_some() && part { return Err(bad()); }
        pair
    } else if k == Time && fields.is_empty() { (0,0) }
    else { (calendar_day(&fields,bc.unwrap_or(false),session.zone.style().order,k,src)?,0) };
    if let Some(word) = time {
        // After a date the time of day needs its colons.
        if k == Time && !fields.is_empty() && !word.contains(':') && !offset { return Err(bad()); }
        let v = clock(word,pm,false).ok_or_else(bad)?;
        if v < 0 || v > DAY as i128 { return Err(field(src)); }
        t = v as i64;
    } else if k == Time && !part || iso || pm.is_some() { return Err(bad()); }
    let result = match k {
        Date => date(day),
        Time => Ok(Temporal(T(t))),
        _ => local_stamp(k,day,t,zone.unwrap_or(session.zone)),
    };
    result.map(|v| (v, zone, if dated { Some(day) } else { None }))
        .map_err(|e| SqlError::new(e.code, format!("{}: \"{}\"",e.message,src)))
}

/// The form that PostgreSQL prints, `2026-01-31` with or without
/// ` 10:20:30.5`, read without splitting it into words. None for any other
/// text and for one that is an error.
fn iso_form(k: Kind, src: &str, session: Session) -> Option<Temporal> {
    if k == Time || k == Interval { return None; }
    let (day,rest) = (src.get(..10)?,src.get(10..)?);
    let shaped = |s: &str, mark: u8| s.bytes().enumerate().all(|(i,c)|
        if mark == b'-' && (i == 4 || i == 7) || mark == b':' && (i == 2 || i == 5) { c == mark } else { c.is_ascii_digit() });
    if !shaped(day,b'-') { return None; }
    let parts = [day.get(..4)?,day.get(5..7)?,day.get(8..)?];
    let t = if rest.is_empty() { 0 } else {
        let time = rest.strip_prefix(' ')?;
        let (whole,part) = (time.get(..8)?,time.get(8..)?);
        if !shaped(whole,b':') { return None; }
        if !part.is_empty() && !digits(part.strip_prefix('.')?) { return None; }
        let t = clock(time,None,false)?;
        if t < 0 || t > DAY as i128 { return None; }
        t as i64
    };
    let day = calendar_day(&parts,false,session.zone.style().order,k,src).ok()?;
    if k == Date { date(day).ok() } else { local_stamp(k,day,t,session.zone).ok() }
}

impl Session {
    /// Parse in the order of DateStyle, using a transaction-stable clock for relative words.
    pub fn parse(self, k: Kind, src: &str) -> Res<Temporal> {
        if src.len() > 128 { return Err(syntax(k,src)); }
        if let Some(found) = iso_form(k,src,self) { return Ok(found); }
        let lower = spaced(src);
        let s = lower.as_str();
        match s {
            "infinity" | "+infinity" | "-infinity" if k != Time => infinite(k,s.starts_with('-')),
            _ if k == Interval => {
                let v = parse_interval(src,"")?;
                // The SQL standard's leading minus is for every field, unless
                // a later one has a sign too.
                let mut fields = s.split_whitespace();
                if self.zone.style().intervals != Intervals::Standard || !fields.next().map_or(false,|f| f.starts_with('-')) ||
                    fields.any(|f| f.starts_with(['-','+'])) { return Ok(v); }
                match v {
                    Temporal(I(m,d,t)) => interval(-(m.abs() as i128),-(d.abs() as i128),-(t.abs() as i128)),
                    _ => Ok(v),
                }
            }
            "allballs" if k == Time => Ok(Temporal(T(0))),
            "epoch" if k != Time => match k {
                Date => date(-UNIX / DAY),
                _ => stamp(k,-UNIX as i128),
            },
            "now" => Temporal(Tz(self.now)).cast(k,self.zone)?.ok_or_else(|| range(k)),
            _ => civil_input(k,src,s,self),
        }
    }

    /// timetz input: the time of day and, when the text names one, its fixed
    /// offset. As in PostgreSQL's DecodeTimeOnly, a zone name that changes
    /// its offset needs a date to choose one, while a dynamic abbreviation
    /// uses today's date.
    pub fn parse_timetz(self, src: &str) -> Res<(Temporal, Option<Zone>)> {
        self.timetz(src).map_err(|mut e| {
            e.message = e.message.replacen("for type time:", "for type time with time zone:", 1);
            e
        })
    }

    fn timetz(self, src: &str) -> Res<(Temporal, Option<Zone>)> {
        if src.len() > 128 { return Err(syntax(Time,src)); }
        let lower = spaced(src);
        // The time of day called "allballs" is midnight in UTC, not in the session's zone.
        if lower == "allballs" { return Ok((self.parse(Time,src)?, Some(Zone::east(0)?))); }
        if lower == "now" { return Ok((self.parse(Time,src)?, None)); }
        let (t, zone, day) = civil(Time,src,&lower,self)?;
        let zone = match zone {
            None => return Ok((t, None)),
            Some(z) => z,
        };
        // A zone with one offset needs no date, as in pg_get_timezone_offset.
        if !zone.dynamic() {
            if let Some(o) = zone.fixed_offset() { return Zone::east(o).map(|z| (t, Some(z))); }
        }
        let day = match day {
            Some(d) => d,
            None if zone.dynamic() => Temporal(Tz(self.now)).local(self.zone).0,
            None => return Err(syntax(Time,src)),
        };
        let time = match t.0 { T(us) => us, _ => 0 };
        let offset = zone.local_offset(day as i128 * DAY as i128 + time as i128);
        Zone::east((offset / SECOND) as i32).map(|z| (t, Some(z)))
    }
}
