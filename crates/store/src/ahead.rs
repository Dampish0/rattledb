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
        let (rel, tree) = self.tree_of(table, index, spec)?;
        for tid in tree.hint(key, ROWS)? { self.inner.pool.warm(rel, tid.0); }
        Ok(())
    }

    /// The file of a table, and one of its indexes.
    fn tree_of(&self, table: u32, index: u32, spec: &btree::Spec) -> Result<(u32, Arc<btree::Btree>), SqlError> {
        let db = &self.inner;
        let mut s = db.lock()?;
        let phys = |s: &State, oid| s.names.phys(self.space, oid).ok_or_else(corrupt);
        let (rel, place) = (phys(&s, table)?, phys(&s, index)?);
        Ok((rel, crate::index::open(db, &mut s, place, spec.clone())?))
    }

    /// Whether more than `most` rows of `table` have a key of `index` that
    /// begins with `key`, old versions included. No if that can't be told.
    pub fn has_many(&self, table: u32, index: u32, spec: &btree::Spec, key: &[u8], most: usize) -> bool {
        self.tree_of(table, index, spec).and_then(|(_, tree)| tree.exceeds(key, most)).unwrap_or(false)
    }

    /// How many pages the rows of these tables have. Those that are gone have
    /// none.
    pub fn pages(&self, tables: &[u32]) -> u64 {
        let Ok(s) = self.inner.lock() else { return 0; };
        let mut pages = 0u64;
        for &table in tables {
            let Some(rel) = s.names.phys(self.space, table) else { continue; };
            pages = pages.saturating_add(u64::from(self.inner.pool.files().num_pages(rel).unwrap_or(0)));
        }
        pages
    }
}
