use super::*;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use storage::{page, BufferPool, DataFiles, Page, WalFlush, PAGE_SIZE};
use types::{Decimal, Type, Value};
use Bound::{Included, Excluded, Unbounded};
use Direction::{Forward, Backward};
use InsertResult::{Inserted, AlreadyPresent, Conflict};

type Record = (u32, u32, Vec<u8>);

struct Log(Mutex<Vec<Record>>);

impl Log {
    fn append(&self, rel: u32, n: u32, op: &BtreeOp) -> Result<u64, SqlError> {
        let mut bytes = Vec::new();
        op.encode(&mut bytes);
        let mut records = self.0.lock().map_err(|_| internal())?;
        records.push((rel, n, bytes));
        Ok(records.len() as u64)
    }
}

/// Logs the pages of a new tree with a function like `Log::append`.
struct Each<'a>(&'a mut Append<'a>);

impl NewPages for Each<'_> {
    fn append(&mut self, rel: u32, n: u32, op: &BtreeOp) -> Result<u64, SqlError> { (self.0)(rel, n, op) }

    fn leaves(&mut self, rel: u32, leaves: &[Leaf<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError> {
        let mut pages = Vec::new();
        for leaf in leaves {
            let page = leaf.page()?;
            let op = BtreeOp::InitLeaf(page.clone());
            let mut bytes = Vec::new();
            op.encode(&mut bytes);
            assert!(bytes.starts_with(LEAF) && bytes.get(LEAF.len()..) == Some(page.as_slice()));
            let lsn = (self.0)(rel, leaf.block(), &op)?;
            pages.push((page, lsn));
        }
        Ok(pages)
    }
}

impl WalFlush for Log {
    fn flush_to(&self, lsn: u64) -> Result<(), SqlError> {
        assert!(lsn > 0 && lsn <= self.0.lock().unwrap().len() as u64);
        Ok(())
    }
}

fn spec(ty: Type, unique: bool) -> Spec {
    Spec {
        name: "test_idx".to_string(), columns: vec![Column::new(ty, false)], unique,
    }
}

fn pool(name: &str, frames: usize, log: Arc<Log>) -> Arc<BufferPool> {
    let dir = std::env::var("TEST_TMPDIR").unwrap();
    assert!(!dir.is_empty());
    let path = format!("{}/{}", dir, name);
    let files = Arc::new(DataFiles::open(&path).unwrap());
    Arc::new(BufferPool::new(files, frames, log).unwrap())
}

fn start(name: &str, frames: usize, s: Spec) -> (Btree, Arc<Log>) {
    let log = Arc::new(Log(Mutex::new(Vec::new())));
    let tree = Btree::create(pool(name, frames, log.clone()), 1, s).unwrap();
    (tree, log)
}

fn random(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    *seed ^ (*seed >> 31)
}

fn value(ty: Type, seed: &mut u64) -> Value {
    let n = random(seed);
    if n % 8 == 0 {
        return Value::Null;
    }
    match ty {
        Type::Bool => Value::Bool(n & 1 == 1),
        Type::Int4 => Value::Int4(n as i32),
        Type::Int8 => Value::Int8(n as i64),
        Type::Float8 => Value::Float8(match n % 13 {
            0 => f64::NAN,
            1 => -f64::NAN,
            2 => -0.0,
            3 => 0.0,
            4 => f64::INFINITY,
            5 => f64::NEG_INFINITY,
            _ => f64::from_bits(n),
        }),
        Type::Numeric => Value::Numeric(Decimal {
            mantissa: (n as i64 % 1000000000) as i128, scale: (random(seed) % 17) as u32,
        }),
        _ => {
            let mut s = String::new();
            for _ in 0..n % 10 {
                s.push(match random(seed) % 5 {
                    0 => '\0', 1 => 'a', 2 => 'b', 3 => 'é', _ => '中',
                });
            }
            Value::Text(s)
        }
    }
}

/// A direct SQL comparison independent of the encoded representation.
fn compare(c: Column, a: &Value, b: &Value) -> Ordering {
    if a.is_null() || b.is_null() {
        let ord = a.is_null().cmp(&b.is_null());
        return if c.nulls_first { ord.reverse() } else { ord };
    }
    let ord = match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Int4(x), Value::Int4(y)) => x.cmp(y),
        (Value::Int8(x), Value::Int8(y)) => x.cmp(y),
        (Value::Text(x), Value::Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Float8(x), Value::Float8(y)) => {
            if x.is_nan() || y.is_nan() { x.is_nan().cmp(&y.is_nan()) }
            else if x < y { Ordering::Less }
            else if x > y { Ordering::Greater }
            else { Ordering::Equal }
        }
        (Value::Number(x), Value::Number(y)) => x.cmp(y),
        _ => panic!("unmatched types"),
    };
    if c.desc { ord.reverse() } else { ord }
}

#[test]
fn ordering_properties() {
    let mut seed = 121;
    for ty in [Type::Bool, Type::Int4, Type::Int8, Type::Float8, Type::Numeric, Type::Text, Type::Varchar] {
        for desc in [false, true] {
            for nulls_first in [false, true] {
                let col = Column { ty, desc, nulls_first, short: false };
                for _ in 0..1000 {
                    let a = value(ty, &mut seed);
                    let b = value(ty, &mut seed);
                    let ord = compare(col, &a, &b);
                    let left = encode(&[col], &[a]).unwrap();
                    let right = encode(&[col], &[b]).unwrap();
                    assert!(left.cmp(&right) == ord);
                }
            }
        }
    }
    let cols = [Column::new(Type::Numeric, false)];
    for n in [-1234, 0, 5678] {
        let a = Value::Numeric(Decimal { mantissa: n, scale: 2 });
        let b = Value::Numeric(Decimal { mantissa: n * 100, scale: 4 });
        assert!(encode(&cols, &[a]) == encode(&cols, &[b]));
    }
    let min = Value::Numeric(Decimal { mantissa: i128::MIN, scale: 0 });
    assert!(encode(&cols, &[min]).is_ok());
}

fn scan(tree: &Btree, lo: Bound<'_>, hi: Bound<'_>, d: Direction) -> Vec<Tid> {
    let mut out = Vec::new();
    tree.range(lo, hi, d, |_, tid| {
        out.push(tid);
        Ok(true)
    }).unwrap();
    out
}

#[test]
fn random_model() {
    let (tree, log) = start("model", 64, spec(Type::Int4, false));
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let mut seed = 439;
    let mut model = BTreeMap::new();
    for _ in 0..20 {
        for _ in 0..5000 {
            let k = (random(&mut seed) % 12000) as i32 - 6000;
            let tid = (k as u32, 4);
            let key = [Value::Int4(k)];
            if random(&mut seed) % 10 < 6 {
                let was = model.insert(k, tid);
                let result = tree.insert(&key, tid, &mut append).unwrap();
                assert!(result == if was.is_some() { AlreadyPresent } else { Inserted });
            } else {
                assert!(tree.delete(&key, tid, &mut append).unwrap() == model.remove(&k).is_some());
            }
        }
        tree.check().unwrap();
        let lower = (random(&mut seed) % 6000) as i32 - 6000;
        let upper = (random(&mut seed) % 6000) as i32;
        let a = [Value::Int4(lower)];
        let b = [Value::Int4(upper)];
        for lo in [Unbounded, Included(&a), Excluded(&a)] {
            for hi in [Unbounded, Included(&b), Excluded(&b)] {
                let mut expected = Vec::new();
                for (&k, &tid) in &model {
                    let above = match lo {
                        Unbounded => true, Included(_) => k >= lower, Excluded(_) => k > lower,
                    };
                    let below = match hi {
                        Unbounded => true, Included(_) => k <= upper, Excluded(_) => k < upper,
                    };
                    if above && below {
                        expected.push(tid);
                    }
                }
                assert!(scan(&tree, lo, hi, Forward) == expected);
                expected.reverse();
                assert!(scan(&tree, lo, hi, Backward) == expected);
            }
        }
    }
}

#[test]
fn versions_nulls_and_limits() {
    let (tree, log) = start("unique", 8, spec(Type::Text, true));
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let key = [Value::Text("row".to_string())];
    let a = (1, 0);
    let b = (2, 0);
    assert!(tree.insert(&key, a, &mut append) == Ok(Inserted));
    assert!(tree.insert(&key, b, &mut append) == Ok(Conflict(vec![a])));
    assert!(tree.force(&key, b, &mut append) == Ok(Inserted));
    assert!(tree.insert(&key, (3, 0), &mut append) == Ok(Conflict(vec![a, b])));
    assert!(tree.delete(&key, a, &mut append) == Ok(true));
    assert!(tree.lookup(&key) == Ok(vec![b]));
    for tid in [a, b] {
        assert!(tree.insert(&[Value::Null], tid, &mut append) == Ok(Inserted));
    }
    assert!(tree.lookup(&[Value::Null]) == Ok(vec![a, b]));
    let big = [Value::Text("x".repeat(2692))];
    let error = tree.insert(&big, a, &mut append).err().unwrap();
    assert!(error.code == "54000" && error.message.contains("2701 exceeds btree version 4 maximum 2700"));
    assert!(tree.insert(&key, (3, 0), &mut append) == Ok(Conflict(vec![b])));
    tree.check().unwrap();
}

