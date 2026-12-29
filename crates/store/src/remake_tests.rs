//! All rows of a table written anew as one edit, with its index.
use super::*;
use crate::relay_tests::{number, ok, row, values, Case, Content};
use crate::remake::{Patch, Rewritten};
use crate::tests::{alter, scratch};
use types::Value;

/// What to do with the text of each row, which is the second column.
#[derive(Clone, Copy, PartialEq)]
enum How { Put(usize), Append, Drop }

fn made(how: How, old: &[Value]) -> Vec<Value> {
    let mut new = old.to_vec();
    match how {
        How::Put(pad) => if let Some(v) = new.get_mut(1) { *v = Value::Text("y".repeat(pad.wrapping_add(number(old) as usize % 7))); },
        How::Append => new.push(Value::Int8(i64::from(number(old)) * 3)),
        How::Drop => { new.remove(1); }
    }
    new
}

/// The new rows in `of` parts.
fn rewrite(case: &Case, tx: &Txn, how: How, of: usize) -> Vec<Rewritten> {
    let count = ok(tx.scan(case.rel)).len();
    let width = ok(tx.scan(case.rel)).first().map_or(0, |r| r.1.len());
    let patch = ok(Patch::new(width, &[], if how == How::Append { width } else { 1 }, Vec::new()));
    let mut parts: Vec<Rewritten> = (0..of).map(|_| Rewritten::default()).collect();
    let mut n = 0;
    ok(tx.visit_raw(case.rel, |tid, raw| {
        let mut old = Vec::new();
        raw.values(&[], &mut old)?;
        let new = made(how, &old);
        let value = match how { How::Put(_) => new.get(1), How::Append => new.last(), How::Drop => None };
        if let Some(part) = parts.get_mut(n * of / count.max(1)) { part.add(tid, raw, &patch, value)?; }
        n += 1;
        Ok(true)
    }));
    parts
}

fn remake(case: &Case, tx: &mut Txn, how: How) -> Vec<Vec<Value>> {
    let old = ok(tx.scan(case.rel));
    let new: Vec<Vec<Value>> = old.iter().map(|r| made(how, &r.1)).collect();
    let parts = rewrite(case, tx, how, 3);
    assert!(parts.iter().map(|p| p.count()).sum::<usize>() == old.len());
    ok(tx.remake(case.rel, parts, &[case.index], 2, &mut || Ok(())));
    // In their order, and the index finds them.
    let now = case.read(tx);
    assert!(now.0.iter().map(|r| r.1.clone()).collect::<Vec<_>>() == new);
    entries(&now);
    new
}

fn entries(now: &Content) {
    let spec = crate::relay_tests::spec();
    let mut expected: Vec<(Vec<u8>, Tid)> = now.0.iter().map(|(tid, row)| (ok(spec.key(&row[..1])), *tid)).collect();
    expected.sort();
    assert!(now.1 == expected);
}

/// The store again, from its files.
fn again(case: Case, dir: &str) -> Case {
    let Case { db, rel, index, csn } = case;
    drop(db);
    Case { db: crate::relay_tests::open(dir), rel, index, csn }
}

fn start(case: &Case, root: &SnapshotGuard) -> Txn {
    let tx = case.start(root);
    ok(alter(&tx, case.rel));
    assert!(tx.remakes(case.rel));
    tx
}

