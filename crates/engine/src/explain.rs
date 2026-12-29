//! Text plans share access-path selection with execution. No cost estimates.
use super::*;
use bind::CmpOp;

pub fn node(lines: &mut Vec<String>, depth: usize, label: &str) {
    if depth == 0 { lines.push(label.to_string()); }
    else { lines.push(format!("{}->  {}", " ".repeat(depth.saturating_sub(4)), label)); }
}

/// `b`, which reads the columns of `table`.
pub(super) fn expression(db: &Engine, table: &Table, b: &Bound, depth: usize) -> String {
    // The system columns follow the table's own.
    let hidden = |i: usize| i.checked_sub(table.columns.len()).and_then(|n| system_columns::COLUMNS.get(n)).map_or("?column?",|c| c.0);
    let name = |i: usize| table.columns.get(i).map_or_else(|| hidden(i).to_string(),|c| c.name.clone());
    written(db,&name,b,depth)
}

/// `b` with each column as `name` calls it.
pub(super) fn written(db: &Engine, name: &dyn Fn(usize) -> String, b: &Bound, depth: usize) -> String {
    if depth == 0 { return "...".to_string(); }
    let child = |c: &Bound| written(db, name, c, depth - 1);
    match &b.kind {
        Kind::Func(f @ (bind::Func::Lower | bind::Func::Upper | bind::Func::Length | bind::Func::Abs),args) => {
            let name = match f { bind::Func::Lower => "lower", bind::Func::Upper => "upper", bind::Func::Length => "length", _ => "abs" };
            format!("{}({})",name,args.first().map(child).unwrap_or_default())
        }
        Kind::Coalesce(args) => format!("COALESCE({})",args.iter().map(child).collect::<Vec<_>>().join(", ")),
        // A value is known when the plan is for one execution.
        Kind::Param(n) => match db.parameter_value(*n,b.pos) {
            Ok(v) => child(&Bound::new(Kind::Const(v),b.ty,b.pos)),
            Err(_) => format!("${}", n),
        },
        Kind::Column(i) | Kind::WireColumn(i,_) => name(*i),
        Kind::Const(Value::Text(s)) | Kind::Const(Value::Bpchar(s)) | Kind::Const(Value::Citext(s)) =>
            format!("'{}'::{}", s.replace('\'', "''"), b.ty.name()),
        Kind::Const(Value::Null) => "NULL".to_string(),
        Kind::Const(Value::Bool(v)) => v.to_string(),
        Kind::Stable(original,_) => child(original),
        Kind::Const(v) if matches!(b.ty,Type::Regconfig|Type::Regdictionary) && !v.is_null() =>
            format!("'{}'::{}",display(v).replace('\'',"''"),b.ty.name()),
        Kind::User(id,args) => format!("{}({})",db.reg_name(24,*id),args.iter().map(child).collect::<Vec<_>>().join(", ")),
        Kind::Call(name,args) if args.is_empty() => format!("{}()",name.trim_start_matches("#x:")),
        Kind::Call(name,args) if crate::methods::folds(name) => match args.as_slice() {
            [a,c] => {
                let operand = |x: &Bound| match &x.kind {
                    Kind::Const(v) if !v.is_null() && (matches!(x.ty,Type::Jsonb|Type::TsVector|Type::TsQuery|Type::Array(_)) || x.ty.family().is_some()) =>
                        format!("'{}'::{}",display(v).replace('\'',"''"),x.ty.name()),
                    _ => child(x),
                };
                format!("({} {} {})",operand(a),crate::search::symbol(name).or_else(|| crate::extensions::symbol(name)).unwrap_or_else(|| name.trim_start_matches("#ext")),operand(c))
            }
            _ => "(expression)".to_string(),
        },
        Kind::Call(name,args) if crate::search::called(name).is_some() => format!("{}({})",
            crate::search::called(name).unwrap_or_default(),args.iter().map(child).collect::<Vec<_>>().join(", ")),
        Kind::Call(name,args) if matches!(name.as_str(),"+"|"-") => match args.as_slice() {
            [a,b] => format!("({} {} {})",child(a),name,child(b)),
            _ => "(expression)".to_string(),
        },
        Kind::Const(v) if b.ty == Type::Interval => format!("'{}'::interval",display(v)),
        Kind::Const(v) if matches!(b.ty,Type::Tid | Type::Xid) => format!("'{}'::{}",display(v),b.ty.name()),
        Kind::Const(v) if b.ty == Type::Uuid => format!("'{}'::uuid",display(v)),
        Kind::Const(v) => display(v),
        Kind::NumericLiteral(n) => n.clone(),
        Kind::Cast { operand, .. } => format!("({})::{}", child(operand), b.ty.name()),
        Kind::Neg(a) => format!("-{}", child(a)),
        Kind::Arith(op, a, c) => format!("({} {} {})", child(a), op.symbol(), child(c)),
        Kind::Cmp(op, a, c) => {
            let sign = match op {
                CmpOp::Eq => "=", CmpOp::NotEq => "<>", CmpOp::Lt => "<",
                CmpOp::Gt => ">", CmpOp::LtEq => "<=", CmpOp::GtEq => ">=",
            };
            // A constant has the type of the column it is compared with.
            let side = |x: &Bound, other: &Bound| match (&x.kind,other.wire()) {
                (Kind::Const(v),Some(oid @ (18 | 19 | 26))) if !v.is_null() =>
                    format!("'{}'::{}",display(v).replace('\'',"''"),match oid { 18 => "\"char\"", 19 => "name", _ => "oid" }),
                _ => child(x),
            };
            format!("({} {} {})", side(a,c), sign, side(c,a))
        }
        Kind::Like { operand, pattern, negated, case_insensitive, .. } => format!("({} {}~~{} {})", child(operand),
            if *negated { "!" } else { "" }, if *case_insensitive { "*" } else { "" }, child(pattern)),
        Kind::IsNull { operand, negated } =>
            format!("({} IS {}NULL)", child(operand), if *negated { "NOT " } else { "" }),
        Kind::InList { tests, negated, .. } if crate::in_list::array(tests).is_some() => {
            let (x, items) = match crate::in_list::array(tests) { Some(found) => found, None => return String::new() };
            let known = match &items.kind { Kind::Param(n) => db.parameter_value(*n,items.pos).ok(), Kind::Const(v) => Some(v.clone()), _ => None };
            let items = match known {
                Some(v) if !v.is_null() => format!("'{}'::{}",display(&v).replace('\'',"''"),items.ty.name()),
                _ => child(items),
            };
            format!("({} {} ({}))", child(x), if *negated { "<> ALL" } else { "= ANY" }, items)
        }
        Kind::InList { tests, negated, .. } => {
            let parts: Vec<_> = tests.iter().map(|test| child(test)).collect();
            format!("{}({})", if *negated { "NOT " } else { "" }, parts.join(" OR "))
        }
        Kind::And(a, c) => format!("({} AND {})", child(a), child(c)),
        Kind::Or(a, c) => format!("({} OR {})", child(a), child(c)),
        Kind::Not(a) => format!("(NOT {})", child(a)),
        _ => "(expression)".to_string(),
    }
}

