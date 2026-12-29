//! ACLs refer to OIDs, never search-path strings. Absent ACLs represent the
//! original defaults, including PUBLIC EXECUTE and database CONNECT/TEMP.
use super::*;
use roles::{denied,qualified,names};
use plpgsql::Cursor;

#[derive(Clone)]
pub(super) struct Grant {
    pub by:u32,
    pub to:u32,
    pub right:String,
    pub column:String,
    pub option:bool,
}

#[derive(Default,Clone)]
pub(super) struct Acl {
    pub id:u32,
    pub object:u32,
    pub owner:u32,
    pub schema:u32,
    pub kind:String,
    pub defaults:bool,
    pub explicit:bool,
    pub enabled:bool,
    pub force:bool,
    pub items:Vec<Grant>,
}

pub(super) fn rights(kind:&str) -> &'static [&'static str] {
    match kind {
        "table" => &["insert","select","update","delete","truncate","references","trigger","maintain"],
        "column" => &["insert","select","update","references"],
        "function"|"procedure"|"routine" => &["execute"],
        "schema" => &["usage","create"],
        "sequence" => &["select","update","usage"],
        "database" => &["create","temp","connect"],
        "type" => &["usage"],
        "large object" => &["select","update"],
        _ => &[],
    }
}

pub(super) fn code(right:&str) -> &str {
    match right {
        "insert"=>"a","select"=>"r","update"=>"w","delete"=>"d","truncate"=>"D","references"=>"x",
        "trigger"=>"t","maintain"=>"m","usage"=>"U","create"=>"C","temp"=>"T","connect"=>"c","execute"=>"X",_=>"",
    }
}

/// Built-in functions that PostgreSQL doesn't let everyone call, and who may: `pg_monitor`,
/// `pg_read_all_stats`, or only superusers.
const RESTRICTED: &[(u32,&[u32])] = &[
    (0,&[764,765,767,2172,2274,2307,2621,2622,2623,2624,2625,2739,2848,3071,3072,3098,3293,3295,3297,3307,3329,3400,3401,3436,
        3775,3776,3777,3826,3827,3828,4543,6003,6004,6005,6006,6007,6008,6009,6010,6011,6012,6013,6014,6170,6208,6209,6230,
        6232,6250,6305]),
    (3373,&[3353,3354,3800,3801,5029,5030,5031,6270,6271,6272]),
    (3375,&[2282,5052]),
];

/// Who may call a restricted built-in function, 0 for superusers only.
fn restricted(id:u32) -> Option<u32> {
    RESTRICTED.iter().find(|(_,ids)|ids.contains(&id)).map(|(to,_)|*to)
}

/// The system tables and views that PUBLIC may not read, besides the ones with
/// passwords and large objects: statistics with values of the tables, user
/// mappings, the server's files, and views the information schema keeps to itself.
/// Of `pg_subscription` the connection string is private, see `granted`.
const PRIVATE: [u32; 15] = [SUBSCRIPTIONS,1418,2619,3429,12110,12114,12118,12130,12339,13539,13607,13616,13628,13640,13653];
/// `pg_subscription`, the only catalog with rights by column.
pub(crate) const SUBSCRIPTIONS: u32 = 6100;

fn base_public(id:u32,kind:&str,right:&str) -> bool {
    match kind {
        "schema" => matches!(id,11|2200|13317) && right=="usage",
        // initdb revokes TEMP on the templates from PUBLIC.
        "database" => right=="connect" || right=="temp" && !matches!(id,1|4),
        "function"|"procedure"|"routine" => right=="execute" && restricted(id).is_none(),
        "table" => id<16384 && !matches!(id,1260|2613|12005) && !PRIVATE.contains(&id) && right=="select",
        "type" => right=="usage",
        _ => false,
    }
}

impl Acl {
    pub(super) fn new(object:u32,owner:u32,kind:&str) -> Self {
        let mut a=Acl { object,owner,kind:kind.to_string(),..Acl::default() };
        if owner==0 { return a; }
        for to in if matches!(kind,"database"|"function"|"procedure"|"type") { [0,owner] } else { [owner,0] } {
            for &right in rights(kind) {
                if to==owner || base_public(object,kind,right) { a.add(owner,to,right,"",false); }
            }
        }
        a
    }

    fn add(&mut self,by:u32,to:u32,right:&str,column:&str,option:bool) {
        if let Some(g)=self.items.iter_mut().find(|g| g.by==by && g.to==to && g.right==right && g.column==column) {
            g.option |= option;
        } else {
            self.items.push(Grant { by,to,right:right.to_string(),column:column.to_string(),option });
        }
    }

    fn permits(&self,s:&roles::Security,who:u32,right:&str,col:&str,option:bool) -> bool {
        if option && s.has(who,self.owner,"usage") { return true; }
        self.items.iter().any(|g| g.right==right && (g.column.is_empty() || g.column==col)
            && (!option || g.option) && (g.to==0 || s.has(who,g.to,"usage")))
    }

    /// Remove downstream grants only after their last grant option vanishes.
    pub(super) fn prune(&mut self,s:&roles::Security,cascade:bool) -> Result<(),SqlError> {
        loop {
            let Some(i)=self.items.iter().position(|g| g.by!=self.owner &&
                !self.permits(s,g.by,&g.right,&g.column,true)) else { break; };
            if !cascade { return Err(SqlError::new("2BP01","dependent privileges exist".to_string())); }
            self.items.remove(i);
        }
        Ok(())
    }

