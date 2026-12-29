//! `ORDER BY … LIMIT` over a join, or over a table with an index that knows
//! only the first of the keys.
//!
//! An index gives the rows of one table in the order that is asked for. A few
//! of them, joined to the other tables, often hold the whole answer. So they
//! go through the joins a part at a time, each larger than all before it,
//! until enough joined rows are known to come before whatever follows. How
//! many it takes depends on what the other conditions leave, which nobody
//! knows beforehand. What it may cost is therefore a small part of what the
//! ordinary way costs, and after that it is that way's turn.
use super::*;
use btree::Tid;

/// How many rows the first part has at least, and how many times as many are
/// read after each part that wasn't enough.
const FIRST: usize = 32;
const MORE: usize = 4;

/// The part of the ordinary way's work that may be lost.
const STAKE: f64 = 0.25;

/// The table that is read in order, and how.
pub(crate) struct Lead<'a> {
    table: &'a Table,
    only: bool,
    path: access::Path<'a>,
    /// The first keys, which the index follows, over the table's own columns.
    sort: Vec<SortKey>,
    /// Whether these are all of them.
    whole: bool,
    /// The order of the tables of [`order::Apart`], this one first. None if
    /// it is the first one as they are written.
    pub(super) order: Option<Vec<usize>>,
    first: usize,
    /// How many rows of it may be read.
    most: usize,
}

/// Rows of the first table that is read, instead of all of them.
pub(super) type Part<'a> = Option<&'a [Tid]>;

/// The table to begin with, if an index has the order `sort` or begins with
/// it, and if the first `need` rows are probably found much sooner like that.
pub(crate) fn lead<'a>(engine: &Execution<'a>, inputs: &[Input], outer: &[Value], filter: Option<&Bound>, sort: &[SortKey], need: usize) -> Result<Option<Lead<'a>>,SqlError> {
    let db = engine.engine;
    let Some((low,_)) = sort.first().and_then(|k| span(&k.bound)) else { return Ok(None); };
    // The rows that a serializable transaction reads this way count one by one.
    if db.tx()?.ssi_session().is_some() { return Ok(None); }
    let alone = inputs.len() == 1 && inputs.iter().all(|i| i.steps.is_empty());
    let apart = if alone { None } else { order::apart(db,inputs) };
    let written;
    let tables = match &apart {
        Some(a) => a.inputs.as_slice(),
        None => {
            let Some(input) = inputs.first() else { return Ok(None); };
            if input.lateral || !input.steps.iter().all(|s| matches!(s.kind,JoinKind::Inner | JoinKind::Left)) { return Ok(None); }
            let width = input.steps.first().map_or(input.width,|s| s.left_width);
            let Some(first) = order::single(&input.first,width) else { return Ok(None); };
            written = [first];
            written.as_slice()
        }
    };
    let mut start = 0usize;
    let mut found = None;
    for (n,input) in tables.iter().enumerate() {
        let end = start.saturating_add(input.width);
        if low < end { found = Some((n,start,end,&input.first)); break; }
        start = end;
    }
    let Some((driver,start,end,Source::Table(id,_,_,only))) = found else { return Ok(None); };
    let table = db.input_table(*id)?;
    let rows = samples::size(db,table)?.unwrap_or(0);
    if rows < parallel::LARGE || table.part.key.is_some() || !only && table.part.heirs { return Ok(None); }
    let total = inputs.iter().fold(0usize,|n,i| n.saturating_add(i.width));
    let places: Vec<usize> = (0..end).map(|n| n.saturating_sub(start)).collect();
    let within = |b: &Bound| span(b).map_or(false,|(a,b)| a >= start && b < end);
    let tests = implied::tests(engine,inputs,filter,total,0,outer)?;
    let all = tests.all();
    let Some(usable) = usable(engine,inputs,outer.is_empty(),&tests,&all,alone,0,total)? else { return Ok(None); };
    // A table read alone tests its conditions in their order, but an index may
    // be asked by any: `title LIKE $1` comes before `team = $2`.
    let numbers: Vec<usize> = if alone { all.iter().enumerate().filter(|(_,t)| repeatable(t) && span(t).map_or(false,|(_,last)| last < total)).map(|(n,_)| n).collect() }
        else { usable };
    let mut terms: Vec<&Bound> = numbers.iter().filter_map(|n| all.get(*n).copied()).collect();
    if let Some(a) = &apart { terms.extend(a.terms.iter().copied()); }
    let mut own = Vec::new();
    for t in &terms {
        if !within(t) { continue; }
        let mut t = (*t).clone();
        if relocate(&mut t,&places) { own.push(t); }
    }
    let own = own.into_iter().reduce(|a,b| Bound::new(Kind::And(Box::new(a),Box::new(b)),Type::Bool,0));
    let mut keys = Vec::new();
    let mut path = None;
    for k in sort {
        if !repeatable(&k.bound) || !within(&k.bound) { break; }
        let mut key = k.clone();
        if !relocate(&mut key.bound,&places) { break; }
        keys.push(key);
        let next = access::Path::over(engine,table,own.as_ref(),&keys,*only)?;
        if !next.follows() { keys.pop(); break; }
        path = Some(next);
    }
    let Some(mut path) = path else { return Ok(None); };
    // EXPLAIN counts the conditions of the whole query.
    if alone { path.used = path.used.iter().filter_map(|n| numbers.get(*n).copied()).collect(); }
    let count = inputs.iter().fold(0usize,|n,i| n.saturating_add(i.steps.len()).saturating_add(1));
    let Some((cost,order)) = order::instead(engine,tables,&terms,driver)? else { return Ok(None); };
    let first = need.saturating_add(1).max(FIRST);
    let most = (cost * STAKE / (order::FOUND * count as f64)) as usize;
    if most < first { return Ok(None); }
    let whole = keys.len() == sort.len();
    Ok(Some(Lead { table,only: *only,path,sort: keys,whole,order: apart.is_some().then_some(order),first,most }))
}

