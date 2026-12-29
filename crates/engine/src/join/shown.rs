//! The joins of a FROM list as EXPLAIN shows them. Nothing is decided here:
//! what says how a table is read, how the next one is joined and in which
//! order are the functions that a run asks. Where a run goes by the number of
//! rows that it meets, this goes by the number that a run reckons with before
//! it has read any.
use super::*;

/// What a column is called: its table, if it has one, and its own name.
pub(crate) type Name = (String,String);

/// A part of a plan, in lines as if it were all of it.
type Drawn = Vec<String>;

/// The names of the columns that `scope` has.
pub(crate) fn names(scope: &Scope) -> Vec<Name> { scope.columns.iter().map(|c| (c.table.clone(),c.name.clone())).collect() }

/// How the query around it asks for the rows. See [`stream`].
pub(crate) struct How<'a> {
    /// Whether it takes them one at a time.
    pub stream: bool,
    /// Whether several threads could take them.
    pub share: bool,
    pub free: Option<f64>,
    /// Whether it locks them.
    pub locked: bool,
    /// Whether it reads one of the tables in the order of an index.
    pub lead: Option<&'a sooner::Lead<'a>>,
}

/// How a join finds the rows of its right side.
enum Way { Index, Hash, Turned }

/// The lines of the FROM list `inputs` with the condition `filter`. The
/// columns of its rows, and after them those of the queries around it, have
/// `names`.
pub(crate) fn drawn(e: &Execution, inputs: &[Input], filter: Option<&Bound>, names: &[Name], how: How<'_>) -> Result<Vec<String>,SqlError> {
    let total = inputs.iter().fold(0usize,|n,i| n.saturating_add(i.width));
    let tests = implied::tests(e,inputs,filter,total,0,&[])?;
    let alone = inputs.len() == 1 && inputs.iter().all(|i| i.steps.is_empty());
    let all = tests.all();
    let Some(mut found) = usable(e,inputs,names.len() <= total && how.lead.is_none(),&tests,&all,alone,0,total)? else { return Ok(above("Result",vec!["One-Time Filter: false".to_string()],Vec::new())); };
    if how.locked { found = locked_first(inputs,&all,found); }
    let own = names.get(..total).unwrap_or(names);
    let shown = Shown { e,outer: names.get(total..).unwrap_or_default(),how };
    let mut rest: Vec<String> = tests.written.iter().enumerate().filter(|(n,_)| !found.contains(n)).map(|(_,t)| shown.text(names,t)).collect();
    let terms: Vec<&Bound> = found.iter().filter_map(|n| all.get(*n).copied()).collect();
    let written: Vec<&Input> = inputs.iter().collect();
    let apart = if shown.how.stream && shown.how.lead.map_or(shown.how.free.is_some(),|l| l.order.is_some()) { divided(e.engine,inputs,alone,0) } else { None };
    let Arrangement { inputs,terms,order,checks } = arrangement(e,inputs,terms,&apart,shown.how.free.unwrap_or(FREE),shown.how.lead,0)?;
    rest.extend(checks.iter().map(|t| shown.text(names,t)));
    let Some(order) = order else { return shown.list(&written,&terms,own,rest); };
    let Moved { places,taken,terms: elsewhere } = moved_to(inputs,&order,&terms,0,total);
    let mut moved = own.to_vec();
    for (name,&place) in own.iter().zip(&places) {
        if let Some(m) = moved.get_mut(place) { m.clone_from(name); }
    }
    let elsewhere: Vec<&Bound> = elsewhere.iter().collect();
    shown.list(&taken,&elsewhere,&moved,rest)
}

/// Of the terms `found`, those that a list whose rows are to be locked is
/// read with. Joins within an input leave its conditions for the whole row,
/// but for those that its first table is read with.
fn locked_first(inputs: &[Input], all: &[&Bound], mut found: Vec<usize>) -> Vec<usize> {
    let mut start = 0usize;
    for input in inputs {
        let end = start.saturating_add(input.width);
        let first = input.steps.first().map_or(end,|s| start.saturating_add(s.left_width));
        let outer = input.steps.iter().any(|s| matches!(s.kind,JoinKind::Right | JoinKind::Full));
        if !input.steps.is_empty() {
            found.retain(|n| all.get(*n).and_then(|t| span(t)).is_some_and(|(a,b)| a < start || b >= end || !outer && b < first));
        }
        start = end;
    }
    found
}

