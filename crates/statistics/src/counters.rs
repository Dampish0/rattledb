//! Cumulative statistics behind `pg_stat_user_tables`, `pg_stat_user_indexes`
//! and the `pg_stat_get_*` functions.
//!
//! Counters live in memory, shared by every session of the process through one
//! `Hub` that keeps a separate book per database: relation OIDs repeat across
//! databases made from one template, and PostgreSQL's pg_stat views show only
//! the current database. They are not durable and start at zero after a restart (PostgreSQL
//! also discards them after a crash). A session gathers its counts in a
//! `Pending` book while a transaction runs and moves them into the hub when the
//! transaction ends, so other sessions see them only then, as in PostgreSQL.
//! Row counts follow PostgreSQL's rules: `n_tup_*` and scan counters count work
//! even if the transaction rolls back, while `n_live_tup` and `n_dead_tup` move
//! with the outcome. Everything here is total: no counter can fail or overflow.
//!
//! Nearly every statement reads some table, so counting its scan must not make
//! sessions wait for each other: a transaction that only read adds its counts to
//! one of the hub's trays, which few sessions share. Whoever looks at the books
//! or takes something out of them empties the trays into them first.
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// One table's counters, in the order of `pg_stat_user_tables`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableCount {
    pub seq_scan: i64,
    pub seq_tup_read: i64,
    pub idx_scan: i64,
    pub idx_tup_fetch: i64,
    pub ins: i64,
    pub upd: i64,
    pub del: i64,
    pub hot: i64,
    pub newpage: i64,
    pub live: i64,
    pub dead: i64,
    pub modified: i64,
    pub ins_since_vacuum: i64,
    /// Microseconds since 2000-01-01, zero when never.
    pub last_seq: i64,
    pub last_idx: i64,
    pub last_vacuum: i64,
    pub last_analyze: i64,
    pub vacuum_count: i64,
    pub analyze_count: i64,
    /// Those of autovacuum, which the two above leave out.
    pub last_autoanalyze: i64,
    pub autoanalyze_count: i64,
}

/// One index's counters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IndexCount {
    pub scans: i64,
    pub tup_read: i64,
    pub tup_fetch: i64,
    pub last: i64,
}

#[derive(Default)]
pub struct Book {
    tables: BTreeMap<u32, TableCount>,
    indexes: BTreeMap<u32, IndexCount>,
}

type Books = BTreeMap<u32, Book>;

/// How many trays a hub has.
const TRAYS: usize = 64;

/// What sessions have counted while they only read, still to be added to the
/// books. It has a cache line of its own.
#[derive(Default)]
#[repr(align(128))]
struct Tray {
    /// Set while the counts are locked, so whoever finds it unset has seen
    /// everything that was put here before.
    filled: AtomicBool,
    counts: Mutex<Books>,
}

/// Process-wide totals, one book per database OID.
pub struct Hub {
    books: Mutex<Books>,
    trays: Vec<Tray>,
    /// How many sessions have been given a tray.
    given: AtomicUsize,
}

impl Default for Hub {
    fn default() -> Hub {
        Hub { books: Mutex::default(), trays: (0..TRAYS).map(|_| Tray::default()).collect(), given: AtomicUsize::new(0) }
    }
}

impl Hub {
    /// The next session's tray.
    fn give(&self) -> usize { self.given.fetch_add(1, Ordering::Relaxed) % TRAYS }

    /// The books with everything in them that the trays hold.
    fn settled(&self) -> Option<MutexGuard<'_, Books>> {
        let mut books = self.books.lock().ok()?;
        for tray in &self.trays {
            if !tray.filled.load(Ordering::Acquire) { continue; }
            let Ok(mut counts) = tray.counts.lock() else { continue };
            tray.filled.store(false, Ordering::Release);
            let counts = std::mem::take(&mut *counts);
            for (database, from) in counts {
                let to = books.entry(database).or_default();
                for (id, c) in from.tables { to.tables.entry(id).or_default().gain(&c); }
                for (id, c) in from.indexes { to.indexes.entry(id).or_default().gain(&c); }
            }
        }
        Some(books)
    }
}

