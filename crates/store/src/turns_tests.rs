//! Rows that get other keys as one edit, against the same rows one by one.
use super::*;
use crate::bulk::PlainIndex;
use crate::relay_tests::{number, ok, open, row, spec, values, Case, Content};
use crate::renewals::Packed;
use crate::tests::scratch;
use crate::turns::Turning;
use std::collections::BTreeSet;
use types::Value;

const ROWS: i32 = 10_000;

fn turning(case: &Case, unique: bool) -> Vec<Turning> {
    vec![Turning { index: PlainIndex { index: case.index, columns: vec![0], spec: spec(), clash: (unique, false) }, missing: vec![Value::Null] }]
}

fn pack(turns: &[Turning], packed: &mut Packed, tid: Tid, old: i32, new: i32, pad: usize) {
    let new = row(new, pad);
    ok(packed.push(tid, &new));
    packed.turn(turns, tid, &[(0, Value::Int4(old))], &new);
}

/// Rows whose numbers `to` changes get this one and so much text.
fn turn(case: &Case, tx: &mut Txn, before: &Content, to: impl Fn(i32) -> Option<i32>, pad: usize, together: bool) {
    let turns = turning(case, false);
    let mut packed = vec![Packed::default(), Packed::default()];
    let mut own = 0usize;
    for (tid, old) in &before.0 {
        let old = number(old);
        let Some(new) = to(old) else { continue; };
        own += 1;
        if !together { case.set(tx, *tid, old, new, pad); continue; }
        // Two threads, the later rows first.
        if let Some(p) = packed.get_mut(usize::from(tid.0 < 20)) { pack(&turns, p, *tid, old, new, pad); }
    }
    if !together { return; }
    assert!(tx.takes_renewal(case.rel));
    let Some(new) = ok(tx.renewal(case.rel, (packed, &BTreeSet::new(), Packed::default()), vec![(case.index, vec![0])], &turns, 2)) else { panic!("odd"); };
    assert!(ok(tx.put_renewal(case.rel, new)).0 == own);
}

/// All rows get a new file with the index, some only one for the index, and
/// few go into the files that are there. Some keep their keys.
#[test]
fn many_keys_change_as_each_would() {
    let shares: [(&str, fn(i32) -> Option<i32>); 5] = [
        ("all", |n| if n % 100 < 90 { Some(9_999 - n) } else { None }), ("part", |n| if n % 9 == 3 { Some(n + 1) } else { None }),
        ("most", |n| if n % 9 == 3 { Some(if n % 180 == 3 { n } else { -n }) } else { None }),
        ("some", |n| if n % 40 == 3 { Some(n * 7 % 5000) } else { None }), ("few", |n| if n % 1000 == 7 { Some(n + 3) } else { None })];
    for (name, to) in shares {
        for pad in [40usize, 4, 400] {
            let mut results = Vec::new();
            for together in [true, false] {
                let dir = scratch(&format!("turned_{name}_{pad}_{together}"));
                let case = Case::sized(&dir, ROWS);
                let root = case.root();
                let before = case.stored();
                let mut tx = case.start(&root);
                turn(&case, &mut tx, &before, to, pad, together);
                let mine = case.read(&mut tx);
                // Others leave these alone and commit first.
                let Some(other) = before.0.iter().find(|r| to(number(&r.1)).is_none()) else { panic!("no row"); };
                let theirs = case.other(&root, |tx| { case.set(tx, other.0, number(&other.1), 80_000, 900); case.add(tx, 80_001, 40); });
                tx.prebuild(&case.db, 2);
                assert!(tx.prebuilt.as_ref().map_or(true, |p| p.files.spent()) == (matches!(name, "some" | "few") || !together && name != "all"));
                assert!(tx.meet(Some(&theirs)));
                let last = case.commit(&theirs, &mut tx);
                let now = case.stored();
                assert!(now.0.len() == before.0.len() + 1);
                drop((last, theirs, tx, root));
                let Case { db, rel, index, csn } = case;
                drop(db);
                let case = Case { db: open(&dir), rel, index, csn };
                assert!(case.stored() == now);
                results.push((values(&mine), values(&now)));
            }
            assert!(results.first() == results.last());
        }
    }
}

