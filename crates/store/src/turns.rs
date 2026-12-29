//! Keys that an UPDATE of many rows changes. The new versions of the rows go
//! as one edit (`renewals.rs`), which brings with it what each index loses and
//! gets: the entries that lead to rows with another key now, and the new ones
//! in the order of the index. One by one, each of them would look for its leaf
//! from the root, in the image and once more at COMMIT, where every other
//! commit waits for it.
use super::*;
use crate::bulk::{address, arranged, pair_onto, Bulk, BulkKeys, PlainIndex};
use crate::bytes::Key;
use crate::erasures::{Erasure, Marks};
use crate::held::merged;
use crate::run::{Moved, Pair};
use crate::slab_pairs::Part;
use btree::NewPair;
use std::collections::BTreeSet;
use types::Value;

/// If less than one of so many entries of an index changes, the old ones are
/// looked up. Otherwise all of the index is gone through for them.
pub(crate) const SHARE: usize = 32;

/// An index with a key column that an UPDATE sets, and what each column of its
/// key is for rows that were stored before the table had it.
pub struct Turning { pub index: PlainIndex, pub missing: Vec<Value> }

/// The rows of a thread that get another key in one index.
pub(crate) struct Run {
    pairs: Part,
    tids: Vec<Tid>,
    /// Those with a NULL in the new key.
    nulls: Vec<Tid>,
    sorted: bool,
}

impl Run {
    pub(crate) fn new() -> Run { Run { pairs: Part { undo: Vec::new(), starts: Vec::new() }, tids: Vec::new(), nulls: Vec::new(), sorted: false } }

    /// Note the new key of a row, unless none of the columns in `replaced`,
    /// which come with their old values, changes it. Returns how long it is.
    pub(crate) fn add(&mut self, index: &PlainIndex, tid: Tid, replaced: &[(usize, Value)], row: &[Value]) -> Result<usize, SqlError> {
        let changed = replaced.iter().any(|(n, old)| index.columns.contains(n) && row.get(*n) != Some(old));
        if !changed { return Ok(0); }
        let mut key = Vec::with_capacity(index.columns.len());
        for column in &index.columns { key.push(row.get(*column).ok_or_else(corrupt)?.clone()); }
        let from = self.pairs.undo.len();
        pair_onto(&mut self.pairs, &index.spec, &key, tid)?;
        if key.iter().any(|v| v.is_null()) { self.nulls.push(tid); }
        self.tids.push(tid);
        Ok(self.pairs.undo.len().saturating_sub(from))
    }

    pub(crate) fn sort(&mut self) -> Result<(), SqlError> {
        if !self.sorted { self.pairs = arranged(&self.pairs)?; }
        self.sorted = true;
        Ok(())
    }

    /// Leave out the rows at these addresses.
    pub(crate) fn without(&mut self, except: &BTreeSet<Tid>) -> Result<(), SqlError> {
        let mut left = Part { undo: Vec::with_capacity(self.pairs.undo.len()), starts: Vec::with_capacity(self.pairs.starts.len()) };
        let strip = self.pairs.strip();
        for n in 0..strip.len() {
            let pair = strip.pair(n)?;
            if except.contains(&address(pair)?) { continue; }
            left.starts.push(u32::try_from(left.undo.len()).map_err(|_| corrupt())?);
            left.undo.extend_from_slice(&u16::try_from(pair.len()).map_err(|_| corrupt())?.to_le_bytes());
            left.undo.extend_from_slice(pair);
        }
        self.pairs = left;
        self.tids.retain(|t| !except.contains(t));
        self.nulls.retain(|t| !except.contains(t));
        Ok(())
    }
}

/// What an index loses.
pub(crate) struct Gone {
    pub index: u32,
    /// The rows that get another key, and the image with the one that they had.
    pub rows: Arc<Erasure>,
    /// The entries, in the order of the index, if they are few.
    few: Option<Vec<Pair>>,
}

impl Gone {
    pub(crate) fn few(&self) -> bool { self.few.is_some() }

    /// The entries in their order, with the values of the keys. Each leads to
    /// where its row is by now.
    pub(crate) fn pairs(&self, moved: &Moved, rel: u32) -> Result<Vec<Pair>, SqlError> {
        let found;
        let all = match &self.few { Some(few) => few, None => { found = listed(&self.rows)?; &found } };
        let any = moved.any(rel);
        let mut pairs = Vec::with_capacity(all.len());
        for (pair, name, values) in all {
            let tid = if any { moved.find(rel, *name).unwrap_or(*name) } else { *name };
            pairs.push((NewPair::copied(pair.parts()?.0, tid, false), tid, values.clone()));
        }
        Ok(pairs)
    }

    /// The same as the image names them.
    pub(crate) fn keys(&self) -> Result<Vec<(Key, Tid)>, SqlError> {
        let Some(few) = &self.few else { return self.rows.entries_in(self.index); };
        let mut all = Vec::with_capacity(few.len());
        for (pair, tid, _) in few { all.push((Key::of(pair.parts()?.0), *tid)); }
        all.sort_unstable();
        Ok(all)
    }
}

/// The entries of these rows in their only index.
fn listed(rows: &Erasure) -> Result<Vec<Pair>, SqlError> {
    let spec = rows.spec_of_first()?;
    let mut all: Vec<Pair> = Vec::with_capacity(rows.count());
    rows.each(&mut |tid, keys| {
        for (_, key) in keys { all.push((NewPair::copied(&spec.key(&key)?, tid, false), tid, Arc::new(key))); }
        Ok(())
    })?;
    if all.len() != rows.count() { return Err(corrupt()); }
    all.sort_unstable_by(|a, b| a.0.bytes().cmp(b.0.bytes()));
    Ok(all)
}