#[derive(Default)]
struct Delta {
    ins: i64,
    upd: i64,
    del: i64,
    /// All rows went before these changes.
    emptied: bool,
}

/// A session's unflushed work: counts, and the row changes whose effect on
/// `n_live_tup`/`n_dead_tup` depends on commit or abort. A session comes back
/// to the same few relations, so their entries stay when the counts have been
/// passed on, and are zero.
#[derive(Default)]
struct Pending {
    /// Whether anything was counted since.
    busy: bool,
    tables: BTreeMap<u32, TableCount>,
    indexes: BTreeMap<u32, IndexCount>,
    /// inserted, updated, deleted per table in this transaction.
    changes: BTreeMap<u32, Delta>,
    /// ANALYZE/VACUUM effects, applied at flush after the counts.
    after: Vec<(u32, Box<dyn Fn(&mut TableCount) + Send>)>,
}

/// How many entries stay in a `Pending` at most.
const KEPT: usize = 8;

impl Pending {
    fn wipe(&mut self) {
        self.busy = false;
        if self.tables.len() > KEPT { self.tables.clear(); }
        if self.indexes.len() > KEPT { self.indexes.clear(); }
        for t in self.tables.values_mut() { *t = TableCount::default(); }
        for i in self.indexes.values_mut() { *i = IndexCount::default(); }
        if !self.changes.is_empty() { self.changes.clear(); }
        if !self.after.is_empty() { self.after.clear(); }
    }

    /// Whether it holds only what scans count.
    fn reads(&self) -> bool { self.changes.is_empty() && self.after.is_empty() }
}

impl TableCount {
    /// Add the counts of `c` that the outcome of its transaction doesn't matter for.
    fn gain(&mut self, c: &TableCount) {
        add(&mut self.seq_scan, c.seq_scan);
        add(&mut self.seq_tup_read, c.seq_tup_read);
        add(&mut self.idx_scan, c.idx_scan);
        add(&mut self.idx_tup_fetch, c.idx_tup_fetch);
        add(&mut self.ins, c.ins);
        add(&mut self.upd, c.upd);
        add(&mut self.del, c.del);
        add(&mut self.hot, c.hot);
        add(&mut self.newpage, c.newpage);
        add(&mut self.ins_since_vacuum, c.ins_since_vacuum);
        self.last_seq = self.last_seq.max(c.last_seq);
        self.last_idx = self.last_idx.max(c.last_idx);
    }
}

impl IndexCount {
    fn gain(&mut self, c: &IndexCount) {
        add(&mut self.scans, c.scans);
        add(&mut self.tup_read, c.tup_read);
        add(&mut self.tup_fetch, c.tup_fetch);
        self.last = self.last.max(c.last);
    }
}

/// What an `Engine` holds: the shared hub and this session's pending counts.
#[derive(Default)]
pub struct Counters {
    hub: Arc<Hub>,
    /// The database this session's relation OIDs belong to.
    database: Cell<u32>,
    /// Counts of this session's temporary relations. They never reach the hub:
    /// every session numbers its temporary relations from the same top OIDs.
    local: RefCell<Book>,
    /// `pg_stat_statements` entries, shared like the hub.
    pub statements: Arc<crate::statements::Book>,
    pending: RefCell<Pending>,
    /// Which of the hub's trays takes the counts, once there were any.
    tray: Cell<Option<usize>>,
}

fn add(a: &mut i64, b: i64) { *a = a.saturating_add(b); }

/// Session-private relations (temporary tables and their indexes) are numbered down from `u32::MAX`.
pub fn is_local(id: u32) -> bool { id > 0xf000_0000 }

fn pick<'a>(hub: &'a mut Book, local: &'a mut Book, id: u32) -> &'a mut Book {
    if is_local(id) { local } else { hub }
}

impl Counters {
    /// A handle for a derived engine: same totals, empty pending book.
    pub fn share(&self) -> Counters {
        Counters { hub: self.hub.clone(), database: Cell::new(self.database.get()), local: RefCell::new(Book::default()), statements: self.statements.clone(), pending: RefCell::new(Pending::default()), tray: Cell::new(None) }
    }

