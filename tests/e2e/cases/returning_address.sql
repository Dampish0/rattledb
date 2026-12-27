-- An INSERT that shows where its rows went draws each number once.
CREATE TABLE placed (id serial PRIMARY KEY, v int);
INSERT INTO placed(v) VALUES (1) RETURNING ctid, id;
INSERT INTO placed(v) VALUES (2) RETURNING id;
INSERT INTO placed(v) VALUES (3),(4) RETURNING ctid, id;
INSERT INTO placed(v) SELECT g FROM generate_series(5,7) g RETURNING ctid IS NOT NULL, id;
BEGIN;
INSERT INTO placed(v) VALUES (8) RETURNING id;
INSERT INTO placed(v) VALUES (9) RETURNING ctid IS NOT NULL, id;
INSERT INTO placed(v) VALUES (10) RETURNING id;
COMMIT;
PREPARE put(int) AS INSERT INTO placed(v) VALUES ($1) RETURNING ctid IS NOT NULL, id;
EXECUTE put(11);
EXECUTE put(12);
INSERT INTO placed(v) SELECT 1 WHERE false RETURNING ctid, id;
SELECT id, v FROM placed ORDER BY id;
SELECT last_value FROM placed_id_seq;
DROP TABLE placed;
