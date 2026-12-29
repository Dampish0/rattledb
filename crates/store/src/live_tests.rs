//! Snapshots that read the store (live) against images of the same commits,
//! which are read as a whole and then stay as they are.
use super::tests::{ok, scratch};
use super::*;
use crate::snapshot::{Edit, Fate};
use btree::{Bound, Direction};
use std::collections::{BTreeMap, BTreeSet};
use types::Value;

struct Dice(u64);

impl Dice {
    fn next(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(below.max(1)).unwrap_or(1)).unwrap_or(0)
    }
}

/// Where each row is, by its number: the version and the key.
type Rows = BTreeMap<i32, (Tid, i32, i32)>;

struct World { db: Store, rel: u32, index: u32, budget: Budget, all: Budget, dice: Dice, rows: Rows, last: i32 }

struct Shot { live: SnapshotGuard, whole: SnapshotGuard, rows: Rows }

fn spec() -> btree::Spec {
    btree::Spec { name: "live".to_string(), unique: false,
        columns: vec![btree::Column { ty: types::Type::Int4, desc: false, nulls_first: false, short: false }] }
}

/// Its number, version and key, and something that is longer than a page at times.
fn row(n: i32, version: i32, key: i32, long: usize) -> Vec<Value> {
    let text: String = (0..long).map(|i| char::from(b'a'.saturating_add(u8::try_from((i * 7 + i / 13 + version as usize) % 26).unwrap_or(0)))).collect();
    vec![Value::Int4(n), Value::Int4(version), Value::Int4(key), Value::Text(text)]
}

impl World {
    fn new(name: &str, seed: u64, limit: usize) -> World {
        let db = ok(Store::open(&scratch(name), Options { frames: 64, segment_size: 1 << 20, checkpoint_bytes: 0,
            synchronous_commit: true, packed: crate::Keep::Auto }));
        let mut tx = ok(db.begin());
        let rel = ok(tx.create_relation());
        let index = ok(tx.build_index(spec(), &[]));
        ok(tx.commit());
        World { db, rel, index, budget: Budget::new(limit), all: Budget::new(1 << 28), dice: Dice(seed), rows: Rows::new(), last: 0 }
    }

    fn begin(&self) -> Txn {
        let mut tx = ok(self.db.begin());
        ok(tx.open_index(self.index, spec()));
        tx.statement(1, 1 << 16);
        tx
    }

    fn first(&mut self) -> Shot {
        let mut tx = self.begin();
        let Some(live) = ok(tx.prepare_first_live(&self.budget, 1, 1)) else { panic!("no snapshot"); };
        ok(tx.commit());
        let whole = self.whole(1);
        Shot { live, whole, rows: self.rows.clone() }
    }

    fn whole(&self, csn: Csn) -> SnapshotGuard {
        let mut tx = self.begin();
        let Some(whole) = ok(tx.prepare_image(None, &self.all, csn, 1)) else { panic!("no image"); };
        ok(tx.commit());
        whole
    }

    fn long(&mut self) -> usize {
        match self.dice.next(12) { 0 => 9000 + self.dice.next(12000), 1 | 2 => self.dice.next(3000), _ => self.dice.next(60) }
    }

    fn any(&mut self) -> Option<i32> {
        let n = self.dice.next(self.rows.len());
        self.rows.keys().nth(n).copied()
    }

    /// One change of a row, with its index entry.
    fn change(&mut self, tx: &mut Txn) {
        let (what, key, long) = (self.dice.next(10), self.dice.next(40) as i32, self.long());
        let Some(n) = self.any().filter(|_| what > 2) else {
            self.last += 1;
            let n = self.last;
            let tid = ok(tx.insert(self.rel, &row(n, 0, key, long)));
            assert!(ok(tx.index_edit(self.index, &[Value::Int4(key)], tid, true)));
            self.rows.insert(n, (tid, 0, key));
            return;
        };
        let (tid, version, old) = self.rows[&n];
        if what < 5 {
            ok(tx.index_edit(self.index, &[Value::Int4(old)], tid, false));
            ok(tx.delete(self.rel, tid));
            self.rows.remove(&n);
            return;
        }
        let key = if what < 8 { old } else { key };
        let to = ok(tx.update(self.rel, tid, &row(n, version + 1, key, long)));
        if to != tid || key != old {
            ok(tx.index_edit(self.index, &[Value::Int4(old)], tid, false));
            assert!(ok(tx.index_edit(self.index, &[Value::Int4(key)], to, true)));
        }
        self.rows.insert(n, (to, version + 1, key));
    }
}

