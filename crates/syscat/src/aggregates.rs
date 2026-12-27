//! The built-in rows of `pg_aggregate`, and the functions they name.

/// `aggfnoid`, `aggkind`, `aggnumdirectargs`, the functions from `aggtransfn`
/// to `aggmfinalfn`, `aggfinalextra`, `aggmfinalextra`, `aggfinalmodify`,
/// `aggmfinalmodify`, `aggsortop`, `aggtranstype`, `aggtransspace`,
/// `aggmtranstype`, `aggmtransspace`, `agginitval` and `aggminitval`, where
/// `~` is NULL.
pub const AGGREGATES: &str = "2050|n|0|515|0|515|0|0|0|0|0|f|f|r|r|1073|2277|0|0|0|~|~
2051|n|0|516|0|516|0|0|0|0|0|f|f|r|r|1072|2277|0|0|0|~|~
2100|n|0|2746|3389|2785|2786|2787|2746|3387|3389|f|f|r|r|0|2281|48|2281|48|~|~
2101|n|0|1963|1964|3324|0|0|1963|3571|1964|f|f|r|r|0|1016|0|1016|0|{0,0}|{0,0}
2102|n|0|1962|1964|3324|0|0|1962|3570|1964|f|f|r|r|0|1016|0|1016|0|{0,0}|{0,0}
2103|n|0|2858|1837|3337|2740|2741|2858|3548|1837|f|f|r|r|0|2281|128|2281|128|~|~
2104|n|0|208|1830|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2105|n|0|222|1830|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2106|n|0|1843|1844|3325|6324|6325|1843|3549|1844|f|f|r|r|0|2281|40|2281|40|~|~
2107|n|0|2746|3388|2785|2786|2787|2746|3387|3388|f|f|r|r|0|2281|48|2281|48|~|~
2108|n|0|1841|0|463|0|0|1963|3571|3572|f|f|r|r|0|20|0|1016|0|~|{0,0}
2109|n|0|1840|0|463|0|0|1962|3570|3572|f|f|r|r|0|20|0|1016|0|~|{0,0}
2110|n|0|204|0|204|0|0|0|0|0|f|f|r|r|0|700|0|0|0|~|~
2111|n|0|218|0|218|0|0|0|0|0|f|f|r|r|0|701|0|0|0|~|~
2112|n|0|894|0|894|0|0|894|895|0|f|f|r|r|0|790|0|790|0|~|~
2113|n|0|1843|6326|3325|6324|6325|1843|3549|6326|f|f|r|r|0|2281|40|2281|40|~|~
2114|n|0|2858|3178|3337|2740|2741|2858|3548|3178|f|f|r|r|0|2281|128|2281|128|~|~
2115|n|0|1236|0|1236|0|0|0|0|0|f|f|r|r|413|20|0|0|0|~|~
2116|n|0|768|0|768|0|0|0|0|0|f|f|r|r|521|23|0|0|0|~|~
2117|n|0|770|0|770|0|0|0|0|0|f|f|r|r|520|21|0|0|0|~|~
2118|n|0|1965|0|1965|0|0|0|0|0|f|f|r|r|610|26|0|0|0|~|~
2119|n|0|209|0|209|0|0|0|0|0|f|f|r|r|623|700|0|0|0|~|~
2120|n|0|223|0|223|0|0|0|0|0|f|f|r|r|674|701|0|0|0|~|~
2122|n|0|1138|0|1138|0|0|0|0|0|f|f|r|r|1097|1082|0|0|0|~|~
2123|n|0|1377|0|1377|0|0|0|0|0|f|f|r|r|1112|1083|0|0|0|~|~
2124|n|0|1379|0|1379|0|0|0|0|0|f|f|r|r|1554|1266|0|0|0|~|~
2125|n|0|898|0|898|0|0|0|0|0|f|f|r|r|903|790|0|0|0|~|~
2126|n|0|2036|0|2036|0|0|0|0|0|f|f|r|r|2064|1114|0|0|0|~|~
2127|n|0|1196|0|1196|0|0|0|0|0|f|f|r|r|1324|1184|0|0|0|~|~
2128|n|0|1198|0|1198|0|0|0|0|0|f|f|r|r|1334|1186|0|0|0|~|~
2129|n|0|458|0|458|0|0|0|0|0|f|f|r|r|666|25|0|0|0|~|~
2130|n|0|1767|0|1767|0|0|0|0|0|f|f|r|r|1756|1700|0|0|0|~|~
2131|n|0|1237|0|1237|0|0|0|0|0|f|f|r|r|412|20|0|0|0|~|~
2132|n|0|769|0|769|0|0|0|0|0|f|f|r|r|97|23|0|0|0|~|~
2133|n|0|771|0|771|0|0|0|0|0|f|f|r|r|95|21|0|0|0|~|~
2134|n|0|1966|0|1966|0|0|0|0|0|f|f|r|r|609|26|0|0|0|~|~
2135|n|0|211|0|211|0|0|0|0|0|f|f|r|r|622|700|0|0|0|~|~
2136|n|0|224|0|224|0|0|0|0|0|f|f|r|r|672|701|0|0|0|~|~
2138|n|0|1139|0|1139|0|0|0|0|0|f|f|r|r|1095|1082|0|0|0|~|~
2139|n|0|1378|0|1378|0|0|0|0|0|f|f|r|r|1110|1083|0|0|0|~|~
2140|n|0|1380|0|1380|0|0|0|0|0|f|f|r|r|1552|1266|0|0|0|~|~
2141|n|0|899|0|899|0|0|0|0|0|f|f|r|r|902|790|0|0|0|~|~
2142|n|0|2035|0|2035|0|0|0|0|0|f|f|r|r|2062|1114|0|0|0|~|~
2143|n|0|1195|0|1195|0|0|0|0|0|f|f|r|r|1322|1184|0|0|0|~|~
2144|n|0|1197|0|1197|0|0|0|0|0|f|f|r|r|1332|1186|0|0|0|~|~
2145|n|0|459|0|459|0|0|0|0|0|f|f|r|r|664|25|0|0|0|~|~
2146|n|0|1766|0|1766|0|0|0|0|0|f|f|r|r|1754|1700|0|0|0|~|~
2147|n|0|2804|0|463|0|0|2804|3547|0|f|f|r|r|0|20|0|20|0|0|0
2148|n|0|1836|1838|3341|3335|3336|1836|3569|1838|f|f|r|r|0|2281|128|2281|128|~|~
2149|n|0|1835|3391|3338|3339|3340|1835|3568|3391|f|f|r|r|0|2281|48|2281|48|~|~
2150|n|0|1834|3391|3338|3339|3340|1834|3567|3391|f|f|r|r|0|2281|48|2281|48|~|~
2151|n|0|208|1831|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2152|n|0|222|1831|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2153|n|0|1833|1838|3341|3335|3336|1833|3548|1838|f|f|r|r|0|2281|128|2281|128|~|~
2154|n|0|1836|1839|3341|3335|3336|1836|3569|1839|f|f|r|r|0|2281|128|2281|128|~|~
2155|n|0|1835|3393|3338|3339|3340|1835|3568|3393|f|f|r|r|0|2281|48|2281|48|~|~
2156|n|0|1834|3393|3338|3339|3340|1834|3567|3393|f|f|r|r|0|2281|48|2281|48|~|~
2157|n|0|208|1832|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2158|n|0|222|1832|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2159|n|0|1833|1839|3341|3335|3336|1833|3548|1839|f|f|r|r|0|2281|128|2281|128|~|~
2236|n|0|1892|0|1892|0|0|0|0|0|f|f|r|r|0|21|0|0|0|~|~
2237|n|0|1893|0|1893|0|0|0|0|0|f|f|r|r|0|21|0|0|0|~|~
2238|n|0|1898|0|1898|0|0|0|0|0|f|f|r|r|0|23|0|0|0|~|~
2239|n|0|1899|0|1899|0|0|0|0|0|f|f|r|r|0|23|0|0|0|~|~
2240|n|0|1904|0|1904|0|0|0|0|0|f|f|r|r|0|20|0|0|0|~|~
2241|n|0|1905|0|1905|0|0|0|0|0|f|f|r|r|0|20|0|0|0|~|~
2242|n|0|1673|0|1673|0|0|0|0|0|f|f|r|r|0|1560|0|0|0|~|~
2243|n|0|1674|0|1674|0|0|0|0|0|f|f|r|r|0|1560|0|0|0|~|~
2244|n|0|1063|0|1063|0|0|0|0|0|f|f|r|r|1060|1042|0|0|0|~|~
2245|n|0|1064|0|1064|0|0|0|0|0|f|f|r|r|1058|1042|0|0|0|~|~
2335|n|0|2333|2334|6293|6294|6295|0|0|0|t|f|r|r|0|2281|0|0|0|~|~
2517|n|0|2515|0|2515|0|0|3496|3497|3498|f|f|r|r|58|16|0|2281|16|~|~
2518|n|0|2516|0|2516|0|0|3496|3497|3499|f|f|r|r|59|16|0|2281|16|~|~
2519|n|0|2515|0|2515|0|0|3496|3497|3498|f|f|r|r|58|16|0|2281|16|~|~
2641|n|0|1836|1838|3341|3335|3336|1836|3569|1838|f|f|r|r|0|2281|128|2281|128|~|~
2642|n|0|1835|3391|3338|3339|3340|1835|3568|3391|f|f|r|r|0|2281|48|2281|48|~|~
2643|n|0|1834|3391|3338|3339|3340|1834|3567|3391|f|f|r|r|0|2281|48|2281|48|~|~
2644|n|0|208|1831|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2645|n|0|222|1831|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2646|n|0|1833|1838|3341|3335|3336|1833|3548|1838|f|f|r|r|0|2281|128|2281|128|~|~
2712|n|0|1836|1839|3341|3335|3336|1836|3569|1839|f|f|r|r|0|2281|128|2281|128|~|~
2713|n|0|1835|3393|3338|3339|3340|1835|3568|3393|f|f|r|r|0|2281|48|2281|48|~|~
2714|n|0|1834|3393|3338|3339|3340|1834|3567|3393|f|f|r|r|0|2281|48|2281|48|~|~
2715|n|0|208|1832|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2716|n|0|222|1832|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2717|n|0|1833|1839|3341|3335|3336|1833|3548|1839|f|f|r|r|0|2281|128|2281|128|~|~
2718|n|0|1836|2514|3341|3335|3336|1836|3569|2514|f|f|r|r|0|2281|128|2281|128|~|~
2719|n|0|1835|3390|3338|3339|3340|1835|3568|3390|f|f|r|r|0|2281|48|2281|48|~|~
2720|n|0|1834|3390|3338|3339|3340|1834|3567|3390|f|f|r|r|0|2281|48|2281|48|~|~
2721|n|0|208|2512|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2722|n|0|222|2512|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2723|n|0|1833|2514|3341|3335|3336|1833|3548|2514|f|f|r|r|0|2281|128|2281|128|~|~
2724|n|0|1836|2596|3341|3335|3336|1836|3569|2596|f|f|r|r|0|2281|128|2281|128|~|~
2725|n|0|1835|3392|3338|3339|3340|1835|3568|3392|f|f|r|r|0|2281|48|2281|48|~|~
2726|n|0|1834|3392|3338|3339|3340|1834|3567|3392|f|f|r|r|0|2281|48|2281|48|~|~
2727|n|0|208|2513|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2728|n|0|222|2513|276|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0}|~
2729|n|0|1833|2596|3341|3335|3336|1833|3548|2596|f|f|r|r|0|2281|128|2281|128|~|~
2797|n|0|2795|0|2795|0|0|0|0|0|f|f|r|r|2800|27|0|0|0|~|~
2798|n|0|2796|0|2796|0|0|0|0|0|f|f|r|r|2799|27|0|0|0|~|~
2803|n|0|1219|0|463|0|0|1219|3546|0|f|f|r|r|0|20|0|20|0|0|0
2818|n|0|2805|0|463|0|0|0|0|0|f|f|r|r|0|20|0|0|0|0|~
2819|n|0|2806|2807|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2820|n|0|2806|2808|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2821|n|0|2806|2809|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2822|n|0|2806|2810|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2823|n|0|2806|2811|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2824|n|0|2806|2812|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2825|n|0|2806|2813|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2826|n|0|2806|2814|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2827|n|0|2806|2815|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2828|n|0|2806|2816|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2829|n|0|2806|2817|3342|0|0|0|0|0|f|f|r|r|0|1022|0|0|0|{0,0,0,0,0,0}|~
2901|n|0|2900|0|0|0|0|0|0|0|f|f|r|r|0|142|0|0|0|~|~
3175|n|0|3173|3174|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
3197|n|0|3180|3196|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
3267|n|0|3265|3266|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
3270|n|0|3268|3269|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
3526|n|0|3525|0|3525|0|0|0|0|0|f|f|r|r|3519|3500|0|0|0|~|~
3527|n|0|3524|0|3524|0|0|0|0|0|f|f|r|r|3518|3500|0|0|0|~|~
3538|n|0|3535|3536|6299|6300|6301|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
3545|n|0|3543|3544|6299|6300|6301|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
3564|n|0|3562|0|3562|0|0|0|0|0|f|f|r|r|1205|869|0|0|0|~|~
3565|n|0|3563|0|3563|0|0|0|0|0|f|f|r|r|1203|869|0|0|0|~|~
3972|o|1|3970|3973|0|0|0|0|0|0|t|f|s|s|0|2281|0|0|0|~|~
3974|o|1|3970|3975|0|0|0|0|0|0|f|f|s|s|0|2281|0|0|0|~|~
3976|o|1|3970|3977|0|0|0|0|0|0|f|f|s|s|0|2281|0|0|0|~|~
3978|o|1|3970|3979|0|0|0|0|0|0|t|f|s|s|0|2281|0|0|0|~|~
3980|o|1|3970|3981|0|0|0|0|0|0|f|f|s|s|0|2281|0|0|0|~|~
3982|o|1|3970|3983|0|0|0|0|0|0|f|f|s|s|0|2281|0|0|0|~|~
3984|o|0|3970|3985|0|0|0|0|0|0|t|f|s|s|0|2281|0|0|0|~|~
3986|h|1|3971|3987|0|0|0|0|0|0|t|f|w|w|0|2281|0|0|0|~|~
3988|h|1|3971|3989|0|0|0|0|0|0|t|f|w|w|0|2281|0|0|0|~|~
3990|h|1|3971|3991|0|0|0|0|0|0|t|f|w|w|0|2281|0|0|0|~|~
3992|h|1|3971|3993|0|0|0|0|0|0|t|f|w|w|0|2281|0|0|0|~|~
4053|n|0|4051|4052|6296|6297|6298|0|0|0|t|f|r|r|0|2281|0|0|0|~|~
4189|n|0|4187|0|4187|0|0|0|0|0|f|f|r|r|3225|3220|0|0|0|~|~
4190|n|0|4188|0|4188|0|0|0|0|0|f|f|r|r|3224|3220|0|0|0|~|~
4301|n|0|4299|4300|0|0|0|0|0|0|t|f|r|r|0|2281|0|0|0|~|~
4389|n|0|4388|0|4388|0|0|0|0|0|f|f|r|r|0|4537|0|0|0|~|~
4450|n|0|4401|0|4401|0|0|0|0|0|f|f|r|r|0|3831|0|0|0|~|~
5099|n|0|5097|0|5097|0|0|0|0|0|f|f|r|r|5074|5069|0|0|0|~|~
5100|n|0|5098|0|5098|0|0|0|0|0|f|f|r|r|5073|5069|0|0|0|~|~
6164|n|0|1894|0|1894|0|0|0|0|0|f|f|r|r|0|21|0|0|0|~|~
6165|n|0|1900|0|1900|0|0|0|0|0|f|f|r|r|0|23|0|0|0|~|~
6166|n|0|1906|0|1906|0|0|0|0|0|f|f|r|r|0|20|0|0|0|~|~
6167|n|0|1675|0|1675|0|0|0|0|0|f|f|r|r|0|1560|0|0|0|~|~
6227|n|0|6225|6226|0|0|0|0|0|0|t|f|r|r|0|2281|0|0|0|~|~
6276|n|0|6275|3174|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
6280|n|0|6277|3196|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
6281|n|0|6278|3196|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
6282|n|0|6279|3196|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
6284|n|0|6283|3266|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
6288|n|0|6285|3269|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
6289|n|0|6286|3269|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
6290|n|0|6287|3269|0|0|0|0|0|0|f|f|r|r|0|2281|0|0|0|~|~
6291|n|0|6292|0|6292|0|0|0|0|0|f|f|r|r|0|2283|0|0|0|~|~";

