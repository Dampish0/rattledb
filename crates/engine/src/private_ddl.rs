//! Definition changes that stay private until COMMIT, as rows do. They make
//! new objects, change ones that the same transaction made, or change what no
//! running statement has to know of before COMMIT: comments, privileges and
//! the replacement of functions and views. A READ COMMITTED transaction also
//! changes a table or refreshes a materialized view that others may be using,
//! once it has the lock that PostgreSQL takes. Other sessions go on reading, writing and defining
//! meanwhile. Everything else has the database to itself (`solitary`), and
//! also stays private if it can. Only what concerns the whole cluster, or
//! doesn't fit into a private set, takes the installer lease.
use super::*;
use plpgsql::{Alteration, Cursor, ObjectCommand, Target, Utility, parse_utility};
use sql::{Alter, ColumnDef, Constraint, CreateTable, RuleCommand, TypeAction};

type Named<'a> = &'a dyn Fn(&QualifiedName) -> bool;

/// What a name in a statement may stand for.
struct Names<'a> {
    /// A table that the same transaction made.
    own: Named<'a>,
    /// One of those, or a table that a lock is enough for.
    table: Named<'a>,
    /// One of those, or a table that locks on its partitions are enough for.
    family: Named<'a>,
    /// A materialized view that a lock is enough for.
    stored: Named<'a>,
    /// The same for what is dropped, or nothing.
    dropped: Named<'a>,
    /// The same for the table of an index that is dropped.
    index: Named<'a>,
    /// A new name that isn't temporary.
    permanent: Named<'a>,
}

/// Whether a statement only makes objects, changes tables that `names`
/// accepts, or changes what can wait for COMMIT.
fn makes(statement: &Statement, names: &Names<'_>) -> bool {
    let (own, table, permanent) = (names.own, names.table, names.permanent);
    match statement {
        Statement::Existing(inner) => match &**inner {
            Statement::Alter(name, action) => changes(name, action, names),
            _ => false,
        },
        Statement::CreateTable(s) => permanent(&s.name) && refers(s, names),
        Statement::TableAs(s, None, ..) => permanent(&s.name),
        Statement::CreateIndex(s) => table(&s.table),
        Statement::DropIndex(s, _) => s.names.iter().all(names.index),
        Statement::Reindex(sql::Reindex { kind, name: Some(name), .. }) => match kind {
            sql::ReindexKind::Table => table(name),
            sql::ReindexKind::Index => (names.index)(name),
            _ => false,
        },
        Statement::CreateSchema(..) => true,
        Statement::View(v) => !v.temporary && permanent(&v.name),
        Statement::Routine(src) | Statement::Comment(src) => kept(src, names),
        Statement::Owner(name, false, _) | Statement::ViewOwner(name, ..) => own(name),
        Statement::Sequence { name, alter: false, options, .. } => !options.temporary && permanent(name)
            && options.owner.iter().flatten().all(|(t, _)| own(t)),
        Statement::TypeDdl(name, action, _) => permanent(name) && matches!(action,
            TypeAction::Enum(_) | TypeAction::Composite(_) | TypeAction::Range(_) | TypeAction::Domain(..)),
        Statement::Alter(name, action) => changes(name, action, names),
        Statement::DropTable(s) => s.names.iter().all(names.dropped),
        Statement::Refresh(name, ..) => (names.stored)(name),
        // RESTART changes sequences, which a lock on the table doesn't cover.
        Statement::Truncate(all, restart, ..) => all.iter().all(if *restart { own } else { table }),
        _ => false,
    }
}

/// `makes` for a statement that is kept as its text.
fn kept(src: &str, names: &Names<'_>) -> bool {
    let (table, permanent) = (names.table, names.permanent);
    match sql::rule_command(src) {
        Ok(Some(rule)) => return match &rule {
            RuleCommand::Create(d) => table(&d.table),
            RuleCommand::Drop { table: t, .. } | RuleCommand::Rename { table: t, .. } | RuleCommand::Enable { table: t, .. } => table(t),
            RuleCommand::Comment { .. } => true,
        },
        Ok(None) => {}
        Err(_) => return false,
    }
    if let Some(known) = security(src, table) { return known; }
    let named = |name: &str| functions_user::qualified(name);
    match parse_utility(src) {
        Ok(Utility::Create(f)) => permanent(&named(&f.name)),
        Ok(Utility::Trigger(t)) => table(&named(&t.table)) && (t.from.is_empty() || (names.own)(&named(&t.from))),
        Ok(Utility::DropTrigger(_, _, t) | Utility::Enable(t, ..) | Utility::RenameTrigger(_, t, _)) => table(&named(&t)),
        Ok(Utility::Object(ObjectCommand::CreateAggregate(d))) => permanent(&named(&d.name)),
        // Comments on what the whole cluster shares, and on large objects,
        // are not kept among this database's definitions.
        Ok(Utility::Object(ObjectCommand::Comment(target, _))) => !matches!(target, Target::Role(_) | Target::Database(_)
            | Target::LargeObject(_) | Target::Extension(_) | Target::Language(_) | Target::EventTrigger(_) | Target::Unsupported(_)),
        _ => false,
    }
}

