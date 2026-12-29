-- An UPDATE of many rows that changes keys of indexes is made as one block. It
-- must do what one row after the other would.
-- setup
DROP TABLE IF EXISTS bk, bk2, bkn, bku, bkf, bkp, bkpart, bkm, bklog, bkw CASCADE;
CREATE TABLE bk (id int PRIMARY KEY, a int, b int, name text, u int);
CREATE INDEX bk_a ON bk (a);
CREATE INDEX bk_ba ON bk (b DESC, a, name);
CREATE UNIQUE INDEX bk_u ON bk (u) INCLUDE (b);
INSERT INTO bk SELECT i, i * 7 % 5000, i % 100, 'Name ' || i, CASE WHEN i % 3 > 0 THEN i END FROM generate_series(1, 12000) i;
UPDATE bk SET a = a + 1;
SELECT count(*), sum(a), min(a), max(a) FROM bk;
SET enable_seqscan = off;
SELECT count(*), sum(id) FROM bk WHERE a = 78;
SELECT id, a, b, name FROM bk WHERE b = 77 AND a BETWEEN 100 AND 400 ORDER BY a, id;
SELECT count(*), sum(a) FROM bk WHERE a >= 0;
SELECT count(*), sum(a) FROM bk WHERE b >= 0;
RESET enable_seqscan;
-- Some keys change and others stay, some become NULL or were.
UPDATE bk SET a = CASE WHEN id % 4 = 0 THEN a WHEN id % 4 = 1 THEN NULL ELSE -a END, name = upper(name) WHERE id % 5 < 3;
UPDATE bk SET a = coalesce(a, 7) WHERE a IS NULL OR a < 0;
UPDATE bk SET a = NULL WHERE b < 5;
SET enable_seqscan = off;
SELECT count(*), sum(id) FROM bk WHERE a IS NULL;
SELECT count(*), sum(id) FROM bk WHERE a = 7;
SELECT count(*), sum(id), sum(a) FROM bk WHERE a < 0;
SELECT id, a, name FROM bk WHERE b = 3 AND a IS NULL ORDER BY id LIMIT 3;
SELECT id, a, name FROM bk WHERE b = 50 ORDER BY b DESC, a, name LIMIT 5;
RESET enable_seqscan;
-- A unique index: each row finds what those before it have left.
TRUNCATE bk;
INSERT INTO bk SELECT i, i * 7 % 5000, i % 100, 'Name ' || i, CASE WHEN i % 3 > 0 THEN i END FROM generate_series(1, 12000) i;
UPDATE bk SET id = id + 1;
UPDATE bk SET id = id - 1;
TRUNCATE bk;
INSERT INTO bk SELECT i, i * 7 % 5000, i % 100, 'Name ' || i, CASE WHEN i % 3 > 0 THEN i END FROM generate_series(1, 12000) i;
UPDATE bk SET id = id + 1 WHERE id > 5000;
UPDATE bk SET u = u + 1;
UPDATE bk SET u = 100000 + id / 2;
UPDATE bk SET u = 100000 + id / 2 WHERE id > 6000 AND id % 2 = 0 OR id = 9001;
UPDATE bk SET u = 5;
UPDATE bk SET u = 5 WHERE id = 1 OR id > 11000 AND u IS NULL;
UPDATE bk SET u = id / 2 WHERE id > 4000;
SELECT count(*), sum(id), min(id), max(id), count(u), sum(u) FROM bk;
UPDATE bk SET id = id + 20000;
UPDATE bk SET id = -id, u = u + 30000 WHERE id % 2 = 0;
UPDATE bk SET u = NULL WHERE id < 0;
SELECT count(*), sum(id), min(id), max(id), count(u), sum(u) FROM bk;
SET enable_seqscan = off;
SELECT count(*), sum(id) FROM bk WHERE id > -100000;
SELECT id, a, u, name FROM bk WHERE id IN (20000, 20001, 20003, -20002, 77) ORDER BY id;
SELECT id, u FROM bk WHERE u IN (1, 5, 30005, 11999) ORDER BY id;
RESET enable_seqscan;
UPDATE bk SET id = abs(id) - 20000, u = CASE WHEN id % 3 = 0 THEN id END;
SELECT count(*), sum(id), min(id), max(id), count(u), sum(u) FROM bk;
-- The first error wins, whatever is wrong with later rows.
CREATE TABLE bku AS SELECT * FROM bk;
TRUNCATE bk;
INSERT INTO bk SELECT * FROM bku ORDER BY id;
DROP TABLE bku;
ALTER TABLE bk ADD CONSTRAINT bk_low CHECK (b < 1000);
UPDATE bk SET id = id + 1, b = CASE WHEN id = 9000 THEN 2000 ELSE b END;
UPDATE bk SET id = id + 1, b = CASE WHEN id = 1 THEN 2000 ELSE b END;
UPDATE bk SET a = a + 1, b = CASE WHEN id = 9000 THEN 2000 ELSE b END;
UPDATE bk SET id = NULL WHERE id > 6000;
UPDATE bk SET a = 100 / (id - 7000);
UPDATE bk SET a = a + 2147480000;
-- multi
DO $$ BEGIN
  UPDATE bk SET name = repeat(md5(id::text), 2) || CASE WHEN id = 8000 THEN (SELECT string_agg(md5(g::text), '') FROM generate_series(1, 400) g) ELSE '' END;
