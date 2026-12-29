//! Indexes whose times have short keys beside those with the long keys of
//! 0.6.0. Two tables have the same rows; the trees of one are put back into
//! the old form, below SQL.
use engine::Engine;
use std::fmt::Write;
use store::{Feature, Options, Store};
use types::Value;

fn place(name: &str) -> String {
    match std::env::var("TEST_TMPDIR") { Ok(dir) => format!("{}/{}", dir, name), Err(_) => panic!("missing TEST_TMPDIR") }
}

fn open(dir: &str) -> Engine {
    match Engine::open(dir, Options::default()) { Ok(e) => e, Err(e) => panic!("open failed: {:?}", e) }
}

fn ok<T, E: std::fmt::Debug>(r: Result<T, E>) -> T { match r { Ok(v) => v, Err(e) => panic!("{:?}", e) } }

/// The rows of each statement, or the SQLSTATE and the message of its error.
fn run(db: &mut Engine, text: &str) -> String {
    let mut out = String::new();
    for statement in &ok(sql::parse(text)) {
        match db.execute(statement) {
            Ok(r) => for row in &r.rows {
                let row: Vec<String> = row.iter().map(|v| v.clone().unwrap_or("NULL".to_string())).collect();
                let _ = writeln!(out, "{}", row.join("|"));
            },
            Err(e) => { let _ = writeln!(out, "{} {}", e.code, e.message); }
        }
    }
    out
}

fn number(db: &mut Engine, text: &str) -> u32 { ok(run(db, text).trim().parse()) }

/// Builds the tree of an index with keys of one column again in the old form,
/// and says so in the definition of its table.
fn age(dir: &str, table: u32, index: u32, slot: usize, unique: bool, form: u8) {
    let store = ok(Store::open(dir, Options::default()));
    let mut tx = ok(store.begin());
    let mut found = ok(tx.catalog_scan()).into_iter().filter(|d| d.0 == table);
    let Some((_, mut bytes)) = found.next() else { panic!("no table") };
    let from = |bytes: &[u8]| bytes.windows(4).position(|w| w == index.to_le_bytes().as_slice());
    let Some(at) = from(&bytes) else { panic!("no index") };
    assert!(bytes.iter().skip(at + 1).copied().collect::<Vec<_>>().windows(4).all(|w| w != index.to_le_bytes().as_slice()));
    let rows = ok(tx.scan(table));
    let ty = rows.iter().filter_map(|(_, row)| row.get(slot)).find(|v| !v.is_null()).map(types::type_of);
    let column = |form: u8| ty.and_then(|ty| btree::Column::formed(ty, form));
    let (Some(new), Some(old)) = (column(form | 4), column(form)) else { panic!("no column") };
    let spec = |c| btree::Spec { name: "aged".to_string(), unique, columns: vec![c] };
    // It was short, and the store refuses the wrong form.
    assert!(tx.open_index(index, spec(old)).is_err());
    ok(tx.open_index(index, spec(new)));
    let mut pairs: Vec<(Vec<Value>, store::Tid)> = rows.into_iter().map(|(tid, row)| (row.get(slot).cloned().into_iter().collect(), tid)).collect();
    pairs.sort_by_key(|(v, tid)| (ok(spec(old).key(v)), *tid));
    let tree = ok(tx.build_index(spec(old), &pairs));
    ok(tx.drop_relation(index));
    // One key: the slot, the order with the form, and NULLs first.
    let keys = [1, 0, slot as u8, 0, form & 1 | 4, form >> 1];
    let Some(key) = bytes.get(at..).and_then(|b| b.windows(6).position(|w| w == keys.as_slice())) else { panic!("no key") };
    for (b, new) in bytes.iter_mut().skip(at).zip(tree.to_le_bytes()) { *b = new; }
    if let Some(b) = bytes.get_mut(at + key + 4) { *b &= !4; }
    ok(tx.catalog_put(table, &bytes));
    ok(tx.commit());
    ok(store.close());
}

