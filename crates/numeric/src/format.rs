//! `to_char` of a number in the C locale: the number is first written with as
//! many digits as the template has places, then laid out over its pieces.
use super::*;
use template::{Anchor, Item, Template};

/// Ends the text where PostgreSQL's would end: when a template has more places
/// than the number has digits, and for `SG` beside `RN`.
const END: char = '\0';

/// Digits a `real` and a `double precision` always keep.
const REAL_DIGITS: usize = 6;
const DOUBLE_DIGITS: usize = 15;
/// Decimals a float is written with; further ones are zeros.
const FLOAT_PLACES: usize = 350;

/// A number's digits on their way through a template.
struct Writer {
    t: Template,
    number: Vec<char>,
    at: usize,
    /// Pieces of the number passed so far.
    passed: usize,
    /// Places before the first digit.
    spaces: usize,
    sign: char,
    signed: bool,
    /// The last piece wrote a digit.
    inside: bool,
    /// Under `FM`, the last decimal that isn't a closing zero, or the point.
    last: Option<usize>,
    pieces: usize,
    out: String,
}

impl Writer {
    fn new(t: Template, number: &str, sign: char, spaces: usize) -> Self {
        let mut w = Self {
            number: number.chars().collect(), at: 0, passed: 0, spaces, sign, signed: false,
            inside: false, last: None, pieces: 0, out: String::new(), t,
        };
        if w.t.roman {
            return w;
        }
        if w.t.plus || w.t.minus {
            // MI and SG write the sign themselves; beside PL alone, the number keeps its own.
            w.signed = w.t.minus;
        } else {
            if sign != '-' && w.t.fill {
                w.t.bracket = false;
            }
            w.signed = sign == '+' && w.t.fill && !w.t.signed;
            if w.t.anchor == Anchor::Before && w.t.pre == w.t.anchor_at {
                w.t.anchor = Anchor::After;
            }
        }
        if w.t.fill && w.t.decimal {
            w.last = w.last_relevant();
        }
        w.pieces = w.t.pre.saturating_add(w.t.post).saturating_add(w.t.decimal as usize)
            .saturating_add((spaces > 0 || !w.signed) as usize);
        w
    }

    fn last_relevant(&self) -> Option<usize> {
        let point = self.number.iter().position(|c| *c == '.')?;
        let mut last = point;
        let mut i = point;
        for c in self.number.iter().skip(point) {
            if *c != '0' {
                last = i;
            }
            i = i.saturating_add(1);
        }
        if self.t.zero_end > self.spaces {
            let kept = self.t.zero_end.saturating_sub(self.spaces).min(self.number.len().saturating_sub(1));
            last = last.max(kept);
        }
        Some(last)
    }

    fn current(&self) -> Option<char> {
        self.number.get(self.at).copied()
    }

    /// The zero before the point of a number below one, where no `0` asks for it.
    fn idle_zero(&self) -> bool {
        self.t.zero.is_none() && self.at == 0 && self.current() == Some('0') && self.t.post != 0
    }

    /// All decimals are zeros that `FM` leaves out.
    fn whole(&self) -> bool {
        self.last.and_then(|i| self.number.get(i).copied()) == Some('.')
    }

    fn space(&mut self) {
        if !self.t.fill {
            self.out.push(' ');
        }
    }

    /// The sign goes right before the first digit.
    fn lead(&mut self) {
        let begins = self.passed >= self.spaces || self.t.zero == Some(self.passed);
        if self.signed || !begins || self.idle_zero() && !self.whole() {
            return;
        }
        if self.t.signed {
            if self.t.anchor == Anchor::Before {
                self.out.push(self.sign);
                self.signed = true;
            }
        } else if self.t.bracket {
            self.out.push(if self.sign == '+' { ' ' } else { '<' });
            self.signed = true;
        } else {
            if self.sign == '-' {
                self.out.push('-');
            } else {
                self.space();
            }
            self.signed = true;
        }
    }

    /// One digit place or the point.
    fn piece(&mut self, zero: bool) {
        self.inside = false;
        self.lead();
        if self.passed < self.spaces {
            if self.t.zero.map_or(false, |z| z <= self.passed) {
                self.out.push('0');
                self.inside = true;
            } else {
                self.space();
            }
        } else {
            self.digit(zero);
            if self.at < self.number.len() {
                self.at = self.at.saturating_add(1);
            }
        }
        let closed = self.last.is_some() && self.last == Some(self.at);
        if !closed && self.passed.saturating_add(2) == self.pieces {
            if self.signed && self.t.bracket {
                self.out.push(if self.sign == '+' { ' ' } else { '>' });
            } else if self.t.signed && self.t.anchor == Anchor::After {
                self.out.push(self.sign);
            }
        }
        self.passed = self.passed.saturating_add(1);
    }

