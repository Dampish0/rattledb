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
    fn row(&self) -> Option<&[u8]> {
        let (tid,(_,_,bytes)) = self.spot.find(&self.tid)?;
        if *tid == self.tid { Some(bytes.as_slice()) } else { None }
    }

    /// See `SnapshotGuard::show_by_key`.
    pub fn show(&self, shown: &[usize], longest: usize, each: &mut dyn FnMut(usize,Option<crate::codec::Field<'_>>) -> bool) -> Option<()> {
        let row = self.row()?;
        if row.len() > longest { return None; }
        crate::codec::show(row,shown,each)
    }
}

impl SnapshotGuard {
    /// The row of `table` with `key` in its unique btree `index`, or the first
    /// one if the key only has the leading columns. `keep` says which values
    /// are wanted, and `longest` how many bytes the row may take.
    pub fn by_key(&self, table: u32, index: u32, key: &[Value], keep: &[bool], longest: usize) -> Result<Found,SqlError> {
        let Some(tid) = self.sought(index,key)? else { return Ok(Found::Nothing); };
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
        let index = self.0.image.indexes.get(&index).ok_or_else(corrupt)?;
        let key = btree::encode(&index.spec.columns,key)?;
        let from = (Key::of(&key),(0,0));
        let mut at = None;
        index.pairs.walk(Some(&from),false,|((k,tid),_)| {
            if k.as_slice().starts_with(&key) { at = Some(*tid); }
            Ok(false)
        })?;
        Ok(at)
    }

    /// The whole row, as it is stored, and where it is.
    pub fn row_by_key(&self, table: u32, index: u32, key: &[Value]) -> Result<Option<(Tid,Vec<Value>)>,SqlError> {
        let Some(tid) = self.sought(index,key)? else { return Ok(None); };
        match self.get(table,tid,&[])? {
            Some(row) => Ok(Some((tid,row))),
            None => Err(corrupt()),
        }
    }
}
