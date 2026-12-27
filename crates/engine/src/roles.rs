//! Security identifiers are stable through renames. A session remembers the
//! original login separately from session authorization and the effective role.
use super::*;
use plpgsql::Cursor;
use sql::lexer::TokenKind;

#[derive(Clone,Default)]
pub(super) struct Role {
    pub name: String,
    pub login: bool,
    pub external: bool,
    pub admin: bool,
    pub createdb: bool,
    pub createrole: bool,
    pub inherit: bool,
    pub replication: bool,
    pub bypass: bool,
    pub limit: i32,
    pub until: String,
    pub password: String,
    pub config: BTreeMap<String,String>,
}

#[derive(Clone,Default,PartialEq)]
pub(super) struct Member {
    pub role: u32,
    pub member: u32,
    pub grantor: u32,
    pub admin: bool,
    pub inherit: bool,
    pub set: bool,
}

/// A cluster-wide database entry, keyed by OID in `Security::databases`.
#[derive(Clone,Default)]
pub(super) struct Database {
    /// Shared catalog key. Equal to the OID except for the upgraded `rattledb`
    /// (OID 16384, which the w15 allocator may have given to a role); 0 = OID.
    pub key: u32,
    pub name: String,
    pub owner: u32,
    pub encoding: String,
    pub collate: String,
    pub ctype: String,
    /// `c` (libc) or `b` (builtin).
    pub provider: String,
    pub locale: String,
    pub template: bool,
    pub allow: bool,
    pub limit: i32,
}

/// Settings applied at login: database 0 means every database, role 0
/// every role (`pg_db_role_setting`).
#[derive(Clone,Default)]
pub(super) struct DbSetting {
    pub database: u32,
    pub role: u32,
    /// In the order first set, as PostgreSQL keeps `setconfig`.
    pub config: Vec<(String,String)>,
}

#[derive(Clone)]
pub(super) struct Security {
    pub roles: BTreeMap<u32,Role>,
    pub members: BTreeMap<u32,Member>,
    pub acls: BTreeMap<u32,grants::Acl>,
    /// Database ACLs by database OID. Database and relation OIDs may
    /// coincide (the upgraded `rattledb` is 16384), so they are kept apart.
    pub db_acls: BTreeMap<u32,grants::Acl>,
    pub policies: BTreeMap<u32,policies::Policy>,
    pub databases: BTreeMap<u32,Database>,
    pub db_settings: BTreeMap<u32,DbSetting>,
    /// The database these definitions were loaded for.
    pub database: u32,
    /// Its owner, an implicit member of pg_database_owner.
    pub owner: u32,
}

impl Default for Security {
    fn default() -> Self {
        let mut roles = BTreeMap::new();
        roles.insert(10,Role { name:"rattledb".to_string(),admin:true,login:true,createdb:true,
            createrole:true,inherit:true,replication:true,bypass:true,limit:-1,..Role::default() });
        for (oid, name) in PREDEFINED {
            roles.insert(oid, Role { name: name.to_string(), inherit: true, limit: -1, ..Role::default() });
        }
        let mut members = BTreeMap::new();
        for (oid, role) in MONITOR {
            members.insert(oid, Member { role, member: 3373, grantor: 10, admin: false, inherit: true, set: true });
        }
        Self { roles,members,acls:BTreeMap::new(),db_acls:BTreeMap::new(),policies:BTreeMap::new(),
            databases:BTreeMap::new(),db_settings:BTreeMap::new(),database:store::DEFAULT_SPACE,owner:10 }
    }
}

pub(super) const CHECKPOINT: u32 = 4544;
pub(super) const DATABASE_OWNER: u32 = 6171;
pub(super) const READ_DATA: u32 = 6181;
pub(super) const WRITE_DATA: u32 = 6182;
pub(super) const MAINTAIN: u32 = 6337;
const READ_SETTINGS: u32 = 3374;

/// PostgreSQL's predefined roles, with its OIDs. They exist in every cluster and can't be
/// altered or dropped.
const PREDEFINED: [(u32,&str);15] = [
    (3373,"pg_monitor"),(READ_SETTINGS,"pg_read_all_settings"),(3375,"pg_read_all_stats"),(3377,"pg_stat_scan_tables"),
    (4200,"pg_signal_backend"),(CHECKPOINT,"pg_checkpoint"),(4550,"pg_use_reserved_connections"),
    (4569,"pg_read_server_files"),(4570,"pg_write_server_files"),(4571,"pg_execute_server_program"),
    (DATABASE_OWNER,"pg_database_owner"),(READ_DATA,"pg_read_all_data"),(WRITE_DATA,"pg_write_all_data"),
    (6304,"pg_create_subscription"),(MAINTAIN,"pg_maintain")];

/// The memberships every cluster starts with: what `pg_monitor` is a member of. One that was
/// taken away has a record of its own that says so.
const MONITOR: [(u32,u32);3] = [(10226,READ_SETTINGS),(10227,3375),(10228,3377)];

