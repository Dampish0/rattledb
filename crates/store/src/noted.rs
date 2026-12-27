//! What a long run of new rows or index entries tells the image: leaves that
//! only have to be hung in, not an edit for each. The rows are copied to them
//! here, by several threads, and not by the one that makes the image while
//! all other writers wait for it.
use super::*;
use crate::leaves::{cut, Cut, Fresh, Pair, PairEntry, Row, RowEntry};
use btree::NewPair;

/// Fewer rows or pairs than this are noted one by one.
const LEAST: usize = 1000;
/// How many are worth another thread.
pub(crate) const SHARE: usize = 2048;
/// How many a leaf gets that is cut from a long run. A share is a multiple of
/// it, so that only the last leaf of a run is a small one.
const LEAF: usize = 96;

/// What a thread does to its share of the work.
pub(crate) struct Part<J,M> {
    job: Option<J>,
    pub made: Option<M>,
}

impl<J,M> Part<J,M> {
    pub(crate) fn of(job: J) -> Part<J,M> { Part { job: Some(job), made: None } }

    fn run(&mut self, make: fn(J) -> M) { if let Some(job) = self.job.take() { self.made = Some(make(job)); } }
}

/// `make` for each of these, all but one in a thread of its own.
pub(crate) fn spread<J: Send, M: Send>(parts: &mut [Part<J,M>], make: fn(J) -> M) {
    std::thread::scope(|s| {
        let mut rest = parts.iter_mut();
        let own = rest.next();
        for part in rest {
            // What a thread that can't be had leaves out is done below.
            let _ = std::thread::Builder::new().spawn_scoped(s, move || part.run(make));
        }
        if let Some(part) = own { part.run(make); }
    });
    for part in parts { part.run(make); }
}

/// How many of `all` one thread gets if up to `helpers` more take part.
fn share(helpers: usize, all: usize) -> usize {
    let shares = helpers.min(all / SHARE).saturating_add(1);
    all.div_ceil(shares).max(1).div_ceil(LEAF).saturating_mul(LEAF)
}

/// `rows` are in the order of their places.
fn cut_rows(rows: Vec<(Tid,Arc<Vec<u8>>)>) -> Vec<Cut<RowEntry>> {
    // The image numbers them.
    let mut new: Vec<Row> = Vec::with_capacity(rows.len());
    for (tid,row) in rows { new.push((tid,(0,0,row))); }
    cut(new)
}

/// Leaves for these pairs, and whether they are in the order of the image, the
/// one that follows them included.
fn cut_pairs((pairs,next): (&[NewPair],Option<&NewPair>)) -> Result<Option<Vec<Cut<PairEntry>>>,SqlError> {
    let mut new: Vec<Pair> = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let (key,tid) = pair.parts()?;
        if new.last().is_some_and(|((k,t),_)| (k.as_slice(),*t) >= (key,tid)) { return Ok(None); }
        new.push(((key.to_vec(),tid),()));
    }
    if let (Some(((k,t),_)),Some(next)) = (new.last(),next) {
        if (k.as_slice(),*t) >= next.parts()? { return Ok(None); }
    }
    Ok(Some(cut(new)))
}

/// Leaves for rows in rising order.
pub(crate) fn rows_cut(helpers: usize, rows: Vec<(Tid,Arc<Vec<u8>>)>) -> Vec<Cut<RowEntry>> {
    let size = share(helpers,rows.len());
    let mut parts = Vec::new();
    let mut left = rows.into_iter();
    loop {
        let some: Vec<_> = left.by_ref().take(size).collect();
        if some.is_empty() { break; }
        parts.push(Part::of(some));
    }
    spread(&mut parts,cut_rows);
    let mut all = Vec::new();
    for part in parts { all.extend(part.made.unwrap_or_default()); }
    all
}

impl Txn {
    /// Note new rows of a table, which went to these places.
    pub(crate) fn note_rows(&mut self, rel: u32, tids: &[Tid], rows: Vec<Arc<Vec<u8>>>) {
        if self.journal.limit == 0 || self.journal.overflowed() { return; }
        if rows.len() < LEAST {
            for (tid,row) in tids.iter().zip(rows) { self.journal.push(Edit::Row(rel,None,Some((*tid,row)))); }
            return;
        }
        let mut size = 0usize;
        let mut new = Vec::with_capacity(rows.len());
        for (tid,row) in tids.iter().zip(rows) {
            size = size.saturating_add(row.len());
            new.push((*tid,row));
        }
        // The first ones may have gone to pages with room, in any order.
        if !new.is_sorted_by(|a,b| a.0 < b.0) { new.sort_unstable_by_key(|r| r.0); }
        let count = new.len();
        let fresh = Fresh { rows: rows_cut(self.helpers,new), pairs: Vec::new() };
        self.journal.load(rel,fresh,count,size);
    }

    /// Note new pairs of an index, in its order.
    pub(crate) fn note_pairs(&mut self, index: u32, pairs: &[NewPair]) -> Result<(),SqlError> {
        if self.journal.limit == 0 || self.journal.overflowed() { return Ok(()); }
        if pairs.len() >= LEAST {
            let size = share(self.helpers,pairs.len());
            let mut parts = Vec::new();
            let mut left = pairs;
            while !left.is_empty() {
                let (some,rest) = left.split_at_checked(size.min(left.len())).ok_or_else(corrupt)?;
                parts.push(Part::of((some,rest.first())));
                left = rest;
            }
            spread(&mut parts,cut_pairs);
            let mut all = Vec::new();
            let mut ordered = true;
            for part in parts {
                match part.made.ok_or_else(corrupt)?? { Some(made) => all.extend(made), None => ordered = false }
            }
            if ordered {
                let mut size = 0usize;
                for pair in pairs { size = size.saturating_add(pair.parts()?.0.len()); }
                self.journal.load(index,Fresh { rows: Vec::new(), pairs: vec![(index,all)] },pairs.len(),size);
                return Ok(());
            }
        }
        for pair in pairs {
            let (key,tid) = pair.parts()?;
            self.journal.push(Edit::Pair(index,key.to_vec(),tid,true));
        }
        Ok(())
    }
}
