-- Without ORDER BY the rows of an IN list come in stored order, not the list's.
create table so(id int primary key,v text);
insert into so select n,'v' || n from unnest(array[7,3,9,1,5]) n;
select id from so where id in (1,3,9);
select id from so where id = any(array[9,1,7]);
update so set v=v || 'x' where id in (1,3,9) returning id,v;
select id from so where id in (1,3,9);
delete from so where id in (5,7) returning id;
select id from so where id between 1 and 9;
select id from so where id in (1,3,9) order by id;
select id from so where id in (1,3,9) order by id desc limit 2;
drop table so;