#[test]
fn a_new_table_is_what_its_rows_say() {
    for (name, how) in [("same", How::Put(40)), ("wide", How::Put(700)), ("long", How::Put(9000)), ("more", How::Append), ("less", How::Drop)] {
        // A long row takes several pages.
        for (prepared, changed) in [(true, false), (false, false), (true, true), (false, true)] {
            if name == "long" && !prepared { continue; }
            let dir = scratch(&format!("remade_{name}_{prepared}_{changed}"));
            let case = Case::new(&dir);
            let root = case.root();
            // Holes, which the new file doesn't have.
            let some = case.stored();
            let root = case.other(&root, |tx| for (tid, old) in some.0.iter().filter(|r| number(&r.1) % 5 == 1 && number(&r.1) < 2000) { case.remove(tx, *tid, number(old)); });
            let mut tx = start(&case, &root);
            let mut new = remake(&case, &mut tx, how);
            if changed {
                let now = ok(tx.scan(case.rel));
                let [first, second, ..] = now.as_slice() else { panic!("no rows"); };
                case.set(&mut tx, first.0, number(&first.1), 70_001, 300);
                case.remove(&mut tx, second.0, number(&second.1));
                for n in 0..1500 { case.add(&mut tx, 80_000 + n, 30); }
                new = ok(tx.scan(case.rel)).into_iter().map(|r| r.1).collect();
            }
            if prepared { tx.prebuild(&case.db, 2); }
            let next = case.commit(&root, &mut tx);
            let now = case.stored();
            let mut sorted = new.clone();
            sorted.sort_by_key(|r| (number(r), format!("{r:?}")));
            assert!(values(&now) == sorted);
            // Later changes find the rows and their pages.
            let next = case.other(&next, |tx| {
                let Some((tid, old)) = now.0.get(77) else { panic!("no row"); };
                case.set(tx, *tid, number(old), 90_001, 10);
                case.add(tx, 90_002, 10);
            });
            let now = case.stored();
            drop((next, tx, root));
            assert!(again(case, &dir).stored() == now);
        }
    }
}

#[test]
fn a_new_table_is_taken_back() {
    let dir = scratch("remade_undone");
    let case = Case::new(&dir);
    let root = case.root();
    let before = case.stored();
    let mut tx = start(&case, &root);
    let mark = tx.mark();
    remake(&case, &mut tx, How::Append);
    ok(tx.rollback_to(mark));
    assert!(case.read(&mut tx) == before);
    // Twice in one transaction: both know rows by the same addresses.
    remake(&case, &mut tx, How::Put(50));
    let first = ok(tx.scan(case.rel));
    let Some((tid, old)) = first.get(9) else { panic!("no row"); };
    // This one moves when it is installed.
    case.set(&mut tx, *tid, number(old), 70_000, 3000);
    let half = case.read(&mut tx);
    let mark = tx.mark();
    remake(&case, &mut tx, How::Put(9));
    remake(&case, &mut tx, How::Drop);
    ok(tx.rollback_to(mark));
    assert!(case.read(&mut tx) == half);
    let new = remake(&case, &mut tx, How::Put(12));
    tx.prebuild(&case.db, 2);
    let next = case.commit(&root, &mut tx);
    let now = case.stored();
    assert!(now.0.iter().map(|r| r.1.clone()).collect::<Vec<_>>() == new);
    drop(tx);
    // One that is given up at its end, or cut off there.
    for crash in [false, true] {
        let mut tx = start(&case, &next);
        remake(&case, &mut tx, How::Put(100));
        tx.prebuild(&case.db, 2);
        let mut writer = ok(case.db.begin_as(tx.early_xid()));
        writer.take_prebuilt(&mut tx);
        ok(tx.replay(&mut writer, &mut []));
        if !crash {
            ok(writer.abort());
            assert!(case.stored() == now);
            continue;
        }
        ok(case.db.checkpoint());
        drop(writer);
    }
    drop((next, root));
    assert!(again(case, &dir).stored() == now);
}

/// A reader of its own sees what waits to be staged, and nothing of what follows.
#[test]
fn a_view_apart_has_the_changes_so_far() {
    let dir = scratch("remade_apart");
    let case = Case::new(&dir);
    let root = case.root();
    let mut tx = start(&case, &root);
    let tid = case.add(&mut tx, 90_000, 5);
    let Some(view) = ok(tx.apart()) else { panic!("no view"); };
    case.add(&mut tx, 90_001, 5);
    let reader = Txn::part_reader(view, 0, 1);
    let seen = ok(reader.scan(case.rel));
    assert!(seen.len() == 6001 && seen.iter().any(|r| r.0 == tid));
    assert!(ok(tx.scan(case.rel)).len() == 6002);
}

