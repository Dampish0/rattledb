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
    ok(Store::open(&scratch(name), Options { frames: 4000, segment_size: 1 << 24, checkpoint_bytes: 0, synchronous_commit: true }))
}

fn spec() -> btree::Spec {
    btree::Spec { name: String::from("loaded"), unique: false, columns: vec![btree::Column { ty: Type::Int4, desc: false, nulls_first: false }] }
}

fn row(n: i32) -> Vec<Value> { vec![Value::Int4(n), Value::Text("x".repeat((n % 97) as usize))] }

fn slab(tx: &Txn, rel: u32, from: i32, count: i32) -> Result<Slab, Flat> {
    let Some(layer) = ok(tx.layer(rel, 1 << 26)) else { panic!("no layer"); };
    let mut flat = Flat::default();
    for n in from..from + count { ok(flat.add(&row(n))); }
    layer.lay(flat)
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
    match slab(&tx, rel, 0, 999) { Err(rows) => assert!(rows.count() == 999), Ok(_) => panic!("too few") }
    let Some(layer) = ok(tx.layer(rel, 1 << 26)) else { panic!("no layer"); };
    let mut flat = Flat::default();
    for n in 0..2000 { ok(flat.add(&[Value::Text("y".repeat(if n == 1999 { 9000 } else { 1 }))])); }
    match layer.lay(flat) {
        Err(rows) => assert!(ok(decode_row(&rows.each()[1999])) == vec![Value::Text("y".repeat(9000))]),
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
