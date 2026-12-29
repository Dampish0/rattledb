-- Queries as applications send them, on tables that are large enough for the
-- ways that spare reading them: the answers have to be the same in every way.
CREATE TABLE ap_users (tenant int NOT NULL, id int NOT NULL, name text NOT NULL, team int, deleted_at timestamp, PRIMARY KEY (tenant, id));
CREATE TABLE ap_posts (id bigint PRIMARY KEY, tenant int NOT NULL, author int, parent bigint, state text NOT NULL, score numeric, made timestamp NOT NULL, deleted_at timestamp);
CREATE TABLE ap_tags (id int PRIMARY KEY, name text NOT NULL);
CREATE TABLE ap_post_tags (post bigint NOT NULL, tag int NOT NULL, PRIMARY KEY (post, tag));
INSERT INTO ap_users SELECT i % 4, i, 'u' || i, i % 50, CASE WHEN i % 10 = 0 THEN timestamp '2026-01-01' END FROM generate_series(1, 6000) i;
INSERT INTO ap_posts SELECT i, i % 4, CASE WHEN i % 11 <> 0 THEN (i * 7921) % 6000 + CASE WHEN i % 7 = 0 THEN 1 ELSE 0 END END, CASE WHEN i % 3 = 0 THEN i / 3 END,
  CASE WHEN i % 100 = 0 THEN 'open' ELSE 'closed' END, CASE WHEN i % 13 <> 0 THEN (i * 31) % 1000 / 10.0 END,
  timestamp '2026-01-01' + (i * 37 % 24000) * interval '1 minute', CASE WHEN i % 20 = 0 THEN timestamp '2026-06-01' END FROM generate_series(1, 24000) i;
INSERT INTO ap_tags SELECT i, 'tag' || i % 40 FROM generate_series(1, 2000) i;
INSERT INTO ap_post_tags SELECT i, (i * 17) % 2000 + 1 FROM generate_series(1, 24000) i WHERE i % 5 <> 0;
INSERT INTO ap_post_tags SELECT i, (i * 29) % 2000 + 1 FROM generate_series(1, 24000, 2) i ON CONFLICT DO NOTHING;
CREATE INDEX ap_posts_tenant_made ON ap_posts (tenant, made DESC, id DESC);
CREATE INDEX ap_posts_author ON ap_posts (author) WHERE deleted_at IS NULL;
CREATE INDEX ap_posts_parent ON ap_posts (parent) WHERE parent IS NOT NULL;
CREATE INDEX ap_posts_score ON ap_posts (score);
CREATE INDEX ap_posts_open ON ap_posts (tenant, id) WHERE state = 'open';
CREATE INDEX ap_post_tags_tag ON ap_post_tags (tag);
CREATE INDEX ap_users_team ON ap_users (team);
ANALYZE ap_users; ANALYZE ap_posts; ANALYZE ap_tags; ANALYZE ap_post_tags;

-- A constant beside a joined column, on either side and of another type.
SELECT p.id, u.name FROM ap_posts p JOIN ap_users u ON u.id = p.author WHERE u.tenant = 1 AND p.id IN (5, 17, 33, 71, 100) ORDER BY 1;
SELECT p.id, u.name FROM ap_posts p LEFT JOIN ap_users u ON u.id = p.author AND u.tenant = 1::bigint WHERE p.id IN (5, 17, 33, 71, 100) ORDER BY 1;
SELECT p.id, u.name FROM ap_posts p LEFT JOIN ap_users u ON u.id = p.author AND u.tenant = NULL WHERE p.id IN (5, 17) ORDER BY 1;
SELECT count(*), sum(u.id) FROM ap_posts p, ap_users u WHERE u.tenant = 3 AND u.id = p.author AND p.tenant = 3 AND p.id < 2000;

-- The first rows of a join, in an order that an index has at least a part of.
SELECT p.id, u.name FROM ap_posts p JOIN ap_users u ON u.tenant = p.tenant AND u.id = p.author WHERE p.tenant = 2 ORDER BY p.made DESC, p.id DESC LIMIT 7;
SELECT p.id, p.score, u.name FROM ap_posts p LEFT JOIN ap_users u ON u.tenant = p.tenant AND u.id = p.author ORDER BY p.score, p.id LIMIT 12;
SELECT p.id, p.score FROM ap_posts p ORDER BY p.score DESC, p.id LIMIT 5 OFFSET 1840;
SELECT p.id, p.score FROM ap_posts p ORDER BY p.score DESC NULLS LAST, p.id DESC LIMIT 5;
SELECT p.id, p.score, t.name FROM ap_posts p JOIN ap_post_tags pt ON pt.post = p.id JOIN ap_tags t ON t.id = pt.tag WHERE t.name = 'tag7' ORDER BY p.score, p.id, t.id LIMIT 6;
SELECT p.id FROM ap_posts p JOIN ap_users u ON u.tenant = p.tenant AND u.id = p.author WHERE u.name = 'nobody' ORDER BY p.made LIMIT 3;

