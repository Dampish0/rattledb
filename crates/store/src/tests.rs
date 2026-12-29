use super::*;
use types::{Decimal, Value};

pub(crate) fn ok<T, E: std::fmt::Debug>(r: Result<T, E>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => panic!("test failed: {:?}", e),
    }
}

pub(crate) fn scratch(name: &str) -> String {
    format!("{}/{}", ok(std::env::var("TEST_TMPDIR")), name)
}

pub(crate) fn open(path: &str) -> Store {
    ok(Store::open(path, Options { frames: 2, segment_size: 4096,
        checkpoint_bytes: 0, synchronous_commit: true, packed: crate::Keep::Auto }))
}

fn row(n: i32) -> Vec<Value> {
    vec![Value::Int4(n), Value::Null]
}

fn setup(db: &Store) -> (u32, Tid) {
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let tid = ok(tx.insert(rel, &row(1)));
    ok(tx.catalog_put(rel, b"table"));
    ok(tx.commit());
    (rel, tid)
}

fn check(db: &Store, rel: u32, tid: Tid) {
    let mut tx = ok(db.begin());
    assert!(ok(tx.scan(rel)) == vec![(tid, row(1))]);
    assert!(ok(tx.catalog_scan()) == vec![(rel, b"table".to_vec())]);
    ok(tx.abort());
}

#[test]
fn cancel_and_undo_index_work() {
    let db = open(&scratch("indexed_mark"));
    let (rel, tid) = setup(&db);
    let mut tx = ok(db.begin());
    let cancelled = || SqlError::new("57014", "cancelled".to_string());
    assert!(matches!(tx.scan_checked(rel, || Err(cancelled())), Err(e) if e.code == "57014"));
    let spec = btree::Spec {
        name: "idx".to_string(), unique: true,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }],
    };
    let entries = vec![(vec![Value::Int4(1)], tid)];
    let start = tx.mark();
    let mut calls = 0;
    let result = tx.build_index_checked(spec.clone(), &entries, || {
        calls += 1;
        if calls == 3 { Err(cancelled()) } else { Ok(()) }
    });
    assert!(matches!(result, Err(e) if e.code == "57014"));
    ok(tx.rollback_to(start));
    let index = ok(tx.build_index(spec, &entries));
    let mark = tx.mark();
    let extra = ok(tx.insert(rel, &row(2)));
    assert!(ok(tx.index_edit(index, &[Value::Int4(2)], extra, true)));
    ok(tx.rollback_to(mark));
    let mut pairs = Vec::new();
    ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded,
        btree::Direction::Forward, |_, t| {
            pairs.push((t, tx.get(rel, t)?));
            Ok(true)
        }));
    assert!(pairs == vec![(tid, Some(row(1)))]);
    ok(tx.rollback_to(start));
    assert!(tx.check_index(index).is_err());
    ok(tx.commit());
}

/// The pairs of an index are taken back after recovery, with a pool of two
/// frames too, and without a sync for each page that has to leave memory.
#[test]
fn a_small_pool_undoes_many_pairs() {
    let dir = scratch("small_undo");
    let db = roomy(&dir);
    let (rel, first) = setup(&db);
    let spec = btree::Spec {
        name: "idx".to_string(), unique: true,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }],
    };
    let mut tx = ok(db.begin());
    let index = ok(tx.build_index(spec.clone(), &[(vec![Value::Int4(1)], first)]));
    // In no order, so that neighbours in the log are on different pages.
    let key = |n: i32| 2 + n * 1237 % 3000;
    let rows: Vec<(i32, Tid)> = (0..3000).map(|n| (key(n), ok(tx.insert(rel, &row(key(n)))))).collect();
    for (n, tid) in &rows { assert!(ok(tx.index_edit(index, &[Value::Int4(*n)], *tid, true))); }
    ok(tx.commit());
    ok(db.checkpoint());
    let mut tx = ok(db.begin());
    ok(tx.open_index(index, spec.clone()));
    let before = pairs_of(&tx, index);
    for (n, tid) in &rows { assert!(ok(tx.index_edit(index, &[Value::Int4(*n)], *tid, false))); }
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    drop(tx);
    drop(db);
    let small = Options { frames: 2, segment_size: 1 << 24, checkpoint_bytes: 0, synchronous_commit: true, packed: crate::Keep::Auto };
    let db = ok(Store::open(&dir, small));
    assert!(ok(db.inner.wal.sync_count()) < 60);
    let mut tx = ok(db.begin());
    ok(tx.open_index(index, spec));
    assert!(before.len() == 3001 && pairs_of(&tx, index) == before);
}

/// Undo reads the key's types back from the log, a user's type too: at
/// ROLLBACK, and at a restart after a crash that left the work open.
#[test]
fn undo_keys_of_user_types() {
    let dir = scratch("enum_undo");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    let column = |ty| btree::Column { ty, desc: false, nulls_first: false, short: false };
    let spec = btree::Spec {
        name: "idx".to_string(), unique: true,
        columns: vec![column(types::Type::Named(16999)), column(types::Type::Int4.array())],
    };
    let key = |rank: u32| vec![Value::Enum(16999, rank, "a".into()), Value::Null];
    let mut tx = ok(db.begin());
    let index = ok(tx.build_index(spec.clone(), &[(key(1), tid)]));
    ok(tx.commit());
    let mut tx = ok(db.begin());
    ok(tx.open_index(index, spec.clone()));
    let mark = tx.mark();
    let extra = ok(tx.insert(rel, &row(2)));
    assert!(ok(tx.index_edit(index, &key(2), extra, true)));
    ok(tx.rollback_to(mark));
    let extra = ok(tx.insert(rel, &row(3)));
    assert!(ok(tx.index_edit(index, &key(3), extra, true)));
    ok(db.checkpoint());
    drop(tx);
    drop(db);
    let db = open(&dir);
    let mut tx = ok(db.begin());
    ok(tx.open_index(index, spec));
    let mut pairs = Vec::new();
    ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded,
        btree::Direction::Forward, |_, t| { pairs.push(t); Ok(true) }));
    assert!(pairs == vec![tid]);
    ok(tx.commit());
}

/// A version two row adds the writer's id; version one rows count as frozen.
#[test]
fn stamped_rows() {
    let values = row(7);
    let old = ok(encode_row(&values));
    let new = ok(crate::codec::encode_stamped(&values, 41, &[]));
    assert!(ok(crate::codec::stamp(&old)) == crate::codec::FROZEN_XID);
    assert!(ok(crate::codec::stamp(&new)) == 41);
    assert!(ok(decode_row(&old)) == values && ok(decode_row(&new)) == values);
    assert!(old.len() == new.len());
    assert!(crate::codec::stamp(&[2, 1]).is_err() && crate::codec::stamp(&[]).is_err());
}

#[test]
fn codec() {
    let values = vec![Value::Null, Value::Bool(false), Value::Bool(true), Value::Int4(i32::MIN),
        Value::Int8(i64::MAX), Value::Bpchar("x  ".to_string()), Value::Text("é\0🐍".to_string()),
        Value::Numeric(Decimal { mantissa: -123456789012345678901234567890, scale: 22 }),
        Value::Float8(-0.0), Value::Float8(f64::from_bits(0x7ff8000000000035)),
        Value::Float8(f64::INFINITY), Value::Float8(f64::NEG_INFINITY)];
    let bytes = ok(encode_row(&values));
    assert!(ok(encode_row(&ok(decode_row(&bytes)))) == bytes);
    for end in 0..bytes.len() {
        if let Some(prefix) = bytes.get(..end) {
            assert!(decode_row(prefix).is_err());
        }
    }
    assert!(decode_row(&[1, 1, 0, 0, 0, 6, 1, 0, 0, 0, 255]).is_err());
    let mut seed = 59u32;
    for n in 0..512 {
        let mut bytes = vec![1, 1, 0, 0, 0, (n % 10) as u8];
        for _ in 0..n % 39 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            bytes.push((seed >> 24) as u8);
        }
        if let Ok(values) = decode_row(&bytes) {
            assert!(ok(encode_row(&values)) == bytes);
            assert!(ok(codec::decode_wanted(&bytes, &vec![false; values.len()])).len() == values.len());
        }
        if let Some(tail) = bytes.get(5..) {
            let _ = decode_row(tail);
        }
    }
}

#[test]
fn wanted_values() {
    let list = types::receive(types::Type::Array(23), &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 23, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0, 7]);
    let values = vec![Value::Null, Value::Bool(true), Value::Int4(-5), Value::Int8(6), Value::Text("seven".to_string()),
        Value::Bpchar("x ".to_string()), Value::Float8(1.5), Value::Numeric(Decimal { mantissa: -1234, scale: 2 }),
        Value::Enum(20000, 3, "ok".into()), Value::record(0, vec![(types::Type::Int4, Value::Int4(1))], None), Value::Money(9),
        Value::Xid(4), Value::Xid8(5), Value::Lsn(6), Value::Tid(1, 2), Value::Citext("C".to_string()), Value::Xml("<a/>".to_string()), ok(list)];
    let bytes = ok(encode_row(&values));
    for i in 0..values.len() {
        let mut keep = vec![false; values.len()];
        if let Some(k) = keep.get_mut(i) { *k = true; }
        let some = ok(codec::decode_wanted(&bytes, &keep));
        assert!(some.len() == values.len());
        for (j, value) in some.iter().enumerate() {
            assert!(if j == i { Some(value) == values.get(j) } else { value.is_null() });
        }
    }
    // A row from before the last columns were added ends where it did, unless
    // nothing that it could lack is wanted.
    let short = ok(encode_row(&[Value::Int4(1), Value::Int4(2)]));
    assert!(ok(codec::decode_wanted(&short, &[true, false, false, true])).len() == 2);
    assert!(ok(codec::decode_wanted(&short, &[true, false, false, false])) == vec![Value::Int4(1), Value::Null, Value::Null, Value::Null]);
    assert!(ok(codec::decode_wanted(&short, &[false; 3])) == vec![Value::Null; 3]);
    // Nothing of an earlier row shows, longer or shorter.
    let long = ok(encode_row(&[Value::Text("a".to_string()), Value::Text("b".to_string()), Value::Bool(true), Value::Int8(9)]));
    for keep in [&[][..], &[true, false, true, false], &[false, true, false, true], &[true, true, false, false]] {
        let mut row = vec![Value::Int8(7); 6];
        for bytes in [&short, &long, &short, &short, &long, &long] {
            ok(codec::decode_into(bytes, keep, &mut row));
            assert!(row == ok(codec::decode_wanted(bytes, keep)));
        }
    }
}

#[test]
fn commit_reopen_and_clean_close() {
    let dir = scratch("commit");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    drop(db);
    let db = open(&dir);
    check(&db, rel, tid);
    ok(db.close());
    let control = ok(Control::read(&dir));
    assert!(control.map_or(false, |c| c.clean_shutdown && c.redo_lsn == c.checkpoint_lsn));
    let db = open(&dir);
    check(&db, rel, tid);
    assert!(ok(Control::read(&dir)).map_or(false, |c| !c.clean_shutdown));
}

#[test]
fn abort_move_reuse_and_catalog() {
    let db = open(&scratch("abort"));
    let (rel, tid) = setup(&db);
    let mut tx = ok(db.begin());
    let big = vec![Value::Text(noise(6000))];
    ok(tx.insert(rel, &big));
    let moved = ok(tx.update(rel, tid, &big));
    assert!(moved.0 != tid.0);
    assert!(ok(tx.get(rel, tid)).is_none());
    ok(tx.delete(rel, moved));
    ok(tx.insert(rel, &row(3)));
    ok(tx.catalog_put(rel, b"replacement"));
    ok(tx.abort());
    check(&db, rel, tid);
}

#[test]
fn savepoint_and_line_pointer_space() {
    let dir = scratch("mark");
    let db = open(&dir);
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let big = vec![Value::Text(noise(8150))];
    let tid = ok(tx.insert(rel, &big));
    let mark = tx.mark();
    ok(tx.update(rel, tid, &row(2)));
    let stale = tx.mark();
    ok(tx.insert(rel, &row(3)));
    ok(tx.rollback_to(mark));
    assert!(ok(tx.get(rel, tid)) == Some(big.clone()));
    ok(tx.catalog_put(1, b"new branch"));
    assert!(tx.rollback_to(stale).is_err());
    ok(tx.commit());
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    assert!(ok(tx.scan(rel)) == vec![(tid, big)]);
}

#[test]
fn transactional_files() {
    let dir = scratch("ddl");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    let mut tx = ok(db.begin());
    let gone = ok(tx.create_relation());
    ok(tx.insert(gone, &row(4)));
    ok(tx.drop_relation(rel));
    ok(tx.catalog_delete(rel));
    assert!(tx.scan(rel).is_err());
    ok(tx.abort());
    assert!(File::open(format!("{}/base/{}", dir, gone)).is_err());
    drop(db);
    let db = open(&dir);
    check(&db, rel, tid);
    let mut tx = ok(db.begin());
    assert!(ok(tx.create_relation()) > gone);
    ok(tx.catalog_delete(rel));
    ok(tx.drop_relation(rel));
    ok(tx.commit());
    assert!(File::open(format!("{}/base/{}", dir, rel)).is_err());
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    assert!(tx.scan(rel).is_err() && ok(tx.catalog_scan()).is_empty());
}

#[test]
fn loser_and_repeated_restart() {
    let dir = scratch("loser");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    let mut tx = ok(db.begin());
    ok(tx.delete(rel, tid));
    let mark = tx.mark();
    ok(tx.insert(rel, &row(5)));
    ok(tx.rollback_to(mark));
    ok(tx.drop_relation(rel));
    let abandoned = ok(tx.create_relation());
    ok(tx.insert(abandoned, &row(6)));
    ok(db.checkpoint());
    drop(tx);
    drop(db);
    let db = open(&dir);
    check(&db, rel, tid);
    assert!(File::open(format!("{}/base/{}", dir, abandoned)).is_err());
    drop(db);
    check(&open(&dir), rel, tid);
}

#[test]
fn replay_compensations_before_data_sync() {
    let dir = scratch("clr");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    ok(db.checkpoint());
    let mut tx = ok(db.begin());
    ok(tx.delete(rel, tid));
    for n in 0..300 {
        ok(tx.insert(rel, &row(n)));
    }
    ok(db.checkpoint());
    drop(tx);
    drop(db);
    // Simulate another crash with forced CLR groups but all pages
    // still in the restart cache, before publishing any new checkpoint.
    {
        let files = Arc::new(ok(DataFiles::open(&dir)));
        let mut present = ok(inventory(&dir, &files));
        let mut handler = recovery::Restart::new(&files, &mut present, 128);
        let report = ok(wal::recover_with_segment_size(&dir, 4096, &mut handler));
        assert!(report.undone == 301);
    }
    check(&open(&dir), rel, tid);
}

/// Restart itself is killed, with some of its pages written back and others
/// only in its memory. The next one has to end in the same state.
#[test]
fn restart_dies_between_two_pages() {
    for (most, workers) in [(1, 0), (2, 0), (5, 0), (1000, 0), (1, 2), (5, 1), (1000, 8)] {
        let dir = scratch(&format!("half_{}_{}", most, workers));
        let db = open(&dir);
        let (rel, tid) = setup(&db);
        ok(db.checkpoint());
        // Longer rows, for many pages that are all changed several times.
        let long = |n: i32| vec![Value::Int4(n), Value::Text("x".repeat(700))];
        let mut tx = ok(db.begin());
        let mut rows: Vec<(Tid, Vec<Value>)> = (0..100).map(|n| (ok(tx.insert(rel, &long(n))), long(n))).collect();
        ok(tx.commit());
        for turn in 1..4 {
            let mut tx = ok(db.begin());
            for (at, held) in rows.iter_mut().step_by(7) {
                *held = long(turn);
                *at = ok(tx.update(rel, *at, held));
            }
            ok(tx.commit());
        }
        rows.push((tid, row(1)));
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        // One more that never commits.
        let mut tx = ok(db.begin());
        for (at, _) in &rows { ok(tx.delete(rel, *at)); }
        ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
        drop(tx);
        drop(db);
        for _ in 0..2 {
            let files = Arc::new(ok(DataFiles::open(&dir)));
            let mut present = ok(inventory(&dir, &files));
            let mut handler = recovery::Restart::new(&files, &mut present, most);
            handler.workers = workers;
            handler.short = 0;
            ok(wal::recover_with_segment_size(&dir, 4096, &mut handler));
        }
        let db = open(&dir);
        let tx = ok(db.begin());
        assert!(ok(tx.scan(rel)) == rows);
    }
}

/// The server decides how much log to keep, and asks at every commit. Nothing
/// goes that recovery needs, whatever is asked for.
#[test]
fn prune_waits_for_the_checkpoint() {
    let dir = scratch("prune");
    let options = Options { frames: 8, segment_size: 4096, checkpoint_bytes: 0, synchronous_commit: true, packed: crate::Keep::Auto };
    let db = ok(Store::open_managed(&dir, options, || Ok(None)));
    let (rel, tid) = setup(&db);
    let fill = || { let mut tx = ok(db.begin()); for n in 0..200 { ok(tx.insert(rel, &row(n))); } ok(tx.commit()); };
    let first = || ok(fs::read_dir(format!("{}/wal", dir))).map(|e| ok(ok(e).file_name().into_string())).min();
    let start = first();
    fill();
    assert!(ok(db.prune(u64::MAX)) == ok(ok(Control::read(&dir)).ok_or(())).redo_lsn);
    let kept = first();
    fill();
    ok(db.prune(u64::MAX));
    assert!(first() == kept);
    ok(db.checkpoint());
    // A standby still needs the old ones.
    ok(db.prune(0));
    assert!(first() == kept);
    let redo = ok(ok(Control::read(&dir)).ok_or(())).redo_lsn;
    assert!(ok(db.prune(u64::MAX)) == redo);
    assert!(first() > kept && first() >= start && first() <= Some(format!("{:016X}", redo)));
    drop(db);
    let db = ok(Store::open_managed(&dir, options, || Ok(None)));
    let tx = ok(db.begin());
    assert!(ok(tx.get(rel, tid)) == Some(row(1)) && ok(tx.scan(rel)).len() == 401);
}

