//! Simple queries that a session sends again and again with other constants,
//! such as `SELECT name FROM users WHERE id = 17`. From the second time on
//! they run like a prepared statement with the constants as its parameters, so
//! that they needn't be parsed and planned each time.
//!
//! Only what surely means the same either way is taken: whole numbers and
//! strings that a column of the only table is compared with, or that a column
//! is set to, and whole numbers that are added to one, as in `SET n = n + 1`. A
//! string becomes a `text`, `varchar` or `uuid`. Everything else keeps its text,
//! which has to be the same to be found again, or runs as usual.
use sql::ast::{BinaryOp, Expr, ExprKind, InsertSource, Select};
use std::collections::BTreeMap;
use types::{SqlError, Value};

/// The longest text that is looked at, in bytes, how many a session keeps and
/// the most constants that one can have.
const LONGEST: usize = 960;
const MANY: usize = 128;
const CONSTANTS: usize = 16;
/// How deep a condition is searched for its constants.
const DEPTH: usize = 40;

/// A constant that a parameter stands for.
enum Constant { Integer(i32), Bigint(i64), Text(String) }

struct Place {
    constant: Constant,
    /// Where it begins and ends in the client's text, and in the form.
    from: usize,
    to: usize,
    at: usize,
    end: usize,
}

/// A text with parameters in the place of its constants.
pub struct Form {
    /// The text, a zero and a letter for the type of each constant.
    key: String,
    length: usize,
    places: Vec<Place>,
}

fn space(b: u8) -> bool { matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) }

fn letter(b: u8) -> bool { b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 }

fn operator(b: u8) -> bool {
    matches!(b, b'+' | b'-' | b'*' | b'/' | b'<' | b'>' | b'=' | b'~' | b'!' | b'@' | b'#' | b'%' | b'^' | b'&' | b'|' | b'`' | b'?')
}

/// The first place from `i` on that isn't a space.
fn after(bytes: &[u8], mut i: usize) -> usize {
    while bytes.get(i).map_or(false, |b| space(*b)) { i = i.saturating_add(1); }
    i
}

/// Where the text in quotes ends that begins at `i`, a doubled quote being
/// part of it.
fn quoted(bytes: &[u8], mut i: usize, quote: u8) -> Option<usize> {
    loop {
        i = i.saturating_add(1);
        if *bytes.get(i)? != quote { continue; }
        i = i.saturating_add(1);
        if bytes.get(i) != Some(&quote) { return Some(i); }
    }
}

