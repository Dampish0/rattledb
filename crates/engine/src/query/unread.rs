//! Columns of a sub-query in FROM, or of a `WITH` query, that nothing around
//! it reads. PostgreSQL doesn't compute them, so neither may their errors
//! show nor should they cost anything: `SELECT count(*) FROM (SELECT id*id FROM t) o`.
//!
//! This only changes bound plans, once the query around them is bound. What a
//! definition depends on has been noted by then.

use super::*;
use bind::AggFunc;

/// What an aggregate computes for each row of its group.
fn parts(a: &AggSpec) -> Vec<&Bound> {
    a.arg.iter().chain(&a.direct).chain(&a.separator).chain(&a.filter).chain(a.order.iter().map(|k| &k.bound)).collect()
}

/// Whether PostgreSQL would leave `b` out if nobody read it: computing it does
/// nothing but give a value or fail. `p` is the query that it is part of.
fn idle(db: &Engine, p: Option<&Plan>, b: &Bound) -> bool {
    let fits = match &b.kind {
        Kind::Agg(i) => p.and_then(|p| p.aggregates.get(*i)).map_or(false,|a| parts(a).into_iter().all(|b| idle(db,None,b))),
        Kind::Extra(slot) => p.and_then(|p| p.windows.iter().find(|w| w.at() == *slot)).map_or(false,|w| {
            w.expressions().into_iter().chain(w.agg.iter().flat_map(|a| parts(a))).all(|b| idle(db,p,b))
        }),
        Kind::User(oid,_) => db.objects.functions.get(oid).map_or(false,|f| f.volatility != "volatile"),
        _ => match b.plan() {
            Some(q) => q.idle(db),
            None => steady(b) && !b.writes_large(),
        },
    };
    fits && b.children().into_iter().all(|c| idle(db,p,c))
}

/// Marks the columns that `b` reads of a row in `read`, also where a sub-query
/// does. False if that isn't plain to see.
pub(crate) fn mark_deep(b: &Bound, read: &mut [bool]) -> bool {
    if matches!(b.kind,Kind::Rows { .. }) { return false; }
    if let Some(q) = b.plan() { if !q.reads_around(read) { return false; } }
    if let Some(read) = b.kind.column_slot().and_then(|i| read.get_mut(i)) { *read = true; }
    b.children().into_iter().all(|c| mark_deep(c,read))
}

/// `mark_deep` for expressions over a row of `width` columns that those of
/// `around` follow, which alone are of interest.
pub(crate) fn mark_beyond(all: Vec<&Bound>, width: usize, around: &mut [bool]) -> bool {
    let mut read = vec![false; width.saturating_add(around.len())];
    if !all.into_iter().all(|b| mark_deep(b,&mut read)) { return false; }
    for (to,from) in around.iter_mut().zip(read.into_iter().skip(width)) { *to |= from; }
    true
}

/// The columns that each item of a FROM list is asked for, if `read` are those
/// that the statement reads of the whole.
fn asked(inputs: &[join::Input], mut read: Vec<bool>) -> Vec<Vec<bool>> {
    let mut at = 0usize;
    for input in inputs {
        // It may read columns of the items before it.
        if let Some(left) = read.get_mut(..at) { if !input.reads_left(left) { left.fill(true); } }
        at = at.saturating_add(input.width);
    }
    let mut at = 0usize;
    let mut out = Vec::new();
    for input in inputs {
        let end = at.saturating_add(input.width);
        out.push(read.get(at..end).map_or_else(|| vec![true; input.width],|own| own.to_vec()));
        at = end;
    }
    out
}

/// Stop the sources that UPDATE and DELETE join to their target from computing
/// what the statement doesn't read. The expressions in `all` come with the
/// number of columns that the target has before those of the sources.
pub(crate) fn leave_out(db: &Engine, inputs: &mut [join::Input], all: Vec<(usize,&Bound)>) {
    if !inputs.iter().any(join::Input::computes) { return; }
    let mut read = vec![false; inputs.iter().fold(0,|n: usize,i| n.saturating_add(i.width))];
    if !all.into_iter().all(|(ahead,b)| mark_beyond(vec![b],ahead,&mut read)) { return; }
    let own = asked(inputs,read);
    for (input,own) in inputs.iter_mut().zip(own) { input.leave_out(db,own); }
}

