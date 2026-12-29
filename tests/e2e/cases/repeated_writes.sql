-- Writes that differ only in their constants. From the second one on they run
-- by the plan of the first, which nobody may notice.
-- setup
DROP TABLE IF EXISTS rpw_log, rpw_b, rpw_a;
CREATE TABLE rpw_a (id int PRIMARY KEY, n int NOT NULL DEFAULT 0, big bigint, small smallint, num numeric(6,2), name varchar(5), note text, u uuid, d date, c char(4));
CREATE TABLE rpw_b (id int PRIMARY KEY, a int REFERENCES rpw_a, CHECK (id > 0));
CREATE TABLE rpw_log (k serial, what text);

-- insert
INSERT INTO rpw_a (id, n, name, note) VALUES (1, 10, 'one', 'first');
INSERT INTO rpw_a (id, n, name, note) VALUES (2, -20, 'two', 'it''s');
INSERT INTO rpw_a (id, n, name, note) VALUES (3, - 30, 'three', '');
INSERT INTO rpw_a (id, n, name, note) VALUES (4, 40, 'fourth', 'too long');
INSERT INTO rpw_a (id, n, name, note) VALUES (3, 40, 'four', 'taken');
INSERT INTO rpw_a (id, n, name, note) VALUES (2147483648, 40, 'four', 'too big');
INSERT INTO rpw_a (id, n, name, note) VALUES (-2147483648, 40, 'low', 'lowest');
INSERT INTO rpw_a (id, n, name, note) VALUES (4, NULL, 'four', 'no n');
INSERT INTO rpw_a (id, n, name, note) VALUES (4, '40', 'four', '50');
INSERT INTO rpw_a (id, n, name, note) VALUES (5, 'x', 'five', '50');
INSERT INTO rpw_a (id, n, name, note) VALUES (5, 50, 5, 55) RETURNING *;
INSERT INTO rpw_a (id, n, name, note) VALUES (6, 60, 6, 66) RETURNING *;
SELECT id, n, name, note FROM rpw_a ORDER BY id;

-- update
UPDATE rpw_a SET n = n + 5 WHERE id = 1;
UPDATE rpw_a SET n = n + -7 WHERE id = 2;
UPDATE rpw_a SET n = n + 2147483647 WHERE id = 1;
UPDATE rpw_a SET n = n + 2147483648 WHERE id = 1;
UPDATE rpw_a SET n = n - 1 WHERE id = 3 RETURNING id, n;
UPDATE rpw_a SET n = n - 2 WHERE id = 99 RETURNING id, n;
UPDATE rpw_a SET n = n - -3 WHERE id = 3 RETURNING id, n;
UPDATE rpw_a SET small = 7, big = 8, num = 9 WHERE id = 1;
UPDATE rpw_a SET small = 40000, big = 8, num = 9 WHERE id = 1;
UPDATE rpw_a SET small = -7, big = 8, num = 12345 WHERE id = 1;
UPDATE rpw_a SET small = -7, big = -9223372036854775807, num = -12 WHERE id = 1;
UPDATE rpw_a SET small = -7, big = 3000000000, num = -12 WHERE id = 2;
UPDATE rpw_a SET name = 'abc', c = 'a' WHERE id = 2;
UPDATE rpw_a SET name = 'abcdef', c = 'ab' WHERE id = 2;
UPDATE rpw_a SET name = 'abcde  ', c = 'ab' WHERE id = 2;
UPDATE rpw_a SET d = '2024-02-29' WHERE id = 1;
UPDATE rpw_a SET d = '2024-02-30' WHERE id = 1;
UPDATE rpw_a SET d = d + 1 WHERE id = 1;
UPDATE rpw_a SET d = d - 30 WHERE id = 1;
UPDATE rpw_a SET u = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11' WHERE id = 1;
UPDATE rpw_a SET u = 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A12' WHERE id = 2;
UPDATE rpw_a SET u = 'nonsense' WHERE id = 2;
UPDATE rpw_a SET note = 5 WHERE id = 3;
UPDATE rpw_a SET note = 6 WHERE id = 3;
UPDATE rpw_a SET note = note + 1 WHERE id = 3;
UPDATE rpw_a SET note = note + 2 WHERE id = 3;
UPDATE rpw_a SET nope = 1 WHERE id = 3;
UPDATE rpw_a SET nope = 2 WHERE id = 3;
UPDATE rpw_a SET n = 1 ::int WHERE id = 3;
UPDATE rpw_a SET n = -1 ::int WHERE id = 3;
SELECT * FROM rpw_a ORDER BY id;