/// Puts `lines` where `depth` says. See [`explain::node`].
pub(crate) fn place(lines: &mut Vec<String>, depth: usize, drawn: Vec<String>) {
    let pad = " ".repeat(depth.saturating_sub(4));
    for (n,line) in drawn.into_iter().enumerate() {
        let lead = if depth == 0 { "" } else if n == 0 { "->  " } else { "    " };
        lines.push(format!("{}{}{}",pad,lead,line));
    }
}

/// A node with `details` above the nodes `below` it.
pub(super) fn above(label: &str, details: Vec<String>, below: Vec<Drawn>) -> Drawn {
    let mut lines = vec![label.to_string()];
    for d in details { lines.push(format!("  {}",d)); }
    for b in below { place(&mut lines,6,b); }
    lines
}

/// The line for conditions that all have to hold, if there are any.
pub(crate) fn all_of(label: &str, terms: Vec<String>) -> Option<String> {
    match terms.as_slice() {
        [] => None,
        [one] => Some(format!("{}: {}",label,one)),
        _ => Some(format!("{}: ({})",label,terms.join(" AND "))),
    }
}

/// The table that columns are known by, or else `other`.
pub(crate) fn alias<'n>(names: &'n [Name], other: &'n str) -> &'n str {
    names.iter().map(|n| n.0.as_str()).find(|t| !t.is_empty()).unwrap_or(other)
}

/// `name alias`, or only the one if they are the same.
fn called(name: &str, alias: &str) -> String {
    if name == alias || alias.is_empty() { name.to_string() } else { format!("{} {}",name,alias) }
}

/// `text` with every column by the name that `names` has for it.
pub(crate) fn text(db: &Engine, names: &[Name], b: &Bound) -> String {
    let name = |i: usize| match names.get(i) {
        Some((table,column)) if table.is_empty() => column.trim_start_matches('\0').to_string(),
        Some((table,column)) => format!("{}.{}",table,column),
        None => "?column?".to_string(),
    };
    explain::written(db,&name,b,sql::MAX_HEIGHT)
}

/// Those of `terms` that read nothing but the `width` columns from `from`,
/// reading them as the first ones, and the others.
pub(super) fn apart<'t>(terms: &[&'t Bound], from: usize, width: usize) -> (Vec<Bound>,Vec<&'t Bound>) {
    let mut places = vec![0; from];
    places.extend(0..width);
    let (mut own,mut others) = (Vec::new(),Vec::new());
    for t in terms {
        let mut moved = (*t).clone();
        let inside = span(t).map_or(false,|(a,_)| a >= from);
        if inside && relocate(&mut moved,&places) { own.push(moved); } else { others.push(*t); }
    }
    (own,others)
}

fn kind(k: JoinKind) -> &'static str {
    match k { JoinKind::Inner => "", JoinKind::Left => " Left", JoinKind::Right => " Right", JoinKind::Full => " Full" }
}

struct Shown<'e,'a> {
    e: &'e Execution<'a>,
    /// The columns of the queries around.
    outer: &'e [Name],
    how: How<'a>,
}

/// What a join does with conditions.
#[derive(Default)]
struct Conditions {
    /// They say which rows are a match.
    join: Vec<String>,
    /// They are tested on what comes out of it.
    filter: Vec<String>,
}

impl Conditions {
    fn lines(self, first: Option<String>) -> Vec<String> {
        first.into_iter().chain(all_of("Join Filter",self.join)).chain(all_of("Filter",self.filter)).collect()
    }
}

impl<'e,'a> Shown<'e,'a> {
    fn text(&self, names: &[Name], b: &Bound) -> String { text(self.e.engine,names,b) }

    /// Conditions of a scan, which name its columns without the table.
    fn bare(&self, names: &[Name], terms: &[Bound]) -> Vec<String> {
        let own: Vec<Name> = names.iter().map(|n| (String::new(),n.1.clone())).collect();
        terms.iter().map(|t| self.text(&own,t)).collect()
    }

    /// `names`, and after them those of the queries around.
    fn within(&self, names: &[Name]) -> Vec<Name> { names.iter().chain(self.outer).cloned().collect() }

