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
    assert!(db.close().is_ok());
}
