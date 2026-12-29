//! In which order to join large tables. The written order of `FROM a, b` and
//! of `a JOIN b ON …` says nothing about it, and it often decides how much
//! work a query is: the rows that a filter leaves out shouldn't go through
//! the other joins first, and only the first table is read by several
//! threads that go on with the joins.
//!
//! The rows come in another order then. So this is for queries that group or
//! sort them, and for others only if the written order is far worse.
use super::*;

/// How many tables it can bring into order. Each order is looked at.
const MOST: usize = 6;

/// The tables of inner joins, each an input of its own.
pub(super) struct Apart<'a> {
    pub inputs: Vec<Input>,
    /// What the ON conditions ask for. None of it can fail.
    pub terms: Vec<&'a Bound>,
}

pub(super) fn single(s: &Source, width: usize) -> Option<Input> {
    match s {
        Source::Table(id,..) if *id < FIRST_USER => None,
        Source::Table(..) | Source::Cte(_) => Some(Input { first: s.clone(),steps: Vec::new(),width,lateral: false }),
        _ => None,
    }
}

/// Takes `inputs` apart if they are stored tables or `WITH` queries, joined by nothing but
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
    /// How many are left by those that say what a column is equal to.
    among: f64,
    /// What it costs to read those that are kept.
    read: f64,
    /// How many threads read it.
    threads: f64,
    /// The keys of the unique indexes, and of all indexes.
    unique: Vec<Vec<usize>>,
    led: Vec<Vec<usize>>,
    /// For some of `led`, how many rows have the same first column, the same
    /// two, and so on.
    repeats: Vec<Vec<f64>>,
    /// The columns that are equal to one value in all rows that count.
    fixed: Vec<usize>,
}

/// An equality between a column or expression of two tables.
struct Link {
    a: usize,
    b: usize,
    /// Which columns of `a` and of `b` they are, if they are any.
    columns: (Option<usize>,Option<usize>),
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
    /// Which of its columns `b` is.
    fn own(&self, b: &Bound) -> Option<usize> { column(b).and_then(|i| i.checked_sub(self.start)).filter(|i| *i < self.width) }

    /// Whether `b` is the whole key of a unique index.
    fn sole(&self, b: &Bound) -> bool { self.own(b).map_or(false,|i| self.unique.iter().any(|k| k.as_slice() == [i])) }

    /// The column that `term` compares with a value for equality.
    fn told(&self, term: &Bound) -> Option<usize> {
        let Kind::Cmp(bind::CmpOp::Eq,a,b) = &term.kind else { return None; };
        match (span(a),span(b)) {
            (Some(_),None) => self.own(a),
            (None,Some(_)) => self.own(b),
            _ => None,
        }
    }

    /// Whether at most one of its rows has the same values in `columns`.
    fn one(&self, columns: &[usize]) -> bool {
        self.unique.iter().any(|key| key.iter().any(|i| columns.contains(i)) && key.iter().all(|i| columns.contains(i) || self.fixed.contains(i)))
    }

    /// How many rows an index probably reads to find those with the same
    /// values in `columns` as another row, which are `found`. None if no
    /// index does.
    fn seek(&self, columns: &[usize], found: f64) -> Option<f64> {
        let mut least: Option<f64> = None;
        for (n,key) in self.led.iter().enumerate() {
            let used = key.iter().take_while(|i| columns.contains(i) || self.fixed.contains(i)).count();
            let led = key.get(..used).unwrap_or_default();
            if !led.iter().any(|i| columns.contains(i)) { continue; }
            // One that knows only a part of the columns, or not all that have
            // a fixed value, finds other rows too.
            let read = if columns.iter().chain(&self.fixed).all(|i| led.contains(i)) || self.one(led) { found }
                else { found.max(self.alike(n,used).unwrap_or(self.rows.sqrt())) };
            if least.map_or(true,|n| read < n) { least = Some(read); }
        }
        least
    }

    /// How many rows have the same first `used` columns of an index.
    fn alike(&self, n: usize, used: usize) -> Option<f64> { self.repeats.get(n)?.get(used.checked_sub(1)?).copied() }