/// A checkpoint beside an open transaction leaves the start of recovery where
/// it was, so it may not put off the next one that moves it.
#[test]
fn a_fuzzy_checkpoint_puts_nothing_off() {
    let dir = scratch("put-off");
    let options = Options { frames: 8, segment_size: 4096, checkpoint_bytes: 8192, synchronous_commit: true, packed: crate::Keep::Auto };
    let db = ok(Store::open_managed(&dir, options, || Ok(None)));
    let (rel, _) = setup(&db);
    while ok(db.tend()) {}
    let redo = || ok(ok(Control::read(&dir)).ok_or(())).redo_lsn;
    let start = redo();
    let mut tx = ok(db.begin());
    for n in 0..400 { ok(tx.insert(rel, &row(n))); }
    ok(db.checkpoint_soon());
    assert!(redo() == start);
    ok(tx.commit());
    assert!(ok(db.tend()));
    let next = redo();
    assert!(next > start && !ok(db.tend()));
    ok(db.checkpoint_soon());
    assert!(redo() > next);
}

#[test]
fn prune_and_undo_across_checkpoint() {
    let dir = scratch("retention");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    ok(db.checkpoint());
    assert!(File::open(format!("{}/wal/0000000000000000", dir)).is_err());
    let mut tx = ok(db.begin());
    ok(tx.update(rel, tid, &row(7)));
    ok(db.checkpoint());
    ok(tx.delete(rel, tid));
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    drop(tx);
    drop(db);
    check(&open(&dir), rel, tid);
}

#[test]
fn checkpoint_then_more_work_and_torn_page() {
    use std::io::Write;
    let dir = scratch("torn");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    ok(db.checkpoint());
    let mut tx = ok(db.begin());
    ok(tx.update(rel, tid, &row(8)));
    ok(tx.commit());
    drop(db);
    let mut file = ok(fs::OpenOptions::new().write(true).open(format!("{}/base/{}", dir, rel)));
    ok(file.write_all(&[255; 64]));
    drop(file);
    let db = open(&dir);
    let tx = ok(db.begin());
    assert!(ok(tx.get(rel, tid)) == Some(row(8)));
}

/// The log is cut behind a commit, and pages that a later one filled are in
/// their files. Whoever reads those is told, and the others are as they were.
#[test]
fn pages_newer_than_the_log_are_told() {
    let dir = scratch("lost_end");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    let fill = |from: i32| {
        let mut tx = ok(db.begin());
        for n in from..from + 300 { ok(tx.insert(rel, &[Value::Int4(n), Value::Text("x".repeat(400))])); }
        ok(tx.commit());
        ok(db.position())
    };
    let keep = fill(1000);
    let end = fill(2000);
    assert!(keep < end);
    drop(db);
    // The whole log explains every page, also after a second crash.
    for _ in 0..2 {
        let db = open(&dir);
        let mut tx = ok(db.begin());
        assert!(ok(tx.scan(rel)).len() == 601);
        ok(tx.abort());
    }
    let db = open(&dir);
    let fill = |from: i32| {
        let mut tx = ok(db.begin());
        for n in from..from + 300 { ok(tx.insert(rel, &[Value::Int4(n), Value::Text("x".repeat(400))])); }
        ok(tx.commit());
        ok(db.position())
    };
    let keep = fill(3000);
    fill(4000);
    drop(db);
    ok(wal::discard_suffix(&dir, 4096, keep));
    let db = open(&dir);
    let mut tx = ok(db.begin());
    assert!(ok(tx.get(rel, tid)) == Some(row(1)));
    match tx.scan(rel) {
        Err(e) => assert!(e.code == "XX001" && e.message.starts_with("invalid page in block ") && e.hint.is_some()),
        Ok(rows) => panic!("{} rows", rows.len()),
    }
    ok(tx.abort());
}

#[test]
fn checkpoints_beside_writers() {
    let dir = scratch("tended");
    let options = Options { frames: 128, segment_size: 65536, checkpoint_bytes: 30_000, synchronous_commit: true, packed: crate::Keep::Auto };
    let db = ok(Store::open(&dir, options));
    assert!(!ok(db.tend()));
    let (rel, tid) = setup(&db);
    let done = Arc::new(AtomicBool::new(false));
    let (other, stop) = (db.clone(), done.clone());
    let worker = std::thread::spawn(move || {
        let mut made = 0;
        while !stop.load(Ordering::Acquire) {
            if ok(other.tend()) { made += 1; }
        }
        made
    });
    let mut rows = vec![(tid, row(1))];
    for n in 0..400 {
        let mut tx = ok(db.begin());
        let spare = ok(tx.create_relation());
        for _ in 0..20 { ok(tx.insert(spare, &row(n))); }
        rows.push((ok(tx.insert(rel, &row(n))), row(n)));
        ok(tx.commit());
        let mut tx = ok(db.begin());
        ok(tx.drop_relation(spare));
        ok(tx.commit());
        let mut tx = ok(db.begin());
        ok(tx.insert(rel, &row(-1)));
        ok(tx.delete(rel, tid));
        ok(tx.abort());
    }
    done.store(true, Ordering::Release);
    assert!(ok(worker.join().map_err(|_| "worker")) > 2);
    let control = ok(Control::read(&dir));
    assert!(control.map_or(false, |c| !c.clean_shutdown && c.redo_lsn == c.checkpoint_lsn));
    // One that is left open when the server is killed.
    let mut tx = ok(db.begin());
    ok(tx.delete(rel, tid));
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    drop(tx);
    drop(db);
    let db = ok(Store::open(&dir, options));
    let mut tx = ok(db.begin());
    rows.sort_by_key(|r| r.0);
    assert!(ok(tx.scan(rel)) == rows);
    ok(tx.abort());
    ok(db.close());
}

#[test]
fn pin_move_reuse_and_rewind() {
    let db = open(&scratch("pin_move"));
    let (rel, tid) = setup(&db);
    let mut tx = ok(db.begin());
    let budget = Budget::new(1 << 20);
    assert!(ok(tx.prepare_image(None,&Budget::new(1),1,1)).is_none());
    let Some(base) = ok(tx.prepare_image(None,&budget,1,1)) else { panic!("no base"); };
    assert!(base.changes().count() == 0);
    let id = ok(base.row_id(rel,tid));
    assert!(id.is_some());
    tx.statement(1,budget.limit());
    let moved = ok(tx.update(rel,tid,&row(2)));
    let mark = tx.mark();
    ok(tx.delete(rel,moved));
    ok(tx.rollback_to(mark));
    let Some(mut next) = ok(tx.prepare_image(Some(&base),&budget,2,1)) else { panic!("no image"); };
    ok(tx.commit());
    ok(next.seal(ok(db.durable())));
    assert!(next.changes().count() == 1);
    assert!(ok(next.row_id(rel,moved)) == id);
    let mut tx = ok(db.begin());
    tx.statement(1,budget.limit());
    ok(tx.delete(rel,moved));
    let new = ok(tx.insert(rel,&row(3)));
    let Some(last) = ok(tx.prepare_image(Some(&next),&budget,3,1)) else { panic!("no image"); };
    ok(tx.commit());
    assert!(ok(last.row_id(rel,new)) != id);
    assert!(ok(Txn::reader(base).scan(rel)) == vec![(tid,row(1))]);
    assert!(ok(Txn::reader(next).scan(rel)) == vec![(moved,row(2))]);
    assert!(ok(Txn::reader(last).scan(rel)) == vec![(new,row(3))]);
}

/// Old and new roots share every untouched leaf. An image above half the
/// limit must survive a commit while a reader still pins the old root.
#[test]
fn shared_leaves_are_charged_once() {
    let db = open(&scratch("shared_leaves"));
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"table"));
    let wide = |n: i32| vec![Value::Int4(n), Value::Text("x".repeat(100))];
    let mut tids = Vec::new();
    for n in 0..2000 { tids.push(ok(tx.insert(rel, &wide(n)))); }
    ok(tx.commit());
    let mut tx = ok(db.begin());
    let probe = Budget::new(1 << 30);
    let Some(sized) = ok(tx.prepare_image(None,&probe,1,1)) else { panic!("no probe"); };
    let size = sized.bytes();
    drop(sized);
    assert!(probe.live() == 0);
    // The image is 60% of the limit.
    let budget = Budget::new(size / 3 * 5);
    let Some(base) = ok(tx.prepare_image(None,&budget,1,1)) else { panic!("no base"); };
    ok(tx.commit());
    let held = Txn::reader(base.clone());
    let mut tx = ok(db.begin());
    tx.statement(1,budget.limit());
    let Some(&first) = tids.first() else { panic!("no rows"); };
    let moved = ok(tx.update(rel,first,&wide(-1)));
    let Some(next) = ok(tx.prepare_image(Some(&base),&budget,2,1)) else { panic!("second root disabled"); };
    ok(tx.commit());
    assert!(budget.live() <= budget.limit());
    assert!(budget.live() < base.bytes() + next.bytes());
    drop(base);
    assert!(ok(held.get(rel,first)) == Some(wide(0)));
    assert!(ok(Txn::reader(next.clone()).get(rel,moved)) == Some(wide(-1)));
    drop(held);
    let shared = budget.live();
    drop(next);
    assert!(budget.live() == 0 && shared > 0);
}

/// An image four times the budget: what isn't in use is in the scratch
/// file, and every root still reads exactly its own rows.
#[test]
fn images_outgrow_the_budget() {
    let db = roomy(&scratch("outgrown"));
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"table"));
    let wide = |n: i32| vec![Value::Int4(n), Value::Text("x".repeat(100))];
    let mut tids = Vec::new();
    for n in 0..4000 { tids.push(ok(tx.insert(rel, &wide(n)))); }
    ok(tx.commit());
    let mut tx = ok(db.begin());
    let probe = Budget::new(1 << 30);
    let Some(sized) = ok(tx.prepare_image(None,&probe,1,1)) else { panic!("no probe"); };
    let size = sized.bytes();
    drop(sized);
    let room = u64::try_from(size).unwrap_or(0);
    let spill = |name: &str, cap: u64| ok(Budget::new(size / 4).with_scratch(&scratch(name),cap));
    // Without room for the rest there is no image, as without the file.
    assert!(ok(tx.prepare_image(None,&Budget::new(size / 4),1,1)).is_none());
    let small = spill("small_scratch",room / 8);
    assert!(ok(tx.prepare_image(None,&small,1,1)).is_none());
    assert!(small.live() == 0 && small.spilled() == 0);
    let budget = spill("large_scratch",room * 4);
    let Some(base) = ok(tx.prepare_image(None,&budget,1,1)) else { panic!("no base"); };
    ok(tx.commit());
    assert!(budget.live() <= budget.limit() && budget.spilled() > room / 4);
    let all: Vec<(Tid,Vec<Value>)> = tids.iter().zip(0..).map(|(t,n)| (*t,wide(n))).collect();
    let old = Txn::reader(base.clone());
    assert!(ok(old.scan(rel)) == all);
    // One commit whose own changes don't fit either.
    let mut tx = ok(db.begin());
    tx.statement(1,budget.limit());
    let mut moved = Vec::new();
    for (tid,n) in tids.iter().zip(0..) {
        if n % 3 == 0 { moved.push((ok(tx.update(rel,*tid,&wide(-n))),n)); }
    }
    if let Some(next) = ok(tx.prepare_image(Some(&base),&budget,2,1)) {
        for (tid,n) in &moved {
            assert!(ok(Txn::reader(next.clone()).get(rel,*tid)) == Some(wide(-n)));
        }
        assert!(ok(Txn::reader(next).scan(rel)).len() == 4000);
    }
    ok(tx.abort());
    // Small commits, each on top of the last.
    let mut root = base.clone();
    for (n,tid) in (0..).zip(tids.iter().step_by(97)) {
        let mut tx = ok(db.begin());
        tx.statement(1,budget.limit());
        let id = ok(root.row_id(rel,*tid));
        let to = ok(tx.update(rel,*tid,&wide(5000 + n)));
        let Some(next) = ok(tx.prepare_image(Some(&root),&budget,u64::try_from(n).unwrap_or(0) + 2,1)) else { panic!("image lost"); };
        ok(tx.commit());
        assert!(budget.live() <= budget.limit());
        assert!(id.is_some() && ok(next.row_id(rel,to)) == id);
        assert!(ok(next.follow(&root,rel,*tid)) == Some((to,true)));
        assert!(ok(Txn::reader(next.clone()).get(rel,to)) == Some(wide(5000 + n)));
        root = next;
    }
    assert!(ok(old.scan(rel)) == all);
    assert!(ok(Txn::reader(root.clone()).scan(rel)).len() == 4000);
    drop((old,base,root));
    assert!(budget.live() == 0 && budget.spilled() == 0);
}

fn counter_step(c: Counter) -> Result<SequenceChange, SqlError> {
    let value = if c.called { c.value.checked_add(1).ok_or_else(corrupt)? } else { c.value };
    if c.called && c.log > 0 {
        return Ok((Counter { value, called: true, log: c.log - 1 }, None));
    }
    Ok((Counter { value, called: true, log: 32 }, Some((value + 32, true))))
}

fn counter_take(seq: &Sequencer, rel: u32) -> i64 {
    let mut got = 0;
    ok(seq.change(rel, &mut |c| {
        let change = counter_step(c)?;
        got = change.0.value;
        Ok(change)
    }));
    got
}

/// Concurrent allocations never repeat, an aborted creator's heap is
/// never consulted, a crash resumes past every logged value and a clean
/// shutdown resumes exactly.
#[test]
fn sequence_counters_are_shared_and_never_reused() {
    let dir = scratch("counters");
    let db = open(&dir);
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.insert(rel, &[Value::Int8(1), Value::Bool(false)]));
    ok(tx.commit());
    let mut workers = Vec::new();
    for _ in 0..8 {
        let seq = db.sequencer();
        workers.push(std::thread::spawn(move || (0..100).map(|_| counter_take(&seq, rel)).collect::<Vec<i64>>()));
    }
    let mut all = BTreeSet::new();
    for w in workers {
        for v in ok(w.join().map_err(|_| corrupt())) { assert!(all.insert(v)); }
    }
    assert!(all.len() == 800 && all.iter().next() == Some(&1) && all.iter().last() == Some(&800));
    let (live, _) = ok(db.sequencer().read(rel));
    assert!(live.value == 800 && live.called);
    // An allocation inside an aborted writer still counts.
    let mut tx = ok(db.begin());
    assert!(ok(tx.sequencer()).change(rel, &mut counter_step).is_ok());
    ok(tx.abort());
    drop(db);
    let db = open(&dir);
    let after = counter_take(&db.sequencer(), rel);
    assert!(after > 801 && after <= 801 + 33);
    // A handle that outlives the clean shutdown can no longer allocate:
    // the checkpoint wrote each counter's exact value.
    let late = db.sequencer();
    ok(db.close());
    assert!(late.change(rel, &mut counter_step).is_err());
    drop(late);
    let db = open(&dir);
    assert!(counter_take(&db.sequencer(), rel) == after + 1);
    // A dropped counter that comes back on rollback carries on without a gap.
    let mut tx = ok(db.begin());
    ok(tx.drop_relation(rel));
    ok(tx.abort());
    assert!(counter_take(&db.sequencer(), rel) == after + 2);
    let after = after + 1;
    // A reader without a handle cannot allocate.
    let mut tx = ok(db.begin());
    let image = ok(tx.prepare_image(None, &Budget::new(1 << 20), 1, 1));
    ok(tx.abort());
    let Some(image) = image else { panic!("no image") };
    let mut reader = Txn::reader(image);
    assert!(reader.sequencer().is_err() && reader.denied());
    assert!(reader.sequence_read(rel).is_err());
    reader.attach_sequencer(Some(db.sequencer()));
    assert!(ok(reader.sequence_read(rel)).0.value == after + 1);
}