    /// Make this what `from.share()` gives.
    pub fn follow(&mut self, from: &Counters) {
        if !Arc::ptr_eq(&self.hub,&from.hub) { self.hub = from.hub.clone(); self.tray.set(None); }
        if !Arc::ptr_eq(&self.statements,&from.statements) { self.statements = from.statements.clone(); }
        self.database.set(from.database.get());
        let local = self.local.get_mut();
        if !local.tables.is_empty() { local.tables.clear(); }
        if !local.indexes.is_empty() { local.indexes.clear(); }
        let pending = self.pending.get_mut();
        if pending.busy { pending.wipe(); }
    }

    /// Binds this session to a database's book.
    pub fn set_database(&self, database: u32) { self.database.set(database); }

    pub fn database(&self) -> u32 { self.database.get() }

    /// DROP DATABASE: its counters go with it, so a reused OID starts at zero.
    pub fn forget_database(&self, database: u32) {
        if let Some(mut all) = self.hub.settled() { all.remove(&database); }
    }

    /// The shared book of this session's database and its temporary-relation book.
    fn books<R>(&self, f: impl FnOnce(&mut Book, &mut Book) -> R) -> Option<R> {
        let mut all = self.hub.settled()?;
        let Ok(mut local) = self.local.try_borrow_mut() else { return None };
        Some(f(all.entry(self.database.get()).or_default(), &mut local))
    }

    /// Reads the shared book of this session's database.
    fn shared<R>(&self, f: impl FnOnce(&Book) -> Option<R>) -> Option<R> {
        self.hub.settled().and_then(|all| all.get(&self.database.get()).and_then(f))
    }

    fn pend<R>(&self, f: impl FnOnce(&mut Pending) -> R) -> Option<R> {
        self.pending.try_borrow_mut().ok().map(|mut p| { p.busy = true; f(&mut p) })
    }

    /// A sequential scan that lands in the shared totals at once (index builds).
    pub fn scan_now(&self, table: u32, now: i64, rows: i64) {
        self.books(|hub, local| {
            let t = pick(hub, local, table).tables.entry(table).or_default();
            add(&mut t.seq_scan, 1);
            add(&mut t.seq_tup_read, rows);
            t.last_seq = now;
        });
    }

    /// A heap scan began: sequential when `index` is `None`.
    pub fn scan(&self, table: u32, index: Option<u32>, now: i64) {
        self.pend(|p| match index {
            None => {
                let t = p.tables.entry(table).or_default();
                add(&mut t.seq_scan, 1);
                t.last_seq = now;
            }
            Some(ix) => {
                let t = p.tables.entry(table).or_default();
                add(&mut t.idx_scan, 1);
                t.last_idx = now;
                let i = p.indexes.entry(ix).or_default();
                add(&mut i.scans, 1);
                i.last = now;
            }
        });
    }

    /// Tuples a scan handed back: heap tuples for a sequential scan; for an
    /// index scan the index entries (`read`) and the heap tuples fetched
    /// through the index itself (`fetch`). Every index entry that led to a heap
    /// tuple counts on the table.
    pub fn tuples(&self, table: u32, index: Option<u32>, read: i64, fetch: i64) {
        self.pend(|p| match index {
            None => add(&mut p.tables.entry(table).or_default().seq_tup_read, read),
            Some(ix) => {
                add(&mut p.tables.entry(table).or_default().idx_tup_fetch, read);
                let i = p.indexes.entry(ix).or_default();
                add(&mut i.tup_read, read);
                add(&mut i.tup_fetch, fetch);
            }
        });
    }

    /// How many tuples of `table` have been read that this session hasn't
    /// passed on to the totals.
    pub fn read_of(&self, table: u32) -> i64 {
        self.pending.try_borrow().map_or(0, |p| p.tables.get(&table).map_or(0, |t| t.seq_tup_read.saturating_add(t.idx_tup_fetch)))
    }

    /// So many scans of `index` until `now` that found `rows` rows together.
    pub fn lookups(&self, table: u32, index: u32, scans: i64, rows: i64, now: i64) {
        self.pend(|p| {
            let t = p.tables.entry(table).or_default();
            add(&mut t.idx_scan, scans);
            add(&mut t.idx_tup_fetch, rows);
            t.last_idx = now;
            let i = p.indexes.entry(index).or_default();
            add(&mut i.scans, scans);
            add(&mut i.tup_read, rows);
            add(&mut i.tup_fetch, rows);
            i.last = now;
        });
    }

