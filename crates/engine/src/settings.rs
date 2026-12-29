//! Session settings travel with the connection across writer reservations.
use super::*;
use shared::follow;
use std::time::{SystemTime, UNIX_EPOCH};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use syscat::settings::{all, find, Effect, Setting};

pub(crate) mod value;

pub fn micros() -> Result<i64,SqlError> {
    let bad = || SqlError::new("58030", "could not read system clock".to_string());
    let d = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| bad())?;
    i64::try_from(d.as_micros()).ok().and_then(|n| n.checked_sub(946684800000000)).ok_or_else(bad)
}

impl Engine {
    pub fn clock(&self) -> Result<types::Clock,SqlError> {
        types::Clock::new(self.settings.zone, if self.tx_start == 0 { micros()? } else { self.tx_start })
    }
}

/// The parameters with a value of the session's own. Every statement asks for
/// the two that describe its transaction, so they are at hand as well.
#[derive(Clone,Default)]
struct Values {
    all: BTreeMap<String,String>,
    isolation: Option<&'static str>,
    read_only: Option<bool>,
}

impl std::ops::Deref for Values {
    type Target = BTreeMap<String,String>;
    fn deref(&self) -> &BTreeMap<String,String> { &self.all }
}

impl Values {
    fn put(&mut self, key: &str, value: String) {
        self.all.insert(key.to_string(),value);
        self.note(key);
    }

    fn drop_key(&mut self, key: &str) {
        self.all.remove(key);
        self.note(key);
    }

    fn note(&mut self, key: &str) {
        let value = self.all.get(key).map(|v| v.as_str());
        match key {
            "transaction_isolation" => self.isolation = match value {
                Some("read committed") => Some("read committed"),
                Some("read uncommitted") => Some("read uncommitted"),
                Some("repeatable read") => Some("repeatable read"),
                Some("serializable") => Some("serializable"),
                _ => None,
            },
            "transaction_read_only" => self.read_only = value.map(|v| v == "on"),
            _ => {}
        }
    }
}

/// What a transaction found out from the parameters as it began. It holds for
/// the next one if they are still the same.
struct Begun {
    values: Arc<Values>,
    server: Arc<BTreeMap<String,String>>,
    standby: bool,
    /// The timeouts of a transaction, an idle session and an idle transaction.
    limits: [u64;3],
    application: String,
    conforms: bool,
    replica: bool,
}

/// The same for a text, in the memory that `to` has.
fn retell(to: &mut String, from: &str) {
    if to.as_str() != from { to.clear(); to.push_str(from); }
}

/// What SET changes, as COMMIT after a SET LOCAL returns to it.
#[derive(Clone)]
struct Saved {
    values: Arc<Values>,
    zone: types::Zone,
    timeout: i64,
    lock_timeout: u64,
    deadlock_timeout: u64,
    identities: [u32;3],
    user: String,
    session: String,
    is_superuser: bool,
    reads_settings: bool,
    touched: Arc<BTreeSet<String>>,
}

impl Saved {
    /// Take a finished function's changes. The settings it `kept` for itself,
    /// its `SET` clauses, and the role of a security definer function end
    /// with it, unless a plain `SET` inside named them again.
    fn adopt(&mut self, from: Saved, kept: &[&str], set: &BTreeSet<String>, identity: bool) {
        let mine = std::mem::replace(self,from);
        self.touched = mine.touched.clone();
        if !set.is_subset(&self.touched) { Arc::make_mut(&mut self.touched).extend(set.iter().cloned()); }
        for &name in kept {
            if set.contains(name) || set.contains("all") || self.values.get(name) == mine.values.get(name) { continue; }
            let values = Arc::make_mut(&mut self.values);
            match mine.values.get(name) {
                Some(v) => values.put(name,v.clone()),
                None => values.drop_key(name),
            }
            let (mut style,old) = (self.zone.style(),mine.zone.style());
            match name {
                "TimeZone" => self.zone = mine.zone.styled(style),
                "DateStyle" => { style.dates = old.dates; style.order = old.order; self.zone = self.zone.styled(style); }
                "IntervalStyle" => { style.intervals = old.intervals; self.zone = self.zone.styled(style); }
                "bytea_output" => { style.escape = old.escape; self.zone = self.zone.styled(style); }
                "extra_float_digits" => { style.digits = old.digits; self.zone = self.zone.styled(style); }
                "xmloption" => { style.xml_document = old.xml_document; self.zone = self.zone.styled(style); }
                "xmlbinary" => { style.xml_hex = old.xml_hex; self.zone = self.zone.styled(style); }
                "statement_timeout" => self.timeout = mine.timeout,
                "lock_timeout" => self.lock_timeout = mine.lock_timeout,
                "deadlock_timeout" => self.deadlock_timeout = mine.deadlock_timeout,
                _ => {}
            }
        }
        if identity {
            self.identities = mine.identities;
            self.user = mine.user;
            self.session = mine.session;
            self.is_superuser = mine.is_superuser;
            self.reads_settings = mine.reads_settings;
        }
    }
}

/// The state set_config calls lead to, and what COMMIT then restores.
type Live = (Saved,Option<Arc<Saved>>);