    pub fn strings(&self,s:&roles::Security,column:&str) -> Vec<String> {
        let mut keys=Vec::new();
        let mut out=Vec::new();
        for g in &self.items {
            if g.column!=column || keys.contains(&(g.to,g.by)) { continue; }
            keys.push((g.to,g.by));
            let mut letters=String::new();
            for &right in rights(&self.kind) {
                if let Some(item)=self.items.iter().find(|v| v.to==g.to && v.by==g.by && v.column==column && v.right==right) {
                    letters.push_str(code(right));
                    if item.option { letters.push('*'); }
                }
            }
            let name=if g.to==0 { String::new() } else { system::quote(s.name(g.to)) };
            out.push(format!("{}={}/{}",name,letters,system::quote(s.name(g.by))));
        }
        out
    }
}

impl Engine {
    /// Legacy table trailers named the owner. Allocate a non-login identity
    /// for an unresolved name rather than turning it into the administrator.
    fn legacy_identity(&mut self,name:&str) -> Result<u32,SqlError> {
        if name=="postgres" { return Ok(10); }
        if let Some(id)=self.sec().id(name) { return Ok(id); }
        // Definitions written before the rename name the bootstrap role "krait".
        if name=="krait" { return Ok(10); }
        if name.is_empty() || self.replication.as_ref().map_or(false,|n|n.standby()) {
            return Err(SqlError::new("XX001","unresolved legacy owner; upgrade the primary first".to_string()));
        }
        let id=self.allocate_security()?;
        self.objects.security.roles.insert(id,roles::Role { name:name.to_string(),external:true,
            inherit:true,limit:-1,..roles::Role::default() });
        self.save_role(id)?;
        Ok(id)
    }

    /// Publish owners and restrictive legacy definer ACLs atomically with
    /// the rest of the catalog upgrade. Never allocate OIDs on a replica.
    pub(super) fn upgrade_owners(&mut self) -> Result<(),SqlError> {
        let standby=self.replication.as_ref().map_or(false,|n|n.standby());
        if !standby {
            // A SQL role created before its name was added to the users file
            // (or named by --replication-user) would otherwise inherit that
            // login, together with its creator's ADMIN edge. Refuse to start.
            for name in self.reserved.clone() {
                let id=self.legacy_identity(&name)?;
                if id!=10 && !self.sec().roles.get(&id).map_or(false,|r|r.external) {
                    return Err(SqlError::new("XX001",format!(
                        "reserved name \"{}\" belongs to a role created with SQL; rename or drop that role before adding it to the users file",name)));
                }
            }
        }
        let mut old:Vec<_>=self.tables.values().map(|t|(t.oid,"table",t.owner.clone())).collect();
        for (&id,n) in self.spaces.iter() {
            if id>=16384 || id==2200 && n.owner!="pg_database_owner" {
                old.push((id,"schema",n.owner.clone()));
            }
        }
        for (id,kind,name) in old {
            if self.sec().acls.contains_key(&id) { continue; }
            let owner=self.legacy_identity(&name)?;
            if standby { return Err(SqlError::new("XX001","upgrade owners on the primary first".to_string())); }
            self.put_acl(Acl::new(id,owner,kind))?;
        }
        // Legacy sequences carried a column link but no creator identity.
        let seqs:Vec<_>=self.objects.sequences.values().cloned().collect();
        for seq in seqs {
            if self.sec().acls.contains_key(&seq.id) { continue; }
            if standby { return Err(SqlError::new("XX001","upgrade sequences on the primary first".to_string())); }
            let owner=seq.owner.as_ref().and_then(|(key,_)|self.tables.get(key)).map_or(10,|t|self.owner_id(t.oid));
            self.put_acl(Acl::new(seq.id,owner,"sequence"))?;
        }
        let routines:Vec<_>=self.objects.functions.iter().map(|(&id,f)|(id,f.definer)).collect();
        for (id,definer) in routines {
            if self.sec().acls.contains_key(&id) { continue; }
            if standby { return Err(SqlError::new("XX001","upgrade routines on the primary first".to_string())); }
            let mut a=Acl::new(id,10,"function");
            if definer {
                a.items.retain(|g|g.to!=0);
                a.explicit=true;
            }
            self.put_acl(a)?;
        }
        if self.sec().acls.values().any(|a|!self.sec().roles.contains_key(&a.owner)) {
            return Err(SqlError::new("XX001","invalid ACL owner".to_string()));
        }
        Ok(())
    }

    pub(super) fn owner_id(&self,id:u32) -> u32 {
        if let Some(a)=self.sec().acls.get(&id) { return a.owner; }
        if id==2200 { return 6171; }
        if id<16384 { return 10; } // built-in objects
        self.tables.holder(id).filter(|t|t.oid!=id)
            .and_then(|t|self.sec().acls.get(&t.oid)).map_or(0,|a|a.owner)
    }

    /// The stored ACL of an object; databases have their own OID space.
    pub(super) fn stored_acl(&self,id:u32,kind:&str) -> Option<&Acl> {
        if kind=="database" { self.sec().db_acls.get(&id) } else { self.sec().acls.get(&id) }
    }

    pub(super) fn owner_of(&self,id:u32,kind:&str) -> u32 {
        if kind!="database" { return self.owner_id(id); }
        self.sec().databases.get(&id).map_or(0,|d|d.owner)
    }

    pub(super) fn acl(&self,id:u32,kind:&str) -> Acl {
        self.stored_acl(id,kind).cloned().unwrap_or_else(||Acl::new(id,self.owner_of(id,kind),kind))
    }