fn listed(view: &SnapshotGuard, rel: u32) -> Result<Vec<(Tid, Vec<u8>)>, SqlError> {
    let mut all = Vec::new();
    view.visit(rel, |tid, bytes| { all.push((tid, bytes.to_vec())); Ok(true) })?;
    Ok(all)
}

fn ranged(view: &SnapshotGuard, index: u32, (lo, hi): (&Value, &Value), dir: Direction, most: usize) -> Result<Vec<(Vec<u8>, Tid)>, SqlError> {
    let (lo, hi) = ([lo.clone()], [hi.clone()]);
    let mut all = Vec::new();
    view.range(index, Bound::Included(&lo), Bound::Excluded(&hi), dir, |key, tid| { all.push((key.to_vec(), tid)); Ok(all.len() < most) })?;
    Ok(all)
}

/// All that both can be asked for has the same answer.
fn compare(rel: u32, index: u32, live: &SnapshotGuard, whole: &SnapshotGuard, dice: &mut Dice) -> Result<(), SqlError> {
    let (seen, all) = (listed(live, rel)?, ok(listed(whole, rel)));
    if seen != all {
        let (a, b): (BTreeMap<_, _>, BTreeMap<_, _>) = (seen.iter().cloned().collect(), all.iter().cloned().collect());
        let odd: Vec<Tid> = a.keys().chain(b.keys()).filter(|t| a.get(t) != b.get(t)).copied().collect();
        panic!("rows differ: {} and {}, at {:?}", seen.len(), all.len(), odd);
    }
    let mut parts = Vec::new();
    for part in 0..3 { live.visit_part(rel, part, 3, |tid, _| { parts.push(tid); Ok(true) })?; }
    assert!(parts == all.iter().map(|r| r.0).collect::<Vec<Tid>>());
    for _ in 0..4 {
        let (a, b) = (Value::Int4(dice.next(42) as i32 - 1), Value::Int4(dice.next(42) as i32 - 1));
        let most = 1 + dice.next(80);
        for dir in [Direction::Forward, Direction::Backward] {
            assert!(ranged(live, index, (&a, &b), dir, most)? == ok(ranged(whole, index, (&a, &b), dir, most)));
        }
        let key = ok(whole.encoded_key(index, &[a]));
        assert!(live.key_tid(index, &key)? == ok(whole.key_tid(index, &key)));
        assert!(live.lacks(index, &[&key])? == ok(whole.lacks(index, &[&key])));
    }
    for (tid, bytes) in all.iter().skip(dice.next(5)).step_by(5) {
        assert!(live.stored(rel, *tid)?.map(|b| b.as_slice().to_vec()).as_ref() == Some(bytes));
        // Whatever is there, or isn't.
        let other = (tid.0, tid.1.saturating_add(1));
        assert!(live.stored(rel, other)?.map(|b| b.as_slice().to_vec()) == ok(whole.stored(rel, other)).map(|b| b.as_slice().to_vec()));
    }
    let tids: BTreeSet<Tid> = all.iter().map(|r| r.0).step_by(7).collect();
    let sorted = |mut keys: Vec<(Tid, Vec<u8>)>| { keys.sort(); keys };
    assert!(sorted(live.keys_of(index, &tids)?) == sorted(ok(whole.keys_of(index, &tids))));
    Ok(())
}

