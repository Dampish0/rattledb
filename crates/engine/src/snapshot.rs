//! Bridge between a worker-local engine and committed store images. A
//! session that has only read can transfer its empty savepoint marks to
//! the physical transaction after validating its cut under admission.
use super::*;
use store::{SnapshotGuard, Budget, Csn};

/// How many edits are worth another thread when they are installed.
const HELPED: usize = 1000;

/// Threads that help with so many edits. Most commits have a few and need
/// none, so they don't look the parameters up either.
fn helpers(settings: &Settings, edits: usize) -> Option<Crew> {
    let wanted = edits / HELPED;
    if wanted == 0 { return None; }
    Some(Crew::hired(wanted.min(settings.whole("max_parallel_workers_per_gather")),settings.whole("max_parallel_workers")))
}

/// Whether page images go packed into the log.
pub(crate) fn packs(settings: &Settings) -> bool { settings.value("wal_compression").map_or(false,|v| v != "off") }

impl Engine {
    pub fn pin(&mut self, root: SnapshotGuard) -> Result<(),SqlError> {
        if let Some(tx) = self.batch.get_mut().as_mut() {
            tx.repin(root)?;
        } else {
            self.tx_start = micros()?;
            let mut tx = Txn::reader(root);
            let kept = self.sequencer.take();
            tx.attach_sequencer(self.store().ok().map(|s| match kept { Some(q) if q.serves(s) => q, _ => s.sequencer() }));
            *self.batch.get_mut() = Some(tx);
        }
        Ok(())
    }

    /// A snapshot transaction has never mutated either temporary or
    /// persistent storage. Its marks all denote the same empty undo stack.
    /// The image argument is kept for callers; counters no longer follow it.
    /// Returns the private transaction that is no longer needed: freeing its
    /// copies takes time, which the caller has once others may install again.
    pub fn install(&mut self, _root: Option<SnapshotGuard>) -> Result<Option<Txn>,SqlError> {
        if self.batch.get_mut().is_none() {
            self.begin_batch()?;
        } else {
            let early = self.tx()?.early_xid();
            let mut writer = self.store()?.begin_as(early)?;
            writer.pack_images(self.store()?,packs(&self.settings));
            let old = self.batch.get_mut().as_mut().ok_or_else(no_transaction)?;
            if !old.read_view() { return Err(no_transaction()); }
            let mut marks: Vec<_> = self.savepoints.iter().map(|(_,m,_,_,_)|*m).collect();
            // Others wait for a large load to be over.
            let crew = helpers(&self.settings,old.edit_count());
            writer.helpers = crew.as_ref().map_or(0,Crew::size);
            writer.take_prebuilt(old);
            let read = self.temporary.cursors.settle(old);
            let replayed = if read.is_empty() { Ok(None) } else { writer.watch(&read) }.and_then(|_| old.replay(&mut writer,&mut marks));
            if let Err(e) = replayed { writer.abort()?; return Err(e); }
            writer.temp = std::mem::take(&mut old.temp);
            writer.attach_ssi(old.ssi_session());
            writer.inherit_altered(old);
            for ((_,mark,_,_,_),physical) in self.savepoints.iter_mut().zip(marks) { *mark = physical; }
            return Ok(Some(std::mem::replace(old,writer)));
        }
        Ok(None)
    }

    /// Whether this transaction has the store to itself without having changed
    /// anything or having anything open that reads on.
    pub fn untouched(&self) -> bool {
        self.tx().map_or(false,|t| t.untouched()) && !self.wrote() && !self.deferred_events() && !self.own_definitions()
            && !self.temporary.large.any()
    }

    /// The inverse of `install` for such a transaction: it gives the store back
    /// and goes on with a snapshot without content (`store::hollow`).
    pub fn step_aside(&mut self, budget: &Budget, csn: Csn, schema: u64) -> Result<(),SqlError> {
        let sequencer = self.sequencer.take().filter(|q| self.store().map_or(false,|s| q.serves(s)));
        let sequencer = match sequencer { Some(q) => Some(q), None => Some(self.store()?.sequencer()) };
        let mut marks: Vec<_> = self.savepoints.iter().map(|(_,m,_,_,_)| *m).collect();
        let tx = self.batch.get_mut().as_mut().ok_or_else(no_transaction)?;
        tx.step_aside(budget,csn,schema,&mut marks)?;
        tx.attach_sequencer(sequencer);
        for ((_,mark,_,_,_),new) in self.savepoints.iter_mut().zip(marks) { *mark = new; }
        Ok(())
    }

