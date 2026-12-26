//! `to_number` in the C locale. Each piece of the template reads its share of
//! the text; what doesn't fit is passed over rather than refused.
use super::*;
use template::{Item, Template};

struct Reader<'a> {
    t: &'a Template,
    text: &'a [u8],
    at: usize,
    sign: char,
    digits: String,
    whole: usize,
    places: usize,
    point: bool,
}

/// The bytes of the character that `first` starts.
fn size(first: u8) -> usize {
    if first >= 0xF0 { 4 } else if first >= 0xE0 { 3 } else if first >= 0xC0 { 2 } else { 1 }
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn step(&mut self) {
        self.at = self.at.saturating_add(1);
    }

    /// Pass over up to `n` characters that can't belong to a number.
    fn skip(&mut self, n: usize) {
        for _ in 0..n {
            match self.peek() {
                Some(c) if !b"0123456789.,+-".contains(&c) => self.at = self.at.saturating_add(size(c)),
                _ => return,
            }
        }
    }

    fn started(&self) -> bool {
        self.whole > 0 || self.places > 0
    }

    /// The sign before the first digit.
    fn lead(&mut self, c: u8) {
        if c == b'-' || c == b'<' && self.t.bracket {
            self.sign = '-';
            self.step();
        } else if c == b'+' {
            self.sign = '+';
            self.step();
        }
    }

    /// A digit place or the point. The caller steps past what was read.
    fn piece(&mut self, digit: bool) {
        if self.peek() == Some(b' ') {
            self.step();
        }
        if self.sign == ' ' && digit && !self.started() {
            if let Some(c) = self.peek() {
                self.lead(c);
            }
        }
        let Some(c) = self.peek() else { return };
        let mut read = false;
        if c.is_ascii_digit() {
            if self.point && self.places == self.t.post {
                return;
            }
            self.digits.push(c as char);
            if self.point {
                self.places = self.places.saturating_add(1);
            } else {
                self.whole = self.whole.saturating_add(1);
            }
            read = true;
        } else if self.t.decimal && !self.point && c == b'.' {
            self.digits.push('.');
            self.point = true;
            read = true;
        }
        if self.sign == ' ' && self.started() {
            self.trail(c, read);
        }
    }

    /// The sign after the last digit. Where the template has MI, PL or SG, a digit place
    /// takes it too.
    fn trail(&mut self, c: u8, read: bool) {
        let next = self.text.get(self.at.saturating_add(1)).copied();
        if self.t.signed {
            if read && (next == Some(b'-') || next == Some(b'+')) {
                self.sign = if next == Some(b'-') { '-' } else { '+' };
                self.step();
            }
        } else if !read && (self.t.plus || self.t.minus) && (c == b'-' || c == b'+') {
            self.sign = c as char;
        }
    }

    /// MI, PL and SG: their sign, or one character that can't be part of the number.
    fn sign_of(&mut self, signs: &[u8]) {
        match self.peek() {
            Some(c) if signs.contains(&c) => {
                self.sign = c as char;
                self.step();
            }
            _ => self.skip(1),
        }
    }

    fn read(&mut self) {
        for item in self.t.items.iter() {
            let Some(c) = self.peek() else { return };
            match item {
                Item::Nine | Item::Zero => {
                    self.piece(true);
                    self.step();
                }
                Item::Point => {
                    self.piece(false);
                    self.step();
                }
                Item::Comma => {
                    // Reading never counts as inside the number, so FM passes over it.
                    if !self.t.fill && c == b',' {
                        self.step();
                    }
                }
                Item::Currency => self.skip(1),
                Item::Ordinal { .. } => {
                    if !self.t.decimal {
                        self.skip(2);
                    }
                }
                Item::Minus => self.sign_of(b"-"),
                Item::Plus => self.sign_of(b"+"),
                Item::Sign => self.sign_of(b"-+"),
                Item::Roman { .. } => {}
                Item::Literal(_) => self.at = self.at.saturating_add(size(c)),
            }
        }
    }
}

impl Numeric {
    /// `to_number(text, text)`. An empty template gives NULL.
    pub fn to_number(text: &str, pattern: &str) -> Result<Option<Self>, SqlError> {
        if pattern.is_empty() {
            return Ok(None);
        }
        let t = Template::parse(pattern)?;
        if t.scientific {
            return Err(error("0A000", "\"EEEE\" not supported for input"));
        }
        if t.roman {
            return Err(error("0A000", "\"RN\" not supported for input"));
        }
        let mut r = Reader {
            t: &t, text: text.as_bytes(), at: 0, sign: ' ', digits: String::new(),
            whole: 0, places: 0, point: false,
        };
        r.read();
        let digits = r.digits.strip_suffix('.').unwrap_or(&r.digits);
        let read = Self::parse(&format!("{}{}", r.sign, digits))?;
        let precision = t.pre.saturating_add(t.multi).saturating_add(r.places);
        let value = read.fit(precision as i32, r.places as i32)?;
        if !t.shifted {
            return Ok(Some(value));
        }
        let power = Numeric::from_i64(10).power(&Numeric::from_i64(-(t.multi as i64)))?;
        Ok(Some(value.mul(&power)?))
    }
}