/// What became of the rows of an older snapshot in a newer one.
fn pursue(rel: u32, old: &Shot, new: &Shot) -> Result<(), SqlError> {
    assert!(new.live.related(&old.live));
    for (n, (tid, version, _)) in &old.rows {
        let Some(mark) = old.live.mark(rel, *tid)? else { panic!("row {} has no mark", n); };
        let fate = new.live.pursue(&old.live, rel, *tid, mark)?;
        match new.rows.get(n) {
            None => assert!(matches!(fate, Fate::Gone)),
            Some((to, now, _)) if now == version => assert!(matches!(fate, Fate::Same) && to == tid),
            Some((to, ..)) => {
                let bytes = ok(new.whole.stored(rel, *to));
                let Fate::Newer(at, found) = fate else { panic!("row {} has not changed", n); };
                assert!(at == *to && bytes.map(|b| b.as_slice().to_vec()) == Some(found.as_slice().to_vec()));
            }
        }
        assert!(new.live.same_version(&old.live, rel, *tid)? == new.rows.get(n).map_or(false, |r| (r.0, r.1) == (*tid, *version)));
        assert!(new.live.row_id(rel, *tid)?.is_some() == new.rows.values().any(|r| r.0 == *tid));
    }
    Ok(())
}

/// Private changes on top of a snapshot.
fn overlay(world: &mut World, shot: &Shot) -> Result<(), SqlError> {
    let (rel, index) = (world.rel, world.index);
    let mut edits = Vec::new();
    let mut rows = shot.rows.clone();
    for i in 0..1 + world.dice.next(12) {
        let (key, long) = (world.dice.next(40) as i32, world.long());
        let place = world.dice.next(rows.len());
        let encoded = |n: i32| ok(shot.whole.encoded_key(index, &[Value::Int4(n)]));
        match rows.iter().nth(place).map(|r| (*r.0, *r.1)).filter(|_| world.dice.next(3) > 0) {
            Some((n, (tid, version, old))) if world.dice.next(3) > 0 => {
                edits.push((1, Edit::Row(rel, Some(tid), Some((tid, Arc::new(ok(crate::codec::encode_stamped(&row(n, version + 1, key, long), 7, &[]))))))));
                edits.push((1, Edit::Pair(index, encoded(old), tid, false)));
                edits.push((1, Edit::Pair(index, encoded(key), tid, true)));
                rows.insert(n, (tid, version + 1, key));
            }
            Some((n, (tid, _, old))) => {
                edits.push((1, Edit::Pair(index, encoded(old), tid, false)));
                edits.push((1, Edit::Row(rel, Some(tid), None)));
                rows.remove(&n);
            }
            None => {
                let tid = (i as u32 + 1, u16::MAX);
                edits.push((1, Edit::Row(rel, None, Some((tid, Arc::new(ok(crate::codec::encode_stamped(&row(-1 - i as i32, 0, key, long), 7, &[]))))))));
                edits.push((1, Edit::Pair(index, encoded(key), tid, true)));
                rows.insert(-1 - i as i32, (tid, 0, key));
            }
        }
    }
    let mut live = shot.live.fork(&shot.live.private_meter())?;
    live.stage_all(&edits, usize::MAX)?;
    let mut whole = ok(shot.whole.fork(&shot.whole.private_meter()));
    ok(whole.stage_all(&edits, usize::MAX));
    compare(rel, index, &live, &whole, &mut world.dice)
}

