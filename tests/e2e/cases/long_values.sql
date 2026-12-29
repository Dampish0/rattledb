-- Long values, which a table keeps packed: what is read, tested, changed and
-- measured is always the value itself.
-- setup
drop table if exists lv, lv_copy, lv_plain, lv_part, lv_check, lv_kinds;
create table lv (id int primary key, t text, v varchar(9000), b bytea, j json, k jsonb, n int default 0);
insert into lv select g, repeat('word ' || g || ' ', 600), repeat('ab' || g, 700), decode(repeat('00ff' || lpad(to_hex(g), 2, '0'), 900), 'hex'),
  ('{"a": [' || repeat(g || ', ', 900) || '1], "b":  2}')::json, ('{"a": [' || repeat(g || ', ', 900) || '1], "b": {"c": ' || g || '}}')::jsonb
  from generate_series(1, 9) g;
insert into lv values (10, null, null, null, null, null), (11, 'short', 'short', '\x01', '{}', '{}'), (12, repeat('é€', 1500), repeat('ü', 2500), '\x', '[1]', '[1]'),
  (13, repeat('x', 1999), repeat('x', 2000), decode(repeat('41', 2001), 'hex'), '1', '1');
select id, length(t), octet_length(t), length(v), octet_length(v), length(b), octet_length(b), t is null, n from lv order by id;
select id, md5(t), md5(v), md5(b), md5(j::text), md5(k::text) from lv order by id;
select id, left(t, 12), right(v, 5), substr(b, 2, 4), k -> 'b', j ->> 'b', k #>> '{a,0}' from lv order by id;
select sum(length(t)), max(length(v)), min(octet_length(b)), count(t), count(*) filter (where t is null) from lv;
select id from lv where length(t) > 5000 order by id;
select id from lv where t like '%word 3 %' order by id;
select id from lv where t = repeat('word 4 ', 600) or v = repeat('ab5', 700) or b = decode(repeat('00ff06', 900), 'hex') order by id;
select id from lv where k @> '{"b": {"c": 7}}' order by id;
select count(distinct t), count(distinct v), count(distinct b), count(distinct k) from lv;
select length(t), count(*) from lv group by t order by 1, 2;
select md5(max(t)), md5(min(v)), md5(string_agg(t, ',' order by id)) from lv;
select id from lv order by t desc nulls last, id;

-- joins and sub-queries
select a.id, b.id, length(a.t), octet_length(b.t) from lv a join lv b on a.t = b.t order by a.id;
select a.id, length(b.v), b.t is null from lv a left join lv b on b.id = a.id + 5 order by a.id;
select id, (select length(x.t) from lv x where x.id = lv.id + 1) from lv order by id;

-- another column changes, or a part of the value
update lv set n = id * 10 where id <> 5;
select id, n, md5(t), md5(k::text) from lv order by id;
update lv set t = t || '!' where id in (1, 10, 11);
update lv set v = null, b = b || '\xaa' where id = 2;
update lv set k = jsonb_set(k, '{b,c}', '70') where id = 7;
select id, length(t), right(t, 3), length(v), length(b), k -> 'b' from lv where id in (1, 2, 7, 10, 11) order by id;
update lv set id = id + 100, t = v, v = left(t, 9000) where id = 3 returning id, length(t), length(v), left(t, 6), left(v, 6);
begin;
update lv set t = repeat('gone', 1000) where id = 4;
savepoint s;
delete from lv where id = 4;
select count(*) from lv where t = repeat('gone', 1000);
rollback to s;
select length(t), left(t, 8) from lv where id = 4;
rollback;
select length(t), left(t, 8) from lv where id = 4;
delete from lv where id = 6 returning id, length(t), md5(v), md5(b);

-- errors that show the row
create table lv_check (id int not null, t text, n int check (n < 5), check (length(t) <> 4200));
insert into lv_check select g, repeat('value' || g, 500), g from generate_series(1, 3) g;
update lv_check set n = 9 where id = 2;
update lv_check set id = null where id = 2;
update lv_check set t = repeat('abcdef', 700) where id = 2;
insert into lv_check values (4, repeat('row', 1000), 7);
alter table lv_check add check (n < 3);
update lv_check set n = n + 1 returning id, n, length(t);

