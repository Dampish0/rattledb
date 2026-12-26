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
use types::Value;
use wal::Record;

/// Fewer new rows than this go in one by one.
pub(crate) const RUN: usize = 32;
/// The most rows or pairs that go in under one hold of the state lock.
const TOGETHER: usize = 16_384;
/// How many bytes of keys one undo record may take, well below a record's
/// limit.
const KEYS: usize = 1 << 20;

/// A new pair: the encoded key, the row's address and the key's values.
pub(super) type Pair = (Vec<u8>, Tid, Arc<Vec<Value>>);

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
    pub(crate) fn apply_run(&mut self, moved: &mut BTreeMap<(u32, Tid), Tid>, log: &[Change], edits: &[(CommandId, Edit)])
        -> Result<(), SqlError> {
        let mut table = 0;
        let mut names = Vec::new();
        let mut rows = Vec::new();
        let mut pairs: BTreeMap<u32, Vec<Pair>> = BTreeMap::new();
        for (change, (_, edit)) in log.iter().zip(edits) {
            match (change, edit) {
                (Change::Row(rel, tid, true, Some(bytes)), _) => {
                    table = *rel;
                    names.push(*tid);
                    rows.push(bytes.clone());
                }
                (Change::Pair(_, index, tid, key, true), Edit::Pair(_, bytes, ..)) =>
                    pairs.entry(*index).or_default().push((bytes.clone(), *tid, key.clone())),
                _ => return Err(corrupt()),
            }
        }
        let tids = self.insert_run(table, &rows)?;
        if tids.len() != names.len() { return Err(corrupt()); }
        for (name, tid) in names.iter().zip(&tids) { moved.insert((table, *name), *tid); }
        for (index, mut new) in pairs {
            for p in new.iter_mut() { p.1 = *moved.get(&(table, p.1)).ok_or_else(corrupt)?; }
            if !self.pair_run(index, new)? { return Err(corrupt()); }
        }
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
            let mut logged = false;
            let result = table.insert_run(&bytes, &mut |block, slots, used, op| {
                let before = recovery::Before::run(phys, block, slots, used);
                let start = db.wal.end_lsn()?;
                let prev = self.last;
                self.last = db.wal.append(&Record::new(self.xid, prev, before.logical()))?;
                self.steps.push(Step::page(start, prev, before));
                logged = true;
                let end = db.wal.append(&Record::new(0, 0, recovery::page_record(phys, block, op)))?;
                s.dirty.entry((phys, block)).or_insert(end);
                Ok(end)
            });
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
        let mut run: Vec<(NewPair, Arc<Vec<Value>>)> = new.into_iter().map(|(key, tid, values)| {
            let alone = spec.unique && !values.iter().any(|v| v.is_null());
            (NewPair::new(key, tid, alone), values)
        }).collect();
        run.sort_by(|a, b| a.0.bytes().cmp(b.0.bytes()));
        let mut left = run.into_iter().peekable();
        while left.peek().is_some() {
            let mut size = 0usize;
            let mut pairs = Vec::new();
            let mut from = Vec::new();
            while let Some((p, _)) = left.peek() {
                size = size.saturating_add(p.bytes().len()).saturating_add(2);
                if !pairs.is_empty() && (size > KEYS || pairs.len() >= TOGETHER) { break; }
                let Some((p, values)) = left.next() else { break; };
                from.push((p.parts()?.1, values));
                pairs.push(p);
            }
            let undo = crate::index::run(phys, spec, pairs.iter().map(|p| p.bytes()))?;
            let db = self.shared()?;
            let mut s = db.lock()?;
            let start = db.wal.end_lsn()?;
            let prev = self.last;
            self.last = db.wal.append(&Record::new(self.xid, prev, Kind::Logical { payload: undo.clone() }))?;
            self.steps.push(Step::pairs(start, prev, undo, from));
            s.active = Some((self.xid, self.last));
            if !tree.insert_run(&pairs, &mut |r, n, op| crate::index::append(&db, &mut s, r, n, op))? { return Ok(false); }
            if self.journal.limit != 0 {
                for p in &pairs {
                    let (key, tid) = p.parts()?;
                    self.journal.push(Edit::Pair(rel, key.to_vec(), tid, true));
                }
            }
        }
        Ok(true)
    }
}
