-- Conditions that can fail, applied before a join or a lateral item.
create table ef_a (id int, t text, n int);
insert into ef_a select g, 'r' || g % 10, g % 7 from generate_series(1, 60) g;
create table ef_b (id int, a int, t text);
insert into ef_b select g, g % 60, 'R' || g % 12 from generate_series(1, 90) g;
insert into ef_b values (91, null, null);
select a.id, l.id from ef_a a, lateral (select b.id from ef_b b where b.a = a.id order by b.id limit 1) l where lower(upper(a.t)) = 'r' || 3 order by 1, 2;
select a.id, l.id from ef_a a, lateral (select b.id from ef_b b where b.a <= a.id order by b.id desc limit 2) l where a.t like '%4' and l.id - a.id > 40 order by 1, 2;
select a.id, b.id from ef_a a, ef_b b where upper(a.t) = b.t and a.id + 1 = b.a order by 1, 2;
select a.id, b.id from ef_a a, ef_b b where a.id * 2 < b.id - 80 order by 1, 2;
select a.id, b.id from ef_a a join ef_b b on b.a = a.id where a.t || b.t like 'r3R%' order by 1, 2;
-- A row that a later condition or join drops doesn't make the statement fail.
select a.id, b.id from ef_a a, ef_b b where b.a = a.id and a.n <> 0 and 6 / a.n = 6 order by 1, 2 limit 4;
select count(*) from ef_a a, ef_b b where b.a = a.id and b.id > 1000 and 6 / a.n = 6;
select a.id, b.id from ef_a a, ef_b b where b.a = a.id and a.n in (1, 2) and 12 / a.n > 6 and b.id < 9 order by 1, 2;
-- One that stays does.
select a.id, b.id from ef_a a, ef_b b where b.a = a.id and 6 / a.n = 6 order by 1, 2;
select a.id, b.id from ef_a a, ef_b b where b.a = a.id and substr(b.t, 1, a.n - 3) = 'R' order by 1, 2;
-- Outer joins.
select a.id, b.id from ef_a a left join ef_b b on b.a = a.id + 40 where a.id % 10 = 5 order by 1, 2;
select a.id, b.id from ef_a a left join ef_b b on b.a = a.id + 40 where coalesce(b.id, 0) % 10 = 0 and length(a.t) = 2 order by 1, 2 limit 5;
select a.id, b.id from ef_a a right join ef_b b on b.a = a.id where coalesce(a.id, 7) = 7 order by 1, 2;
select a.id, b.id from ef_a a full join ef_b b on b.a = a.id + 85 where coalesce(a.id, 0) + coalesce(b.id, 0) in (3, 91) order by 1, 2;
select a.id, b.id, c.id from ef_a a, ef_b b, ef_a c where a.id = c.id and c.n = b.a and lower(b.t) = a.t and abs(a.id - 30) < 5 order by 1, 2, 3;
prepare ef (text, int) as select a.id, b.id from ef_a a, ef_b b where lower(b.t) = $1 || 'r5' and a.id = b.a and a.n + $2 > 5 order by 1, 2;
execute ef ('', 2);
execute ef ('x', 2);
execute ef (null, 2);
drop table ef_a, ef_b;
