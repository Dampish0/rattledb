//! The pairs of an index that is built from the rows of its table.
//!
//! Several threads read a part of the table each and sort what they found.
//! Then they merge it. A key of columns alone is put together from the stored
//! row, without its values.
use super::*;
use crate::index::{invalid, Index, Owner};
use store::{Alone, Arranged, Keys, Pile, Tid};

/// The values of keys that a user function made. It might make others the
/// next time, and an error has to name these.
type Made = Vec<(Tid, Row)>;

impl Index {
    /// Whether other threads can make the keys.
    fn portable(&self, db: &Engine) -> bool {
        self.extra.access.is_none() && self.spec.columns.iter().all(|c| query::parallel::plain(c.ty))
            && self.extra.expressions.values().chain(&self.extra.predicate).all(|(_, b)| db.portable(b))
    }

    /// Whether it is a btree of columns of all rows.
    fn plain(&self) -> bool { self.extra.access.is_none() && self.extra.predicate.is_none() && self.extra.expressions.is_empty() }

    /// The pairs of the rows of such an index, until `go` says no.
    fn collect(&self, table: &Table, db: &Engine, pile: &mut Pile, go: &dyn Fn() -> Result<(), SqlError>) -> Result<(), SqlError> {
        db.tx()?.pile(table.oid, table.columns.len(), &self.keys, &self.spec, pile, go, &mut |tid, row, pile| {
            table.complete(row);
            if let Some(key) = self.key(db, row)? { pile.add(&self.spec, &key, tid)?; }
            Ok(())
        })
    }

    /// Have the store refuse an index that it has no room for before all rows
    /// are read. The first ones show how long the keys are.
    fn sample(&self, table: &Table, db: &Engine) -> Result<(), SqlError> {
        if !self.plain() { return Ok(()); }
        let (mut first, asked) = (Pile::default(), std::cell::Cell::new(false));
        // An error is the end of the sample or comes again.
        let _ = self.collect(table, db, &mut first, &|| if asked.replace(true) { Err(invalid()) } else { Ok(()) });
        db.tx()?.sampled_keys(table.oid, &first)
    }

    /// The pairs of all rows that `db` reads, in the order of the tree. Gives
    /// up once `over` says that nobody needs them.
    fn pile(&self, table: &Table, db: &Engine, over: &dyn Fn() -> bool) -> Result<(Pile, Made), SqlError> {
        // Only an error of these names values.
        let routines = self.routines() && (self.unique() || self.owner == Owner::Primary);
        let mut kept = Vec::new();
        let mut pile = Pile::new(0);
        let go = || {
            params::check_cancel(db.cancel.as_deref())?;
            if over() { Err(invalid()) } else { Ok(()) }
        };
        if self.plain() {
            self.collect(table, db, &mut pile, &go)?;
        } else {
            self.visit(db, table, |tid, key| {
                if over() { return Err(invalid()); }
                if self.extra.access.is_none() { pile.add(&self.spec, &key, tid)?; }
                else { for physical in self.physical(table, &key)? { pile.add(&self.spec, &physical, tid)?; } }
                if routines { kept.push((tid, key)); }
                Ok(())
            })?;
        }
        pile.sort(&go)?;
        Ok((pile, kept))
    }

    /// The values of the key of a row.
    fn key_of(&self, table: &Table, db: &Engine, made: &Made, tid: Tid) -> Result<Row, SqlError> {
        if let Some((_, key)) = made.iter().find(|m| m.0 == tid) { return Ok(key.clone()); }
        let row = db.tx()?.get(table.oid, tid)?.ok_or_else(invalid)?;
        self.key(db, &table.completed(row))?.ok_or_else(invalid)
    }

    /// All pairs in the order of the tree, checked: no two of a unique index
    /// are equal. If some are, the error names the first ones in that order,
    /// however many threads there are.
    pub(super) fn entries(&self, table: &Table, db: &Engine, visible: &Visibility) -> Result<Keys, SqlError> {
        self.sample(table, db)?;
        let mut piles = Vec::new();
        let mut made = Vec::new();
        // Each thread sorts the pairs of the rows that it reads.
        let shared = self.portable(db) && query::parallel::maintained(&Execution::new(db), table, &|e: &Execution, turn: &query::parallel::Turn| {
            match self.pile(table, e.engine, &|| turn.over()) { Ok((pile, _)) => (Ok(()), pile), Err(e) => (Err(e), Pile::default()) }
        }, |pile| { piles.push(pile); Ok(()) })?;
        if !shared {
            let (pile, kept) = self.pile(table, db, &|| false)?;
            piles.push(pile);
            made = kept;
        }
        db.check_cancel()?;
        let alone = match (self.unique(), self.extra.options.nulls_equal) {
            (false, _) => Alone::None,
            (true, false) => Alone::WithoutNull,
            (true, true) => Alone::All,
        };
        let crew = query::parallel::maintainers(&Execution::new(db), table);
        let cancel = db.cancel.clone();
        let Arranged { keys, twin, null } = store::arranged(&piles, crew.size(), alone, &|| params::check_cancel(cancel.as_deref()))?;
        drop(piles);
        if let Some(tid) = twin {
            let values = self.key_of(table, db, &made, tid)?;
            return Err(self.duplicate(table, &values, db, true, visible));
        }
        // An index build can report a duplicate before ALTER validates NOT NULL.
        if let Some(tid) = null.filter(|_| self.owner == Owner::Primary) {
            let values = self.key_of(table, db, &made, tid)?;
            for (value, &i) in values.iter().zip(&self.keys) {
                if value.is_null() { return Err(db.contains_null(table, &table.columns.get(i).ok_or_else(invalid)?.name)); }
            }
        }
        Ok(keys)
    }
}
