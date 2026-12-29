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
    // Most of a large image is in the files.
    assert!(budget.total() > 1 << 20 || budget.spilled() > 1 << 20);
    assert!(db.end_batch(false).is_ok());
    all
}

#[test]
fn packed_arrays_answer_like_rows() { compared("ample",1 << 28); }

/// There is memory for a small part of the rows.
#[test]
fn packed_arrays_without_their_rows_answer_like_rows() { compared("scarce",1 << 20); }

fn compared(name: &str, memory: usize) {
    let dir = match std::env::var("TEST_TMPDIR") {
        Ok(d) => format!("{}/packed_{}", d, name),
        Err(_) => panic!("missing TEST_TMPDIR"),
    };
    let mut db = match Engine::open(&dir, Options { frames: 64, ..Options::default() }) {
        Ok(e) => e,
        Err(e) => panic!("open failed: {:?}", e),
    };
    // Without a file to put rows in, an image keeps no arrays.
    let budget = match Budget::new(memory).with_scratch(&format!("{}/scratch",dir),1 << 28) { Ok(b) => b, Err(e) => panic!("{:?}",e) };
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
        // Groups that the number of one column tells, and totals without any.
        "select a, count(*), count(n), sum(n), sum(id), min(n), max(id) from T group by a order by a",
        "select a, sum(case when n > 20 then id else 0 end), sum(case when n > 20 then n else 0 end), sum(case when x = 'z' then 5 end), count(case when id % 2 = 0 then 1 end) from T group by a order by a",
        "select a, sum(a * id), sum(id * n), avg(n * 3) from T where id > 40 and n > 0.5 group by a order by a",
        "select a % 10 b, count(*), sum(id) from T group by b order by b",
        "select a % 10 b, sum(id) s from T where n > 1 group by b order by s desc limit 3",
        "select a, sum(id) s from T group by a order by s desc, a limit 5",
        "select a, count(*) from T group by a order by 2, a desc nulls last limit 7",
        "select a, count(*) from T group by a order by 2 desc, a nulls first limit 40",
        "select id, count(*), sum(id) from T group by id order by 2, id desc limit 5",
        "select id, count(*), sum(id) from T where a > 3 group by id order by 3 desc limit 5",
        "select id, sum(a) from T group by id order by 2 desc nulls last, id limit 5",
        "select sum(id), min(id), max(a), count(a), avg(n), count(*) from T",
        "select min(a), max(n), avg(n), sum(id * a) from T where id < 8000 or a = 3",
        "select count(distinct a), count(distinct id) from T where a in (7,8)",
        // Threads add floating-point numbers in another order, one alone doesn't.
        "select round(stddev(a::float8)::numeric,8), round(var_pop(n::float8)::numeric,8) from T where id < 8000 or a = 3",
        "set max_parallel_workers_per_gather = 0",
        "select min(a), stddev(a::float8), var_pop(n::float8), avg(n) from T where id < 8000 or a = 3",
        "select stddev(a::float8), var_samp(n::float8), count(distinct a) from T",
        "select k.g, count(*), sum(T.n) from T join k on k.a = T.a group by k.g order by k.g",
        "set max_parallel_workers_per_gather = 2",
        "select count(distinct a), count(distinct id), count(distinct n) from T",
        "select sum(a), min(a), max(a), count(a), stddev(a::float8), count(distinct a) from T where id between 9100 and 13900",
        "select count(*), sum(T.id) from T join k on k.a = T.a",
        "select k.g, count(*), sum(T.n), min(T.id) from T join k on k.a = T.a group by k.g order by k.g",
        "select k.g, count(*), sum(T.id) from T left join k on k.a = T.a group by k.g order by k.g",
        "select count(*), sum(T.n) from T join k on k.a = T.a and k.g = 2 where T.id > 500",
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
        assert!(budget.live() <= budget.limit());
    }
    // The division is asked before the dearer condition lets go of its row, and
    // after the cheaper one has, however they are written.
    let known = "select count(*) from t where not exists (select 1 from k where k.a = t.a and k.g = 2)";
    let early = format!("{} and a * 0 + 0 + 0 = 5 and 100 / (a - 300) > 1",known);
    for found in asked(&mut db,&budget,&[early]) { assert!(found == Err("22012"),"{:?}",found); }
    let late = format!("{} and 100 / (a - 300) > 1 and n = 0.005",known);
    for found in asked(&mut db,&budget,&[late]) { assert!(found == Ok(vec![vec![Some("0".to_string())]]),"{:?}",found); }
}
