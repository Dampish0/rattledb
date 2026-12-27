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

impl SnapshotGuard {
    /// The row of `table` with `key` in its unique btree `index`, or the first
    /// one if the key only has the leading columns. `keep` says which values
    /// are wanted, and `longest` how many bytes the row may take.
    pub fn by_key(&self, table: u32, index: u32, key: &[Value], keep: &[bool], longest: usize) -> Result<Found,SqlError> {
        let index = self.0.image.indexes.get(&index).ok_or_else(corrupt)?;
        let key = btree::encode(&index.spec.columns,key)?;
        let from = (Key::of(&key),(0,0));
        let mut at = None;
        index.pairs.walk(Some(&from),false,|((k,tid),_)| {
            if k.as_slice().starts_with(&key) { at = Some(*tid); }
            Ok(false)
        })?;
        let Some(tid) = at else { return Ok(Found::Nothing); };
        match self.finder(table)?.seek(&tid)? {
            Some((_,(_,_,bytes))) if bytes.len() > longest => Ok(Found::Long),
            Some((_,(_,_,bytes))) => crate::codec::decode_wanted(bytes.as_slice(),keep).map(Found::Row),
            None => Err(corrupt()),
        }
    }
}
