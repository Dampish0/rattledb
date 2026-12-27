//! Looking for a value in a catalog table builds only some of its rows. Those
//! have to be the same rows that reading all of the table finds.
use engine::Engine;

const OBJECTS: &str = "create schema s;
    create type mood as enum ('sad', 'happy');
    create type pair as (a int, b mood);
    create domain mooddom as mood not null;
    create domain small as int check (value < 100) default 3;
    create type fr as range (subtype = float8, subtype_diff = float8mi);
    create table parent(id bigserial primary key, name varchar(20) unique, m mood, d small default 4, p pair, check (id > 0));
    create table s.child(id int generated always as identity primary key, parent bigint references parent on delete cascade, twice int generated always as (id * 2) stored);
    create index child_twice on s.child ((twice + 1)) where twice > 0;
    create table heir(extra text) inherits (parent);
    create table parted(k int, v text, primary key (k)) partition by range (k);
    create table parted_1 partition of parted for values from (0) to (10);
    create index parted_v on parted (v);
    create view seen as select id, name from parent where name <> '';
    create materialized view kept as select k from parted;
    create sequence s.numbers start 5;
    create function twice(x int) returns int language sql as 'select x * 2';
    create function twice(x text) returns text language sql as 'select x || x';
    create procedure s.nothing() language sql as 'select 1';
    create aggregate joined(text) (sfunc = textcat, stype = text, initcond = '');
    create function touched() returns trigger language plpgsql as 'begin return new; end';
    create trigger touch before insert on parent for each row execute function touched();
    create constraint trigger later after insert on parent deferrable for each row execute function touched();
    create operator === (leftarg = int, rightarg = int, function = int4eq);
    create role reader login;
    grant select on parent to reader;
    alter table parent enable row level security;
    create policy own on parent for select to reader using (name = current_user);
    create statistics linked on id, name from parent;
    comment on table parent is 'a table';
    comment on column parent.name is 'a column';
    comment on schema s is 'a schema';
    comment on type mood is 'a type';
    insert into parent(name, m) values ('a', 'sad'), ('b', 'happy');
    analyze parent;";

fn rows(db: &mut Engine, text: &str, wrong: &mut Vec<String>) -> Vec<Vec<Option<String>>> {
    let parsed = match sql::parse(text) { Ok(p) => p, Err(e) => { wrong.push(format!("{}: {}", text, e.message)); return Vec::new(); } };
    let mut found = Vec::new();
    for statement in parsed {
        match db.execute(&statement) {
            Ok(r) => found = r.rows,
            Err(e) => wrong.push(format!("{}: {}", text, e.message)),
        }
    }
    found
}

#[test]
fn looking_up_catalog_rows_finds_what_reading_all_finds() { lookups(0); }

#[test]
fn looking_up_catalog_rows_finds_what_reading_all_finds_2() { lookups(1); }

#[test]
fn looking_up_catalog_rows_finds_what_reading_all_finds_3() { lookups(2); }

/// Checks every third column from `part` on, so that no test runs for long.
fn lookups(part: usize) {
    let dir = format!("{}/catalog_keys_{}", std::env::var("TEST_TMPDIR").unwrap(), part);
    let mut db = Engine::open(&dir, store::Options::default()).unwrap();
    let mut wrong = Vec::new();
    rows(&mut db, OBJECTS, &mut wrong);
    // Two function columns hold names here, which don't cast to numbers.
    let columns = rows(&mut db, "select c.relnamespace::regnamespace::text || '.' || c.relname, a.attname, a.atttypid in (24, 26, 2205)
        from pg_class c join pg_attribute a on a.attrelid = c.oid
        where c.oid < 16384 and c.relkind in ('r', 'v') and a.attnum > 0
            and (a.atttypid in (18, 19, 24, 25, 26, 2205) or format_type(a.atttypid, null) like '%sql_identifier')
            and c.relname !~ '^pg_(stat_|statio_|locks|cursors|prepared|backend|timezone)'
            and a.attname not in ('amhandler', 'amproc')
        order by c.relname, a.attnum", &mut wrong);
    let mut checked = 0;
    for column in columns.iter().skip(part).step_by(3) {
        let [Some(table), Some(name), Some(number)] = column.as_slice() else { continue; };
        // A view that is an SQL query looks up its tables, each tested here.
        let (schema, view) = table.split_once('.').unwrap();
        if syscat::views::text(if schema == "pg_catalog" { 11 } else { 13317 }, view).is_some() { continue; }
        let (cast, back) = if number == "t" { ("::oid", "::oid") } else { ("", "::text") };
        let all = rows(&mut db, &format!("select distinct {}{}::text from {} where {} is not null order by 1", name, cast, table, name), &mut wrong);
        let mut values: Vec<String> = Vec::new();
        for at in [0, all.len() / 2, all.len().saturating_sub(1)] {
            if let Some([Some(v)]) = all.get(at).map(Vec::as_slice) {
                let v = format!("'{}'", v.replace('\'', "''"));
                if !values.contains(&v) { values.push(v); }
            }
        }
        // None has it.
        values.push(if number == "t" { "'4000000000'".to_string() } else { "'no such thing'".to_string() });
        for v in &values {
            let looked = rows(&mut db, &format!("select * from {} where {} = {}", table, name, v), &mut wrong);
            let read = rows(&mut db, &format!("select * from {} where {} is not distinct from {}", table, name, v), &mut wrong);
            if looked != read { wrong.push(format!("{}.{} = {}: {} rows, not {}", table, name, v, looked.len(), read.len())); }
            checked += read.len();
        }
        let list = values.iter().map(|v| format!("({}{})", v, back)).collect::<Vec<_>>().join(", ");
        let joined = rows(&mut db, &format!("select k.x, c.* from (values {}) k(x) left join {} c on c.{}{} = k.x", list, table, name, if number == "t" { "" } else { "::text" }), &mut wrong);
        let paired = rows(&mut db, &format!("select k.x, c.* from (values {}) k(x) left join {} c on c.{}{} is not distinct from k.x", list, table, name, if number == "t" { "" } else { "::text" }), &mut wrong);
        if joined != paired { wrong.push(format!("join by {}.{}: {} rows, not {}", table, name, joined.len(), paired.len())); }
    }
    for line in &wrong { eprintln!("{}", line); }
    assert!(wrong.is_empty());
    assert!(columns.len() > 300 && checked > 300);
    db.close().unwrap();
}
