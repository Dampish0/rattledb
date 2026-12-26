//! More of `pg_proc`: functions that the engine runs by name, without being
//! behind an operator, a cast or a type.

/// In the layout of `metadata::PROCS`.
const CALLED_1: &str = "376|string_to_array|25 25 25|1009|f|i|f|f|text_to_array_null
377|cash_cmp|790 790|23|f|i|t|f|cash_cmp
384|array_to_string|2277 25 25|25|f|s|f|f|array_to_text_null
394|string_to_array|25 25|1009|f|i|f|f|text_to_array
395|array_to_string|2277 25|25|f|s|t|f|array_to_text
598|abbrev|869|25|f|i|t|f|inet_abbrev
599|abbrev|650|25|f|i|t|f|cidr_abbrev
605|set_masklen|869 23|869|f|i|t|f|inet_set_masklen
635|set_masklen|650 23|650|f|i|t|f|cidr_set_masklen
683|network|869|650|f|i|t|f|network_network
696|netmask|869|869|f|i|t|f|network_netmask
697|masklen|869|23|f|i|t|f|network_masklen
698|broadcast|869|869|f|i|t|f|network_broadcast
699|host|869|25|f|i|t|f|network_host
711|family|869|23|f|i|t|f|network_family
720|octet_length|17|23|f|i|t|f|byteaoctetlen
721|get_byte|17 23|23|f|i|t|f|byteaGetByte
722|set_byte|17 23 23|17|f|i|t|f|byteaSetByte
723|get_bit|17 20|23|f|i|t|f|byteaGetBit
724|set_bit|17 20 23|17|f|i|t|f|byteaSetBit
745|current_user||19|f|s|t|f|current_user
746|session_user||19|f|s|t|f|session_user
747|array_dims|2277|25|f|i|t|f|array_dims
748|array_ndims|2277|23|f|i|t|f|array_ndims
749|overlay|17 17 23 23|17|f|i|t|f|byteaoverlay
752|overlay|17 17 23|17|f|i|t|f|byteaoverlay_no_len
810|pg_client_encoding||19|f|s|t|f|pg_client_encoding
878|translate|25 25 25|25|f|i|t|f|translate
898|cashlarger|790 790|790|f|i|t|f|cashlarger
899|cashsmaller|790 790|790|f|i|t|f|cashsmaller
935|cash_words|790|25|f|i|t|f|cash_words
975|area|603|701|f|i|t|f|box_area
976|width|603|701|f|i|t|f|box_width
977|height|603|701|f|i|t|f|box_height
979|area|602|701|f|i|t|f|path_area
981|diagonal|603|601|f|i|t|f|box_diagonal
992|slope|600 600|701|f|i|t|f|point_slope
993|lseg|600 600|601|f|i|t|f|lseg_construct
1177|jsonb_path_exists_tz|3802 4072 3802 16|16|f|s|t|f|jsonb_path_exists_tz
1179|jsonb_path_query_tz|3802 4072 3802 16|3802|f|s|t|t|jsonb_path_query_tz
1180|jsonb_path_query_array_tz|3802 4072 3802 16|3802|f|s|t|f|jsonb_path_query_array_tz
1191|generate_subscripts|2277 23 16|23|f|i|t|t|generate_subscripts
1192|generate_subscripts|2277 23|23|f|i|t|t|generate_subscripts_nodir
1193|array_fill|2283 1007|2277|f|i|f|f|array_fill
1264|pg_char_to_encoding|19|23|f|s|t|f|PG_char_to_encoding
1269|pg_column_size|2276|23|f|s|t|f|pg_column_size
1282|quote_ident|25|25|f|i|t|f|quote_ident
1283|quote_literal|25|25|f|i|t|f|quote_literal
1285|quote_literal|2283|25|f|s|t|f|select pg_catalog.quote_literal($1::pg_catalog.text)
1286|array_fill|2283 1007 1007|2277|f|i|f|f|array_fill_with_lower_bounds
1289|quote_nullable|25|25|f|i|f|f|quote_nullable
1290|quote_nullable|2283|25|f|s|f|f|select pg_catalog.quote_nullable($1::pg_catalog.text)
1345|cbrt|701|701|f|i|t|f|dcbrt
1362|hostmask|869|869|f|i|t|f|network_hostmask
1367|character_length|1042|23|f|i|t|f|bpcharlen
1369|character_length|25|23|f|i|t|f|textlen
1372|char_length|1042|23|f|i|t|f|bpcharlen
1374|octet_length|25|23|f|i|t|f|textoctetlen
1375|octet_length|1042|23|f|i|t|f|bpcharoctetlen
1381|char_length|25|23|f|i|t|f|textlen
1404|overlay|25 25 23 23|25|f|i|t|f|textoverlay
1405|overlay|25 25 23|25|f|i|t|f|textoverlay_no_len
1406|isvertical|600 600|16|f|i|t|f|point_vert
1407|ishorizontal|600 600|16|f|i|t|f|point_horiz
1408|isparallel|601 601|16|f|i|t|f|lseg_parallel
1409|isperp|601 601|16|f|i|t|f|lseg_perp
1410|isvertical|601|16|f|i|t|f|lseg_vertical
1411|ishorizontal|601|16|f|i|t|f|lseg_horizontal
1412|isparallel|628 628|16|f|i|t|f|line_parallel
1413|isperp|628 628|16|f|i|t|f|line_perp
1414|isvertical|628|16|f|i|t|f|line_vertical
1415|ishorizontal|628|16|f|i|t|f|line_horizontal
1421|box|600 600|603|f|i|t|f|points_box
1430|isclosed|602|16|f|i|t|f|path_isclosed
1431|isopen|602|16|f|i|t|f|path_isopen
1433|pclose|602|602|f|i|t|f|path_close
1434|popen|602|602|f|i|t|f|path_open
1440|point|701 701|600|f|i|t|f|construct_point
1468|area|718|701|f|i|t|f|circle_area
1469|diameter|718|701|f|i|t|f|circle_diameter
1470|radius|718|701|f|i|t|f|circle_radius
1473|circle|600 701|718|f|i|t|f|cr_circle
1475|polygon|23 718|604|f|i|t|f|circle_poly
1493|line|600 600|628|f|i|t|f|line_construct_pp
1542|center|603|600|f|i|t|f|box_center
1543|center|718|600|f|i|t|f|circle_center
1545|npoints|602|23|f|i|t|f|path_npoints
1556|npoints|604|23|f|i|t|f|poly_npoints
1573|pg_get_ruledef|26|25|f|s|t|f|pg_get_ruledef
1575|currval|2205|20|f|v|t|f|currval_oid
1598|random||701|f|v|t|f|drandom
1599|setseed|701|2278|f|v|t|f|setseed
1600|asin|701|701|f|i|t|f|dasin
1601|acos|701|701|f|i|t|f|dacos
1602|atan|701|701|f|i|t|f|datan
1603|atan2|701 701|701|f|i|t|f|datan2
1604|sin|701|701|f|i|t|f|dsin
1605|cos|701|701|f|i|t|f|dcos
1606|tan|701|701|f|i|t|f|dtan
1607|cot|701|701|f|i|t|f|dcot
1608|degrees|701|701|f|i|t|f|degrees
1609|radians|701|701|f|i|t|f|radians
1610|pi||701|f|i|t|f|dpi
1619|pg_typeof|2276|2206|f|s|f|f|pg_typeof
1620|ascii|25|23|f|i|t|f|ascii
1621|chr|23|25|f|i|t|f|chr
1640|pg_get_viewdef|25|25|f|s|t|f|pg_get_viewdef_name
1641|pg_get_viewdef|26|25|f|s|t|f|pg_get_viewdef
1665|pg_get_serial_sequence|25 25|25|f|s|t|f|pg_get_serial_sequence
1682|octet_length|1560|23|f|i|t|f|bitoctetlength
1714|convert_from|17 19|25|f|s|t|f|pg_convert_from
1717|convert_to|25 19|17|f|s|t|f|pg_convert_to
1810|bit_length|17|23|f|i|t|f|
1811|bit_length|25|23|f|i|t|f|
1812|bit_length|1560|23|f|i|t|f|
1813|convert|17 19 19|17|f|s|t|f|pg_convert
1928|pg_stat_get_numscans|26|20|f|s|t|f|pg_stat_get_numscans
1929|pg_stat_get_tuples_returned|26|20|f|s|t|f|pg_stat_get_tuples_returned
1930|pg_stat_get_tuples_fetched|26|20|f|s|t|f|pg_stat_get_tuples_fetched
1931|pg_stat_get_tuples_inserted|26|20|f|s|t|f|pg_stat_get_tuples_inserted
1932|pg_stat_get_tuples_updated|26|20|f|s|t|f|pg_stat_get_tuples_updated
1933|pg_stat_get_tuples_deleted|26|20|f|s|t|f|pg_stat_get_tuples_deleted
1946|encode|17 25|25|f|i|t|f|binary_encode
1947|decode|25 25|17|f|i|t|f|binary_decode
1972|pg_stat_get_tuples_hot_updated|26|20|f|s|t|f|pg_stat_get_tuples_hot_updated
2023|jsonb_path_query_first_tz|3802 4072 3802 16|3802|f|s|t|f|jsonb_path_query_first_tz
2030|jsonb_path_match_tz|3802 4072 3802 16|16|f|s|t|f|jsonb_path_match_tz
2082|pg_operator_is_visible|26|16|f|s|t|f|pg_operator_is_visible
2083|pg_opclass_is_visible|26|16|f|s|t|f|pg_opclass_is_visible
2089|to_hex|23|25|f|i|t|f|to_hex32
2090|to_hex|20|25|f|i|t|f|to_hex64
2091|array_lower|2277 23|23|f|i|t|f|array_lower
2092|array_upper|2277 23|23|f|i|t|f|array_upper
2093|pg_conversion_is_visible|26|16|f|s|t|f|pg_conversion_is_visible
2137|pg_stat_force_next_flush||2278|f|v|f|f|pg_stat_force_next_flush
2168|pg_database_size|19|20|f|v|t|f|pg_database_size_name
2176|array_length|2277 23|23|f|i|t|f|array_length
2181|has_sequence_privilege|19 25 25|16|f|s|t|f|has_sequence_privilege_name_name
2182|has_sequence_privilege|19 26 25|16|f|s|t|f|has_sequence_privilege_name_id
2183|has_sequence_privilege|26 25 25|16|f|s|t|f|has_sequence_privilege_id_name
2184|has_sequence_privilege|26 26 25|16|f|s|t|f|has_sequence_privilege_id_id
2185|has_sequence_privilege|25 25|16|f|s|t|f|has_sequence_privilege_name
2186|has_sequence_privilege|26 25|16|f|s|t|f|has_sequence_privilege_id
2230|pg_stat_clear_snapshot||2278|f|v|f|f|pg_stat_clear_snapshot
2236|bit_and|21|21|a|i|f|f|aggregate_dummy
2237|bit_or|21|21|a|i|f|f|aggregate_dummy
2238|bit_and|23|23|a|i|f|f|aggregate_dummy
2239|bit_or|23|23|a|i|f|f|aggregate_dummy
2240|bit_and|20|20|a|i|f|f|aggregate_dummy
2241|bit_or|20|20|a|i|f|f|aggregate_dummy
2242|bit_and|1560|1560|a|i|f|f|aggregate_dummy
2243|bit_or|1560|1560|a|i|f|f|aggregate_dummy
2256|has_function_privilege|19 25 25|16|f|s|t|f|has_function_privilege_name_name
2257|has_function_privilege|19 26 25|16|f|s|t|f|has_function_privilege_name_id
2258|has_function_privilege|26 25 25|16|f|s|t|f|has_function_privilege_id_name
2259|has_function_privilege|26 26 25|16|f|s|t|f|has_function_privilege_id_id
2260|has_function_privilege|25 25|16|f|s|t|f|has_function_privilege_name
2261|has_function_privilege|26 25|16|f|s|t|f|has_function_privilege_id
2262|has_language_privilege|19 25 25|16|f|s|t|f|has_language_privilege_name_name
2263|has_language_privilege|19 26 25|16|f|s|t|f|has_language_privilege_name_id
2264|has_language_privilege|26 25 25|16|f|s|t|f|has_language_privilege_id_name
2265|has_language_privilege|26 26 25|16|f|s|t|f|has_language_privilege_id_id
2266|has_language_privilege|25 25|16|f|s|t|f|has_language_privilege_name
2267|has_language_privilege|26 25|16|f|s|t|f|has_language_privilege_id
2274|pg_stat_reset||2278|f|v|f|f|pg_stat_reset
2289|pg_options_to_table|1009|2249|f|s|t|t|pg_options_to_table
2319|pg_encoding_max_length|23|23|f|i|t|f|pg_encoding_max_length_sql
2324|pg_database_size|26|20|f|v|t|f|pg_database_size_oid
2335|array_agg|2776|2277|a|i|f|f|aggregate_dummy
2390|has_tablespace_privilege|19 25 25|16|f|s|t|f|has_tablespace_privilege_name_name
2391|has_tablespace_privilege|19 26 25|16|f|s|t|f|has_tablespace_privilege_name_id
2392|has_tablespace_privilege|26 25 25|16|f|s|t|f|has_tablespace_privilege_id_name
2393|has_tablespace_privilege|26 26 25|16|f|s|t|f|has_tablespace_privilege_id_id
2394|has_tablespace_privilege|25 25|16|f|s|t|f|has_tablespace_privilege_name
2395|has_tablespace_privilege|26 25|16|f|s|t|f|has_tablespace_privilege_id
2462|sinh|701|701|f|i|t|f|dsinh
2463|cosh|701|701|f|i|t|f|dcosh
2464|tanh|701|701|f|i|t|f|dtanh
2465|asinh|701|701|f|i|t|f|dasinh
2466|acosh|701|701|f|i|t|f|dacosh
2467|atanh|701|701|f|i|t|f|datanh
2504|pg_get_ruledef|26 16|25|f|s|t|f|pg_get_ruledef_ext
2505|pg_get_viewdef|25 16|25|f|s|t|f|pg_get_viewdef_name_ext
2506|pg_get_viewdef|26 16|25|f|s|t|f|pg_get_viewdef_ext
2519|every|16|16|a|i|f|f|aggregate_dummy
2559|lastval||20|f|v|t|f|lastval
2561|pg_blocking_pids|23|1007|f|v|t|f|pg_blocking_pids
2626|pg_sleep|701|2278|f|v|t|f|pg_sleep
2705|pg_has_role|19 19 25|16|f|s|t|f|pg_has_role_name_name
2706|pg_has_role|19 26 25|16|f|s|t|f|pg_has_role_name_id
2707|pg_has_role|26 19 25|16|f|s|t|f|pg_has_role_id_name
2708|pg_has_role|26 26 25|16|f|s|t|f|pg_has_role_id_id
2709|pg_has_role|19 25|16|f|s|t|f|pg_has_role_name
2710|pg_has_role|26 25|16|f|s|t|f|pg_has_role_id
2731|asind|701|701|f|i|t|f|dasind
2732|acosd|701|701|f|i|t|f|dacosd
2733|atand|701|701|f|i|t|f|datand
2734|atan2d|701 701|701|f|i|t|f|datan2d
2735|sind|701|701|f|i|t|f|dsind
2736|cosd|701|701|f|i|t|f|dcosd
2737|tand|701|701|f|i|t|f|dtand
2738|cotd|701|701|f|i|t|f|dcotd
2781|pg_stat_get_last_vacuum_time|26|1184|f|s|t|f|pg_stat_get_last_vacuum_time
2782|pg_stat_get_last_autovacuum_time|26|1184|f|s|t|f|pg_stat_get_last_autovacuum_time
2783|pg_stat_get_last_analyze_time|26|1184|f|s|t|f|pg_stat_get_last_analyze_time
2784|pg_stat_get_last_autoanalyze_time|26|1184|f|s|t|f|pg_stat_get_last_autoanalyze_time
2818|regr_count|701 701|20|a|i|f|f|aggregate_dummy
2819|regr_sxx|701 701|701|a|i|f|f|aggregate_dummy
2820|regr_syy|701 701|701|a|i|f|f|aggregate_dummy
2821|regr_sxy|701 701|701|a|i|f|f|aggregate_dummy
2822|regr_avgx|701 701|701|a|i|f|f|aggregate_dummy
2823|regr_avgy|701 701|701|a|i|f|f|aggregate_dummy
2824|regr_r2|701 701|701|a|i|f|f|aggregate_dummy
2825|regr_slope|701 701|701|a|i|f|f|aggregate_dummy
2826|regr_intercept|701 701|701|a|i|f|f|aggregate_dummy
2827|covar_pop|701 701|701|a|i|f|f|aggregate_dummy
2828|covar_samp|701 701|701|a|i|f|f|aggregate_dummy
2829|corr|701 701|701|a|i|f|f|aggregate_dummy
2854|pg_my_temp_schema||26|f|s|t|f|pg_my_temp_schema
2878|pg_stat_get_live_tuples|26|20|f|s|t|f|pg_stat_get_live_tuples
2879|pg_stat_get_dead_tuples|26|20|f|s|t|f|pg_stat_get_dead_tuples
2922|text|142|25|f|i|t|f|xmltotext
3000|has_foreign_data_wrapper_privilege|19 25 25|16|f|s|t|f|has_foreign_data_wrapper_privilege_name_name
3001|has_foreign_data_wrapper_privilege|19 26 25|16|f|s|t|f|has_foreign_data_wrapper_privilege_name_id
3002|has_foreign_data_wrapper_privilege|26 25 25|16|f|s|t|f|has_foreign_data_wrapper_privilege_id_name
3003|has_foreign_data_wrapper_privilege|26 26 25|16|f|s|t|f|has_foreign_data_wrapper_privilege_id_id
3004|has_foreign_data_wrapper_privilege|25 25|16|f|s|t|f|has_foreign_data_wrapper_privilege_name
3005|has_foreign_data_wrapper_privilege|26 25|16|f|s|t|f|has_foreign_data_wrapper_privilege_id
3006|has_server_privilege|19 25 25|16|f|s|t|f|has_server_privilege_name_name
3007|has_server_privilege|19 26 25|16|f|s|t|f|has_server_privilege_name_id
3008|has_server_privilege|26 25 25|16|f|s|t|f|has_server_privilege_id_name
3009|has_server_privilege|26 26 25|16|f|s|t|f|has_server_privilege_id_id
3010|has_server_privilege|25 25|16|f|s|t|f|has_server_privilege_name
3011|has_server_privilege|26 25|16|f|s|t|f|has_server_privilege_id
3012|has_column_privilege|19 25 25 25|16|f|s|t|f|has_column_privilege_name_name_name
3013|has_column_privilege|19 25 21 25|16|f|s|t|f|has_column_privilege_name_name_attnum
3014|has_column_privilege|19 26 25 25|16|f|s|t|f|has_column_privilege_name_id_name
3015|has_column_privilege|19 26 21 25|16|f|s|t|f|has_column_privilege_name_id_attnum";

