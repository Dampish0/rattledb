//! Subqueries that compare a column of their own with one of the query
//! around them, as in `EXISTS (SELECT 1 FROM b WHERE b.aid = a.id)`.
//!
//! Read once for each outer row, their tables would be scanned as often.
//! If an index finds what one outer row asks for, that is how the first
//! thousand are answered, and all if it has the few rows of a LIMIT next to
//! each other. Otherwise from the second row on, the rows that pass the subquery's own conditions
//! are kept for the statement, by the values that have to be equal. The
//! subquery then runs over the few that match, and applies its whole WHERE
//! to them again. PostgreSQL gets there with semi-joins, hashed subplans
//! and Memoize.
//!
//! `EXISTS` often asks for nothing but equal values. Then only those are
//! kept, and nothing has to run for an outer row.
//!
//! Whatever could make the kept rows differ from those that a new scan
//! gives, or raise an error that the plain way would not, leaves the
//! subquery to be read the plain way.

use super::*;
use bind::CmpOp;
use query::Plan;
use hashing::{Seed, Set};
use std::collections::HashMap;
use std::sync::Arc;

/// How much the kept rows of one subquery may take.
const KEPT_BYTES: usize = 128 * 1024 * 1024;

/// How many times as much reading [`listed`] has to save.
const PART: f64 = 4.0;

/// What it takes to run a join once more, beside the rows that it reads, as
/// [`join::order::work`] counts.
const RUN: f64 = 1000.0;

/// How often an index finds the rows before they are kept: a few lookups cost
/// less than a big table.
pub(super) const LOOKUPS: usize = 1000;

/// How many first rows an index finds sooner than the kept rows are sorted.
const FIRST: i64 = 32;

/// Of how many rows of a key the index gives the first ones sooner.
const CROWD: usize = 32;

/// How many outer rows may ask for a key with fewer before those are kept.
const TRIES: usize = 8;

/// The rows of a subquery by the values that outer rows are compared with.
pub(crate) struct Matches {
    sides: Sides,
    places: HashMap<Vec<u8>, Arc<Vec<Row>>, Seed>,
    none: Arc<Vec<Row>>,
}

/// What a subquery's WHERE asks of the row around it.
pub(super) struct Sides {
    /// Conditions that read outer columns only.
    pub(super) gates: Vec<Bound>,
    /// The outer sides of the equalities.
    pub(super) keys: Vec<Bound>,
}

/// For which outer rows an `EXISTS` holds.
pub(crate) struct Known {
    sides: Sides,
    /// The other sides of the equalities.
    found: Set,
}

/// The parts of a subquery's WHERE.
pub(super) struct Split {
    /// Conditions on its own rows.
    pub(super) own: Option<Bound>,
    /// Its own sides of the equalities.
    pub(super) inner: Vec<Bound>,
    pub(super) sides: Sides,
    /// Whether these are all that it asks for, and equal keys say that the
    /// values are equal.
    pub(super) exact: bool,
}

/// What a statement knows about one of its subqueries.
#[derive(Clone)]
pub(crate) enum Seen {
    /// It ran this often, the plain way.
    Ran(usize),
    Plain,
    Kept(Arc<Matches>),
    /// Only for `EXISTS`.
    Known(query::Mine<Known>),
}

/// Which columns `b` reads: its own query's, before `width`, and outer ones.
/// `None` if it reads more than columns.
fn reads(b: &Bound, width: usize) -> Option<(bool, bool)> {
    match &b.kind {
        Kind::Agg(_) | Kind::OuterAgg(_) | Kind::Extra(_) | Kind::Grouping(_) => return None,
        kind => if let Some(i) = kind.column_slot() { return Some((i < width, i >= width)); },
    }
    let mut all = (false, false);
    for c in b.children() {
        let (own, outer) = reads(c, width)?;
        all = (all.0 || own, all.1 || outer);
    }
    Some(all)
}

/// Whether `b` gives the same value every time, from the first `width`
/// columns alone.
pub(super) fn local(b: &Bound, width: usize) -> bool {
    query::repeatable(b) && matches!(reads(b, width), Some((_, false)))
}

