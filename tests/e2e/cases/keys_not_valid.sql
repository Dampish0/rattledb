-- A foreign key that is NOT VALID: only rows whose key changes are checked.
-- setup
DROP TABLE IF EXISTS ku_f, ku_f2, ku_p CASCADE;
create table ku_p(id int primary key);
create table ku_f(id int, p int, x int);
insert into ku_f values (1, 5, 0);
alter table ku_f add constraint ku_fk foreign key (p) references ku_p not valid;
update ku_f set x = 1;
update ku_f set p = 5;
update ku_f set p = 6;
update ku_f set p = p, x = 3;
begin;
insert into ku_f values (2, 7, 0);
rollback;
create table ku_f2(id int primary key, p int, x int);
alter table ku_f2 add constraint ku_fk2 foreign key (p) references ku_p deferrable initially deferred not valid;
-- multi
begin; insert into ku_f2 values (1, 9, 0); update ku_f2 set x = 4; commit;
-- end
rollback;
insert into ku_f2 values (1, null, 0);
drop table ku_f, ku_f2, ku_p;
-- Rows that this transaction inserted before and after a savepoint.
create table ku_p(id int primary key);
begin;
create table ku_f(id int, p int, x int);
insert into ku_f values (1, 5, 0);
alter table ku_f add constraint ku_fk foreign key (p) references ku_p not valid;
savepoint a;
update ku_f set x = 1;
rollback to a;
update ku_f set p = p;
rollback;
create table ku_f(id int, p int, x int);
insert into ku_f values (1, 5, 0);
begin;
insert into ku_f values (2, 6, 0);
alter table ku_f add constraint ku_fk foreign key (p) references ku_p not valid;
savepoint a;
update ku_f set x = 1 where id = 1;
update ku_f set x = 1 where id = 2;
rollback to a;
savepoint b;
insert into ku_f values (3, null, 0);
update ku_f set x = 1 where id = 3;
rollback;
begin;
savepoint a;
update ku_f set x = 1;
release a;
alter table ku_f add constraint ku_fk foreign key (p) references ku_p not valid;
update ku_f set x = 2;
rollback;
drop table ku_f, ku_p;