-- keys
create index lv_length on lv (length(t));
create index lv_md5 on lv (md5(t));
create index lv_left on lv (left(t, 20)) where t is not null;
select id from lv where md5(t) = md5(repeat('word 8 ', 600));
select id from lv where length(t) = 1999;
create table lv_kinds (t text primary key, b bytea unique);
insert into lv_kinds values (repeat('key', 800), decode(repeat('0102', 1200), 'hex'));
insert into lv_kinds values (repeat('key', 800), '\x00');
insert into lv_kinds values (repeat('key', 801), '\x00') on conflict (t) do nothing;
insert into lv_kinds values (repeat('key', 800), '\x11') on conflict (t) do update set b = excluded.b returning length(t), b;
select length(t), length(b) from lv_kinds where t = repeat('key', 800);
select length(t), length(b) from lv_kinds order by t;

-- columns that come later, and rows that move
alter table lv_kinds add column d text default repeat('later', 1000), add column e int default 7;
select length(t), length(d), d is null, md5(d), e from lv_kinds order by t;
update lv_kinds set e = 8 where length(t) = 2403;
select length(t), length(d), md5(d), e from lv_kinds order by t;
alter table lv_kinds alter column d type varchar(6000);
alter table lv_kinds alter column d type varchar(3000);
alter table lv_kinds drop column b;
select length(t), length(d), e from lv_kinds order by t;
create table lv_part (id int, t text) partition by range (id);
create table lv_part1 (id int, t text);
alter table lv_part attach partition lv_part1 for values from (1) to (6);
create table lv_part2 partition of lv_part for values from (6) to (20);
insert into lv_part select id, t from lv where id < 20;
select tableoid::regclass, count(*), sum(length(t)) from lv_part group by 1 order by 1;
update lv_part set id = id + 5 where id = 4;
select tableoid::regclass, id, length(t), md5(t) from lv_part order by id;
create table lv_copy as select * from lv;
select count(*) from lv a join lv_copy c on c.id = a.id and c.t is not distinct from a.t and c.b is not distinct from a.b and c.k is not distinct from a.k;

-- how much room they take
create table lv_plain (id int, t text, x text, b bytea, k jsonb);
alter table lv_plain alter column x set storage external;
alter table lv_plain alter column b set storage external;
insert into lv_plain select g, repeat('packed ', 1000), repeat('plain ', 1000), decode(repeat('00ff', 3000), 'hex'), ('[' || repeat('17, ', 1500) || '1]')::jsonb from generate_series(1, 3) g;
select id, pg_column_size(t) < 1000 as t, pg_column_size(x) as x, pg_column_size(b) as b, pg_column_size(t || '') as made, pg_column_size(k) < 8000 as k from lv_plain order by id;
select sum(pg_column_size(t)) < 3000, sum(pg_column_size(x)), count(*) from lv_plain;
select pg_column_size(t) < 1000, count(*) from lv_plain group by t;
select p.id, pg_column_size(p.t) < 1000, q.id, pg_column_size(q.x) from lv_plain p left join lv_plain q on q.id = p.id + 1 order by p.id;
select id, (select pg_column_size(i.t) < 1000 from lv_plain i where i.id = o.id) from lv_plain o order by id;
select s.id, s.size < 1000 from (select id, pg_column_size(t) as size from lv_plain) s order by 1;
create view lv_sizes as select id, pg_column_size(t) < 1000 as small, pg_column_size(x) as x from lv_plain;
select * from lv_sizes order by id;
select pg_get_viewdef('lv_sizes'::regclass);
drop view lv_sizes;
update lv_plain set id = id + 10 where id = 1 returning id, pg_column_size(t) < 1000, pg_column_size(x);
alter table lv_plain alter column t set storage external;
update lv_plain set t = repeat('packed ', 1000) || 'x' where id = 2;
select id, pg_column_size(t) < 1000 as t from lv_plain order by id;
alter table lv_plain alter column t set storage extended;
update lv_plain set t = t || 'y';
select id, pg_column_size(t) < 1000 as t, length(t) from lv_plain order by id;
drop table lv, lv_copy, lv_plain, lv_part, lv_check, lv_kinds;
