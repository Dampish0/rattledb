//! One row by its key, without a transaction: a reader that needs no more than
//! this from an image doesn't have to be set up for anything else.
use super::*;

/// What is under a key.
pub enum Found {
    Nothing,
    /// The row, as `codec::decode_wanted` gives it.
    Row(Vec<Value>),
    /// A row of more bytes than the caller allows.
    Long,
}

/// A row that `rows_by_key` has found, or hasn't.
pub struct Sight {
    spot: crate::leaves::Spot<crate::leaves::RowEntry>,
    tid: Tid,
}

impl Sight {
    fn row(&self) -> Option<&[u8]> { self.stored().map(|(_,bytes)| bytes) }

    /// Which slot the row has, and its bytes.
    fn stored(&self) -> Option<(&u64,&[u8])> {
        let (tid,(slot,_,bytes)) = self.spot.find(&self.tid)?;
        if *tid == self.tid { Some((slot,bytes.as_slice())) } else { None }
    }

    /// The same for the row at `tid`, if this is it.
    pub(crate) fn at(&self, tid: Tid) -> Option<(&u64,&[u8])> { if self.tid == tid { self.stored() } else { None } }

    /// See `SnapshotGuard::show_by_key`.
    pub fn show(&self, shown: &[usize], longest: usize, each: &mut dyn FnMut(usize,Option<crate::codec::Field<'_>>) -> bool) -> Option<()> {
        let row = self.row()?;
        if row.len() > longest { return None; }
        crate::codec::show(row,shown,each)
    }
}

/// The version of a row that a statement found by a key.
pub struct Seen {
    pub tid: Tid,
    /// The slot of the row's identity and the number of this version, if they
    /// are those of the transaction's snapshot.
    pub(crate) mark: Option<(u64,u64)>,
    pub(crate) bytes: Bytes,
}

impl Seen {
    /// The whole row.
    pub fn row(&self) -> Result<Vec<Value>,SqlError> { crate::codec::decode_wanted(self.bytes.as_slice(),&[]) }

    /// What `SnapshotGuard::by_key` gives for it.
    pub fn found(&self, keep: &[bool], longest: usize) -> Result<Found,SqlError> {
        if self.bytes.len() > longest { return Ok(Found::Long); }
        crate::codec::decode_wanted(self.bytes.as_slice(),keep).map(Found::Row)
    }
}

impl SnapshotGuard {
    /// The row of `table` with `key` in its unique btree `index`, or the first
    /// one if the key only has the leading columns. `keep` says which values
    /// are wanted, and `longest` how many bytes the row may take.
    pub fn by_key(&self, table: u32, index: u32, key: &[Value], keep: &[bool], longest: usize) -> Result<Found,SqlError> {
        let Some(tid) = self.sought(index,key)? else { return Ok(Found::Nothing); };
        if let Some(live) = self.live() {
            let (_,_,bytes) = live.row(table,tid)?.ok_or_else(corrupt)?;
            if bytes.len() > longest { return Ok(Found::Long); }
            return crate::codec::decode_wanted(bytes.as_slice(),keep).map(Found::Row);
        }
        match self.finder(table)?.seek(&tid)? {
            Some((_,(_,_,bytes))) if bytes.len() > longest => Ok(Found::Long),
            Some((_,(_,_,bytes))) => crate::codec::decode_wanted(bytes.as_slice(),keep).map(Found::Row),
            None => Err(corrupt()),
        }
    }

