-- (start, end or length) OVERLAPS (start, end or length)
SELECT (DATE '2000-01-01', DATE '2000-02-01') OVERLAPS (DATE '2000-01-15', DATE '2000-03-01') AS a,
  (DATE '2000-01-01', DATE '2000-02-01') OVERLAPS (DATE '2000-02-01', DATE '2000-03-01') AS touching,
  (DATE '2000-02-01', DATE '2000-01-01') OVERLAPS (DATE '2000-01-15', DATE '2000-01-10') AS backwards,
  (DATE '2000-01-01', DATE '2000-01-01') OVERLAPS (DATE '2000-01-01', DATE '2000-01-01') AS points,
  ROW(DATE '2000-01-01', INTERVAL '10 days') OVERLAPS ROW(DATE '2000-01-05', INTERVAL '1 day') AS lengths;
SELECT a, b, c, d, (a, b) OVERLAPS (c, d) AS hit FROM (VALUES
  (NULL, NULL, 1, 2), (1, NULL, 1, 2), (1, NULL, 2, 3), (2, NULL, 1, 3), (3, NULL, 1, 2), (NULL, 3, 1, 2), (NULL, 1, 1, 2),
  (1, 2, 1, NULL), (1, 5, 3, NULL), (1, 2, 3, NULL), (5, 9, 3, NULL), (1, 2, NULL, NULL), (1, NULL, 1, NULL)) v(p, q, r, s),
  LATERAL (SELECT TIMESTAMP '2000-01-01' + p * INTERVAL '1 day', TIMESTAMP '2000-01-01' + q * INTERVAL '1 day',
    TIMESTAMP '2000-01-01' + r * INTERVAL '1 day', TIMESTAMP '2000-01-01' + s * INTERVAL '1 day') x(a, b, c, d);
SELECT (TIME '10:00', TIME '11:00') OVERLAPS (TIME '10:30', INTERVAL '1 hour') AS a,
  (TIME '23:00', INTERVAL '2 hours') OVERLAPS (TIME '00:30', TIME '00:40') AS wraps,
  (TIMETZ '10:00+00', TIMETZ '11:00+00') OVERLAPS (TIMETZ '10:30+02', TIMETZ '12:30+02') AS zones,
  (TIMESTAMPTZ '2000-01-01', INTERVAL '-1 day') OVERLAPS (TIMESTAMPTZ '1999-12-31 12:00', NULL::timestamptz) AS back,
  (NULL::timestamp, INTERVAL '1 day') OVERLAPS (TIMESTAMP '2000-01-01', INTERVAL '1 day') AS unknown_start,
  ('2000-01-01', '2000-01-02') OVERLAPS ('2000-01-01', TIMESTAMP '2000-01-02') AS literals,
  (TIMESTAMP '-infinity', TIMESTAMP 'infinity') OVERLAPS (TIMESTAMP '2000-01-01', INTERVAL '1 day') AS endless;
SELECT (DATE '2000-01-01', DATE '2000-02-01') OVERLAPS (DATE '2000-01-01', DATE '2000-02-01');
SELECT (DATE '2000-01-01', DATE '2000-02-01') OVERLAPS (DATE '2000-01-01', DATE '2000-02-01')::text || '!' AS cast_after,
  NOT (DATE '2000-01-01', DATE '2000-02-01') OVERLAPS (DATE '2000-01-01', DATE '2000-02-01') AS negated;
SELECT overlaps(DATE '2000-01-01', DATE '2000-02-01', DATE '2000-01-01', DATE '2000-02-01');
SELECT pg_catalog.overlaps(TIME '10:00', TIME '11:00', TIME '10:00', INTERVAL '1 hour');
SELECT (1, 2) OVERLAPS (3, 4);
SELECT ('a', 'b') OVERLAPS ('c', 'd');
SELECT (TIMETZ '10:00', INTERVAL '1 hour') OVERLAPS (TIMETZ '10:00', INTERVAL '1 hour');
SELECT (1, 2, 3) OVERLAPS (3, 4);
SELECT (1, 2) OVERLAPS (3, 4, 5);
SELECT ROW(1) OVERLAPS ROW(2);
SELECT ROW() OVERLAPS (1, 2);
SELECT (DATE '2000-01-01', DATE '2000-02-01') OVERLAPS 1;
SELECT ((1, 2)) OVERLAPS (3, 4);
SELECT overlaps(1, 2);
SELECT "overlaps"(TIME '10:00', TIME '11:00', '10:30', '12:00');
CREATE TABLE ov_stays (id int, since date, till date, CHECK ((since, till) OVERLAPS (DATE '2000-01-01', INTERVAL '1 year')));
INSERT INTO ov_stays VALUES (1, '2000-01-10', '2000-01-20'), (2, '2000-01-15', '2000-01-25'), (3, '2000-03-01', NULL);
INSERT INTO ov_stays VALUES (4, '2005-01-10', '2005-01-20');
SELECT a.id, b.id FROM ov_stays a JOIN ov_stays b ON a.id < b.id AND (a.since, a.till) OVERLAPS (b.since, b.till) ORDER BY 1, 2;
SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'ov_stays'::regclass;
CREATE VIEW ov_view AS SELECT id, (since, till) OVERLAPS (DATE '2000-01-15', INTERVAL '3 days') AS mid,
  overlaps(since, till, since, till) AS named, ROW(TIME '10:00', TIME '11:00') OVERLAPS (TIME '10:30', INTERVAL '1 hour') FROM ov_stays;
SELECT pg_get_viewdef('ov_view');
SELECT * FROM ov_view ORDER BY id;
SELECT oid, pronargs, proargtypes::text, prosrc, provolatile, proisstrict FROM pg_proc WHERE proname = 'overlaps' ORDER BY oid;
DROP VIEW ov_view;
DROP TABLE ov_stays;
