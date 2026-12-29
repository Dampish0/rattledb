//! ALTER TABLE that gives every row another value in one column, or takes one
//! out of them. The rows are made anew by several threads where the values
//! allow it, and none is decoded further than its new value needs.
use super::*;
use query::parallel::{self, Turn};
use store::{Patch, Raw, Rewritten, Tid, Txn};

/// What happens to a column of a table that has its new definition already.
pub(super) struct Remaking<'a> {
    /// How many columns the rows have so far, and the last ones that a row may
    /// have been stored without.
    pub width: usize,
    pub filled: Vec<Value>,
    /// The column that gets a value, or that is gone.
    pub slot: usize,
    /// What to evaluate over the old row, one after the other. The last one
    /// gives the value. None for a column that goes.
    pub values: Vec<&'a Bound>,
    /// Whether NULL is refused.
    pub required: bool,
}

/// What a thread has made: rows, and whether the one after them would have
/// a NULL where none may be.
type Made = (Rewritten, bool);

/// Whether threads can evaluate a call by themselves, though each call gives
/// another value: it takes nothing but random numbers.
fn chance(db: &Engine, b: &Bound) -> bool {
    match &b.kind {
        Kind::Call(name, args) => matches!(name.as_str(), "random" | "random_normal" | "#extgen_random_uuid" | "#x:uuid_generate_v4")
            && args.iter().all(|a| db.portable(a)),
        _ => false,
    }
}

impl Remaking<'_> {
    /// The columns that the new value is made of; empty for all of them.
    fn reads(&self) -> Vec<bool> {
        let mut keep = vec![false; self.width];
        for b in &self.values {
            for i in constraints::references(b) { if let Some(k) = keep.get_mut(i) { *k = true; } }
        }
        keep
    }

    /// The rows of the table as they are, with all their columns.
    pub fn old_rows(&self, db: &Engine, table: u32) -> Result<Vec<(Tid, Row)>, SqlError> {
        let mut rows = db.tx()?.scan_checked(table, || params::check_cancel(db.cancel.as_deref()))?;
        for (_, row) in &mut rows { self.complete(row); }
        Ok(rows)
    }

    fn complete(&self, row: &mut Row) {
        let rest = self.width.checked_sub(row.len()).and_then(|n| self.filled.len().checked_sub(n)).and_then(|from| self.filled.get(from..));
        row.extend(rest.unwrap_or_default().iter().cloned());
    }

    /// The new value for a row, within the limits of its column's type.
    fn value(&self, e: &Execution, column: &ColumnDef, row: &[Value]) -> Result<Value, SqlError> {
        let mut value = Value::Null;
        for b in &self.values { value = eval(e, b, row, &[])?; }
        self.fit(column, &mut value)?;
        Ok(value)
    }

    fn fit(&self, column: &ColumnDef, value: &mut Value) -> Result<(), SqlError> {
        apply_modifier(value, column.max_length)?;
        if column.small && matches!(value, Value::Int4(n) if i16::try_from(*n).is_err()) {
            return Err(SqlError::new("22003", "smallint out of range".to_string()));
        }
        Ok(())
    }

    /// Make the new rows of all that `tx` reads. `next` says whether to go on,
    /// and `value` gives a row's new value, or none if the table can't have it.
    fn make<F>(&self, tx: &Txn, table: u32, patch: &Patch, keep: &[bool], mut value: F) -> (Result<(), SqlError>, Made)
    where F: FnMut(&[Value]) -> Result<Next, SqlError> {
        let (mut rows, mut refused) = (Rewritten::default(), false);
        let decodes = keep.is_empty() || keep.contains(&true);
        let mut row = Row::new();
        let result = tx.visit_raw(table, |tid, raw: &Raw<'_>| {
            if decodes {
                raw.values(keep, &mut row)?;
                if row.len() < self.width { self.complete(&mut row); }
            }
            match value(&row)? {
                Next::Value(v) => rows.add(tid, raw, patch, Some(&v))?,
                Next::Without => rows.add(tid, raw, patch, None)?,
                Next::Refused => { refused = true; return Ok(false); }
                Next::Over => return Ok(false),
            }
            Ok(true)
        });
        (result, (rows, refused))
    }
}

/// What comes of a row.
enum Next {
    /// It has this value in the column.
    Value(Value),
    /// It lacks the column.
    Without,
    /// It would have a NULL that is not allowed.
    Refused,
    /// Nobody needs it.
    Over,
}