/// The same for GRANT, REVOKE and row level security. `None` for others.
fn security(src: &str, table: Named<'_>) -> Option<bool> {
    let mut c = Cursor::new(src).ok()?;
    let verb = c.word(0).to_string();
    if matches!(verb.as_str(), "grant" | "revoke") {
        let on = (0..c.src.len()).take_while(|&i| !matches!(c.word(i), "" | "to" | "from")).find(|&i| c.word(i) == "on");
        // Without ON it grants a role.
        return Some(on.map_or(false, |i| !matches!(c.word(i.saturating_add(1)),
            "database" | "large" | "language" | "foreign" | "tablespace" | "parameter")));
    }
    if !matches!(verb.as_str(), "create" | "alter" | "drop") { return None; }
    if c.word(1) == "policy" {
        c.bump();
        c.bump();
        if verb == "drop" && c.eat("if") { c.eat("exists"); }
        let named = c.id().is_ok() && c.eat("on");
        return Some(named && roles::qualified(&mut c).map_or(false, |t| table(&t)));
    }
    if verb == "alter" && c.word(1) == "table" && (2..9).any(|i| c.word(i) == "row" && c.word(i + 1) == "level") {
        c.bump();
        c.bump();
        if c.eat("if") { c.eat("exists"); }
        c.eat("only");
        return Some(roles::qualified(&mut c).map_or(false, |t| table(&t)));
    }
    None
}

/// What the names in a statement about temporary objects stand for.
struct Local<'a> {
    table: Named<'a>,
    sequence: Named<'a>,
    index: Named<'a>,
    /// A stored definition names a temporary object, and changes with it.
    referenced: bool,
}

/// Whether a statement only makes, changes or drops temporary objects.
fn locally(statement: &Statement, own: &Local<'_>) -> bool {
    let table = own.table;
    let names = Names { own: table, table, family: table, stored: &|_| false, dropped: table, index: own.index, permanent: &|_| false };
    match statement {
        Statement::Temporary(s, _) => return refers(s, &names),
        Statement::TableAs(_, action, ..) => return action.is_some(),
        Statement::View(v) => return v.temporary && !v.materialized,
        _ => {}
    }
    let owner = |o: &sql::SequenceOptions| o.owner.iter().flatten().all(|(t, _)| table(t));
    if let Statement::Sequence { alter: false, options, .. } = statement { return options.temporary && owner(options); }
    if own.referenced { return false; }
    let all = |s: &sql::DropTable, named: Named<'_>| !s.names.is_empty() && s.names.iter().all(named);
    match statement {
        Statement::Existing(inner) => match &**inner {
            Statement::Alter(name, action) => table(name) && alters(action, &names, 0),
            _ => false,
        },
        Statement::Alter(name, action) => table(name) && alters(action, &names, 0),
        Statement::Owner(name, false, _) => table(name) || (own.sequence)(name),
        Statement::Reindex(sql::Reindex { kind, name: Some(name), concurrently: false }) => match kind {
            sql::ReindexKind::Table => table(name),
            sql::ReindexKind::Index => (own.index)(name),
            _ => false,
        },
        Statement::Cluster(s) => s.table.as_ref().map_or(false, table),
        Statement::Sequence { name, options, .. } => (own.sequence)(name) && owner(options),
        Statement::CreateIndex(s) => !s.concurrently && table(&s.table),
        Statement::DropTable(s) | Statement::DropView(s, false) => all(s, table),
        Statement::DropSequence(s) => all(s, own.sequence),
        Statement::DropIndex(s, false) => all(s, own.index),
        Statement::Truncate(names, ..) => names.iter().all(table),
        Statement::Discard(sql::Discard::All | sql::Discard::Temp) => true,
        Statement::Maintenance { vacuum: false, spec, .. } => !spec.targets.is_empty() && spec.targets.iter().all(|(n, _)| table(n)),
        _ => false,
    }
}