#[test]
fn duplicate_spans_siblings_and_prefixes() {
    let mut s = spec(Type::Int4, false);
    s.columns.push(Column::new(Type::Int4, true));
    let (tree, log) = start("prefix", 8, s);
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let mut middle = Vec::new();
    for i in 0..3 {
        for j in 0..3 {
            for n in 0..600 {
                let tid = ((i * 3 + j) as u32, n);
                let key = [Value::Int4(i), Value::Int4(j)];
                assert!(tree.insert(&key, tid, &mut append) == Ok(Inserted));
                if i == 1 && j == 1 {
                    middle.push(tid);
                }
            }
        }
    }
    let key = [Value::Int4(1), Value::Int4(1)];
    assert!(tree.lookup(&key) == Ok(middle.clone()));
    let prefix = [Value::Int4(1)];
    let all = scan(&tree, Included(&prefix), Included(&prefix), Forward);
    assert!(all.len() == 1800 && all.first() == Some(&(5, 0)) && all.last() == Some(&(3, 599)));
    assert!(scan(&tree, Excluded(&prefix), Unbounded, Backward).len() == 1800);
    assert!(scan(&tree, Unbounded, Excluded(&prefix), Forward).len() == 1800);
    for tid in middle {
        assert!(tree.delete(&key, tid, &mut append) == Ok(true));
    }
    assert!(tree.lookup(&key) == Ok(vec![]));
    tree.check().unwrap();
}

fn wide(i: u32) -> Vec<Value> {
    vec![Value::Text(format!("{}{:06}", "p".repeat(2400), i))]
}

/// Long common prefixes keep even truncated separators wide. The path
/// eventually exceeds the eight-frame pool, forcing repeated dirty eviction.
#[test]
fn tiny_pool_deep_splits() {
    let (tree, log) = start("deep", 8, spec(Type::Text, false));
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    for i in 0..1200 {
        assert!(tree.insert(&wide(i), (i, 0), &mut append) == Ok(Inserted));
    }
    assert!(tree.meta().unwrap().height > 8);
    tree.check().unwrap();
    for i in 0..1200 {
        assert!(tree.lookup(&wide(i)) == Ok(vec![(i, 0)]));
    }
    let mut tids: Vec<Tid> = (0..1200).map(|i| (i, 0)).collect();
    tids.reverse();
    assert!(scan(&tree, Unbounded, Unbounded, Backward) == tids);
}

fn replay(records: &[Record], pages: &mut BTreeMap<u32, Box<Page>>) {
    for (i, (rel, n, bytes)) in records.iter().enumerate() {
        assert!(*rel == 1);
        let op = BtreeOp::decode(bytes).unwrap();
        let mut encoded = Vec::new();
        op.encode(&mut encoded);
        assert!(encoded == *bytes);
        let p = pages.entry(*n).or_insert_with(|| Box::new([0; PAGE_SIZE]));
        // Both ways, also of what doesn't fit the page any more.
        let mut short = p.clone();
        redo(&mut short, bytes, i as u64 + 1).unwrap();
        apply(p, &op, i as u64 + 1).unwrap();
        assert!(short == *p && is_image(bytes) == op.is_image());
        let (mut long, mut short) = (p.clone(), p.clone());
        let same = apply(&mut long, &op, u64::MAX).is_ok();
        assert!(redo(&mut short, bytes, u64::MAX).is_ok() == same && short == long);
    }
}

#[test]
fn durable_replay_twice() {
    let s = spec(Type::Text, false);
    let (tree, log) = start("redo", 8, s.clone());
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    for i in 0..100 {
        let n = (i * 37) % 100;
        assert!(tree.insert(&wide(n), (n, 0), &mut append) == Ok(Inserted));
    }
    let at = log.0.lock().unwrap().len() as u64;
    tree.pool.set_redo_lsn(at);
    tree.set_redo_lsn(at).unwrap();
    for n in 0..50 {
        assert!(tree.delete(&wide(n), (n, 0), &mut append) == Ok(true));
    }
    tree.check().unwrap();
    tree.pool.flush_all().unwrap();
    tree.pool.files().sync(1).unwrap();
    drop(tree);
    let p = pool("redo", 8, log.clone());
    p.files().open_relation(1).unwrap();
    let mut pages = BTreeMap::new();
    let records = log.0.lock().unwrap();
    let mut tags = std::collections::BTreeSet::new();
    for (_, _, bytes) in records.iter() {
        tags.insert(*bytes.first().unwrap());
        assert!(BtreeOp::decode(bytes.get(..bytes.len() - 1).unwrap()).is_err());
    }
    for tag in 32..=42 {
        assert!(tags.contains(&tag));
    }
    for _ in 0..2 {
        replay(&records, &mut pages);
        assert!(p.files().num_pages(1).unwrap() as usize == pages.len());
        for (&n, data) in &mut pages {
            page::set_checksum(data);
            assert!(*data == p.files().read_page(1, n).unwrap());
        }
    }
    drop(records);
    let reopened = Btree::open(p, 1, s).unwrap();
    assert!(scan(&reopened, Unbounded, Unbounded, Forward).len() == 50);
    reopened.check().unwrap();
}

fn restart(name: &str, records: &[Record]) -> (Btree, Arc<Log>) { restart_as(name, records, spec(Type::Text, false)) }

fn restart_as(name: &str, records: &[Record], s: Spec) -> (Btree, Arc<Log>) {
    let log = Arc::new(Log(Mutex::new(records.to_vec())));
    let p = pool(name, 8, log.clone());
    let files = p.files();
    files.create(1).unwrap();
    let mut pages = BTreeMap::new();
    replay(records, &mut pages);
    for (n, data) in pages {
        while files.num_pages(1).unwrap() <= n {
            files.extend(1).unwrap();
        }
        files.write_page(1, n, &data).unwrap();
    }
    (Btree::open(p, 1, s).unwrap(), log)
}

#[test]
fn interrupted_splits() {
    // Decreasing keys split the leftmost leaf with a live neighbor on the right.
    let (tree, log) = start("split", 8, spec(Type::Text, false));
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let mut covered = [false; 3];
    for i in (0..40).rev() {
        let start = log.0.lock().unwrap().len();
        assert!(tree.insert(&wide(i), (i, 0), &mut append) == Ok(Inserted));
        let records = log.0.lock().unwrap();
        for (j, (_, _, bytes)) in records.iter().enumerate().skip(start) {
            if let BtreeOp::BeginSplit(data) = BtreeOp::decode(bytes).unwrap() {
                let Some(node::Plan::Split(plan)) = node::Meta::read(&data).unwrap().pending else { panic!() };
                let kind = if plan.parent == 0 { 0 } else if plan.next > 0 { 1 } else { 2 };
                if *covered.get(kind).unwrap() {
                    continue;
                }
                *covered.get_mut(kind).unwrap() = true;
                // Crash just before publication, just after, and after each
                // individual step up to (but excluding) the completion marker.
                for end in j..records.len() {
                    let prefix = records.get(..end).unwrap();
                    let name = format!("crash_{}_{}", kind, end);
                    let (recovered, wal) = restart(&name, prefix);
                    let expected: Vec<Tid> = (i + 1..40).map(|n| (n, 0)).collect();
                    assert!(scan(&recovered, Unbounded, Unbounded, Forward) == expected);
                    let mut backward = expected.clone();
                    backward.reverse();
                    assert!(scan(&recovered, Unbounded, Unbounded, Backward) == backward);
                    for n in i + 1..40 {
                        assert!(recovered.lookup(&wide(n)) == Ok(vec![(n, 0)]));
                    }
                    recovered.check().unwrap();
                    assert!(recovered.insert(&wide(i), (i, 0), &mut |r, b, op| wal.append(r, b, op))
                        == Ok(Inserted));
                    assert!(recovered.meta().unwrap().pending.is_none());
                    recovered.check().unwrap();
                    if records.get(end).unwrap().2.first() == Some(&41) {
                        break;
                    }
                }
            }
        }
    }
    assert!(covered.iter().all(|v| *v));
    tree.check().unwrap();
}

