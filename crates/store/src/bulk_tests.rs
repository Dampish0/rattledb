//! Many new rows as one edit, against the same rows one by one.
use super::*;
use crate::private::Change;
use crate::relay_tests::{number, ok, row, spec, values, Case, Content};
use crate::tests::scratch;
use crate::{NewRow, PlainIndex};
use types::Value;

/// New rows in no order of their keys, of which some share a page and some don't.
fn new(from: i32, count: i32) -> Vec<Vec<Value>> { (0..count).map(|i| row(from + i * 7919 % count, (i % 90) as usize)).collect() }

fn plain(case: &Case, clash: bool) -> Vec<PlainIndex> {
    vec![PlainIndex { index: case.index, columns: vec![0], spec: spec(), clash: (clash, false) }]
}

fn put(case: &Case, tx: &mut Txn, rows: &[Vec<Value>], clash: bool) -> bool {
    let all: Vec<NewRow> = rows.iter().map(|r| (r.as_slice(), None)).collect();
    let Some(press) = ok(tx.press(case.rel, plain(case, clash))) else { panic!("no private set"); };
    match ok(press.bulk(&all, 2)) { Some(bulk) => ok(tx.insert_bulk(bulk)), None => false }
}

fn reopened(dir: &str, case: Case) -> Case {
    let Case { db, rel, index, csn } = case;
    drop(db);
    Case { db: crate::relay_tests::open(dir), rel, index, csn }
}

fn sorted(content: &Content, more: &[Vec<Value>]) -> Vec<Vec<Value>> {
    let mut all = values(content);
    all.extend(more.iter().cloned());
    all.sort_by_key(|r| (number(r), format!("{r:?}")));
    all
}

#[test]
fn many_rows_go_in_as_each_would() {
    for count in [40, 1500, 9000] {
        for ready in [true, false] {
            let mut results = Vec::new();
            for together in [true, false] {
                let dir = scratch(&format!("bulk_{count}_{ready}_{together}"));
                let case = Case::new(&dir);
                let root = case.root();
                let mut tx = case.start(&root);
                case.add(&mut tx, 60_000, 30);
                // As a statement writes them that has more and more at once.
                for rows in [new(10_000, count), new(20_000, count * 2), new(50_000, 7)] {
                    if together { assert!(put(&case, &mut tx, &rows, true)); continue; }
                    for r in &rows {
                        let tid = ok(tx.insert(case.rel, r));
                        assert!(ok(tx.membership(case.rel, case.index, &r[..1], tid, true)));
                    }
                }
                // Its own changes of old rows and of the new ones.
                let mine = case.read(&mut tx);
                assert!(mine.0.len() as i32 == 6000 + 1 + count * 3 + 7 && mine.1.len() == mine.0.len());
                let at = |n: i32| mine.0.iter().find(|r| number(&r.1) == n).map(|r| r.0);
                let (Some(old), Some(young), Some(gone)) = (at(17), at(20_003), at(10_004)) else { panic!("a row is missing"); };
                case.set(&mut tx, old, 17, 71_000, 900);
                case.set(&mut tx, young, 20_003, 71_001, 900);
                case.remove(&mut tx, gone, 10_004);
                // Others commit rows into the same table first.
                let theirs = case.other(&root, |tx| { for n in 0..200 { case.add(tx, 80_000 + n, 700); } });
                if ready { tx.prebuild(&case.db, 2); assert!(tx.meet(Some(&theirs))); }
                let last = case.commit(&theirs, &mut tx);
                let now = case.stored();
                drop((last, theirs, tx, root));
                assert!(reopened(&dir, case).stored() == now);
                results.push(values(&now));
            }
            assert!(results.first() == results.last());
        }
    }
}

#[test]
fn a_savepoint_gives_them_up() {
    let dir = scratch("bulk_undone");
    let case = Case::new(&dir);
    let root = case.root();
    let mut tx = case.start(&root);
    let first = new(10_000, 3000);
    assert!(put(&case, &mut tx, &first, true));
    let half = case.read(&mut tx);
    let mark = tx.mark();
    assert!(put(&case, &mut tx, &new(20_000, 3000), true));
    assert!(case.read(&mut tx).0.len() == 12_000);
    ok(tx.rollback_to(mark));
    assert!(case.read(&mut tx) == half);
    // The keys are free again.
    let third = new(20_000, 50);
    assert!(put(&case, &mut tx, &third, true));
    let before = case.stored();
    tx.prebuild(&case.db, 2);
    case.commit(&root, &mut tx);
    assert!(values(&case.stored()) == sorted(&before, &[first, third].concat()));
}

