-- A function on the right of RIGHT and FULL JOIN is read once, not once for each row on the left.
create table jf_days(day int, sold int);
insert into jf_days values (2,20),(3,30),(3,31),(9,90);
select g, sold from jf_days right join generate_series(1,5) g on g = day order by 1, 2;
select g, sold from jf_days full join generate_series(1,5) g on g = day order by 1, 2;
select g, count(sold), coalesce(sum(sold),0) from jf_days right join generate_series(1,4) g on g = day group by g order by g;
select g, sold from (select * from jf_days where day > 100) d right join generate_series(1,3) g on g = day order by 1;
select a, b from generate_series(1,3) a full join generate_series(2,5) b on a = b order by a, b;
select a, b, sold from generate_series(1,3) a right join generate_series(2,5) b on a = b left join jf_days on day = b order by b, sold;
select g, n, sold from jf_days right join unnest(array[3,4],array['c','d']) u(g,n) on g = day order by 1, 3;
select g, sold from jf_days d right join (generate_series(1,2) g cross join lateral generate_series(g,2) h) on h = day order by 1, 2;
-- Conditions that make an inner or a left join of it.
select g, sold from jf_days right join generate_series(1,5) g on g = day where sold > 20 order by 1, 2;
select g, sold from jf_days full join generate_series(1,5) g on g = day where sold > 20 order by 1, 2;
select g, sold from jf_days full join generate_series(1,5) g on g = day where g > 2 order by 1, 2;
-- Its arguments read the query around.
select o, (select count(*) from jf_days right join generate_series(1,o) g on g = day) from generate_series(1,4) o order by 1;
select o, (select sum(sold) from jf_days full join generate_series(o,3) g on g = day where sold < 90) from generate_series(1,4) o order by 1;
select o, n from generate_series(1,3) o cross join lateral (select count(*) n from jf_days right join generate_series(1,o+1) g on g = day) x order by 1;
select sold, g from jf_days right join generate_series(1,jf_days.day) g on true;
drop table jf_days;
