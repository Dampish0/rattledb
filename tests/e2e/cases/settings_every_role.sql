-- ALTER ROLE ALL: login settings of every role, below those of a database.
-- setup
DROP DATABASE IF EXISTS e2e_alldb WITH (FORCE);
-- setup
DROP ROLE IF EXISTS e2e_allr;
CREATE ROLE e2e_allr LOGIN;
CREATE DATABASE e2e_alldb OWNER e2e_allr;
ALTER ROLE ALL SET geqo_seed = 0.25;
ALTER ROLE ALL SET from_collapse_limit = 5;
ALTER USER ALL SET join_collapse_limit = 5;
ALTER ROLE ALL SET statement_timeout = '11min';
ALTER ROLE ALL IN DATABASE e2e_alldb SET join_collapse_limit = 6;
ALTER ROLE e2e_allr SET statement_timeout = '12min';
SELECT d.datname, s.setrole, s.setconfig FROM pg_db_role_setting s
  LEFT JOIN pg_database d ON d.oid = s.setdatabase
  WHERE s.setrole = 0 ORDER BY 1 NULLS FIRST;
-- connect e2e_alldb e2e_allr
SHOW geqo_seed;
SHOW from_collapse_limit;
SHOW join_collapse_limit;
SHOW statement_timeout;
SET from_collapse_limit = 1;
RESET from_collapse_limit;
SHOW from_collapse_limit;
-- the owner of the database may set it for every role, but only there
ALTER ROLE ALL IN DATABASE e2e_alldb SET from_collapse_limit = 7;
ALTER ROLE ALL SET from_collapse_limit = 7;
ALTER ROLE ALL RESET ALL;
ALTER ROLE ALL IN DATABASE rattledb SET from_collapse_limit = 7;
-- connect e2e_alldb
SHOW from_collapse_limit;
SHOW join_collapse_limit;
SHOW statement_timeout;
-- connect rattledb e2e_allr
SHOW join_collapse_limit;
SHOW statement_timeout;
-- connect rattledb
ALTER ROLE ALL IN DATABASE nosuch SET geqo_seed = 1;
ALTER ROLE ALL SET nosuch = 3;
ALTER ROLE ALL SET work_mem = -5;
ALTER ROLE ALL RENAME TO x;
ALTER ROLE ALL IN DATABASE e2e_alldb RENAME TO x;
ALTER ROLE ALL;
ALTER ROLE ALL WITH LOGIN;
ALTER GROUP ALL SET geqo_seed = 1;
CREATE ROLE ALL;
DROP ROLE ALL;
-- a role of that name is an ordinary one
CREATE ROLE "all";
ALTER ROLE "all" SET geqo_seed = 1;
SELECT rolname, rolconfig FROM pg_roles WHERE rolname = 'all';
DROP ROLE "all";
-- inside a transaction
BEGIN;
ALTER ROLE ALL SET geqo_threshold = 20;
ROLLBACK;
ALTER ROLE ALL SET geqo_seed TO DEFAULT;
ALTER ROLE ALL RESET statement_timeout;
SELECT setconfig FROM pg_db_role_setting WHERE setrole = 0 AND setdatabase = 0;
ALTER ROLE ALL RESET ALL;
SELECT count(*) FROM pg_db_role_setting WHERE setrole = 0 AND setdatabase = 0;
-- the settings of a database go with it
DROP DATABASE e2e_alldb;
SELECT count(*) FROM pg_db_role_setting WHERE setrole = 0;
DROP ROLE e2e_allr;
-- reserved words name a role only in quotes, and none never does
CREATE ROLE select;
CREATE ROLE none;
CREATE ROLE "none";
CREATE ROLE "user";
GRANT "user" TO table;
GRANT "user" TO none;
REVOKE "user" FROM order;
ALTER ROLE user CONNECTION LIMIT 1;
ALTER ROLE "user" RENAME TO group;
ALTER ROLE "user" RENAME TO none;
ALTER DATABASE rattledb OWNER TO when;
REASSIGN OWNED BY "user" TO where;
DROP OWNED BY end;
GRANT "user" TO "user" GRANTED BY limit;
-- The old word GROUP may stand before who gets a privilege, but not before a member.
CREATE TABLE every_role_t(a int);
GRANT SELECT ON every_role_t TO GROUP "user", GROUP public;
SELECT grantee, privilege_type FROM information_schema.role_table_grants WHERE table_name = 'every_role_t' AND grantee IN ('user', 'PUBLIC') ORDER BY grantee;
SET ROLE "user";
SELECT grantee, privilege_type FROM information_schema.role_table_grants WHERE table_name = 'every_role_t' ORDER BY grantee;
SELECT grantee, privilege_type FROM information_schema.table_privileges WHERE table_name = 'every_role_t' ORDER BY grantee;
RESET ROLE;
REVOKE SELECT ON every_role_t FROM GROUP "user", public;
SELECT count(*) FROM information_schema.role_table_grants WHERE table_name = 'every_role_t' AND grantee IN ('user', 'PUBLIC');
ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO GROUP "user";
ALTER DEFAULT PRIVILEGES REVOKE SELECT ON TABLES FROM GROUP "user";
GRANT SELECT ON every_role_t TO GROUP;
GRANT "user" TO GROUP current_user;
DROP TABLE every_role_t;
DROP ROLE user;
DROP ROLE "user";
