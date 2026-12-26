//! The functions behind PostgreSQL's operators and casts, called by their own names: `date(t)`
//! is `t::date`, and `int4pl(1, 2)` is `1 + 2`. Only a call that nothing else takes gets here.

use super::*;
use sql::{Expr, ExprKind, TypeName};

/// Functions with a second name in the catalog.
const SAME: [(&str, &str); 14] = [("pow", "power"), ("dpow", "power"), ("numeric_power", "power"), ("dexp", "exp"),
    ("numeric_exp", "exp"), ("dlog1", "ln"), ("numeric_ln", "ln"), ("dlog10", "log"), ("numeric_log", "log"),
    ("numeric_sqrt", "sqrt"), ("dround", "round"), ("dtrunc", "trunc"), ("numeric_div_trunc", "div"), ("textlen", "length")];

/// How much a binder had gathered before it tried a call.
#[derive(Clone, Copy)]
pub(super) struct Before { aggregates: usize, windows: usize, srfs: usize, extra: usize }

/// What a function of the catalog does.
enum Work { Cast(u32), Operator(&'static str), Call(&'static str) }

fn work(oid: u32, name: &str, args: &[u32]) -> Option<Work> {
    if let Some((_, other)) = SAME.iter().find(|s| s.0 == name) { return Some(Work::Call(other)); }
    let own = oid.to_string();
    for line in syscat::builtin_objects::operators() {
        if line.split(' ').nth(10) == Some(own.as_str()) { return line.split(' ').nth(1).map(Work::Operator); }
    }
    for line in syscat::builtin_objects::casts() {
        let mut part = line.split('|').skip(2);
        if let (Some(target), Some(function)) = (part.next(), part.next()) {
            if function == own && args.len() == 1 { return target.parse().ok().map(Work::Cast); }
        }
    }
    // The day and the time of day make a timestamp.
    (matches!(name, "timestamp" | "timestamptz") && matches!(args, [1082, 1083 | 1266])).then_some(Work::Operator("+"))
}

/// A type by its OID, as the syntax tree has it.
fn written(oid: u32, at: usize) -> Option<TypeName> {
    let name = builtin::fields(syscat::metadata::TYPES, oid)?.split('|').nth(1)?;
    // Without its quotes `char` is another type.
    let name = if oid == 18 { "\"char\"" } else { name };
    Some(TypeName { dimensions: 0, name: name.to_string(), modifiers: Vec::new(), position: at })
}

fn node(kind: ExprKind, at: usize, height: usize) -> Expr { Expr { kind, position: at, height } }

fn cast(e: Expr, to: u32, at: usize) -> Option<Expr> {
    let height = e.height.saturating_add(1);
    Some(node(ExprKind::Cast { operand: Box::new(e), type_name: written(to, at)? }, at, height))
}

fn call(name: &str, args: Vec<Expr>, at: usize) -> Expr {
    node(ExprKind::Function { name: name.to_string(), args, star: false, distinct: false, builtin: true }, at, 3)
}

impl Binder<'_> {
    pub(super) fn call_mark(&self) -> Before {
        Before { aggregates: self.aggregates.len(), windows: self.windows.len(), srfs: self.srfs.len(), extra: self.extra }
    }

    /// What a call that failed with `missing` means in PostgreSQL's catalog.
    pub(super) fn catalog_call(&mut self, name: &str, args: &[Expr], before: Before, at: usize, missing: SqlError)
        -> Result<Bound, SqlError> {
        let Some(db) = self.engine else { return Err(missing); };
        if name.starts_with('#') || name.contains('\0') || !matches!(args.len(), 1 | 2)
            || args.iter().any(|a| call_names::label(a).is_some()) || !db.has_catalog_name(name) { return Err(missing); }
        // The arguments are bound once more, so what the first time left goes.
        self.aggregates.truncate(before.aggregates);
        self.windows.truncate(before.windows);
        self.srfs.truncate(before.srfs);
        self.extra = before.extra;
        let first = self.ready.len();
        let mut types = Vec::new();
        for a in args {
            let b = self.bind(a)?;
            types.push(b.wire().unwrap_or(b.ty.oid()));
            self.ready.push(b);
        }
        let result = match catalog_meaning(db, name, &types, first, at) {
            Some(e) => {
                db.note_meaning(at, first, &e);
                match self.bind(&e) { Err(e) if e.code == "42883" => Err(missing), other => other }
            }
            None => Err(missing),
        };
        self.ready.truncate(first);
        result
    }
}

/// `meaning` with a call's arguments for its ready parts, the first of which is `first`.
pub(super) fn filled(meaning: &Expr, first: usize, args: &[Expr]) -> Expr {
    let mut e = meaning.clone();
    let mut pending = vec![&mut e];
    while let Some(e) = pending.pop() {
        let part = match &e.kind {
            ExprKind::Function { name, .. } => name.strip_prefix(record_call::READY).and_then(|n| n.parse::<usize>().ok()),
            _ => None,
        };
        match part.and_then(|n| n.checked_sub(first)).and_then(|n| args.get(n)) {
            Some(arg) => *e = arg.clone(),
            None => views::children(e, &mut pending, &mut Vec::new()),
        }
    }
    e
}

/// The call as an expression over the binder's ready parts from `first` on.
fn catalog_meaning(db: &Engine, name: &str, types: &[u32], first: usize, at: usize) -> Option<Expr> {
    let mut parts: Vec<Expr> = (0..types.len()).map(|n| node(ExprKind::Function {
        name: format!("{}{}", record_call::READY, first.saturating_add(n)), args: Vec::new(), star: false, distinct: false,
        builtin: false }, at, 1)).collect();
    if let Some(to) = db.coerced_by_name(name, types) { return cast(parts.pop()?, to, at); }
    let (oid, wanted) = db.catalog_function(name, types)?;
    let mut operands = Vec::new();
    for ((e, &given), &want) in parts.into_iter().zip(types).zip(&wanted) {
        operands.push(if given == want || want == Type::Unknown.oid() { e } else { cast(e, want, at)? });
    }
    match work(oid, name, &wanted)? {
        Work::Cast(to) => cast(operands.pop()?, to, at),
        Work::Call(other) => Some(call(other, operands, at)),
        Work::Operator(symbol) => {
            let right = Box::new(operands.pop()?);
            Some(match operands.pop() {
                Some(left) => {
                    let e = node(ExprKind::Binary { op: operator_call::binary_op(symbol), left: Box::new(left), right }, at, 3);
                    // A day and a time of day without a zone make a `timestamp`.
                    if name == "timestamptz" { cast(e, 1184, at)? } else { e }
                }
                None => node(ExprKind::Unary { op: operators::unary_op(symbol), operand: right }, at, 3),
            })
        }
    }
}