#[test]
fn concurrent_disjoint_ranges() {
    let (tree, log) = start("workers", 16, spec(Type::Int4, false));
    let index = Arc::new(tree);
    let mut threads = Vec::new();
    for worker in 0..4 {
        let tree = index.clone();
        let wal = log.clone();
        threads.push(std::thread::Builder::new().stack_size(8 * 1024 * 1024).spawn(move || {
            for i in 0..1500 {
                let n = worker * 1500 + i;
                let key = [Value::Int4(n)];
                let result = tree.insert(&key, (n as u32, 0), &mut |r, b, op| wal.append(r, b, op));
                assert!(result == Ok(Inserted));
            }
        }).unwrap());
    }
    for worker in threads {
        worker.join().unwrap();
    }
    for n in 0..6000 {
        assert!(index.lookup(&[Value::Int4(n)]) == Ok(vec![(n as u32, 0)]));
    }
    index.check().unwrap();
}

#[test]
fn bottom_up_fill_and_contents() {
    let s = spec(Type::Int4, false);
    let (normal, log) = start("bulk", 8, s.clone());
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let mut entries = Vec::new();
    for i in 0..2500 {
        let key = vec![Value::Int4(i / 2)];
        let tid = (i as u32, 7);
        normal.insert(&key, tid, &mut append).unwrap();
        entries.push((key, tid));
    }
    normal.check().unwrap();
    for (rel, factor) in [(2, None), (3, Some(55))] {
        let bulk = Btree::create(normal.pool.clone(), rel, s.clone()).unwrap();
        bulk.bulk_build(&entries, factor, &mut Each(&mut append)).unwrap();
        bulk.check().unwrap();
        for (key, _) in &entries {
            assert!(bulk.lookup(key) == normal.lookup(key));
        }
        for d in [Forward, Backward] {
            let from = [Value::Int4(100)];
            let to = [Value::Int4(888)];
            assert!(scan(&bulk, Included(&from), Excluded(&to), d)
                == scan(&normal, Included(&from), Excluded(&to), d));
            assert!(scan(&bulk, Unbounded, Unbounded, d) == scan(&normal, Unbounded, Unbounded, d));
        }
        let target = node::CAPACITY * factor.unwrap_or(90) as usize / 100;
        let meta = bulk.meta().unwrap();
        for n in 1..bulk.pool.files().num_pages(rel).unwrap() {
            let leaf = bulk.read(&meta, n).unwrap();
            if leaf.level == 0 {
                assert!(leaf.used() <= target);
                if leaf.right != 0 {
                    assert!(leaf.used() + 13 > target);
                }
            }
        }
    }
    // The same from encoded keys.
    let keys: Vec<(Vec<u8>, Tid)> = entries.iter().map(|(key, tid)| (s.key(key).unwrap(), *tid)).collect();
    let bulk = Btree::create(normal.pool.clone(), 4, s.clone()).unwrap();
    bulk.rebuild(keys.iter().map(|(k, tid)| (k.as_slice(), *tid)), &mut Each(&mut append)).unwrap();
    bulk.check().unwrap();
    assert!(scan(&bulk, Unbounded, Unbounded, Forward) == scan(&normal, Unbounded, Unbounded, Forward));
    for (n, found) in [(-1, false), (0, true), (700, true), (1249, true), (1250, false)] {
        assert!(bulk.has(&s.key(&[Value::Int4(n)]).unwrap()).unwrap() == found);
    }
}

fn sweep(tree: &Btree, append: &mut Append<'_>) -> u32 {
    let mut freed = 0;
    let mut from: Option<Vec<u8>> = None;
    loop {
        let step = tree.sweep(from.as_deref(), u32::MAX, append).unwrap();
        freed += step.freed;
        if step.next.is_none() {
            return freed;
        }
        assert!(from < step.next);
        from = step.next;
    }
}

fn both_ways(tree: &Btree, expected: &[Tid]) {
    assert!(scan(tree, Unbounded, Unbounded, Forward) == expected);
    let mut backward = expected.to_vec();
    backward.reverse();
    assert!(scan(tree, Unbounded, Unbounded, Backward) == backward);
    tree.check().unwrap();
}

#[test]
fn emptied_pages_are_used_again() {
    // A queue: rows come in at the end and go from the front.
    let (tree, log) = start("queue", 8, spec(Type::Int4, true));
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let mut most = 0;
    for round in 0..12i32 {
        for i in 0..3000 {
            let n = round * 3000 + i;
            assert!(tree.insert(&[Value::Int4(n)], (n as u32, 0), &mut append) == Ok(Inserted));
        }
        if round > 0 {
            for i in 0..3000 {
                let n = (round - 1) * 3000 + i;
                assert!(tree.delete(&[Value::Int4(n)], (n as u32, 0), &mut append) == Ok(true));
            }
        }
        let freed = sweep(&tree, &mut append);
        assert!((freed > 3) == (round > 0));
        assert!(sweep(&tree, &mut append) == 0);
        let first = round * 3000;
        let expected: Vec<Tid> = (first..first + 3000).map(|n| (n as u32, 0)).collect();
        both_ways(&tree, &expected);
        let pages = tree.pool.files().num_pages(1).unwrap();
        if round == 2 {
            most = pages;
        }
        assert!(round < 3 || pages <= most + 1);
    }
    // Keys of a freed range go to the neighbour, and are still unique.
    assert!(tree.insert(&[Value::Int4(5)], (5, 0), &mut append) == Ok(Inserted));
    assert!(tree.insert(&[Value::Int4(5)], (6, 0), &mut append) == Ok(Conflict(vec![(5, 0)])));
    // An index that loses every row works on.
    assert!(tree.delete(&[Value::Int4(5)], (5, 0), &mut append) == Ok(true));
    for n in 33000..36000 {
        assert!(tree.delete(&[Value::Int4(n)], (n as u32, 0), &mut append) == Ok(true));
    }
    sweep(&tree, &mut append);
    both_ways(&tree, &[]);
    let before = tree.pool.files().num_pages(1).unwrap();
    for n in 0..3000 {
        assert!(tree.insert(&[Value::Int4(n)], (n as u32, 0), &mut append) == Ok(Inserted));
    }
    assert!(tree.pool.files().num_pages(1).unwrap() == before);
    both_ways(&tree, &(0..3000).map(|n| (n, 0)).collect::<Vec<Tid>>());
}

#[test]
fn interrupted_unlinks_and_reuse() {
    let (tree, log) = start("unlink", 8, spec(Type::Text, false));
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    for i in 0..60 {
        assert!(tree.insert(&wide(i), (i, 0), &mut append) == Ok(Inserted));
    }
    assert!(tree.meta().unwrap().height > 1);
    // Empty leaves in the middle, side by side, and at the right edge.
    for i in (0..20).chain(30..60) {
        assert!(tree.delete(&wide(i), (i, 0), &mut append) == Ok(true));
    }
    let start = log.0.lock().unwrap().len();
    assert!(sweep(&tree, &mut append) > 3);
    let swept = log.0.lock().unwrap().len();
    let left: Vec<Tid> = (20..30).map(|n| (n, 0)).collect();
    both_ways(&tree, &left);
    // Splits take the free pages.
    let pages = tree.pool.files().num_pages(1).unwrap();
    for i in 40..50 {
        assert!(tree.insert(&wide(i), (i, 0), &mut append) == Ok(Inserted));
    }
    assert!(tree.pool.files().num_pages(1).unwrap() == pages);
    let records = log.0.lock().unwrap().clone();
    let mut tags = std::collections::BTreeSet::new();
    for (_, _, bytes) in records.iter().skip(start) {
        tags.insert(*bytes.first().unwrap());
        assert!(BtreeOp::decode(bytes.get(..bytes.len() - 1).unwrap()).is_err());
    }
    for tag in 44..=47 {
        assert!(tags.contains(&tag));
    }
    let count = |end: usize| records.iter().take(end).skip(swept).filter(|r| r.2.first() == Some(&35)
        && matches!(BtreeOp::decode(&r.2), Ok(BtreeOp::Insert { child: 0, .. }))).count() as u32;
    for end in start..=records.len() {
        let (recovered, wal) = restart(&format!("unlink_{}", end), records.get(..end).unwrap());
        let mut expected = left.clone();
        expected.extend((40..40 + count(end)).map(|n| (n, 0)));
        // First as a reader meets it, with a plan that stands.
        both_ways(&recovered, &expected);
        let mut more = |r, b, op: &BtreeOp| wal.append(r, b, op);
        recovered.initialize(&mut more).unwrap();
        assert!(recovered.meta().unwrap().pending.is_none());
        both_ways(&recovered, &expected);
        sweep(&recovered, &mut more);
        for i in 60..80 {
            assert!(recovered.insert(&wide(i), (i, 0), &mut more) == Ok(Inserted));
        }
        expected.extend((60..80).map(|n| (n, 0)));
        both_ways(&recovered, &expected);
    }
}