impl<'a> Lead<'a> {
    /// How many of the sort's keys the index doesn't know: none if false.
    pub fn sorts(&self) -> bool { !self.whole }

    /// How many keys the index follows.
    pub fn keys(&self) -> usize { self.sort.len() }

    /// How the table is read, for a query over it alone.
    pub fn into_path(self) -> access::Path<'a> { self.path }

    /// Gives `each` one part after the other, with the sort keys of the last
    /// row that it has: nothing that follows comes before that. Until `each`
    /// says that it has enough. False if this takes too long.
    pub fn parts(&self, engine: &Execution, each: &mut dyn FnMut(&[Tid],Option<(&[Value],bool)>) -> Result<bool,SqlError>) -> Result<bool,SqlError> {
        let mut seen = std::collections::HashSet::new();
        let mut most = self.first;
        loop {
            engine.engine.check_cancel()?;
            let mut tids = self.path.leading(engine.engine,most)?;
            let end = tids.len() <= most;
            tids.truncate(most);
            // The index may have got entries of others since the last time.
            let part: Vec<Tid> = tids.iter().copied().filter(|t| seen.insert(*t)).collect();
            let edge = if end { None } else {
                match self.edge(engine,&tids)? { Some(edge) => Some(edge), None => return Ok(false) }
            };
            if each(&part,edge.as_ref().map(|e| (e.as_slice(),self.whole)))? || end {
                self.path.count(engine.engine,self.table,seen.len());
                return Ok(true);
            }
            if most >= self.most { return Ok(false); }
            most = most.saturating_mul(MORE).min(self.most);
        }
    }

    /// The sort keys of the last of `tids` that there is a row at.
    fn edge(&self, engine: &Execution, tids: &[Tid]) -> Result<Option<Row>,SqlError> {
        let tx = engine.engine.tx()?;
        let mut getter = tx.getter(self.table.oid)?;
        let mut row = Vec::new();
        for tid in tids.iter().rev() {
            if !getter.read(*tid,&[],&mut row)? { continue; }
            self.table.complete(&mut row);
            let mut keys = Vec::with_capacity(self.sort.len());
            for k in &self.sort { keys.push(eval(engine,&k.bound,&row,&[])?); }
            return Ok(Some(keys));
        }
        Ok(None)
    }
}

impl<'a> Reading<'a> {
    /// Reads only the rows at these places.
    pub(super) fn part(&mut self, tids: &[Tid]) {
        self.path.replace(tids.to_vec());
        self.expected = Some(tids.len());
    }

    /// Reads as `lead` does, for a plan that is only shown.
    pub(super) fn follow(&mut self, engine: &Execution<'a>, lead: &Lead) -> Result<(),SqlError> {
        let all = self.terms.iter().cloned().reduce(|a,b| Bound::new(Kind::And(Box::new(a),Box::new(b)),Type::Bool,0));
        self.path = access::Path::over(engine,self.table,all.as_ref(),&lead.sort,lead.only)?;
        self.expected = Some(lead.first);
        Ok(())
    }
}
