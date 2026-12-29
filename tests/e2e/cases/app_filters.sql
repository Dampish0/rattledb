-- Conditions that applications write around a query, or that hold for a part
-- of the rows only, on tables that are large enough for the ways that spare
-- reading them: the answers have to be the same in every way.
CREATE TABLE af_docs (id int PRIMARY KEY, site int NOT NULL, title text NOT NULL, state varchar(12) NOT NULL, live boolean NOT NULL, weight int, made date NOT NULL);
CREATE TABLE af_revs (doc int NOT NULL, version int NOT NULL, author int, note text, PRIMARY KEY (doc, version));
CREATE TABLE af_old (id bigint PRIMARY KEY, site smallint NOT NULL, title varchar(40) NOT NULL);
CREATE TABLE af_picks (doc int, n int);
INSERT INTO af_docs SELECT i, i % 40, CASE WHEN i % 500 = 0 THEN 'crash ' ELSE 'page ' END || i, (ARRAY['draft','ready','sent','done'])[1 + i % 4], i % 9 = 0,
  CASE WHEN i % 6 <> 0 THEN i * 13 % 997 END, date '2026-01-01' + i % 300 FROM generate_series(1, 24000) i;
INSERT INTO af_revs SELECT d, v, CASE WHEN (d + v) % 5 <> 0 THEN d % 100 END, 'r' || d || '.' || v FROM generate_series(1, 9000) d, generate_series(1, 3) v;
INSERT INTO af_revs SELECT d, 4, 7, 'last' FROM generate_series(3, 9000, 3) d;
INSERT INTO af_old SELECT i, i % 40, 'old ' || i FROM generate_series(20001, 26000) i;
INSERT INTO af_picks VALUES (3, 1), (4, 2), (NULL, 3), (8999, 4), (3, 5), (77777, 6);
CREATE INDEX af_docs_site_made ON af_docs (site, made DESC);
CREATE INDEX af_docs_open ON af_docs (weight) WHERE state <> 'done';
CREATE INDEX af_docs_heavy ON af_docs (made) WHERE weight > 900;
CREATE INDEX af_docs_live ON af_docs (weight, id) WHERE live;
CREATE INDEX af_old_site ON af_old (site);
CREATE INDEX af_revs_author ON af_revs (author);
ANALYZE af_docs; ANALYZE af_revs; ANALYZE af_old; ANALYZE af_picks;

-- Optional filters.
PREPARE af_o(int, text, int) AS SELECT id, state FROM af_docs WHERE ($1 IS NULL OR site = $1) AND ($2 IS NULL OR state = $2) AND ($3 IS NULL OR weight = $3) ORDER BY id LIMIT 4;
EXECUTE af_o(NULL, NULL, NULL); EXECUTE af_o(5, NULL, NULL); EXECUTE af_o(5, 'ready', NULL); EXECUTE af_o(NULL, NULL, 500); EXECUTE af_o(5, 'no', 500); EXECUTE af_o(-1, NULL, NULL);
SELECT count(*) FROM af_docs WHERE (false OR id = 5) AND (1 = 2 OR NULL OR site = 5);
SELECT count(*) FROM af_docs WHERE (1 = 2 OR NULL::boolean);
SELECT count(*) FROM af_docs WHERE (1 = 1 OR id = 5) AND site = 3;

-- What a condition implies for a partial index.
SELECT count(*), min(id) FROM af_docs WHERE state = 'ready' AND weight = 500;
SELECT count(*), min(id) FROM af_docs WHERE state = 'done' AND weight = 500;
SELECT count(*), min(id) FROM af_docs WHERE state IN ('ready', 'sent') AND weight = 500;
SELECT count(*), min(id) FROM af_docs WHERE state IN ('ready', 'done') AND weight < 20;
SELECT count(*), min(id) FROM af_docs WHERE weight = 950 AND made = '2026-02-03';
SELECT count(*), min(id) FROM af_docs WHERE weight >= 901 AND made < '2026-01-20';
SELECT count(*), min(id) FROM af_docs WHERE weight >= 900 AND made < '2026-01-20';
SELECT count(*), min(id) FROM af_docs WHERE weight < 950 AND made < '2026-01-20';
SELECT count(*), min(id) FROM af_docs WHERE live AND weight = 7;
SELECT count(*), min(id) FROM af_docs WHERE live = true AND weight = 7;
SELECT count(*), min(id) FROM af_docs WHERE NOT live AND weight = 7;
PREPARE af_p(text, int) AS SELECT count(*), min(id) FROM af_docs WHERE state = $1 AND weight = $2;
EXECUTE af_p('sent', 500); EXECUTE af_p('done', 500); EXECUTE af_p(NULL, 500); EXECUTE af_p('sent', NULL);