#[test]
fn databases_copy_isolate_and_drop() {
    let dir = scratch("spaces");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    let spec = btree::Spec {
        name: "idx".to_string(), unique: true,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }],
    };
    let mut tx = ok(db.begin());
    let index = ok(tx.build_index(spec.clone(), &[(vec![Value::Int4(1)], tid)]));
    ok(tx.catalog_put_shared(90000, b"role"));
    assert!(tx.wrote_shared());
    ok(tx.commit());
    // An abandoned copy leaves nothing behind after restart.
    let mut tx = ok(db.in_space(30000).begin());
    ok(tx.copy_space(DEFAULT_SPACE, 30000));
    drop(tx);
    drop(db);
    let db = open(&dir);
    assert!(ok(db.space_bytes(30000)) == 0);
    let mut tx = ok(db.in_space(20000).begin());
    ok(tx.copy_space(DEFAULT_SPACE, 20000));
    ok(tx.commit());
    let copy = db.in_space(20000);
    assert!(ok(copy.space_bytes(20000)) == ok(db.space_bytes(DEFAULT_SPACE)));
    let mut tx = ok(copy.begin());
    assert!(ok(tx.scan(rel)) == vec![(tid, row(1))]);
    let mut rows = ok(tx.catalog_scan());
    rows.sort();
    assert!(rows == vec![(rel, b"table".to_vec()), (90000, b"role".to_vec())]);
    ok(tx.open_index(index, spec.clone()));
    let added = ok(tx.insert(rel, &row(2)));
    assert!(ok(tx.index_edit(index, &[Value::Int4(2)], added, true)));
    ok(tx.catalog_put(rel, b"copied"));
    ok(tx.catalog_put(90000, b"renamed"));
    assert!(tx.wrote_shared());
    ok(tx.commit());
    drop(copy);
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    assert!(ok(tx.scan(rel)) == vec![(tid, row(1))]);
    let mut rows = ok(tx.catalog_scan());
    rows.sort();
    assert!(rows == vec![(rel, b"table".to_vec()), (90000, b"renamed".to_vec())]);
    assert!(!tx.wrote_shared());
    drop(tx);
    let mut tx = ok(db.in_space(20000).begin());
    assert!(ok(tx.scan(rel)).len() == 2);
    ok(tx.open_index(index, spec.clone()));
    let mut keys = 0;
    ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward, |_, _| { keys += 1; Ok(true) }));
    assert!(keys == 2);
    ok(tx.abort());
    // Each database's images draw on its own share and on the cluster
    // meter; a later image built on a prior root stays enabled.
    let cluster = Budget::new(1 << 20);
    let (first, second) = (cluster.space(), cluster.space());
    first.divide(2);
    second.divide(2);
    assert!(second.limit() == 1 << 19);
    let mut tx = ok(db.begin());
    let Some(home) = ok(tx.prepare_image(None,&first,1,1)) else { panic!("no image in postgres"); };
    ok(tx.abort());
    let mut tx = ok(db.in_space(20000).begin());
    let Some(base) = ok(tx.prepare_image(None,&second,1,1)) else { panic!("no image in copy"); };
    tx.statement(1,second.limit());
    let third = ok(tx.insert(rel, &row(3)));
    let Some(mut next) = ok(tx.prepare_image(Some(&base),&second,2,1)) else { panic!("copy image disabled"); };
    ok(tx.commit());
    ok(next.seal(ok(db.durable())));
    assert!(ok(next.row_id(rel,third)).is_some() && ok(home.row_id(rel,third)).is_none());
    assert!(cluster.live() == first.live() + second.live() && first.live() > 0 && second.live() > 0);
    second.set_share(usize::MAX);
    assert!(second.limit() == 1 << 20);
    drop((home, base, next));
    assert!(cluster.live() == 0);
    // The cluster limit is hard: two databases whose shares each allow
    // an image cannot together exceed it.
    let probe = cluster.space();
    let mut tx = ok(db.begin());
    let Some(view) = ok(tx.prepare_image(None,&probe,1,1)) else { panic!("no probe image"); };
    ok(tx.abort());
    let size = probe.live();
    drop(view);
    let hard = Budget::new(size + size / 2);
    let (a, b) = (hard.space(), hard.space());
    let mut tx = ok(db.begin());
    let kept = ok(tx.prepare_image(None,&a,1,1));
    ok(tx.abort());
    let mut tx = ok(db.begin());
    let refused = ok(tx.prepare_image(None,&b,1,1));
    ok(tx.abort());
    assert!(size > 0 && kept.is_some() && refused.is_none() && hard.live() == size);
    drop(kept);
    assert!(hard.live() == 0);
    let tiny = Budget::new(1).space();
    let mut tx = ok(db.in_space(20000).begin());
    assert!(ok(tx.prepare_image(None,&tiny,1,1)).is_none());
    ok(tx.abort());
    // A rolled-back drop restores everything; a committed one unlinks.
    let mut tx = ok(db.begin());
    ok(tx.drop_space(20000));
    ok(tx.abort());
    assert!(ok(db.space_bytes(20000)) > 0);
    let mut tx = ok(db.begin());
    assert!(tx.drop_space(DEFAULT_SPACE).is_err());
    ok(tx.drop_space(20000));
    ok(tx.commit());
    assert!(ok(db.space_bytes(20000)) == 0);
    let files = ok(std::fs::read_dir(format!("{}/base", dir))).count();
    drop(db);
    let db = open(&dir);
    let tx = ok(db.in_space(20000).begin());
    assert!(tx.scan(rel).is_err());
    assert!(ok(tx.catalog_partition(20000)).is_empty());
    assert!(ok(tx.catalog_partition(SHARED_SPACE)).len() == 1);
    drop(tx);
    assert!(ok(std::fs::read_dir(format!("{}/base", dir))).count() == files);
}

/// Counters belong to physical relations: a copied database starts its
/// own counter at the template's live value, crash recovery resumes each
/// one past its logged value, a committed DROP DATABASE forgets the
/// copy's counters, and moving a database (the upgrade) keeps counting.
#[test]
fn sequence_counters_per_database() {
    let dir = scratch("space-counters");
    let db = open(&dir);
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.insert(rel, &[Value::Int8(1), Value::Bool(false)]));
    ok(tx.commit());
    for want in 1..=3 { assert!(counter_take(&db.sequencer(), rel) == want); }
    let mut tx = ok(db.in_space(20000).begin());
    ok(tx.copy_space(DEFAULT_SPACE, 20000));
    ok(tx.commit());
    let copy = db.in_space(20000);
    assert!(counter_take(&copy.sequencer(), rel) == 4);
    assert!(counter_take(&copy.sequencer(), rel) == 5);
    assert!(counter_take(&db.sequencer(), rel) == 4);
    assert!(ok(db.inner.lock()).counters.len() == 2);
    // The copy's counter is logged through its own heap.
    drop(copy);
    drop(db);
    let db = open(&dir);
    let copied = counter_take(&db.in_space(20000).sequencer(), rel);
    let home = counter_take(&db.sequencer(), rel);
    assert!(copied > 5 && copied <= 5 + 33 && home > 4 && home <= 4 + 33);
    assert!(db.in_space(30000).sequencer().read(rel).is_err());
    let mut tx = ok(db.begin());
    ok(tx.drop_space(20000));
    ok(tx.commit());
    assert!(ok(db.inner.lock()).counters.len() == 1);
    assert!(db.in_space(20000).sequencer().read(rel).is_err());
    let mut tx = ok(db.in_space(30000).begin());
    ok(tx.move_space(DEFAULT_SPACE, 30000));
    ok(tx.commit());
    assert!(counter_take(&db.in_space(30000).sequencer(), rel) == home + 1);
    assert!(db.sequencer().read(rel).is_err());
}

/// The index over the system heap follows every way the heap changes.
#[test]
fn catalog_index_follows_undo() {
    let dir = scratch("entries");
    let db = open(&dir);
    let get = |tx: &Txn, key: u32| ok(tx.catalog_scan()).into_iter().find(|e| e.0 == key).map(|e| e.1);
    let mut tx = ok(db.begin());
    for key in 1..=200 { ok(tx.catalog_put(key, format!("first {}", key).as_bytes())); }
    ok(tx.commit());
    let mut tx = ok(db.begin());
    // Longer values move rows to other places; the undo moves them back.
    let long = vec![b'x'; 3000];
    for key in 1..=20 { ok(tx.catalog_put(key, &long)); }
    ok(tx.catalog_delete(30));
    let mark = tx.mark();
    for key in 1..=20 { ok(tx.catalog_put(key, b"later")); }
    ok(tx.catalog_put(30, b"again"));
    let rel = ok(tx.create_relation());
    ok(tx.rollback_to(mark));
    assert!(tx.drop_relation(rel).is_err());
    assert!(get(&tx, 30).is_none());
    for key in 1..=10 { ok(tx.catalog_delete(key)); }
    ok(tx.catalog_put(30, b"kept"));
    assert!(ok(tx.catalog_scan()).len() == 190);
    ok(tx.abort());
    let mut tx = ok(db.begin());
    assert!(ok(tx.catalog_scan()).len() == 200);
    for key in 1..=200 {
        assert!(get(&tx, key) == Some(format!("first {}", key).into_bytes()));
        ok(tx.catalog_put(key, b"second"));
    }
    ok(tx.catalog_delete(200));
    ok(tx.commit());
    drop(db);
    let db = open(&dir);
    let mut tx = ok(db.begin());
    ok(tx.catalog_put(200, b"third"));
    ok(tx.catalog_put(1, b"third"));
    let all = ok(tx.catalog_scan());
    assert!(all.len() == 200);
    assert!(all.iter().filter(|e| e.1 == b"third").count() == 2);
    ok(tx.commit());
}

/// A private transaction that may change definitions, over `root`.
pub(crate) fn definer(db: &Store, root: &SnapshotGuard) -> Txn {
    let mut tx = Txn::reader(root.clone());
    tx.attach_sequencer(Some(db.sequencer()));
    let manager: Arc<locks::Manager> = Arc::default();
    manager.publish(Some(root.clone()));
    tx.participate(locks::Client { manager, pid: 1, timeout: 0, deadlock: 0,
        repeatable: false, check: None, floor: Arc::default() }, true);
    tx.statement(1, 1 << 20);
    tx.define_privately(true);
    tx
}

/// A row by its key, as the transaction that changes it sees it.
#[test]
fn own_rows_by_key() {
    let db = open(&scratch("own_rows"));
    let (rel, first) = setup(&db);
    let spec = btree::Spec {
        name: "own".to_string(), unique: true,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }],
    };
    let mut tx = ok(db.begin());
    let second = ok(tx.insert(rel, &row(2)));
    let index = ok(tx.build_index(spec.clone(), &[(vec![Value::Int4(1)], first), (vec![Value::Int4(2)], second)]));
    ok(tx.commit());
    let budget = Budget::new(1 << 22);
    let mut tx = ok(db.begin());
    ok(tx.open_index(index, spec.clone()));
    let Some(base) = ok(tx.prepare_image(None,&budget,1,1)) else { panic!("no base"); };
    ok(tx.commit());
    // Where the row is, what is in it, and whether its version is the snapshot's.
    let look = |tx: &Txn, n: i32| match ok(tx.seen_by_key(rel, index, &[Value::Int4(n)])) {
        Some(Some(seen)) => Some((seen.tid, ok(seen.row()), seen.mark.is_some())),
        Some(None) => None,
        None => panic!("no image"),
    };
    let lock = |tx: &Txn, n: i32| match ok(tx.seen_by_key(rel, index, &[Value::Int4(n)])) {
        Some(Some(seen)) => ok(tx.lock_seen(rel, &seen, locks::NO_KEY, locks::WAIT, "t")),
        _ => panic!("no row"),
    };
    let mut tx = definer(&db, &base);
    assert!(look(&tx,1) == Some((first,row(1),true)) && look(&tx,3).is_none());
    // Its own versions, the last one first, without an image of them.
    assert!(lock(&tx,1) == Some((first,None)));
    for n in [5,6] {
        assert!(ok(tx.rewrite(rel, first, &row(n), vec![(index, vec![Value::Int4(1)])])) == first);
        assert!(look(&tx,1) == Some((first,row(n),true)) && look(&tx,2) == Some((second,row(2),true)) && look(&tx,3).is_none());
        assert!(tx.is_late() && lock(&tx,1) == Some((first,None)));
    }
    let mark = tx.mark();
    ok(tx.rewrite(rel, first, &row(7), Vec::new()));
    ok(tx.rollback_to(mark));
    assert!(look(&tx,1) == Some((first,row(6),true)));
    // A new row and one that is gone are only in the image with all edits.
    let new = ok(tx.insert(rel, &row(3)));
    assert!(ok(tx.membership(rel, index, &[Value::Int4(3)], new, true)));
    assert!(look(&tx,3) == Some((new,row(3),false)) && look(&tx,1).map(|r| r.1) == Some(row(6)));
    assert!(lock(&tx,3) == Some((new,None)) && lock(&tx,1) == Some((first,None)));
    assert!(ok(tx.membership(rel, index, &[Value::Int4(2)], second, false)));
    ok(tx.delete(rel, second));
    assert!(look(&tx,2).is_none() && look(&tx,3).map(|r| r.1) == Some(row(3)));
    drop(tx);
    // Someone else changes one row and takes the other away.
    let mut them = ok(db.begin());
    ok(them.open_index(index, spec.clone()));
    them.statement(1, budget.limit());
    let moved = ok(them.update(rel, first, &row(9)));
    if moved != first {
        ok(them.index_edit(index, &[Value::Int4(1)], first, false));
        ok(them.index_edit(index, &[Value::Int4(1)], moved, true));
    }
    ok(them.index_edit(index, &[Value::Int4(2)], second, false));
    ok(them.delete(rel, second));
    let Some(root) = ok(them.prepare_image(Some(&base),&budget,2,1)) else { panic!("no root"); };
    ok(them.commit());
    let tx = definer(&db, &base);
    if let Some(l) = &tx.locks { l.manager.publish(Some(root)); }
    assert!(look(&tx,1) == Some((first,row(1),true)));
    assert!(lock(&tx,1) == Some((moved,Some(row(9)))) && lock(&tx,2).is_none());
    assert!(ok(tx.lock_row(rel, first, locks::NO_KEY, locks::WAIT, "t")) == Some((moved,Some(row(9)))));
    assert!(ok(tx.lock_row(rel, second, locks::NO_KEY, locks::WAIT, "t")).is_none());
}

/// Lock an older table as a statement does before it changes it.
pub(crate) fn alter(tx: &Txn, rel: u32) -> Result<(), SqlError> { tx.alter_lock(rel, &[], locks::EXCLUSIVE, "table") }

fn image(db: &Store, csn: Csn) -> SnapshotGuard {
    let mut tx = ok(db.begin());
    let Some(root) = ok(tx.prepare_image(None, &Budget::new(1 << 22), csn, 1)) else { panic!("no image"); };
    ok(tx.commit());
    root
}

/// Install a private transaction as a session's COMMIT does.
fn install(db: &Store, tx: &Txn, marks: &mut [Mark]) -> Result<(), SqlError> {
    let mut writer = ok(db.begin());
    if let Err(e) = tx.replay(&mut writer, marks) { ok(writer.abort()); return Err(e); }
    writer.commit()
}

/// New relations and definitions stay private until they are installed,
/// follow savepoints, and survive a restart.
#[test]
fn private_definitions() {
    let dir = scratch("private_ddl");
    let db = open(&dir);
    let (old, _) = setup(&db);
    let root = image(&db, 1);
    let mut tx = definer(&db, &root);
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"new table"));
    let first = ok(tx.insert(rel, &row(1)));
    let spec = btree::Spec { name: "key".to_string(), unique: true,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let index = ok(tx.index_heap(rel, spec.clone(), &[(vec![Value::Int4(1)], first)], || Ok(())));
    assert!(tx.created(rel) && tx.created(index) && !tx.created(old));
    let mark = tx.mark();
    let lost = ok(tx.create_relation());
    ok(tx.catalog_put(lost, b"lost"));
    ok(tx.catalog_put(rel, b"changed"));
    ok(alter(&tx, old));
    ok(tx.catalog_put(old, b"changed"));
    let second = ok(tx.insert(rel, &row(2)));
    assert!(ok(tx.membership(rel, index, &[Value::Int4(2)], second, true)));
    ok(tx.rollback_to(mark));
    assert!(!tx.has_relation(lost));
    let kept = ok(tx.create_relation());
    ok(tx.catalog_put(kept, b"kept"));
    let gone = ok(tx.create_relation());
    ok(tx.catalog_put(gone, b"gone"));
    ok(tx.drop_relation(gone));
    ok(tx.catalog_delete(gone));
    let expected = vec![(old, b"table".to_vec()), (rel, b"new table".to_vec()), (kept, b"kept".to_vec())];
    assert!(ok(tx.catalog_scan()) == expected);
    // Nobody else sees any of it, and someone else's commit doesn't undo it.
    let mut other = ok(db.begin());
    assert!(ok(other.catalog_scan()) == vec![(old, b"table".to_vec())]);
    let theirs = ok(other.create_relation());
    ok(other.catalog_put(theirs, b"theirs"));
    ok(other.commit());
    ok(tx.repin(image(&db, 2)));
    assert!(!tx.denied() && tx.defined());
    assert!(ok(tx.catalog_scan()).len() == 4);
    assert!(ok(tx.scan(rel)) == vec![(first, row(1))]);
    let mut marks = [mark];
    ok(install(&db, &tx, &mut marks));
    drop(tx);
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    let mut found = ok(tx.catalog_scan());
    found.sort();
    let mut all = expected;
    all.push((theirs, b"theirs".to_vec()));
    all.sort();
    assert!(found == all);
    assert!(!tx.has_relation(gone) && tx.has_relation(kept));
    ok(tx.open_index(index, spec));
    ok(tx.check_index(index));
    let rows = ok(tx.scan(rel));
    assert!(rows.len() == 1 && rows.first().map(|r| r.1.clone()) == Some(row(1)));
}