/// A partition as PostgreSQL names it in a plan that reads `table`, which the
/// query calls `alias`.
pub(super) fn part(table: &Table, alias: &str, part: &Table, n: usize, many: bool) -> String {
    if part.oid == table.oid && !(many && table.part.heirs) {
        return if alias == table.name { table.name.clone() } else { format!("{} {}",table.name,alias) };
    }
    if many { format!("{} {}_{}",part.name,alias,n.saturating_add(1)) } else { format!("{} {}",part.name,alias) }
}

/// An `Append` can't compute: over the tables of an inheritance tree a
/// `Result` does, and what is below moves in.
pub(super) fn computed(lines: &mut Vec<String>, depth: usize, table: &Table, path: &access::Path) -> usize {
    if path.parts.len() < 2 || !table.part.heirs { return depth; }
    node(lines,depth,"Result");
    depth.saturating_add(6)
}

pub fn scan(db: &Engine, lines: &mut Vec<String>, depth: usize, table: &Table, alias: &str, path: &access::Path,
    filter: Option<&Bound>, only: bool) {
    if !path.nothing && (path.parts.is_empty() && table.part.key.is_none() || only) {
        return single(db,lines,depth,table,path,filter,&part(table,alias,table,0,false));
    }
    if path.parts.is_empty() {
        node(lines,depth,"Result");
        lines.push(format!("{}  One-Time Filter: false"," ".repeat(depth)));
        return;
    }
    let many = path.parts.len() > 1;
    if many { node(lines,depth,"Append"); }
    let depth = if many { depth.saturating_add(6) } else { depth };
    for (n,(t,p)) in path.parts.iter().enumerate() {
        let filter = filter.map(|f| inherit::mapped(&p.lens,f));
        single(db,lines,depth,t,p,filter.as_ref(),&part(table,alias,t,n,many));
    }
}

