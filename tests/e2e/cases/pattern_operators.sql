-- The operators of text_pattern_ops, and ^@ for a prefix.
select 'a' ~<~ 'b', 'a' ~<=~ 'a', 'a' ~>~ 'b', 'a' ~>=~ 'a', 'B' ~<~ 'a';
select 'abc' ^@ 'ab', 'abc' ^@ 'bc', 'abc' ^@ '', null ^@ 'a', 'abc'::varchar ^@ 'ab'::text;
select 'a'::char(3) ~<~ 'b'::char(3), 'a '::char(3) ~>=~ 'a'::char(2), 'x'::varchar ~>~ 'w';
select 1 ~<~ 2;
select 5 ^@ 5;
create table named(id int primary key, name text);
insert into named values (1, 'anna'), (2, 'bertil'), (3, 'annika'), (4, null);
select id from named where name ^@ 'ann' order by id;
select id from named where name ~>=~ 'ann' and name ~<~ 'ano' order by id;
create view starting as select id from named where name ^@ 'an' and name ~<~ 'annb';
select pg_get_viewdef('starting'::regclass);
select * from starting order by id;
drop view starting;
drop table named;
