//! Many new rows of one table, and their index pairs, written together. A
//! private set gets one charge, and each leaf of its image is copied once.
//! The writer on the serialized path logs each page once, as the install of a
//! private set does. What is there afterwards is the same as after `insert`
//! and `membership` for each.
use super::*;
use crate::private::Change;
use locks::Resource;
use types::Value;

impl Txn {
    /// Whether `insert_many` and `pair_many` take new rows of this table.
    /// SERIALIZABLE looks for conflicts at every row and key.
    pub fn gathers(&self, rel: u32) -> bool {
        self.ssi.is_none() && rel != SYSTEM && !self.temp.contains(rel)
            && (self.private.enabled || self.snapshot.is_none() && self.owner.is_some())
    }

    /// `insert` for each row, in order.
    pub fn insert_many(&mut self, rel: u32, rows: &[&[Value]]) -> Result<Vec<Tid>, SqlError> {
        let xmin = self.row_xid()?;
        let mut encoded = Vec::with_capacity(rows.len());
        for row in rows { encoded.push(Arc::new(codec::encode_stamped(row, xmin)?)); }
        self.insert_bytes(rel, encoded)
    }

    /// `insert_many` for rows from `unstamped_row`.
    pub fn insert_encoded(&mut self, rel: u32, mut rows: Vec<Arc<Vec<u8>>>) -> Result<Vec<Tid>, SqlError> {
        let xmin = self.row_xid()?;
        for row in rows.iter_mut() { codec::mark_writer(Arc::make_mut(row), xmin)?; }
        self.insert_bytes(rel, rows)
    }

    fn insert_bytes(&mut self, rel: u32, rows: Vec<Arc<Vec<u8>>>) -> Result<Vec<Tid>, SqlError> {
        if !self.private.enabled { return self.insert_stored(rel, rows); }
        let mut tids = Vec::with_capacity(rows.len());
        let mut new = Vec::with_capacity(rows.len());
        for bytes in rows {
            let tid = self.new_name()?;
            new.push((Edit::Row(rel, None, Some((tid, bytes.clone()))), Change::Row(rel, tid, true, Some(bytes))));
            tids.push(tid);
        }
        self.append_many(new)?;
        Ok(tids)
    }

    /// `insert_many` on the serialized path. A row that needs several tuples
    /// goes in by itself, in its place among the others.
    fn insert_stored(&mut self, rel: u32, rows: Vec<Arc<Vec<u8>>>) -> Result<Vec<Tid>, SqlError> {
        let mut tids = Vec::with_capacity(rows.len());
        let mut run = Vec::with_capacity(rows.len());
        for bytes in rows {
            if bytes.len().saturating_add(4) <= storage::heap_page::MAX_TUPLE_SIZE {
                run.push(bytes);
                continue;
            }
            if !run.is_empty() { tids.extend(self.insert_run(rel, &run)?); }
            run.clear();
            tids.push(self.put_bytes(rel, None, &bytes)?);
        }
        if !run.is_empty() { tids.extend(self.insert_run(rel, &run)?); }
        Ok(tids)
    }

    /// Add these pairs of `heap`'s rows: encoded keys, their values and the
    /// addresses. The caller has checked that no unique index has them.
    pub fn pair_many(&mut self, heap: u32, index: u32, pairs: Vec<(Vec<u8>, Arc<Vec<Value>>, Tid)>) -> Result<(), SqlError> {
        if !self.private.enabled {
            let unique = self.tree(index)?.1.specification().unique;
            let new: Vec<_> = pairs.into_iter().map(|(bytes, key, tid)| {
                (btree::NewPair::new(bytes, tid, unique && !key.iter().any(|v| v.is_null())), tid, key)
            }).collect();
            return if self.pair_run(index, new)? { Ok(()) } else { Err(corrupt()) };
        }
        let mut new = Vec::with_capacity(pairs.len());
        for (bytes, key, tid) in pairs {
            new.push((Edit::Pair(index, bytes, tid, true), Change::Pair(heap, index, tid, key, true)));
        }
        self.append_many(new)
    }

    /// `delete` for each of these rows of a table that `gathers`.
    pub fn delete_many(&mut self, rel: u32, tids: &[Tid]) -> Result<(), SqlError> {
        if !self.private.enabled {
            let mut tids = tids.to_vec();
            return self.delete_run(rel, &mut tids);
        }
        let mut gone = Vec::with_capacity(tids.len());
        for tid in tids { gone.push((Edit::Row(rel, Some(*tid), None), Change::Row(rel, *tid, false, None))); }
        self.append_many(gone)?;
        self.touch(rel, tids);
        Ok(())
    }

    /// Take out these pairs of `heap`'s rows: encoded keys, their values and
    /// the addresses.
    pub fn unpair_many(&mut self, heap: u32, index: u32, pairs: Vec<(Vec<u8>, Arc<Vec<Value>>, Tid)>) -> Result<(), SqlError> {
        if !self.private.enabled {
            let mut gone: Vec<_> = pairs.into_iter().map(|(bytes, key, tid)| (btree::NewPair::new(bytes, tid, false), tid, key)).collect();
            return self.unpair_all(index, &mut gone);
        }
        let mut gone = Vec::with_capacity(pairs.len());
        for (bytes, key, tid) in pairs {
            gone.push((Edit::Pair(index, bytes, tid, false), Change::Pair(heap, index, tid, key, false)));
        }
        self.append_many(gone)
    }

    /// A key as the index holds it.
    pub fn encoded_key(&self, index: u32, key: &[Value]) -> Result<Vec<u8>, SqlError> {
        match &self.snapshot {
            Some(view) => view.encoded_key(index, key),
            None => self.tree(index)?.1.specification().key(key),
        }
    }

    /// Whether the index has this encoded key, in what this transaction sees.
    pub fn has_key(&self, index: u32, key: &[u8]) -> Result<bool, SqlError> {
        match &self.snapshot {
            Some(view) => Ok(view.key_tid(index, key)?.is_some()),
            None => self.tree(index)?.1.has(key),
        }
    }

    /// Whether an index has none of these encoded keys, which are in order.
    pub fn lacks_keys(&self, index: u32, keys: &[&Vec<u8>]) -> Result<bool, SqlError> {
        if let Some(view) = &self.snapshot { return view.lacks(index, keys); }
        let tree = self.tree(index)?.1;
        for key in keys { if tree.has(key)? { return Ok(false); } }
        Ok(true)
    }

    /// The lock of an encoded key, if a new row needs one.
    pub fn key_lock(&self, index: u32, key: Arc<Vec<u8>>) -> Option<Resource> {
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