    fn digit(&mut self, zero: bool) {
        let c = self.current().unwrap_or(END);
        if c == '.' {
            self.out.push('.');
        } else if !zero && self.last.map_or(false, |last| self.at > last) {
            // A closing zero under FM.
        } else if self.idle_zero() {
            if !self.t.fill {
                self.out.push(' ');
            } else if self.whole() {
                self.out.push('0');
            }
        } else {
            self.out.push(c);
            self.inside = true;
        }
    }

    fn ordinal(&mut self, upper: bool) -> Result<(), SqlError> {
        if self.t.roman || self.number.first() == Some(&'#') || self.sign == '-' || self.t.decimal {
            return Ok(());
        }
        let end = self.number.last().copied().unwrap_or(END);
        if !end.is_ascii_digit() {
            let text: String = self.number.iter().collect();
            return Err(SqlError::new("22P02", format!("\"{}\" is not a number", text)));
        }
        let teen = self.number.iter().rev().nth(1) == Some(&'1');
        let text = match end {
            '1' if !teen => "ST",
            '2' if !teen => "ND",
            '3' if !teen => "RD",
            _ => "TH",
        };
        if upper {
            self.out.push_str(text);
        } else {
            self.out.push_str(&text.to_ascii_lowercase());
        }
        Ok(())
    }

    fn roman(&mut self, upper: bool) {
        let mut text: String = self.number.iter().collect();
        if !upper {
            text = text.to_ascii_lowercase();
        }
        if !self.t.fill {
            self.out.push_str(&" ".repeat(15usize.saturating_sub(text.len())));
        }
        self.out.push_str(&text);
    }

    fn write(mut self) -> Result<String, SqlError> {
        let items = std::mem::take(&mut self.t.items);
        for item in items {
            match item {
                Item::Nine | Item::Point if !self.t.roman => self.piece(false),
                Item::Zero if !self.t.roman => self.piece(true),
                Item::Nine | Item::Zero | Item::Point => {}
                Item::Comma if self.inside => self.out.push(','),
                Item::Comma => self.space(),
                // The C locale's currency symbol is a space.
                Item::Currency => self.out.push(' '),
                Item::Roman { upper } => self.roman(upper),
                Item::Ordinal { upper } => self.ordinal(upper)?,
                Item::Minus if self.sign == '-' => self.out.push('-'),
                Item::Plus if self.sign == '+' => self.out.push('+'),
                Item::Minus | Item::Plus => self.space(),
                Item::Sign => self.out.push(self.sign),
                Item::Literal(c) => self.out.push(c),
            }
        }
        if let Some((text, _)) = self.out.split_once(END) {
            return Ok(text.to_string());
        }
        Ok(self.out)
    }
}

/// Lay out a number that is already rounded to the template's decimals.
fn lay_out(t: Template, text: &str) -> Result<String, SqlError> {
    let (sign, number) = match text.strip_prefix('-') {
        Some(rest) => ('-', rest),
        None => ('+', text),
    };
    let size = number.split_once('.').map_or(number.len(), |(whole, _)| whole.len());
    let spaces = t.pre.saturating_sub(size);
    if size > t.pre {
        let hidden = format!("{}.{}", "#".repeat(t.pre), "#".repeat(t.post));
        return Writer::new(t, &hidden, sign, spaces).write();
    }
    Writer::new(t, number, sign, spaces).write()
}

