//! COPY FROM makes rows of its data while the client still sends the rest.
//! They are only prepared here: nothing of the table is locked or written
//! before all of the data has arrived, so a client that is slow or goes away
//! keeps nobody waiting. The spool still has the text of every row, for the
//! statement to run again and for the errors.
use super::*;
use batch::Batch;
use copy::Shape;
use engine::encoding::Charset;
use sql::CopyStatement;
use std::collections::BTreeMap;
use std::sync::Arc;
use types::Type;

/// About as many bytes of the data are prepared by one thread at a time.
pub(super) const JOB: usize = 1 << 20;
/// How many jobs wait before new ones are left for later.
const WAITING: usize = 16;
/// What the rows are made with.
struct Basis {
    spec: CopyStatement,
    plan: engine::Plan,
    set: Option<Charset>,
    clock: types::Clock,
    /// What ends a line, as far as the data shows yet.
    end: u8,
}

/// Whole pieces of the data, one after the other.
struct Job {
    data: Arc<Vec<u8>>,
    part: std::ops::Range<usize>,
    pieces: usize,
}

/// Rows of whole pieces.
pub(super) struct Prepared {
    pub pieces: usize,
    pub lines: usize,
    pub ready: engine::Ready,
}

/// The rows prepared for a COPY, by the number of their first piece.
pub(super) struct Rows {
    basis: Arc<Basis>,
    made: BTreeMap<usize, Arc<Prepared>>,
    _held: engine::Held,
}

impl Rows {
    /// Whether the table is still the one that they were made for.
    pub fn fit(&self, shape: &Shape) -> bool {
        self.basis.end == shape.end && shape.maker.is_some_and(|maker| self.basis.plan.same(&shape.fields, maker))
    }

    pub fn at(&self, piece: usize) -> Option<&Arc<Prepared>> { self.made.get(&piece) }

    pub fn take(&mut self, piece: usize) -> Option<Arc<Prepared>> { self.made.remove(&piece) }
}

/// Threads that prepare rows while others arrive.
pub(super) struct Forerun {
    bench: engine::Early<Job, Prepared>,
    basis: Arc<Basis>,
    held: engine::Held,
}

/// Whether a value of the type means the same at any time. `now` and its like
/// don't, and the clock says which offset a time without a date has.
pub(super) fn timeless(ty: Type, text: &str) -> bool {
    match ty.element().unwrap_or(ty) {
        Type::Timetz => false,
        Type::Date | Type::Time | Type::Timestamp | Type::Timestamptz | Type::DateRange | Type::TsRange | Type::TstzRange
            | Type::DateMulti | Type::TsMulti | Type::TstzMulti => !text.bytes().any(|b| b.is_ascii_alphabetic() && b != b'T'),
        _ => true,
    }
}

impl Forerun {
    /// Threads for this COPY, or `None` if its rows need more than their text.
    pub fn new(batch: &mut Batch, spec: &CopyStatement, crlf: bool) -> Result<Option<Forerun>, SqlError> {
        let (table, list) = copy::source(spec)?;
        let set = encoding::charset(&batch.settings);
        let engine = batch.acquired()?;
        let Some(plan) = engine.copy_early(table, list, spec)? else { return Ok(None) };
        let basis = Arc::new(Basis { spec: spec.clone(), plan, set, clock: engine.clock()?, end: if crlf { b'\r' } else { b'\n' } });
        let with = basis.clone();
        let bench = engine.early(Box::new(move |job: Job| {
            let shape = Shape { spec: &with.spec, fields: with.plan.fields.clone(), maker: Some(&with.plan.maker), set: with.set,
                clock: with.clock, end: with.end, early: true };
            let (ready, lines) = shape.ready(&with.plan.maker, job.data.get(job.part)?, false)?;
            Some(Prepared { pieces: job.pieces, lines, ready })
        }));
        Ok(Some(Forerun { bench, basis, held: engine::Held::default() }))
    }

    /// Prepare some of these pieces, of which `data` has one after the other
    /// and the first is the `first` of the COPY.
    pub fn put(&mut self, data: &Arc<Vec<u8>>, first: usize, sizes: &[usize], crlf: bool) {
        // The rows so far may have been counted wrong.
        if crlf != (self.basis.end == b'\r') { return; }
        let mut at = 0usize;
        let mut n = first;
        let mut left = sizes;
        while !left.is_empty() {
            let (pieces, size) = group(left, n);
            let part = at..at.saturating_add(size);
            // The first piece shows how much room rows take.
            if n != 0 && self.bench.waiting() < WAITING && self.held.more(size) {
                self.bench.put(n, Job { data: data.clone(), part: part.clone(), pieces });
            }
            at = part.end;
            n = n.saturating_add(pieces);
            left = left.get(pieces..).unwrap_or(&[]);
        }
    }

    /// What is prepared, once all of the data is here.
    pub fn finish(self) -> Rows {
        let Forerun { bench, basis, held } = self;
        let made = bench.finish().into_iter().map(|(n, made)| (n, Arc::new(made))).collect();
        Rows { basis, made, _held: held }
    }
}

/// How many of the next pieces go together, and their size. The first of a
/// COPY goes by itself: it may be a header.
pub(super) fn group(sizes: &[usize], first: usize) -> (usize, usize) {
    let (mut pieces, mut size) = (0usize, 0usize);
    for more in sizes {
        pieces = pieces.saturating_add(1);
        size = size.saturating_add(*more);
        if size >= JOB || first == 0 { break; }
    }
    (pieces, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_cover_all_pieces() {
        let sizes: Vec<usize> = (0..200).map(|n| n * 1000).collect();
        let mut n = 0;
        while n < sizes.len() {
            let (pieces, size) = group(&sizes[n..], n);
            assert!(pieces > 0 && size == sizes[n..n + pieces].iter().sum::<usize>());
            assert!(n != 0 || pieces == 1);
            assert!(n == 0 || size >= JOB || n + pieces == sizes.len());
            n += pieces;
        }
        assert!(group(&[], 3) == (0, 0));
    }

    #[test]
    fn the_clock_counts_for_some_values() {
        for text in ["now", "today", "NOW", "epoch"] { assert!(!timeless(Type::Timestamp, text) && !timeless(Type::Date, text)); }
        assert!(timeless(Type::Timestamptz, "2024-02-03T04:05:06+01") && timeless(Type::Date, "2024-02-03"));
        assert!(!timeless(Type::TstzRange, "[now,infinity)") && timeless(Type::DateMulti, "{[2024-02-03,2024-03-04)}"));
        assert!(!timeless(Type::Timetz, "04:05:06") && timeless(Type::Text, "now") && timeless(Type::Int4, "x"));
    }
}
