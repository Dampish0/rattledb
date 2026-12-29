//! Loads tell the image whole leaves instead of single rows. Whatever happens
//! around them, it has to show what the pages have.
use super::*;
use crate::noted::rows_cut;
use crate::tests::scratch;
use btree::{Bound, Direction};
use snapshot::{Budget, SnapshotGuard};
use types::{Type, Value};

fn ok<T, E: std::fmt::Debug>(value: Result<T, E>) -> T {
    match value { Ok(v) => v, Err(e) => panic!("{:?}", e) }
}

/// Numbers that look random and are the same each time.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 33) % (n.max(1) as u64)) as usize
    }
}

fn store(name: &str) -> Store {
    ok(Store::open(&scratch(name), Options { frames: 4000, segment_size: 1 << 24, checkpoint_bytes: 0, synchronous_commit: true, packed: crate::Keep::Auto }))
}

fn spec() -> btree::Spec {
    btree::Spec { name: String::from("loaded"), unique: false, columns: vec![btree::Column { ty: Type::Int4, desc: false, nulls_first: false, short: false }] }
}

fn row(n: i32) -> Vec<Value> { vec![Value::Int4(n), Value::Text("x".repeat(n.rem_euclid(97) as usize))] }

fn slab(tx: &Txn, rel: u32, from: i32, count: i32) -> Result<Slab, (Flat, Vec<FlatKeys>)> {
    let Some(layer) = ok(tx.layer(rel, 1 << 26, &[])) else { panic!("no layer"); };
    let mut flat = Flat::default();
    for n in from..from + count { ok(flat.add(&row(n))); }
    layer.lay(flat, Vec::new())
}

/// The same with the pairs of the index on the number, of which some must be
/// the only ones of their kind.
fn paired(tx: &Txn, rel: u32, index: u32, numbers: &[i32], alone: &dyn Fn(i32) -> bool) -> Slab {
    let Some(layer) = ok(tx.layer(rel, 1 << 26, &[(index, vec![0])])) else { panic!("no layer"); };
    laid(&layer, numbers, alone)
}

fn laid(layer: &Layer, numbers: &[i32], alone: &dyn Fn(i32) -> bool) -> Slab {
    let (mut flat, mut keys) = (Flat::default(), FlatKeys::default());
    for n in numbers {
        ok(flat.add(&row(*n)));
        let mut one = FlatKeys::default();
        ok(one.add(&spec(), &[Value::Int4(*n)], alone(*n)));
        keys.append(one);
    }
    assert!(keys.each().count() == numbers.len());
    match layer.lay(flat, vec![keys]) { Ok(slab) => slab, Err(_) => panic!("refused") }
}

/// A table with an index and nothing in it, and its image.
fn empty(db: &Store) -> (u32, u32, SnapshotGuard) {
    let mut tx = ok(db.begin());
    let rel = ok(tx.create_relation());
    let index = ok(tx.index_heap(rel, spec(), &[], || Ok(())));
    let Some(root) = ok(tx.prepare_image(None, &Budget::new(1 << 30), 1, 1)) else { panic!("no image"); };
    ok(tx.commit());
    (rel, index, root)
}

fn pairs_of(tx: &Txn, index: u32) -> Vec<(Vec<u8>, Tid)> {
    let mut found = Vec::new();
    ok(tx.range(index, Bound::Unbounded, Bound::Unbounded, Direction::Forward, |key, tid| { found.push((key.to_vec(), tid)); Ok(true) }));
    found
}

fn pair(tx: &mut Txn, rel: u32, index: u32, tids: &[Tid], from: i32) {
    let spec = spec();
    let pairs = (from..).zip(tids).map(|(n, tid)| {
        let key = vec![Value::Int4(n)];
        (ok(spec.key(&key)), Arc::new(key), *tid)
    }).collect();
    ok(tx.pair_many(rel, index, pairs));
}