    pub(super) fn acl_value(&self,id:u32,kind:&str,col:&str) -> Result<Value,SqlError> {
        if id!=2200 && self.stored_acl(id,kind).is_none() { return Ok(Value::Null); }
        let a=self.acl(id,kind);
        if col.is_empty() && !a.explicit && id!=2200 { return Ok(Value::Null); }
        let entries=a.strings(self.sec(),col);
        if !col.is_empty() && entries.is_empty() { return Ok(Value::Null); }
        types::arrays::strings(entries.into_iter().map(Some).collect())
    }

    pub(super) fn allowed(&self,who:u32,id:u32,kind:&str,right:&str,col:&str,option:bool) -> bool {
        if !rights(kind).contains(&right) { return false; }
        if self.sec().admin(who) { return true; }
        self.granted(who,id,kind,right,col,option) || !option && self.predefined(who,id,kind,right)
    }

    /// What the predefined roles `pg_read_all_data`, `pg_write_all_data` and `pg_maintain` allow
    /// on every object. Nobody writes to the system catalogs that way.
    fn predefined(&self,who:u32,id:u32,kind:&str,right:&str) -> bool {
        let has=|role:u32| self.sec().has(who,role,"usage");
        match (kind,right) {
            ("schema","usage") => has(roles::READ_DATA) || has(roles::WRITE_DATA),
            ("table"|"column"|"sequence","select") => has(roles::READ_DATA),
            ("table"|"column","insert"|"update"|"delete") | ("sequence","update") => id>=16384 && has(roles::WRITE_DATA),
            ("table","maintain") => has(roles::MAINTAIN),
            ("function","execute") => restricted(id).map_or(false,|to| to!=0 && has(to)),
            _ => false,
        }
    }

    /// The right MAINTAIN on a relation, for the commands that need it.
    pub(super) fn require_maintain(&self,id:u32,kind:&str,name:&str) -> Result<(),SqlError> {
        if self.allowed(self.uid(),id,"table","maintain","",false) { return Ok(()); }
        Err(denied(format!("permission denied for {} {}",kind,name)))
    }

    /// `LOCK TABLE`: a right to change the table allows every mode, SELECT and INSERT the weak ones.
    pub(super) fn require_lock(&self,t:&Table,mode:u8) -> Result<(),SqlError> {
        let any=|rights:&[&str]| rights.iter().any(|r| self.allowed(self.uid(),t.oid,"table",r,"",false));
        if any(&["maintain","update","delete","truncate"]) || mode<=locks::ACCESS && any(&["select"])
            || mode<=locks::ROW_EXCLUSIVE && any(&["insert"]) { return Ok(()); }
        Err(denied(format!("permission denied for {} {}",t.kind(),t.name)))
    }

    /// The grants on the object itself and what its owner may do.
    fn granted(&self,who:u32,id:u32,kind:&str,right:&str,col:&str,option:bool) -> bool {
        if matches!(id,1260|2613|12005) { return false; }
        if let Some(a)=self.stored_acl(id,kind) { return a.permits(self.sec(),who,right,col,option); }
        if id==temporary::TEMP && kind=="schema" {
            return right=="usage" || right=="create" && self.allowed(who,self.sec().database,"database","temp","",false);
        }
        if id==SUBSCRIPTIONS && right=="select" && !option && !matches!(col,""|"subconninfo") { return true; }
        let owner=self.owner_of(id,kind);
        if id>=16384 && owner==0 { return false; }
        !option && base_public(id,kind,right) || self.sec().has(who,owner,"usage")
    }

    pub(super) fn require_owner(&self,id:u32,kind:&str,name:&str) -> Result<(),SqlError> {
        if self.sec().has(self.uid(),self.owner_of(id,kind),"usage") { return Ok(()); }
        Err(denied(format!("must be owner of {} {}",kind,name)))
    }

    pub(super) fn require(&self,id:u32,kind:&str,name:&str,right:&str) -> Result<(),SqlError> {
        if self.allowed(self.uid(),id,kind,right,"",false) { return Ok(()); }
        Err(denied(format!("permission denied for {} {}",kind,name)))
    }

    pub(super) fn table_right(&self,t:&Table,right:&str,columns:&[usize]) -> Result<(),SqlError> {
        if right=="select" && self.cleared.get() { return Ok(()); }
        self.table_right_as(self.relation_role(),t,right,columns)
    }

    pub(super) fn table_right_as(&self,who:u32,t:&Table,right:&str,columns:&[usize]) -> Result<(),SqlError> {
        if self.allowed(who,t.oid,"table",right,"",false) { return Ok(()); }
        let ok=|i:usize| t.columns.get(i).map_or(false,|c|self.allowed(who,t.oid,"table",right,&c.name,false));
        if if columns.is_empty() { (0..t.columns.len()).any(ok) } else { columns.iter().all(|&i|ok(i)) } {
            return Ok(());
        }
        Err(denied(format!("permission denied for {} {}",if system::is_view(t.oid) {"view"} else {t.kind()},t.name)))
    }

    pub(super) fn initial_acl(&mut self,id:u32,kind:&str,schema:u32,owner:u32) -> Result<(),SqlError> {
        let mut a=Acl::new(id,owner,kind);
        for ns in [0,schema] {
            if let Some(d)=self.sec().acls.values().find(|d| d.defaults && d.kind==kind && d.schema==ns && d.owner==owner) {
                if ns==0 { a.items.clear(); }
                for g in &d.items { a.add(g.by,g.to,&g.right,"",g.option); }
                a.explicit=true;
            }
        }
        if a.explicit { a.items.sort_by(|x,y|x.to.cmp(&y.to)); }
        self.put_acl(a)?;
        Ok(())
    }

