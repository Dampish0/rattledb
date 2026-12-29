-- Pages of large objects that grow until their rows need another place.
-- setup
drop table if exists lo_growth;
create table lo_growth (id int primary key, n int);
insert into lo_growth values (1, 0);
select count(lo_from_bytea(i::oid, repeat('a', 100)::bytea)) from generate_series(880001, 880040) i;
begin;
select count(lo_put(i::oid, 0, repeat('b', 1800)::bytea)::text) from generate_series(880001, 880040) i;
select count(*), min(length(lo_get(i::oid))), max(length(lo_get(i::oid))) from generate_series(880001, 880040) i;
commit;
select count(*), min(length(lo_get(i::oid))), max(length(lo_get(i::oid))) from generate_series(880001, 880040) i;
select count(*) from generate_series(880001, 880040) i where lo_get(i::oid) = repeat('b', 1800)::bytea;
-- By itself, and together with a table.
select lo_put(880007, 1800, repeat('c', 200)::bytea);
select length(lo_get(880007)), md5(lo_get(880007));
begin;
update lo_growth set n = n + 1;
select lo_truncate(lo_open(880008, 131072), 2048);
commit;
select length(lo_get(880008)), md5(lo_get(880008));
-- Rolled back.
begin;
select count(lo_truncate(lo_open(i::oid, 131072), 2000)) from generate_series(880011, 880040) i;
rollback;
select count(*), sum(length(lo_get(i::oid))) from generate_series(880011, 880040) i;
-- The owner's row grows, too.
begin;
select lo_put(880009, 0, 'd');
comment on large object 880009 is 'a comment that makes the row longer';
commit;
select obj_description(880009, 'pg_largeobject'), length(lo_get(880009));
select count(lo_unlink(i::oid)) from generate_series(880001, 880040) i;
select count(*) from pg_largeobject_metadata where oid between 880001 and 880040;
drop table lo_growth;