/// Whether this is the OID of a membership that every cluster starts with.
pub(super) fn starting(id: u32) -> bool { MONITOR.iter().any(|(m,_)| *m == id) }

/// What `GRANT` or `REVOKE` of a membership asks for.
#[derive(Default)]
struct Membership {
    revoke: bool,
    /// The single option that `REVOKE … OPTION FOR` takes away.
    option: String,
    options: BTreeMap<String,bool>,
    /// The role named by `GRANTED BY`.
    by: Option<u32>,
    cascade: bool,
}

fn reserved(name: &str) -> SqlError { SqlError::new("42939",format!("role name \"{}\" is reserved",name)) }
fn redundant(at: usize) -> SqlError { SqlError::at("42601","conflicting or redundant options".to_string(),at) }
pub(super) fn denied(message: String) -> SqlError { SqlError::new("42501",message) }
pub(super) fn missing(name: &str) -> SqlError { SqlError::new("42704",format!("role \"{}\" does not exist",name)) }

impl Security {
    pub fn id(&self,name: &str) -> Option<u32> {
        self.roles.iter().find_map(|(&id,r)| if r.name == name { Some(id) } else { None })
    }

    pub fn name(&self,id: u32) -> &str {
        if id == 0 { return "PUBLIC"; }
        self.roles.get(&id).map_or("",|r| &r.name)
    }

    pub fn admin(&self,id: u32) -> bool { self.roles.get(&id).map_or(false,|r| r.admin) }

    /// Tells a session what the role it now acts as may do with parameters.
    pub(super) fn mark(&self,s: &mut Settings,id: u32) {
        s.is_superuser = self.admin(id);
        s.reads_settings = self.has(id,READ_SETTINGS,"usage");
    }

    /// Traverse only permitted edges. Membership and SET do not imply
    /// inheritance. Superuser bypass is never used for cycle or HBA checks.
    pub fn reaches(&self,from: u32,to: u32,mode: &str) -> bool {
        let mut seen = BTreeSet::new();
        let mut todo = vec![from];
        while let Some(id) = todo.pop() {
            if id == to { return true; }
            if !seen.insert(id) { continue; }
            if id == self.owner { todo.push(DATABASE_OWNER); }
            for m in self.members.values() {
                if m.member == id && match mode { "set" => m.set,"usage" => m.inherit,_ => true } {
                    todo.push(m.role);
                }
            }
        }
        false
    }

    pub fn has(&self,from: u32,to: u32,mode: &str) -> bool {
        self.admin(from) || if mode == "admin" {
            self.members.values().any(|m| m.admin && m.role == to && self.reaches(from,m.member,"set"))
        } else { self.reaches(from,to,mode) }
    }
}

/// A copy of committed admission metadata. Never hold the writer while
/// waiting for a password exchange or publish an uncommitted verifier.
pub struct Admission {
    pub oid: u32,
    pub login: bool,
    pub external: bool,
    pub admin: bool,
    /// Whether it may see every parameter.
    settings: bool,
    pub replication: bool,
    pub connect: bool,
    pub limit: i32,
    pub groups: Vec<String>,
    pub verifier: Option<auth::Verifier>,
    pub expired: bool,
    config: BTreeMap<String,String>,
    /// The requested database, if it exists.
    pub database: Option<DatabaseTarget>,
}

/// What login needs to know about the requested database.
pub struct DatabaseTarget {
    pub oid: u32,
    pub allow: bool,
    pub limit: i32,
    /// The settings of every role and then of the database, a later one winning; the role's
    /// settings in this database.
    general: Vec<(String,String)>,
    specific: Vec<(String,String)>,
}

impl Admission {
    pub fn configure(&self,settings: &mut Settings,name: &str) -> Result<Vec<SqlError>,SqlError> {
        settings.is_superuser=self.admin;
        settings.reads_settings=self.settings;
        settings.login = name.to_string();
        settings.session = name.to_string();
        settings.user = name.to_string();
        settings.identities = [self.oid;3];
        // PostgreSQL precedence: startup packet (applied by the caller
        // afterwards), role in database, role, database, every role,
        // configuration. Each becomes the value RESET returns to.
        let none = Vec::new();
        let (general,specific) = self.database.as_ref().map_or((&none,&none),|t| (&t.general,&t.specific));
        // A stored value that no longer holds is passed over with a warning: it can't lock the
        // role out.
        let mut warnings = Vec::new();
        let mut set = |k: &str,v: &str| if let Err(e) = settings.set_default(k,v,true) { warnings.push(e); };
        for (k,v) in general { set(k,v); }
        for (k,v) in &self.config { set(k,v); }
        for (k,v) in specific { set(k,v); }
        Ok(warnings)
    }
}

