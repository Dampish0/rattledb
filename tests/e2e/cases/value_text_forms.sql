-- the shortest float digits: an even digit on a tie, one more digit where a decimal lies half way
select 3157170.25::float4, 8099.03125::float4, -305404.125::float4, '8.999999e9'::float4, '3.355445e7'::float4, 0.000244140625::float4, 0.5::float4, '-0'::float4;
select '1e23'::float8, '8.41e21'::float8, 1125899906842624.25::float8, '-1e23'::float8, '5e-324'::float8, 0.1::float8 + 0.2, array[3157170.25]::float4[], to_json('1e23'::float8);
-- a date in one piece before a zone's name, a year of five digits, a day of the year
set timezone = 'UTC';
select '20240229 10:11:12 America/New_York'::timestamptz, '20240229T101112 Europe/Berlin'::timestamptz, '20240229 Europe/Berlin'::timestamptz, '20240229 Etc/GMT+5'::timestamptz;
select '100000318'::date, '100000318 10:11:12 Europe/Berlin'::timestamptz, '2024.060 10:00 Europe/Berlin'::timestamptz, '2024.060 100000 Europe/Berlin'::timestamptz;
select '1234567'::date;
select '12345'::date;
-- the leading minus of the SQL standard is for every field
set intervalstyle = 'sql_standard';
select '-2 sec 1.5 m'::interval, '-1 day 2 hours'::interval, '-1-2 3 4:05:06'::interval, '-1 year 2 months ago'::interval, '-1 day +2 hours'::interval, 'P-1Y2M'::interval, '-2 m 3 day ago'::interval, '-1.5 day 2.5 hours'::interval;
select '-2-6 1 10:58:06.7'::interval hour, '-2 sec 1.5 m'::interval(1), interval '-1 2' day to hour;
set intervalstyle = 'postgres_verbose';
select '1 day -1 sec'::interval, '-1 sec'::interval, '1 day -1.5 sec'::interval, '1 mon -1 day'::interval;
reset intervalstyle;
select '1 2'::interval hour, '2-0 26 063656'::interval hour, '1 2'::interval day to hour;
select '1 2'::interval minute;
select to_char('5 days'::interval, 'YYYY IYYY IYY IY I'), to_char('-1 year'::interval, 'YYYY IYYY IYY IY I'), to_char('5 days'::interval, 'FMIYYY');
-- jsonpath has no brackets around starts with below other operators
select '$ ? (@ starts with "a" && @ like_regex "b")'::jsonpath, '$ ? ((@ starts with "a") is unknown)'::jsonpath, '$ starts with "a"'::jsonpath, '($ + 1) like_regex "a"'::jsonpath, '$ ? (!(@ starts with $x))'::jsonpath;
-- a JSON null is no number and no boolean
select 'null'::jsonb::int4;
select ('{"a":null}'::jsonb->'a')::numeric;
select ('{"a":null}'::jsonb->'a')::bool;
select ('{"a":null}'::jsonb->>'a')::int, (null::jsonb)::int;
-- the last block, and the vector types' input
select '(-1,1)'::tid, '(4294967295,65535)'::tid;
select '(4294967296,1)'::tid;
select '(-2147483649,1)'::tid;
select t, pg_input_is_valid(s, t), (pg_input_error_info(s, t)).sql_error_code from (values ('1 2','int2vector'), ('70000','int2vector'), ('1,2','int2vector'), ('1 2','oidvector'), ('x','oidvector')) v(s,t);
select '1970-12-25 192821+02'::timestamptz, '1970-12-25 1928+02'::timestamptz, '1970-12-25 192821.5+02'::timestamptz, '1970-12-25 192821 Europe/Berlin'::timestamptz;
-- a date says which offset the session's zone has
set timezone = 'America/New_York';
select '2024-01-10 17:52'::timetz, '2024-07-10 17:52'::timetz, '2024-01-10 17:52+03'::timetz;
reset timezone;
-- an object's name goes into every string type
create table value_forms(a int, b regclass, c regtype, d regproc);
insert into value_forms values (1, 'value_forms', 'numeric(5,2)', 'now');
select b::varchar(3), b::varchar, b::char(4), b::text, b::name, c::varchar(10), d::varchar(9), d::char(2), array[b]::varchar[], array[b]::varchar(3)[], array[b]::varchar from value_forms;
select 'pg_class'::regclass::varchar(64), 'int4'::regtype::varchar, '1 2'::int2vector::varchar(2), '1 2'::oidvector::char(5), 'pg_class'::regclass::oid::varchar(3);
create table value_strings(t text, v varchar(20), n name, c char(12), a varchar[]);
insert into value_strings select b, b, b::text, c, array[b] from value_forms;
insert into value_strings values ('pg_class'::regclass, 'pg_class'::regclass, 'pg_class'::regclass, 'int4'::regtype, array['pg_class'::regclass]);
update value_strings set v = 'pg_type'::regclass where t = 'pg_class';
insert into value_strings(v) values ('information_schema.columns'::regclass);
select * from value_strings order by t;
delete from value_strings;
insert into value_strings(t, v) select tableoid::regclass, 'toid' from value_forms;
insert into value_strings(t, v) select * from (select b, b c from value_forms) s;
insert into value_strings(t, v) select b, 'union' from value_forms union all select b, 'union 2' from value_forms;
with x as (select b from value_forms) insert into value_strings(t, v) select b, 'cte' from x;
insert into value_strings(t, v) select '1 2'::int2vector, 'vector';
insert into value_strings(t, v) select 5::oid, 'oid';
insert into value_strings(t, v) select distinct array[b], 'array' from value_forms;
insert into value_strings(t, v) values ('pg_class'::regclass, 'values'), ('int4'::regtype, 'values 2');
insert into value_strings(t, v) select case when a = 1 then b end, coalesce(b, b) from value_forms;
insert into value_strings(t, v) select relname, relkind from pg_class where oid = 'pg_class'::regclass;
insert into value_strings(t, v) select f, 'unnest' from unnest(array['pg_class'::regclass]) f;
insert into value_strings(t, v) select unnest(array['pg_class'::regclass, 'pg_type']), 'unnest 2';
insert into value_strings(t, v) select f, 'scalar' from to_regclass('pg_class') f;
create view value_view as select 1 as x;
select 'value_forms'::regtype, to_regtype('value_view'), to_regtype('public.value_forms')::text, 'value_forms'::regtype::oid = (select reltype from pg_class where relname = 'value_forms');
select to_regtype('value_none'), to_regtype('value_forms_a_seq');
drop view value_view;
select 1 = any('a'::text);
select 1 < all(3);
with x as (insert into value_forms(a, b) values (0, 'pg_class') returning b) insert into value_strings(t, v) select b, 'returned' from x;
with x as (select b, c from value_forms where a = 1) select b, b::text, c::varchar(3), pg_typeof(b) from x;
insert into value_forms select a + 1, b, c, d from value_forms;
insert into value_forms(b) select b::oid from value_forms;
insert into value_forms(a) select b from value_forms;
select t, v from value_strings order by v, t;
select case when a > 9 then 10 else a end, b, c, d from value_forms order by a, b;
select array_to_string(array[b, b], ','), array_to_string(array['int4'::regtype], ',', 'x'), concat(b), format('%s', b), string_agg(b::text, ',') from value_forms where a = 1 group by b;
drop table value_forms, value_strings;
