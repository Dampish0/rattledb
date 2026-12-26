-- What a session remembers of its parameters from one transaction to the next
-- has to follow every way of changing them.

-- setup
DROP SCHEMA IF EXISTS follow CASCADE;
CREATE SCHEMA follow;
CREATE TABLE follow.t (id int PRIMARY KEY, a int);
INSERT INTO follow.t VALUES (1, 10), (2, 20);
CREATE TABLE follow.child (id int REFERENCES follow.t);

-- The characteristics of a transaction last until its end.
SHOW transaction_isolation;
BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY;
SHOW transaction_isolation;
SHOW transaction_read_only;
UPDATE follow.t SET a = 0 WHERE id = 1;
ROLLBACK;
SHOW transaction_isolation;
SHOW transaction_read_only;
UPDATE follow.t SET a = a + 1 WHERE id = 1 RETURNING a;
BEGIN;
SET TRANSACTION ISOLATION LEVEL REPEATABLE READ;
SHOW transaction_isolation;
COMMIT;
SHOW transaction_isolation;

-- The defaults apply from the next transaction on.
SET default_transaction_read_only = on;
UPDATE follow.t SET a = 0 WHERE id = 1;
SHOW transaction_read_only;
SET default_transaction_read_only = off;
UPDATE follow.t SET a = a + 1 WHERE id = 1 RETURNING a;
SET default_transaction_isolation = 'repeatable read';
SHOW transaction_isolation;
BEGIN;
SHOW transaction_isolation;
SET default_transaction_isolation = 'serializable';
SHOW transaction_isolation;
COMMIT;
SHOW transaction_isolation;
RESET default_transaction_isolation;
SHOW transaction_isolation;

-- A rollback takes back what the transaction set, also to a savepoint.
SET application_name = 'one';
BEGIN;
SET application_name = 'two';
SELECT application_name FROM pg_stat_activity WHERE pid = pg_backend_pid();
SAVEPOINT s;
SET LOCAL application_name = 'three';
SHOW application_name;
ROLLBACK TO s;
SHOW application_name;
ROLLBACK;
SHOW application_name;
SELECT state, wait_event, application_name FROM pg_stat_activity WHERE pid = pg_backend_pid();
RESET application_name;

-- Strings are read as the session says at that moment.
SET escape_string_warning = off;
SET standard_conforming_strings = off;
SELECT 'a\\b' AS s;
BEGIN;
SET LOCAL standard_conforming_strings = on;
SELECT 'a\\b' AS s;
COMMIT;
SELECT 'a\\b' AS s;
RESET standard_conforming_strings;
SELECT 'a\\b' AS s;
RESET escape_string_warning;

-- A replica doesn't check foreign keys, in this statement or the next.
INSERT INTO follow.child VALUES (7);
SET session_replication_role = replica;
INSERT INTO follow.child VALUES (7);
BEGIN;
SET LOCAL session_replication_role = origin;
INSERT INTO follow.child VALUES (8);
ROLLBACK;
INSERT INTO follow.child VALUES (9);
RESET session_replication_role;
INSERT INTO follow.child VALUES (10);
SELECT id FROM follow.child ORDER BY id;

-- The timeout of a transaction counts for each on its own.
SET transaction_timeout = '1h';
SELECT a FROM follow.t WHERE id = 2;
SELECT a FROM follow.t WHERE id = 2;
RESET transaction_timeout;
SELECT a FROM follow.t WHERE id = 2;

-- cleanup
DROP SCHEMA follow CASCADE;
