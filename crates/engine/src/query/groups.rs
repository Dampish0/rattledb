//! All answers of a subquery at once. `SELECT avg(n) FROM b WHERE b.k = a.k`
//! gives for each `a.k` what `SELECT k, avg(n) FROM b GROUP BY k` has in one
//! of its rows, and that reads the table once for all of them.
//!
//! Only for totals that don't depend on the order of the rows, of rows that
//! nothing but equal values chooses. The rows of a group that no one asks for
//! may give an error here. Then this is no way to find the answers, and the
//! subquery runs for each question.

use super::*;
use std::collections::HashMap;
use bind::AggFunc;
use correlated::Split;
use hashing::Seed;

/// What the map takes for a number and a place.
const PLACE: usize = 32;

/// The answers to all questions that a subquery can be asked.
pub(crate) struct Groups {
    /// What to compute of the row that asks.
    keys: Vec<Bound>,
    /// Which answer a key has. A single whole number is a key by itself.
    numbers: HashMap<i64, usize, Seed>,
    others: HashMap<Vec<u8>, usize, Seed>,
    /// The values of the answers, one row after the other.
    totals: Vec<Value>,
    /// The answer where no row has the key: the totals of nothing.
    none: Arc<Vec<Row>>,
    /// Counts all this, until it's dropped.
    meter: memory::Meter,
}

/// Whether `b` reads nothing but the first `width` columns and the totals.
fn own(b: &Bound, width: usize) -> bool {
    let fits = match &b.kind {
        Kind::OuterAgg(_) | Kind::Extra(_) | Kind::Grouping(_) | Kind::Held(..) => false,
        kind => b.plan().is_none() && kind.column_slot().map_or(true, |i| i < width),
    };
    fits && b.children().into_iter().all(|c| own(c, width))
}

/// Whether a total is the same in whatever order the rows come, to the last
/// digit that is shown.
fn orderless(a: &AggSpec, width: usize) -> bool {
    use Type::*;
    if a.user.is_some() || !a.order.is_empty() || a.direct.is_some() || a.separator.is_some() { return false; }
    let whole = |b: &Bound| matches!(b.ty, Int2 | Int4 | Int8);
    let fits = match (a.func, &a.arg) {
        (AggFunc::CountStar | AggFunc::Count, _) => true,
        (AggFunc::BoolAnd | AggFunc::BoolOr, Some(_)) => true,
        (AggFunc::Stats(_), Some(_)) => !a.distinct,
        (AggFunc::Sum | AggFunc::Avg, Some(b)) => !a.distinct && (whole(b) || b.ty == Numeric),
        // Of equal values that look different, the first one would win. With
        // a scale of its own, a column has none.
        (AggFunc::Min | AggFunc::Max, Some(b)) => whole(b) || matches!(b.ty, Date | Timestamp | Timestamptz)
            || b.ty == Numeric && b.typmod >= 4 && b.kind.column_slot().is_some(),
        _ => false,
    };
    fits && a.arg.iter().chain(&a.filter).all(|b| own(b, width))
}

impl Groups {
    /// The answer for a row. `None` if the row has to ask the subquery.
    pub fn find(&self, e: &Execution, row: &[Value]) -> Option<Arc<Vec<Row>>> {
        let mut key = Vec::new();
        let mut number = None;
        for b in &self.keys {
            let v = eval::eval(e, b, row, &[]).ok()?;
            // It equals nothing.
            if v.is_null() { return Some(self.none.clone()); }
            number = hashing::whole(&v).filter(|_| self.keys.len() == 1);
            if number.is_none() { catalog::encode_key_part(&v, &mut key); }
        }
        let place = match number { Some(n) => self.numbers.get(&n), None => self.others.get(&key) };
        let Some(&n) = place else { return Some(self.none.clone()); };
        let width = self.none.first()?.len();
        let from = n.checked_mul(width)?;
        Some(Arc::new(vec![self.totals.get(from..from.checked_add(width)?)?.to_vec()]))
    }
}