/// `Engine::defines_locally` for the first statement of a transaction, given
/// the session's temporary objects.
pub fn may_define_locally(statement: &Statement, session: &Temporary) -> bool {
    locally(statement, &Local { table: &|n| session.has_table(n), sequence: &|n| session.has_sequence(n),
        index: &|n| session.has_index(n), referenced: session.referenced() })
}

/// A foreign key also changes what writers of the other table have to do, so
/// that one is locked. A parent by INHERITS has to be one that nobody else
/// writes.
fn refers(s: &CreateTable, names: &Names<'_>) -> bool {
    s.parent.iter().all(|p| (names.family)(&p.0)) && s.inherits.iter().all(names.own)
        && s.constraints.iter().chain(s.columns.iter().flat_map(|c| c.constraints.iter()))
            .all(|c| references(c, names.table, Some(&s.name)))
}

fn references(constraint: &Constraint, table: Named<'_>, new: Option<&QualifiedName>) -> bool {
    match constraint {
        Constraint::Check(..) => true,
        Constraint::Foreign { parent, .. } => new == Some(parent) || table(parent),
    }
}

/// Whether an ALTER TABLE can stay private.
fn changes(name: &QualifiedName, action: &Alter, names: &Names<'_>) -> bool {
    match action {
        Alter::Attach(p, _) | Alter::Detach(p, _) => (names.family)(name) && (names.family)(p),
        _ => (names.table)(name) && alters(action, names, 0),
    }
}

fn alters(action: &Alter, names: &Names<'_>, depth: usize) -> bool {
    let column = |c: &ColumnDef| c.constraints.iter().all(|c| references(c, names.table, None));
    let deeper = depth.saturating_add(1);
    match action {
        Alter::Constraint(c, _) => references(c, names.table, None),
        Alter::Add(c) | Alter::AddMissing(c) => column(c),
        Alter::Multiple(all) => depth < 4 && all.iter().all(|a| alters(a, names, deeper)),
        Alter::Only(a) => depth < 4 && alters(a, names, deeper),
        Alter::Attach(p, _) | Alter::Detach(p, false) | Alter::Inherit(p) | Alter::NoInherit(p) => (names.own)(p),
        Alter::Detach(_, true) | Alter::AttachIndex(_) | Alter::Persistence(_) | Alter::AccessMethod(_) => false,
        _ => true,
    }
}

/// Whether a lock on the table covers a change of it. Partitions and heirs
/// are written through other tables too, and views are read through them.
pub(super) fn lockable(t: &Table) -> bool {
    t.oid >= 16384 && t.schema != temporary::TEMP && t.view.is_none() && t.part.plain()
}

/// Whether locks cover a change of the partitions that a table has, or of
/// the table that it is a partition of. Whoever writes a row of a partitioned
/// table locks the partition that the row is in.
fn divisible(t: &Table) -> bool {
    t.oid >= 16384 && t.schema != temporary::TEMP && t.view.is_none() && t.part.inherits.is_empty() && !t.part.heirs
}

/// Whether a lock covers a change of the rows of a materialized view, which
/// only REFRESH writes.
fn stored(t: &Table) -> bool {
    t.oid >= 16384 && t.schema != temporary::TEMP && t.view.as_ref().map_or(false, |v| v.materialized)
}

pub(super) fn not_private(tx: &Txn) -> SqlError {
    tx.deny();
    SqlError::new("25006", "cannot execute the statement on private definitions".to_string())
}

/// Whether the first statement of a transaction may define privately, as far
/// as its text tells. `older` says whether it may change older tables.
pub fn may_define(statement: &Statement, older: bool) -> bool {
    let any = |_: &QualifiedName| older;
    makes(statement, &Names { own: &|_| false, table: &any, family: &any, stored: &any, dropped: &any, index: &any,
        permanent: &|n| n.schema.as_deref().map_or(true, |s| !s.starts_with("pg_temp")) })
}