const CALLED_2: &str = "3016|has_column_privilege|26 25 25 25|16|f|s|t|f|has_column_privilege_id_name_name
3017|has_column_privilege|26 25 21 25|16|f|s|t|f|has_column_privilege_id_name_attnum
3018|has_column_privilege|26 26 25 25|16|f|s|t|f|has_column_privilege_id_id_name
3019|has_column_privilege|26 26 21 25|16|f|s|t|f|has_column_privilege_id_id_attnum
3020|has_column_privilege|25 25 25|16|f|s|t|f|has_column_privilege_name_name
3021|has_column_privilege|25 21 25|16|f|s|t|f|has_column_privilege_name_attnum
3022|has_column_privilege|26 25 25|16|f|s|t|f|has_column_privilege_id_name
3023|has_column_privilege|26 21 25|16|f|s|t|f|has_column_privilege_id_attnum
3024|has_any_column_privilege|19 25 25|16|f|s|t|f|has_any_column_privilege_name_name
3025|has_any_column_privilege|19 26 25|16|f|s|t|f|has_any_column_privilege_name_id
3026|has_any_column_privilege|26 25 25|16|f|s|t|f|has_any_column_privilege_id_name
3027|has_any_column_privilege|26 26 25|16|f|s|t|f|has_any_column_privilege_id_id
3028|has_any_column_privilege|25 25|16|f|s|t|f|has_any_column_privilege_name
3029|has_any_column_privilege|26 25|16|f|s|t|f|has_any_column_privilege_id
3030|overlay|1560 1560 23 23|1560|f|i|t|f|bitoverlay
3031|overlay|1560 1560 23|1560|f|i|t|f|bitoverlay_no_len
3032|get_bit|1560 23|23|f|i|t|f|bitgetbit
3033|set_bit|1560 23 23|1560|f|i|t|f|bitsetbit
3054|pg_stat_get_vacuum_count|26|20|f|s|t|f|pg_stat_get_vacuum_count
3055|pg_stat_get_autovacuum_count|26|20|f|s|t|f|pg_stat_get_autovacuum_count
3056|pg_stat_get_analyze_count|26|20|f|s|t|f|pg_stat_get_analyze_count
3057|pg_stat_get_autoanalyze_count|26|20|f|s|t|f|pg_stat_get_autoanalyze_count
3100|row_number||20|w|i|f|f|window_row_number
3101|rank||20|w|i|f|f|window_rank
3102|dense_rank||20|w|i|f|f|window_dense_rank
3103|percent_rank||701|w|i|f|f|window_percent_rank
3104|cume_dist||701|w|i|f|f|window_cume_dist
3105|ntile|23|23|w|i|t|f|window_ntile
3106|lag|2283|2283|w|i|t|f|window_lag
3107|lag|2283 23|2283|w|i|t|f|window_lag_with_offset
3108|lag|5077 23 5077|5077|w|i|t|f|window_lag_with_offset_and_default
3109|lead|2283|2283|w|i|t|f|window_lead
3110|lead|2283 23|2283|w|i|t|f|window_lead_with_offset
3111|lead|5077 23 5077|5077|w|i|t|f|window_lead_with_offset_and_default
3112|first_value|2283|2283|w|i|t|f|window_first_value
3113|last_value|2283|2283|w|i|t|f|window_last_value
3114|nth_value|2283 23|2283|w|i|t|f|window_nth_value
3138|has_type_privilege|19 25 25|16|f|s|t|f|has_type_privilege_name_name
3139|has_type_privilege|19 26 25|16|f|s|t|f|has_type_privilege_name_id
3140|has_type_privilege|26 25 25|16|f|s|t|f|has_type_privilege_id_name
3141|has_type_privilege|26 26 25|16|f|s|t|f|has_type_privilege_id_id
3142|has_type_privilege|25 25|16|f|s|t|f|has_type_privilege_name
3143|has_type_privilege|26 25|16|f|s|t|f|has_type_privilege_id
3159|pg_get_viewdef|26 23|25|f|s|t|f|pg_get_viewdef_wrap
3162|pg_collation_for|2276|25|f|s|f|f|pg_collation_for
3167|array_remove|5078 5077|5078|f|i|f|f|array_remove
3168|array_replace|5078 5077 5077|5078|f|i|f|f|array_replace
3177|pg_stat_get_mod_since_analyze|26|20|f|s|t|f|pg_stat_get_mod_since_analyze
3179|cardinality|2277|23|f|i|t|f|array_cardinality
3209|jsonb_populate_record|2283 3802|2283|f|s|f|f|jsonb_populate_record
3261|json_strip_nulls|114|114|f|i|t|f|json_strip_nulls
3277|array_position|5078 5077|23|f|i|f|f|array_position
3278|array_position|5078 5077 23|23|f|i|f|f|array_position_start
3279|array_positions|5078 5077|1007|f|i|f|f|array_positions
3298|row_security_active|26|16|f|s|t|f|row_security_active
3299|row_security_active|25|16|f|s|t|f|row_security_active_name
3319|ts_filter|3614 1002|3614|f|i|t|f|tsvector_filter
3320|setweight|3614 18 1009|3614|f|i|t|f|tsvector_setweight_by_filter
3321|ts_delete|3614 25|3614|f|i|t|f|tsvector_delete_str
3323|ts_delete|3614 1009|3614|f|i|t|f|tsvector_delete_arr
3326|tsvector_to_array|3614|1009|f|i|t|f|tsvector_to_array
3327|array_to_tsvector|1009|3614|f|i|t|f|array_to_tsvector
3352|pg_get_partkeydef|26|25|f|s|t|f|pg_get_partkeydef
3403|pg_statistics_obj_is_visible|26|16|f|s|t|f|pg_statistics_obj_is_visible
3408|pg_get_partition_constraintdef|26|25|f|s|t|f|pg_get_partition_constraintdef
3415|pg_get_statisticsobjdef|26|25|f|s|t|f|pg_get_statisticsobjdef
3419|sha224|17|17|f|i|t|f|sha224_bytea
3420|sha256|17|17|f|i|t|f|sha256_bytea
3421|sha384|17|17|f|i|t|f|sha384_bytea
3422|sha512|17|17|f|i|t|f|sha512_bytea
3424|pg_partition_root|2205|2205|f|i|t|f|pg_partition_root
3425|pg_partition_ancestors|2205|2205|f|v|t|t|pg_partition_ancestors
3432|gen_random_uuid||2950|f|v|t|f|gen_random_uuid
3476|to_regoperator|25|2204|f|s|t|f|to_regoperator
3479|to_regprocedure|25|2202|f|s|t|f|to_regprocedure
3492|to_regoper|25|2203|f|s|t|f|to_regoper
3494|to_regproc|25|24|f|s|t|f|to_regproc
3528|enum_first|3500|3500|f|s|f|f|enum_first
3529|enum_last|3500|3500|f|s|f|f|enum_last
3530|enum_range|3500 3500|2277|f|s|f|f|enum_range_bounds
3531|enum_range|3500|2277|f|s|f|f|enum_range_all
3539|format|25 2276|25|f|s|f|f|text_format
3540|format|25|25|f|s|f|f|text_format_nv
3623|strip|3614|3614|f|i|t|f|tsvector_strip
3624|setweight|3614 18|3614|f|i|t|f|tsvector_setweight
3672|numnode|3615|23|f|i|t|f|tsquery_numnode
3673|querytree|3615|25|f|i|t|f|tsquerytree
3684|ts_rewrite|3615 3615 3615|3615|f|i|t|f|tsquery_rewrite
3685|ts_rewrite|3615 25|3615|f|v|t|f|tsquery_rewrite_query
3703|ts_rank|1021 3614 3615 23|700|f|i|t|f|ts_rank_wttf
3704|ts_rank|1021 3614 3615|700|f|i|t|f|ts_rank_wtt
3705|ts_rank|3614 3615 23|700|f|i|t|f|ts_rank_ttf
3706|ts_rank|3614 3615|700|f|i|t|f|ts_rank_tt
3707|ts_rank_cd|1021 3614 3615 23|700|f|i|t|f|ts_rankcd_wttf
3708|ts_rank_cd|1021 3614 3615|700|f|i|t|f|ts_rankcd_wtt
3709|ts_rank_cd|3614 3615 23|700|f|i|t|f|ts_rankcd_ttf
3710|ts_rank_cd|3614 3615|700|f|i|t|f|ts_rankcd_tt
3723|ts_lexize|3769 25|1009|f|i|t|f|ts_lexize
3743|ts_headline|3734 25 3615 25|25|f|i|t|f|ts_headline_byid_opt
3744|ts_headline|3734 25 3615|25|f|i|t|f|ts_headline_byid
3745|to_tsvector|3734 25|3614|f|i|t|f|to_tsvector_byid
3746|to_tsquery|3734 25|3615|f|i|t|f|to_tsquery_byid
3747|plainto_tsquery|3734 25|3615|f|i|t|f|plainto_tsquery_byid
3749|to_tsvector|25|3614|f|s|t|f|to_tsvector
3750|to_tsquery|25|3615|f|s|t|f|to_tsquery
3751|plainto_tsquery|25|3615|f|s|t|f|plainto_tsquery
3754|ts_headline|25 3615 25|25|f|s|t|f|ts_headline_opt
3755|ts_headline|25 3615|25|f|s|t|f|ts_headline
3756|pg_ts_parser_is_visible|26|16|f|s|t|f|pg_ts_parser_is_visible
3757|pg_ts_dict_is_visible|26|16|f|s|t|f|pg_ts_dict_is_visible
3758|pg_ts_config_is_visible|26|16|f|s|t|f|pg_ts_config_is_visible
3759|get_current_ts_config||3734|f|s|t|f|get_current_ts_config
3768|pg_ts_template_is_visible|26|16|f|s|t|f|pg_ts_template_is_visible
3775|pg_stat_reset_shared|25|2278|f|v|f|f|pg_stat_reset_shared
3776|pg_stat_reset_single_table_counters|26|2278|f|v|t|f|pg_stat_reset_single_table_counters
3778|pg_tablespace_location|26|25|f|s|t|f|pg_tablespace_location
3815|pg_collation_is_visible|26|16|f|s|t|f|pg_collation_is_visible
3829|pg_opfamily_is_visible|26|16|f|s|t|f|pg_opfamily_is_visible
3840|int4range|23 23|3904|f|i|f|f|range_constructor2
3841|int4range|23 23 25|3904|f|i|f|f|range_constructor3
3844|numrange|1700 1700|3906|f|i|f|f|range_constructor2
3845|numrange|1700 1700 25|3906|f|i|f|f|range_constructor3
3850|isempty|3831|16|f|i|t|f|range_empty
3851|lower_inc|3831|16|f|i|t|f|range_lower_inc
3852|upper_inc|3831|16|f|i|t|f|range_upper_inc
3853|lower_inf|3831|16|f|i|t|f|range_lower_inf
3854|upper_inf|3831|16|f|i|t|f|range_upper_inf
3933|tsrange|1114 1114|3908|f|i|f|f|range_constructor2
3934|tsrange|1114 1114 25|3908|f|i|f|f|range_constructor3
3937|tstzrange|1184 1184|3910|f|i|f|f|range_constructor2
3938|tstzrange|1184 1184 25|3910|f|i|f|f|range_constructor3
3941|daterange|1082 1082|3912|f|i|f|f|range_constructor2
3942|daterange|1082 1082 25|3912|f|i|f|f|range_constructor3
3943|acldefault|18 26|1034|f|i|t|f|acldefault_sql
3945|int8range|20 20|3926|f|i|f|f|range_constructor2
3946|int8range|20 20 25|3926|f|i|f|f|range_constructor3
3952|brin_summarize_new_values|2205|23|f|v|t|f|brin_summarize_new_values
3972|percentile_disc|701 2283|2283|a|i|f|f|aggregate_dummy
3974|percentile_cont|701 701|701|a|i|f|f|aggregate_dummy
3976|percentile_cont|701 1186|1186|a|i|f|f|aggregate_dummy
3978|percentile_disc|1022 2283|2277|a|i|f|f|aggregate_dummy
3980|percentile_cont|1022 701|1022|a|i|f|f|aggregate_dummy
3982|percentile_cont|1022 1186|1187|a|i|f|f|aggregate_dummy
3984|mode|2283|2283|a|i|f|f|aggregate_dummy
3986|rank|2276|20|a|i|f|f|aggregate_dummy
3988|percent_rank|2276|701|a|i|f|f|aggregate_dummy
3990|cume_dist|2276|701|a|i|f|f|aggregate_dummy
3992|dense_rank|2276|20|a|i|f|f|aggregate_dummy
3999|brin_summarize_range|2205 20|23|f|v|t|f|brin_summarize_range
4014|brin_desummarize_range|2205 20|2278|f|v|t|f|brin_desummarize_range
4053|array_agg|2277|2277|a|i|f|f|aggregate_dummy
4057|range_merge|3831 3831|3831|f|i|t|f|range_merge
4063|inet_merge|869 869|650|f|i|t|f|inet_merge
4067|bound_box|603 603|603|f|i|t|f|boxes_bound_box
4071|inet_same_family|869 869|16|f|i|t|f|inet_same_family
4093|to_regrole|25|4096|f|s|t|f|to_regrole
4125|macaddr8_set7bit|774|774|f|i|t|f|macaddr8_set7bit
4195|to_regcollation|25|4191|f|s|t|f|to_regcollation
4201|ts_headline|3734 3802 3615 25|3802|f|i|t|f|ts_headline_jsonb_byid_opt
4202|ts_headline|3734 3802 3615|3802|f|i|t|f|ts_headline_jsonb_byid
4203|ts_headline|3802 3615 25|3802|f|s|t|f|ts_headline_jsonb_opt
4204|ts_headline|3802 3615|3802|f|s|t|f|ts_headline_jsonb
4205|ts_headline|3734 114 3615 25|114|f|i|t|f|ts_headline_json_byid_opt
4206|ts_headline|3734 114 3615|114|f|i|t|f|ts_headline_json_byid
4207|ts_headline|114 3615 25|114|f|s|t|f|ts_headline_json_opt
4208|ts_headline|114 3615|114|f|s|t|f|ts_headline_json
4209|to_tsvector|3802|3614|f|s|t|f|jsonb_string_to_tsvector
4210|to_tsvector|114|3614|f|s|t|f|json_string_to_tsvector
4211|to_tsvector|3734 3802|3614|f|i|t|f|jsonb_string_to_tsvector_byid
4212|to_tsvector|3734 114|3614|f|i|t|f|json_string_to_tsvector_byid
4213|jsonb_to_tsvector|3802 3802|3614|f|s|t|f|jsonb_to_tsvector
4214|jsonb_to_tsvector|3734 3802 3802|3614|f|i|t|f|jsonb_to_tsvector_byid
4215|json_to_tsvector|114 3802|3614|f|s|t|f|json_to_tsvector
4216|json_to_tsvector|3734 114 3802|3614|f|i|t|f|json_to_tsvector_byid
4228|range_merge|4537|3831|f|i|t|f|range_merge_from_multirange
4237|isempty|4537|16|f|i|t|f|multirange_empty
4238|lower_inc|4537|16|f|i|t|f|multirange_lower_inc
4239|upper_inc|4537|16|f|i|t|f|multirange_upper_inc
4240|lower_inf|4537|16|f|i|t|f|multirange_lower_inf
4241|upper_inf|4537|16|f|i|t|f|multirange_upper_inf
4280|int4multirange||4451|f|i|t|f|multirange_constructor0
4283|nummultirange||4532|f|i|t|f|multirange_constructor0
4286|tsmultirange||4533|f|i|t|f|multirange_constructor0
4289|tstzmultirange||4534|f|i|t|f|multirange_constructor0
4292|datemultirange||4535|f|i|t|f|multirange_constructor0
4295|int8multirange||4536|f|i|t|f|multirange_constructor0
4298|multirange|3831|4537|f|i|t|f|multirange_constructor1
4301|range_agg|3831|4537|a|i|f|f|aggregate_dummy
4389|range_intersect_agg|4537|4537|a|i|f|f|aggregate_dummy
4450|range_intersect_agg|3831|3831|a|i|f|f|aggregate_dummy
4566|pg_event_trigger_table_rewrite_oid||26|f|s|t|f|pg_event_trigger_table_rewrite_oid
4567|pg_event_trigger_table_rewrite_reason||23|f|s|t|f|pg_event_trigger_table_rewrite_reason
5001|phraseto_tsquery|25|3615|f|s|t|f|phraseto_tsquery
5004|tsquery_phrase|3615 3615 23|3615|f|i|t|f|tsquery_phrase_distance
5006|phraseto_tsquery|3734 25|3615|f|i|t|f|phraseto_tsquery_byid
5007|websearch_to_tsquery|3734 25|3615|f|i|t|f|websearch_to_tsquery_byid
5009|websearch_to_tsquery|25|3615|f|s|t|f|websearch_to_tsquery
5053|pg_stat_get_ins_since_vacuum|26|20|f|s|t|f|pg_stat_get_ins_since_vacuum
6121|pg_relation_is_publishable|2205|16|f|s|t|f|pg_relation_is_publishable
6160|string_to_table|25 25|25|f|i|f|t|text_to_table
6161|string_to_table|25 25 25|25|f|i|f|t|text_to_table_null
6162|bit_count|1560|20|f|i|t|f|bit_bit_count
6163|bit_count|17|20|f|i|t|f|bytea_bit_count
6164|bit_xor|21|21|a|i|f|f|aggregate_dummy
6165|bit_xor|23|23|a|i|f|f|aggregate_dummy
6166|bit_xor|20|20|a|i|f|f|aggregate_dummy
6167|bit_xor|1560|1560|a|i|f|f|aggregate_dummy
6172|trim_array|2277 23|2277|f|i|t|f|trim_array
6173|pg_get_statisticsobjdef_expressions|26|1009|f|s|t|f|pg_get_statisticsobjdef_expressions
6174|pg_get_statisticsobjdef_columns|26|25|f|s|t|f|pg_get_statisticsobjdef_columns
6198|unistr|25|25|f|i|t|f|unistr
6205|has_parameter_privilege|19 25 25|16|f|s|t|f|has_parameter_privilege_name_name
6206|has_parameter_privilege|26 25 25|16|f|s|t|f|has_parameter_privilege_id_name
6207|has_parameter_privilege|25 25|16|f|s|t|f|has_parameter_privilege_name
6212|random_normal|701 701|701|f|v|t|f|drandom_normal
6217|pg_stat_get_tuples_newpage_updated|26|20|f|s|t|f|pg_stat_get_tuples_newpage_updated
6219|erf|701|701|f|i|t|f|derf
6220|erfc|701|701|f|i|t|f|derfc
6227|range_agg|4537|4537|a|i|f|f|aggregate_dummy
6276|json_agg_strict|2283|114|a|s|f|f|aggregate_dummy
6280|json_object_agg_strict|2276 2276|114|a|s|f|f|aggregate_dummy
6281|json_object_agg_unique|2276 2276|114|a|s|f|f|aggregate_dummy
6282|json_object_agg_unique_strict|2276 2276|114|a|s|f|f|aggregate_dummy
6284|jsonb_agg_strict|2283|3802|a|s|f|f|aggregate_dummy
6288|jsonb_object_agg_strict|2276 2276|3802|a|i|f|f|aggregate_dummy
6289|jsonb_object_agg_unique|2276 2276|3802|a|i|f|f|aggregate_dummy
6290|jsonb_object_agg_unique_strict|2276 2276|3802|a|i|f|f|aggregate_dummy
6291|any_value|2283|2283|a|i|f|f|aggregate_dummy
6310|pg_stat_get_lastscan|26|1184|f|s|t|f|pg_stat_get_lastscan
6317|to_regtypemod|25|23|f|s|t|f|to_regtypemod
6330|to_bin|23|25|f|i|t|f|to_bin32
6331|to_bin|20|25|f|i|t|f|to_bin64
6332|to_oct|23|25|f|i|t|f|to_oct32
6333|to_oct|20|25|f|i|t|f|to_oct64
6339|random|23 23|23|f|v|t|f|int4random
6340|random|20 20|20|f|v|t|f|int8random
6341|random|1700 1700|1700|f|v|t|f|numeric_random
6342|uuid_extract_timestamp|2950|1184|f|i|t|f|uuid_extract_timestamp
6343|uuid_extract_version|2950|21|f|i|t|f|uuid_extract_version
274|timeofday||25|f|v|t|f|timeofday
315|pg_jit_available||16|f|v|t|f|pg_jit_available
636|pg_indexam_has_property|26 25|16|f|s|t|f|pg_indexam_has_property
637|pg_index_has_property|2205 25|16|f|s|t|f|pg_index_has_property
638|pg_index_column_has_property|2205 23 25|16|f|s|t|f|pg_index_column_has_property
710|getpgusername||19|f|s|t|f|current_user
817|current_query||25|f|v|f|f|current_query
1039|getdatabaseencoding||19|f|s|t|f|getdatabaseencoding
1349|oidvectortypes|30|25|f|s|t|f|oidvectortypes
1371|pg_lock_status||2249|f|v|t|t|pg_lock_status
1623|similar_escape|25 25|25|f|i|f|f|similar_escape
1686|pg_get_keywords||2249|f|s|t|t|pg_get_keywords
1845|to_ascii|25|25|f|i|t|f|to_ascii_default
1846|to_ascii|25 23|25|f|i|t|f|to_ascii_enc
1847|to_ascii|25 19|25|f|i|t|f|to_ascii_encname
1986|similar_to_escape|25 25|25|f|i|t|f|similar_to_escape_2
1987|similar_to_escape|25|25|f|i|t|f|similar_to_escape_1
2121|pg_column_compression|2276|25|f|s|t|f|pg_column_compression
2196|inet_client_addr||869|f|s|f|f|inet_client_addr
2197|inet_client_port||23|f|s|f|f|inet_client_port
2198|inet_server_addr||869|f|s|f|f|inet_server_addr
2322|pg_tablespace_size|26|20|f|v|t|f|pg_tablespace_size_oid
2323|pg_tablespace_size|19|20|f|v|t|f|pg_tablespace_size_name
2510|pg_prepared_statement||2249|f|s|t|t|pg_prepared_statement
2511|pg_cursor||2249|f|s|t|t|pg_cursor
2599|pg_timezone_abbrevs||2249|f|s|t|t|pg_timezone_abbrevs
2855|pg_is_other_temp_schema|26|16|f|s|t|f|pg_is_other_temp_schema
2856|pg_timezone_names||2249|f|s|t|t|pg_timezone_names
2999|pg_relation_filenode|2205|26|f|s|t|f|pg_relation_filenode
3034|pg_relation_filepath|2205|25|f|s|t|f|pg_relation_filepath
3078|pg_sequence_parameters|26|2249|f|s|t|f|pg_sequence_parameters
3082|pg_available_extensions||2249|f|s|t|t|pg_available_extensions
3083|pg_available_extension_versions||2249|f|s|t|t|pg_available_extension_versions
3334|pg_size_bytes|25|20|f|i|t|f|pg_size_bytes
3448|pg_collation_actual_version|26|25|f|v|t|f|pg_collation_actual_version
6249|pg_database_collation_actual_version|26|25|f|v|t|f|pg_database_collation_actual_version
3537|pg_describe_object|26 26 23|25|f|s|t|f|pg_describe_object
3808|pg_get_function_arg_default|26 23|25|f|s|t|f|pg_get_function_arg_default
3839|pg_identify_object|26 26 23|2249|f|s|t|f|pg_identify_object
3809|pg_export_snapshot||25|f|v|t|f|
3935|pg_sleep_for|1186|2278|f|v|t|f|
3936|pg_sleep_until|1184|2278|f|v|t|f|
3939|mxid_age|28|23|f|s|t|f|mxid_age
4032|pg_sequence_last_value|2205|20|f|v|t|f|pg_sequence_last_value
4350|normalize|25 25|25|f|i|t|f|unicode_normalize_func
4351|is_normalized|25 25|16|f|i|t|f|unicode_is_normalized
4549|unicode_version||25|f|i|t|f|unicode_version
6099|icu_unicode_version||25|f|i|t|f|icu_unicode_version
6105|unicode_assigned|25|16|f|i|t|f|unicode_assigned
6120|pg_get_replica_identity_index|2205|2205|f|s|t|f|pg_get_replica_identity_index
6213|pg_split_walfile_name|25|2249|f|s|t|f|pg_split_walfile_name
6215|array_shuffle|2277|2277|f|v|t|f|array_shuffle
6216|array_sample|2277 23|2277|f|v|t|f|array_sample
6240|pg_settings_get_flags|25|1009|f|s|t|f|pg_settings_get_flags
6311|system_user||25|f|s|t|f|system_user
6315|pg_basetype|2206|2206|f|s|t|f|pg_basetype";

/// The `pg_proc` lines.
pub fn procs() -> impl Iterator<Item = &'static str> { CALLED_1.lines().chain(CALLED_2.lines()) }

#[cfg(test)]
mod tests {
    #[test]
    fn no_function_is_listed_twice() {
        let mut seen = std::collections::BTreeSet::new();
        for line in crate::metadata::PROCS.lines().chain(crate::builtin_objects::procs()) {
            let oid = line.split('|').next().unwrap_or("");
            assert!(seen.insert(oid), "{}", line);
        }
        let mut named = std::collections::BTreeSet::new();
        for line in crate::argnames::ARGUMENTS.lines() {
            assert!(named.insert(line.split('|').next().unwrap_or("")), "{}", line);
        }
    }
}
