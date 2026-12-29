-- INSERT ... SELECT of many rows writes them as one block. It must do what one
-- row after the other would.
-- setup
DROP TABLE IF EXISTS bi_part, bi, bi2, bi3, bif, bil, bip, bis, bix, bilog CASCADE;
CREATE TABLE bi (id int PRIMARY KEY, a int, u int, name text, d int DEFAULT 5, CONSTRAINT bi_a_low CHECK (a < 1000));
CREATE INDEX bi_a ON bi (a DESC, name);
CREATE UNIQUE INDEX bi_u ON bi (u) INCLUDE (d);
CREATE TABLE bi2 (LIKE bi INCLUDING ALL);
INSERT INTO bi2 SELECT i, i * 7 % 1000, CASE WHEN i % 3 > 0 THEN i END, 'Name ' || i FROM generate_series(1, 12000) i;
SELECT count(*), sum(id), sum(a), count(u), sum(d), max(name) FROM bi2;
BEGIN;
INSERT INTO bi SELECT * FROM bi2 ORDER BY a, id DESC;
SELECT count(*), sum(id), sum(a), count(u), sum(d) FROM bi;
SET LOCAL enable_seqscan = off;
SELECT count(*), min(id), max(id) FROM bi WHERE a BETWEEN 100 AND 300;
SELECT id, a, u, d, name FROM bi WHERE id BETWEEN 9995 AND 10003 ORDER BY id;
SELECT id FROM bi WHERE u = 11 OR u = 20 ORDER BY id;
UPDATE bi SET name = 'mine', u = 20000 WHERE id = 7000;
DELETE FROM bi WHERE id = 7001;
SELECT id, u, name FROM bi WHERE id BETWEEN 6999 AND 7002 ORDER BY id;
COMMIT;
SELECT count(*), sum(id), sum(a), count(u), sum(d) FROM bi;
SELECT id, u, name FROM bi WHERE u IN (6998, 7000, 7001, 7003, 20000) ORDER BY id;
-- Errors come at the row where they would, and leave nothing.
INSERT INTO bi SELECT i + 20000, 1, i FROM generate_series(1, 9000) i;
INSERT INTO bi SELECT i + 20000, 1, i + 20000 FROM generate_series(1, 9000) i;
INSERT INTO bi SELECT 9000 - i + 20000, 1, NULL FROM generate_series(1, 9000) i;
INSERT INTO bi SELECT i + 20000, 1, i % 8000 + 20001 FROM generate_series(1, 9000) i;
INSERT INTO bi SELECT i % 8000 + 30000, i / 8 FROM generate_series(1, 9000) i;
INSERT INTO bi SELECT i % 7000 + 30000, i / 8 FROM generate_series(1, 9000) i;
INSERT INTO bi SELECT i + 30000, 100 / (i - 8500) FROM generate_series(1, 9000) i;
INSERT INTO bi SELECT CASE WHEN i = 8500 THEN 3000000000 ELSE i + 30000 END, 1, CASE WHEN i = 8400 THEN 7 END FROM generate_series(1, 9000) i;
INSERT INTO bi SELECT CASE WHEN i = 8400 THEN 3000000000 ELSE i + 30000 END, 1, CASE WHEN i = 8500 THEN 7 END FROM generate_series(1, 9000) i;
INSERT INTO bi SELECT nullif(i, 6000) + 30000 FROM generate_series(1, 9000) i;
SELECT count(*), sum(id), max(id) FROM bi;
-- Savepoints.
BEGIN;
TRUNCATE bi;
INSERT INTO bi SELECT * FROM bi2;
SAVEPOINT a;
INSERT INTO bi SELECT id + 20000, a, u + 20000, name FROM bi2;
SELECT count(*), sum(id) FROM bi;
SAVEPOINT b;
INSERT INTO bi SELECT id + 28000, a, u + 40000, name FROM bi2;
ROLLBACK TO b;
SELECT count(*), sum(id) FROM bi;
ROLLBACK TO a;
INSERT INTO bi SELECT id + 15000, a, u + 15000, 'again' FROM bi2 WHERE id <= 5000;
SELECT count(*), sum(id), count(u) FROM bi;
DELETE FROM bi WHERE id % 10 <> 0;
INSERT INTO bi SELECT id, 1 FROM bi2 WHERE id % 10 <> 0;
SELECT count(*), sum(id), sum(a), count(u) FROM bi;
COMMIT;
SELECT count(*), sum(id), sum(a), count(u) FROM bi;
SELECT id, a, u, name FROM bi WHERE id IN (10, 11, 15010, 15011) ORDER BY id;
-- Into a table and indexes of the same transaction.
BEGIN;
CREATE TABLE bix (id int PRIMARY KEY, v text);
INSERT INTO bix SELECT id, name FROM bi2;
CREATE INDEX bix_v ON bix (v);
INSERT INTO bix SELECT id + 20000, name FROM bi2;
SELECT count(*), sum(id) FROM bix WHERE v = 'Name 77';
COMMIT;
SELECT count(*), sum(id) FROM bix;
CREATE TABLE bis AS SELECT * FROM bi2;
SELECT count(*), sum(id), sum(a) FROM bis;
-- Long values, and a row that needs several pages.
INSERT INTO bix SELECT id + 40000, repeat(name, 1 + id % 300) FROM bi2 WHERE id <= 6000 AND length(repeat(name, 1 + id % 300)) < 2000;
SELECT count(*), sum(length(v)) FROM bix WHERE id > 40000;
DROP INDEX bix_v;
INSERT INTO bix SELECT id + 60000, CASE WHEN id = 3000 THEN (SELECT string_agg(md5(i::text), '') FROM generate_series(1, 2000) i) ELSE name END FROM bi2 WHERE id <= 5000;
SELECT count(*), sum(length(v)) FROM bix WHERE id > 60000;
SELECT length(v), md5(v) FROM bix WHERE id = 63000;
-- Numbers of sequences, and what is given back.
DROP TABLE bis;
CREATE TABLE bis (id serial PRIMARY KEY, v int, w int GENERATED ALWAYS AS (v * 2) STORED);
CREATE UNIQUE INDEX ON bis (v);
INSERT INTO bis (v) SELECT id FROM bi2 ORDER BY id;
SELECT count(*), min(id), max(id), sum(w), count(*) FILTER (WHERE id = v) FROM bis;
WITH new AS (INSERT INTO bis (v) SELECT id + 20000 FROM bi2 ORDER BY id RETURNING id, v, w) SELECT count(*), sum(v), sum(w) FROM new;
INSERT INTO bis (v) SELECT id FROM bi2 ON CONFLICT DO NOTHING;
INSERT INTO bis (v) SELECT id + 30000 FROM bi2 ON CONFLICT (v) DO UPDATE SET v = -excluded.v;
SELECT count(*), sum(v), count(*) FILTER (WHERE v < 0) FROM bis;
-- NULLs that are equal, partial indexes, expressions and deferred keys.
CREATE TABLE bil (id int, k int, UNIQUE NULLS NOT DISTINCT (k));
INSERT INTO bil SELECT i, nullif(i, 5000) FROM generate_series(1, 6000) i;
INSERT INTO bil SELECT i, NULL FROM generate_series(1, 3000) i;
INSERT INTO bil SELECT i, nullif(i, 7500) FROM generate_series(6001, 9000) i;
SELECT count(*), count(k) FROM bil;
CREATE UNIQUE INDEX ON bil ((id + 1)) WHERE id < 4000;
INSERT INTO bil SELECT i, i FROM generate_series(10000, 14000) i;
INSERT INTO bil SELECT 18000 - i, i FROM generate_series(14001, 18000) i;
SELECT count(*), count(k) FROM bil;
CREATE TABLE bip (id int UNIQUE DEFERRABLE INITIALLY DEFERRED);
BEGIN;
INSERT INTO bip SELECT i % 5000 FROM generate_series(1, 6000) i;
DELETE FROM bip WHERE ctid IN (SELECT max(ctid) FROM bip GROUP BY id HAVING count(*) > 1);
COMMIT;
INSERT INTO bip SELECT i % 5000 + 10000 FROM generate_series(1, 6000) i;
SELECT count(*), count(DISTINCT id) FROM bip;
-- Foreign keys and triggers.
CREATE TABLE bif (id int PRIMARY KEY, p int REFERENCES bi2);
INSERT INTO bif SELECT i, i FROM generate_series(1, 5000) i;
INSERT INTO bif SELECT i, i + 4000 FROM generate_series(5001, 10000) i;
SELECT count(*), sum(p) FROM bif;
CREATE TABLE bilog (op text, n bigint, s bigint);
CREATE FUNCTION bi_note() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO bilog SELECT TG_OP, count(*), sum(id) FROM new_rows; RETURN NULL; END $$;
CREATE TRIGGER bi_all AFTER INSERT ON bif REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION bi_note();
INSERT INTO bif SELECT i, 1 FROM generate_series(20001, 26000) i;
SELECT * FROM bilog;
CREATE FUNCTION bi_one() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.id % 1000 = 0 THEN INSERT INTO bilog VALUES ('row', NEW.id, (SELECT count(*) FROM bif WHERE id > 30000)); END IF; RETURN NEW; END $$;
CREATE TRIGGER bi_each AFTER INSERT ON bif FOR EACH ROW EXECUTE FUNCTION bi_one();
INSERT INTO bif SELECT i, 2 FROM generate_series(30001, 34000) i;
SELECT * FROM bilog ORDER BY op, n;
-- A statement sees the table as it was before.
CREATE TABLE bi3 (id int, n int);
CREATE INDEX ON bi3 (id);
INSERT INTO bi3 SELECT i, i FROM generate_series(1, 3000) i;
INSERT INTO bi3 SELECT id + 3000, (SELECT count(*) FROM bi3) FROM bi3;
SELECT count(*), sum(id), max(n) FROM bi3;
-- multi
DO $$ BEGIN
  FOR r IN 1..3 LOOP
    BEGIN
      INSERT INTO bi SELECT i + 100000 * r, r FROM generate_series(1, 4000) i;
      IF r = 2 THEN RAISE unique_violation; END IF;
    EXCEPTION WHEN unique_violation THEN NULL;
    END;
  END LOOP;
