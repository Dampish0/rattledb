//! Whether the rows that a table has already keep a rule that is new to it:
//! NOT NULL, a CHECK or a foreign key.
//!
//! Each question is asked as a query that counts the rows that break the
//! rule. So it reads packed columns instead of rows, several threads read a
//! large table, and a foreign key is one join instead of a look into the index
//! of the other table for each row. Whoever asks reads the rows one by one if
//! the answer is no, and finds the first row that breaks the rule as before:
//! this module makes no errors of its own, and leaves those of an expression
//! to that way, too.
use super::*;
use bind::{Bound,CmpOp,Kind};
use constraints::Foreign;
use query::Execution;

/// With fewer rows, a query takes longer to prepare than to do without.
const LEAST: usize = 500;
/// How many conditions of a CHECK are counted one after the other, if they
/// could be counted at once. Each is one more pass over the table, but a
/// simple one takes next to no time.
const APART: usize = 4;
/// The superuser that every cluster has. Policies don't apply to it, and
/// it may read every table: a rule is about all rows.
const EVERYBODY: u32 = 10;

/// Whether the values of these types that `=` calls equal are the same for an
/// index too, so that no two rows of a unique key equal one value.
fn joined(a: Type, b: Type) -> bool {
    let whole = |t: Type| matches!(t,Type::Int2 | Type::Int4 | Type::Int8);
    let text = |t: Type| matches!(t,Type::Text | Type::Varchar);
    whole(a) && whole(b) || text(a) && text(b) || a == b && matches!(a,Type::Bool | Type::Numeric | Type::Bpchar | Type::Date
        | Type::Time | Type::Timestamp | Type::Timestamptz | Type::Uuid | Type::Bytea)
}

fn opposite(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::NotEq,
        CmpOp::NotEq => CmpOp::Eq,
        CmpOp::Lt => CmpOp::GtEq,
        CmpOp::GtEq => CmpOp::Lt,
        CmpOp::Gt => CmpOp::LtEq,
        CmpOp::LtEq => CmpOp::Gt,
    }
}

/// A condition that is true for exactly the rows for which `b` is false. It
/// has comparisons where it can, since those are tested by columns.
fn broken(b: &Bound) -> Bound {
    let simple = |x: &Bound| query::parallel::plain(x.ty);
    let kind = match &b.kind {
        Kind::Or(x,y) => Kind::And(Box::new(broken(x)),Box::new(broken(y))),
        Kind::Cmp(op,x,y) if simple(x) && simple(y) => Kind::Cmp(opposite(*op),x.clone(),y.clone()),
        // A row can be neither NULL nor NOT NULL.
        Kind::IsNull { operand,negated } if simple(operand) => Kind::IsNull { operand:operand.clone(),negated:!negated },
        _ => Kind::Not(Box::new(b.clone())),
    };
    Bound { kind,ty:Type::Bool,typmod:-1,pos:b.pos }
}

/// Whether a query finds each row for which `b` is false, or fails where `b`
/// does. After `NULL OR` a CHECK goes on to what may fail, and a query, which
/// has no use for the row any more, doesn't.
fn decided(b: &Bound) -> bool {
    match &b.kind {
        Kind::And(..) | Kind::Or(..) => join::quiet(b),
        Kind::Not(x) => decided(x),
        _ => true,
    }
}

/// Conditions of which one is true for a row that is against the CHECK `b`, and
/// none for the others. None if they could miss an error.
pub(super) fn against(b: &Bound) -> Option<Vec<Bound>> {
    let terms = access::terms(Some(b));
    if terms.len() > APART && join::quiet(b) { return Some(vec![broken(b)]); }
    if terms.iter().all(|t| decided(t)) { Some(terms.into_iter().map(broken).collect()) } else { None }
}

impl Engine {
    /// Whether every row of `t` has a value in `slot`.
    pub(super) fn all_filled(&self, t: &Table, slot: usize) -> Result<bool,SqlError> {
        if !self.countable(t) { return Ok(false); }
        let Some(c) = t.columns.get(slot) else { return Ok(false); };
        let value = Bound { kind:Kind::Column(slot),ty:c.ty,typmod:-1,pos:0 };
        self.asked(|| self.breaking(t,vec![Bound { kind:Kind::IsNull { operand:Box::new(value),negated:false },ty:Type::Bool,typmod:-1,pos:0 }]))
    }

    /// Whether the CHECK `b` is false for no row of `t`.
    pub(super) fn all_pass(&self, t: &Table, b: &Bound) -> Result<bool,SqlError> {
        if !self.countable(t) || b.can_call() { return Ok(false); }
        let Some(filters) = against(b) else { return Ok(false); };
        self.asked(|| self.breaking(t,filters))
    }