    /// How many different values `columns` have. `both` says which of the
    /// columns that are equal to one value here are so in the other table
    /// too: then the others count for those rows alone. None if nothing tells.
    fn values(&self, columns: &[usize], both: &[usize]) -> Option<f64> {
        let among = |key: &[usize]| {
            let mut fixed = key.iter().filter(|i| self.fixed.contains(i)).peekable();
            if fixed.peek().is_some() && fixed.all(|i| !columns.contains(i) || both.contains(i)) { self.among } else { self.rows }
        };
        if columns.is_empty() { return None; }
        let whole = |key: &&Vec<usize>| key.iter().any(|i| columns.contains(i)) && key.iter().all(|i| columns.contains(i) || self.fixed.contains(i));
        if let Some(key) = self.unique.iter().find(whole) { return Some(among(key)); }
        let mut most: Option<f64> = None;
        for (n,key) in self.led.iter().enumerate() {
            let used = key.iter().take_while(|i| columns.contains(i) || self.fixed.contains(i)).count();
            let led = key.get(..used).unwrap_or_default();
            if !columns.iter().all(|i| led.contains(i)) { continue; }
            let Some(alike) = self.alike(n,used) else { continue; };
            let values = (among(led) / alike.max(1.0)).max(1.0);
            if most.map_or(true,|m| values > m) { most = Some(values); }
        }
        most
    }

