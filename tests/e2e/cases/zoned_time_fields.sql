-- The fields of a time with its zone, and the short name of a quarter.
select extract(hour from timetz '10:11:12.5+02'), extract(minute from timetz '10:11:12.5+02'), extract(second from timetz '10:11:12.5+02');
select extract(epoch from timetz '10:11:12.5+02'), date_part('epoch', timetz '00:00:00+05'), extract(msec from timetz '10:11:12.5+02'), extract(us from timetz '10:11:12.5+02');
select extract(timezone from timetz '10:11:12-03:30'), extract(timezone_hour from timetz '10:11:12-03:30'), extract(timezone_minute from timetz '10:11:12-03:30');
select pg_typeof(date_part('hour', timetz '10:11:12+02')), pg_typeof(extract(hour from timetz '10:11:12+02')), date_part(null, timetz '10:11:12+02');
select extract(day from timetz '10:11:12+02');
select extract(julian from timetz '10:11:12+02');
select extract(bogus from timetz '10:11:12+02');
select extract(hour from time '10:11:12'), extract(timezone from timestamptz '2026-01-01 00:00+00') = extract(timezone from timestamptz '2026-01-01 00:00+00');
select extract(timezone from time '10:11:12');
select extract(qtr from date '2026-04-02'), date_trunc('qtr', timestamp '2026-05-02');
create table shifts(id int, starts timetz);
insert into shifts values (1, '08:30+02'), (2, '22:15:30-05'), (3, null);
select id, extract(hour from starts), date_part('minute', starts) from shifts order by id;
create index shifts_hour on shifts(extract(hour from starts));
drop table shifts;
select extract(quarters from date '2026-04-02');
