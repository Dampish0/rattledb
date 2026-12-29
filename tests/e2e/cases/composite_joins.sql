-- Joins on several columns that an index has, in every shape of index.
CREATE TABLE cj_users (site int, id int, name text, PRIMARY KEY (site, id));
CREATE TABLE cj_posts (site int, id bigint, owner int, parent bigint, PRIMARY KEY (site, id));
CREATE INDEX cj_posts_parent ON cj_posts (site, parent);
CREATE INDEX cj_posts_owner ON cj_posts (owner);
INSERT INTO cj_users SELECT s, i, 'u' || s || '-' || i FROM generate_series(1, 3) s, generate_series(1, 2000) i;
INSERT INTO cj_posts SELECT s, i, CASE WHEN i % 7 = 0 THEN NULL ELSE i % 2100 END, CASE WHEN i % 3 = 0 THEN i / 3 END
  FROM generate_series(1, 3) s, generate_series(1, 5000) i;
INSERT INTO cj_posts VALUES (4, 1, 1, NULL), (4, 2, NULL, 1), (4, 3, 5000000, 9223372036854775807);
ANALYZE cj_users;
ANALYZE cj_posts;

-- Few rows on the left, both ways to write the condition.
SELECT p.site, p.id, u.name FROM cj_posts p LEFT JOIN cj_users u ON u.site = p.site AND u.id = p.owner WHERE p.id IN (1, 7, 2000, 2050, 3) ORDER BY 1, 2;
SELECT p.site, p.id, u.name FROM cj_posts p JOIN cj_users u ON p.owner = u.id AND p.site = u.site WHERE p.id IN (1, 7, 2000, 2050, 3) ORDER BY 1, 2;
SELECT p.site, p.id, u.name FROM cj_posts p, cj_users u WHERE u.id = p.owner AND u.site = p.site AND p.id BETWEEN 10 AND 13 ORDER BY 1, 2;
-- More rows than the index is asked for one by one.
SELECT count(*), count(u.id), sum(u.id), min(u.name), max(u.name) FROM cj_posts p LEFT JOIN cj_users u ON u.site = p.site AND u.id = p.owner WHERE p.id % 9 = 1;
SELECT count(*), sum(u.id) FROM cj_posts p JOIN cj_users u ON u.site = p.site AND u.id = p.owner;
-- A table with itself, on an index that isn't unique.
SELECT q.site, q.id, a.id FROM cj_posts q LEFT JOIN cj_posts a ON a.site = q.site AND a.parent = q.id WHERE q.id < 4 ORDER BY 1, 2, 3;
-- Another condition on the pair, and one that no index has.
SELECT p.site, p.id, u.name FROM cj_posts p LEFT JOIN cj_users u ON u.site = p.site AND u.id = p.owner AND u.id > p.id - 2000 AND u.name LIKE '%1' WHERE p.id IN (1, 11, 2111, 4211) ORDER BY 1, 2;
-- Only the first column, which has few values: many rows for each one.
SELECT count(*), sum(u.id) FROM cj_posts p JOIN cj_users u ON u.site = p.site AND u.name = 'u' || p.site || '-' || p.owner WHERE p.id < 300;
SELECT count(*), count(u.id), sum(u.id) FROM cj_posts p LEFT JOIN cj_users u ON u.site = p.site AND u.id + 0 = p.owner WHERE p.id < 300;
SELECT p.id, u.id FROM cj_posts p LEFT JOIN cj_users u ON u.site = p.site AND u.id + 0 = p.owner WHERE p.id < 200 AND p.site IN (2, 4) ORDER BY p.site DESC, p.id DESC LIMIT 6;
-- The same with plain columns, where one read of the table takes the place of the index.
CREATE TABLE cj_names AS SELECT site, id, id AS number, name FROM cj_users;
CREATE INDEX cj_names_i ON cj_names (site, id);
SELECT count(*), sum(u.id) FROM cj_posts p JOIN cj_names u ON u.site = p.site AND u.number = p.owner WHERE p.id < 300;
SELECT count(*), count(u.id), sum(u.id) FROM cj_posts p LEFT JOIN cj_names u ON u.site = p.site AND u.number = p.owner WHERE p.id < 300;
SELECT p.site, p.id, u.name FROM cj_posts p LEFT JOIN cj_names u ON u.site = p.site AND u.number = p.owner WHERE p.id < 8 ORDER BY 1, 2;
SELECT p.site, p.id, u.name FROM (SELECT * FROM cj_posts WHERE id < 9 ORDER BY site, id) p LEFT JOIN cj_names u ON u.site = p.site AND u.number = p.owner AND u.name > 'u2' ORDER BY 1, 2;
-- The same column twice.
SELECT p.site, p.id, u.name FROM cj_posts p JOIN cj_users u ON u.site = p.site AND u.id = p.owner AND u.id = p.id WHERE p.id < 9 ORDER BY 1, 2;
-- USING, and three tables.
SELECT site, id, u.name FROM cj_posts p JOIN cj_users u USING (site, id) WHERE p.owner = 5 ORDER BY 1, 2;
SELECT q.site, q.id, a.id, u.name FROM cj_posts q JOIN cj_posts a ON a.site = q.site AND a.parent = q.id LEFT JOIN cj_users u ON u.site = a.site AND u.id = a.owner WHERE q.id BETWEEN 5 AND 8 ORDER BY 1, 2;
-- Row locks.
SELECT p.id, u.name FROM cj_posts p JOIN cj_users u ON u.site = p.site AND u.id = p.owner WHERE p.site = 2 AND p.id < 5 ORDER BY 1 FOR UPDATE OF u;

