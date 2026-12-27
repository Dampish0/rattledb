//! Snapshots without content, for a database that has no image.
//!
//! Without an image a statement reads the store itself, and only the session
//! with the installer lease may do that. But many statements read no row at
//! all, and a transaction that waits for its client reads nothing either. Both
//! get a *hollow* snapshot: it says after which commit it was made and which
//! transactions ran then, and has no relation. Whoever looks for one in it is
//! denied like a reader that reaches a write, and the session runs the
//! statement again with the store.
//!
//! A physical writer that has changed nothing can go back to such a snapshot
//! (`step_aside`), so that others get the store while its client thinks.
use super::*;
use crate::running::Moment;

fn invalid() -> SqlError { SqlError::new("25P02", "transaction is not usable".to_string()) }

impl Store {
    /// The snapshot of commit `csn` without content. The caller keeps others
    /// from publishing a commit meanwhile.
    pub fn hollow(&self, budget: &Budget, csn: Csn, schema: u64) -> SnapshotGuard {
        SnapshotGuard::hollow(budget, csn, schema, Moment::now(&self.inner, None))
    }
}

impl Txn {
    /// The snapshot, for what can't fail. One without content denies the
    /// statement, whose result then doesn't count.
    pub(crate) fn filled(&self) -> Option<&SnapshotGuard> {
        let view = self.snapshot.as_ref()?;
        if view.is_hollow() { let _ = self.fallback(); return None; }
        Some(view)
    }

    /// Whether this reads a snapshot without content.
    pub fn is_hollow(&self) -> bool { self.snapshot.as_ref().map_or(false, SnapshotGuard::is_hollow) }

    /// Whether this is the physical writer and has done nothing that the store
    /// or another session knows of.
    pub fn untouched(&self) -> bool {
        self.owner.is_some() && self.snapshot.is_none() && !self.failed && !self.wrote() && self.early.get() == 0
            && !self.local_write && !self.shared_write && !self.force_sync && self.held.is_empty() && !self.pending()
    }

    /// Give the store back and go on as a reader of a snapshot of commit `csn`
    /// without content, with the same temporary tables, locks and savepoints.
    /// Only if it is `untouched`.
    pub fn step_aside(&mut self, budget: &Budget, csn: Csn, schema: u64, marks: &mut [Mark]) -> Result<(), SqlError> {
        if !self.untouched() { return Err(invalid()); }
        let db = self.owner.clone().ok_or_else(invalid)?;
        // The lease still says that this one runs.
        let moment = Moment::now(&db, None).without(self.xid);
        self.commit()?;
        let mut reader = Txn::reader(SnapshotGuard::hollow(budget, csn, schema, moment));
        reader.temp = std::mem::take(&mut self.temp);
        reader.ssi = self.ssi.take();
        reader.locks = self.locks.take();
        reader.sequencer = self.sequencer.take();
        for mark in marks {
            let mut new = reader.mark();
            new.locks = mark.locks;
            new.temporary = mark.temporary;
            *mark = new;
        }
        *self = reader;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::scratch;
    use types::Value;

    fn ok<T>(r: Result<T, SqlError>) -> T {
        match r { Ok(v) => v, Err(e) => panic!("{} {}", e.code, e.message) }
    }

    fn row(n: i32) -> Vec<Value> { vec![Value::Int4(n)] }

    fn filled(name: &str) -> (Store, u32, Tid) {
        let db = ok(Store::open(&scratch(name), Options::default()));
        let mut tx = ok(db.begin());
        let rel = ok(tx.create_relation());
        ok(tx.catalog_put(rel, b"table"));
        let tid = ok(tx.insert(rel, &row(1)));
        ok(tx.commit());
        (db, rel, tid)
    }

    #[test]
    fn a_hollow_snapshot_denies_every_relation() {
        let (db, rel, tid) = filled("hollow_denies");
        let root = db.hollow(&Budget::new(1 << 20), 7, 1);
        assert!(root.is_hollow() && root.changes().csn == 7);
        let tx = Txn::reader(root);
        assert!(tx.is_hollow() && !tx.denied() && !tx.untouched());
        assert!(tx.get(rel, tid).is_err() && tx.denied());
    }

    /// Another writer gets the store while the first one is still open, and the
    /// first one can no longer read what isn't its own.
    #[test]
    fn a_reader_steps_aside() {
        let (db, rel, tid) = filled("hollow_aside");
        let budget = Budget::new(1 << 20);
        let mut first = ok(db.begin());
        assert!(ok(first.get(rel, tid)) == Some(row(1)) && first.untouched());
        let mut marks = [first.mark()];
        ok(first.step_aside(&budget, 1, 1, &mut marks));
        assert!(first.is_hollow());
        let mut second = ok(db.begin());
        let moved = ok(second.update(rel, tid, &row(2)));
        ok(second.commit());
        assert!(first.get(rel, tid).is_err() && first.denied());
        ok(first.commit());
        let third = ok(db.begin());
        assert!(ok(third.get(rel, moved)) == Some(row(2)));
    }

    #[test]
    fn a_writer_keeps_the_store() {
        let (db, rel, tid) = filled("hollow_writer");
        let mut tx = ok(db.begin());
        let moved = ok(tx.update(rel, tid, &row(3)));
        assert!(!tx.untouched());
        assert!(tx.step_aside(&Budget::new(1 << 20), 1, 1, &mut []).is_err());
        assert!(!tx.is_hollow() && ok(tx.get(rel, moved)) == Some(row(3)));
        ok(tx.commit());
    }
}