    /// Whether it reads such a snapshot.
    pub fn is_hollow(&self) -> bool { self.tx().map_or(false,|t| t.is_hollow()) }

    /// Others have committed since this transaction had the store.
    pub fn displaced(&self) { self.temporary.cursors.displaced(); }

    /// Bring what COMMIT will change to memory and make the pages of a load,
    /// before others wait for it.
    pub fn warm(&mut self) {
        let Ok(store) = self.store().cloned() else { return; };
        let Some(tx) = self.batch.get_mut().as_mut() else { return; };
        let crew = helpers(&self.settings,tx.edit_count());
        tx.pack_images(&store,packs(&self.settings));
        tx.prebuild(&store,crew.as_ref().map_or(0,Crew::size));
        store.warm(tx);
    }

    /// Whether what `warm` made fits the newest commit, `root`. The caller has
    /// the installer lease.
    pub fn meets(&mut self, root: Option<&SnapshotGuard>) -> bool {
        self.batch.get_mut().as_mut().map_or(true, |tx| tx.meet(root))
    }

    pub fn pending(&self) -> bool { self.tx().map_or(false, |t|t.pending()) }

    /// The open transaction's ID if it has one (pg_stat_activity.backend_xid).
    pub fn xid_if_assigned(&self) -> Option<u64> { self.tx().ok()?.xid_if_assigned() }

    /// txid_current() and pg_current_xact_id() assign an ID on first use;
    /// the _if_assigned forms never do.
    pub(super) fn current_xid(&self, name: &str) -> Result<Value,SqlError> {
        let tx = self.tx()?;
        let xid = if name.ends_with("_if_assigned") { tx.xid_if_assigned() } else { Some(tx.assign_xid()?) };
        match xid {
            Some(x) if !name.starts_with("txid") => Ok(Value::Xid8(x)),
            Some(x) => Ok(Value::Int8(i64::try_from(x).map_err(|_| no_transaction())?)),
            None => Ok(Value::Null),
        }
    }

    /// `pg_current_snapshot()`, or `txid_current_snapshot()` if `old`.
    pub(super) fn current_snapshot(&self, old: bool) -> Result<Value,SqlError> {
        Ok(Value::Snapshot(old,Box::new(self.tx()?.finished()?)))
    }

    /// `pg_xact_status(xid8)` and `txid_status(bigint)`.
    pub(super) fn xact_status(&self, xid: Option<&Value>) -> Result<Value,SqlError> {
        let xid = match xid { Some(Value::Xid8(x)) => *x, Some(Value::Int8(x)) => *x as u64, _ => return Ok(Value::Null) };
        Ok(self.tx()?.status_of(xid)?.map_or(Value::Null, |s| Value::Text(s.to_string())))
    }

    pub fn participate(&mut self,client:store::locks::Client,write:bool) -> Result<(),SqlError> {
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.participate(client,write);
        Ok(())
    }

    pub fn attach_ssi(&mut self, session: Option<store::ssi::Session>) -> Result<(),SqlError> {
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.attach_ssi(session);
        Ok(())
    }

    pub fn ssi_write_set(&self, prior: Option<&SnapshotGuard>) -> store::ssi::WriteSet {
        self.tx().map_or_else(|_| store::ssi::WriteSet::everything(), |t| t.write_set(prior))
    }

    /// The lock manager that the last transaction used, for the next one.
    pub fn take_manager(&mut self) -> Option<std::sync::Arc<locks::Manager>> { self.manager.take() }

    pub fn clear_probe(&mut self) {
        if let Some(tx) = self.batch.get_mut() {
            if let Some(l) = &mut tx.locks { l.check = None; }
        }
    }

    /// A snapshot reader attempted a write during this transaction.
    pub fn snapshot_denied(&self) -> bool { self.tx().map_or(false, |t| t.denied()) }

    /// Whether committing this transaction changes rows, indexes or
    /// definitions. A read-only installer leaves the decision CSN alone.
    pub fn wrote(&self) -> bool {
        self.dirty || self.changed_catalog || self.tx().map_or(true, |t| t.wrote())
    }

    pub fn command(&mut self, id: store::CommandId, limit: usize) -> Result<(),SqlError> {
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.statement(id,limit);
        Ok(())
    }

