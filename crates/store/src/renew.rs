//! All rows of a table at once: TRUNCATE and the rewrites of ALTER TABLE give
//! it a new file instead of editing each row. The old one goes with COMMIT,
//! and a rollback removes the new one. OIDs stay the same.
use super::*;
use crate::leaves::Keys;
use crate::private::Change;

impl Txn {
    /// Take all rows out of a heap and all entries out of its `indexes`. The
    /// answer is no, and nothing has changed, if others could be using the
    /// table: then its rows have to go one by one.
    pub fn clear_table(&mut self, heap: u32, indexes: &[u32]) -> Result<bool, SqlError> {
        if self.temp.contains(heap) {
            for rel in std::iter::once(&heap).chain(indexes) { self.temp.wipe(*rel)?; }
            return Ok(true);
        }
        if !self.renews(heap) { return Ok(false); }
        if self.private.enabled {
            self.append_private(Edit::Clear(heap), Change::Clear(heap))?;
        } else {
            self.clear_stored(heap)?;
        }
        for index in indexes { self.refill_index(heap, *index, Vec::new(), || Ok(()))?; }
        Ok(true)
    }

    /// Whether this transaction may give the table a new file.
    pub(crate) fn renews(&self, heap: u32) -> bool {
        if heap == SYSTEM { return false; }
        if self.private.enabled { return self.private.definitions && (self.created(heap) || self.alone(heap)); }
        self.snapshot.is_none() && self.owner.is_some()
    }

    /// Give an index of `heap` these entries in place of all that it has:
    /// keys as the tree holds them, in the order of the keys and then of the
    /// addresses. Only after `clear_table`.
    pub fn refill_index<F>(&mut self, heap: u32, index: u32, keys: impl Into<Keys>, mut check: F) -> Result<(), SqlError>
    where F: FnMut() -> Result<(), SqlError> {
        check()?;
        let keys: Arc<Keys> = Arc::new(keys.into());
        if !self.private.enabled { return self.refill_stored(index, keys, check); }
        self.append_private(Edit::Refill(index, keys.clone()), Change::Refill(heap, index, keys))
    }

    /// Give a heap an empty file.
    pub(crate) fn clear_stored(&mut self, rel: u32) -> Result<(), SqlError> { self.clear_into(rel, None) }

    /// The same. `file` is the number that it gets, if it was taken before.
    pub(crate) fn clear_into(&mut self, rel: u32, file: Option<u32>) -> Result<(), SqlError> {
        let db = self.shared()?;
        let mut s = db.lock()?;
        match file {
            Some(new) => { self.replace_with(&db, &mut s, rel, new)?; }
            None => { self.replace_file(&db, &mut s, rel)?; }
        }
        self.journal.push(Edit::Clear(rel));
        Ok(())
    }
}