#[test]
fn a_sweep_after_a_checkpoint_writes_whole_pages() {
    let (tree, log) = start("horizon", 8, spec(Type::Text, false));
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    for i in 0..40 {
        assert!(tree.insert(&wide(i), (i, 0), &mut append) == Ok(Inserted));
    }
    for i in 0..30 {
        assert!(tree.delete(&wide(i), (i, 0), &mut append) == Ok(true));
    }
    let at = log.0.lock().unwrap().len();
    tree.pool.set_redo_lsn(at as u64);
    tree.set_redo_lsn(at as u64).unwrap();
    let freed = sweep(&tree, &mut append);
    assert!(freed > 2);
    let records = log.0.lock().unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for (_, n, bytes) in records.iter().skip(at) {
        if seen.insert(*n) {
            assert!(BtreeOp::decode(bytes).unwrap().is_image());
        }
    }
}

#[test]
fn free_pages_change_the_metapage_only_while_there_are_any() {
    let mut meta = node::Meta { root: 3, height: 2, signature: vec![1], pending: None, free: 0, lsn: 0 };
    let old = meta.image().unwrap();
    meta.free = 7;
    let new = meta.image().unwrap();
    assert!(old != new && node::Meta::read(&new).unwrap().free == 7);
    let mut p = new.clone();
    apply(&mut p, &BtreeOp::SetFree { free: 0 }, 1).unwrap();
    assert!(p.get(8..) == old.get(8..));
    // The root is never free, nor a page twice in one plan.
    meta.free = 3;
    assert!(node::Meta::read(&meta.image().unwrap()).is_err());
    for (leaf, left, right, parent, free) in [(5, 4, 0, 5, 0), (5, 5, 0, 3, 0), (5, 4, 4, 3, 0), (5, 4, 6, 3, 5),
        (3, 4, 6, 2, 0), (0, 4, 6, 3, 0), (5, 0, 6, 3, 0)] {
        meta.free = free;
        meta.pending = Some(node::Plan::Unlink(node::Unlink { leaf, left, right, parent, slot: 0, free }));
        assert!(node::Meta::read(&meta.image().unwrap()).is_err());
    }
}

/// Runs do what single edits do, and their records give the same pages.
#[test]
fn runs_follow_the_model() { follow("runs", 0); }

/// So they do when several threads share them.
#[test]
fn shared_runs_follow_the_model() { follow("shared", 3); }

fn follow(name: &str, helpers: usize) {
    let s = spec(Type::Int4, false);
    let (tree, log) = start(name, 16, s.clone());
    let append = |r: u32, n: u32, op: &BtreeOp| log.append(r, n, op);
    let insert = |pairs: &[NewPair]| if helpers == 0 { tree.insert_run(pairs, &mut |r, n, op| append(r, n, op)) }
        else { tree.insert_run_by(pairs, helpers, &append) };
    let delete = |keys: &[&[u8]]| if helpers == 0 { tree.delete_run(keys, &mut |r, n, op| append(r, n, op)) }
        else { tree.delete_run_by(keys, helpers, &append) };
    let encoded = |k: i32| s.key(&[Value::Int4(k)]).unwrap();
    let mut seed = 77;
    let mut model = std::collections::BTreeSet::new();
    for round in 0..60 {
        if round == 30 {
            let at = log.0.lock().unwrap().len() as u64;
            tree.pool.set_redo_lsn(at);
            tree.set_redo_lsn(at).unwrap();
        }
        // Dense and sparse runs, over all keys or a few.
        let count = [3, 40, 700, 3000][random(&mut seed) as usize % 4];
        let width = [500, 200_000][random(&mut seed) as usize % 2];
        let mut keys = std::collections::BTreeSet::new();
        for _ in 0..count {
            keys.insert(((random(&mut seed) % width) as i32, (random(&mut seed) % 3) as u32));
        }
        if random(&mut seed) % 3 < 2 {
            let new: Vec<_> = keys.iter().filter(|k| !model.contains(*k)).copied().collect();
            let pairs: Vec<NewPair> = new.iter().map(|k| NewPair::new(encoded(k.0), (k.1, 7), false)).collect();
            assert!(insert(&pairs) == Ok(true));
            if let Some(p) = pairs.last() {
                assert!(insert(std::slice::from_ref(p)) == Ok(false));
            }
            model.extend(new);
        } else {
            let gone: Vec<NewPair> = keys.iter().map(|k| NewPair::new(encoded(k.0), (k.1, 7), false)).collect();
            let gone: Vec<&[u8]> = gone.iter().map(|p| p.bytes()).collect();
            let known = keys.iter().filter(|k| model.contains(*k)).count();
            assert!(delete(&gone) == Ok(known));
            for k in &keys { model.remove(k); }
        }
        tree.check().unwrap();
        let mut found = Vec::new();
        tree.range(Unbounded, Unbounded, Forward, |key, tid| { found.push((key.to_vec(), tid)); Ok(true) }).unwrap();
        assert!(found.len() == model.len());
        assert!(found.iter().zip(&model).all(|(f, m)| f.0 == encoded(m.0) && f.1 == (m.1, 7)));
    }
    let records = log.0.lock().unwrap();
    let mut pages = BTreeMap::new();
    replay(&records, &mut pages);
    tree.pool.flush_all().unwrap();
    for (n, data) in &mut pages {
        page::set_checksum(data);
        assert!(*data == tree.pool.files().read_page(1, *n).unwrap());
    }
}

/// `lacks` says of many keys what `has` says of each.
#[test]
fn many_keys_are_looked_up_at_once() {
    let s = spec(Type::Int4, false);
    let (tree, log) = start("lacks", 16, s.clone());
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let encoded = |k: i32| s.key(&[Value::Int4(k)]).unwrap();
    assert!(tree.lacks(&[encoded(1), encoded(2)]) == Ok(true));
    // Every third key, some of them several times and across leaves.
    for k in (0..9000).step_by(3) {
        for tid in 0..if k % 900 == 0 { 700 } else { 1 } { tree.insert(&[Value::Int4(k)], (tid, 1), &mut append).unwrap(); }
    }
    let free: Vec<Vec<u8>> = (-50..9100).filter(|k| k % 3 != 0 || *k < 0 || *k >= 9000).map(encoded).collect();
    assert!(tree.lacks::<Vec<u8>>(&[]) == Ok(true));
    assert!(tree.lacks(&free) == Ok(true));
    for k in (0..9000).step_by(3) {
        assert!(tree.has(&encoded(k)) == Ok(true) && tree.lacks(&[encoded(k)]) == Ok(false));
    }
    // One that is there, among many that aren't.
    for k in [0, 3, 900, 4500, 8100, 8997] {
        let mut keys = free.clone();
        let at = keys.partition_point(|f| *f < encoded(k));
        keys.insert(at, encoded(k));
        assert!(tree.lacks(&keys) == Ok(false));
        assert!(tree.lacks(keys.get(at..).unwrap()) == Ok(false));
        assert!(tree.lacks(keys.get(..at).unwrap()) == Ok(true));
    }
}

/// Keys that arrive in order leave full leaves behind, singly or in runs.
#[test]
fn rising_keys_fill_leaves() {
    for run in [1, 5000] {
        let s = spec(Type::Int4, true);
        let (tree, log) = start(&format!("rising{}", run), 16, s.clone());
        let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
        let pairs: Vec<NewPair> = (0..20_000)
            .map(|k| NewPair::new(s.key(&[Value::Int4(k)]).unwrap(), (k as u32, 1), true)).collect();
        for part in pairs.chunks(run) { assert!(tree.insert_run(part, &mut append) == Ok(true)); }
        tree.check().unwrap();
        let size: usize = pairs.iter().map(|p| p.bytes().len() + 2).sum();
        let pages = tree.pool.files().num_pages(1).unwrap() as usize;
        assert!(pages * PAGE_SIZE * 8 / 10 < size + 4 * PAGE_SIZE);
    }
}

/// A long run between two keys of a full tree leaves pages behind that are
/// two thirds full at least.
#[test]
fn runs_between_keys_fill_leaves() {
    let s = spec(Type::Int4, true);
    let (tree, log) = start("between", 16, s.clone());
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let pair = |k: i32| NewPair::new(s.key(&[Value::Int4(k)]).unwrap(), (k as u32, 1), true);
    let old: Vec<NewPair> = (0..5000).map(|k| pair(k * 20_000)).collect();
    assert!(tree.insert_run(&old, &mut append) == Ok(true));
    let before = tree.pool.files().num_pages(1).unwrap() as usize;
    let new: Vec<NewPair> = (1..19_000).map(|k| pair(k + 40_000_000)).collect();
    for part in new.chunks(5000) { assert!(tree.insert_run(part, &mut append) == Ok(true)); }
    tree.check().unwrap();
    let size: usize = new.iter().map(|p| p.bytes().len() + 2).sum();
    let pages = tree.pool.files().num_pages(1).unwrap() as usize - before;
    assert!(pages * PAGE_SIZE * 2 / 3 < size + 4 * PAGE_SIZE);
}