    pub fn candidate(&mut self, prior: Option<&SnapshotGuard>, budget: &Budget, csn: Csn, schema: u64)
        -> Result<Option<SnapshotGuard>,SqlError> {
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.prepare_image(prior,budget,csn,schema)
    }

    /// The first snapshot of a database that is too large for an image: it
    /// reads the store. No session may have private changes in it.
    pub fn candidate_live(&mut self, budget: &Budget, csn: Csn, schema: u64) -> Result<Option<SnapshotGuard>,SqlError> {
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.prepare_first_live(budget,csn,schema)
    }

    /// What the installed transaction changed, for a `store::Draft`.
    pub fn take_changes(&mut self) -> Result<store::Changes,SqlError> {
        Ok(self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.take_changes())
    }

    /// Whether the transaction has changes, but no more than `most`, and all
    /// of them in the files that the tables had.
    pub fn changed_little(&self, most: usize) -> bool {
        self.tx().map_or(false, |t| t.pending() && t.edit_count() <= most && !t.renewed())
    }

    /// Rebind only committed catalog objects, preserving the transaction
    /// clock, settings, marks, connection identity and private namespace.
    pub fn rebind(&mut self, schema: &Schema) {
        let local = self.detach();
        self.tables = schema.0.tables.clone();
        self.objects = schema.0.objects.clone();
        self.spaces = schema.0.spaces.clone();
        self.plans = Plans::default();
        self.mount(&local);
        self.temporary = local;
        self.restore_counters();
        self.current();
        self.stale = false;
        self.changed_catalog = false;
    }
}

/// Words that can change durable state directly, through row locks or
/// through dynamic SQL. Matching is lexical, so a column with the same
/// name can also route through the installer.
const EFFECTS: &[&str] = &["insert","update","delete","merge","truncate","create","drop","alter",
    "grant","revoke","comment","refresh","lock","share","vacuum","analyze","reindex","cluster",
    "execute","call","do","copy","notify","listen","unlisten","nextval","setval","pg_switch_wal","pg_create_restore_point","pg_promote",
    "pg_create_physical_replication_slot","pg_drop_replication_slot",
    "lo_creat","lo_create","lo_from_bytea","lo_import","lo_put","lo_truncate","lo_truncate64","lo_unlink","lowrite"];

/// Effectful built-in calls that a stored domain expression could make.
const CALLS: &[&str] = &["nextval","setval","pg_switch_wal","pg_create_restore_point","pg_promote","pg_create_physical_replication_slot",
    "pg_drop_replication_slot",
    "lo_creat","lo_create","lo_from_bytea","lo_import","lo_put","lo_truncate","lo_truncate64","lo_unlink","lowrite"];

/// The members of `EFFECTS` that act only as the first word of a statement.
/// Inside a query they are names, such as a column called `comment`.
const STATEMENTS: &[&str] = &["truncate","create","drop","alter","grant","revoke","comment","refresh","lock","vacuum","analyze",
    "reindex","cluster","execute","call","do","copy","notify","listen","unlisten"];

/// The members of `EFFECTS` that a private write set can hold, or that lead to
/// code which is classified by itself. What dynamic SQL does shows when it
/// runs; the words of its text count as well.
const ROWS: &[&str] = &["insert","update","delete","merge","share","lock","do","call","execute","notify","listen","unlisten","nextval","setval"];

/// The first words of statements that contain no other statement than the
/// data-modifying ones in a WITH list.
const QUERIES: &[&str] = &["select","with","values","table","insert","update","delete","merge","copy","copy to","lock","declare"];

/// Those of them that keep a view of their own while they call a routine.
const CALLERS: &[&str] = &["select","with","values","table","insert"];

fn words(text: &str) -> Option<BTreeSet<String>> { scan(text).map(|(words,_)| words) }

