-- information_schema.tables, columns and views list the system relations, but for six that rattleDB does not have.
-- setup
DROP SCHEMA IF EXISTS sr_s CASCADE;
-- setup
DROP ROLE IF EXISTS sr_role;
select table_schema, table_type, is_insertable_into, is_typed, count(*) from information_schema.tables where table_schema in ('pg_catalog', 'information_schema') and table_name not in ('sql_features', 'sql_implementation_info', 'sql_parts', 'sql_sizing', 'pg_shmem_allocations', 'pg_backend_memory_contexts') group by 1,2,3,4 order by 1,2,3,4;
select * from information_schema.tables where table_name in ('pg_class','pg_views','pg_authid','tables','pg_statistic','pg_settings','pg_largeobject') order by table_name;
select table_schema, count(*), md5(string_agg(concat_ws(' ', table_name, table_type, is_insertable_into), ',' order by table_name collate "C")) from information_schema.tables where table_schema in ('pg_catalog', 'information_schema') and table_name not in ('sql_features', 'sql_implementation_info', 'sql_parts', 'sql_sizing', 'pg_shmem_allocations', 'pg_backend_memory_contexts') group by 1 order by 1;
select table_schema, count(*), md5(string_agg(concat_ws(' ', table_name, column_name, ordinal_position, is_nullable, data_type, udt_name, domain_name, is_updatable), ',' order by table_name collate "C", ordinal_position)) from information_schema.columns where table_schema in ('pg_catalog', 'information_schema') and table_name not in ('sql_features', 'sql_implementation_info', 'sql_parts', 'sql_sizing', 'pg_shmem_allocations', 'pg_backend_memory_contexts') group by 1 order by 1;
select * from information_schema.columns where table_name = 'pg_class' and ordinal_position in (1,2,8,17,28,33,34) order by ordinal_position;
select * from information_schema.columns where table_name = 'pg_settings' order by ordinal_position limit 6;
select column_name, data_type, is_nullable, udt_name, domain_name from information_schema.columns where table_schema = 'information_schema' and table_name = 'schemata' order by ordinal_position;
select is_updatable, is_nullable, table_schema, count(*) from information_schema.columns where table_schema in ('pg_catalog', 'information_schema') and table_name not in ('sql_features', 'sql_implementation_info', 'sql_parts', 'sql_sizing', 'pg_shmem_allocations', 'pg_backend_memory_contexts') group by 1,2,3 order by 1,2,3;
select data_type, udt_name, domain_name, collation_schema, collation_name, character_maximum_length, numeric_precision, numeric_precision_radix, numeric_scale, datetime_precision, count(*) from information_schema.columns where table_schema in ('pg_catalog', 'information_schema') and table_name not in ('sql_features', 'sql_implementation_info', 'sql_parts', 'sql_sizing', 'pg_shmem_allocations', 'pg_backend_memory_contexts') group by 1,2,3,4,5,6,7,8,9,10 order by 1,2,3,4,5;
select table_schema, check_option, is_updatable, is_insertable_into, is_trigger_updatable, count(*) from information_schema.views where table_schema in ('pg_catalog', 'information_schema') and table_name not in ('sql_features', 'sql_implementation_info', 'sql_parts', 'sql_sizing', 'pg_shmem_allocations', 'pg_backend_memory_contexts') group by 1,2,3,4,5 order by 1,2,3,4;
select table_name from information_schema.tables where table_type = 'VIEW' and is_insertable_into = 'YES' and table_schema = 'pg_catalog' order by 1;
select * from information_schema.column_domain_usage where table_schema = 'information_schema' and table_name in ('tables', 'schemata') order by 1,2,3,4,5,6,7;
select count(*) from information_schema.tables where table_schema = 'pg_toast';
-- What a role sees of tables that it may only partly use, and column_domain_usage.
create role sr_role;
create schema sr_s;
-- multi
create domain sr_s.d as int; create domain sr_s.e as sr_s.d;
-- end
create table sr_s.t(a sr_s.d, b sr_s.e, c sr_s.d[], x int);
-- multi
create table sr_s.t2(a int); create view sr_s.v as select a, x from sr_s.t;
-- end
create materialized view sr_s.m as select a from sr_s.t;
-- multi
grant usage on schema sr_s to sr_role; grant select on sr_s.t2 to sr_role; grant select(x), insert(a) on sr_s.t to sr_role;
-- end
select * from information_schema.column_domain_usage where table_schema = 'sr_s' order by 3,6,7;
select * from information_schema.domain_udt_usage where domain_schema = 'sr_s' order by 1,2,3,4,5,6;
set role sr_role;
select table_name from information_schema.tables where table_schema='sr_s' order by 1;
select table_name, column_name, column_default from information_schema.columns where table_schema='sr_s' order by 1,2;
select table_name from information_schema.views where table_schema='sr_s' order by 1;
select * from information_schema.column_domain_usage where table_schema = 'sr_s' order by 3,6,7;
select constraint_name from information_schema.table_constraints where table_schema='sr_s' order by 1;
reset role;
-- multi
drop schema sr_s cascade; drop role sr_role;
-- end
-- What an ordinary role sees of the system relations.
create role sr_role;
set role sr_role;
select table_schema, table_type, is_insertable_into, is_typed, count(*) from information_schema.tables where table_schema in ('pg_catalog', 'information_schema') and table_name not in ('sql_features', 'sql_implementation_info', 'sql_parts', 'sql_sizing', 'pg_shmem_allocations', 'pg_backend_memory_contexts') group by 1,2,3,4 order by 1,2,3,4;
select table_schema, count(*), md5(string_agg(concat_ws(' ', table_name, table_type, is_insertable_into), ',' order by table_name collate "C")) from information_schema.tables where table_schema in ('pg_catalog', 'information_schema') and table_name not in ('sql_features', 'sql_implementation_info', 'sql_parts', 'sql_sizing', 'pg_shmem_allocations', 'pg_backend_memory_contexts') group by 1 order by 1;
select table_schema, count(*), md5(string_agg(concat_ws(' ', table_name, column_name, ordinal_position, is_nullable, data_type, udt_name, domain_name, is_updatable), ',' order by table_name collate "C", ordinal_position)) from information_schema.columns where table_schema in ('pg_catalog', 'information_schema') and table_name not in ('sql_features', 'sql_implementation_info', 'sql_parts', 'sql_sizing', 'pg_shmem_allocations', 'pg_backend_memory_contexts') group by 1 order by 1;
select count(*) from information_schema.column_domain_usage where table_schema in ('pg_catalog', 'information_schema');
reset role;
drop role sr_role;