#[derive(Clone)]
pub struct Settings {
    pub user: String,
    pub session: String,
    pub login: String,
    pub(crate) identities: [u32;3],
    pub(crate) restricted: bool,
    /// How many trigger functions run inside one another here.
    pub(crate) trigger_depth: u32,
    /// What restricts it is maintenance of a table, not a function.
    pub(crate) maintaining: bool,
    pub(crate) is_superuser: bool,
    /// Whether the role may see the parameters that only `pg_read_all_settings` shows.
    pub(crate) reads_settings: bool,
    /// What this routine call has set for longer than itself, by a `SET` or
    /// `RESET` without `LOCAL`.
    touched: Arc<BTreeSet<String>>,
    pub database: String,
    pub pid: u32,
    pub encrypted: bool,
    pub cipher: String,
    pub client_addr: String,
    pub client_port: u16,
    pub port: i32,
    /// The server's address in this connection.
    pub server_addr: String,
    /// `method:user` of a login that proved who it is; empty for one that is trusted.
    pub system_user: String,
    /// The text of the running statement if the list of sessions has only its start.
    pub query: Option<Arc<str>>,
    /// Values the session changed, as SHOW prints them. Built-in parameters
    /// use their listed spelling, custom ones lower case.
    values: Arc<Values>,
    /// Clones across savepoints and nested calls share session-local values.
    pub(super) counters: std::sync::Arc<crate::seldom::Seldom<sequence::Session>>,
    /// Session defaults from the role and the startup packet, which RESET
    /// returns to, as PostgreSQL's reset values from PGC_S_USER and PGC_S_CLIENT.
    resets: Arc<BTreeMap<String,String>>,
    /// What the server reports about itself.
    server: Arc<BTreeMap<String,String>>,
    /// Custom names this session has used. They stay known, with an empty
    /// value, after the value itself is rolled back or reset.
    known: Arc<Mutex<BTreeSet<String>>>,
    /// The state COMMIT returns to once a SET LOCAL ran.
    outer: Option<Arc<Saved>>,
    /// The result of set_config calls in the running statement. Evaluation
    /// only has a shared engine, so the statement's end installs it.
    live: Arc<crate::seldom::Seldom<Option<Live>>>,
    /// The session's `random()` generator.
    pub(crate) prng: crate::random::Prng,
    pub zone: types::Zone,
    timeout: i64,
    pub lock_timeout: u64,
    pub deadlock_timeout: u64,
    deadline: Option<i64>,
    /// When transaction_timeout ends the running transaction.
    ends: Option<i64>,
    standby: bool,
    queried: bool,
    begun: Option<Arc<Begun>>,
}

/// What names in a statement resolve by, apart from the definitions.
#[derive(Clone)]
pub struct Basis { values: Arc<Values>, server: Arc<BTreeMap<String,String>>, identities: [u32;3] }

/// What the client was last told about the settings.
pub struct Reported { values: Arc<Values>, server: Arc<BTreeMap<String,String>>, session: String, is_superuser: bool }

impl Reported {
    fn value(&self, name: &str) -> Option<&str> { effective(&self.values,&self.server,name) }
}

fn effective<'a>(values: &'a BTreeMap<String,String>, server: &'a BTreeMap<String,String>, name: &str) -> Option<&'a str> {
    values.get(name).or_else(|| server.get(name)).map(|v| v.as_str()).or_else(|| find(name).map(|s| s.default))
}

/// When the running statement and its transaction are out of time.
#[derive(Clone,Copy)]
pub struct Limits { deadline: Option<i64>, ends: Option<i64> }

impl Limits {
    pub fn expired(&self) -> Result<bool,SqlError> {
        let end = match (self.deadline,self.ends) { (Some(a),Some(b)) => a.min(b), (a,b) => match a.or(b) {
            Some(end) => end, None => return Ok(false) } };
        Ok(micros()? >= end)
    }

    /// How many microseconds are left, or None without a limit.
    pub fn left(&self) -> Result<Option<u64>,SqlError> {
        let end = match (self.deadline,self.ends) { (Some(a),Some(b)) => a.min(b), (a,b) => match a.or(b) {
            Some(end) => end, None => return Ok(None) } };
        Ok(Some(u64::try_from(end.saturating_sub(micros()?)).unwrap_or(0)))
    }
}

/// Parameters whose changes the client hears about.
const REPORTED: [&str;8] = ["DateStyle","IntervalStyle","TimeZone","application_name","client_encoding","standard_conforming_strings",
    "default_transaction_read_only","in_hot_standby"];

pub(crate) const SEARCH_PATH: &str = "\"$user\", public";

/// RESET ALL leaves the running transaction alone.
const TRANSACTION: [&str;4] = ["transaction_isolation","transaction_read_only","transaction_deferrable","in_hot_standby"];

pub const TRANSACTION_TIMEOUT: (&str,&str) = ("25P04","terminating connection due to transaction timeout");

/// The clock's reading after so many milliseconds, or none for 0.
fn until(limit: u64) -> Option<i64> {
    if limit == 0 { return None; }
    micros().ok()?.checked_add(i64::try_from(limit).ok()?.checked_mul(1000)?)
}

pub(crate) fn unrecognized(name: &str) -> SqlError {
    SqlError::new("42704", format!("unrecognized configuration parameter \"{}\"", name))
}

fn invalid_name(name: &str, detail: String) -> SqlError {
    SqlError::new("42602",format!("invalid configuration parameter name \"{}\"",name)).with_detail(detail)
}

impl Settings {
    pub fn application_name(&self) -> &str {
        match self.noted() { Some(b) => &b.application, None => self.value("application_name").unwrap_or("") }
    }

    /// Whether `standard_conforming_strings` is on.
    pub fn conforms(&self) -> bool {
        match self.noted() { Some(b) => b.conforms, None => self.value("standard_conforming_strings") != Some("off") }
    }