#[test]
fn like_images() {
    for seed in 1..=6u64 {
        let mut world = World::new(&format!("live{}", seed), seed.wrapping_mul(0x9e37_79b9_7f4a_7c15), 1 << 26);
        let mut shots = vec![world.first()];
        for csn in 2..40u64 {
            let before = world.rows.clone();
            let mut tx = world.begin();
            let mut marks = Vec::new();
            for step in 0..world.dice.next(if csn < 5 { 60 } else { 25 }) {
                if world.dice.next(8) == 0 { marks.push((tx.mark(), world.rows.clone())); }
                world.change(&mut tx);
                if world.dice.next(9) == 0 {
                    if let Some((mark, rows)) = marks.pop() { ok(tx.rollback_to(mark)); world.rows = rows; }
                }
                if step % 6 == 0 {
                    let one = world.dice.next(shots.len());
                    ok(compare(world.rel, world.index, &shots[one].live, &shots[one].whole, &mut world.dice));
                }
            }
            if world.dice.next(6) == 0 {
                ok(tx.abort());
                world.rows = before;
            } else {
                let last = shots.last().map(|s| s.live.clone());
                let Some(live) = ok(tx.prepare_image(last.as_ref(), &world.budget, csn, 1)) else { panic!("no snapshot"); };
                drop(last);
                assert!(live.is_live());
                ok(tx.commit());
                let whole = world.whole(csn);
                shots.push(Shot { live, whole, rows: world.rows.clone() });
            }
            for shot in &shots { ok(compare(world.rel, world.index, &shot.live, &shot.whole, &mut world.dice)); }
            for (i, old) in shots.iter().enumerate() { for new in shots.iter().skip(i) { ok(pursue(world.rel, old, new)); } }
            let one = world.dice.next(shots.len());
            let shot = Shot { live: shots[one].live.clone(), whole: shots[one].whole.clone(), rows: shots[one].rows.clone() };
            ok(overlay(&mut world, &shot));
            drop(shot);
            // The last one stays, and the others go in any order.
            while shots.len() > 1 + world.dice.next(6) { shots.remove(world.dice.next(shots.len() - 1)); }
        }
        // Nothing is left of what only the older ones needed.
        shots.drain(..shots.len() - 1);
        for csn in 100..102 {
            let mut tx = world.begin();
            let Some(live) = ok(tx.prepare_image(shots.last().map(|s| &s.live), &world.budget, csn, 1)) else { panic!("no snapshot"); };
            ok(tx.commit());
            shots = vec![Shot { live, whole: world.whole(csn), rows: world.rows.clone() }];
        }
        assert!(world.budget.live() < 40_000);
        drop(shots);
        assert!(world.budget.live() == 0);
    }
}

/// Readers beside the one who changes the store.
#[test]
fn beside_a_writer() {
    let mut world = World::new("live_beside", 77, 1 << 26);
    let mut shots = vec![world.first()];
    for csn in 2..60u64 {
        let stop = AtomicBool::new(false);
        let mut tx = world.begin();
        let (rel, index) = (world.rel, world.index);
        let some: Vec<(SnapshotGuard, SnapshotGuard)> = shots.iter().map(|s| (s.live.clone(), s.whole.clone())).collect();
        std::thread::scope(|scope| {
            for (n, (live, whole)) in some.iter().enumerate() {
                let stop = &stop;
                scope.spawn(move || {
                    let mut dice = Dice(csn * 31 + n as u64 + 1);
                    while !stop.load(Ordering::Relaxed) { ok(compare(rel, index, live, whole, &mut dice)); }
                    ok(compare(rel, index, live, whole, &mut dice));
                });
            }
            for _ in 0..3 {
                let (mark, rows) = (tx.mark(), world.rows.clone());
                for _ in 0..15 { world.change(&mut tx); }
                if world.dice.next(2) == 0 { ok(tx.rollback_to(mark)); world.rows = rows; }
            }
            stop.store(true, Ordering::Relaxed);
        });
        drop(some);
        let Some(live) = ok(tx.prepare_image(shots.last().map(|s| &s.live), &world.budget, csn, 1)) else { panic!("no snapshot"); };
        ok(tx.commit());
        let whole = world.whole(csn);
        shots.push(Shot { live, whole, rows: world.rows.clone() });
        if shots.len() > 3 { shots.remove(0); }
        for (i, old) in shots.iter().enumerate() { for new in shots.iter().skip(i) { ok(pursue(rel, old, new)); } }
    }
}

