-- An update that leaves an index's key alone leaves its entry alone. The row
-- must still be found after it has moved to another page.
CREATE TABLE uk (id int PRIMARY KEY, code numeric UNIQUE, tags int[], t text, n int, v text);
CREATE INDEX uk_lower ON uk (lower(t));
CREATE INDEX uk_part ON uk (n) WHERE v IS NOT NULL;
CREATE INDEX uk_tags ON uk USING gin (tags);
INSERT INTO uk SELECT i, i, ARRAY[i, i % 5], 'T' || i, i % 10, NULL FROM generate_series(1, 300) i;
SET enable_seqscan = off;
UPDATE uk SET n = n + 1 WHERE id = 7;
SELECT id, n FROM uk WHERE id = 7;
SELECT id FROM uk WHERE lower(t) = 't7';
-- Every row grows and most of them move.
UPDATE uk SET v = repeat('x', 400) || id;
SELECT id, length(v) FROM uk WHERE id IN (1, 150, 300) ORDER BY id;
SELECT id FROM uk WHERE code = 150;
SELECT id FROM uk WHERE lower(t) = 't299';
SELECT count(*) FROM uk WHERE n = 3 AND v IS NOT NULL;
SELECT count(*) FROM uk WHERE tags @> ARRAY[3];
SELECT id FROM uk WHERE tags @> ARRAY[299];
-- Equal keys that look different.
UPDATE uk SET code = 5.00 WHERE id = 5;
SELECT code FROM uk WHERE code = 5;
SELECT code FROM uk WHERE code BETWEEN 4 AND 6 ORDER BY code;
-- In a block, with savepoints, a new row and a key that goes and comes back.
BEGIN;
INSERT INTO uk VALUES (301, 301, ARRAY[301], 'T301', 1, 'a');
UPDATE uk SET v = repeat('y', 3000) WHERE id = 301;
SAVEPOINT a;
UPDATE uk SET v = 'short' WHERE id IN (301, 2);
UPDATE uk SET id = 1000 WHERE id = 2;
SELECT id, v FROM uk WHERE id IN (2, 301, 1000) ORDER BY id;
ROLLBACK TO a;
SELECT id, length(v) FROM uk WHERE id IN (2, 301, 1000) ORDER BY id;
UPDATE uk SET id = 1000 WHERE id = 3;
UPDATE uk SET id = 3, v = repeat('z', 2500) WHERE id = 1000;
UPDATE uk SET v = v || '!' WHERE id = 3;
DELETE FROM uk WHERE id = 4;
INSERT INTO uk VALUES (4, 4, ARRAY[4], 'again', 4, NULL);
UPDATE uk SET v = repeat('w', 2000) WHERE id = 4;
COMMIT;
SELECT id, length(v), t FROM uk WHERE id IN (2, 3, 4, 301, 1000) ORDER BY id;
SELECT id FROM uk WHERE lower(t) = 'again';
SELECT id FROM uk WHERE tags @> ARRAY[301];
-- The predicate of a partial index lets a row in or out though its key stays.
UPDATE uk SET v = NULL WHERE id = 10;
SELECT count(*) FROM uk WHERE n = 0 AND v IS NOT NULL;
UPDATE uk SET v = 'back' WHERE id = 10;
SELECT count(*) FROM uk WHERE n = 0 AND v IS NOT NULL;
-- A duplicate is still one.
UPDATE uk SET id = 11 WHERE id = 12;
INSERT INTO uk VALUES (7, 7000);
INSERT INTO uk (id, code, v) VALUES (7, 7000, 'new') ON CONFLICT (id) DO UPDATE SET v = excluded.v RETURNING id, code, v;
UPDATE uk SET id = id;
SELECT count(*) FROM uk WHERE id > 0;
SET enable_seqscan = on;
SELECT count(*), sum(id) FROM uk;
-- An exclusion constraint.
CREATE TABLE ukx (id int, r int4range, note text, EXCLUDE USING gist (r WITH &&));
INSERT INTO ukx VALUES (1, '[1,5)', 'a'), (2, '[5,9)', 'b');
UPDATE ukx SET note = repeat('n', 3000);
UPDATE ukx SET r = '[4,6)' WHERE id = 1;
INSERT INTO ukx VALUES (3, '[2,3)', 'c');
SELECT id, r, length(note) FROM ukx WHERE r && '[4,6)'::int4range ORDER BY id;
DROP TABLE uk, ukx;