/// A large private set goes on to a newer root without its edits being
/// staged again, also where someone else changed the same relation.
#[test]
fn large_sets_move_on() {
    let db = open(&scratch("move_on"));
    let (rel, first) = setup(&db);
    let (other, theirs) = setup(&db);
    let budget = Budget::new(1 << 22);
    let mut tx = ok(db.begin());
    let Some(base) = ok(tx.prepare_image(None,&budget,1,1)) else { panic!("no base"); };
    ok(tx.commit());
    // The next root, after someone changed the row at `tid` of `to`.
    let next = |prior: &SnapshotGuard, to: u32, tid: Tid, csn: Csn| {
        let mut tx = ok(db.begin());
        tx.statement(1,budget.limit());
        let tid = ok(tx.update(to,tid,&row(-9)));
        let Some(root) = ok(tx.prepare_image(Some(prior),&budget,csn,1)) else { panic!("no root"); };
        ok(tx.commit());
        (root,tid)
    };
    let mut tx = definer(&db, &base);
    let made = ok(tx.create_relation());
    ok(tx.catalog_put(made, b"made"));
    let mut mine = Vec::new();
    for n in 0..200 {
        mine.push((ok(tx.insert(rel, &row(n))),row(n)));
        ok(tx.insert(made, &row(n)));
    }
    let mine_too = ok(tx.scan(made));
    // What the transaction sees after `add` more rows of its own.
    let same = |tx: &Txn, mine: &Vec<(Tid,Vec<Value>)>, old: Vec<(Tid,Vec<Value>)>| {
        let mut all = old;
        all.extend(mine.iter().cloned());
        assert!(ok(tx.scan(rel)) == all);
        assert!(ok(tx.scan(made)) == mine_too);
        assert!(ok(tx.catalog_scan()).len() == 3);
    };
    let (second,theirs) = next(&base,other,theirs,2);
    ok(tx.repin(second.clone()));
    same(&tx,&mine,vec![(first,row(1))]);
    assert!(ok(tx.scan(other)) == vec![(theirs,row(-9))]);
    // The older root still has none of it.
    assert!(ok(Txn::reader(second.clone()).scan(rel)) == vec![(first,row(1))]);
    for n in 200..300 { mine.push((ok(tx.insert(rel, &row(n))),row(n))); }
    let Some((gone,_)) = mine.pop() else { panic!("no row"); };
    ok(tx.delete(rel,gone));
    same(&tx,&mine,vec![(first,row(1))]);
    // Now the same relation has a new version of its first row.
    let (third,first) = next(&second,rel,first,3);
    ok(tx.repin(third.clone()));
    same(&tx,&mine,vec![(first,row(-9))]);
    let mark = tx.mark();
    let (fourth,theirs) = next(&third,other,theirs,4);
    ok(tx.delete(rel,first));
    ok(tx.repin(fourth));
    same(&tx,&mine,Vec::new());
    assert!(ok(tx.scan(other)) == vec![(theirs,row(-9))]);
    ok(tx.rollback_to(mark));
    same(&tx,&mine,vec![(first,row(-9))]);
    ok(install(&db, &tx, &mut []));
    let tx = ok(db.begin());
    assert!(ok(tx.scan(rel)).len() == mine.len() + 1);
    assert!(ok(tx.scan(made)).len() == 200);
}

/// A small set of plain edits is put into the image only for who reads what
/// it changes, and reads the same as one that is there at once.
#[test]
fn small_sets_are_late() {
    let db = open(&scratch("late"));
    let (rel, first) = setup(&db);
    let (other, theirs) = setup(&db);
    let budget = Budget::new(1 << 22);
    let mut tx = ok(db.begin());
    let Some(base) = ok(tx.prepare_image(None,&budget,1,1)) else { panic!("no base"); };
    ok(tx.commit());
    let mut tx = definer(&db, &base);
    // A transaction without edits has nothing to be late with.
    assert!(!tx.is_late());
    let start = tx.mark();
    assert!(ok(tx.update(rel,first,&row(5))) == first);
    let new = ok(tx.insert(rel,&row(6)));
    assert!(tx.is_late());
    // Another relation is read from the root, and this one with the edits.
    assert!(ok(tx.scan(other)) == vec![(theirs,row(1))]);
    let whole = vec![(first,row(5)),(new,row(6))];
    assert!(ok(tx.scan(rel)) == whole);
    assert!(ok(tx.get(rel,first)) == Some(row(5)) && ok(tx.get(rel,new)) == Some(row(6)));
    assert!(ok(Txn::reader(base.clone()).scan(rel)) == vec![(first,row(1))]);
    // Once they are read, the next edit goes to where the others are.
    let mark = tx.mark();
    ok(tx.delete(rel,new));
    assert!(!tx.is_late());
    assert!(ok(tx.scan(rel)) == vec![(first,row(5))]);
    ok(tx.rollback_to(mark));
    assert!(tx.is_late() && ok(tx.scan(rel)) == whole);
    // A newer root, of someone who changed the other relation.
    let mut them = ok(db.begin());
    them.statement(1,budget.limit());
    let theirs = ok(them.update(other,theirs,&row(-9)));
    let Some(root) = ok(them.prepare_image(Some(&base),&budget,2,1)) else { panic!("no root"); };
    ok(them.commit());
    ok(tx.repin(root));
    assert!(tx.is_late() && ok(tx.scan(rel)) == whole && ok(tx.scan(other)) == vec![(theirs,row(-9))]);
    // A query keeps what it reads while a routine goes on.
    let before = tx.hold_view();
    ok(tx.delete(rel,new));
    assert!(!tx.is_late() && ok(tx.scan(rel)) == vec![(first,row(5))]);
    tx.release_view(before);
    assert!(ok(tx.scan(rel)) == whole);
    tx.join_view();
    assert!(ok(tx.scan(rel)) == vec![(first,row(5))]);
    // Definitions and large sets are there at once.
    let mark = tx.mark();
    let made = ok(tx.create_relation());
    assert!(!tx.is_late() && tx.has_relation(made) && tx.created(made));
    ok(tx.rollback_to(mark));
    assert!(tx.is_late() && !tx.has_relation(made));
    let mut mine = vec![(first,row(5))];
    for n in 0..100 { mine.push((ok(tx.insert(rel,&row(n))),row(n))); }
    assert!(!tx.is_late() && ok(tx.scan(rel)) == mine);
    let mark = tx.mark();
    ok(tx.rollback_to(start));
    assert!(!tx.is_late() && !tx.pending() && ok(tx.scan(rel)) == vec![(first,row(1))]);
    drop(mark);
    ok(tx.delete(rel,first));
    let last = ok(tx.insert(rel,&row(7)));
    assert!(tx.is_late() && ok(tx.scan(rel)) == vec![(last,row(7))]);
    ok(install(&db, &tx, &mut []));
    let tx = ok(db.begin());
    assert!(ok(tx.scan(rel)).iter().map(|r| r.1.clone()).collect::<Vec<_>>() == vec![row(7)]);
}

/// A private index holds every row at once. Equal keys follow the rows to
/// the addresses that they get at the install, and later rows join them.
#[test]
fn private_index() {
    let dir = scratch("private_index");
    let db = open(&dir);
    let _ = setup(&db);
    let root = image(&db, 1);
    let mut tx = definer(&db, &root);
    let rel = ok(tx.create_relation());
    // Room for the rows and three sets of keys.
    tx.statement(2, 1 << 24);
    let spec = |name: &str, unique: bool| btree::Spec { name: name.to_string(), unique,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let mut rows = Vec::new();
    for n in 0..700i32 {
        let key = if n % 50 == 0 { Value::Null } else { Value::Int4((700 - n) / 3) };
        rows.push((vec![key], ok(tx.insert(rel, &row(n)))));
    }
    // Moved rows and deleted ones change the order of the addresses.
    for (_, tid) in rows.iter().take(100) { ok(tx.update(rel, *tid, &row(9000))); }
    let clash = tx.index_heap(rel, spec("one", true), &rows, || Ok(()));
    assert!(matches!(clash, Err(e) if e.code == "23505"));
    let nulls: Vec<_> = rows.iter().filter(|r| r.0.iter().any(|v| v.is_null())).cloned().collect();
    let sparse = ok(tx.index_heap(rel, spec("nulls", true), &nulls, || Ok(())));
    let index = ok(tx.index_heap(rel, spec("many", false), &rows, || Ok(())));
    let count = |tx: &Txn, index: u32| {
        let mut n = 0;
        ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
            |_, _| { n += 1; Ok(true) }));
        n
    };
    assert!(count(&tx, index) == 700 && count(&tx, sparse) == 14);
    let last = ok(tx.insert(rel, &row(1)));
    assert!(ok(tx.membership(rel, index, &[Value::Int4(5)], last, true)));
    // Someone else's commit makes the image anew.
    let mut other = ok(db.begin());
    let _ = ok(other.create_relation());
    ok(other.commit());
    ok(tx.repin(image(&db, 2)));
    assert!(count(&tx, index) == 701);
    ok(install(&db, &tx, &mut []));
    drop(tx);
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    ok(tx.open_index(index, spec("many", false)));
    ok(tx.open_index(sparse, spec("nulls", true)));
    ok(tx.check_index(index));
    ok(tx.check_index(sparse));
    assert!(count(&tx, index) == 701 && count(&tx, sparse) == 14);
    let heap: BTreeSet<Tid> = ok(tx.scan(rel)).into_iter().map(|r| r.0).collect();
    let mut found = BTreeSet::new();
    ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
        |_, tid| { found.insert(tid); Ok(true) }));
    assert!(found == heap);
}

/// A private set with many new rows is installed page by page. It gives the
/// same rows, index entries and next image as single edits would, follows
/// savepoints, and leaves nothing behind when it's undone or cut off.
#[test]
fn runs_of_new_rows() {
    let dir = scratch("runs_of_rows");
    let db = roomy(&dir);
    let (old, _) = setup(&db);
    let spec = |name: &str, unique: bool| btree::Spec { name: name.to_string(), unique,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let mut first = Vec::new();
    for n in -300..0 { first.push(ok(tx.insert(rel, &row(n)))); }
    let keys: Vec<_> = (-300..0).zip(&first).map(|(n, tid)| (vec![Value::Int4(n)], *tid)).collect();
    let one = ok(tx.build_index(spec("one", true), &keys));
    let many = ok(tx.build_index(spec("many", false), &keys));
    // Slots to take again.
    for (key, tid) in keys.iter().skip(20).step_by(2) {
        for index in [one, many] { assert!(ok(tx.index_edit(index, key, *tid, false))); }
        ok(tx.delete(rel, *tid));
    }
    ok(tx.commit());
    let content = |tx: &Txn| {
        let mut rows = ok(tx.scan(rel));
        for index in [one, many] {
            if !tx.read_view() { ok(tx.check_index(index)); }
            let mut tids = Vec::new();
            ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
                |_, tid| { tids.push(tid); Ok(true) }));
            tids.sort_unstable();
            assert!(tids == rows.iter().map(|r| r.0).collect::<Vec<_>>());
        }
        rows.sort_by_key(|r| match r.1.first() { Some(Value::Int4(n)) => *n, _ => 0 });
        rows.into_iter().map(|r| r.1).collect::<Vec<_>>()
    };
    let before = content(&ok(db.begin()));
    let budget = Budget::new(1 << 26).shadowed();
    let mut reader = ok(db.begin());
    let Some(root) = ok(reader.prepare_image(None, &budget, 1, 1)) else { panic!("no image"); };
    ok(reader.commit());
    let mut tx = definer(&db, &root);
    tx.statement(1, 1 << 28);
    let add = |tx: &mut Txn, n: i32, values: &[Value]| {
        let tid = ok(tx.insert(rel, values));
        assert!(ok(tx.membership(rel, one, &[Value::Int4(n)], tid, true)));
        assert!(ok(tx.membership(rel, many, &[Value::Int4(n % 7)], tid, true)));
        tid
    };
    let wide = |n: i32| vec![Value::Int4(n), Value::Text("w".repeat(n as usize % 300))];
    let mut expected = before.clone();
    let mut mark = None;
    for n in 1..=4000 {
        if n == 2500 { mark = Some((tx.mark(), expected.clone())); }
        let values = if n == 1000 { vec![Value::Int4(n), Value::Text(noise(30_000))] } else { wide(n) };
        let tid = add(&mut tx, n, &values);
        if n % 900 == 0 {
            // A row of the run changes, another one goes.
            ok(tx.update(rel, tid, &[Value::Int4(n), Value::Text("later".to_string())]));
            expected.push(vec![Value::Int4(n), Value::Text("later".to_string())]);
        } else if n % 901 == 0 {
            for (index, key) in [(one, n), (many, n % 7)] {
                assert!(ok(tx.membership(rel, index, &[Value::Int4(key)], tid, false)));
            }
            ok(tx.delete(rel, tid));
        } else { expected.push(values); }
    }
    let Some((mark, half)) = mark else { panic!("no mark"); };
    let mut writer = ok(db.begin());
    let start = writer.mark();
    let mut marks = [mark];
    ok(tx.replay(&mut writer, &mut marks));
    assert!(content(&writer) == expected);
    // Cut off now, nothing of it is left.
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    let copy = format!("{}-cut", dir);
    duplicate(&dir, &copy);
    let other = roomy(&copy);
    let reader = ok(other.begin());
    ok(reader.open_index(one, spec("one", true)));
    ok(reader.open_index(many, spec("many", false)));
    assert!(content(&reader) == before);
    drop(reader);
    // Back to the savepoint, to the start, and all of it again.
    for mark in marks { ok(writer.rollback_to(mark)); }
    assert!(content(&writer) == half);
    ok(writer.rollback_to(start));
    assert!(content(&writer) == before);
    ok(tx.replay(&mut writer, &mut []));
    let Some(next) = ok(writer.prepare_image(Some(&root), &budget, 2, 1)) else { panic!("no image"); };
    ok(writer.commit());
    assert!(content(&Txn::reader(next)) == expected);
    let mut late = ok(db.begin());
    ok(late.insert(old, &row(3)));
    ok(late.abort());
    drop(tx);
    drop(db);
    let db = roomy(&dir);
    let tx = ok(db.begin());
    ok(tx.open_index(one, spec("one", true)));
    ok(tx.open_index(many, spec("many", false)));
    assert!(content(&tx) == expected);
}

/// A private set that removes many rows is installed page by page. Rows in
/// several parts, new rows between the removed ones, savepoints, undo and a
/// cut give what single edits would.
#[test]
fn runs_of_removed_rows() {
    let dir = scratch("runs_removed");
    let db = roomy(&dir);
    let _ = setup(&db);
    let spec = |name: &str, unique: bool| btree::Spec { name: name.to_string(), unique,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let mut rows = Vec::new();
    for n in 0..5000 {
        let width = if n % 1000 == 7 { 30_000 } else { n as usize % 200 };
        rows.push((n, ok(tx.insert(rel, &[Value::Int4(n), Value::Text(noise(width))]))));
    }
    let keys = |by: i32| {
        let mut keys: Vec<_> = rows.iter().map(|(n, tid)| (n % by, *tid)).collect();
        keys.sort_unstable();
        keys.into_iter().map(|(n, tid)| (vec![Value::Int4(n)], tid)).collect::<Vec<_>>()
    };
    let one = ok(tx.build_index(spec("one", true), &keys(1_000_000)));
    let many = ok(tx.build_index(spec("many", false), &keys(7)));
    ok(tx.commit());
    let content = |tx: &Txn| {
        let rows = ok(tx.scan(rel));
        for index in [one, many] {
            if !tx.read_view() { ok(tx.check_index(index)); }
            let mut tids = Vec::new();
            ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
                |_, tid| { tids.push(tid); Ok(true) }));
            tids.sort_unstable();
            assert!(tids == rows.iter().map(|r| r.0).collect::<Vec<_>>());
        }
        let mut names: Vec<i32> = rows.iter().map(|r| match r.1.first() { Some(Value::Int4(n)) => *n, _ => -1 }).collect();
        names.sort_unstable();
        names
    };
    let before = content(&ok(db.begin()));
    assert!(before.len() == 5000);
    let budget = Budget::new(1 << 26).shadowed();
    let mut reader = ok(db.begin());
    let Some(root) = ok(reader.prepare_image(None, &budget, 1, 1)) else { panic!("no image"); };
    ok(reader.commit());
    let mut tx = definer(&db, &root);
    tx.statement(1, 1 << 28);
    let mut mark = None;
    let mut half = Vec::new();
    let mut expected = Vec::new();
    for (n, tid) in &rows {
        if *n == 3000 {
            mark = Some(tx.mark());
            half = expected.clone();
            half.extend(3000..5000);
            half.sort_unstable();
        }
        // A few stay, and a new row now and then ends a run.
        if n % 10 == 9 && *n < 2000 { expected.push(*n); continue; }
        for (index, key) in [(one, *n), (many, n % 7)] {
            assert!(ok(tx.membership(rel, index, &[Value::Int4(key)], *tid, false)));
        }
        ok(tx.delete(rel, *tid));
        if n % 700 == 0 {
            let name = 10_000 + n;
            let tid = ok(tx.insert(rel, &row(name)));
            assert!(ok(tx.membership(rel, one, &[Value::Int4(name)], tid, true)));
            assert!(ok(tx.membership(rel, many, &[Value::Int4(name % 7)], tid, true)));
            expected.push(name);
        }
    }
    expected.sort_unstable();
    let Some(mark) = mark else { panic!("no mark"); };
    let mut writer = ok(db.begin());
    let start = writer.mark();
    let mut marks = [mark];
    ok(tx.replay(&mut writer, &mut marks));
    assert!(content(&writer) == expected);
    // Cut off now, everything is back.
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    let copy = format!("{}-cut", dir);
    duplicate(&dir, &copy);
    let other = roomy(&copy);
    let reader = ok(other.begin());
    ok(reader.open_index(one, spec("one", true)));
    ok(reader.open_index(many, spec("many", false)));
    assert!(content(&reader) == before);
    drop(reader);
    for mark in marks { ok(writer.rollback_to(mark)); }
    assert!(content(&writer) == half);
    ok(writer.rollback_to(start));
    assert!(content(&writer) == before);
    ok(tx.replay(&mut writer, &mut []));
    let Some(next) = ok(writer.prepare_image(Some(&root), &budget, 2, 1)) else { panic!("no image"); };
    ok(writer.commit());
    assert!(content(&Txn::reader(next)) == expected);
    drop(tx);
    drop(db);
    let db = roomy(&dir);
    let tx = ok(db.begin());
    ok(tx.open_index(one, spec("one", true)));
    ok(tx.open_index(many, spec("many", false)));
    assert!(content(&tx) == expected);
}