    pub(super) fn remove_acl(&mut self,id:u32) -> Result<(),SqlError> {
        if let Some(a)=self.objects.security.acls.remove(&id) { self.forget_security(a.id)?; }
        let policies:Vec<_>=self.sec().policies.iter().filter(|(_,p)| p.table==id).map(|(&n,_)|n).collect();
        for n in policies { self.remove_policy(n)?; }
        let defaults:Vec<_>=self.sec().acls.values().filter(|a|a.defaults && a.schema==id).map(|a|a.id).collect();
        for n in defaults { self.objects.security.acls.remove(&n); self.forget_security(n)?; }
        Ok(())
    }

    pub(super) fn default_acl(&mut self,c:&mut Cursor) -> Result<QueryResult,SqlError> {
        c.need("privileges")?;
        let mut owner=self.uid();
        let mut schema=0;
        while matches!(c.word(0),"for"|"in") {
            if c.eat("for") {
                if !c.eat("role") { c.need("user")?; }
                owner=self.role_id(&roles::role_name(c)?)?;
                if !self.sec().has(self.uid(),owner,"usage") { return Err(denied("permission denied to change default privileges".to_string())); }
            } else {
                c.need("in")?;
                c.need("schema")?;
                schema=self.required_schema(&c.id()?)?;
            }
        }
        let revoke=c.eat("revoke");
        if !revoke { c.need("grant")?; }
        self.grant_objects(c,revoke,Some((owner,schema)))
    }

    pub(super) fn routine_oid(&self,c:&mut Cursor,kind:&str) -> Result<u32,SqlError> {
        let raw=c.object()?;
        let args=if c.word(0)=="(" {
            let mut args=c.arguments()?;
            self.resolve_arguments(&mut args,false)?;
            Some(functions_user::inputs(&args))
        } else { None };
        let ids=self.candidates(&raw)?;
        let first=raw.replace('\0',".");
        let mut found=ids.into_iter().filter(|id|self.objects.functions.get(id).map_or(false,|f|
            (kind=="routine" || f.procedure==(kind=="procedure")) &&
            args.as_ref().map_or(true,|a|*a==functions_user::inputs(&f.args))));
        let Some(id)=found.next() else {
            return match self.fixed_routine(&raw,args.as_deref()) {
                Some(id) if kind=="procedure"=>Err(SqlError::new("42809",format!("{} is not a procedure",self.reg_name(2202,id)))),
                Some(id)=>Ok(id),
                None=>Err(SqlError::new("42883",format!("{} {} does not exist",kind,first))),
            };
        };
        if found.next().is_some() { return Err(SqlError::new("42725","function name is not unique".to_string())); }
        Ok(id)
    }

    /// A built-in function by its name and, unless only one has that name, its argument types.
    fn fixed_routine(&self,raw:&str,args:Option<&[u32]>) -> Option<u32> {
        let name=match raw.split_once('\0') { Some(("pg_catalog",n))=>n,Some(_)=>return None,None=>raw };
        let mut found=system::proc_lines().filter_map(|line|{
            let mut f=line.split('|');
            let id:u32=f.next()?.parse().ok()?;
            if f.next()!=Some(name) { return None; }
            let own:Vec<u32>=f.next()?.split_whitespace().filter_map(|a|a.parse().ok()).collect();
            args.map_or(true,|a|a==own.as_slice()).then_some(id)
        });
        let id=found.next();
        if found.next().is_some() { None } else { id }
    }

    /// The type that GRANT names: one of the user's, or a built-in one.
    fn granted_type(&self,n:&QualifiedName) -> Result<u32,SqlError> {
        let e=match self.named_oid(n) { Ok(id)=>return Ok(id),Err(e)=>e };
        if n.schema.as_deref().unwrap_or("pg_catalog")!="pg_catalog" { return Err(e); }
        let Some(id)=builtin::type_named(n.name.strip_prefix('_').unwrap_or(&n.name)) else { return Err(e); };
        if n.name.starts_with('_') {
            return Err(SqlError::new("0LP01","cannot set privileges of array types".to_string())
                .with_hint("Set the privileges of the element type instead.".to_string()));
        }
        Ok(id)
    }