/// `None` when a part is NULL, which equals nothing.
fn key(e: &Execution, parts: &[Bound], row: &[Value]) -> Result<Option<Vec<u8>>, SqlError> {
    let mut key = Vec::new();
    for b in parts {
        let v = eval(e, b, row, &[])?;
        if v.is_null() { return Ok(None); }
        catalog::encode_key_part(&v, &mut key);
    }
    Ok(Some(key))
}

/// One more than the last column that `b` reads.
fn end(b: &Bound) -> usize {
    let mut last = b.kind.column_slot().map_or(0, |i| i.saturating_add(1));
    for c in b.children() { last = last.max(end(c)); }
    last
}

/// Makes `b`, which reads outer columns only, read them from the outer row
/// alone.
fn outside(b: &Bound, width: usize) -> Option<Bound> {
    let places: Vec<usize> = (0..end(b)).map(|i| i.saturating_sub(width)).collect();
    let mut b = b.clone();
    join::relocate(&mut b, &places).then_some(b)
}

impl Split {
    /// `None` if the condition has no part that equates the two sides.
    pub(super) fn of(plan: &Plan) -> Option<Split> {
        let width = plan.width;
        let (mut own, mut gates, mut keys, mut inner, mut exact) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), true);
        for term in access::terms(plan.filter.as_ref()) {
            if !query::repeatable(term) {
                // A nested query is left to the matching rows. Anything
                // else has to run as often as it would.
                if !term.queries() { return None; }
                exact = false;
                continue;
            }
            match reads(term, width) {
                Some((true, false)) => { own.push(term.clone()); continue; }
                Some((false, _)) => { gates.push(outside(term, width)?); continue; }
                Some((true, true)) => if let Kind::Cmp(CmpOp::Eq, a, b) = &term.kind {
                    let pair = match (reads(a, width), reads(b, width)) {
                        _ if !hashing::alike(a.ty, b.ty) => None,
                        (Some((true, false)), Some((false, true))) => Some((a, b)),
                        (Some((false, true)), Some((true, false))) => Some((b, a)),
                        _ => None,
                    };
                    if let Some((mine, theirs)) = pair {
                        inner.push((**mine).clone());
                        keys.push(outside(theirs, width)?);
                        exact = exact && in_list::keyed(a.ty, b.ty);
                        continue;
                    }
                },
                None => {}
            }
            exact = false;
        }
        if keys.is_empty() { return None; }
        let own = own.into_iter().reduce(|a, b| Bound::new(Kind::And(Box::new(a), Box::new(b)), Type::Bool, 0));
        Some(Split { own, inner, sides: Sides { gates, keys }, exact })
    }
}

/// Takes out of the sub-queries in the WHERE `b` what they ask of the row
/// around them alone. In `a NOT IN (SELECT v FROM t WHERE x > 1 AND k = 2)`
/// with an outer `x`, the sub-query is then the same for every row, and `x > 1`
/// decides whether it counts: PostgreSQL's one-time filter. Rows have `width`
/// columns, those further out included.
pub(super) fn part(db: &Engine, b: &mut Bound, width: usize) {
    let (gate, all) = match &mut b.kind {
        Kind::And(x, y) | Kind::Or(x, y) => {
            part(db, x, width);
            return part(db, y, width);
        }
        Kind::Not(x) => return part(db, x, width),
        Kind::Exists(plan) => (plan.gate(db, width), false),
        Kind::Quantified { left, ty, all, plan, .. } if query::repeatable(left)
            && matches!(plan.targets.as_slice(), [t] if t.bound.ty == *ty) => (plan.gate(db, width), *all),
        _ => return,
    };
    let Some(gate) = gate else { return; };
    let pos = b.pos;
    // Of no rows, anything is true of all and nothing of any.
    let gate = Bound::new(Kind::IsBool { operand: Box::new(gate), value: Some(true), negated: all }, Type::Bool, pos);
    let rest = std::mem::replace(b, Bound::new(Kind::Const(Value::Null), Type::Bool, pos));
    let (gate, rest) = (Box::new(gate), Box::new(rest));
    *b = Bound::new(if all { Kind::Or(gate, rest) } else { Kind::And(gate, rest) }, Type::Bool, pos);
}