/// A cleared table has a new file: its new rows, savepoints, undo and a cut
/// give what removing each row would, privately and on the serialized path.
#[test]
fn cleared_tables() {
    let dir = scratch("cleared");
    let db = open(&dir);
    let _ = setup(&db);
    let spec = btree::Spec { name: "one".to_string(), unique: true,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let mut keys = Vec::new();
    for n in 0..3000 { keys.push((vec![Value::Int4(n)], ok(tx.insert(rel, &row(n))))); }
    let index = ok(tx.build_index(spec.clone(), &keys));
    ok(tx.commit());
    let content = |tx: &Txn| {
        let rows = ok(tx.scan(rel));
        if !tx.read_view() { ok(tx.check_index(index)); }
        let mut tids = Vec::new();
        ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
            |_, tid| { tids.push(tid); Ok(true) }));
        tids.sort_unstable();
        assert!(tids == rows.iter().map(|r| r.0).collect::<Vec<_>>());
        let mut names: Vec<i32> = rows.iter().map(|r| match r.1.first() { Some(Value::Int4(n)) => *n, _ => -1 }).collect();
        names.sort_unstable();
        names
    };
    let before = content(&ok(db.begin()));
    let fill = |tx: &mut Txn, from: i32, count: i32| {
        let mut keys = Vec::new();
        for n in from..from + count { keys.push((ok(spec.key(&[Value::Int4(n)])), ok(tx.insert(rel, &row(n))))); }
        ok(tx.refill_index(rel, index, keys, || Ok(())));
    };
    // By the writer itself.
    let mut tx = ok(db.begin());
    let start = tx.mark();
    assert!(ok(tx.clear_table(rel, &[index])));
    assert!(content(&tx).is_empty());
    fill(&mut tx, 5000, 100);
    let mark = tx.mark();
    assert!(ok(tx.clear_table(rel, &[index])));
    fill(&mut tx, 7000, 5);
    assert!(content(&tx) == (7000..7005).collect::<Vec<_>>());
    ok(tx.rollback_to(mark));
    assert!(content(&tx) == (5000..5100).collect::<Vec<_>>());
    ok(tx.rollback_to(start));
    assert!(content(&tx) == before);
    ok(tx.abort());
    // In a private set, whose image follows without reading the store.
    let budget = Budget::new(1 << 26).shadowed();
    let mut reader = ok(db.begin());
    let Some(root) = ok(reader.prepare_image(None, &budget, 1, 1)) else { panic!("no image"); };
    ok(reader.commit());
    let mut tx = definer(&db, &root);
    tx.statement(1, 1 << 28);
    // Without a lock on the table it can't.
    assert!(!ok(tx.clear_table(rel, &[index])));
    ok(tx.alter_lock(rel, &[index], locks::EXCLUSIVE, "t"));
    assert!(ok(tx.clear_table(rel, &[index])));
    assert!(content(&tx).is_empty());
    fill(&mut tx, 9000, 400);
    let expected = content(&tx);
    assert!(expected == (9000..9400).collect::<Vec<_>>());
    assert!(content(&Txn::reader(root.clone())) == before);
    let mut writer = ok(db.begin());
    let start = writer.mark();
    ok(tx.replay(&mut writer, &mut []));
    assert!(content(&writer) == expected);
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    let copy = format!("{}-cut", dir);
    duplicate(&dir, &copy);
    let other = open(&copy);
    let reader = ok(other.begin());
    ok(reader.open_index(index, spec.clone()));
    assert!(content(&reader) == before);
    drop(reader);
    ok(writer.rollback_to(start));
    assert!(content(&writer) == before);
    ok(tx.replay(&mut writer, &mut []));
    let Some(next) = ok(writer.prepare_image(Some(&root), &budget, 2, 1)) else { panic!("no image"); };
    ok(writer.commit());
    assert!(content(&Txn::reader(next)) == expected);
    drop(tx);
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    ok(tx.open_index(index, spec.clone()));
    assert!(content(&tx) == expected);
}

/// Rows and pairs added together leave the same as one by one, in tables of
/// others and one's own, also after going back to a savepoint.
#[test]
fn many_like_one_by_one() {
    let dir = scratch("many_rows");
    let db = open(&dir);
    let spec = |name: &str| btree::Spec { name: name.to_string(), unique: name == "one",
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let mut tx = ok(db.begin());
    let old = ok(tx.create_relation());
    let tid = ok(tx.insert(old, &row(-1)));
    let index = ok(tx.build_index(spec("one"), &[(vec![Value::Int4(-1)], tid)]));
    let Some(root) = ok(tx.prepare_image(None, &Budget::new(1 << 28), 1, 1)) else { panic!("no image"); };
    ok(tx.commit());
    let mut single = definer(&db, &root);
    let mut many = definer(&db, &root);
    let mut made = Vec::new();
    for tx in [&mut single, &mut many] {
        tx.statement(1, 1 << 28);
        let rel = ok(tx.create_relation());
        made.push((rel, ok(tx.index_heap(rel, spec("two"), &[], || Ok(())))));
    }
    let content = |tx: &Txn, rel: u32, index: u32| {
        let rows = ok(tx.scan(rel));
        let mut keys = Vec::new();
        ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
            |key, tid| { keys.push((key.to_vec(), tid)); Ok(true) }));
        assert!(rows.len() == keys.len());
        (rows, keys)
    };
    let add = |single: &mut Txn, many: &mut Txn, from: i32, to: i32| {
        for n in 0..2 {
            let (a, b) = if n == 0 { ((old, index), (old, index)) } else { (made[0], made[1]) };
            let rows: Vec<Vec<Value>> = (from..to).map(|n| row(if n % 2 == 0 { n } else { 100_000 - n })).collect();
            let key = |r: &Vec<Value>| r.iter().take(1).cloned().collect::<Vec<_>>();
            for r in &rows {
                let tid = ok(single.insert(a.0, r));
                assert!(ok(single.membership(a.0, a.1, &key(r), tid, true)));
            }
            let encoded: Vec<_> = rows.iter().map(|r| ok(many.encoded_key(b.1, &key(r)))).collect();
            assert!(many.gathers(b.0));
            let locks: Vec<_> = encoded.iter().filter_map(|k| many.key_lock(b.1, Arc::new(k.clone()))).collect();
            assert!(ok(many.lock_free_keys(&locks, 0)) == locks.len());
            let lacks = |tx: &Txn, keys: &[Vec<u8>]| {
                let mut keys: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
                keys.sort();
                ok(tx.lacks_keys(b.1, &keys))
            };
            for k in &encoded { assert!(!ok(many.has_key(b.1, k))); }
            assert!(lacks(&many, &encoded) && lacks(&many, &[]));
            let tids = ok(many.insert_many(b.0, &rows.iter().map(|r| r.as_slice()).collect::<Vec<_>>()));
            let pairs = encoded.iter().zip(&rows).zip(&tids).map(|((k, r), tid)| (k.clone(), Arc::new(key(r)), *tid)).collect();
            ok(many.pair_many(b.0, b.1, pairs));
            for k in &encoded {
                assert!(ok(many.has_key(b.1, k)));
                // Alone, and behind keys that nobody has.
                assert!(!lacks(&many, std::slice::from_ref(k)));
                assert!(!lacks(&many, &[ok(many.encoded_key(b.1, &[Value::Int4(-5)])), k.clone(), ok(many.encoded_key(b.1, &[Value::Int4(-7)]))]));
            }
        }
    };
    let same = |single: &Txn, many: &Txn| {
        assert!(content(single, old, index) == content(many, old, index));
        assert!(content(single, made[0].0, made[0].1) == content(many, made[1].0, made[1].1));
    };
    add(&mut single, &mut many, 0, 700);
    same(&single, &many);
    let marks = (single.mark(), many.mark());
    let before = content(&many, old, index);
    add(&mut single, &mut many, 700, 703);
    add(&mut single, &mut many, 703, 2703);
    same(&single, &many);
    ok(single.rollback_to(marks.0));
    ok(many.rollback_to(marks.1));
    same(&single, &many);
    assert!(content(&many, old, index) == before);
    add(&mut single, &mut many, 5000, 5400);
    same(&single, &many);
    let expected = content(&many, old, index).0.len();
    let mut writer = ok(db.begin());
    ok(many.replay(&mut writer, &mut []));
    ok(writer.check_index(index));
    assert!(ok(writer.scan(old)).len() == expected);
    ok(writer.commit());
}

/// The writer on the serialized path adds rows and pairs together too: in
/// their order, also around long rows, and a savepoint takes them back.
#[test]
fn many_on_the_serialized_path() {
    let dir = scratch("many_stored");
    let db = open(&dir);
    let _ = setup(&db);
    let spec = |name: &str| btree::Spec { name: name.to_string(), unique: name == "one",
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let one = ok(tx.index_heap(rel, spec("one"), &[], || Ok(())));
    let two = ok(tx.index_heap(rel, spec("two"), &[], || Ok(())));
    assert!(tx.gathers(rel));
    let key = |n: i32| vec![Value::Int4(n)];
    let made = |from: i32, to: i32| (from..to).map(|n| {
        let size = if n % 250 == 3 { 30_000 } else { n as usize % 300 };
        vec![Value::Int4(n), Value::Text(noise(size))]
    }).collect::<Vec<Vec<Value>>>();
    let add = |tx: &mut Txn, from: i32, to: i32| {
        let rows = made(from, to);
        let keys: Vec<_> = (from..to).map(|n| ok(tx.encoded_key(one, &key(n)))).collect();
        for k in &keys { assert!(!ok(tx.has_key(one, k))); }
        let tids = ok(tx.insert_many(rel, &rows.iter().map(|r| r.as_slice()).collect::<Vec<_>>()));
        assert!(tids.len() == rows.len());
        for (row, tid) in rows.iter().zip(&tids) { assert!(ok(tx.get(rel, *tid)).as_ref() == Some(row)); }
        let pairs = keys.iter().zip(from..to).zip(&tids).map(|((k, n), tid)| (k.clone(), Arc::new(key(n)), *tid)).collect();
        ok(tx.pair_many(rel, one, pairs));
        let mut pairs = Vec::new();
        for (n, tid) in (from..to).zip(&tids) { pairs.push((ok(tx.encoded_key(two, &key(n % 7))), Arc::new(key(n % 7)), *tid)); }
        ok(tx.pair_many(rel, two, pairs));
        for k in &keys { assert!(ok(tx.has_key(one, k))); }
    };
    let same = |tx: &Txn, until: i32| {
        let rows = ok(tx.scan(rel));
        for index in [one, two] {
            ok(tx.check_index(index));
            let mut tids = Vec::new();
            ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
                |_, tid| { tids.push(tid); Ok(true) }));
            tids.sort_unstable();
            let mut all: Vec<Tid> = rows.iter().map(|r| r.0).collect();
            all.sort_unstable();
            assert!(tids == all);
        }
        let mut rows: Vec<Vec<Value>> = rows.into_iter().map(|r| r.1).collect();
        rows.sort_by_key(|r| match r.first() { Some(Value::Int4(n)) => *n, _ => 0 });
        assert!(rows == made(0, until));
    };
    add(&mut tx, 0, 900);
    same(&tx, 900);
    let mark = tx.mark();
    add(&mut tx, 900, 901);
    add(&mut tx, 901, 2300);
    same(&tx, 2300);
    ok(tx.rollback_to(mark));
    same(&tx, 900);
    add(&mut tx, 900, 1500);
    same(&tx, 1500);
    ok(tx.commit());
    let mut tx = ok(db.begin());
    add(&mut tx, 1500, 1800);
    ok(tx.abort());
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    ok(tx.open_index(one, spec("one")));
    ok(tx.open_index(two, spec("two")));
    same(&tx, 1500);
}

/// A load that will outgrow the private set is denied early, one that fits
/// goes on.
#[test]
fn loads_that_do_not_fit() {
    let db = open(&scratch("foreseen"));
    let (rel, _) = setup(&db);
    let root = image(&db, 1);
    let mut tx = definer(&db, &root);
    tx.statement(1, 1 << 24);
    ok(tx.insert(rel, &row(0)));
    let before = tx.staged_bytes();
    for n in 1..=1000 { ok(tx.insert(rel, &row(n))); }
    ok(tx.foresee(before, 1000, 1000));
    ok(tx.foresee(before, 1000, 2000));
    ok(tx.foresee(before, 0, 1_000_000));
    assert!(!tx.denied());
    assert!(matches!(tx.foresee(before, 1000, 1_000_000), Err(e) if e.code == "53200"));
    assert!(tx.denied());
    // The writer on the serialized path has no such limit.
    drop(tx);
    let mut tx = ok(db.begin());
    let before = tx.staged_bytes();
    ok(tx.insert(rel, &row(1)));
    ok(tx.foresee(before, 1, 1_000_000_000));
    ok(tx.abort());
}

/// An index built from encoded keys, on both paths, and one that is cancelled.
#[test]
fn index_from_encoded_keys() {
    let dir = scratch("encoded_keys");
    let db = open(&dir);
    let _ = setup(&db);
    let spec = btree::Spec { name: "one".to_string(), unique: true,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let root = image(&db, 1);
    let mut private = definer(&db, &root);
    private.statement(1, 1 << 24);
    let mut made = Vec::new();
    let fill = |tx: &mut Txn| {
        let rel = ok(tx.create_relation());
        let mut keys = Vec::new();
        for n in 0..1500 { keys.push((ok(spec.key(&[Value::Int4(n)])), ok(tx.insert(rel, &row(n))))); }
        (rel, keys)
    };
    let whole = |tx: &Txn, index: u32, keys: &Vec<(Vec<u8>, Tid)>| {
        let mut found = Vec::new();
        ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
            |key, tid| { found.push((key.to_vec(), tid)); Ok(true) }));
        assert!(&found == keys);
    };
    let (rel, keys) = fill(&mut private);
    let index = ok(private.index_keys(rel, spec.clone(), keys.clone(), || Ok(())));
    assert!(!private.denied());
    whole(&private, index, &keys);
    ok(install(&db, &private, &mut []));
    drop(private);
    made.push(index);
    let mut tx = ok(db.begin());
    let (rel, keys) = fill(&mut tx);
    let start = tx.mark();
    let mut calls = 0;
    let result = tx.index_keys(rel, spec.clone(), keys.clone(), || {
        calls += 1;
        if calls == 3 { Err(SqlError::new("57014", "cancelled".to_string())) } else { Ok(()) }
    });
    assert!(matches!(result, Err(e) if e.code == "57014"));
    ok(tx.rollback_to(start));
    let index = ok(tx.index_keys(rel, spec.clone(), keys.clone(), || Ok(())));
    whole(&tx, index, &keys);
    made.push(index);
    ok(tx.commit());
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    for index in made {
        ok(tx.open_index(index, spec.clone()));
        ok(tx.check_index(index));
    }
    whole(&tx, index, &keys);
}

const FILLED: i32 = 16_000;

/// Keys of 300 bytes, so that the index has more leaves than are logged
/// together.
fn wide_key(n: i32) -> Vec<Value> { vec![Value::Text(format!("{:0300}", n))] }

fn filled_spec(wide: bool) -> btree::Spec {
    let ty = if wide { types::Type::Text } else { types::Type::Int4 };
    btree::Spec { name: format!("filled {}", wide), unique: wide, columns: vec![btree::Column { ty, desc: false, nulls_first: false, short: false }] }
}

/// For many rows. With `open`, about each page and each few records of the
/// log wait for the disk.
fn roomy(path: &str) -> Store {
    ok(Store::open(path, Options { frames: 4000, segment_size: 1 << 24, checkpoint_bytes: 0, synchronous_commit: true, packed: crate::Keep::Auto }))
}

fn pairs_of(tx: &Txn, index: u32) -> Vec<(Vec<u8>, Tid)> {
    let mut found = Vec::new();
    ok(tx.range(index, btree::Bound::Unbounded, btree::Bound::Unbounded, btree::Direction::Forward,
        |key, tid| { found.push((key.to_vec(), tid)); Ok(true) }));
    found
}

/// A new row with its pairs in both indexes.
fn add_filled(tx: &mut Txn, (rel, wide, narrow): (u32, u32, u32), n: i32) -> Tid {
    let tid = ok(tx.insert(rel, &row(n)));
    assert!(ok(tx.membership(rel, wide, &wide_key(n), tid, true)));
    assert!(ok(tx.membership(rel, narrow, &[Value::Int4(n % 9)], tid, true)));
    tid
}

