-- Documents of more than a million words, and those with too many different ones.
select length(to_tsvector('simple', repeat('a b c ', 400000) || 'last'));
select to_tsvector('simple', repeat('a ', 1200000) || 'last') @@ 'last'::tsquery;
select length(to_tsvector('simple', (select string_agg('w' || g, ' ') from generate_series(1, 90000) g)));
select length(to_tsvector('simple', (select string_agg('w' || g, ' ') from generate_series(1, 200000) g)));
select length(to_tsvector('simple', (select string_agg('ab' || g, ' ') from generate_series(1, 150000) g)));
select length(to_tsvector('simple', (select json_agg('w' || g) from generate_series(1, 200000) g)));
create table search_long(body text, v tsvector);
create trigger fill before insert on search_long for each row execute function tsvector_update_trigger(v, 'pg_catalog.simple', body);
insert into search_long select string_agg('w' || g, ' ') from generate_series(1, 200000) g;
insert into search_long select string_agg('w' || g, ' ') from generate_series(1, 90000) g returning length(v);
drop table search_long;
