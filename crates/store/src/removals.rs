//! Many rows gone at once, as a DELETE or TRUNCATE of a large part of a table
//! leaves them in a private set. They are taken out page by page: every heap
//! page and every index leaf is changed once, however many entries it loses.
//! The records that say how to take it back are those of single edits.
use super::*;
use crate::private::Change;
use crate::recovery;
use crate::run::Moved;
use crate::txn::{heap, missing, Step};
use btree::NewPair;
use storage::PageOp;
use types::Value;
use wal::Record;

/// The most rows or pairs that go under one hold of the state lock.
const TOGETHER: usize = 16_384;

/// How many removed rows, with their pairs, follow each other from `n` on and
/// before `until`, and where they end. What is removed can go in any order.
/// The tables `laid` have new files already, without what is removed of them.
pub(crate) fn removals_at(log: &[Change], edits: &[(CommandId, Edit)], laid: &[u32], n: usize, until: usize) -> (usize, usize) {
    let next = n.saturating_add(1);
    let Some((command, _)) = edits.get(n) else { return (0, next); };
    let mut rows = 0usize;
    let mut end = n;
    while end < until {
        let (Some(change), Some((c, _))) = (log.get(end), edits.get(end)) else { break; };
        if c != command { break; }
        match change {
            Change::Row(rel, _, false, None) if !laid.contains(rel) => rows = rows.saturating_add(1),
            Change::Pair(rel, _, _, _, false) if !laid.contains(rel) => {}
            _ => break,
        }
        end = end.saturating_add(1);
    }
    (rows, end.max(next))
}

impl Txn {
    /// Apply what `removals_at` found.
    pub(crate) fn apply_removals(&mut self, moved: &Moved, log: &[Change], edits: &[(CommandId, Edit)])
        -> Result<(), SqlError> {
        let mut rows: BTreeMap<u32, Vec<Tid>> = BTreeMap::new();
        let mut pairs: BTreeMap<u32, Vec<(NewPair, Tid, Arc<Vec<Value>>)>> = BTreeMap::new();
        for (change, (_, edit)) in log.iter().zip(edits) {
            match (change, edit) {
                (Change::Row(rel, name, false, None), _) =>
                    rows.entry(*rel).or_default().push(moved.find(*rel, *name).unwrap_or(*name)),
                (Change::Pair(rel, index, name, key, false), Edit::Pair(_, bytes, ..)) => {
                    let tid = moved.find(*rel, *name).unwrap_or(*name);
                    pairs.entry(*index).or_default().push((NewPair::copied(bytes, tid, false), tid, key.clone()));
                }
                _ => return Err(corrupt()),
            }
        }
        for (index, mut gone) in pairs { self.unpair_all(index, &mut gone)?; }
        for (rel, mut gone) in rows { self.delete_run(rel, &mut gone)?; }
        Ok(())
    }

    /// Take stored pairs out of an index.
    pub(crate) fn unpair_all(&mut self, index: u32, gone: &mut [(NewPair, Tid, Arc<Vec<Value>>)]) -> Result<(), SqlError> {
        gone.sort_unstable_by(|a, b| a.0.bytes().cmp(b.0.bytes()));
        for part in gone.chunks(TOGETHER) { self.unpair_run(index, part)?; }
        Ok(())
    }

    /// Delete stored rows of one table.
    pub(crate) fn delete_run(&mut self, rel: u32, gone: &mut [Tid]) -> Result<(), SqlError> {
        gone.sort_unstable();
        let mut left: &[Tid] = gone;
        while let Some(first) = left.first() {
            let count = left.iter().take_while(|t| t.0 == first.0).count();
            let (page, rest) = left.split_at_checked(count).ok_or_else(corrupt)?;
            self.delete_page(rel, first.0, page)?;
            left = rest;
        }
        Ok(())
    }

    /// Take stored pairs, in the order of the index, out of it.
    fn unpair_run(&mut self, rel: u32, gone: &[(NewPair, Tid, Arc<Vec<Value>>)]) -> Result<(), SqlError> {
        let (phys, tree) = self.tree(rel)?;
        let spec = tree.specification();
        let db = self.shared()?;
        let mut s = db.lock()?;
        let mut keys = Vec::with_capacity(gone.len());
        for (pair, tid, values) in gone {
            let undo = crate::index::pair(phys, spec, values, *tid, true)?;
            let prev = self.last;
            let (start, end) = db.wal.append_at(&Record::new(self.xid, prev, Kind::Logical { payload: undo.clone() }))?;
            self.last = end;
            self.steps.push(Step::pair(start, prev, undo));
            self.told(&s)?;
            s.active = Some((self.xid, self.last));
            keys.push(pair.bytes());
        }
        let found = crate::index::take_pairs(&db, &mut s, &tree, &keys, self.helpers)?;
        if found != keys.len() { return Err(corrupt()); }
        if self.journal.limit != 0 {
            for (pair, tid, _) in gone { self.journal.push(Edit::Pair(rel, pair.parts()?.0.to_vec(), *tid, false)); }
        }
        Ok(())
    }

    /// Delete rows of one page, given in the order of their slots.
    fn delete_page(&mut self, rel: u32, n: u32, rows: &[Tid]) -> Result<(), SqlError> {
        let db = self.shared()?;
        let mut s = db.lock()?;
        let phys = self.resolve(&s, rel)?;
        if phys == SYSTEM { return Err(corrupt()); }
        let table = heap(&s, phys)?;
        let slots: Vec<u16> = rows.iter().map(|t| t.1).collect();
        // The first tuples of long rows, whose other parts go afterwards.
        let mut long = Vec::new();
        let mut logged = false;
        let result = table.delete_run(n, &slots, &mut |old, ops| {
            for tid in rows {
                let before = recovery::Before::capture(phys, *tid, old)?;
                match before.row() {
                    Some(row) if crate::spill::is_part(row) => return Err(missing()),
                    Some(row) if crate::spill::is_long(row) => long.push(row.to_vec()),
                    _ => {}
                }
                let prev = self.last;
                let (start, end) = db.wal.append_at(&Record::new(self.xid, prev, before.logical()))?;
                logged = true;
                self.last = end;
                self.steps.push(Step::page(start, prev, before));
                self.told(&s)?;
            }
            let mut end = 0;
            for op in ops {
                end = db.wal.append(&db.page_change(phys, n, op))?;
                s.dirty.entry((phys, n)).or_insert(end);
            }
            Ok(end)
        });
        s.active = Some((self.xid, self.last));
        if result.is_err() && logged { self.failed = true; }
        result?;
        for head in long {
            for part in crate::spill::parts_of(&table, &head)? { self.edit_tuple(&db, &mut s, phys, Some(part), None)?; }
        }
        if self.journal.limit != 0 {
            for tid in rows { self.journal.push(Edit::Row(rel, Some(*tid), None)); }
        }
        Ok(())
    }
}