-- A few rows of one table and all of a large one, whichever is written first.
SELECT p.id, t.name FROM ap_post_tags pt JOIN ap_posts p ON p.id = pt.post JOIN ap_tags t ON t.id = pt.tag WHERE t.id = 18 AND p.deleted_at IS NULL ORDER BY 1 LIMIT 5;
SELECT p.id, u.name FROM ap_posts p, ap_users u WHERE u.id = p.author AND u.tenant = 1 AND u.id = 777 ORDER BY 1;
SELECT count(*) FROM ap_posts a JOIN ap_posts b ON b.author = a.author AND b.id <> a.id WHERE a.id = 40 AND b.deleted_at IS NULL;

-- Partial indexes, whose condition the join has, and one that it has not.
SELECT u.id, p.id FROM ap_users u JOIN ap_posts p ON p.author = u.id AND p.deleted_at IS NULL WHERE u.team = 7 AND u.id < 300 ORDER BY 1, 2;
SELECT u.id, count(p.id) FROM ap_users u LEFT JOIN ap_posts p ON p.author = u.id AND p.deleted_at IS NULL WHERE u.team = 7 AND u.id < 300 GROUP BY u.id ORDER BY 1;
SELECT u.id, count(p.id) FROM ap_users u LEFT JOIN ap_posts p ON p.author = u.id WHERE u.team = 7 AND u.id < 300 AND p.deleted_at IS NULL GROUP BY u.id ORDER BY 1;
SELECT u.id, count(p.id) FROM ap_users u LEFT JOIN ap_posts p ON p.author = u.id WHERE u.team = 7 AND u.id < 300 GROUP BY u.id ORDER BY 1;
SELECT a.id, b.id FROM ap_posts a LEFT JOIN ap_posts b ON b.parent = a.id WHERE a.id IN (1, 2, 7999, 8000, 8001) ORDER BY 1, 2;

-- MIN and MAX from the ends of an index.
SELECT min(score), max(score) FROM ap_posts;
SELECT max(made), min(made) FROM ap_posts WHERE tenant = 3;
SELECT max(id) FROM ap_posts WHERE tenant = 1 AND state = 'open';
SELECT min(id), max(id), count(*) FROM ap_posts WHERE tenant = 9;
SELECT min(id) + 1, coalesce(max(id), 0) + 1 FROM ap_posts WHERE id > 23990;
SELECT max(id) FROM ap_posts WHERE id < 0;
SELECT max(score) FILTER (WHERE id < 100), min(DISTINCT score) FROM ap_posts;
SELECT max(id) FROM ap_posts HAVING max(id) > 99999999;
SELECT u.id, (SELECT max(p.id) FROM ap_posts p WHERE p.author = u.id AND p.deleted_at IS NULL) FROM ap_users u WHERE u.id < 5 ORDER BY 1;

-- Recursion down and up a tree, and an answer of one that many rows ask for.
WITH RECURSIVE t AS (SELECT id, parent, 0 AS depth FROM ap_posts WHERE id = 7 UNION ALL
  SELECT p.id, p.parent, t.depth + 1 FROM ap_posts p JOIN t ON p.parent = t.id) SELECT * FROM t ORDER BY depth, id;
WITH RECURSIVE t AS (SELECT id, parent FROM ap_posts WHERE id = 21870 UNION ALL
  SELECT p.id, p.parent FROM ap_posts p, t WHERE p.id = t.parent) SELECT * FROM t;
WITH RECURSIVE t AS (SELECT id FROM ap_posts WHERE id = 5 UNION SELECT p.id FROM ap_posts p JOIN t ON p.parent = t.id)
  SELECT count(*), sum(tag) FROM ap_post_tags WHERE post IN (SELECT id FROM t);
SELECT u.id, (WITH RECURSIVE t AS (SELECT u.id::bigint AS id UNION SELECT p.id FROM ap_posts p JOIN t ON p.parent = t.id) SELECT count(*) FROM t)
  FROM ap_users u WHERE u.id IN (1, 2, 3000) ORDER BY 1;

