//! Which commits the statements of a routine see on the concurrent path.
//!
//! In READ COMMITTED every statement of a VOLATILE routine reads the newest
//! commits, as each has a snapshot of its own in PostgreSQL. A STABLE or
//! IMMUTABLE one reads what the statement that called it reads.
//!
//! A query that calls a routine while it goes through rows must not have its
//! tables change under it. So it keeps the view that it began with, and the
//! routine works on another one, which has all changes of the transaction and
//! the newest commits (`Txn::hold_view`). The two become one when the query has
//! read its rows. A statement that writes or locks rows itself while it calls
//! the routine can't have two views: there the routine reads what its caller
//! does, and if it writes, the whole statement runs again on the serialized
//! path.
use super::*;

#[derive(Default)]
pub(super) struct Reading {
    /// A query is reading rows around the routine that runs here.
    pub nested: bool,
    /// That query keeps a view of its own, so the routine may change rows.
    pub apart: bool,
    /// A query is running here that lets what it calls work on another view.
    pub open: std::cell::Cell<bool>,
    /// The routine is STABLE or IMMUTABLE.
    pub steady: bool,
    /// What runs is a list of expressions that reads no table.
    pub alone: std::cell::Cell<bool>,
}

impl Engine {
    /// A statement of a routine starts.
    pub(super) fn advance(&mut self) -> Result<(),SqlError> {
        if self.confined() || self.reading.steady { return Ok(()); }
        self.renew()
    }

    /// Whether what runs here has to leave the rows alone that a query around
    /// it reads.
    pub(super) fn confined(&self) -> bool { self.reading.nested && !self.reading.apart }

    /// Read the newest commits from here on, unless the isolation level or
    /// the serialized path fixes what is read.
    pub(super) fn renew(&mut self) -> Result<(),SqlError> {
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.refresh_write()
    }

    /// Run a SELECT of a routine. An expression such as `new.v + 1` reads
    /// nothing, so it does without the newest commits.
    pub(super) fn select_advanced(&mut self,plan:&query::Plan) -> Result<Vec<Row>,SqlError> {
        let alone = plan.tableless();
        if !alone || plan.targets.iter().map(|t| &t.bound).chain(&plan.filter).any(Bound::can_call) { self.advance()?; }
        self.beside_rows(!alone,|| plan.execute(&Execution::new(self),&[]))
    }

    /// Evaluate something that reads rows, or only calls functions.
    pub(super) fn beside_rows<T>(&self,reads: bool,run: impl FnOnce() -> Result<T,SqlError>) -> Result<T,SqlError> {
        let before = self.reading.alone.replace(!reads);
        let opens = reads && !self.reading.open.get() && !self.confined() && self.tx()?.private_writer();
        let result = if opens { self.look_back() } else { Ok(()) };
        if opens { self.reading.open.set(true); }
        let result = result.and_then(|_| run());
        self.reading.alone.set(before);
        if opens {
            self.reading.open.set(false);
            if let Some(tx) = self.batch.try_borrow_mut().map_err(|_| no_transaction())?.as_mut() { tx.join_view(); }
        }
        result
    }

    /// Run a part of a query that needs the only view there is.
    pub(super) fn in_one_view<T>(&self,run: impl FnOnce() -> Result<T,SqlError>) -> Result<T,SqlError> {
        let open = self.reading.open.replace(false);
        let result = run();
        self.reading.open.set(open);
        result
    }
}