    pub fn inserted(&self, table: u32) { self.inserted_many(table, 1); }

    pub fn inserted_many(&self, table: u32, rows: i64) {
        self.pend(|p| {
            let t = p.tables.entry(table).or_default();
            add(&mut t.ins, rows);
            add(&mut t.ins_since_vacuum, rows);
            add(&mut p.changes.entry(table).or_default().ins, rows);
        });
    }

    /// `hot` when the new version stayed on the old tuple's page and no index entry changed.
    pub fn updated(&self, table: u32, hot: bool, same_page: bool) {
        self.pend(|p| {
            let t = p.tables.entry(table).or_default();
            add(&mut t.upd, 1);
            if hot { add(&mut t.hot, 1); }
            if !same_page { add(&mut t.newpage, 1); }
            add(&mut p.changes.entry(table).or_default().upd, 1);
        });
    }

    /// `updated` for rows that all stay on their pages and in their indexes.
    pub fn updated_many(&self, table: u32, rows: i64) { self.updated_some(table, rows, 0); }

    /// The same if so many of them have other keys in an index.
    pub fn updated_some(&self, table: u32, rows: i64, changed: i64) {
        self.pend(|p| {
            let t = p.tables.entry(table).or_default();
            add(&mut t.upd, rows);
            add(&mut t.hot, rows.saturating_sub(changed));
            add(&mut p.changes.entry(table).or_default().upd, rows);
        });
    }

    pub fn deleted(&self, table: u32) { self.deleted_many(table, 1); }

    pub fn deleted_many(&self, table: u32, rows: i64) {
        self.pend(|p| {
            let t = p.tables.entry(table).or_default();
            add(&mut t.del, rows);
            add(&mut p.changes.entry(table).or_default().del, rows);
        });
    }

    /// TRUNCATE took all rows. As in PostgreSQL, none of them counts as
    /// deleted, and with COMMIT the table has neither live nor dead ones.
    pub fn truncated(&self, table: u32) {
        self.pend(|p| {
            p.changes.insert(table, Delta { emptied: true, ..Delta::default() });
        });
    }

    /// ANALYZE finished: the live count is what it saw, the modification count restarts.
    pub fn analyzed(&self, table: u32, live: i64, now: i64, automatic: bool) {
        self.pend(|p| p.after.push((table, Box::new(move |t| {
            t.live = live;
            t.modified = 0;
            if automatic {
                t.last_autoanalyze = now;
                add(&mut t.autoanalyze_count, 1);
            } else {
                t.last_analyze = now;
                add(&mut t.analyze_count, 1);
            }
        }))));
    }

    /// VACUUM finished: no dead tuples remain.
    pub fn vacuumed(&self, table: u32, live: i64, now: i64) {
        self.pend(|p| p.after.push((table, Box::new(move |t| {
            t.live = live;
            t.dead = 0;
            t.ins_since_vacuum = 0;
            t.last_vacuum = now;
            add(&mut t.vacuum_count, 1);
        }))));
    }

    /// The table or index no longer exists.
    pub fn forget(&self, table: u32, indexes: &[u32]) {
        self.books(|hub, local| {
            pick(hub, local, table).tables.remove(&table);
            for i in indexes { pick(hub, local, *i).indexes.remove(i); }
        });
        self.pend(|p| {
            p.tables.remove(&table);
            p.changes.remove(&table);
            p.after.retain(|a| a.0 != table);
        });
    }

    /// The index no longer exists.
    pub fn forget_index(&self, index: u32) {
        self.books(|hub, local| { pick(hub, local, index).indexes.remove(&index); });
        self.pend(|p| { p.indexes.remove(&index); });
    }