/// What is too large for a private set reads and writes the store itself.
#[test]
fn a_new_table_without_a_private_set() {
    for how in [How::Append, How::Put(8000), How::Drop] {
        let dir = scratch(&format!("remade_stored_{}", match how { How::Append => "more", How::Put(_) => "long", How::Drop => "less" }));
        let case = Case::new(&dir);
        let before = case.stored();
        for give_up in [true, false] {
            let mut tx = ok(case.db.begin());
            ok(tx.open_index(case.index, ok(tx.tree(case.index)).1.specification().clone()));
            let mark = tx.mark();
            remake(&case, &mut tx, how);
            if give_up {
                ok(tx.rollback_to(mark));
                assert!(case.read(&mut tx) == before);
                ok(tx.abort());
                assert!(case.stored() == before);
            } else { ok(tx.commit()); }
        }
        let now = case.stored();
        assert!(now.0.iter().zip(&before.0).filter(|(a, b)| a.1 == made(how, &b.1)).count() == before.0.len());
        assert!(again(case, &dir).stored() == now);
    }
}

#[test]
fn a_cancel_and_a_lost_row_change_nothing() {
    let dir = scratch("remade_canceled");
    let case = Case::new(&dir);
    let root = case.root();
    let before = case.stored();
    let mut tx = start(&case, &root);
    let parts = rewrite(&case, &tx, How::Append, 2);
    assert!(tx.remake(case.rel, parts, &[case.index], 1, &mut || Err(SqlError::new("57014", "canceled".to_string()))).is_err());
    assert!(!tx.pending());
    let mut parts = rewrite(&case, &tx, How::Append, 2);
    parts.pop();
    let e = tx.remake(case.rel, parts, &[case.index], 1, &mut || Ok(()));
    assert!(e.is_err_and(|e| e.code == "XX002"));
    assert!(!tx.pending() && case.read(&mut tx) == before);
    // Nobody has locked the table for this one.
    let mut tx = case.start(&root);
    assert!(!tx.remakes(case.rel));
    let parts = rewrite(&case, &tx, How::Append, 2);
    assert!(tx.remake(case.rel, parts, &[case.index], 1, &mut || Ok(())).is_err());
}

/// A new row is made of the old one's bytes, and says the same as one that is
/// made of its values.
#[test]
fn rows_with_another_value() {
    let array = ok(types::parse_text(types::Type::Array(23), "{1,NULL,3}"));
    let uuid = ok(types::parse_text(types::Type::Uuid, "00112233-4455-6677-8899-aabbccddeeff"));
    let all = [Value::Int4(1), Value::Null, Value::Text("text".to_string()), Value::Bool(true), Value::Float8(1.5), Value::Int8(-1), array, Value::Text(String::new())];
    for width in 1..=all.len() {
        for stored in 0..=width {
            for column in 0..=width {
                for kind in [1, 2] {
                    let mut old = all[..width].to_vec();
                    old.rotate_left(width / 2);
                    let row = if kind == 1 { ok(encode_row(&old[..stored])) } else { ok(unstamped_row(&old[..stored])) };
                    for new in [None, Some(uuid.clone()), Some(Value::Null)] {
                        if new.is_none() && column == width { continue; }
                        let patch = ok(Patch::new(width, &old[stored..], column, Vec::new()));
                        let mut made = Rewritten::default();
                        ok(made.add((0, 0), &crate::remake::raw(&row), &patch, new.as_ref()));
                        let mut expected = old.clone();
                        match new { Some(v) if column == width => expected.push(v), Some(v) => expected[column] = v, None => { expected.remove(column); } }
                        assert!(ok(decode_row(made.first())) == expected);
                        assert!(made.bytes() == made.first().len());
                    }
                    // One that lacks more than the table knows of.
                    if stored > 0 {
                        let patch = ok(Patch::new(width + 1, &old[stored..], 0, Vec::new()));
                        assert!(Rewritten::default().add((0, 0), &crate::remake::raw(&row), &patch, None).is_err());
                    }
                }
            }
        }
    }
    let patch = ok(Patch::new(2, &[], 2, Vec::new()));
    let row = ok(unstamped_row(&[Value::Int4(1), Value::Text("text".to_string())]));
    for end in 0..row.len() { assert!(Rewritten::default().add((0, 0), &crate::remake::raw(&row[..end]), &patch, None).is_err()); }
}
