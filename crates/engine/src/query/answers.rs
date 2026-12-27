//! The answers of a subquery that reads the row around it, by the values that
//! it reads there. `n > (SELECT avg(n) FROM b WHERE b.k = a.k)` asks as many
//! different questions as `a.k` has values, however many rows `a` has. So the
//! subquery runs once for each question of a statement, not for each row.
//!
//! A question is the exact values of all outer columns that the subquery
//! reads, at any depth. Values that are equal but can be told apart, such as
//! 1.0 and 1.00, are different questions. NULL is a value like the others.
//!
//! Answers are only kept for a subquery that has the same rows whenever it's
//! asked the same. An error is no answer: it is raised again, for the rows
//! that ask. Nothing is asked before a row needs it.

use super::*;
use std::collections::HashMap;
use hashing::Seed;

/// How much the answers of one subquery may take.
const KEPT_BYTES: usize = 128 * 1024 * 1024;

/// A single answer that takes more isn't kept.
const LARGE: usize = KEPT_BYTES / 16;

/// After how many questions to see whether keeping the answers was any use.
const WINDOW: usize = 32 * 1024;

/// The part of the questions that has to have been asked before, or else the
/// statement stops to keep the answers.
const USEFUL: usize = 64;

/// After so many questions of which none came up twice, most answers aren't
/// kept, only those to one in `SPARSE` questions, until one comes up again.
/// So a statement whose questions all differ hardly pays for this.
const DOUBT: usize = 4096;
const SPARSE: u64 = 16;

/// What the map takes for an answer besides its key and rows.
pub(super) const PLACE: usize = 64;

/// What a statement knows of the answers of one of its subqueries.
pub(crate) enum Remembered {
    /// It answered one row, which this is, with the outer aggregates.
    Once(Row, Row, Arc<Vec<Row>>),
    /// It answered one row with too much to keep.
    Ran,
    /// It has to run for every row.
    Never,
    Kept(Answers),
    /// All of them, with the place of the plan and the outer columns that
    /// there are.
    Whole(usize, usize, Arc<groups::Groups>),
}

/// The answers to the questions so far.
pub(crate) struct Answers {
    /// Where the plan is. A copy of it might read other columns.
    plan: usize,
    /// The outer columns that it reads, and how many there are.
    columns: Vec<usize>,
    width: usize,
    known: HashMap<Vec<u8>, Arc<Vec<Row>>, Seed>,
    /// Counts the answers, and gives back what they take with them.
    meter: memory::Meter,
    asked: usize,
    found: usize,
    ahead: Ahead,
    /// Chooses the questions to look at in doubt.
    seed: Seed,
    /// A buffer for the next question.
    spare: Vec<u8>,
}

/// Whether to find all answers at once. See [`groups`].
#[derive(Clone, Copy)]
enum Ahead {
    /// For the next new question, unless an index finds its rows.
    Next,
    /// After so many more runs, each of which an index makes short. If all of
    /// them were for different questions, later: a table where every row has
    /// a value of its own is best left to the index.
    After(usize),
    /// That can't be, or was tried.
    No,
}

/// What to do for a question.
enum Step {
    Done(Asked),
    /// Give up.
    Useless,
    /// See whether to find all answers now. The flag says that an index has
    /// answered enough of them.
    Whole(Vec<u8>, bool),
}

/// What became of a question.
pub(super) enum Asked {
    Known(Arc<Vec<Row>>),
    /// The first that this subquery is asked.
    First,
    /// The answer is of use to later rows that ask this.
    New(Vec<u8>),
    /// Nobody will want the answer.
    Plain,
}

/// Adds a value to a question so that another value, or the same one of
/// another type, makes another question. False if it has no exact form.
fn add(key: &mut Vec<u8>, value: &Value) -> bool {
    let mut put = |tag: u8, bytes: &[u8]| { key.push(tag); key.extend_from_slice(bytes); };
    match value {
        Value::Null => put(0, &[]),
        Value::Bool(b) => put(1, &[u8::from(*b)]),
        Value::Int2(n) => put(2, &n.to_le_bytes()),
        Value::Int4(n) => put(3, &n.to_le_bytes()),
        Value::Int8(n) => put(4, &n.to_le_bytes()),
        Value::Text(s) => { put(5, &s.len().to_le_bytes()); key.extend_from_slice(s.as_bytes()); }
        // What is stored of a record leaves out the names of its fields.
        Value::Record(..) | Value::SearchRecord(_) | Value::Array(Type::Named(_), _) => return false,
        other => {
            let Ok(bytes) = store::encode_row(std::slice::from_ref(other)) else { return false; };
            put(6, &bytes.len().to_le_bytes());
            key.extend_from_slice(&bytes);
        }
    }
    true
}

