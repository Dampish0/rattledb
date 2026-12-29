//! Copies of rows with long values. A plain copy passes them on as they are
//! stored, and one whose query sorts or joins decodes them: both give the
//! same, and so do deletes that don't look at them.
use engine::{Engine, QueryResult};
use std::sync::Arc;
use store::{locks, Budget, Options};
use types::SqlError;

fn run(db: &mut Engine, text: &str) -> Result<QueryResult,SqlError> {
    let mut last = Err(SqlError::new("XX000", "no statement".to_string()));
    for s in sql::parse(text)? {
        last = db.execute(&s);
        if last.is_err() { return last; }
    }
    last
}

fn rows(db: &mut Engine, text: &str) -> Vec<Vec<Option<String>>> {
    match run(db,text) { Ok(r) => r.rows, Err(e) => panic!("{text}: {e:?}") }
}

/// Enough rows for several threads.
#[test]
fn copies_of_long_values() {
    let dir = match std::env::var("TEST_TMPDIR") { Ok(d) => format!("{d}/copies"), Err(_) => panic!("missing TEST_TMPDIR") };
    let mut db = match Engine::open(&dir, Options { frames: 64, ..Options::default() }) { Ok(e) => e, Err(e) => panic!("{e:?}") };
    let made = "create table t(id int, n int, v text, b bytea); \
        insert into t select g, g%7, case when g%11=0 then null when g%3=0 then 'short'||g else repeat('text '||g||' ',400) end, \
            case when g%5=0 then '\\x00'::bytea else repeat('b'||g,900)::bytea end from generate_series(1,9000) g; \
        alter table t add column d text default repeat('later ',500); update t set d = 'own' where n = 3";
    if let Err(e) = run(&mut db,made) { panic!("{e:?}"); }
    let budget = Budget::new(1 << 28);
    assert!(db.begin_batch().is_ok());
    let image = match db.candidate(None,&budget,1,1) { Ok(Some(i)) => i, _ => panic!("no image") };
    assert!(db.end_batch(true).is_ok());
    // As a session of the server writes.
    let manager: Arc<locks::Manager> = Arc::default();
    manager.publish(Some(image.clone()));
    assert!(db.pin(image).is_ok());
    assert!(db.participate(locks::Client { manager, pid: 1, timeout: 0, deadlock: 0, repeatable: false, check: None, floor: Arc::default() }, true).is_ok());
    assert!(db.command(1,1 << 30).is_ok() && db.define_privately(true).is_ok());
    let sum = |table: &str| format!("select count(*), sum(id), count(v), sum(length(v)), md5(string_agg(md5(v),'' order by id, v)), \
        md5(string_agg(md5(b),'' order by id, v)), md5(string_agg(md5(d),'' order by id, v)) from {table}");
    let whole = rows(&mut db,&sum("t"));
    assert!(whole.first().and_then(|r| r.first()) == Some(&Some("9000".to_string())));
    for source in ["select * from t","select * from t order by id"] {
        rows(&mut db,&format!("create table a as {source}"));
        assert!(rows(&mut db,&sum("a")) == whole,"{source}");
        rows(&mut db,"create table c(id int primary key, n int, v text, b bytea, d varchar(4000))");
        rows(&mut db,&format!("insert into c {source}"));
        assert!(rows(&mut db,&sum("c")) == whole,"{source}");
        assert!(run(&mut db,&format!("insert into c {source}")).map_err(|e| e.code).err() == Some("23505"));
        rows(&mut db,"drop table a, c");
    }
    let some = "where n > 1 and v like 'text%'";
    let expected = rows(&mut db,&sum(&format!("(select id, v, b, d from t {some}) x")));
    rows(&mut db,"create table s(d text, id bigint, v text, b bytea)");
    rows(&mut db,&format!("insert into s select d, id, v, b from t {some}"));
    assert!(rows(&mut db,&sum("s")) == expected);
    // Then the rest goes away, once by a condition and once with a join.
    for gone in ["delete from u where not coalesce(n > 1 and v like 'text%',false)","delete from u using s where s.id = u.id and s.v = u.v"] {
        rows(&mut db,"create table u as select * from t");
        rows(&mut db,gone);
        let left = rows(&mut db,&sum("u"));
        assert!((left == expected) == gone.contains("not"),"{gone}");
        assert!(left != whole && left.first().is_some_and(|r| r.first() != Some(&Some("0".to_string()))));
        rows(&mut db,"drop table u");
    }
    assert!(rows(&mut db,&sum("t")) == whole);
    assert!(db.end_batch(false).is_ok());
}