    pub fn new(application: &str) -> Self {
        let mut resets = BTreeMap::new();
        if !application.is_empty() { resets.insert("application_name".to_string(),application.to_string()); }
        let resets = Arc::new(resets);
        Self { touched:Arc::default(), encrypted:false, cipher:String::new(), client_addr:String::new(), client_port:0, server_addr:String::new(), system_user:String::new(), query:None, counters: Arc::default(), is_superuser:true, reads_settings:true, identities: [10;3], restricted: false, maintaining: false, trigger_depth: 0, session: "rattledb".to_string(), login: "rattledb".to_string(), user: "rattledb".to_string(), database: "rattledb".to_string(), pid: 1, port: 5432, values: Arc::new(Values { all: (*resets).clone(), isolation: None, read_only: None }), resets, server: Arc::new(BTreeMap::new()), known: Arc::default(), outer: None, live: Arc::default(), prng: Arc::default(), zone: types::Zone::UTC, timeout: 0, lock_timeout:0, deadlock_timeout:1000, deadline: None, ends: None, standby: false, queried: false, begun: None }
    }

    /// Report a server parameter, such as `data_directory`, with this value.
    pub fn describe_server(&mut self, name: &str, value: &str) {
        if let Some(s) = find(name) {
            let shown = value::normal(s,value).unwrap_or_else(|_| value.to_string());
            Arc::make_mut(&mut self.server).insert(s.name.to_string(),shown);
        }
    }

    pub fn connection(&mut self, enabled: bool, suites: &str, encrypted: bool, cipher: &str, addr: String, port: u16) {
        self.describe_server("ssl",if enabled { "on" } else { "off" });
        self.describe_server("ssl_ciphers",suites);
        self.encrypted = encrypted;
        self.cipher = cipher.to_string();
        self.client_addr = addr;
        self.client_port = port;
    }

    /// Protocol frames, transaction rollback and Parse take frequent
    /// snapshots. Copy the map only when a setting actually changes.
    fn change(&mut self, key: &str, value: &str) {
        if self.values.get(key).map(|s| s.as_str()) == Some(value) { return; }
        Arc::make_mut(&mut self.values).put(key,value.to_string());
    }

    /// Recovery forces the current transaction read-only, even if a
    /// session overrides its default. Recheck the role after promotion.
    pub fn begin(&mut self, standby: bool) {
        self.standby = standby;
        self.queried = false;
        let known = self.noted().filter(|b| b.standby == standby).map(|b| b.limits);
        let [limit,_,_] = known.unwrap_or_else(|| self.prepare_begin(standby));
        self.ends = until(limit);
    }

    /// What the last transaction to begin found out, if it still holds. While
    /// it's kept, a change of the parameters makes a copy of them.
    fn noted(&self) -> Option<&Begun> {
        self.begun.as_deref().filter(|b| Arc::ptr_eq(&b.values,&self.values) && Arc::ptr_eq(&b.server,&self.server))
    }

    /// Whether the next transaction is of the usual kind as far as is known,
    /// READ COMMITTED and not to be ended after some time.
    pub fn ordinary(&self) -> bool {
        self.noted().is_some_and(|b| !b.standby && b.limits.first() == Some(&0)) && self.isolation() == "read committed"
    }

    /// Give the transaction its characteristics, and return the timeouts.
    fn prepare_begin(&mut self, standby: bool) -> [u64;3] {
        let isolation = self.value("default_transaction_isolation").unwrap_or("read committed").to_string();
        self.change("transaction_isolation",&isolation);
        let deferrable = self.value("default_transaction_deferrable").unwrap_or("off").to_string();
        self.change("transaction_deferrable",&deferrable);
        self.change("in_hot_standby",if standby { "on" } else { "off" });
        let read_only = standby || self.value("default_transaction_read_only") == Some("on");
        self.change("transaction_read_only",if read_only { "on" } else { "off" });
        let limits = [self.limit("transaction_timeout"),self.limit("idle_session_timeout"),self.limit("idle_in_transaction_session_timeout")];
        self.begun = Some(Arc::new(Begun { values: self.values.clone(), server: self.server.clone(), standby, limits,
            application: self.application_name().to_string(), conforms: self.conforms(),
            replica: self.value("session_replication_role") == Some("replica") }));
        limits
    }

    /// Become a copy of `from`.
    pub fn take_over(&mut self, from: &Settings) {
        self.repeat(from);
        follow(&mut self.touched,&from.touched);
        follow(&mut self.live,&from.live);
    }

    /// Take over all of `from` but `touched` and `live`. Most of it is the same
    /// from one statement or call to the next, so this looks for differences
    /// instead of copying it all.
    fn repeat(&mut self, from: &Settings) {
        let Settings { user, session, login, identities, restricted, trigger_depth, maintaining, is_superuser, reads_settings,
            touched: _, database, pid, encrypted, cipher, client_addr, client_port, port, server_addr, system_user, query, values,
            counters, resets, server, known, outer, live: _, prng, zone, timeout, lock_timeout, deadlock_timeout, deadline, ends,
            standby, queried, begun } = from;
        retell(&mut self.user,user);
        retell(&mut self.session,session);
        retell(&mut self.login,login);
        self.identities = *identities;
        self.restricted = *restricted;
        self.trigger_depth = *trigger_depth;
        self.maintaining = *maintaining;
        self.is_superuser = *is_superuser;
        self.reads_settings = *reads_settings;
        retell(&mut self.database,database);
        self.pid = *pid;
        self.encrypted = *encrypted;
        retell(&mut self.cipher,cipher);
        retell(&mut self.client_addr,client_addr);
        self.client_port = *client_port;
        self.port = *port;
        retell(&mut self.server_addr,server_addr);
        retell(&mut self.system_user,system_user);
        if self.query.is_some() || query.is_some() { self.query = query.clone(); }
        follow(&mut self.values,values);
        follow(&mut self.counters,counters);
        follow(&mut self.resets,resets);
        follow(&mut self.server,server);
        follow(&mut self.known,known);
        if self.outer.is_some() || outer.is_some() { self.outer = outer.clone(); }
        follow(&mut self.prng,prng);
        self.zone = *zone;
        self.timeout = *timeout;
        self.lock_timeout = *lock_timeout;
        self.deadlock_timeout = *deadlock_timeout;
        self.deadline = *deadline;
        self.ends = *ends;
        self.standby = *standby;
        self.queried = *queried;
        match (&mut self.begun,begun) {
            (Some(to),Some(from)) => follow(to,from),
            (to,from) => *to = from.clone(),
        }
    }