impl Plan {
    /// All that it computes from the rows of its FROM list.
    pub(super) fn expressions(&self) -> Vec<&Bound> {
        let mut all: Vec<&Bound> = self.targets.iter().map(|t| &t.bound).chain(&self.filter).chain(&self.group).chain(&self.having)
            .chain(self.sort.iter().map(|k| &k.bound)).chain(&self.limit).chain(&self.offset).collect();
        for a in &self.aggregates { all.extend(parts(a)); }
        for w in &self.windows {
            all.extend(w.expressions());
            if let Some(a) = &w.agg { all.extend(parts(a)); }
        }
        for (_,f) in self.srfs.iter().chain(&self.group_srfs) { all.extend(f.arguments()); }
        all
    }

    /// Whether running it does nothing but give rows or fail.
    pub(crate) fn idle(&self, db: &Engine) -> bool {
        if db.stack.check().is_err() || self.pulled || !self.marks.is_empty() || self.recursive.is_some() || !self.srfs.is_empty()
            || !self.group_srfs.is_empty() || !self.handed.is_empty() { return false; }
        self.expressions().into_iter().all(|b| matches!(b.kind,Kind::Agg(_) | Kind::Extra(_)) || idle(db,Some(self),b))
            && self.inputs.iter().all(|i| i.idle(db)) && self.ctes.iter().all(|c| c.1.idle(db))
            && self.set.as_ref().map_or(true,|s| s.left.idle(db) && s.right.idle(db) && s.rows.iter().all(|r| r.idle(db)))
    }

    /// Marks what it reads of the row around it, in all its parts.
    pub(crate) fn reads_around(&self, around: &mut [bool]) -> bool {
        if self.alone() { return true; }
        if self.recursive.is_some() || !self.handed.is_empty() { return false; }
        mark_beyond(self.expressions(),self.width,around)
            && self.inputs.iter().scan(0usize,|at,i| {
                let before = *at;
                *at = before.saturating_add(i.width);
                Some((before,i))
            }).all(|(before,i)| i.reads_around(before,around)) && self.ctes.iter().all(|c| c.1.reads_around(around))
            && self.set.as_ref().map_or(true,|s| s.left.reads_around(around) && s.right.reads_around(around)
                && s.rows.iter().all(|r| r.reads_around(around)))
    }

    /// Which columns of its FROM list it reads. All if that isn't plain to see.
    fn reads(&self) -> Vec<bool> {
        let mut read = vec![false; self.width];
        if self.handed.is_empty() && self.expressions().into_iter().all(|b| mark_deep(b,&mut read)) { read } else { vec![true; self.width] }
    }

    /// The columns that each item of its FROM list is asked for.
    fn asked(&self) -> Vec<Vec<bool>> {
        asked(&self.inputs,self.reads())
    }

    /// Stop the sub-queries in its FROM and WITH lists from computing what it
    /// doesn't read. `named` has each `WITH` query's id, how
    /// often it is named, and whether it says MATERIALIZED.
    pub(crate) fn leave_out(&mut self, db: &Engine, named: &[(usize, usize, Option<bool>)]) {
        if named.is_empty() && !self.inputs.iter().any(join::Input::computes) || db.stack.check().is_err() { return; }
        let asked = self.asked();
        for (input,own) in self.inputs.iter_mut().zip(asked) { input.leave_out(db,own); }
        // A later WITH query can read an earlier one.
        for &(id,uses,materialized) in named.iter().rev() {
            if materialized == Some(true) || uses == 0 || uses > 1 && materialized.is_none() { continue; }
            let mut found = Found { id,uses:0,read:Vec::new() };
            self.find(&mut found);
            if found.uses != uses { continue; }
            if let Some((_,plan)) = self.ctes.iter_mut().find(|c| c.0 == id) {
                if !plan.idle(db) { continue; }
                plan.shorten(db,&found.read);
            }
            if uses == 1 { self.only_once(id); }
        }
    }

    /// Whether its result has more than constants and columns of tables.
    pub(crate) fn computes(&self) -> bool {
        self.set.is_some() || self.inputs.iter().any(join::Input::queries)
            || self.targets.iter().any(|t| !matches!(t.bound.kind,Kind::Const(_) | Kind::Param(_)) && t.bound.kind.column_slot().is_none())
    }