/// Every word of a text, and the one that its statement begins with.
fn scan(text: &str) -> Option<(BTreeSet<String>,String)> {
    use sql::lexer::TokenKind;
    let tokens = sql::lexer::tokenize(text).ok()?;
    let is = |n: usize, word: &str| matches!(tokens.get(n).map(|t| &t.kind), Some(TokenKind::Word { text, .. }) if text == word);
    // EXPLAIN's option ANALYZE is not the statement; what it explains counts.
    let options = if !is(0,"explain") { 0 }
        else if is(1,"analyze") || is(1,"analyse") { 2 }
        else { tokens.iter().position(|t| matches!(t.kind,TokenKind::RParen)).unwrap_or(0) };
    // The options in parentheses are over where the statement begins.
    let listed = is(0,"explain") && matches!(tokens.get(1).map(|t| &t.kind),Some(TokenKind::LParen));
    let first = tokens.iter().skip(if listed { options } else { 0 }).find_map(|t| match &t.kind {
        TokenKind::Word { text, .. } if !matches!(text.as_str(),"explain" | "analyze" | "analyse" | "verbose") => Some(text.clone()),
        _ => None,
    }).unwrap_or_default();
    let first = if first == "copy" && copies_out(&tokens) { String::from("copy to") } else { first };
    Some((tokens.into_iter().enumerate().filter_map(|(n,t)| match t.kind {
        TokenKind::Word { text, .. } if n >= options || !matches!(text.as_str(),"analyze" | "analyse") => Some(text),
        _ => None,
    }).collect(),first))
}

/// Whether a COPY sends rows: its own TO, not one in a query or a column list.
fn copies_out(tokens: &[sql::lexer::Token]) -> bool {
    use sql::lexer::TokenKind;
    let mut depth = 0usize;
    for t in tokens {
        match &t.kind {
            TokenKind::LParen => depth = depth.saturating_add(1),
            TokenKind::RParen => depth = depth.saturating_sub(1),
            TokenKind::Word { text, quoted: false } if depth == 0 && text == "from" => return false,
            TokenKind::Word { text, quoted: false } if depth == 0 && text == "to" => return true,
            _ => {}
        }
    }
    false
}

fn effect_word(w: &str) -> bool { EFFECTS.contains(&w) }

/// Whether a word of code can do more than change rows.
fn heavy_word(w: &str) -> bool { effect_word(w) && !ROWS.contains(&w) }

/// The heavy words that work on a temporary table needs.
const LOCAL: &[&str] = &["create","drop","alter","truncate","analyze"];

/// Whether code can do more than change rows and temporary objects. Code that
/// mentions a temporary object is taken to make, change and drop only those.
/// The engine refuses anything else there, and the code runs again alone.
fn heavy_code(all: &BTreeSet<String>) -> bool {
    let local = all.contains("temp") || all.contains("temporary");
    all.iter().any(|w| heavy_word(w) && !(local && LOCAL.contains(&w.as_str())))
}

/// Every word that code could use, also in its strings and comments.
fn code(text: &str) -> BTreeSet<String> {
    let mut all = BTreeSet::new();
    for w in text.split(|c: char| !plain(c)).filter(|w| !w.is_empty()) {
        all.insert(w.to_lowercase());
        all.insert(w.to_string());
    }
    all
}

/// Whether code could end its transaction. `ON COMMIT DROP`, `DELETE` and
/// `PRESERVE` of a temporary table don't.
fn ends(text: &str) -> bool {
    // Each word, and whether only white space separates it from the one before.
    let mut words: Vec<(String,bool)> = Vec::new();
    let (mut word,mut near) = (String::new(),true);
    for c in text.chars().chain(std::iter::once(' ')) {
        if plain(c) { word.push(c); continue; }
        if !word.is_empty() {
            words.push((std::mem::take(&mut word).to_lowercase(),near));
            near = true;
        }
        near &= c.is_whitespace();
    }
    let is = |n: usize, any: &[&str]| words.get(n).map_or(false,|(w,near)| *near && any.contains(&w.as_str()));
    words.iter().enumerate().any(|(n,(w,near))| w == "rollback" || w == "commit" && !(*near
        && n.checked_sub(1).and_then(|p| words.get(p)).map_or(false,|(p,_)| p == "on")
        && is(n.saturating_add(1),&["drop","delete","preserve"])))
}

fn plain(c: char) -> bool { c.is_alphanumeric() || c == '_' }

/// `names` and every node that uses one of them, directly or through others.
fn reach(nodes: &[(String,BTreeSet<String>)], mut names: BTreeSet<String>) -> BTreeSet<String> {
    loop {
        let before = names.len();
        for (name,all) in nodes {
            if !names.contains(name) && all.iter().any(|w| names.contains(w)) { names.insert(name.clone()); }
        }
        if names.len() == before { return names; }
    }
}

