//! Fills through a whole store: written, read, taken back, and gone with
//! their table's file.
use super::*;
use crate::relay_tests::{number, ok, spec, Case};
use crate::tests::scratch;
use columns::{Maker, Packed};
use types::Value;
use std::collections::BTreeMap;

type Rows = BTreeMap<Tid, Vec<Value>>;

/// What the fill has for the row that is number `n`.
type New<'a> = &'a dyn Fn(i32) -> Value;

/// The columns of `row` and what rows without them have.
fn before(column: usize) -> Vec<Value> { (0..column).map(|n| if n < 2 { Value::Null } else { Value::Int8(n as i64 + 3) }).collect() }

/// The parts of a fill for the rows that `tx` sees.
fn parts(tx: &Txn, rel: u32, new: New) -> Vec<Filling> {
    let Some(twigs) = ok(tx.twigs(rel)) else { panic!("no rows"); };
    let mut all = Vec::new();
    for n in 0..twigs.len() {
        let tids = ok(twigs.addresses(n));
        let mut maker = Maker::new();
        ok(twigs.batches(&[n], &[], |batch| {
            let mut row = Vec::new();
            for k in 0..batch.count() {
                let tid = ok(batch.row(k, &[], &mut row));
                assert!(tids.get(k) == Some(tid) || k >= tids.len() || batch.count() != tids.len());
                maker.value(&new(number(&row)));
            }
            Ok(true)
        }));
        let made = maker.done().and_then(|c| Packed::of(&[Arc::new(c)], &twigs.edges(n), &mut None));
        let Some(part) = made.and_then(|p| Filling::new(n, tids, p)) else { panic!("no part"); };
        all.push(part);
    }
    all
}

fn lay(tx: &mut Txn, rel: u32, columns: &[(usize, New)]) {
    let columns = columns.iter().map(|(column, new)| FilledColumn { column: *column, before: before(*column), parts: parts(tx, rel, *new) }).collect();
    assert!(ok(tx.lay_fills(rel, columns)));
}

/// The same for the rows as they should be.
fn put(rows: &mut Rows, column: usize, new: New) {
    for row in rows.values_mut() {
        let known = row.len();
        row.extend(before(column).into_iter().skip(known));
        let v = new(number(row));
        match row.get_mut(column) { Some(old) => *old = v, None => row.push(v) }
    }
}

fn start(case: &Case, root: &SnapshotGuard) -> Txn {
    ok(case.db.need(Feature::Fills));
    case.start(root)
}

fn stored(case: &Case) -> Rows { case.stored().0.into_iter().collect() }

fn laid(case: &Case) -> usize { ok(case.db.inner.lock()).fills.values().map(|k| k.files.len()).sum() }

fn files(dir: &str) -> usize { ok(fs::read_dir(format!("{}/base", dir))).count() }

fn again(case: Case, dir: &str) -> Case {
    let Case { db, rel, index, csn } = case;
    drop(db);
    Case { db: crate::relay_tests::open(dir), rel, index, csn }
}

/// A new version of a row, which may need another place.
fn change(case: &Case, tx: &mut Txn, tid: Tid, new: &[Value]) {
    assert!(ok(tx.membership(case.rel, case.index, &new[..1], tid, false)));
    ok(tx.update(case.rel, tid, new));
    assert!(ok(tx.membership(case.rel, case.index, &new[..1], tid, true)));
}

fn double(n: i32) -> Value { if n % 9 == 4 { Value::Null } else { Value::Int8(i64::from(n) * 2) } }