    /// Looks for the places in FROM lists that name a `WITH` query, also in
    /// the sub-queries of expressions.
    pub(crate) fn find(&self, found: &mut Found) {
        let mut pending = self.expressions();
        while let Some(b) = pending.pop() {
            if let Some(q) = b.plan() { q.find(found); }
            pending.extend(b.children());
        }
        for (input,own) in self.inputs.iter().zip(self.asked()) { input.find(found,own); }
        for (_,plan) in &self.ctes { plan.find(found); }
        if let Some(set) = &self.set {
            for arm in [&set.left,&set.right].into_iter().chain(&set.rows) { arm.find(found); }
        }
    }

    /// Give NULL for the columns of its result that aren't in `read`, where
    /// PostgreSQL wouldn't compute them.
    pub(crate) fn shorten(&mut self, db: &Engine, read: &[bool]) {
        let distinct = self.distinct.as_ref().map_or(false,|keys| keys.is_empty());
        if self.recursive.is_some() || distinct || !self.handed.is_empty() || db.stack.check().is_err() { return; }
        if let Some(set) = &self.set {
            let same = |arm: &Plan| arm.targets.len() == set.types.len() && arm.targets.iter().zip(&set.types).all(|(t,ty)| t.bound.ty == *ty);
            // PostgreSQL reads the parts of a plain UNION ALL one by one. The rest it computes as a whole.
            if !set.all || !matches!(set.op,sql::SetOp::Union) || set.values || !self.sort.is_empty() || self.limit.is_some()
                || self.offset.is_some() || !self.ctes.is_empty() || !same(&set.left) || !same(&set.right) { return; }
        }
        // Plain columns cost nothing, unless a sub-query computes them.
        let nested = self.set.is_some() || self.inputs.iter().any(join::Input::queries);
        let mut gone = Vec::new();
        for (n,t) in self.targets.iter().enumerate() {
            let trivial = matches!(t.bound.kind,Kind::Const(_) | Kind::Param(_)) || !nested && t.bound.kind.column_slot().is_some();
            if !trivial && !read.get(n).copied().unwrap_or(true) && idle(db,Some(self),&t.bound) { gone.push(n); }
        }
        if gone.is_empty() { return; }
        for n in gone {
            if let Some(t) = self.targets.get_mut(n) { t.bound.kind = Kind::Const(Value::Null); }
        }
        self.traits = Traits(None);
        self.spare();
        if let Some(set) = &mut self.set {
            set.left.shorten(db,read);
            set.right.shorten(db,read);
        }
        self.leave_out(db,&[]);
    }

    /// Makes the aggregates and window functions that nothing reads any more
    /// into ones that are cheap and can't fail. The others keep their places,
    /// and the sort keys of a window are still computed, as in PostgreSQL.
    fn spare(&mut self) {
        if self.aggregates.is_empty() && self.windows.is_empty() { return; }
        let mut aggregates = BTreeSet::new();
        let mut extras = BTreeSet::new();
        let mut pending: Vec<&Bound> = self.targets.iter().map(|t| &t.bound).chain(&self.having).chain(self.sort.iter().map(|k| &k.bound)).collect();
        for w in &self.windows { pending.extend(w.expressions()); }
        for (_,f) in &self.srfs { pending.extend(f.arguments()); }
        while let Some(b) = pending.pop() {
            // It may read an aggregate of this query.
            if b.plan().is_some() { return; }
            match b.kind {
                Kind::Agg(i) => { aggregates.insert(i); }
                Kind::Extra(i) => { extras.insert(i); }
                _ => {}
            }
            pending.extend(b.children());
        }
        for (n,a) in self.aggregates.iter_mut().enumerate() {
            if aggregates.contains(&n) { continue; }
            *a = AggSpec { func: AggFunc::CountStar,filter: None,order: Vec::new(),direct: None,arg: None,separator: None,
                distinct: false,ty: Type::Int8,user: None };
        }
        for w in &mut self.windows { if !extras.contains(&w.at()) { w.spare(); } }
    }
}

/// Where FROM lists name one `WITH` query, and the columns that are read there.
pub(crate) struct Found {
    pub id: usize,
    pub uses: usize,
    pub read: Vec<bool>,
}

impl Found {
    pub fn add(&mut self, own: &[bool]) {
        self.uses = self.uses.saturating_add(1);
        if self.read.len() < own.len() { self.read.resize(own.len(),false); }
        for (to,from) in self.read.iter_mut().zip(own) { *to |= *from; }
    }
}