/// The form of a query, or None if it isn't one that is kept. It knows just
/// enough of the lexer's rules to leave out what it isn't sure about.
pub fn form(text: &str) -> Option<Form> {
    if text.len() > LONGEST { return None; }
    let bytes = text.as_bytes();
    let mut i = after(bytes, 0);
    let verb = text.get(i..i.checked_add(6)?)?;
    let inserts = verb.eq_ignore_ascii_case("insert");
    let writes = inserts || verb.eq_ignore_ascii_case("update") || verb.eq_ignore_ascii_case("delete");
    if !writes && !verb.eq_ignore_ascii_case("select") { return None; }
    let mut key = String::with_capacity(text.len().saturating_add(16));
    let mut places: Vec<Place> = Vec::new();
    // How much of the text is in the key, and whether a comparison was last, or
    // what else a constant of a statement that writes can follow.
    let mut copied = 0usize;
    let mut compared = false;
    let mut added = false;
    // Where the sign of the next number is, and whether VALUES has come.
    let mut minus: Option<usize> = None;
    let mut listed = false;
    while let Some(&b) = bytes.get(i) {
        if space(b) { i = i.saturating_add(1); continue; }
        let mut from = i;
        let mut constant = None;
        let mut compares = false;
        let mut adds = false;
        let sign = minus.take();
        if letter(b) {
            while bytes.get(i).map_or(false, |b| letter(*b) || b.is_ascii_digit()) { i = i.saturating_add(1); }
            // `E'...'`, `U&"..."`, and names with a dollar.
            if matches!(bytes.get(i), Some(b'\'' | b'"' | b'&' | b'$')) { return None; }
            // Queries about the server have ways of their own.
            if text.get(from..from.saturating_add(3)).map_or(false, |w| w.eq_ignore_ascii_case("pg_")) { return None; }
            let word = text.get(from..i)?;
            // `CURRENT OF` is about a row that a cursor is at.
            if writes && word.eq_ignore_ascii_case("current") { return None; }
            listed |= inserts && word.eq_ignore_ascii_case("values");
        } else if b.is_ascii_digit() {
            while bytes.get(i).map_or(false, |b| b.is_ascii_digit()) { i = i.saturating_add(1); }
            let ends = bytes.get(i).map_or(true, |b| space(*b) || matches!(*b, b')' | b';') || writes && *b == b',');
            if (compared || added) && ends && i.saturating_sub(from) <= 18 {
                let mut n = text.get(from..i)?.parse::<i64>().ok()?;
                // The sign is part of the number, as for the parser.
                if let Some(at) = sign { n = n.checked_neg()?; from = at; }
                constant = Some(match i32::try_from(n) { Ok(n) => Constant::Integer(n), Err(_) => Constant::Bigint(n) });
            }
        } else if b == b'\'' {
            let before = from.checked_sub(1).and_then(|n| bytes.get(n)).copied()?;
            if !space(before) && !matches!(before, b'(' | b',' | b'=' | b'<' | b'>') { return None; }
            i = quoted(bytes, i, b)?;
            // A string can go on in the next line.
            if bytes.get(after(bytes, i)) == Some(&b'\'') { return None; }
            let ends = bytes.get(i).map_or(true, |b| space(*b) || matches!(*b, b')' | b';') || writes && *b == b',');
            if compared && ends && sign.is_none() {
                let inner = text.get(from.saturating_add(1)..i.saturating_sub(1))?;
                constant = Some(Constant::Text(if inner.contains('\'') { inner.replace("''", "'") } else { inner.to_string() }));
            }
        } else if b == b'"' {
            i = quoted(bytes, i, b)?;
        } else if operator(b) {
            while bytes.get(i).map_or(false, |b| operator(*b)) { i = i.saturating_add(1); }
            let run = text.get(from..i)?;
            if run.contains("--") || run.contains("/*") { return None; }
            compares = matches!(run, "=" | "<" | ">" | "<=" | ">=" | "<>" | "!=");
            if writes && run == "-" && (compared || added) && sign.is_none() {
                minus = Some(from);
                (compares, adds) = (compared, added);
            } else { adds = writes && matches!(run, "+" | "-"); }
        } else if b == b';' {
            i = after(bytes, i.saturating_add(1));
            if i < bytes.len() { return None; }
        } else if matches!(b, b'(' | b')' | b',' | b'.' | b'[' | b']' | b':') {
            i = i.saturating_add(1);
            compares = listed && matches!(b, b'(' | b',');
        } else {
            return None;
        }
        if let Some(constant) = constant {
            if places.len() >= CONSTANTS { return None; }
            key.push_str(text.get(copied..from)?);
            let at = key.len();
            key.push('$');
            key.push_str(&places.len().saturating_add(1).to_string());
            places.push(Place { constant, from, to: i, at, end: key.len() });
            copied = i;
        }
        compared = compares;
        added = adds;
    }
    key.push_str(text.get(copied..)?);
    let length = key.len();
    key.push('\0');
    for p in &places {
        key.push(match p.constant { Constant::Integer(_) => 'i', Constant::Bigint(_) => 'b', Constant::Text(_) => 't' });
    }
    Some(Form { key, length, places })
}

impl Form {
    /// The query with its parameters.
    pub fn query(&self) -> &str { self.key.get(..self.length).unwrap_or_default() }

    /// The types that the parameters are declared with. That of a string
    /// follows from what it's compared with.
    pub fn declared(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(self.places.len());
        for p in &self.places {
            out.push(match p.constant { Constant::Integer(_) => 23, Constant::Bigint(_) => 20, Constant::Text(_) => 0 });
        }
        out
    }

    /// Whether parameters of the types that were found stand for the
    /// constants. Other strings mean more than they say, such as `today`.
    pub fn suits(&self, found: &[u32]) -> bool {
        found.len() == self.places.len() && self.places.iter().zip(found).all(|(p, oid)| match p.constant {
            Constant::Integer(_) => *oid == 23,
            Constant::Bigint(_) => *oid == 20,
            Constant::Text(_) => matches!(*oid, 25 | 1043 | 2950),
        })
    }

    /// The constants as values of these types. None if one isn't valid.
    pub fn values(&self, types: &[u32], clock: types::Clock) -> Option<Vec<Value>> {
        let mut out = Vec::with_capacity(self.places.len());
        for (p, &oid) in self.places.iter().zip(types) {
            out.push(match &p.constant {
                Constant::Integer(n) => Value::Int4(*n),
                Constant::Bigint(n) => Value::Int8(*n),
                Constant::Text(s) if oid == 2950 => types::parse_in(types::Type::Uuid, s, clock).ok()?,
                Constant::Text(s) => Value::Text(s.clone()),
            });
        }
        Some(out)
    }