-- A constant that follows from an equality.
SELECT d.id, r.version FROM af_docs d JOIN af_revs r ON r.doc = d.id WHERE d.id = 6 ORDER BY 2;
SELECT d.id, r.version FROM af_docs d JOIN af_revs r ON r.doc = d.id WHERE r.doc = 6 ORDER BY 2;
SELECT d.id, r.version FROM af_docs d LEFT JOIN af_revs r ON r.doc = d.id WHERE d.id IN (9001, 6) ORDER BY 1, 2;
SELECT d.id, r.version FROM af_docs d LEFT JOIN af_revs r ON r.doc = d.id AND r.doc = 6 WHERE d.id < 8 ORDER BY 1, 2;
SELECT d.id, r.doc, r.version FROM af_docs d RIGHT JOIN af_revs r ON r.doc = d.id AND d.id = 6 WHERE r.doc < 8 AND r.version = 1 ORDER BY 2;
SELECT o.id, d.id FROM af_old o JOIN af_docs d ON d.id = o.id JOIN af_docs e ON e.id = d.id WHERE o.id = 20500::bigint;
SELECT count(*) FROM af_docs a JOIN af_docs b ON b.site = a.site AND b.made = a.made WHERE a.site = 7 AND a.id < 400;

-- Conditions around UNION, moved into it or not.
SELECT * FROM (SELECT id, site, title FROM af_docs UNION ALL SELECT id, site, title FROM af_old) x WHERE site = 7 AND id > 23900 ORDER BY id, title;
SELECT * FROM (SELECT id, title FROM af_docs UNION SELECT id, title FROM af_old) x WHERE id = 20001 ORDER BY title;
SELECT * FROM (SELECT id, title FROM af_docs UNION ALL SELECT id::int, title FROM af_old) x WHERE id IN (3, 20001) ORDER BY id, title;
SELECT kind, count(*) FROM (SELECT 'doc' AS kind, site FROM af_docs UNION ALL SELECT 'old', site FROM af_old) x WHERE site = 7 GROUP BY kind ORDER BY 1;
SELECT kind, count(*) FROM (SELECT 'doc' AS kind, site FROM af_docs UNION ALL SELECT 'old', site FROM af_old) x WHERE kind = 'old' GROUP BY kind;
SELECT * FROM ((SELECT id, title FROM af_docs ORDER BY id LIMIT 5) UNION ALL SELECT id, title FROM af_old WHERE id < 20003) x WHERE id > 4 ORDER BY id;
SELECT * FROM (SELECT id, site FROM af_docs EXCEPT SELECT id, site FROM af_old) x WHERE id BETWEEN 19999 AND 20002 ORDER BY id;
SELECT * FROM (SELECT id, site FROM af_docs INTERSECT SELECT id, site FROM af_old) x WHERE id BETWEEN 19999 AND 20002 ORDER BY id;

-- Around a window: only what all rows of a partition have in common.
SELECT doc, version FROM (SELECT doc, version, row_number() OVER (PARTITION BY doc ORDER BY version DESC) AS n FROM af_revs) x WHERE n = 1 AND doc IN (3, 4, 9000) ORDER BY 1;
SELECT doc, version, n FROM (SELECT doc, version, row_number() OVER (PARTITION BY doc ORDER BY version DESC) AS n FROM af_revs) x WHERE version = 1 AND doc < 5 ORDER BY 1;
SELECT doc, version, r FROM (SELECT doc, version, rank() OVER (ORDER BY doc) AS r FROM af_revs) x WHERE doc = 4 ORDER BY 2;
SELECT doc, a, b FROM (SELECT doc, version, count(*) OVER (PARTITION BY doc) AS a, count(*) OVER (PARTITION BY version, doc % 2) AS b FROM af_revs) x WHERE doc = 9 AND version = 2;
SELECT doc, version, before FROM (SELECT doc, version, lag(version) OVER (PARTITION BY doc ORDER BY version) AS before FROM af_revs) x WHERE doc = 3 AND before IS NOT NULL ORDER BY 2;

