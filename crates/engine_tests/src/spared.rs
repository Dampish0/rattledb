//! What a query doesn't have to read. The plans here are those that a query
//! of an application gets on a table of some size: each of them would read
//! all of a table if the rule that it stands for were missing.
use engine::Engine;
use store::{Budget, Options};

fn run(e: &mut Engine, text: &str) {
    let all = match sql::parse(text) { Ok(all) => all, Err(x) => panic!("{}: {:?}", text, x) };
    for s in &all { if let Err(x) = e.execute(s) { panic!("{}: {:?}", text, x); } }
}

/// What `text` gives in a session that only reads, from an image of the store
/// as sessions of a server do: that knows how large the tables are.
fn rows(e: &mut Engine, text: &str) -> Vec<Vec<Option<String>>> {
    let all = match sql::parse(text) { Ok(all) => all, Err(x) => panic!("{}: {:?}", text, x) };
    let Some(statement) = all.first() else { panic!("no statement") };
    let budget = Budget::new(1 << 30);
    assert!(e.begin_batch().is_ok());
    let image = match e.candidate(None, &budget, 1, 1) { Ok(Some(image)) => image, _ => panic!("no image") };
    assert!(e.end_batch(true).is_ok() && e.pin(image).is_ok());
    let found = match e.execute(statement) { Ok(r) => r.rows, Err(x) => panic!("{}: {:?}", text, x) };
    assert!(e.end_batch(false).is_ok());
    found
}

/// What a statement that writes gives.
fn written(e: &mut Engine, text: &str) -> Vec<Vec<Option<String>>> {
    let all = match sql::parse(text) { Ok(all) => all, Err(x) => panic!("{}: {:?}", text, x) };
    let Some(statement) = all.first() else { panic!("no statement") };
    match e.execute(statement) { Ok(r) => r.rows, Err(x) => panic!("{}: {:?}", text, x) }
}

fn lines(e: &mut Engine, text: &str) -> String {
    rows(e, text).into_iter().map(|mut r| r.pop().flatten().unwrap_or_default()).collect::<Vec<_>>().join("\n")
}

fn shows(e: &mut Engine, query: &str, plan: &str) {
    let found = lines(e, &format!("EXPLAIN {}", query));
    assert!(found == plan, "{}\n{}", query, found);
}