/// A table with two indexes, and the start of a commit that brings many rows.
/// Returns the store, the three relations, the private transaction and the
/// transaction that has installed it with this many helpers.
fn filled(dir: &str, helpers: usize) -> (Store, (u32, u32, u32), SnapshotGuard, Txn, u64) {
    let db = roomy(dir);
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let all = (rel, ok(tx.index_heap(rel, filled_spec(true), &[], || Ok(()))), ok(tx.index_heap(rel, filled_spec(false), &[], || Ok(()))));
    let Some(root) = ok(tx.prepare_image(None, &Budget::new(1 << 30), 1, 1)) else { panic!("no image"); };
    ok(tx.commit());
    let mut private = definer(&db, &root);
    private.statement(1, 1 << 30);
    // Not in the order of the keys.
    for n in 0..FILLED { let _ = add_filled(&mut private, all, (n * 7) % FILLED); }
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    duplicate(dir, &format!("{}-before", dir));
    let from = ok(db.inner.wal.end_lsn());
    let mut writer = ok(db.begin());
    writer.helpers = helpers;
    let start = writer.mark();
    ok(private.replay(&mut writer, &mut []));
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    let _ = fs::remove_dir_all(format!("{}-log", dir));
    duplicate(&format!("{}/wal", dir), &format!("{}-log", dir));
    // Taken back and done again, it's the same.
    let whole = |tx: &Txn| {
        assert!(ok(tx.scan(rel)).len() == FILLED as usize);
        for index in [all.1, all.2] {
            ok(tx.check_index(index));
            let pairs = pairs_of(tx, index);
            assert!(pairs.len() == FILLED as usize && pairs.windows(2).all(|w| matches!(w, [a, b] if a < b)));
        }
    };
    whole(&writer);
    ok(writer.rollback_to(start));
    assert!(ok(writer.scan(rel)).is_empty() && pairs_of(&writer, all.1).is_empty() && pairs_of(&writer, all.2).is_empty());
    ok(private.replay(&mut writer, &mut []));
    whole(&writer);
    (db, all, root, writer, from)
}

/// The files of the log, without what comes before `from`: commits have
/// their time in them.
fn log_of(dir: &str, from: u64) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for item in ok(fs::read_dir(format!("{}-log", dir))) {
        let item = ok(item);
        let name = ok(item.file_name().into_string());
        let mut bytes = ok(fs::read(item.path()));
        let start = ok(u64::from_str_radix(&name, 16));
        for b in bytes.iter_mut().take(from.saturating_sub(start) as usize) { *b = 0; }
        out.push((name, bytes));
    }
    out.sort();
    out
}

/// An index without pairs that gets many is built from its leaves up when
/// they are installed. Threads that help don't change the log. Wherever a
/// crash cuts it off, the index is empty again and can be filled.
#[test]
fn new_indexes_are_filled_at_once() {
    let (alone, helped) = (scratch("filled_alone"), scratch("filled_helped"));
    let (db, _, _, mut writer, first) = filled(&alone, 0);
    ok(writer.commit());
    drop(db);
    let (db, all, root, mut writer, from) = filled(&helped, 3);
    assert!(from == first && log_of(&helped, from) == log_of(&alone, from));
    let log = log_of(&helped, 0);
    // The next image has the same pairs as the pages.
    let budget = Budget::new(1 << 28).shadowed();
    let Some(next) = ok(writer.prepare_image(Some(&root), &budget, 2, 1)) else { panic!("no image"); };
    ok(writer.commit());
    let stored = ok(db.begin());
    let reader = Txn::reader(next);
    for index in [all.1, all.2] { assert!(pairs_of(&reader, index) == pairs_of(&stored, index)); }
    drop(reader);
    drop(stored);
    drop(db);
    let db = roomy(&helped);
    let tx = ok(db.begin());
    ok(tx.open_index(all.1, filled_spec(true)));
    ok(tx.open_index(all.2, filled_spec(false)));
    for index in [all.1, all.2] {
        ok(tx.check_index(index));
        assert!(pairs_of(&tx, index).len() == FILLED as usize);
    }
    drop(tx);
    drop(db);
    // The log as far as it had got, from nothing of the load to all but its decision.
    let end: usize = log.iter().map(|(name, bytes)| {
        let used = bytes.len().saturating_sub(bytes.iter().rev().take_while(|b| **b == 0).count());
        if used == 0 { 0 } else { ok(usize::from_str_radix(name, 16)).saturating_add(used) }
    }).max().unwrap_or(0);
    let from = from as usize;
    assert!(end > from + (1 << 22));
    let most = 24;
    for step in 0..=most {
        // Most cuts are near the end, where the metapages are.
        let left = (end - from) * (most - step) * (most - step) / (most * most);
        let cut = end - left;
        let copy = format!("{}-cut{}", helped, step);
        duplicate(&format!("{}-before", helped), &copy);
        for (name, bytes) in &log {
            let at = ok(usize::from_str_radix(name, 16));
            let mut bytes = bytes.clone();
            for b in bytes.iter_mut().skip(cut.saturating_sub(at)) { *b = 0; }
            if at < cut { ok(fs::write(format!("{}/wal/{}", copy, name), bytes)); }
        }
        let db = roomy(&copy);
        let mut tx = ok(db.begin());
        ok(tx.open_index(all.1, filled_spec(true)));
        ok(tx.open_index(all.2, filled_spec(false)));
        assert!(ok(tx.scan(all.0)).is_empty());
        for index in [all.1, all.2] {
            ok(tx.check_index(index));
            assert!(pairs_of(&tx, index).is_empty());
        }
        for n in 0..40 { let _ = add_filled(&mut tx, all, n); }
        for index in [all.1, all.2] {
            ok(tx.check_index(index));
            assert!(pairs_of(&tx, index).len() == 40);
        }
        ok(tx.commit());
        drop(db);
        ok(fs::remove_dir_all(&copy));
    }
}

/// The image after an index was built has the pairs that the build knew,
/// with what the transaction changed later, and not those of an index that
/// it dropped again.
#[test]
fn images_share_the_keys_of_a_build() {
    let dir = scratch("shared_keys");
    let db = open(&dir);
    let _ = setup(&db);
    let spec = |name: &str| btree::Spec { name: name.to_string(), unique: false,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let mut keys = Vec::new();
    for n in 0..3000 { keys.push((ok(spec("a").key(&[Value::Int4(n % 1000)])), ok(tx.insert(rel, &row(n))))); }
    ok(tx.commit());
    keys.sort();
    let budget = Budget::new(1 << 26).shadowed();
    let mut tx = ok(db.begin());
    let Some(root) = ok(tx.prepare_image(None, &budget, 1, 1)) else { panic!("no image"); };
    ok(tx.commit());
    let build = |tx: &mut Txn| {
        let kept = ok(tx.index_keys(rel, spec("kept"), keys.clone(), || Ok(())));
        let gone = ok(tx.index_keys(rel, spec("gone"), keys.clone(), || Ok(())));
        for n in 0..20 {
            let tid = ok(tx.insert(rel, &row(n)));
            assert!(ok(tx.membership(rel, kept, &[Value::Int4(n * 50)], tid, true)));
        }
        ok(tx.drop_relation(gone));
        kept
    };
    // On the serialized path, and in a private transaction.
    let mut writer = ok(db.begin());
    writer.statement(1, 1 << 26);
    let first = build(&mut writer);
    let Some(next) = ok(writer.prepare_image(Some(&root), &budget, 2, 1)) else { panic!("no image"); };
    ok(writer.commit());
    let mut private = definer(&db, &next);
    private.statement(2, 1 << 26);
    ok(alter(&private, rel));
    let second = build(&mut private);
    let mut writer = ok(db.begin());
    ok(private.replay(&mut writer, &mut []));
    let Some(last) = ok(writer.prepare_image(Some(&next), &budget, 3, 1)) else { panic!("no image"); };
    ok(writer.commit());
    let stored = ok(db.begin());
    let reader = Txn::reader(last);
    for index in [first, second] {
        ok(stored.check_index(index));
        let pairs = pairs_of(&stored, index);
        assert!(pairs.len() == 3020 && pairs == pairs_of(&reader, index));
    }
}

/// A sequence made privately counts without the store's counters. A later
/// OID never repeats one that was reserved, even after a crash.
#[test]
fn private_sequences() {
    let dir = scratch("private_sequence");
    let db = open(&dir);
    let _ = setup(&db);
    let root = image(&db, 1);
    let mut tx = definer(&db, &root);
    let rel = ok(tx.create_relation());
    ok(tx.insert(rel, &[Value::Int8(1), Value::Bool(false)]));
    let mark = tx.mark();
    let mut take = |c: Counter| {
        let value = if c.called { c.value.saturating_add(1) } else { c.value };
        Ok((Counter { value, called: true, log: 0 }, None))
    };
    for _ in 0..3 { assert!(ok(tx.sequence_change(rel, &mut take)) == 0); }
    ok(tx.rollback_to(mark));
    assert!(ok(tx.sequence_read(rel)).0 == Counter { value: 3, called: true, log: 0 });
    let key = ok(tx.catalog_oid());
    ok(tx.catalog_put(key, b"sequence"));
    ok(install(&db, &tx, &mut []));
    drop(tx);
    assert!(ok(db.sequencer().read(rel)).0.value == 3);
    drop(db);
    let db = open(&dir);
    assert!(ok(db.sequencer().read(rel)).0.value == 3);
    let mut tx = ok(db.begin());
    assert!(ok(tx.catalog_oid()) > key);
}

/// A name that is being defined can't be taken twice, and a definition
/// read before someone else's commit is not trusted.
#[test]
fn private_names() {
    let db = open(&scratch("private_names"));
    let _ = setup(&db);
    let root = image(&db, 1);
    let manager: Arc<locks::Manager> = Arc::default();
    manager.publish(Some(root.clone()));
    let start = |pid: u32, timeout: u64| {
        let mut tx = definer(&db, &root);
        tx.participate(locks::Client { manager: manager.clone(), pid, timeout, deadlock: 0, repeatable: false, check: None, floor: Arc::default() }, true);
        tx
    };
    let mut one = start(1, 0);
    // The entries of this test are their names.
    let claim = |tx: &Txn, space: u32, name: &str| tx.claim(space, name, &|_, bytes| bytes == name.as_bytes());
    ok(claim(&one, 2200, "t"));
    let rel = ok(one.create_relation());
    ok(one.catalog_put(rel, b"t"));
    assert!(one.owns_definition(rel));
    let two = start(2, 20);
    ok(claim(&two, 2200, "other"));
    ok(claim(&two, 2201, "t"));
    assert!(matches!(claim(&two, 2200, "t"), Err(e) if e.code == "55P03") && !two.outdated());
    ok(install(&db, &one, &mut []));
    manager.publish(Some(image(&db, 2)));
    manager.end(1,true);
    ok(claim(&two, 2200, "unrelated"));
    assert!(!two.outdated() && !two.denied());
    assert!(matches!(claim(&two, 2200, "t"), Err(e) if e.code == "XX000"));
    assert!(two.outdated() && two.denied());
    two.again();
    assert!(!two.outdated() && !two.denied());
}

/// An older table is changed under its lock. Who comes later waits, and then
/// starts over; a savepoint that is rolled back gives the lock up.
#[test]
fn private_alterations() {
    let db = open(&scratch("private_alter"));
    let (rel, tid) = setup(&db);
    let root = image(&db, 1);
    let manager: Arc<locks::Manager> = Arc::default();
    manager.publish(Some(root.clone()));
    let start = |pid: u32, repeatable: bool| {
        let mut tx = definer(&db, &root);
        tx.participate(locks::Client { manager: manager.clone(), pid, timeout: 20, deadlock: 0, repeatable, check: None, floor: Arc::default() }, true);
        tx
    };
    // Without the lock the change is refused, and goes to the other path.
    let mut one = start(1, false);
    assert!(matches!(one.catalog_put(rel, b"one"), Err(e) if e.code == "25006") && one.denied());
    one.again();
    let mark = one.mark();
    ok(alter(&one, rel));
    assert!(one.alters(rel) && one.altered().contains(&rel));
    ok(one.rollback_to(mark));
    assert!(!one.alters(rel) && one.altered().is_empty());
    ok(start(2, false).relation(rel, locks::ROW_EXCLUSIVE, locks::WAIT, "table"));
    assert!(matches!(alter(&one, rel), Err(e) if e.code == "55P03"));
    manager.end(2,true);
    one.again();
    // A comment keeps nobody out and is no news.
    let quiet = start(3, true);
    ok(quiet.alter_lock(rel, &[], locks::MAINTAIN, "table"));
    assert!(quiet.alters(rel) && quiet.altered().is_empty());
    assert!(matches!(alter(&quiet, rel), Err(e) if e.code == "25006") && quiet.denied());
    manager.end(3,true);
    ok(alter(&one, rel));
    ok(one.delete(rel, tid));
    ok(one.drop_relation(rel));
    ok(one.catalog_delete(rel));
    let two = start(2, false);
    assert!(matches!(two.relation(rel, locks::ACCESS, locks::WAIT, "table"), Err(e) if e.code == "55P03"));
    assert!(!two.outdated());
    ok(install(&db, &one, &mut []));
    manager.publish(Some(image(&db, 2)));
    manager.alter(&one.altered(), 2);
    manager.end(1,true);
    // Whoever read the table's definition before that commit runs again.
    assert!(two.relation(rel, locks::ACCESS, locks::WAIT, "table").is_err() && two.outdated());
    // A kept snapshot still has the table, but can't write to it.
    let kept = start(4, true);
    ok(kept.relation(rel, locks::ACCESS, locks::WAIT, "table"));
    assert!(matches!(kept.relation(rel, locks::ROW_EXCLUSIVE, locks::WAIT, "table"), Err(e) if e.code == "40001"));
    assert!(ok(kept.scan(rel)).len() == 1);
    assert!(!ok(db.begin()).has_relation(rel));
}

/// Two transactions that change one definition: the second one to commit
/// fails, whether or not it saw the first one's commit.
#[test]
fn private_definitions_conflict() {
    let db = open(&scratch("private_ddl_conflict"));
    let (rel, _) = setup(&db);
    let root = image(&db, 1);
    let mut one = definer(&db, &root);
    ok(alter(&one, rel));
    ok(one.catalog_put(rel, b"one"));
    let mut two = definer(&db, &root);
    ok(alter(&two, rel));
    ok(two.catalog_put(rel, b"two"));
    ok(install(&db, &one, &mut []));
    assert!(matches!(two.repin(image(&db, 2)), Err(e) if e.code == "XX000"));
    let mut two = definer(&db, &root);
    ok(alter(&two, rel));
    ok(two.catalog_delete(rel));
    assert!(matches!(install(&db, &two, &mut []), Err(e) if e.code == "XX000"));
    let tx = ok(db.begin());
    assert!(ok(tx.catalog_scan()) == vec![(rel, b"one".to_vec())]);
}

/// A power loss can forget the files that an open transaction created,
/// whatever part of its log survives.
#[test]
fn uncommitted_files_may_vanish() {
    let dir = scratch("vanish");
    let db = open(&dir);
    let (rel, tid) = setup(&db);
    let mut tx = ok(db.begin());
    let mark = tx.mark();
    let undone = ok(tx.create_relation());
    ok(tx.insert(undone, &row(5)));
    ok(tx.rollback_to(mark));
    let new = ok(tx.create_relation());
    ok(tx.catalog_put(new, b"new"));
    ok(db.checkpoint());
    let first = ok(tx.insert(new, &row(1)));
    let spec = btree::Spec { name: "key".to_string(), unique: true,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let index = ok(tx.build_index(spec, &[(vec![Value::Int4(1)], first)]));
    let second = ok(tx.insert(new, &row(2)));
    assert!(ok(tx.membership(new, index, &[Value::Int4(2)], second, true)));
    ok(tx.update(rel, tid, &row(9)));
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    for lost in [vec![new, index], vec![index], vec![new], vec![]] {
        let copy = format!("{}-{}", dir, lost.iter().map(|n| n.to_string()).collect::<Vec<_>>().join("-"));
        duplicate(&dir, &copy);
        for n in &lost { ok(fs::remove_file(format!("{}/base/{}", copy, n))); }
        let other = open(&copy);
        check(&other, rel, tid);
        let mut tx = ok(other.begin());
        assert!(!tx.has_relation(new) && !tx.has_relation(index));
        // The lost numbers are not used again.
        assert!(ok(tx.create_relation()) > index);
        ok(tx.commit());
    }
    ok(tx.abort());
    check(&db, rel, tid);
}

/// Copy a cluster's files as they are now.
fn duplicate(from: &str, to: &str) {
    ok(fs::create_dir_all(to));
    for item in ok(fs::read_dir(from)) {
        let item = ok(item);
        let name = ok(item.file_name().into_string());
        let (source, target) = (format!("{}/{}", from, name), format!("{}/{}", to, name));
        if ok(item.file_type()).is_dir() { duplicate(&source, &target); }
        else { ok(fs::copy(source, target)); }
    }
}

/// A catalog entry that takes several rows behaves like any other.
#[test]
fn large_catalog_entries() {
    let dir = scratch("large-entries");
    let db = open(&dir);
    let text = |n: usize, seed: usize| (0..n).map(|i| (i.wrapping_mul(31).wrapping_add(seed) % 251) as u8).collect::<Vec<u8>>();
    let stored = |db: &Store| {
        let mut rows = ok(ok(db.begin()).catalog_scan());
        rows.sort();
        rows
    };
    // Around the size of a page, and of two parts.
    for (key, n) in [(1, 8150), (2, 8151), (3, 8152), (4, 8160), (5, 16000), (6, 16001), (7, 300_000)] {
        let mut tx = ok(db.begin());
        ok(tx.catalog_put(key, &text(n, 1)));
        assert!(ok(tx.entry_bytes(key)) == Some(text(n, 1)));
        ok(tx.commit());
    }
    let mut tx = ok(db.begin());
    ok(tx.catalog_put(8, b"small"));
    // Fewer parts, one part, more parts, and an entry that grows.
    ok(tx.catalog_put(7, &text(20_000, 2)));
    ok(tx.catalog_put(6, b"six"));
    ok(tx.catalog_put(5, &text(50_000, 2)));
    ok(tx.catalog_put(1, &text(9_000, 2)));
    ok(tx.catalog_delete(4));
    ok(tx.commit());
    let expected = vec![(1, text(9_000, 2)), (2, text(8151, 1)), (3, text(8152, 1)), (5, text(50_000, 2)),
        (6, b"six".to_vec()), (7, text(20_000, 2)), (8, b"small".to_vec())];
    assert!(stored(&db) == expected);
    let mut tx = ok(db.begin());
    ok(tx.catalog_put(7, &text(90_000, 3)));
    ok(tx.catalog_delete(5));
    ok(tx.catalog_put(8, &text(70_000, 3)));
    ok(tx.abort());
    assert!(stored(&db) == expected);
    // Whatever a stopped server had not committed is gone.
    let mut tx = ok(db.begin());
    ok(tx.catalog_put(2, &text(90_000, 3)));
    ok(tx.catalog_delete(7));
    drop(tx);
    drop(db);
    let db = open(&dir);
    assert!(stored(&db) == expected);
    let mut tx = ok(db.in_space(20000).begin());
    ok(tx.copy_space(DEFAULT_SPACE, 20000));
    ok(tx.commit());
    assert!(stored(&db.in_space(20000)) == expected);
    let mut tx = ok(db.begin());
    ok(tx.drop_space(20000));
    ok(tx.commit());
    assert!(stored(&db.in_space(20000)).is_empty());
    assert!(stored(&db) == expected);
}

/// `n` letters that no packing makes shorter, always the same ones.
pub(crate) fn noise(n: usize) -> String {
    let mut x = 88_172_645_463_325_252u64;
    (0..n).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; char::from(b'0' + (x >> 40) as u8 % 64) }).collect()
}

