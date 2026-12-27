//! Pages that a session will need once the store is its own.
//!
//! Without an image, one session at a time works with the store. What it reads
//! from the disk meanwhile, all others wait for. So a statement that looks for
//! rows by a key has their pages loaded before its turn comes, and several
//! sessions can do that at a time. It is only a hint: whatever goes wrong is
//! found again by the statement itself.
use super::*;

/// A key has one row as a rule, and some old versions of it.
const ROWS: usize = 8;

impl Store {
    /// Load the pages that lead to the rows of `table` with a key of `index`
    /// that begins with `key`. The caller has a lock that keeps both from
    /// being dropped.
    pub fn look_ahead(&self, table: u32, index: u32, spec: &btree::Spec, key: &[u8]) {
        let _ = self.load(table, index, spec, key);
    }

    fn load(&self, table: u32, index: u32, spec: &btree::Spec, key: &[u8]) -> Result<(), SqlError> {
        let db = &self.inner;
        let (rel, tree) = {
            let mut s = db.lock()?;
            let phys = |s: &State, oid| s.names.phys(self.space, oid).ok_or_else(corrupt);
            let (rel, place) = (phys(&s, table)?, phys(&s, index)?);
            (rel, crate::index::open(db, &mut s, place, spec.clone())?)
        };
        for tid in tree.hint(key, ROWS)? { db.pool.warm(rel, tid.0); }
        Ok(())
    }
}