impl Plan {
    /// Whether it computes totals of the rows that its WHERE lets pass, and
    /// nothing else.
    pub(super) fn totals(&self) -> bool {
        self.joins_only() && !self.inputs.is_empty() && self.marks.is_empty() && !self.pulled && !self.lifted && self.outer_slots.is_empty()
            && !self.aggregates.is_empty() && self.group.is_empty() && self.sets == [Vec::new()] && self.having.is_none()
            && self.windows.is_empty() && self.srfs.is_empty() && self.group_srfs.is_empty() && self.sort.is_empty()
            && self.distinct.is_none() && !self.with_ties && self.limit.is_none() && self.offset.is_none()
            && self.handed.is_empty() && self.within.is_empty()
            && self.targets.iter().all(|t| own(&t.bound, self.width)) && self.aggregates.iter().all(|a| orderless(a, self.width))
    }

    /// Finds all its answers at once. `None` if that can't be, or some group
    /// gives an error. The caller knows that it only has [`Plan::totals`] and
    /// is [`Plan::lasting`].
    pub(super) fn groups(&self, e: &Execution, most: usize) -> Result<Option<Groups>, SqlError> {
        if !self.inputs.iter().all(|i| i.steady(e)) { return Ok(None); }
        let Some(split) = Split::of(self).filter(|s| s.exact && s.sides.gates.is_empty()) else { return Ok(None); };
        // What can fail must do so for the rows that meet it, in its turn.
        if !split.inner.iter().chain(&split.sides.keys).all(join::quiet) { return Ok(None); }
        let mark = e.engine.memory.mark();
        let found = self.collect_groups(e, split, most);
        e.engine.memory.release(mark);
        match found {
            Err(error) if correlated::final_error(&error) => Err(error),
            Err(_) => Ok(None),
            Ok(found) => Ok(found),
        }
    }

    fn collect_groups(&self, e: &Execution, split: Split, most: usize) -> Result<Option<Groups>, SqlError> {
        let mut empty = self.clone();
        (empty.id, empty.fixed) = (Fixed(None, 1), Fixed(None, 1));
        let mut all = empty.clone();
        empty.inputs = Vec::new();
        empty.filter = Some(Bound::new(Kind::Const(Value::Bool(false)), Type::Bool, 0));
        let none = Arc::new(empty.execute(e, &[])?);
        if none.len() != 1 { return Ok(None); }
        all.filter = split.own;
        all.targets = split.inner.iter().map(|b| Target { name: String::new(), bound: b.clone(), wire: None, origin: None, domain: 0, collation: 0 })
            .chain(all.targets).collect();
        let parts = split.inner.len();
        all.group = split.inner;
        all.sets = vec![(0..parts).collect()];
        let meter = answers::meter(e);
        let mut found = Groups { keys: split.sides.keys, numbers: HashMap::with_hasher(Seed::default()),
            others: HashMap::with_hasher(Seed::default()), totals: Vec::new(), none, meter };
        for (n, mut row) in all.execute(e, &[])?.into_iter().enumerate() {
            e.engine.check_cancel()?;
            let answer = row.split_off(parts.min(row.len()));
            let mut bytes = PLACE;
            for v in &answer { bytes = bytes.saturating_add(std::mem::size_of::<Value>()).saturating_add(memory::value_bytes(v, 0)); }
            // No question equals a NULL, whose answer nobody will look for.
            if !row.iter().any(Value::is_null) {
                match row.as_slice() {
                    [v] if hashing::whole(v).is_some() => { if let Some(k) = hashing::whole(v) { found.numbers.insert(k, n); } }
                    _ => {
                        let mut key = Vec::new();
                        for v in &row { catalog::encode_key_part(v, &mut key); }
                        bytes = bytes.saturating_add(answers::PLACE).saturating_add(key.len());
                        found.others.insert(key, n);
                    }
                }
            }
            found.meter.keep(bytes)?;
            if found.meter.total() > most { return Ok(None); }
            found.totals.extend(answer);
        }
        Ok(Some(found))
    }
}