/// A row whose encoded length is `n` plus ten.
fn long(n: usize) -> Vec<Value> { vec![Value::Text(noise(n))] }

/// Long values take less room when they repeat, in the heap and after a restart,
/// and those of columns that are kept plain don't.
#[test]
fn long_values_take_less_room() {
    let dir = scratch("packed");
    let db = open(&dir);
    let row = |n: i32| vec![Value::Int4(n), Value::Text("words that repeat ".repeat(3000)), Value::Bytea(vec![7; 20_000])];
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"table"));
    let first = ok(tx.insert(rel, &row(1)));
    assert!(tuples(&db, rel) == 1);
    tx.keep_plain(rel, vec![false, true, false]);
    let second = ok(tx.insert(rel, &row(2)));
    assert!(tuples(&db, rel) == 1 + 7);
    // A row that is written again follows the rule of its time.
    let second = ok(tx.update(rel, second, &row(3)));
    tx.keep_plain(rel, Vec::new());
    let second = ok(tx.update(rel, second, &row(4)));
    assert!(tuples(&db, rel) == 2);
    ok(tx.commit());
    assert!(db.has(wal::Feature::PackedValues));
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    assert!(ok(tx.get(rel, first)) == Some(row(1)) && ok(tx.get(rel, second)) == Some(row(4)));
}

/// Every tuple of a heap, parts included.
fn tuples(db: &Store, rel: u32) -> usize {
    let s = ok(db.inner.lock());
    let mut count = 0;
    ok(s.heaps.get(&rel).map_or(Err(corrupt()), |h| h.scan(|_, _| { count += 1; Ok(()) })));
    count
}

#[test]
fn long_rows_round_trip_and_reopen() {
    let dir = scratch("long_rows");
    let db = open(&dir);
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"table"));
    let mut rows = Vec::new();
    // A full tuple, one byte more, and many pages.
    for n in [8150, 8151, 8160, 16000, 16296, 100_000, 3] {
        let tid = ok(tx.insert(rel, &long(n)));
        assert!(ok(tx.get(rel, tid)) == Some(long(n)));
        assert!(ok(tx.stamp(rel, tid)) == ok(tx.row_xid()));
        rows.push((tid, long(n)));
    }
    rows.sort_by_key(|r| r.0);
    assert!(ok(tx.scan(rel)) == rows);
    ok(tx.commit());
    drop(db);
    let db = open(&dir);
    let tx = ok(db.begin());
    assert!(ok(tx.scan(rel)) == rows);
}

#[test]
fn long_row_updates_and_savepoints_leave_no_parts() {
    let db = open(&scratch("long_updates"));
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let tid = ok(tx.insert(rel, &long(50_000)));
    let parts = tuples(&db, rel);
    assert!(parts == 7);
    let mark = tx.mark();
    let short = ok(tx.update(rel, tid, &long(5)));
    assert!(tuples(&db, rel) == 1);
    let again = ok(tx.update(rel, short, &long(90_000)));
    assert!(ok(tx.get(rel, again)) == Some(long(90_000)));
    ok(tx.delete(rel, again));
    assert!(tuples(&db, rel) == 0);
    ok(tx.rollback_to(mark));
    assert!(tuples(&db, rel) == parts);
    assert!(ok(tx.scan(rel)) == vec![(tid, long(50_000))]);
    ok(tx.commit());
    let mut tx = ok(db.begin());
    ok(tx.update(rel, tid, &long(20_000)));
    ok(tx.insert(rel, &long(30_000)));
    ok(tx.abort());
    assert!(tuples(&db, rel) == parts);
    let mut tx = ok(db.begin());
    assert!(ok(tx.scan(rel)) == vec![(tid, long(50_000))]);
    ok(tx.delete(rel, tid));
    ok(tx.commit());
    assert!(tuples(&db, rel) == 0);
}

#[test]
fn an_unfinished_long_row_is_undone_at_restart() {
    let dir = scratch("long_crash");
    let db = open(&dir);
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"table"));
    let tid = ok(tx.insert(rel, &long(40_000)));
    ok(tx.commit());
    let parts = tuples(&db, rel);
    let mut tx = ok(db.begin());
    ok(tx.update(rel, tid, &long(70_000)));
    ok(tx.insert(rel, &long(25_000)));
    drop(tx);
    drop(db);
    let db = open(&dir);
    assert!(tuples(&db, rel) == parts);
    let tx = ok(db.begin());
    assert!(ok(tx.scan(rel)) == vec![(tid, long(40_000))]);
}

/// A chain is file content: each way it can lie is refused.
#[test]
fn broken_chains_are_refused() {
    let db = open(&scratch("long_broken"));
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let head = |length: u32, next: Tid| {
        let mut out = vec![3];
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&next.0.to_le_bytes());
        out.extend_from_slice(&next.1.to_le_bytes());
        out.extend_from_slice(&[2, 3, 0, 0, 0]);
        out
    };
    let part = |next: Tid| {
        let mut out = vec![4];
        out.extend_from_slice(&next.0.to_le_bytes());
        out.extend_from_slice(&next.1.to_le_bytes());
        out.push(0);
        out
    };
    let h = ok(db.inner.lock()).heaps.get(&rel).cloned();
    let h = ok(h.ok_or_else(corrupt));
    let mut lsn = 1_000_000;
    let mut put = |bytes: &[u8]| {
        ok(h.insert(bytes, &mut |_, _, _| { lsn += 1; Ok(lsn) })).0
    };
    // A part that names itself, one that is missing, a short chain, a head
    // that claims the most there is, and a head that names a row.
    let looped = put(&part((0, 0)));
    assert!(looped == (0, 0));
    let bad = [put(&head(1000, looped)), put(&head(100, (9, 9))), put(&head(7, (u32::MAX, u16::MAX))),
        put(&head(u32::MAX, (u32::MAX, u16::MAX)))];
    let other = put(&head(6, bad[0]));
    for tid in bad.into_iter().chain([other]) {
        assert!(matches!(tx.get(rel, tid), Err(e) if e.code == "XX001"));
    }
    assert!(tx.scan(rel).is_err());
    // A part is not a row.
    assert!(ok(tx.get(rel, looped)) == None);
    assert!(matches!(tx.delete(rel, looped), Err(e) if e.code == "02000"));
}

/// A rewrite keeps every row's bytes and its place in the index, and is all
/// or nothing across an abort and a restart.
#[test]
fn rewrite_compacts_or_leaves_all() {
    let dir = scratch("rewrite");
    let db = open(&dir);
    let spec = btree::Spec { name: "idx".to_string(), unique: true,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let wide = |n: i32| vec![Value::Int4(n), Value::Text(noise(if n == 7 { 20000 } else { 1000 }))];
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let index = ok(tx.build_index(spec.clone(), &[]));
    for n in 0..80 {
        let tid = ok(tx.insert(rel, &wide(n)));
        ok(tx.index_edit(index, &[Value::Int4(n)], tid, true));
    }
    for (tid, values) in ok(tx.scan(rel)) {
        if let Some(Value::Int4(n)) = values.first() {
            if n % 8 != 7 {
                ok(tx.index_edit(index, &[Value::Int4(*n)], tid, false));
                ok(tx.delete(rel, tid));
            }
        }
    }
    ok(tx.commit());
    let rows = |db: &Store| {
        let mut tx = ok(db.begin());
        ok(tx.open_index(index, spec.clone()));
        ok(tx.check_index(index));
        let mut found = Vec::new();
        for (tid, values) in ok(tx.scan(rel)) {
            let stamp = ok(tx.stamp(rel, tid));
            found.push((values, stamp));
        }
        let size = ok(tx.relation_bytes(rel));
        ok(tx.abort());
        (found, size)
    };
    let (before, size) = rows(&db);
    assert!(before.len() == 10);
    let mut tx = ok(db.begin());
    ok(tx.rewrite_relation(rel, &[(index, spec.clone())], || Ok(())));
    ok(tx.abort());
    assert!(rows(&db) == (before.clone(), size));
    let mut tx = ok(db.begin());
    let mut left = 3;
    assert!(tx.rewrite_relation(rel, &[(index, spec.clone())], || {
        if left == 0 { return Err(SqlError::new("57014", "cancelled".to_string())); }
        left -= 1;
        Ok(())
    }).is_err());
    ok(tx.abort());
    assert!(rows(&db) == (before.clone(), size));
    let mut tx = ok(db.begin());
    ok(tx.rewrite_relation(rel, &[(index, spec.clone())], || Ok(())));
    ok(tx.commit());
    drop(db);
    let db = open(&dir);
    let (after, smaller) = rows(&db);
    assert!(after == before && smaller < size);
}

/// An image that is made while others commit ends as the store is: rows that
/// move, come and go, long ones, and tables made, emptied and dropped.
#[test]
fn first_images_beside_commits() {
    let db = roomy(&scratch("first_images"));
    let spec = btree::Spec { name: "one".to_string(), unique: false,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let wide = |n: i32| vec![Value::Int4(n), Value::Text(noise(if n % 500 == 3 { 30000 } else { 500 + n as usize % 700 }))];
    let mut tx = ok(db.begin());
    let mut tables = Vec::new();
    for _ in 0..4 {
        let rel = ok(tx.create_relation());
        ok(tx.catalog_put(rel, b"table"));
        let rows: Vec<(i32, Tid)> = (0..2000).map(|n| (n, ok(tx.insert(rel, &wide(n))))).collect();
        let keys: Vec<_> = rows.iter().map(|(n, tid)| (vec![Value::Int4(*n)], *tid)).collect();
        let index = ok(tx.build_index(spec.clone(), &keys));
        tables.push((rel, index, rows));
    }
    ok(tx.commit());
    let budget = Budget::new(1 << 28).shadowed();
    let mut seed = 5u64;
    let mut random = |below: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize % below
    };
    for round in 0..4u64 {
        let Some(mut first) = ok(First::new(&db, &budget, round * 1000 + 1)) else { panic!("no room"); };
        let mut reads = 0;
        loop {
            let mut reader = ok(first.reader(&db));
            let mut pieces = Vec::new();
            let mut changes = Vec::new();
            while let Some(piece) = ok(reader.read()) {
                pieces.push(piece);
                reads += 1;
                if round == 0 || reads > 120 { continue; }
                let mut tx = ok(db.begin());
                tx.statement(1, budget.limit());
                let at = random(tables.len());
                let whole = random(12);
                let Some((rel, index, rows)) = tables.get_mut(at) else { panic!("no table"); };
                if round == 3 && whole == 0 {
                    assert!(ok(tx.clear_table(*rel, &[*index])));
                    rows.clear();
                }
                for _ in 0..random(20) {
                    let n = random(5000) as i32;
                    let key = |n: i32| vec![Value::Int4(n)];
                    if rows.is_empty() || random(3) == 0 {
                        let tid = ok(tx.insert(*rel, &wide(n)));
                        assert!(ok(tx.index_edit(*index, &key(n), tid, true)));
                        rows.push((n, tid));
                        continue;
                    }
                    let (old, tid) = rows.swap_remove(random(rows.len()));
                    assert!(ok(tx.index_edit(*index, &key(old), tid, false)));
                    if random(2) == 0 { ok(tx.delete(*rel, tid)); continue; }
                    let to = ok(tx.update(*rel, tid, &wide(n)));
                    assert!(ok(tx.index_edit(*index, &key(n), to, true)));
                    rows.push((n, to));
                }
                // Undone changes are in no list and in no page.
                if random(5) == 0 {
                    let mark = tx.mark();
                    for n in 0..5 { ok(tx.insert(*rel, &wide(n))); }
                    ok(tx.rollback_to(mark));
                }
                if round == 3 && random(15) == 0 {
                    let rel = ok(tx.create_relation());
                    ok(tx.catalog_put(rel, b"table"));
                    for n in 0..10 { ok(tx.insert(rel, &wide(n))); }
                }
                changes.push(tx.take_changes());
                ok(tx.commit());
            }
            for piece in pieces { ok(first.take(ok(piece.make()))); }
            for one in changes { assert!(ok(first.follow(one))); }
            if ok(first.left(&db)) == 0 { break; }
        }
        let guard = ok(first.finish(&db));
        // This compares it with the store.
        let mut tx = ok(db.begin());
        let Some(root) = ok(tx.prepare_image(Some(&guard), &budget, round * 1000 + 2, 1)) else { panic!("no image"); };
        ok(tx.commit());
        drop(guard);
        let reader = Txn::reader(root.clone());
        for (rel, _, rows) in &tables {
            let mut ids = std::collections::BTreeSet::new();
            let mut held = ok(reader.scan(*rel));
            for (tid, _) in &held { assert!(ids.insert(format!("{:?}", ok(root.row_id(*rel, *tid)).unwrap()))); }
            held.sort_by_key(|row| row.0);
            let mut want: Vec<_> = rows.iter().map(|(n, tid)| (*tid, wide(*n))).collect();
            want.sort_by_key(|row| row.0);
            assert!(held == want);
        }
        assert!(ok(reader.catalog_scan()) == ok(ok(db.begin()).catalog_scan()));
    }
    assert!(budget.live() == 0);
    // Changes that don't fit their list are noticed.
    let Some(mut first) = ok(First::new(&db, &budget, 9999)) else { panic!("no room"); };
    let mut tx = ok(db.begin());
    tx.statement(1, 100);
    for (rel, _, _) in &tables { ok(tx.insert(*rel, &wide(3))); }
    assert!(!ok(first.follow(tx.take_changes())));
    ok(tx.abort());
}

fn begin(db: &Store) -> crate::checkpoint::Started {
    let mut s = ok(db.inner.lock());
    ok(db.inner.started(&mut s))
}

/// Recovery starts at a checkpoint only once the pages from before it are on
/// disk. One that is given up leaves everything as it was.
#[test]
fn a_checkpoint_counts_when_it_is_written() {
    let dir = scratch("written");
    let options = Options { frames: 128, segment_size: 65536, checkpoint_bytes: 0, synchronous_commit: true, packed: crate::Keep::Auto };
    let db = ok(Store::open_managed(&dir, options, || Ok(None)));
    let (rel, tid) = setup(&db);
    let redo = || ok(ok(Control::read(&dir)).ok_or(())).redo_lsn;
    let add = |n: i32| { let mut tx = ok(db.begin()); for _ in 0..50 { ok(tx.insert(rel, &row(n))); } ok(tx.commit()); };
    ok(db.checkpoint());
    let first = redo();
    add(1);
    let started = begin(&db);
    let at = started.at;
    add(2);
    assert!(redo() == first);
    assert!(ok(db.inner.write_out(started, true)));
    assert!(redo() == at && at > first);
    add(3);
    // Another one takes its place, beside an open transaction.
    let started = begin(&db);
    let mut tx = ok(db.begin());
    ok(tx.insert(rel, &row(4)));
    ok(db.checkpoint());
    ok(tx.commit());
    assert!(!ok(db.inner.write_out(started, false)));
    assert!(redo() == at);
    // The server is killed while one is being written.
    let started = begin(&db);
    add(5);
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    drop(started);
    drop(db);
    let db = ok(Store::open_managed(&dir, options, || Ok(None)));
    let tx = ok(db.begin());
    assert!(ok(tx.get(rel, tid)) == Some(row(1)) && ok(tx.scan(rel)).len() == 202);
}

/// Which pages of rows the log has whole from `from` on.
fn imaged(db: &Store, dir: &str, from: u64) -> Vec<(u32, u32)> {
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    let mut reader = ok(wal::Reader::with_segment_size(dir, from, 1 << 24));
    let mut found = Vec::new();
    while let Some((_, record)) = ok(reader.next_record()) {
        if let Kind::PageRedo { rel, page_no, payload } = record.kind {
            if payload.len() > 8000 { found.push((rel, page_no)); }
        }
    }
    found
}

/// Records of whole pages are made before a transaction's turn comes. They are
/// used if the page is still the same then, and no page is logged twice.
#[test]
fn images_made_beforehand() {
    use std::io::{Seek, Write};
    let dir = scratch("beforehand");
    let db = roomy(&dir);
    let wide = |n: i32, len: usize| vec![Value::Int4(n), Value::Text(noise(len))];
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"table"));
    // Two on each page.
    let mut rows: Vec<(Tid, Vec<Value>)> = (0..10).map(|n| (ok(tx.insert(rel, &wide(n, 3500))), wide(n, 3500))).collect();
    ok(tx.commit());
    let at = |rows: &Vec<(Tid, Vec<Value>)>, n: usize| rows.get(n).map(|r| r.0).unwrap_or_default();
    assert!((0..10).all(|n| at(&rows, n).0 == n as u32 / 2));
    let mut csn = 0;
    let mut start = || { csn += 1; definer(&db, &image(&db, csn)) };
    let put = |mut tx: Txn| {
        let from = ok(db.inner.wal.end_lsn());
        let mut writer = ok(db.begin());
        writer.take_prebuilt(&mut tx);
        ok(tx.replay(&mut writer, &mut []));
        ok(writer.commit());
        imaged(&db, &dir, from)
    };
    let same = |rows: &Vec<(Tid, Vec<Value>)>| {
        let mut rows = rows.clone();
        rows.sort_by_key(|r| r.0);
        let tx = ok(db.begin());
        assert!(ok(tx.scan(rel)) == rows);
    };
    let made = |tx: &Txn| tx.images.iter().map(|r| (r.rel, r.n)).collect::<Vec<_>>();
    ok(db.checkpoint());

    // Both rows of a page, and one of another.
    let mut tx = start();
    for n in [0, 1, 2] { rows[n].1 = wide(50 + n as i32, 3500); ok(tx.update(rel, at(&rows, n), &rows[n].1)); }
    db.warm(&mut tx);
    assert!(made(&tx) == vec![(rel, 0), (rel, 1)]);
    assert!(put(tx) == vec![(rel, 0), (rel, 1)]);
    assert!([0, 1].iter().all(|n| ok(db.inner.lock()).dirty.contains_key(&(rel, *n))));
    same(&rows);

    // They are logged already.
    let mut tx = start();
    rows[0].1 = wide(60, 3400);
    ok(tx.update(rel, at(&rows, 0), &rows[0].1));
    db.warm(&mut tx);
    assert!(made(&tx).is_empty() && put(tx).is_empty());
    same(&rows);

    // Another commit changes the page in between, and logs it whole.
    let mut tx = start();
    rows[4].1 = wide(70, 3500);
    ok(tx.update(rel, at(&rows, 4), &rows[4].1));
    db.warm(&mut tx);
    assert!(made(&tx) == vec![(rel, 2)]);
    let mut other = ok(db.begin());
    rows[5].1 = wide(71, 3500);
    ok(other.update(rel, at(&rows, 5), &rows[5].1));
    ok(other.commit());
    assert!(put(tx).is_empty());
    same(&rows);

    // The same, but a checkpoint follows, after which it is needed again.
    let mut tx = start();
    rows[6].1 = wide(80, 3500);
    ok(tx.update(rel, at(&rows, 6), &rows[6].1));
    db.warm(&mut tx);
    assert!(made(&tx) == vec![(rel, 3)]);
    let mut other = ok(db.begin());
    rows[7].1 = wide(81, 3500);
    ok(other.update(rel, at(&rows, 7), &rows[7].1));
    ok(other.commit());
    ok(db.checkpoint());
    assert!(put(tx) == vec![(rel, 3)]);
    same(&rows);

    // A row that has no room any more leaves its page.
    ok(db.checkpoint());
    let mut tx = start();
    rows[8].1 = wide(90, 7000);
    ok(tx.update(rel, at(&rows, 8), &rows[8].1));
    db.warm(&mut tx);
    assert!(made(&tx) == vec![(rel, 4)]);
    assert!(put(tx).iter().filter(|p| **p == (rel, 4)).count() == 1);
    let place = ok(ok(db.begin()).scan(rel)).into_iter().find(|r| r.1 == rows[8].1).map(|r| r.0);
    rows[8].0 = place.unwrap_or_default();
    assert!(rows[8].0.0 > 4);
    same(&rows);

    // The table gets another file. The record is of the old one.
    let mut tx = start();
    ok(tx.update(rel, at(&rows, 2), &wide(1, 3500)));
    ok(db.checkpoint());
    db.warm(&mut tx);
    assert!(made(&tx) == vec![(rel, 1)]);
    let mut other = ok(db.begin());
    ok(other.clear_stored(rel));
    let from = ok(db.inner.wal.end_lsn());
    other.take_prebuilt(&mut tx);
    assert!(tx.replay(&mut other, &mut []).is_err());
    ok(other.abort());
    assert!(!imaged(&db, &dir, from).contains(&(rel, 1)));
    drop(tx);
    same(&rows);

    // A checkpoint comes in between, and then the power fails while the page
    // is written: it is the record made beforehand that brings it back.
    let mut tx = start();
    rows[2].1 = wide(100, 3500);
    ok(tx.update(rel, at(&rows, 2), &rows[2].1));
    db.warm(&mut tx);
    ok(db.checkpoint());
    assert!(put(tx) == vec![(rel, 1)]);
    drop(db);
    let mut file = ok(fs::OpenOptions::new().write(true).open(format!("{}/base/{}", dir, rel)));
    ok(file.seek(std::io::SeekFrom::Start(8192)));
    ok(file.write_all(&[255; 4096]));
    drop(file);
    let db = roomy(&dir);
    let tx = ok(db.begin());
    rows.sort_by_key(|r| r.0);
    assert!(ok(tx.scan(rel)) == rows);
}

