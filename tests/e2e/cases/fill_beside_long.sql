-- Rows with long values that are stored packed, and columns whose new values are kept beside the rows.
create table fbl (id int primary key, a int not null, body text, doc jsonb, raw bytea, c int, d bigint);
create index fbl_a on fbl (a);
insert into fbl select g, g % 100, repeat('page ' || g || ' ', 400), jsonb_build_object('n', g, 'list', (select jsonb_agg(x * g) from generate_series(1, 500) x)),
  decode(repeat(md5(g::text), 80), 'hex'), null, g from generate_series(1, 5500) g;
create temp table was as select id, md5(body) b, md5(doc::text) j, md5(raw) r from fbl;
update fbl set c = a * 2;
select count(*), sum(c), sum(length(body)), sum(length(raw)) from fbl;
select count(*) from fbl join was using (id) where md5(body) = b and md5(doc::text) = j and md5(raw) = r and c = a * 2;
select id, c, d, left(body, 12), doc->'n', length(raw) from fbl where id in (1, 7, 5500) order by id;
-- Rows written after the fill, by themselves and from others.
update fbl set d = -d where id in (7, 8);
update fbl set body = body || 'end' where id in (8, 9);
update fbl set c = 1 where a = 11;
insert into fbl select id + 10000, a, body, doc, raw, c, d from fbl where id <= 50;
insert into fbl (id, a, body) values (20001, 1, repeat('new ', 2000)), (20002, 2, 'short');
select id, a, c, d, length(body), right(body, 5), doc->'n', length(raw) from fbl where id in (7, 8, 9, 11, 10007, 10011, 20001, 20002) order by id;
select count(*), sum(c), sum(d), sum(length(body)) from fbl;
-- Another fill over it, of the same column and of the other.
update fbl set c = c + a;
update fbl set d = id * 3;
update fbl set doc = '{"n": 0}' where id = 9;
select id, a, c, d, length(body), right(body, 5), doc->'n', length(raw) from fbl where id in (7, 8, 9, 11, 10007, 10011, 20001, 20002) order by id;
create table copy as select * from fbl;
select count(*) from copy join was using (id) where md5(raw) = r and (id in (8, 9) or md5(body) = b) and (id = 9 or md5(doc::text) = j);
select sum(c), sum(d) from copy;
begin;
update fbl set c = 0 where id < 100;
savepoint s;
update fbl set c = a * 7;
select sum(c) from fbl;
rollback to s;
select sum(c), sum(length(body)) from fbl;
rollback;
-- Most rows go, the rest stays as it was.
delete from fbl where id > 60 and id < 10040;
select count(*), sum(c), sum(d), sum(length(body)), sum(length(raw)) from fbl;
select id, c, d, right(body, 5) from fbl where a = 42 order by id;
vacuum full fbl;
select count(*), sum(c), sum(d), sum(length(body)), sum(length(raw)) from fbl;
alter table fbl add column e int default 5;
update fbl set e = e + 1, c = null;
select count(*), sum(e), count(c), sum(length(doc::text)) from fbl;
drop table fbl, copy, was;
