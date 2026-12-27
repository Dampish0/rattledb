-- "char" and name with ||, and names that only this parser uses.
-- setup
DROP TABLE IF EXISTS cn_t;
-- setup
DROP FUNCTION IF EXISTS "#cn"(int);
create table cn_t(n name, c "char", x text, v varchar);
insert into cn_t values ('n', 'c', 'x', 'v');
select n || c from cn_t;
select c || n from cn_t;
select c || c from cn_t;
select x || c from cn_t;
select c || x from cn_t;
select v || c from cn_t;
select c || v from cn_t;
select n || n from cn_t;
select n || x from cn_t;
select n || v from cn_t;
select n || 'a' from cn_t;
select c || 'a' from cn_t;
select n || 1 from cn_t;
select c || 1 from cn_t;
select n || 'a'::bpchar from cn_t;
select c || 'a'::bpchar from cn_t;
select c || 'a'::bpchar || 'x' from cn_t;
select c = n from cn_t;
drop table cn_t;
-- No client can call them.
select "#item0/1"('a');
select "#item0/1"(array[1,2]);
select "#fieldNAME"(row(1));
select "#collation_for"('a'::text);
select "#fielda"(t) from (select 1 a) t;
select "#row"(1,2);
select "#json object"(1,2);
select "#x"(1) over ();
select "#x"(distinct 1);
select "#cast"('a');
select * from "#x"(1);
select "#";
select "#a" from (select 1 as "#a") o;
create function "#cn"(int) returns int language sql as 'select $1';
select "#cn"(4);
select * from "#cn"(4);
drop function "#cn"(int);
