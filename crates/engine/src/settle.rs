//! What follows a statement's writes: its foreign keys, deferred uniqueness
//! and AFTER triggers. The statements of one `WITH` leave all of this until
//! the last of them has run, as in PostgreSQL.
//!
//! All of it is one queue. For each written row it has the AFTER ROW triggers
//! and the foreign keys by the names of PostgreSQL's triggers, then come the
//! statement triggers. An action such as ON DELETE CASCADE writes when its turn
//! comes, and what its own rows leave to do goes to the end. So a key can find
//! or miss a row that another key's action removes.
use super::*;
use plpgsql::{Trigger,Var};
use std::sync::Arc;

/// An AFTER ROW trigger's call: its function and arguments, the transition
/// tables that it reads, and how it can be deferred.
pub(super) type Call = (u32,Vec<Var>,Option<transition::Wants>,Option<constraint_triggers::Deferral>);

/// What a written row leaves to do. PostgreSQL has triggers for foreign keys
/// too, and fires all of a row's AFTER ROW triggers by name.
pub(super) enum Left {
    /// A trigger whose name comes before those of foreign keys.
    Early(Box<Call>),
    Keys(trigger::Edit),
    Late(Box<Call>),
}

/// What the rows that a statement wrote in one table leave to do.
pub(super) struct Rows {
    /// The table that the statement names, whose row type `captured` has.
    pub named: u32,
    /// The tables that store the rows.
    pub tables: BTreeSet<u32>,
    pub left: Vec<Left>,
    pub captured: transition::Captured,
}

/// The AFTER STATEMENT triggers of one table and event.
pub(super) struct Closing {
    pub named: u32,
    pub op: &'static str,
    pub triggers: Vec<(Trigger,Option<Bound>)>,
    /// They fire when this many of `Rest::rows` have had their row triggers.
    pub after: usize,
}

/// In the order of the writes.
#[derive(Default)]
pub(super) struct Rest {
    pub rows: Vec<Rows>,
    pub closing: Vec<Closing>,
}

impl Rest {
    /// The main statement of a `WITH` has run. What it read was written
    /// along with it, so those statement triggers wait for its rows.
    pub fn main_done(&mut self) {
        let done = self.rows.len();
        for c in &mut self.closing { c.after = done; }
    }
}

/// What a statement and the actions of foreign keys that it started did to one
/// table by one kind of event. A new one begins when a trigger has read the
/// transition tables of this one.
#[derive(Default)]
struct Set {
    captured: transition::Captured,
    /// Whether the BEFORE STATEMENT triggers have fired.
    begun: bool,
    /// Of the AFTER STATEMENT triggers that wait only the last ones fire.
    last: u64,
    made: BTreeMap<transition::Wants,transition::Relations>,
}

/// One part of the queue: the rows of a statement in a table, and the
/// statement triggers that follow them.
struct Batch {
    /// The table whose owner's rights an action of a foreign key has.
    owner: Option<u32>,
    left: Vec<Left>,
    /// Whether deferrable unique keys are still to be checked for the rows.
    unique: bool,
    /// The set of each kind of event.
    sets: BTreeMap<&'static str,usize>,
    /// With the set and the number in `Set::last`.
    closing: Vec<(Closing,usize,u64)>,
}

/// What a statement leaves to do, in PostgreSQL's order. The actions of foreign
/// keys write at once, but what follows from that goes to the end.
#[derive(Default)]
pub(super) struct Queue {
    batches: std::collections::VecDeque<Batch>,
    sets: Vec<Set>,
    /// The sets that take more rows.
    open: BTreeMap<(u32,&'static str),usize>,
    count: u64,
    /// The foreign keys of the tables, as long as the definitions stay.
    known: BTreeMap<u32,Arc<constraints::Known>>,
    edits: usize,
}

impl Queue {
    fn set(&mut self, table: u32, op: &'static str) -> usize {
        if let Some(&n) = self.open.get(&(table,op)) { return n; }
        let n = self.sets.len();
        self.sets.push(Set::default());
        self.open.insert((table,op),n);
        n
    }

    /// Whether the BEFORE STATEMENT triggers of this event are still to fire.
    pub fn begins(&mut self, table: u32, op: &'static str) -> bool {
        let n = self.set(table,op);
        self.sets.get_mut(n).map_or(false,|s| !std::mem::replace(&mut s.begun,true))
    }

    /// A trigger reads the transition tables of a set, so no row comes to it any more.
    fn close(&mut self, n: usize) { self.open.retain(|_,m| *m != n); }

    /// What a trigger sees that asks for transition tables.
    fn relations(&mut self, n: Option<usize>, wants: Option<transition::Wants>) -> transition::Relations {
        let (Some(n),Some(wants)) = (n,wants) else { return Default::default(); };
        self.close(n);
        let Some(set) = self.sets.get_mut(n) else { return Default::default(); };
        if let Some(found) = set.made.get(&wants) { return found.clone(); }
        let found = wants.relations(&set.captured);
        set.made.insert(wants,found.clone());
        found
    }

