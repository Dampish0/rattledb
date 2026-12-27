//! New versions of many rows as one edit, against the same rows one by one.
use super::*;
use crate::relay_tests::{number, ok, row, values, Case, Content};
use crate::renewals::Packed;
use crate::tests::scratch;
use std::collections::BTreeSet;
use types::Value;

/// Rows with these numbers get this much text.
fn renew(case: &Case, tx: &mut Txn, before: &Content, of: impl Fn(i32) -> bool, pad: usize, together: bool) {
    let mut packed = vec![Packed::default(), Packed::default()];
    for (tid, old) in before.0.iter().filter(|r| of(number(&r.1))) {
        let new = row(number(old), pad);
        if together {
            // Two threads, the later rows first.
            let part = usize::from(tid.0 < 20);
            if let Some(p) = packed.get_mut(part) { ok(p.push(*tid, &new)); }
        } else { assert!(ok(tx.rewrite(case.rel, *tid, &new, vec![(case.index, vec![Value::Int4(number(old))])])) == *tid); }
    }
    if !together { return; }
    let count = packed.iter().map(|p| p.count()).sum::<usize>();
    assert!(tx.takes_renewal(case.rel));
    assert!(ok(tx.renew_rows(case.rel, packed, &BTreeSet::new(), Packed::default(), vec![(case.index, vec![0])])) == count);
}

#[test]
fn many_rows_change_as_each_would() {
    let shares: [(&str, fn(i32) -> bool); 4] = [("all", |n| n % 100 < 90), ("some", |n| n % 40 == 3), ("range", |n| (1000..1400).contains(&n)), ("few", |n| n % 1000 == 7)];
    for (name, of) in shares {
        for pad in [40usize, 4, 400] {
            let mut results = Vec::new();
            for together in [true, false] {
                let dir = scratch(&format!("renewed_{name}_{pad}_{together}"));
                let case = Case::new(&dir);
                let root = case.root();
                let before = case.stored();
                let mut tx = case.start(&root);
                renew(&case, &mut tx, &before, of, pad, together);
                // Its own changes on top of them.
                let own: Vec<Tid> = before.0.iter().filter(|r| of(number(&r.1))).map(|r| r.0).take(2).collect();
                let [first, second] = own.as_slice() else { panic!("no rows"); };
                let at = |tid: &Tid| before.0.iter().find(|r| r.0 == *tid).map_or(0, |r| number(&r.1));
                case.set(&mut tx, *first, at(first), 70_001, 30);
                case.remove(&mut tx, *second, at(second));
                case.add(&mut tx, 70_002, 30);
                assert!(!tx.takes_renewal(case.rel));
                let mine = case.read(&mut tx);
                assert!(mine.0.len() == before.0.len());
                // Others leave these alone and commit first.
                let Some(other) = before.0.iter().find(|r| number(&r.1) % 100 == 95 && !of(number(&r.1))) else { panic!("no row"); };
                let theirs = case.other(&root, |tx| { case.set(tx, other.0, number(&other.1), 80_000, 900); case.add(tx, 80_001, 40); });
                tx.prebuild(&case.db, 2);
                assert!(tx.meet(Some(&theirs)));
                let last = case.commit(&theirs, &mut tx);
                let now = case.stored();
                assert!(now.0.len() == before.0.len() + 1);
                assert!(now.0.iter().filter(|r| r.1 == row(number(&r.1), pad)).count() + 1 >= before.0.iter().filter(|r| of(number(&r.1))).count() - 1);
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
fn many_rows_are_taken_back() {
    let dir = scratch("renewed_undone");
    let case = Case::new(&dir);
    let root = case.root();
    let before = case.stored();
    let mut tx = case.start(&root);
    renew(&case, &mut tx, &before, |n| n < 3000, 60, true);
    let half = case.read(&mut tx);
    let mark = tx.mark();
    renew(&case, &mut tx, &before, |n| n % 2 == 0, 70, true);
    ok(tx.rollback_to(mark));
    assert!(case.read(&mut tx) == half);
    let next = case.commit(&root, &mut tx);
    assert!(values(&case.stored()) == values(&half));
    drop(tx);
    let mut tx = case.start(&next);
    let before = case.stored();
    let mark = tx.mark();
    renew(&case, &mut tx, &before, |_| true, 5, true);
    ok(tx.rollback_to(mark));
    assert!(case.read(&mut tx) == before);
    // Rows to leave out, and one instead of them.
    let mut packed = Packed::default();
    for (tid, old) in &before.0 { ok(packed.push(*tid, &row(number(old), 9))); }
    let except: BTreeSet<Tid> = before.0.iter().filter(|r| number(&r.1) >= 100).map(|r| r.0).collect();
    let Some((tid, old)) = before.0.iter().find(|r| number(&r.1) == 200) else { panic!("no row"); };
    let mut instead = Packed::default();
    ok(instead.push(*tid, &row(number(old), 11)));
    assert!(ok(tx.renew_rows(case.rel, vec![packed], &except, instead, vec![(case.index, vec![0])])) == 101);
    let now = case.read(&mut tx);
    assert!(now.0.iter().filter(|r| r.1 == row(number(&r.1), 9)).count() == 100);
    assert!(now.0.iter().filter(|r| r.1 == row(number(&r.1), 11)).count() == 1);
}

#[test]
fn a_row_that_is_not_there_is_an_error() {
    let dir = scratch("renewed_missing");
    let case = Case::new(&dir);
    let root = case.root();
    let before = case.stored();
    let gone = match before.0.get(500) { Some(r) => r.clone(), None => panic!("no row") };
    let root = case.other(&root, |tx| case.remove(tx, gone.0, number(&gone.1)));
    let mut tx = case.start(&root);
    let mut packed = Packed::default();
    for (tid, old) in &before.0 { ok(packed.push(*tid, old)); }
    assert!(tx.renew_rows(case.rel, vec![packed], &BTreeSet::new(), Packed::default(), Vec::new()).is_err());
}

/// Undo puts one row back after the other. Each has to find room, whichever
/// rows of its page got longer and whichever had to leave it.
#[test]
fn an_install_that_ends_halfway_is_undone() {
    let shares: [(&str, fn(i32) -> bool); 3] = [("some", |n| n % 20 == 3), ("half", |n| n % 2 == 0), ("all", |_| true)];
    for (name, of) in shares {
        for pad in [44usize, 60, 400, 4] {
            for crash in [false, true] {
                let dir = scratch(&format!("renewed_half_{name}_{pad}_{crash}"));
                let case = Case::new(&dir);
                let root = case.root();
                let before = case.stored();
                let mut tx = case.start(&root);
                renew(&case, &mut tx, &before, of, pad, true);
                let mut writer = ok(case.db.begin_as(tx.early_xid()));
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