/// Whether a word of a query can reach a write.
fn query_effect(w: &str) -> bool { effect_word(w) && !STATEMENTS.contains(&w) }

fn unqualified(name: &str) -> String { name.rsplit('.').next().unwrap_or(name).to_string() }

/// The effect summary of one published schema generation: every name
/// whose use can reach a write. Routines, views and domains enter by
/// name, including through each other. Policies apply implicitly, so an
/// effectful policy taints every statement.
pub struct Effects {
    names: BTreeSet<String>,
    /// Those of them that can do more than change rows.
    heavy: BTreeSet<String>,
    /// Routines that can reach a COMMIT or ROLLBACK.
    ending: BTreeSet<String>,
    /// Tables whose defaults, checks, generated columns or index keys can
    /// reach a write: reading them is safe, but writing rows is not.
    written: BTreeSet<String>,
    global: bool,
}

/// How a statement can run beside others, by the words of its text.
#[derive(Clone, Copy, Default)]
pub struct Verdict {
    /// On a published snapshot, as it writes nothing. The store and engine
    /// independently deny reader writes; the session then reruns the
    /// statement under the installer.
    pub read: bool,
    /// On a snapshot with a private write set. Calls and views that could do
    /// more keep to the serialized path. Counters are cluster-wide and
    /// non-transactional, so nextval and setval are safe here too, and so is
    /// ON CONFLICT ... DO. A list of expressions that reads no table may call
    /// what changes rows.
    pub private: bool,
}

impl Schema {
    /// The names of the user functions that a stored expression calls.
    fn called(&self, e: &sql::Expr) -> Vec<String> {
        literals::calls(e).iter().filter_map(|id| self.0.objects.functions.get(id)).map(|f| unqualified(&f.name)).collect()
    }

    /// Overloads share a name, so one effectful overload taints them all.
    /// Unknown or untokenizable text counts as effectful.
    pub fn effects(&self) -> Effects {
        let db = &self.0;
        let mut nodes: Vec<(String,BTreeSet<String>,bool)> = Vec::new();
        for (oid,f) in db.objects.functions.iter() {
            let mut all = BTreeSet::new();
            let mut direct = false;
            // An aggregate does what its support functions do.
            if let Some(a) = db.objects.aggregates.get(oid) {
                all.extend(a.support.iter().filter_map(|id| db.objects.functions.get(id)).map(|f| unqualified(&f.name)));
                nodes.push((unqualified(&f.name),all,direct));
                continue;
            }
            for text in std::iter::once(&f.body).chain(f.args.iter().map(|a| &a.default)) {
                match words(text) {
                    Some(w) => all.extend(w),
                    None => direct = true,
                }
            }
            direct |= all.iter().any(|w| effect_word(w));
            nodes.push((unqualified(&f.name),all,direct));
        }
        // Stored domain expressions are syntax trees. Any identifier in
        // their debug form is a candidate call; extra words only widen.
        for t in db.objects.types.values() {
            if let named::Data::Domain(d) = &t.kind {
                let mut all = BTreeSet::new();
                for e in d.default.iter().chain(d.checks.values()) {
                    let text = format!("{:?}",e);
                    all.extend(text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .filter(|w| !w.is_empty()).map(str::to_string));
                    all.extend(self.called(e));
                }
                let direct = all.iter().any(|w| CALLS.contains(&w.as_str()));
                nodes.push((unqualified(&t.name),all,direct));
            }
        }
        for t in db.tables.values() {
            if let Some(view) = &t.view {
                let (all,direct) = match words(&view.source) {
                    Some(w) => { let d = w.iter().any(|x| query_effect(x)); (w,d) }
                    None => (BTreeSet::new(),true),
                };
                nodes.push((unqualified(&t.name),all,direct));
            }
        }
        let mut names = BTreeSet::new();
        let mut done = vec![false; nodes.len()];
        loop {
            let mut grew = false;
            for ((name,all,direct),seen) in nodes.iter().zip(done.iter_mut()) {
                if *seen { continue; }
                if *direct || all.iter().any(|w| names.contains(w)) {
                    *seen = true;
                    grew = true;
                    names.insert(name.clone());
                }
            }
            if !grew { break; }
        }
        let (mut routines,mut heavy,mut ending) = (Vec::new(),BTreeSet::new(),BTreeSet::new());
        for (oid,f) in db.objects.functions.iter() {
            let name = unqualified(&f.name);
            let mut all = code(&f.body);
            for a in &f.args { all.extend(code(&a.default)); }
            if let Some(a) = db.objects.aggregates.get(oid) {
                all.extend(a.support.iter().filter_map(|id| db.objects.functions.get(id)).map(|f| unqualified(&f.name)));
            }
            if heavy_code(&all) { heavy.insert(name.clone()); }
            if ends(&f.body) || f.args.iter().any(|a| ends(&a.default)) { ending.insert(name.clone()); }
            routines.push((name,all));
        }
        // What isn't a routine keeps to the serialized path.
        heavy.extend(names.iter().filter(|n| !routines.iter().any(|(r,_)| &r == n)).cloned());
        let heavy = reach(&routines,heavy);
        let ending = reach(&routines,ending);
        // Policies name their functions by pins.
        let policy = |c: &policies::Clause| match words(&c.src) {
            Some(w) => c.calls.iter().filter_map(|id| db.objects.functions.get(id)).any(|f| names.contains(&unqualified(&f.name))) || w.iter().any(|x| query_effect(x) || names.contains(x) || names.contains(&db.called_name(x))),
            None => true,
        };
        // An operator or a cast runs its function without naming it, so an
        // effectful one taints every statement.
        let run = db.objects.operators.values().map(|o| o.function).chain(db.objects.casts.values().map(|c| c.function));
        let hidden = run.filter_map(|id| db.objects.functions.get(&id)).any(|f| names.contains(&unqualified(&f.name)));
        let global = hidden || db.objects.security.policies.values().any(|p| p.clauses().into_iter().any(policy));
        let mut written = BTreeSet::new();
        for t in db.tables.values() {
            let domains = t.columns.iter().filter_map(|c| db.objects.types.get(&c.domain)).any(|d| names.contains(&unqualified(&d.name)));
            if domains || t.expressions().any(|e| self.called(e).iter().any(|f| names.contains(f))) { written.insert(unqualified(&t.name)); }
        }
        Effects { names, heavy, ending, written, global }
    }
}