-- Columns in descending order, NULLs and partitions.
CREATE TABLE cj_desc (a int, b text, c numeric);
CREATE UNIQUE INDEX cj_desc_i ON cj_desc (a DESC, b DESC NULLS LAST);
INSERT INTO cj_desc SELECT i % 5, 'k' || i, i FROM generate_series(1, 60) i;
INSERT INTO cj_desc VALUES (1, NULL, -1), (1, NULL, -2), (NULL, 'k1', -3);
SELECT x.a, x.b, d.c FROM (VALUES (1, 'k1'), (1, 'k2'), (2, 'k2'), (NULL, 'k1'), (1, NULL)) x(a, b) LEFT JOIN cj_desc d ON d.a = x.a AND d.b = x.b ORDER BY 1, 2;
CREATE TABLE cj_part (site int, id int, v text, PRIMARY KEY (site, id)) PARTITION BY LIST (site);
CREATE TABLE cj_part1 PARTITION OF cj_part FOR VALUES IN (1);
CREATE TABLE cj_part2 PARTITION OF cj_part DEFAULT;
INSERT INTO cj_part SELECT s, i, s || '/' || i FROM generate_series(1, 4) s, generate_series(1, 50) i;
SELECT p.site, p.id, x.v FROM cj_posts p LEFT JOIN cj_part x ON x.site = p.site AND x.id = p.owner WHERE p.id IN (1, 3, 60) ORDER BY 1, 2;

-- Statements that change rows.
UPDATE cj_users u SET name = u.name || '!' FROM cj_posts p WHERE u.site = p.site AND u.id = p.owner AND p.id < 4;
DELETE FROM cj_users u USING cj_posts p WHERE u.site = p.site AND u.id = p.owner AND p.id = 5;
MERGE INTO cj_users u USING (SELECT * FROM cj_posts WHERE id BETWEEN 2 AND 6) p ON u.site = p.site AND u.id = p.owner
  WHEN MATCHED THEN UPDATE SET name = u.name || '+' WHEN NOT MATCHED AND p.owner IS NOT NULL THEN INSERT VALUES (p.site, p.owner, 'new');
SELECT * FROM cj_users WHERE id < 8 ORDER BY 1, 2;
DROP TABLE cj_users, cj_posts, cj_desc, cj_part, cj_names;