END $$;
-- end
SELECT a, count(*), sum(id) FROM bi WHERE id > 100000 GROUP BY a ORDER BY a;
-- What reads on sees the rows that there were.
BEGIN;
DECLARE before CURSOR FOR SELECT id, a FROM bi WHERE id > 101000 ORDER BY id;
DECLARE plain SCROLL CURSOR FOR SELECT count(*) FROM bi WHERE id > 101000;
FETCH 2 FROM before;
INSERT INTO bi SELECT i + 500000, 1 FROM generate_series(1, 5000) i;
FETCH FROM plain;
MOVE FORWARD ALL FROM before;
FETCH BACKWARD 1 FROM before;
SELECT count(*) FROM bi WHERE id > 101000;
COMMIT;
BEGIN ISOLATION LEVEL REPEATABLE READ;
SELECT count(*) FROM bi WHERE id > 500000;
INSERT INTO bi SELECT i + 510000, 1 FROM generate_series(1, 5000) i;
UPDATE bi SET a = 2 WHERE id BETWEEN 510001 AND 510003;
SELECT a, count(*) FROM bi WHERE id > 500000 GROUP BY a ORDER BY a;
COMMIT;
BEGIN ISOLATION LEVEL SERIALIZABLE;
INSERT INTO bi SELECT i + 520000, 1 FROM generate_series(1, 5000) i;
INSERT INTO bi SELECT i + 520000, 1 FROM generate_series(5000, 9000) i;
ROLLBACK;
SELECT count(*), sum(id) FROM bi WHERE id > 500000;
CREATE TEMP TABLE bi_temp (LIKE bi INCLUDING ALL) ON COMMIT PRESERVE ROWS;
INSERT INTO bi_temp SELECT * FROM bi WHERE id > 500000 ORDER BY id;
INSERT INTO bi_temp SELECT * FROM bi WHERE id > 514000 ORDER BY id;
SELECT count(*), sum(id) FROM bi_temp;
CREATE TABLE bi_part (id int, a int, PRIMARY KEY (id)) PARTITION BY RANGE (id);
CREATE TABLE bi_part1 PARTITION OF bi_part FOR VALUES FROM (0) TO (507000);
CREATE TABLE bi_part2 PARTITION OF bi_part FOR VALUES FROM (507000) TO (600000);
INSERT INTO bi_part SELECT id, a FROM bi WHERE id > 500000 ORDER BY id DESC;
INSERT INTO bi_part1 SELECT i, 0 FROM generate_series(1, 3000) i;
INSERT INTO bi_part2 SELECT i, 0 FROM generate_series(506000, 509000) i;
SELECT tableoid::regclass, count(*), sum(id) FROM bi_part GROUP BY 1 ORDER BY 1;
VACUUM bi;
REINDEX TABLE bi;
SELECT count(*), sum(id), sum(a) FROM bi;
-- cleanup
DROP TABLE bi_temp, bi_part, bi, bi2, bi3, bif, bil, bip, bis, bix, bilog CASCADE;
DROP FUNCTION bi_note, bi_one;
