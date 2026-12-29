//! How UPDATE … FROM and DELETE … USING find the rows of their target. The
//! other tables are joined first. If they give few rows, an index of the
//! target finds those that match, and otherwise the target is read once.
//! But if the target's own conditions find few rows, these come first, and a
//! unique key of the other table finds what they match.
use super::*;

/// The conditions that say something of the target's rows alone, which are
/// the first `ahead` columns: those of `filter`, and what follows from the
/// others. None if nothing follows.
pub(crate) fn narrowed(engine: &Execution, inputs: &[Input], filter: Option<&Bound>, ahead: usize) -> Result<Option<Bound>,SqlError> {
    let total = inputs.iter().fold(ahead,|n,i| n.saturating_add(i.width));
    let tests = implied::tests(engine,inputs,filter,total,ahead,&[])?;
    let more: Vec<Bound> = tests.all().into_iter().skip(tests.written.len())
        .filter(|t| span(t).map_or(false,|(_,last)| last < ahead)).cloned().collect();
    if more.is_empty() { return Ok(None); }
    Ok(filter.cloned().into_iter().chain(more).reduce(|a,b| Bound::new(Kind::And(Box::new(a),Box::new(b)),Type::Bool,0)))
}

/// The index of `table` that finds the rows matching a row of the others.
fn index<'a>(engine: &Execution<'a>, table: &'a Table, filter: Option<&Bound>, ahead: usize, only: bool) -> Option<access::Led<'a>> {
    let width = table.columns.len();
    let (mut asked,mut own) = (Vec::new(),Vec::new());
    for t in access::terms(filter) {
        if repeatable(t) && span(t).map_or(false,|(_,last)| last < width) { own.push(t.clone()); }
        let Kind::Cmp(bind::CmpOp::Eq,a,b) = &t.kind else { continue; };
        if let Some(known) = access::fixed(engine,table,t,&|n| Some(n)) { asked.push(known); continue; }
        let (Some(x),Some(y)) = (access::column(a),access::column(b)) else { continue; };
        let (column,Some(slot)) = (x.min(y),x.max(y).checked_sub(ahead)) else { continue; };
        if let Some(c) = table.columns.get(column) { asked.push(access::Asked { column,ty: c.ty,operand: access::Operand::Slot(slot) }); }
    }
    let mut led = access::led(engine.engine,table,&asked,&own,only)?;
    // The rows of a partitioned table are found by reading its partitions.
    if led.len() != 1 { return None; }
    led.pop().filter(|(t,_,_)| t.oid == table.oid)
}

/// How many rows of `table` reading it by `path` would take.
fn expected(engine: &Execution, table: &Table, path: &access::Path) -> Result<usize,SqlError> {
    let size = samples::size(engine.engine,table)?.unwrap_or(0);
    Ok(path.few_of(engine,size).unwrap_or(size))
}

/// Where the target's rows are that can match one of `sources`, in the order
/// in which the table has them. None if `path` is the better way.
pub(crate) fn found(engine: &Execution, table: &Table, filter: Option<&Bound>, ahead: usize, only: bool, path: &access::Path, sources: &[Row]) -> Result<Option<Vec<btree::Tid>>,SqlError> {
    if sources.is_empty() { return Ok(Some(Vec::new())); }
    if filter.map_or(false,Bound::can_call) { return Ok(None); }
    let Some((_,index,asked)) = index(engine,table,filter,ahead,only) else { return Ok(None); };
    let most = expected(engine,table,path)?;
    if sources.len().saturating_mul(PROBE) > most { return Ok(None); }
    let db = engine.engine;
    let tx = db.tx()?;
    let mut tids = Vec::new();
    // More rows of the index than that are too many. A range may end early only then.
    let limit = most.max(MANY);
    // `most` is all of the table if the target's own conditions leave more than
    // a few rows. So `path` is counted as far as was read here.
    let mut due = MANY;
    for source in sources {
        db.check_cancel()?;
        let Some(values) = access::wanted_key(&asked,source) else { continue; };
        let key = btree::Bound::Included(&values);
        tx.range(index.oid,key,key,btree::Direction::Forward,|_,tid| { tids.push(tid); Ok(tids.len() <= limit) })?;
        // An index whose first columns have few values finds too many.
        if tids.len().saturating_mul(PROBE) > limit { return Ok(None); }
        if tids.len() >= due {
            if path.counted(engine,tids.len()).is_some() { return Ok(None); }
            due = tids.len().saturating_mul(2);
        }
    }
    drop(tx);
    if tids.len() >= MANY && path.counted(engine,tids.len()).is_some() { return Ok(None); }
    engine.hold(tids.len().saturating_mul(std::mem::size_of::<btree::Tid>()))?;
    tids.sort();
    tids.dedup();
    Ok(Some(tids))
}