/// `RN`: only 1 to 3999 have a Roman numeral.
fn lay_out_roman(t: Template, value: i64) -> Result<String, SqlError> {
    const STEPS: [(i64, &str); 13] = [
        (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"), (50, "L"),
        (40, "XL"), (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
    ];
    let mut text = String::new();
    if value < 1 || value > 3999 {
        text = "#".repeat(15);
    } else {
        let mut rest = value;
        for (step, letters) in STEPS {
            while rest >= step {
                text.push_str(letters);
                rest = rest.saturating_sub(step);
            }
        }
    }
    // It has no sign: SG ends the text.
    Writer::new(t, &text, END, 0).write()
}

/// `EEEE` of NaN and the infinities.
fn no_exponent(t: &Template) -> String {
    format!(" {}.{}", "#".repeat(t.pre), "#".repeat(t.post.saturating_add(4)))
}

fn exponential(x: &Numeric, t: &Template) -> String {
    if !x.is_finite() {
        return no_exponent(t);
    }
    let e = x.exponent();
    let mantissa = x.abs().product(&math::ten(-e)).quantize(t.post as i32, true);
    let sign = if x.negative() { "-" } else { " " };
    format!("{}{}e{}{:02}", sign, mantissa.to_string(), if e < 0 { "-" } else { "+" }, e.abs())
}

/// `EEEE` of a float, and of an `integer`, which PostgreSQL turns into one:
/// exact halves go to the even digit.
fn float_exponential(x: f64, t: &Template) -> String {
    if x.is_nan() || x.is_infinite() {
        return no_exponent(t);
    }
    let places = t.post.min(FLOAT_PLACES);
    let text = format!("{:.*e}", places, x);
    let (mantissa, exponent) = text.split_once('e').unwrap_or((text.as_str(), "0"));
    let (mark, exponent) = match exponent.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("+", exponent),
    };
    let space = if mantissa.starts_with('-') { "" } else { " " };
    let zeros = "0".repeat(t.post.saturating_sub(places));
    let pad = if exponent.len() < 2 { "0" } else { "" };
    format!("{}{}{}e{}{}{}", space, mantissa, zeros, mark, pad, exponent)
}

/// `%.*f` of C.
fn fixed(x: f64, places: usize) -> String {
    if x.is_nan() {
        return String::from("NaN");
    }
    if x.is_infinite() {
        return String::from(if x < 0.0 { "-Infinity" } else { "Infinity" });
    }
    format!("{:.*}", places, x)
}

/// 10 to the number of digits after `V`.
fn shift(t: &Template) -> f64 {
    format!("1e{}", t.multi).parse::<f64>().unwrap_or(f64::INFINITY)
}

/// A float keeps no more digits than its type is sure of.
fn float(mut t: Template, x: f64, digits: usize) -> Result<String, SqlError> {
    let size = fixed(x.abs(), 0).len();
    t.pre = t.pre.saturating_add(t.multi);
    t.post = t.post.min(digits.saturating_sub(size));
    let text = fixed(x, t.post);
    lay_out(t, &text)
}

/// The nearest whole number, halves to the even one. Out of range is 0.
fn nearest(x: f64) -> i64 {
    if !(x > 0.0 && x < 4000.0) {
        return 0;
    }
    fixed(x, 0).parse::<i64>().unwrap_or(0)
}

/// `V` moves the digits of an integer within its own type.
fn integer(mut t: Template, value: i64, low: i64, high: i64, name: &str) -> Result<String, SqlError> {
    let mut moved = Some(value);
    if value != 0 {
        for _ in 0..t.multi {
            moved = moved.and_then(|v| v.checked_mul(10));
            if moved.is_none() {
                break;
            }
        }
    }
    let Some(moved) = moved.filter(|v| *v >= low && *v <= high) else {
        return Err(SqlError::new("22003", format!("{} out of range", name)));
    };
    t.pre = t.pre.saturating_add(t.multi);
    let mut text = moved.to_string();
    if t.post > 0 {
        text.push('.');
        text.push_str(&"0".repeat(t.post));
    }
    lay_out(t, &text)
}

impl Numeric {
    /// `to_char(numeric, text)`. See docs/numeric.md for the patterns and the
    /// longest template.
    pub fn to_char(&self, pattern: &str) -> Result<String, SqlError> {
        let mut t = Template::parse(pattern)?;
        if t.roman {
            let whole = self.quantize(0, true).to_i32()?;
            return lay_out_roman(t, whole as i64);
        }
        if t.scientific {
            return Ok(exponential(self, &t));
        }
        let mut moved = self.clone();
        if t.shifted {
            moved = self.mul(&math::ten(t.multi as i32))?;
            t.pre = t.pre.saturating_add(t.multi);
        }
        let text = moved.quantize(t.post as i32, true).to_string();
        lay_out(t, &text)
    }

    /// `to_char(integer, text)`.
    pub fn int4_to_char(value: i32, pattern: &str) -> Result<String, SqlError> {
        let t = Template::parse(pattern)?;
        if t.roman {
            return lay_out_roman(t, value as i64);
        }
        if t.scientific {
            return Ok(float_exponential(value as f64, &t));
        }
        integer(t, value as i64, i32::MIN as i64, i32::MAX as i64, "integer")
    }

    /// `to_char(bigint, text)`.
    pub fn int8_to_char(value: i64, pattern: &str) -> Result<String, SqlError> {
        let t = Template::parse(pattern)?;
        if t.roman || t.scientific {
            return Numeric::from_i64(value).to_char(pattern);
        }
        integer(t, value, i64::MIN, i64::MAX, "bigint")
    }

    /// `to_char(real, text)`.
    pub fn float4_to_char(value: f32, pattern: &str) -> Result<String, SqlError> {
        let t = Template::parse(pattern)?;
        if t.roman {
            return lay_out_roman(t, nearest(value as f64));
        }
        if t.scientific {
            return Ok(float_exponential(value as f64, &t));
        }
        let moved = if t.shifted { value * (shift(&t) as f32) } else { value };
        float(t, moved as f64, REAL_DIGITS)
    }

    /// `to_char(double precision, text)`.
    pub fn float8_to_char(value: f64, pattern: &str) -> Result<String, SqlError> {
        let t = Template::parse(pattern)?;
        if t.roman {
            return lay_out_roman(t, nearest(value));
        }
        if t.scientific {
            return Ok(float_exponential(value, &t));
        }
        let moved = if t.shifted { value * shift(&t) } else { value };
        float(t, moved, DOUBLE_DIGITS)
    }
}
