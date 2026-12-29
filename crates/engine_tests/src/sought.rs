//! Which rows a statement is expected to look for (`Schema::sought`).
use engine::Engine;
use store::Options;
use types::Value;

fn database(name: &str) -> Engine {
    let dir = match std::env::var("TEST_TMPDIR") { Ok(dir) => format!("{}/{}", dir, name), Err(_) => panic!("missing TEST_TMPDIR") };
    match Engine::open(&dir, Options::default()) { Ok(e) => e, Err(e) => panic!("open failed: {:?}", e) }
}

#[test]
fn rows_are_sought_by_the_longest_key() {
    let mut db = database("sought");
    let setup = "create table t(a int, b text, c int); create index one on t(a); create index two on t(a, b);
        create index part on t(c) where a > 0; create view v as select * from t";
    for statement in &match sql::parse(setup) { Ok(s) => s, Err(e) => panic!("{:?}", e) } {
        if let Err(e) = db.execute(statement) { panic!("{:?}", e); }
    }
    let schema = db.schema();
    // The number of key columns found, or none.
    let columns = |text: &str, given: &[Value]| {
        let all = match sql::parse(text) { Ok(s) => s, Err(e) => panic!("{:?}", e) };
        let found = all.first().and_then(|s| schema.sought(s, given))?;
        let whole = |n: usize, values: &[Value]| found.spec.columns.get(..n).and_then(|c| btree::encode(c, values).ok()) == Some(found.key.clone());
        if whole(1, &[Value::Int4(7)]) { Some(1) } else if found.spec.columns.len() == 2 && whole(2, &[Value::Int4(7), Value::Text("x".into())]) { Some(2) } else { Some(0) }
    };
    let none: &[Value] = &[];
    assert!(columns("select * from t where a = 7", none) == Some(1));
    assert!(columns("update t set c = 1 where a = 7 and c < 3", none) == Some(1));
    assert!(columns("delete from t where b = 'x' and 7 = a", none) == Some(2));
    assert!(columns("select * from t where a = $1 and b = $2", &[Value::Int4(7), Value::Text("x".into())]) == Some(2));
    // No parameter, no key, no index for it, no table, or not only this one.
    for text in ["select * from t where a = $1", "select * from t where a > 7", "select * from t where a = 7 or c = 1", "select * from t",
        "select * from t where c = 7", "select * from t where a = null", "select * from v where a = 7", "select * from missing where a = 7",
        "select * from t, t u where t.a = 7", "insert into t values (7)"] { assert!(columns(text, none).is_none()); }

    // What statements go through to change rows: its tables, those that they are joined with, and whether a key says which.
    let mut run = |text: &str| for s in &match sql::parse(text) { Ok(s) => s, Err(e) => panic!("{:?}", e) } {
        if let Err(e) = db.execute(s) { panic!("{:?}", e); }
    };
    run("create table u(id int primary key, k int); create index on u(k); create table p(a int) partition by list (a);
        create table p1 partition of p for values in (1); create table p2 partition of p for values in (2)");
    let schema = db.schema();
    let swept = |text: &str| {
        let all = match sql::parse(text) { Ok(s) => s, Err(e) => panic!("{:?}", e) };
        let mut found = Vec::new();
        for s in all.iter().flat_map(|s| schema.sweeps(s, none)) {
            found.push(format!("{}{}{}", s.tables.len(), s.joined.map_or(String::new(), |j| format!(" with {}", j.len())), if s.key.is_some() { " by key" } else { "" }));
        }
        found.join(", ")
    };
    for (text, want) in [("update u set k = 1", "1"), ("delete from u where k > 5", "1"), ("update u set k = 1 where id = 5", "1 by key"),
        ("delete from u where k = 5 and id > 0", "1 by key"), ("update p set a = 1", "3"), ("update only p set a = 1", "1"),
        ("update u set k = 1 where id in (1, 2)", ""), ("update u set k = 1 where k in (1, 2)", "1"), ("update u set k = 1 where id not in (1, 2)", "1"),
        ("delete from u where k > 1 and id = any('{1,2}')", ""), ("delete from u where current of c", ""),
        ("update u set k = v.k from (values (1, 2)) v(id, k) where u.id = v.id", "1 with 0"), ("delete from u using t where a = id", "1 with 1"),
        ("update u set k = 1 from (select a from t, u) s where a = id", "1 with 2"),
        ("merge into u using t on a = id when matched then delete", "1 with 1"),
        ("with x as (select a from t) update u set k = 1 from x where a = id", "1 with 1"),
        ("with x as (delete from u where id = 5 returning *) insert into t select id from x", "1 by key"),
        ("insert into u select a from t", ""), ("insert into u select a from t on conflict do nothing", "1"),
        ("insert into u values (1, 2) on conflict (id) do update set k = 3", ""), ("select * from u", ""), ("update missing set a = 1", ""),
        ("explain delete from u", ""), ("explain analyze delete from u", "1")] {
        let got = swept(text);
        assert!(got == want, "{}: {} instead of {}", text, got, want);
    }
    assert!(db.close().is_ok());
}