    /// Transaction end: counts always land; live/dead follow `commit`.
    pub fn flush(&self, commit: bool) {
        let Ok(mut p) = self.pending.try_borrow_mut() else { return };
        // Without any there is no reason to queue for the totals.
        if !p.busy { return; }
        let Ok(mut local) = self.local.try_borrow_mut() else { return };
        let database = self.database.get();
        if p.reads() {
            let place = self.tray.get().unwrap_or_else(|| self.hub.give());
            self.tray.set(Some(place));
            if let Some(tray) = self.hub.trays.get(place) {
                if let Ok(mut counts) = tray.counts.lock() {
                    Self::land(counts.entry(database).or_default(), &mut local, &p, commit);
                    tray.filled.store(true, Ordering::Release);
                }
            }
        } else if let Ok(mut all) = self.hub.books.lock() {
            Self::land(all.entry(database).or_default(), &mut local, &p, commit);
        }
        p.wipe();
    }

    fn land(hub: &mut Book, local: &mut Book, p: &Pending, commit: bool) {
        for (&id, c) in &p.tables {
            if *c != TableCount::default() { pick(hub, local, id).tables.entry(id).or_default().gain(c); }
        }
        for (&id, c) in &p.indexes {
            if *c != IndexCount::default() { pick(hub, local, id).indexes.entry(id).or_default().gain(c); }
        }
        for (&id, d) in &p.changes {
            let (ins, upd, del) = (d.ins, d.upd, d.del);
            let t = pick(hub, local, id).tables.entry(id).or_default();
            if commit {
                if d.emptied { t.live = 0; t.dead = 0; }
                add(&mut t.modified, ins.saturating_add(upd).saturating_add(del));
                add(&mut t.live, ins.saturating_sub(del));
                add(&mut t.dead, upd.saturating_add(del));
            } else {
                add(&mut t.dead, ins.saturating_add(upd));
            }
            t.live = t.live.max(0);
        }
        if commit {
            for (id, f) in &p.after { f(pick(hub, local, *id).tables.entry(*id).or_default()); }
        }
    }

    pub fn table(&self, id: u32) -> Option<TableCount> {
        if is_local(id) { return self.local.try_borrow().ok().and_then(|b| b.tables.get(&id).cloned()); }
        self.shared(|b| b.tables.get(&id).cloned())
    }

    pub fn index(&self, id: u32) -> Option<IndexCount> {
        if is_local(id) { return self.local.try_borrow().ok().and_then(|b| b.indexes.get(&id).cloned()); }
        self.shared(|b| b.indexes.get(&id).cloned())
    }

    /// `pg_stat_reset()`: the current database only, as in PostgreSQL.
    pub fn reset(&self) {
        if let Some(mut all) = self.hub.settled() { all.remove(&self.database.get()); }
        if let Ok(mut b) = self.local.try_borrow_mut() { *b = Book::default(); }
    }

    /// `pg_stat_reset_single_table_counters(oid)`: a table or an index. As in
    /// PostgreSQL 17 the whole entry is zeroed, `n_live_tup` and `n_dead_tup`
    /// included.
    pub fn reset_one(&self, id: u32) {
        self.books(|hub, local| {
            let b = pick(hub, local, id);
            if let Some(t) = b.tables.get_mut(&id) {
                // idx_scan, last_idx_scan and idx_tup_fetch are sums over the
                // indexes in PostgreSQL, so resetting the table leaves them.
                let (idx_scan, last_idx, idx_tup_fetch) = (t.idx_scan, t.last_idx, t.idx_tup_fetch);
                *t = TableCount { idx_scan, last_idx, idx_tup_fetch, ..TableCount::default() };
            } else {
                b.indexes.remove(&id);
            }
        });
    }

    /// Hands this session's temporary-relation counts to its `Temporary` state.
    pub fn take_local(&self) -> Book {
        self.local.try_borrow_mut().map(|mut b| std::mem::take(&mut *b)).unwrap_or_default()
    }

    /// Drops the counts of temporary relations that no longer exist.
    pub fn retain_local(&self, keep: impl Fn(u32) -> bool) {
        if let Ok(mut b) = self.local.try_borrow_mut() {
            b.tables.retain(|k, _| keep(*k));
            b.indexes.retain(|k, _| keep(*k));
        }
    }

    pub fn put_local(&self, book: Book) {
        if let Ok(mut b) = self.local.try_borrow_mut() { *b = book; }
    }

