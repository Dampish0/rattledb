CREATE SCHEMA ext_m;
SET search_path = ext_m;
CREATE EXTENSION citext SCHEMA ext_m;
CREATE EXTENSION unaccent SCHEMA ext_m;
CREATE EXTENSION bloom SCHEMA ext_m;
CREATE EXTENSION tablefunc SCHEMA ext_m;
CREATE EXTENSION fuzzystrmatch SCHEMA ext_m;
CREATE EXTENSION btree_gin SCHEMA ext_m;
CREATE EXTENSION pg_stat_statements SCHEMA public;
-- What pg_dump reads so that a dump has CREATE EXTENSION and not each member.
SELECT e.extname, count(*) FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid JOIN pg_type t ON t.oid = d.objid WHERE d.refclassid = 'pg_extension'::regclass AND d.classid = 'pg_type'::regclass AND d.deptype = 'e' AND e.extname IN ('citext', 'tablefunc') GROUP BY 1 ORDER BY 1;
SELECT e.extname, t.typname FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid JOIN pg_type t ON t.oid = d.objid WHERE d.refclassid = 'pg_extension'::regclass AND d.classid = 'pg_type'::regclass AND d.deptype = 'e' AND e.extname IN ('citext', 'tablefunc') ORDER BY 1, 2;
SELECT e.extname, c.relname, c.relkind FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid JOIN pg_class c ON c.oid = d.objid WHERE d.refclassid = 'pg_extension'::regclass AND d.classid = 'pg_class'::regclass AND d.deptype = 'e' ORDER BY 2;
SELECT e.extname, a.amname FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid JOIN pg_am a ON a.oid = d.objid WHERE d.classid = 'pg_am'::regclass AND d.deptype = 'e';
SELECT e.extname, a.dictname FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid JOIN pg_ts_dict a ON a.oid = d.objid WHERE d.classid = 'pg_ts_dict'::regclass AND d.deptype = 'e';
SELECT e.extname, a.tmplname FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid JOIN pg_ts_template a ON a.oid = d.objid WHERE d.classid = 'pg_ts_template'::regclass AND d.deptype = 'e';
SELECT e.extname, m.amname, c.opcname FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid JOIN pg_opclass c ON c.oid = d.objid JOIN pg_am m ON m.oid = c.opcmethod WHERE d.classid = 'pg_opclass'::regclass AND d.deptype = 'e' AND e.extname IN ('citext', 'bloom') AND c.opcname <> 'citext_pattern_ops' ORDER BY 1, 2, 3;
SELECT count(*) FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid WHERE d.classid IN ('pg_opclass'::regclass, 'pg_opfamily'::regclass) AND d.deptype = 'e' AND e.extname = 'btree_gin';
SELECT e.extname, p.proname, count(*) FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid JOIN pg_proc p ON p.oid = d.objid WHERE d.classid = 'pg_proc'::regclass AND d.deptype = 'e' AND e.extname IN ('fuzzystrmatch', 'tablefunc') AND p.proname <> 'daitch_mokotoff' GROUP BY 1, 2 ORDER BY 1, 2;
SELECT pg_describe_object(classid, objid, objsubid) FROM pg_depend WHERE refclassid = 'pg_extension'::regclass AND deptype = 'e' AND refobjid = (SELECT oid FROM pg_extension WHERE extname = 'plpgsql') ORDER BY 1;
-- Nothing in the schema is without its extension.
SELECT proname FROM pg_proc p WHERE pronamespace = 'ext_m'::regnamespace AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e');
SELECT typname FROM pg_type p WHERE typnamespace = 'ext_m'::regnamespace AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_type'::regclass AND d.objid = p.oid AND d.deptype = 'e');
-- An extension needs its schema.
SELECT e.extname, n.nspname, d.deptype FROM pg_depend d JOIN pg_extension e ON e.oid = d.objid JOIN pg_namespace n ON n.oid = d.refobjid WHERE d.classid = 'pg_extension'::regclass AND d.refclassid = 'pg_namespace'::regclass AND e.extname <> 'btree_gist' ORDER BY 1;
-- One's own functions beside them are nobody's members.
CREATE FUNCTION mine() RETURNS int LANGUAGE sql AS 'SELECT 1';
SELECT count(*) FROM pg_depend WHERE objid = 'mine'::regproc AND deptype = 'e';
DROP EXTENSION bloom, unaccent;
SELECT count(*) FROM pg_depend d WHERE d.classid IN ('pg_am'::regclass, 'pg_ts_dict'::regclass, 'pg_ts_template'::regclass) AND deptype = 'e';
DROP EXTENSION pg_stat_statements;
SELECT count(*) FROM pg_depend WHERE classid = 'pg_class'::regclass AND deptype = 'e';
DROP SCHEMA ext_m CASCADE;
SELECT count(*) FROM pg_depend d JOIN pg_extension e ON e.oid = d.refobjid WHERE d.deptype = 'e' AND e.extname NOT IN ('plpgsql', 'btree_gist');
