//! Named notation for built-in functions: `f(days => 1)` becomes the
//! positional call that the function takes, with the defaults of the
//! parameters that were left out.
use super::*;

/// The defaults of a function's last parameters, as SQL would write them:
/// a number, `true`, `false` or the text of a string.
fn defaults(name: &str) -> &'static [&'static str] {
    match name {
        "make_interval" => &["0","0","0","0","0","0","0.0"],
        "jsonb_insert" => &["false"],
        "jsonb_set" | "parse_ident" => &["true"],
        "jsonb_set_lax" => &["true","'use_json_null"],
        "jsonb_path_exists" | "jsonb_path_match" | "jsonb_path_query" | "jsonb_path_query_array"
            | "jsonb_path_query_first" | "jsonb_path_exists_tz" | "jsonb_path_match_tz" | "jsonb_path_query_tz"
            | "jsonb_path_query_array_tz" | "jsonb_path_query_first_tz" => &["'{}","false"],
        "json_populate_record" | "json_populate_recordset" => &["false"],
        _ => &[],
    }
}

/// The line of `syscat::argnames` for the function `oid`: parameter names,
/// modes, the count of defaults and the types of all parameters.
pub(super) fn listed(oid: &str) -> Option<(&'static str,&'static str,usize,&'static str)> {
    let line = syscat::argnames::ARGUMENTS.lines().find(|l| l.split('|').next() == Some(oid))?;
    let mut f = line.split('|').skip(3);
    Some((f.next()?,f.next()?,f.next()?.parse().ok()?,f.next()?))
}

fn constant(text: &str,position: usize) -> sql::Expr {
    let kind = match text {
        "true" | "false" => ExprKind::Bool(text == "true"),
        _ => match text.strip_prefix('\'') {
            Some(string) => ExprKind::String(string.to_string()),
            None => ExprKind::Number(text.to_string()),
        },
    };
    sql::Expr { kind,position,height: 1 }
}

fn value(e: &sql::Expr) -> Option<&sql::Expr> {
    match &e.kind {
        ExprKind::Function { name,args,.. } if name.starts_with("\0named:") => args.first(),
        _ => Some(e),
    }
}

/// The arguments of `name` in the order of its parameters, or `None` if no
/// built-in function of that name has parameters that fit the names.
pub(super) fn positional(name: &str,args: &[sql::Expr],at: usize) -> Result<Option<Vec<sql::Expr>>,SqlError> {
    let names = call_names::names(args)?;
    let written = names.iter().filter(|n| n.is_none()).count();
    for line in syscat::argnames::ARGUMENTS.lines() {
        let mut f = line.split('|').skip(1);
        if f.next() != Some(name) { continue; }
        let (Some(_),Some(all),Some(modes),Some(count)) = (f.next(),f.next(),f.next(),f.next()) else { continue; };
        if modes.contains('v') { continue; }
        let inputs: Vec<&str> = all.split(',').enumerate()
            .filter(|(i,_)| modes.is_empty() || matches!(modes.as_bytes().get(*i),Some(b'i' | b'b')))
            .map(|(_,n)| n).collect();
        let Ok(count) = count.parse::<usize>() else { continue; };
        let required = inputs.len().saturating_sub(count);
        let mut slots: Vec<Option<&sql::Expr>> = vec![None; inputs.len()];
        let mut fits = args.len() <= inputs.len();
        for (i,(arg,label)) in args.iter().zip(&names).enumerate() {
            let k = match label {
                Some(n) => inputs.iter().position(|p| *p == n.as_str()).filter(|&k| k >= written),
                None => Some(i),
            };
            match k.and_then(|k| slots.get_mut(k)) {
                Some(slot) if slot.is_none() => *slot = value(arg),
                _ => fits = false,
            }
        }
        if !fits || slots.iter().take(required).any(Option::is_none) { continue; }
        let used = slots.iter().rposition(Option::is_some).map_or(required,|k| k.saturating_add(1)).max(required);
        let known = defaults(name);
        let skipped = inputs.len().saturating_sub(known.len());
        let mut out = Vec::new();
        for (k,slot) in slots.into_iter().take(used).enumerate() {
            match slot {
                Some(e) => out.push(e.clone()),
                None => match k.checked_sub(skipped).and_then(|i| known.get(i)) {
                    Some(text) => out.push(constant(text,at)),
                    None => return Ok(None),
                },
            }
        }
        return Ok(Some(out));
    }
    Ok(None)
}

/// `e` with its named arguments in parameter order, if it is a call of a
/// built-in function that takes them.
pub(super) fn rewritten(db: Option<&Engine>,e: &sql::Expr) -> Result<Option<sql::Expr>,SqlError> {
    let ExprKind::Function { name,args,star: false,distinct,builtin } = &e.kind else { return Ok(None); };
    if name.contains('\0') || !args.iter().any(|a| call_names::label(a).is_some()) { return Ok(None); }
    if !*builtin && db.map_or(false,|db| db.has_user_function(name)) { return Ok(None); }
    let Some(args) = positional(name,args,e.position)? else { return Ok(None); };
    Ok(Some(sql::Expr { kind: ExprKind::Function { name: name.clone(),args,star: false,distinct: *distinct,
        builtin: *builtin },position: e.position,height: e.height }))
}

