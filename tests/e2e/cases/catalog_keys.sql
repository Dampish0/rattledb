-- Looking for one relation, type or function in the catalogs, as drivers and
-- object mappers do: by a constant, a list, a join or an outer query's value.
create schema ck;
set search_path = ck;
create type mood as enum ('sad', 'happy');
create domain feeling as mood default 'sad';
create table owner(id bigserial primary key, name varchar(20) not null default 'x', felt feeling);
create table thing(id int primary key, owner bigint references owner, mood mood, constraint positive check (id > 0));
create index thing_owner on thing (owner, mood);
create view seen as select id, name from owner;
create function twice(x int) returns int language sql as 'select x * 2';
create function twice(x text) returns text language sql as 'select x || x';
comment on table thing is 'things';
select a.attname, format_type(a.atttypid, a.atttypmod), pg_get_expr(d.adbin, d.adrelid), a.attnotnull
  from pg_attribute a left join pg_attrdef d on a.attrelid = d.adrelid and a.attnum = d.adnum
  left join pg_type t on a.atttypid = t.oid left join pg_collation c on a.attcollation = c.oid and a.attcollation <> t.typcollation
  where a.attrelid = 'owner'::regclass and a.attnum > 0 and not a.attisdropped order by a.attnum;
select distinct i.relname, d.indisunique, d.indkey from pg_class t join pg_index d on t.oid = d.indrelid
  join pg_class i on d.indexrelid = i.oid left join pg_namespace n on n.oid = t.relnamespace
  where i.relkind in ('i', 'I') and t.relname = 'thing' and n.nspname = any (current_schemas(false)) order by i.relname;
select c.relname, c.relkind from pg_class c where c.oid in ('thing'::regclass, 'seen'::regclass) order by 1;
select c.relname, c.relkind from pg_class c where c.oid = any (array['thing'::regclass, 'owner_id_seq'::regclass]::oid[]) order by 1;
select c.relname from pg_class c where c.relname in ('thing', 'owner', 'nothing') and c.relnamespace = 'ck'::regnamespace order by 1;
select c.relname from pg_class c where c.relname = null;
select c.relname, (select count(*) from pg_attribute a where a.attrelid = c.oid and a.attnum > 0) as columns,
  (select string_agg(x.conname, ',' order by x.conname) from pg_constraint x where x.conrelid = c.oid and x.contype in ('p', 'f', 'c')) as rules,
  exists (select 1 from pg_index i where i.indrelid = c.oid) as indexed
  from pg_class c where c.relnamespace = 'ck'::regnamespace order by 1;
select x.conname, t2.relname from pg_constraint x, pg_class t1, pg_class t2
  where x.conrelid = t1.oid and x.confrelid = t2.oid and t1.relname = 'thing' and x.contype = 'f';
select t.typname, t.typtype, t.typinput, b.typname as base, e.enumlabel from pg_type t left join pg_type b on b.oid = t.typbasetype
  left join pg_enum e on e.enumtypid = coalesce(nullif(t.typbasetype, 0), t.oid)
  where t.typname in ('mood', 'feeling') order by t.typname, e.enumsortorder;
select t.typname from pg_type t where t.typinput = 'enum_in'::regproc and t.typnamespace = 'ck'::regnamespace;
select t.typname, t.typinput from pg_type t where t.typinput = 'boolin'::regproc;
select p.proname, pg_get_function_arguments(p.oid) from pg_proc p where p.proname = 'twice' order by 2;
select p.proname from pg_proc p where p.oid = 'lower(text)'::regprocedure;
select obj_description('thing'::regclass), d.description from pg_description d where d.objoid = 'thing'::regclass and d.objsubid = 0;
select c.relname, k.n from (values (1, 'thing'), (2, 'none'), (3, null)) k(n, name) left join pg_class c on c.relname = k.name and c.relkind = 'r' order by k.n;
select k.name, c.relkind from pg_class c right join (values ('thing'), ('none')) k(name) on c.relname = k.name order by 1;
select count(*) > 1 from pg_class c full join (values ('thing')) k(name) on c.relname = k.name;
prepare cols(oid, text) as select attname from pg_attribute where attrelid = $1 and attname = $2;
execute cols('thing'::regclass, 'mood');
execute cols('thing'::regclass, 'none');
execute cols(null, 'mood');
select table_name, column_name from information_schema.columns where table_schema = 'ck' and table_name = 'thing' order by ordinal_position;
select 0::oid::text, 0::regclass::text, 0::regtype::text, 0::regproc::text, 0::regprocedure::text, 0::regrole::text,
  0::regnamespace::text, 0::regcollation::text, 0::regoperator::text, 0::regconfig::text, 0::regclass::oid::text;
select reloftype::text, reltype::oid::text, array[0, 1]::oid[]::text, format('%s', 0::oid) from pg_class where relname = 'thing_pkey';
select attname, atttypid, attnum, attlen, atttypmod, attbyval, attalign, attstorage, attnotnull, atthasdef, attisdropped, attislocal, attinhcount, attcollation
  from pg_attribute where attrelid = 'ck.owner_id_seq'::regclass and attnum > 0 order by attnum;
set client_min_messages = warning;
drop schema ck cascade;
