-- Definitions that are read again inside a transaction still belong to their database.
-- setup
DROP SCHEMA IF EXISTS merged_a, merged_b, merged_c, merged_d CASCADE;
-- setup
DROP ROLE IF EXISTS merged_user;
CREATE ROLE merged_user;
DO $$ BEGIN EXECUTE format('GRANT CREATE ON DATABASE %I TO merged_user', current_database()); END $$;
SET ROLE merged_user;
BEGIN;
CREATE SCHEMA merged_a;
DO $$ BEGIN CREATE TABLE merged_a.t (a int); PERFORM 1 / 0; EXCEPTION WHEN division_by_zero THEN NULL; END $$;
CREATE SCHEMA merged_b;
SAVEPOINT s;
CREATE TABLE merged_b.t (a int);
ROLLBACK TO s;
CREATE SCHEMA merged_c;
COMMIT;
CREATE SCHEMA merged_d;
SELECT nspname, pg_get_userbyid(nspowner) FROM pg_namespace WHERE nspname LIKE 'merged%' ORDER BY 1;
CREATE TYPE merged_a.e AS ENUM ('a');
BEGIN;
ALTER TYPE merged_a.e RENAME TO f;
SAVEPOINT s;
CREATE FUNCTION merged_a.g() RETURNS int LANGUAGE sql AS 'SELECT 1';
DROP FUNCTION merged_a.g();
SELECT 1 / 0;
ROLLBACK TO s;
SELECT has_database_privilege(current_database(), 'CREATE');
COMMIT;
SELECT has_database_privilege(current_database(), 'CREATE'), ('a'::merged_a.f)::text;
DROP SCHEMA merged_a, merged_b, merged_c, merged_d CASCADE;
RESET ROLE;
DO $$ BEGIN EXECUTE format('REVOKE CREATE ON DATABASE %I FROM merged_user', current_database()); END $$;
DROP ROLE merged_user;
