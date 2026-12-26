//! Many new rows of one table at once, as COPY and INSERT … SELECT make them.
//! A private set that holds such a run is installed page by page: the rows
//! first, then the pairs of each index in the order of the index. Every
//! page is logged once and carries one undo record. A statement on the
//! serialized path that gathers its rows writes them the same way.
use super::*;
use crate::private::Change;
use crate::recovery;
use crate::txn::{heap, Step};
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
/// How many new pages are worth another thread.
const SHARE: usize = 24;

/// A new pair, and its key's values.
pub(super) type Pair = (NewPair, Tid, Arc<Vec<Value>>);

/// Where the rows of a private set are in the store.
#[derive(Default)]
pub(crate) struct Moved {
    each: BTreeMap<(u32, Tid), Tid>,
    /// Rows that went in together, in the order of their names.
    runs: Vec<Together>,
}

struct Together {
    rel: u32,
    names: Vec<Tid>,
    tids: Vec<Tid>,
}

impl Together {
    /// The names mostly follow each other without gaps.
    fn find(&self, name: Tid) -> Option<Tid> {
        let guess = name.0.checked_sub(self.names.first()?.0)? as usize;
        let at = if self.names.get(guess) == Some(&name) { guess } else { self.names.binary_search(&name).ok()? };
        self.tids.get(at).copied()
    }
}

impl Moved {
    pub(crate) fn note(&mut self, rel: u32, name: Tid, tid: Tid) { self.each.insert((rel, name), tid); }

    /// Whether it has any row of this table.
    pub(crate) fn any(&self, rel: u32) -> bool {
        self.runs.iter().any(|r| r.rel == rel) || self.each.range((rel, (0, 0))..).next().map_or(false, |((r, _), _)| *r == rel)
    }

    /// The address of a row, if it isn't the one that the set knows.
    pub(crate) fn find(&self, rel: u32, name: Tid) -> Option<Tid> {
        if let Some(tid) = self.each.get(&(rel, name)) { return Some(*tid); }
        // Names rise from run to run, too.
        let after = self.runs.partition_point(|r| r.names.first().map_or(true, |first| *first <= name));
        self.runs.get(after.checked_sub(1)?).filter(|r| r.rel == rel)?.find(name)
    }
}

/// Logs what a run of inserts does to the pages of a heap: for each page how
/// to take it back, then the page.
struct Records<'a> {
    tx: &'a mut Txn,
    db: &'a Shared,
    state: &'a mut State,
    phys: u32,
    /// Something is in the log, so a failure can't be undone by forgetting.
    logged: bool,
}

impl Records<'_> {
    fn undo(&mut self, n: u32, slots: u16, used: &[u16]) -> Result<(), SqlError> {
        let before = recovery::Before::run(self.phys, n, slots, used);
        let prev = self.tx.last;
        let (start, end) = self.db.wal.append_at(&Record::new(self.tx.xid, prev, before.logical()))?;
        self.tx.last = end;
        self.tx.steps.push(Step::page(start, prev, before));
        self.logged = true;
        Ok(())
    }
}

