//! Many rows that go as one edit, against the same rows one by one.
use super::*;
use crate::relay_tests::{number, ok, row, values, Case, Content};
use crate::tests::scratch;
use types::Value;

fn erase(case: &Case, tx: &mut Txn, before: &Content, of: impl Fn(i32) -> bool, together: bool) {
    let rows: Vec<_> = before.0.iter().filter(|r| of(number(&r.1))).collect();
    if !together { for (tid, old) in rows { case.remove(tx, *tid, number(old)); } return; }
    let tids: Vec<Tid> = rows.iter().map(|r| r.0).collect();
    let count = tids.len();
    assert!(tx.takes_erasure(case.rel));
    let gone = ok(tx.erasure(case.rel, tids, vec![(case.index, vec![(0, Value::Null)])], 2));
    assert!(ok(tx.erase_rows(gone)) == count);
}

#[test]
fn many_rows_go_as_each_would() {
    let shares: [(&str, fn(i32) -> bool); 5] = [("most", |n| n % 100 < 90), ("some", |n| n % 40 == 3), ("range", |n| (1000..1400).contains(&n)),
        ("few", |n| n % 1000 == 3), ("all", |n| n % 100 != 95 && n != 7)];
    for (name, of) in shares {
        for ready in [true, false] {
            let mut results = Vec::new();
            for together in [true, false] {
                let dir = scratch(&format!("erased_{name}_{ready}_{together}"));
                let case = Case::new(&dir);
                let root = case.root();
                let before = case.stored();
                let mut tx = case.start(&root);
                // Some go before, one by one.
                erase(&case, &mut tx, &before, |n| of(n) && n < 1050, false);
                erase(&case, &mut tx, &before, |n| of(n) && n >= 1050, together);
                let left = before.0.iter().filter(|r| !of(number(&r.1))).count();
                assert!(case.read(&mut tx).0.len() == left);
                // Its own changes on top of that, among them a key that went.
                let Some(own) = before.0.iter().find(|r| !of(number(&r.1)) && number(&r.1) % 100 != 95) else { panic!("no row"); };
                case.set(&mut tx, own.0, number(&own.1), 70_001, 30);
                case.add(&mut tx, 1203, 30);
                assert!(!tx.takes_erasure(case.rel));
                let mine = case.read(&mut tx);
                assert!(mine.0.len() == left + 1 && mine.1.len() == left + 1);
                // Others leave these alone and commit first.
                let Some(other) = before.0.iter().find(|r| number(&r.1) % 100 == 95 && !of(number(&r.1))) else { panic!("no row"); };
                let theirs = case.other(&root, |tx| { case.set(tx, other.0, number(&other.1), 80_000, 900); case.add(tx, 80_001, 40); });
                if ready { tx.prebuild(&case.db, 2); assert!(tx.meet(Some(&theirs))); }
                let last = case.commit(&theirs, &mut tx);
                let now = case.stored();
                assert!(now.0.len() == left + 2);
                drop((last, theirs, tx, root));
                let Case { db, rel, index, csn } = case;
                drop(db);
                let case = Case { db: crate::relay_tests::open(&dir), rel, index, csn };
                assert!(case.stored() == now);
                results.push(values(&now));
            }
            assert!(results.first() == results.last());
        }
    }
}

#[test]
fn rows_that_went_come_back() {
    let dir = scratch("erased_undone");
    let case = Case::new(&dir);
    let root = case.root();
    let before = case.stored();
    let mut tx = case.start(&root);
    erase(&case, &mut tx, &before, |n| n < 3000, true);
    // It takes few bytes, but isn't late: a reader of the index alone wouldn't
    // know that it has lost entries.
    assert!(!tx.is_late());
    let half = case.read(&mut tx);
    assert!(half.0.len() == 3000 && half.1.len() == 3000);
    let mark = tx.mark();
    erase(&case, &mut tx, &half, |n| n % 2 == 0, true);
    assert!(case.read(&mut tx).0.len() == 1500);
    ok(tx.rollback_to(mark));
    assert!(case.read(&mut tx) == half);
    let next = case.commit(&root, &mut tx);
    assert!(values(&case.stored()) == values(&half));
    drop(tx);
    let mut tx = case.start(&next);
    let before = case.stored();
    let mark = tx.mark();
    erase(&case, &mut tx, &before, |_| true, true);
    assert!(case.read(&mut tx) == (Vec::new(), Vec::new()));
    ok(tx.rollback_to(mark));
    assert!(case.read(&mut tx) == before);
}

#[test]
fn a_row_that_went_before_is_an_error() {
    let dir = scratch("erased_missing");
    let case = Case::new(&dir);
    let root = case.root();
    let before = case.stored();
    let mut tx = case.start(&root);
    erase(&case, &mut tx, &before, |n| n == 500, false);
    let tids: Vec<Tid> = before.0.iter().map(|r| r.0).collect();
    let gone = ok(tx.erasure(case.rel, tids, vec![(case.index, vec![(0, Value::Null)])], 0));
    assert!(tx.erase_rows(gone).is_err());
}

#[test]
fn an_install_that_ends_halfway_leaves_all_rows() {
    let shares: [(&str, fn(i32) -> bool); 3] = [("some", |n| n % 20 == 3), ("half", |n| n % 2 == 0), ("all", |_| true)];
    for (name, of) in shares {
        for ready in [false, true] {
            for crash in [false, true] {
                let dir = scratch(&format!("erased_half_{name}_{ready}_{crash}"));
                let case = Case::new(&dir);
                let root = case.root();
                let before = case.stored();
                let mut tx = case.start(&root);
                erase(&case, &mut tx, &before, of, true);
                if ready { tx.prebuild(&case.db, 1); }
                let mut writer = ok(case.db.begin_as(tx.early_xid()));
                writer.take_prebuilt(&mut tx);
                ok(tx.replay(&mut writer, &mut []));
                if !crash {
                    ok(writer.abort());
                    assert!(case.stored() == before);
                }
                // The log is on disk, and has no word of a commit.
                ok(case.db.checkpoint());
                drop((writer, tx, root));
                let Case { db, rel, index, csn } = case;
                drop(db);
                let case = Case { db: crate::relay_tests::open(&dir), rel, index, csn };
                assert!(case.stored() == before);
            }
        }
    }
}

#[test]
fn it_is_spelled_out_for_a_prepared_transaction() {
    let dir = scratch("erased_singly");
    let case = Case::new(&dir);
    let root = case.root();
    let before = case.stored();
    let tx = case.start(&root);
    let tids: Vec<Tid> = before.0.iter().filter(|r| number(&r.1) % 3 == 0).map(|r| r.0).collect();
    let gone = ok(tx.erasure(case.rel, tids.clone(), vec![(case.index, vec![(0, Value::Null)])], 2));
    let mut expected = Vec::new();
    for (tid, old) in before.0.iter().filter(|r| number(&r.1) % 3 == 0) { expected.push((*tid, number(old))); }
    let mut found = Vec::new();
    for change in ok(gone.singly()) {
        match change {
            crate::private::Change::Pair(rel, index, tid, key, false) if rel == case.rel && index == case.index => found.push((tid, number(&key))),
            crate::private::Change::Row(rel, tid, false, None) => assert!(rel == case.rel && found.last().map(|f| f.0) == Some(tid)),
            _ => panic!("another change"),
        }
    }
    assert!(found == expected && found.len() == tids.len());
}