impl Engine {
    /// Whether the statement only touches definitions of this session, which
    /// no other one ever sees. That needs no lock at any isolation level.
    pub fn defines_locally(&self, statement: &Statement) -> bool {
        if !self.objects.events.is_empty() { return false; }
        let find = |n: &QualifiedName| namespace::key(self.resolve_schema(n), &n.name);
        locally(statement, &Local {
            table: &|n| self.tables.get(&find(n)).map_or(false, |t| t.schema == temporary::TEMP),
            sequence: &|n| self.objects.sequences.get(&find(n)).map_or(false, |s| s.schema == temporary::TEMP),
            index: &|n| {
                let schema = self.resolve_schema(n);
                schema == temporary::TEMP && self.tables.values().any(|t| t.schema == schema && t.indexes.iter().any(|x| x.spec.name == n.name))
            },
            referenced: self.temporary.referenced(),
        })
    }

    /// Let a statement of a routine that runs beside other writers change
    /// this session's own definitions. True if that has to end with it.
    pub(super) fn open_local(&mut self, statement: &Statement) -> Result<bool, SqlError> {
        let tx = self.tx()?;
        if self.reading.nested || !tx.private_writer() || tx.defining() || !self.defines_locally(statement) { return Ok(false); }
        drop(tx);
        self.define_privately(true)?;
        Ok(true)
    }

    /// How many shared definitions a private transaction has changed, if the
    /// statement should change none. CASCADE can still reach one.
    pub(super) fn local_edits(&self, statement: &Statement) -> Option<usize> {
        let tx = self.tx().ok()?;
        if tx.defining() && !tx.solitary() && locally(statement, &Local { table: &|_| true, sequence: &|_| true, index: &|_| true, referenced: false })
            && self.defines_locally(statement) { Some(tx.definition_edits()) } else { None }
    }

    /// Whether the statement can run on a private transaction. It is asked
    /// before the statement runs. A denial in the middle remains possible,
    /// and only costs the time until then. `older` says whether it may
    /// change tables that others may be using.
    pub fn defines_privately(&self, statement: &Statement, older: bool) -> bool {
        // What an event trigger would do is unknown.
        if !self.objects.events.is_empty() { return false; }
        match statement {
            Statement::Owner(n, true, _) => return self.spaces.iter().any(|(&oid, s)| s.name == n.name && self.made_here(oid)),
            Statement::Owner(n, false, _) => {
                let key = namespace::key(self.resolve_schema(n), &n.name);
                if self.objects.sequences.get(&key).map_or(false, |s| self.made_here(s.id)) { return true; }
            }
            Statement::Routine(src) => if let Ok(Utility::Alter(_, name, _, Alteration::Owner(_))) = parse_utility(src) {
                return self.candidates(&name).map_or(false, |ids| !ids.is_empty() && ids.into_iter().all(|id| self.made_here(id)));
            },
            _ => {}
        }
        makes(statement, &Names {
            own: &|n| self.owns_table(n),
            table: &|n| self.changeable(n, older && self.known(n).map_or(false, lockable)) == Some(true),
            family: &|n| self.changeable(n, older && self.known(n).map_or(false, divisible)) == Some(true),
            stored: &|n| self.changeable(n, older && self.known(n).map_or(false, stored)) == Some(true),
            dropped: &|n| self.changeable(n, older && self.known(n).map_or(false, divisible)).unwrap_or(older),
            index: &|n| self.owns_index(n, older),
            permanent: &|n| self.permanent(n),
        })
    }

    fn known(&self, name: &QualifiedName) -> Option<&Table> {
        self.tables.get(&namespace::key(self.resolve_schema(name), &name.name))
    }

    /// Whether a private statement can change the table of this name, if
    /// there is one. `covered` says so for a table that others may be using.
    fn changeable(&self, name: &QualifiedName, covered: bool) -> Option<bool> {
        self.known(name).map(|t| self.made(t) || self.private_to_session(t) || covered)
    }

    /// Lock a table that others may be using before changing it. One that a
    /// lock doesn't cover, or a change of too many rows (`rewrites`), sends
    /// the statement to the installer lease.
    pub(super) fn change_table(&self, t: &Table, mode: u8, rewrites: bool) -> Result<(), SqlError> {
        let tx = self.tx()?;
        if !tx.defining() || t.schema == temporary::TEMP || tx.owns_definition(t.oid) { return Ok(()); }
        if mode <= locks::MAINTAIN { return tx.alter_lock(t.oid, &[], mode, &t.name); }
        if !lockable(t) && !tx.solitary() || rewrites && !tx.roomy(t.oid)? { return Err(not_private(&tx)); }
        tx.alter_lock(t.oid, &self.parts(t), mode, &t.name)
    }