const COLUMNS: [(&str, usize, u8); 4] = [("d", 1, 0), ("t", 2, 3), ("ts", 3, 2), ("tz", 4, 1)];

fn fill(table: &str, from: u32, to: u32) -> String {
    format!("insert into {} select g,
        case g % 50 when 0 then null when 1 then 'infinity'::date when 2 then '-infinity'::date when 3 then '4713-01-01 BC'::date + g
            when 4 then '5874897-12-31'::date - g else date '2000-01-01' + (g * 7919 % 401) - 200 end,
        case g % 40 when 0 then null when 1 then '24:00'::time else time '00:00' + (g * 104729 % 86400) * interval '1.000001 second' end,
        case g % 45 when 0 then null when 1 then 'infinity'::timestamp when 2 then '-infinity'::timestamp when 3 then '0044-03-15 BC'::timestamp
            else timestamp '2000-01-01' + (g * 7919 % 401 - 200) * interval '12 hours' end,
        case g % 45 when 0 then null when 1 then 'infinity'::timestamptz when 2 then '-infinity'::timestamptz
            else timestamptz '1970-01-01 00:00+00' + (g * 31 % 397 - 200) * interval '1 microsecond' end
        from generate_series({}, {}) g", table, from, to)
}

/// What both tables have to answer alike. `T` stands for the table.
const QUESTIONS: [&str; 25] = [
    "select id, d from T where d in ('1999-12-31', '2000-01-01', '2000-01-02', '2000-01-03') order by d, id",
    "select id, d from T order by d, id", "select id, d from T order by d desc, id", "select d from T order by d desc nulls last limit 40",
    "select t from T order by t desc", "select t from T order by t nulls last", "select ts from T order by ts nulls first",
    "select ts from T order by ts desc nulls last", "select tz from T order by tz desc nulls last", "select tz from T order by tz",
    "select id from T where d = 'infinity' order by id", "select id from T where d between '1999-12-01' and '2000-02-01' order by d, id",
    "select id from T where d > '2000-07-01' order by d desc, id", "select id from T where d < '1999-07-01' order by d, id",
    "select id from T where d >= timestamp '2000-07-01 00:00:00.5' order by d, id", "select id from T where ts <= date '1999-12-20' order by ts, id",
    "select id from T where t > '23:00' order by t, id", "select id from T where t <= '01:00' order by t, id",
    "select id from T where tz < '1970-01-01 00:00+00' order by tz, id", "select id from T where tz in ('infinity', '1970-01-01 00:00:00.000005+00') order by id",
    "select id from T where d is null or ts is null order by id", "select min(d), max(d), min(t), max(t), min(ts), max(ts), min(tz), max(tz) from T",
    "select count(*) from T x join T y on x.ts = y.d", "select count(*) from T x join T y on x.d = y.d and x.id < y.id",
    "select x.id, y.id from T x join T y on x.d = y.ts::date where x.id < 60 order by 1, 2",
];

fn same(db: &mut Engine) {
    for on in ["off", "on"] {
        let _ = run(db, &format!("set enable_seqscan = {}", on));
        for question in QUESTIONS {
            let question = format!("{} ", question);
            let of = |db: &mut Engine, table: &str| run(db, &question.replace(" T ", &format!(" {} ", table)));
            let (old, new) = (of(db, "old"), of(db, "new"));
            assert!(!old.is_empty() && old == new, "{}\n{}\n{}", question, old, new);
        }
    }
    let across = "select count(*) from old x join new y on x.ts = y.ts; select count(*) from old x join new y on x.d = y.ts";
    let within = "select count(*) from new x join new y on x.ts = y.ts; select count(*) from new x join new y on x.d = y.ts";
    assert!(run(db, across) == run(db, within));
}

/// Two tables alike but for the form of their trees, which are open.
fn pair(name: &str) -> (String, Engine) {
    let dir = place(name);
    let mut db = open(&dir);
    assert!(run(&mut db, "create table plain(id int primary key, at timestamp); insert into plain values (1, now());
        create table held(d date); create index on held(id)").starts_with("42703"));
    // Neither the start, nor times without an index, nor a temporary index.
    assert!(run(&mut db, "create temporary table brief(d date primary key); insert into brief values ('2026-01-01'); create index on brief(d desc)").is_empty());
    assert!(!ok(db.store()).has(Feature::TimeKeys));
    let mut numbers = Vec::new();
    for table in ["old", "new"] {
        let made = run(&mut db, &format!("create table {0}(id int primary key, d date, t time, ts timestamp, tz timestamptz);
            create index {0}_d on {0}(d); create index {0}_t on {0}(t desc nulls first); create index {0}_ts on {0}(ts nulls first);
            create index {0}_tz on {0}(tz desc nulls last); {1}", table, fill(table, 1, 700)));
        assert!(made.is_empty(), "{}", made);
    }
    assert!(ok(db.store()).has(Feature::TimeKeys));
    let table = number(&mut db, "select 'old'::regclass::oid");
    for (column, slot, form) in COLUMNS {
        numbers.push((number(&mut db, &format!("select 'old_{}'::regclass::oid", column)), slot, form));
    }
    ok(db.close());
    for (index, slot, form) in numbers { age(&dir, table, index, slot, false, form); }
    let mut db = open(&dir);
    for table in ["old", "new"] {
        let changed = run(&mut db, &format!("{}; delete from {1} where id % 11 = 0; update {1} set d = d + 1, ts = ts - interval '1 day' where id % 7 = 0
            and d > '1900-01-01' and d < '2100-01-01'", fill(table, 701, 1100), table));
        assert!(changed.is_empty(), "{}", changed);
    }
    (dir, db)
}

#[test]
fn old_and_new_answer_alike() {
    let (dir, mut db) = pair("times-alike");
    same(&mut db);
    ok(db.close());
    let mut db = open(&dir);
    same(&mut db);
    // The trees keep their form through this, and a new one is smaller.
    let size = |db: &mut Engine| number(db, "select pg_relation_size('old_ts')");
    let big = size(&mut db);
    let _ = run(&mut db, "vacuum full old");
    same(&mut db);
    assert!(size(&mut db) <= big);
    let filled = size(&mut db);
    assert!(run(&mut db, "reindex table old").is_empty());
    same(&mut db);
    assert!(size(&mut db) < filled, "{} {}", size(&mut db), filled);
    ok(db.close());
    let mut db = open(&dir);
    same(&mut db);
    ok(db.close());
}

/// Keys, foreign keys and partitions between both forms, and new types.
#[test]
fn old_and_new_work_together() {
    let dir = place("times-together");
    let mut db = open(&dir);
    let made = run(&mut db, "create table parent(d date constraint parent_key primary key); insert into parent select date '2026-01-01' + g from generate_series(0, 50) g;
        create table kid(at timestamp constraint kid_key primary key, v int); insert into kid select timestamp '2026-01-01' + g * interval '1 hour', g from generate_series(0, 99) g;
        create table book(d date, v int, constraint book_key exclude using btree (d with =)); insert into book select date '2026-01-01' + g, g from generate_series(0, 50) g;
        create table child(d date); insert into child values ('2026-01-05'); create index child_d on child(d)");
    assert!(made.is_empty(), "{}", made);
    let mut numbers = Vec::new();
    for (table, index, unique) in [("parent", "parent_key", true), ("kid", "kid_key", true), ("child", "child_d", false)] {
        numbers.push((number(&mut db, &format!("select '{}'::regclass::oid", table)), number(&mut db, &format!("select '{}'::regclass::oid", index)), unique));
    }
    ok(db.close());
    for (table, index, unique) in numbers { age(&dir, table, index, 0, unique, 0); }
    let mut db = open(&dir);
    let _ = run(&mut db, "set enable_seqscan = off");
    // Unique as before, from both sides of a foreign key.
    assert!(run(&mut db, "insert into parent values ('2026-01-03')").starts_with("23505"));
    assert!(run(&mut db, "insert into parent values ('2026-01-03'), ('2027-01-01') on conflict do nothing").is_empty());
    assert!(run(&mut db, "alter table child add foreign key (d) references parent on update cascade").is_empty());
    assert!(run(&mut db, "insert into child values ('2025-01-01')").starts_with("23503"));
    assert!(run(&mut db, "insert into child values ('2027-01-01')").is_empty());
    assert!(run(&mut db, "delete from parent where d = '2026-01-05'").starts_with("23503"));
    assert!(run(&mut db, "update parent set d = '2028-01-01' where d = '2026-01-05'; select d from child where d > '2027-06-01'") == "2028-01-01\n");
    assert!(run(&mut db, "create table newer(d date primary key references parent); insert into newer select d from parent; select count(*) from newer") == "52\n");
    assert!(run(&mut db, "insert into newer values ('1999-01-01')").starts_with("23503"));
    assert!(run(&mut db, "insert into book values ('2026-01-20', 1)").starts_with("23P01"));
    // The index of a partition may have the other form than that above it.
    assert!(run(&mut db, "create table whole(at timestamp primary key, v int) partition by range (at);
        alter table whole attach partition kid for values from ('2026-01-01') to ('2027-01-01');
        select count(*) from pg_inherits where inhparent = 'whole_pkey'::regclass; select v from whole where at = '2026-01-02 03:00'") == "1\n27\n");
    assert!(run(&mut db, "insert into whole values ('2026-01-02 03:00', 1)").starts_with("23505"));
    // Another type builds the tree again, whatever its form was.
    let found = run(&mut db, "drop table newer; alter table child drop constraint child_d_fkey; alter table parent alter d type timestamptz;
        select count(*) from parent where d >= '2026-01-10 00:00+00'; alter table parent alter d type text; select count(*) from parent where d < '2026-01-02';
        alter table parent alter d type date using left(d, 10)::date; select max(d) from parent");
    assert!(found == "44\n1\n2028-01-01\n", "{}", found);
    ok(db.close());
    let mut db = open(&dir);
    assert!(run(&mut db, "select count(*) from parent where d > '2026-02-01'; select v from whole where at = '2026-01-02 03:00'") == "21\n27\n");
    ok(db.close());
}

/// A byte that no build writes for the order of a key is an error.
#[test]
fn a_damaged_form_is_refused() {
    let dir = place("times-damaged");
    let mut db = open(&dir);
    assert!(run(&mut db, "create table one(n int, d date); create index one_d on one(d); create index one_n on one(n)").is_empty());
    let table = number(&mut db, "select 'one'::regclass::oid");
    ok(db.close());
    let find = |bytes: &[u8], keys: &[u8]| match bytes.windows(keys.len()).position(|w| w == keys) { Some(n) => n + 4, None => panic!("no key") };
    let put = |keys: [u8; 6], form: Option<u8>, was: Option<u8>| {
        let store = ok(Store::open(&dir, Options::default()));
        let mut tx = ok(store.begin());
        let Some((_, mut bytes)) = ok(tx.catalog_scan()).into_iter().find(|d| d.0 == table) else { panic!("no table") };
        let at = find(&bytes, &keys);
        if let (Some(b), Some(new)) = (bytes.get_mut(at), form.or(was)) { *b = new; }
        ok(tx.catalog_put(table, &bytes));
        ok(tx.commit());
        ok(store.close());
    };
    for (slot, own, bad) in [(1u8, 4u8, [0u8, 1, 2, 3, 5, 6, 7, 8, 12, 255]), (0, 0, [1, 2, 3, 4, 5, 6, 7, 8, 12, 255])] {
        for form in bad {
            put([1, 0, slot, 0, own, 0], Some(form), None);
            assert!(Engine::open(&dir, Options::default()).is_err(), "{} {}", slot, form);
            put([1, 0, slot, 0, form, 0], None, Some(own));
        }
    }
    let mut db = open(&dir);
    assert!(run(&mut db, "insert into one values (1, '2026-01-01'); select n from one where d = '2026-01-01'") == "1\n");
    ok(db.close());
}
