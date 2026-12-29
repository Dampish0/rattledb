//! Which kept updates go the short way (`engine::step`).
use super::*;
use engine::{Engine, Kept};
use std::sync::Arc;
use store::Options;
use types::Value;

fn run(db: &mut Engine, text: &str) {
    let list = match sql::parse(text) { Ok(l) => l, Err(e) => panic!("{}: {:?}", text, e) };
    for s in list { if let Err(e) = db.execute(&s) { panic!("{}: {:?}", text, e); } }
}

/// Whether `text` with `$1 = 1` has a short form, after it has run.
fn short(db: &mut Engine, text: &str) -> bool {
    let Some(s) = sql::parse(text).ok().and_then(|mut l| l.pop()) else { panic!("{}", text) };
    let kept: Arc<Kept> = Default::default();
    if let Err(e) = db.execute_params(&s, &[23], vec![Value::Int4(1)], Some(kept.clone())) { panic!("{}: {:?}", text, e); }
    kept.updates_one()
}

#[test]
fn short_updates() {
    let dir = match std::env::var("TEST_TMPDIR") { Ok(d) => format!("{}/short_updates", d), Err(_) => panic!("missing TEST_TMPDIR") };
    let mut db = match Engine::open(&dir, Options::default()) { Ok(e) => e, Err(e) => panic!("{:?}", e) };
    run(&mut db, "create table t(id int primary key, a int, b int, c varchar(5), n numeric(6,2), u int unique, check (a < 1000), check (b > 0));
        create index on t(b); insert into t values (1,1,1,'x',1,1)");
    for text in ["update t set a = a + $1 where id = 1", "update t set a = 5, c = 'ab' where id = $1", "update t set a = a where 1 = id and $1 = 1",
        "update t as x set n = x.n * 2 where x.id = $1", "update t set a = case when a > 5 then 0 else a end where u = $1", "update t set c = c || 'y' where id = $1"] {
        // The second condition of one of them isn't about the key.
        assert!(short(&mut db, text) != text.contains("and"), "{}", text);
    }
    for text in ["update t set id = 1 where id = $1", "update t set b = 2 where id = $1", "update t set u = 1 where id = $1", "update t set a = $1",
        "update t set a = 1 where id > $1", "update t set a = 1 where id = $1 and a = 1", "update t set a = 1 where b = $1",
        "update t set a = 1 where id = $1 returning a", "update t set a = s.a from t s where t.id = $1 and s.id = t.id",
        "update t set a = (select 1) where id = $1", "update t set a = abs(a) where id = $1", "update t set a = random()::int where id = $1"] {
        assert!(!short(&mut db, text), "{}", text);
    }
    // What hangs on a changed row.
    let text = "update t set a = a + 0 where id = $1";
    for (on, off) in [("create function f() returns trigger language plpgsql as 'begin return new; end'; create trigger g before update on t for each row execute function f()", "drop trigger g on t"),
        ("create table child(i int references t)", "drop table child"),
        ("alter table t add constraint r foreign key (a) references t(id) not valid", "alter table t drop constraint r"),
        ("alter table t add column g int generated always as (a + 1) stored", "alter table t drop column g"),
        ("create domain d as int check (value > 0); alter table t add column e d", "alter table t drop column e"),
        ("create index part on t(b) where a > 0", "drop index part"),
        ("create index expr on t((a + b))", "drop index expr"),
        ("alter table t enable row level security; alter table t force row level security; create role someone; create policy p on t using (true)",
            "alter table t disable row level security; alter table t no force row level security"),
        // Last, as a table stays marked for having had one.
        ("create table heir() inherits (t)", "select 1")] {
        assert!(short(&mut db, text), "{}", off);
        run(&mut db, on);
        let policies = on.contains("policy");
        // The owner of a database is above policies.
        assert!(!short(&mut db, text) || policies, "{}", on);
        run(&mut db, off);
    }
    run(&mut db, "create table p(id int primary key, a int) partition by range (id); create table p1 partition of p for values from (0) to (10); insert into p values (1,1);
        create view v as select * from t; insert into heir values (7,1,1,'x',1,7); alter table heir add primary key (id)");
    for text in ["update p set a = 2 where id = $1", "update p1 set a = 2 where id = $1", "update v set a = 2 where id = $1"] {
        assert!(!short(&mut db, text), "{}", text);
    }
    // Nothing of the table that it inherits from bears on a row of this one.
    assert!(short(&mut db, "update heir set a = 2 where id = $1"));
}

/// Whether `text` has the short form of an insert, after it has run.
fn plain(db: &mut Engine, text: &str) -> bool {
    let Some(s) = sql::parse(text).ok().and_then(|mut l| l.pop()) else { panic!("{}", text) };
    let kept: Arc<Kept> = Default::default();
    if let Err(e) = db.execute_params(&s, &[], Vec::new(), Some(kept.clone())) { panic!("{}: {:?}", text, e); }
    kept.inserts_one()
}

#[test]
fn short_inserts() {
    let dir = match std::env::var("TEST_TMPDIR") { Ok(d) => format!("{}/short_inserts", d), Err(_) => panic!("missing TEST_TMPDIR") };
    let mut db = match Engine::open(&dir, Options::default()) { Ok(e) => e, Err(e) => panic!("{:?}", e) };
    run(&mut db, "create type mood as enum ('sad', 'ok');
        create table t(id serial primary key, a int check (a < 1000), b varchar(5) not null default 'x', m mood, i int generated always as identity);
        create index on t(b); create function one() returns int language plpgsql as 'begin return 1; end'");
    for text in ["insert into t(a) values (1)", "insert into t values (100, 1, 'a', 'ok')", "insert into t default values", "insert into t(a, m) values (1 + 1, 'sad')",
        "insert into t(b) values (upper('b')) returning id, b || 'c'", "insert into t as x (a) values (3) returning *"] {
        assert!(plain(&mut db, text), "{}", text);
    }
    for text in ["insert into t(a) values (1), (2)", "insert into t(a) select 1", "insert into t(a) values ((select 1))", "insert into t(a) values (one())",
        "insert into t(a) values (1) on conflict do nothing", "insert into t(a) values (1) returning one()", "insert into t(a) values (1) returning ctid",
        "insert into t(a) values (1) returning (select 1)"] {
        assert!(!plain(&mut db, text), "{}", text);
    }
    // What hangs on a new row.
    let text = "insert into t(a) values (1)";
    for (on, off) in [("create function f() returns trigger language plpgsql as 'begin return new; end'; create trigger g after insert on t execute function f()", "drop trigger g on t"),
        ("alter table t add constraint r foreign key (a) references t(id) not valid", "alter table t drop constraint r"),
        ("alter table t add column g int generated always as (a + 1) stored", "alter table t drop column g"),
        ("create domain d as int check (value > 0); alter table t add column e d", "alter table t drop column e"),
        ("create type pair as (x int, y int); alter table t add column e pair", "alter table t drop column e"),
        ("alter table t add constraint u unique (id, a) deferrable", "alter table t drop constraint u"),
        ("alter table t add constraint c check (one() = 1)", "alter table t drop constraint c"),
        ("create index part on t(b) where a > 0", "drop index part"),
        ("create index expr on t((a + 1))", "drop index expr"),
        ("create rule nothing as on insert to t do instead nothing", "drop rule nothing on t")] {
        assert!(plain(&mut db, text), "{}", off);
        run(&mut db, on);
        assert!(!plain(&mut db, text), "{}", on);
        run(&mut db, off);
    }
    run(&mut db, "create table p(id int primary key, a int) partition by range (id); create table p1 partition of p for values from (0) to (10);
        create view v as select a from t; create temp table own(a int)");
    for text in ["insert into p values (1, 1)", "insert into p1 values (2, 1)", "insert into v values (1)", "insert into own values (1)"] {
        assert!(!plain(&mut db, text), "{}", text);
    }
}
