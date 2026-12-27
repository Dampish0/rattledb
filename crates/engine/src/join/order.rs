//! In which order to join large tables. The written order of `FROM a, b` and
//! of `a JOIN b ON …` says nothing about it, and it often decides how much
//! work a query is: the rows that a filter leaves out shouldn't go through
//! the other joins first, and only the first table is read by several
//! threads that go on with the joins.
//!
//! The rows come in another order then. So this is only for queries that
//! group or sort them.
use super::*;

/// How many tables it can bring into order. Each order is looked at.
const MOST: usize = 6;

/// An order has to take less than this part of the written one's work. What
/// a join costs is only a guess, and so is how many rows a filter leaves.
const GAIN: f64 = 0.75;

/// The tables of inner joins, each an input of its own.
pub(super) struct Apart<'a> {
    pub inputs: Vec<Input>,
    /// What the ON conditions ask for. None of it can fail.
    pub terms: Vec<&'a Bound>,
}

fn single(s: &Source, width: usize) -> Option<Input> {
    match s {
        Source::Table(id,..) if *id >= FIRST_USER => Some(Input { first: s.clone(),steps: Vec::new(),width,lateral: false }),
        _ => None,
    }
}

/// Takes `inputs` apart if they are stored tables, joined by nothing but
/// conditions that can be tested in any order.
pub(super) fn apart<'a>(db: &Engine, inputs: &'a [Input]) -> Option<Apart<'a>> {
    let (mut tables,mut terms) = (Vec::new(),Vec::new());
    for (n,input) in inputs.iter().enumerate() {
        // The columns of a later input's conditions count from its own first.
        if input.lateral || n > 0 && !input.steps.is_empty() { return None; }
        let mut end = input.steps.first().map_or(input.width,|s| s.left_width);
        tables.push(single(&input.first,end)?);
        for s in &input.steps {
            if s.kind != JoinKind::Inner || s.left_width != end || !s.pairs.is_empty() || !s.marks.is_empty() || !s.hints.is_empty() { return None; }
            end = end.saturating_add(s.right_width);
            for t in access::terms(s.on.as_ref()) {
                if !quiet(t) || !db.portable(t) || !span(t).map_or(false,|(_,last)| last < end) { return None; }
                terms.push(t);
            }
            tables.push(single(&s.right,s.right_width)?);
        }
        if end != input.width { return None; }
    }
    (tables.len() > 1 && tables.len() <= MOST).then_some(Apart { inputs: tables,terms })
}

/// What is known of a table that is to be joined.
struct Side {
    /// Its first column among those of all.
    start: usize,
    width: usize,
    rows: f64,
    /// How many of them its own conditions probably leave.
    kept: f64,
    /// How many threads read it.
    threads: f64,
    /// The columns that are a unique index's only key, and those that lead
    /// any index.
    unique: Vec<usize>,
    led: Vec<usize>,
}

/// An equality between a column or expression of two tables.
struct Link {
    a: usize,
    b: usize,
    /// How many different values there probably are.
    values: f64,
    /// Whether an index finds the rows of `a`, or of `b`.
    finds: (bool,bool),
}

/// The column that `b` is, perhaps as a wider number.
fn column(b: &Bound) -> Option<usize> {
    match &b.kind {
        Kind::Cast { operand, .. } => column(operand),
        kind => kind.column_slot(),
    }
}

/// The only table that `b` reads.
fn side_of(sides: &[Side], b: &Bound) -> Option<usize> {
    let (low,high) = span(b)?;
    sides.iter().position(|s| low >= s.start && high < s.start.saturating_add(s.width))
}

impl Side {
    fn has(&self, columns: &[usize], b: &Bound) -> bool {
        column(b).and_then(|i| i.checked_sub(self.start)).map_or(false,|i| columns.contains(&i))
    }

    /// Which part of its rows a condition on them probably leaves.
    fn share(&self, term: &Bound) -> f64 {
        match &term.kind {
            Kind::Cmp(bind::CmpOp::Eq,a,b) if self.has(&self.unique,a) || self.has(&self.unique,b) => 0.0,
            Kind::Cmp(bind::CmpOp::Eq,..) => 0.05,
            Kind::InList { negated: false, .. } => 0.1,
            Kind::Cmp(bind::CmpOp::NotEq,..) | Kind::IsNull { .. } => 0.9,
            Kind::Cmp(..) => 0.3,
            _ => 0.5,
        }
    }
}

