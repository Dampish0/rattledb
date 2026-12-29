//! Log that comes from another server, in pieces of whole records. Every
//! checksum is compared as the bytes arrive, so whoever has a `Checked` can
//! log it and repeat it without looking at them again.
use crate::record::{sealed, HEADER};
use crate::{advance, corrupt, no_memory, Body, Kind, Lsn, View, MAX_RECORD};
use types::SqlError;

/// Whole records, one after another.
pub struct Checked {
    from: Lsn,
    bytes: Vec<u8>,
    /// The time of the last commit in it, if there is one. None in it: that
    /// commit doesn't say.
    committed: Option<Option<u64>>,
}

impl Checked {
    /// Where the first record starts.
    pub fn start(&self) -> Lsn { self.from }

    /// Where the last one ends.
    pub fn end(&self) -> Lsn { self.from.saturating_add(self.bytes.len() as u64) }

    pub fn bytes(&self) -> &[u8] { &self.bytes }

    pub(crate) fn committed(&self) -> Option<Option<u64>> { self.committed }

    pub fn records(&self) -> Records<'_> { Records { at: self.from, rest: &self.bytes } }
}

/// Goes through the records of a piece.
pub struct Records<'a> {
    at: Lsn,
    rest: &'a [u8],
}

fn length(bytes: &[u8]) -> Result<Option<usize>, SqlError> {
    let Some(prefix) = bytes.first_chunk::<4>() else { return Ok(None) };
    let len = u32::from_le_bytes(*prefix) as usize;
    if len < HEADER || len > MAX_RECORD { return Err(corrupt("invalid WAL record")); }
    Ok(Some(len))
}

impl<'a> Records<'a> {
    /// The next record, with its start and its exclusive end.
    pub fn step(&mut self) -> Result<Option<(Lsn, Lsn, View<'a>)>, SqlError> {
        let Some(len) = length(self.rest)? else { return Ok(None) };
        let short = || corrupt("invalid WAL record");
        let record = self.rest.get(..len).ok_or_else(short)?;
        self.rest = self.rest.get(len..).ok_or_else(short)?;
        let start = self.at;
        self.at = advance(start, len)?;
        Ok(Some((start, self.at, View::read(record)?)))
    }
}

/// What the records so far say about all of them.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Summary {
    /// Whether a transaction ended.
    pub decided: bool,
    /// The last checkpoint that no transaction was open at. Recovery can start
    /// there once the pages from before it are on disk.
    pub checkpoint: Option<Lsn>,
    /// Transaction IDs and relation numbers below these are taken.
    pub next_xid: u64,
    pub next_rel: u32,
    /// The features that it says are needed from there on.
    pub needed: u64,
}

/// Puts records together from bytes that are cut anywhere.
pub struct Frames {
    from: Lsn,
    bytes: Vec<u8>,
    /// So many of them are whole records, already checked.
    whole: usize,
    committed: Option<Option<u64>>,
    summary: Summary,
    /// The transaction that is open: one at a time writes to the log.
    open: Option<u64>,
}

impl Frames {
    /// The first byte that comes is the one at `from`, where a record starts
    /// and no transaction is open.
    pub fn new(from: Lsn) -> Frames {
        Frames { from, bytes: Vec::new(), whole: 0, committed: None, summary: Summary::default(), open: None }
    }

    /// Where the next byte belongs.
    pub fn end(&self) -> Lsn { self.from.saturating_add(self.bytes.len() as u64) }

    /// How many bytes `cut` would give.
    pub fn ready(&self) -> usize { self.whole }

    pub fn summary(&self) -> Summary { self.summary }

    /// Whether a transaction could begin here.
    pub fn quiet(&self) -> bool { self.open.is_none() && self.whole == self.bytes.len() }

    /// Take in what comes next. After an error this is of no use any more.
    pub fn push(&mut self, data: &[u8]) -> Result<(), SqlError> {
        self.bytes.try_reserve(data.len()).map_err(|_| no_memory())?;
        self.bytes.extend_from_slice(data);
        loop {
            let rest = self.bytes.get(self.whole..).unwrap_or_default();
            let Some(len) = length(rest)? else { return Ok(()) };
            let Some(record) = rest.get(..len) else { return Ok(()) };
            if !sealed(record) { return Err(corrupt("invalid WAL record")); }
            let start = advance(self.from, self.whole)?;
            let view = View::read(record)?;
            note(&view, start, &mut self.summary, &mut self.open, &mut self.committed)?;
            self.whole = self.whole.saturating_add(len);
        }
    }

    /// Give away the whole records.
    pub fn cut(&mut self) -> Checked {
        let rest = self.bytes.get(self.whole..).unwrap_or_default().to_vec();
        let mut bytes = std::mem::replace(&mut self.bytes, rest);
        bytes.truncate(self.whole);
        let piece = Checked { from: self.from, bytes, committed: self.committed.take() };
        self.from = piece.end();
        self.whole = 0;
        piece
    }
}

