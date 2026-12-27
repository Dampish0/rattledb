-- A condition on what a subquery computes, tested while its join runs.
create table fj_a(x int, t text);
create table fj_b(y int, u text);
insert into fj_a values (1,'a'),(2,'b'),(3,null),(null,'d');
insert into fj_b values (0,'p'),(1,'q'),(null,'r');
select * from (select a.x+b.y c1 from fj_a a left join fj_b b on true) r where r.c1 in (1,2) order by 1;
select * from (select a.x+b.y c1, a.t from fj_a a cross join fj_b b) r where r.c1 = 2 and r.t <> 'z' order by 1,2;
select * from (select a.x+b.y c1, b.u from fj_a a left join fj_b b on a.x = b.y) r where r.c1 is null order by u nulls last;
select count(*) from (select coalesce(b.u,'none') c from fj_a a left join fj_b b on a.x = b.y) r where r.c = 'none';
select count(*) from (select coalesce(b.u,'none') c from fj_a a full join fj_b b on a.x = b.y) r where r.c in ('none','p');
select * from (select a.x, b.y from fj_a a left join fj_b b on a.x = b.y) r where not (r.y is not null) order by 1;
-- LIMIT, DISTINCT, groups and window calls keep their rows.
select * from (select a.x+1 c from fj_a a left join fj_b b on true order by 1 limit 2) r where r.c in (3,4);
select * from (select distinct a.x+1 c from fj_a a, fj_b b) r where r.c in (3,4) order by 1;
select * from (select a.x+1 c, count(*) n from fj_a a, fj_b b group by 1) r where r.c in (3,4) and r.n in (3) order by 1;
select * from (select a.x+1 c, row_number() over (order by a.x) n from fj_a a) r where r.c in (3,4) order by 1;
-- What can fail fails as before.
select * from (select 1/a.x c from fj_a a, fj_b b) r where r.c in (1);
select * from (select 1/(a.x-1) c from fj_a a, fj_b b) r where r.c in (1);
-- A volatile target is computed once for each row.
create sequence fj_s;
select count(*) from (select nextval('fj_s') c from fj_a a, fj_b b) r where r.c in (1,2,3);
select last_value from fj_s;

-- A subquery that asks something of the row around it alone.
create table fj_c(kf int, kn int, v int, tx text);
insert into fj_c values (1,2,3,'k1'),(2,3,1,'k2'),(3,1,null,'k3'),(4,4,4,null),(null,1,2,'k5');
select kf from fj_c r1 where r1.kf not in (select r3.v from fj_c r2 join fj_c r3 on r2.kn = r3.kf where r1.tx > 'k1') order by 1;
select kf from fj_c r1 where r1.kf not in (select r3.v from fj_c r2 join fj_c r3 on r2.kn = r3.kf where r1.tx > 'k1' and r3.v is not null) order by 1;
select kf from fj_c r1 where r1.kf in (select r3.v from fj_c r2 join fj_c r3 on r2.kn = r3.kf where r1.tx > 'k1') order by 1;
select kf from fj_c r1 where not r1.kf in (select r3.v from fj_c r2 join fj_c r3 on r2.kn = r3.kf where r1.tx > 'k1') order by 1;
select kf from fj_c r1 where r1.kf > all (select r3.v from fj_c r3 where r1.tx > 'k1' and r3.v < 3) order by 1;
select kf from fj_c r1 where r1.kf < any (select r3.v from fj_c r3 where r1.tx > 'k1') order by 1;
select kf from fj_c r1 where exists (select 1 from fj_c r2 join fj_c r3 on r2.kn = r3.kf where r1.tx > 'k1' and r3.v = 4) order by 1;
select kf from fj_c r1 where not exists (select 1 from fj_c r2 join fj_c r3 on r2.kn = r3.kf where r1.tx > 'k1' and r3.v = 4) order by 1 nulls first;
select kf from fj_c r1 where (r1.kf not in (select r3.v from fj_c r3 where r1.tx > 'k1')) is null order by 1;
select kf, r1.kf not in (select r3.v from fj_c r3 where r1.tx > 'k1') from fj_c r1 order by 1;
select kf from fj_c r1 where r1.kf not in (select r3.v from fj_c r3 where r1.tx > 'k1' limit 1) and false;
select kf from fj_c r1 where r1.v = 3 or r1.kf not in (select count(*) from fj_c r3 where r1.tx > 'k1') order by 1;
select kf from fj_c r1 where r1.kf not in (select r3.v from fj_c r3 where r1.tx > 'k1' and r3.kn = r1.kn) order by 1;
prepare fj_p(text) as select kf from fj_c r1 where r1.kf not in (select r3.v from fj_c r3 where r1.tx > $1 and r3.v is not null) order by 1;
execute fj_p('k1');
execute fj_p('k9');
execute fj_p(null);
-- Errors stay where a row asks for them.
select kf from fj_c r1 where r1.kf in (select 1/(r3.v-1) from fj_c r3 where r1.tx > 'k9');
select kf from fj_c r1 where r1.kf in (select 1/(r3.v-1) from fj_c r3 where r1.tx > 'k1');
select kf from fj_c r1 where r1.kf not in (select r3.v from fj_c r3 where 1/(r1.kf-1) > 0);
drop table fj_a, fj_b, fj_c;
drop sequence fj_s;
