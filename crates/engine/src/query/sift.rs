//! Conditions on what a query in FROM gives, tested by that query itself. In
//! `SELECT * FROM (SELECT page, version, row_number() OVER (PARTITION BY page
//! ORDER BY version DESC) n FROM revisions) r WHERE page = 5` an index can find
//! the rows of one page, and none of the others has to be sorted for it.
//!
//! That is right below a grouping or a window only for what all rows of a
//! group or partition have in common, and never below a LIMIT. The query around
//! it tests its conditions as they are written, so one that can't be moved is
//! left out here.
//!
//! It is done where a query is planned if the query is all that is read, and
//! otherwise when it runs: then it is also known which values the rows ask for
//! that it is joined to. See [`join::Step::keys`].
use super::*;

/// How many conditions are looked at.
const MOST: usize = 32;

impl Plan {
    /// `b`, which reads its result, as a condition on the rows that it reads
    /// itself. None if it can't be tested there, or is already.
    fn beneath_result(&self, b: &Bound) -> Option<Bound> {
        if !join::quiet(b) { return None; }
        let mut moved = b.clone();
        let whole = self.sets.is_empty() && self.windows.is_empty() && self.distinct.is_none();
        let placed = if whole && self.one_block() { self.beneath_list(&mut moved) } else { self.in_common(&mut moved) };
        (placed && !access::terms(self.filter.as_ref()).into_iter().any(|t| *t == moved)).then_some(moved)
    }

    /// Makes `b`, which reads the columns of its result, compute them from its
    /// sources. False if two rows of one group, partition or set of equal rows
    /// could differ in one of them.
    fn in_common(&self, b: &mut Bound) -> bool {
        if let Some(i) = b.kind.column_slot() {
            let Some(t) = self.targets.get(i).filter(|t| join::quiet(&t.bound)) else { return false; };
            let grouped = self.sets.is_empty() || self.sets.len() == 1 && self.group.contains(&t.bound);
            let parted = self.windows.iter().all(|w| {
                let (keys,split) = w.order();
                keys.iter().take(split).any(|k| k.bound == t.bound)
            });
            let single = self.distinct.as_ref().map_or(true,|on| on.is_empty() || on.iter().any(|n| self.sort.get(*n).is_some_and(|k| k.bound == t.bound)));
            if !grouped || !parted || !single { return false; }
            *b = t.bound.clone();
            return true;
        }
        matches!(b.kind,Kind::Stable(..)) || inherit::inner(b).into_iter().all(|c| self.in_common(c))
    }

    /// Whether leaving out a row early leaves the others as they are.
    fn sieves(&self) -> bool {
        self.limit.is_none() && self.offset.is_none() && !self.with_ties && self.marks.is_empty() && !self.pulled && self.recursive.is_none()
            && self.srfs.is_empty() && self.group_srfs.is_empty() && self.handed.is_empty() && !self.targets.iter().any(|t| t.bound.can_call())
    }

    /// The set operation that it is, if each of its arms can be asked.
    fn arms(&self) -> Option<&SetPlan> {
        self.set.as_deref().filter(|s| s.op == sql::SetOp::Union && !s.values)
    }

    /// Whether it can leave out by itself some rows for which `b`, which reads
    /// its result, isn't true, and doesn't do so yet.
    pub(in super::super) fn takes(&self, b: &Bound) -> bool {
        if !self.sieves() { return false; }
        if self.set.is_none() { return self.beneath_result(b).is_some(); }
        self.arms().is_some_and(|s| [&s.left,&s.right].into_iter().chain(&s.rows).any(|arm| arm.reads_as(b,&s.types) && arm.takes(b)))
    }

    /// Whether the columns that `b` reads of its result have the types that
    /// the set operation around it gives them.
    fn reads_as(&self, b: &Bound, types: &[Type]) -> bool {
        if let Some(i) = b.kind.column_slot() { return self.targets.get(i).is_some_and(|t| types.get(i) == Some(&t.bound.ty)); }
        b.children().into_iter().all(|c| self.reads_as(c,types))
    }

    /// Has it test by itself what it can of `terms`, which read its result.
    /// True if there were any.
    pub(super) fn sift(&mut self, terms: &[&Bound]) -> bool {
        if !self.sieves() { return false; }
        let mut any = false;
        if self.set.is_none() {
            for b in terms.iter().take(MOST) {
                let Some(b) = self.beneath_result(b) else { continue; };
                self.filter = Some(match self.filter.take() {
                    Some(f) => Bound::new(Kind::And(Box::new(f),Box::new(b)),Type::Bool,0),
                    None => b,
                });
                any = true;
            }
            return any;
        }
        if self.arms().is_none() { return false; }
        let Some(set) = self.set.as_deref_mut() else { return false; };
        let types = &set.types;
        for arm in [&mut set.left,&mut set.right].into_iter().chain(&mut set.rows) {
            let own: Vec<&Bound> = terms.iter().copied().filter(|b| arm.reads_as(b,types)).collect();
            any |= arm.sift(&own);
        }
        any
    }

    /// The query that gives the same rows as this one but for some for which
    /// one of `terms` isn't true. None if that makes no difference.
    pub(in super::super) fn sifted(&self, db: &Engine, terms: &[Bound]) -> Option<Plan> {
        let asked: Vec<&Bound> = terms.iter().filter(|t| self.takes(t)).collect();
        let ranks = if self.within.is_empty() { self.ranked(terms.iter()) } else { Vec::new() };
        if asked.is_empty() && ranks.is_empty() { return None; }
        let mut plan = self.clone();
        plan.sift(&asked);
        if !ranks.is_empty() { plan.within = ranks; }
        plan.unknown();
        plan.arrange(db);
        Some(plan)
    }

    /// What is kept of the results of the query that it was isn't its own.
    fn unknown(&mut self) {
        self.id.0 = None;
        self.fixed.0 = None;
        if let Some(set) = self.set.as_deref_mut() {
            for arm in [&mut set.left,&mut set.right].into_iter().chain(&mut set.rows) { arm.unknown(); }
        }
    }

    /// About how many rows it reads of its largest table.
    pub(in super::super) fn size(&self, engine: &Execution) -> usize {
        let own = self.inputs.iter().map(|i| i.size(engine)).max().unwrap_or(0);
        self.set.as_ref().map_or(own,|s| [&s.left,&s.right].into_iter().chain(&s.rows).map(|arm| arm.size(engine)).fold(own,usize::max))
    }

    /// Notes which of its WITH queries nothing reads but one place in a FROM
    /// list. That place may have the query leave out what it doesn't need.
    pub(super) fn only_once(&mut self, id: usize) {
        if let Some((_,plan)) = self.ctes.iter_mut().find(|c| c.0 == id) { plan.once = true; }
    }
}

impl Execution<'_> {
    /// The WITH query `id`, if only one place reads it, once.
    pub(in super::super) fn single_cte(&self, id: usize) -> Option<&Plan> {
        if !self.working.is_empty() { return None; }
        let (plan,outer,cache,lifted) = self.ctes.get(&id)?;
        let there = cache.lock().map_or(true,|rows| rows.is_some());
        (plan.once && plan.alone() && outer.is_empty() && lifted.is_none() && !there).then_some(*plan)
    }
}
