//! Many new rows of one table, and their index pairs, staged in a private
//! set together: one charge, and each leaf of the image copied once. What
//! the set holds afterwards is the same as after `insert` and `membership`
//! for each.
use super::*;
use crate::private::Change;
use locks::Resource;
use types::Value;

impl Txn {
    /// Whether `insert_many` and `pair_many` take new rows of this table.
    /// SERIALIZABLE looks for conflicts at every row and key.
    pub fn gathers(&self, rel: u32) -> bool {
        self.private.enabled && self.ssi.is_none() && !self.temp.contains(rel)
    }

    /// `insert` for each row, in order.
    pub fn insert_many(&mut self, rel: u32, rows: &[&[Value]]) -> Result<Vec<Tid>, SqlError> {
        let xmin = self.row_xid()?;
        let mut tids = Vec::with_capacity(rows.len());
        let mut new = Vec::with_capacity(rows.len());
        for row in rows {
            let tid = self.new_name()?;
            let bytes = Arc::new(codec::encode_stamped(row, xmin)?);
            new.push((Edit::Row(rel, None, Some((tid, bytes.clone()))), Change::Row(rel, tid, true, Some(bytes))));
            tids.push(tid);
        }
        self.append_many(new)?;
        Ok(tids)
    }

    /// Add these pairs of `heap`'s rows: encoded keys, their values and the
    /// addresses.
    pub fn pair_many(&mut self, heap: u32, index: u32, pairs: Vec<(Vec<u8>, Vec<Value>, Tid)>) -> Result<(), SqlError> {
        let mut new = Vec::with_capacity(pairs.len());
        for (bytes, key, tid) in pairs {
            new.push((Edit::Pair(index, bytes, tid, true), Change::Pair(heap, index, tid, Arc::new(key), true)));
        }
        self.append_many(new)
    }

    /// A key as the index holds it.
    pub fn encoded_key(&self, index: u32, key: &[Value]) -> Result<Vec<u8>, SqlError> { self.view()?.encoded_key(index, key) }

    /// Whether the index has this encoded key, in what this transaction sees.
    pub fn has_key(&self, index: u32, key: &[u8]) -> Result<bool, SqlError> { Ok(self.view()?.key_tid(index, key)?.is_some()) }

    /// The lock of an encoded key, if a new row needs one.
    pub fn key_lock(&self, index: u32, key: Vec<u8>) -> Option<Resource> {
        if self.locks.is_some() && self.reserves(index) { Some(Resource::Key(index, key)) } else { None }
    }

    /// Lock these keys from the `from`th on, up to the first that somebody
    /// else has: its place, or the end. Before waiting for that one with
    /// `lock_key`, the caller has to check the rows whose keys it got. Who
    /// deletes a row locks its keys too, so a load that waits while it has
    /// the key of an old row could wait for its deleter, and that for it.
    pub fn lock_free_keys(&self, keys: &[Resource], from: usize) -> Result<usize, SqlError> {
        let Some(l) = self.locks.as_ref().filter(|_| from < keys.len()) else { return Ok(keys.len()); };
        // An inserter has its ID before it can wait, as in PostgreSQL.
        self.assign_xid()?;
        Ok(l.take_free(keys, from))
    }

    /// Lock one key, waiting for it.
    pub fn lock_key(&self, key: &Resource) -> Result<(), SqlError> {
        if let Some(l) = &self.locks { l.acquire(key.clone(), locks::UPDATE, locks::WAIT, "unique index")?; }
        Ok(())
    }
}