EXCEPTION WHEN program_limit_exceeded THEN RAISE NOTICE 'too long';
END $$;
-- end
SELECT count(*), sum(a), sum(b), max(length(name)) FROM bk;
-- Savepoints, and more changes of the same rows.
BEGIN;
UPDATE bk SET a = id;
SAVEPOINT s;
UPDATE bk SET a = -a, b = a % 7;
SELECT count(*), sum(a), sum(b) FROM bk WHERE a < 0;
UPDATE bk SET a = 5 WHERE id = 77;
DELETE FROM bk WHERE id BETWEEN 1000 AND 3000;
SELECT count(*), sum(a), sum(b) FROM bk WHERE a < 100;
ROLLBACK TO s;
SELECT count(*), sum(a), sum(b) FROM bk WHERE a < 100;
INSERT INTO bk SELECT i, i, i % 10 FROM generate_series(20001, 23000) i;
UPDATE bk SET a = a + 1, b = b + 1;
DELETE FROM bk WHERE id > 20000 AND id % 2 = 0;
UPDATE bk SET a = a + 1 WHERE id > 11000;
SET LOCAL enable_seqscan = off;
SELECT count(*), sum(a), sum(b) FROM bk WHERE a > 11000;
SELECT id, a, b FROM bk WHERE a = 11502 OR a = 22003 ORDER BY id;
COMMIT;
SELECT count(*), sum(id), sum(a), sum(b) FROM bk;
SET enable_seqscan = off;
SELECT count(*), sum(id), sum(a), sum(b) FROM bk WHERE a > -100000000;
SELECT count(*), sum(id), sum(a), sum(b) FROM bk WHERE id > -100000000;
RESET enable_seqscan;
-- What reads on sees the rows that there were.
BEGIN;
DECLARE old CURSOR FOR SELECT id, a FROM bk WHERE id <= 5000 ORDER BY id;
FETCH 2 FROM old;
UPDATE bk SET a = a + 1000000;
FETCH 2 FROM old;
MOVE FORWARD ALL FROM old;
FETCH BACKWARD 1 FROM old;
SELECT count(*) FROM bk WHERE a > 1000000;
ROLLBACK;
BEGIN ISOLATION LEVEL REPEATABLE READ;
SELECT count(*) FROM bk WHERE a > 11000;
UPDATE bk SET a = a - 11000 WHERE a > 11000;
SELECT count(*) FROM bk WHERE a > 11000;
COMMIT;
BEGIN ISOLATION LEVEL SERIALIZABLE;
UPDATE bk SET a = a + 1;
SELECT count(*), sum(a) FROM bk;
COMMIT;
-- RETURNING, FROM, a view, triggers.
WITH new AS (UPDATE bk SET a = a + 1 RETURNING id, a) SELECT count(*), sum(a) FROM new;
CREATE TABLE bk2 (id int PRIMARY KEY, x int);
INSERT INTO bk2 SELECT i, i * 3 FROM generate_series(1, 6000) i;
UPDATE bk SET a = x, u = -x FROM bk2 WHERE bk2.id = bk.id;
SELECT count(*), sum(a), sum(u) FROM bk WHERE a = id * 3;
UPDATE bk SET a = (SELECT max(x) FROM bk2) + id;
UPDATE bk SET a = (SELECT x FROM bk2 WHERE bk2.id = bk.b);
SELECT count(*), count(a), sum(a) FROM bk;
CREATE TABLE bklog (op text, n bigint, old bigint, new bigint);
CREATE FUNCTION bk_note() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO bklog SELECT TG_OP, count(*), (SELECT sum(id) FROM old_rows), sum(id) FROM new_rows; RETURN NULL; END $$;
CREATE TRIGGER bk_all AFTER UPDATE ON bk REFERENCING OLD TABLE AS old_rows NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION bk_note();
UPDATE bk SET id = -id;
DROP TRIGGER bk_all ON bk;
CREATE FUNCTION bk_one() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.a := NEW.a + 1; IF NEW.id = 77 THEN RETURN NULL; END IF; RETURN NEW; END $$;
CREATE TRIGGER bk_each BEFORE UPDATE ON bk FOR EACH ROW EXECUTE FUNCTION bk_one();
UPDATE bk SET id = -id, a = 1;
UPDATE bk SET id = -id WHERE id < 0;
DROP TRIGGER bk_each ON bk;
SELECT * FROM bklog;
SELECT count(*), sum(id), sum(a) FROM bk;
-- Foreign keys on either side.
CREATE TABLE bkf (id int PRIMARY KEY, p int REFERENCES bk2 ON UPDATE CASCADE);
CREATE INDEX bkf_p ON bkf (p);
INSERT INTO bkf SELECT i, i % 6000 + 1 FROM generate_series(1, 8000) i;
UPDATE bkf SET p = p % 100 + 1;
UPDATE bkf SET p = p + 6000 WHERE id > 5000;
UPDATE bk2 SET id = id + 10000;
SELECT count(*), sum(p), min(p) FROM bkf;
UPDATE bk2 SET x = x + 1;
-- NULLs that are equal, deferred keys, partial and expression indexes.
CREATE TABLE bkn (id int, k int, UNIQUE NULLS NOT DISTINCT (k));
INSERT INTO bkn SELECT i, i FROM generate_series(1, 3000) i;
UPDATE bkn SET k = nullif(k, 1500) + 5000;
UPDATE bkn SET k = NULL WHERE id < 1000;
UPDATE bkn SET k = NULL WHERE id = 1500;
CREATE INDEX ON bkn ((k + 1)) WHERE id > 2000;
UPDATE bkn SET k = k + 5000;
SELECT count(*), count(k), sum(k) FROM bkn;
CREATE TABLE bkp (id int UNIQUE DEFERRABLE);
INSERT INTO bkp SELECT i FROM generate_series(1, 3000) i;
UPDATE bkp SET id = id + 1;
SELECT count(*), sum(id) FROM bkp;
-- Several columns, a key from before ADD COLUMN, numbers that look alike.
CREATE TABLE bkm (k numeric UNIQUE, f float8, t text);
CREATE INDEX ON bkm (f);
INSERT INTO bkm SELECT i, CASE WHEN i % 2 = 0 THEN '-0'::float8 ELSE 'NaN' END, 'T' || i FROM generate_series(1, 4000) i;
UPDATE bkm SET k = k * 1.00, f = abs(f);
SELECT k, f, t FROM bkm ORDER BY k LIMIT 3;
ALTER TABLE bkm ADD COLUMN v int DEFAULT 9, ADD COLUMN w int;
CREATE INDEX bkm_v ON bkm (v, w, t);
INSERT INTO bkm (k, v) SELECT i, i FROM generate_series(4001, 6000) i;
UPDATE bkm SET w = k;
UPDATE bkm SET v = v + 1, t = lower(t) WHERE k > 100;
SET enable_seqscan = off;
SELECT count(*), sum(k), sum(w) FROM bkm WHERE v = 10;
SELECT k, v, w, t FROM bkm WHERE v = 9 AND w < 4;
SELECT count(*) FROM bkm WHERE k = 77.0;
SELECT count(*) FROM bkm WHERE f = 0;
RESET enable_seqscan;
-- Partitions, and rows that go from one to another.
CREATE TABLE bkpart (id int, a int) PARTITION BY RANGE (id);
CREATE TABLE bkpart1 PARTITION OF bkpart FOR VALUES FROM (0) TO (3000);
CREATE TABLE bkpart2 PARTITION OF bkpart FOR VALUES FROM (3000) TO (90000);
CREATE INDEX ON bkpart (a);
INSERT INTO bkpart SELECT i, i FROM generate_series(1, 6000) i;
UPDATE bkpart SET a = a + 1;
UPDATE bkpart SET id = id + 1000, a = a + 1;
UPDATE bkpart2 SET a = -a;
SELECT tableoid::regclass, count(*), sum(id), sum(a) FROM bkpart GROUP BY 1 ORDER BY 1;
-- multi
DO $$ BEGIN
  FOR r IN 1..3 LOOP
    BEGIN
      UPDATE bkn SET k = k + 100000 * r;
      IF r = 2 THEN RAISE unique_violation; END IF;
    EXCEPTION WHEN unique_violation THEN NULL;
    END;
  END LOOP;
END $$;
-- end
SELECT count(*), sum(k), max(k) FROM bkn;
DROP TABLE bk, bk2, bkn, bkf, bkp, bkpart, bkm, bklog CASCADE;
DROP FUNCTION bk_note, bk_one;
