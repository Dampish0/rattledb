//! A database without an image: which statements run without the installer
//! lease then, and when a transaction gives it back.
//!
//! A database that has outgrown both the memory for images and the scratch
//! file has none. Its statements then read the store itself, one after the
//! other, with the installer lease. But nobody should hold everyone up who
//! doesn't read anything at the moment. So these two need no lease:
//!
//! * A statement that names no table, such as BEGIN, SET, `SELECT 1` or a look
//!   at pg_stat_activity. It gets a snapshot without content (`store::hollow`).
//!   Should it want a row after all, it runs again with the lease.
//! * A transaction that waits for its client and has only read. It steps
//!   aside, and takes the lease again for its next statement. At READ
//!   COMMITTED that sees what others have committed by then, as it should. A
//!   transaction that keeps its snapshot can't go on if somebody has: nothing
//!   has the old rows any more. That is a serialization failure.
use super::*;
use crate::first::PATIENCE_MS;
use crate::spaces::Root;
use sql::FromItem;

/// How many ms a transaction that keeps its snapshot waits for its client before
/// it steps aside. One that sends its next statement at once can't lose its
/// snapshot, so reports of several statements get through.
const HOLD: u64 = 100;

/// How many later statements of a message have their pages loaded before the
/// first one runs. The pages of too many could push each other out again.
const AHEAD: usize = 64;

/// A statement that changes no more rows than these does it without an image
/// in some ms.
const FEW: usize = 1000;

/// How many ms it takes about to change the rows of a page without an image:
/// some 150 short ones, each with its entries in two indexes.
const PAGE_MS: u64 = 1;

/// Whether the statement only touches the session until it commits.
pub(super) fn controls(stmt: &Statement, ddl: bool) -> bool {
    matches!(stmt,Statement::Start(_) | Statement::Begin | Statement::BeginReadOnly |
        Statement::BeginReadWrite | Statement::Setting { .. } | Statement::Savepoint(_) |
        Statement::Release(_) | Statement::RollbackTo(_) | Statement::SetConstraints(..) |
        // A cursor's rows were read when it was opened.
        Statement::Fetch { .. } | Statement::CloseCursor(_) |
        // They only touch the session until it commits.
        Statement::Listen(_) | Statement::Unlisten(_) | Statement::Notify(..))
        // A pooler's DISCARD ALL must not queue behind another writer.
        || matches!(stmt,Statement::Discard(_)) && !ddl
}

/// Whether a query names no table but those of the system, most of which are
/// made from what is in memory. Any other one, in a subquery or in a function,
/// shows when it runs. A SELECT of nothing stands for the work of a command on
/// the store (`analyzing::reading`).
pub(super) fn bare(stmt: &Statement) -> bool {
    let Statement::Select(s) = stmt else { return false; };
    !s.items.is_empty() && s.ctes.is_empty() && s.set.is_none() && s.locks.is_empty() && s.from.iter().all(|item| system(item))
}

fn system(item: &FromItem) -> bool {
    item.tables().iter().all(|t| t.derived.is_none() && (t.function.is_some() || !t.rows_from.is_empty() || t.name.name.starts_with("pg_")
        || t.name.schema.as_deref() == Some("information_schema")))
}

/// A transaction that keeps its snapshot has lost it.
fn overtaken() -> SqlError {
    locks::stale().with_detail("The database has outgrown the memory and the scratch file for snapshots, so a transaction can't go on with its snapshot once another one has committed.".to_string())
        .with_hint("Retry the transaction, or raise RATTLEDB_SNAPSHOT_SCRATCH_BYTES.".to_string())
}

/// The transaction gets rows of commit `csn` again, and had them last after
/// commit `since`.
pub(super) fn resume(since: &mut Option<Csn>, db: Option<&Engine>, csn: Csn, repeatable: bool) -> Result<(),SqlError> {
    let Some(at) = since.take() else { return Ok(()); };
    if at == csn { return Ok(()); }
    if repeatable { return Err(overtaken()); }
    if let Some(db) = db { db.displaced(); }
    Ok(())
}

/// Whoever is reviving its database, until that is done or has failed.
struct Reviving<'a>(&'a Space);

impl Drop for Reviving<'_> {
    fn drop(&mut self) { self.0.lock().reviving = false; }
}