    /// `pg_stat_force_next_flush()`: counts already reach the hub at every
    /// transaction end, so there is nothing to force.
    pub fn force_next_flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_follow_outcome() {
        let c = Counters::default();
        c.inserted(7);
        c.inserted(7);
        c.updated(7, true, true);
        c.deleted(7);
        c.flush(true);
        let t = c.table(7).unwrap_or_default();
        assert!(t.ins == 2);
        assert!(t.upd == 1);
        assert!(t.del == 1);
        assert!(t.hot == 1);
        assert!(t.live == 1);
        assert!(t.dead == 2);
        assert!(t.modified == 4);
        c.inserted(7);
        c.flush(false);
        let t = c.table(7).unwrap_or_default();
        assert!(t.ins == 3);
        assert!(t.live == 1);
        assert!(t.dead == 3);
    }

    #[test]
    fn analyze_and_vacuum_reset_estimates() {
        let c = Counters::default();
        c.inserted(1);
        c.deleted(1);
        c.flush(true);
        c.vacuumed(1, 0, 5);
        c.flush(true);
        let t = c.table(1).unwrap_or_default();
        assert!(t.dead == 0);
        assert!(t.vacuum_count == 1);
        assert!(t.last_vacuum == 5);
        c.analyzed(1, 9, 6, false);
        c.flush(true);
        let t = c.table(1).unwrap_or_default();
        assert!(t.live == 9);
        assert!(t.modified == 0);
        c.reset();
        assert!(c.table(1).is_none());
    }

    #[test]
    fn shared_hub_sees_flushed_counts_only() {
        let a = Counters::default();
        let b = a.share();
        a.scan(3, None, 1);
        a.tuples(3, None, 4, 0);
        assert!(b.table(3).is_none());
        a.flush(true);
        let t = b.table(3).unwrap_or_default();
        assert!(t.seq_scan == 1);
        assert!(t.seq_tup_read == 4);
    }

    #[test]
    fn many_lookups_count_like_single_ones() {
        let (a, b) = (Counters::default(), Counters::default());
        for found in [1, 0, 1] {
            a.scan(3, Some(4), 9);
            a.tuples(3, Some(4), found, found);
        }
        b.lookups(3, 4, 3, 2, 9);
        for c in [&a, &b] { c.flush(true); }
        assert!(a.table(3).is_some() && a.table(3) == b.table(3));
        assert!(a.index(4).is_some() && a.index(4) == b.index(4));
    }

    #[test]
    fn dropped_tables_leave_the_trays() {
        let a = Counters::default();
        let b = a.share();
        for c in [&a, &b] {
            c.scan(3, Some(4), 9);
            c.tuples(3, Some(4), 2, 1);
            c.flush(true);
        }
        let i = a.index(4).unwrap_or_default();
        assert!(i.scans == 2 && i.tup_read == 4 && i.tup_fetch == 2 && i.last == 9);
        b.scan(3, None, 10);
        b.flush(true);
        a.forget(3, &[4]);
        assert!(b.table(3).is_none() && b.index(4).is_none());
        // What a session has passed on isn't counted again.
        b.scan(5, None, 11);
        b.flush(true);
        b.flush(true);
        assert!(a.table(3).is_none());
        assert!(a.table(5).map(|t| t.seq_scan) == Some(1));
        assert!(b.read_of(3) == 0);
    }

    #[test]
    fn databases_keep_separate_books() {
        let a = Counters::default();
        a.set_database(5);
        let b = a.share();
        b.set_database(16384);
        a.inserted(20000);
        a.flush(true);
        b.inserted(20000);
        b.inserted(20000);
        b.flush(true);
        assert!(a.table(20000).map(|t| t.ins) == Some(1));
        assert!(b.table(20000).map(|t| t.ins) == Some(2));
        b.reset();
        assert!(b.table(20000).is_none());
        assert!(a.table(20000).map(|t| t.ins) == Some(1));
        b.inserted(20000);
        b.flush(true);
        a.forget_database(16384);
        assert!(b.table(20000).is_none());
        assert!(a.table(20000).map(|t| t.live) == Some(1));
    }
}
