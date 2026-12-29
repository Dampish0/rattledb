-- Indexes on dates and times: their order, bounds, and other types beside them.
-- setup
DROP TABLE IF EXISTS tix_use, tix_drop, tix_part, tix_kid, tix_book, tix_type, tix CASCADE;
SET enable_seqscan = off;
SET datestyle = 'ISO, MDY';
SET timezone = 'UTC';
CREATE TABLE tix(id int PRIMARY KEY, d date, t time, ts timestamp, tz timestamptz, note text);
CREATE INDEX tix_d ON tix(d);
CREATE INDEX tix_t ON tix(t DESC);
CREATE INDEX tix_ts ON tix(ts NULLS FIRST);
CREATE INDEX tix_tz ON tix(tz DESC NULLS LAST);
CREATE INDEX tix_mixed ON tix(note, d DESC, ts, id);
INSERT INTO tix SELECT g, date '2000-01-01' + (g * 7919 % 4001) - 2000, time '00:00' + (g * 104729 % 86400) * interval '1 second', timestamp '1970-01-01' + ((g::bigint * 15485863) % 2000000011 - 1000000000) * interval '1 second', timestamptz '2020-02-29 12:00+02' + (g * 31 % 997 - 500) * interval '1 hour 7 milliseconds', 'n' || g % 7 FROM generate_series(1, 600) g;
INSERT INTO tix VALUES (1001, NULL, NULL, NULL, NULL, 'n1'), (1002, 'infinity', '24:00', 'infinity', 'infinity', 'n1'), (1003, '-infinity', '00:00', '-infinity', '-infinity', 'n1'), (1004, '4713-01-01 BC', '23:59:59.999999', '4713-01-01 00:00 BC', '4713-01-01 00:00+00 BC', 'n1'), (1005, '5874897-12-31', '00:00:00.000001', '294276-12-31 23:59:59.999999', '294276-12-31 23:59:59.999999+00', 'n1'), (1006, '0001-12-31 BC', '12:00', '0001-12-31 23:59 BC', '0001-12-31 23:59+00 BC', 'n1'), (1007, '0001-01-01', '12:00', '0001-01-01', '0001-01-01 00:00+00', NULL);
SELECT id, d FROM tix WHERE d < '1994-08-01' ORDER BY d, id;
SELECT id, d FROM tix WHERE d > '2005-05-20' ORDER BY d DESC, id;
SELECT id, d FROM tix ORDER BY d DESC NULLS FIRST LIMIT 4;
SELECT id, t FROM tix ORDER BY t DESC NULLS FIRST, id LIMIT 6;
SELECT id, t FROM tix WHERE t <= '00:02' ORDER BY t, id;
SELECT id, ts FROM tix ORDER BY ts NULLS FIRST LIMIT 8;
SELECT id, ts FROM tix ORDER BY ts DESC NULLS LAST LIMIT 5;
SELECT id, ts FROM tix WHERE ts BETWEEN '1969-12-01' AND '1970-02-01' ORDER BY ts;
SELECT id, tz FROM tix ORDER BY tz DESC NULLS LAST LIMIT 5;
SELECT id, tz FROM tix WHERE tz < '2020-02-09 12:00+00' ORDER BY tz;
SELECT id FROM tix WHERE d = 'infinity' OR d = '-infinity' OR d IS NULL ORDER BY id;
SELECT id, d, ts FROM tix WHERE note = 'n1' AND d > '2004-01-01' ORDER BY note, d DESC, ts, id;
SELECT min(d), max(d), min(t), max(t), min(ts), max(ts), min(tz), max(tz) FROM tix;
-- Other types beside the column.
SELECT id FROM tix WHERE d = timestamp '2005-06-01 00:00' ORDER BY id;
SELECT id FROM tix WHERE d < timestamp '1994-07-20 00:00:00.000001' AND d > timestamp '1994-07-12' ORDER BY id;
SELECT count(*) FROM tix WHERE ts >= date '1970-01-01';
SELECT count(*) FROM tix WHERE ts > timestamptz '1980-01-01 00:00+00';
SELECT count(*) FROM tix WHERE tz <= date '2020-03-01';
SELECT count(*) FROM tix WHERE tz <= timestamp '2020-03-01 05:00';
SELECT a.id, b.id FROM tix a JOIN tix b ON a.d = b.ts::date ORDER BY 1, 2;
SELECT count(*) FROM tix a JOIN tix b ON a.d = b.d;
SELECT id, d FROM tix WHERE d IN ('infinity', '0001-01-01', '0001-12-31 BC', '1999-12-31') ORDER BY d;
SELECT id FROM tix WHERE (d, ts) > ('5874897-12-30', '1970-01-01') ORDER BY d, ts;
-- Changes find the old keys.
UPDATE tix SET d = d + 1, tz = tz - interval '1 day' WHERE d BETWEEN '1999-12-25' AND '2000-01-05';
SELECT id, d FROM tix WHERE d BETWEEN '1999-12-25' AND '2000-01-06' ORDER BY d, id;
DELETE FROM tix WHERE ts = '-infinity' OR tz = 'infinity';
SELECT id FROM tix WHERE d IN ('infinity', '-infinity');
DELETE FROM tix WHERE d = '5874897-12-31' RETURNING id;
SELECT count(*) FROM tix WHERE d >= timestamptz '2000-01-01 00:00+00';
REINDEX TABLE tix;
SELECT id, d FROM tix WHERE d < '1994-08-01' ORDER BY d, id;
SELECT count(*) FROM tix WHERE tz < '2020-03-01 00:00+00';
-- Keys, foreign keys and exclusion.
CREATE TABLE tix_type(d date PRIMARY KEY, at timestamp UNIQUE);
INSERT INTO tix_type VALUES ('2026-01-01', '2026-01-01 10:00'), ('-infinity', 'infinity'), ('0044-03-15 BC', '0044-03-15 12:00 BC');
INSERT INTO tix_type VALUES ('0044-03-15 BC', NULL);
INSERT INTO tix_type VALUES ('2026-01-02', 'infinity');
INSERT INTO tix_type VALUES ('2026-01-01', '2026-01-01 11:00') ON CONFLICT (d) DO UPDATE SET at = excluded.at RETURNING *;
CREATE TABLE tix_use(d date REFERENCES tix_type ON UPDATE CASCADE, at timestamp REFERENCES tix_type(at) ON UPDATE CASCADE);
CREATE TABLE tix_drop(at timestamp PRIMARY KEY REFERENCES tix_type(at) ON DELETE CASCADE);
INSERT INTO tix_drop VALUES ('0044-03-15 12:00 BC'), ('2026-01-01 11:00');
CREATE INDEX ON tix_use(d);
INSERT INTO tix_use VALUES ('2026-01-01', '2026-01-01 11:00'), ('-infinity', NULL);
INSERT INTO tix_use VALUES ('2026-01-03', NULL);
DELETE FROM tix_type WHERE d = '-infinity';
DELETE FROM tix_type WHERE d = '0044-03-15 BC';
SELECT * FROM tix_drop;
UPDATE tix_type SET d = '2027-07-07' WHERE d = '2026-01-01';
SELECT * FROM tix_use ORDER BY d;
CREATE TABLE tix_book(d date, at timestamptz, EXCLUDE USING btree (d WITH =), EXCLUDE USING btree (at WITH =));
INSERT INTO tix_book VALUES ('2026-01-01', '2026-01-01 00:00+00');
INSERT INTO tix_book VALUES ('2026-01-01', '2026-01-02 00:00+00');
INSERT INTO tix_book VALUES ('2026-01-02', '2026-01-01 02:00+02');
-- Another type of the column.
DROP TABLE tix_use, tix_drop;
ALTER TABLE tix_type ALTER d TYPE timestamp;
SELECT d FROM tix_type WHERE d > '2027-07-06 23:00' ORDER BY d;
ALTER TABLE tix_type ALTER d TYPE text;
SELECT d FROM tix_type WHERE d = '2027-07-07 00:00:00';
ALTER TABLE tix_type ALTER d TYPE timestamptz USING d::timestamptz;
SELECT d FROM tix_type ORDER BY d;
INSERT INTO tix_type VALUES ('2027-07-07 02:00+02');
-- Partitions by time.
CREATE TABLE tix_part(at timestamp NOT NULL, v int, PRIMARY KEY (at)) PARTITION BY RANGE (at);
CREATE TABLE tix_kid(at timestamp NOT NULL, v int, PRIMARY KEY (at));
INSERT INTO tix_kid SELECT timestamp '2026-01-01' + g * interval '1 day', g FROM generate_series(0, 30) g;
ALTER TABLE tix_part ATTACH PARTITION tix_kid FOR VALUES FROM ('2026-01-01') TO ('2026-02-01');
SELECT v FROM tix_part WHERE at >= '2026-01-29' ORDER BY at DESC;
INSERT INTO tix_part VALUES ('2026-01-31', 1);
SELECT count(*) FROM pg_inherits WHERE inhparent = 'tix_part_pkey'::regclass;
-- A temporary table.
CREATE TEMP TABLE tix_temp(d date PRIMARY KEY, at timestamp);
CREATE INDEX ON tix_temp(at DESC);
INSERT INTO tix_temp SELECT date '2026-01-01' - g, timestamp '2026-01-01' + g * interval '1 hour' FROM generate_series(0, 99) g;
SELECT * FROM tix_temp WHERE at > '2026-01-05 00:00' ORDER BY at DESC;
SELECT * FROM tix_temp WHERE d < '2025-09-26' ORDER BY d;
DROP TABLE tix_temp;
-- setup
DROP TABLE IF EXISTS tix_use, tix_drop, tix_part, tix_kid, tix_book, tix_type, tix CASCADE;