/// The other table, when each row of the target is better looked up in it.
struct Asking<'a> {
    table: Reading<'a>,
    policy: Option<policies::Filter>,
    index: &'a crate::index::Index,
    /// The whole key of `index`. The slots are the target's columns.
    asked: Vec<access::Asked>,
}

/// How to find the rows of the one other table by those of the target, if
/// `path` finds few of these and reading the other table takes many more.
/// `theirs` are the conditions on the other table alone. Only a unique key will
/// do: then no row of the target has a choice between several others.
fn asking<'a>(engine: &Execution<'a>, table: &Table, inputs: &[Input], filter: Option<&Bound>, theirs: Vec<Bound>, ahead: usize, path: &access::Path) -> Result<Option<Asking<'a>>,SqlError> {
    let [one] = inputs else { return Ok(None); };
    if !one.steps.is_empty() || !one.first.is_stored() || table.view.is_some() || filter.map_or(true,Bound::can_call) { return Ok(None); }
    let Source::Table(id,who,system,only) = &one.first else { return Ok(None); };
    let db = engine.engine;
    let other = db.input_table(*id)?;
    if other.part.key.is_some() || other.part.heirs { return Ok(None); }
    let mut asked = Vec::new();
    for t in access::terms(filter) {
        let Kind::Cmp(bind::CmpOp::Eq,a,b) = &t.kind else { continue; };
        let (Some(x),Some(y)) = (access::column(a),access::column(b)) else { continue; };
        let (slot,Some(column)) = (x.min(y),x.max(y).checked_sub(ahead)) else { continue; };
        let (Some(mine),Some(c)) = (table.columns.get(slot),other.columns.get(column)) else { continue; };
        // Values of two types can be equal to several of the other's.
        let whole = |t: Type| matches!(t,Type::Int2 | Type::Int4 | Type::Int8);
        if mine.ty != c.ty && !(whole(mine.ty) && whole(c.ty)) { continue; }
        asked.push(access::Asked { column,ty: c.ty,operand: access::Operand::Slot(slot) });
    }
    let Some((_,index,asked)) = access::led(db,other,&asked,&[],*only).and_then(|mut l| l.pop()) else { return Ok(None); };
    if !index.spec.unique || asked.len() != index.keys.len() { return Ok(None); }
    let size = samples::size(db,table)?.unwrap_or(0);
    let Some(few) = path.few_of(engine,size) else { return Ok(None); };
    let most = few.saturating_mul(PROBE);
    if samples::size(db,other)?.unwrap_or(0) <= most { return Ok(None); }
    let (reading,policy) = reading(engine,(*id,*who,*system,*only),theirs,&[])?;
    if reading.path.counted(engine,most).is_some() { return Ok(None); }
    Ok(Some(Asking { table: reading,policy,index,asked }))
}

/// The conditions that the joins of `inputs` can test, with the columns
/// numbered from the first one of `inputs`. None if no row can pass.
fn apart(engine: &Execution, inputs: &[Input], filter: Option<&Bound>, ahead: usize) -> Result<Option<Vec<Bound>>,SqlError> {
    let total = inputs.iter().fold(ahead,|n,i| n.saturating_add(i.width));
    let tests = implied::tests(engine,inputs,filter,total,ahead,&[])?;
    let all = tests.all();
    let alone = matches!(inputs,[one] if one.steps.is_empty());
    let Some(usable) = usable(engine,inputs,true,&tests,&all,alone,ahead,total)? else { return Ok(None); };
    let places: Vec<usize> = (0..total).map(|n| n.saturating_sub(ahead)).collect();
    Ok(Some(usable.iter().filter_map(|n| all.get(*n)).filter_map(|t| {
        let mut t = (*t).clone();
        relocate(&mut t,&places).then_some(t)
    }).collect()))
}