-- Around a grouping and DISTINCT.
SELECT * FROM (SELECT doc, max(version) AS last, count(author) AS n FROM af_revs GROUP BY doc) x WHERE doc IN (3, 4) ORDER BY 1;
SELECT * FROM (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) x WHERE last = 4 AND doc < 10 ORDER BY 1;
SELECT * FROM (SELECT doc, version, count(*) AS n FROM af_revs GROUP BY GROUPING SETS ((doc), (version), ())) x WHERE doc = 3 OR doc IS NULL ORDER BY 1, 2;
SELECT * FROM (SELECT count(*) AS n FROM af_revs) x WHERE n < 0;
SELECT * FROM (SELECT DISTINCT author, version FROM af_revs) x WHERE author = 7 ORDER BY 2;
SELECT * FROM (SELECT DISTINCT ON (doc) doc, version, note FROM af_revs ORDER BY doc, version DESC) x WHERE doc IN (3, 4) ORDER BY 1;
SELECT * FROM (SELECT DISTINCT ON (doc) doc, version, note FROM af_revs ORDER BY doc, version DESC) x WHERE version = 1 AND doc < 9 ORDER BY 1;
SELECT * FROM (SELECT doc, version FROM af_revs ORDER BY doc, version LIMIT 5) x WHERE doc = 2 ORDER BY 2;

-- Around WITH, read once or twice.
WITH x AS (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) SELECT * FROM x WHERE doc = 3;
WITH x AS MATERIALIZED (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) SELECT * FROM x WHERE doc = 3;
WITH x AS (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) SELECT a.last, b.last FROM x a, x b WHERE a.doc = 3 AND b.doc = 4;
WITH x AS (SELECT id, title FROM af_docs UNION ALL SELECT id, title FROM af_old) SELECT d.id, x.title FROM af_docs d JOIN x ON x.id = d.id WHERE d.id IN (7, 20002) ORDER BY 1, 2;

-- A few rows joined to a grouped query, with NULL and repeated keys.
SELECT p.n, x.doc, x.last FROM af_picks p JOIN (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) x ON x.doc = p.doc ORDER BY 1;
SELECT p.n, x.doc, x.last FROM af_picks p LEFT JOIN (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) x ON x.doc = p.doc ORDER BY 1;
SELECT p.n, x.doc, x.last FROM af_picks p RIGHT JOIN (SELECT doc, max(version) AS last FROM af_revs WHERE doc < 6 GROUP BY doc) x ON x.doc = p.doc ORDER BY 2, 1;
SELECT p.n, x.doc, x.last FROM af_picks p FULL JOIN (SELECT doc, max(version) AS last FROM af_revs WHERE doc < 6 GROUP BY doc) x ON x.doc = p.doc ORDER BY 2, 1;
SELECT p.n, x.last FROM af_picks p, (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) x WHERE x.doc = p.doc AND x.last > 3 ORDER BY 1;
SELECT p.n, x.last FROM af_picks p LEFT JOIN (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) x ON x.doc = p.doc AND x.last > 3 AND p.n > 1 ORDER BY 1;
SELECT p.n, x.version FROM af_picks p JOIN (SELECT doc, version, row_number() OVER (PARTITION BY doc ORDER BY version DESC) AS k FROM af_revs) x ON x.doc = p.doc AND x.k = 1 ORDER BY 1;
SELECT p.n, x.title FROM af_picks p JOIN (SELECT id, title FROM af_docs UNION ALL SELECT id, title FROM af_old) x ON x.id = p.doc ORDER BY 1;
SELECT count(*) FROM (SELECT * FROM af_picks WHERE n < 0) p LEFT JOIN (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) x ON x.doc = p.doc;
SELECT d.id, x.last FROM af_docs d JOIN (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) x ON x.doc = d.id WHERE d.site = 3 ORDER BY d.made DESC, d.id LIMIT 4;

