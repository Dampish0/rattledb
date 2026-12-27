-- One index serves the condition, another gives the order.
CREATE TABLE obo (id int PRIMARY KEY, cust int, at int, kind text, note text);
INSERT INTO obo SELECT g, g % 200, (g * 7919) % 30011, CASE WHEN g % 3 = 0 THEN 'big' ELSE 'k' || g % 1500 END, 'n' || g FROM generate_series(1, 30000) g;
CREATE INDEX obo_cust ON obo (cust);
CREATE INDEX obo_at ON obo (at DESC, id);
CREATE INDEX obo_kind ON obo (kind, id);
CREATE INDEX obo_part ON obo (note) WHERE cust = 5;
ANALYZE obo;
-- Few rows match.
SELECT id, at FROM obo WHERE cust = 77 ORDER BY at DESC, id LIMIT 5;
SELECT id, at FROM obo WHERE cust = 77 ORDER BY at DESC, id LIMIT 5 OFFSET 148;
SELECT id, at FROM obo WHERE cust = 77 ORDER BY at, id DESC LIMIT 3;
SELECT id, at FROM obo WHERE cust = 77 AND at < 9000 ORDER BY at DESC LIMIT 3;
SELECT id, at FROM obo WHERE cust IN (3, 4, 5) ORDER BY at DESC LIMIT 6;
SELECT id, at FROM obo WHERE cust < 2 ORDER BY at DESC LIMIT 4;
SELECT id, at FROM obo WHERE cust = 1000 ORDER BY at DESC LIMIT 4;
SELECT id, note FROM obo WHERE cust = 5 AND note > 'n9' ORDER BY id LIMIT 4;
SELECT id FROM obo WHERE cust = 77 ORDER BY id LIMIT 3;
SELECT id FROM obo WHERE id = 4077 AND cust = 77 ORDER BY id LIMIT 3;
-- Many do.
SELECT id, at FROM obo WHERE kind = 'big' ORDER BY at DESC LIMIT 5;
SELECT id FROM obo WHERE kind = 'big' ORDER BY id DESC LIMIT 5;
SELECT id, at FROM obo WHERE kind > 'c' ORDER BY at DESC LIMIT 5;
-- Ties at the end.
SELECT cust, kind FROM obo WHERE cust = 9 ORDER BY kind FETCH FIRST 1 ROW WITH TIES;
-- Per outer row.
SELECT c, (SELECT id FROM obo WHERE cust = c ORDER BY at DESC LIMIT 1) FROM generate_series(0, 4) c ORDER BY c;
SELECT c, x.id, x.at FROM generate_series(10, 12) c, LATERAL (SELECT id, at FROM obo WHERE cust = c ORDER BY at DESC LIMIT 2) x ORDER BY c, x.at DESC;
PREPARE obo_p(int, int) AS SELECT id, at FROM obo WHERE cust = $1 ORDER BY at DESC LIMIT $2;
EXECUTE obo_p(12, 2);
EXECUTE obo_p(NULL, 2);
-- With changes of the transaction's own.
BEGIN;
UPDATE obo SET at = 40000 + id WHERE id IN (77, 277);
INSERT INTO obo VALUES (50000, 77, 50000, 'new', NULL);
DELETE FROM obo WHERE cust = 77 AND id = 277;
SELECT id, at FROM obo WHERE cust = 77 ORDER BY at DESC LIMIT 3;
SELECT id, at FROM obo WHERE cust = 77 ORDER BY at DESC LIMIT 2 FOR UPDATE;
ROLLBACK;
BEGIN ISOLATION LEVEL SERIALIZABLE;
SELECT id, at FROM obo WHERE cust = 77 ORDER BY at DESC LIMIT 2;
COMMIT;
DROP TABLE obo;
