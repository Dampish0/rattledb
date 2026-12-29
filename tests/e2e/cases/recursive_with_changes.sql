-- WITH RECURSIVE before a statement that writes
create table rec_t(n int, w text);
create table rec_tree(id int primary key, parent int, name text);
insert into rec_tree values (1,null,'root'),(2,1,'a'),(3,1,'b'),(4,2,'c'),(5,4,'d'),(6,3,'e');
with recursive x as (select 1 as n union all select n + 1 from x where n < 3) insert into rec_t select n, 'first' from x;
with recursive x(k) as (select 1 union all select k + 1 from x where k < 3) insert into rec_t select k, 'second' from x returning n, w;
with recursive x as (select 1 as n) insert into rec_t select n, 'plain' from x;
with recursive below as (select id from rec_tree where id = 2 union all select t.id from rec_tree t join below b on t.parent = b.id)
  update rec_tree set name = name || '!' where id in (select id from below) returning id, name;
with recursive below as (select id, 0 as depth from rec_tree where id = 2 union all select t.id, depth + 1 from rec_tree t join below b on t.parent = b.id)
  update rec_tree set name = name || depth from below where rec_tree.id = below.id;
select * from rec_tree order by id;
with recursive below as (select id from rec_tree where id = 4 union select t.id from rec_tree t join below b on t.parent = b.id)
  delete from rec_tree using below where rec_tree.id = below.id returning rec_tree.*;
with recursive x(n) as (select 1 union all select n + 1 from x where n < 5), y as (select n * 10 as m from x), w as (insert into rec_t select m, 'with' from y returning n)
  select sum(n), (select count(*) from x) from w;
with recursive x(n) as (select 1 union all select n + 1 from x where n < 4)
  merge into rec_t using x on rec_t.n = x.n and rec_t.w = 'first' when matched then update set w = 'merged' when not matched then insert values (x.n, 'new');
with recursive t(id, parent) as (select id, parent from rec_tree where parent is null union all select r.id, r.parent from rec_tree r join t on r.parent = t.id)
  search depth first by id set path cycle id set again using seen insert into rec_t select id, path::text || again from t;
select * from rec_t order by w, n;
with recursive "Odd ""name" as (select 1 as n union all select n + 1 from "Odd ""name" where n < 2) insert into rec_t select n, 'odd' from "Odd ""name";
with recursive x as (select 1 as n union all select n + 1 from x where n < 2) insert into rec_t select x.n, 'dup' from x, x as x2;
with recursive x(a, b) as (select 1 union all select a + 1 from x where a < 2) insert into rec_t select a, 'cols' from x;
with recursive x as (select n from x) insert into rec_t select n, 'none' from x;
prepare rec_p(int) as with recursive x as (select 1 as n union all select n + 1 from x where n < $1) insert into rec_t select n, 'prepared' from x returning n;
execute rec_p(3);
execute rec_p(1);
create function rec_f(k int) returns bigint language sql as $$ with recursive x as (select 1 as n union all select n + 1 from x where n < k) insert into rec_t select n, 'sql' from x; select count(*) from rec_t where w = 'sql' $$;
select rec_f(4);
do $$ declare c int; begin with recursive x as (select 1 as n union all select n + 1 from x where n < 4) delete from rec_t using x where rec_t.n = x.n and w = 'sql'; get diagnostics c = row_count; raise notice 'gone %', c; end $$;
drop function rec_f;
drop table rec_t, rec_tree;
