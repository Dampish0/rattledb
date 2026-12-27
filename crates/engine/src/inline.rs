//! A call of an SQL function whose body is one expression becomes that
//! expression, as PostgreSQL does it. A call needs a frame of its own, and
//! nothing outside can see into it: the expression can also be read in
//! parallel, or answered by an index.
use super::*;
use bind::Func;

/// How deep a body's own calls are followed.
const DEEP: usize = 6;
/// A larger body stays a call, so that nesting can't multiply it.
const LARGE: usize = 100;
/// An argument that is computed more than once has at most this many parts.
const CHEAP: usize = 8;

/// The clauses of a definition, where the function itself has to be seen: it
/// decides whether the definition is accepted.
fn defines(clause: &str) -> bool {
    matches!(clause,"index expression" | "index predicate" | "partition key expression" | "column generation expression"
        | "DEFAULT expression" | "DEFAULT expressions" | "check constraint" | "CHECK" | "trigger WHEN condition"
        | "transform expression" | "statistics expressions" | "ALTER TABLE")
}

/// Types that are no more than their values.
fn simple(t: Type) -> bool {
    matches!(t.element().unwrap_or(t),Type::Bool | Type::Bytea | Type::Int2 | Type::Int4 | Type::Int8 | Type::Float4 | Type::Float8
        | Type::Numeric | Type::Text | Type::Varchar | Type::Date | Type::Time | Type::Timetz | Type::Timestamp
        | Type::Timestamptz | Type::Interval | Type::Uuid | Type::Json | Type::Jsonb)
}

fn parts(b: &Bound) -> usize { b.children().into_iter().fold(1usize,|n,c| n.saturating_add(parts(c))) }

/// How often `b` reads parameter `n`.
fn uses(b: &Bound, n: usize) -> usize {
    if let Kind::Param(i) = b.kind { return usize::from(i == n); }
    b.children().into_iter().fold(0usize,|sum,c| sum.saturating_add(uses(c,n)))
}

/// Whether a value that was worked out while `b` was bound rests on a
/// parameter.
fn settled(b: &Bound) -> bool {
    if let Kind::Stable(operand,_) = &b.kind { return reads(operand); }
    b.children().into_iter().any(settled)
}

fn reads(b: &Bound) -> bool { matches!(b.kind,Kind::Param(_)) || b.children().into_iter().any(reads) }

/// Whether `b` is surely NULL if any parameter in it is.
fn strict(b: &Bound) -> bool {
    let own = match &b.kind {
        Kind::Param(_) | Kind::Const(_) | Kind::NumericLiteral(_) | Kind::Arith(..) | Kind::Neg(_) | Kind::Cmp(..)
        | Kind::Func(Func::Lower | Func::Upper | Func::Length | Func::Abs,_) => true,
        Kind::Cast { operand, .. } => operand.ty.element().is_none() && b.ty.element().is_none(),
        Kind::Concat(x,y) => x.ty.is_text() && y.ty.is_text(),
        _ => false,
    };
    own && b.children().into_iter().all(strict)
}

/// An argument that can as well be computed twice.
fn cheap(b: &Bound) -> bool {
    matches!(b.kind,Kind::Agg(_) | Kind::Extra(_)) || join::repeatable(b) && parts(b) <= CHEAP
}

/// Whether `b` may read a column. A grouped query checks which ones, so the
/// argument can't just go.
fn looks(b: &Bound) -> bool {
    matches!(b.kind,Kind::Column(_) | Kind::WireColumn(..)) || b.queries() || b.children().into_iter().any(looks)
}

/// Whether PostgreSQL's planner would find more in the body than the function
/// declares, and leave the call alone.
fn exceeds(volatility: &str, b: &Bound) -> bool {
    volatility == "immutable" && (volatility::stable(b) || uncertain(b))
}

fn uncertain(b: &Bound) -> bool {
    !matches!(b.kind,Kind::Param(_)) && stored::mutable(b,None) || b.children().into_iter().any(uncertain)
}

/// Puts the arguments in the places of the parameters.
fn fill(b: &mut Bound, args: &[Bound], at: usize) -> Option<()> {
    b.pos = at;
    if let Kind::Param(n) = b.kind {
        let arg = args.get(n.checked_sub(1)?)?;
        *b = Bound { typmod: -1, ..arg.clone() };
        return Some(());
    }
    for c in inherit::inner(b) { fill(c,args,at)?; }
    Some(())
}

/// The expression that a body consists of.
fn lone(mut statements: Vec<Statement>) -> Option<Statement> {
    let last = statements.pop().filter(|_| statements.is_empty())?;
    let Statement::Select(s) = &last else { return None; };
    let bare = s.principal.is_none() && s.locks.is_empty() && s.ctes.is_empty() && s.set.is_none() && s.distinct.is_none()
        && s.from.is_empty() && s.filter.is_none() && s.group_by.is_empty() && s.sets.is_empty() && s.grouping.is_empty()
        && s.windows.is_empty() && s.having.is_none() && s.order_by.is_empty() && s.limit.is_none() && s.offset.is_none();
    (bare && matches!(s.items.as_slice(),[sql::SelectItem::Expr { .. }])).then_some(last)
}