    /// No transaction is open anymore, so none can run out of time.
    pub fn leave(&mut self) { self.ends = None; }

    /// A timeout in milliseconds; 0 is off.
    fn limit(&self, name: &str) -> u64 {
        let Some(v) = self.values.get(name).or_else(|| self.server.get(name)) else { return 0; };
        find(name).map_or(0,|s| value::millis(s,v))
    }

    /// How long the client may stay silent now, and the error that ends
    /// the session after that.
    pub fn patience(&self, open: bool) -> Result<Option<(std::time::Duration,&'static str,&'static str)>,SqlError> {
        let (name,code,message) = if open {
            ("idle_in_transaction_session_timeout","25P03","terminating connection due to idle-in-transaction timeout")
        } else { ("idle_session_timeout","57P05","terminating connection due to idle-session timeout") };
        let limit = match self.noted() {
            Some(b) => { let [_,session,transaction] = b.limits; if open { transaction } else { session } }
            None => self.limit(name),
        };
        let idle = match limit { 0 => None, n => Some((std::time::Duration::from_millis(n),code,message)) };
        let left = match self.ends {
            Some(end) if open => std::time::Duration::from_micros(u64::try_from(end.saturating_sub(micros()?)).unwrap_or(0)),
            _ => return Ok(idle),
        };
        Ok(match idle { Some(i) if i.0 < left => Some(i), _ => Some((left,TRANSACTION_TIMEOUT.0,TRANSACTION_TIMEOUT.1)) })
    }

    fn saved(&self) -> Saved {
        Saved { values: self.values.clone(), zone: self.zone, timeout: self.timeout, lock_timeout: self.lock_timeout,
            deadlock_timeout: self.deadlock_timeout, identities: self.identities, user: self.user.clone(),
            session: self.session.clone(), is_superuser: self.is_superuser, reads_settings: self.reads_settings,
            touched: self.touched.clone() }
    }

    fn restore(&mut self, from: Saved) {
        self.values = from.values;
        self.zone = from.zone;
        self.timeout = from.timeout;
        self.lock_timeout = from.lock_timeout;
        self.deadlock_timeout = from.deadlock_timeout;
        self.identities = from.identities;
        self.user = from.user;
        self.session = from.session;
        self.is_superuser = from.is_superuser;
        self.reads_settings = from.reads_settings;
        self.touched = from.touched;
    }

    fn take_live(&self) -> Option<Live> { if self.live.unused() { return None; } self.live.lock().unwrap_or_else(|e| e.into_inner()).take() }

    /// COMMIT undoes SET LOCAL.
    pub fn commit(&mut self) {
        self.settle();
        if let Some(outer) = self.outer.take() { self.restore((*outer).clone()); }
    }

    /// Install what set_config changed during the statement.
    pub(crate) fn settle(&mut self) {
        if let Some((now,outer)) = self.take_live() {
            self.restore(now);
            self.outer = outer;
        }
    }

    /// Forget set_config calls of a failed statement.
    pub(crate) fn discard_live(&self) { self.take_live(); }

    /// The settings as the running statement sees them, with its own
    /// set_config calls. A called function starts from here.
    pub(crate) fn frame(&self) -> Settings {
        let live = if self.live.unused() { None } else { self.live.lock().unwrap_or_else(|e| e.into_inner()).clone() };
        let mut next = self.clone();
        next.live = Arc::default();
        if let Some((now,outer)) = live {
            next.restore(now);
            next.outer = outer;
        }
        next
    }

    /// Make this what `from.frame()` gives for a new call, which has nothing
    /// set yet.
    pub(crate) fn refit(&mut self, from: &Settings) {
        self.repeat(from);
        // A copy of the settings, as an exception block makes one, has the
        // same cell for them. That one is left alone.
        match Arc::get_mut(&mut self.live) {
            Some(own) => own.reset(),
            None => self.live = Arc::default(),
        }
        let now = if from.live.unused() { None } else { from.live.lock().unwrap_or_else(|e| e.into_inner()).clone() };
        if let Some((now,outer)) = now {
            self.restore(now);
            self.outer = outer;
        }
        self.forget_touched();
    }

    /// Whether a routine that ended with the settings `after` left those of
    /// its caller as they were.
    pub(crate) fn unchanged(&self, after: &Settings) -> bool {
        let same = match (&self.outer,&after.outer) {
            (None,None) => true,
            (Some(a),Some(b)) => Arc::ptr_eq(a,b),
            _ => false,
        };
        same && Arc::ptr_eq(&self.values,&after.values) && after.touched.is_empty() && self.identities == after.identities
            && !self.changing()
    }

    /// Whether the running statement has changed a parameter for its own rest.
    pub(crate) fn changing(&self) -> bool { !self.live.unused() && self.live.lock().unwrap_or_else(|e| e.into_inner()).is_some() }

    /// Make this the state after the running statement.
    pub(crate) fn set_live(&self, next: &Settings) {
        *self.live.lock().unwrap_or_else(|e| e.into_inner()) = Some((next.saved(),next.outer.clone()));
    }

