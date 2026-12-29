-- One DELETE takes rows from several tables: partitions, and those that refer
-- to it. COMMIT writes the ones that lose much anew, and the others not.
-- setup
DROP TABLE IF EXISTS bdt, bdk, bdc, bdq, bdx CASCADE;
CREATE TABLE bdt (id int, room int, name text) PARTITION BY RANGE (id);
CREATE TABLE bdt1 PARTITION OF bdt FOR VALUES FROM (0) TO (100);
CREATE TABLE bdt2 PARTITION OF bdt FOR VALUES FROM (100) TO (1000);
CREATE TABLE bdt3 PARTITION OF bdt FOR VALUES FROM (1000) TO (100000);
INSERT INTO bdt SELECT i, i % 50, 'Name ' || i FROM generate_series(1, 12000) i;
DELETE FROM bdt WHERE room % 5 = 3;
SELECT tableoid::regclass, count(*), sum(id) FROM bdt GROUP BY 1 ORDER BY 1;
UPDATE bdt SET name = 'Now ' || id WHERE room = 4;
SELECT count(*), sum(length(name)) FROM bdt;
-- With a key, and other statements in the same transaction.
CREATE TABLE bdk (id int PRIMARY KEY, room int, name text) PARTITION BY RANGE (id);
CREATE TABLE bdk1 PARTITION OF bdk FOR VALUES FROM (0) TO (100);
CREATE TABLE bdk2 PARTITION OF bdk FOR VALUES FROM (100) TO (1000);
CREATE TABLE bdk3 PARTITION OF bdk FOR VALUES FROM (1000) TO (100000);
CREATE INDEX bdk_room ON bdk (room);
INSERT INTO bdk SELECT i, i % 50, 'Name ' || i FROM generate_series(1, 12000) i;
BEGIN;
UPDATE bdk SET room = 51 WHERE id IN (7, 700, 7000);
DELETE FROM bdk WHERE room % 5 = 3;
INSERT INTO bdk SELECT i, 60, 'Again ' || i FROM generate_series(3, 12000, 500) i;
COMMIT;
SELECT tableoid::regclass, count(*), sum(id) FROM bdk GROUP BY 1 ORDER BY 1;
SELECT count(*), sum(id) FROM bdk WHERE room = 60;
SELECT count(*) FROM bdk WHERE room = 13;
DELETE FROM bdk WHERE id > 50 AND room % 2 = 0;
SELECT tableoid::regclass, count(*), sum(id) FROM bdk GROUP BY 1 ORDER BY 1;
-- Rows that go with those they refer to.
CREATE TABLE bdq (id int PRIMARY KEY, name text);
CREATE TABLE bdc (id int PRIMARY KEY, q int REFERENCES bdq ON DELETE CASCADE);
CREATE TABLE bdx (id int, c int REFERENCES bdc ON DELETE CASCADE);
CREATE INDEX bdc_q ON bdc (q);
CREATE INDEX bdx_c ON bdx (c);
INSERT INTO bdq SELECT i, 'Name ' || i FROM generate_series(1, 4000) i;
INSERT INTO bdc SELECT i, 1 + i % 4000 FROM generate_series(1, 12000) i;
INSERT INTO bdx SELECT i, 1 + i % 12000 FROM generate_series(1, 6000) i;
DELETE FROM bdq WHERE id < 400;
SELECT (SELECT count(*) FROM bdq), (SELECT count(*) FROM bdc), (SELECT count(*) FROM bdx);
DELETE FROM bdq WHERE id % 2 = 1;
SELECT (SELECT count(*) FROM bdq), (SELECT count(*) FROM bdc), (SELECT count(*) FROM bdx);
SELECT count(*) FROM bdc WHERE NOT EXISTS (SELECT FROM bdq WHERE bdq.id = bdc.q);
SELECT count(*) FROM bdx WHERE NOT EXISTS (SELECT FROM bdc WHERE bdc.id = bdx.c);
-- One statement that deletes from two tables.
WITH a AS (DELETE FROM bdx WHERE id < 200 RETURNING id), b AS (DELETE FROM bdt WHERE id > 2000 RETURNING id) SELECT (SELECT count(*) FROM a), (SELECT count(*) FROM b);
SELECT (SELECT count(*) FROM bdx), (SELECT count(*) FROM bdt);
DROP TABLE bdt, bdk, bdx, bdc, bdq;