impl Answers {
    /// The question that a row asks, with the outer aggregates that are read.
    fn question(&mut self, row: &[Value], outer: &[Value]) -> Option<Vec<u8>> {
        if row.len() != self.width { return None; }
        let mut key = std::mem::take(&mut self.spare);
        key.clear();
        for &i in &self.columns { if !add(&mut key, row.get(i)?) { return None; } }
        for v in outer { if !add(&mut key, v) { return None; } }
        Some(key)
    }

    fn ask(&mut self, row: &[Value], outer: &[Value]) -> Step {
        let Some(key) = self.question(row, outer) else { return Step::Done(Asked::Plain); };
        self.asked = self.asked.saturating_add(1);
        if self.found == 0 && self.asked > DOUBT && self.asked < WINDOW && self.seed.bytes(&key) % SPARSE != 0 {
            self.spare = key;
            return Step::Done(Asked::Plain);
        }
        if let Some(rows) = self.known.get(&key) {
            self.found = self.found.saturating_add(1);
            self.spare = key;
            return Step::Done(Asked::Known(rows.clone()));
        }
        match self.ahead {
            Ahead::No => {}
            Ahead::After(n) if n > 0 => self.ahead = Ahead::After(n.saturating_sub(1)),
            Ahead::After(_) if self.found == 0 => self.ahead = Ahead::After(correlated::LOOKUPS),
            now => {
                self.ahead = Ahead::No;
                return Step::Whole(key, matches!(now, Ahead::After(_)));
            }
        }
        if self.asked >= WINDOW {
            let useful = self.found >= self.asked / USEFUL;
            (self.asked, self.found) = (0, 0);
            if !useful { return Step::Useless; }
        }
        Step::Done(Asked::New(key))
    }

    /// Keep an answer. False if there is no memory for it.
    fn keep(&mut self, e: &Execution, key: Vec<u8>, rows: &Arc<Vec<Row>>) -> bool {
        let bytes = memory::rows_bytes(rows).saturating_add(key.len()).saturating_add(PLACE);
        if bytes > LARGE { return true; }
        if self.meter.total().saturating_add(bytes) > KEPT_BYTES {
            self.known = HashMap::with_hasher(Seed::default());
            self.meter = meter(e);
        }
        if self.meter.keep(bytes).is_err() { return false; }
        self.known.insert(key, rows.clone());
        true
    }
}

/// One that gives back what it counts when the answers are dropped.
pub(super) fn meter(e: &Execution) -> memory::Meter { e.engine.memory.divide(1).pop().unwrap_or_default() }

/// Whether nothing but the values of a row says what `b` gives, for a
/// statement: neither it nor a subquery in it does anything, or reads what
/// can change until the statement ends. `ctes` are the queries `WITH` that
/// were defined on the way.
pub(crate) fn lasting(e: &Execution, b: &Bound, ctes: &mut Vec<usize>) -> bool {
    if e.engine.stack.check().is_err() { return false; }
    match &b.kind {
        Kind::Stable(..) => return true,
        // The test isn't one over the row around it.
        Kind::Quantify { .. } | Kind::Rows { .. } => return false,
        // It may be a value of an expression around the subquery.
        Kind::Held(..) => if !e.held.get().try_borrow().map_or(false, |held| held.is_empty()) { return false; },
        Kind::Call(name, _) => if !dependable(name) { return false; },
        _ => {}
    }
    let node = match b.plan() {
        Some(plan) => plan.lasting(e, ctes),
        None => steady(b) && !b.writes_large(),
    };
    node && b.children().into_iter().all(|c| lasting(e, c, ctes))
}