/// One table's scan; `name` is what the plan calls the table.
fn single(db: &Engine, lines: &mut Vec<String>, depth: usize, table: &Table, path: &access::Path,
    filter: Option<&Bound>, name: &str) {
    if let (Some(index),Some(_)) = (path.index,&path.probe) { return bitmap(db,lines,depth,table,index,path,filter,name); }
    let label = match path.index {
        Some(i) => format!("Index Scan{} using {} on {}", if path.backward { " Backward" } else { "" },
            i.spec.name, name),
        None if path.at.is_some() => format!("Tid Scan on {}", name),
        None => format!("Seq Scan on {}", name),
    };
    node(lines, depth, &label);
    let cond = if path.at.is_some() { "TID Cond" } else { "Index Cond" };
    for (used, name) in [(true, cond), (false, "Filter")] {
        let mut parts = Vec::new();
        for (i, b) in access::terms(filter).into_iter().enumerate() {
            if let Some((_,predicate)) = path.index.and_then(|x|x.extra.predicate.as_ref()) {
                if access::terms(Some(predicate)).contains(&b) { continue; }
            }
            // A LIKE term both bounds the index and filters its rows.
            if let Some(range) = path.like.iter().find(|r| r.term == i) {
                if used { if let Some(x) = path.index { parts.extend(range.conditions(db,table,x,b)); } }
                else { parts.push(expression(db, table, b, sql::MAX_HEIGHT)); }
                continue;
            }
            if path.used.contains(&i) == used { parts.push(expression(db, table, b, sql::MAX_HEIGHT)); }
        }
        if !parts.is_empty() {
            let mut clause = parts.join(" AND ");
            if parts.len() > 1 { clause = format!("({})", clause); }
            lines.push(format!("{}  {}: {}", " ".repeat(depth), name, clause));
        }
    }
}

/// GIN, BRIN and bloom paths print as PostgreSQL's bitmap scans; hash and GiST paths
/// as the plain index scans PostgreSQL prefers for selective queries.
fn bitmap(db: &Engine, lines: &mut Vec<String>, depth: usize, table: &Table, index: &index::Index, path: &access::Path, filter: Option<&Bound>, name: &str) {
    let gin = index.extra.access.as_ref().map_or(false, |a| matches!(a.method,am::Method::Gin | am::Method::Bloom | am::Method::Brin));
    let partial: Vec<&Bound> = index.extra.predicate.as_ref().map(|(_,p)| access::terms(Some(p))).unwrap_or_default();
    let mut used = Vec::new();
    let mut conds = Vec::new();
    let mut rest = Vec::new();
    for (i, b) in access::terms(filter).into_iter().enumerate() {
        if path.used.contains(&i) {
            used.push(expression(db, table, b, sql::MAX_HEIGHT));
            conds.push(expression(db, table, &crate::methods::index_cond(index, b), sql::MAX_HEIGHT));
        } else if !partial.contains(&b) { rest.push(expression(db, table, b, sql::MAX_HEIGHT)); }
    }
    let join = |parts: &[String]| if parts.len() > 1 { format!("({})", parts.join(" AND ")) } else { parts.join(" AND ") };
    let pad = " ".repeat(depth);
    if !gin {
        node(lines, depth, &format!("Index Scan using {} on {}", index.spec.name, name));
        if !conds.is_empty() { lines.push(format!("{}  Index Cond: {}", pad, join(&conds))); }
        if !rest.is_empty() { lines.push(format!("{}  Filter: {}", pad, join(&rest))); }
        return;
    }
    node(lines, depth, &format!("Bitmap Heap Scan on {}", name));
    if !used.is_empty() { lines.push(format!("{}  Recheck Cond: {}", pad, join(&used))); }
    if !rest.is_empty() { lines.push(format!("{}  Filter: {}", pad, join(&rest))); }
    let child = depth.saturating_add(6);
    node(lines, child, &format!("Bitmap Index Scan on {}", index.spec.name));
    if !conds.is_empty() { lines.push(format!("{}  Index Cond: {}", " ".repeat(child), join(&conds))); }
}

