-- Policies that read a setting which the statement changes from row to row.
-- EXISTS compares with <= and >=: for = alone PostgreSQL may read the table once for all rows.
CREATE TABLE outer_rows (id int, k int);
CREATE TABLE owned (k int, own text, v int);
INSERT INTO outer_rows SELECT g, g % 2 FROM generate_series(1, 8) g;
INSERT INTO owned SELECT g % 2, CASE WHEN g % 3 = 0 THEN 'a' ELSE 'b' END, g * 10 FROM generate_series(1, 12) g;
CREATE ROLE policies_changing_reader;
GRANT SELECT ON outer_rows, owned TO policies_changing_reader;
ALTER TABLE owned ENABLE ROW LEVEL SECURITY;
CREATE POLICY own_rows ON owned USING (own = current_setting('pcs.who'));
SET pcs.who = 'a';
SET ROLE policies_changing_reader;
SELECT id, set_config('pcs.who', CASE WHEN id % 4 < 2 THEN 'a' ELSE 'b' END, false), (SELECT max(v) FROM owned WHERE owned.k = outer_rows.k) FROM outer_rows ORDER BY id;
SELECT id, set_config('pcs.who', CASE WHEN id % 4 < 2 THEN 'a' ELSE 'none' END, false), EXISTS (SELECT 1 FROM owned WHERE owned.k <= outer_rows.k AND owned.k >= outer_rows.k) FROM outer_rows ORDER BY id;
SELECT id, set_config('pcs.who', CASE WHEN id % 4 < 2 THEN 'a' ELSE 'none' END, false), NOT EXISTS (SELECT 1 FROM owned WHERE owned.k <= outer_rows.k AND owned.k >= outer_rows.k AND v > 20) FROM outer_rows ORDER BY id;
SELECT id, set_config('pcs.who', CASE WHEN id % 4 < 2 THEN 'a' ELSE 'b' END, false), k IN (SELECT k FROM owned WHERE owned.v = outer_rows.id * 10) FROM outer_rows ORDER BY id;
SELECT id, set_config('pcs.who', CASE WHEN id % 4 < 2 THEN 'a' ELSE 'b' END, false), ARRAY(SELECT v FROM owned WHERE owned.k = outer_rows.k ORDER BY v) FROM outer_rows ORDER BY id;
SET pcs.who = 'b';
SELECT id, (SELECT max(v) FROM owned WHERE owned.k = outer_rows.k) FROM outer_rows ORDER BY id;
RESET ROLE;
DROP TABLE outer_rows, owned;
DROP ROLE policies_changing_reader;