    /// Changes a function made outlive it (see `Saved::adopt`).
    pub(crate) fn adopt(&self, after: &Settings, kept: &[&str], definer: bool) {
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let (values,outer,identities) = live.as_ref().map_or((&self.values,&self.outer,self.identities),|(s,o)| (&s.values,o,s.identities));
        let same = match (outer,&after.outer) {
            (None,None) => true,
            (Some(a),Some(b)) => Arc::ptr_eq(a,b),
            _ => false,
        };
        if same && Arc::ptr_eq(values,&after.values) && after.touched.is_empty() && (definer || identities == after.identities) { return; }
        let (mut now,outer) = live.take().unwrap_or_else(|| (self.saved(),self.outer.clone()));
        let committed = after.outer.as_ref().map(|o| {
            let mut committed = outer.as_ref().map_or_else(|| now.clone(),|x| (**x).clone());
            committed.adopt((**o).clone(),kept,&after.touched,definer);
            Arc::new(committed)
        });
        now.adopt(after.saved(),kept,&after.touched,definer);
        *live = Some((now,committed));
    }

    fn touch(&mut self, name: &str) {
        let name = find(name).map_or_else(|| name.to_ascii_lowercase(),|s| s.name.to_string());
        if !self.touched.contains(&name) { Arc::make_mut(&mut self.touched).insert(name); }
    }

    /// A new call starts with nothing set.
    pub(crate) fn forget_touched(&mut self) { if !self.touched.is_empty() { self.touched = Arc::default(); } }

    /// For the parameters looked at for every row or name.
    fn set_or<'a>(&'a self, name: &str, default: &'a str) -> &'a str { self.values.get(name).map_or(default,|v| v.as_str()) }

    pub(crate) fn search_path(&self) -> &str { self.set_or("search_path",SEARCH_PATH) }
    pub(crate) fn path_names(&self) -> Vec<String> { value::names(self.search_path()).unwrap_or_default() }

    pub fn isolation(&self) -> &str {
        match self.values.isolation { Some(level) => level, None => self.set_or("transaction_isolation","read committed") }
    }

    /// Whether client_min_messages lets this message through.
    pub fn hears(&self, severity: &str) -> bool {
        const LEVELS: [&str;9] = ["debug5","debug4","debug3","debug2","debug1","log","notice","warning","error"];
        let level = |name: &str| LEVELS.iter().position(|l| l.eq_ignore_ascii_case(name));
        let wanted = if severity == "DEBUG" { "debug1" } else { severity };
        level(wanted).map_or(true,|n| Some(n) >= level(self.set_or("client_min_messages","notice")))
    }

    /// The current value of a built-in parameter without a unit.
    pub fn value(&self, name: &str) -> Option<&str> {
        effective(&self.values,&self.server,name)
    }

    /// The value of a built-in parameter that counts something.
    pub(crate) fn whole(&self, name: &str) -> usize {
        self.value(name).and_then(|v| v.parse().ok()).unwrap_or(0)
    }

    /// What SHOW prints for a built-in parameter.
    fn shown(&self, s: &Setting) -> String {
        self.values.get(s.name).or_else(|| self.server.get(s.name)).cloned().unwrap_or_else(|| Self::initial(s))
    }

    fn initial(s: &Setting) -> String { value::normal(s,s.default).unwrap_or_else(|_| s.default.to_string()) }

    /// Look up any parameter by any spelling, including set_config calls
    /// made earlier in the same statement.
    pub(crate) fn current(&self, name: &str) -> Result<Option<String>,SqlError> {
        let live = self.live.lock().unwrap_or_else(|e| e.into_inner()).is_some();
        if live { self.frame().lookup(name) } else { self.lookup(name) }
    }