/// What the indexes lose and get by an UPDATE.
pub(crate) struct Turned {
    pub gone: Vec<Gone>,
    /// The new entries of the same indexes. It has no rows.
    pub new: Arc<Bulk>,
}

impl Turned {
    pub(crate) fn held(&self) -> usize { self.gone.iter().fold(self.new.held(), |n, g| n.saturating_add(g.rows.held())) }

    /// How many entries go and come.
    pub(crate) fn edits(&self) -> usize { self.gone.iter().fold(0usize, |n, g| n.saturating_add(g.rows.count().saturating_mul(2))) }

    /// Whether the row that was here gets another key in this index.
    pub(crate) fn has(&self, index: u32, tid: Tid) -> bool { self.gone.iter().any(|g| g.index == index && g.rows.has(tid)) }

    /// Whether it does in any.
    pub(crate) fn any(&self, tid: Tid) -> bool { self.gone.iter().any(|g| g.rows.has(tid)) }
}

impl Txn {
    /// What threads have found about the keys of a table's rows, by index, put
    /// together. None if no key changes.
    pub(crate) fn turned(&self, rel: u32, turns: &[Turning], runs: Vec<Vec<Run>>, helpers: usize) -> Result<Option<Arc<Turned>>, SqlError> {
        let (mut gone, mut new) = (Vec::with_capacity(turns.len()), Vec::with_capacity(turns.len()));
        let rows = self.about(rel).unwrap_or(0);
        for (Turning { index, missing }, runs) in turns.iter().zip(runs) {
            let mut tids = Vec::with_capacity(runs.iter().fold(0usize, |n, r| n.saturating_add(r.tids.len())));
            let mut nulls = Vec::new();
            for run in &runs {
                tids.extend_from_slice(&run.tids);
                nulls.extend_from_slice(&run.nulls);
            }
            if tids.is_empty() { continue; }
            tids.sort();
            nulls.sort_unstable();
            let pairs: Vec<&Part> = runs.iter().map(|r| &r.pairs).collect();
            let (mut parts, mut leaves) = (Vec::new(), Vec::new());
            for sorted in merged(&[], &pairs, helpers, true)? {
                parts.extend(sorted.parts);
                leaves.extend(sorted.leaves);
            }
            new.push(BulkKeys::turned(index, parts, leaves, if nulls.is_empty() { None } else { Some(Marks::of(&nulls)?) }));
            let few = tids.len().saturating_mul(SHARE) < rows;
            let columns = index.columns.iter().copied().zip(missing.iter().cloned()).collect();
            let rows = self.erasure(rel, tids, vec![(index.index, columns)], helpers)?;
            let few = if few { Some(listed(&rows)?) } else { None };
            gone.push(Gone { index: index.index, rows, few });
        }
        if gone.is_empty() { return Ok(None); }
        Ok(Some(Arc::new(Turned { gone, new: Arc::new(Bulk::turned(rel, self.row_xid()?, new)) })))
    }

    /// Whether each new key that may be there only once is free: nobody has it,
    /// or its own row. If the rows change in the order of their addresses, a
    /// row before that one may have given it up.
    pub(crate) fn turns_fit(&self, turned: &Turned, ordered: bool) -> Result<bool, SqlError> {
        // That nobody has a key says nothing about two rows that get the same.
        for keys in turned.new.keys.iter().filter(|k| k.clash.0) { if !keys.distinct(0)? { return Ok(false); } }
        if self.bulk_fits(&turned.new)? { return Ok(true); }
        let latest = self.constraint_view(turned.new.rel)?;
        let view = latest.as_ref().unwrap_or(self);
        for (keys, gone) in turned.new.keys.iter().zip(&turned.gone).filter(|(k, _)| k.clash.0) {
            for (key, tid) in keys.alone_at(0)? {
                let Some(owner) = view.sight(keys.index)?.ok_or_else(corrupt)?.key_tid(keys.index, key)? else { continue; };
                if owner != tid && (!ordered || owner > tid || !gone.rows.has(owner)) { return Ok(false); }
            }
        }
        Ok(true)
    }

    /// Take the entries of rows that get another key out of the store, before
    /// any row moves. Indexes in `moved.laid` have a new file with the new ones.
    pub(crate) fn unpair_turned(&mut self, moved: &Moved, rel: u32, turned: &Turned) -> Result<(), SqlError> {
        for gone in turned.gone.iter().filter(|g| !moved.laid.contains(&g.index)) {
            let mut pairs = gone.pairs(moved, rel)?;
            self.unpair_all(gone.index, &mut pairs)?;
        }
        Ok(())
    }

    /// Put in the new ones, once every row is where it stays.
    pub(crate) fn pair_turned(&mut self, moved: &Moved, rel: u32, turned: &Turned) -> Result<(), SqlError> {
        for keys in turned.new.keys.iter().filter(|k| !moved.laid.contains(&k.index)) {
            let (phys, tree) = self.tree(keys.index)?;
            let run = keys.settled(phys, tree.specification(), self.helpers, moved, rel)?;
            if !self.pair_sorted(keys.index, run, None, true)? { return Err(corrupt()); }
        }
        Ok(())
    }
}
