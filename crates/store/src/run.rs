//! Many new rows of one table at once, as COPY and INSERT … SELECT make them.
//! A private set that holds such a run is installed page by page: the rows
//! first, then the pairs of each index in the order of the index. Every
//! page is logged once and carries one undo record. A statement on the
//! serialized path that gathers its rows writes them the same way.
use super::*;
use crate::images::{Making, Target};
use crate::private::Change;
use crate::recovery;
use crate::txn::{heap, KeySource, Step};
use btree::NewPair;
use storage::{heap_page, ops, Page, PageOp, Part, RunLog};
use types::Value;
use wal::{PageFrame, Record};

/// Fewer new rows than this go in one by one.
pub(crate) const RUN: usize = 32;
/// The most rows or pairs that go in under one hold of the state lock.
const TOGETHER: usize = 16_384;
/// How many bytes of keys one undo record may take, well below a record's
/// limit.
const KEYS: usize = 1 << 20;

/// An empty index gets at least so many pairs at once by being built.
const BUILD: usize = 1000;
/// An index is written again as a whole if it has less than one pair for so
/// many new ones.
pub(crate) const FEW: usize = 8;
/// How many new pages are worth another thread.
const SHARE: usize = 24;

/// A new pair, and its key's values.
pub(super) type Pair = (NewPair, Tid, Arc<Vec<Value>>);

/// Where the rows of a private set are in the store.
#[derive(Default)]
pub struct Moved {
    each: BTreeMap<(u32, Tid), Tid>,
    /// Rows that went in together, in the order of their names.
    pub(crate) runs: Vec<Together>,
    /// Indexes that have a new file with all that the set does to them.
    pub(crate) laid: std::collections::BTreeSet<u32>,
}

#[derive(Clone)]
pub(crate) struct Together {
    pub rel: u32,
    pub names: Vec<Tid>,
    pub tids: Vec<Tid>,
}

impl Together {
    /// The names mostly follow each other without gaps.
    pub(crate) fn find(&self, name: Tid) -> Option<Tid> {
        let guess = name.0.checked_sub(self.names.first()?.0)? as usize;
        let at = if self.names.get(guess) == Some(&name) { guess } else { self.names.binary_search(&name).ok()? };
        self.tids.get(at).copied()
    }
}

impl Moved {
    pub(crate) fn note(&mut self, rel: u32, name: Tid, tid: Tid) { self.each.insert((rel, name), tid); }

    /// The table has a new file, and none of the rows that it had.
    pub(crate) fn forget(&mut self, rel: u32) {
        self.each.retain(|(r, _), _| *r != rel);
        self.runs.retain(|r| r.rel != rel);
    }

    /// Whether it has any row of this table.
    pub(crate) fn any(&self, rel: u32) -> bool {
        self.runs.iter().any(|r| r.rel == rel) || self.each.range((rel, (0, 0))..).next().map_or(false, |((r, _), _)| *r == rel)
    }

    /// The address of a row, if it isn't the one that the set knows.
    pub fn find(&self, rel: u32, name: Tid) -> Option<Tid> {
        if let Some(tid) = self.each.get(&(rel, name)) { return Some(*tid); }
        // Names rise from run to run, too.
        let after = self.runs.partition_point(|r| r.names.first().map_or(true, |first| *first <= name));
        self.runs.get(after.checked_sub(1)?).filter(|r| r.rel == rel)?.find(name)
    }
}

/// Logs what a run of inserts does to the pages of a heap: for each page how
/// to take it back, then the page.
pub(crate) struct Records<'a> {
    pub tx: &'a mut Txn,
    pub db: &'a Shared,
    pub state: &'a mut State,
    pub phys: u32,
    /// Something is in the log, so a failure can't be undone by forgetting.
    pub logged: bool,
}