-- What a sub-query finds, as keys of an index.
SELECT id FROM ap_posts WHERE author IN (SELECT id FROM ap_users WHERE name IN ('u12', 'u13', 'u99999')) AND deleted_at IS NULL ORDER BY 1;
SELECT id FROM ap_posts WHERE author IN (SELECT id FROM ap_users WHERE name = 'nobody');
SELECT id FROM ap_posts WHERE author IN (SELECT NULL::int FROM ap_users WHERE id < 9);
SELECT count(*) FROM ap_posts WHERE author NOT IN (SELECT id FROM ap_users WHERE name = 'nobody');
SELECT count(*) FROM ap_posts WHERE author IN (SELECT id FROM ap_users WHERE name = 'nobody') OR id < 4;
SELECT name FROM ap_users WHERE (tenant, id) IN (SELECT tenant, author FROM ap_posts WHERE id < 40) ORDER BY id;
SELECT name FROM ap_users WHERE (tenant, id) IN (SELECT tenant, author FROM ap_posts WHERE id < 0);
SELECT p.id FROM ap_posts p WHERE EXISTS (SELECT 1 FROM ap_post_tags pt JOIN ap_tags t ON t.id = pt.tag WHERE pt.post = p.id AND t.name = 'tag3') ORDER BY 1 LIMIT 8;
SELECT p.id FROM ap_posts p WHERE EXISTS (SELECT 1 FROM ap_post_tags pt WHERE pt.post = p.id AND pt.tag = 18) ORDER BY 1;
SELECT count(*) FROM ap_posts p WHERE EXISTS (SELECT 1 FROM ap_post_tags pt WHERE pt.post = p.id AND pt.tag = -1);
SELECT p.id FROM ap_posts p JOIN ap_users u ON u.id = p.author WHERE p.id IN (SELECT post FROM ap_post_tags WHERE tag = 18) AND u.team < 25 ORDER BY 1;

-- What the row around a sub-query says, for a join in it.
SELECT p.id FROM ap_posts p WHERE p.tenant = 1 AND p.made < timestamp '2026-01-01 02:00' AND NOT EXISTS (SELECT 1 FROM ap_post_tags pt JOIN ap_tags t ON t.id = pt.tag
  WHERE pt.post = p.id AND t.name = 'tag3') ORDER BY 1;
SELECT u.id, (SELECT t.name FROM ap_posts p JOIN ap_post_tags pt ON pt.post = p.id JOIN ap_tags t ON t.id = pt.tag WHERE p.author = u.id ORDER BY p.id DESC, t.id LIMIT 1)
  FROM ap_users u WHERE u.team = 3 AND u.id < 260 ORDER BY 1;
SELECT x.id, y.tag FROM (VALUES (1::bigint), (2), (5), (NULL)) x(id) LEFT JOIN LATERAL (SELECT pt.tag FROM ap_post_tags pt JOIN ap_tags t ON t.id = pt.tag WHERE pt.post = x.id ORDER BY pt.tag LIMIT 1) y ON true ORDER BY 1;

-- Rows of keys, and two indexes for one query.
SELECT id, name FROM ap_users WHERE (tenant, id) IN ((1, 1), (2, 6), (3, 6), (0, 4000), (1, 1), (NULL, 5)) ORDER BY 2;
SELECT id, name FROM ap_users WHERE tenant = 1 AND id = 5 OR tenant = 2 AND id = 10 OR tenant = 2 AND id = 10 AND name = 'x' ORDER BY 1;
SELECT id, name FROM ap_users WHERE (tenant = 1 AND id = 5 OR tenant = 2) AND team = 10 AND id < 200 ORDER BY 1;
SELECT id FROM ap_posts WHERE tenant = 0 AND author = 100 AND deleted_at IS NULL ORDER BY 1;
SELECT id FROM ap_posts WHERE author = 100 AND id IN (SELECT post FROM ap_post_tags WHERE tag < 900) AND deleted_at IS NULL ORDER BY 1;

-- Prepared, with values that a plan can't know.
PREPARE ap_q(int, int) AS SELECT p.id, u.name FROM ap_users u JOIN ap_posts p ON p.author = u.id AND p.deleted_at IS NULL WHERE u.tenant = $1 AND u.id = $2 ORDER BY p.id;
EXECUTE ap_q(1, 5); EXECUTE ap_q(1, 6); EXECUTE ap_q(2, 6); EXECUTE ap_q(NULL, 6);
PREPARE ap_m(int) AS SELECT max(made), min(id) FROM ap_posts WHERE tenant = $1;
EXECUTE ap_m(0); EXECUTE ap_m(77); EXECUTE ap_m(NULL);

-- Rows that this transaction has written or removed.
BEGIN;
INSERT INTO ap_posts VALUES (90001, 0, 100, 7, 'open', 99999, '2030-01-01', NULL);
DELETE FROM ap_posts WHERE id = 1;
SELECT max(id), max(score), max(made), min(id) FROM ap_posts;
SELECT id FROM ap_posts WHERE author = 100 AND tenant = 0 AND deleted_at IS NULL ORDER BY 1;
SELECT p.id, u.name FROM ap_posts p JOIN ap_users u ON u.id = p.author ORDER BY p.score DESC NULLS LAST, p.id LIMIT 2;
ROLLBACK;
BEGIN ISOLATION LEVEL SERIALIZABLE;
SELECT max(score) FROM ap_posts;
SELECT p.id, u.name FROM ap_posts p JOIN ap_users u ON u.id = p.author ORDER BY p.score DESC NULLS LAST, p.id LIMIT 2;
COMMIT;

DEALLOCATE ALL;
DROP TABLE ap_users, ap_posts, ap_tags, ap_post_tags;