impl Effects {
    /// How a statement with this text can run, decided before evaluating
    /// anything. Empty or unlexable text never runs beside others.
    pub fn verdict(&self, source: &str) -> Verdict {
        if self.global { return Verdict::default(); }
        let Some((w,first)) = scan(source).filter(|(w,_)| !w.is_empty()) else { return Verdict::default(); };
        let query = QUERIES.contains(&first.as_str());
        let acts = |x: &String| if query { query_effect(x) } else { effect_word(x) };
        // COPY and LOCK contain no other statement, but act themselves,
        // except a COPY that sends rows.
        let read = !STATEMENTS.contains(&first.as_str()) && !w.iter().any(|x| acts(x) || self.names.contains(x));
        let private = if CALLERS.contains(&first.as_str()) && w.iter().any(|x| self.names.contains(x)) {
            // What such a query calls for its rows may change rows, but the
            // query can't change or lock any itself, except those that an
            // INSERT adds once it has its input.
            let reads = first == "select" && !w.contains("from");
            !w.iter().any(|x| self.heavy.contains(x) || query_effect(x) && (heavy_word(x)
                || !reads && matches!(x.as_str(),"insert"|"update"|"delete"|"merge"|"share") && *x != first)
                || first == "insert" && self.written.contains(x))
        } else {
            !w.iter().any(|x| self.names.contains(x) || self.written.contains(x) || (acts(x)
                && !matches!(x.as_str(),"insert"|"update"|"delete"|"merge"|"copy"|"share"|"lock"|"nextval"|"setval"|"do")))
        };
        Verdict { read, private }
    }

    pub fn read_safe(&self, source: &str) -> bool { self.verdict(source).read }

    pub fn private_safe(&self, source: &str) -> bool { self.verdict(source).private }

    /// Whether a DO or CALL can run on a snapshot with a private write set: it
    /// only changes rows and doesn't end its transaction. Like a trigger, it
    /// runs again under the installer if it turns out to do more.
    pub fn code_safe(&self, source: &str) -> bool {
        let all = code(source);
        // A name with other characters isn't one word there.
        let split = |names: &BTreeSet<String>| names.iter().any(|n| !n.chars().all(plain));
        !self.global && !split(&self.ending) && !ends(source)
            && !heavy_code(&all) && !all.iter().any(|w| self.heavy.contains(w) || self.ending.contains(w))
    }
}