    /// The keys of a table, read again after a change of definitions.
    fn keys(&mut self, db: &Engine, table: u32) -> Result<Arc<constraints::Known>,SqlError> {
        if self.edits != db.edits { self.known.clear(); self.edits = db.edits; }
        if let Some(known) = self.known.get(&table) { return Ok(known.clone()); }
        let known = Arc::new(db.known_keys(table)?);
        self.known.insert(table,known.clone());
        Ok(known)
    }
}

impl Engine {
    /// The running statement has written its rows. Do what is left, or leave
    /// it to the end of the `WITH` that it belongs to.
    pub(super) fn conclude(&mut self, mut rest: Rest) -> Result<(),SqlError> {
        self.rows_written();
        if let Some(waiting) = &mut self.changes.get_mut().waiting {
            waiting.rows.extend(rest.rows);
            for c in &mut rest.closing { c.after = waiting.rows.len(); }
            waiting.closing.extend(rest.closing);
            return Ok(());
        }
        for c in &mut rest.closing { c.after = c.after.min(rest.rows.len()); }
        // Most statements leave no foreign key to check and nothing to fire.
        if rest.rows.iter().all(|r| r.left.is_empty()) && rest.closing.iter().all(|c| c.triggers.is_empty()) {
            for r in &rest.rows { self.mark_unique(r); }
            return self.recheck(false);
        }
        let mut queue = Queue::default();
        self.enqueue(&mut queue,rest,None);
        self.settle_queue(queue)
    }

    /// The statement in progress has written its rows.
    pub(super) fn rows_written(&mut self) { if self.images.get_mut().command != 0 { self.journal.written(); } }

    /// Note the deferrable unique keys of the tables that these rows are in.
    /// Says whether there is one.
    fn mark_unique(&self, rows: &Rows) -> bool {
        let mut any = false;
        for t in rows.tables.iter().filter_map(|&oid| self.tables.of(oid)) {
            for x in &t.indexes {
                if let Some(mode) = x.extra.options.mode { self.timing.mark(x.oid,mode); any = true; }
            }
        }
        any
    }

    /// Put what a statement leaves to do at the end of the queue. For `owner`
    /// see [`Batch`].
    pub(super) fn enqueue(&mut self, queue: &mut Queue, rest: Rest, owner: Option<u32>) {
        let mut closing = Vec::with_capacity(rest.closing.len());
        for c in rest.closing {
            let n = queue.set(c.named,c.op);
            let fires = c.triggers.iter().any(|(t,_)| !t.row && !t.before);
            queue.count = queue.count.saturating_add(1);
            if let Some(set) = queue.sets.get_mut(n) {
                set.begun = true;
                if fires { set.last = queue.count; }
            }
            if fires { closing.push((c,n,queue.count)); }
        }
        let mut closing = closing.into_iter().peekable();
        // Those of a table that nothing was written to may come before all rows.
        let mut batch = Batch { owner,left:Vec::new(),unique:false,sets:BTreeMap::new(),closing:Vec::new() };
        for (done,rows) in rest.rows.into_iter().enumerate() {
            while let Some(c) = closing.next_if(|c| c.0.after <= done) { batch.closing.push(c); }
            if !batch.left.is_empty() || batch.unique || !batch.closing.is_empty() { queue.batches.push_back(batch); }
            let unique = self.mark_unique(&rows);
            let mut sets = BTreeMap::new();
            for (op,mut part) in rows.captured.parts() {
                let n = queue.set(rows.named,op);
                if let Some(set) = queue.sets.get_mut(n) { set.captured.append(&mut part); }
                sets.insert(op,n);
            }
            batch = Batch { owner,left:rows.left,unique,sets,closing:Vec::new() };
        }
        batch.closing.extend(closing);
        queue.batches.push_back(batch);
    }

    fn settle_queue(&mut self, mut queue: Queue) -> Result<(),SqlError> {
        while let Some(Batch { owner,left,mut unique,sets,closing }) = queue.batches.pop_front() {
            for left in left {
                self.check_cancel()?;
                let call = match left {
                    Left::Keys(edit) => {
                        let known = queue.keys(self,edit.table)?;
                        self.check_edit(&mut queue,&known,&edit)?;
                        continue;
                    }
                    Left::Early(call) => call,
                    Left::Late(call) => {
                        if std::mem::take(&mut unique) { self.recheck(false)?; }
                        call
                    }
                };
                let (function,vars,wants,deferral) = *call;
                let vars = match deferral {
                    Some(of) => match self.timing.defer(of,function,vars) { Some(vars) => vars, None => continue },
                    None => vars,
                };
                let relations = queue.relations(wants.as_ref().and_then(|w| sets.get(w.op())).copied(),wants);
                self.as_queued(owner,|db| db.invoke_trigger(function,vars,relations).map(|_| ()))?;
            }
            if unique { self.recheck(false)?; }
            for (c,n,count) in closing {
                if queue.sets.get(n).map_or(true,|s| s.last != count) { continue; }
                if c.triggers.iter().any(|(t,_)| !t.row && !t.before && !t.referencing.is_empty()) { queue.close(n); }
                let none = transition::Captured::default();
                let captured = queue.sets.get(n).map_or(&none,|s| &s.captured);
                self.as_queued(owner,|db| db.statement_triggers(c.op,&c.triggers,false,captured))?;
            }
        }
        // Checks that this has made due, such as those of a deferred key.
        self.recheck(false)
    }

    /// Fire a trigger with the rights of a table's owner, if one is named.
    fn as_queued(&mut self, owner: Option<u32>, run: impl FnOnce(&mut Engine) -> Result<(),SqlError>) -> Result<(),SqlError> {
        match owner { Some(table) => self.as_owner(table,run), None => run(self) }
    }

    /// Fire the statement triggers, whose transition tables are in `captured`.
    pub(super) fn statement_triggers(&mut self, op: &str, triggers: &[(Trigger,Option<Bound>)], before: bool,
        captured: &transition::Captured) -> Result<(),SqlError> {
        for (t,condition) in triggers {
            if t.row || t.before != before { continue; }
            if let Some(vars) = self.trigger_vars(t,condition,op,None,None)? {
                let relations = transition::Wants::of(t,op).map(|w| w.relations(captured)).unwrap_or_default();
                self.invoke_trigger(t.function_oid,vars,relations)?;
            }
        }
        Ok(())
    }
}
