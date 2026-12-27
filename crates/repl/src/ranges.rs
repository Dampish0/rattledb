//! Where a backlog can be cut. A standby answers no queries while it installs
//! a range, so a long one goes out in parts that each end between transactions.
use super::*;
use transport::*;

/// A part grows to at least this size, or to the end of its last transaction.
pub const PART: u64 = 16 * 1024 * 1024;
/// Length, checksum, kind, flags and transaction of a log record, and the
/// position of its predecessor.
const HEADER: usize = 26;

/// The log from one position on, read forwards.
struct Log<'a> { dir: &'a str, from: u64, bytes: Vec<u8> }

impl Log<'_> {
    /// `n` bytes at `at`, which must not lie before the previous call's.
    fn header(&mut self, at: u64, n: usize, end: u64) -> Result<&[u8], SqlError> {
        let place = |from: u64| usize::try_from(at.saturating_sub(from)).map_err(|_| bad());
        let mut start = place(self.from)?;
        if at < self.from || self.bytes.len() < start.saturating_add(n) {
            self.from = at;
            self.bytes.clear();
            start = 0;
            while self.bytes.len() < n {
                let pos = at.checked_add(self.bytes.len() as u64).ok_or_else(bad)?;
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
/// between two transactions if that is far away.
pub fn cut(dir: &str, at: u64, end: u64) -> Result<u64, SqlError> { split(dir, at, end, PART) }

fn split(dir: &str, at: u64, end: u64, part: u64) -> Result<u64, SqlError> {
    if end.saturating_sub(at) <= part { return Ok(end); }
    let mut log = Log { dir, from: at, bytes: Vec::new() };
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
        let at = |i: usize| ends.get(i).copied().unwrap();
        assert!(split(&dir, 0, end, end).unwrap() == end);
        assert!(split(&dir, 0, end, 10).unwrap() == at(1));
        assert!(split(&dir, at(1), end, 10).unwrap() == at(2));
        assert!(split(&dir, at(2), end, 10).unwrap() == at(5));
        assert!(split(&dir, at(5), end, 10).unwrap() == at(7));
        assert!(split(&dir, 0, end, 100030).unwrap() == at(2));
        // A record that goes past the end.
        assert!(split(&dir, 0, 50000, 10).is_err());
    }
}