/// Too many changes: the older snapshots say that they are lost, and the store
/// has all that was committed.
#[test]
fn lost_snapshots() {
    let mut world = World::new("live_lost", 5, 1 << 20);
    let first = world.first();
    let mut tx = world.begin();
    let mut kept = first.live.clone();
    for csn in 2..400u64 {
        for _ in 0..40 { world.change(&mut tx); }
        let Some(live) = ok(tx.prepare_image(Some(&kept), &world.budget, csn, 1)) else { panic!("no snapshot"); };
        ok(tx.commit());
        tx = world.begin();
        kept = live;
        if first.live.stored(world.rel, (0, 1)).is_err() { break; }
    }
    assert!(first.live.is_lost());
    let Err(e) = listed(&first.live, world.rel) else { panic!("read a lost snapshot"); };
    assert!(e.code == "53200");
    // A single transaction that changes too much loses the newest one too.
    ok(tx.commit());
    let whole = world.whole(1000);
    ok(compare(world.rel, world.index, &kept, &whole, &mut world.dice));
    tx = world.begin();
    for _ in 0..20_000 { world.change(&mut tx); if kept.stored(world.rel, (0, 1)).is_err() { break; } }
    assert!(kept.is_lost());
    assert!(ok(tx.prepare_image(Some(&kept), &world.budget, 1001, 1)).is_none());
    ok(tx.commit());
    assert!(ok(listed(&world.whole(1002), world.rel)).len() == world.rows.len());
    let anew = world.first();
    ok(compare(world.rel, world.index, &anew.live, &anew.whole, &mut world.dice));
}