impl Plan {
    /// The conditions on the row around it, of `outer` columns, if without
    /// them it has the same rows for each. It then no longer has them. All
    /// that can fail or change stays where it is.
    fn gate(&mut self, db: &Engine, outer: usize) -> Option<Bound> {
        if self.alone() || self.id.0.is_none() || !self.one_block() || !self.leaves_one() { return None; }
        let (mut gates, mut own) = (Vec::new(), Vec::new());
        for term in access::terms(self.filter.as_ref()) {
            if !join::quiet(term) { return None; }
            match reads(term, self.width)? {
                (true, true) => return None,
                (false, true) => gates.push(outside(term, self.width)?),
                (_, false) => own.push(term.clone()),
            }
        }
        if gates.is_empty() || !self.targets.iter().map(|t| &t.bound).chain(self.sort.iter().map(|k| &k.bound)).all(join::quiet)
            || !self.steady(&query::Execution::new(db)) { return None; }
        let and = |a: Bound, b: Bound| Bound::new(Kind::And(Box::new(a), Box::new(b)), Type::Bool, 0);
        let before = std::mem::replace(&mut self.filter, own.into_iter().reduce(and));
        let mut read = vec![false; outer];
        if !self.reads_around(&mut read) || read.contains(&true) {
            self.filter = before;
            return None;
        }
        self.fixed.0 = self.id.0;
        gates.into_iter().reduce(and)
    }
}

impl Sides {
    /// Whether no row can match `outer`, as far as the conditions on it say.
    fn shut(&self, e: &Execution, outer: &[Value]) -> Result<bool, SqlError> {
        for g in &self.gates {
            if !holds(e, g, outer, &[])? { return Ok(true); }
        }
        Ok(false)
    }

    /// Whether another thread can evaluate them, and they can't fail there.
    fn portable(&self, db: &Engine) -> bool { self.gates.iter().chain(&self.keys).all(|b| join::quiet(b) && db.portable(b)) }
}

impl Known {
    /// Also returns how many bytes it takes.
    fn collect(plan: &Plan, e: &Execution, split: Split) -> Result<(Known, usize), SqlError> {
        let Split { own, inner, sides, .. } = split;
        let single = inner.len() == 1;
        let targets = inner.into_iter().map(|bound| Target { name: String::new(), bound, wire: None, origin: None, domain: 0, collation: 0 }).collect();
        let reading = Plan::reading(plan.inputs.clone(), plan.width, own, targets);
        let (mut found, mut held) = (Set::default(), 0usize);
        if single {
            let mark = e.engine.memory.mark();
            let gathered = reading.gathered(e)?;
            e.engine.memory.release(mark);
            if let Some(g) = gathered {
                held = found.take(g.numbers);
                return Ok((Known { sides, found }, held));
            }
        }
        let rows = reading.execute(&e.within(KEPT_BYTES), &[])?;
        for row in rows {
            e.engine.check_cancel()?;
            if row.iter().any(Value::is_null) { continue; }
            let bytes = match row.as_slice() {
                [v] if single => found.add(v),
                _ => {
                    let mut key = Vec::new();
                    for v in &row { catalog::encode_key_part(v, &mut key); }
                    found.add_key(key)
                }
            };
            held = held.saturating_add(bytes).saturating_add(query::KEY);
        }
        Ok((Known { sides, found }, held))
    }

    fn holds(&self, e: &Execution, outer: &[Value]) -> Result<bool, SqlError> {
        if self.found.is_empty() || self.sides.shut(e, outer)? { return Ok(false); }
        if let [k] = self.sides.keys.as_slice() {
            let v = eval(e, k, outer, &[])?;
            return Ok(!v.is_null() && self.found.has(&v));
        }
        Ok(key(e, &self.sides.keys, outer)?.map_or(false, |k| self.found.has_key(&k)))
    }
}