/// Rows of a random transaction, some of them in runs of every size, some
/// changed, deleted or rolled back again.
#[test]
fn any_mix_shows_what_the_pages_have() {
    for seed in 0..12u64 {
        let db = store(&format!("mix{}", seed));
        let (rel, index, mut root) = empty(&db);
        let mut dice = Dice(seed + 1);
        let mut next = 0i32;
        for commit in 2..5u64 {
            let mut tx = ok(db.begin());
            tx.helpers = dice.below(4);
            tx.statement(1, 1 << 30);
            for _ in 0..1 + dice.below(5) {
                let mark = tx.mark();
                let count = [1, 7, 999, 1000, 1001, 5000][dice.below(6)] + dice.below(90) as i32;
                let tids = if count > 1000 && dice.below(2) == 0 {
                    match slab(&tx, rel, next, count) {
                        Ok(slab) => ok(tx.append_slab(slab)),
                        Err(_) => panic!("refused"),
                    }
                } else {
                    let mut rows = Vec::new();
                    for n in next..next + count { rows.push(Arc::new(ok(unstamped_row(&row(n))))); }
                    ok(tx.insert_encoded(rel, rows))
                };
                assert!(tids.len() == count as usize);
                pair(&mut tx, rel, index, &tids, next);
                for (n, tid) in (next..).zip(&tids) {
                    if n % 7 == 0 { assert!(ok(tx.get(rel, *tid)) == Some(row(n))); }
                }
                for _ in 0..dice.below(20) {
                    let at = dice.below(tids.len());
                    let n = next + at as i32;
                    if ok(tx.get(rel, tids[at])) != Some(row(n)) { continue; }
                    assert!(ok(tx.index_edit(index, &[Value::Int4(n)], tids[at], false)));
                    if dice.below(2) == 0 { ok(tx.delete(rel, tids[at])); continue; }
                    let tid = ok(tx.update(rel, tids[at], &row(n + 1)));
                    assert!(ok(tx.index_edit(index, &[Value::Int4(n + 1)], tid, true)));
                }
                if dice.below(4) == 0 { ok(tx.rollback_to(mark)); }
                next += count;
            }
            let budget = Budget::new(1 << 30).shadowed();
            let Some(image) = ok(tx.prepare_image(Some(&root), &budget, commit, 1)) else { panic!("no image"); };
            ok(tx.commit());
            root = image;
            let (stored, reader) = (ok(db.begin()), Txn::reader(root.clone()));
            assert!(ok(stored.scan(rel)) == ok(reader.scan(rel)));
            assert!(pairs_of(&stored, index) == pairs_of(&reader, index));
            ok(stored.check_index(index));
        }
    }
}

/// Leaves have all of the rows in their order, however many threads cut them.
#[test]
fn leaves_have_every_row() {
    for count in [1usize, 95, 96, 97, 2048, 4097, 20_000] {
        for helpers in 0..4 {
            let rows: Vec<(Tid, Arc<Vec<u8>>)> = (0..count).map(|n| (((n / 50) as u32, (n % 50) as u16), Arc::new(vec![n as u8; n % 60]))).collect();
            let cuts = rows_cut(helpers, rows.clone());
            assert!(cuts.iter().all(|c| !c.items.is_empty() && c.items.len() <= 128));
            let all: Vec<_> = cuts.iter().flat_map(|c| c.items.iter()).map(|(tid, (_, _, bytes))| (*tid, Arc::new(bytes.as_slice().to_vec()))).collect();
            assert!(all == rows);
        }
    }
}