/// `show` writes a key.
pub fn sort(lines: &mut Vec<String>, depth: usize, show: &dyn Fn(&Bound) -> String, keys: &[SortKey], known: Option<usize>) {
    node(lines, depth, if known.is_some() { "Incremental Sort" } else { "Sort" });
    let mut labels = Vec::new();
    for k in keys {
        let mut label = show(&k.bound);
        // PostgreSQL puts what the node below computes in parentheses.
        if !matches!(k.bound.kind, Kind::Column(_) | Kind::WireColumn(..)) { label = format!("({})", label); }
        if k.descending { label.push_str(" DESC"); }
        if k.descending != k.nulls_first {
            label.push_str(if k.nulls_first { " NULLS FIRST" } else { " NULLS LAST" });
        }
        labels.push(label);
    }
    lines.push(format!("{}  Sort Key: {}", " ".repeat(depth), labels.join(", ")));
    if let Some(n) = known { lines.push(format!("{}  Presorted Key: {}", " ".repeat(depth), labels.get(..n).unwrap_or_default().join(", "))); }
}

impl Engine {
    pub(super) fn explain_target(&self, lines: &mut Vec<String>, command: &str, target: &sql::TableRef,
        from: &[sql::FromItem], filter: Option<&sql::Expr>, computes: bool) -> Result<(), SqlError> {
        let table = self.lookup(&target.name)?;
        let mut scope = Scope::table(table, target)?;
        let ahead = scope.columns.len();
        let (source,inputs) = join::bind_from(self,&Scope::default(),from,None)?;
        scope.append(source)?;
        let mut binder = Binder::query(self, Some(&scope), "WHERE");
        let filter = match filter {
            Some(e) => {
                let b = binder.bind(e)?;
                let mut filter = binder.require_bool(b,"WHERE")?;
                let starts = || if from.is_empty() { Vec::new() } else { scope.halves(ahead) };
                quals::order(self,&mut filter,scope.columns.len(),&starts,quals::Place::Where);
                access::fold(self,&mut filter);
                Some(filter)
            }
            None => None,
        };
        let alias = target.alias.as_deref().unwrap_or(&table.name);
        node(lines, 0, &format!("{} on {}", command, part(table,alias,table,0,false)));
        let planning = Execution::planning(self);
        if !from.is_empty() {
            let join = join::target::drawn(&planning,table,target.only,&inputs,filter.as_ref(),&join::shown::names(&scope),ahead)?;
            join::shown::place(lines,6,join);
            return Ok(());
        }
        let path = access::Path::over(&planning, table, filter.as_ref(), &[], target.only)?;
        for (n,(t,_)) in path.parts.iter().enumerate() {
            lines.push(format!("  {} on {}",command,part(table,alias,t,n,path.parts.len() > 1)));
        }
        let depth = if computes { computed(lines,6,table,&path) } else { 6 };
        scan(self, lines, depth, table, alias, &path, filter.as_ref(), target.only);
        Ok(())
    }
}