    /// What surrounds the only constant in `text`, which this is the form of, if
    /// that is a number without a sign, and whether it is a `bigint`. Any other
    /// number of the same type between the two makes a query of the same form.
    pub fn around(&self, text: &str) -> Option<(String, String, bool)> {
        let [p] = self.places.as_slice() else { return None; };
        let wide = match p.constant { Constant::Integer(_) => false, Constant::Bigint(_) => true, Constant::Text(_) => return None };
        if !text.get(p.from..p.to)?.bytes().all(|b| b.is_ascii_digit()) { return None; }
        Some((text.get(..p.from)?.to_string(), text.get(p.to..)?.to_string(), wide))
    }

    /// An error of the form's query with its place in the client's text.
    pub fn placed(&self, mut e: SqlError) -> SqlError {
        if let Some(at) = e.position {
            let mut place = at;
            for p in &self.places {
                if at < p.at { break; }
                place = if at < p.end { p.from } else { p.to.saturating_add(at.saturating_sub(p.end)) };
            }
            e.position = Some(place);
        }
        e
    }
}

/// How many parameters `e` compares with a column, where nothing but `AND` and
/// `OR` is around the comparisons.
fn compared(e: &Expr, depth: usize) -> usize {
    let Some(depth) = depth.checked_sub(1) else { return 0; };
    match &e.kind {
        ExprKind::Binary { op: BinaryOp::And | BinaryOp::Or, left, right } => compared(left, depth).saturating_add(compared(right, depth)),
        ExprKind::Binary { op: BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq, left, right } =>
            usize::from(matches!(left.kind, ExprKind::Column { .. }) && matches!(right.kind, ExprKind::Param(_))),
        _ => 0,
    }
}

/// Whether a query reads one table or view and has all of its `count`
/// parameters where a column is compared with them.
fn simple(s: &Select, count: usize) -> bool {
    let [from] = s.from.as_slice() else { return false; };
    let t = &from.first;
    from.joins.is_empty() && !t.lateral && t.rows_from.is_empty() && t.function.is_none() && t.derived.is_none()
        && t.sample.is_none() && t.nested.is_none() && s.locks.is_empty() && s.ctes.is_empty() && s.set.is_none()
        && s.filter.as_ref().map_or(0, |f| compared(f, DEPTH)) == count
}

/// How many parameters `e` is, or adds to a column or takes from it.
fn assigned(e: &Expr, depth: usize) -> usize {
    let Some(depth) = depth.checked_sub(1) else { return 0; };
    match &e.kind {
        ExprKind::Param(_) => 1,
        ExprKind::Binary { op: BinaryOp::Add | BinaryOp::Sub, left, right } if matches!(right.kind, ExprKind::Param(_)) => match &left.kind {
            ExprKind::Column { .. } => 1,
            ExprKind::Binary { .. } => assigned(left, depth).saturating_add(1),
            _ => 0,
        },
        _ => 0,
    }
}

/// Whether a statement that writes one table, and names no other, has all of
/// its `count` parameters where a column gets them or is compared with them.
fn plain(s: &sql::Statement, count: usize) -> bool {
    let filtered = |filter: &Option<Expr>| filter.as_ref().map_or(0, |f| compared(f, DEPTH));
    match s {
        sql::Statement::Insert(s) => {
            let InsertSource::Values(rows) = &s.source else { return false; };
            let [row] = rows.as_slice() else { return false; };
            s.conflict.is_none() && s.handed.is_empty() && row.iter().filter(|e| matches!(e.kind, ExprKind::Param(_))).count() == count
        }
        sql::Statement::Update(s) => {
            let set = s.assignments.iter().fold(0usize, |n, a| n.saturating_add(assigned(&a.value, DEPTH)));
            s.from.is_empty() && s.handed.is_empty() && set.saturating_add(filtered(&s.filter)) == count
        }
        sql::Statement::Delete(s) => s.from.is_empty() && s.handed.is_empty() && filtered(&s.filter) == count,
        _ => false,
    }
}