#[test]
fn everybody_reads_what_a_fill_has() {
    let dir = scratch("filled_read");
    let case = Case::new(&dir);
    let root = case.root();
    let mut rows = stored(&case);
    let mut tx = start(&case, &root);
    lay(&mut tx, case.rel, &[(2, &double)]);
    put(&mut rows, 2, &double);
    assert!(ok(tx.scan(case.rel)).into_iter().collect::<Rows>() == rows);
    let old = ok(Txn::reader(root.clone()).scan(case.rel)).into_iter().collect::<Rows>();
    assert!(old.values().all(|r| r.len() == 2));
    // Later statements of the same transaction change some of the rows.
    let some: Vec<Tid> = rows.keys().copied().collect();
    for tid in &some[..40] {
        let mut new = rows[tid].clone();
        new[2] = Value::Int8(-1);
        change(&case, &mut tx, *tid, &new);
    }
    let next = case.commit(&root, &mut tx);
    let now = stored(&case);
    // Those that grew may have moved.
    assert!(now.len() == rows.len() && laid(&case) == 1);
    for (tid, old) in &rows {
        if some[..40].contains(tid) {
            assert!(now.values().any(|r| number(r) == number(old) && r[2] == Value::Int8(-1)));
        } else { assert!(now.get(tid) == Some(old)); }
    }
    rows = now;
    drop((tx, next, root));
    let case = again(case, &dir);
    assert!(stored(&case) == rows && laid(&case) == 1);
    let next = case.root();
    // Rows go, others take their places, and none gets the old one's value.
    let gone: Vec<Tid> = rows.keys().copied().skip(1000).take(300).collect();
    let gone = &gone;
    let next = case.other(&next, |tx| for tid in gone { case.remove(tx, *tid, number(&rows[tid])); });
    for tid in gone { rows.remove(tid); }
    assert!(stored(&case) == rows);
    let next = case.other(&next, |tx| {
        for n in 0..500 { case.add(tx, 50_000 + n, 40); }
        for (tid, old) in rows.iter().skip(2000).take(30) {
            let mut new = old.clone();
            new[1] = Value::Text("changed".to_string());
            change(&case, tx, *tid, &new);
        }
    });
    let mut rows = stored(&case);
    assert!(rows.keys().filter(|t| gone.contains(t)).count() > 100);
    assert!(rows.values().filter(|r| number(r) >= 50_000).all(|r| r.len() == 2));
    assert!(rows.values().filter(|r| r[1] == Value::Text("changed".to_string())).count() == 30);
    // Two more at once, one of them for a column that no row has.
    let mut tx = start(&case, &next);
    let flags = |n: i32| Value::Bool(n % 3 == 0);
    let halves = |n: i32| Value::Float8(f64::from(n) / 2.0);
    lay(&mut tx, case.rel, &[(2, &halves), (4, &flags)]);
    put(&mut rows, 2, &halves);
    put(&mut rows, 4, &flags);
    let last = case.commit(&next, &mut tx);
    // The one for the same column is gone.
    assert!(stored(&case) == rows && laid(&case) == 2);
    drop((tx, last, next));
    let case = again(case, &dir);
    assert!(stored(&case) == rows);
    // The first image after a start.
    let root = case.root();
    assert!(ok(Txn::reader(root.clone()).scan(case.rel)).into_iter().collect::<Rows>() == rows);
    // One row by its address, and who wrote it.
    let mut tx = ok(case.db.begin());
    for (tid, row) in rows.iter().step_by(711) {
        assert!(ok(tx.get(case.rel, *tid)).as_ref() == Some(row) && ok(tx.stamp(case.rel, *tid)) > 3);
    }
    ok(tx.abort());
}

#[test]
fn a_fill_is_taken_back() {
    let dir = scratch("filled_undone");
    let case = Case::new(&dir);
    let root = case.root();
    let rows = stored(&case);
    let count = files(&dir);
    let mut tx = start(&case, &root);
    let mark = tx.mark();
    lay(&mut tx, case.rel, &[(2, &double)]);
    assert!(!tx.takes_fill(case.rel, &[3]));
    ok(tx.rollback_to(mark));
    assert!(ok(tx.scan(case.rel)).into_iter().collect::<Rows>() == rows && tx.takes_fill(case.rel, &[3]));
    lay(&mut tx, case.rel, &[(2, &double), (3, &double)]);
    let mut writer = ok(case.db.begin_as(tx.early_xid()));
    ok(tx.replay(&mut writer, &mut []));
    assert!(laid(&case) == 2 && files(&dir) == count + 2);
    ok(writer.abort());
    assert!(stored(&case) == rows && laid(&case) == 0 && files(&dir) == count);
    drop((writer, tx));
    // Cut off with all of it on disk, but no decision.
    let mut tx = start(&case, &root);
    lay(&mut tx, case.rel, &[(2, &double)]);
    let mut writer = ok(case.db.begin_as(tx.early_xid()));
    ok(tx.replay(&mut writer, &mut []));
    ok(case.db.checkpoint());
    drop((writer, tx, root));
    let case = again(case, &dir);
    assert!(stored(&case) == rows && laid(&case) == 0 && files(&dir) == count);
}