impl Schema {
    pub fn admission(&self,user: &str,database: &str) -> Result<Admission,SqlError> {
        let s = &self.0.objects.security;
        // The legacy replication login is an alias for the bootstrap OID.
        let oid = if user == "postgres" { 10 } else { s.id(user).unwrap_or(0) };
        let empty = Role { limit:-1,..Role::default() };
        let r = s.roles.get(&oid).unwrap_or(&empty);
        let expired = if r.until.is_empty() { false } else {
            let clock = Settings::new("").clock()?;
            let until = types::parse_in(Type::Timestamptz,&r.until,clock)?;
            types::compare(&until,&types::parse_in(Type::Timestamptz,"now",clock)?)? != Some(Ordering::Greater)
        };
        let target = s.databases.iter().find(|(_,d)| d.name == database).map(|(&id,d)| {
            let config = |db: u32,role: u32| s.db_settings.values().find(|x| x.database==db && x.role==role)
                .map_or_else(Vec::new,|x| x.config.clone());
            let mut general = config(0,0);
            general.extend(config(id,0));
            DatabaseTarget { oid:id,allow:d.allow,limit:d.limit,general,specific:config(id,oid) }
        });
        Ok(Admission { oid,login:r.login,external:r.external,admin:r.admin,settings:s.has(oid,READ_SETTINGS,"usage"),replication:r.replication,limit:r.limit,expired,
            connect:target.as_ref().map_or(false,|t| self.0.allowed(oid,t.oid,"database","connect","",false)),
            database:target,
            config:r.config.clone(),verifier:auth::Verifier::parse(&r.password),
            groups:s.roles.iter().filter(|(id,_)| s.reaches(oid,**id,"member")).map(|(_,r)| r.name.clone()).collect() })
    }
}

pub(super) fn names(c: &mut Cursor) -> Result<Vec<String>,SqlError> {
    let mut v = vec![c.id()?];
    while c.eat(",") { v.push(c.id()?); }
    Ok(v)
}

/// A role where a statement names one: not a reserved word unless it is quoted, but the words
/// for the current roles, and never `none`.
pub(super) fn role_name(c: &mut Cursor) -> Result<String,SqlError> {
    let w = c.word(0);
    if sql::is_reserved(w) && !matches!(w,"current_user"|"current_role"|"session_user") { return Err(c.bad()); }
    let place = c.at(c.i);
    let name = c.id()?;
    if name == "none" { return Err(reserved(&name).or_at(place)); }
    Ok(name)
}

pub(super) fn role_names(c: &mut Cursor) -> Result<Vec<String>,SqlError> {
    let mut v = vec![role_name(c)?];
    while c.eat(",") { v.push(role_name(c)?); }
    Ok(v)
}

/// Who gets or loses a privilege: roles, each maybe behind the word `GROUP`, which says nothing.
pub(super) fn grantees(c: &mut Cursor) -> Result<Vec<String>,SqlError> {
    let mut v = Vec::new();
    loop {
        c.eat("group");
        v.push(role_name(c)?);
        if !c.eat(",") { return Ok(v); }
    }
}

pub(super) fn qualified(c: &mut Cursor) -> Result<QualifiedName,SqlError> {
    let position = c.at(c.i);
    let mut name = c.id()?;
    let schema = if c.eat(".") { Some(std::mem::replace(&mut name,c.id()?)) } else { None };
    Ok(QualifiedName { name,schema,position })
}

impl Engine {
    pub(super) fn sec(&self) -> &Security { &self.objects.security }
    pub(super) fn uid(&self) -> u32 { let [_,_,id] = self.settings.identities; id }
    pub(super) fn superuser(&self) -> bool { self.sec().admin(self.uid()) }

    pub(super) fn role_id(&self,name: &str) -> Result<u32,SqlError> {
        let [_,session,user] = self.settings.identities;
        match name {
            "current_user"|"current_role" => Ok(user),
            "session_user" => Ok(session),
            _ => self.sec().id(name).ok_or_else(|| missing(name)),
        }
    }

    pub(super) fn grantee(&self,name: &str) -> Result<u32,SqlError> {
        if name == "public" { Ok(0) } else { self.role_id(name) }
    }

    pub(super) fn allocate_security(&mut self) -> Result<u32,SqlError> {
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.catalog_oid()
    }

    pub(super) fn forget_security(&mut self,id: u32) -> Result<(),SqlError> {
        let tx = self.batch.get_mut().as_mut().ok_or_else(no_transaction)?;
        if tx.temp.contains(id) { return tx.temp.remove(id); }
        tx.catalog_delete(id)
    }