impl Known {
    /// Whether an outer row with this number in its column is one of them,
    /// where [`numbered`] says that this is all there is to ask.
    pub fn meets(&self, n: i64) -> bool { self.found.has_number(n) }
}

/// The subquery of an `EXISTS` or `NOT EXISTS`.
fn asked(b: &Bound) -> Option<&Plan> {
    match &b.kind {
        Kind::Not(b) => asked(b),
        Kind::Exists(plan) => Some(&**plan),
        _ => None,
    }
}

/// What `EXISTS (SELECT … WHERE b.aid = a.id AND …)` asks of the row `a`, as a
/// list of the values that the query's own conditions leave for `b.aid`. Rows
/// that aren't in it don't pass; the others are still to be tested. None if
/// that takes a good part of `worth`, the rows that would be read otherwise, or
/// finds more than `most` values.
pub(super) fn listed(e: &Execution, term: &Bound, width: usize, worth: usize, most: usize) -> Result<Option<Bound>, SqlError> {
    let Kind::Exists(plan) = &term.kind else { return Ok(None); };
    if e.planning || plan.alone() || !e.missing.is_empty() || !plan.only_asks() || !plan.steady(e) { return Ok(None); }
    let Some(Split { own, inner, sides, .. }) = Split::of(plan) else { return Ok(None); };
    if own.is_none() || !sides.gates.is_empty() || sides.keys.iter().any(|k| end(k) > width) { return Ok(None); }
    let Some(cost) = join::order::work(e, &plan.inputs, own.as_ref(), plan.width, &[])? else { return Ok(None); };
    if cost * PART > worth as f64 { return Ok(None); }
    let types: Vec<Type> = inner.iter().map(|b| b.ty).collect();
    let targets = inner.into_iter().map(|bound| Target { name: String::new(), bound, wire: None, origin: None, domain: 0, collation: 0 }).collect();
    let rows = match Plan::reading(plan.inputs.clone(), plan.width, own, targets).execute(&e.within(KEPT_BYTES), &[]) {
        Ok(rows) => rows,
        Err(error) if final_error(&error) => return Err(error),
        Err(_) => return Ok(None),
    };
    let mut seen = std::collections::HashSet::new();
    let mut kept = Vec::new();
    for row in rows {
        let mut key = Vec::new();
        for v in &row { catalog::encode_key_part(v, &mut key); }
        if !seen.insert(key) { continue; }
        if kept.len() >= most { return Ok(None); }
        kept.push(row.into_iter().zip(types.iter().copied()).collect());
    }
    Ok(Some(given::among(&sides.keys, kept, term.pos)))
}

/// Whether `b` is an `EXISTS` or the opposite of one.
pub(super) fn asks(b: &Bound) -> bool { asked(b).is_some() }

/// For an `EXISTS` that the statement knows the answers to by one whole
/// number of the row: the column that has it, one of the first `width`, the
/// answers, and whether the condition is the opposite.
pub(super) fn numbered(e: &Execution, b: &Bound, width: usize) -> Option<(usize, query::Mine<Known>, bool)> {
    if e.planning || !e.missing.is_empty() { return None; }
    let (mut b, mut not) = (b, false);
    while let Kind::Not(x) = &b.kind { b = x; not = !not; }
    let Kind::Exists(plan) = &b.kind else { return None; };
    if plan.alone() { return None; }
    let Some(Seen::Known(known)) = e.memo().ok()?.matches.get(&plan.id.0?).cloned() else { return None; };
    let [k] = known.sides.keys.as_slice() else { return None; };
    if !known.sides.gates.is_empty() || !known.found.numbers_only() || !hashing::numbered(k.ty) { return None; }
    Some((by_column::slot(k, width)?, known, not))
}

