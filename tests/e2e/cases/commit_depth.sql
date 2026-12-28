-- A commit goes back through every call above it, and fails before the stack ends.
create table cd_t (id int);
create procedure cd_deep(z int) language plpgsql as $$ begin if z % 50 = 0 then commit; end if; insert into cd_t values (z); if z < 300 or z > 1000 then call cd_deep(z + 1); end if; if z % 50 = 0 then rollback; end if; end $$;
call cd_deep(1);
select count(*), max(id) from cd_t;
call cd_deep(1001);
select count(*) > 300 from cd_t;
drop procedure cd_deep;
drop table cd_t;