impl Batch<'_> {
    /// Load the pages that the later statements of a message point to, before
    /// one of them takes the lease. The first one does that by itself.
    pub(crate) fn look_ahead(&self, later: &[Statement]) {
        if later.is_empty() || self.lease.is_some() { return; }
        let rows: Vec<_> = {
            let root = self.space.lock();
            if root.image.is_some() { return; }
            later.iter().take(AHEAD).filter_map(|stmt| root.schema.sought(stmt,&[])).collect()
        };
        for rows in rows { self.space.store.look_ahead(rows.table,rows.index,&rows.spec,&rows.key); }
    }

    /// How many ms a statement waits at most for the first image, if that is
    /// being made. A transaction does without it until its first statement
    /// that needs rows, `first` being the one that begins it.
    ///
    /// By itself a statement goes on at once, unless it changes many rows: a
    /// row at a time, each with its index entries, that takes 10 to 20 times
    /// as long as with an image, and all others wait for it. It waits about
    /// as long as it would take then. So it loses little if the image of a
    /// very large database takes much longer than that.
    pub(super) fn patience(&self, stmt: &Statement, ddl: bool, first: bool, given: &[types::Value]) -> u64 {
        // One with session locks could be what the image waits for.
        if !self.space.is_unready() || self.lease.is_some() || !self.holds.is_empty() { return 0; }
        if first && ddl { return if engine::may_define(stmt,true) { PATIENCE_MS } else { 0 }; }
        if !first && !self.space.locks.held(self.settings.pid).is_empty() { return 0; }
        if self.status == b'T' { return if first || controls(stmt,ddl) || bare(stmt) { 0 } else { PATIENCE_MS }; }
        if ddl { return 0; }
        let sweeps = self.space.lock().schema.sweeps(stmt,given);
        let store = &self.space.store;
        let mut pages = 0u64;
        for s in sweeps {
            if s.key.map_or(false,|k| !store.has_many(k.table,k.index,&k.spec,&k.key,FEW)) { continue; }
            let own = store.pages(&s.tables);
            pages = pages.saturating_add(s.joined.map_or(own,|j| own.min(store.pages(&j))));
        }
        pages.saturating_mul(PAGE_MS).min(PATIENCE_MS)
    }

    /// Give a database without a snapshot one that reads the store, before a
    /// statement needs rows: after a commit that was too large to follow, after
    /// a snapshot that was given up, or a start whose image didn't fit.
    /// Otherwise this statement and all others would take turns until somebody
    /// commits while nobody else writes, and an open transaction of a few rows
    /// would keep every reader waiting.
    ///
    /// It doesn't happen while a transaction with private changes is open: that
    /// has locked its rows by numbers that a new snapshot doesn't know.
    pub(super) fn revive(&self, client: &Client, stream: &TcpStream) -> Result<(),SqlError> {
        let (space,pid) = (&self.space,self.settings.pid);
        let limit = space.budget.limit();
        if limit == 0 || self.was_standby || self.standby() { return Ok(()); }
        loop {
            let mut root = space.lock();
            if root.image.as_ref().map_or(false,SnapshotGuard::is_lost) && root.drop_lost(limit) { space.locks.publish(None); }
            if !root.is_vacant() || root.offline || root.making.is_some() || root.queued || root.newest_csn() < root.aground { return Ok(()); }
            if !root.reviving {
                if space.locks.held(pid).iter().any(|(r,_)| matches!(r,Resource::Writers)) { return Ok(()); }
                root.reviving = true;
                break;
            }
            drop(root);
            // Otherwise it would be one of those that take turns.
            self.wait_check(stream)?;
            std::thread::sleep(Duration::from_millis(1));
        }
        let _turn = Reviving(space);
        let mark = client.manager.mark(pid);
        // Nobody else writes, and nobody can begin to.
        let alone = client.acquire(Resource::Writers,locks::EXCLUSIVE,locks::SKIP,"writers")?;
        let done = if alone { self.shared.enter(|| self.wait_check(stream)).and_then(|_lease| self.shared.go_live(space)) } else { Ok(()) };
        client.manager.rewind(pid,mark);
        done
    }

    /// Whether the statement runs on a snapshot without content: the database
    /// has no image, or none that the transaction may go on with, and it needs
    /// no rows. An error if it does and the transaction has lost its snapshot.
    pub(super) fn is_apart(&mut self, stmt: &Statement, text: &str, control: bool, repeatable: bool) -> Result<bool,SqlError> {
        if self.pinned.is_some() { return Ok(false); }
        let (vacant,effects) = {
            let root = self.space.lock();
            let lost = repeatable && self.since.map_or(false,|at| at != root.newest_csn());
            if lost && !control && !bare(stmt) {
                // The error tells of a commit that may not be on disk.
                if let Some(seen) = self.space.ahead_of_disk(&root) { self.floor.raise(&seen); }
                return Err(overtaken());
            }
            (root.image.is_none() || lost,root.effects.clone())
        };
        if !vacant { return Ok(false); }
        // What it has changed goes on with the snapshot that it belongs to.
        Ok(control || bare(stmt) && !self.db.as_ref().map_or(false,Engine::pending) && self.verdicts.of(&effects,text).read)
    }

    /// The snapshot that such a statement gets, or None if it goes on with the
    /// one it has. One that a transaction keeps for its queries has the newest
    /// commit, on disk or not: a state before it could never be read any more.
    pub(super) fn hollow(&self, root: &Root<'_>, data: bool, repeatable: bool) -> Option<SnapshotGuard> {
        if self.db.as_ref().map_or(false,|db| db.pending() || repeatable && self.since.is_some() && db.is_hollow()) { return None; }
        if data && repeatable {
            if let Some(seen) = self.space.ahead_of_disk(root) { self.floor.raise(&seen); }
        }
        Some(self.space.store.hollow(&self.space.budget,root.csn,root.version,self.floor().as_ref()))
    }

    /// How long to wait for the client before `step_aside`, or None if that
    /// wouldn't do anything.
    pub fn holds_up(&self) -> Option<Duration> {
        if self.status == b'I' { return None; }
        if self.lease.is_none() { return if self.since.is_some() && self.keeps_snapshot() { Some(Duration::ZERO) } else { None }; }
        Some(if self.keeps_snapshot() { Duration::from_millis(HOLD) } else { Duration::ZERO })
    }

    /// A transaction that has lost its snapshot as soon as anybody commits has
    /// no use for locks that only keep the definitions as they are.
    fn unlock_definitions(&self) {
        let (locks,pid) = (&self.space.locks,self.settings.pid);
        for (r,mode) in locks.held(pid) {
            if matches!(r,Resource::Schema) || matches!(r,Resource::Table(_)) && mode == locks::ACCESS { locks.forget(pid,&r); }
        }
    }

    pub fn keeps_snapshot(&self) -> bool { matches!(self.settings.isolation(),"repeatable read"|"serializable") }

    /// Let others have the store while this transaction does nothing with it,
    /// if it has changed nothing and locked nothing that a writer could wait
    /// for with the lease. With an image nobody but writers waits for it.
    pub fn step_aside(&mut self) -> Result<(),SqlError> {
        if self.lease.is_none() {
            if self.since.is_some() && self.keeps_snapshot() && !self.locked && self.db.as_ref().map_or(false,Engine::is_hollow) { self.unlock_definitions(); }
            return Ok(());
        }
        if self.invalid || self.ddl || self.vacuum || self.secluded || self.pinned.is_some()
            || self.two_phase.preparing.is_some() || self.two_phase.resolving.is_some() || self.leaving { return Ok(()); }
        let (csn,version) = {
            let root = self.space.lock();
            if root.image.is_some() || root.offline { return Ok(()); }
            (root.newest_csn(),root.version)
        };
        let light = |(r,mode): &(Resource,u8)| match r {
            // Who waits for an advisory lock seldom has the lease.
            Resource::Writers | Resource::Advisory(..) => true,
            Resource::Schema => matches!(*mode,locks::ACCESS | locks::ROW_EXCLUSIVE),
            Resource::Table(_) => *mode == locks::ACCESS,
            _ => false,
        };
        let pid = self.settings.pid;
        if self.locked && self.keeps_snapshot() || !self.space.locks.held(pid).iter().all(light) { return Ok(()); }
        let db = self.db.as_mut().ok_or_else(missing)?;
        if !db.untouched() { return Ok(()); }
        self.invalid = true;
        db.step_aside(&self.space.budget,csn,version)?;
        self.invalid = false;
        self.since = Some(csn);
        self.lease = None;
        self.space.locks.forget(pid,&Resource::Writers);
        if self.keeps_snapshot() { self.unlock_definitions(); }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_bare(text: &str) -> bool {
        match sql::parse(text) { Ok(all) => all.iter().all(bare), Err(e) => panic!("{}", e.message) }
    }

    #[test]
    fn a_query_without_tables_is_bare() {
        for text in ["select 1", "select now(), current_user", "select * from generate_series(1, 3)",
            "select count(*) from pg_stat_activity", "select 1 from information_schema.tables"] { assert!(is_bare(text)); }
        for text in ["select from t", "select * from t", "select 1 from pg_class, t", "with a as (select 1) select * from a",
            "select 1 union select 2", "select * from (select 1) a", "delete from t", "select"] { assert!(!is_bare(text)); }
    }

    #[test]
    fn a_snapshot_is_lost_with_the_next_commit() {
        let mut since = Some(4);
        assert!(resume(&mut since,None,4,true).is_ok() && since.is_none());
        assert!(resume(&mut since,None,9,true).is_ok());
        since = Some(4);
        assert!(resume(&mut since,None,5,false).is_ok() && since.is_none());
        since = Some(4);
        assert!(matches!(resume(&mut since,None,5,true), Err(e) if e.code == "40001" && e.hint.is_some()));
    }
}