    /// Whether every row of `t` that has a key `f` finds it in the other table,
    /// which nobody else may be changing.
    pub(super) fn all_refer(&self, t: &Table, f: &Foreign) -> Result<bool,SqlError> {
        let parent = if f.parent == t.key() { t } else { self.tables.get(&f.parent).ok_or_else(no_transaction)? };
        if !self.countable(t) || !self.as_known(parent) { return Ok(false); }
        let (own,keys) = (constraints::slots(t,&f.columns)?,constraints::slots(parent,&f.keys)?);
        let mut pairs = own.iter().zip(&keys);
        let fits = pairs.all(|(a,b)| matches!((t.columns.get(*a),parent.columns.get(*b)),(Some(a),Some(b)) if joined(a.ty,b.ty)));
        let unique = parent.indexes.iter().any(|x| x.eligible() && x.spec.unique && !x.extra.invalid && x.keys.len() == keys.len()
            && x.keys.iter().all(|k| keys.contains(k)));
        // An operator of a user would be asked instead of the built-in one.
        let ours = self.objects.operators.values().all(|o| o.name != "=");
        if !fits || !unique || !ours || own.len() != keys.len() { return Ok(false); }
        let child: Vec<String> = f.columns.iter().map(|c| format!("t.{}",system::deparse::quote(c))).collect();
        let other: Vec<String> = f.keys.iter().map(|c| format!("p.{}",system::deparse::quote(c))).collect();
        let each = |after: &str| child.iter().map(|c| format!("{} {}",c,after)).collect::<Vec<_>>();
        let equal: Vec<String> = child.iter().zip(&other).map(|(a,b)| format!("{} = {}",a,b)).collect();
        let from = format!("SELECT pg_catalog.count(*) FROM ONLY {} t",self.only_name(t));
        self.asked(|| {
            if f.full && child.len() > 1 {
                let mixed = format!("{} WHERE ({}) AND ({})",from,each("IS NULL").join(" OR "),each("IS NOT NULL").join(" OR "));
                if self.count(&mixed,None)? != 0 { return Ok(false); }
            }
            // A key is there at most once, so each row is counted once if at all.
            let asking = self.count(&format!("{} WHERE {}",from,each("IS NOT NULL").join(" AND ")),None)?;
            Ok(asking == 0 || asking == self.count(&format!("{} JOIN ONLY {} p ON {}",from,self.only_name(parent),equal.join(" AND ")),None)?)
        })
    }

    /// Whether a query sees the rows of `t` as this definition has them: a
    /// statement that changes a definition works on a copy of it.
    fn as_known(&self, t: &Table) -> bool {
        t.part.key.is_none() && self.tables.get(&t.key()).map_or(false,|known| known.oid == t.oid
            && known.settings.filled.len() == t.settings.filled.len() && known.columns.len() == t.columns.len()
            && known.columns.iter().zip(&t.columns).all(|(a,b)| a.ty == b.ty && a.name == b.name))
    }

    /// The same for a table that is worth a query.
    fn countable(&self, t: &Table) -> bool {
        self.as_known(t) && self.tx().map_or(false,|tx| tx.about(t.oid).map_or(true,|n| n >= LEAST))
    }

    fn only_name(&self, t: &Table) -> String {
        format!("{}.{}",system::deparse::quote(self.space_name(t.schema)),system::deparse::quote(&t.name))
    }

    /// Whether none of these conditions is true for any row of `t`.
    fn breaking(&self, t: &Table, filters: Vec<Bound>) -> Result<bool,SqlError> {
        let query = format!("SELECT pg_catalog.count(*) FROM ONLY {} t",self.only_name(t));
        for f in filters { if self.count(&query,Some(f))? != 0 { return Ok(false); } }
        Ok(true)
    }

    /// The number that a query gives, with a condition for the rows of its table.
    fn count(&self, text: &str, filter: Option<Bound>) -> Result<i64,SqlError> {
        let Some(sql::Statement::Select(s)) = sql::parse(text)?.pop() else { return Err(no_transaction()); };
        let role = self.view_role.replace(Some(EVERYBODY));
        let plan = self.plan(&s,None,None);
        self.view_role.set(role);
        let mut plan = plan?;
        if let Some(f) = filter {
            let mut filter = Some(f);
            quals::arrange(self,&mut filter,plan.width,&|| vec![0],quals::Place::Where);
            if let Some(b) = &mut filter { access::fold(self,b); }
            plan.filter = filter;
        }
        let rows = self.beside_rows(true,|| plan.execute(&Execution::new(self),&[]))?;
        match rows.first().and_then(|r| r.first()) { Some(Value::Int8(n)) => Ok(*n), _ => Err(no_transaction()) }
    }

    /// What `ask` says. False if it failed for a reason that is for whoever
    /// reads row by row to find out: a cancelled statement and one that has to
    /// run again end here.
    fn asked(&self, ask: impl FnOnce() -> Result<bool,SqlError>) -> Result<bool,SqlError> {
        match ask() {
            Err(e) if !e.code.starts_with("57") && !self.tx()?.denied() => Ok(false),
            other => other,
        }
    }
}