/// Finds out for which rows of a table with `width` columns the `EXISTS`
/// in `filter` holds, so that arrays can tell. The columns that
/// the filter reads are marked then. False if that can't be, or the rest of
/// the filter asks for more than columns.
///
/// `rows` is how many the table has. The other conditions come before the
/// `EXISTS` and may leave few of them, so then its table may have no more.
///
/// The subquery is read as a whole, which [`Plan::known`] would do as well
/// when the second row asks or, if an index finds its rows, after
/// [`LOOKUPS`]. So this is for a table with more rows, all of which ask.
pub(super) fn foretold(e: &Execution, filter: &Bound, outer: &[Value], width: usize, rows: usize, read: &mut [bool]) -> Result<bool, SqlError> {
    let terms = access::terms(Some(filter));
    let Some(term) = terms.iter().find(|t| asked(t).is_some()) else { return Ok(false); };
    let Some(plan) = asked(term) else { return Ok(false); };
    let Some(id) = plan.id.0 else { return Ok(false); };
    if e.planning || plan.alone() || !e.missing.is_empty() || !plan.only_asks() || !plan.steady(e) { return Ok(false); }
    for t in &terms {
        if std::ptr::from_ref(*t).addr() == std::ptr::from_ref(*term).addr() { continue; }
        if !query::repeatable(t) || t.can_call() || !query::mark_columns(t, read) { return Ok(false); }
    }
    if terms.len() > 1 && !small(e, plan, rows)? { return Ok(false); }
    if !matches!(e.memo()?.matches.get(&id), Some(Seen::Known(_))) {
        match plan.learn(e, id, false) {
            Err(error) if final_error(&error) => return Err(error),
            Ok(Some(_)) => {}
            _ => return Ok(false),
        }
    }
    let Some((slot, ..)) = numbered(e, term, width) else { return Ok(false); };
    if let Some(r) = read.get_mut(slot) { *r = true; }
    Ok(true)
}

/// Whether the subquery's table has at most `rows` rows.
fn small(e: &Execution, plan: &query::Plan, rows: usize) -> Result<bool, SqlError> {
    let Some((table, _)) = plan.base(e.engine)? else { return Ok(false); };
    Ok(table.oid >= join::FIRST_USER && e.engine.tx()?.about(table.oid).map_or(false, |n| n <= rows))
}

/// The value of a subquery that the statement knows already.
pub(crate) fn given(e: &Execution, b: &Bound) -> Option<Value> {
    let Kind::Scalar(plan) = &b.kind else { return None; };
    if plan.targets.len() != 1 { return None; }
    let rows = e.memo().ok()?.rows.get(&plan.fixed.0?)?.clone();
    match rows.as_slice() {
        [] => Some(Value::Null),
        [row] => row.first().cloned(),
        _ => None,
    }
}

/// Finds out the values of all subqueries in `b`. False if one of them has
/// to wait until a row needs it, because it depends on the row, fails, or
/// does more than to read a table.
pub(super) fn settled(e: &Execution, b: &Bound) -> Result<bool,SqlError> {
    if let Kind::Scalar(plan) = &b.kind {
        if given(e,b).is_some() { return Ok(true); }
        if e.planning || !plan.alone() || plan.targets.len() != 1 || !plan.only_reads() { return Ok(false); }
        return match plan.subquery(e,&[],&[]) {
            Ok(rows) => Ok(rows.len() <= 1),
            Err(error) if final_error(&error) => Err(error),
            Err(_) => Ok(false),
        };
    }
    if b.plan().is_some() { return Ok(false); }
    for c in b.children() { if !settled(e,c)? { return Ok(false); } }
    Ok(true)
}

/// Says that a condition will be tested for many rows, `rows` in all. An
/// `EXISTS` in it then doesn't wait for a second row to ask before it reads its
/// table for all of them, unless other conditions may leave few.
pub(super) fn expected(e: &Execution, filter: Option<&Bound>, rows: usize) -> Result<(), SqlError> {
    let terms = access::terms(filter);
    let Some(plan) = terms.iter().find_map(|t| asked(t)) else { return Ok(()); };
    if terms.len() > 1 && !small(e, plan, rows)? { return Ok(()); }
    let Some(id) = plan.id.0 else { return Ok(()); };
    if e.planning || plan.alone() || !e.missing.is_empty() || !plan.only_asks() || !plan.steady(e) { return Ok(()); }
    e.memo()?.matches.entry(id).or_insert(Seen::Ran(1));
    Ok(())
}