/// Those of the functions that `pg_proc` has nowhere else, in the layout of
/// `metadata::PROCS`. The engine computes aggregates without them.
const SUPPORT: &str = "1063|bpchar_larger|1042 1042|1042|f|i|t|f|bpchar_larger
1064|bpchar_smaller|1042 1042|1042|f|i|t|f|bpchar_smaller
1377|time_larger|1083 1083|1083|f|i|t|f|time_larger
1378|time_smaller|1083 1083|1083|f|i|t|f|time_smaller
1379|timetz_larger|1266 1266|1266|f|i|t|f|timetz_larger
1380|timetz_smaller|1266 1266|1266|f|i|t|f|timetz_smaller
1833|numeric_accum|2281 1700|2281|f|i|f|f|numeric_accum
1834|int2_accum|2281 21|2281|f|i|f|f|int2_accum
1835|int4_accum|2281 23|2281|f|i|f|f|int4_accum
1836|int8_accum|2281 20|2281|f|i|f|f|int8_accum
1837|numeric_avg|2281|1700|f|i|f|f|numeric_avg
1838|numeric_var_samp|2281|1700|f|i|f|f|numeric_var_samp
1839|numeric_stddev_samp|2281|1700|f|i|f|f|numeric_stddev_samp
1843|interval_avg_accum|2281 1186|2281|f|i|f|f|interval_avg_accum
1844|interval_avg|2281|1186|f|i|f|f|interval_avg
1965|oidlarger|26 26|26|f|i|t|f|oidlarger
1966|oidsmaller|26 26|26|f|i|t|f|oidsmaller
2333|array_agg_transfn|2281 2776|2281|f|i|f|f|array_agg_transfn
2334|array_agg_finalfn|2281 2776|2277|f|i|f|f|array_agg_finalfn
2514|numeric_var_pop|2281|1700|f|i|f|f|numeric_var_pop
2596|numeric_stddev_pop|2281|1700|f|i|f|f|numeric_stddev_pop
2740|numeric_avg_serialize|2281|17|f|i|t|f|numeric_avg_serialize
2741|numeric_avg_deserialize|17 2281|2281|f|i|t|f|numeric_avg_deserialize
2746|int8_avg_accum|2281 20|2281|f|i|f|f|int8_avg_accum
2785|int8_avg_combine|2281 2281|2281|f|i|f|f|int8_avg_combine
2786|int8_avg_serialize|2281|17|f|i|t|f|int8_avg_serialize
2787|int8_avg_deserialize|17 2281|2281|f|i|t|f|int8_avg_deserialize
2795|tidlarger|27 27|27|f|i|t|f|tidlarger
2796|tidsmaller|27 27|27|f|i|t|f|tidsmaller
2805|int8inc_float8_float8|20 701 701|20|f|i|t|f|int8inc_float8_float8
2806|float8_regr_accum|1022 701 701|1022|f|i|t|f|float8_regr_accum
2807|float8_regr_sxx|1022|701|f|i|t|f|float8_regr_sxx
2808|float8_regr_syy|1022|701|f|i|t|f|float8_regr_syy
2809|float8_regr_sxy|1022|701|f|i|t|f|float8_regr_sxy
2810|float8_regr_avgx|1022|701|f|i|t|f|float8_regr_avgx
2811|float8_regr_avgy|1022|701|f|i|t|f|float8_regr_avgy
2812|float8_regr_r2|1022|701|f|i|t|f|float8_regr_r2
2813|float8_regr_slope|1022|701|f|i|t|f|float8_regr_slope
2814|float8_regr_intercept|1022|701|f|i|t|f|float8_regr_intercept
2815|float8_covar_pop|1022|701|f|i|t|f|float8_covar_pop
2816|float8_covar_samp|1022|701|f|i|t|f|float8_covar_samp
2817|float8_corr|1022|701|f|i|t|f|float8_corr
2858|numeric_avg_accum|2281 1700|2281|f|i|f|f|numeric_avg_accum
3173|json_agg_transfn|2281 2283|2281|f|s|f|f|json_agg_transfn
3174|json_agg_finalfn|2281|114|f|i|f|f|json_agg_finalfn
3178|numeric_sum|2281|1700|f|i|f|f|numeric_sum
3180|json_object_agg_transfn|2281 2276 2276|2281|f|s|f|f|json_object_agg_transfn
3196|json_object_agg_finalfn|2281|114|f|i|f|f|json_object_agg_finalfn
3265|jsonb_agg_transfn|2281 2283|2281|f|s|f|f|jsonb_agg_transfn
3266|jsonb_agg_finalfn|2281|3802|f|s|f|f|jsonb_agg_finalfn
3268|jsonb_object_agg_transfn|2281 2276 2276|2281|f|s|f|f|jsonb_object_agg_transfn
3269|jsonb_object_agg_finalfn|2281|3802|f|s|f|f|jsonb_object_agg_finalfn
3325|interval_avg_combine|2281 2281|2281|f|i|f|f|interval_avg_combine
3335|numeric_serialize|2281|17|f|i|t|f|numeric_serialize
3336|numeric_deserialize|17 2281|2281|f|i|t|f|numeric_deserialize
3337|numeric_avg_combine|2281 2281|2281|f|i|f|f|numeric_avg_combine
3338|numeric_poly_combine|2281 2281|2281|f|i|f|f|numeric_poly_combine
3339|numeric_poly_serialize|2281|17|f|i|t|f|numeric_poly_serialize
3340|numeric_poly_deserialize|17 2281|2281|f|i|t|f|numeric_poly_deserialize
3341|numeric_combine|2281 2281|2281|f|i|f|f|numeric_combine
3342|float8_regr_combine|1022 1022|1022|f|i|t|f|float8_regr_combine
3387|int8_avg_accum_inv|2281 20|2281|f|i|f|f|int8_avg_accum_inv
3388|numeric_poly_sum|2281|1700|f|i|f|f|numeric_poly_sum
3389|numeric_poly_avg|2281|1700|f|i|f|f|numeric_poly_avg
3390|numeric_poly_var_pop|2281|1700|f|i|f|f|numeric_poly_var_pop
3391|numeric_poly_var_samp|2281|1700|f|i|f|f|numeric_poly_var_samp
3392|numeric_poly_stddev_pop|2281|1700|f|i|f|f|numeric_poly_stddev_pop
3393|numeric_poly_stddev_samp|2281|1700|f|i|f|f|numeric_poly_stddev_samp
3496|bool_accum|2281 16|2281|f|i|f|f|bool_accum
3497|bool_accum_inv|2281 16|2281|f|i|f|f|bool_accum_inv
3498|bool_alltrue|2281|16|f|i|t|f|bool_alltrue
3499|bool_anytrue|2281|16|f|i|t|f|bool_anytrue
3524|enum_smaller|3500 3500|3500|f|i|t|f|enum_smaller
3525|enum_larger|3500 3500|3500|f|i|t|f|enum_larger
3535|string_agg_transfn|2281 25 25|2281|f|i|f|f|string_agg_transfn
3536|string_agg_finalfn|2281|25|f|i|f|f|string_agg_finalfn
3543|bytea_string_agg_transfn|2281 17 17|2281|f|i|f|f|bytea_string_agg_transfn
3544|bytea_string_agg_finalfn|2281|17|f|i|f|f|bytea_string_agg_finalfn
3548|numeric_accum_inv|2281 1700|2281|f|i|f|f|numeric_accum_inv
3549|interval_avg_accum_inv|2281 1186|2281|f|i|f|f|interval_avg_accum_inv
3562|network_larger|869 869|869|f|i|t|f|network_larger
3563|network_smaller|869 869|869|f|i|t|f|network_smaller
3567|int2_accum_inv|2281 21|2281|f|i|f|f|int2_accum_inv
3568|int4_accum_inv|2281 23|2281|f|i|f|f|int4_accum_inv
3569|int8_accum_inv|2281 20|2281|f|i|f|f|int8_accum_inv
3572|int2int4_sum|1016|20|f|i|t|f|int2int4_sum
3970|ordered_set_transition|2281 2276|2281|f|i|f|f|ordered_set_transition
3971|ordered_set_transition_multi|2281 2276|2281|f|i|f|f|ordered_set_transition_multi
3973|percentile_disc_final|2281 701 2283|2283|f|i|f|f|percentile_disc_final
3975|percentile_cont_float8_final|2281 701|701|f|i|f|f|percentile_cont_float8_final
3977|percentile_cont_interval_final|2281 701|1186|f|i|f|f|percentile_cont_interval_final
3979|percentile_disc_multi_final|2281 1022 2283|2277|f|i|f|f|percentile_disc_multi_final
3981|percentile_cont_float8_multi_final|2281 1022|1022|f|i|f|f|percentile_cont_float8_multi_final
3983|percentile_cont_interval_multi_final|2281 1022|1187|f|i|f|f|percentile_cont_interval_multi_final
3985|mode_final|2281 2283|2283|f|i|f|f|mode_final
3987|rank_final|2281 2276|20|f|i|f|f|hypothetical_rank_final
3989|percent_rank_final|2281 2276|701|f|i|f|f|hypothetical_percent_rank_final
3991|cume_dist_final|2281 2276|701|f|i|f|f|hypothetical_cume_dist_final
3993|dense_rank_final|2281 2276|20|f|i|f|f|hypothetical_dense_rank_final
4051|array_agg_array_transfn|2281 2277|2281|f|i|f|f|array_agg_array_transfn
4052|array_agg_array_finalfn|2281 2277|2277|f|i|f|f|array_agg_array_finalfn
4299|range_agg_transfn|2281 3831|2281|f|i|f|f|range_agg_transfn
4300|range_agg_finalfn|2281 3831|4537|f|i|f|f|range_agg_finalfn
4388|multirange_intersect_agg_transfn|4537 4537|4537|f|i|t|f|multirange_intersect_agg_transfn
4401|range_intersect_agg_transfn|3831 3831|3831|f|i|t|f|range_intersect_agg_transfn
6225|multirange_agg_transfn|2281 4537|2281|f|i|f|f|multirange_agg_transfn
6226|multirange_agg_finalfn|2281 4537|4537|f|i|f|f|range_agg_finalfn
6275|json_agg_strict_transfn|2281 2283|2281|f|s|f|f|json_agg_strict_transfn
6277|json_object_agg_strict_transfn|2281 2276 2276|2281|f|s|f|f|json_object_agg_strict_transfn
6278|json_object_agg_unique_transfn|2281 2276 2276|2281|f|s|f|f|json_object_agg_unique_transfn
6279|json_object_agg_unique_strict_transfn|2281 2276 2276|2281|f|s|f|f|json_object_agg_unique_strict_transfn
6283|jsonb_agg_strict_transfn|2281 2283|2281|f|s|f|f|jsonb_agg_strict_transfn
6285|jsonb_object_agg_strict_transfn|2281 2276 2276|2281|f|s|f|f|jsonb_object_agg_strict_transfn
6286|jsonb_object_agg_unique_transfn|2281 2276 2276|2281|f|s|f|f|jsonb_object_agg_unique_transfn
6287|jsonb_object_agg_unique_strict_transfn|2281 2276 2276|2281|f|s|f|f|jsonb_object_agg_unique_strict_transfn
6292|any_value_transfn|2283 2283|2283|f|i|t|f|any_value_transfn
6293|array_agg_combine|2281 2281|2281|f|i|f|f|array_agg_combine
6294|array_agg_serialize|2281|17|f|i|t|f|array_agg_serialize
6295|array_agg_deserialize|17 2281|2281|f|i|t|f|array_agg_deserialize
6296|array_agg_array_combine|2281 2281|2281|f|i|f|f|array_agg_array_combine
6297|array_agg_array_serialize|2281|17|f|i|t|f|array_agg_array_serialize
6298|array_agg_array_deserialize|17 2281|2281|f|i|t|f|array_agg_array_deserialize
6299|string_agg_combine|2281 2281|2281|f|i|f|f|string_agg_combine
6300|string_agg_serialize|2281|17|f|i|t|f|string_agg_serialize
6301|string_agg_deserialize|17 2281|2281|f|i|t|f|string_agg_deserialize
6324|interval_avg_serialize|2281|17|f|i|t|f|interval_avg_serialize
6325|interval_avg_deserialize|17 2281|2281|f|i|t|f|interval_avg_deserialize
6326|interval_sum|2281|1186|f|i|f|f|interval_sum";

/// The `pg_proc` lines.
pub fn procs() -> impl Iterator<Item = &'static str> { SUPPORT.lines() }
