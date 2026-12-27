-- A subquery that reads the row around it runs once for each different
-- question. Nobody may see that, whatever it asks.
CREATE SCHEMA answers;
SET search_path = answers;
CREATE TABLE a (id int PRIMARY KEY, k int, k2 int, n numeric, f float8, t text, j jsonb, d int);
CREATE TABLE b (id int PRIMARY KEY, k int, k2 int, n numeric, m numeric(8,2), t text, d int);
INSERT INTO a SELECT i, CASE WHEN i % 9 = 0 THEN NULL ELSE i % 5 END, i % 2, (i % 4)::numeric, i % 3, 't' || i % 3, jsonb_build_object('v', i % 2), i % 7 FROM generate_series(1, 30) i;
INSERT INTO b SELECT i, CASE WHEN i % 8 = 0 THEN NULL ELSE i % 4 END, i % 2, i * 1.5, i / 4.0, 't' || i % 4, i % 7 FROM generate_series(1, 50) i;
-- Where: 4 has an empty group, and NULL equals nothing.
SELECT id FROM a WHERE n < (SELECT avg(n) FROM b WHERE b.k = a.k) ORDER BY id;
SELECT id FROM a WHERE 0 = (SELECT count(*) FROM b WHERE b.k = a.k) ORDER BY id;
SELECT id FROM a WHERE (SELECT sum(n) FROM b WHERE b.k = a.k) IS NULL ORDER BY id;
SELECT id FROM a WHERE d <= (SELECT max(d) FROM b WHERE b.k = a.k AND b.d < a.d) ORDER BY id;
SELECT id FROM a WHERE id < (SELECT id FROM b WHERE b.k = a.k ORDER BY m DESC, id LIMIT 1) ORDER BY id;
SELECT id FROM a WHERE d > (SELECT min(b.d) FROM b WHERE b.k = a.k AND b.k2 = a.k2) ORDER BY id;
-- In the list, with every kind of total.
SELECT id, k, (SELECT count(*) FROM b WHERE b.k = a.k), (SELECT count(t) FROM b WHERE b.k = a.k), (SELECT sum(m) FROM b WHERE b.k = a.k), (SELECT avg(m) FROM b WHERE a.k = b.k), (SELECT min(m) FROM b WHERE b.k = a.k), (SELECT max(id) FROM b WHERE b.k = a.k) FROM a ORDER BY id;
SELECT id, (SELECT bool_and(id > 3) FROM b WHERE b.k = a.k), (SELECT bool_or(id > 48) FROM b WHERE b.k = a.k), (SELECT count(DISTINCT t) FROM b WHERE b.k = a.k), (SELECT round(stddev(n), 6) FROM b WHERE b.k = a.k), (SELECT string_agg(t, ',' ORDER BY id) FROM b WHERE b.k = a.k AND id < 20) FROM a WHERE id < 12 ORDER BY id;
SELECT id, (SELECT coalesce(sum(d), -1) + count(*) * 2 FROM b WHERE b.k = a.k), (SELECT sum(d) FILTER (WHERE k2 = 1) FROM b WHERE b.k = a.k AND m > 1), (SELECT count(*) || '!' FROM b WHERE b.k = a.k + 1) FROM a WHERE id < 12 ORDER BY id;
SELECT id, (SELECT count(*) FROM b WHERE b.k = a.k HAVING count(*) > 11), (SELECT max(b.d) + a.id FROM b WHERE b.k = a.k) FROM a WHERE id < 12 ORDER BY id;
SELECT id, ARRAY(SELECT id FROM b WHERE b.k = a.k AND b.id < 20 ORDER BY id) FROM a WHERE id < 12 ORDER BY id;
SELECT id, k IN (SELECT b.d FROM b WHERE b.k2 = a.k2 AND b.id < 9), d > ALL (SELECT b.d FROM b WHERE b.k = a.k), d = ANY (SELECT b.d FROM b WHERE b.k = a.k), (k, d) IN (SELECT b.k, b.d FROM b WHERE b.k2 = a.k2) FROM a ORDER BY id;
SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k AND b.d > a.d) ORDER BY id;
SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.k = a.k AND b.d > a.d AND b.n > a.n * 30) ORDER BY id;
-- In a join condition, below a LATERAL and in the order.
SELECT a.id, b.id FROM a JOIN b ON a.id = b.id AND b.n > (SELECT avg(n) FROM b c WHERE c.k = a.k) ORDER BY 1;
SELECT a.id, b.id FROM a LEFT JOIN b ON a.id = b.id AND a.n > (SELECT avg(n) FROM b c WHERE c.k = a.k) ORDER BY 1, 2;
SELECT a.id, b.id FROM a RIGHT JOIN b ON a.id = b.id AND EXISTS (SELECT FROM b c WHERE c.k = a.k AND c.n > b.n) ORDER BY 2, 1;
SELECT a.id, b.id FROM a FULL JOIN b ON a.id = b.id AND b.n >= (SELECT max(n) FROM b c WHERE c.k = a.k) ORDER BY 1, 2;
SELECT a.id, l.* FROM a LEFT JOIN LATERAL (SELECT max(b.id) AS top, count(*) FROM b WHERE b.k = a.k) l ON true WHERE a.id < 12 ORDER BY 1;
SELECT a.id, l.x FROM a, LATERAL (SELECT (SELECT sum(b.d) FROM b WHERE b.k = a.k AND b.k2 = c.k2) AS x FROM b c WHERE c.id = a.id) l ORDER BY 1;
SELECT id FROM a ORDER BY (SELECT count(*) FROM b WHERE b.k = a.k) DESC, id LIMIT 7;
-- Two levels deep the inner one reads both rows.
SELECT id, (SELECT count(*) FROM b WHERE b.k = a.k AND b.d < (SELECT avg(c.d) FROM b c WHERE c.k2 = a.k2 AND c.k = b.k)) FROM a WHERE id < 20 ORDER BY id;
SELECT id, (SELECT max((SELECT count(*) FROM b c WHERE c.k = a.k AND c.d = b.d)) FROM b WHERE b.k2 = a.k2) FROM a WHERE id < 20 ORDER BY id;
-- A query WITH, one outside and one that reads the row.
WITH w AS (SELECT k, d FROM b WHERE id < 30) SELECT id, (SELECT sum(d) FROM w WHERE w.k = a.k) FROM a WHERE id < 12 ORDER BY id;
SELECT id, (WITH w AS (SELECT d FROM b WHERE b.k = a.k) SELECT sum(x.d) FROM w x, w y WHERE x.d = y.d) FROM a WHERE id < 12 ORDER BY id;
WITH RECURSIVE r(n, c) AS (SELECT 1, 0::bigint UNION ALL SELECT n + 1, (SELECT count(*) FROM b WHERE b.k = r.n % 4) FROM r WHERE n < 9) SELECT * FROM r ORDER BY n;
-- Groups: totals of the query around it, and columns that a set lacks.
SELECT k, (SELECT count(*) FROM b WHERE b.d < sum(a.d) / 10) FROM a GROUP BY k ORDER BY k;
SELECT k, k2, (SELECT count(*) FROM b WHERE b.k IS NOT DISTINCT FROM a.k) FROM a GROUP BY CUBE (k, k2) ORDER BY k, k2, 3;
-- Equal values that can be told apart are different questions.
CREATE TABLE v (id int, n numeric, f float8, c text, j jsonb, i interval, r numeric[]);
INSERT INTO v VALUES (1, 1.0, 0, 'a', '1.0', '1 month', '{1}'), (2, 1.00, '-0', 'A', '1.00', '30 days', '{1.0}'), (3, 1, 0, 'a', '1', '720 hours', '{1}'), (4, 1.0, '-0', 'A', '1.0', '1 month', '{1.0}'), (5, NULL, NULL, NULL, NULL, NULL, NULL), (6, NULL, 'NaN', NULL, 'null', NULL, NULL);
SELECT id, (SELECT v.n::text || count(*) FROM b WHERE b.k = v.n), (SELECT v.f::text || count(*) FROM b WHERE b.k = v.f), (SELECT v.j::text || count(*) FROM b WHERE b.k = 1), (SELECT v.i::text || count(*) FROM b WHERE b.k = 1), (SELECT v.r::text || count(*) FROM b WHERE b.k = v.r[1]) FROM v ORDER BY id;
SELECT id, (SELECT max(b.id + scale(v.n)) FROM b WHERE b.id = v.n), (SELECT count(*) FROM b WHERE b.t = 't' || v.n) FROM v ORDER BY id;
CREATE EXTENSION citext SCHEMA answers;
CREATE TABLE w (id int, t citext);
INSERT INTO w VALUES (1, 'a'), (2, 'A'), (3, 'a'), (4, 'B'), (5, 'b');
SELECT id, (SELECT w.t::text || count(*) FROM w x WHERE x.t = w.t), (SELECT min(x.id) FROM w x WHERE x.t = w.t) FROM w ORDER BY id;
DROP TABLE w;
DROP EXTENSION citext;
-- Equal totals that look different: the first one counts.
SELECT id, (SELECT max(x.n) FROM v x WHERE x.f = v.f), (SELECT min(x.n) FROM v x WHERE x.f = v.f) FROM v ORDER BY id;
-- An error of one group shows only when a row asks for it.
CREATE TABLE z (k int, n int);
INSERT INTO z VALUES (0, 1), (0, 5), (1, 0), (1, 2), (2, 4);
SELECT id, (SELECT sum(100 / z.n) FROM z WHERE z.k = a.k) FROM a WHERE k IN (0, 2, 3, 4) ORDER BY id;
SELECT id, (SELECT sum(100 / z.n) FROM z WHERE z.k = a.k) FROM a WHERE k IN (0, 1) ORDER BY id;
SELECT id, CASE WHEN k <> 1 THEN (SELECT sum(100 / z.n) FROM z WHERE z.k = a.k) END FROM a WHERE id < 12 ORDER BY id;
SELECT id, (SELECT 10 / count(*) FROM z WHERE z.k = a.k) FROM a WHERE k < 3 ORDER BY id;
SELECT id, (SELECT 10 / count(*) FROM z WHERE z.k = a.k) FROM a WHERE k < 4 ORDER BY id;
SELECT id, (SELECT n FROM z WHERE z.k = a.k) FROM a WHERE k = 2 ORDER BY id;
SELECT id, (SELECT n FROM z WHERE z.k = a.k) FROM a WHERE k IN (0, 2) ORDER BY id;
SELECT id, (SELECT sum(x) FROM (VALUES (9223372036854775807), (1)) q(x) WHERE a.k = 1) FROM a WHERE k = 2 ORDER BY id;
-- What is volatile runs for every row.
CREATE SEQUENCE s;
SELECT count(*) FROM a WHERE (SELECT nextval('s') FROM b WHERE b.id = a.k2 + 1) > 0;
SELECT last_value FROM s;
SELECT count(DISTINCT (SELECT random() + count(*) FROM b WHERE b.k = a.k2)) > 25 FROM a;
SELECT count(DISTINCT x) FROM (SELECT (SELECT max(b.id) + nextval('s') FROM b WHERE b.k = a.k2) AS x FROM a) q;
SELECT last_value FROM s;
SELECT id, (SELECT sum(g) FROM generate_series(1, a.k) g), (SELECT count(*) FROM regexp_split_to_table(a.t, '') g) FROM a WHERE id < 12 ORDER BY id;
-- Functions: what they write and say stays the same.
CREATE TABLE log (k int);
CREATE FUNCTION note(x int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (x); RETURN x; END $$;
SELECT id, note(k2), (SELECT count(*) FROM log WHERE log.k = a.k2) FROM a WHERE id < 7 ORDER BY id;
SELECT count(*) FROM log;
SELECT id, (SELECT note(b.id) FROM b WHERE b.id = a.k2 + 1) FROM a WHERE id < 7 ORDER BY id;
SELECT count(*) FROM log;
CREATE FUNCTION told(x int) RETURNS int LANGUAGE plpgsql STABLE AS $$ BEGIN RAISE NOTICE 'told %', x; RETURN x * 2; END $$;
SELECT id, (SELECT told(b.id) FROM b WHERE b.id = a.k2 + 1) FROM a WHERE id < 5 ORDER BY id;
SELECT id, set_config('answers.x', id::text, false), (SELECT current_setting('answers.x') || max(b.id) FROM b WHERE b.k = a.k2) FROM a WHERE id < 5 ORDER BY id;
-- Statements that write see the tables as they were.
BEGIN;
UPDATE b SET n = n - (SELECT avg(n) FROM b x WHERE x.k = b.k) WHERE m > (SELECT avg(m) FROM b x WHERE x.k = b.k);
SELECT id, round(n, 4) FROM b ORDER BY id LIMIT 45;
DELETE FROM b WHERE n < (SELECT avg(n) FROM b x WHERE x.k = b.k);
SELECT id, k FROM b ORDER BY id;
UPDATE a SET d = d + 1 WHERE id < 9 RETURNING id, d, (SELECT sum(x.d) FROM a x WHERE x.k = a.k), (SELECT count(*) FROM b WHERE b.k = a.k);
MERGE INTO a USING b ON a.id = b.id WHEN MATCHED AND b.d < (SELECT avg(d) FROM b x WHERE x.k = a.k) THEN DELETE WHEN MATCHED THEN UPDATE SET d = (SELECT count(*) FROM b x WHERE x.k = a.k) WHEN NOT MATCHED THEN INSERT (id, k, d) VALUES (b.id, b.k, (SELECT count(*) FROM a x WHERE x.k2 = b.k2));
SELECT id, k, d FROM a ORDER BY id;
INSERT INTO a (id, k, d) SELECT 100 + id, k, (SELECT count(*) FROM a x WHERE x.k = b.k) FROM b WHERE id < 45 ORDER BY id RETURNING id, d, (SELECT count(*) FROM a x WHERE x.k = a.k);
ROLLBACK;
-- A trigger writes what the subquery reads.
CREATE FUNCTION logs() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (NEW.k2); RETURN NEW; END $$;
CREATE TRIGGER logs BEFORE UPDATE ON a FOR EACH ROW EXECUTE FUNCTION logs();
BEGIN;
TRUNCATE log;
UPDATE a SET d = (SELECT count(*) FROM log WHERE log.k = a.k2) WHERE id < 7;
SELECT id, d FROM a WHERE id < 7 ORDER BY id;
ROLLBACK;
-- A prepared statement asks again each time.
PREPARE p(int) AS SELECT id, (SELECT count(*) FROM b WHERE b.k = a.k AND b.id > $1) FROM a WHERE id < 8 ORDER BY id;
EXECUTE p(0);
BEGIN;
INSERT INTO b (id, k) SELECT 100 + i, 1 FROM generate_series(1, 5) i;
EXECUTE p(0);
EXECUTE p(20);
ROLLBACK;
EXECUTE p(0);
-- So does a cursor, for rows that it fetches later.
BEGIN;
DECLARE c CURSOR FOR SELECT id, (SELECT count(*) FROM b WHERE b.k = a.k) FROM a ORDER BY id;
FETCH 3 FROM c;
DELETE FROM b;
FETCH 6 FROM c;
ROLLBACK;
-- Inside a function, whose statements see what those before them did.
CREATE FUNCTION totals() RETURNS SETOF text LANGUAGE plpgsql AS $$ DECLARE r record; BEGIN FOR i IN 1..2 LOOP FOR r IN SELECT id, (SELECT count(*) FROM b WHERE b.k = a.k) AS c FROM a WHERE id < 5 ORDER BY id LOOP RETURN NEXT i || ': ' || r.id || ' ' || r.c; END LOOP; INSERT INTO b (id, k) VALUES (200 + i, i); END LOOP; END $$;
BEGIN;
SELECT * FROM totals();
ROLLBACK;
-- Row-level policies, of the table that is read and with subqueries of their own.
CREATE ROLE answers_reader;
CREATE TABLE seen (k int, who text);
INSERT INTO seen VALUES (1, 'answers_reader'), (2, 'answers_reader'), (3, 'other');
GRANT USAGE ON SCHEMA answers TO answers_reader;
GRANT SELECT ON a, b, seen TO answers_reader;
ALTER TABLE b ENABLE ROW LEVEL SECURITY;
CREATE POLICY b_seen ON b USING (EXISTS (SELECT 1 FROM seen WHERE seen.k = b.k AND who = current_user) AND d < (SELECT max(k) + 3 FROM seen WHERE seen.k >= b.k2));
SET ROLE answers_reader;
SELECT id, k, d FROM b ORDER BY id;
SELECT id, k, (SELECT count(*) FROM b WHERE b.k = a.k), (SELECT max(id) FROM b WHERE b.k = a.k AND b.d < a.d) FROM a ORDER BY id;
RESET ROLE;
SELECT id, k, (SELECT count(*) FROM b WHERE b.k = a.k) FROM a WHERE id < 8 ORDER BY id;
DROP POLICY b_seen ON b;
CREATE POLICY b_set ON b USING (k = current_setting('answers.k')::int);
SET answers.k = 1;
SET ROLE answers_reader;
SELECT i, set_config('answers.k', (i % 3)::text, false), (SELECT count(*) FROM b WHERE b.k2 = i % 2) FROM generate_series(1, 8) i;
RESET ROLE;
-- Partitions and inheritance.
CREATE TABLE p (k int, d int) PARTITION BY LIST (k);
CREATE TABLE p1 (k int, d int);
ALTER TABLE p ATTACH PARTITION p1 FOR VALUES IN (0, 1);
CREATE TABLE p2 PARTITION OF p DEFAULT;
INSERT INTO p SELECT k, d FROM b;
SELECT id, (SELECT sum(d) FROM p WHERE p.k = a.k) FROM a WHERE id < 12 ORDER BY id;
UPDATE p SET d = (SELECT count(*) FROM p x WHERE x.k = p.k AND x.d = p.d) WHERE d > (SELECT avg(d) FROM p x WHERE x.k = p.k);
SELECT k, d, count(*) FROM p GROUP BY k, d ORDER BY k, d;
-- More questions than an index answers one by one, with rows and without.
CREATE TABLE big (id int, k int, u int, n numeric(10,2));
INSERT INTO big SELECT i, i * 7919 % 2500, i, i % 977 / 4.0 FROM generate_series(1, 5000) i;
SELECT count(*), sum(id) FROM big x WHERE n > (SELECT avg(n) FROM big y WHERE y.k = x.k);
SELECT count(*), sum(id) FROM big x WHERE n >= (SELECT max(n) FROM big y WHERE y.k = x.k - 1000);
CREATE INDEX ON big (k);
CREATE INDEX ON big (u);
ANALYZE big;
SELECT count(*), sum(id) FROM big x WHERE n > (SELECT avg(n) FROM big y WHERE y.k = x.k);
SELECT count(*), sum(id) FROM big x WHERE n = (SELECT max(n) FROM big y WHERE y.u = x.u);
SELECT sum(c), count(c) FROM (SELECT (SELECT sum(y.n) FROM big y WHERE y.k = x.u) AS c FROM big x) q;
DROP SCHEMA answers CASCADE;
DROP ROLE answers_reader;