impl Form {
    /// The parsed query, if parameters can stand for all of its constants.
    pub fn parsed(&self, database: &str) -> Option<sql::Statement> {
        let mut statements = sql::parse_in(self.query(), Some(database)).ok()?;
        let statement = statements.pop()?;
        let count = self.places.len();
        let fits = statements.is_empty() && match &statement { sql::Statement::Select(s) => simple(s, count), s => plain(s, count) };
        fits.then_some(statement)
    }
}

/// What is known of a form.
pub enum Known<P> {
    /// It ran once, as usual.
    Seen,
    Ready(P),
    /// It always runs as usual.
    Unfit,
}

/// The forms of a session. Not shared between sessions, like `Verdicts`.
pub struct Repeated<P> { forms: BTreeMap<String, Known<P>> }

impl<P> Repeated<P> {
    pub fn new() -> Repeated<P> { Repeated { forms: BTreeMap::new() } }

    pub fn find(&self, form: &Form) -> Option<&Known<P>> { self.forms.get(&form.key) }

    pub fn note(&mut self, form: &Form, known: Known<P>) {
        if let Some(slot) = self.forms.get_mut(&form.key) { *slot = known; return; }
        if self.forms.len() >= MANY { self.forms.clear(); }
        self.forms.insert(form.key.clone(), known);
    }