/// `edit_count` is kept, so that asking for it takes no longer for a large set.
#[test]
fn the_number_of_edits_is_kept() {
    let dir = scratch("bulk_counted");
    let case = Case::new(&dir);
    let root = case.root();
    let mut tx = case.start(&root);
    let right = |tx: &Txn, least: usize| {
        let sum: usize = tx.private.edits.iter().map(|(_, e)| e.count()).sum();
        assert!(tx.edit_count() == sum && sum >= least);
        sum
    };
    assert!(right(&tx, 0) == 0);
    case.add(&mut tx, 60_000, 30);
    assert!(put(&case, &mut tx, &new(10_000, 3000), true));
    let half = right(&tx, 6000);
    let mark = tx.mark();
    assert!(put(&case, &mut tx, &new(20_000, 2000), true));
    for n in 0..40 { case.add(&mut tx, 70_000 + n, 30); }
    assert!(right(&tx, 10_000) > half);
    // Others commit, and the set is put on their root.
    let theirs = case.other(&root, |tx| { for n in 0..50 { case.add(tx, 80_000 + n, 70); } });
    let before = tx.edit_count();
    ok(tx.rebase(theirs));
    assert!(right(&tx, 10_000) == before);
    ok(tx.rollback_to(mark));
    assert!(right(&tx, 6000) == half);
}

#[test]
fn a_key_that_is_there_leaves_nothing_done() {
    let dir = scratch("bulk_twice");
    let case = Case::new(&dir);
    let root = case.root();
    let mut tx = case.start(&root);
    let before = case.read(&mut tx);
    // Twice among them, in the image, and among the rows of the transaction.
    let mut rows = new(10_000, 5000);
    rows.push(row(12_345, 3));
    assert!(!put(&case, &mut tx, &rows, true));
    rows.pop();
    rows.push(row(500, 3));
    assert!(!put(&case, &mut tx, &rows, true) && case.read(&mut tx) == before);
    rows.pop();
    assert!(put(&case, &mut tx, &rows, true) && !put(&case, &mut tx, &rows[..40], true));
    assert!(put(&case, &mut tx, &rows[..40], false));
    // A row that takes several tuples goes in by itself.
    let long = Value::Text((0..30_000u32).map(|n| char::from_u32(0x4e00 + n.wrapping_mul(7919) % 20_000).unwrap_or('x')).collect());
    let rows = vec![vec![Value::Int4(90_000), long]];
    let all: Vec<NewRow> = rows.iter().map(|r| (r.as_slice(), None)).collect();
    let Some(press) = ok(tx.press(case.rel, plain(&case, true))) else { panic!("no private set"); };
    assert!(press.bulk(&all, 0).is_err());
}

/// Rows with NULL in a key that has to be the only one.
#[test]
fn nulls_are_all_different_unless_they_are_not() {
    let dir = scratch("bulk_nulls");
    let case = Case::new(&dir);
    let root = case.root();
    for equal in [false, true] {
        let mut tx = case.start(&root);
        let rows: Vec<Vec<Value>> = (0..3000).map(|n| vec![if n % 100 == 0 { Value::Null } else { Value::Int4(10_000 + n) }, Value::Null]).collect();
        let all: Vec<NewRow> = rows.iter().map(|r| (r.as_slice(), None)).collect();
        let Some(press) = ok(tx.press(case.rel, vec![PlainIndex { index: case.index, columns: vec![0], spec: spec(), clash: (true, equal) }])) else { panic!("no private set"); };
        let made = ok(press.bulk(&all, 2));
        assert!(made.is_none() == equal);
        let Some(bulk) = made else { continue; };
        let null = ok(spec().key(&[Value::Null]));
        assert!(ok(bulk.has_key(case.index, &ok(spec().key(&[Value::Int4(10_001)])))) && !ok(bulk.keys_in(case.index)).contains(&null));
        assert!(ok(bulk.keys_in(case.index)).len() == 2970);
        assert!(ok(tx.insert_bulk(bulk)));
    }
}

#[test]
fn an_install_that_ends_halfway_leaves_none() {
    for ready in [false, true] {
        for crash in [false, true] {
            let dir = scratch(&format!("bulk_half_{ready}_{crash}"));
            let case = Case::new(&dir);
            let root = case.root();
            let before = case.stored();
            let mut tx = case.start(&root);
            assert!(put(&case, &mut tx, &new(10_000, 4000), true));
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
            assert!(reopened(&dir, case).stored() == before);
        }
    }
}