/// Whether other threads might test this part of a WHERE, with the answers
/// that [`answered`] gets.
pub(super) fn answerable(db: &Engine, term: &Bound) -> bool {
    if let Some(plan) = asked(term) { return !plan.alone() && plan.only_asks(); }
    match &term.kind {
        Kind::Quantified { left, op, ty, all, plan } => matches!((op, all), (CmpOp::Eq, false) | (CmpOp::NotEq, true)) && in_list::keyed(left.ty, *ty) && db.portable(left) && plan.alone() && plan.one_block() && plan.unlimited()
            && plan.filter.iter().chain(plan.targets.iter().map(|t| &t.bound)).all(join::repeatable),
        _ => false,
    }
}

/// Reads what the subquery of an [`answerable`] condition gives, for a
/// statement that tests `rows` rows. False if that isn't worth it or fails,
/// which is left to the row that needs it.
pub(super) fn answered(e: &Execution, term: &Bound, rows: usize) -> Result<bool, SqlError> {
    let Some(plan) = term.plan().or_else(|| asked(term)) else { return Ok(false); };
    if let (Some(plan), Some(id)) = (asked(term), plan.id.0) {
        if matches!(e.memo()?.matches.get(&id), Some(Seen::Known(_))) { return plan.foresee(e); }
    }
    let Some((table, _)) = plan.base(e.engine)? else { return Ok(false); };
    if table.oid < join::FIRST_USER || e.engine.tx()?.about(table.oid).map_or(true, |n| n > rows) { return Ok(false); }
    let done = match &term.kind {
        Kind::Quantified { ty, plan, .. } => plan.members(e, plan.targets.first().map_or(*ty, |t| t.bound.ty), *ty).map(|m| m.is_some()),
        _ => plan.foresee(e),
    };
    match done {
        Err(error) if !final_error(&error) => Ok(false),
        done => done,
    }
}

/// An error that the statement has to end with, whoever meets it.
pub(super) fn final_error(e: &SqlError) -> bool { matches!(e.code, "57014" | "57P01" | "54001") }

impl Matches {
    /// `None` if the condition has no part that equates the two sides.
    fn collect(plan: &Plan, e: &Execution, outer: usize) -> Result<Option<Matches>, SqlError> {
        let width = plan.width;
        let Some(Split { own, inner, sides, .. }) = Split::of(plan) else { return Ok(None); };
        let mut places: HashMap<Vec<u8>, Vec<Row>, Seed> = HashMap::default();
        for mut row in plan.sources(own).execute(&e.within(KEPT_BYTES), &[])? {
            e.engine.check_cancel()?;
            row.resize(width.saturating_add(outer), Value::Null);
            let Some(k) = key(e, &inner, &row)? else { continue; };
            row.truncate(width);
            places.entry(k).or_default().push(row);
        }
        Ok(Some(Matches { sides, none: Arc::new(Vec::new()),
            places: places.into_iter().map(|(k, rows)| (k, Arc::new(rows))).collect() }))
    }

    fn find(&self, e: &Execution, outer: &[Value]) -> Result<Arc<Vec<Row>>, SqlError> {
        if self.places.is_empty() || self.sides.shut(e, outer)? { return Ok(self.none.clone()); }
        let found = key(e, &self.sides.keys, outer)?.and_then(|k| self.places.get(&k));
        Ok(found.unwrap_or(&self.none).clone())
    }
}

impl Plan {
    /// Its sources' rows that pass `filter`, with every column.
    fn sources(&self, filter: Option<Bound>) -> Plan {
        let targets = (0..self.width).map(|i| Target { name: String::new(), bound: Bound::new(Kind::Column(i), Type::Text, 0),
            wire: None, origin: None, domain: 0, collation: 0 }).collect();
        Plan::reading(self.inputs.clone(), self.width, filter, targets)
    }