/// Tables of an application: people of four tenants, their posts, the tags of
/// these, and older posts.
fn database(name: &str) -> Engine {
    let dir = match std::env::var("TEST_TMPDIR") { Ok(dir) => format!("{}/{}", dir, name), Err(_) => panic!("missing TEST_TMPDIR") };
    let mut e = match Engine::open(&dir, Options::default()) { Ok(e) => e, Err(x) => panic!("open failed: {:?}", x) };
    run(&mut e, "CREATE TABLE u(tenant int, id int, name text, team int, PRIMARY KEY(tenant,id));
        CREATE TABLE p(id int PRIMARY KEY, tenant int, author int, state text, score int, made int, gone boolean);
        CREATE TABLE t(post int, tag int, PRIMARY KEY(post,tag)); CREATE TABLE g(id int PRIMARY KEY, name text);
        CREATE TABLE o(id int PRIMARY KEY, tenant int, made int); CREATE TABLE few(k int, n int);
        INSERT INTO u SELECT i%4,i,'u'||i,i%50 FROM generate_series(1,6000) i;
        INSERT INTO p SELECT i,i%4,i*7%6000,CASE WHEN i%100=0 THEN 'open' ELSE 'shut' END,i*31%5000,i*37%24000,i%20=0 FROM generate_series(1,24000) i;
        INSERT INTO t SELECT i,i*17%2000 FROM generate_series(1,24000) i; INSERT INTO g SELECT i,'g'||i FROM generate_series(0,1999) i;
        INSERT INTO o SELECT i,i%4,i FROM generate_series(24001,30000) i; INSERT INTO few VALUES (5,1),(6,2),(NULL,3);
        CREATE INDEX p_tenant ON p(tenant,made DESC); CREATE INDEX p_author ON p(author) WHERE NOT gone; CREATE INDEX p_score ON p(score);
        CREATE INDEX p_open ON p(made) WHERE state <> 'shut'; CREATE INDEX t_tag ON t(tag)");
    e
}

/// A constant is a part of the key that a join looks for, and what is equal
/// to a constant is one.
#[test]
fn joins_know_constants() {
    let mut e = database("joins_know_constants");
    shows(&mut e, "SELECT p.id, u.name FROM p JOIN u ON u.id = p.author WHERE u.tenant = 1 AND p.id < 9", "Nested Loop
  ->  Index Scan using p_pkey on p
        Index Cond: (id < 9)
  ->  Index Scan using u_pkey on u
        Index Cond: ((tenant = 1) AND (id = p.author))");
    shows(&mut e, "SELECT p.id, t.tag FROM p JOIN t ON t.post = p.id WHERE p.id = 77", "Hash Join
  Hash Cond: (p.id = t.post)
  ->  Index Scan using p_pkey on p
        Index Cond: (id = 77)
  ->  Hash
        ->  Index Scan using t_pkey on t
              Index Cond: (post = 77)");
    shows(&mut e, "SELECT u.name FROM u WHERE (tenant, id) IN ((1, 1), (2, 6))", "Index Scan using u_pkey on u
  Index Cond: (((tenant = 1) AND (id = 1)) OR ((tenant = 2) AND (id = 6)))");
    assert!(e.close().is_ok());
}

/// Joins begin where few rows are, wherever that is written.
#[test]
fn joins_begin_with_few_rows() {
    let mut e = database("joins_begin_with_few_rows");
    let plan = lines(&mut e, "EXPLAIN SELECT p.id FROM p JOIN t ON t.post = p.id JOIN g ON g.id = t.tag WHERE g.id = 18");
    assert!(!plan.contains("Seq Scan") && plan.contains("Index Cond: (tag = 18)") && plan.contains("Index Cond: (id = t.post)"), "{}", plan);
    // A partial index serves a join that has its condition.
    let plan = lines(&mut e, "EXPLAIN SELECT u.id, p.id FROM u JOIN p ON p.author = u.id AND NOT p.gone WHERE u.tenant = 1 AND u.id < 300");
    assert!(plan.contains("Index Scan using p_author on p\n        Index Cond: (author = u.id)"), "{}", plan);
    let plan = lines(&mut e, "EXPLAIN SELECT u.id, p.id FROM u JOIN p ON p.author = u.id WHERE u.tenant = 1 AND u.id < 300");
    assert!(!plan.contains("p_author"), "{}", plan);
    // The rows to change are looked up by those that say how.
    shows(&mut e, "UPDATE p SET score = f.n FROM few f WHERE p.id = f.k", "Update on p
  ->  Nested Loop
        ->  Seq Scan on few f
        ->  Index Scan using p_pkey on p
              Index Cond: (id = f.k)");
    shows(&mut e, "DELETE FROM t USING few f WHERE t.post = f.k AND t.tag > 3", "Delete on t
  ->  Nested Loop
        ->  Seq Scan on few f
        ->  Index Scan using t_pkey on t
              Index Cond: (post = f.k)
              Filter: (tag > 3)");
    assert!(e.close().is_ok());
}

/// The first rows of an order, and the least and the greatest, come from an
/// index that has it, or a part of it.
#[test]
fn first_rows_come_first() {
    let mut e = database("first_rows_come_first");
    shows(&mut e, "SELECT p.id, u.name FROM p JOIN u ON u.tenant = p.tenant AND u.id = p.author WHERE p.tenant = 2 ORDER BY p.made DESC, p.id LIMIT 7", "Limit
  ->  Incremental Sort
        Sort Key: p.made DESC, p.id
        Presorted Key: p.made DESC
        ->  Nested Loop
              ->  Index Scan using p_tenant on p
                    Index Cond: (tenant = 2)
              ->  Index Scan using u_pkey on u
                    Index Cond: ((tenant = 2) AND (id = p.author))");
    // The condition that no index answers is tested first, as in PostgreSQL.
    shows(&mut e, "SELECT id FROM p WHERE tenant = 1 AND state LIKE '%pen' ORDER BY made DESC, id LIMIT 5", "Limit
  ->  Incremental Sort
        Sort Key: made DESC, id
        Presorted Key: made DESC
        ->  Index Scan using p_tenant on p
              Index Cond: (tenant = 1)
              Filter: (state ~~ '%pen'::text)");
    shows(&mut e, "SELECT max(made) FROM p WHERE tenant = 3", "Result
  InitPlan 1
    ->  Limit
          ->  Index Scan using p_tenant on p
                Index Cond: (tenant = 3)");
    assert!(e.close().is_ok());
}

/// Conditions on what a sub-query gives reach the tables that it reads, but
/// never past a LIMIT or into a part of a partition.
#[test]
fn conditions_reach_into_queries() {
    let mut e = database("conditions_reach_into_queries");
    for (query, reached) in [("SELECT * FROM (SELECT id, made FROM p UNION ALL SELECT id, made FROM o) x WHERE id = 77", true),
        ("SELECT * FROM (SELECT post, tag, row_number() OVER (PARTITION BY post ORDER BY tag DESC) n FROM t) x WHERE post = 77 AND n = 1", true),
        ("SELECT * FROM (SELECT post, max(tag) m FROM t GROUP BY post) x WHERE post = 77 AND m > 1", true),
        ("SELECT * FROM (SELECT DISTINCT ON (post) post, tag FROM t ORDER BY post, tag DESC) x WHERE post = 77", true),
        ("SELECT * FROM (SELECT post, tag, row_number() OVER (PARTITION BY post ORDER BY tag DESC) n FROM t) x WHERE tag = 77", false),
        ("SELECT * FROM (SELECT post, max(tag) m FROM t GROUP BY post LIMIT 100) x WHERE post = 77", false),
        ("SELECT * FROM (SELECT DISTINCT ON (post) post, tag FROM t ORDER BY post, tag DESC) x WHERE tag = 77", false)] {
        let plan = lines(&mut e, &format!("EXPLAIN {}", query));
        assert!(plan.contains("Seq Scan") != reached, "{}\n{}", query, plan);
    }
    // Alternatives that no row can be there for leave the others to an index.
    let plan = lines(&mut e, "EXPLAIN SELECT id FROM p WHERE (7 IS NULL OR score = 7)");
    assert!(plan.contains("p_score"), "{}", plan);
    // A value that passes the condition of a partial index is enough for it.
    let plan = lines(&mut e, "EXPLAIN SELECT id FROM p WHERE state = 'open' AND made = 5");
    assert!(plan.contains("p_open"), "{}", plan);
    let plan = lines(&mut e, "EXPLAIN SELECT id FROM p WHERE state = 'shut' AND made = 5");
    assert!(!plan.contains("p_open"), "{}", plan);
    assert!(e.close().is_ok());
}

/// The rows on the left side say which groups a sub-query has to make. No
/// plan shows that, so the rows that are read are counted.
#[test]
fn keys_reach_into_groups() {
    let mut e = database("keys_reach_into_groups");
    let read = |e: &mut Engine| -> i64 {
        let found = rows(e, "SELECT coalesce(seq_tup_read, 0) + coalesce(idx_tup_fetch, 0) FROM pg_stat_user_tables WHERE relname = 't'");
        found.into_iter().flatten().flatten().next().and_then(|n| n.parse().ok()).unwrap_or(i64::MAX)
    };
    for join in ["LEFT JOIN", "JOIN"] {
        let before = read(&mut e);
        let found = rows(&mut e, &format!("SELECT f.n, x.m FROM few f {} (SELECT post, max(tag) m FROM t GROUP BY post) x ON x.post = f.k ORDER BY 1", join));
        assert!(found.len() == if join == "JOIN" { 2 } else { 3 } && found.first() == Some(&vec![Some("1".to_string()), Some("85".to_string())]));
        let more = read(&mut e).saturating_sub(before);
        assert!(more < 100, "{}: {} rows read", join, more);
    }
    assert!(e.close().is_ok());
}

/// An index that finds many rows for each key is given up for one read of the
/// table before it has found as many as that has. With few rows for each, or
/// if the first rows are enough, it isn't. The rows and their order stay.
#[test]
fn common_keys_read_the_table_once() {
    let mut e = database("common_keys_read_the_table_once");
    run(&mut e, "CREATE TABLE big(id int PRIMARY KEY, many int, few int, part int); CREATE TABLE ask(id int PRIMARY KEY, many int, few int, part int);
        INSERT INTO big SELECT i,i*7%20,i*7%6000,i*7%15 FROM generate_series(1,30000) i; INSERT INTO ask SELECT i,i%25,i,i%15 FROM generate_series(1,300) i;
        CREATE INDEX big_many ON big(many); CREATE INDEX big_few ON big(few); CREATE INDEX big_part ON big(part)");
    let read = |e: &mut Engine| -> i64 {
        let found = rows(e, "SELECT coalesce(seq_tup_read, 0) FROM pg_stat_user_tables WHERE relname = 'big'");
        found.into_iter().flatten().flatten().next().and_then(|n| n.parse().ok()).unwrap_or(i64::MAX)
    };
    // How many rows are read other than by an index. The first finds just more
    // than the table has: only a look ahead shows that before the last key.
    for (query, count, all) in [("SELECT count(b.id) FROM ask a LEFT JOIN big b ON b.part = a.part WHERE a.id < 17", 32_000, 30_000),
        ("SELECT count(b.id) FROM ask a LEFT JOIN big b ON b.many = a.many", 360_000, 30_000),
        ("SELECT count(b.id) FROM ask a JOIN big b ON b.many = a.many", 360_000, 30_000),
        ("SELECT count(b.id) FROM ask a LEFT JOIN big b ON b.many = a.many AND b.few = 7", 60, 30_000),
        ("SELECT count(b.id) FROM ask a LEFT JOIN big b ON b.few = a.few", 1_500, 0),
        ("SELECT count(b.id) FROM ask a JOIN big b ON b.few = a.few", 1_500, 0),
        ("SELECT count(b.id) FROM ask a LEFT JOIN big b ON b.many = a.many WHERE a.id < 5", 6_000, 0),
        ("SELECT count(*) FROM (SELECT b.id FROM ask a LEFT JOIN big b ON b.many = a.many LIMIT 9000) x", 9_000, 0)] {
        let before = read(&mut e);
        let found = lines(&mut e, query);
        let more = read(&mut e).saturating_sub(before);
        assert!(found == count.to_string() && more == all, "{}: {}, {} rows read", query, found, more);
    }
    // Rows come in the order that the index gives, before and after the change.
    let found = rows(&mut e, "SELECT a.id, b.id FROM ask a LEFT JOIN big b ON b.many = a.many");
    let number = |v: Option<&Option<String>>| v.and_then(|v| v.as_ref()).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    let pairs: Vec<(i64, i64)> = found.iter().map(|r| (number(r.first()), number(r.get(1)))).collect();
    assert!(pairs.len() == 360_060 && pairs.windows(2).all(|w| w.first() < w.get(1)));
    assert!(e.close().is_ok());
}

/// A value that most rows have is no reason to read them by an index.
#[test]
fn common_values_read_the_table() {
    let mut e = database("common_values_read_the_table");
    run(&mut e, "CREATE INDEX p_state ON p(state)");
    shows(&mut e, "SELECT score FROM p WHERE state = 'shut'", "Seq Scan on p
  Filter: (state = 'shut'::text)");
    shows(&mut e, "SELECT score FROM p WHERE state = 'open'", "Index Scan using p_state on p
  Index Cond: (state = 'open'::text)");
    // Many rows that look for a key are worth a hash table.
    let plan = lines(&mut e, "EXPLAIN SELECT p.id, u.name FROM p JOIN u ON u.id = p.author AND u.tenant = p.tenant WHERE p.state = 'shut'");
    assert!(plan.contains("Hash Join") && plan.contains("Seq Scan on p"), "{}", plan);
    assert!(e.close().is_ok());
}

/// The rows of one patient are few, and only one index knows that. Those by
/// clinic and by doctor would find the rows of all patients.
#[test]
fn an_index_finds_more_than_the_filter_keeps() {
    let mut e = database("an_index_finds_more_than_the_filter_keeps");
    run(&mut e, "CREATE TABLE clinic(id int PRIMARY KEY, name text); CREATE TABLE doctor(id int PRIMARY KEY, name text, town int);
        CREATE TABLE visit(id int PRIMARY KEY, patient int, doctor int, clinic int, made int, state text);
        INSERT INTO clinic SELECT i,'c'||i FROM generate_series(1,120) i; INSERT INTO doctor SELECT i,'d'||i,i%100 FROM generate_series(1,900) i;
        INSERT INTO visit SELECT i,CASE WHEN i%100=0 THEN 7 ELSE i%4000 END,i*7%900+1,i*11%120+1,i,CASE i%3 WHEN 0 THEN 'booked' ELSE 'done' END FROM generate_series(1,40000) i;
        CREATE INDEX visit_patient ON visit(patient); CREATE INDEX visit_doctor ON visit(doctor,made); CREATE INDEX visit_clinic ON visit(clinic,made)");
    let plan = lines(&mut e, "EXPLAIN SELECT visit.id, doctor.name, clinic.name FROM visit JOIN doctor ON visit.doctor = doctor.id JOIN clinic ON visit.clinic = clinic.id
        WHERE visit.patient = 7 ORDER BY visit.made DESC, visit.id DESC");
    assert!(plan.contains("Index Cond: (patient = 7)") && !plan.contains("visit_clinic") && !plan.contains("visit_doctor"), "{}", plan);
    // One doctor in a hundred: their visits are far fewer than half of all.
    run(&mut e, "CREATE INDEX visit_state ON visit(state)");
    let plan = lines(&mut e, "EXPLAIN SELECT count(*) FROM visit JOIN doctor ON visit.doctor = doctor.id JOIN clinic ON visit.clinic = clinic.id
        WHERE visit.state = 'booked' AND doctor.town = 5");
    assert!(plan.contains("visit_doctor") && !plan.contains("visit_state"), "{}", plan);
    // Here the state leaves fewer rows than the doctors have, which shows only while these are looked up.
    run(&mut e, "UPDATE visit SET state = 'late' WHERE id % 16 = 0");
    let late = "SELECT count(*), sum(visit.id) FROM visit JOIN doctor ON visit.doctor = doctor.id WHERE visit.state = 'late' AND doctor.town < 20";
    let gone = "SELECT count(*), sum(id) FROM visit WHERE state = 'gone'";
    let expected = lines(&mut e, late);
    run(&mut e, "UPDATE visit SET state = 'gone' FROM doctor WHERE visit.doctor = doctor.id AND visit.state = 'late' AND doctor.town < 20");
    let (left, moved) = (lines(&mut e, "SELECT count(*) FROM visit WHERE state = 'late'"), lines(&mut e, gone));
    assert!(moved == expected && left == "2000", "{} {} {}", moved, expected, left);
    assert!(e.close().is_ok());
}

/// A fifth of the few towns are open, and they were written last. The first
/// rows of the pages say that none is, for which the order asked for is wrong.
#[test]
fn a_small_table_is_sampled_all_over() {
    let mut e = database("a_small_table_is_sampled_all_over");
    run(&mut e, "CREATE TABLE town(id int PRIMARY KEY, state text); CREATE TABLE stay(id int PRIMARY KEY, town int, state text);
        INSERT INTO town SELECT i,CASE WHEN i>240 THEN 'x' ELSE 'y' END FROM generate_series(1,300) i;
        INSERT INTO stay SELECT i,i*7%300+1,CASE i%3 WHEN 0 THEN 'booked' ELSE 'done' END FROM generate_series(1,30000) i;
        CREATE INDEX stay_town ON stay(town); CREATE INDEX stay_state ON stay(state)");
    let plan = lines(&mut e, "EXPLAIN SELECT v.id FROM stay v JOIN town k ON k.id = v.town WHERE k.state = 'x' AND v.state = 'booked' ORDER BY v.id DESC LIMIT 10");
    assert!(plan.contains("stay_pkey") && !plan.contains("Sort"), "{}", plan);
    assert!(e.close().is_ok());
}

/// A server that has just started, or whose database is larger than the memory
/// for its images, has to estimate how large a table is. These statements run
/// without an image. The plans are those that the exact number gives.
#[test]
fn sizes_are_estimated() {
    let mut e = database("sizes_are_estimated");
    for query in [
        "SELECT p.id, u.name FROM p JOIN u ON u.tenant = p.tenant AND u.id = p.author WHERE p.tenant = 1 ORDER BY p.made DESC, p.id LIMIT 5",
        "SELECT p.id FROM p JOIN t ON t.post = p.id JOIN g ON g.id = t.tag WHERE g.name = 'g7' ORDER BY p.id",
        "SELECT p.made FROM p WHERE p.tenant = 1 AND p.score = 31",
    ] {
        let text = format!("EXPLAIN {}", query);
        let known = lines(&mut e, &text);
        let all = match sql::parse(&text) { Ok(all) => all, Err(x) => panic!("{}: {:?}", text, x) };
        let Some(statement) = all.first() else { panic!("no statement") };
        let found = match e.execute(statement) { Ok(r) => r.rows, Err(x) => panic!("{}: {:?}", text, x) };
        let found = found.into_iter().map(|mut r| r.pop().flatten().unwrap_or_default()).collect::<Vec<_>>().join("\n");
        assert!(found == known, "{}\nestimated:\n{}\nknown:\n{}", query, found, known);
        assert!(known.contains("Index"), "{}", known);
    }
}

/// A search that finds few rows is where a query begins, also in a join or
/// where another index has the order of a LIMIT. One that finds many isn't.
#[test]
fn searches_come_first() {
    let mut e = database("searches_come_first");
    run(&mut e, "CREATE TABLE m(id int PRIMARY KEY, room int, body text, tags int[], j jsonb);
        INSERT INTO m SELECT i,i%300,CASE WHEN i%6000=7 THEN 'a rare word' WHEN i%2=0 THEN 'a common word' ELSE 'nothing' END,
            ARRAY[CASE WHEN i%6000=7 THEN 1 ELSE 2 END],jsonb_build_object('k',CASE WHEN i%6000=7 THEN 1 ELSE 2 END) FROM generate_series(1,24000) i;
        CREATE INDEX m_room ON m(room); CREATE INDEX m_body ON m USING gin (to_tsvector('simple',body));
        CREATE INDEX m_tags ON m USING gin (tags); CREATE INDEX m_j ON m USING gin (j)");
    let search = |word: &str| format!("to_tsvector('simple', m.body) @@ plainto_tsquery('simple', '{}')", word);
    for (test, index, few) in [(search("rare"), "m_body", true), (search("absent"), "m_body", true), (search("common"), "m_body", false),
        ("m.tags @> ARRAY[1]".to_string(), "m_tags", true), ("m.tags @> ARRAY[2]".to_string(), "m_tags", false), ("m.j @> '{\"k\": 1}'".to_string(), "m_j", true)] {
        let index = format!("Bitmap Index Scan on {}", index);
        for from in ["m JOIN g ON g.id = m.room", "g JOIN m ON g.id = m.room", "m LEFT JOIN g ON g.id = m.room", "g, m"] {
            let more = if from == "g, m" { " AND g.id = m.room" } else { "" };
            let plan = lines(&mut e, &format!("EXPLAIN SELECT m.id, g.name FROM {} WHERE g.id < 200 AND {}{} ORDER BY m.id DESC LIMIT 20", from, test, more));
            assert!(plan.contains(&index) == few && plan.contains("Seq Scan on m") <= !few, "{} {}\n{}", from, test, plan);
        }
    }
    // The order of the primary key would find these four at the ends of the table.
    let plan = lines(&mut e, "EXPLAIN SELECT id FROM m WHERE j @> '{\"k\": 1}' ORDER BY id LIMIT 3");
    assert!(plan.contains("Bitmap Index Scan on m_j"), "{}", plan);
    let plan = lines(&mut e, "EXPLAIN SELECT id FROM m WHERE j @> '{\"k\": 2}' ORDER BY id LIMIT 3");
    assert!(plan.contains("Index Scan using m_pkey"), "{}", plan);
    // A join that can lack the row doesn't test it before.
    let plan = lines(&mut e, &format!("EXPLAIN SELECT g.id FROM g LEFT JOIN m ON g.id = m.room WHERE {} IS NULL", search("rare")));
    assert!(!plan.contains("m_body"), "{}", plan);
    let found = rows(&mut e, &format!("SELECT m.id, g.name FROM m JOIN g ON g.id = m.room WHERE {} ORDER BY m.id DESC LIMIT 3", search("rare")));
    let found: Vec<String> = found.into_iter().flatten().flatten().collect();
    assert!(found == ["18007", "g7", "12007", "g7", "6007", "g7"], "{:?}", found);
    assert!(e.close().is_ok());
}

/// UPDATE … FROM and DELETE … USING begin with the target if its own index
/// finds few rows, and look the other table's up by their key.
#[test]
fn targets_come_first() {
    let mut e = database("targets_come_first");
    run(&mut e, "CREATE TABLE msg(id int PRIMARY KEY, room int, body text);
        CREATE TABLE seen(id int PRIMARY KEY, msg bigint, who int, at int);
        INSERT INTO msg SELECT i,i%2,'m'||i FROM generate_series(1,20000) i;
        INSERT INTO seen SELECT i,CASE WHEN i%5000=3 THEN NULL ELSE i*3 END,CASE WHEN i>9000 THEN 1 ELSE i%1000+2 END,CASE WHEN i%2000=5 THEN 1 END FROM generate_series(1,10000) i;
        CREATE INDEX msg_room ON msg(room); CREATE INDEX seen_who ON seen(who) WHERE at IS NULL; CREATE INDEX seen_msg ON seen(msg)");
    let update = |who: &str, more: &str| format!("UPDATE seen n SET at = m.id FROM msg m WHERE m.id = n.msg AND m.room = 1 AND n.who = {} AND n.at IS NULL{} RETURNING n.id, n.at, m.body", who, more);
    shows(&mut e, &update("5", ""), "Update on seen n
  ->  Nested Loop
        ->  Index Scan using seen_who on seen n
              Index Cond: (who = 5)
        ->  Index Scan using msg_pkey on msg m
              Index Cond: (id = n.msg)
              Filter: (room = 1)");
    let delete = "DELETE FROM seen n USING msg m WHERE n.msg = m.id AND m.body <> 'm9' AND n.who = 8 AND n.at IS NULL";
    let plan = lines(&mut e, &format!("EXPLAIN {}", delete));
    assert!(plan.contains("Index Scan using seen_who on seen n") && plan.contains("Index Scan using msg_pkey on msg m"), "{}", plan);
    // Not without an index of the target, for few rows of the other table, or for a key that isn't unique.
    for other in ["UPDATE seen n SET at = 1 FROM msg m WHERE m.id = n.msg AND m.room = 1 AND n.at = 1".to_string(), update("5", " AND m.id = 3009"),
        "UPDATE seen n SET at = 1 FROM msg m WHERE m.room = n.msg AND n.who = 5 AND n.at IS NULL".to_string()] {
        let plan = lines(&mut e, &format!("EXPLAIN {}", other));
        assert!(!plan.contains("msg_pkey on msg m\n              Index Cond: (id = n.msg)"), "{}", plan);
    }
    // `who = 5` are 3, 1003 and so on. 3 and 5003 have no message, and those of 7003 and 8003 don't exist.
    let texts = |rows: Vec<Vec<Option<String>>>| rows.into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or("NULL".to_string())).collect::<Vec<String>>().join(" ")).collect::<Vec<String>>();
    let mut found = texts(written(&mut e, &update("5", "")));
    found.sort();
    assert!(found == ["1003 3009 m3009", "2003 6009 m6009", "3003 9009 m9009", "4003 12009 m12009", "6003 18009 m18009"], "{:?}", found);
    assert!(written(&mut e, &update("5", "")).is_empty() && written(&mut e, &update("70000", "")).is_empty());
    run(&mut e, delete);
    let left = texts(rows(&mut e, "SELECT id FROM seen WHERE who = 8 ORDER BY id"));
    assert!(left == ["7006", "8006"], "{:?}", left);
    assert!(e.close().is_ok());
}

/// The index of a target finds all rows that match the other table, also if
/// the target's own conditions leave fewer than the index has for a key.
#[test]
fn targets_are_complete() {
    let mut e = database("targets_are_complete");
    run(&mut e, "CREATE TABLE rooms(id int PRIMARY KEY); INSERT INTO rooms SELECT generate_series(1,3);
        CREATE TABLE posts(id int PRIMARY KEY, room int, n int);
        INSERT INTO posts SELECT i,CASE WHEN i%41<>0 THEN i%5 END,i%7 FROM generate_series(1,300) i");
    for index in ["(room)", "(room, id)", "(room, id DESC)", "(room, n)"] {
        run(&mut e, &format!("CREATE INDEX m_room ON posts{}", index));
        for own in ["m.id < 26", "m.id > 270", "m.id BETWEEN 100 AND 120", "m.n < 3", "m.id = 7"] {
            let ids = |rows: Vec<Vec<Option<String>>>| { let mut ids: Vec<String> = rows.into_iter().flatten().flatten().collect(); ids.sort(); ids };
            let want = ids(rows(&mut e, &format!("SELECT m.id FROM posts m, rooms g WHERE g.id + 0 = m.room + 0 AND {}", own)));
            assert!(!want.is_empty());
            for write in ["DELETE FROM posts m USING rooms g WHERE", "UPDATE posts m SET n = -1 FROM rooms g WHERE"] {
                run(&mut e, "BEGIN");
                let got = ids(written(&mut e, &format!("{} g.id = m.room AND {} RETURNING m.id", write, own)));
                run(&mut e, "ROLLBACK");
                assert!(got == want, "{} {} {}: {:?} {:?}", index, write, own, got, want);
            }
        }
        run(&mut e, "DROP INDEX m_room");
    }
    assert!(e.close().is_ok());
}

/// The latest row of a key up to a day, asked for beside each row of another
/// table, is one short read of an index and not all rows of the key. It gives
/// what a sort of these gives, which `day + 0` stands for.
#[test]
fn latest_rows_are_read_alone() {
    let mut e = database("latest_rows_are_read_alone");
    run(&mut e, "CREATE TABLE r(k int, day int, rate int, PRIMARY KEY(k,day)); CREATE TABLE s(k int, day int); CREATE TABLE ask(id int PRIMARY KEY, k int, day int);
        INSERT INTO r SELECT i%12,i/12*2,i FROM generate_series(0,11999) i;
        INSERT INTO s SELECT i%12,i/60 FROM generate_series(0,11999) i; INSERT INTO s VALUES (1,NULL),(1,NULL),(NULL,1); CREATE INDEX s_k ON s(k,day);
        INSERT INTO ask SELECT i,CASE WHEN i%50<>9 THEN i%14 END,CASE WHEN i%60<>7 THEN i*37%2100-50 END FROM generate_series(1,600) i");
    let read = |e: &mut Engine, table: &str| -> i64 {
        let found = rows(e, &format!("SELECT coalesce(seq_tup_read, 0) + coalesce(idx_tup_fetch, 0) FROM pg_stat_user_tables WHERE relname = '{}'", table));
        found.into_iter().flatten().flatten().next().and_then(|n| n.parse().ok()).unwrap_or(i64::MAX)
    };
    for table in ["r", "s"] {
        for (test, order, limit) in [("x.day <= a.day", "DESC", 1), ("x.day < a.day", "DESC", 1), ("x.day <= a.day", "DESC", 5), ("x.day >= a.day", "ASC", 1),
            ("x.day <= a.day", "ASC", 1), ("x.day > a.day", "DESC", 2), ("x.day > a.day AND x.day < a.day + 9", "DESC", 3)] {
            let query = |by: &str, rest: &str| format!("SELECT a.id, l.day FROM ask a LEFT JOIN LATERAL (SELECT day FROM {} x WHERE x.k = a.k AND {} ORDER BY {} {} LIMIT {}) l ON true {} ORDER BY a.id, l.day",
                table, test, by, order, limit, rest);
            let found = rows(&mut e, &query("x.day", ""));
            assert!(found.len() >= 600 && found.iter().any(|r| r.last() == Some(&None)) && found.iter().any(|r| r.last() != Some(&None)), "{}", query("x.day", ""));
            assert!(found == rows(&mut e, &query("x.day + 0", "")), "{}", query("x.day", ""));
            // Beside a NULL, a key is still read as a whole.
            let known = query("x.day", "WHERE a.day IS NOT NULL");
            let before = read(&mut e, table);
            rows(&mut e, &known);
            let more = read(&mut e, table).saturating_sub(before);
            assert!(more <= 600 * limit + 100, "{}: {} rows read", known, more);
        }
    }
    // The same as a value, for rows that ask different questions.
    let query = |by: &str| format!("SELECT a.id, (SELECT x.rate FROM r x WHERE x.k = a.k AND x.day <= a.day ORDER BY {} DESC LIMIT 1) FROM ask a WHERE a.day IS NOT NULL ORDER BY a.id", by);
    let before = read(&mut e, "r");
    let found = rows(&mut e, &query("x.day"));
    let more = read(&mut e, "r").saturating_sub(before);
    assert!(found == rows(&mut e, &query("x.day + 0")) && more <= 600, "{} rows read", more);
    assert!(e.close().is_ok());
}
