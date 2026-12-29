//! New files for tables of which much changes (`relay`), against the same
//! changes put in one by one.
use super::*;
use crate::tests::{definer, scratch};
use types::Value;

#[track_caller]
pub(crate) fn ok<T, E: std::fmt::Debug>(r: Result<T, E>) -> T {
    match r { Ok(v) => v, Err(e) => panic!("{e:?}") }
}

pub(crate) fn row(n: i32, pad: usize) -> Vec<Value> { vec![Value::Int4(n), Value::Text("x".repeat(pad))] }

pub(crate) fn open(dir: &str) -> Store {
    ok(Store::open(dir, Options { frames: 4000, segment_size: 1 << 24, checkpoint_bytes: 0, synchronous_commit: true, packed: crate::Keep::Auto }))
}

pub(crate) fn spec() -> btree::Spec {
    btree::Spec { name: "i".to_string(), unique: false,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] }
}

const ROWS: i32 = 6000;

/// A table with an index on its number.
pub(crate) struct Case { pub db: Store, pub rel: u32, pub index: u32, pub csn: std::cell::Cell<Csn> }

pub(crate) type Content = (Vec<(Tid, Vec<Value>)>, Vec<(Vec<u8>, Tid)>);

impl Case {
    pub fn new(dir: &str) -> Case { Case::sized(dir, ROWS) }

    pub fn sized(dir: &str, rows: i32) -> Case {
        let db = open(dir);
        let mut tx = ok(db.begin());
        let rel = ok(tx.create_relation());
        ok(tx.catalog_put(rel, b"table"));
        let index = ok(tx.create_relation());
        ok(tx.catalog_put(index, b"index"));
        let mut pairs = Vec::new();
        for n in 0..rows { pairs.push((vec![Value::Int4(n)], ok(tx.insert(rel, &row(n, 40))))); }
        ok(tx.fill_index(index, spec(), &pairs, || Ok(())));
        ok(tx.commit());
        Case { db, rel, index, csn: std::cell::Cell::new(0) }
    }

    /// What everybody sees now.
    pub fn root(&self) -> SnapshotGuard {
        self.csn.set(self.csn.get() + 1);
        let mut tx = ok(self.db.begin());
        let Some(root) = ok(tx.prepare_image(None, &Budget::new(1 << 28), self.csn.get(), 1)) else { panic!("no image"); };
        ok(tx.commit());
        root
    }

    pub fn start(&self, root: &SnapshotGuard) -> Txn {
        let mut tx = definer(&self.db, root);
        tx.statement(1, 1 << 28);
        tx
    }

    pub fn set(&self, tx: &mut Txn, tid: Tid, old: i32, new: i32, pad: usize) {
        assert!(ok(tx.membership(self.rel, self.index, &[Value::Int4(old)], tid, false)));
        ok(tx.update(self.rel, tid, &row(new, pad)));
        assert!(ok(tx.membership(self.rel, self.index, &[Value::Int4(new)], tid, true)));
    }

    pub fn remove(&self, tx: &mut Txn, tid: Tid, old: i32) {
        assert!(ok(tx.membership(self.rel, self.index, &[Value::Int4(old)], tid, false)));
        ok(tx.delete(self.rel, tid));
    }

    pub fn add(&self, tx: &mut Txn, new: i32, pad: usize) -> Tid {
        let tid = ok(tx.insert(self.rel, &row(new, pad)));
        assert!(ok(tx.membership(self.rel, self.index, &[Value::Int4(new)], tid, true)));
        tid
    }

    /// The changes of another transaction, committed on top of `root`.
    pub fn other(&self, root: &SnapshotGuard, change: impl Fn(&mut Txn)) -> SnapshotGuard {
        let mut tx = self.start(root);
        change(&mut tx);
        self.commit(root, &mut tx)
    }

    /// Install `tx`, and give the image that follows `root`, which has to be
    /// what the files say.
    pub fn commit(&self, root: &SnapshotGuard, tx: &mut Txn) -> SnapshotGuard {
        self.csn.set(self.csn.get() + 1);
        let mut writer = ok(self.db.begin_as(tx.early_xid()));
        writer.pack_images(&self.db, tx.packs);
        writer.take_prebuilt(tx);
        ok(tx.replay(&mut writer, &mut []));
        let Some(next) = ok(writer.prepare_image(Some(root), &Budget::new(1 << 28), self.csn.get(), 1)) else { panic!("no image"); };
        ok(writer.commit());
        let Some(pages) = next.pages(self.rel) else { panic!("no rows"); };
        let mut cursor = pages.cursor();
        while let Some((_, (id, version, _))) = ok(cursor.next()) { assert!(id != 0 && version != 0 && (id | version) >> 63 == 0); }
        let seen = self.read(&mut Txn::reader(next.clone()));
        assert!(seen == self.stored());
        next
    }

