//! Convert both SQL prefix bounds to one half-open physical interval.

use types::{SqlError, Value};
use crate::{corrupt, encode, internal, key, Bound, Btree, Direction, Tid};
use crate::node::Meta;

/// Strictly after every extension of prefix. None denotes positive infinity.
pub(crate) fn after(mut prefix: Vec<u8>) -> Option<Vec<u8>> {
    while let Some(last) = prefix.pop() {
        if last < 255 {
            prefix.push(last + 1);
            return Some(prefix);
        }
    }
    None
}

impl Btree {
    /// Return all TIDs in ascending physical order, including invisible versions.
    pub fn lookup(&self, values: &[Value]) -> Result<Vec<Tid>, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        self.matches(&self.meta()?, values)
    }

    pub(crate) fn matches(&self, meta: &Meta, values: &[Value]) -> Result<Vec<Tid>, SqlError> {
        let key = self.spec.key(values)?;
        let mut result = Vec::new();
        self.scan(meta, &key, after(key.clone()).as_deref(), Direction::Forward, |_, tid| {
            result.push(tid);
            Ok(true)
        })?;
        Ok(result)
    }

    /// `holds` for a caller outside of the tree.
    pub fn has(&self, key: &[u8]) -> Result<bool, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        self.holds(&self.meta()?, key)
    }

    /// Whether any pair has this encoded logical key.
    pub(crate) fn holds(&self, meta: &Meta, key: &[u8]) -> Result<bool, SqlError> {
        let mut found = false;
        self.scan(meta, key, after(key.to_vec()).as_deref(), Direction::Forward, |_, _| {
            found = true;
            Ok(false)
        })?;
        Ok(found)
    }

    /// Visit encoded logical keys and TIDs in index order. Return false to stop.
    /// No pin is held during a visit. Do not reenter this index from the callback.
    pub fn range<F>(&self, lower: Bound<'_>, upper: Bound<'_>, direction: Direction, visit: F)
        -> Result<(), SqlError>
    where F: FnMut(&[u8], Tid) -> Result<bool, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        self.range_isolated(lower, upper, direction, visit)
    }

    /// The caller holds the store writer reservation throughout this scan.
    /// No structural writer can race, and a subquery can read this tree again.
    pub fn range_isolated<F>(&self, lower: Bound<'_>, upper: Bound<'_>, direction: Direction, visit: F)
        -> Result<(), SqlError>
    where F: FnMut(&[u8], Tid) -> Result<bool, SqlError> {
        let cols = &self.spec.columns;
        let lo = match lower {
            Bound::Unbounded => Vec::new(),
            Bound::Included(v) => encode(cols, v)?,
            Bound::Excluded(v) => match after(encode(cols, v)?) {
                Some(k) => k,
                None => return Ok(()),
            }
        };
        let hi = match upper {
            Bound::Unbounded => None,
            Bound::Included(v) => after(encode(cols, v)?),
            Bound::Excluded(v) => Some(encode(cols, v)?),
        };
        self.scan(&self.meta()?, &lo, hi.as_deref(), direction, visit)
    }

    fn scan<F>(&self, meta: &Meta, lo: &[u8], hi: Option<&[u8]>, direction: Direction, mut visit: F)
        -> Result<(), SqlError>
    where F: FnMut(&[u8], Tid) -> Result<bool, SqlError> {
        if meta.root == 0 || hi.map_or(false, |end| end <= lo) {
            return Ok(());
        }
        let rev = direction == Direction::Backward;
        let probe = if rev { hi } else { Some(lo) };
        let (mut n, guard) = self.descend(meta, probe, rev)?;
        let mut leaf = self.leaf(meta, n, guard.page()?)?;
        drop(guard);
        let limit = self.pool.files().num_pages(self.rel)?;
        for _ in 0..limit {
            // The keys of this leaf inside the interval.
            let from = leaf.below(lo)?;
            let to = match hi { Some(end) => leaf.below(end)?, None => leaf.len() };
            for i in from..to {
                let slot = if rev { to.saturating_sub(1).saturating_sub(i.saturating_sub(from)) } else { i };
                let (key, tid) = key::unpack(leaf.key(slot)?)?;
                if !visit(key, tid)? {
                    return Ok(());
                }
            }
            // One outside it ends the scan.
            let done = if rev { from > 0 } else { to < leaf.len() };
            let next = if rev { leaf.left } else { leaf.right };
            if done || next == 0 {
                return Ok(());
            }
            let guard = self.pool.pin_read(self.rel, next)?;
            leaf = self.leaf(meta, next, guard.page()?)?;
            drop(guard);
            if (if rev { leaf.right } else { leaf.left }) != n {
                return Err(corrupt());
            }
            n = next;
        }
        Err(corrupt())
    }
}