    /// The current and the session user, after set_config calls made earlier
    /// in the same statement.
    pub(crate) fn identity(&self) -> (String,String) {
        match self.live.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            Some((now,_)) => (now.user.clone(),now.session.clone()),
            None => (self.user.clone(),self.session.clone()),
        }
    }

    fn lookup(&self, name: &str) -> Result<Option<String>,SqlError> {
        if let Some(s) = find(name) {
            self.examine(s)?;
            return Ok(Some(self.shown(s)));
        }
        let key = name.to_ascii_lowercase();
        Ok(match key.as_str() {
            "is_superuser" => Some(if self.is_superuser { "on" } else { "off" }.to_string()),
            "session_authorization" => Some(self.session.clone()),
            "role" => Some(if self.session == self.user { "none".to_string() } else { self.user.clone() }),
            _ => match self.values.get(&key) {
                Some(v) => Some(v.clone()),
                None if key.contains('.') && self.known.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) => Some(String::new()),
                None => None,
            },
        })
    }

    /// Where the server keeps its files is not for every role.
    fn examine(&self, s: &Setting) -> Result<(),SqlError> {
        if s.name != "data_directory" || self.is_superuser || self.reads_settings { return Ok(()); }
        Err(SqlError::new("42501","permission denied to examine \"data_directory\"".to_string())
            .with_detail("Only roles with privileges of the \"pg_read_all_settings\" role may examine this parameter.".to_string()))
    }

    /// The rows of pg_settings: the parameter, its value, the value RESET
    /// returns to, and where the current one came from.
    pub(crate) fn listed(&self) -> Vec<(&'static Setting,String,String,&'static str)> {
        let mut out = Vec::new();
        for s in all() {
            if self.examine(s).is_err() { continue; }
            let shown = self.shown(s);
            let reset = self.resets.get(s.name).or_else(|| self.server.get(s.name)).cloned().unwrap_or_else(|| Self::initial(s));
            let source = if self.server.contains_key(s.name) { "configuration file" }
                else if TRANSACTION.contains(&s.name) { "override" }
                else if !self.values.contains_key(s.name) { "default" }
                else if shown == reset && self.resets.contains_key(s.name) { "client" }
                else { "session" };
            out.push((s,value::plain(s,&shown),value::plain(s,&reset),source));
        }
        out
    }

    /// Set a parameter and make the value what RESET returns to. Stored
    /// role and database settings were checked when they were made.
    pub fn set_default(&mut self, name: &str, value: &str, stored: bool) -> Result<(),SqlError> {
        let admin = self.is_superuser;
        self.is_superuser |= stored;
        let result = self.run("set",name,Some(value));
        self.is_superuser = admin;
        result?;
        let key = find(name).map_or_else(|| name.to_ascii_lowercase(),|s| s.name.to_string());
        if let Some(v) = self.values.get(&key).cloned() { Arc::make_mut(&mut self.resets).insert(key,v); }
        Ok(())
    }

    pub fn time_zone(&self) -> String {
        self.value("TimeZone").unwrap_or("UTC").to_string()
    }

    pub fn set_isolation(&mut self, value: &str) -> Result<(),SqlError> {
        self.run("set","transaction_isolation",Some(value)).map(|_| ())
    }

    pub fn read_only(&self) -> bool {
        self.standby || self.values.read_only.unwrap_or(false)
    }

    /// Outlives the statement, as what `begin` sets does.
    pub fn set_deferrable(&mut self) { self.change("transaction_deferrable","on"); }

    /// Take over from the transaction that this one chains to.
    pub fn resume(&mut self, read_only: bool, deferrable: bool) {
        self.change("transaction_read_only",if read_only { "on" } else { "off" });
        self.change("transaction_deferrable",if deferrable { "on" } else { "off" });
    }

    /// The isolation level, and whether read only and deferrable, of the
    /// transaction, for `AND CHAIN`.
    pub fn characteristics(&self) -> (String,bool,bool) {
        (self.isolation().to_string(),self.read_only(),self.set_or("transaction_deferrable","off") == "on")
    }

    /// Those that a transaction starts with.
    pub fn default_characteristics(&self) -> (String,bool,bool) {
        (self.value("default_transaction_isolation").unwrap_or("read committed").to_string(),
            self.standby || self.value("default_transaction_read_only") == Some("on"),
            self.value("default_transaction_deferrable") == Some("on"))
    }

    pub fn note_query(&mut self) { self.queried = true; }

    pub fn start(&mut self) -> Result<(),SqlError> {
        self.deadline = if self.timeout > 0 { micros()?.checked_add(self.timeout) } else { None };
        Ok(())
    }

    /// Allow what runs next the same time as `other`.
    pub fn timed_as(&mut self, other: &Settings) { self.deadline = other.deadline; }

    pub fn limits(&self) -> Limits { Limits { deadline: self.deadline, ends: self.ends } }

    pub fn expired(&self) -> Result<bool,SqlError> { self.limits().expired() }

    pub fn basis(&self) -> Basis { Basis { values: self.values.clone(), server: self.server.clone(), identities: self.identities } }

    /// Whether all parameters are surely as they were when `basis` was taken.
    pub fn unmoved(&self, basis: &Basis) -> bool {
        Arc::ptr_eq(&self.values,&basis.values) && Arc::ptr_eq(&self.server,&basis.server)
    }

    /// Whether a statement still means what it did when `basis` was taken.
    pub fn rests_on(&self, basis: &Basis) -> bool {
        self.identities == basis.identities && (Arc::ptr_eq(&self.values,&basis.values) || self.values.all == basis.values.all)
            && (Arc::ptr_eq(&self.server,&basis.server) || self.server == basis.server)
    }

    pub fn reported(&self) -> Reported {
        Reported { values: self.values.clone(), server: self.server.clone(), session: self.session.clone(), is_superuser: self.is_superuser }
    }

    /// Whether every setting is surely what it was.
    fn shares(&self, old: &Reported) -> bool {
        Arc::ptr_eq(&self.values,&old.values) && Arc::ptr_eq(&self.server,&old.server)
    }

    /// Whether `changes` could find anything. Asked after every message.
    pub fn moved(&self, old: &Reported) -> bool {
        self.is_superuser != old.is_superuser || self.session != old.session || !self.shares(old)
    }

    /// Whether the transaction, not just the statement, is out of time.
    pub fn transaction_expired(&self) -> Result<bool,SqlError> {
        match self.ends { Some(end) => Ok(micros()? >= end), None => Ok(false) }
    }

    pub fn clock(&self) -> Result<types::Clock,SqlError> { types::Clock::new(self.zone, micros()?) }

    pub fn format(&self, v: &Value) -> Option<String> {
        types::format_in(v,self.zone)
    }

    pub fn changes(&self, old: &Reported) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if self.is_superuser!=old.is_superuser {
            out.push(("is_superuser",if self.is_superuser {"on"} else {"off"}.to_string()));
        }
        if self.session!=old.session { out.push(("session_authorization",self.session.clone())); }
        if self.shares(old) { return out; }
        for name in REPORTED {
            if self.value(name) != old.value(name) {
                if let Some(v) = self.value(name) { out.push((name,v.to_string())); }
            }
        }
        out
    }

    /// SHOW prints one text column.
    pub(crate) fn text_column(name: &str) -> Column {
        Column { name: name.to_string(), type_oid: 25, type_size: -1, type_modifier: -1, table_oid: 0, column_number: 0 }
    }

    fn show(&self, name: &str) -> Result<QueryResult,SqlError> {
        let mut r = QueryResult::command("SHOW".to_string());
        if name == "all" {
            r.columns = Some(["name","setting","description"].iter().map(|n| Self::text_column(n)).collect());
            for s in all() {
                if self.examine(s).is_ok() {
                    r.rows.push(vec![Some(s.name.to_string()),Some(self.shown(s)),Some(s.about.to_string())]);
                }
            }
            return Ok(r);
        }
        let shown = self.lookup(name)?.ok_or_else(|| unrecognized(name))?;
        r.columns = Some(vec![Self::text_column(find(name).map_or(name,|s| s.name))]);
        r.rows.push(vec![Some(shown)]);
        Ok(r)
    }

    /// Set, reset or show one parameter. A missing value means the one
    /// RESET returns to.
    pub(crate) fn run(&mut self, command: &str, name: &str, input: Option<&str>) -> Result<QueryResult,SqlError> {
        if command == "show" { return self.show(name); }
        let done = QueryResult::command(if command == "reset" { "RESET" } else { "SET" }.to_string());
        if command == "reset" && name == "all" {
            let keys: Vec<_> = self.values.keys().filter(|k| !TRANSACTION.contains(&k.as_str())).cloned().collect();
            // As in PostgreSQL, this also resets what the user may not set
            // or reset by name.
            let admin = std::mem::replace(&mut self.is_superuser,true);
            let result = keys.iter().try_for_each(|k| self.run("reset",k,None).map(|_| ()));
            self.is_superuser = admin;
            return result.map(|()| done);
        }
        let Some(s) = find(name) else {
            let key = name.to_ascii_lowercase();
            match key.split_once('.') {
                None => return Err(unrecognized(name)),
                Some(_) if !value::custom(&key) => return Err(invalid_name(name,
                    "Custom parameter names must be two or more simple identifiers separated by dots.".to_string())),
                Some((prefix @ ("pg_stat_statements"|"plpgsql"),_)) =>
                    return Err(invalid_name(name,format!("\"{}\" is a reserved prefix.",prefix))),
                Some(_) => {}
            }
            self.known.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone());
            match input.map(|v| v.to_string()).or_else(|| self.resets.get(&key).cloned()) {
                Some(v) => self.change(&key,&v),
                None => { if self.values.contains_key(&key) { Arc::make_mut(&mut self.values).drop_key(&key); } }
            }
            return Ok(done);
        };
        let key = s.name;
        if s.effect == Effect::Server {
            return Err(SqlError::new("55P02",format!("parameter \"{}\" cannot be changed{}",key,match s.context {
                "postmaster" => " without restarting the server", "sighup" => " now", _ => "" })));
        }
        if s.context == "superuser" && !self.is_superuser {
            return Err(SqlError::new("42501",format!("permission denied to set parameter \"{}\"",key)));
        }
        let back = self.resets.get(key).cloned().unwrap_or_else(|| Self::initial(s));
        let raw = input.unwrap_or(&back);
        let bad = || SqlError::new("22023", format!("invalid value for parameter \"{}\": \"{}\"", key,raw));
        let mut value = value::normal(s,raw)?;
        match key {
            "transaction_isolation" => if self.queried && value != self.isolation() {
                return Err(SqlError::new("25001","SET TRANSACTION ISOLATION LEVEL must be called before any query".to_string()));
            },
            "TimeZone" => {
                // SHOW reports the canonical spelling, as PostgreSQL does.
                let (zone, shown) = types::Zone::setting(raw).ok_or_else(bad)?;
                self.zone = zone.styled(self.zone.style());
                value = shown;
            }
            "DateStyle" => {
                let (dates,order) = value::date_style(raw,self.zone.style(),&back).map_err(|e| bad().with_detail(e))?;
                self.zone = self.zone.styled(types::Style { dates, order, ..self.zone.style() });
                value = value::date_style_name(dates,order);
            }
            "IntervalStyle" | "bytea_output" | "extra_float_digits" | "xmloption" | "xmlbinary" => {
                let mut style = self.zone.style();
                match (key,value.as_str()) {
                    ("IntervalStyle",v) => style.intervals = match v {
                        "iso_8601" => types::Intervals::Iso,
                        "sql_standard" => types::Intervals::Standard,
                        "postgres_verbose" => types::Intervals::Verbose,
                        _ => types::Intervals::Postgres,
                    },
                    ("bytea_output",v) => style.escape = v == "escape",
                    ("xmloption",v) => style.xml_document = v == "document",
                    ("xmlbinary",v) => style.xml_hex = v == "hex",
                    (_,v) => style.digits = v.parse().unwrap_or(1),
                }
                self.zone = self.zone.styled(style);
            }
            "search_path" if value::names(raw).is_none() => return Err(bad().with_detail("List syntax is invalid.".to_string())),
            "default_text_search_config" => {
                // The engine's paths, which have a catalog, check that it exists.
                value = types::search::config_setting(raw).ok_or_else(bad)?;
            }
            "client_encoding" => {
                use builtins::encoding::{self, Encoding};
                value = match (Encoding::parse(raw), encoding::number(raw).and_then(encoding::label)) {
                    (Some(found), _) => found.name().to_string(),
                    (None, Some(known)) => return Err(SqlError::new("0A000", bad().message)
                        .with_detail(format!("Conversion between {} and UTF8 is not supported.", known))),
                    (None, None) => return Err(bad()),
                };
            }
            "statement_timeout" => self.timeout = i64::try_from(value::millis(s,&value)).unwrap_or(i64::MAX).saturating_mul(1000),
            "transaction_timeout" => match value::millis(s,&value) {
                0 => self.ends = None,
                // A new limit counts from here; a running one goes on.
                n => if self.ends.is_none() { self.ends = until(n); },
            },
            "lock_timeout" => self.lock_timeout = value::millis(s,&value),
            "deadlock_timeout" => self.deadlock_timeout = value::millis(s,&value),
            "transaction_read_only" if value == "off" && self.read_only() => {
                if self.standby {
                    return Err(SqlError::new("0A000", "cannot set transaction read-write mode during recovery".to_string()));
                }
                if self.queried {
                    return Err(SqlError::new("25001", "transaction read-write mode must be set before any query".to_string()));
                }
            }
            _ => {}
        }
        let fits = match key {
            // Waiting until a standby has applied the commit is not built;
            // every weaker level gets at least what it asks for.
            "synchronous_commit" => value != "remote_apply",
            "default_tablespace" => matches!(value.as_str(),""|"pg_default"),
            "lc_messages"|"lc_monetary"|"lc_numeric"|"lc_time" => matches!(value.as_str(),"C"|"POSIX"),
            _ => s.effect != Effect::Fixed || value == Self::initial(s),
        };
        if !fits {
            return Err(SqlError::new("0A000",format!("setting \"{}\" to \"{}\" is not supported yet",key,value)));
        }
        if input.is_some() || self.resets.contains_key(key) { self.change(key,&value); }
        else if self.values.contains_key(key) { Arc::make_mut(&mut self.values).drop_key(key); }
        Ok(done)
    }

    /// The first SET LOCAL of a transaction remembers what COMMIT restores,
    /// and later plain SETs also change that.
    pub(crate) fn scoped(&mut self, local: bool, mut change: impl FnMut(&mut Settings) -> Result<QueryResult,SqlError>)
        -> Result<QueryResult,SqlError> {
        let before = if local && self.outer.is_none() { Some(self.saved()) } else { None };
        let result = change(self)?;
        if let Some(b) = before { self.outer = Some(Arc::new(b)); }
        else if !local {
            if let Some(o) = self.outer.clone() {
                let mut kept = self.clone();
                kept.restore((*o).clone());
                kept.outer = None;
                // It was accepted a moment ago for the current state.
                let _ = change(&mut kept);
                self.outer = Some(Arc::new(kept.saved()));
            }
        }
        Ok(result)
    }
}