    pub fn read(&self, tx: &mut Txn) -> Content {
        ok(tx.open_index(self.index, spec()));
        let mut pairs = Vec::new();
        ok(tx.range(self.index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
            |key, tid| { pairs.push((key.to_vec(), tid)); Ok(true) }));
        (ok(tx.scan(self.rel)), pairs)
    }

    /// Rows and entries in the files, which have to agree.
    pub fn stored(&self) -> Content {
        let mut tx = ok(self.db.begin());
        let found = self.read(&mut tx);
        ok(tx.check_index(self.index));
        let mut expected: Vec<(Vec<u8>, Tid)> = found.0.iter().map(|(tid, row)| (ok(spec().key(&row[..1])), *tid)).collect();
        expected.sort();
        let mut pairs = found.1.clone();
        pairs.sort();
        assert!(pairs == expected);
        found
    }

    pub fn file(&self) -> Option<u32> { ok(self.db.inner.lock()).names.phys(self.db.space, self.rel) }
}

pub(crate) fn number(row: &[Value]) -> i32 { if let Some(Value::Int4(n)) = row.first() { *n } else { panic!("no number") } }

/// The rows without their places.
pub(crate) fn values(content: &Content) -> Vec<Vec<Value>> {
    let mut all: Vec<Vec<Value>> = content.0.iter().map(|r| r.1.clone()).collect();
    all.sort_by_key(|r| (number(r), format!("{r:?}")));
    all
}

/// Every row changes. Some grow so that they don't fit where they were, some
/// go, some are new, and others commit in between.
#[test]
fn a_large_share_gets_new_files() {
    for (n, grown) in [(0, 40usize), (1, 120)] {
        let mut results = Vec::new();
        for relaid in [true, false] {
            let dir = scratch(&format!("relaid_{n}_{relaid}"));
            let case = Case::new(&dir);
            let root = case.root();
            let before = case.stored();
            let mut tx = case.start(&root);
            // The last of every hundred belong to others.
            for (tid, row) in &before.0 {
                let n = number(row);
                match n % 100 {
                    90.. => {}
                    7 => case.remove(&mut tx, *tid, n),
                    _ => case.set(&mut tx, *tid, n, n + 10_000, grown),
                }
            }
            for n in 0..300 { case.add(&mut tx, 50_000 + n, 60); }
            let mine = case.read(&mut tx);
            // Meanwhile: a change, a removal, new rows, one of them on a page
            // that isn't there yet.
            if relaid { tx.prebuild(&case.db, 2); }
            let place = |n: i32| before.0.iter().find(|r| number(&r.1) == n).map(|r| r.0);
            let (Some(a), Some(b), Some(c)) = (place(95), place(1096), place(2097)) else { panic!("no row"); };
            let second = case.other(&root, |tx| {
                case.set(tx, a, 95, 20_095, 40);
                case.remove(tx, b, 1096);
                for n in 0..200 { case.add(tx, 60_000 + n, 40); }
            });
            let third = case.other(&second, |tx| { case.set(tx, a, 20_095, 30_095, 41); case.set(tx, c, 2097, 2098, 40); });
            assert!(tx.meet(Some(&third)));
            let file = case.file();
            let last = case.commit(&third, &mut tx);
            assert!((case.file() != file) == relaid);
            let now = case.stored();
            assert!(now.0.len() == mine.0.len() + 199);
            // What nobody changed, or others did, has kept its place.
            for (tid, row) in now.0.iter().filter(|r| (90..100).contains(&(number(&r.1) % 100)) && number(&r.1) < 10_000) {
                assert!(before.0.iter().any(|r| r.0 == *tid) && row.len() == 2);
            }
            assert!(now.0.iter().any(|r| r.0 == a && number(&r.1) == 30_095));
            // It goes on from there, also from a restart.
            let next = case.other(&last, |tx| { case.set(tx, a, 30_095, 95, 40); case.add(tx, 70_000, 40); });
            drop(next);
            let now = case.stored();
            drop((tx, last, third, second, root));
            let Case { db, rel, index, csn } = case;
            drop(db);
            let case = Case { db: open(&dir), rel, index, csn };
            assert!(case.stored() == now);
            results.push(values(&now));
        }
        assert!(results.first() == results.last());
    }
}

