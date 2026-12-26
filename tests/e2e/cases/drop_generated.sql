-- What depends on a generated column goes with the column that it is made of.
SET client_min_messages = warning;
CREATE TABLE dg (id int PRIMARY KEY, x text, a text GENERATED ALWAYS AS (x || '!') STORED, k int DEFAULT 1);
CREATE VIEW dg_a AS SELECT count(*) AS n, a FROM dg GROUP BY a;
CREATE MATERIALIZED VIEW dg_x AS SELECT id, x FROM dg;
CREATE VIEW dg_k AS SELECT id, k FROM dg;
CREATE INDEX dg_i ON dg (a);
ALTER TABLE dg ADD CONSTRAINT dg_u UNIQUE (a, id), ADD CONSTRAINT dg_c CHECK (a <> 'no!');
CREATE POLICY dg_p ON dg USING (a <> 'hidden!');
INSERT INTO dg VALUES (1, 'p'), (2, 'q');
ALTER TABLE dg DROP COLUMN x;
ALTER TABLE dg DROP COLUMN x CASCADE;
SELECT * FROM dg ORDER BY id;
SELECT * FROM dg_k ORDER BY id;
SELECT relname FROM pg_class WHERE relname LIKE 'dg%' ORDER BY relname;
SELECT conname FROM pg_constraint WHERE conrelid = 'dg'::regclass AND contype <> 'n' ORDER BY conname;
SELECT polname FROM pg_policy WHERE polrelid = 'dg'::regclass;
DROP TABLE dg CASCADE;