    pub(super) fn grant_objects(&mut self,c:&mut Cursor,revoke:bool,defaults:Option<(u32,u32)>) -> Result<QueryResult,SqlError> {
        let only=revoke && c.eat("grant");
        if only { c.need("option")?; c.need("for")?; }
        let mut requested=Vec::new();
        loop {
            let mut right=c.id()?;
            if right=="all" { c.eat("privileges"); }
            if right=="temporary" { right="temp".to_string(); }
            let cols=if c.eat("(") { let cols=names(c)?; c.need(")")?; cols } else { vec![String::new()] };
            requested.push((right,cols));
            if !c.eat(",") { break; }
        }
        c.need("on")?;
        let all=c.eat("all");
        let kind=if all || defaults.is_some() {
            match c.id()?.as_str() {
                "tables"=>"table","schemas"=>"schema","functions"|"routines"=>"function","procedures"=>"procedure",
                "sequences"=>"sequence","types"=>"type",_=>return Err(c.bad()),
            }.to_string()
        } else if c.eat("large") {
            c.need("object")?;
            "large object".to_string()
        } else if matches!(c.word(0),"table"|"function"|"procedure"|"routine"|"schema"|"database"|"sequence"|"type"|"domain") {
            c.id()?
        } else { "table".to_string() };
        let kind=if kind=="domain" { "type" } else { kind.as_str() };
        let mut ids=Vec::new();
        if let Some((owner,schema))=defaults {
            let id=match self.sec().acls.values().find(|a|a.defaults && a.schema==schema && a.owner==owner && a.kind==kind) {
                Some(a)=>a.id,None=>self.allocate_security()?,
            };
            ids.push((id,kind));
        } else if all {
            c.need("in")?;
            c.need("schema")?;
            for n in names(c)? {
                let schema=self.required_schema(&n)?;
                self.require(schema,"schema",&n,"usage")?;
                if kind=="sequence" { ids.extend(self.objects.sequences.values().filter(|s|s.schema==schema).map(|s|(s.id,kind))); }
                if kind=="table" { ids.extend(self.tables.values().filter(|t|t.schema==schema).map(|t|(t.oid,kind))); }
                if matches!(kind,"function"|"procedure") {
                    ids.extend(self.objects.functions.iter().filter(|(_,f)|f.schema==schema && f.procedure==(kind=="procedure")).map(|(&id,_)|(id,kind)));
                }
            }
        } else {
            loop {
                let mut kind=kind;
                let id=match kind {
                    "large object"=>c.large_object_id()?,
                    "database"=>{
                        let n=c.id()?;
                        self.database_id(&n)?
                    }
                    "schema"=>self.required_schema(&c.id()?)?,
                    "function"|"procedure"|"routine"=>self.routine_oid(c,kind)?,
                    "type"=>self.granted_type(&qualified(c)?)?,
                    "sequence"=>{
                        let n=qualified(c)?;
                        self.known_schema(&n)?;
                        let schema=self.resolve_schema(&n);
                        if schema!=0 { self.require(schema,"schema",self.space_name(schema),"usage")?; }
                        self.objects.sequences.get(&namespace::key(schema,&n.name)).ok_or_else(||
                            SqlError::new("42P01",format!("relation \"{}\" does not exist",n.name)))?.id
                    }
                    "table"=>{
                        let n=qualified(c)?;
                        match self.objects.sequences.get(&namespace::key(self.resolve_schema(&n),&n.name)) {
                            Some(s) if self.ddl_table(&n).is_err()=>{ kind="sequence"; s.id }
                            _=>self.ddl_table(&n)?.oid,
                        }
                    }
                    _=>return Err(SqlError::new("0A000",format!("{} grants require a catalog object",kind))),
                };
                ids.push((id,kind));
                if !c.eat(",") { break; }
            }
        }
        c.need(if revoke {"from"} else {"to"})?;
        let recipients=roles::grantees(c)?;
        let option=c.eat("with");
        if option { c.need("grant")?; c.need("option")?; }
        let who=self.granted_by(c)?;
        let cascade=c.eat("cascade");
        if !cascade { c.eat("restrict"); }
        for (id,kind) in ids {
            let mut a=if let Some((owner,schema))=defaults {
                self.sec().acls.get(&id).cloned().unwrap_or_else(||{
                    let mut a=Acl::new(id,owner,kind);
                    a.defaults=true; a.schema=schema; a.id=id;
                    if schema!=0 { a.items.clear(); }
                    a
                })
            } else if kind=="large object" { self.large_acl(id)? } else { self.acl(id,kind) };
            if a.owner==0 { return Err(denied("assign an owner before granting privileges".to_string())); }
            let by=if self.sec().has(who,a.owner,"usage") { a.owner } else { who };
            let fixed=defaults.is_none() && id<16384 && matches!(kind,"function"|"routine"|"type");
            if fixed && by==a.owner {
                return Err(SqlError::new("0A000",format!("changing privileges of a built-in {} is not supported",if kind=="type" {"type"} else {"function"})));
            }
            for (col,wanted,every) in self.levels(id,kind,&requested,revoke,by==a.owner)? {
                let given=self.passable(&a,(who,by),(id,kind),&col,(&wanted,every),revoke)?;
                for n in &recipients {
                    let to=self.grantee(n)?;
                    if to==0 && option { return Err(SqlError::new("0LP01","grant options can only be granted to roles".to_string())); }
                    for &right in &given {
                        if !revoke { a.add(by,to,right,&col,option); continue; }
                        for g in &mut a.items {
                            if g.by==by && g.to==to && g.right==right && g.column==col {
                                g.option=false;
                                if !only { g.right.clear(); }
                            }
                        }
                    }
                    a.items.retain(|g|!g.right.is_empty());
                }
                if col.is_empty() { a.explicit=true; }
            }
            // Only the warnings: nobody else may pass on these rights.
            if fixed { continue; }
            if revoke { a.prune(self.sec(),cascade)?; }
            if a.defaults && a.schema!=0 && a.items.is_empty() { self.remove_acl(id)?; }
            else if kind=="large object" { self.put_large_acl(&a)?; }
            else { self.put_acl(a)?; }
        }
        Ok(QueryResult::command(if defaults.is_some() {"ALTER DEFAULT PRIVILEGES"} else if revoke {"REVOKE"} else {"GRANT"}.to_string()))
    }
}