    /// Give `each` the columns `shown` of the row with the encoded `key` in the
    /// unique btree `index` of `table`. See `codec::show`. None if it wasn't
    /// found at once or can't be shown so: then `by_key` tells what there is,
    /// and `each` may have been called.
    pub fn show_by_key(&self, table: u32, index: u32, key: &[u8], shown: &[usize], longest: usize,
        each: &mut dyn FnMut(usize,Option<crate::codec::Field<'_>>) -> bool) -> Option<()> {
        let pairs = &self.0.image.indexes.get(&index)?.pairs;
        let tid = pairs.glance(&(Key::of(key),(0,0)),false,|((k,tid),_)| if k.as_slice() == key { Some(*tid) } else { None })?;
        self.0.image.rows.get(&table)?.glance(&tid,true,|(at,(_,_,bytes))| {
            if *at != tid || bytes.len() > longest { return None; }
            crate::codec::show(bytes.as_slice(),shown,each)
        })
    }

    /// Look for the rows with `keys` as `show_by_key` does, for all at once.
    /// That is a good deal faster than one after the other.
    pub fn rows_by_key(&self, table: u32, index: u32, keys: &[Option<([u8; 9],usize)>]) -> Vec<Sight> {
        let image = &self.0.image;
        let (Some(index),Some(rows)) = (image.indexes.get(&index),image.rows.get(&table)) else { return Vec::new(); };
        let mut wanted = Vec::with_capacity(keys.len());
        for key in keys { wanted.push(key.as_ref().and_then(|(key,size)| Some((Key::of(key.get(..*size)?),(0,0))))); }
        let spots = index.pairs.spots(&wanted,false);
        let mut tids = Vec::with_capacity(keys.len());
        for (key,spot) in wanted.iter().zip(&spots) {
            tids.push(match key {
                Some(key) => spot.find(key).filter(|e| e.0.0 == key.0).map(|e| e.0.1),
                None => None,
            });
        }
        let mut sights = Vec::with_capacity(keys.len());
        let mut seen = 0u8;
        for (tid,spot) in tids.iter().zip(rows.spots(&tids,true)) {
            let sight = Sight { spot,tid: tid.unwrap_or_default() };
            if let Some(row) = sight.row() { seen ^= row.first().copied().unwrap_or(0); }
            sights.push(sight);
        }
        std::hint::black_box(seen);
        sights
    }

    /// Where that row is.
    fn sought(&self, index: u32, key: &[Value]) -> Result<Option<Tid>,SqlError> {
        if let Some(live) = self.live() { return live.sought(index,&btree::encode(&self.spec(index)?.columns,key)?,false); }
        let index = self.0.image.indexes.get(&index).ok_or_else(corrupt)?;
        let key = btree::encode(&index.spec.columns,key)?;
        let from = (Key::of(&key),(0,0));
        // A whole key that is there is mostly found at once.
        let near = index.pairs.glance(&from,false,|((k,tid),_)| if k.as_slice() == key.as_slice() { Some(*tid) } else { None });
        if near.is_some() { return Ok(near); }
        let mut at = None;
        index.pairs.walk(Some(&from),false,|((k,tid),_)| {
            if k.as_slice().starts_with(&key) { at = Some(*tid); }
            Ok(false)
        })?;
        Ok(at)
    }

    /// Where the rows with these keys are in the unique btree `index`, in the
    /// order of the keys. Faster than one after the other.
    pub(crate) fn sought_all(&self, index: u32, keys: &[&[Value]]) -> Result<Vec<Option<Tid>>,SqlError> {
        if self.is_live() {
            let mut tids = Vec::with_capacity(keys.len());
            for key in keys { tids.push(self.sought(index,key)?); }
            return Ok(tids);
        }
        let entries = self.0.image.indexes.get(&index).ok_or_else(corrupt)?;
        let mut wanted = Vec::with_capacity(keys.len());
        for key in keys { wanted.push(Some((Key::of(&btree::encode(&entries.spec.columns,key)?),(0,0)))); }
        let mut tids = Vec::with_capacity(keys.len());
        for ((spot,sought),key) in entries.pairs.spots(&wanted,false).iter().zip(&wanted).zip(keys) {
            let found = sought.as_ref().and_then(|sought| spot.find(sought).map(|e| if e.0.0 == sought.0 { Some(e.0.1) } else { None }));
            tids.push(match found {
                Some(tid) => tid,
                // It is not in memory, or on the edge of what was looked at.
                None => self.sought(index,key)?,
            });
        }
        Ok(tids)
    }

    /// The rows of `rel` at these places, as far as they are in memory.
    pub(crate) fn sights(&self, rel: u32, tids: &[Tid]) -> Vec<Sight> {
        if self.is_live() { return Vec::new(); }
        let Some(rows) = self.0.image.rows.get(&rel) else { return Vec::new(); };
        let wanted: Vec<Option<Tid>> = tids.iter().map(|tid| Some(*tid)).collect();
        rows.spots(&wanted,true).into_iter().zip(tids).map(|(spot,tid)| Sight { spot,tid: *tid }).collect()
    }

    /// The row with that key, and what tells this version of it from others.
    pub(crate) fn seen_by_key(&self, table: u32, index: u32, key: &[Value]) -> Result<Option<Seen>,SqlError> {
        let Some(tid) = self.sought(index,key)? else { return Ok(None); };
        if let Some(live) = self.live() {
            let (slot,version,bytes) = live.row(table,tid)?.ok_or_else(corrupt)?;
            return Ok(Some(Seen { tid,mark: Some((slot,version)),bytes }));
        }
        let rows = self.0.image.rows.get(&table).ok_or_else(corrupt)?;
        let near = rows.glance(&tid,true,|(at,(slot,version,bytes))| {
            if *at == tid { Some(Seen { tid,mark: Some((*slot,*version)),bytes: bytes.clone() }) } else { None }
        });
        if near.is_some() { return Ok(near); }
        match rows.get(&tid)? {
            Some((_,(slot,version,bytes))) => Ok(Some(Seen { tid,mark: Some((slot,version)),bytes })),
            None => Err(corrupt()),
        }
    }
}
