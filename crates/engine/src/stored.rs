//! Bind stored expressions once per table definition. A user function runs
//! statements of its own, so keys are computed before a tree is edited.
use super::*;

pub(super) fn write_error(c:&ColumnDef,insert:bool) -> SqlError {
    let message = if insert { format!("cannot insert a non-DEFAULT value into column \"{}\"",c.name) }
        else { format!("column \"{}\" can only be updated to DEFAULT",c.name) };
    SqlError::new("428C9",message).with_detail(format!("Column \"{}\" is a generated column.",c.name))
}

pub(super) fn volatility_error(clause:&str) -> SqlError {
    let message = match clause {
        "index expression" => "functions in index expression must be marked IMMUTABLE",
        "index predicate" => "functions in index predicate must be marked IMMUTABLE",
        "partition key expression" => "functions in partition key expression must be marked IMMUTABLE",
        _ => "generation expression is not immutable",
    };
    SqlError::new("42P17",message.to_string())
}

/// Index deletion may happen in a different session from insertion.
/// Reject conversions that consult the current clock or time zone.
pub(super) fn mutable(b:&Bound,db:literals::Session) -> bool {
    use Type::*;
    match &b.kind {
        Kind::Cast {operand,..} => {
            let from = operand.ty.element().unwrap_or(operand.ty);
            let to = b.ty.element().unwrap_or(b.ty);
            // A literal gets its value when the definition is stored.
            from != to && from != Unknown && (matches!(from,Timestamptz) || matches!(to,Timestamptz|Timetz)
                || matches!(from,Text|Varchar|Bpchar) && to.temporal().is_some())
        }
        Kind::Func(bind::Func::Builtin(functions::Builtin::Concat | functions::Builtin::ConcatWs),_) => true,
        Kind::Call(name,args) => matches!(name.as_str(),"now"|"current_date"|"current_time"|"localtime"|
            "localtimestamp"|"statement_timestamp"|"transaction_timestamp"|"current_timestamp"|
            "clock_timestamp"|"jsonb_path_exists_tz"|"jsonb_path_match_tz"|"jsonb_path_query_first_tz"|"jsonb_path_query_array_tz"|"#extgen_random_uuid"|"set_config"|"nextval"|"setval"|"currval"|"lastval"|
            "current_user"|"session_user"|"current_schema"|"current_setting"|"random"|"random_normal"|"setseed") || crate::signals::volatile(name) || crate::file_functions::outside(name) || crate::utility::mutable(name) ||
            crate::extensions::mutable(name) || crate::search::mutable(name) || crate::json_eval::mutable(name,args) ||
            matches!(name.as_str(),"to_char"|"to_number"|"to_date"|"make_timestamptz"|"to_json"|"to_jsonb"|"row_to_json"|"array_to_json"|"array_to_string") ||
            matches!(name.as_str(),"age"|"timezone") && args.len()==1 || name=="to_timestamp" && args.len()==2 ||
            matches!(name.as_str(),"+"|"-"|"age"|"date_part"|"extract"|"date_trunc"|"date_add"|"date_subtract") && args.len()==2
                && args.iter().any(|a|a.ty==Timestamptz) ||
            builtin::signature(name,args.len()).is_some(),
        // Checked when the definition is written, as PostgreSQL does.
        Kind::User(oid,_) => db.map_or(false,|db|db.objects.functions.get(oid).map_or(true,|f|f.volatility!="immutable")),
        Kind::Param(_) | Kind::Stable(..) | Kind::Extra(_) |
        Kind::Func(bind::Func::Replication(_) | bind::Func::Version,_) => true,
        _ => false,
    }
}

/// Whether a definition may not have `b` itself. A function counts as what its
/// body does if a call becomes that.
fn unfit(b: &Bound, db: literals::Session) -> bool {
    if !mutable(b,db) { return false; }
    match (&b.kind,db.and_then(|db| db.expanded(b,b.pos))) {
        (Kind::User(..),Some(body)) => within(&body,db),
        _ => true,
    }
}

fn within(b: &Bound, db: literals::Session) -> bool { mutable(b,db) || b.children().into_iter().any(|c| within(c,db)) }

impl Table {
    /// The expressions that writing a row evaluates.
    pub fn expressions(&self) -> impl Iterator<Item=&sql::Expr> {
        self.columns.iter().flat_map(|c| c.default.iter().chain(&c.generated))
            .chain(self.rules.iter().filter_map(|r| match &r.test { constraints::Test::Check(e) => Some(e),_ => None }))
            .chain(self.indexes.iter().flat_map(|x| x.extra.expressions.values().chain(&x.extra.predicate).map(|(e,_)| e)))
    }

    pub fn stored(&self,e:&sql::Expr,clause:&'static str,column:Option<&ColumnDef>,db:literals::Session)
        -> Result<Bound,SqlError> {
        let name = QualifiedName { name:self.name.clone(),schema:None,position:0 };
        let r = sql::TableRef { sample: None, column_types:Vec::new(), item_columns: Vec::new(), lateral:false, rows_from:Vec::new(), name, alias:None, function:None, derived:None, columns:Vec::new(), system_columns:0, known: Vec::new(), only: false, nested: None };
        let scope = Scope::table(self,&r)?;
        let mut binder = Binder::new(Some(&scope),clause);
        binder.engine = db;
        let mut b = binder.bind(e)?;
        if let (Some(c),Kind::Call(name,_)) = (column,&mut b.kind) {
            // These gave a bigint up to 0.3.0, and defaults of that time stay.
            let old = match name.as_str() { "pg_current_xact_id" => "txid_current", "pg_current_xact_id_if_assigned" => "txid_current_if_assigned", _ => "" };
            if !old.is_empty() && c.ty == Type::Int8 && c.domain == 0 { *name = old.to_string(); b.ty = Type::Int8; }
        }
        if let Some(c) = column { b = binder.assign_what(b,c,"default expression")?; }
        let mut stack = vec![&b];
        while let Some(node) = stack.pop() {
            if !matches!(clause,"transform expression"|"statistics expressions") && unfit(node,db) { return Err(volatility_error(clause)); }
            if column.is_some() {
                if let Kind::Column(i) | Kind::WireColumn(i,_) = node.kind {
                    let source = self.columns.get(i).ok_or_else(no_transaction)?;
                    if source.generated.is_some() {
                        return Err(SqlError::at("42P17",format!("cannot use generated column \"{}\" in column generation expression",source.name),node.pos)
                            .with_detail("A generated column cannot reference another generated column.".to_string()));
                    }
                }
            }
            stack.extend(node.children());
        }
        if clause=="index predicate" { binder.require_bool(b,"WHERE") }
        else { Ok(b) }
    }

    pub fn bind_generated(&mut self) -> Result<(),SqlError> {
        let mut generated = Vec::new();
        for (i,c) in self.columns.iter().enumerate() {
            if let Some(e) = &c.generated {
                generated.push((i,self.stored(e,"column generation expression",Some(c),None)?));
            }
        }
        self.generated = generated;
        Ok(())
    }

    pub fn generate(&self,db:&Engine,row:&mut Row) -> Result<(),SqlError> {
        for (i,b) in &self.generated {
            let v = eval(&Execution::new(db),b,row,&[])?;
            *row.get_mut(*i).ok_or_else(no_transaction)? = v;
        }
        Ok(())
    }
}