    /// `change_table` for a new index: nobody may write the table meanwhile,
    /// and only the keys need room.
    pub(super) fn index_table(&self, t: &Table) -> Result<(), SqlError> { self.key_table(t, locks::SHARE) }

    fn key_table(&self, t: &Table, mode: u8) -> Result<(), SqlError> {
        let tx = self.tx()?;
        if tx.defining() && t.schema != temporary::TEMP && !tx.owns_definition(t.oid) && !tx.roomy_keys(t.oid)? { return Err(not_private(&tx)); }
        drop(tx);
        self.change_table(t, mode, false)
    }

    /// `change_table` for indexes that are built again under another number:
    /// a query of someone else may be about to read the old one. While this waits
    /// for writers, readers go on. Two sessions can have SHARE at once, and the
    /// other one, which has made an index, may write next: each would wait for the
    /// other. DEFINE is had by one, and by nobody beside SHARE.
    pub(super) fn reindex_table(&self, t: &Table) -> Result<(), SqlError> {
        self.key_table(t, locks::DEFINE)?;
        self.change_table(t, locks::EXCLUSIVE, false)
    }

    /// `change_table` for the rows of a materialized view. CONCURRENTLY lets
    /// those who read it go on, and writes only what is different, which is
    /// known too late to ask whether it fits.
    pub(super) fn change_stored(&self, t: &Table, concurrently: bool) -> Result<(), SqlError> {
        let tx = self.tx()?;
        if !tx.defining() || tx.owns_definition(t.oid) { return Ok(()); }
        // Any other kind of table is refused, which needs no lock.
        if t.view.as_ref().map_or(true, |v| !v.materialized) { return Ok(()); }
        if !stored(t) && !tx.solitary() || !concurrently && !tx.roomy(t.oid)? { return Err(not_private(&tx)); }
        tx.alter_lock(t.oid, &self.parts(t), if concurrently { locks::READABLE } else { locks::EXCLUSIVE }, &t.name)
    }

    /// What goes with a table: its indexes and the sequences that it owns.
    pub(super) fn parts(&self, t: &Table) -> Vec<u32> {
        let mut parts: Vec<u32> = t.indexes.iter().map(|x| x.oid).collect();
        for s in self.owned_sequences(&t.key(), None) { parts.extend([s.id, s.heap]); }
        parts
    }

    /// `change_table` for tables that get or lose a partition, or become or
    /// stop being one, each with its mode. Statements that others run on them
    /// start over once this commits, also where the lock lets them go on.
    pub(super) fn change_partitions(&self, all: &[(&Table, u8)]) -> Result<(), SqlError> {
        let tx = self.tx()?;
        if !tx.defining() || tx.solitary() { return Ok(()); }
        let others: Vec<(&Table, u8)> = all.iter().copied()
            .filter(|(t, _)| t.schema != temporary::TEMP && !tx.owns_definition(t.oid)).collect();
        if others.iter().any(|(t, _)| !divisible(t)) { return Err(not_private(&tx)); }
        // All of them first: a lock can make the statement start over, and
        // this way it does so once.
        for (t, mode) in &others { tx.relation(t.oid, *mode, locks::WAIT, &t.name)?; }
        for (t, mode) in others {
            tx.alter_lock(t.oid, &self.parts(t), mode, &t.name)?;
            tx.reshape(t.oid)?;
        }
        Ok(())
    }