/// Whether a built-in function that [`steady`] has nothing against gives the
/// same for the same arguments until the statement ends.
fn dependable(name: &str) -> bool {
    if name.starts_with('#') {
        // The others run checks of the user, or read what a command does.
        return ["#row", "#field", "#json", "#get", "#collate", "#ext"].iter().any(|n| name.starts_with(n));
    }
    // Those named so mostly tell the state of the server.
    if name.starts_with("pg_") || name.starts_with("txid_") || name.starts_with("lo_") { return false; }
    !system::proc_lines().any(|line| {
        let mut fields = line.split('|').skip(1);
        fields.next() == Some(name) && fields.nth(3) == Some("v")
    })
}

/// Whether a table function gives the same rows for the same arguments.
pub(crate) fn dependable_rows(e: &Execution, f: &srf::Function, ctes: &mut Vec<usize>) -> bool {
    f.user.is_none() && f.table.is_none() && matches!(f.name.as_str(), "generate_series" | "unnest" | "generate_subscripts"
        | "string_to_table" | "regexp_matches" | "regexp_split_to_table" | "json_object_keys" | "jsonb_object_keys"
        | "json_array_elements" | "json_array_elements_text" | "jsonb_array_elements" | "jsonb_array_elements_text"
        | "json_each" | "jsonb_each" | "json_each_text" | "jsonb_each_text")
        && f.args.iter().all(|b| lasting(e, b, ctes))
}

impl Execution<'_> {
    /// Whether a `WITH` query that is defined outside of a subquery has the
    /// same rows whenever that reads it.
    fn lasting_cte(&self, id: usize) -> bool {
        if self.steady_cte(id) { return true; }
        if self.working.contains_key(&id) { return false; }
        let Some((plan, outer, _, lifted)) = self.ctes.get(&id) else { return false; };
        // One that reads a row further out is another for the next of them.
        let mut read = vec![false; outer.len()];
        lifted.is_none() && !plan.lifted && plan.reads_around(&mut read) && !read.contains(&true) && plan.lasting(self, &mut Vec::new())
    }

    /// The same for one that the subquery itself may define.
    pub(crate) fn dependable_cte(&self, id: usize, ctes: &[usize]) -> bool { ctes.contains(&id) || self.lasting_cte(id) }
}

impl Plan {
    /// Whether the row around it, with the aggregates there, says which rows it
    /// has, until the statement ends.
    pub(crate) fn lasting(&self, e: &Execution, ctes: &mut Vec<usize>) -> bool {
        if e.engine.stack.check().is_err() || self.pulled || !self.marks.is_empty() || self.recursive.is_some() || !self.handed.is_empty()
            || !self.within.iter().all(|(_, b)| matches!(b.kind, Kind::Const(_) | Kind::Param(_))) { return false; }
        let users = self.aggregates.iter().chain(self.windows.iter().filter_map(|w| w.agg.as_ref())).any(|a| a.user.is_some());
        if users { return false; }
        for (id, plan) in &self.ctes {
            if !plan.lasting(e, ctes) { return false; }
            ctes.push(*id);
        }
        self.expressions().into_iter().all(|b| lasting(e, b, ctes))
            && self.srfs.iter().chain(&self.group_srfs).all(|(_, f)| dependable_rows(e, f, ctes))
            && self.inputs.iter().all(|i| i.lasting(e, ctes))
            && self.set.as_ref().map_or(true, |s| [&s.left, &s.right].into_iter().chain(&s.rows).all(|arm| arm.lasting(e, ctes)))
    }

    fn place(&self) -> usize { std::ptr::from_ref(self).addr() }

    /// Get ready to keep the answers of this subquery. `None` if a fresh run
    /// might give others.
    fn answers(&self, e: &Execution, width: usize) -> Option<Answers> {
        if self.lifted && self.outer_slots.is_empty() { return None; }
        // EXPLAIN ANALYZE counts what each part of a UNION gives.
        if e.engine.tallies.try_borrow().map_or(true, |t| t.is_some()) { return None; }
        let mut read = vec![false; width];
        if !self.reads_around(&mut read) || !self.lasting(e, &mut Vec::new()) { return None; }
        let columns = read.iter().enumerate().filter(|(_, r)| **r).map(|(i, _)| i).collect();
        Some(Answers { plan: self.place(), columns, width, known: HashMap::with_hasher(Seed::default()), meter: meter(e), asked: 0, found: 0,
            seed: Seed::draw(), spare: Vec::new(),
            ahead: if self.totals() { Ahead::Next } else { Ahead::No } })
    }

