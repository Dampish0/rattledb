-- ALTER TABLE on tables of many pages: rows that no longer fit move, and
-- every index has to find them again. Each check reads all rows by key.
create table amr (id int primary key, v int, t text, d date);
insert into amr select i, i % 7, 'row ' || i, date '2026-01-01' + i % 50 from generate_series(1, 1200) i;
create index amr_v on amr (v, id);
create index amr_low on amr (lower(t));
create index amr_part on amr (d) where v = 3;
create unique index amr_t on amr (t) include (v);
set enable_seqscan = off;
create function amr_found(out by_key bigint, out by_text bigint, out by_expression bigint, out by_v bigint, out in_part bigint)
language plpgsql as $$
declare n int; --
begin
  by_key := 0; by_text := 0; by_expression := 0; --
  for k in 1..1210 loop
    select count(*) into n from amr where id = k; by_key := by_key + n; --
    select count(*) into n from amr where t = 'row ' || k; by_text := by_text + n; --
    select count(*) into n from amr where lower(t) = 'row ' || k; by_expression := by_expression + n; --
  end loop; --
  by_v := 0; --
  for k in 0..7 loop select count(*) into n from amr where v = k; by_v := by_v + n; end loop; --
  select count(*) into in_part from amr where v = 3 and d >= '2026-01-01'; --
end $$;
select * from amr_found();
alter table amr add column a1 int;
select * from amr_found();
alter table amr add column a2 int not null default 5;
select * from amr_found();
alter table amr add column a3 text default 'some longer text that moves many rows';
select * from amr_found();
alter table amr drop column a2;
select * from amr_found();
alter table amr add column a4 int generated always as (id * 2) stored;
select * from amr_found();
select count(*), sum(a4), min(a3), count(a1) from amr;

-- In one transaction with other changes of the rows, and after a savepoint.
begin;
update amr set v = v + 1 where id % 100 = 0;
delete from amr where id between 41 and 45;
insert into amr (id, v, t, d) select i, 1, 'row ' || i, '2026-02-02' from generate_series(41, 43) i;
alter table amr add column b1 text default repeat('x', 40);
update amr set t = 'row ' || (id + 2) where id = 43;
savepoint s;
alter table amr add column b2 text default repeat('y', 60);
delete from amr where id < 500;
rollback to s;
alter table amr add column b3 bigint default 7;
insert into amr (id, v, t, d) values (1201, 2, 'row 1201', '2026-03-03');
select * from amr_found();
commit;
select * from amr_found();
select count(*), sum(v), sum(length(b1)), sum(b3), min(length(a3)) from amr;
update amr set v = v where id % 3 = 0;
delete from amr where id % 10 = 1;
select * from amr_found();
insert into amr (id, v, t) values (2, 1, 'again');
insert into amr (id, v, t) values (5000, 1, 'row 2');
insert into amr (id, v, t) values (11, 1, 'row 11');

-- An index made in the same transaction, before and after the rows move.
begin;
create index amr_one on amr (b3, id);
alter table amr add column c1 text default repeat('z', 50);
create index amr_two on amr (c1, id);
commit;
select count(*) from amr where b3 = 7 and id between 1 and 4000;
select count(*) from amr where c1 = repeat('z', 50) and id between 1 and 4000;
alter table amr drop column b1, drop column b3, add column e1 int default 1;
select * from amr_found();
alter table amr alter column v type bigint, add column e2 text default repeat('w', 30);
select * from amr_found();
vacuum full amr;
select * from amr_found();
drop table amr;

-- Indexes that hold several entries for a row.
create table amr_words (id int primary key, tags int[], doc tsvector, body jsonb);
insert into amr_words select i, array[i % 10, i % 13], to_tsvector('simple', 'word' || i % 20 || ' all'), jsonb_build_object('k', i % 9)
  from generate_series(1, 2000) i;
create index amr_words_tags on amr_words using gin (tags);
create index amr_words_doc on amr_words using gin (doc);
create index amr_words_body on amr_words using gin (body);
alter table amr_words add column more text default repeat('m', 70);
select count(*) from amr_words where tags @> array[3];
select count(*) from amr_words where doc @@ 'word7 & all';
select count(*) from amr_words where body @> '{"k": 4}';
alter table amr_words drop column more, add column n int default 3;
delete from amr_words where id % 2 = 0;
select count(*) from amr_words where tags @> array[3];
select count(*) from amr_words where doc @@ 'word7 & all';
select count(*) from amr_words where body @> '{"k": 4}';
vacuum full amr_words;
select count(*), sum(n) from amr_words where id > 0;
drop table amr_words;

-- Partitions, and a table with an exclusion constraint.
create table amr_all (id int, v int, primary key (id)) partition by range (id);
create table amr_1 partition of amr_all for values from (0) to (1500);
create table amr_2 partition of amr_all for values from (1500) to (4000);
insert into amr_all select i, i from generate_series(1, 3000) i;
alter table amr_all add column t text default repeat('p', 45);
select count(*), sum(x.v) from generate_series(1, 3000) i join lateral (select v from amr_all a where a.id = i) x on true;
drop table amr_all;
create table amr_span (id int primary key, r int4range, exclude using gist (r with &&));
insert into amr_span select i, int4range(i * 10, i * 10 + 5) from generate_series(1, 1500) i;
alter table amr_span add column t text default repeat('q', 45);
insert into amr_span values (2000, '[100,102)');
insert into amr_span values (2000, '[106,108)');
select count(*) from amr_span where r && int4range(100, 200);
vacuum full amr_span;
drop table amr_span;
reset enable_seqscan;
drop function amr_found();