/// Few rows, and rows too long for a page, go another way and lose nothing.
#[test]
fn some_rows_are_no_slab() {
    let db = store("no_slab");
    let (rel, _, _) = empty(&db);
    let tx = ok(db.begin());
    match slab(&tx, rel, 0, 999) { Err((rows, _)) => assert!(rows.count() == 999), Ok(_) => panic!("too few") }
    let Some(layer) = ok(tx.layer(rel, 1 << 26, &[])) else { panic!("no layer"); };
    let mut flat = Flat::default();
    for n in 0..2000 { ok(flat.add(&[Value::Text(crate::tests::noise(if n == 1999 { 9000 } else { 1 }))])); }
    match layer.lay(flat, Vec::new()) {
        Err((rows, _)) => assert!(ok(decode_row(&rows.each()[1999])) == vec![Value::Text(crate::tests::noise(9000))]),
        Ok(_) => panic!("too long"),
    }
}

/// A prepared transaction's log has the rows and pairs of a load.
#[test]
fn a_load_can_be_prepared() {
    let db = store("load_prepared");
    let (rel, index, _) = empty(&db);
    let mut tx = ok(db.begin());
    tx.statement(1, 1 << 30);
    let tids = match slab(&tx, rel, 0, 5000) { Ok(slab) => ok(tx.append_slab(slab)), Err(_) => panic!("refused") };
    pair(&mut tx, rel, index, &tids, 0);
    let Some(log) = ok(tx.journal_log(&|i| if i == index { Some(rel) } else { None })) else { panic!("no log"); };
    ok(tx.abort());
    drop(tx);
    let mut again = ok(db.begin());
    assert!(ok(again.scan(rel)).is_empty());
    ok(again.replay_log(&log));
    // One by one, they also fill gaps, so their order can differ.
    let mut rows: Vec<Vec<Value>> = ok(again.scan(rel)).into_iter().map(|r| r.1).collect();
    rows.sort_by_key(|r| if let Some(Value::Int4(n)) = r.first() { *n } else { -1 });
    assert!(rows == (0..5000).map(row).collect::<Vec<_>>());
    assert!(pairs_of(&again, index).len() == 5000);
    ok(again.check_index(index));
    ok(again.commit());
}

/// A load counts as much of the journal's limit as its rows one by one.
#[test]
fn a_load_that_is_too_large_overflows() {
    let db = store("load_overflow");
    let (rel, _, root) = empty(&db);
    for limit in [200_000usize, 1 << 30] {
        let mut tx = ok(db.begin());
        tx.statement(1, limit);
        match slab(&tx, rel, 0, 3000) { Ok(slab) => { let _ = ok(tx.append_slab(slab)); } Err(_) => panic!("refused") }
        assert!(tx.journal.overflowed() == (limit == 200_000));
        assert!(ok(tx.scan(rel)).len() == 3000);
        ok(tx.abort());
    }
    assert!(ok(Txn::reader(root).scan(rel)).is_empty());
}

/// Slabs bring their pairs: in order, in any order, among others and behind
/// them, more than one undo record has, and rolled back again.
#[test]
fn slabs_bring_their_pairs() {
    for seed in 0..8u64 {
        let db = store(&format!("slab_pairs{}", seed));
        let (rel, index, mut root) = empty(&db);
        let mut dice = Dice(seed + 77);
        let mut had: Vec<i32> = Vec::new();
        for commit in 2..6u64 {
            let mut tx = ok(db.begin());
            tx.statement(1, if seed == 7 { 100_000 } else { 1 << 30 });
            for part in 0..1 + dice.below(3) {
                let mark = tx.mark();
                let from = if dice.below(3) == 0 { -((commit as i32) * 1_000_000 + part as i32 * 200_000) } else { had.iter().max().map_or(0, |n| n + 1) };
                let mut numbers: Vec<i32> = (from..from + [1000, 3000, 9000][dice.below(3)]).collect();
                if dice.below(2) == 0 { for at in 1..numbers.len() { let other = dice.below(at + 1); numbers.swap(at, other); } }
                let slab = paired(&tx, rel, index, &numbers, &|n| n % 3 != 0);
                assert!(ok(tx.slab_fits(&slab)));
                let tids = ok(tx.append_slab(slab));
                for (n, tid) in numbers.iter().zip(&tids).step_by(501) {
                    assert!(ok(tx.get(rel, *tid)) == Some(row(*n)));
                    let (key, mut found) = ([Value::Int4(*n)], Vec::new());
                    ok(tx.range(index, Bound::Included(&key), Bound::Included(&key), Direction::Forward, |_, at| { found.push(at); Ok(true) }));
                    assert!(found == vec![*tid]);
                }
                if dice.below(4) == 0 { ok(tx.rollback_to(mark)); } else { had.extend(numbers); }
            }
            let budget = Budget::new(1 << 30).shadowed();
            let made = ok(tx.prepare_image(Some(&root), &budget, commit, 1));
            ok(tx.commit());
            let stored = ok(db.begin());
            ok(stored.check_index(index));
            assert!(pairs_of(&stored, index).len() == had.len() && ok(stored.scan(rel)).len() == had.len());
            let Some(image) = made else { assert!(seed == 7); break; };
            root = image;
            let reader = Txn::reader(root.clone());
            assert!(ok(stored.scan(rel)) == ok(reader.scan(rel)));
            assert!(pairs_of(&stored, index) == pairs_of(&reader, index));
        }
    }
}