impl RunLog for Records<'_> {
    fn filled(&mut self, n: u32, slots: u16, used: &[u16], op: &PageOp) -> Result<u64, SqlError> {
        self.undo(n, slots, used)?;
        let end = self.db.wal.append(&Record::new(0, 0, recovery::page_record(self.phys, n, op)))?;
        self.state.dirty.entry((self.phys, n)).or_insert(end);
        Ok(end)
    }

    fn added(&mut self, first: u32, parts: &[Part<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError> {
        let mut pages = Vec::with_capacity(parts.len());
        let work: Vec<(u32, Part<'_>)> = (first..).zip(parts.iter().copied()).collect();
        let all = build(self.tx.helpers, self.phys, &work, built);
        for (n, made) in (first..).zip(all) {
            let (image, frame) = made?;
            self.undo(n, 0, &[])?;
            let end = self.db.wal.append_page(&frame)?;
            self.state.dirty.entry((self.phys, n)).or_insert(end);
            pages.push((image, end));
        }
        Ok(pages)
    }
}

/// A new page and its log record.
pub(crate) type Built = Result<(Box<Page>, PageFrame), SqlError>;

fn built(phys: u32, job: &(u32, Part<'_>)) -> Built {
    let image = heap_page::filled(job.1)?;
    let frame = PageFrame::new(phys, job.0, ops::IMAGE, image.as_slice())?;
    Ok((image, frame))
}

fn share<J>(phys: u32, jobs: &[J], make: fn(u32, &J) -> Built, slots: &mut [Option<Built>]) {
    for (job, slot) in jobs.iter().zip(slots) { *slot = Some(make(phys, job)); }
}

/// Make new pages of a file, one for each job. Most of the work is their
/// checksums, so up to `helpers` threads take a share each.
pub(crate) fn build<J: Sync>(helpers: usize, phys: u32, work: &[J], make: fn(u32, &J) -> Built) -> Vec<Built> {
    let shares = helpers.min(work.len() / SHARE).saturating_add(1);
    let size = work.len().div_ceil(shares).max(1);
    let mut made: Vec<Option<Built>> = Vec::with_capacity(work.len());
    for _ in work { made.push(None); }
    std::thread::scope(|s| {
        let mut shares = work.chunks(size).zip(made.chunks_mut(size));
        let own = shares.next();
        for (jobs, slots) in shares {
            // What a thread that can't be had leaves out is done below.
            let _ = std::thread::Builder::new().spawn_scoped(s, move || share(phys, jobs, make, slots));
        }
        if let Some((jobs, slots)) = own { share(phys, jobs, make, slots); }
    });
    work.iter().zip(made).map(|(job, slot)| slot.unwrap_or_else(|| make(phys, job))).collect()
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
        let tids = self.insert_run(table, &rows)?;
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
    pub(super) fn insert_run(&mut self, rel: u32, rows: &[Arc<Vec<u8>>]) -> Result<Vec<Tid>, SqlError> {
        let xmin = self.row_xid()?;
        let mut tids = Vec::with_capacity(rows.len());
        for part in rows.chunks(TOGETHER) {
            let mut new = Vec::with_capacity(part.len());
            for row in part { new.push(codec::restamp(row, xmin)?); }
            let bytes: Vec<&[u8]> = new.iter().map(|r| r.as_slice()).collect();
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
            let found = result?;
            if self.journal.limit != 0 {
                for (tid, row) in found.iter().zip(new) { self.journal.push(Edit::Row(rel, None, Some((*tid, row)))); }
            }
            tids.extend(found);
        }
        Ok(tids)
    }

    /// Add pairs to an index. False if one can't be added.
    pub(super) fn pair_run(&mut self, rel: u32, new: Vec<Pair>) -> Result<bool, SqlError> {
        let (phys, tree) = self.tree(rel)?;
        let spec = tree.specification();
        let mut run = new;
        run.sort_by(|a, b| a.0.bytes().cmp(b.0.bytes()));
        // The pages of a new index are written once, after the records that
        // say how to take the pairs back. Until the last page is there, the
        // index has none of them, and taking back a missing pair is harmless.
        let mut whole = if run.len() >= BUILD && tree.is_new()? { Some(Vec::with_capacity(run.len())) } else { None };
        let mut left = run.into_iter().peekable();
        while left.peek().is_some() {
            let mut size = 0usize;
            let mut pairs = Vec::new();
            let mut from = Vec::new();
            while let Some((p, _, _)) = left.peek() {
                size = size.saturating_add(p.bytes().len()).saturating_add(2);
                if !pairs.is_empty() && (size > KEYS || pairs.len() >= TOGETHER) { break; }
                let Some((p, tid, values)) = left.next() else { break; };
                from.push((tid, values));
                pairs.push(p);
            }
            let undo = crate::index::run(phys, spec, pairs.iter().map(|p| p.bytes()))?;
            let db = self.shared()?;
            let mut s = db.lock()?;
            let prev = self.last;
            let (start, end) = db.wal.append_at(&Record::new(self.xid, prev, Kind::Logical { payload: undo.clone() }))?;
            self.last = end;
            self.steps.push(Step::pairs(start, prev, undo, from));
            s.active = Some((self.xid, self.last));
            if whole.is_none() && !tree.insert_run(&pairs, &mut |r, n, op| crate::index::append(&db, &mut s, r, n, op))? { return Ok(false); }
            if self.journal.limit != 0 {
                for p in &pairs {
                    let (key, tid) = p.parts()?;
                    self.journal.push(Edit::Pair(rel, key.to_vec(), tid, true));
                }
            }
            if let Some(all) = &mut whole { all.extend(pairs); }
        }
        if let Some(all) = whole {
            let db = self.shared()?;
            let mut s = db.lock()?;
            let helpers = self.helpers;
            tree.fill(&all, &mut crate::index::Building { db: &db, state: &mut s, helpers, check: &mut || Ok(()) }).map_err(|e| {
                // The keys have been checked, so none of them can clash.
                if e.code == "23505" { corrupt() } else { e }
            })?;
        }
        Ok(true)
    }
}