/// `fill` puts new pairs and those of a small tree into one new tree, and the
/// old one's blocks are used again. What it can't add changes nothing.
#[test]
fn small_trees_are_filled_as_a_whole() {
    for count in [0, 1, 200, 3000] {
        let s = spec(Type::Int4, true);
        let (tree, log) = start(&format!("small{}", count), 16, s.clone());
        let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
        let pair = |k: i32, n: u32| NewPair::new(s.key(&[Value::Int4(k)]).unwrap(), (n, 1), true);
        let old: Vec<NewPair> = (0..count).map(|k| pair(k * 6, 1)).collect();
        assert!(tree.insert_run(&old, &mut append) == Ok(true));
        if count > 0 { assert!(tree.room_to_fill(count as usize - 1).unwrap().is_none()); }
        let (_, there) = tree.room_to_fill(3000).unwrap().unwrap();
        assert!(there.iter().map(|p| p.bytes()).eq(old.iter().map(|p| p.bytes())));
        let mut new: Vec<NewPair> = (0..10_000).map(|k| pair(k * 2 + 1, 2)).collect();
        if count > 0 {
            for n in [0, 2] {
                let clash = [pair(0, n)];
                let records = log.0.lock().unwrap().len();
                assert!(tree.fill(&clash, 3000, &mut Each(&mut append)) == Ok(false));
                assert!(log.0.lock().unwrap().len() == records);
            }
        }
        let blocks = tree.pool.files().num_pages(1).unwrap().max(1) - 1;
        assert!(tree.fill(&new, 3000, &mut Each(&mut append)) == Ok(true));
        tree.check().unwrap();
        let mut free = 0;
        let mut next = tree.meta().unwrap().free;
        while next != 0 {
            free += 1;
            let g = tree.pool.pin_read(1, next).unwrap();
            next = node::next_free(g.page().unwrap()).unwrap();
        }
        assert!(free == blocks);
        new.extend(old);
        new.sort_by(|a, b| a.bytes().cmp(b.bytes()));
        let mut found = Vec::new();
        tree.range(Unbounded, Unbounded, Forward, |key, tid| { found.push((key.to_vec(), tid)); Ok(true) }).unwrap();
        assert!(found.len() == new.len());
        assert!(found.iter().zip(&new).all(|(f, p)| p.parts() == Ok((f.0.as_slice(), f.1))));
        let more: Vec<NewPair> = (50_000..60_000).map(|k| pair(k, 3)).collect();
        assert!(tree.insert_run(&more, &mut append) == Ok(true));
        assert!(tree.meta().unwrap().free == 0);
        tree.check().unwrap();
        let mut pages = BTreeMap::new();
        replay(&log.0.lock().unwrap(), &mut pages);
        tree.pool.flush_all().unwrap();
        for (n, data) in &mut pages {
            page::set_checksum(data);
            assert!(*data == tree.pool.files().read_page(1, *n).unwrap());
        }
    }
}

/// Uniqueness holds in a run, against older pairs, and across leaves.
#[test]
fn runs_keep_keys_unique() {
    let s = spec(Type::Text, true);
    let (tree, log) = start("alone", 16, s.clone());
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let pair = |i: u32, n: u32| NewPair::new(s.key(&wide(i)).unwrap(), (n, 0), true);
    let all: Vec<NewPair> = (0..60).map(|i| pair(i * 2, 50)).collect();
    assert!(tree.insert_run(&all, &mut append) == Ok(true));
    for i in 0..60 {
        for n in [1, 99] {
            assert!(tree.insert_run(&[pair(i * 2, n)], &mut append) == Ok(false));
        }
    }
    assert!(tree.insert_run(&[pair(1, 1), pair(1, 2)], &mut append) == Ok(false));
    let null = |n: u32| NewPair::new(s.key(&[Value::Null]).unwrap(), (n, 0), false);
    assert!(tree.insert_run(&[null(1), null(2)], &mut append) == Ok(true));
    tree.check().unwrap();
}

/// Several threads find the one pair that may not be there, wherever it is.
#[test]
fn shared_runs_keep_keys_unique() {
    let s = spec(Type::Text, true);
    let (tree, log) = start("shared_alone", 16, s.clone());
    let append = |r: u32, n: u32, op: &BtreeOp| log.append(r, n, op);
    let pair = |i: u32, n: u32| NewPair::new(s.key(&wide(i)).unwrap(), (n, 0), true);
    let sorted = |mut all: Vec<NewPair>| { all.sort_by(|a, b| a.bytes().cmp(b.bytes())); all };
    let old = sorted((0..3000).map(|i| pair(i * 2, 50)).collect());
    assert!(tree.insert_run_by(&old, 3, &append) == Ok(true));
    tree.check().unwrap();
    for (round, twin) in [0u32, 1, 700, 1499, 2998, 2999].into_iter().enumerate() {
        for n in [1, 99] {
            // New keys between the old ones, and one that is there already.
            let from = round as u32 * 6000 + 10_000;
            let mut new: Vec<NewPair> = (0..1200).map(|i| pair(from + i, 50)).collect();
            new.push(pair(twin * 2, n));
            assert!(tree.insert_run_by(&sorted(new), 3, &append) == Ok(false));
            tree.check().unwrap();
            let mut gone: Vec<NewPair> = (0..1200).map(|i| pair(from + i, 50)).collect();
            gone = sorted(gone);
            let gone: Vec<&[u8]> = gone.iter().map(|p| p.bytes()).collect();
            tree.delete_run_by(&gone, 3, &append).unwrap();
        }
    }
    let mut count = 0;
    tree.range(Unbounded, Unbounded, Forward, |_, _| { count += 1; Ok(true) }).unwrap();
    assert!(count == old.len());
}

/// An edit of the stored bytes gives the page that redo gives.
#[test]
fn edits_match_redo() {
    let mut seed = 91;
    let mut page = node::Node { level: 0, left: 7, right: 9, first: 0, items: Vec::new() }.image().unwrap();
    let mut inserted = 0;
    for round in 0..4000u32 {
        let n = random(&mut seed) % 600;
        // Of different lengths, and some the beginning of others.
        let key = vec![(n % 5) as u8 + 1; 7 + (n / 5) as usize % 90];
        let raw = raw::Raw::leaf(&page).unwrap();
        let place = raw.find(Some(&key), false).unwrap();
        let node = node::Node::read(&page).unwrap();
        assert!(place.slot == node.items.iter().take_while(|i| i.key < key).count());
        assert!(place.found() == node.items.iter().any(|i| i.key == key));
        assert!(raw.find(Some(&key), true).unwrap().slot == node.items.iter().take_while(|i| i.key <= key).count());
        let (data, op) = if place.found() {
            (raw.without(&place).unwrap(), BtreeOp::Delete { slot: place.slot as u16 })
        } else if raw.fits(&key) {
            inserted += 1;
            (raw.with(&place, &key).unwrap(), BtreeOp::Insert { slot: place.slot as u16, key: key.clone(), child: 0 })
        } else {
            assert!(node.used() + key.len() + 2 > node::CAPACITY && raw.with(&place, &key).is_err());
            continue;
        };
        assert!(op.stage(&page).unwrap() == data, "{}", round);
        let copy = raw::Leaf::read(&data).unwrap();
        let node = node::Node::read(&data).unwrap();
        assert!(copy.len() == node.items.len() && copy.left == 7 && copy.right == 9);
        assert!(node.items.iter().enumerate().all(|(i, item)| copy.key(i).unwrap() == item.key.as_slice()));
        assert!(copy.below(&key).unwrap() == node.items.iter().take_while(|i| i.key < key).count());
        page = data;
    }
    assert!(inserted > 500);
}