fn sides(engine: &Execution, inputs: &[Input]) -> Result<Option<Vec<Side>>,SqlError> {
    let db = engine.engine;
    let mut sides = Vec::new();
    let mut start = 0usize;
    for input in inputs {
        let Source::Table(id,..) = &input.first else { return Ok(None); };
        let table = db.input_table(*id)?;
        // The rows of a table with heirs are elsewhere.
        if table.part.heirs { return Ok(None); }
        let Some(rows) = db.tx()?.about(table.oid) else { return Ok(None); };
        let (mut unique,mut led) = (Vec::new(),Vec::new());
        for x in &table.indexes {
            if x.extra.invalid || x.extra.predicate.is_some() || x.extra.access.is_some() { continue; }
            if let Some(&first) = x.keys.first() {
                led.push(first);
                if x.spec.unique && x.keys.len() == 1 { unique.push(first); }
            }
        }
        let rows_read = rows.max(1) as f64;
        sides.push(Side { start,width: input.width,rows: rows_read,kept: rows_read,unique,led,
            threads: parallel::helpers(engine,table,None).saturating_add(1) as f64 });
        start = start.saturating_add(input.width);
    }
    Ok(Some(sides))
}

/// How far an order has come. The unit of all costs is a row that is read,
/// about a tenth of a microsecond.
#[derive(Clone,Copy)]
struct Way {
    /// The rows that the joins so far give.
    rows: f64,
    cost: f64,
    /// The same if they are collected after each join, as [`joined`] does
    /// where [`chained`] doesn't fit.
    collected: f64,
    /// How many threads go on with the rows.
    threads: f64,
    /// How many rows [`Reading::at_least`] expects of the first table.
    first: f64,
}

/// What it costs to put a row into a hash table, to find one by an index and
/// to keep one that a join has made.
const HASHED: f64 = 0.5;
const FOUND: f64 = 15.0;
const KEPT: f64 = 3.0;

/// From how many rows on a hash table is so large that each look at it waits
/// for the memory.
const FAR: f64 = 50_000.0;

impl Way {
    fn from(s: &Side) -> Way {
        let first = if s.kept < s.rows { s.rows / (PROBE * 8) as f64 } else { s.rows };
        Way { rows: s.kept,cost: s.rows / s.threads,collected: s.rows + s.kept * KEPT,threads: s.threads,first }
    }

    /// Joins table `n` to those in `taken`.
    fn with(&self, sides: &[Side], links: &[Link], taken: &[usize], n: usize) -> Option<Way> {
        let s = sides.get(n)?;
        let (mut values,mut finds) = (1f64,false);
        for l in links {
            let found = if l.a == n && taken.contains(&l.b) { l.finds.0 } else if l.b == n && taken.contains(&l.a) { l.finds.1 } else { continue; };
            values = values.max(l.values);
            finds = finds || found;
        }
        let linked = values > 1.0;
        let rows = if linked { self.rows * s.kept / values } else { self.rows * s.kept }.max(1.0);
        let look = if s.kept > FAR { 2.0 } else { 1.0 };
        let pairs = if linked { self.rows * look } else { self.rows * s.kept } + rows;
        let read = s.rows / s.threads;
        let build = read * 0.3 + s.kept * HASHED;
        let by_index = self.rows * FOUND + rows;
        let few = |left: f64| left < MANY as f64 || s.rows > left * PROBE as f64;
        let apart = if finds && few(self.rows) { by_index } else { s.rows + s.kept * (KEPT + HASHED) + pairs };
        let collected = self.collected + apart + rows * KEPT;
        let mut way = Way { rows,cost: self.cost + build + pairs / self.threads,collected,threads: self.threads,first: self.first };
        if taken.len() > 1 {
            if finds && few(self.first) { way.cost = collected; way.threads = 1.0; }
            return Some(way);
        }
        if linked && self.rows * PROBE as f64 <= s.rows && s.rows >= parallel::LARGE as f64 {
            // One thread reads the few rows and keeps them, as [`Flow::turned`]
            // does. Then the many look for them, unless an index is better.
            let held = self.cost * self.threads + self.rows * (KEPT + HASHED);
            if finds && (self.rows < MANY as f64 || s.rows > self.rows * (PROBE * PROBE) as f64) {
                way.cost = held + by_index;
                way.threads = 1.0;
            } else {
                let look = if self.rows > FAR { 2.0 } else { 1.0 };
                way.cost = held + read + (s.kept * look + rows) / s.threads;
                way.threads = s.threads;
            }
            return Some(way);
        }
        if finds && self.cost + by_index < way.cost { way.cost = self.cost + by_index; way.threads = 1.0; }
        Some(way)
    }
}

