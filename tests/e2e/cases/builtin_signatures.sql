-- Arguments and results of built-in functions, as \df shows them.
select oid, proname, pg_get_function_arguments(oid), pg_get_function_identity_arguments(oid), pg_get_function_result(oid) from pg_proc where proname in ('make_interval', 'jsonb_set_lax', 'jsonb_path_query', 'json_populate_record', 'aclexplode', 'pg_input_error_info', 'generate_series', 'concat_ws', 'json_extract_path', 'count', 'pg_terminate_backend', 'pg_stat_file', 'pg_ls_dir', 'parse_ident', 'now', 'unnest', 'lower', 'json_each', 'percentile_cont', 'percentile_disc', 'mode', 'rank', 'normalize', 'is_normalized', 'format', 'array_length', 'has_table_privilege', 'daterange', 'width_bucket') order by oid;
select oid, proname, provariadic, pronargs, pronargdefaults, proargnames, proargmodes, proallargtypes from pg_proc where proname in ('concat', 'format', 'num_nulls', 'rank', 'json_extract_path', 'jsonb_path_query', 'make_interval') order by oid;
select pg_get_function_arguments(1), pg_get_function_result(1), pg_get_function_identity_arguments(1);

select 'array_length'::regproc, 'cardinality(anyarray)'::regprocedure, 'date_part'::regproc;
select 'array_length'::regproc, 'cardinality(anyarray)'::regprocedure, 'rank("any")'::regprocedure::oid;
select 'date_part(text,date)'::regprocedure, 'array_length(anyarray,integer)'::regprocedure::oid, 'daterange(date,date,text)'::regprocedure::oid;
select prolang, prosrc from pg_proc where oid in (1192, 2467, 3059, 5009) order by oid;
select aggfnoid::oid, aggfnoid::text, aggkind, aggnumdirectargs, aggtransfn, aggfinalfn, aggcombinefn, aggserialfn, aggdeserialfn, aggmtransfn, aggminvtransfn, aggmfinalfn, aggfinalextra, aggmfinalextra, aggfinalmodify, aggmfinalmodify, aggsortop, aggtranstype::regtype, aggtransspace, aggmtranstype::regtype, aggmtransspace, agginitval, aggminitval from pg_aggregate where aggfnoid::oid < 16384 order by 1;
select count(*), count(distinct oid) from pg_proc where prokind = 'a' and oid < 16384;