/// A look into an inner page finds the child that its keys lead to, at each
/// key, before it and behind it.
#[test]
fn inner_pages_lead_on() {
    for count in [0u8, 1, 2, 3, 90] {
        let mut node = node::Node { level: 1, left: 0, right: 0, first: 1000, items: Vec::new() };
        for i in 0..count {
            node.items.push(node::Item { key: vec![i * 2 + 1; 1 + i as usize % 4], child: 1 + i as u32 });
        }
        let page = node.image().unwrap();
        let raw = raw::Raw::read(&page).unwrap();
        for b in 0..=u8::MAX {
            for key in [vec![b], vec![b; 4]] {
                for past in [false, true] {
                    let slot = node.items.iter().take_while(|i| i.key < key || (past && i.key == key)).count();
                    let place = raw.find(Some(&key), past).unwrap();
                    assert!(place.slot == slot && place.child == node.child(slot).unwrap());
                    assert!(place.found() == (!past && node.items.iter().any(|i| i.key == key)));
                }
            }
        }
        let end = raw.find(None, false).unwrap();
        assert!(end.slot == count as usize && end.child == node.child(count as usize).unwrap() && !end.found());
    }
}

/// Parts of an index follow each other from key to key, whatever was changed
/// between them. With the changes made to them again they hold what it holds.
#[test]
fn parts_beside_changes() {
    for (i, most) in [1usize, 3, 64].into_iter().enumerate() {
        for busy in [false, true] {
            let (tree, log) = start(&format!("parts{}{}", i, busy), 8, spec(Type::Text, false));
            let tree = Arc::new(tree);
            assert!(Part::read(&tree, Vec::new(), most).unwrap().is_none());
            let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
            let mut seed = 17 + most as u64;
            for i in 0..700 { tree.insert(&wide(i * 2), (i, 1), &mut append).unwrap(); }
            for i in 0..700 { if i % 7 == 0 { tree.insert(&wide(i * 2), (i, 0), &mut append).unwrap(); } }
            let mut found = std::collections::BTreeSet::new();
            let mut changes = Vec::new();
            let mut low = Some(Vec::new());
            let mut parts = 0;
            while let Some(from) = low {
                let part = Part::read(&tree, from, most).unwrap().unwrap();
                low = part.next();
                parts += 1;
                part.pairs(|key, tid| { assert!(found.insert((key.to_vec(), tid))); Ok(()) }).unwrap();
                for _ in 0..if busy { 3 } else { 0 } {
                    let n = (random(&mut seed) % 1400) as u32;
                    let (key, tid) = (wide(n), (n / 2, if n % 2 == 0 { 1 } else { 5 }));
                    let there = tree.lookup(&key).unwrap().contains(&tid);
                    if there { assert!(tree.delete(&key, tid, &mut append).unwrap()); }
                    else { tree.insert(&key, tid, &mut append).unwrap(); }
                    changes.push(((tree.specification().key(&key).unwrap(), tid), !there));
                }
            }
            assert!(parts > if most == 64 { 3 } else { 50 });
            for (pair, add) in changes { if add { found.insert(pair); } else { found.remove(&pair); } }
            let mut held = Vec::new();
            tree.range_isolated(Unbounded, Unbounded, Forward, |key, tid| { held.push((key.to_vec(), tid)); Ok(true) }).unwrap();
            assert!(held.len() > 600 && found.into_iter().collect::<Vec<_>>() == held);
        }
    }
}

/// Pairs in the form of a `Strip`: its bytes and where each begins.
fn stored(spec: &Spec, pairs: &[(Vec<Value>, Tid)]) -> (Vec<u8>, Vec<u32>) {
    let (mut bytes, mut starts) = (vec![9; 5], Vec::new());
    for (key, tid) in pairs {
        starts.push(bytes.len() as u32);
        let key = spec.key(key).unwrap();
        bytes.extend_from_slice(&(key.len() as u16 + 6).to_le_bytes());
        bytes.extend_from_slice(&key);
        bytes.extend_from_slice(&tid.0.to_be_bytes());
        bytes.extend_from_slice(&tid.1.to_be_bytes());
    }
    (bytes, starts)
}

/// A key that is long for one number in `one`.
fn uneven(n: u32, one: u32) -> Vec<Value> {
    let tail = if n % one == 0 { 2400 } else { (n % 13) as usize };
    vec![Value::Text(format!("{:07}{}", n, "q".repeat(tail)))]
}

/// Runs that begin with the key that the tree ends with. They go behind it by
/// their addresses, but not into a unique index, and never before a pair.
#[test]
fn equal_keys_grow_by_their_addresses() {
    let key = |n: u32| vec![Value::Int4((n / 7000) as i32)];
    let s = spec(Type::Int4, false);
    let (tree, log) = start("extend_equal", 16, s.clone());
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let mut seed = 5;
    let mut next = 0u32;
    while next < 60_000 {
        let count = [1, 40, 900, 2500][random(&mut seed) as usize % 4];
        let pairs: Vec<_> = (next..next + count).map(|n| (key(n), (n, 1))).collect();
        let (bytes, starts) = stored(&s, &pairs);
        assert!(tree.extend(Strip::new(&bytes, &starts), &mut Each(&mut append)).unwrap());
        next += count;
        // The same key with an address before the last one.
        let (bytes, starts) = stored(&s, &[(key(next - 1), (next - 1, 0))]);
        assert!(!tree.extend(Strip::new(&bytes, &starts), &mut Each(&mut append)).unwrap());
    }
    tree.check().unwrap();
    let model: Vec<Tid> = (0..next).map(|n| (n, 1)).collect();
    both_ways(&tree, &model);
    assert!(tree.lookup(&key(7000)) == Ok((7000..14_000).map(|n| (n, 1)).collect()));
    let records = log.0.lock().unwrap().clone();
    let (again, _) = restart_as("extend_equal_again", &records, s);
    both_ways(&again, &model);

    let s = spec(Type::Int4, true);
    let (tree, log) = start("extend_equal_unique", 16, s.clone());
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    for (n, fits) in [(0, true), (1, false), (7000, true)] {
        let (bytes, starts) = stored(&s, &[(key(n), (n, 1))]);
        assert!(tree.extend(Strip::new(&bytes, &starts), &mut Each(&mut append)) == Ok(fits));
    }
}

/// Runs of every size behind trees of every height, beside single inserts
/// and deletions, with short and long keys.
#[test]
fn a_tree_grows_at_its_end() {
    for (round, one) in [2u32, 9, 400, 100_000].into_iter().enumerate() {
        let s = spec(Type::Text, round % 2 == 0);
        let (tree, log) = start(&format!("extend{}", round), 16, s.clone());
        let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
        let mut seed = round as u64 + 1;
        let (mut next, mut model) = (0u32, Vec::new());
        for step in 0..60 {
            let count = [1, 2, 3, 40, 300, 2500][random(&mut seed) as usize % 6].min(if one < 10 { 300 } else { 2500 });
            let pairs: Vec<_> = (next..next + count).map(|n| (uneven(n, one), (n, 1))).collect();
            let (bytes, starts) = stored(&s, &pairs);
            let strip = Strip::new(&bytes, &starts);
            assert!(strip.len() == count as usize && strip.key(0).unwrap() == s.key(&pairs[0].0).unwrap());
            assert!(tree.ends_before(strip.key(0).unwrap()).unwrap());
            assert!(tree.extend(strip, &mut Each(&mut append)).unwrap());
            assert!(!tree.ends_before(strip.key(0).unwrap()).unwrap());
            // A second time they are behind nothing, and nothing changes.
            let logged = log.0.lock().unwrap().len();
            assert!(!tree.extend(strip, &mut Each(&mut append)).unwrap());
            assert!(log.0.lock().unwrap().len() == logged);
            model.extend((next..next + count).map(|n| (n, 1)));
            next += count;
            for _ in 0..random(&mut seed) % 4 {
                let at = random(&mut seed) as usize % model.len();
                let (n, _) = model.remove(at);
                assert!(tree.delete(&uneven(n, one), (n, 1), &mut append) == Ok(true));
                if model.is_empty() { break; }
            }
            if step % 5 == 0 {
                assert!(tree.insert(&uneven(next, one), (next, 1), &mut append) == Ok(Inserted));
                model.push((next, 1));
                next += 1;
            }
            tree.check().unwrap();
        }
        both_ways(&tree, &model);
        for (n, _) in model.iter().step_by(97) { assert!(tree.lookup(&uneven(*n, one)) == Ok(vec![(*n, 1)])); }
        // The log alone gives the same pages.
        let records = log.0.lock().unwrap().clone();
        let (again, _) = restart_as(&format!("extend_again{}", round), &records, s.clone());
        both_ways(&again, &model);
    }
}