fn note(view: &View<'_>, start: Lsn, all: &mut Summary, open: &mut Option<u64>, committed: &mut Option<Option<u64>>)
    -> Result<(), SqlError> {
    if view.xid != 0 {
        if open.map_or(false, |xid| xid != view.xid) { return Err(corrupt("interleaved transactions in WAL")); }
        *open = Some(view.xid);
        all.next_xid = all.next_xid.max(view.xid.checked_add(1).ok_or_else(|| corrupt("invalid WAL record"))?);
    }
    match &view.body {
        Body::Other(Kind::CommitAt(time)) => { *open = None; all.decided = true; *committed = Some(Some(*time)); }
        Body::Other(Kind::Commit) => { *open = None; all.decided = true; *committed = Some(None); }
        Body::Other(Kind::Abort) => { *open = None; all.decided = true; }
        Body::Other(Kind::Checkpoint { redo_lsn, next_xid, next_rel, active_xids, .. }) => {
            // One taken while a transaction was open needs the log from
            // before it.
            if active_xids.is_empty() && *redo_lsn == start { all.checkpoint = Some(start); }
            all.next_xid = all.next_xid.max(*next_xid);
            all.next_rel = all.next_rel.max(*next_rel);
        }
        Body::Other(Kind::Needs(bits)) => all.needed |= *bits,
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Record;

    fn log(from: Lsn) -> Vec<Vec<u8>> {
        let page = |n: u32| Kind::PageRedo { rel: 20000, page_no: n, payload: vec![n as u8; 40] };
        let checkpoint = |redo_lsn: Lsn| Kind::Checkpoint { redo_lsn, dirty_pages: Vec::new(), active_xids: Vec::new(), next_xid: 9, next_rel: 30000 };
        let mut at = from;
        let mut all = Vec::new();
        for (xid, kind) in [(0, page(1)), (5, page(2)), (5, Kind::CommitAt(77)), (0, checkpoint(0)), (6, page(3)), (0, Kind::Needs(4)), (6, Kind::Abort), (0, page(4))] {
            let kind = if matches!(kind, Kind::Checkpoint { .. }) { checkpoint(at) } else { kind };
            let bytes = Record::new(xid, 0, kind).encode().unwrap();
            at += bytes.len() as u64;
            all.push(bytes);
        }
        all
    }

    /// Wherever the bytes are cut, the same records come out at the same places.
    #[test]
    fn records_from_bytes_cut_anywhere() {
        let from = 1000;
        let records = log(from);
        let whole = records.concat();
        for size in [1, 3, 25, 26, 27, 64, whole.len()] {
            let mut frames = Frames::new(from);
            let mut pieces = Vec::new();
            for data in whole.chunks(size) {
                frames.push(data).unwrap();
                if frames.ready() > 60 { pieces.push(frames.cut()); }
            }
            assert!(frames.quiet() && frames.end() == from + whole.len() as u64);
            pieces.push(frames.cut());
            let summary = frames.summary();
            let checkpoint = from + (records[0].len() + records[1].len() + records[2].len()) as u64;
            assert!(summary == Summary { decided: true, checkpoint: Some(checkpoint), next_xid: 9, next_rel: 30000, needed: 4 });
            assert!(pieces.iter().filter_map(|p| p.committed()).collect::<Vec<_>>() == vec![Some(77)]);
            let mut at = from;
            let mut seen = Vec::new();
            for piece in &pieces {
                assert!(piece.start() == at);
                let mut walk = piece.records();
                while let Some((start, end, view)) = walk.step().unwrap() {
                    assert!(start == at);
                    at = end;
                    seen.push(view.record().unwrap().encode().unwrap());
                }
                assert!(piece.end() == at);
            }
            assert!(seen == records);
        }
    }

    #[test]
    fn what_is_open_or_wrong() {
        let records = log(0);
        let mut frames = Frames::new(0);
        frames.push(&records[0]).unwrap();
        assert!(frames.quiet());
        frames.push(&records[1]).unwrap();
        assert!(!frames.quiet());
        // Another transaction before this one has ended.
        assert!(frames.push(&records[4]).is_err());
        for (at, bit) in [(0, 1u8), (3, 0x80), (5, 1), (9, 4), (30, 1)] {
            let mut bytes = records[1].clone();
            bytes[at] ^= bit;
            let mut frames = Frames::new(0);
            let taken = frames.push(&bytes);
            assert!(taken.is_err() || !frames.quiet() && frames.ready() == 0);
        }
        let mut frames = Frames::new(0);
        frames.push(&records[0][..20]).unwrap();
        assert!(!frames.quiet());
    }
}
