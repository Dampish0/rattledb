//! The values that a statement looks for in a catalog table, so that rows it
//! would drop anyway aren't built. PostgreSQL has indexes for this.
//!
//! It only leaves rows out early: whoever asks still applies its conditions.
use super::*;
use bind::{Bound, CmpOp, Kind};

/// The values one column may have, or the names that it may not have.
enum Among { Ids(BTreeSet<i64>), Names(BTreeSet<String>), Others(BTreeSet<String>) }

/// Every column named here has a value that it may have in the rows looked for.
#[derive(Default)]
pub(crate) struct Sought { parts: Vec<(usize, Among)> }

/// Whether the rows get this column only after all of them are built.
fn late(table: &Table, column: &str) -> bool {
    table.name == "pg_type" && matches!(column, "typinput" | "typoutput" | "typreceive" | "typsend"
        | "typmodin" | "typmodout" | "typanalyze" | "typsubscript")
}

impl Sought {
    /// What `terms`, which all have to be true, ask of the columns of `table`.
    /// They read those columns first and `outer` after them.
    pub(crate) fn of_terms(engine: &Execution, table: &Table, terms: &[&Bound], outer: &[Value]) -> Sought {
        let mut sought = Sought::default();
        for t in terms {
            match &t.kind {
                Kind::Cmp(CmpOp::Eq, ..) => if let Some((at, v)) = wanted(engine, table, t, CmpOp::Eq, outer) { sought.add(table, at, vec![v]); },
                Kind::Cmp(CmpOp::NotEq, ..) => if let Some((at, v)) = wanted(engine, table, t, CmpOp::NotEq, outer) { sought.leave(table, at, v); },
                Kind::InList { tests, negated: true, .. } => {
                    let Some(tests) = crate::in_list::tests(engine, tests) else { continue; };
                    for test in tests.iter() {
                        if let Some((at, v)) = wanted(engine, table, test, CmpOp::Eq, outer) { sought.leave(table, at, v); }
                    }
                }
                Kind::InList { tests, negated: false, .. } => {
                    let Some(tests) = crate::in_list::tests(engine, tests) else { continue; };
                    let mut place = None;
                    let mut values = Vec::new();
                    let mut known = !tests.is_empty();
                    for test in tests.iter() {
                        match wanted(engine, table, test, CmpOp::Eq, outer) {
                            Some((at, v)) if place.map_or(true, |p| p == at) => { place = Some(at); values.push(v); }
                            _ => { known = false; break; }
                        }
                    }
                    if let (true, Some(at)) = (known, place) { sought.add(table, at, values); }
                }
                _ => {}
            }
        }
        sought
    }

    /// The column at `at` has to equal one of `values`. NULL equals nothing.
    pub(crate) fn add(&mut self, table: &Table, at: usize, values: Vec<Value>) {
        let Some(c) = table.columns.get(at) else { return; };
        if late(table, &c.name) { return; }
        match c.ty {
            Type::Int8 => {
                let mut ids = BTreeSet::new();
                for v in values {
                    match v { Value::Int8(n) => { ids.insert(n); } Value::Null => {} _ => return }
                }
                self.parts.push((at, Among::Ids(ids)));
            }
            Type::Text => {
                let mut names = BTreeSet::new();
                for v in values {
                    match v { Value::Text(s) => { names.insert(s); } Value::Null => {} _ => return }
                }
                self.parts.push((at, Among::Names(names)));
            }
            _ => {}
        }
    }

    /// The column at `at` can't be the name `value`.
    fn leave(&mut self, table: &Table, at: usize, value: Value) {
        let text = table.columns.get(at).map_or(false, |c| c.ty == Type::Text && !late(table, &c.name));
        if let (true, Value::Text(name)) = (text, value) { self.parts.push((at, Among::Others(BTreeSet::from([name])))); }
    }

    pub(crate) fn join(&mut self, other: Sought) { self.parts.extend(other.parts); }

    pub(crate) fn nothing(&self) -> bool { self.parts.is_empty() }

    /// Whether a row with these fields can be one of those looked for. A field
    /// that isn't given is NULL.
    fn fits(&self, table: &Table, fields: &[(&str, Value)]) -> bool {
        self.parts.iter().all(|(at, among)| {
            let Some(c) = table.columns.get(*at) else { return true; };
            match (among, fields.iter().find(|(k, _)| *k == c.name).map(|(_, v)| v)) {
                (_, None | Some(Value::Null)) => false,
                (Among::Ids(ids), Some(Value::Int8(n))) => ids.contains(n),
                (Among::Names(names), Some(Value::Text(s))) => names.contains(s),
                (Among::Others(names), Some(Value::Text(s))) => !names.contains(s),
                _ => true,
            }
        })
    }
}

/// The column of `table` that `test` compares by `op`, and with what.
fn wanted(engine: &Execution, table: &Table, test: &Bound, op: CmpOp, outer: &[Value]) -> Option<(usize, Value)> {
    let Kind::Cmp(by, a, b) = &test.kind else { return None; };
    if *by != op { return None; }
    for (own, other) in [(a, b), (b, a)] {
        let Some(at) = access::column(own) else { continue; };
        let Some(c) = table.columns.get(at) else { continue; };
        let alike = match c.ty {
            Type::Int8 => matches!(other.ty, Type::Int2 | Type::Int4 | Type::Int8),
            Type::Text => matches!(other.ty, Type::Text | Type::Varchar),
            _ => false,
        };
        if !alike { continue; }
        let value = match other.kind.column_slot() {
            Some(n) => n.checked_sub(table.columns.len()).and_then(|n| outer.get(n)).cloned().and_then(|v| access::compatible(v, c.ty)),
            None => access::literal(engine, other, c.ty),
        };
        if let Some(v) = value { return Some((at, v)); }
    }
    None
}

impl Rows<'_> {
    /// Whether a row that has this number in `column` can be wanted.
    pub(crate) fn takes_id(&self, column: &str, value: u32) -> bool {
        self.sought.parts.iter().all(|(at, among)| match among {
            Among::Ids(ids) if self.table.columns.get(*at).map_or(false, |c| c.name == column) => ids.contains(&i64::from(value)),
            _ => true,
        })
    }

    /// Whether a row that has this text in `column` can be wanted.
    pub(crate) fn takes_name(&self, column: &str, value: &str) -> bool {
        self.sought.parts.iter().all(|(at, among)| match among {
            Among::Names(names) if self.table.columns.get(*at).map_or(false, |c| c.name == column) => names.contains(value),
            Among::Others(names) if self.table.columns.get(*at).map_or(false, |c| c.name == column) => !names.contains(value),
            _ => true,
        })
    }

    /// The same for a line of a fixed catalog that starts with the row's
    /// number and its name.
    pub(crate) fn takes_line(&self, id: &str, name: &str, line: &str) -> bool {
        if self.sought.nothing() { return true; }
        let mut parts = line.split('|');
        match (parts.next(), parts.next()) {
            (Some(n), Some(s)) => self.takes_id(id, int(n)) && self.takes_name(name, s),
            _ => true,
        }
    }

    pub(super) fn wants(&self, fields: &[(&str, Value)]) -> bool { self.sought.fits(self.table, fields) }
}
