-- Indexes over many rows, built by one thread and by several, hold the same.
-- setup
drop table if exists many, built, keyed;
drop function if exists build(text, text, text);
create table many(id int, small int2, num int4, big int8, txt text collate "C", raw bytea, u uuid, flag bool, few int4, day date, amount numeric);
insert into many select g, case when g % 11 = 0 then null else (g * 7919 % 60001 - 30000)::int2 end,
    case when g % 13 = 0 then null else g * 7919 % 100003 - 50000 end,
    case when g % 17 = 0 then null else (g::int8 * 7919 % 100003 - 50000) * 40000000000 end,
    case when g % 19 = 0 then null when g % 5 = 0 then 'the same first bytes ' || md5(g::text) when g % 7 = 0 then left(md5(g::text), g % 9) else md5(g::text) end,
    case when g % 23 = 0 then null else decode(left(md5(g::text), g % 16 * 2), 'hex') || '\x0000'::bytea end,
    case when g % 29 = 0 then null else md5(g::text)::uuid end,
    case when g % 3 = 0 then null else g % 2 = 0 end, g % 10, date '2000-01-01' + g % 5000, (g * 7919 % 100003) / 100.0
  from generate_series(1, 65000) g;
insert into many(id, txt, raw) values (65001, repeat('long ', 400), decode(repeat('00ff', 700), 'hex')), (65002, '', ''), (65003, repeat('long ', 400) || 'er', null);
delete from many where id between 30000 and 30500;
analyze many;

create table built(name text, workers int, bytes int8, rows int8, sum text);
create function build(name text, def text, keys text) returns void language plpgsql as $$
declare n int; total int8; result text
; begin
  foreach n in array array[0, 1, 4] loop
    perform set_config('max_parallel_maintenance_workers', n::text, false)
    ; execute 'create index many_x on many ' || def
    ; perform set_config('enable_seqscan', 'off', true)
    ; perform set_config('enable_sort', 'off', true)
    ; execute 'select count(*), md5(string_agg(id::text, '','')) from (select id from many order by ' || keys || ') s' into total, result
    ; insert into built values (name, n, pg_relation_size('many_x'), total, result)
    ; drop index many_x
  ; end loop
; end $$;
select build('int2', '(small, id)', 'small, id');
select build('int4', '(num, id)', 'num, id');
select build('int4 desc', '(num desc, id)', 'num desc, id');
select build('int4 nulls first', '(num nulls first, id desc)', 'num nulls first, id desc');
select build('int8', '(big, id)', 'big, id');
select build('int8 desc nulls last', '(big desc nulls last, id)', 'big desc nulls last, id');
select build('text', '(txt, id)', 'txt, id');
select build('text desc', '(txt desc, id desc)', 'txt desc, id desc');
select build('bytea', '(raw, id)', 'raw, id');
select build('uuid', '(u, id)', 'u, id');
select build('bool', '(flag, few, id)', 'flag, few, id');
select build('date', '(day, id)', 'day, id');
select build('numeric', '(amount, id)', 'amount, id');
select build('three', '(few desc, txt, num, id)', 'few desc, txt, num, id');
select build('expression', '((num % 100), upper(txt) collate "C", id)', 'num % 100, upper(txt) collate "C", id');
select name, count(distinct bytes) as sizes, count(distinct (rows, sum)) as results, min(rows) as rows, min(sum) as sum from built group by name order by name collate "C";

-- A partial one, and one with other columns.
set max_parallel_maintenance_workers = 4;
create index many_some on many(num) include (few) where few = 3;
set enable_seqscan = off;
select count(*), sum(num), sum(few) from many where few = 3 and num > 1000;
select id from many where few = 3 and num between 0 and 60 order by num, id;
reset enable_seqscan;

-- Unique ones: NULLs don't clash, unless they are said to.
create unique index many_u on many(u);
create unique index many_u2 on many(u) nulls not distinct;
insert into many(id, num) values (70001, 77777), (70002, 77777);
create unique index many_n on many(num) where id > 70000;
create unique index many_n on many(txt) where id > 65000;
drop index many_n;
delete from many where id = 70002;
create unique index many_n on many(num) where id > 70000;
insert into many(id, num) values (70003, 77777);
insert into many(id, u) select 70004, u from many where id = 40000;

-- A key over a table with one row twice, with a NULL, and with neither.
create table keyed as select g as id, g * 7919 % 65003 as other, md5(g::text) as txt from generate_series(1, 65000) g;
insert into keyed values (64000, null, 'x');
alter table keyed add primary key (id);
alter table keyed add primary key (other);
alter table keyed add unique (id, txt);
delete from keyed where txt = 'x';
alter table keyed add primary key (id);
alter table keyed add constraint keyed_txt unique (txt);
insert into keyed values (64000, 1, 'y');
insert into keyed select 70000, 1, txt from keyed where id = 12345;
select * from keyed where id = 64000;
select id from keyed where txt = md5('12345');

-- Built again, and used.
reindex table keyed;
reindex index many_some;
select count(*) from keyed where id between 100 and 40000;
update keyed set id = id + 100000 where id % 1000 = 0;
select id from keyed where id > 164000 order by id;

-- In a transaction that also changes the table, and that is taken back.
begin;
create index keyed_o on keyed(other);
insert into keyed values (300000, 65002, 'later');
select id from keyed where other = 65002 order by id;
rollback;
begin;
insert into keyed select g, g, 'more' || g from generate_series(400000, 425000) g;
create unique index keyed_o on keyed(other);
select id from keyed where other = 400007;
savepoint s;
create unique index keyed_l on keyed((txt is null));
rollback to s;
commit;
select id from keyed where other in (400008, 17) order by id;
select count(*) from pg_indexes where tablename = 'keyed';
drop table many, built, keyed;
drop function build;