/// Pairs in no order wait for each other, beside and behind those of the
/// index, up to a limit and past it, and are gone after a rollback.
#[test]
fn pairs_wait_to_be_sorted() {
    for seed in 0..10u64 {
        let db = store(&format!("held{}", seed));
        let (rel, index, mut root) = empty(&db);
        let mut dice = Dice(seed + 7);
        let mut had: Vec<i32> = Vec::new();
        for commit in 2..5u64 {
            let mut tx = ok(db.begin());
            tx.helpers = dice.below(4);
            tx.statement(1, if seed == 9 { 100_000 } else { 1 << 30 });
            let Some(layer) = ok(tx.layer(rel, 1 << 26, &[(index, vec![0])])) else { panic!("no layer"); };
            // All numbers of this load are new, and come once.
            let mut left: Vec<i32> = (0..[3000, 20_000, 40_000][dice.below(3)]).map(|n| n * 5 + commit as i32).collect();
            let mixed = dice.below(4);
            if mixed > 0 { for at in 1..left.len() { let other = dice.below(at + 1); left.swap(at, other); } }
            let mark = tx.mark();
            let mut places = Vec::new();
            for some in left.chunks(1000 + dice.below(4000)) {
                if some.len() < 1000 { continue; }
                let slab = laid(&layer, some, &|n| n % 3 != 0);
                assert!(ok(tx.slab_fits(&slab)));
                let tids = ok(tx.take_slab(slab));
                places.extend(some.iter().copied().zip(tids));
                // One that came before, or that the index had.
                let mut again: Vec<i32> = (1..1500).map(|n| n * 5 + 1_000_000).collect();
                let known = places[dice.below(places.len())].0;
                again.push(known);
                assert!(ok(tx.slab_fits(&laid(&layer, &again, &|n| n % 3 != 0))) == (known % 3 == 0));
                if let Some(old) = had.first() {
                    again.pop();
                    again.push(*old);
                    assert!(ok(tx.slab_fits(&laid(&layer, &again, &|n| n % 3 != 0))) == (*old % 3 == 0));
                }
            }
            if dice.below(4) == 0 {
                ok(tx.rollback_to(mark));
                assert!(pairs_of(&tx, index).len() == had.len());
            } else {
                if !tx.held.is_empty() { assert!(tx.commit().is_err() && tx.tree(index).is_err()); }
                ok(tx.settle_pairs());
                for (n, tid) in places.iter().step_by(301) {
                    let (key, mut found) = ([Value::Int4(*n)], Vec::new());
                    ok(tx.range(index, Bound::Included(&key), Bound::Included(&key), Direction::Forward, |_, at| { found.push(at); Ok(true) }));
                    assert!(found == vec![*tid]);
                }
                had.extend(places.iter().map(|p| p.0));
            }
            let budget = Budget::new(1 << 30).shadowed();
            let made = ok(tx.prepare_image(Some(&root), &budget, commit, 1));
            ok(tx.commit());
            let stored = ok(db.begin());
            ok(stored.check_index(index));
            assert!(pairs_of(&stored, index).len() == had.len() && ok(stored.scan(rel)).len() == had.len());
            let Some(image) = made else { assert!(seed == 9); break; };
            root = image;
            assert!(pairs_of(&stored, index) == pairs_of(&Txn::reader(root.clone()), index));
        }
    }
}