/// A default as PostgreSQL prints it, for the texts of a parameter of type `ty`.
fn printed(value: &str,ty: &str) -> String {
    match value.strip_prefix('\'') {
        Some(string) => format!("'{}'::{}",string,ty),
        None if value == "null" => format!("NULL::{}",ty),
        None => value.to_string(),
    }
}

/// How many arguments an ordered-set aggregate takes before `ORDER BY`.
/// A hypothetical-set one takes the same list twice.
fn direct(name: &str) -> Option<usize> {
    match name {
        "percentile_disc" | "percentile_cont" | "rank" | "dense_rank" | "percent_rank" | "cume_dist" => Some(1),
        "mode" => Some(0),
        _ => None,
    }
}

/// The element type of the parameter that takes any number of arguments, or 0.
pub(super) fn variadic(modes: &str,types: &str) -> u32 {
    let ty = modes.find('v').and_then(|i| types.split_whitespace().nth(i)).and_then(|t| t.parse::<u32>().ok());
    ty.map_or(0,|t| system::plain(t).and_then(|t| t.element()).map_or(t,|e| e.oid()))
}

/// What `pg_get_function_arguments` gives for a built-in function, and
/// `pg_get_function_identity_arguments` when `identity`.
pub(super) fn arguments(oid: u32,identity: bool) -> Option<String> {
    let mut f = system::proc_line(oid)?.split('|').skip(1);
    let (name,args,kind) = (f.next()?,f.next()?,f.nth(1)?);
    let (names,modes,count,all) = listed(&oid.to_string()).unwrap_or(("","",0,""));
    let types: Vec<&str> = (if modes.is_empty() { args } else { all }).split_whitespace().collect();
    let inputs = args.split_whitespace().count();
    let texts = known_defaults(name);
    let mut out = Vec::new();
    let mut input = 0usize;
    for (i,ty) in types.iter().enumerate() {
        let ty = crate::builtin::format_type(ty.parse().ok()?,None).unwrap_or_default();
        let mode = modes.as_bytes().get(i).copied().unwrap_or(b'i');
        let mut part = String::from(match mode { b'o' => "OUT ", b'b' => "INOUT ", b'v' => "VARIADIC ", _ => "" });
        if let Some(n) = names.split(',').nth(i).filter(|n| !n.is_empty()) { part.push_str(n); part.push(' '); }
        part.push_str(&ty);
        if mode != b'o' {
            if !identity && input.saturating_add(count) >= inputs {
                let place = input.saturating_add(texts.len()).checked_sub(inputs);
                if let Some(text) = place.and_then(|p| texts.get(p)) { part.push_str(" DEFAULT "); part.push_str(&printed(*text,&ty)); }
            }
            input = input.saturating_add(1);
        }
        out.push(part);
    }
    let Some(before) = direct(name).filter(|_| kind == "a") else { return Some(out.join(", ")); };
    let first = out.get(..before).map_or(String::new(),|p| p.join(", "));
    let rest = if out.len() == before { first.clone() } else { out.get(before..).map_or(String::new(),|p| p.join(", ")) };
    Some(if first.is_empty() { format!("ORDER BY {}",rest) } else { format!("{} ORDER BY {}",first,rest) })
}

/// The default of the argument at `at`, counted from zero with those that are OUT only.
pub(super) fn default_of(oid: u32,at: usize) -> Option<String> {
    let mut f = system::proc_line(oid)?.split('|').skip(1);
    let (name,args) = (f.next()?,f.next()?);
    let (_,modes,count,all) = listed(&oid.to_string())?;
    let mode = |i: usize| modes.as_bytes().get(i).copied().unwrap_or(b'i');
    if mode(at) == b'o' { return None; }
    let ty = (if modes.is_empty() { args } else { all }).split_whitespace().nth(at)?;
    let input = (0..at).filter(|&i| mode(i) != b'o').count();
    let inputs = args.split_whitespace().count();
    let texts = known_defaults(name);
    if input.saturating_add(count) < inputs { return None; }
    let place = input.saturating_add(texts.len()).checked_sub(inputs)?;
    Some(printed(texts.get(place).copied()?,&crate::builtin::format_type(ty.parse().ok()?,None)?))
}

/// What `pg_get_function_result` gives for a built-in function.
pub(super) fn result(oid: u32) -> Option<String> {
    let mut f = system::proc_line(oid)?.split('|').skip(3);
    let ty = crate::builtin::format_type(f.next()?.parse().ok()?,None)?;
    Some(if f.nth(3) == Some("t") { format!("SETOF {}",ty) } else { ty })
}

/// The defaults of the functions that `defaults` leaves out, since a call without
/// them is another function here, and of those that it has.
fn known_defaults(name: &str) -> &'static [&'static str] {
    match name {
        "is_normalized" | "normalize" => &["'NFC"],
        "pg_backup_start" | "pg_logical_emit_message" => &["false"],
        "pg_backup_stop" => &["true"],
        "pg_create_logical_replication_slot" => &["false","false","false"],
        "pg_create_physical_replication_slot" => &["false","false"],
        "pg_logical_slot_get_binary_changes" | "pg_logical_slot_get_changes" | "pg_logical_slot_peek_binary_changes"
            | "pg_logical_slot_peek_changes" => &["'{}"],
        "pg_promote" => &["true","60"],
        "pg_stat_reset_shared" | "pg_stat_reset_slru" => &["null"],
        "pg_terminate_backend" => &["0"],
        "random_normal" => &["0","1"],
        _ => defaults(name),
    }
}