    pub(super) fn security_command(&mut self,c: &mut Cursor) -> Result<Option<QueryResult>,SqlError> {
        let verb = c.word(0).to_string();
        let kind = c.word(1).to_string();
        if kind=="database" && matches!(verb.as_str(),"create"|"alter"|"drop") {
            c.bump(); c.bump();
            return self.database_command(c,&verb).map(Some);
        }
        let row = kind=="table" && (2..9).any(|i| c.word(i)=="row" && c.word(i+1)=="level");
        if !matches!(verb.as_str(),"grant"|"revoke"|"reassign") && !row &&
            !(verb=="alter" && kind=="large") &&
            !matches!(kind.as_str(),"role"|"group"|"user"|"owned"|"default"|"policy") { return Ok(None); }
        let object = if kind=="large" { " OBJECT" } else { "" };
        self.check_write(&format!("{} {}{}",verb.to_ascii_uppercase(),kind.to_ascii_uppercase(),object))?;
        c.bump();
        if matches!(verb.as_str(),"grant"|"revoke") {
            let revoke = verb=="revoke";
            let object = (0..c.src.len()).take_while(|&i| !matches!(c.word(i),""|"to"|"from")).any(|i| c.word(i)=="on");
            return if object { self.grant_objects(c,revoke,None) } else { self.membership(c,revoke) }.map(Some);
        }
        c.bump();
        let result = match kind.as_str() {
            "large" => self.alter_large_object(c)?,
            "table"|"policy" => self.policy_command(c,&verb,row)?,
            "default" if verb=="alter" => self.default_acl(c)?,
            "owned" if matches!(verb.as_str(),"reassign"|"drop") => self.owned(c,verb=="drop")?,
            "role"|"user"|"group" if verb=="drop" => self.drop_roles(c)?,
            "role"|"user"|"group" if matches!(verb.as_str(),"create"|"alter") => self.edit_role(c,verb=="create",&kind)?,
            _ => return Err(c.bad()),
        };
        Ok(Some(result))
    }

    /// `RESET SESSION AUTHORIZATION`: back to the login role, which also
    /// ends any `SET ROLE`.
    pub(super) fn reset_authorization(&mut self) {
        let [login,_,_] = self.settings.identities;
        self.settings.identities = [login;3];
        self.settings.session = self.settings.login.clone();
        self.settings.user = self.settings.login.clone();
        self.objects.security.mark(&mut self.settings,login);
    }

    /// SET ROLE and SET SESSION AUTHORIZATION. No value means RESET.
    pub(super) fn switch(&self,s: &mut Settings,command: &str,authorization: bool,name: Option<&str>) -> Result<QueryResult,SqlError> {
        if s.restricted {
            let place = if s.maintaining { "security-restricted operation" } else { "security-definer function" };
            return Err(denied(format!("cannot set parameter \"role\" within {}",place)));
        }
        let [login,session,_] = s.identities;
        let (id,name) = match name.filter(|n| authorization || *n != "none") {
            None => if authorization { (login,s.login.clone()) } else { (session,s.session.clone()) },
            Some(name) => {
                let id = self.sec().id(name).ok_or_else(|| SqlError::new("22023",missing(name).message))?;
                if authorization {
                    if login != id && !self.sec().admin(login) { return Err(denied("permission denied to set session authorization".to_string())); }
                } else if !self.sec().has(session,id,"set") {
                    return Err(denied(format!("permission denied to set role \"{}\"",name)));
                }
                (id,name.to_string())
            }
        };
        if authorization { s.session = name.clone(); }
        s.identities = [login,if authorization {id} else {session},id];
        self.sec().mark(s,id);
        s.user = name;
        Ok(QueryResult::command(command.to_ascii_uppercase()))
    }

    /// Whether the current role may create, alter or drop this role (0 = a new one).
    fn manage(&self,id: u32,action: &str) -> Result<(),SqlError> {
        if self.superuser() { return Ok(()); }
        let creator = self.sec().roles.get(&self.uid()).map_or(false,|r| r.createrole);
        let name = self.sec().name(id);
        if creator && (id==0 || !self.reserved.contains(name) && !self.sec().admin(id) && self.sec().has(self.uid(),id,"admin")) {
            return Ok(());
        }
        Err(denied(format!("permission denied to {} role",action)).with_detail(if id==0 {
            "Only roles with the CREATEROLE attribute may create roles.".to_string()
        } else if self.sec().admin(id) {
            format!("Only roles with the SUPERUSER attribute may {} roles with the SUPERUSER attribute.",action)
        } else {
            format!("Only roles with the CREATEROLE attribute and the ADMIN option on role \"{}\" may {} this role.",name,action)
        }))
    }

    /// `ALTER ROLE ALL [IN DATABASE d] SET ...`: a login setting of every role, in every database
    /// or in one.
    fn everyone(&mut self,c: &mut Cursor) -> Result<QueryResult,SqlError> {
        c.bump();
        let database = if c.eat("in") { c.need("database")?; Some(c.id()?) } else { None };
        if !matches!(c.word(0),"set"|"reset") { return Err(c.bad()); }
        let id = match database {
            Some(name) => {
                let id = self.database_id(&name)?;
                self.require_owner(id,"database",&name)?;
                id
            }
            None if self.superuser() => 0,
            None => return Err(denied("permission denied to alter setting".to_string())
                .with_detail("Only roles with the SUPERUSER attribute may alter settings globally.".to_string())),
        };
        let sql = c.until(&[]);
        self.database_setting(id,0,&sql)?;
        Ok(QueryResult::command("ALTER ROLE".to_string()))
    }