/// The cheapest way to go on from `taken`, if it costs less than `best`.
fn search(sides: &[Side], links: &[Link], taken: &mut Vec<usize>, way: Way, best: &mut (f64,Vec<usize>)) {
    if way.cost >= best.0 || taken.len() > MOST { return; }
    if taken.len() == sides.len() { *best = (way.cost,taken.clone()); return; }
    for n in 0..sides.len() {
        if taken.contains(&n) { continue; }
        let Some(next) = way.with(sides,links,taken,n) else { continue; };
        taken.push(n);
        search(sides,links,taken,next,best);
        taken.pop();
    }
}

/// The order that takes much less work than the written one, if there is one
/// and the tables are large. `terms` are the conditions on the rows of all.
pub(super) fn better(engine: &Execution, inputs: &[Input], terms: &[&Bound]) -> Result<Option<Vec<usize>>,SqlError> {
    let Some(mut sides) = sides(engine,inputs)? else { return Ok(None); };
    if !sides.iter().any(|s| s.rows >= parallel::LARGE as f64) { return Ok(None); }
    let mut links = Vec::new();
    for t in terms {
        if let Some(n) = side_of(&sides,t) {
            if let Some(s) = sides.get_mut(n) { s.kept = (s.kept * s.share(t)).max(1.0); }
            continue;
        }
        let Kind::Cmp(bind::CmpOp::Eq,x,y) = &t.kind else { continue; };
        let (Some(a),Some(b)) = (side_of(&sides,x),side_of(&sides,y)) else { continue; };
        let (Some(left),Some(right)) = (sides.get(a),sides.get(b)) else { continue; };
        if !hashing::alike(x.ty,y.ty) || a == b { continue; }
        // A unique column has as many values as its table has rows, and what
        // refers to it has no others.
        let values = match (left.has(&left.unique,x),right.has(&right.unique,y)) {
            (true,false) => left.rows,
            (false,true) => right.rows,
            _ => left.rows.min(right.rows),
        };
        links.push(Link { a,b,values,finds: (left.has(&left.led,x),right.has(&right.led,y)) });
    }
    let mut written: Option<Way> = None;
    let mut taken = Vec::new();
    for (n,s) in sides.iter().enumerate() {
        written = match written {
            None => Some(Way::from(s)),
            Some(way) => way.with(&sides,&links,&taken,n),
        };
        if written.is_none() { return Ok(None); }
        taken.push(n);
    }
    let Some(written) = written else { return Ok(None); };
    let mut best = (written.cost * GAIN,Vec::new());
    for (n,s) in sides.iter().enumerate() { search(&sides,&links,&mut vec![n],Way::from(s),&mut best); }
    Ok(Some(best.1).filter(|order| !order.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(rows: f64, kept: f64, threads: f64) -> Side { Side { start: 0,width: 1,rows,kept,threads,unique: Vec::new(),led: Vec::new() } }

    /// The cheapest order, whatever the written one costs.
    fn cheapest(sides: &[Side], links: &[Link]) -> Vec<usize> {
        let mut best = (f64::MAX,Vec::new());
        for (n,s) in sides.iter().enumerate() { search(sides,links,&mut vec![n],Way::from(s),&mut best); }
        best.1
    }

    #[test]
    fn a_filtered_table_comes_before_a_large_one() {
        let sides = [side(400_000.0,400_000.0,4.0),side(400_000.0,400_000.0,4.0),side(1_000.0,50.0,1.0)];
        let links = [Link { a: 0,b: 1,values: 400_000.0,finds: (true,false) },Link { a: 1,b: 2,values: 1_000.0,finds: (false,true) }];
        assert!(cheapest(&sides,&links) == [1,2,0]);
    }

    #[test]
    fn tables_without_a_link_are_paired_last() {
        let sides = [side(50_000.0,50_000.0,2.0),side(50_000.0,50_000.0,2.0),side(50_000.0,50_000.0,2.0)];
        let links = [Link { a: 0,b: 2,values: 50_000.0,finds: (false,false) },Link { a: 2,b: 1,values: 50_000.0,finds: (false,false) }];
        let order = cheapest(&sides,&links);
        assert!(order.len() == 3 && order.get(1) == Some(&2) || order.first() == Some(&2));
    }

    #[test]
    fn two_whole_tables_stay_as_written() {
        let sides = [side(430_000.0,430_000.0,3.0),side(95_000.0,95_000.0,3.0)];
        let links = [Link { a: 0,b: 1,values: 430_000.0,finds: (true,false) }];
        let cost = |a: usize, b: usize| {
            let from = sides.get(a).map(Way::from);
            from.and_then(|way| way.with(&sides,&links,&[a],b)).map_or(0.0,|way| way.cost)
        };
        let (written,other) = (cost(0,1),cost(1,0));
        assert!(written > 0.0 && other > written * GAIN);
    }
}