impl Records<'_> {
    fn undo(&mut self, n: u32, slots: u16, used: &[u16]) -> Result<(), SqlError> {
        let before = recovery::Before::run(self.phys, n, slots, used);
        let prev = self.tx.last;
        let (start, end) = self.db.wal.append_at(&Record::new(self.tx.xid, prev, before.logical()))?;
        self.tx.last = end;
        self.tx.steps.push(Step::page(start, prev, before));
        self.tx.told(self.state)?;
        self.logged = true;
        Ok(())
    }

    /// Log a new page. Where its record ends.
    pub(crate) fn page(&mut self, n: u32, frame: &PageFrame) -> Result<u64, SqlError> {
        self.undo(n, 0, &[])?;
        let end = self.db.wal.append_page(frame)?;
        self.state.dirty.entry((self.phys, n)).or_insert(end);
        Ok(end)
    }
}

impl RunLog for Records<'_> {
    fn filled(&mut self, n: u32, slots: u16, used: &[u16], op: &PageOp) -> Result<u64, SqlError> {
        self.undo(n, slots, used)?;
        let end = self.db.wal.append(&self.db.page_change(self.phys, n, op))?;
        self.state.dirty.entry((self.phys, n)).or_insert(end);
        Ok(end)
    }

    fn added(&mut self, first: u32, parts: &[Part<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError> {
        let mut pages = Vec::with_capacity(parts.len());
        let work: Vec<(u32, Part<'_>)> = (first..).zip(parts.iter().copied()).collect();
        let all = build(self.db.making(self.tx.helpers), self.phys, &work, built);
        for (n, made) in (first..).zip(all) {
            let (image, frame) = made?;
            let end = self.page(n, &frame)?;
            pages.push((image, end));
        }
        Ok(pages)
    }
}

/// A new page and its log record.
pub(crate) type Built = Result<(Box<Page>, PageFrame), SqlError>;

pub(crate) fn built(to: Target, job: &(u32, Part<'_>)) -> Built {
    let image = heap_page::filled(job.1)?;
    let frame = to.frame(job.0, ops::IMAGE, &image)?;
    Ok((image, frame))
}

fn share<A: Copy, J, T>(to: A, jobs: &[J], make: fn(A, &J) -> T, slots: &mut [Option<T>]) {
    for (job, slot) in jobs.iter().zip(slots) { *slot = Some(make(to, job)); }
}

/// Make new pages of a file, one for each job. Most of the work is their
/// checksums, and packing them, so the helpers take a share each.
pub(crate) fn build<J: Sync, T: Send>(with: Making, file: u32, work: &[J], make: fn(Target, &J) -> T) -> Vec<T> {
    divided(with.helpers, SHARE, Target { file, packs: with.packs }, work, make)
}

/// The same for any work, of which `least` jobs are worth another thread.
/// All of them are told `to`.
pub(crate) fn divided<A: Copy + Send, J: Sync, T: Send>(helpers: usize, least: usize, to: A, work: &[J], make: fn(A, &J) -> T) -> Vec<T> {
    let shares = helpers.min(work.len() / least.max(1)).saturating_add(1);
    let size = work.len().div_ceil(shares).max(1);
    let mut made: Vec<Option<T>> = Vec::with_capacity(work.len());
    for _ in work { made.push(None); }
    std::thread::scope(|s| {
        let mut shares = work.chunks(size).zip(made.chunks_mut(size));
        let own = shares.next();
        for (jobs, slots) in shares {
            // What a thread that can't be had leaves out is done below.
            let _ = std::thread::Builder::new().spawn_scoped(s, move || share(to, jobs, make, slots));
        }
        if let Some((jobs, slots)) = own { share(to, jobs, make, slots); }
    });
    work.iter().zip(made).map(|(job, slot)| slot.unwrap_or_else(|| make(to, job))).collect()
}

/// The run of new rows, with their pairs, that starts at `n` and ends before
/// `until`: how many rows it has, and where it ends.
pub(crate) fn run_at(log: &[Change], edits: &[(CommandId, Edit)], n: usize, until: usize) -> (usize, usize) {
    let (Some(Change::Row(table, first, true, Some(_))), Some((command, _))) = (log.get(n), edits.get(n)) else {
        return (0, n.saturating_add(1));
    };
    let mut last = first.0;
    let mut rows = 0usize;
    let mut end = n;
    while end < until {
        let (Some(change), Some((c, _))) = (log.get(end), edits.get(end)) else { break; };
        if c != command { break; }
        match change {
            // A row that needs several tuples goes in by itself. The stamp
            // may still add four bytes.
            Change::Row(rel, tid, true, Some(bytes)) if rel == table
                && bytes.len().saturating_add(4) <= storage::heap_page::MAX_TUPLE_SIZE => {
                rows = rows.saturating_add(1);
                last = tid.0;
            }
            // New rows are numbered in the order of the log.
            Change::Pair(rel, _, tid, _, true) if rel == table
                && tid.1 == u16::MAX && tid.0 >= first.0 && tid.0 <= last => {}
            _ => break,
        }
        end = end.saturating_add(1);
    }
    (rows, end.max(n.saturating_add(1)))
}

impl Txn {
    /// Apply what `run_at` found.
    pub(crate) fn apply_run(&mut self, moved: &mut Moved, log: &[Change], edits: &[(CommandId, Edit)])
        -> Result<(), SqlError> {
        let mut table = 0;
        let mut names = Vec::new();
        let mut rows = Vec::new();
        let mut pairs: BTreeMap<u32, Vec<(&Vec<u8>, Tid, &Arc<Vec<Value>>)>> = BTreeMap::new();
        for (change, (_, edit)) in log.iter().zip(edits) {
            match (change, edit) {
                (Change::Row(rel, tid, true, Some(bytes)), _) => {
                    table = *rel;
                    names.push(*tid);
                    rows.push(bytes.clone());
                }
                (Change::Pair(_, index, tid, key, true), Edit::Pair(_, bytes, ..)) =>
                    pairs.entry(*index).or_default().push((bytes, *tid, key)),
                _ => return Err(corrupt()),
            }
        }
        let tids = self.insert_run(table, rows)?;
        if tids.len() != names.len() { return Err(corrupt()); }
        let run = Together { rel: table, names, tids };
        for (index, keys) in pairs {
            let unique = self.tree(index)?.1.specification().unique;
            let mut new = Vec::with_capacity(keys.len());
            for (bytes, name, values) in keys {
                let tid = run.find(name).ok_or_else(corrupt)?;
                new.push((NewPair::copied(bytes, tid, unique && !values.iter().any(|v| v.is_null())), tid, values.clone()));
            }
            if !self.pair_run(index, new)? { return Err(corrupt()); }
        }
        moved.runs.push(run);
        Ok(())
    }

    /// Put encoded rows into a table, none too long for a page.
    pub(super) fn insert_run(&mut self, rel: u32, rows: Vec<Arc<Vec<u8>>>) -> Result<Vec<Tid>, SqlError> {
        let xmin = self.row_xid()?;
        let mut tids = Vec::with_capacity(rows.len());
        let number = self.last_fill(rel)?;
        let mut left = rows.into_iter();
        loop {
            let mut new = Vec::with_capacity(left.len().min(TOGETHER));
            let kept = self.private.kept.contains(&rel);
            for row in left.by_ref().take(TOGETHER) { new.push(codec::numbered(&if kept { row } else { codec::restamp(&row, xmin)? }, number)?); }
            if new.is_empty() { return Ok(tids); }
            let found = self.put_run(rel, &new)?;
            self.note_rows(rel, &found, new);
            tids.extend(found);
        }
    }

    /// The part of it that the store does.
    fn put_run(&mut self, rel: u32, rows: &[Arc<Vec<u8>>]) -> Result<Vec<Tid>, SqlError> {
        let bytes: Vec<&[u8]> = rows.iter().map(|r| r.as_slice()).collect();
        let db = self.shared()?;
        let mut s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        if phys == SYSTEM { return Err(corrupt()); }
        let table = heap(&s, phys)?;
        let mut log = Records { tx: self, db: &db, state: &mut s, phys, logged: false };
        let result = table.insert_run(&bytes, &mut log);
        let logged = log.logged;
        s.active = Some((self.xid, self.last));
        if result.is_err() && logged { self.failed = true; }
        result
    }

    /// Add pairs to an index. False if one can't be added.
    pub(super) fn pair_run(&mut self, rel: u32, mut new: Vec<Pair>) -> Result<bool, SqlError> {
        new.sort_by(|a, b| a.0.bytes().cmp(b.0.bytes()));
        let (phys, tree) = self.tree(rel)?;
        let new = Sorted::new(phys, tree.specification(), new)?;
        self.pair_sorted(rel, new, None, true)
    }

    /// The same for pairs in the order of the index. `ahead` has leaves for
    /// them if it was to be written as a whole. Without `journal` the
    /// caller tells the image about them.
    pub(crate) fn pair_sorted(&mut self, rel: u32, run: Sorted, ahead: Option<crate::index::Ahead>, journal: bool)
        -> Result<bool, SqlError> {
        if !run.distinct { return Ok(false); }
        let (_, tree) = self.tree(rel)?;
        // An index that has few pairs beside so many new ones is written as a
        // whole, after the records that say how to take the pairs back. Until
        // its last page is there, the index has none of them, and taking back
        // a missing pair is harmless.
        let few = run.pairs.len() / FEW;
        let whole = run.pairs.len() >= BUILD && (ahead.is_some() || tree.room_to_fill(few)?.is_some());
        let db = self.shared()?;
        let mut left = run.pairs.as_slice();
        let mut counts = Vec::with_capacity(run.parts.len());
        for Portion { count, undo, from } in run.parts {
            let (pairs, rest) = left.split_at_checked(count).ok_or_else(corrupt)?;
            left = rest;
            let mut s = db.lock()?;
            let prev = self.last;
            let record = Record::new(self.xid, prev, Kind::Logical { payload: undo });
            let (start, end) = db.wal.append_at(&record)?;
            let Kind::Logical { payload: undo } = record.kind else { return Err(corrupt()); };
            self.last = end;
            self.steps.push(Step::pairs(start, prev, Arc::new(undo), from));
            self.told(&s)?;
            s.active = Some((self.xid, self.last));
            if !whole && !tree.insert_run(pairs, &mut |r, n, op| crate::index::append(&db, &mut s, r, n, op))? { return Ok(false); }
            counts.push(count);
        }
        if journal { self.note_pairs(rel, &run.pairs)?; }
        if whole {
            let mut s = db.lock()?;
            let helpers = self.helpers;
            let mut ready = crate::index::ReadyLeaves::new();
            if let Some(crate::index::Ahead { first, old, mut leaves, frames }) = ahead {
                let building = crate::index::Building { db: &db, state: &mut s, helpers, ready: Default::default(), check: &mut || Ok(()) };
                let mut pages = crate::index::Logging { building, frames: frames.into_iter() };
                if tree.refill(first, &old, &mut leaves, &mut pages)? { return Ok(true); }
                // Others have written to it. Some of the leaves may still be right.
                for (made, frame) in leaves.into_iter().zip(pages.frames) { ready.push_back((made.block(), Ok((made.into_page(), frame)))); }
            }
            if tree.room_to_fill(few)?.is_some() {
                return tree.fill(&run.pairs, few, &mut crate::index::Building { db: &db, state: &mut s, helpers, ready, check: &mut || Ok(()) });
            }
            let mut left = run.pairs.as_slice();
            for count in counts {
                let (pairs, rest) = left.split_at_checked(count).ok_or_else(corrupt)?;
                left = rest;
                if !tree.insert_run(pairs, &mut |r, n, op| crate::index::append(&db, &mut s, r, n, op))? { return Ok(false); }
            }
        }
        Ok(true)
    }
}

/// Pairs in the order of an index, with the records that say how to take them
/// back. Making it needs no lock.
pub(crate) struct Sorted {
    pairs: Vec<NewPair>,
    parts: Vec<Portion>,
    /// Whether they can all be in the index.
    distinct: bool,
}

/// How many of these pairs one undo record takes.
fn portion(left: &[NewPair]) -> usize {
    let mut size = 0usize;
    left.iter().take(TOGETHER).take_while(|p| {
        size = size.saturating_add(p.bytes().len()).saturating_add(2);
        size <= KEYS
    }).count().max(1)
}

/// The pairs that one record has.
struct Portion {
    count: usize,
    undo: Vec<u8>,
    from: KeySource,
}

impl Portion {
    /// The same for rows that are somewhere else.
    fn moved(self, find: &dyn Fn(Tid) -> Result<Tid, SqlError>) -> Result<KeySource, SqlError> {
        Ok(match self.from {
            KeySource::Rows(columns) => KeySource::Rows(columns),
            KeySource::Each(all) => {
                let mut new = Vec::with_capacity(all.len());
                for (tid, values) in all { new.push((find(tid)?, values)); }
                KeySource::Each(new)
            }
        })
    }
}

impl Sorted {
    /// Of pairs in order that have their undo records already.
    pub(crate) fn of(made: Vec<crate::bulk::Placed>) -> Result<Sorted, SqlError> {
        let mut pairs = Vec::with_capacity(made.iter().fold(0usize, |n, m| n.saturating_add(m.0.len())));
        let mut parts = Vec::with_capacity(made.len());
        for (some, undo, from) in made {
            parts.push(Portion { count: some.len(), undo, from });
            pairs.extend(some);
        }
        let distinct = btree::distinct(&pairs)?;
        Ok(Sorted { pairs, parts, distinct })
    }

    /// The same pairs in the order of the index, if the addresses of their
    /// rows don't rise as they were expected to.
    pub(crate) fn again(self, phys: u32, spec: &btree::Spec, columns: &Arc<Vec<usize>>) -> Result<Sorted, SqlError> {
        let mut pairs = self.pairs;
        pairs.sort_by(|a, b| a.bytes().cmp(b.bytes()));
        let mut parts = Vec::new();
        let mut left = pairs.as_slice();
        while !left.is_empty() {
            let count = portion(left);
            let (some, rest) = left.split_at_checked(count).ok_or_else(corrupt)?;
            left = rest;
            let undo = crate::index::run(phys, spec, some.iter().map(|p| p.bytes()))?;
            parts.push(Portion { count, undo, from: KeySource::Rows(columns.clone()) });
        }
        let distinct = btree::distinct(&pairs)?;
        Ok(Sorted { pairs, parts, distinct })
    }

    /// The same pairs for rows that are where `find` says, in the same order.
    pub(crate) fn moved(self, phys: u32, spec: &btree::Spec, find: &dyn Fn(Tid) -> Result<Tid, SqlError>) -> Result<Sorted, SqlError> {
        let mut pairs = Vec::with_capacity(self.pairs.len());
        for pair in self.pairs {
            let to = find(pair.parts()?.1)?;
            pairs.push(pair.moved(to));
        }
        let mut parts = Vec::with_capacity(self.parts.len());
        let mut left = pairs.as_slice();
        for part in self.parts {
            let count = part.count;
            let (some, rest) = left.split_at_checked(count).ok_or_else(corrupt)?;
            left = rest;
            let undo = crate::index::run(phys, spec, some.iter().map(|p| p.bytes()))?;
            parts.push(Portion { count, undo, from: part.moved(find)? });
        }
        Ok(Sorted { pairs, parts, distinct: self.distinct })
    }

    pub(crate) fn new(phys: u32, spec: &btree::Spec, run: Vec<Pair>) -> Result<Sorted, SqlError> {
        let mut all = Vec::with_capacity(run.len());
        let mut from = Vec::with_capacity(run.len());
        for (p, tid, values) in run {
            all.push(p);
            from.push((tid, values));
        }
        let mut parts = Vec::new();
        let mut from = from.into_iter();
        let mut left = all.as_slice();
        while !left.is_empty() {
            let count = portion(left);
            let (some, rest) = left.split_at_checked(count).ok_or_else(corrupt)?;
            left = rest;
            let undo = crate::index::run(phys, spec, some.iter().map(|p| p.bytes()))?;
            parts.push(Portion { count, undo, from: KeySource::Each(from.by_ref().take(count).collect()) });
        }
        let distinct = btree::distinct(&all)?;
        Ok(Sorted { pairs: all, parts, distinct })
    }

    pub(crate) fn pairs(&self) -> &[NewPair] { &self.pairs }
}