    fn edit_role(&mut self,c: &mut Cursor,create: bool,kind: &str) -> Result<QueryResult,SqlError> {
        if !create && kind!="group" && c.word(0)=="all" { return self.everyone(c); }
        let name = role_name(c)?;
        if !create && name.starts_with("pg_") && (c.word(0)!="rename" || self.sec().id(&name).is_some()) {
            return Err(reserved(&name).with_detail("Cannot alter reserved roles.".to_string()));
        }
        let (id,mut r) = if create {
            self.manage(0,"create")?;
            (self.allocate_security()?,Role { name:name.clone(),login:kind=="user",inherit:true,limit:-1,..Role::default() })
        } else {
            let id = self.role_id(&name)?;
            if id!=self.uid() || !matches!(c.word(0),"password"|"encrypted"|"set"|"reset"|"with") { self.manage(id,"alter")?; }
            (id,self.sec().roles.get(&id).cloned().ok_or_else(||missing(&name))?)
        };
        if !create && kind=="group" && matches!(c.word(0),"add"|"drop") && c.word(1)=="user" {
            let revoke = c.eat("drop");
            c.bump();
            if !revoke { c.bump(); }
            let members = role_names(c)?;
            self.may_add(&name)?;
            let how = Membership { revoke,..Membership::default() };
            return self.change_members(&[name],&members,&how,QueryResult::command("ALTER ROLE".to_string()));
        }
        let mut wanted: Vec<(bool,Vec<String>,bool)> = Vec::new();
        let mut result = QueryResult::command(if create {"CREATE ROLE"} else {"ALTER ROLE"}.to_string());
        if !create && c.word(0)=="in" {
            c.bump();
            c.need("database")?;
            let db = self.database_id(&c.id()?)?;
            if !matches!(c.word(0),"set"|"reset") { return Err(c.bad()); }
            self.manage(id,"alter")?;
            let sql = c.until(&[]);
            self.database_setting(db,id,&sql)?;
            return Ok(QueryResult::command("ALTER ROLE".to_string()));
        }
        if !create && c.eat("rename") {
            c.need("to")?;
            if self.settings.identities.contains(&id) || id<16384 {
                return Err(SqlError::new("0A000","session user cannot be renamed".to_string()));
            }
            let new = role_name(c)?;
            self.new_name(&new)?;
            self.check_reserved(id)?;
            self.rename_owner(id,&new)?;
            r.name = new;
        } else if !create && matches!(c.word(0),"set"|"reset") {
            let sql = c.until(&[]);
            let stmts = sql::parse(&sql)?;
            let Some(Statement::Setting { command,name,value }) = stmts.first() else { return Err(c.bad()); };
            if command != "set" && command != "reset" || matches!(name.as_str(),"role"|"session_authorization"|"transaction"|"characteristics") { return Err(c.bad()); }
            let mut test = Settings::new("");
            test.is_superuser = self.superuser();
            test.run(command,name,value.as_deref())?;
            if let Some(v) = value { r.config.insert(name.clone(),v.clone()); }
            else if name=="all" { r.config.clear(); } else { r.config.remove(name); }
        } else {
            c.eat("with");
            let mut seen: Vec<String> = Vec::new();
            while c.word(0)!="" {
                let place = c.at(c.i);
                let encrypted = c.eat("encrypted");
                // ALTER ROLE takes USER as ALTER GROUP does.
                if c.word(0)=="user" || create && matches!(c.word(0),"in"|"role"|"admin"|"sysid") {
                    if encrypted { return Err(c.bad()); }
                    let what = match c.word(0) { "user" => "role", w => w }.to_string();
                    if seen.contains(&what) { return Err(redundant(place)); }
                    c.bump();
                    match what.as_str() {
                        "in" => {
                            if !c.eat("group") { c.need("role")?; }
                            wanted.push((true,role_names(c)?,false));
                        }
                        "sysid" => {
                            let n = c.part(c.i,c.i.saturating_add(1));
                            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) { return Err(c.bad()); }
                            c.bump();
                            self.remark(SqlError::new("00000","SYSID can no longer be specified".to_string()));
                        }
                        _ => wanted.push((false,role_names(c)?,what=="admin")),
                    }
                    seen.push(what);
                    continue;
                }
                let start = c.i;
                let opt = c.id()?;
                if encrypted && opt!="password" { return Err(c.bad()); }
                let attr = opt.strip_prefix("no").unwrap_or(&opt);
                let on = attr==opt;
                if seen.iter().any(|s| s==attr) { return Err(redundant(place)); }
                seen.push(attr.to_string());
                if !create && attr!="password" { self.manage(id,"alter")?; }
                self.may_give(attr,on,create)?;
                match attr {
                    "login" => r.login=on, "superuser" => r.admin=on, "inherit" => r.inherit=on,
                    "createrole" => r.createrole=on, "createdb" => r.createdb=on,
                    "replication" => r.replication=on, "bypassrls" => r.bypass=on,
                    "connection" if on => {
                        c.need("limit")?;
                        let sign = if c.eat("-") { "-" } else { "" };
                        let n = c.part(c.i,c.i.saturating_add(1));
                        c.bump();
                        r.limit = format!("{}{}",sign,n).parse().map_err(|_| c.bad())?;
                        if r.limit < -1 { return Err(SqlError::new("22023",format!("invalid connection limit: {}",r.limit))); }
                    }
                    "valid" if on => {
                        c.need("until")?;
                        let v = types::parse_in(Type::Timestamptz,&c.string()?,self.clock()?)?;
                        r.until = types::format_in(&v,types::Zone::UTC).ok_or_else(no_transaction)?;
                    }
                    "password" if on => {
                        let p = if c.eat("null") { String::new() } else { c.string()? };
                        r.password = if p.is_empty() || matches!(auth::Verifier::parse(&p),Some(auth::Verifier::Scram(_))) { p }
                            else { auth::sql_password(p.as_bytes()).map_err(|m| SqlError::new("58030",m))? };
                    }
                    "in"|"role"|"admin"|"sysid"|"add"|"drop"|"group"|"set"|"reset"|"rename"|"owner"|"with"|"null"|"to"|"from"|"as" => {
                        c.i = start;
                        return Err(c.bad());
                    }
                    _ => return Err(SqlError::new("42601",format!("unrecognized role option \"{}\"",opt)).or_at(place)),
                }
            }
        }
        if create { self.new_name(&name)?; }
        self.objects.security.roles.insert(id,r);
        self.save_role(id)?;
        if create && !self.superuser() {
            let m = Member { member:self.uid(),grantor:10,role:id,admin:true,..Member::default() };
            self.put_member(None,m)?;
        }
        // The new role's groups first, then its members with and without ADMIN.
        wanted.sort_by_key(|(into,_,admin)| (!into,!admin));
        if !create && !wanted.is_empty() { self.may_add(&name)?; }
        for (into,others,admin) in wanted {
            let mut how = Membership::default();
            if admin { how.options.insert("admin".to_string(),true); }
            let own = vec![name.clone()];
            result = if into { self.change_members(&others,&own,&how,result)? } else { self.change_members(&own,&others,&how,result)? };
        }
        Ok(result)
    }

    /// Whether the current role may change who is a member of this one with ALTER ROLE or GROUP.
    fn may_add(&self,name: &str) -> Result<(),SqlError> {
        let id = self.role_id(name)?;
        if self.superuser() || !self.sec().admin(id) && self.sec().has(self.uid(),id,"admin") { return Ok(()); }
        Err(denied("permission denied to alter role".to_string())
            .with_detail(format!("Only roles with the ADMIN option on role \"{}\" may add or drop members.",name)))
    }

    /// Attributes that a role needs itself to give them to another one.
    fn may_give(&self,attr: &str,on: bool,create: bool) -> Result<(),SqlError> {
        let mine = |f: fn(&Role) -> bool| self.sec().roles.get(&self.uid()).map_or(false,f);
        let (ok,name) = match attr {
            "superuser" => (false,"SUPERUSER"),
            "createdb" => (mine(|r| r.createdb),"CREATEDB"),
            "replication" => (mine(|r| r.replication),"REPLICATION"),
            "bypassrls" => (mine(|r| r.bypass),"BYPASSRLS"),
            _ => return Ok(()),
        };
        if ok || self.superuser() || create && !on { return Ok(()); }
        Err(denied(format!("permission denied to {} role",if create {"create"} else {"alter"})).with_detail(if create {
            format!("Only roles with the {} attribute may create roles with the {} attribute.",name,name)
        } else {
            format!("Only roles with the {} attribute may change the {} attribute.",name,name)
        }))
    }

    fn check_reserved(&self,id:u32) -> Result<(),SqlError> {
        let name=self.sec().name(id);
        if self.reserved.contains(name) {
            return Err(denied(format!("role \"{}\" is reserved by server configuration",name)));
        }
        Ok(())
    }

    fn new_name(&self,name: &str) -> Result<(),SqlError> {
        if name.starts_with("pg_") || matches!(name,"public"|"current_user"|"current_role"|"session_user"|"postgres") {
            let e = reserved(name);
            return Err(if name.starts_with("pg_") {
                e.with_detail("Role names starting with \"pg_\" are reserved.".to_string())
            } else { e });
        }
        if self.reserved.contains(name) || self.sec().id(name).is_some() { return Err(SqlError::new("42710",format!("role \"{}\" already exists",name))); }
        Ok(())
    }

    fn put_member(&mut self,id: Option<u32>,m: Member) -> Result<(),SqlError> {
        let id = match id { Some(id) => id,None => self.allocate_security()? };
        self.objects.security.members.insert(id,m);
        self.save_member(id)
    }

    fn membership(&mut self,c: &mut Cursor,revoke: bool) -> Result<QueryResult,SqlError> {
        let option = if revoke && c.word(1)=="option" {
            let opt = c.id()?; c.need("option")?; c.need("for")?; opt
        } else { String::new() };
        let roles = names(c)?;
        c.need(if revoke {"from"} else {"to"})?;
        let members = role_names(c)?;
        let mut options = BTreeMap::new();
        if c.eat("with") {
            loop {
                let k = c.id()?;
                if !matches!(k.as_str(),"inherit"|"set"|"admin") { return Err(c.bad()); }
                let v = c.eat("true") || c.eat("option");
                if !v { c.need("false")?; }
                options.insert(k,v);
                if !c.eat(",") { break; }
            }
        }
        let by = if c.word(0)=="granted" { Some(self.granted_by(c)?) } else { None };
        let cascade = c.eat("cascade");
        if !cascade { c.eat("restrict"); }
        if !matches!(option.as_str(),""|"admin"|"inherit"|"set") { return Err(c.bad()); }
        let result = QueryResult::command(if revoke {"REVOKE ROLE"} else {"GRANT ROLE"}.to_string());
        self.change_members(&roles,&members,&Membership { revoke,option,options,by,cascade },result)
    }

    /// Makes `members` members of `roles`, or ends that.
    fn change_members(&mut self,roles: &[String],members: &[String],how: &Membership,mut result: QueryResult) -> Result<QueryResult,SqlError> {
        let revoke = how.revoke;
        let verb = if revoke {"revoke"} else {"grant"};
        for name in roles {
            let role = self.role_id(name)?;
            if role==DATABASE_OWNER && !revoke {
                return Err(SqlError::new("XX000",format!("role \"{}\" cannot have explicit members",name)));
            }
            let above = self.sec().admin(role) && !self.superuser();
            if above || !self.sec().has(self.uid(),role,"admin") {
                return Err(denied(format!("permission denied to {} role \"{}\"",verb,name)).with_detail(if above {
                    format!("Only roles with the SUPERUSER attribute may {} roles with the SUPERUSER attribute.",verb)
                } else { format!("Only roles with the ADMIN option on role \"{}\" may {} this role.",name,verb) }));
            }
            // Superusers act as the bootstrap grantor by default. Otherwise
            // use the actual ADMIN holder, preferring a direct grant.
            let grantor=if let Some(id)=how.by {
                if !revoke && id!=10 && !self.sec().members.values().any(|m|m.role==role && m.member==id && m.admin) {
                    return Err(denied(format!("permission denied to grant privileges as role \"{}\"",self.sec().name(id))));
                }
                id
            } else if self.superuser() { 10 } else {
                self.sec().members.values().filter(|m|m.role==role && m.admin && self.sec().reaches(self.uid(),m.member,"set"))
                    .min_by_key(|m|m.member!=self.uid()).map(|m|m.member).ok_or_else(no_transaction)?
            };
            for who in members {
                let member = self.role_id(who)?;
                if !revoke && self.sec().reaches(role,member,"member") {
                    return Err(SqlError::new("0LP01",format!("role \"{}\" is a member of role \"{}\"",name,who)));
                }
                let existing = self.sec().members.iter().find(|(_,m)| m.role==role && m.member==member && m.grantor==grantor);
                let id = existing.map(|(&i,_)|i);
                let before = existing.map(|(_,m)|m.clone());
                let mut m = before.clone().unwrap_or_else(|| Member { role,member,grantor,
                    inherit:self.sec().roles.get(&member).map_or(false,|r|r.inherit),set:true,admin:false });
                if revoke {
                    if let Some(id) = id {
                        match how.option.as_str() {
                            "admin" => m.admin=false,"inherit" => m.inherit=false,"set" => m.set=false,
                            _ => self.end_membership(id)?,
                        }
                        if !how.option.is_empty() { self.put_member(Some(id),m)?; }
                        self.revoke_members(role,member,how.cascade)?;
                    } else {
                        result=result.with_notice("WARNING",SqlError::new("01000",format!(
                            "role \"{}\" has not been granted membership in role \"{}\" by role \"{}\"",who,name,self.sec().name(grantor))));
                    }
                } else {
                    if let Some(&v)=how.options.get("inherit") { m.inherit=v; }
                    if let Some(&v)=how.options.get("set") { m.set=v; }
                    if let Some(&v)=how.options.get("admin") { m.admin=v; }
                    if before.is_some_and(|old| old == m) {
                        result=result.with_notice("NOTICE",SqlError::new("00000",format!(
                            "role \"{}\" has already been granted membership in role \"{}\" by role \"{}\"",who,name,self.sec().name(grantor))));
                        continue;
                    }
                    self.put_member(id,m)?;
                }
            }
        }
        Ok(result)
    }

    /// Ends one membership. One that every cluster starts with leaves a record that it is gone.
    fn end_membership(&mut self,id: u32) -> Result<(),SqlError> {
        self.objects.security.members.remove(&id);
        if starting(id) { self.save_ended_member(id) } else { self.forget_security(id) }
    }

    fn revoke_members(&mut self,role:u32,member:u32,cascade:bool) -> Result<(),SqlError> {
        let mut todo=vec![member];
        while let Some(who)=todo.pop() {
            if who==10 || self.sec().members.values().any(|m|m.role==role && m.member==who && m.admin) { continue; }
            let deps:Vec<_>=self.sec().members.iter().filter(|(_,m)|m.role==role && m.grantor==who)
                .map(|(&id,m)|(id,m.member)).collect();
            for (id,m) in deps {
                if !cascade { return Err(SqlError::new("2BP01","dependent privileges exist".to_string())); }
                self.end_membership(id)?;
                todo.push(m);
            }
        }
        Ok(())
    }

    pub(super) fn granted_by(&self,c:&mut Cursor) -> Result<u32,SqlError> {
        if !c.eat("granted") { return Ok(self.uid()); }
        c.need("by")?;
        let id=self.role_id(&role_name(c)?)?;
        if !self.sec().has(self.uid(),id,"usage") { return Err(denied("permission denied to grant privileges as role".to_string())); }
        Ok(id)
    }

    fn drop_roles(&mut self,c:&mut Cursor) -> Result<QueryResult,SqlError> {
        let skip=c.eat("if");
        if skip { c.need("exists")?; }
        if !self.superuser() && !self.sec().roles.get(&self.uid()).map_or(false,|r| r.createrole) {
            return Err(denied("permission denied to drop role".to_string()).with_detail(
                "Only roles with the CREATEROLE attribute and the ADMIN option on the target roles may drop roles.".to_string()));
        }
        let mut found=Vec::new();
        for name in role_names(c)? {
            let Some(id)=self.sec().id(&name) else {
                if !skip { return Err(missing(&name)); }
                self.remark(SqlError::new("00000",format!("role \"{}\" does not exist, skipping",name)));
                continue;
            };
            let [login,session,user]=self.settings.identities;
            if id==user || id==login || id==session {
                let who=if id==user { "current" } else { "session" };
                return Err(SqlError::new("55006",format!("{} user cannot be dropped",who)));
            }
            self.manage(id,"drop")?;
            self.check_reserved(id)?;
            if !found.iter().any(|(i,_)| *i==id) { found.push((id,name)); }
        }
        for (id,name) in found {
            if id<16384 {
                return Err(SqlError::new("2BP01",format!("cannot drop role {} because it is required by the database system",name)));
            }
            let mut deps=self.dependencies(id);
            deps.extend(self.remote_dependencies(id)?);
            if !deps.is_empty() {
                return Err(SqlError::new("2BP01",format!("role \"{}\" cannot be dropped because some objects depend on it",name))
                    .with_detail(deps.join("\n")));
            }
            let ids:Vec<_>=self.sec().members.iter().filter(|(_,m)| [m.member,m.role,m.grantor].contains(&id)).map(|(&i,_)|i).collect();
            for i in ids { self.end_membership(i)?; }
            let settings:Vec<_>=self.sec().db_settings.iter().filter(|(_,x)| x.role==id).map(|(&i,_)|i).collect();
            for i in settings { self.objects.security.db_settings.remove(&i); self.forget_security(i)?; }
            self.objects.security.roles.remove(&id);
            self.forget_security(id)?;
        }
        Ok(QueryResult::command("DROP ROLE".to_string()))
    }
}