-- keys, checks and triggers
INSERT INTO rpw_b VALUES (1, 1);
INSERT INTO rpw_b VALUES (2, 2);
INSERT INTO rpw_b VALUES (3, 77);
INSERT INTO rpw_b VALUES (-3, 1);
DELETE FROM rpw_a WHERE id = 1;
DELETE FROM rpw_a WHERE id = 2;
DELETE FROM rpw_a WHERE id = 3;
CREATE FUNCTION rpw_note() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO rpw_log (what) VALUES (TG_OP || ' ' || OLD.id); RETURN NULL; END $$;
CREATE TRIGGER rpw_t AFTER UPDATE OR DELETE ON rpw_a FOR EACH ROW EXECUTE FUNCTION rpw_note();
UPDATE rpw_a SET n = n + 6 WHERE id = 1;
DELETE FROM rpw_a WHERE id = 4;
DELETE FROM rpw_a WHERE id = 5;
SELECT * FROM rpw_log ORDER BY k;

-- definitions that change in between
ALTER TABLE rpw_a DROP COLUMN big;
UPDATE rpw_a SET small = 1, num = 2 WHERE id = 1;
UPDATE rpw_a SET small = 2, num = 3 WHERE id = 1;
ALTER TABLE rpw_a ALTER COLUMN small TYPE text;
UPDATE rpw_a SET small = 3, num = 4 WHERE id = 1;
UPDATE rpw_a SET small = 4, num = 5 WHERE id = 1;
BEGIN;
ALTER TABLE rpw_a ALTER COLUMN num TYPE int;
UPDATE rpw_a SET small = 5, num = 6 WHERE id = 1 RETURNING small, num;
UPDATE rpw_a SET small = 6, num = 7 WHERE id = 1 RETURNING small, num;
ROLLBACK;
UPDATE rpw_a SET small = 7, num = 8 WHERE id = 1 RETURNING small, num;
UPDATE rpw_a SET small = 8, num = 9 WHERE id = 1 RETURNING small, num;

-- a block that fails, and savepoints
BEGIN;
UPDATE rpw_a SET n = n + 1 WHERE id = 1 RETURNING n;
SAVEPOINT s;
UPDATE rpw_a SET n = n + 2 WHERE id = 1 RETURNING n;
UPDATE rpw_a SET n = n + 2147483647 WHERE id = 1 RETURNING n;
UPDATE rpw_a SET n = n + 3 WHERE id = 1 RETURNING n;
ROLLBACK TO s;
UPDATE rpw_a SET n = n + 4 WHERE id = 1 RETURNING n;
COMMIT;

-- rights
CREATE ROLE rpw_user;
GRANT SELECT, UPDATE ON rpw_a TO rpw_user;
GRANT INSERT ON rpw_log TO rpw_user;
GRANT USAGE ON rpw_log_k_seq TO rpw_user;
SET ROLE rpw_user;
UPDATE rpw_a SET n = n + 1 WHERE id = 1;
UPDATE rpw_a SET n = n + 2 WHERE id = 1;
DELETE FROM rpw_a WHERE id = 6;
RESET ROLE;
REVOKE UPDATE ON rpw_a FROM rpw_user;
SET ROLE rpw_user;
UPDATE rpw_a SET n = n + 3 WHERE id = 1;
UPDATE rpw_a SET n = n + 4 WHERE id = 1;
RESET ROLE;
SELECT id, n, small, num FROM rpw_a ORDER BY id;
BEGIN READ ONLY;
UPDATE rpw_a SET n = n + 5 WHERE id = 1;
ROLLBACK;

-- a view, and a cursor
CREATE VIEW rpw_v AS SELECT id, n FROM rpw_a WHERE n < 100 WITH CHECK OPTION;
UPDATE rpw_v SET n = 50 WHERE id = 1;
UPDATE rpw_v SET n = 60 WHERE id = 1;
UPDATE rpw_v SET n = 160 WHERE id = 1;
BEGIN;
DECLARE c CURSOR FOR SELECT id FROM rpw_a WHERE id = 6 FOR UPDATE;
FETCH c;
UPDATE rpw_a SET n = 61 WHERE CURRENT OF c;
UPDATE rpw_a SET n = 62 WHERE CURRENT OF c;
COMMIT;
SELECT id, n FROM rpw_a ORDER BY id;

-- The time is that of each statement, and in a transaction that of its start.
CREATE TABLE rpw_t (id int, at timestamptz);
INSERT INTO rpw_t (id, at) VALUES (1, CURRENT_TIMESTAMP);
INSERT INTO rpw_t (id, at) VALUES (2, CURRENT_TIMESTAMP);
INSERT INTO rpw_t (id, at) VALUES (3, CURRENT_TIMESTAMP);
INSERT INTO rpw_t (id, at) VALUES (4, CURRENT_TIMESTAMP);
SELECT count(DISTINCT at) FROM rpw_t;
BEGIN;
INSERT INTO rpw_t (id, at) VALUES (5, CURRENT_TIMESTAMP);
INSERT INTO rpw_t (id, at) VALUES (6, CURRENT_TIMESTAMP);
SELECT count(*), count(DISTINCT at), bool_and(at = now()) FROM rpw_t WHERE id > 4;
END;
SELECT count(DISTINCT at) FROM rpw_t;
DROP TABLE rpw_t;

DROP VIEW rpw_v;
DROP TABLE rpw_log, rpw_b, rpw_a;
DROP FUNCTION rpw_note();
DROP ROLE rpw_user;