/// The leaves that a commit changes are in memory before its turn comes: it
/// doesn't notice that the file can't be read any more. Without that it does.
#[test]
fn leaves_loaded_beforehand() {
    use std::io::{Seek, Write};
    let spec = btree::Spec { name: "i".to_string(), unique: false,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let key = |n: i32| vec![Value::Int4(n)];
    for (case, warm) in [(0, true), (1, false)] {
        let dir = scratch(&format!("leaves{}", case));
        let options = || Options { frames: 256, segment_size: 1 << 24, checkpoint_bytes: 0, synchronous_commit: true, packed: crate::Keep::Auto };
        let db = ok(Store::open(&dir, options()));
        let mut tx = ok(db.begin());
        let rel = ok(tx.create_relation());
        ok(tx.catalog_put(rel, b"table"));
        // Ten rows have each key, so new ones come after those.
        let mut pairs = Vec::new();
        for n in 0..20_000 { pairs.push((key(n / 10), ok(tx.insert(rel, &row(n))))); }
        let index = ok(tx.build_index(spec.clone(), &pairs));
        ok(tx.catalog_put(index, b"index"));
        // Make room, as a leaf that is divided needs the next one too.
        for n in [100, 700, 1300, 1900] {
            for (key, at) in pairs.iter().skip(n * 10 + 1).take(5) { assert!(ok(tx.index_edit(index, key, *at, false))); }
        }
        ok(tx.commit());
        ok(db.checkpoint());
        drop(db);
        // Nothing of the index is in memory now.
        let db = ok(Store::open(&dir, options()));
        let mut tx = ok(db.begin());
        ok(tx.open_index(index, spec.clone()));
        let budget = Budget::new(1 << 24);
        let root = ok(tx.prepare_first_live(&budget, 1, 1));
        ok(tx.commit());
        let Some(root) = root else { panic!("no snapshot"); };
        let mut tx = definer(&db, &root);
        for n in [100, 700, 1300, 1900] {
            let at = ok(tx.insert(rel, &row(n)));
            assert!(ok(tx.membership(rel, index, &key(n), at, true)));
            let Some(old) = pairs.get(n as usize * 10 + 2000).cloned() else { continue; };
            assert!(ok(tx.membership(rel, index, &old.0, old.1, false)));
        }
        if warm { db.warm(&mut tx); }
        let name = format!("{}/base/{}", dir, index);
        let size = ok(fs::metadata(&name)).len();
        assert!(size > 40 * 8192);
        let mut file = ok(fs::OpenOptions::new().write(true).open(&name));
        ok(file.seek(std::io::SeekFrom::Start(8192)));
        ok(file.write_all(&vec![255; size as usize - 8192]));
        drop(file);
        let mut writer = ok(db.begin());
        assert!(tx.replay(&mut writer, &mut []).is_ok() == warm);
        if warm { ok(writer.commit()); } else { drop(writer); }
        drop((tx, root, db));
        let _ = fs::remove_dir_all(&dir);
    }
}

/// The new files of a table that is written anew are made before the
/// transaction's turn comes. What is in the store is the same without them,
/// and after a restart.
#[test]
fn new_files_made_beforehand() {
    let dir = scratch("new_files");
    let db = roomy(&dir);
    let spec = btree::Spec { name: "i".to_string(), unique: false,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] };
    let key = |n: i32| vec![Value::Int4(n)];
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"table"));
    let index = ok(tx.create_relation());
    ok(tx.catalog_put(index, b"index"));
    let mut pairs = Vec::new();
    for n in 0..3000 { pairs.push((key(n % 700), ok(tx.insert(rel, &row(n))))); }
    pairs.sort_by_key(|p| (if let Some(Value::Int4(n)) = p.0.first() { *n } else { 0 }, p.1));
    ok(tx.fill_index(index, spec.clone(), &pairs, || Ok(())));
    ok(tx.commit());
    // Holes, that a new file doesn't have.
    let mut tx = ok(db.begin());
    for (n, tid) in ok(tx.scan(rel)).iter().map(|r| r.0).enumerate() {
        if n % 3 != 0 { continue; }
        assert!(ok(tx.index_edit(index, &key(n as i32 % 700), tid, false)));
        ok(tx.delete(rel, tid));
    }
    ok(tx.commit());
    let mut csn = 0;
    let mut start = || {
        csn += 1;
        let mut tx = ok(db.begin());
        let Some(root) = ok(tx.prepare_image(None, &Budget::new(1 << 28), csn, 1)) else { panic!("no image"); };
        ok(tx.commit());
        let mut tx = definer(&db, &root);
        tx.statement(1, 1 << 28);
        ok(alter(&tx, rel));
        tx
    };
    let content = |db: &Store| {
        let mut tx = ok(db.begin());
        ok(tx.open_index(index, spec.clone()));
        let rows = ok(tx.scan(rel));
        let stamps: Vec<_> = rows.iter().map(|r| ok(tx.stamp(rel, r.0))).collect();
        for (key, tid) in pairs_of(&tx, index) {
            let Some((_, row)) = rows.iter().find(|r| r.0 == tid) else { panic!("no row"); };
            let Some(Value::Int4(n)) = row.first() else { panic!("no number"); };
            assert!(ok(spec.key(&[Value::Int4(*n % 700)])) == key);
        }
        assert!(pairs_of(&tx, index).len() == rows.len());
        (rows.into_iter().map(|r| r.1).collect::<Vec<_>>(), stamps)
    };
    let before = content(&db);
    assert!(before.0.len() == 2000);
    for prepared in [true, false] {
        let mut tx = start();
        ok(tx.rewrite_privately(rel, &[index], || Ok(())));
        if prepared { tx.prebuild(&db, 2); }
        assert!(tx.prebuilt.is_some() == prepared);
        let file = ok(db.inner.lock()).names.phys(db.space, rel);
        let mut writer = ok(db.begin());
        writer.take_prebuilt(&mut tx);
        ok(tx.replay(&mut writer, &mut []));
        // All that was made has been used.
        if let Some(p) = &writer.prebuilt { assert!(p.spent()); }
        ok(writer.commit());
        assert!(ok(db.inner.lock()).names.phys(db.space, rel) != file);
        // Rows, their order and their stamps are what they were.
        assert!(content(&db) == before);
    }
    // Its rows can be read before COMMIT, although nobody does.
    let mut tx = start();
    ok(tx.rewrite_privately(rel, &[index], || Ok(())));
    assert!(tx.is_late());
    assert!(ok(tx.scan(rel)).into_iter().map(|r| r.1).collect::<Vec<_>>() == before.0);
    assert!(pairs_of(&tx, index).len() == before.0.len());
    drop(tx);
    // One that doesn't fit is refused, and can be taken back.
    let mut tx = start();
    tx.statement(1, 1 << 19);
    let mark = tx.mark();
    assert!(tx.rewrite_privately(rel, &[index], || Ok(())).is_err());
    assert!(tx.crowded());
    ok(tx.rollback_to(mark));
    assert!(!tx.pending());
    assert!(ok(tx.scan(rel)).into_iter().map(|r| r.1).collect::<Vec<_>>() == before.0);
    drop(tx);
    // One that is given up leaves nothing but a number that nobody has.
    let mut tx = start();
    ok(tx.rewrite_privately(rel, &[index], || Ok(())));
    tx.prebuild(&db, 2);
    let mut writer = ok(db.begin());
    writer.take_prebuilt(&mut tx);
    ok(tx.replay(&mut writer, &mut []));
    ok(writer.abort());
    assert!(content(&db) == before);
    drop(tx);
    // A cancel comes before anything has changed.
    let mut tx = start();
    let mut left = 100;
    assert!(tx.rewrite_privately(rel, &[index], || {
        left -= 1;
        if left == 0 { Err(SqlError::new("57014", "canceled".to_string())) } else { Ok(()) }
    }).is_err());
    drop(tx);
    drop(db);
    assert!(content(&roomy(&dir)) == before);
}

/// Undoing many rows logs each page whole once after a checkpoint, and then
/// only the slots. The log alone brings the pages back.
#[test]
fn undo_logs_little() {
    let dir = scratch("undo_small");
    let db = roomy(&dir);
    let row = |n: i32| vec![Value::Int4(n), Value::Text("u".repeat(40))];
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    ok(tx.catalog_put(rel, b"table"));
    let kept: Vec<Tid> = (0..300).map(|n| ok(tx.insert(rel, &row(n)))).collect();
    ok(tx.commit());
    let mut tx = ok(db.begin());
    for n in 1000..3000 { ok(tx.insert(rel, &row(n))); }
    for tid in kept.iter().step_by(3) { ok(tx.delete(rel, *tid)); }
    for tid in kept.iter().skip(1).step_by(3) { ok(tx.update(rel, *tid, &row(7))); }
    let from = ok(db.inner.wal.end_lsn());
    ok(tx.abort());
    assert!(ok(db.inner.wal.end_lsn()) - from < 600_000);
    assert!(imaged(&db, &dir, from).is_empty());
    let same = |db: &Store| {
        let tx = ok(db.begin());
        let mut rows = ok(tx.scan(rel));
        rows.sort_by_key(|r| r.0);
        assert!(rows.len() == 300);
        assert!(rows.iter().enumerate().all(|(n, r)| kept.get(n) == Some(&r.0) && r.1 == row(n as i32)));
    };
    same(&db);

    // After a checkpoint each page is logged whole once.
    let mut tx = ok(db.begin());
    for n in 1000..2000 { ok(tx.insert(rel, &row(n))); }
    let mark = tx.mark();
    for tid in kept.iter().take(50) { ok(tx.delete(rel, *tid)); }
    let from = ok(db.inner.wal.end_lsn());
    db.inner.pool.set_redo_lsn(from);
    ok(tx.rollback_to(mark));
    assert!(imaged(&db, &dir, from) == vec![(rel, 0)]);
    ok(tx.abort());
    let mut pages = imaged(&db, &dir, from);
    let all = pages.len();
    pages.sort_unstable();
    pages.dedup();
    assert!(all == pages.len() && all > 5);
    same(&db);
    drop(db);
    same(&roomy(&dir));
}

/// Pairs with short times are taken back by an abort, and at the next start
/// after a server that ended without one. The old form goes on beside them.
#[test]
fn short_time_keys_are_undone() {
    let dir = scratch("short_times");
    let db = open(&dir);
    let moment = |n: i32| match types::parse_text(types::Type::Timestamp, &format!("20{:02}-01-01 10:{:02}", n % 90 + 10, n % 60)) {
        Ok(v) => vec![v], Err(e) => panic!("{:?}", e),
    };
    let spec = |form: u8| btree::Spec { name: "at".to_string(), unique: form & 1 != 0,
        columns: btree::Column::formed(types::Type::Timestamp, form).into_iter().collect() };
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let mut rows = Vec::new();
    for n in 0..40 { rows.push((moment(n), ok(tx.insert(rel, &row(n))))); }
    let forms = [0u8, 4, 5, 7];
    let trees: Vec<u32> = forms.iter().map(|f| {
        let mut sorted = rows.clone();
        sorted.sort_by_key(|(v, tid)| (ok(spec(*f).key(v)), *tid));
        ok(tx.build_index(spec(*f), &sorted))
    }).collect();
    ok(tx.commit());
    let check = |db: &Store| {
        let tx = ok(db.begin());
        for (form, tree) in forms.iter().zip(&trees) {
            let other = spec(form ^ 4);
            assert!(tx.open_index(*tree, other).is_err());
            ok(tx.open_index(*tree, spec(*form)));
            ok(tx.check_index(*tree));
            let mut wanted: Vec<_> = rows.iter().map(|(v, tid)| (ok(spec(*form).key(v)), *tid)).collect();
            wanted.sort();
            assert!(pairs_of(&tx, *tree) == wanted);
        }
    };
    check(&db);
    // Some new pairs, and some of the old ones away.
    let change = |db: &Store| {
        let mut tx = ok(db.begin());
        for (form, tree) in forms.iter().zip(&trees) { ok(tx.open_index(*tree, spec(*form))); }
        for n in 40..70 {
            let tid = ok(tx.insert(rel, &row(n)));
            for tree in &trees { assert!(ok(tx.index_edit(*tree, &moment(n), tid, true))); }
        }
        for (key, tid) in rows.iter().take(20) {
            for tree in &trees { assert!(ok(tx.index_edit(*tree, key, *tid, false))); }
        }
        tx
    };
    ok(change(&db).abort());
    check(&db);
    let left = change(&db);
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    drop(left);
    drop(db);
    let db = open(&dir);
    check(&db);
}