/// What gives a table a new file writes the values into its rows.
#[test]
fn fills_go_with_their_file() {
    for how in ["vacuum", "undone", "empty", "drop", "relay"] {
        let dir = scratch(&format!("filled_{how}"));
        let case = Case::new(&dir);
        let root = case.root();
        let mut rows = stored(&case);
        let count = files(&dir);
        let mut tx = start(&case, &root);
        lay(&mut tx, case.rel, &[(3, &double)]);
        put(&mut rows, 3, &double);
        let next = case.commit(&root, &mut tx);
        drop(tx);
        assert!(files(&dir) == count + 1);
        if how == "relay" {
            // So much changes that all rows are written.
            let mut tx = case.start(&next);
            for (tid, old) in &rows {
                if number(old) % 10 == 0 { continue; }
                let mut new = old.clone();
                new[1] = Value::Text("z".repeat(41));
                change(&case, &mut tx, *tid, &new);
            }
            let mine = crate::relay_tests::values(&case.read(&mut tx));
            tx.prebuild(&case.db, 2);
            let last = case.commit(&next, &mut tx);
            assert!(crate::relay_tests::values(&case.stored()) == mine && laid(&case) == 0 && files(&dir) == count);
            drop((tx, last, next, root));
            let case = again(case, &dir);
            assert!(crate::relay_tests::values(&case.stored()) == mine && files(&dir) == count);
            continue;
        }
        drop((next, root));
        let mut tx = ok(case.db.begin());
        ok(tx.open_index(case.index, spec()));
        match how {
            "empty" => ok(tx.clear_stored(case.rel)),
            "drop" => ok(tx.drop_relation(case.rel)),
            _ => ok(tx.rewrite_relation(case.rel, &[(case.index, spec())], || Ok(()))),
        }
        if how == "undone" {
            ok(tx.abort());
            drop(tx);
            assert!(stored(&case) == rows && laid(&case) == 1 && files(&dir) == count + 1);
            let case = again(case, &dir);
            assert!(stored(&case) == rows && laid(&case) == 1);
            continue;
        }
        ok(tx.commit());
        drop(tx);
        assert!(laid(&case) == 0);
        if how == "drop" { assert!(files(&dir) == count - 1); continue; }
        assert!(files(&dir) == count);
        if how == "empty" { assert!(ok(ok(case.db.begin()).scan(case.rel)).is_empty()); continue; }
        let now = stored(&case);
        assert!(now.values().eq(rows.values()));
        let case = again(case, &dir);
        assert!(stored(&case) == now);
    }
}

#[test]
fn a_copied_database_has_its_own_fills() {
    let dir = scratch("filled_copy");
    let case = Case::new(&dir);
    let root = case.root();
    let mut rows = stored(&case);
    let mut tx = start(&case, &root);
    lay(&mut tx, case.rel, &[(2, &double)]);
    put(&mut rows, 2, &double);
    let next = case.commit(&root, &mut tx);
    drop(tx);
    let last = case.other(&next, |tx| { case.add(tx, 77_777, 3); });
    let rows = stored(&case);
    let copied = |case: &Case| {
        let mut tx = ok(case.db.in_space(20000).begin());
        let found = ok(tx.scan(case.rel)).into_iter().collect::<Rows>();
        ok(tx.abort());
        found
    };
    let mut tx = ok(case.db.in_space(20000).begin());
    ok(tx.copy_space(DEFAULT_SPACE, 20000));
    ok(tx.commit());
    drop(tx);
    assert!(copied(&case) == rows && laid(&case) == 2);
    // The first one's file goes with its table, and the copy stays.
    let mut tx = ok(case.db.begin());
    ok(tx.drop_relation(case.rel));
    ok(tx.commit());
    drop((tx, last, next, root));
    assert!(copied(&case) == rows && laid(&case) == 1);
    let case = again(case, &dir);
    assert!(copied(&case) == rows);
}

