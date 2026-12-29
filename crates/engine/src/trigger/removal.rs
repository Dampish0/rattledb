//! Rows that a DELETE removes together. The statement has found and locked
//! them all; what is left are the keys, the rows themselves and the count.
use super::*;
use store::{locks::Resource, Tid};

/// Rows that go at once.
const TOGETHER: usize = 1000;

impl Events {
    /// Whether the rows at these places can go together: nothing looks at the
    /// table between them, and nobody asks for them one by one.
    pub fn removes(&self, db: &Engine, spots: impl Iterator<Item=Option<Spot>>) -> Result<bool,SqlError> {
        if self.op != "DELETE" || self.route.is_some() || self.instead || self.partitioned() || !self.idle() { return Ok(false); }
        let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
        // An exclusion constraint has locks of its own.
        if !db.tx()?.gathers(table.oid) || table.indexes.iter().any(|x| x.extra.access.is_some() && (x.extra.options.exclude || x.unique())) {
            return Ok(false);
        }
        for spot in spots { if spot.map_or(true,|s| s.0 != table.oid || s.0 != self.named) { return Ok(false); } }
        Ok(true)
    }

    /// Which columns of a row a DELETE has to know, beside those of its
    /// condition: the keys. None if somebody may look at the whole row.
    pub fn forgets(&self, db: &Engine, table: &Table) -> Option<Vec<bool>> {
        if self.op != "DELETE" || self.route.is_some() || self.instead || self.partitioned() || self.named != table.oid
            || self.keep.0 || self.keep.1 || self.projection.is_some() || self.triggers.iter().any(|(t,_)| t.row) { return None; }
        let mut read = table.keying()?;
        let mut mark = |names: &[String]| names.iter().all(|n| match table.column_index(n).and_then(|i| read.get_mut(i)) {
            Some(r) => { *r = true; true }
            None => false,
        });
        for rule in &table.rules { if let constraints::Test::Foreign(f) = &rule.test { if !mark(&f.columns) { return None; } } }
        if self.foreign { for (_,_,f) in db.incoming(&table.key()) { if !mark(&f.keys) { return None; } } }
        Some(read)
    }

    /// Delete these rows of the table.
    pub fn remove_all(&mut self, db: &mut Engine, rows: Vec<(Tid,Row)>) -> Result<(),SqlError> {
        for part in rows.chunks(TOGETHER) {
            db.check_cancel()?;
            let table = db.tables.get(&self.table).ok_or_else(no_transaction)?;
            let mut gone = Vec::with_capacity(part.len());
            for (tid,row) in part { if self.free(db,(table.oid,*tid),true)? { gone.push((*tid,row)); } }
            // Before the transaction is borrowed, as for a single row.
            let mut keyed = Vec::with_capacity(gone.len());
            for (tid,row) in &gone { keyed.push((*tid,table.keyed(db,row)?)); }
            let (table,mut slot) = db.writer(&self.table)?;
            let tx = slot.as_mut().ok_or_else(no_transaction)?;
            let (locks,pairs) = table.removed_keys(tx,&keyed)?;
            // Whoever wants such a key waits until this transaction ends.
            let mut next = 0usize;
            while next < locks.len() {
                next = tx.lock_free_keys(&locks,next)?;
                if let Some(busy) = locks.get(next) { tx.lock_key(busy)?; }
                next = next.saturating_add(1);
            }
            for (index,pairs) in pairs { tx.unpair_many(table.oid,index,pairs)?; }
            let tids: Vec<Tid> = keyed.iter().map(|k| k.0).collect();
            tx.delete_many(table.oid,&tids)?;
            drop(slot);
            db.counters.deleted_many(table.oid,i64::try_from(tids.len()).unwrap_or(0));
            for tid in &tids { db.note_write(table.oid,Some(*tid),None)?; }
            self.count = self.count.saturating_add(tids.len());
        }
        Ok(())
    }
}

/// Entries to take out of an index: the encoded key, its values and the row.
type Pairs = Vec<(Vec<u8>,Arc<Row>,Tid)>;

impl Table {
    /// The locks that the keys of removed rows need, in the order of
    /// `reserve_keys`, and the entries of each index.
    fn removed_keys(&self, tx: &store::Txn, rows: &[(Tid,index::Keyed)]) -> Result<(Vec<Resource>,Vec<(u32,Pairs)>),SqlError> {
        let mut order: Vec<usize> = (0..self.indexes.len()).collect();
        order.sort_by_key(|&n| self.indexes.get(n).map_or(0,|x| x.oid));
        let mut locks = Vec::new();
        let mut pairs: Vec<(u32,Pairs)> = Vec::with_capacity(order.len());
        for &n in &order { pairs.push((self.indexes.get(n).map_or(0,|x| x.oid),Vec::with_capacity(rows.len()))); }
        for (tid,row) in rows {
            for (&n,(oid,pairs)) in order.iter().zip(&mut pairs) {
                let (Some(index),Some(key)) = (self.indexes.get(n),row.key(n)) else { continue; };
                if index.extra.access.is_some() {
                    for physical in index.physical(self,key)? { pairs.push((tx.encoded_key(*oid,&physical)?,Arc::new(physical),*tid)); }
                    continue;
                }
                let bytes = tx.encoded_key(*oid,key)?;
                if index.unique() && index.distinct(key) { locks.extend(tx.key_lock(*oid,Arc::new(bytes.clone()))); }
                pairs.push((bytes,Arc::new(key.clone()),*tid));
            }
        }
        Ok((locks,pairs))
    }
}