impl Engine {
    /// `b`, a call of a user function, as the body of that function.
    pub(super) fn inlined(&self, b: &Bound, clause: &str, at: usize) -> Option<Bound> {
        // A definition records which routines it depends on.
        let defining = self.bindings.try_borrow().map_or(true,|slot| slot.is_some());
        if !self.rebinding() && (defining || defines(clause)) { return None; }
        self.expanded(b,at)
    }

    /// `inlined`, wherever the call is.
    pub(super) fn expanded(&self, b: &Bound, at: usize) -> Option<Bound> {
        let Kind::User(oid,args) = &b.kind else { return None; };
        let found = self.objects.functions.get(oid)?;
        if found.language != "sql" || found.definer || found.set || found.procedure || found.trigger || found.event || !found.config.is_empty() { return None; }
        let active = self.active_calls();
        if active.contains(oid) || active.len() >= DEEP || self.stack.check().is_err() { return None; }
        if !self.allowed(self.uid(),*oid,"function","execute","",false) { return None; }
        let f = self.called(b).ok()?;
        let [(_,result)] = f.outputs.as_slice() else { return None; };
        if !simple(*result) || f.results.iter().any(|d| d.domain != 0) || args.len() != f.args.len() { return None; }
        let fits = |(a,p): (&Bound,&plpgsql::Argument)| (p.mode == "in" || p.mode == "variadic") && p.declared.domain == 0
            && simple(p.ty) && p.ty == a.ty && a.wire().is_none();
        if !args.iter().zip(&f.args).all(fits) { return None; }
        if f.strict && args.iter().any(|a| matches!(a.kind,Kind::Const(Value::Null))) {
            return Some(Bound::new(Kind::Const(Value::Null),*result,at));
        }
        let mut body = self.body_of(*oid,&f)?;
        let count = parts(&body);
        if matches!(body.kind,Kind::Param(_)) || count > LARGE || !join::repeatable(&body) || settled(&body)
            || exceeds(&f.volatility,&body) { return None; }
        // A strict function gives NULL without a look at its body.
        let tested = f.strict && !(strict(&body) && (1..=args.len()).all(|n| uses(&body,n) > 0));
        let often = |n: usize| uses(&body,n) > 1 || tested;
        if args.iter().enumerate().any(|(i,a)| often(i.saturating_add(1)) && !cheap(a) || uses(&body,i.saturating_add(1)) == 0 && looks(a)) { return None; }
        fill(&mut body,args,at)?;
        if tested {
            let tests = args.iter().map(|a| Bound::new(Kind::IsNull { operand: Box::new(a.clone()), negated: false },Type::Bool,at));
            if let Some(test) = tests.reduce(|x,y| Bound::new(Kind::Or(Box::new(x),Box::new(y)),Type::Bool,at)) {
                let null = Bound::new(Kind::Const(Value::Null),*result,at);
                body = Bound::new(Kind::Case { whens: vec![(test,null)], else_result: Some(Box::new(body)) },*result,at);
            }
        }
        body.typmod = -1;
        Some(body)
    }

    /// The body of `f` as an expression over its parameters, bound as a call
    /// would bind it. What can't be bound fails when it's called.
    fn body_of(&self, oid: u32, f: &plpgsql::Routine) -> Option<Bound> {
        let written = f.body.trim_start();
        if !f.sql_body && !written.get(..6).is_some_and(|w| w.eq_ignore_ascii_case("select")) { return None; }
        let statements = if f.sql_body { sql::parse_stored(&f.body) } else { sql::parse_in(&f.body,Some(&self.settings.database)) };
        let mut statement = lone(statements.ok()?)?;
        let mut child = self.callee(self.stack);
        let vars = child.argument_vars(f);
        child.enter_body(self,oid,&vars);
        let found = match f.body_bindings.first() {
            Some(ids) => {
                let saved = child.begin_bindings(Some(ids),true).ok()?;
                let found = child.routine_inputs(&mut statement,&f.known).and_then(|_| child.body_value(&statement,f));
                child.end_bindings(saved,found).ok()?.0
            }
            None => child.body_value(&statement,f).ok()?,
        };
        if child.momentary.get() { self.momentary.set(true); }
        found
    }

    fn body_value(&self, statement: &Statement, f: &plpgsql::Routine) -> Result<Option<Bound>,SqlError> {
        let (Statement::Select(s),[(_,result)]) = (statement,f.outputs.as_slice()) else { return Ok(None); };
        let [sql::SelectItem::Expr { expr, .. }] = s.items.as_slice() else { return Ok(None); };
        let mut binder = Binder::query(self,None,"SELECT");
        let b = binder.bind(expr)?;
        if !binder.windows.is_empty() || !binder.srfs.is_empty() || !binder.aggregates.is_empty() { return Ok(None); }
        if b.wire().is_some() || builtin::wire(&b).is_some() { return Ok(None); }
        if b.ty == *result { return Ok(Some(b)); }
        if b.ty != Type::Unknown && !bind::implicit_cast(b.ty,*result) { return Ok(None); }
        binder.coerce_implicit(b,*result).map(Some)
    }
}
