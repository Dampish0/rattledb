-- COPY sends the rows that a data-changing statement returns.
create table cc_t(a int primary key, b text);
insert into cc_t values (1,'one'),(2,'two'),(3,'three');
copy (update cc_t set a = a + 10 where a < 3 returning a, b) to '/tmp/rattledb_cc.txt';
select pg_read_file('/tmp/rattledb_cc.txt');
copy (insert into cc_t values (5,'five') returning a, a * 2 as twice, b) to '/tmp/rattledb_cc.txt' (format csv, header);
select pg_read_file('/tmp/rattledb_cc.txt');
copy (delete from cc_t where a = 3 returning *) to '/tmp/rattledb_cc.txt';
select pg_read_file('/tmp/rattledb_cc.txt');
copy (merge into cc_t using (values (5),(6)) v(k) on a = k
  when matched then update set b = 'V' when not matched then insert values (k,'six')
  returning merge_action(), a, b) to '/tmp/rattledb_cc.txt';
select string_agg(l, ';' order by l) from regexp_split_to_table(pg_read_file('/tmp/rattledb_cc.txt'), '\n') l;
copy (with gone as (delete from cc_t where a = 11 returning a, b) select b, a from gone) to '/tmp/rattledb_cc.txt';
select pg_read_file('/tmp/rattledb_cc.txt');
copy (with gone as (delete from cc_t where a = 12 returning b) insert into cc_t select 7, b from gone returning a, b) to '/tmp/rattledb_cc.txt';
select pg_read_file('/tmp/rattledb_cc.txt');
copy (with x as (select 1 as n) select n from x) to '/tmp/rattledb_cc.txt';
select pg_read_file('/tmp/rattledb_cc.txt');
copy (update cc_t set b = b where false returning a) to '/tmp/rattledb_cc.txt' (format csv, header);
select pg_read_file('/tmp/rattledb_cc.txt');
copy (update cc_t set b = 'bin' where a = 7 returning a, b) to '/tmp/rattledb_cc.txt' (format binary);
select encode(pg_read_binary_file('/tmp/rattledb_cc.txt'), 'hex');
select * from cc_t order by a;
-- What it refuses.
copy (insert into cc_t values (8,'no')) to '/tmp/rattledb_cc.txt';
copy (update cc_t set b = 'no') to '/tmp/rattledb_cc.txt';
copy (delete from cc_t) to '/tmp/rattledb_cc.txt';
copy (with x as (select 1) delete from cc_t) to '/tmp/rattledb_cc.txt';
copy (merge into cc_t using (values (5)) v(k) on a = k when matched then delete) to '/tmp/rattledb_cc.txt';
copy (truncate cc_t) to '/tmp/rattledb_cc.txt';
copy (create table cc_u(a int)) to '/tmp/rattledb_cc.txt';
copy (insert into cc_t values (5,'twice') returning a) to '/tmp/rattledb_cc.txt';
copy (insert into cc_t values (8,'no') returning nothing) to '/tmp/rattledb_cc.txt';
copy (delete from cc_t returning a) from '/tmp/rattledb_cc.txt';
copy (delete from cc_t returning a) to '/tmp/rattledb_cc.txt' where a = 1;
begin read only;
copy (delete from cc_t returning a) to '/tmp/rattledb_cc.txt';
rollback;
-- A transaction takes it back, and triggers and their messages work.
begin;
copy (delete from cc_t returning a) to '/tmp/rattledb_cc.txt';
select count(*) from cc_t;
rollback;
select count(*) from cc_t;
create function cc_f() returns trigger language plpgsql as $$ begin raise notice 'row %', new.a; new.b := upper(new.b); return new; end $$;
create trigger cc_g before insert on cc_t for each row execute function cc_f();
copy (insert into cc_t values (9,'nine') returning b) to '/tmp/rattledb_cc.txt';
select pg_read_file('/tmp/rattledb_cc.txt');
-- Rules.
create table cc_a(a int); create table cc_n(a int); create table cc_c(a int); create table cc_m(a int); create table cc_i(a int);
create rule r as on insert to cc_a do also select 1;
create rule r as on insert to cc_n do instead nothing;
create rule r as on insert to cc_c where new.a > 0 do instead insert into cc_t values (30,'x');
create rule r as on insert to cc_m do instead (insert into cc_t values (31,'x'); delete from cc_t where a = 31);
create rule r as on insert to cc_i do instead insert into cc_t values (new.a + 100,'ruled') returning a;
copy (insert into cc_a values (1)) to '/tmp/rattledb_cc.txt';
copy (insert into cc_a values (1) returning a) to '/tmp/rattledb_cc.txt';
copy (insert into cc_n values (1)) to '/tmp/rattledb_cc.txt';
copy (insert into cc_n values (1) returning a) to '/tmp/rattledb_cc.txt';
copy (insert into cc_c values (1)) to '/tmp/rattledb_cc.txt';
copy (insert into cc_m values (1)) to '/tmp/rattledb_cc.txt';
copy (insert into cc_m values (1) returning a) to '/tmp/rattledb_cc.txt';
copy (insert into cc_i values (1)) to '/tmp/rattledb_cc.txt';
copy (insert into cc_i values (2) returning a) to '/tmp/rattledb_cc.txt';
select pg_read_file('/tmp/rattledb_cc.txt');
select * from cc_t order by a;
drop table cc_t, cc_a, cc_n, cc_c, cc_m, cc_i;
drop function cc_f();