/// Leaves get full, and one that isn't last or is empty is left alone.
#[test]
fn an_extended_tree_is_full() {
    let s = spec(Type::Int4, false);
    let (tree, log) = start("extend_full", 64, s.clone());
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let pairs: Vec<_> = (0..40_000).map(|n| (vec![Value::Int4(n / 2)], (n as u32, 1))).collect();
    for some in pairs.chunks(10_000) {
        let (bytes, starts) = stored(&s, some);
        assert!(tree.extend(Strip::new(&bytes, &starts), &mut Each(&mut append)).unwrap());
    }
    both_ways(&tree, &pairs.iter().map(|p| p.1).collect::<Vec<_>>());
    let meta = tree.meta().unwrap();
    let (mut leaves, mut full) = (0, 0);
    for n in 1..tree.pool.files().num_pages(1).unwrap() {
        let g = tree.pool.pin_read(1, n).unwrap();
        let Ok(raw) = raw::Raw::read(g.page().unwrap()) else { continue; };
        if raw.head.level != 0 { continue; }
        leaves += 1;
        if raw.used() + 13 > node::CAPACITY / 10 * 9 { full += 1; }
    }
    assert!(meta.height == 2 && full + 1 >= leaves);
    // A smaller key belongs before others, wherever its row is.
    let (bytes, starts) = stored(&s, &[(vec![Value::Int4(19_998)], (50_000, 1))]);
    assert!(!tree.extend(Strip::new(&bytes, &starts), &mut Each(&mut append)).unwrap());
    // Bytes that aren't pairs are an error, not a panic.
    assert!(tree.extend(Strip::new(&[1, 2, 3], &[0, 2, 900]), &mut Each(&mut append)).is_err());
    assert!(tree.extend(Strip::new(&[], &[]), &mut Each(&mut append)).unwrap());
    tree.check().unwrap();
}

/// After a crash at any record the tree has either only what it had, with
/// some of the new pairs, or all.
#[test]
fn interrupted_extensions() {
    for (had, more) in [(0u32, 3u32), (0, 30), (1, 30), (5, 1), (40, 30), (40, 200), (300, 60)] {
        let s = spec(Type::Text, false);
        let (tree, log) = start(&format!("extend_cut{}_{}", had, more), 16, s.clone());
        let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
        for i in 0..had { assert!(tree.insert(&wide(i), (i, 0), &mut append) == Ok(Inserted)); }
        let from = log.0.lock().unwrap().len();
        let pairs: Vec<_> = (had..had + more).map(|i| (wide(i), (i, 0))).collect();
        let (bytes, starts) = stored(&s, &pairs);
        let strip = Strip::new(&bytes, &starts);
        assert!(tree.extend(strip, &mut Each(&mut append)).unwrap());
        let all: Vec<Tid> = (0..had + more).map(|i| (i, 0)).collect();
        both_ways(&tree, &all);
        let records = log.0.lock().unwrap().clone();
        for end in from..=records.len() {
            let (recovered, wal) = restart(&format!("extend_cut{}_{}_{}", had, more, end), records.get(..end).unwrap());
            let mut append = |r, n, op: &BtreeOp| wal.append(r, n, op);
            let found = scan(&recovered, Unbounded, Unbounded, Forward);
            assert!(found.len() >= had as usize && all.starts_with(&found));
            both_ways(&recovered, &found);
            // Undo takes the new ones out again, whether they are there or not.
            for i in (had..had + more).rev() { recovered.delete(&wide(i), (i, 0), &mut append).unwrap(); }
            both_ways(&recovered, all.get(..had as usize).unwrap());
            assert!(recovered.meta().unwrap().pending.is_none());
            for i in had..had + more { assert!(recovered.insert(&wide(i), (i, 0), &mut append) == Ok(Inserted)); }
            both_ways(&recovered, &all);
        }
    }
}

/// `whole` gives what `encode` does, or nothing.
#[test]
fn whole_numbers_encode_alike() {
    for (ty, make) in [(Type::Int2, (|n: i64| i16::try_from(n).ok().map(Value::Int2)) as fn(i64) -> Option<Value>),
        (Type::Int4, |n| i32::try_from(n).ok().map(Value::Int4)), (Type::Int8, |n| Some(Value::Int8(n)))] {
        let column = Column { ty, desc: false, nulls_first: false, short: false };
        for n in [0i64, 1, -1, 255, 256, -32768, 32767, 32768, i32::MIN as i64, i32::MAX as i64, 1 << 31, i64::MIN, i64::MAX] {
            let short = whole(&column, n).map(|(key, size)| key.get(..size).unwrap_or(&[]).to_vec());
            let usual = make(n).and_then(|v| encode(&[column], &[v]).ok());
            assert!(short == usual, "{}", n);
        }
        assert!(whole(&Column { ty, desc: true, nulls_first: false, short: false }, 1).is_none());
    }
    assert!(whole(&Column { ty: Type::Text, desc: false, nulls_first: false, short: false }, 1).is_none());
}

/// `hint` finds what `lookup` does, on every level and for a part of the key.
#[test]
fn hints_are_the_first_rows_of_a_key() {
    let mut two = spec(Type::Int4, false);
    let Some(column) = two.columns.first().cloned() else { panic!("no column") };
    two.columns.push(column);
    let (tree, log) = start("hints", 64, two.clone());
    let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
    let first = |k: i32| encode(two.columns.get(..1).unwrap(), &[Value::Int4(k)][..]).unwrap();
    assert!(tree.hint(&first(1), 8).unwrap().is_empty());
    for k in 0..3000 {
        for n in 0..3 { tree.insert(&[Value::Int4(k), Value::Int4(n)], (k as u32, n as u16), &mut append).unwrap(); }
    }
    for k in (0..3000).step_by(37) {
        let of = |n: u16| (k as u32, n);
        assert!(tree.hint(&first(k), 8).unwrap() == vec![of(0), of(1), of(2)]);
        assert!(tree.hint(&first(k), 2).unwrap() == vec![of(0), of(1)]);
        let whole = encode(&two.columns, &[Value::Int4(k), Value::Int4(1)][..]).unwrap();
        assert!(tree.hint(&whole, 8).unwrap() == vec![of(1)]);
        let Some(n) = tree.leaf_of(&packed(whole.clone(), of(1))).unwrap() else { panic!("no leaf") };
        let meta = tree.meta().unwrap();
        let guard = tree.pool.pin_read(tree.rel, n).unwrap();
        let leaf = tree.leaf(&meta, n, guard.page().unwrap()).unwrap();
        drop(guard);
        assert!((0..leaf.len()).any(|i| leaf.key(i).unwrap() == packed(whole.clone(), of(1)).as_slice()));
        assert!(tree.exceeds(&first(k), 2).unwrap() && !tree.exceeds(&first(k), 3).unwrap());
        assert!(tree.exceeds(&whole, 0).unwrap() && !tree.exceeds(&whole, 1).unwrap());
    }
    // Over many leaves.
    assert!(tree.exceeds(&[], 8999).unwrap() && !tree.exceeds(&[], 9000).unwrap());
    assert!(!tree.exceeds(&first(5000), 0).unwrap());
    assert!(tree.hint(&first(5000), 8).unwrap().is_empty());
}

/// Dates and times over their whole range, with both infinities, times near
/// each other, and NULL.
fn moment(ty: Type, seed: &mut u64) -> Value {
    let kind = match ty {
        Type::Date => types::TimeKind::Date, Type::Time => types::TimeKind::Time,
        Type::Timestamp => types::TimeKind::Timestamp, _ => types::TimeKind::Timestamptz,
    };
    let n = random(seed);
    if n % 16 == 0 { return Value::Null; }
    let wide = (random(seed) >> (random(seed) % 56)) as i64;
    let n = match (n % 16, ty) {
        (1, Type::Time) => 0,
        (2, Type::Time) => 86_400_000_000,
        (_, Type::Time) => wide.wrapping_abs().checked_rem(86_400_000_001).unwrap_or(0).max(0),
        (1, Type::Date) => i32::MIN as i64,
        (2, Type::Date) => i32::MAX as i64,
        (_, Type::Date) => if n % 2 == 0 { wide % 2_000_000 } else { wide % 300 },
        (1, _) => i64::MIN,
        (2, _) => i64::MAX,
        _ => wide % 200_000_000_000_000_000,
    };
    let bytes = if ty == Type::Date { (n as i32).to_be_bytes().to_vec() } else { n.to_be_bytes().to_vec() };
    Value::Temporal(types::Temporal::recv(kind, &bytes).unwrap())
}