#[test]
fn they_are_spelled_out_for_a_prepared_transaction() {
    let dir = scratch("bulk_singly");
    let case = Case::new(&dir);
    let root = case.root();
    let tx = case.start(&root);
    let rows = new(10_000, 3000);
    let all: Vec<NewRow> = rows.iter().map(|r| (r.as_slice(), None)).collect();
    let Some(press) = ok(tx.press(case.rel, plain(&case, true))) else { panic!("no private set"); };
    let Some(bulk) = ok(press.bulk(&all, 2)) else { panic!("a key twice"); };
    let mut found = Vec::new();
    let mut last = None;
    for change in ok(bulk.singly()) {
        match change {
            Change::Row(rel, tid, true, Some(bytes)) if rel == case.rel => { found.push(ok(decode_row(&bytes))); last = Some(tid); }
            Change::Pair(rel, index, tid, key, true) => assert!(rel == case.rel && index == case.index && last == Some(tid)
                && found.last().map(|r| &r[..1]) == Some(key.as_slice())),
            _ => panic!("another change"),
        }
    }
    assert!(found == rows);
}

/// Loads side by side: whether they have a key in common.
#[test]
fn loads_know_the_keys_that_they_share() {
    let dir = scratch("bulk_shared");
    let case = Case::new(&dir);
    let root = case.root();
    let tx = case.start(&root);
    let made = |rows: &[Vec<Value>]| {
        let all: Vec<NewRow> = rows.iter().map(|r| (r.as_slice(), None)).collect();
        let Some(press) = ok(tx.press(case.rel, plain(&case, true))) else { panic!("no private set"); };
        let Some(bulk) = ok(press.bulk(&all, 1)) else { panic!("a key twice"); };
        bulk
    };
    let (even, odd): (Vec<_>, Vec<_>) = new(10_000, 5000).into_iter().partition(|r| number(r) % 2 == 0);
    let (behind, last) = (made(&new(20_000, 50)), odd.last().cloned());
    let (even, odd, both) = (made(&even), made(&odd), made(&[new(5000, 100), last.into_iter().collect()].concat()));
    assert!(!ok(even.shares(&odd, case.index)) && !ok(even.shares(&behind, case.index)) && !ok(behind.shares(&odd, case.index)));
    assert!(ok(odd.shares(&both, case.index)) && ok(both.shares(&odd, case.index)) && !ok(both.shares(&even, case.index)));
    assert!(ok(even.shares(&even, case.index)) && !ok(even.shares(&even, case.index + 1)));
}

/// One edit of many rows is staged only for who reads it, or for the next one.
#[test]
fn one_edit_of_many_rows_is_late() {
    let case = Case::new(&scratch("bulk_late"));
    let root = case.root();
    let mut tx = case.start(&root);
    let before = values(&case.read(&mut tx));
    let mark = tx.mark();
    assert!(put(&case, &mut tx, &new(10_000, 1500), true));
    assert!(tx.is_late());
    // A check against a newer root finds the keys of the late edit, too.
    let theirs = case.other(&root, |tx| { case.add(tx, 80_000, 700); });
    let sees = |view: &Txn, key: i32| ok(view.sight(case.index)).map_or(false, |v| ok(v.key_tid(case.index, &ok(spec().key(&row(key, 1)[..1])))).is_some());
    let Some(view) = tx.carried(theirs.clone()).ok().map(Txn::reader) else { panic!("no view"); };
    assert!(tx.is_late() && sees(&view, 10_007) && sees(&view, 80_000) && !sees(&view, 20_007));
    drop(view);
    // Its index has the new entries as well, also once the root is a newer one.
    ok(tx.repin(theirs.clone()));
    let now = case.read(&mut tx);
    assert!(now.0.len() == before.len() + 1501 && now.1.len() == now.0.len());
    // A key of the first one is taken, a new one isn't.
    assert!(!put(&case, &mut tx, &new(11_000, 1500), true));
    assert!(put(&case, &mut tx, &new(20_000, 1500), true));
    assert!(!tx.is_late());
    let now = case.read(&mut tx);
    assert!(now.0.len() == before.len() + 3001 && now.1.len() == now.0.len());
    ok(tx.rollback_to(mark));
    assert!(case.read(&mut tx).0.len() == before.len() + 1);
    assert!(put(&case, &mut tx, &new(30_000, 1500), true));
    let last = case.commit(&theirs, &mut tx);
    assert!(case.stored().0.len() == before.len() + 1501);
    drop((last, theirs));
}
