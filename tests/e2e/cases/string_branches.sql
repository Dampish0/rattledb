-- Branches of several string types: the first one's type stays, and a char
-- ignores blanks at its end.
create table sb(k int primary key, c char(4), v varchar(5), t text);
insert into sb values (1,'a','a','a'),(2,'b ','b ','b '),(3,'c','c','c  ');
select c from sb union select t from sb order by 1;
select t from sb union select c from sb order by 1;
select v from sb union select t from sb order by 1;
select c from sb intersect select t from sb order by 1;
select t from sb intersect select c from sb order by 1;
select c from sb except select t from sb order by 1;
select t from sb except select c from sb order by 1;
select c||'|', count(*) from (select c from sb union all select t from sb) q group by c order by 1;
select count(distinct x), max(x)||'|' from (select c x from sb union all select t from sb) q;
select pg_typeof(coalesce(c,t)), pg_typeof(coalesce(t,c)), pg_typeof(coalesce(v,t)), pg_typeof(greatest(c,v)), pg_typeof(least(v,c)) from sb where k=1;
select pg_typeof(case when true then v else t end), pg_typeof(case when true then t else v end) from sb where k=1;
select pg_typeof(array[v,t]), pg_typeof(array[c,t]), pg_typeof(array[t,c]) from sb where k=1;
select k, coalesce(c,t), greatest(c,t)||'|', array[c,t], array[t,c] from sb order by k;
select pg_typeof(column1), column1||'|' from (values ('a '::char(3)),('b '::text)) q order by 2;
select c||'|', pg_typeof(c) from sb a join (select t c from sb) b using (c) order by 1;
select c||'|', pg_typeof(c) from sb a full join (select t c from sb) b using (c) order by 1;
select c||'|', pg_typeof(c) from (select t c from sb) b left join sb a using (c) order by 1;
create view sb_all as select k, v x from sb union all select k, t from sb;
select attname, format_type(atttypid,atttypmod) from pg_attribute where attrelid='sb_all'::regclass and attnum>0 order by attnum;
select * from sb_all order by 1,2;