/// One GRANT or REVOKE on a column, or on the object if the name is empty: the rights named, and
/// whether they are all that there are.
type Level=(String,Vec<&'static str>,bool);

impl Engine {
    /// The rights that a statement names, the object's own first, then its columns' in their order.
    fn levels(&self,id:u32,kind:&str,requested:&[(String,Vec<String>)],revoke:bool,owner:bool) -> Result<Vec<Level>,SqlError> {
        let table=self.tables.values().find(|t|t.oid==id && kind=="table");
        let mut found:Vec<Level>=Vec::new();
        for (p,cols) in requested {
            for col in cols {
                if !col.is_empty() && table.map_or(true,|t|t.column_index(col).is_none()) {
                    return Err(SqlError::new("42703",format!("column \"{}\" of relation \"{}\" does not exist",col,self.bare_name(id,kind))));
                }
                let available=rights(if col.is_empty() {kind} else {"column"});
                if p!="all" && !available.contains(&p.as_str()) {
                    return Err(SqlError::new("0LP01",format!("invalid privilege type {} for {}",p.to_ascii_uppercase(),if col.is_empty() {kind} else {"column"})));
                }
                for &right in available {
                    if p=="all" || p==right { note(&mut found,col,right); }
                }
            }
        }
        if let Some(t)=table {
            // Revoking a right on a table revokes it on every column.
            let whole:Vec<_>=found.iter().filter(|l|revoke && l.0.is_empty()).flat_map(|l|l.1.iter().copied())
                .filter(|r|rights("column").contains(r)).collect();
            let hidden:&[&str]=if owner || t.view.as_ref().map_or(false,|v|!v.materialized) { &[] } else { &["tableoid","cmax","xmax","cmin","xmin","ctid"] };
            for &right in &whole {
                for name in hidden.iter().copied().chain(t.columns.iter().map(|c|c.name.as_str())) { note(&mut found,name,right); }
            }
            let place=|name:&str| t.column_index(name).map_or(0,|i|i.saturating_add(1));
            // The sort is stable: system columns stay in the order above.
            found.sort_by_key(|l|(!l.0.is_empty(),place(&l.0)));
        }
        for l in &mut found {
            l.2=if l.0.is_empty() { requested.iter().any(|(p,cols)|p=="all" && cols.iter().any(|c|c.is_empty())) } else { l.1.len()==rights("column").len() };
        }
        Ok(found)
    }

    /// The rights among those wanted that `by` may pass on. As in PostgreSQL, whoever may pass on
    /// none or not all of them is warned, and refused only without any right to the object.
    fn passable(&self,a:&Acl,(who,by):(u32,u32),(id,kind):(u32,&str),col:&str,(wanted,every):(&[&'static str],bool),revoke:bool) -> Result<Vec<&'static str>,SqlError> {
        if by==a.owner { return Ok(wanted.to_vec()); }
        let given:Vec<_>=wanted.iter().copied().filter(|r|a.permits(self.sec(),by,r,col,true)).collect();
        let place=if col.is_empty() { String::new() } else { format!("column \"{}\" of relation ",col) };
        let name=self.bare_name(id,kind);
        let any=|r:&&str| a.permits(self.sec(),who,r,col,false) || self.predefined(who,id,kind,r);
        if given.is_empty() && !rights(kind).iter().any(any) {
            let kind=if kind=="procedure" { "function" } else { kind };
            return Err(denied(if col.is_empty() { format!("permission denied for {} {}",kind,name) }
                else { format!("permission denied for {}\"{}\"",place,name) }));
        }
        let how=if given.is_empty() { "no" } else if every || given.len()==wanted.len() { return Ok(given); } else { "not all" };
        let (code,done)=if revoke { ("01006","could be revoked") } else { ("01007","were granted") };
        self.warn(SqlError::new(code,format!("{} privileges {} for {}\"{}\"",how,done,place,name)));
        Ok(given)
    }

    /// The name of an object without its schema or arguments.
    fn bare_name(&self,id:u32,kind:&str) -> String {
        match kind {
            "large object" => format!("large object {}",id),
            "database" => self.sec().databases.get(&id).map(|d|d.name.clone()).unwrap_or_default(),
            "table" => self.tables.values().find(|t|t.oid==id).map(|t|t.name.clone()).unwrap_or_default(),
            "sequence" => self.objects.sequences.values().find(|s|s.id==id).map(|s|s.name.clone()).unwrap_or_default(),
            "function"|"procedure"|"routine" => match self.objects.functions.get(&id) {
                Some(f)=>f.name.clone(),
                None=>self.reg_name(24,id),
            },
            "type"|"domain" => match self.objects.types.get(&id) {
                Some(t)=>t.name.clone(),
                None=>builtin::pg_type_name(id).unwrap_or_else(||self.object_name(id)),
            },
            _ => self.object_name(id),
        }
    }
}

fn note(found:&mut Vec<Level>,col:&str,right:&'static str) {
    match found.iter_mut().find(|l|l.0==col) {
        Some(l)=>if !l.1.contains(&right) { l.1.push(right); },
        None=>found.push((col.to_string(),vec![right],false)),
    }
}

impl Engine {
    /// Not for databases, whose OIDs may coincide with others.
    pub(super) fn object_name(&self,id:u32) -> String {
        if let Some(n)=self.spaces.get(&id) { return n.name.clone(); }
        if let Some(t)=self.objects.types.get(&id) { return t.name.clone(); }
        if let Some(f)=self.objects.functions.get(&id) {
            return self.signature(&self.reg_name(24,id),&f.args);
        }
        if let Some(s)=self.objects.extended.values().find(|s|s.oid==id) { return self.statistics_label(s); }
        self.reg_name(2205,id)
    }

    fn owned_objects(&self,owner:u32) -> Vec<(u32,String)> {
        let mut v=Vec::new();
        for t in self.tables.values() {
            if self.owner_id(t.oid)==owner { v.push((t.oid,"table".to_string())); }
        }
        for s in self.objects.sequences.values() {
            if self.owner_id(s.id)==owner && s.owner.is_none() { v.push((s.id,"sequence".to_string())); }
        }
        for (&id,f) in &self.objects.functions {
            if self.owner_id(id)==owner { v.push((id,if f.procedure {"procedure"} else {"function"}.to_string())); }
        }
        for &id in self.objects.types.keys() {
            if self.owner_id(id)==owner { v.push((id,"type".to_string())); }
        }
        for s in self.objects.extended.values() {
            if s.owner==owner { v.push((s.oid,"statistics object".to_string())); }
        }
        for (&id,_) in self.spaces.iter() {
            if !matches!(id,11|99|13317) && self.owner_id(id)==owner { v.push((id,"schema".to_string())); }
        }
        v
    }

    pub(super) fn dependencies(&self,owner:u32) -> Vec<String> {
        let mut v=self.owned_objects(owner).into_iter().map(|(id,k)|(id,format!("owner of {} {}",k,self.object_name(id)))).collect::<Vec<_>>();
        for a in self.sec().db_acls.values() {
            if a.owner!=owner && a.items.iter().any(|g|g.by==owner || g.to==owner) {
                let name=self.sec().databases.get(&a.object).map_or("",|d|d.name.as_str());
                v.push((a.id,format!("privileges for database {}",name)));
            }
        }
        for a in self.sec().acls.values() {
            if a.defaults && (a.owner==owner || a.items.iter().any(|g|g.to==owner)) {
                v.push((a.id,format!("default privileges on new {}s belonging to role {}",a.kind,self.sec().name(a.owner))));
            } else if a.owner!=owner && a.items.iter().any(|g|g.by==owner || g.to==owner) {
                v.push((a.id,format!("privileges for {} {}",a.kind,self.object_name(a.object))));
            }
        }
        for (&id,d) in &self.sec().databases {
            if d.owner==owner { v.push((id,format!("owner of database {}",d.name))); }
        }
        for (&id,p) in &self.sec().policies {
            if p.roles.contains(&owner) { v.push((id,format!("target of policy {} on table {}",p.name,self.object_name(p.table)))); }
        }
        v.extend(self.large_dependencies(owner));
        v.extend(self.event_trigger_dependencies(owner));
        v.sort_by(|a,b|a.0.cmp(&b.0));
        v.into_iter().map(|(_,label)|label).collect()
    }

    pub(super) fn rename_owner(&mut self,old:u32,new:&str) -> Result<(),SqlError> {
        // Keep v5 display strings current. They never authorize an operation.
        let owned:BTreeSet<_>=self.owned_objects(old).into_iter().map(|(id,_)|id).collect();
        let tx=self.batch.get_mut().as_mut().ok_or_else(no_transaction)?;
        for t in self.tables.values_mut() {
            if owned.contains(&t.oid) { t.owner=new.to_string(); t.save(tx)?; }
        }
        for (&id,n) in self.spaces.iter_mut() {
            if owned.contains(&id) { n.owner=new.to_string(); n.save(tx,id)?; }
        }
        Ok(())
    }

    pub(super) fn change_owner(&mut self,id:u32,kind:&str,name:&str,role:&str,schema:u32) -> Result<(),SqlError> {
        self.require_owner(id,kind,name)?;
        let new=self.role_id(role)?;
        if new==self.owner_id(id) { return Ok(()); }
        if !self.sec().has(self.uid(),new,"set") { return Err(denied(format!("must be able to SET ROLE \"{}\"",role))); }
        // Schema 0: a schema itself, which needs CREATE on the database.
        if !self.superuser() && schema==0 && !self.allowed(new,self.sec().database,"database","create","",false) {
            return Err(denied(format!("permission denied for database {}",self.settings.database)));
        }
        if !self.superuser() && schema!=0 && !self.allowed(new,schema,"schema","create","",false) {
            return Err(denied(format!("permission denied for schema {}",self.space_name(schema))));
        }
        if let Some((table,_)) = self.objects.sequences.values().find(|s|kind=="sequence" && s.id==id).and_then(|s|s.owner.as_ref()) {
            let table = self.tables.get(table).map(|t| t.name.clone()).unwrap_or_default();
            return Err(SqlError::new("0A000",format!("cannot change owner of sequence \"{}\"",name))
                .with_detail(format!("Sequence \"{}\" is linked to table \"{}\".",name,table)));
        }
        self.transfer(id,kind,new)
    }

    fn transfer(&mut self,id:u32,kind:&str,new:u32) -> Result<(),SqlError> {
        if let Some(t)=self.tables.of(id) {
            for seq in self.owned_sequences(&t.key(),None) {
                self.transfer_acl(seq.id,"sequence",new)?;
            }
        }
        self.transfer_acl(id,kind,new)
    }

    fn transfer_acl(&mut self,id:u32,kind:&str,new:u32) -> Result<(),SqlError> {
        let owner=self.sec().name(new).to_string();
        let mut a=self.acl(id,kind);
        if a.owner==0 {
            // A legacy named type has no recorded owner. An explicit
            // administrator transfer grants only the new owner's rights.
            a=Acl::new(id,new,kind);
            a.items.retain(|g|g.to!=0);
            a.explicit=true;
        }
        for g in &mut a.items {
            if g.to==a.owner { g.to=new; }
            if g.by==a.owner { g.by=new; }
        }
        a.owner=new;
        let tx=self.batch.get_mut().as_mut().ok_or_else(no_transaction)?;
        if let Some(t)=self.tables.values_mut().find(|t|t.oid==id) {
            t.owner=owner; t.save(tx)?;
        } else if let Some(n)=self.spaces.get_mut(&id) {
            n.owner=owner; n.save(tx,id)?;
        }
        self.put_acl(a)?;
        Ok(())
    }

    pub(super) fn owned(&mut self,c:&mut Cursor,drop:bool) -> Result<QueryResult,SqlError> {
        c.need("by")?;
        let roles=roles::role_names(c)?;
        let new=if drop { 0 } else { c.need("to")?; self.role_id(&roles::role_name(c)?)? };
        let cascade=c.eat("cascade");
        if !cascade { c.eat("restrict"); }
        let mut result=QueryResult::command(if drop {"DROP OWNED"} else {"REASSIGN OWNED"}.to_string());
        for name in roles {
            let old=self.role_id(&name)?;
            if !self.sec().has(self.uid(),old,"usage") || new!=0 && !self.sec().has(self.uid(),new,"usage") {
                return Err(denied("permission denied to reassign objects".to_string()));
            }
            let mut owned=self.owned_objects(old);
            if drop { self.drop_owned_dependents(&owned,cascade,&mut result)?; }
            self.large_owned(old,new)?;
            self.event_triggers_owned(old,new)?;
            // Drop views before their inputs, including chains whose OID
            // order changed after CREATE OR REPLACE.
            while !owned.is_empty() {
                let pos=owned.iter().position(|(id,_)| !owned.iter().any(|(other,_)|
                    self.tables.values().any(|t|t.oid==*other && t.view.as_ref().map_or(false,|v|v.dependencies.contains(id)))
                    // A type goes after its own typed tables.
                    || self.tables_of_types(&[*id]).iter().any(|(table,_)| table==other)))
                    .ok_or_else(no_transaction)?;
                let (id,kind)=owned.remove(pos);
                if !drop { self.transfer(id,&kind,new)?; continue; }
                if kind=="schema" { self.drop_schema(&[self.space_name(id).to_string()],false,cascade)?; }
                else if kind=="table" {
                    let Some(t)=self.tables.of(id) else { continue; };
                    let kind=t.kind();
                    let n=QualifiedName { name:t.name.clone(),schema:Some(self.space_name(t.schema).to_string()),position:0 };
                    self.drop_relations(&DropTable { names:vec![n],if_exists:false,cascade },kind)?;
                } else if kind=="sequence" {
                    if let Some(s)=self.objects.sequences.values().find(|s|s.id==id).cloned() { s.remove(self)?; }
                } else if kind=="type" {
                    let t=self.objects.types.get(&id).ok_or_else(no_transaction)?;
                    let n=QualifiedName { name:t.name.clone(),schema:Some(self.space_name(t.schema).to_string()),position:0 };
                    self.drop_type(&DropTable { names:vec![n],if_exists:false,cascade },false)?;
                } else { self.delete_function(id)?; }
            }
            if !drop { continue; }
            let shared:Vec<_>=self.sec().db_acls.values().cloned().collect();
            for mut a in self.sec().acls.values().cloned().chain(shared).collect::<Vec<_>>() {
                if a.defaults && a.owner==old { self.remove_acl(a.id)?; continue; }
                let before=a.items.len();
                a.items.retain(|g| g.to!=old && g.by!=old);
                if before!=a.items.len() { a.prune(self.sec(),true)?; self.put_acl(a)?; }
            }
            for (id,mut p) in self.sec().policies.clone() {
                if !p.roles.contains(&old) { continue; }
                p.roles.retain(|&r|r!=old);
                if p.roles.is_empty() { self.remove_policy(id)?; }
                else { self.put_policy(id,p)?; }
            }
        }
        Ok(result)
    }

    /// Report what outside `owned` depends on the sequences being dropped,
    /// and remove every dependent: inside `owned` the order doesn't matter.
    fn drop_owned_dependents(&mut self,owned:&[(u32,String)],cascade:bool,result:&mut QueryResult) -> Result<(),SqlError> {
        let mut gone=sequence::Gone::default();
        gone.objects.extend(owned.iter().map(|(id,_)|*id));
        let seqs:Vec<u32>=self.objects.sequences.values().filter(|s|gone.objects.contains(&s.id) ||
            s.owner.as_ref().and_then(|(table,_)|self.tables.get(table)).map_or(false,|t|gone.objects.contains(&t.oid)))
            .map(|s|s.id).collect();
        let root=match owned {
            [(id,kind)] if kind=="sequence" => Some(format!("sequence {}",self.reg_name(2205,*id))),
            _ => None,
        };
        let mut found=views::Cascade::default();
        for f in self.dependents_of(&seqs,&gone)? { found.add(f.label,&f.on); }
        found.finish(cascade,root.as_deref(),result)?;
        let dependents=self.dependents_of(&seqs,&sequence::Gone::default())?;
        self.remove_dependents(dependents)
    }
}

/// Expand individual aclitems in PostgreSQL's privilege bit order.
pub(super) fn explode(db:&Engine,a:&types::Array<Value>) -> Result<Vec<Row>,SqlError> {
    let bad=||SqlError::new("22P02","invalid aclitem".to_string());
    let mut out=Vec::new();
    for item in a.unnest().flatten() {
        let raw=format_text(item).ok_or_else(bad)?;
        let (to,rest)=raw.split_once('=').ok_or_else(bad)?;
        let (letters,by)=rest.split_once('/').ok_or_else(bad)?;
        let oid=|s:&str|Value::Int8(i64::from(db.sec().id(s.trim_matches('"')).unwrap_or(0)));
        let mut chars=letters.chars().peekable();
        while let Some(ch)=chars.next() {
            let option=chars.peek()==Some(&'*');
            if option { chars.next(); }
            let right=["table","database","function","schema"].iter().flat_map(|k|rights(k).iter())
                .find(|r|code(r)==ch.to_string()).ok_or_else(bad)?;
            out.push(vec![oid(by),oid(to),Value::Text(right.to_ascii_uppercase()),Value::Bool(option)]);
        }
    }
    Ok(out)
}
