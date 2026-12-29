//! Features in the control file (ADR 0017), through a whole store.
use super::*;
use crate::tests::{ok, scratch};
use types::Value;

const OPTIONS: Options = Options { frames: 16, segment_size: 65536, synchronous_commit: true, checkpoint_bytes: 0, packed: crate::Keep::Auto };

fn open(dir: &str) -> Store { ok(Store::open_managed(dir, OPTIONS, || Ok(None))) }

fn control(dir: &str) -> Vec<u8> { ok(fs::read(format!("{}/krait.control", dir))) }

fn bits(dir: &str) -> u64 { ok(Control::read(dir)).map_or(0, |c| c.needed) }

fn add(db: &Store, rel: u32, n: i32) {
    let mut tx = ok(db.begin());
    for _ in 0..20 { ok(tx.insert(rel, &[Value::Int4(n)])); }
    ok(tx.commit());
}

fn fresh(db: &Store) -> u32 {
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"table"));
    ok(tx.commit());
    rel
}

fn count(db: &Store, rel: u32) -> usize {
    let mut tx = ok(db.begin());
    let n = ok(tx.scan(rel)).len();
    ok(tx.abort());
    n
}

fn copy(from: &str, to: &str) {
    ok(fs::create_dir_all(to));
    for item in ok(fs::read_dir(from)) {
        let item = ok(item);
        let name = ok(item.file_name().into_string());
        let (source, target) = (format!("{}/{}", from, name), format!("{}/{}", to, name));
        if ok(item.file_type()).is_dir() { copy(&source, &target); } else { ok(fs::copy(source, target)); }
    }
}

/// The log of a cluster from one place to another.
fn log(dir: &str, from: u64, to: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = from;
    while at < to {
        let begin = at - at % OPTIONS.segment_size;
        let bytes = ok(fs::read(format!("{}/wal/{:016X}", dir, begin)));
        let end = to.min(begin + OPTIONS.segment_size);
        out.extend_from_slice(&bytes[(at - begin) as usize..(end - begin) as usize]);
        at = end;
    }
    out
}

/// Until a feature is used, a build before it finds what it wrote itself.
#[test]
fn unused_directories_stay_as_they_were() {
    let dir = scratch("unused");
    let plain = |dir: &str| { let c = control(dir); c.len() == 37 && c.get(4..8) == Some([3, 0, 0, 0].as_slice()) };
    let db = open(&dir);
    let rel = fresh(&db);
    assert!(plain(&dir));
    add(&db, rel, 1);
    ok(db.checkpoint());
    assert!(plain(&dir) && !db.has(Feature::TimeKeys) && db.needed() == 0);
    ok(db.close());
    assert!(plain(&dir));
    let db = open(&dir);
    assert!(plain(&dir));
    add(&db, rel, 2);
    drop(db);
    let db = open(&dir);
    assert!(plain(&dir) && count(&db, rel) == 40);
}