    /// Which part of its rows a condition on them probably leaves.
    fn share(&self, term: &Bound) -> f64 {
        match &term.kind {
            Kind::Cmp(bind::CmpOp::Eq,a,b) if self.sole(a) || self.sole(b) => 0.0,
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
    let large = |input: &Input| match &input.first {
        Source::Table(id,..) => Ok::<bool,SqlError>(samples::size(db,db.input_table(*id)?)?.map_or(false,|n| n >= parallel::LARGE)),
        _ => Ok(false),
    };
    for input in inputs {
        if let Source::Cte(id) = &input.first {
            // It isn't worth it to run one for that alone.
            let mut any = false;
            for other in inputs { any = any || large(other)?; }
            let Some(rows) = (if any { engine.cte_rows(*id)? } else { None }) else { return Ok(None); };
            let rows = rows.max(1) as f64;
            sides.push(Side { start,width: input.width,rows,kept: rows,among: rows,read: rows,unique: Vec::new(),led: Vec::new(),repeats: Vec::new(),fixed: Vec::new(),threads: 1.0 });
            start = start.saturating_add(input.width);
            continue;
        }
        let Source::Table(id,..) = &input.first else { return Ok(None); };
        let table = db.input_table(*id)?;
        // The rows of a table with heirs are elsewhere.
        if table.part.heirs { return Ok(None); }
        let Some(rows) = samples::size(db,table)? else { return Ok(None); };
        let mut unique: Vec<Vec<usize>> = Vec::new();
        for x in &table.indexes {
            if x.extra.invalid || x.extra.predicate.is_some() || x.extra.access.is_some() { continue; }
            if x.keys.is_empty() { continue; }
            if x.spec.unique { unique.push(x.keys.clone()); }
        }
        let rows_read = rows.max(1) as f64;
        let threads = parallel::helpers(engine,table,None).saturating_add(1) as f64;
        sides.push(Side { start,width: input.width,rows: rows_read,kept: rows_read,among: rows_read,read: rows_read,unique,led: Vec::new(),repeats: Vec::new(),fixed: Vec::new(),threads });
        start = start.saturating_add(input.width);
    }
    Ok(Some(sides))
}

/// Which indexes can find rows by the columns `linked`, whose values other
/// tables have, and by those that are `fixed`; and what they know of them.
fn indexed(engine: &Execution, input: &Input, side: &mut Side, own: &[&Bound], linked: &[usize]) -> Result<(),SqlError> {
    let Source::Table(id,..) = &input.first else { return Ok(()); };
    let table = engine.engine.input_table(*id)?;
    let places: Vec<usize> = (0..side.start.saturating_add(side.width)).map(|i| i.saturating_sub(side.start)).collect();
    let partial = table.indexes.iter().any(|x| x.extra.predicate.is_some());
    let terms: Vec<Bound> = if !partial { Vec::new() } else { own.iter().filter_map(|t| { let mut t = (*t).clone(); relocate(&mut t,&places).then_some(t) }).collect() };
    let terms: Vec<&Bound> = terms.iter().collect();
    for x in &table.indexes {
        if x.extra.invalid || x.extra.access.is_some() || x.keys.is_empty() || !x.covers(engine.engine,&terms,linked) { continue; }
        let used = x.keys.iter().take_while(|i| linked.contains(i) || side.fixed.contains(i)).count();
        if used == 0 { continue; }
        // A whole unique key says it by itself.
        let short = !(x.spec.unique && used == x.keys.len()) || used > 1;
        side.repeats.push(if short { samples::repeats(engine.engine,table,x,used)?.unwrap_or_default() } else { Vec::new() });
        side.led.push(x.keys.clone());
    }
    Ok(())
}

/// Reckons with the conditions on the rows of one side alone. An index says
/// how many there are if they are few.
fn narrowed(engine: &Execution, input: &Input, side: &mut Side, own: &[&Bound]) -> Result<(),SqlError> {
    if own.is_empty() { return Ok(()); }
    side.fixed = own.iter().filter_map(|t| side.told(t)).collect();
    let (mut kept,mut rest) = (side.rows,1f64);
    for t in own {
        kept *= side.share(t);
        if side.told(t).is_none() { rest *= side.share(t); }
    }
    if let (Source::Table(id,_,_,only),true) = (&input.first,side.rows >= SOME) {
        let table = engine.engine.input_table(*id)?;
        let places: Vec<usize> = (0..side.start.saturating_add(side.width)).map(|i| i.saturating_sub(side.start)).collect();
        let terms: Vec<Bound> = own.iter().filter_map(|t| { let mut t = (*t).clone(); relocate(&mut t,&places).then_some(t) }).collect();
        let all = terms.iter().cloned().reduce(|a,b| Bound::new(Kind::And(Box::new(a),Box::new(b)),Type::Bool,0));
        let path = access::Path::over(engine,table,all.as_ref(),&[],*only)?;
        // Counting them takes far less than reading the table would.
        let most = (side.rows as usize / COUNTED).max(MANY);
        if let Some(n) = path.counted(engine,most) {
            // What the index doesn't answer leaves a part of what it finds.
            let n = n as f64;
            let equal = kept / rest;
            kept = own.iter().enumerate().filter(|(i,_)| !path.used.contains(i)).fold(n,|n,(_,t)| n * side.share(t).max(0.05));
            side.read = side.rows.min(n * FOUND);
            side.threads = 1.0;
            if path.probe.is_some() {
                // A search says nothing about the rows that another index finds for a key.
                side.kept = kept.max(1.0);
                side.among = equal.min(side.rows).max(side.kept);
                return Ok(());
            }
        } else {
            let told: Vec<bool> = own.iter().map(|t| side.told(t).is_some()).collect();
            if let Some((all,among)) = samples::share(engine,table,&terms,&told)? {
                // A part that no row of the sample is in is smaller than one of them.
                let seen = |part: f64,guess: f64| if part > 0.0 { side.rows * part } else { guess.min(side.rows * samples::LEAST) };
                let guess = kept / rest;
                kept = seen(all,kept).max(1.0);
                side.among = seen(among,guess).max(kept);
                side.kept = kept;
                return Ok(());
            }
        }
    }
    side.kept = kept.max(1.0);
    side.among = (side.kept / rest).min(side.rows).max(side.kept);
    Ok(())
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
pub(crate) const FOUND: f64 = 15.0;
const KEPT: f64 = 3.0;

/// What it costs to fetch each further row that an index finds for one key.
const NEXT: f64 = 5.0;

/// One in how many rows of a table the entries of an index are counted for at
/// most, to know how many rows a condition leaves.
const COUNTED: usize = 32;

/// From how many rows on it matters how many of them a condition leaves. The
/// large table that this is about may have hundreds of rows for each.
const SOME: f64 = 256.0;

/// From how many rows on a hash table is so large that each look at it waits
/// for the memory.
const FAR: f64 = 50_000.0;

impl Way {
    fn from(s: &Side) -> Way {
        let first = if s.kept < s.rows { (s.rows / (PROBE * 8) as f64).min(if s.read < s.rows { s.read / FOUND } else { s.rows }) } else { s.rows };
        Way { rows: s.kept,cost: s.read / s.threads,collected: s.read + s.kept * KEPT,threads: s.threads,first }
    }

    /// Joins table `n` to those in `taken`.
    fn with(&self, sides: &[Side], links: &[Link], taken: &[usize], n: usize) -> Option<Way> {
        let s = sides.get(n)?;
        let mut columns = Vec::new();
        let mut values = 1f64;
        let mut linked = false;
        for &m in taken {
            let Some(other) = sides.get(m) else { continue; };
            let (mut own,mut theirs) = (Vec::new(),Vec::new());
            let mut met = 0usize;
            for l in links {
                let (x,y) = if l.a == n && l.b == m { l.columns } else if l.b == n && l.a == m { (l.columns.1,l.columns.0) } else { continue; };
                met = met.saturating_add(1);
                own.extend(x);
                theirs.extend(y);
            }
            if met == 0 { continue; }
            linked = true;
            // A key has as many values as its table has rows, and what refers
            // to it has no others. A part of one has far fewer.
            let part = |s: &Side,columns: &[usize]| s.unique.iter().any(|k| k.len() > 1 && columns.iter().all(|i| k.contains(i)));
            let least = s.among.min(other.among);
            let both = |s: &Side,columns: &[usize],other: &Side,theirs: &[usize]| -> Vec<usize> {
                columns.iter().zip(theirs).filter(|(x,y)| s.fixed.contains(x) && other.fixed.contains(y)).map(|(x,_)| *x).collect()
            };
            let paired = own.len() == theirs.len();
            let of = |s: &Side,columns: &[usize],other: &Side,theirs: &[usize]| if paired { s.values(columns,&both(s,columns,other,theirs)) } else { s.values(columns,&[]) };
            values = values.max(match (of(s,&own,other,&theirs),of(other,&theirs,s,&own)) {
                (Some(x),Some(y)) => x.max(y),
                (Some(x),None) | (None,Some(x)) => x,
                _ if !own.is_empty() && part(s,&own) || !theirs.is_empty() && part(other,&theirs) => least.sqrt(),
                _ => least,
            });
            columns.extend(own);
        }
        let rows = if linked { self.rows * s.kept / values } else { self.rows * s.kept }.max(1.0);
        let look = if s.kept > FAR { 2.0 } else { 1.0 };
        let pairs = if linked { self.rows * look } else { self.rows * s.kept } + rows;
        let read = s.read / s.threads;
        let build = read * 0.3 + s.kept * HASHED;
        // How many rows the index finds for one of the other side.
        let seek = s.seek(&columns,s.among / values).filter(|_| linked);
        let finds = seek.is_some();
        let by_index = self.rows * (FOUND + 1.0 + (seek.unwrap_or(1.0) - 1.0).max(0.0) * NEXT) + rows;
        let few = |left: f64| left < MANY as f64 || s.rows > left * PROBE as f64;
        let apart = if finds && few(self.rows) { by_index } else { s.read + s.kept * (KEPT + HASHED) + pairs };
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

/// What is known of `inputs` and of the equalities between them, if that is
/// possible. `terms` are the conditions on the rows of all.
fn known(engine: &Execution, inputs: &[Input], terms: &[&Bound]) -> Result<Option<(Vec<Side>,Vec<Link>)>,SqlError> {
    let Some(mut sides) = sides(engine,inputs)? else { return Ok(None); };
    let mut links = Vec::new();
    let mut alone: Vec<Vec<&Bound>> = vec![Vec::new(); sides.len()];
    for t in terms {
        if let Some(n) = side_of(&sides,t) {
            if let Some(own) = alone.get_mut(n) { own.push(*t); }
            continue;
        }
        let Kind::Cmp(bind::CmpOp::Eq,x,y) = &t.kind else { continue; };
        let (Some(a),Some(b)) = (side_of(&sides,x),side_of(&sides,y)) else { continue; };
        let (Some(left),Some(right)) = (sides.get(a),sides.get(b)) else { continue; };
        if !hashing::alike(x.ty,y.ty) || a == b { continue; }
        links.push(Link { a,b,columns: (left.own(x),right.own(y)) });
    }
    for (n,((side,own),input)) in sides.iter_mut().zip(&alone).zip(inputs).enumerate() {
        narrowed(engine,input,side,own)?;
        let linked: Vec<usize> = links.iter().flat_map(|l| [(l.a == n).then_some(l.columns.0).flatten(),(l.b == n).then_some(l.columns.1).flatten()]).flatten().collect();
        indexed(engine,input,side,own,&linked)?;
    }
    Ok(Some((sides,links)))
}

/// What the cheapest way to join `inputs` costs, and the best order for a few
/// rows of `driver` that go through the other joins.
pub(super) fn instead(engine: &Execution, inputs: &[Input], terms: &[&Bound], driver: usize) -> Result<Option<(f64,Vec<usize>)>,SqlError> {
    let Some((sides,links)) = known(engine,inputs,terms)? else { return Ok(None); };
    let mut best = (f64::MAX,Vec::new());
    for (n,s) in sides.iter().enumerate() { search(&sides,&links,&mut vec![n],Way::from(s),&mut best); }
    // Rows that are only sorted are kept for that.
    let cost = if let [s] = sides.as_slice() { s.read / s.threads + s.kept * KEPT } else { best.0 };
    let few = Way { rows: 32.0,cost: 0.0,collected: 0.0,threads: 1.0,first: 32.0 };
    let mut order = (f64::MAX,Vec::new());
    search(&sides,&links,&mut vec![driver],few,&mut order);
    Ok((cost < f64::MAX && !order.1.is_empty()).then_some((cost,order.1)))
}

/// What it costs to read `inputs` once in the best way, for the rows that
/// pass `filter`. Its columns from `width` on have the values `outer`. None if
/// that can't be said.
pub(crate) fn work(engine: &Execution, inputs: &[Input], filter: Option<&Bound>, width: usize, outer: &[Value]) -> Result<Option<f64>,SqlError> {
    let divided = if matches!(inputs,[one] if one.steps.is_empty()) { None } else {
        match apart(engine.engine,inputs) { Some(a) => Some(a),None => return Ok(None) }
    };
    let tests = implied::tests(engine,inputs,filter,width,0,outer)?;
    let mut terms = tests.all();
    let tables = match &divided { Some(a) => { terms.extend(a.terms.iter().copied()); a.inputs.as_slice() } None => inputs };
    Ok(instead(engine,tables,&terms,0)?.map(|(cost,_)| cost))
}

/// The order that takes less than the part `gain` of the written one's work,
/// if there is one and the tables are large. `terms` are the conditions on the rows of all.
pub(super) fn better(engine: &Execution, inputs: &[Input], terms: &[&Bound], gain: f64) -> Result<Option<Vec<usize>>,SqlError> {
    let Some(large) = sides(engine,inputs)? else { return Ok(None); };
    if !large.iter().any(|s| s.rows >= parallel::LARGE as f64) { return Ok(None); }
    let Some((sides,links)) = known(engine,inputs,terms)? else { return Ok(None); };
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
    let mut best = (written.cost * gain,Vec::new());
    for (n,s) in sides.iter().enumerate() { search(&sides,&links,&mut vec![n],Way::from(s),&mut best); }
    Ok(Some(best.1).filter(|order| !order.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(rows: f64, kept: f64, threads: f64) -> Side { Side { start: 0,width: 2,rows,kept,among: rows,read: rows,threads,unique: Vec::new(),led: Vec::new(),repeats: Vec::new(),fixed: Vec::new() } }

    /// The same with indexes, the first of them unique.
    fn with_keys(side: Side, keys: &[&[usize]]) -> Side {
        let led: Vec<Vec<usize>> = keys.iter().map(|k| k.to_vec()).collect();
        Side { unique: led.iter().take(1).cloned().collect(),led,..side }
    }

    fn link(a: usize, x: usize, b: usize, y: usize) -> Link { Link { a,b,columns: (Some(x),Some(y)) } }

    /// The cheapest order, whatever the written one costs.
    fn cheapest(sides: &[Side], links: &[Link]) -> Vec<usize> {
        let mut best = (f64::MAX,Vec::new());
        for (n,s) in sides.iter().enumerate() { search(sides,links,&mut vec![n],Way::from(s),&mut best); }
        best.1
    }

    #[test]
    fn a_filtered_table_comes_before_a_large_one() {
        let sides = [with_keys(side(400_000.0,400_000.0,4.0),&[&[0]]),side(400_000.0,400_000.0,4.0),with_keys(side(1_000.0,50.0,1.0),&[&[0]])];
        let links = [link(0,0,1,0),link(1,1,2,0)];
        assert!(cheapest(&sides,&links) == [1,2,0]);
    }

    #[test]
    fn tables_without_a_link_are_paired_last() {
        let sides = [side(50_000.0,50_000.0,2.0),side(50_000.0,50_000.0,2.0),side(50_000.0,50_000.0,2.0)];
        let links = [link(0,0,2,0),link(2,1,1,0)];
        let order = cheapest(&sides,&links);
        assert!(order.len() == 3 && order.get(1) == Some(&2) || order.first() == Some(&2));
    }

    #[test]
    fn two_whole_tables_stay_as_written() {
        let sides = [with_keys(side(430_000.0,430_000.0,3.0),&[&[0]]),side(95_000.0,95_000.0,3.0)];
        let links = [link(0,0,1,0)];
        let cost = |a: usize, b: usize| {
            let from = sides.get(a).map(Way::from);
            from.and_then(|way| way.with(&sides,&links,&[a],b)).map_or(0.0,|way| way.cost)
        };
        let (written,other) = (cost(0,1),cost(1,0));
        assert!(written > 0.0 && other > written * FREE);
    }

    /// The items of one order with their products: the index of the items
    /// tells that they are few, and all columns of a key lead to a product.
    #[test]
    fn few_rows_of_an_index_come_first() {
        let products = with_keys(side(100_000.0,100_000.0,2.0),&[&[0,1]]);
        let items = with_keys(Side { read: 7.0 * FOUND,among: 7.0,..side(3_000_000.0,7.0,1.0) },&[&[0,2],&[0,1]]);
        let sides = [products,items];
        let links = [link(0,0,1,0),link(0,1,1,1)];
        assert!(cheapest(&sides,&links) == [1,0]);
        let way = sides.get(1).map(Way::from).and_then(|way| way.with(&sides,&links,&[1],0));
        assert!(way.map_or(false,|way| way.rows <= 7.0 && way.cost < 500.0));
    }

    /// The appointments of one patient with their doctors and clinics. The
    /// index by clinic finds those of all patients.
    #[test]
    fn an_index_without_the_fixed_column_finds_all_rows() {
        let visits = with_keys(Side { read: 450.0 * FOUND,among: 450.0,fixed: vec![1],..side(480_000.0,450.0,1.0) },&[&[0],&[1],&[2],&[3]]);
        let visits = Side { repeats: vec![vec![1.0],vec![40.0],vec![530.0],vec![4_000.0]],..visits };
        assert!(visits.seek(&[3],4.0) == Some(4_000.0));
        assert!(visits.seek(&[0],1.0) == Some(1.0));
        let sides = [visits,with_keys(side(900.0,900.0,1.0),&[&[0]]),with_keys(side(120.0,120.0,1.0),&[&[0]])];
        let links = [link(0,2,1,0),link(0,3,2,0)];
        assert!(cheapest(&sides,&links).first() == Some(&0));
    }

    #[test]
    fn a_part_of_a_key_finds_more_than_one_row() {
        let customers = with_keys(side(300_000.0,300_000.0,1.0),&[&[0,1]]);
        assert!(customers.one(&[0,1]) && !customers.one(&[0]) && !customers.one(&[1]));
        assert!(customers.seek(&[1],1.0).is_none());
        assert!(customers.seek(&[0,1],1.0) == Some(1.0));
        let fixed = Side { fixed: vec![0],..customers };
        assert!(fixed.one(&[1]) && fixed.seek(&[1],1.0) == Some(1.0));
    }
}