/// The short keys of dates and times come in the order of the values and in
/// that of the long keys, whatever stands beside them.
#[test]
fn short_times_sort_as_long_ones() {
    let mut seed = 4242;
    for (ty, size) in [(Type::Date, 4), (Type::Time, 8), (Type::Timestamp, 8), (Type::Timestamptz, 8)] {
        for form in 0..4u8 {
            let (Some(long), Some(short)) = (Column::formed(ty, form), Column::formed(ty, form | 4)) else { panic!("no column") };
            assert!(short.short && !long.short && short.sorts_as(&long) && short.form() == form | 4);
            let beside = Column::new(Type::Text, form & 1 != 0);
            for _ in 0..3000 {
                let (a, b) = (moment(ty, &mut seed), moment(ty, &mut seed));
                let ord = match (&a, &b) {
                    (Value::Temporal(x), Value::Temporal(y)) => if form & 1 != 0 { y.cmp(x) } else { x.cmp(y) },
                    _ => { let ord = a.is_null().cmp(&b.is_null()); if form & 2 != 0 { ord.reverse() } else { ord } }
                };
                let key = |c: Column, v: &Value| encode(&[c], std::slice::from_ref(v)).unwrap();
                assert!(key(short, &a).len() == if a.is_null() { 1 } else { size + 1 } && key(long, &a).len() == if a.is_null() { 1 } else { 17 });
                assert!(key(short, &a).cmp(&key(short, &b)) == ord && key(long, &a).cmp(&key(long, &b)) == ord);
                // In front of another column, between two, and behind one.
                let (s, t) = (value(Type::Text, &mut seed), value(Type::Text, &mut seed));
                let row = |c: Column, v: &Value, s: &Value| encode(&[beside, c, beside], &[s.clone(), v.clone(), s.clone()]).unwrap();
                assert!(row(short, &a, &s).cmp(&row(short, &b, &t)) == row(long, &a, &s).cmp(&row(long, &b, &t)));
                assert!(row(short, &a, &s).cmp(&row(short, &b, &s)) == ord);
                // The key of the first columns starts that of all.
                assert!(row(short, &a, &s).starts_with(&encode(&[beside, short], &[s.clone(), a.clone()]).unwrap()));
                // As an index build makes it from the bytes of a stored row.
                let Value::Temporal(t) = &a else { continue };
                let sent = t.send();
                let plain = match ty {
                    Type::Date => Plain::Date(i32::from_be_bytes(sent.as_slice().try_into().unwrap())),
                    _ => Plain::Stamp(ty, i64::from_be_bytes(sent.as_slice().try_into().unwrap())),
                };
                let mut out = vec![9];
                assert!(plain_onto(&mut out, &short, &plain) && out.get(1..) == Some(key(short, &a).as_slice()));
                assert!(!plain_onto(&mut out, &long, &plain) && !plain_onto(&mut out, &Column::new(Type::Int8, false), &plain));
            }
        }
    }
}

/// Only times have the short form, and a tree opens only in its own.
#[test]
fn the_form_of_the_keys_is_part_of_the_signature() {
    for ty in [Type::Int8, Type::Interval, Type::Timetz, Type::Text] {
        assert!(!Column::shortens(ty) && Column::formed(ty, 3).is_some() && (4..=255).all(|n| Column::formed(ty, n).is_none()));
        let mut bad = spec(ty, false);
        bad.columns = vec![Column { ty, desc: false, nulls_first: false, short: true }];
        assert!(bad.signature().is_err());
    }
    assert!((8..=255).all(|n| Column::formed(Type::Date, n).is_none()));
    let long = spec(Type::Timestamp, false);
    let mut short = long.clone();
    short.columns = vec![Column { ty: Type::Timestamp, desc: false, nulls_first: false, short: true }];
    let mut seed = 7;
    for (name, own, other) in [("short_times", &short, &long), ("long_times", &long, &short)] {
        let log = Arc::new(Log(Mutex::new(Vec::new())));
        let pool = pool(name, 64, log.clone());
        let tree = Btree::create(pool.clone(), 1, own.clone()).unwrap();
        let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
        let mut all = Vec::new();
        for n in 0..3000u32 {
            let v = moment(Type::Timestamp, &mut seed);
            tree.insert(std::slice::from_ref(&v), (n, 1), &mut append).unwrap();
            all.push((own.key(&[v]).unwrap(), (n, 1u16)));
        }
        all.sort();
        assert!(scan(&tree, Unbounded, Unbounded, Forward) == all.iter().map(|p| p.1).collect::<Vec<_>>());
        assert!(tree.check().is_ok());
        drop(tree);
        assert!(Btree::open(pool.clone(), 1, other.clone()).is_err());
        assert!(Btree::open(pool, 1, own.clone()).is_ok());
    }
}

/// Whoever waits for a leaf, as for one that has to be read first, keeps no
/// page above it from the others.
#[test]
fn a_leaf_that_is_waited_for_is_in_nobodys_way() {
    let (tree, log) = start("waited", 64, spec(Type::Int8, true));
    let mut append = |r: u32, n: u32, op: &BtreeOp| log.append(r, n, op);
    for i in 0..5000i64 { tree.insert(&[Value::Int8(i)], (1, 1), &mut append).unwrap(); }
    let meta = tree.meta().unwrap();
    assert!(meta.height > 1);
    let first = tree.spec.key(&[Value::Int8(0)]).unwrap();
    let (n, held) = tree.descend(&meta, Some(first.as_slice()), false).unwrap();
    assert!(n != meta.root);
    let (tell, told) = std::sync::mpsc::channel();
    let tree = &tree;
    std::thread::scope(|s| {
        let other = tell.clone();
        s.spawn(move || { tell.send((0, tree.lookup(&[Value::Int8(0)]).unwrap().len())).unwrap(); });
        // It has come as far as it can by then.
        std::thread::sleep(std::time::Duration::from_millis(100));
        s.spawn(move || { other.send((1, tree.lookup(&[Value::Int8(4999)]).unwrap().len())).unwrap(); });
        let got = told.recv_timeout(std::time::Duration::from_secs(20));
        // So that both end in any case.
        drop(held);
        assert!(got.unwrap() == (1, 1));
        assert!(told.recv().unwrap() == (0, 1));
    });
}

/// Leaves that were made before go into a tree as `fill` would make them, if it
/// is still the one that they were made for.
#[test]
fn leaves_made_before_are_the_same() {
    /// Logs the made leaves of a list, and all else with a function.
    struct Again<'a, 'b>(&'a Log, std::slice::Iter<'b, (u32, Box<Page>)>);
    impl NewPages for Again<'_, '_> {
        fn append(&mut self, rel: u32, n: u32, op: &BtreeOp) -> Result<u64, SqlError> { self.0.append(rel, n, op) }
        fn leaves(&mut self, _: u32, _: &[Leaf<'_>]) -> Result<Vec<(Box<Page>, u64)>, SqlError> { Err(internal()) }
        fn made(&mut self, rel: u32, block: u32) -> Result<u64, SqlError> {
            let (n, page) = self.1.next().ok_or_else(internal)?;
            assert!(*n == block);
            self.0.append(rel, block, &BtreeOp::InitLeaf(page.clone()))
        }
    }
    for count in [0, 1, 200, 3000] {
        let s = spec(Type::Int4, true);
        let pair = |k: i32, n: u32| NewPair::new(s.key(&[Value::Int4(k)]).unwrap(), (n, 1), true);
        let old: Vec<NewPair> = (0..count).map(|k| pair(k * 6, 1)).collect();
        let new: Vec<NewPair> = (0..10_000).map(|k| pair(k * 2 + 1, 2)).collect();
        let mut logs = Vec::new();
        for way in 0..3 {
            let (tree, log) = start(&format!("before{}_{}", count, way), 16, s.clone());
            let mut append = |r, n, op: &BtreeOp| log.append(r, n, op);
            assert!(tree.insert_run(&old, &mut append) == Ok(true));
            if way == 0 {
                assert!(tree.fill(&new, 3000, &mut Each(&mut append)) == Ok(true));
            } else {
                let (first, there) = tree.room_to_fill(3000).unwrap().unwrap();
                let all = merged(&there, &new).unwrap().unwrap();
                let mut made: Vec<Made> = outline(&all, first).iter().map(|l| l.made().unwrap()).collect();
                let pages: Vec<(u32, Box<Page>)> = made.iter().map(|m| (m.block(), Box::new(*m.page()))).collect();
                if way == 2 {
                    // Another pair has come.
                    assert!(tree.insert_run(&[pair(1_000_000, 7)], &mut append) == Ok(true));
                    let records = log.0.lock().unwrap().len();
                    assert!(tree.refill(first, &there, &mut made, &mut Again(&log, pages.iter())) == Ok(false));
                    assert!(made.len() == pages.len() && log.0.lock().unwrap().len() == records);
                    assert!(tree.fill(&new, 3001, &mut Each(&mut append)) == Ok(true));
                } else {
                    assert!(tree.refill(first, &there, &mut made, &mut Again(&log, pages.iter())) == Ok(true));
                    assert!(tree.refill(first, &there, &mut made, &mut Again(&log, pages.iter())) == Ok(false));
                }
            }
            tree.check().unwrap();
            logs.push(std::mem::take(&mut *log.0.lock().unwrap()));
        }
        assert!(logs[0] == logs[1] && logs[0] != logs[2]);
    }
}
