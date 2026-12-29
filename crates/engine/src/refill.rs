//! Statements that take or write all rows of a table give it a new file, as
//! in PostgreSQL, instead of changing the rows one by one.
use super::*;
use store::Tid;

/// A table with fewer rows keeps its file: a new one for it and for each of
/// its indexes would cost more.
const MANY: usize = 1000;
/// Rows that are written together.
const TOGETHER: usize = 4096;

impl Engine {
    /// Whether a new file is less work than a change of every row.
    pub(super) fn renewable(&self, t: &Table) -> Result<bool, SqlError> {
        if t.part.key.is_some() || t.kind() == "view" { return Ok(false); }
        let tx = self.tx()?;
        if t.schema == temporary::TEMP { return Ok(true); }
        // The pages count what is stored, the image what only this transaction has.
        let pages = usize::try_from(tx.relation_bytes(t.oid)?).unwrap_or(usize::MAX) / 8192;
        Ok(pages.saturating_mul(100) >= MANY || tx.about(t.oid).map_or(false, |n| n >= MANY))
    }

    /// Take out all rows of a table. The caller has it locked.
    pub(super) fn empty_table(&self, key: &str) -> Result<(), SqlError> {
        let table = self.tables.get(key).ok_or_else(no_transaction)?;
        let indexes: Vec<u32> = table.indexes.iter().map(|x| x.oid).collect();
        if self.clears(table)? && self.writer(key)?.1.as_mut().ok_or_else(no_transaction)?.clear_table(table.oid, &indexes)? {
            self.counters.truncated(table.oid);
            return Ok(());
        }
        let cancel = self.cancel.clone();
        let rows = table.scan(&self.tx()?, cancel.as_deref())?;
        for (tid, row) in rows {
            params::check_cancel(cancel.as_deref())?;
            let row = table.keyed(self, &row)?;
            table.remove(self.writer(key)?.1.as_mut().ok_or_else(no_transaction)?, self, tid, &row)?;
        }
        self.counters.truncated(table.oid);
        Ok(())
    }

    /// Whether TRUNCATE gives this table a new file.
    pub(super) fn clears(&self, t: &Table) -> Result<bool, SqlError> {
        Ok((!self.prepares() || t.schema == temporary::TEMP) && self.renewable(t)?)
    }

    /// Whether there can be a PREPARE TRANSACTION, which can only keep
    /// changes of rows.
    pub(super) fn prepares(&self) -> bool { self.settings.value("max_prepared_transactions").map_or(false, |n| n != "0") }

    /// Write `rows`, all that `t` has, to a new file, and leave the indexes
    /// to the caller. If that isn't worth it, the answer is no.
    pub(super) fn renew_heap(&self, t: &Table, rows: &[(Tid, Row)]) -> Result<bool, SqlError> {
        if t.schema == temporary::TEMP || !self.renewable(t)? { return Ok(false); }
        let mut batch = self.batch.try_borrow_mut().map_err(|_| no_transaction())?;
        let tx = batch.as_mut().ok_or_else(no_transaction)?;
        if !tx.clear_table(t.oid, &[])? { return Ok(false); }
        tx.keep_plain(t.oid, t.plain());
        for part in rows.chunks(TOGETHER) {
            self.check_cancel()?;
            let mut new: Vec<&[Value]> = Vec::with_capacity(part.len());
            for (_, row) in part { new.push(row); }
            tx.insert_many(t.oid, &new)?;
        }
        Ok(true)
    }

    /// Fill the empty indexes of `t` that are `wanted` from its rows.
    pub(super) fn refill_indexes(&self, t: &Table, wanted: &dyn Fn(&index::Index) -> bool) -> Result<(), SqlError> {
        for x in t.indexes.iter().filter(|x| wanted(x)) {
            let keys = x.entries(t, self, &Visibility::default())?;
            let cancel = self.cancel.clone();
            self.batch.try_borrow_mut().map_err(|_| no_transaction())?.as_mut().ok_or_else(no_transaction)?
                .refill_index(t.oid, x.oid, keys, || params::check_cancel(cancel.as_deref()))?;
        }
        Ok(())
    }

    /// Write the rows of `t` again. Their keys are what they were.
    pub(super) fn replace_rows(&self, t: &Table, rows: Vec<(Tid, Row)>) -> Result<(), SqlError> {
        if self.renew_heap(t, &rows)? {
            drop(rows);
            return self.refill_indexes(t, &|_| true);
        }
        self.batch.try_borrow_mut().map_err(|_| no_transaction())?.as_mut().ok_or_else(no_transaction)?.keep_plain(t.oid, t.plain());
        for (tid, row) in rows {
            self.check_cancel()?;
            let row = t.keyed(self, &row)?;
            t.rewrite(self.batch.try_borrow_mut().map_err(|_| no_transaction())?.as_mut().ok_or_else(no_transaction)?, self, tid, &row)?;
        }
        Ok(())
    }
}