/// The rows of the other table that can match one of the target's, if these
/// are few and tell where to look. `path`, which finds the target's, then
/// knows their places. None if the other table is to be read first.
pub(crate) fn sources(engine: &Execution, table: &Table, inputs: &[Input], filter: Option<&Bound>, ahead: usize, path: &mut access::Path) -> Result<Option<Vec<Row>>,SqlError> {
    // Most statements that end here have no index for the target.
    if inputs.len() != 1 || !path.parts.is_empty() || path.used.is_empty() && !path.nothing { return Ok(None); }
    let Some(theirs) = apart(engine,inputs,filter,ahead)? else { return Ok(None); };
    let Some(mut other) = asking(engine,table,inputs,filter,theirs,ahead,path)? else { return Ok(None); };
    let db = engine.engine;
    let (mut mine,mut keys) = (Vec::new(),Vec::new());
    path.scan(db,table,false,|_,tid,row| {
        db.check_cancel()?;
        mine.push(tid);
        if let Some(key) = access::wanted_key(&other.asked,&row) { keys.push(key); }
        Ok(true)
    })?;
    let tx = db.tx()?;
    let mut tids = Vec::new();
    for key in &keys {
        db.check_cancel()?;
        let key = btree::Bound::Included(key);
        tx.range(other.index.oid,key,key,btree::Direction::Forward,|_,tid| { tids.push(tid); Ok(true) })?;
    }
    drop(tx);
    tids.sort();
    tids.dedup();
    path.found(mine);
    other.table.part(&tids);
    other.table.rows(engine,other.policy.as_ref()).map(Some)
}

/// About how many rows the other tables give, as far as that is known before
/// they are read.
fn reckoned(engine: &Execution, inputs: &[Input], terms: &[Bound]) -> Result<usize,SqlError> {
    let mut least: Option<usize> = None;
    let mut start = 0usize;
    for input in inputs {
        let width = input.steps.first().map_or(input.width,|s| s.left_width);
        let rows = match &input.first {
            Source::Table(id,who,system,only) if input.first.is_stored() => {
                let places: Vec<usize> = (0..start.saturating_add(width)).map(|n| n.saturating_sub(start)).collect();
                let own = terms.iter().filter(|t| span(t).map_or(false,|(a,b)| a >= start && b < places.len()))
                    .filter_map(|t| { let mut t = t.clone(); relocate(&mut t,&places).then_some(t) }).collect();
                reading(engine,(*id,*who,*system,*only),own,&[])?.0.at_least(engine)?
            }
            _ => 0,
        };
        least = Some(least.map_or(rows,|n| n.min(rows)));
        start = start.saturating_add(input.width);
    }
    Ok(least.unwrap_or(0))
}

