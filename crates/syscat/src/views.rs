//! System views that are queries over the other catalogs, as in PostgreSQL:
//! part of the information schema, and small statistics views. Their columns
//! are in `metadata::LAYOUT`. The engine runs the text under a search path of
//! `pg_catalog` alone. Relations without a text here and without rows of
//! their own in the engine are empty: they list things that rattleDB doesn't
//! have, such as foreign servers.

/// The query behind the view `name` of the schema `schema`.
pub fn text(schema: u32, name: &str) -> Option<&'static str> {
    let of = |list: &'static [(&'static str, &'static str)]| list.iter().find(|v| v.0 == name).map(|v| v.1);
    match schema {
        11 => of(&CATALOG),
        13317 => of(&TYPES).or_else(|| of(&USAGE)).or_else(|| of(&PRIVILEGES)),
        _ => None,
    }
}

/// Views of `pg_catalog`. Counters that rattleDB doesn't keep are 0.
static CATALOG: [(&str, &str); 16] = [
    ("pg_group", "SELECT r.rolname AS groname, r.oid AS grosysid,
        ARRAY(SELECT m.member FROM pg_auth_members m WHERE m.roleid = r.oid) AS grolist
        FROM pg_roles r WHERE NOT r.rolcanlogin"),
    ("pg_config", "SELECT 'VERSION' AS name, 'PostgreSQL ' || current_setting('server_version') AS setting"),
    ("pg_wait_events", "SELECT * FROM (VALUES
        ('Client', 'ClientRead', 'Waiting to read data from the client'),
        ('Lock', 'advisory', 'Waiting to acquire an advisory user lock'),
        ('Lock', 'relation', 'Waiting to acquire a lock on a relation'),
        ('Lock', 'transactionid', 'Waiting for a transaction to finish'),
        ('Lock', 'tuple', 'Waiting to acquire a lock on a tuple')) v(type, name, description)"),
    ("pg_stat_wal", "SELECT 0 AS wal_records, 0 AS wal_fpi, 0 AS wal_bytes, 0 AS wal_buffers_full, 0 AS wal_write,
        0 AS wal_sync, 0 AS wal_write_time, 0 AS wal_sync_time, pg_postmaster_start_time() AS stats_reset"),
    ("pg_stat_bgwriter", "SELECT 0 AS buffers_clean, 0 AS maxwritten_clean, 0 AS buffers_alloc,
        pg_postmaster_start_time() AS stats_reset"),
    ("pg_stat_checkpointer", "SELECT 0 AS num_timed, 0 AS num_requested, 0 AS restartpoints_timed,
        0 AS restartpoints_req, 0 AS restartpoints_done, 0 AS write_time, 0 AS sync_time, 0 AS buffers_written,
        pg_postmaster_start_time() AS stats_reset"),
    ("pg_stat_recovery_prefetch", "SELECT pg_postmaster_start_time() AS stats_reset, 0 AS prefetch, 0 AS hit,
        0 AS skip_init, 0 AS skip_new, 0 AS skip_fpw, 0 AS skip_rep, 0 AS wal_distance, 0 AS block_distance,
        0 AS io_depth"),
    ("pg_stat_slru", "SELECT v.name, 0 AS blks_zeroed, 0 AS blks_hit, 0 AS blks_read, 0 AS blks_written,
        0 AS blks_exists, 0 AS flushes, 0 AS truncates, pg_postmaster_start_time() AS stats_reset
        FROM (VALUES ('commit_timestamp'), ('multixact_member'), ('multixact_offset'), ('notify'),
        ('serializable'), ('subtransaction'), ('transaction'), ('other')) v(name)"),
    ("pg_stat_database_conflicts", "SELECT d.oid AS datid, d.datname, 0 AS confl_tablespace, 0 AS confl_lock,
        0 AS confl_snapshot, 0 AS confl_bufferpin, 0 AS confl_deadlock, 0 AS confl_active_logicalslot
        FROM pg_database d"),
    ("pg_stat_gssapi", "SELECT a.pid, false AS gss_authenticated, NULL AS principal, false AS encrypted,
        false AS credentials_delegated FROM pg_stat_activity a WHERE a.client_port IS NOT NULL"),
    ("pg_stat_xact_all_tables", "SELECT t.relid, t.schemaname, t.relname, 0 AS seq_scan, 0 AS seq_tup_read,
        CASE WHEN t.idx_scan IS NOT NULL THEN 0 END AS idx_scan,
        CASE WHEN t.idx_scan IS NOT NULL THEN 0 END AS idx_tup_fetch, 0 AS n_tup_ins, 0 AS n_tup_upd,
        0 AS n_tup_del, 0 AS n_tup_hot_upd, 0 AS n_tup_newpage_upd FROM pg_stat_all_tables t"),
    ("pg_stat_xact_sys_tables", "SELECT * FROM pg_stat_xact_all_tables t
        WHERE t.schemaname IN ('pg_catalog', 'information_schema') OR t.schemaname ~ '^pg_toast'"),
    ("pg_stat_xact_user_tables", "SELECT * FROM pg_stat_xact_all_tables t
        WHERE t.schemaname NOT IN ('pg_catalog', 'information_schema') AND t.schemaname !~ '^pg_toast'"),
    ("pg_statio_all_sequences", "SELECT c.oid AS relid, n.nspname AS schemaname, c.relname, 0 AS blks_read,
        0 AS blks_hit FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'S'"),
    ("pg_statio_user_sequences", "SELECT * FROM pg_statio_all_sequences s
        WHERE s.schemaname NOT IN ('pg_catalog', 'information_schema') AND s.schemaname !~ '^pg_toast'"),
    ("pg_statio_sys_sequences", "SELECT * FROM pg_statio_all_sequences s
        WHERE s.schemaname IN ('pg_catalog', 'information_schema') OR s.schemaname ~ '^pg_toast'"),
];

/// Types, domains and collations of the information schema.
static TYPES: [(&str, &str); 9] = [
    ("information_schema_catalog_name", "SELECT current_database() AS catalog_name"),
    // The declared type of an attribute is looked at below its domain.
    ("attributes", "SELECT current_database() AS udt_catalog, nc.nspname AS udt_schema, x.relname AS udt_name,
        x.attname AS attribute_name, x.attnum AS ordinal_position, NULL AS attribute_default,
        CASE WHEN x.attnotnull OR x.typtype = 'd' AND x.typnotnull THEN 'NO' ELSE 'YES' END AS is_nullable,
        CASE WHEN x.typelem <> 0 AND x.typlen = -1 THEN 'ARRAY'
          WHEN nt.nspname = 'pg_catalog' THEN format_type(x.atttypid, NULL) ELSE 'USER-DEFINED' END AS data_type,
        CASE WHEN x.md = -1 THEN NULL WHEN x.ty IN (1042, 1043) THEN x.md - 4
          WHEN x.ty IN (1560, 1562) THEN x.md END AS character_maximum_length,
        CASE WHEN x.ty IN (25, 1042, 1043) THEN CASE WHEN x.md = -1 THEN 1073741824
          ELSE (x.md - 4) * 4 END END AS character_octet_length,
        CASE WHEN co.oid IS NOT NULL THEN current_database() END AS collation_catalog,
        nco.nspname AS collation_schema, co.collname AS collation_name,
        CASE x.ty WHEN 21 THEN 16 WHEN 23 THEN 32 WHEN 20 THEN 64 WHEN 700 THEN 24 WHEN 701 THEN 53
          WHEN 1700 THEN CASE WHEN x.md <> -1 THEN ((x.md - 4) >> 16) & 65535 END END AS numeric_precision,
        CASE WHEN x.ty IN (21, 23, 20, 700, 701) THEN 2 WHEN x.ty = 1700 THEN 10 END AS numeric_precision_radix,
        CASE WHEN x.ty IN (21, 23, 20) THEN 0
          WHEN x.ty = 1700 AND x.md <> -1 THEN (x.md - 4) & 65535 END AS numeric_scale,
        CASE WHEN x.ty = 1082 THEN 0
          WHEN x.ty IN (1083, 1114, 1184, 1266) THEN CASE WHEN x.md < 0 THEN 6 ELSE x.md END
          WHEN x.ty = 1186 THEN CASE WHEN x.md < 0 OR x.md & 65535 = 65535 THEN 6 ELSE x.md & 65535 END
          END AS datetime_precision,
        CASE WHEN x.ty = 1186 THEN upper(substring(format_type(x.ty, x.md), 'interval[()0-9]* #\"%#\"', '#'))
          END AS interval_type,
        current_database() AS attribute_udt_catalog, nt.nspname AS attribute_udt_schema,
        x.typname AS attribute_udt_name, x.attnum AS dtd_identifier, 'NO' AS is_derived_reference_attribute
        FROM (SELECT c.relname, c.relnamespace, a.attname, a.attnum, a.attnotnull, a.atttypid, a.attcollation,
            t.typname, t.typnamespace, t.typtype, t.typnotnull, t.typelem, t.typlen,
            CASE WHEN t.typtype = 'd' THEN t.typbasetype ELSE a.atttypid END AS ty,
            CASE WHEN t.typtype = 'd' THEN t.typtypmod ELSE a.atttypmod END AS md
          FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid JOIN pg_type t ON t.oid = a.atttypid
          WHERE c.relkind = 'c' AND a.attnum > 0 AND NOT a.attisdropped
            AND (pg_has_role(c.relowner, 'USAGE') OR has_type_privilege(c.reltype, 'USAGE'))) x
        JOIN pg_namespace nc ON nc.oid = x.relnamespace JOIN pg_namespace nt ON nt.oid = x.typnamespace
        LEFT JOIN (pg_collation co JOIN pg_namespace nco ON nco.oid = co.collnamespace)
          ON co.oid = x.attcollation AND (nco.nspname <> 'pg_catalog' OR co.collname <> 'default')"),
    ("user_defined_types", "SELECT current_database() AS user_defined_type_catalog,
        n.nspname AS user_defined_type_schema, c.relname AS user_defined_type_name,
        'STRUCTURED' AS user_defined_type_category, 'YES' AS is_instantiable
        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind = 'c' AND (pg_has_role(c.relowner, 'USAGE') OR has_type_privilege(c.reltype, 'USAGE'))"),
    ("domain_constraints", "SELECT current_database() AS constraint_catalog, rs.nspname AS constraint_schema,
        con.conname AS constraint_name, current_database() AS domain_catalog, n.nspname AS domain_schema,
        t.typname AS domain_name, CASE WHEN con.condeferrable THEN 'YES' ELSE 'NO' END AS is_deferrable,
        CASE WHEN con.condeferred THEN 'YES' ELSE 'NO' END AS initially_deferred
        FROM pg_constraint con JOIN pg_type t ON t.oid = con.contypid
        JOIN pg_namespace rs ON rs.oid = con.connamespace JOIN pg_namespace n ON n.oid = t.typnamespace
        WHERE pg_has_role(t.typowner, 'USAGE') OR has_type_privilege(t.oid, 'USAGE')"),
    ("domain_udt_usage", "SELECT current_database() AS udt_catalog, nbt.nspname AS udt_schema,
        bt.typname AS udt_name, current_database() AS domain_catalog, nt.nspname AS domain_schema,
        t.typname AS domain_name
        FROM pg_type t JOIN pg_namespace nt ON nt.oid = t.typnamespace JOIN pg_type bt ON bt.oid = t.typbasetype
        JOIN pg_namespace nbt ON nbt.oid = bt.typnamespace
        WHERE t.typtype = 'd' AND pg_has_role(bt.typowner, 'USAGE')"),
    ("collations", "SELECT current_database() AS collation_catalog, n.nspname AS collation_schema,
        c.collname AS collation_name, 'NO PAD' AS pad_attribute
        FROM pg_collation c JOIN pg_namespace n ON n.oid = c.collnamespace WHERE c.collencoding IN (-1,
          (SELECT d.encoding FROM pg_database d WHERE d.datname = current_database()))"),
    ("collation_character_set_applicability", "SELECT v.collation_catalog, v.collation_schema, v.collation_name,
        s.character_set_name
        FROM information_schema.collations v CROSS JOIN information_schema.character_sets s"),
    ("data_type_privileges", "SELECT current_database() AS object_catalog, x.s AS object_schema,
        x.n AS object_name, x.t AS object_type, x.d AS dtd_identifier FROM (
        SELECT a.udt_schema, a.udt_name, 'USER-DEFINED TYPE', a.dtd_identifier FROM information_schema.attributes a
        UNION ALL SELECT c.table_schema, c.table_name, 'TABLE', c.dtd_identifier FROM information_schema.columns c
        UNION ALL SELECT d.domain_schema, d.domain_name, 'DOMAIN', d.dtd_identifier
          FROM information_schema.domains d
        UNION ALL SELECT p.specific_schema, p.specific_name, 'ROUTINE', p.dtd_identifier
          FROM information_schema.parameters p
        UNION ALL SELECT r.specific_schema, r.specific_name, 'ROUTINE', r.dtd_identifier
          FROM information_schema.routines r) x(s, n, t, d)"),
    // PostgreSQL asks for the row in data_type_privileges with IN. The join
    // finds the same rows, since those are distinct.
    ("element_types", "SELECT current_database() AS object_catalog, n.nspname AS object_schema,
        x.objname AS object_name, x.objtype AS object_type, x.pos AS collection_type_identifier,
        CASE WHEN nbt.nspname = 'pg_catalog' THEN format_type(bt.oid, NULL) ELSE 'USER-DEFINED' END AS data_type,
        CASE WHEN co.oid IS NOT NULL THEN current_database() END AS collation_catalog,
        nco.nspname AS collation_schema, co.collname AS collation_name, current_database() AS udt_catalog,
        nbt.nspname AS udt_schema, bt.typname AS udt_name, 'a' || x.pos AS dtd_identifier
        FROM (SELECT c.relnamespace, c.relname, CASE WHEN c.relkind = 'c' THEN 'USER-DEFINED TYPE' ELSE 'TABLE' END,
            a.attnum::text, a.atttypid, a.attcollation
          FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid
          WHERE c.relkind IN ('r', 'v', 'f', 'c', 'p') AND a.attnum > 0 AND NOT a.attisdropped
          UNION ALL SELECT t.typnamespace, t.typname, 'DOMAIN', '1', t.typbasetype, t.typcollation
          FROM pg_type t WHERE t.typtype = 'd'
          UNION ALL SELECT p.pronamespace, left(p.proname, 62 - length(p.oid::text)) || '_' || p.oid::text,
            'ROUTINE', u.n::text, u.ty, 0
          FROM pg_proc p CROSS JOIN LATERAL unnest(coalesce(p.proallargtypes, p.proargtypes))
            WITH ORDINALITY u(ty, n)
          UNION ALL SELECT p.pronamespace, left(p.proname, 62 - length(p.oid::text)) || '_' || p.oid::text,
            'ROUTINE', '0', p.prorettype, 0 FROM pg_proc p) x(space, objname, objtype, pos, ty, coll)
        JOIN pg_namespace n ON n.oid = x.space
        JOIN pg_type t ON t.oid = x.ty AND t.typelem <> 0 AND t.typlen = -1
        JOIN pg_type bt ON bt.oid = t.typelem JOIN pg_namespace nbt ON nbt.oid = bt.typnamespace
        JOIN information_schema.data_type_privileges v ON v.object_name = x.objname
          AND v.object_schema = n.nspname AND v.object_type = x.objtype AND v.dtd_identifier = x.pos
        LEFT JOIN (pg_collation co JOIN pg_namespace nco ON nco.oid = co.collnamespace)
          ON co.oid = x.coll AND (nco.nspname <> 'pg_catalog' OR co.collname <> 'default')"),
];

/// What uses what, read from pg_depend. 1255 is pg_proc, 1259 pg_class, 2604
/// pg_attrdef, 2606 pg_constraint and 2618 pg_rewrite.
static USAGE: [(&str, &str); 12] = [
    ("check_constraint_routine_usage", "SELECT DISTINCT current_database() AS constraint_catalog,
        nc.nspname AS constraint_schema, c.conname AS constraint_name, current_database() AS specific_catalog,
        np.nspname AS specific_schema,
        left(p.proname, 62 - length(p.oid::text)) || '_' || p.oid::text AS specific_name
        FROM pg_constraint c JOIN pg_namespace nc ON nc.oid = c.connamespace
        JOIN pg_depend d ON d.objid = c.oid AND d.classid = 2606 AND d.refclassid = 1255
        JOIN pg_proc p ON p.oid = d.refobjid JOIN pg_namespace np ON np.oid = p.pronamespace
        WHERE c.contype = 'c' AND pg_has_role(p.proowner, 'USAGE')"),
    ("column_column_usage", "SELECT DISTINCT current_database() AS table_catalog, n.nspname AS table_schema,
        c.relname AS table_name, ac.attname AS column_name, ad.attname AS dependent_column
        FROM pg_depend d JOIN pg_attrdef atd ON atd.oid = d.objid
        JOIN pg_attribute ad ON ad.attrelid = atd.adrelid AND ad.attnum = atd.adnum
        JOIN pg_attribute ac ON ac.attrelid = d.refobjid AND ac.attnum = d.refobjsubid
        JOIN pg_class c ON c.oid = ac.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE d.classid = 2604 AND d.refclassid = 1259 AND ad.attrelid = ac.attrelid AND ac.attnum <> ad.attnum
          AND ad.attgenerated <> '' AND pg_has_role(c.relowner, 'USAGE')"),
    ("column_domain_usage", "SELECT current_database() AS domain_catalog, nt.nspname AS domain_schema,
        t.typname AS domain_name, current_database() AS table_catalog, nc.nspname AS table_schema,
        c.relname AS table_name, a.attname AS column_name
        FROM pg_type t JOIN pg_namespace nt ON nt.oid = t.typnamespace JOIN pg_attribute a ON a.atttypid = t.oid
        JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace nc ON nc.oid = c.relnamespace
        WHERE t.typtype = 'd' AND c.relkind IN ('r', 'v', 'f', 'p') AND a.attnum > 0 AND NOT a.attisdropped
          AND pg_has_role(t.typowner, 'USAGE')
        UNION ALL SELECT domain_catalog, domain_schema, domain_name, table_catalog, table_schema, table_name, column_name
        FROM information_schema.columns
        WHERE table_schema = 'information_schema' AND domain_name IS NOT NULL AND pg_has_role(10::oid, 'USAGE')"),
    ("column_udt_usage", "SELECT current_database() AS udt_catalog, coalesce(nbt.nspname, nt.nspname) AS udt_schema,
        coalesce(bt.typname, t.typname) AS udt_name, current_database() AS table_catalog,
        nc.nspname AS table_schema, c.relname AS table_name, a.attname AS column_name
        FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace nc ON nc.oid = c.relnamespace
        JOIN pg_type t ON t.oid = a.atttypid JOIN pg_namespace nt ON nt.oid = t.typnamespace
        LEFT JOIN (pg_type bt JOIN pg_namespace nbt ON nbt.oid = bt.typnamespace)
          ON t.typtype = 'd' AND bt.oid = t.typbasetype
        WHERE c.relkind IN ('r', 'v', 'f', 'p') AND a.attnum > 0 AND NOT a.attisdropped
          AND pg_has_role(coalesce(bt.typowner, t.typowner), 'USAGE')"),
    ("routine_column_usage", "SELECT DISTINCT current_database() AS specific_catalog,
        np.nspname AS specific_schema, left(p.proname, 62 - length(p.oid::text)) || '_' || p.oid::text AS specific_name,
        current_database() AS routine_catalog, np.nspname AS routine_schema, p.proname AS routine_name,
        current_database() AS table_catalog, nt.nspname AS table_schema, t.relname AS table_name, a.attname AS column_name
        FROM pg_depend d JOIN pg_proc p ON p.oid = d.objid JOIN pg_namespace np ON np.oid = p.pronamespace
        JOIN pg_class t ON t.oid = d.refobjid JOIN pg_namespace nt ON nt.oid = t.relnamespace
        JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid
        WHERE d.classid = 1255 AND d.refclassid = 1259 AND t.relkind IN ('r', 'v', 'f', 'p') AND pg_has_role(t.relowner, 'USAGE')"),
    ("routine_routine_usage", "SELECT DISTINCT current_database() AS specific_catalog,
        np.nspname AS specific_schema,
        left(p.proname, 62 - length(p.oid::text)) || '_' || p.oid::text AS specific_name,
        current_database() AS routine_catalog, nq.nspname AS routine_schema,
        left(q.proname, 62 - length(q.oid::text)) || '_' || q.oid::text AS routine_name
        FROM pg_depend d JOIN pg_proc p ON p.oid = d.objid JOIN pg_namespace np ON np.oid = p.pronamespace
        JOIN pg_proc q ON q.oid = d.refobjid JOIN pg_namespace nq ON nq.oid = q.pronamespace
        WHERE d.classid = 1255 AND d.refclassid = 1255 AND p.prokind IN ('f', 'p') AND q.prokind IN ('f', 'p')
          AND pg_has_role(q.proowner, 'USAGE')"),
    ("routine_table_usage", "SELECT DISTINCT current_database() AS specific_catalog,
        np.nspname AS specific_schema,
        left(p.proname, 62 - length(p.oid::text)) || '_' || p.oid::text AS specific_name,
        current_database() AS routine_catalog, np.nspname AS routine_schema, p.proname AS routine_name,
        current_database() AS table_catalog, nt.nspname AS table_schema, t.relname AS table_name
        FROM pg_depend d JOIN pg_proc p ON p.oid = d.objid JOIN pg_namespace np ON np.oid = p.pronamespace
        JOIN pg_class t ON t.oid = d.refobjid JOIN pg_namespace nt ON nt.oid = t.relnamespace
        WHERE d.classid = 1255 AND d.refclassid = 1259 AND t.relkind IN ('r', 'v', 'f', 'p')
          AND pg_has_role(t.relowner, 'USAGE')"),
    ("routine_sequence_usage", "SELECT DISTINCT current_database() AS specific_catalog,
        np.nspname AS specific_schema, left(p.proname, 62 - length(p.oid::text)) || '_' || p.oid::text AS specific_name,
        current_database() AS routine_catalog, np.nspname AS routine_schema, p.proname AS routine_name,
        current_database() AS sequence_catalog, ns.nspname AS sequence_schema, s.relname AS sequence_name
        FROM pg_depend d JOIN pg_proc p ON p.oid = d.objid JOIN pg_namespace np ON np.oid = p.pronamespace
        JOIN pg_class s ON s.oid = d.refobjid JOIN pg_namespace ns ON ns.oid = s.relnamespace
        WHERE d.classid = 1255 AND d.refclassid = 1259 AND s.relkind = 'S' AND pg_has_role(s.relowner, 'USAGE')"),
    ("triggered_update_columns", "SELECT current_database() AS trigger_catalog, n.nspname AS trigger_schema,
        t.tgname AS trigger_name, current_database() AS event_object_catalog, n.nspname AS event_object_schema,
        c.relname AS event_object_table, a.attname AS event_object_column
        FROM pg_trigger t CROSS JOIN LATERAL unnest(t.tgattr) u(n)
        JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_attribute a ON a.attrelid = t.tgrelid AND a.attnum = u.n
        WHERE NOT t.tgisinternal AND (n.nspname !~ '^pg_temp' OR n.oid = pg_my_temp_schema())
          AND (pg_has_role(c.relowner, 'USAGE')
            OR has_column_privilege(c.oid, a.attnum, 'INSERT, UPDATE, REFERENCES'))"),
    ("view_column_usage", "SELECT DISTINCT current_database() AS view_catalog, nv.nspname AS view_schema,
        v.relname AS view_name, current_database() AS table_catalog, nt.nspname AS table_schema,
        t.relname AS table_name, a.attname AS column_name
        FROM pg_depend dv JOIN pg_class v ON v.oid = dv.refobjid JOIN pg_namespace nv ON nv.oid = v.relnamespace
        JOIN pg_depend dt ON dt.objid = dv.objid JOIN pg_class t ON t.oid = dt.refobjid
        JOIN pg_namespace nt ON nt.oid = t.relnamespace
        JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = dt.refobjsubid
        WHERE v.relkind = 'v' AND dv.classid = 2618 AND dv.refclassid = 1259 AND dv.deptype = 'i'
          AND dt.classid = 2618 AND dt.refclassid = 1259 AND dt.refobjid <> dv.refobjid
          AND t.relkind IN ('r', 'v', 'f', 'p') AND pg_has_role(t.relowner, 'USAGE')"),
    ("view_routine_usage", "SELECT DISTINCT current_database() AS table_catalog, nv.nspname AS table_schema,
        v.relname AS table_name, current_database() AS specific_catalog, np.nspname AS specific_schema,
        left(p.proname, 62 - length(p.oid::text)) || '_' || p.oid::text AS specific_name
        FROM pg_depend dv JOIN pg_class v ON v.oid = dv.refobjid JOIN pg_namespace nv ON nv.oid = v.relnamespace
        JOIN pg_depend dp ON dp.objid = dv.objid JOIN pg_proc p ON p.oid = dp.refobjid
        JOIN pg_namespace np ON np.oid = p.pronamespace
        WHERE v.relkind = 'v' AND dv.classid = 2618 AND dv.refclassid = 1259 AND dv.deptype = 'i'
          AND dp.classid = 2618 AND dp.refclassid = 1255 AND pg_has_role(p.proowner, 'USAGE')"),
    ("view_table_usage", "SELECT DISTINCT current_database() AS view_catalog, nv.nspname AS view_schema,
        v.relname AS view_name, current_database() AS table_catalog, nt.nspname AS table_schema,
        t.relname AS table_name
        FROM pg_depend dv JOIN pg_class v ON v.oid = dv.refobjid JOIN pg_namespace nv ON nv.oid = v.relnamespace
        JOIN pg_depend dt ON dt.objid = dv.objid JOIN pg_class t ON t.oid = dt.refobjid
        JOIN pg_namespace nt ON nt.oid = t.relnamespace
        WHERE v.relkind = 'v' AND dv.classid = 2618 AND dv.refclassid = 1259 AND dv.deptype = 'i'
          AND dt.classid = 2618 AND dt.refclassid = 1259 AND dt.refobjid <> dv.refobjid
          AND t.relkind IN ('r', 'v', 'f', 'p') AND pg_has_role(t.relowner, 'USAGE')"),
];

/// Privileges of the information schema. A role with the OID 0 is PUBLIC.
static PRIVILEGES: [(&str, &str); 8] = [
    ("administrable_role_authorizations", "SELECT * FROM information_schema.applicable_roles r
        WHERE r.is_grantable = 'YES'"),
    ("role_column_grants", "SELECT * FROM information_schema.column_privileges p
        WHERE p.grantor IN (SELECT r.role_name FROM information_schema.enabled_roles r)
          OR p.grantee IN (SELECT r.role_name FROM information_schema.enabled_roles r)"),
    ("routine_privileges", "SELECT u.rolname AS grantor, g.rolname AS grantee,
        current_database() AS specific_catalog, n.nspname AS specific_schema,
        left(p.proname, 62 - length(p.oid::text)) || '_' || p.oid::text AS specific_name,
        current_database() AS routine_catalog, n.nspname AS routine_schema, p.proname AS routine_name,
        'EXECUTE' AS privilege_type,
        CASE WHEN g.oid <> 0 AND pg_has_role(g.oid, p.proowner, 'USAGE') OR x.is_grantable
          THEN 'YES' ELSE 'NO' END AS is_grantable
        FROM pg_proc p CROSS JOIN LATERAL aclexplode(coalesce(p.proacl, acldefault('f', p.proowner))) x
        JOIN pg_namespace n ON n.oid = p.pronamespace JOIN pg_roles u ON u.oid = x.grantor
        JOIN (SELECT r.oid, r.rolname FROM pg_roles r UNION ALL SELECT 0, 'PUBLIC') g ON g.oid = x.grantee
        WHERE x.privilege_type = 'EXECUTE' AND (g.oid = 0 OR pg_has_role(u.oid, 'USAGE') OR pg_has_role(g.oid, 'USAGE'))"),
    ("role_routine_grants", "SELECT * FROM information_schema.routine_privileges p
        WHERE p.grantor IN (SELECT r.role_name FROM information_schema.enabled_roles r)
          OR p.grantee IN (SELECT r.role_name FROM information_schema.enabled_roles r)"),
    ("udt_privileges", "SELECT u.rolname AS grantor, g.rolname AS grantee, current_database() AS udt_catalog,
        n.nspname AS udt_schema, t.typname AS udt_name, 'TYPE USAGE' AS privilege_type,
        CASE WHEN g.oid <> 0 AND pg_has_role(g.oid, t.typowner, 'USAGE') OR x.is_grantable
          THEN 'YES' ELSE 'NO' END AS is_grantable
        FROM pg_type t CROSS JOIN LATERAL aclexplode(coalesce(t.typacl, acldefault('T', t.typowner))) x
        JOIN pg_namespace n ON n.oid = t.typnamespace JOIN pg_roles u ON u.oid = x.grantor
        JOIN (SELECT r.oid, r.rolname FROM pg_roles r UNION ALL SELECT 0, 'PUBLIC') g ON g.oid = x.grantee
        WHERE t.typtype = 'c' AND x.privilege_type = 'USAGE'
          AND (g.oid = 0 OR pg_has_role(u.oid, 'USAGE') OR pg_has_role(g.oid, 'USAGE'))"),
    ("role_udt_grants", "SELECT * FROM information_schema.udt_privileges p
        WHERE p.grantor IN (SELECT r.role_name FROM information_schema.enabled_roles r)
          OR p.grantee IN (SELECT r.role_name FROM information_schema.enabled_roles r)"),
    ("usage_privileges", "SELECT u.rolname AS grantor, 'PUBLIC' AS grantee, current_database() AS object_catalog,
          n.nspname AS object_schema, c.collname AS object_name, 'COLLATION' AS object_type,
          'USAGE' AS privilege_type, 'NO' AS is_grantable
        FROM pg_collation c JOIN pg_namespace n ON n.oid = c.collnamespace JOIN pg_roles u ON u.oid = c.collowner
        WHERE c.collencoding IN (-1, (SELECT d.encoding FROM pg_database d WHERE d.datname = current_database()))
        UNION ALL SELECT u.rolname, g.rolname, current_database(), n.nspname, o.name, o.kind, 'USAGE',
          CASE WHEN g.oid <> 0 AND pg_has_role(g.oid, o.owner, 'USAGE') OR x.is_grantable THEN 'YES' ELSE 'NO' END
        FROM (SELECT t.typname, t.typnamespace, t.typowner, 'DOMAIN', coalesce(t.typacl, acldefault('T', t.typowner))
            FROM pg_type t WHERE t.typtype = 'd'
          UNION ALL SELECT c.relname, c.relnamespace, c.relowner, 'SEQUENCE',
            coalesce(c.relacl, acldefault('r', c.relowner)) FROM pg_class c WHERE c.relkind = 'S')
          o(name, space, owner, kind, acl)
        CROSS JOIN LATERAL aclexplode(o.acl) x JOIN pg_namespace n ON n.oid = o.space
        JOIN pg_roles u ON u.oid = x.grantor
        JOIN (SELECT r.oid, r.rolname FROM pg_roles r UNION ALL SELECT 0, 'PUBLIC') g ON g.oid = x.grantee
        WHERE x.privilege_type = 'USAGE'
          AND (g.oid = 0 OR pg_has_role(u.oid, 'USAGE') OR pg_has_role(g.oid, 'USAGE'))"),
    ("role_usage_grants", "SELECT * FROM information_schema.usage_privileges p
        WHERE p.grantor IN (SELECT r.role_name FROM information_schema.enabled_roles r)
          OR p.grantee IN (SELECT r.role_name FROM information_schema.enabled_roles r)"),
];
