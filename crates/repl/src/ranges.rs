//! Where a backlog can be cut. A standby answers no queries while it installs
//! a range, so a long one goes out in parts that each end between transactions.
use super::*;
use transport::*;

/// A part grows to at least this size, or to the end of its last transaction.
pub const PART: u64 = 16 * 1024 * 1024;
/// Length, checksum, kind, flags and transaction of a log record, and the
/// position of its predecessor.
const HEADER: usize = 26;

/// So much of what was read to find the end of a range is kept for sending it.
const KEPT: usize = 2 * PART as usize;

/// The log from one position on, read forwards.
struct Log<'a> {
    dir: &'a str,
    from: u64,
    bytes: Vec<u8>,
    /// The first bytes, once `bytes` no longer has them.
    first: Vec<u8>,
}

impl Log<'_> {
    /// `n` bytes at `at`, which must not lie before the previous call's.
    fn header(&mut self, at: u64, n: usize, end: u64) -> Result<&[u8], SqlError> {
        let place = |from: u64| usize::try_from(at.saturating_sub(from)).map_err(|_| bad());
        let mut start = place(self.from)?;
        if at < self.from || self.bytes.len() < start.saturating_add(n) {
            if self.bytes.len() >= KEPT || start > self.bytes.len() {
                let old = std::mem::take(&mut self.bytes);
                if self.first.is_empty() { self.first = old; }
                self.from = at;
                start = 0;
            }
            while self.bytes.len() < start.saturating_add(n) {
                let pos = self.from.checked_add(self.bytes.len() as u64).ok_or_else(bad)?;
                let len = chunk(pos, end);
                if len == 0 { return Err(bad()); }
                let mut f = File::open(segment(self.dir, pos)).map_err(|_| removed(pos))?;
                f.seek(SeekFrom::Start(pos % wal::DEFAULT_SEGMENT_SIZE)).map_err(io)?;
                let old = self.bytes.len();
                self.bytes.resize(old.saturating_add(len), 0);
                f.read_exact(self.bytes.get_mut(old..).ok_or_else(bad)?).map_err(io)?;
            }
        }
        self.bytes.get(start..start.saturating_add(n)).ok_or_else(bad)
    }
}

/// The end of the range to send from `at`: `end`, or an earlier position
/// between two transactions if that is far away. With it comes the log from
/// `at` on as far as it had to be read and fits in memory.
pub fn cut(dir: &str, at: u64, end: u64) -> Result<(u64, Vec<u8>), SqlError> {
    let mut log = Log { dir, from: at, bytes: Vec::new(), first: Vec::new() };
    let end = split(&mut log, at, end, PART)?;
    Ok((end, if log.first.is_empty() { log.bytes } else { log.first }))
}

fn split(log: &mut Log<'_>, at: u64, end: u64, part: u64) -> Result<u64, SqlError> {
    if end.saturating_sub(at) <= part { return Ok(end); }
    let mut pos = at;
    // Transactions follow one another in the log, so one is open at most.
    let mut open = false;
    while pos < end {
        let mut head = log.header(pos, HEADER, end)?;
        let mut four = [0; 4];
        four.copy_from_slice(take(&mut head, 4)?);
        let len = u32::from_le_bytes(four);
        if (len as usize) < HEADER || len as usize > wal::MAX_RECORD { return Err(bad()); }
        take(&mut head, 4)?;
        let kind = take(&mut head, 2)?.first().copied().ok_or_else(bad)?;
        let mut eight = [0; 8];
        eight.copy_from_slice(take(&mut head, 8)?);
        if u64::from_le_bytes(eight) != 0 { open = true; }
        // Commit, abort, and commit with its time.
        if matches!(kind, 2 | 3 | 7) { open = false; }
        pos = pos.checked_add(u64::from(len)).filter(|n| *n <= end).ok_or_else(bad)?;
        if !open && pos.saturating_sub(at) >= part { return Ok(pos); }
    }
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: u8, xid: u64, len: u32) -> Vec<u8> {
        let mut out = len.to_le_bytes().to_vec();
        out.extend_from_slice(&[0, 0, 0, 0, kind, 0]);
        out.extend_from_slice(&xid.to_le_bytes());
        out.resize(len as usize, 0);
        out
    }

    #[test]
    fn a_backlog_is_cut_between_transactions() {
        let dir = format!("{}/ranges", std::env::var("TEST_TMPDIR").unwrap());
        fs::create_dir_all(&format!("{}/wal", dir)).unwrap();
        let mut log = Vec::new();
        let mut ends = Vec::new();
        for (kind, xid, len) in [(5, 1, 100000), (2, 1, 26), (9, 0, 40), (1, 2, 70000), (1, 2, 30), (3, 2, 26), (5, 3, 50), (7, 3, 34)] {
            log.extend_from_slice(&record(kind, xid, len));
            ends.push(log.len() as u64);
        }
        fs::write(&segment(&dir, 0), &log).unwrap();
        let end = log.len() as u64;
        let split = |from: u64, end: u64, part: u64| super::split(&mut Log { dir: &dir, from, bytes: Vec::new(), first: Vec::new() }, from, end, part);
        let at = |i: usize| ends.get(i).copied().unwrap();
        assert!(split(0, end, end).unwrap() == end);
        assert!(split(0, end, 10).unwrap() == at(1));
        assert!(split(at(1), end, 10).unwrap() == at(2));
        assert!(split(at(2), end, 10).unwrap() == at(5));
        assert!(split(at(5), end, 10).unwrap() == at(7));
        assert!(split(0, end, 100030).unwrap() == at(2));
        // What was read on the way is the log itself.
        let mut ahead = Log { dir: &dir, from: 0, bytes: Vec::new(), first: Vec::new() };
        assert!(super::split(&mut ahead, 0, end, 100030).unwrap() == at(2));
        // The long record was skipped, so only what lies before that is kept.
        assert!(!ahead.first.is_empty() && log.starts_with(&ahead.first));
        let mut ahead = Log { dir: &dir, from: at(2), bytes: Vec::new(), first: Vec::new() };
        assert!(super::split(&mut ahead, at(2), end, 70040).unwrap() == at(5));
        let rest = log.get(at(2) as usize..).unwrap();
        assert!(rest.starts_with(if ahead.first.is_empty() { &ahead.bytes } else { &ahead.first }));
        // A record that goes past the end.
        assert!(split(0, 50000, 10).is_err());
    }
}