/// Set inside a transaction, which is then undone: the bit stays, and nothing
/// of the transaction does. Killed after each step, a start finds the rows and
/// the bit, or no bit and nothing that needs it.
#[test]
fn killed_while_a_feature_is_set() {
    let dir = scratch("steps");
    let db = open(&dir);
    let rel = fresh(&db);
    add(&db, rel, 1);
    copy(&dir, &format!("{}-before", dir));
    let mut tx = ok(db.begin());
    ok(tx.insert(rel, &[Value::Int4(9)]));
    // The record is on disk, but the control file can't be replaced.
    let tmp = format!("{}/krait.control.tmp", dir);
    ok(fs::create_dir(&tmp));
    assert!(db.need(Feature::TimeKeys).is_err() && !db.has(Feature::TimeKeys));
    ok(fs::remove_dir(&tmp));
    copy(&dir, &format!("{}-logged", dir));
    copy(&dir, &format!("{}-half", dir));
    ok(fs::write(format!("{}-half/krait.control.tmp", dir), b"half"));
    ok(db.need(Feature::TimeKeys));
    assert!(db.has(Feature::TimeKeys) && bits(&dir) == 4);
    copy(&dir, &format!("{}-set", dir));
    ok(tx.insert(rel, &[Value::Int4(9)]));
    ok(tx.abort());
    assert!(db.has(Feature::TimeKeys) && count(&db, rel) == 20);
    ok(db.checkpoint());
    add(&db, rel, 2);
    ok(db.checkpoint());
    assert!(bits(&dir) == 4);
    ok(db.close());
    assert!(bits(&dir) == 4 && control(&dir).len() == 53);
    let db = open(&dir);
    assert!(db.has(Feature::TimeKeys) && count(&db, rel) == 40);
    for (step, set) in [("before", 0), ("logged", 4), ("half", 4), ("set", 4)] {
        let dir = format!("{}-{}", dir, step);
        assert!(bits(&dir) == if step == "set" { 4 } else { 0 });
        // Twice, since the second one may start behind the record.
        for _ in 0..2 {
            let db = open(&dir);
            assert!(db.needed() == set && bits(&dir) == set && count(&db, rel) == 20, "{}", step);
        }
    }
}

/// Sessions and checkpoints at once, with the lease held by somebody else.
#[test]
fn features_beside_writers() {
    let dir = scratch("sessions");
    let db = open(&dir);
    let rel = fresh(&db);
    std::thread::scope(|scope| {
        scope.spawn(|| for n in 0..20 { add(&db, rel, n); });
        scope.spawn(|| for _ in 0..10 { ok(db.checkpoint()); });
        for _ in 0..4 { scope.spawn(|| { ok(db.need(Feature::TimeKeys)); assert!(bits(&dir) == 4); }); }
    });
    drop(db);
    let db = open(&dir);
    assert!(db.needed() == 4 && count(&db, rel) == 400);
}

/// A standby has the bit in its control file before a page can be in its file,
/// also after a kill between the promise and that.
#[test]
fn a_standby_follows() {
    let (dir, other) = (scratch("primary"), scratch("standby"));
    let db = open(&dir);
    let rel = fresh(&db);
    ok(db.checkpoint());
    let start = ok(db.durable());
    // A range has to begin behind the start of recovery.
    copy(&dir, &other);
    let standby = ok(Store::open_managed(&other, OPTIONS, || Ok(Some(start))));
    assert!(standby.need(Feature::TimeKeys).is_err_and(|e| e.code == "55000"));
    add(&db, rel, 1);
    ok(db.need(Feature::TimeKeys));
    add(&db, rel, 2);
    ok(db.checkpoint());
    add(&db, rel, 3);
    let end = ok(db.durable());
    let bytes = log(&dir, start, end);
    let mut range = Range::new(&format!("{}/range", other), start);
    ok(range.push(&bytes));
    ok(range.finish());
    let killed = format!("{}-killed", other);
    ok(standby.install(&mut range, false, &|| { copy(&other, &killed); Ok(()) }));
    assert!(standby.has(Feature::TimeKeys) && bits(&other) == 4 && bits(&killed) == 0);
    // The restart point is behind the record.
    ok(standby.tend());
    assert!(standby.restarts_at() > start && bits(&other) == 4);
    drop(standby);
    for dir in [&other, &killed] {
        let standby = ok(Store::open_managed(dir, OPTIONS, || Ok(Some(end))));
        assert!(standby.needed() == 4 && bits(dir) == 4 && count(&standby, rel) == 60);
        ok(standby.promote());
        ok(standby.need(Feature::TimeKeys));
    }
    // A feature that this build lacks ends the range before anything is logged.
    let mut range = Range::new(&format!("{}/range", other), end);
    let foreign = ok(wal::Record::new(0, 0, Kind::Needs(1 << 50)).encode());
    assert!(range.push(&foreign).is_err_and(|e| e.code == "55000"));
}