    pub fn clear(&mut self) { self.forms = BTreeMap::new(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(text: &str) -> Option<String> { form(text).map(|f| f.query().to_string()) }

    #[test]
    fn the_only_number_has_surroundings() {
        let around = |text: &str| form(text).and_then(|f| f.around(text));
        assert!(around("select a from t where b = 17;") == Some(("select a from t where b = ".to_string(), ";".to_string(), false)));
        assert!(around("select a from t where b=3000000000") == Some(("select a from t where b=".to_string(), String::new(), true)));
        assert!(around("select a from t where b = 'x'").is_none());
        assert!(around("select a from t where b = 1 and c = 2").is_none());
        assert!(around("delete from t where b = -1").is_none());
    }

    #[test]
    fn constants_become_parameters() {
        let is = |text: &str, wanted: &str| query(text).as_deref() == Some(wanted);
        assert!(is("SELECT a FROM t WHERE id = 17;", "SELECT a FROM t WHERE id = $1;"));
        assert!(is("select 1, 'x' from t where a>=5 and (b = 'it''s') limit 3", "select 1, 'x' from t where a>=$1 and (b = $2) limit 3"));
        assert!(is("SELECT a FROM t WHERE b = 1.5 AND c = 1e3 AND d = -7", "SELECT a FROM t WHERE b = 1.5 AND c = 1e3 AND d = -7"));
        assert!(is("SELECT \"a = 1\" FROM t WHERE e = 5::text", "SELECT \"a = 1\" FROM t WHERE e = 5::text"));
        assert!(is("SELECT a FROM t WHERE é = 5", "SELECT a FROM t WHERE é = $1"));
    }

    #[test]
    fn what_is_unclear_is_left_out() {
        for text in ["", "sel", "DELETE FROM t WHERE CURRENT OF c", "UPDATE t SET a = 1 -- c", "TRUNCATE t", "SELECT 1; SELECT 2", "SELECT a FROM t WHERE b = E'x'",
            "SELECT a FROM t WHERE b = 1 -- c", "SELECT a /* = 1 */ FROM t", "SELECT $$x$$", "SELECT a FROM t WHERE b = 'x",
            "SELECT a FROM t WHERE b = 'x'\n'y'", "SELECT U&\"x\" FROM t", "SELECT pid FROM pg_stat_activity", "SELECT a FROM t WHERE b = $1",
            "SELECT B'1' FROM t", "SELECT a FROM t WHERE b = \\1"] {
            assert!(query(text).is_none(), "{}", text);
        }
        let long = format!("SELECT a FROM t WHERE b = '{}'", "x".repeat(LONGEST));
        assert!(query(&long).is_none());
    }

    #[test]
    fn constants_that_are_written_become_parameters() {
        let is = |text: &str, wanted: &str| query(text).as_deref() == Some(wanted);
        assert!(is("UPDATE t SET n = n + -5, m = m - 6 WHERE id = 7;", "UPDATE t SET n = n + $1, m = m - $2 WHERE id = $3;"));
        assert!(is("update t set a = 'x', b = - 2 where c = 'y'", "update t set a = $1, b = $2 where c = $3"));
        assert!(is("INSERT INTO t (a, b) VALUES (1, -2,'x', now(), 1.5)", "INSERT INTO t (a, b) VALUES ($1, $2,$3, now(), 1.5)"));
        assert!(is("DELETE FROM t WHERE a = 5 AND b = -6", "DELETE FROM t WHERE a = $1 AND b = $2"));
        // A second sign, and a sign that belongs to no number.
        assert!(is("UPDATE t SET n = - -5", "UPDATE t SET n = - -$1"));
        assert!(is("UPDATE t SET n = -m", "UPDATE t SET n = -m"));
    }

    #[test]
    fn signs_are_part_of_the_value() {
        let values = |text: &str| form(text).and_then(|f| f.values(&f.declared(), types::Clock::new(types::Zone::UTC, 0).ok()?));
        assert!(values("UPDATE t SET a = -5") == Some(vec![Value::Int4(-5)]));
        assert!(values("UPDATE t SET a = -2147483648") == Some(vec![Value::Int4(i32::MIN)]));
        assert!(values("UPDATE t SET a = 2147483648") == Some(vec![Value::Int8(2147483648)]));
    }

    #[test]
    fn only_plain_writes_are_taken() {
        let fits = |text: &str| form(text).and_then(|f| f.parsed("db")).is_some();
        for text in ["UPDATE t SET n = n + 1 WHERE id = 7", "UPDATE t SET n = n + 1 - 2, m = 3", "DELETE FROM t WHERE a = 1 OR b = 'x'",
            "INSERT INTO t VALUES (1, 'x', now(), DEFAULT) RETURNING a", "DELETE FROM t"] {
            assert!(fits(text), "{}", text);
        }
        for text in ["UPDATE t SET n = 1 + n", "UPDATE t SET n = n * 2 + 1 - m", "UPDATE t SET n = - -5", "UPDATE t SET n = f(n) + 1",
            "UPDATE t SET n = 1 FROM u", "UPDATE t SET n = 5 ::text", "UPDATE t SET n = -5 ::text", "UPDATE t SET b = c = 5",
            "INSERT INTO t VALUES (1), (2)", "INSERT INTO t VALUES (f(1))", "INSERT INTO t SELECT a FROM u WHERE a = 1",
            "INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING", "INSERT INTO t VALUES (a - 1)", "DELETE FROM t USING u WHERE a = 1",
            "DELETE FROM t WHERE a = 1 RETURNING b = 2", "DELETE FROM t WHERE a + 1 = 2"] {
            assert!(!fits(text), "{}", text);
        }
    }

    #[test]
    fn types_tell_forms_apart() {
        let key = |text: &str| form(text).map(|f| f.key);
        assert!(key("SELECT a FROM t WHERE b = 1") == key("SELECT a FROM t WHERE b = 2147483647"));
        assert!(key("SELECT a FROM t WHERE b = 1") != key("SELECT a FROM t WHERE b = 2147483648"));
        assert!(key("SELECT a FROM t WHERE b = 1") != key("SELECT a FROM t WHERE b = '1'"));
    }

    #[test]
    fn only_comparisons_of_columns_are_taken() {
        let fits = |text: &str| form(text).and_then(|f| f.parsed("db")).is_some();
        assert!(fits("SELECT a FROM t WHERE b = 1 AND (c = 'x' OR d <> 2) ORDER BY 1 LIMIT 5"));
        assert!(fits("SELECT count(*) FROM s.t"));
        for text in ["SELECT a = 1 FROM t", "SELECT a FROM t WHERE b = 1 + 2", "SELECT a FROM t WHERE 1 = 1", "SELECT a FROM t, u WHERE a = 1",
            "SELECT a FROM t GROUP BY a HAVING a = 1", "SELECT a FROM t WHERE b = 1 ::text", "SELECT a FROM t WHERE b = 1 FOR UPDATE",
            "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE c = 1)", "SELECT 1", "SELECT a FROM t WHERE b = 1 UNION SELECT 2"] {
            assert!(!fits(text), "{}", text);
        }
    }

    #[test]
    fn errors_point_into_the_text() {
        let text = "SELECT a FROM t WHERE b = 12345 AND c = 'xyz' AND d";
        let Some(f) = form(text) else { assert!(false); return; };
        let at = |inner: &str, outer: &str| {
            let mut e = SqlError::new("42703", String::new());
            e.position = f.query().find(inner);
            f.placed(e).position == text.find(outer)
        };
        assert!(at("a FROM", "a FROM"));
        assert!(at("$1", "12345"));
        assert!(at("c =", "c ="));
        assert!(at("$2", "'xyz'"));
        assert!(at("AND d", "AND d"));
    }
}