impl Engine {
    /// Whether `session_replication_role` is `replica`: ordinary triggers,
    /// rules and foreign keys then leave the session's writes alone.
    pub(crate) fn replica(&self) -> Result<bool,SqlError> {
        let set = &self.settings;
        // A set_config of this statement isn't in what the transaction noted.
        let live = set.live.lock().unwrap_or_else(|e| e.into_inner()).is_some();
        if let Some(b) = set.noted().filter(|_| !live) { return Ok(b.replica); }
        Ok(set.current("session_replication_role")?.as_deref() == Some("replica"))
    }

    /// SET, RESET and SHOW, including the role, which needs the catalog.
    pub(crate) fn assign(&self, s: &mut Settings, command: &str, name: &str, input: Option<&str>) -> Result<QueryResult,SqlError> {
        let local = command == "set local";
        let command = if local { "set" } else { command };
        if command == "show" { return s.run(command,name,None); }
        if matches!(name,"transaction"|"characteristics") {
            // The session has taken over the snapshot of a statement by itself.
            if input.is_some_and(|v| v.starts_with("snapshot=")) {
                if self.stack.nested() {
                    return Err(SqlError::new("25001","SET TRANSACTION SNAPSHOT must be called before any query".to_string()));
                }
                return Ok(QueryResult::command("SET".to_string()));
            }
            for mode in input.unwrap_or("").split(';') {
                if let Some((k,v)) = mode.split_once('=') { s.scoped(local,|s| s.run("set",k,Some(v)))?; }
            }
            return Ok(QueryResult::command("SET".to_string()));
        }
        let done = s.scoped(local,|s| match name.to_ascii_lowercase().as_str() {
            "role" => self.switch(s,command,false,input),
            "session_authorization" => self.switch(s,command,true,input),
            "is_superuser" => Err(SqlError::new("55P02","parameter \"is_superuser\" cannot be changed".to_string())),
            "default_text_search_config" if command == "set" && input.is_some() =>
                self.set_configuration(s,input.unwrap_or_default()),
            _ => s.run(command,name,input),
        })?;
        if !local && self.stack.nested() { s.touch(name); }
        Ok(done)
    }