    /// What a new partition of `parent` concerns, and the lock that
    /// PostgreSQL takes: the table itself in `mode`, its default partition,
    /// which can't hold some rows any more, and the tables that its foreign
    /// keys refer to, whose writers then have more rows to look for.
    pub(super) fn beside_partition<'a>(&'a self, parent: &'a Table, mode: u8) -> Vec<(&'a Table, u8)> {
        let mut all = vec![(parent, mode)];
        for c in self.partitions(parent) {
            if attach::is_default(c) { all.extend(self.tree(c).into_iter().map(|t| (t, locks::EXCLUSIVE))); }
        }
        for rule in &parent.rules {
            let constraints::Test::Foreign(f) = &rule.test else { continue };
            if let Some(p) = self.tables.get(&f.parent) { all.extend(self.tree(p).into_iter().map(|t| (t, locks::DEFINE))); }
        }
        all
    }

    /// `change_table` for a table by its OID, without a change of its rows.
    pub(super) fn change_relation(&self, oid: u32, mode: u8) -> Result<(), SqlError> {
        self.tables.of(oid).map_or(Ok(()), |t| self.change_table(t, mode, false))
    }

    /// Deny what a private definition statement may not do, itself or in the
    /// functions that it calls. The session then runs it under the lease.
    pub(super) fn keep_private(&self, statement: &Statement) -> Result<(), SqlError> {
        if !self.tx()?.defining() || matches!(statement, Statement::Select(_) | Statement::Explain(_) | Statement::Insert(_)
            | Statement::Update(_) | Statement::Delete(_) | Statement::With(..) | Statement::Setting { .. }
            | Statement::DeclareCursor(_) | Statement::Fetch { .. } | Statement::CloseCursor(_)) { return Ok(()); }
        if self.solitary() {
            // A query around it goes on with the definitions that it began with.
            if self.reading.nested { self.tx()?.refuse(); return Err(not_private(&self.tx()?)); }
            return Ok(());
        }
        if self.defines_locally(statement)
            // A serializable transaction's DDL is not tracked for conflicts.
            || self.settings.isolation() != "serializable" && self.defines_privately(statement, true) {
            return Ok(());
        }
        Err(not_private(&self.tx()?))
    }

    /// Whether what is created under this name is not temporary.
    fn permanent(&self, name: &QualifiedName) -> bool {
        name.schema.as_deref().map_or(true, |s| !s.starts_with("pg_temp"))
            && self.creation_schema(name).map_or(true, |s| s != temporary::TEMP)
    }

    fn owns_table(&self, name: &QualifiedName) -> bool {
        self.tables.get(&namespace::key(self.resolve_schema(name), &name.name)).map_or(false, |t| self.made(t))
    }

    fn owns_index(&self, name: &QualifiedName, older: bool) -> bool {
        let schema = self.resolve_schema(name);
        self.tables.values().find(|t| t.schema == schema && t.indexes.iter().any(|x| x.spec.name == name.name))
            .map_or(older, |t| self.made(t) || self.private_to_session(t) || older && lockable(t))
    }

    /// Whether a change of the table stays in this session: it's temporary,
    /// and no stored definition names a temporary object.
    fn private_to_session(&self, t: &Table) -> bool { t.schema == temporary::TEMP && !self.temporary.referenced() }

    /// Whether the open transaction itself made this permanent table.
    pub(super) fn made(&self, table: &Table) -> bool {
        table.schema != temporary::TEMP && self.made_here(table.oid)
    }

    fn made_here(&self, oid: u32) -> bool { self.tx().map_or(false, |tx| tx.owns_definition(oid)) }

    /// Before a change of object `oid` that others may have: hold it, so that
    /// a second change waits. `what` names the thing changed, and `changed`
    /// says whether definitions loaded from one new entry have it. `again`
    /// runs the second statement on the first one's result, where PostgreSQL
    /// locks the object; otherwise it fails, where PostgreSQL only holds the
    /// catalog row.
    pub(super) fn hold_object(&self, oid: u32, what: String, again: bool,
        changed: &dyn Fn(u32, &functions_user::Catalog) -> bool) -> Result<(), SqlError> {
        let tx = self.tx()?;
        if tx.owns_definition(oid) { return Ok(()); }
        if let Some(t) = self.tables.of(oid) { tx.refer(oid, &t.name)?; }
        // No statement depends on a comment.
        if !what.starts_with('c') { tx.revise(oid); }
        let takes = |key: u32, bytes: &[u8]| {
            let mut one = functions_user::Catalog::default();
            // One that can't be read might.
            one.load(key, bytes).map_or(true, |_| changed(key, &one))
        };
        let name = format!("\0{}", what);
        if again { return tx.claim(0, &name, &takes); }
        if tx.hold(0, &name, &takes)? { return Err(store::locks::changed()); }
        Ok(())
    }

    /// Hold the name and argument types of a routine that is defined, so that
    /// two definitions of one signature wait and overloads don't. `old` is
    /// the routine that it replaces.
    pub(super) fn hold_routine(&self, schema: u32, name: &str, args: &[u32], replace: bool,
        old: Option<u32>) -> Result<(), SqlError> {
        let tx = self.tx()?;
        if let Some(oid) = old { tx.revise(oid); }
        let takes = |key: u32, bytes: &[u8]| {
            let mut one = functions_user::Catalog::default();
            one.load(key, bytes).map_or(true, |_| one.functions.values()
                .any(|f| f.schema == schema && f.name == name && signature::inputs(&f.args) == args))
        };
        if !tx.hold(schema, &format!("\0f{} {:?}", name, args), &takes)? { return Ok(()); }
        // PostgreSQL waited on the row that it replaces, or on the unique
        // index where both are new.
        if old.is_some() { return Err(store::locks::changed()); }
        if !replace { return tx.claim(schema, &format!("\0r{} {:?}", name, args), &takes); }
        Err(SqlError::new("23505", "duplicate key value violates unique constraint \"pg_proc_proname_args_nsp_index\"".to_string()))
    }

    /// Whether the statement that starts keeps its definitions private.
    pub fn define_privately(&mut self, on: bool) -> Result<(), SqlError> {
        self.batch.get_mut().as_mut().ok_or_else(no_transaction)?.define_privately(on);
        Ok(())
    }

    /// Whether the open transaction is private and the only one that can write
    /// in its database.
    pub fn solitary(&self) -> bool { self.tx().map_or(false, |tx| tx.solitary()) }

    /// Whether the statement was denied for a reason that remains when nobody
    /// else writes in the database.
    pub fn crowded(&self) -> bool { self.tx().map_or(false, |tx| tx.crowded()) }

    /// Whether the private transaction gave a table a new file.
    pub fn renewed(&self) -> bool { self.tx().map_or(false, |tx| tx.renewed()) }

    /// Whether the open transaction holds definitions that are private.
    pub fn own_definitions(&self) -> bool { self.tx().map_or(false, |tx| tx.defined() || tx.temp.redefined()) }

    /// Whether some of them are for other sessions too, once it commits.
    pub fn shares_definitions(&self) -> bool { self.tx().map_or(false, |tx| tx.defined()) }

    /// Whether it changed, privately, definitions that other sessions had.
    pub fn revises_definitions(&self) -> bool { self.tx().map_or(false, |tx| tx.revises()) }

    /// The tables of others that it changed, with their indexes.
    pub fn altered_tables(&self) -> BTreeSet<u32> { self.tx().map_or_else(|_| BTreeSet::new(), |tx| tx.altered()) }

    /// Whether the statement was denied only because someone else has
    /// committed definitions since it began.
    pub fn outdated(&self) -> bool { self.tx().map_or(false, |tx| tx.outdated()) }

    /// Let the denied statement run again as it did.
    pub fn again(&self) { if let Ok(tx) = self.tx() { tx.again(); } }

    /// A role can be dropped from another database, which doesn't see the
    /// objects that the open transaction made for it.
    fn check_roles(&self) -> Result<(), SqlError> {
        let (tx, sec) = (self.tx()?, self.sec());
        for a in sec.acls.values().filter(|a| tx.wrote_definition(a.id)) {
            let named = a.items.iter().flat_map(|g| [g.by, g.to]);
            if let Some(gone) = std::iter::once(a.owner).chain(named).find(|r| *r != 0 && !sec.roles.contains_key(r)) {
                return Err(SqlError::new("42704", format!("role {} was concurrently dropped", gone)));
            }
        }
        for p in sec.policies.iter().filter(|(&id, _)| tx.wrote_definition(id)).map(|(_, p)| p) {
            if let Some(gone) = p.roles.iter().find(|r| **r != 0 && !sec.roles.contains_key(r)) {
                return Err(SqlError::new("42704", format!("role {} was concurrently dropped", gone)));
            }
        }
        Ok(())
    }

    /// Read the definitions again: the committed ones that the transaction
    /// sees by now, with its own among them.
    pub fn merge_definitions(&mut self) -> Result<(), SqlError> {
        let (tables, spaces, mut objects) = definition::load(&self.tx()?, self.cancel.as_deref())?;
        // A private transaction doesn't know whose image it reads.
        let security = &mut objects.security;
        security.database = self.store()?.space();
        security.owner = security.databases.get(&security.database).map_or(10, |d| d.owner);
        self.tables = tables.into();
        self.spaces = spaces.into();
        self.objects = objects.into();
        self.plans = Plans::default();
        self.restore_counters();
        self.current();
        self.stale = false;
        self.check_roles()
    }
}
