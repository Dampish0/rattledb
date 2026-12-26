//! Number templates of `to_char` and `to_number`: the pieces that a template
//! is made of, and what they say about the number as a whole. `format.rs`
//! writes a number by them, `format_input.rs` reads one.
use super::*;

/// Longer templates are refused.
const LONGEST: usize = 16383;

/// A piece of a template that writes or reads something of its own.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Item {
    Nine,
    Zero,
    Point,
    Comma,
    Currency,
    Roman { upper: bool },
    Ordinal { upper: bool },
    Minus,
    Plus,
    Sign,
    /// One character of any other text.
    Literal(char),
}

/// Where `S` puts the sign.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) enum Anchor {
    #[default]
    None,
    Before,
    After,
}

/// What the pieces together ask for.
#[derive(Debug, Default)]
pub(super) struct Template {
    pub items: Vec<Item>,
    /// Digits before and after the point, and those after `V`.
    pub pre: usize,
    pub post: usize,
    pub multi: usize,
    /// The digit places before the first `0`, if there is one before the point.
    pub zero: Option<usize>,
    /// The digit places up to the last `0`.
    pub zero_end: usize,
    pub anchor: Anchor,
    /// The digits before `S`.
    pub anchor_at: usize,
    pub decimal: bool,
    pub shifted: bool,
    pub fill: bool,
    pub blank: bool,
    pub signed: bool,
    pub bracket: bool,
    pub minus: bool,
    pub plus: bool,
    pub roman: bool,
    pub scientific: bool,
}

/// The patterns, longer ones before those they begin with. `C` and `SP` print nothing.
const WORDS: [&str; 19] =
    ["EEEE", "FM", "MI", "PL", "PR", "RN", "SG", "SP", "TH", ",", ".", "0", "9", "B", "C", "D", "G", "L", "S"];

fn syntax(message: &str) -> SqlError {
    error("42601", message)
}

/// The pattern that `text` starts with, in upper case, and if it is written so.
/// Letters of both cases mixed are no pattern.
fn word(text: &str) -> Option<(&'static str, bool)> {
    for w in WORDS {
        if text.starts_with(w) {
            return Some((w, true));
        }
        if text.starts_with(w.to_ascii_lowercase().as_str()) {
            return Some((w, false));
        }
    }
    if text.starts_with('V') { Some(("V", true)) } else if text.starts_with('v') { Some(("V", false)) } else { None }
}

impl Template {
    pub(super) fn parse(pattern: &str) -> Result<Self, SqlError> {
        if pattern.len() > LONGEST {
            return Err(error("54000", "numeric format string is too long"));
        }
        let mut t = Self::default();
        let mut rest = pattern;
        while let Some(c) = rest.chars().next() {
            if let Some((w, upper)) = word(rest) {
                rest = rest.get(w.len()..).unwrap_or("");
                t.take(w, upper)?;
                continue;
            }
            let after = rest.strip_prefix(c).unwrap_or("");
            if c == '"' {
                rest = t.quoted(after);
            } else if c == '\\' && after.starts_with('"') {
                t.items.push(Item::Literal('"'));
                rest = after.strip_prefix('"').unwrap_or("");
            } else {
                t.items.push(Item::Literal(c));
                rest = after;
            }
        }
        Ok(t)
    }

    /// The text up to the closing quote, in which a backslash takes the next
    /// character as it is. Returns what follows.
    fn quoted<'a>(&mut self, text: &'a str) -> &'a str {
        let mut rest = text;
        while let Some(c) = rest.chars().next() {
            let after = rest.strip_prefix(c).unwrap_or("");
            if c == '"' {
                return after;
            }
            match after.chars().next() {
                Some(next) if c == '\\' => {
                    self.items.push(Item::Literal(next));
                    rest = after.strip_prefix(next).unwrap_or("");
                }
                _ => {
                    self.items.push(Item::Literal(c));
                    rest = after;
                }
            }
        }
        rest
    }

    fn take(&mut self, word: &str, upper: bool) -> Result<(), SqlError> {
        if self.scientific && word != "EEEE" {
            return Err(syntax("\"EEEE\" must be the last pattern used"));
        }
        match word {
            "9" | "0" => return self.digit(word == "0"),
            "." | "D" => {
                if self.decimal {
                    return Err(syntax("multiple decimal points"));
                }
                if self.shifted {
                    return Err(syntax("cannot use \"V\" and decimal point together"));
                }
                self.decimal = true;
                self.items.push(Item::Point);
            }
            "," | "G" => self.items.push(Item::Comma),
            "L" => self.items.push(Item::Currency),
            "TH" => self.items.push(Item::Ordinal { upper }),
            "FM" => self.fill = true,
            "B" => self.blank |= self.pre == 0 && self.post == 0 && self.zero.is_none(),
            "RN" => {
                self.roman = true;
                self.items.push(Item::Roman { upper });
            }
            "V" => {
                if self.decimal {
                    return Err(syntax("cannot use \"V\" and decimal point together"));
                }
                self.shifted = true;
            }
            "EEEE" => {
                if self.scientific {
                    return Err(syntax("cannot use \"EEEE\" twice"));
                }
                if self.blank || self.fill || self.signed || self.bracket || self.minus || self.plus || self.roman || self.shifted {
                    return Err(syntax("\"EEEE\" is incompatible with other formats")
                        .with_detail(String::from("\"EEEE\" may only be used together with digit and decimal point patterns.")));
                }
                self.scientific = true;
            }
            "S" | "MI" | "PL" | "SG" | "PR" => return self.sign(word),
            _ => {}
        }
        Ok(())
    }

    fn digit(&mut self, zero: bool) -> Result<(), SqlError> {
        if self.bracket {
            return Err(SqlError::new("42601", format!("\"{}\" must be ahead of \"PR\"", if zero { '0' } else { '9' })));
        }
        self.items.push(if zero { Item::Zero } else { Item::Nine });
        if !zero && self.shifted {
            self.multi = self.multi.saturating_add(1);
            return Ok(());
        }
        if zero && self.zero.is_none() && !self.decimal {
            self.zero = Some(self.pre);
        }
        if self.decimal {
            self.post = self.post.saturating_add(1);
        } else {
            self.pre = self.pre.saturating_add(1);
        }
        if zero {
            self.zero_end = self.pre.saturating_add(self.post);
        }
        Ok(())
    }

    fn sign(&mut self, word: &str) -> Result<(), SqlError> {
        match word {
            "S" => {
                if self.signed {
                    return Err(syntax("cannot use \"S\" twice"));
                }
                if self.plus || self.minus || self.bracket {
                    return Err(syntax("cannot use \"S\" and \"PL\"/\"MI\"/\"SG\"/\"PR\" together"));
                }
                self.signed = true;
                self.anchor = if self.decimal { Anchor::After } else { Anchor::Before };
                self.anchor_at = self.pre;
            }
            "PR" => {
                if self.signed || self.plus || self.minus {
                    return Err(syntax("cannot use \"PR\" and \"S\"/\"PL\"/\"MI\"/\"SG\" together"));
                }
                self.bracket = true;
            }
            _ => {
                if self.signed {
                    return Err(SqlError::new("42601", format!("cannot use \"S\" and \"{}\" together", word)));
                }
                self.minus |= word != "PL";
                self.plus |= word != "MI";
                self.items.push(match word { "MI" => Item::Minus, "PL" => Item::Plus, _ => Item::Sign });
            }
        }
        Ok(())
    }
}