/// Changes of the same rows before and after, and a savepoint around them.
#[test]
fn many_keys_are_taken_back() {
    let dir = scratch("turned_undone");
    let case = Case::sized(&dir, ROWS);
    let root = case.root();
    let before = case.stored();
    let mut tx = case.start(&root);
    turn(&case, &mut tx, &before, |n| if n < 3000 { Some(n + 20_000) } else { None }, 60, true);
    let half = case.read(&mut tx);
    let mark = tx.mark();
    turn(&case, &mut tx, &half, |n| Some(n - 5), 70, true);
    assert!(case.read(&mut tx) != half);
    ok(tx.rollback_to(mark));
    assert!(case.read(&mut tx) == half);
    turn(&case, &mut tx, &half, |n| if n % 2 == 0 { Some(n + 1) } else { None }, 44, true);
    let all = case.read(&mut tx);
    let next = case.commit(&root, &mut tx);
    assert!(values(&case.stored()) == values(&all));
    drop(tx);
    // Rows to leave out, and one instead of them.
    let mut tx = case.start(&next);
    let before = case.stored();
    let turns = turning(&case, false);
    let (mut packed, mut instead) = (Packed::default(), Packed::default());
    for (tid, old) in &before.0 { pack(&turns, &mut packed, *tid, number(old), number(old) + 7, 9); }
    let except: BTreeSet<Tid> = before.0.iter().filter(|r| number(&r.1) >= 5000).map(|r| r.0).collect();
    let Some(first) = before.0.iter().find(|r| except.contains(&r.0)) else { panic!("no row"); };
    pack(&turns, &mut instead, first.0, number(&first.1), -77, 11);
    let Some(new) = ok(tx.renewal(case.rel, (vec![packed], &except, instead), vec![(case.index, vec![0])], &turns, 2)) else { panic!("odd"); };
    let count = before.0.len() - except.len() + 1;
    assert!(ok(tx.put_renewal(case.rel, new)) == (count, count));
    let now = case.read(&mut tx);
    assert!(now.0.iter().filter(|r| r.1 == row(-77, 11)).count() == 1);
    case.commit(&next, &mut tx);
    assert!(values(&case.stored()) == values(&now));
}

#[test]
fn a_key_that_somebody_has_does_not_fit() {
    let dir = scratch("turned_unique");
    let case = Case::sized(&dir, ROWS);
    let root = case.root();
    let before = case.stored();
    let tx = case.start(&root);
    let turns = turning(&case, true);
    // Whether it fits in the order of the addresses, and in any.
    let cases: [(fn(i32) -> i32, bool, bool); 6] = [(|n| n + 1, false, false), (|n| n - 1, true, false), (|n| n + ROWS, true, true),
        (|n| n, true, true), (|n| -(n / 2) - 1, false, false), (|n| 9_999 - n, false, false)];
    for (to, ordered, any) in cases {
        let mut packed = Packed::default();
        for (tid, old) in &before.0 {
            let old = number(old);
            // An old value of another kind, so that the same key counts as new.
            let new = row(to(old), 40);
            ok(packed.push(*tid, &new));
            packed.turn(&turns, *tid, &[(0, Value::Null)], &new);
        }
        let Some(new) = ok(tx.renewal(case.rel, (vec![packed], &BTreeSet::new(), Packed::default()), vec![(case.index, vec![0])], &turns, 2)) else { panic!("odd"); };
        assert!(ok(tx.renewal_fits(&new, true)) == ordered);
        assert!(ok(tx.renewal_fits(&new, false)) == any);
        assert!(new.given_up().len() == 1);
    }
}

/// Undo puts back rows and entries, whether a file for the index was ready or not.
#[test]
fn an_install_that_ends_halfway_is_undone() {
    let shares: [(&str, fn(i32) -> Option<i32>); 3] = [("some", |n| if n % 40 == 3 { Some(-n) } else { None }), ("part", |n| if n % 9 == 3 { Some(n + 1) } else { None }),
        ("all", |n| Some(9_999 - n))];
    for (name, to) in shares {
        for (pad, ready) in [(44usize, false), (44, true), (400, false), (400, true)] {
            for crash in [false, true] {
                let dir = scratch(&format!("turned_half_{name}_{pad}_{ready}_{crash}"));
                let case = Case::sized(&dir, ROWS);
                let root = case.root();
                let before = case.stored();
                let mut tx = case.start(&root);
                turn(&case, &mut tx, &before, to, pad, true);
                if ready { tx.prebuild(&case.db, 2); assert!(tx.meet(Some(&root))); }
                let mut writer = ok(case.db.begin_as(tx.early_xid()));
                if ready { writer.take_prebuilt(&mut tx); }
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
                let case = Case { db: open(&dir), rel, index, csn };
                assert!(case.stored() == before);
            }
        }
    }
}