/// Rows that go from a small table and, in the same statement, from one that
/// gets a new file for it: that file hasn't its rows any more.
#[test]
fn removals_of_several_tables() {
    for order in ["small first", "large first", "small twice"] {
        let dir = scratch(&format!("relaid_several_{}", order.replace(' ', "_")));
        let case = Case::new(&dir);
        let mut tx = ok(case.db.begin());
        let small = ok(tx.create_relation());
        ok(tx.catalog_put(small, b"small"));
        let tids: Vec<Tid> = (0..2000).map(|n| ok(tx.insert(small, &row(n, 40)))).collect();
        ok(tx.commit());
        let root = case.root();
        let before = case.stored();
        let mut tx = case.start(&root);
        let few = |tx: &mut Txn, from: usize| for tid in tids.iter().skip(from).take(50) { ok(tx.delete(small, *tid)); };
        if order != "large first" { few(&mut tx, 100); }
        for (tid, row) in &before.0 { if number(row) % 3 != 0 { case.remove(&mut tx, *tid, number(row)); } }
        if order != "small first" { few(&mut tx, 300); }
        tx.prebuild(&case.db, 2);
        let file = case.file();
        case.commit(&root, &mut tx);
        assert!(case.file() != file);
        let left = case.stored();
        assert!(left.0.len() == before.0.len() / 3 && left.0.iter().all(|r| number(&r.1) % 3 == 0));
        let mut tx = ok(case.db.begin());
        assert!(ok(tx.scan(small)).len() == 2000 - if order == "small twice" { 100 } else { 50 });
        ok(tx.commit());
    }
}

/// What others commit in between may take the place that a row was to have.
/// The files are made again then, or done without.
#[test]
fn files_that_do_not_fit_any_more() {
    for retry in [true, false] {
        let dir = scratch(&format!("relaid_late_{retry}"));
        let case = Case::new(&dir);
        let root = case.root();
        let before = case.stored();
        // Rows of others that will need more room than their pages have.
        let theirs: Vec<(Tid, i32)> = before.0.iter().map(|r| (r.0, number(&r.1))).filter(|r| r.1 % 100 == 5).collect();
        // First there is room.
        let root = case.other(&root, |tx| for (tid, n) in &before.0.iter().map(|r| (r.0, number(&r.1))).filter(|r| r.1 % 4 == 2).collect::<Vec<_>>() {
            case.remove(tx, *tid, *n);
        });
        let before = case.stored();
        let mut tx = case.start(&root);
        for (tid, row) in &before.0 {
            let n = number(row);
            if n % 100 != 5 { case.set(&mut tx, *tid, n, n + 10_000, 60); }
        }
        tx.prebuild(&case.db, 2);
        let second = case.other(&root, |tx| for (tid, n) in &theirs { case.set(tx, *tid, *n, *n, 1500); });
        assert!(!tx.meet(Some(&second)));
        let file = case.file();
        if retry {
            // The place that a session's transaction asks has the newest commit.
            if let Some(l) = &tx.locks { l.manager.publish(Some(second.clone())); }
            tx.prebuild(&case.db, 2);
            assert!(tx.meet(Some(&second)));
        }
        case.commit(&second, &mut tx);
        assert!((case.file() != file) == retry);
        let now = case.stored();
        assert!(now.0.len() == before.0.len());
        for (_, n) in &theirs { assert!(now.0.iter().any(|r| r.1 == row(*n, 1500))); }
    }
}

/// What is taken back leaves nothing, whether before the files are made, once
/// they are in place, or by a savepoint on the way.
#[test]
fn new_files_are_taken_back() {
    let dir = scratch("relaid_undone");
    let case = Case::new(&dir);
    let root = case.root();
    let before = case.stored();
    let change = |tx: &mut Txn, by: i32| for (tid, row) in &before.0 { case.set(tx, *tid, number(row), number(row) + by, 90); };
    let mut tx = case.start(&root);
    change(&mut tx, 10_000);
    tx.prebuild(&case.db, 2);
    let mut writer = ok(case.db.begin_as(tx.early_xid()));
    writer.take_prebuilt(&mut tx);
    ok(tx.replay(&mut writer, &mut []));
    ok(writer.abort());
    assert!(case.stored() == before);
    drop(tx);
    let mut tx = case.start(&root);
    case.add(&mut tx, 80_000, 40);
    let mark = tx.mark();
    change(&mut tx, 20_000);
    ok(tx.rollback_to(mark));
    tx.prebuild(&case.db, 2);
    let file = case.file();
    assert!(tx.meet(Some(&root)));
    let next = case.commit(&root, &mut tx);
    assert!(case.file() == file && case.stored().0.len() == before.0.len() + 1);
    drop(tx);
    // Rolling back to a savepoint in between leaves out only what came later.
    let mut tx = case.start(&next);
    change(&mut tx, 30_000);
    let mark = tx.mark();
    for n in 0..500 { case.add(&mut tx, 90_000 + n, 40); }
    ok(tx.rollback_to(mark));
    tx.prebuild(&case.db, 0);
    assert!(tx.meet(Some(&next)));
    case.commit(&next, &mut tx);
    assert!(case.file() != file);
    let now = case.stored();
    assert!(now.0.len() == before.0.len() + 1);
    assert!(now.0.iter().all(|r| number(&r.1) >= 30_000));
}