impl Engine {
    /// Write the rows of a table with its new definition to a new file, and
    /// the entries of those indexes that `keeps` names. False if it takes the
    /// long way, row by row, and then nothing has happened.
    pub(super) fn remake(&self, t: &Table, w: &Remaking, keeps: &dyn Fn(&index::Index) -> bool) -> Result<bool, SqlError> {
        if t.schema == temporary::TEMP || !self.renewable(t)? || !self.tx()?.remakes(t.oid) { return Ok(false); }
        let patch = Patch::new(w.width, &w.filled, w.slot, t.plain())?;
        let gone = w.values.is_empty();
        let column = if gone { None } else { Some(t.columns.get(w.slot).ok_or_else(no_transaction)?) };
        let domain = column.map_or(0, |c| c.domain);
        let refused = || match column { Some(c) => self.contains_null(t, &c.name), None => no_transaction() };
        let mut parts: Vec<Rewritten> = Vec::new();
        if domain == 0 && w.values.iter().all(|b| self.portable_with(b, &|b| chance(self, b))) {
            let keep = w.reads();
            let work = |e: &Execution, turn: Option<&Turn>| {
                let next = |row: &[Value]| {
                    params::check_cancel(e.engine.cancel.as_deref())?;
                    if turn.map_or(false, |t| t.over()) { return Ok(Next::Over); }
                    let Some(c) = column else { return Ok(Next::Without); };
                    let value = w.value(e, c, row)?;
                    Ok(if value.is_null() && w.required { Next::Refused } else { Next::Value(value) })
                };
                match e.engine.tx() {
                    Ok(tx) => w.make(&tx, t.oid, &patch, &keep, next),
                    Err(error) => (Err(error), Made::default()),
                }
            };
            // Numbers that follow from a seed come in the order of the rows.
            let seeded = self.seeded()? && !w.values.iter().all(|b| self.portable(b));
            let own = Execution::new(self);
            let mut take = |(rows, null): Made| {
                parts.push(rows);
                if null { Err(refused()) } else { Ok(()) }
            };
            if seeded || !parallel::maintained(&own, t, &|e: &Execution, turn: &Turn| work(e, Some(turn)), &mut take)? {
                let (result, made) = work(&own, None);
                result?;
                take(made)?;
            }
        } else {
            // What it runs may use the transaction, so the rows come from a
            // view of their own.
            let (view, typed) = {
                let tx = self.tx()?;
                tx.read_relation(t.oid)?;
                (tx.apart()?, w.width == w.slot)
            };
            let (Some(view), Some(c)) = (view, column) else { return Ok(false); };
            let reader = Txn::part_reader(view, 0, 1);
            let plain = c.generated.is_none();
            let (result, (rows, null)) = w.make(&reader, t.oid, &patch, &[], |row| {
                self.check_cancel()?;
                let mut value = Value::Null;
                for b in &w.values { value = eval(&Execution::new(self), b, row, &[])?; }
                if typed && plain { self.check_typed(domain, c.ty, &value)?; }
                if value.is_null() && w.required { return Ok(Next::Refused); }
                if !typed { self.check_domain(domain, &value)?; }
                w.fit(c, &mut value)?;
                Ok(Next::Value(value))
            });
            result?;
            if null { return Err(refused()); }
            parts.push(rows);
        }
        let kept: Vec<u32> = t.indexes.iter().filter(|x| keeps(x)).map(|x| x.oid).collect();
        let crew = parallel::maintainers(&Execution::new(self), t);
        let cancel = self.cancel.clone();
        self.batch.try_borrow_mut().map_err(|_| no_transaction())?.as_mut().ok_or_else(no_transaction)?
            .remake(t.oid, parts, &kept, crew.size(), &mut || params::check_cancel(cancel.as_deref()))?;
        Ok(true)
    }

    /// Whether the entries of an index stay what they are if only the column
    /// `slot` of its table's rows differs, or is `gone` from a table with the
    /// definition `t`.
    pub(super) fn unmoved(&self, t: &Table, x: &index::Index, slot: usize, gone: bool) -> bool {
        // Of an expression over whole rows it isn't sure what it says.
        !x.extra.invalid && (gone || !x.keys.contains(&slot) && !x.extra.include.contains(&slot))
            && x.extra.expressions.values().chain(&x.extra.predicate).all(|(_, b)| {
                let reads = constraints::references(b);
                self.portable(b) && if gone { reads.len() < t.columns.len() } else { !reads.contains(&slot) }
            })
    }

    /// Give the rows of `t` another value in one column, or none. All its
    /// indexes follow and keep their numbers.
    pub(super) fn reshape(&self, t: &Table, w: &Remaking, gone: bool) -> Result<bool, SqlError> {
        if !self.remake(t, w, &|x| self.unmoved(t, x, w.slot, gone))? { return Ok(false); }
        self.refill_indexes(t, &|x| !self.unmoved(t, x, w.slot, gone))?;
        Ok(true)
    }
}