impl Engine {
    pub fn catalog_changed(&self) -> bool { self.changed_catalog }
    pub fn catalog_published(&mut self) { self.changed_catalog=false; }

    /// Keep a dropped role from inheriting permissions after a name is reused.
    pub fn refresh_identity(&mut self) -> Result<(),SqlError> {
        let [login,session,user]=self.settings.identities;
        // They are one and the same in most sessions.
        let single = login==session && session==user;
        for id in if single { [0,0,user] } else { [login,session,user] } {
            if id!=0 && !self.sec().roles.contains_key(&id) {
                return Err(denied("role has been dropped".to_string()));
            }
        }
        self.objects.security.mark(&mut self.settings,user);
        // This runs for every statement, and names hardly ever change.
        if single && self.settings.session==self.settings.user && self.settings.login==self.settings.user
            && (user==0 || self.settings.user==self.sec().name(user)) { return Ok(()); }
        if user!=0 && self.settings.user!=self.sec().name(user) { self.settings.user=self.sec().name(user).to_string(); }
        if session!=0 && self.settings.session!=self.sec().name(session) { self.settings.session=self.sec().name(session).to_string(); }
        if login!=0 && self.settings.login!=self.sec().name(login) { self.settings.login=self.sec().name(login).to_string(); }
        Ok(())
    }
}