    pub(crate) fn setting(&mut self, command: &str, name: &str, input: Option<&str>) -> Result<QueryResult,SqlError> {
        let mut next = self.settings.clone();
        let result = self.assign(&mut next,command,name,input)?;
        self.settings = next;
        let block = match (command,name) { ("set local",_) => "SET LOCAL", (_,"transaction") => "SET TRANSACTION", _ => return Ok(result) };
        if !self.explicit && !self.implicit_block && !self.stack.nested() {
            return Ok(result.with_notice("WARNING",SqlError::new("25P01",format!("{} can only be used in transaction blocks",block))));
        }
        Ok(result)
    }

    /// set_config(name, value, is_local) takes effect at once and returns
    /// the new value.
    pub(crate) fn set_config(&self, args: &[Value]) -> Result<Value,SqlError> {
        let text = |i: usize| match args.get(i) { Some(Value::Text(t)) => Some(t.as_str()), _ => None };
        let name = text(0).ok_or_else(|| SqlError::new("22004","SET requires parameter name".to_string()))?;
        let command = if args.get(2) == Some(&Value::Bool(true)) { "set local" } else { "set" };
        let mut next = self.settings.frame();
        self.assign(&mut next,command,name,text(1))?;
        let shown = next.lookup(name)?;
        self.settings.set_live(&next);
        Ok(shown.map_or(Value::Null,Value::Text))
    }
}