#[test]
fn no_more_than_eight() {
    let dir = scratch("filled_most");
    let case = Case::new(&dir);
    let mut root = case.root();
    let mut rows = stored(&case);
    let count = files(&dir);
    let wide: Vec<usize> = (2..3 + MOST_FILLS).collect();
    for n in 0..MOST_FILLS {
        let mut tx = start(&case, &root);
        assert!(tx.takes_fill(case.rel, &wide[..MOST_FILLS]) && !tx.takes_fill(case.rel, &wide));
        let new = |k: i32| Value::Int4(k + n as i32);
        lay(&mut tx, case.rel, &[(2 + n, &new)]);
        put(&mut rows, 2 + n, &new);
        let next = case.commit(&root, &mut tx);
        drop(tx);
        root = next;
    }
    let (last, more) = (1 + MOST_FILLS, 2 + MOST_FILLS);
    let mut tx = start(&case, &root);
    assert!(!tx.takes_fill(case.rel, &[more]) && !tx.takes_fill(case.rel, &[3, more]) && tx.takes_fill(case.rel, &[last, 3]));
    let new = parts(&tx, case.rel, &double);
    assert!(!ok(tx.lay_fills(case.rel, vec![FilledColumn { column: more, before: before(more), parts: new }])) && !tx.pending());
    // Another one for a column takes the place of the old one, which is back if it is undone.
    lay(&mut tx, case.rel, &[(3, &double)]);
    let mut writer = ok(case.db.begin_as(tx.early_xid()));
    ok(tx.replay(&mut writer, &mut []));
    ok(writer.abort());
    drop((writer, tx));
    assert!(stored(&case) == rows && laid(&case) == MOST_FILLS && files(&dir) == count + MOST_FILLS);
    for column in [3, last] {
        let mut tx = start(&case, &root);
        lay(&mut tx, case.rel, &[(column, &double)]);
        put(&mut rows, column, &double);
        let next = case.commit(&root, &mut tx);
        assert!(ok(Txn::reader(next.clone()).scan(case.rel)).into_iter().collect::<Rows>() == rows);
        drop(tx);
        root = next;
    }
    assert!(stored(&case) == rows && laid(&case) == MOST_FILLS && files(&dir) == count + MOST_FILLS);
    drop(root);
    let case = again(case, &dir);
    assert!(stored(&case) == rows && files(&dir) == count + MOST_FILLS);
    let root = case.root();
    assert!(!start(&case, &root).takes_fill(case.rel, &[more]) && start(&case, &root).takes_fill(case.rel, &[3]));
}

/// Rows that go in as one block after a fill are nobody's rows of before it.
#[test]
fn a_block_of_new_rows_comes_after_a_fill() {
    for (ready, others) in [(true, false), (false, false), (true, true), (false, true)] {
        let dir = scratch(&format!("filled_bulk_{ready}_{others}"));
        let case = Case::new(&dir);
        let root = case.root();
        let mut rows = stored(&case);
        let mut tx = start(&case, &root);
        lay(&mut tx, case.rel, &[(3, &double)]);
        put(&mut rows, 3, &double);
        let next = case.commit(&root, &mut tx);
        drop(tx);
        // Some of them have the column, some are too short for it.
        let new: Vec<Vec<Value>> = (0..4000).map(|n| {
            let mut r = crate::relay_tests::row(20_000 + n, (n % 90) as usize);
            r.truncate(2);
            if n % 2 == 0 { r.extend([Value::Int8(5), Value::Int8(6)]); }
            r
        }).collect();
        let mut tx = case.start(&next);
        let plain = vec![crate::PlainIndex { index: case.index, columns: vec![0], spec: spec(), clash: (true, false) }];
        let Some(press) = ok(tx.press(case.rel, plain)) else { panic!("no private set"); };
        let all: Vec<crate::NewRow> = new.iter().map(|r| (r.as_slice(), None)).collect();
        let Some(bulk) = ok(press.bulk(&all, 2)) else { panic!("a key is taken"); };
        assert!(ok(tx.insert_bulk(bulk)));
        let last = if others {
            // Somebody else commits rows there first.
            let theirs = case.other(&next, |tx| { case.add(tx, 90_000, 30); });
            if ready { tx.prebuild(&case.db, 2); assert!(tx.meet(Some(&theirs))); }
            case.commit(&theirs, &mut tx)
        } else {
            if ready { tx.prebuild(&case.db, 2); }
            case.commit(&next, &mut tx)
        };
        drop(tx);
        let now = stored(&case);
        assert!(laid(&case) == 1 && now.len() == rows.len() + 4000 + usize::from(others));
        assert!(rows.iter().all(|(tid, row)| now.get(tid) == Some(row)));
        let mut found: Vec<&Vec<Value>> = now.values().filter(|r| (20_000..24_000).contains(&number(r))).collect();
        found.sort_by_key(|r| number(r));
        assert!(found.len() == new.len() && found.iter().zip(&new).all(|(a, b)| *a == b));
        drop((last, next, root));
        assert!(stored(&again(case, &dir)) == now);
    }
}