    /// The answer for `row` if the statement knows it. `outer` are the
    /// aggregates that the subquery reads of the queries around it.
    pub(super) fn recall(&self, e: &Execution, row: &[Value], outer: &[Value]) -> Result<Asked, SqlError> {
        let Some(id) = self.id.0 else { return Ok(Asked::Plain); };
        // Where a grouping set lacks a column, the subquery sees NULL. And
        // what set_config changes counts from the next row on.
        if e.planning || !e.missing.is_empty() || e.engine.settings.changing() { return Ok(Asked::Plain); }
        let first = {
            let mut memo = e.memo()?;
            match memo.answers.get_mut(&id) {
                None => return Ok(Asked::First),
                Some(Remembered::Never) => return Ok(Asked::Plain),
                Some(Remembered::Whole(plan, width, all)) => {
                    if *plan != self.place() || *width != row.len() { return Ok(Asked::Plain); }
                    let all = all.clone();
                    drop(memo);
                    return Ok(all.find(e, row).map_or(Asked::Plain, Asked::Known));
                }
                Some(Remembered::Kept(k)) => {
                    if k.plan != self.place() { return Ok(Asked::Plain); }
                    match k.ask(row, outer) {
                        Step::Done(asked) => return Ok(asked),
                        Step::Whole(key, ready) => {
                            drop(memo);
                            return self.look_ahead(e, id, row, key, ready);
                        }
                        Step::Useless => {}
                    }
                    memo.answers.insert(id, Remembered::Never);
                    return Ok(Asked::Plain);
                }
                Some(seen) => std::mem::replace(seen, Remembered::Never),
            }
        };
        // The second row asks, so it's worth finding out what this is.
        let Some(mut found) = self.answers(e, row.len()) else { return Ok(Asked::Plain); };
        if let Remembered::Once(row, outer, rows) = first {
            if let Some(key) = found.question(&row, &outer) { if !found.keep(e, key, &rows) { return Ok(Asked::Plain); } }
        }
        e.memo()?.answers.insert(id, Remembered::Kept(found));
        self.recall(e, row, outer)
    }

    /// Finds the answers to all questions if that is no more work than those
    /// to come, and with it the one for `row`, whose question is `key`.
    fn look_ahead(&self, e: &Execution, id: u64, row: &[Value], key: Vec<u8>, ready: bool) -> Result<Asked, SqlError> {
        if !ready {
            match self.looks_up(e, row) {
                Ok(false) => {}
                Err(error) if correlated::final_error(&error) => return Err(error),
                Err(_) => return Ok(Asked::New(key)),
                Ok(true) => {
                    if let Some(Remembered::Kept(k)) = e.memo()?.answers.get_mut(&id) { k.ahead = Ahead::After(correlated::LOOKUPS); }
                    return Ok(Asked::New(key));
                }
            }
        }
        let Some(all) = self.groups(e, KEPT_BYTES)? else { return Ok(Asked::New(key)); };
        let all = Arc::new(all);
        e.memo()?.answers.insert(id, Remembered::Whole(self.place(), row.len(), all.clone()));
        Ok(all.find(e, row).map_or(Asked::Plain, Asked::Known))
    }

    /// Keep what a question was answered with.
    pub(super) fn remember(&self, e: &Execution, asked: Asked, row: &[Value], outer: &[Value], rows: &Arc<Vec<Row>>) -> Result<(), SqlError> {
        let Some(id) = self.id.0 else { return Ok(()); };
        match asked {
            Asked::Known(_) | Asked::Plain => {}
            Asked::First => {
                // It isn't counted, so it has to be small.
                let small = rows.len() <= 1 && memory::rows_bytes(rows).saturating_add(memory::row_bytes(row)) < 64 * 1024;
                let seen = if small { Remembered::Once(row.to_vec(), outer.to_vec(), rows.clone()) } else { Remembered::Ran };
                e.memo()?.answers.insert(id, seen);
            }
            Asked::New(key) => {
                if e.engine.settings.changing() { return Ok(()); }
                let mut memo = e.memo()?;
                let kept = match memo.answers.get_mut(&id) { Some(Remembered::Kept(k)) => k.keep(e, key, rows), _ => true };
                if !kept { memo.answers.insert(id, Remembered::Never); }
            }
        }
        Ok(())
    }
}