    /// The same for what is computed for each row that has `names`.
    fn beneath<'n>(&self, around: &'n [Name]) -> Shown<'n,'a> where 'e: 'n {
        Shown { e: self.e,outer: around,how: How { stream: false,share: false,free: None,locked: self.how.locked,lead: None } }
    }

    fn table(&self, table: &Table, path: &access::Path, terms: &[Bound], names: &[Name], only: bool) -> Drawn {
        let filter = terms.iter().cloned().reduce(|a,b| Bound::new(Kind::And(Box::new(a),Box::new(b)),Type::Bool,0));
        let mut lines = Vec::new();
        explain::scan(self.e.engine,&mut lines,0,table,alias(names,&table.name),path,filter.as_ref(),only);
        lines
    }

    /// A stored table that is read as `reading` says, and then goes through `gate`.
    fn stored(&self, reading: &Reading, gate: &[Bound], names: &[Name], only: bool) -> Drawn {
        let terms: Vec<Bound> = reading.terms.iter().chain(gate).cloned().collect();
        self.table(reading.table,&reading.path,&terms,names,only)
    }

    /// How [`Source::narrowed`] gets the rows for `terms`, which then go
    /// through `gate`, and how many to reckon with.
    fn source(&self, source: &Source, terms: Vec<Bound>, gate: &[Bound], names: &[Name], rest: Vec<String>, lead: Option<&sooner::Lead>) -> Result<(Drawn,usize),SqlError> {
        let db = self.e.engine;
        let label = match source {
            Source::Table(id,who,system,only) if source.is_stored() => {
                let (mut table,_) = reading(self.e,(*id,*who,*system,*only),terms,&[])?;
                match lead { Some(lead) => table.follow(self.e,lead)?,None => table.path.settle(self.e,table.table)? }
                let mut lines = self.stored(&table,gate,names,*only);
                lines.extend(all_of("  Filter",rest));
                return Ok((lines,table.at_least(self.e)?));
            }
            Source::Table(id,..) | Source::Before(id,..) | Source::Prior(id,..) => {
                let table = db.input_table(*id)?;
                format!("Seq Scan on {}",called(&table.name,alias(names,&table.name)))
            }
            Source::Sample(sample,alias) => {
                let mut lines = Vec::new();
                db.explain_sample(&mut lines,0,sample,alias)?;
                let all = self.bare(names,&terms).into_iter().chain(self.bare(names,gate)).chain(rest).collect();
                lines.extend(all_of("  Filter",all));
                return Ok((lines,0));
            }
            Source::Function(f) => self.function(f,alias(names,"")),
            Source::Sequence(id) => {
                let name = db.reg_name(2205,*id);
                format!("Seq Scan on {}",called(&name,alias(names,&name)))
            }
            Source::Cte(_) | Source::Changed(_) => format!("CTE Scan on {}",alias(names,"")).trim_end_matches(" on ").to_string(),
            Source::Transition(name) => format!("Named Tuplestore Scan on {}",called(name,alias(names,name))),
            Source::Nested(input) => {
                let placed: Vec<Placed> = terms.iter().chain(gate).filter_map(|t| span(t).map(|(a,b)| (t,a,b))).collect();
                return self.input(input,placed,0,names,rest,false);
            }
            Source::Derived(plan) | Source::Lateral(plan) => {
                let all: Vec<Bound> = terms.iter().chain(gate).cloned().collect();
                let sifted = plan.sifted(db,&all);
                let plan = sifted.as_ref().unwrap_or(plan);
                // What it tests by itself needs no second line.
                let left: Vec<Bound> = terms.iter().chain(gate).filter(|t| !plan.tests_itself(t)).cloned().collect();
                let filter = all_of("Filter",self.bare(names,&left).into_iter().chain(rest).collect());
                let mut lines = Vec::new();
                plan.explain(db,&mut lines,true)?;
                let listed = lines.len() == 1 && lines.first().map_or(false,|l| l.starts_with("Values Scan"));
                return Ok((match filter {
                    None => lines,
                    Some(f) if listed => { lines.push(format!("  {}",f)); lines }
                    Some(f) => above(&format!("Subquery Scan on {}",alias(names,"")),vec![f],vec![lines]),
                },0));
            }
        };
        let all = self.bare(names,&terms).into_iter().chain(self.bare(names,gate)).chain(rest).collect();
        Ok((above(&label,all_of("Filter",all).into_iter().collect(),Vec::new()),0))
    }

    fn function(&self, f: &srf::Zip, alias: &str) -> String {
        let [(one,_)] = f.parts.as_slice() else { return format!("Function Scan on {}",alias); };
        if one.table.is_some() { return format!("Table Function Scan on \"json_table\" {}",alias); }
        let name = match one.user.as_ref().map(|b| &b.kind) {
            Some(Kind::User(id,_)) => self.e.engine.reg_name(24,*id),
            _ => one.name.trim_start_matches("#x:").to_string(),
        };
        format!("Function Scan on {}",called(&name,alias))
    }

    /// How the right side of `step` is found for the rows of a stored left
    /// side, as [`Flow::run`] has it. `lookups` is the same join by an index.
    fn way(&self, step: &Step, lookups: Option<&Step>, left: &Reading, other: Option<&Reading>, share: bool, also: Also) -> Result<Way,SqlError> {
        let db = self.e.engine;
        let rows = left.at_least(self.e)?;
        if let Some(other) = other.filter(|_| share) {
            if let Some(size) = step.turns(db,left,other)?.filter(|size| rows <= size / PROBE) {
                let probe = match lookups { Some(l) => l.probe(db,also)?,None => None };
                return Ok(if probe.is_some() && few(rows,size) { Way::Index } else { Way::Turned });
            }
        }
        self.plain_way(lookups,rows,also)
    }

    /// The same for `rows` rows that are all there.
    fn plain_way(&self, lookups: Option<&Step>, rows: usize, also: Also) -> Result<Way,SqlError> {
        let Some(l) = lookups else { return Ok(Way::Hash); };
        let db = self.e.engine;
        let found = if self.how.locked { l.probe(db,Also::default())? } else { l.by_index(db,rows,also)? };
        Ok(if found.is_some() { Way::Index } else { Way::Hash })
    }

    /// The conditions of `step` but for `known`, those that something else
    /// tests, and what is tested after it: `after` and `rest`.
    fn conditions(&self, step: &Step, known: &dyn Fn(&Bound,&Bound) -> bool, own: &[Name], after: Vec<String>, rest: Vec<String>) -> Conditions {
        let gated = if matches!(step.kind,JoinKind::Left | JoinKind::Inner) { step.one_sided().1 } else { Vec::new() };
        let mut found = Conditions::default();
        for (a,b,_) in &step.pairs {
            if !known(a,b) { found.join.push(format!("({} = {})",self.text(own,a),self.text(own,b))); }
        }
        for t in access::terms(step.on.as_ref()).into_iter().chain(&step.hints) {
            if let Kind::Cmp(bind::CmpOp::Eq,a,b) = &t.kind { if known(a,b) { continue; } }
            // `ON true` asks for nothing.
            if matches!(t.kind,Kind::Const(Value::Bool(true))) { continue; }
            if !gated.iter().any(|g| *g == t) { found.join.push(self.text(own,t)); }
        }
        let last = if step.kind == JoinKind::Inner { &mut found.join } else { &mut found.filter };
        last.extend(after.into_iter().chain(rest));
        found
    }

    /// `left` joined to all rows of `right`, by a hash of what has to be
    /// equal if there is something. `own` names the columns that `step` reads.
    fn at_hand(&self, step: &Step, left: Drawn, right: Drawn, turned: bool, own: &[Name], after: Vec<String>, rest: Vec<String>) -> Drawn {
        let keys = lookup::hashed(self.e,step.on.as_ref(),&step.pairs,&step.hints,step.left_width,step.right_width);
        let known = |a: &Bound,b: &Bound| keys.iter().any(|(x,y)| *x == a && *y == b || *x == b && *y == a);
        let conditions = self.conditions(step,&known,own,after,rest);
        let side = kind(step.kind);
        if keys.is_empty() {
            let label = if side.is_empty() { "Nested Loop".to_string() } else { format!("Nested Loop{} Join",side) };
            return above(&label,conditions.lines(None),vec![left,above("Materialize",Vec::new(),vec![right])]);
        }
        let equal = keys.iter().map(|(a,b)| {
            let (a,b) = if turned { (b,a) } else { (a,b) };
            format!("({} = {})",self.text(own,a),self.text(own,b))
        }).collect();
        let (asks,waits) = if turned { (right,left) } else { (left,right) };
        above(&format!("Hash{} Join",side),conditions.lines(all_of("Hash Cond",equal)),vec![asks,above("Hash",Vec::new(),vec![waits])])
    }

    /// `left` joined to the rows that an index finds for each of its rows.
    /// `more` are further conditions on the right side alone.
    fn looked_for(&self, step: &Step, also: Also, left: Drawn, own: &[Name], more: &[Bound], after: Vec<String>, rest: Vec<String>) -> Result<Drawn,SqlError> {
        let Some(p) = step.probe(self.e.engine,if self.how.locked { Also::default() } else { also })? else { return Ok(left); };
        let known = |a: &Bound,b: &Bound| match (access::column(a),access::column(b)) {
            (Some(x),Some(y)) => p.parts.iter().all(|(_,_,asked)|
                asked.iter().any(|k| x.max(y) == step.left_width.saturating_add(k.column) && match k.slot() {
                    Some(slot) => slot == x.min(y),
                    // The left rows were chosen by the same value.
                    None => step.kind == JoinKind::Inner && implied::passed(a) && implied::passed(b),
                })),
            _ => false,
        };
        let conditions = self.conditions(step,&known,own,after,rest);
        let theirs = own.get(step.left_width..step.left_width.saturating_add(step.right_width)).unwrap_or_default();
        // The index looks for what a column has to be equal to for every row.
        let sought = |t: &Bound| {
            let Kind::Cmp(bind::CmpOp::Eq,a,b) = &t.kind else { return false; };
            p.parts.iter().all(|(_,_,asked)| asked.iter().any(|k| match &k.operand {
                access::Operand::Known(_,x) => access::column(a) == Some(k.column) && **b == *x || access::column(b) == Some(k.column) && **a == *x,
                access::Operand::Slot(_) => false,
            }))
        };
        let tested: Vec<Bound> = apart(&step.one_sided().1,step.left_width,step.right_width).0.into_iter().chain(more.iter().cloned())
            .filter(|t| !sought(t)).collect();
        let filter = self.bare(theirs,&tested);
        let many = p.parts.len() > 1;
        let mut scans: Vec<Drawn> = Vec::new();
        for (n,(table,index,asked)) in p.parts.iter().enumerate() {
            let label = format!("Index Scan using {} on {}",index.spec.name,explain::part(p.table,alias(theirs,&p.table.name),table,n,many));
            let equal = asked.iter().map(|k| format!("({} = {})",p.table.columns.get(k.column).map_or("",|c| c.name.as_str()),
                self.text(own,&k.written()))).collect();
            let details = all_of("Index Cond",equal).into_iter().chain(all_of("Filter",filter.clone())).collect();
            scans.push(above(&label,details,Vec::new()));
        }
        let right = if many { vec![above("Append",Vec::new(),scans)] } else { scans };
        let side = kind(step.kind);
        let label = if side.is_empty() { "Nested Loop".to_string() } else { format!("Nested Loop{} Join",side) };
        Ok(above(&label,conditions.lines(None),std::iter::once(left).chain(right).collect()))
    }

    /// What [`Input::each`] does. `names` are those of the whole row, in
    /// which the columns of `input` follow `skip` others.
    fn input(&self, input: &Input, terms: Vec<Placed>, skip: usize, names: &[Name], rest: Vec<String>, stream: bool) -> Result<(Drawn,usize),SqlError> {
        let db = self.e.engine;
        let mine = names.get(skip..skip.saturating_add(input.width)).unwrap_or_default();
        let Some(head) = input.steps.first() else {
            let terms: Vec<&Bound> = terms.iter().map(|t| t.0).collect();
            return self.source(&input.first,apart(&terms,skip,input.width).0,&[],mine,rest,self.how.lead.filter(|_| skip == 0));
        };
        let share = stream && self.how.share;
        let (first,tests) = input.spread(terms,skip);
        let names_of = |from: usize,width: usize| mine.get(from..from.saturating_add(width)).unwrap_or_default();
        let theirs = names_of(0,head.left_width);
        let flows = !self.how.locked && input.first.is_stored() && head.streams(db)?;
        // As the first join meets it, if its rows go through that one by one.
        let mut table = None;
        let (mut left,rows,flowing) = if flows {
            let lead = self.how.lead.filter(|_| skip == 0);
            let (mut read,_) = input.first.reading(self.e,&first,head.left_width,skip,&[],share && lead.is_none())?;
            if let Some(lead) = lead { read.follow(self.e,lead)?; }
            let only = matches!(input.first,Source::Table(_,_,_,true));
            let rows = read.at_least(self.e)?;
            let drawn = self.stored(&read,&[],theirs,only);
            table = Some(read);
            (drawn,rows,input.following(db,rows,&tests,skip)?.len().saturating_add(1))
        } else {
            let (drawn,rows) = self.source(&input.first,apart(&first,skip,head.left_width).0,&[],theirs,Vec::new(),self.how.lead.filter(|_| skip == 0))?;
            (drawn,rows,0)
        };
        let mut rest = Some(rest);
        for (n,step) in input.steps.iter().enumerate() {
            let own = self.within(names_of(0,step.left_width.saturating_add(step.right_width)));
            let right = names_of(step.left_width,step.right_width);
            let mut after: Vec<&Bound> = tests.get(n).cloned().unwrap_or_default();
            let rest = if n.saturating_add(1) == input.steps.len() { rest.take().unwrap_or_default() } else { Vec::new() };
            if step.right.lateral() {
                let around = self.within(names_of(0,step.left_width));
                let (found,_) = self.beneath(&around).source(&step.right,Vec::new(),&[],right,Vec::new(),None)?;
                left = self.for_each(step,left,found,&own,self.texts(names,&after),rest);
                continue;
            }
            let from = skip.saturating_add(step.left_width);
            let early = step.beforehand(&after,from);
            let gate = if matches!(step.kind,JoinKind::Left | JoinKind::Inner) { apart(&step.one_sided().1,step.left_width,step.right_width).0 } else { Vec::new() };
            let early = apart(&early,from,step.right_width).0;
            let other = if n < flowing && step.right.is_stored() {
                Some(step.right.reading(self.e,&step.beforehand(&after,from),step.right_width,from,&[],share)?.0)
            } else { None };
            let terms: &[&Bound] = tests.get(n).map_or(&[],|t| t.as_slice());
            let also = Also { terms,skip };
            let way = match &table {
                Some(t) if n == 0 => self.way(step,step.right.is_stored().then_some(step),t,other.as_ref(),share,also)?,
                _ if n < flowing => Way::Hash,
                _ => self.plain_way(step.right.is_stored().then_some(step),rows,also)?,
            };
            if matches!(way,Way::Index) || other.is_some() { after = apart(&after,from,step.right_width).1.into_iter().chain(if step.kind == JoinKind::Inner { Vec::new() } else { inside(&after,from,step.right_width) }).collect(); }
            let after = self.texts(names,&after);
            if matches!(way,Way::Index) { left = self.looked_for(step,also,left,&own,&early,after,rest)?; continue; }
            let only = matches!(step.right,Source::Table(_,_,_,true));
            let found = match &other {
                Some(t) => self.stored(t,&gate,right,only),
                None if matches!(step.right,Source::Derived(_)) => {
                    // What the sub-query tests by itself isn't said again.
                    let mut asked = early.clone();
                    if let Source::Derived(plan) = &step.right { asked.retain(|t| plan.takes(t)); }
                    self.source(&step.right,asked,&gate,right,Vec::new(),None)?.0
                }
                None => self.source(&step.right,Vec::new(),&gate,right,Vec::new(),None)?.0,
            };
            left = self.at_hand(step,left,found,matches!(way,Way::Turned),&own,after,rest);
        }
        Ok((left,rows))
    }

    fn texts(&self, names: &[Name], terms: &[&Bound]) -> Vec<String> {
        let names = self.within(names);
        terms.iter().map(|t| self.text(&names,t)).collect()
    }

    /// `right` is computed anew for each row of `left`.
    fn for_each(&self, step: &Step, left: Drawn, right: Drawn, own: &[Name], after: Vec<String>, rest: Vec<String>) -> Drawn {
        let mut conditions = self.conditions(step,&|_,_| false,own,Vec::new(),Vec::new());
        if matches!(step.kind,JoinKind::Left | JoinKind::Inner) { conditions.join.extend(step.one_sided().1.iter().map(|t| self.text(own,t))); }
        let last = if step.kind == JoinKind::Inner { &mut conditions.join } else { &mut conditions.filter };
        last.extend(after.into_iter().chain(rest));
        let side = kind(step.kind);
        let label = if side.is_empty() { "Nested Loop".to_string() } else { format!("Nested Loop{} Join",side) };
        above(&label,conditions.lines(None),vec![left,right])
    }

    /// What [`joined`] does with `inputs`, whose columns have `names`.
    /// `rest` is what is tested at the end.
    fn list(&self, inputs: &[&Input], terms: &[&Bound], names: &[Name], rest: Vec<String>) -> Result<Drawn,SqlError> {
        let db = self.e.engine;
        let Some((source,others)) = inputs.split_first() else { return Ok(vec!["Result".to_string()]); };
        let mut waiting = Terms::new(terms);
        let first = waiting.ready(0,source.width).terms;
        if others.is_empty() { return Ok(self.input(source,first,0,names,rest,self.how.stream)?.0); }
        let mut rest = Some(rest);
        if self.how.stream && !self.how.locked && chains(db,inputs,0)? {
            let own: Vec<&Bound> = first.iter().map(|t| t.0).collect();
            let (mut table,_) = source.first.reading(self.e,&own,source.width,0,&[],self.how.share && self.how.lead.is_none())?;
            if let Some(lead) = self.how.lead { table.follow(self.e,lead)?; }
            if let Some(joints) = chain(self.e,inputs,&mut waiting,table.at_least(self.e)?)? {
                let only = matches!(source.first,Source::Table(_,_,_,true));
                let mut left = self.stored(&table,&[],names.get(..source.width).unwrap_or_default(),only);
                let count = joints.len();
                for (n,(input,joint)) in joints.iter().enumerate() {
                    let rest = if n.saturating_add(1) == count { rest.take().unwrap_or_default() } else { Vec::new() };
                    let way = if n > 0 { Way::Hash } else {
                        let own: Vec<&Bound> = joint.own().iter().map(|t| t.0).collect();
                        let other = if joint.lookups.is_some() && input.first.is_stored() {
                            Some(input.first.reading(self.e,&own,input.width,joint.step.left_width,&[],self.how.share)?.0)
                        } else { None };
                        self.way(&joint.step,joint.lookups.as_ref(),&table,other.as_ref(),self.how.share,Also::default())?
                    };
                    left = self.next(input,joint,left,way,names,rest)?;
                }
                return Ok(left);
            }
            // Those that `chain` has taken.
            waiting = Terms::new(terms);
            waiting.ready(0,source.width);
        }
        let (mut left,rows) = self.input(source,first,0,names,Vec::new(),false)?;
        let mut width = source.width;
        for (n,input) in others.iter().enumerate() {
            let rest = if n.saturating_add(1) == others.len() { rest.take().unwrap_or_default() } else { Vec::new() };
            let start = width;
            width = width.saturating_add(input.width);
            let joint = Joint::of(input,waiting.ready(start,width),start);
            if input.first.lateral() {
                let around = self.within(names.get(..start).unwrap_or_default());
                let right = self.beneath(&around).input(input,Vec::new(),start,names,Vec::new(),false)?.0;
                let all: Vec<&Bound> = joint.terms.iter().map(|t| t.0).chain(&joint.step.hints).collect();
                let tests = self.texts(names,&all).into_iter().chain(rest).collect();
                left = above("Nested Loop",all_of("Join Filter",tests).into_iter().collect(),vec![left,right]);
                continue;
            }
            // As the joins are run, which for rows to be locked is `beside`.
            let found = match &joint.lookups { Some(l) => l.by_index(db,rows,Also::default())?,None => None };
            let way = if found.is_some() { Way::Index } else { Way::Hash };
            left = self.next(input,&joint,left,way,names,rest)?;
        }
        Ok(left)
    }

    /// `left` joined to `input`.
    fn next(&self, input: &Input, joint: &Joint, left: Drawn, way: Way, names: &[Name], rest: Vec<String>) -> Result<Drawn,SqlError> {
        let own = self.within(names);
        if let (Way::Index,Some(lookups)) = (&way,&joint.lookups) {
            let from = lookups.left_width;
            let (more,after) = apart(&joint.unsure(),from,input.width);
            // The caller tests those that can fail, which only guide a hash.
            let after: Vec<&Bound> = after.into_iter().chain(&joint.step.hints).collect();
            return self.looked_for(lookups,Also::default(),left,&own,&more,self.texts(names,&after),rest);
        }
        let right = self.input(input,joint.own(),joint.step.left_width,names,Vec::new(),false)?.0;
        Ok(self.at_hand(&joint.step,left,right,matches!(way,Way::Turned),&own,self.texts(names,&joint.shaky),rest))
    }
}

/// Those of `terms` that read nothing but the `width` columns from `from`.
fn inside<'t>(terms: &[&'t Bound], from: usize, width: usize) -> Vec<&'t Bound> {
    terms.iter().copied().filter(|t| span(t).is_some_and(|(a,b)| a >= from && b < from.saturating_add(width))).collect()
}