/// A slab doesn't fit with a key twice, in itself or the index, unless it may
/// be there twice.
#[test]
fn slabs_fit_or_dont() {
    let db = store("slab_fits");
    let (rel, index, _) = empty(&db);
    let mut tx = ok(db.begin());
    let first: Vec<i32> = (0..4000).map(|n| n * 2).collect();
    let slab = paired(&tx, rel, index, &first, &|_| true);
    ok(tx.append_slab(slab));
    let odd: Vec<i32> = (0..4000).map(|n| n * 2 + 1).collect();
    let mut twice = odd.clone();
    twice[3999] = 1;
    let mut taken = odd.clone();
    taken[2000] = 10;
    for (numbers, common, fits) in [(&odd, -1, true), (&twice, -1, false), (&twice, 1, true), (&taken, -1, false), (&taken, 10, true)] {
        let slab = paired(&tx, rel, index, numbers, &|n| n != common);
        assert!(ok(tx.slab_fits(&slab)) == fits);
        let mark = tx.mark();
        if !fits { continue; }
        ok(tx.append_slab(slab));
        assert!(pairs_of(&tx, index).len() == 8000);
        ok(tx.rollback_to(mark));
    }
    assert!(pairs_of(&tx, index).len() == 4000);
    ok(tx.abort());
}

/// A prepared transaction finds the values of a slab's keys in its rows.
#[test]
fn a_paired_slab_can_be_prepared() {
    let db = store("slab_prepared");
    let (rel, index, _) = empty(&db);
    let mut tx = ok(db.begin());
    tx.statement(1, 1 << 30);
    let numbers: Vec<i32> = (0..5000).rev().collect();
    let gone = tx.mark();
    let slab = paired(&tx, rel, index, &(9000..11000).collect::<Vec<_>>(), &|_| true);
    ok(tx.append_slab(slab));
    ok(tx.rollback_to(gone));
    let slab = paired(&tx, rel, index, &numbers, &|n| n % 2 == 0);
    let tids = ok(tx.append_slab(slab));
    // One of the rows is changed after that, one is deleted.
    assert!(ok(tx.index_edit(index, &[Value::Int4(4999)], tids[0], false)));
    let tid = ok(tx.update(rel, tids[0], &row(6000)));
    assert!(ok(tx.index_edit(index, &[Value::Int4(6000)], tid, true)));
    assert!(ok(tx.index_edit(index, &[Value::Int4(4998)], tids[1], false)));
    ok(tx.delete(rel, tids[1]));
    let Some(log) = ok(tx.journal_log(&|i| if i == index { Some(rel) } else { None })) else { panic!("no log"); };
    ok(tx.abort());
    drop(tx);
    let mut again = ok(db.begin());
    ok(again.replay_log(&log));
    let mut found: Vec<Vec<Value>> = ok(again.scan(rel)).into_iter().map(|r| r.1).collect();
    found.sort_by_key(|r| if let Some(Value::Int4(n)) = r.first() { *n } else { -1 });
    assert!(found == (0..4998).chain([6000]).map(row).collect::<Vec<_>>());
    assert!(pairs_of(&again, index).len() == 4999);
    ok(again.check_index(index));
    ok(again.commit());
}
