//! Queries on packed arrays give what the same queries give row by row.
use engine::{Engine, QueryResult};
use store::{Budget, Options};
use types::SqlError;

fn run(db: &mut Engine, text: &str) -> Result<QueryResult,SqlError> {
    let mut last = Err(SqlError::new("XX000", "no statement".to_string()));
    for s in sql::parse(text)? {
        last = db.execute(&s);
        if last.is_err() { return last; }
    }
    last
}

/// The rows of a query on an image of what is committed.
fn asked(db: &mut Engine, budget: &Budget, queries: &[String]) -> Vec<Result<Vec<Vec<Option<String>>>,&'static str>> {
    assert!(db.begin_batch().is_ok());
    let image = match db.candidate(None,budget,1,1) { Ok(Some(i)) => i, _ => panic!("no image") };
    assert!(db.end_batch(true).is_ok());
    assert!(db.pin(image).is_ok());
    let mut all = Vec::new();
    // Once with the arrays of single leaves, and then with packed ones.
    for _ in 0..3 { for q in queries { all.push(run(db,q).map(|r| r.rows).map_err(|e| e.code)); } }
    assert!(db.end_batch(false).is_ok());
    all
}

#[test]
fn packed_arrays_answer_like_rows() {
    let dir = match std::env::var("TEST_TMPDIR") {
        Ok(d) => format!("{}/packed_arrays", d),
        Err(_) => panic!("missing TEST_TMPDIR"),
    };
    let mut db = match Engine::open(&dir, Options { frames: 64, ..Options::default() }) {
        Ok(e) => e,
        Err(e) => panic!("open failed: {:?}", e),
    };
    // Without a file to put rows in, an image keeps no arrays.
    let budget = match Budget::new(1 << 28).with_scratch(&format!("{}/scratch",dir),1 << 28) { Ok(b) => b, Err(e) => panic!("{:?}",e) };
    // In the middle there are only NULLs, and each part has texts of its own.
    let made = run(&mut db, "create table t(id int, a int, n numeric(12,2), x text, f float8, e int); \
        insert into t select g, case when g between 9000 and 14000 then null else g*37%911 end, \
            case when g between 9000 and 14000 then null else (g*7919%5003)/100.0 end, \
            case when g between 9000 and 14000 then null when g%5=0 then 'z' else 'w'||g/3000||'-'||g%40 end, \
            case when g%977=0 then 'NaN'::float8 else g%13 end, null from generate_series(1,26000) g; \
        create table k(a int, g int); insert into k select g*3, g%4 from generate_series(0,200) g; insert into k values (null,1); analyze t; analyze k");
    if let Err(e) = made { panic!("{:?}",e); }
    let queries = [
        "select count(*) from T where a > 500 and n < 20",
        "select count(*), sum(a), min(n), max(x) from T where a is null or n > 49",
        "select count(*) from T where a in (1,2,3,5,8,13,21,34,55,89,144,233,377,610)",
        "select count(*), count(e), sum(e) from T where e is null and a not in (4,7)",
        "select count(*) from T where x like '%3-1%' or x = 'z'",
        "select x, count(*), sum(n) from T group by x order by x",
        "select id, x, a from T order by x desc, a, id limit 30",
        "select id, x, a from T order by x desc nulls last, a nulls first, id limit 30",
        "select id, x, n from T order by x, n desc, id limit 7",
        "select id, a from T order by a desc nulls last, id limit 100",
        "select count(*), min(f), max(f), sum(a) from T where f > 11",
        "select count(*), sum(a) from T where exists (select 1 from k where k.a = T.a)",
        "select count(*), sum(id) from T where not exists (select 1 from k where k.a = T.a and k.g = 2) and n < 45",
        "select count(*) from T where not exists (select 1 from k where k.a = T.e)",
        "select sum(a * 2147483) from T where a > 900",
        "select count(*) from T where 100 / (a - 300) > 1",
    ];
    let mut both = Vec::new();
    for q in queries {
        both.push(q.replace("T.","t.").replace("from T","from t"));
        both.push(q.replace("T.","t.").replace("from T","from (select * from t offset 0) t"));
    }
    for change in ["", "update t set x = 'new'||id%70, a = a + 1 where id between 3000 and 3400", "update t set x = 'other'||id%90 where id between 17000 and 19000",
        "delete from t where id%450 = 0", "update t set a = null, x = null, n = 1 where id between 20000 and 24500", "alter table t add z int default 4"] {
        if !change.is_empty() { if let Err(e) = run(&mut db,change) { panic!("{:?}",e); } }
        for (at,pair) in asked(&mut db,&budget,&both).chunks(2).enumerate() {
            let [arrays,rows] = pair else { panic!("a query alone") };
            assert!(arrays == rows,"{} after {}: {:?} for {:?}",queries[at % queries.len()],change,arrays,rows);
        }
    }
    // The division is asked before the dearer condition lets go of its row, and
    // after the cheaper one has, however they are written.
    let known = "select count(*) from t where not exists (select 1 from k where k.a = t.a and k.g = 2)";
    let early = format!("{} and a * 0 + 0 + 0 = 5 and 100 / (a - 300) > 1",known);
    for found in asked(&mut db,&budget,&[early]) { assert!(found == Err("22012"),"{:?}",found); }
    let late = format!("{} and 100 / (a - 300) > 1 and n = 0.005",known);
    for found in asked(&mut db,&budget,&[late]) { assert!(found == Ok(vec![vec![Some("0".to_string())]]),"{:?}",found); }
}