/// Reads that begin and end at bounds: many equal keys at them, NULLs at
/// either end, falling columns and bounds beyond both ends. An image, a
/// snapshot of the store, both below private changes, the files and a
/// temporary index give what a search through all pairs gives.
#[test]
fn bounds_from_either_end() {
    for form in 0..8usize {
        let column = |desc: bool, nulls_first: bool| btree::Column { ty: types::Type::Int4, desc, nulls_first, short: false };
        let spec = || btree::Spec { name: "ends".to_string(), unique: false,
            columns: vec![column(form & 1 != 0, form & 2 != 0), column(form & 4 != 0, form & 1 != 0)] };
        let mut dice = Dice(0x9e37_79b9 + form as u64);
        let number = |n: usize, none: usize| if n >= none { Value::Null } else { Value::Int4(n as i32) };
        // Key 3 alone takes more than one leaf, and 7 to 9 aren't there.
        let mut rows: Vec<(Vec<Value>, Tid)> = (0..6000u32).map(|i| {
            let a = if dice.next(3) == 0 { 3 } else { dice.next(24) };
            (vec![number(if (7..10).contains(&a) { 12 } else { a }, 21), number(dice.next(9), 7)], (i + 1, 0))
        }).collect();
        rows.sort_by_key(|(row, tid)| (ok(spec().key(row)), *tid));
        let db = ok(Store::open(&scratch(&format!("ends{form}")), Options { frames: 256, segment_size: 1 << 22, checkpoint_bytes: 0,
            synchronous_commit: true, packed: crate::Keep::Auto }));
        let mut tx = ok(db.begin());
        let index = ok(tx.build_index(spec(), &rows));
        ok(tx.commit());
        let begin = || { let mut tx = ok(db.begin()); ok(tx.open_index(index, spec())); tx.statement(1, 1 << 16); tx };
        let (some, all) = (Budget::new(1 << 26), Budget::new(1 << 28));
        let mut tx = begin();
        let Some(live) = ok(tx.prepare_first_live(&some, 1, 1)) else { panic!("no snapshot"); };
        ok(tx.commit());
        let mut tx = begin();
        let Some(whole) = ok(tx.prepare_image(None, &all, 1, 1)) else { panic!("no image"); };
        ok(tx.commit());
        assert!(live.is_live() && !whole.is_live());
        let mut temporary = crate::Temporary::default();
        let keys = |rows: &[(Vec<Value>, Tid)]| {
            let mut keys: Vec<(Vec<u8>, Tid)> = rows.iter().map(|(row, tid)| (ok(spec().key(row)), *tid)).collect();
            keys.sort();
            keys
        };
        let kept = ok(temporary.build(spec(), crate::Keys::new(keys(&rows))));
        let stored = begin();
        for changed in [false, true] {
            let (mut live, mut whole) = (live.clone(), whole.clone());
            if changed {
                // Own changes, most of them at keys that are bounds below.
                let mut edits = Vec::new();
                for i in 0..400u32 {
                    let place = dice.next(rows.len());
                    if i % 2 == 0 {
                        let (row, tid) = rows.swap_remove(place);
                        assert!(ok(temporary.pair(kept, &row, tid, false)));
                        edits.push((1, Edit::Pair(index, ok(spec().key(&row)), tid, false)));
                    } else {
                        let row = vec![number([3, 8, 0, 20, 22][dice.next(5)], 21), number(dice.next(9), 7)];
                        let tid = (10_000 + i, 0);
                        assert!(ok(temporary.pair(kept, &row, tid, true)));
                        edits.push((1, Edit::Pair(index, ok(spec().key(&row)), tid, true)));
                        rows.push((row, tid));
                    }
                }
                live = ok(live.fork(&live.private_meter()));
                ok(live.stage_all(&edits, usize::MAX));
                whole = ok(whole.fork(&whole.private_meter()));
                ok(whole.stage_all(&edits, usize::MAX));
            }
            let sorted = keys(&rows);
            let mut met = 0;
            for _ in 0..400 {
                // One column, both or none; -1 and 40 are beyond all keys.
                let mut edge = || -> (usize, Vec<Value>) {
                    let first = [Value::Int4(-1), Value::Int4(0), Value::Int4(3), Value::Int4(3), Value::Int4(8), Value::Int4(20),
                        Value::Int4(40), Value::Null][dice.next(8)].clone();
                    let second = number(dice.next(9), 7);
                    (dice.next(5), if dice.next(2) == 0 { vec![first] } else { vec![first, second] })
                };
                let (low, high) = (edge(), edge());
                let (lo, hi) = (as_bound(&low), as_bound(&high));
                let (a, b) = (ok(btree::encode(&spec().columns, &low.1)), ok(btree::encode(&spec().columns, &high.1)));
                let mut right: Vec<(Vec<u8>, Tid)> = sorted.iter().filter(|(k, _)| {
                    let above = match lo { Bound::Unbounded => true, Bound::Included(_) => *k >= a, Bound::Excluded(_) => *k > a && !k.starts_with(&a) };
                    let below = match hi { Bound::Unbounded => true, Bound::Included(_) => *k < b || k.starts_with(&b), Bound::Excluded(_) => *k < b };
                    above && below
                }).cloned().collect();
                if !right.is_empty() { met += 1; }
                let most = if dice.next(2) == 0 { 1 + dice.next(5) } else { usize::MAX };
                for dir in [Direction::Forward, Direction::Backward] {
                    let wanted: Vec<_> = right.iter().take(most).cloned().collect();
                    let mut found = Vec::new();
                    let mut take = |key: &[u8], tid: Tid| { found.push((key.to_vec(), tid)); Ok(found.len() < most) };
                    ok(live.range(index, lo, hi, dir, &mut take));
                    assert!(found == wanted);
                    found.clear();
                    let mut take = |key: &[u8], tid: Tid| { found.push((key.to_vec(), tid)); Ok(found.len() < most) };
                    ok(whole.range(index, lo, hi, dir, &mut take));
                    assert!(found == wanted);
                    found.clear();
                    let mut take = |key: &[u8], tid: Tid| { found.push((key.to_vec(), tid)); Ok(found.len() < most) };
                    ok(temporary.range(kept, lo, hi, dir, &mut take));
                    assert!(found == wanted);
                    if !changed {
                        found.clear();
                        let mut take = |key: &[u8], tid: Tid| { found.push((key.to_vec(), tid)); Ok(found.len() < most) };
                        ok(stored.range(index, lo, hi, dir, &mut take));
                        assert!(found == wanted);
                    }
                    right.reverse();
                }
            }
            assert!(met > 100);
        }
    }
}

fn as_bound(edge: &(usize, Vec<Value>)) -> Bound<'_> {
    match edge.0 { 0 => Bound::Unbounded, 1 | 2 => Bound::Included(&edge.1), _ => Bound::Excluded(&edge.1) }
}
