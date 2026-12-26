-- IS tests and quantified comparisons next to other comparisons.

SELECT null IS NULL = true, 1 NOTNULL = true, null ISNULL <> false, 1 IS NULL IS NULL, 1 = 1 IS DISTINCT FROM false;
SELECT 1 = ANY (ARRAY[1]) = true, 1 = ALL (ARRAY[1, 2]) = false, true IS TRUE = ANY (ARRAY[true]) = false;
SELECT 1 = ANY (SELECT 1) = true, 1 IN (1, 2) = true, NOT 1 IS NULL = false;
SELECT x IS NULL = y IS NULL FROM (VALUES (1, true), (null, false), (null, null)) AS t(x, y);
SELECT 1 IS DISTINCT FROM 2 IS TRUE;
SELECT 1 IS NOT DISTINCT FROM 2 ISNULL;
SELECT 1 = 2 = ANY (ARRAY[true]);
SELECT 1 = ANY (ARRAY[1]) = 1 = 1;
SELECT null ISNULL = 1 IS NULL;
SELECT 1 IS DISTINCT FROM 2 = true;
-- A sort key given twice counts once, also for DISTINCT ON.
SELECT DISTINCT ON (a) a, b, a AS again FROM (VALUES (1, 2), (1, 1), (2, 5)) t(a, b) ORDER BY a, b, a;
SELECT DISTINCT ON (a, b) a, b FROM (VALUES (1, 2), (1, 1), (2, 5)) t(a, b) ORDER BY b, b, a;
SELECT DISTINCT ON (a) a, b FROM (VALUES (1, 2), (1, 1), (2, 5)) t(a, b) ORDER BY b, a;
