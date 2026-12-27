//! `pg_snapshot` and the older `txid_snapshot`: which transactions had
//! finished at one moment, written `xmin:xmax:xip,…` as PostgreSQL's
//! `xid8funcs.c` does.
use crate::{codes, SqlError, Type};

/// Everything below `xmin` had finished, nothing from `xmax` on had, and
/// `xip` lists in order what was still running between them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub xmin: u64,
    pub xmax: u64,
    pub xip: Vec<u64>,
}

/// C's `strtoull` with base 10: the number and what follows it.
fn number(s: &str) -> (u64, &str) {
    let t = s.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '\u{b}');
    let digits = t.strip_prefix(|c| c == '-' || c == '+').unwrap_or(t);
    let end = digits.bytes().position(|b| !b.is_ascii_digit()).unwrap_or(digits.len());
    let (Some(head), Some(rest)) = (digits.get(..end), digits.get(end..)) else { return (0, s); };
    if head.is_empty() { return (0, s); }
    let n = head.parse::<u64>().unwrap_or(u64::MAX);
    (if t.starts_with('-') { n.wrapping_neg() } else { n }, rest)
}

impl Snapshot {
    /// `running` may be in any order. IDs at the top that still run needn't
    /// be listed: nothing after them has finished either.
    pub fn new(next: u64, mut running: Vec<u64>, own: Option<u64>) -> Snapshot {
        running.retain(|x| *x < next);
        running.sort_unstable();
        running.dedup();
        let xmin = running.first().copied().unwrap_or(next);
        let mut xmax = next;
        while let Some(last) = running.last().copied() {
            if last != xmax.saturating_sub(1) { break; }
            xmax = last;
            running.pop();
        }
        // PostgreSQL doesn't list the transaction that asks.
        if let Some(own) = own { running.retain(|x| *x != own); }
        Snapshot { xmin, xmax, xip: running }
    }

    pub fn parse(input: &str) -> Option<Snapshot> {
        let (xmin, rest) = number(input);
        let (xmax, rest) = number(rest.strip_prefix(':')?);
        let mut rest = rest.strip_prefix(':')?;
        if xmin == 0 || xmax == 0 || xmax < xmin { return None; }
        let mut out = Snapshot { xmin, xmax, xip: Vec::new() };
        while !rest.is_empty() {
            let (xid, after) = number(rest);
            if !out.add(xid) { return None; }
            rest = match after.strip_prefix(',') {
                Some(more) => more,
                None if after.is_empty() => after,
                None => return None,
            };
        }
        Some(out)
    }

    /// Append the next running ID; a repeated one counts once.
    fn add(&mut self, xid: u64) -> bool {
        let last = self.xip.last().copied().unwrap_or(0);
        if xid < self.xmin || xid >= self.xmax || xid < last { return false; }
        if xid != last { self.xip.push(xid); }
        true
    }

    pub fn format(&self) -> String {
        let xip: Vec<String> = self.xip.iter().map(|x| x.to_string()).collect();
        format!("{}:{}:{}", self.xmin, self.xmax, xip.join(","))
    }

    /// Whether the transaction had finished.
    pub fn sees(&self, xid: u64) -> bool {
        xid < self.xmin || xid < self.xmax && self.xip.binary_search(&xid).is_err()
    }

    /// The binary form, which is also how a row holds it.
    pub fn send(&self) -> Vec<u8> {
        let mut out = (self.xip.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&self.xmin.to_be_bytes());
        out.extend_from_slice(&self.xmax.to_be_bytes());
        for x in &self.xip { out.extend_from_slice(&x.to_be_bytes()); }
        out
    }

    pub fn receive(bytes: &[u8]) -> Option<Snapshot> {
        let (count, rest) = bytes.split_at_checked(4)?;
        let count = u32::from_be_bytes(count.try_into().ok()?) as usize;
        if rest.len() != count.checked_add(2)?.checked_mul(8)? { return None; }
        let mut words = rest.chunks(8).map(|w| w.try_into().map_or(0, u64::from_be_bytes));
        let (xmin, xmax) = (words.next()?, words.next()?);
        if xmin == 0 || xmax == 0 || xmax < xmin { return None; }
        let mut out = Snapshot { xmin, xmax, xip: Vec::new() };
        for xid in words { if !out.add(xid) { return None; } }
        Some(out)
    }
}

pub(crate) fn invalid(ty: Type, input: &str) -> SqlError {
    SqlError::new(codes::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type {}: \"{}\"", ty.name(), input))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Option<String> { Snapshot::parse(s).map(|s| s.format()) }

    #[test]
    fn input_is_ordered_and_in_range() {
        assert!(text("12:16:14,14,15,15") == Some(String::from("12:16:14,15")));
        assert!(text("12:16:14,") == Some(String::from("12:16:14")));
        assert!(text("1:1:") == Some(String::from("1:1:")));
        for bad in ["10:20:15,14", "31:12:", "0:1:", "12:13:0", "12:16:16", "12:16:11", "12:16", "", "a:b:", "12:16:14;15"] {
            assert!(Snapshot::parse(bad).is_none());
        }
    }

    #[test]
    fn running_transactions_are_not_seen() {
        let s = Snapshot::new(10, vec![9, 5, 8, 7, 5], None);
        assert!(s.format() == "5:7:5");
        assert!(s.sees(4) && !s.sees(5) && s.sees(6) && !s.sees(7) && !s.sees(9) && !s.sees(10));
        assert!(Snapshot::new(10, Vec::new(), None).format() == "10:10:");
        assert!(Snapshot::new(10, vec![9], Some(9)).format() == "9:9:");
        assert!(Snapshot::new(10, vec![6], Some(6)).format() == "6:10:");
    }

    #[test]
    fn binary_form_round_trips() {
        for s in ["1:1:", "5:9:5,7", "12:20:13,14,18"] {
            let s = Snapshot::parse(s).unwrap_or_default();
            assert!(Snapshot::receive(&s.send()) == Some(s));
        }
        assert!(Snapshot::receive(&[0; 20]).is_none());
        assert!(Snapshot::receive(&[0, 0, 0, 9]).is_none());
    }
}