-- The first rows of one site, though a condition before it finds no index.
SELECT id, title FROM af_docs WHERE site = 20 AND title ILIKE '%CRASH%' ORDER BY made DESC, id LIMIT 4;
SELECT id, title FROM af_docs WHERE title ~ 'nothing' AND site = 20 ORDER BY made DESC, id LIMIT 4;
SELECT id FROM af_docs WHERE site = 20 AND 100 / id >= 0 ORDER BY made DESC, id LIMIT 2;

-- A value that half of the rows have, and one that few have.
CREATE TABLE af_half (id int, k int, v int);
INSERT INTO af_half SELECT i, CASE WHEN i % 2 = 0 THEN 1 WHEN i % 1000 = 1 THEN NULL ELSE i % 1000 END, i % 77 FROM generate_series(1, 24000) i;
CREATE INDEX af_half_k ON af_half (k);
SELECT k, count(*), sum(v) FROM af_half WHERE k = 1 GROUP BY k;
SELECT k, count(*), sum(v) FROM af_half WHERE k = 3 GROUP BY k;
SELECT count(*), sum(h.v), sum(d.id) FROM af_half h JOIN af_docs d ON d.id = h.id WHERE h.k = 1 AND h.v > 3;
SELECT count(*), sum(h.v), count(p.n) FROM af_half h LEFT JOIN af_picks p ON p.doc = h.id WHERE h.k = 1;
UPDATE af_half SET v = v + 1 WHERE k = 1;
DELETE FROM af_half WHERE k = 1 AND v < 5;
SELECT k, count(*), sum(v) FROM af_half WHERE k = 1 GROUP BY k;
DROP TABLE af_half;

-- UPDATE and DELETE with other tables.
BEGIN;
UPDATE af_docs d SET title = v.t, weight = v.w FROM (VALUES (1, 'one', 1), (2, 'two', NULL), (99999, 'none', 3)) v(id, t, w) WHERE d.id = v.id RETURNING d.id, d.title, d.weight, v.t;
UPDATE af_docs d SET weight = u.w FROM unnest(ARRAY[3, 4, NULL]::int[], ARRAY[30, 40, 50]) u(id, w) WHERE d.id = u.id RETURNING d.id, d.weight;
WITH x AS (UPDATE af_docs d SET title = r.note FROM af_revs r, af_picks p WHERE r.doc = d.id AND r.version = 1 AND p.doc = d.id AND p.n > 1 RETURNING d.id, d.title) SELECT * FROM x ORDER BY id;
UPDATE af_docs d SET weight = 0 FROM af_picks p WHERE d.id = p.doc AND p.n > 100;
UPDATE af_docs d SET weight = x.last FROM (SELECT doc, max(version) AS last FROM af_revs GROUP BY doc) x WHERE x.doc = d.id AND d.id = 9 RETURNING d.id, d.weight;
UPDATE af_revs r SET note = 'site' FROM af_docs d WHERE r.doc = d.id AND d.site = 39 AND r.version = 2;
SELECT count(*) FROM af_revs WHERE note = 'site';
DELETE FROM af_revs r USING af_picks p WHERE r.doc = p.doc AND r.version > 2;
WITH x AS (DELETE FROM af_revs r USING af_docs d, af_picks p WHERE d.id = p.doc AND r.doc = d.id AND r.version = 1 AND d.state = 'done' RETURNING r.doc, r.version) SELECT * FROM x ORDER BY doc;
DELETE FROM af_docs d USING af_docs e WHERE e.site = d.site AND e.made = d.made AND e.id < d.id AND d.site = 7 AND e.id < 300;
SELECT doc, count(*) FROM af_revs WHERE doc IN (3, 4, 8999) GROUP BY doc ORDER BY 1;
SELECT count(*), sum(id), sum(weight) FROM af_docs;
ROLLBACK;

DEALLOCATE ALL;
DROP TABLE af_docs, af_revs, af_old, af_picks;
