//! Convert both SQL prefix bounds to one half-open physical interval.

use types::{SqlError, Value};
use crate::{corrupt, encode, internal, key, Bound, Btree, Column, Direction, Tid};
use crate::node::Meta;

/// Strictly after every extension of prefix. None denotes positive infinity.
pub fn after(mut prefix: Vec<u8>) -> Option<Vec<u8>> {
    while let Some(last) = prefix.pop() {
        if last < 255 {
            prefix.push(last + 1);
            return Some(prefix);
        }
    }
    None
}

/// What a leaf holds for this encoded key and the row at `tid`. Such pairs
/// are in the order of their bytes.
pub fn packed(key: Vec<u8>, tid: Tid) -> Vec<u8> { key::physical(key, tid) }

/// The encoded key and the row's address of a pair.
pub fn unpacked(pair: &[u8]) -> Result<(&[u8], Tid), SqlError> { key::unpack(pair) }

/// The least pair between two bounds for keys, and the least one behind them,
/// if any can be. None if there is none between them.
pub fn interval(cols: &[Column], lower: Bound<'_>, upper: Bound<'_>) -> Result<Option<(Vec<u8>, Option<Vec<u8>>)>, SqlError> {
    let lo = match lower {
        Bound::Unbounded => Vec::new(),
        Bound::Included(v) => encode(cols, v)?,
        Bound::Excluded(v) => match after(encode(cols, v)?) {
            Some(k) => k,
            None => return Ok(None),
        }
    };
    let hi = match upper {
        Bound::Unbounded => None,
        Bound::Included(v) => after(encode(cols, v)?),
        Bound::Excluded(v) => Some(encode(cols, v)?),
    };
    Ok(Some((lo, hi)))
}

impl Btree {
    /// The first pairs from `lo` on and before `hi`, or the last ones, `most`
    /// at most and in the order in which they are read, and whether these are
    /// all. Others may change the tree before and after, not meanwhile.
    pub fn batch(&self, lo: &[u8], hi: Option<&[u8]>, direction: Direction, most: usize) -> Result<(Vec<Vec<u8>>, bool), SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        let mut found = Vec::new();
        let mut all = true;
        self.scan(&self.meta()?, lo, hi, direction, |key, tid| {
            if found.len() >= most { all = false; return Ok(false); }
            found.push(key::physical(key.to_vec(), tid));
            Ok(true)
        })?;
        Ok((found, all))
    }

    /// Return all TIDs in ascending physical order, including invisible versions.
    pub fn lookup(&self, values: &[Value]) -> Result<Vec<Tid>, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        self.matches(&self.meta()?, values)
    }

    /// Rows whose keys begin with `key`, a few at most, for one who only wants
    /// to have their pages in memory. Others may change the tree meanwhile, and
    /// no page but the one that it reads is kept from them.
    pub fn hint(&self, key: &[u8], most: usize) -> Result<Vec<Tid>, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        let meta = self.meta()?;
        let mut found = Vec::new();
        if meta.root == 0 { return Ok(found); }
        let mut n = meta.root;
        for level in (1..meta.height).rev() {
            let next = self.beneath(&meta, n, level, key)?;
            if next == 0 || next == n { return Err(corrupt()); }
            n = next;
        }
        let guard = self.pool.pin_read(self.rel, n)?;
        let leaf = self.leaf(&meta, n, guard.page()?)?;
        drop(guard);
        let from = leaf.below(key)?;
        let to = match after(key.to_vec()) { Some(end) => leaf.below(&end)?, None => leaf.len() };
        for i in (from..to).take(most) { found.push(key::unpack(leaf.key(i)?)?.1); }
        Ok(found)
    }

    /// The leaf that this pair is in, or would come into, for one who only wants
    /// to have it in memory. The leaf itself isn't read. It is another one if
    /// the tree changes meanwhile. None also if the pool has no frame to spare.
    pub fn leaf_of(&self, pair: &[u8]) -> Result<Option<u32>, SqlError> {
        let Some(_ahead) = self.pool.ahead() else { return Ok(None); };
        let _lock = self.structure.read().map_err(|_| internal())?;
        let meta = self.meta()?;
        if meta.root == 0 { return Ok(None); }
        let mut n = meta.root;
        for level in (1..meta.height).rev() {
            let next = self.beneath(&meta, n, level, pair)?;
            if next == 0 || next == n { return Err(corrupt()); }
            n = next;
        }
        Ok(Some(n))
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

    /// Whether more than `most` pairs have keys that begin with `key`. As for
    /// `hint`, others may change the tree meanwhile.
    pub fn exceeds(&self, key: &[u8], most: usize) -> Result<bool, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        let mut left = most;
        let mut more = false;
        self.scan(&self.meta()?, key, after(key.to_vec()).as_deref(), Direction::Forward, |_, _| {
            more = left == 0;
            left = left.saturating_sub(1);
            Ok(!more)
        })?;
        Ok(more)
    }

    /// Whether no pair has any of these encoded logical keys, which rise. Each
    /// leaf is read once for all of the keys that belong there.
    pub fn lacks<K: AsRef<[u8]>>(&self, keys: &[K]) -> Result<bool, SqlError> {
        let _lock = self.structure.read().map_err(|_| internal())?;
        let meta = self.meta()?;
        if meta.root == 0 { return Ok(true); }
        let mut left = keys;
        while let Some(first) = left.first() {
            let (n, guard) = self.descend(&meta, Some(first.as_ref()), false)?;
            let mut leaf = self.leaf(&meta, n, guard.page()?)?;
            drop(guard);
            // The first pair behind the first key may be in a later leaf.
            let limit = self.pool.files().num_pages(self.rel)?;
            let mut steps = 0;
            while leaf.below(first.as_ref())? == leaf.len() {
                if leaf.right == 0 { return Ok(true); }
                if steps >= limit { return Err(corrupt()); }
                steps = steps.saturating_add(1);
                let guard = self.pool.pin_read(self.rel, leaf.right)?;
                leaf = self.leaf(&meta, leaf.right, guard.page()?)?;
            }
            let mut done = 0usize;
            for key in left {
                let key = key.as_ref();
                let at = leaf.below(key)?;
                // Those behind this leaf are looked up from the top.
                if at == leaf.len() { break; }
                if leaf.key(at)?.starts_with(key) { return Ok(false); }
                done = done.saturating_add(1);
            }
            left = left.get(done.max(1)..).unwrap_or_default();
        }
        Ok(true)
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
        let Some((lo, hi)) = interval(&self.spec.columns, lower, upper)? else { return Ok(()); };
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