    /// Whether nothing but its WHERE matters to an `EXISTS`: its list can't
    /// fail or do anything.
    fn only_asks(&self) -> bool { self.one_block() && self.leaves_one() && self.filter.is_some() && self.targets.iter().all(|t| join::quiet(&t.bound)) }

    /// Whether it returns a row beside `row`.
    pub(crate) fn exists(&self, e: &Execution, row: &[Value], aggregates: &[Value]) -> Result<bool, SqlError> {
        match self.known(e, row)? {
            Some(found) => Ok(found),
            None => Ok(!self.subquery(e, row, aggregates)?.is_empty()),
        }
    }

    /// Whether the statement knows that already, or can from now on. `None`
    /// if the subquery has to run for this row.
    fn known(&self, e: &Execution, outer: &[Value]) -> Result<Option<bool>, SqlError> {
        let Some(id) = self.id.0 else { return Ok(None); };
        // Where a grouping set lacks a column, the subquery sees NULL.
        // A policy may read what set_config changes from row to row.
        if self.alone() || !e.missing.is_empty() || e.engine.settings.changing() { return Ok(None); }
        let seen = e.memo()?.matches.get(&id).cloned();
        let known = match seen {
            Some(Seen::Known(known)) => known,
            // The second row decides whether an index does better, and the
            // last one that it is asked for ends that.
            Some(Seen::Ran(n)) if (n == 1 || n >= LOOKUPS) && !outer.is_empty() && self.only_asks() => {
                if n < LOOKUPS && (self.looks_up(e, outer)? || self.turns(e, outer)? > 1) { return Ok(None); }
                match self.learn(e, id, false) {
                    Ok(Some(known)) => known,
                    Err(error) if final_error(&error) => return Err(error),
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
        match known.holds(e, outer) {
            Err(error) if !final_error(&error) => Ok(None),
            found => found.map(Some),
        }
    }

    /// Reads for which outer rows it returns one, and keeps that for the
    /// statement. `None` if its WHERE asks for more than equal values, or if
    /// other threads have to use it and can't.
    fn learn(&self, e: &Execution, id: u64, portable: bool) -> Result<Option<query::Mine<Known>>, SqlError> {
        let Some(split) = Split::of(self).filter(|s| s.exact) else { return Ok(None); };
        if portable && !split.sides.portable(e.engine) { return Ok(None); }
        let meter = &e.engine.memory;
        let mark = meter.mark();
        let found = Known::collect(self, e, split);
        meter.release(mark);
        let (known, bytes) = found?;
        meter.keep(bytes)?;
        let known = Arc::new(Arc::new(known));
        e.memo()?.matches.insert(id, Seen::Known(known.clone()));
        Ok(Some(known))
    }

    /// Learns it before any row asks, for other threads to use.
    fn foresee(&self, e: &Execution) -> Result<bool, SqlError> {
        let Some(id) = self.id.0 else { return Ok(false); };
        let seen = e.memo()?.matches.get(&id).cloned();
        match seen {
            Some(Seen::Known(known)) => Ok(known.sides.portable(e.engine)),
            Some(Seen::Plain) => Ok(false),
            _ => Ok(self.steady(e) && self.learn(e, id, true)?.is_some()),
        }
    }

    /// The rows that can pass WHERE beside `outer`, as far as the statement
    /// keeps them; `None` if the sources have to be read.
    pub(super) fn matching(&self, e: &Execution, outer: &[Value]) -> Result<Option<Arc<Vec<Row>>>, SqlError> {
        let Some(id) = self.id.0 else { return Ok(None); };
        if outer.is_empty() || self.filter.is_none() || self.alone() || e.engine.settings.changing() { return Ok(None); }
        let seen = e.memo()?.matches.get(&id).cloned();
        let leads = match &seen { Some(Seen::Ran(n)) if *n <= TRIES => self.leads(e, outer)?, _ => None };
        let next = match seen {
            Some(Seen::Plain | Seen::Known(_)) => return Ok(None),
            Some(Seen::Kept(m)) => return match m.find(e, outer) {
                Err(error) if !final_error(&error) => Ok(None),
                found => found.map(Some),
            },
            None => if self.steady(e) { Seen::Ran(1) } else { Seen::Plain },
            Some(Seen::Ran(_)) if leads == Some(true) => Seen::Plain,
            Some(Seen::Ran(n)) if leads == Some(false) => Seen::Ran(if n < TRIES { n.saturating_add(1) } else { LOOKUPS }),
            Some(Seen::Ran(n)) if n < LOOKUPS && self.looks_up(e, outer)? => Seen::Ran(n.saturating_add(1)),
            Some(Seen::Ran(n)) if n < LOOKUPS && (n > 1 || self.turns(e, outer)? > 1) =>
                Seen::Ran(if n > 1 { n.saturating_add(1) } else { LOOKUPS.saturating_sub(self.turns(e, outer)?).max(2) }),
            Some(Seen::Ran(_)) => {
                let meter = &e.engine.memory;
                let mark = meter.mark();
                let found = Matches::collect(self, e, outer.len());
                let held = meter.mark().saturating_sub(mark);
                meter.release(mark);
                match found {
                    Ok(Some(m)) if meter.keep(held).is_ok() => Seen::Kept(Arc::new(m)),
                    Err(error) if final_error(&error) => return Err(error),
                    _ => Seen::Plain,
                }
            }
        };
        let kept = matches!(next, Seen::Kept(_));
        e.memo()?.matches.insert(id, next);
        if kept { self.matching(e, outer) } else { Ok(None) }
    }

    /// For how many outer rows a join of its tables may run before that has
    /// taken half as long as reading the rows for all of them at once.
    fn turns(&self, e: &Execution, outer: &[Value]) -> Result<usize, SqlError> {
        if self.base(e.engine)?.is_some() { return Ok(0); }
        let Some(split) = Split::of(self) else { return Ok(0); };
        let Some(all) = join::order::work(e, &self.inputs, split.own.as_ref(), self.width, &[])? else { return Ok(0); };
        let Some(one) = join::order::work(e, &self.inputs, self.filter.as_ref(), self.width, outer)? else { return Ok(0); };
        Ok(((all / (one + RUN) / 2.0) as usize).min(LOOKUPS))
    }

    /// Whether an index finds the rows for one outer row by what they are
    /// compared with.
    pub(super) fn looks_up(&self, e: &Execution, outer: &[Value]) -> Result<bool, SqlError> {
        let Some((table, only)) = self.base(e.engine)? else { return Ok(false); };
        if table.oid < join::FIRST_USER { return Ok(false); }
        let terms = access::terms(self.filter.as_ref());
        let asked: BTreeSet<usize> = terms.iter().enumerate()
            .filter(|(_, t)| matches!(reads(t, self.width), Some((true, true)))).map(|(n, _)| n).collect();
        Ok(self.path(e, table, only, outer)?.looks_up(&asked))
    }

    /// Whether an index has the few rows that it wants for one outer row next
    /// to each other and in its order, as for `WHERE k = o.k AND day <= o.day
    /// ORDER BY day DESC LIMIT 1`, and if so, whether the key has many more.
    fn leads(&self, e: &Execution, outer: &[Value]) -> Result<Option<bool>, SqlError> {
        if !self.wants_first(e, FIRST) { return Ok(None); }
        let Some((table, only)) = self.base(e.engine)? else { return Ok(None); };
        if table.oid < join::FIRST_USER { return Ok(None); }
        let terms = access::terms(self.filter.as_ref()).len();
        let path = self.path(e, table, only, outer)?;
        if !path.follows() || !(0..terms).all(|n| path.used.contains(&n)) { return Ok(None); }
        Ok(Some(path.crowded(e.engine, CROWD)?))
    }

    /// Whether another scan of its sources gives the same rows.
    fn steady(&self, e: &Execution) -> bool {
        self.joins_only() && self.marks.is_empty() && !self.inputs.is_empty() && self.inputs.iter().all(|i| i.steady(e))
    }
}