/// The lines of the join as EXPLAIN shows it. `names` are those of the
/// target's columns, `ahead` of them, and of the others'.
pub(crate) fn drawn(e: &Execution, table: &Table, only: bool, inputs: &[Input], filter: Option<&Bound>, names: &[shown::Name], ahead: usize) -> Result<Vec<String>,SqlError> {
    let db = e.engine;
    let total = inputs.iter().fold(ahead,|n,i| n.saturating_add(i.width));
    let tests = implied::tests(e,inputs,filter,total,ahead,&[])?;
    let all = tests.all();
    let alone = matches!(inputs,[one] if one.steps.is_empty());
    let Some(usable) = usable(e,inputs,true,&tests,&all,alone,ahead,total)? else {
        return Ok(shown::above("Result",vec!["One-Time Filter: false".to_string()],Vec::new()));
    };
    let places: Vec<usize> = (0..total).map(|n| n.saturating_sub(ahead)).collect();
    let theirs: Vec<Bound> = usable.iter().filter_map(|n| all.get(*n)).filter_map(|t| {
        let mut t = (*t).clone();
        relocate(&mut t,&places).then_some(t)
    }).collect();
    let (mut own,mut both) = (Vec::new(),Vec::new());
    for (n,t) in all.iter().enumerate() {
        if usable.contains(&n) { continue; }
        if span(t).map_or(true,|(_,last)| last < ahead) { own.push((*t).clone()); } else if n < tests.written.len() { both.push(*t); }
    }
    let and = |terms: &[Bound]| terms.iter().cloned().reduce(|a,b| Bound::new(Kind::And(Box::new(a),Box::new(b)),Type::Bool,0));
    let how = shown::How { stream: false,share: false,free: None,locked: false,lead: None };
    let others = shown::drawn(e,inputs,and(&theirs).as_ref(),names.get(ahead..).unwrap_or_default(),how)?;
    let mine = names.get(..ahead).unwrap_or_default();
    let alias = shown::alias(mine,&table.name);
    let of_mine = and(&own);
    let path = access::Path::over(e,table,of_mine.as_ref(),&[],only)?;
    let bare: Vec<shown::Name> = mine.iter().map(|n| (String::new(),n.1.clone())).chain(names.iter().skip(ahead).cloned()).collect();
    let filters = |terms: &[&Bound],names: &[shown::Name]| terms.iter().map(|t| shown::text(db,names,t)).collect::<Vec<String>>();
    if let Some(other) = asking(e,table,inputs,filter,theirs.clone(),ahead,&path)? {
        let mut target = Vec::new();
        explain::scan(db,&mut target,0,table,alias,&path,of_mine.as_ref(),only);
        let bare: Vec<shown::Name> = names.iter().take(ahead).cloned().chain(names.iter().skip(ahead).map(|n| (String::new(),n.1.clone()))).collect();
        let sought = |t: &Bound| {
            let Kind::Cmp(bind::CmpOp::Eq,a,b) = &t.kind else { return false; };
            let (Some(x),Some(y)) = (access::column(a),access::column(b)) else { return false; };
            other.asked.iter().any(|k| k.slot() == Some(x.min(y)) && Some(k.column) == x.max(y).checked_sub(ahead))
        };
        let name = |n: usize| bare.get(n).map_or(String::new(),|n| if n.0.is_empty() { n.1.clone() } else { format!("{}.{}",n.0,n.1) });
        let conds = other.asked.iter().map(|k| format!("({} = {})",name(k.column.saturating_add(ahead)),k.slot().map_or(String::new(),&name))).collect();
        let rest: Vec<&Bound> = usable.iter().filter_map(|n| all.get(*n).copied()).collect();
        let their_alias = shown::alias(names.get(ahead..).unwrap_or_default(),&other.table.table.name);
        let label = format!("Index Scan using {} on {}",other.index.spec.name,explain::part(other.table.table,their_alias,other.table.table,0,false));
        let details = shown::all_of("Index Cond",conds).into_iter().chain(shown::all_of("Filter",filters(&rest,&bare))).collect();
        let left: Vec<&Bound> = both.iter().copied().filter(|t| !sought(t)).collect();
        return Ok(shown::above("Nested Loop",shown::all_of("Join Filter",filters(&left,names)).into_iter().collect(),
            vec![target,shown::above(&label,details,Vec::new())]));
    }
    if let Some((_,index,asked)) = index(e,table,filter,ahead,only) {
        if reckoned(e,inputs,&theirs)?.saturating_mul(PROBE) <= expected(e,table,&path)? {
            let sought = |t: &Bound| {
                let Kind::Cmp(bind::CmpOp::Eq,a,b) = &t.kind else { return false; };
                [(a,b),(b,a)].iter().any(|(x,y)| asked.iter().any(|k| access::column(x) == Some(k.column) && match &k.operand {
                    access::Operand::Known(_,v) => ***y == *v,
                    access::Operand::Slot(n) => access::column(y) == Some(n.saturating_add(ahead)),
                }))
            };
            let conds = asked.iter().map(|k| {
                let value = match &k.operand {
                    access::Operand::Known(_,v) => shown::text(db,&bare,v),
                    access::Operand::Slot(n) => bare.get(n.saturating_add(ahead)).map_or(String::new(),|n| if n.0.is_empty() { n.1.clone() } else { format!("{}.{}",n.0,n.1) }),
                };
                format!("({} = {})",bare.get(k.column).map_or("",|n| n.1.as_str()),value)
            }).collect();
            let rest: Vec<&Bound> = own.iter().filter(|t| !sought(t)).collect();
            let label = format!("Index Scan using {} on {}",index.spec.name,explain::part(table,alias,table,0,false));
            let details = shown::all_of("Index Cond",conds).into_iter().chain(shown::all_of("Filter",filters(&rest,&bare))).collect();
            let left: Vec<&Bound> = both.iter().copied().filter(|t| !sought(t)).collect();
            let details = (shown::above(&label,details,Vec::new()),shown::all_of("Join Filter",filters(&left,names)).into_iter().collect());
            return Ok(shown::above("Nested Loop",details.1,vec![others,details.0]));
        }
    }
    let mut target = Vec::new();
    explain::scan(db,&mut target,0,table,alias,&path,of_mine.as_ref(),only);
    let keys = lookup::hashed(e,filter,&[],&[],ahead,total.saturating_sub(ahead));
    let left: Vec<&Bound> = both.iter().copied().filter(|t| match &t.kind {
        Kind::Cmp(bind::CmpOp::Eq,a,b) => !keys.iter().any(|(x,y)| **x == **a && **y == **b || **x == **b && **y == **a),
        _ => true,
    }).collect();
    let rest = shown::all_of("Join Filter",filters(&left,names));
    if keys.is_empty() {
        return Ok(shown::above("Nested Loop",rest.into_iter().collect(),vec![target,shown::above("Materialize",Vec::new(),vec![others])]));
    }
    let equal = keys.iter().map(|(a,b)| format!("({} = {})",shown::text(db,names,a),shown::text(db,names,b))).collect();
    Ok(shown::above("Hash Join",shown::all_of("Hash Cond",equal).into_iter().chain(rest).collect(),
        vec![target,shown::above("Hash",Vec::new(),vec![others])]))
}
