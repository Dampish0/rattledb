//! The small functions with which clients and administrators look at the server and the
//! session: sizes, keywords, properties of indexes, facts of a sequence, normalized text.
//! What an object is called belongs to `object_names`.
//!
//! PostgreSQL has functions here that depend on what this server doesn't have. A column's
//! compression and the versions of collations and of ICU are NULL, and there is no JIT.
use super::*;
use builtins::normalize;
use types::Value;

type Res<T> = Result<T,SqlError>;

fn refused(code: &'static str, message: String) -> SqlError { SqlError::new(code,message) }

/// The functions here that give one value.
pub(super) fn is_function(name: &str) -> bool {
    immutable(name) || volatile(name) || matches!(name,"pg_jit_available" | "pg_indexam_has_property" | "pg_index_has_property"
        | "pg_index_column_has_property" | "getpgusername" | "getdatabaseencoding" | "oidvectortypes" | "pg_column_compression"
        | "inet_client_addr" | "inet_client_port" | "inet_server_addr" | "pg_is_other_temp_schema" | "pg_relation_filenode"
        | "pg_relation_filepath" | "pg_describe_object" | "pg_get_function_arg_default" | "mxid_age"
        | "pg_get_replica_identity_index" | "pg_settings_get_flags" | "system_user" | "pg_basetype")
}

fn immutable(name: &str) -> bool {
    matches!(name,"similar_escape" | "similar_to_escape" | "to_ascii" | "pg_size_bytes" | "normalize" | "is_normalized"
        | "unicode_version" | "icu_unicode_version" | "unicode_assigned")
}

/// Whether a call may give something else for each row.
pub(super) fn volatile(name: &str) -> bool {
    matches!(name,"timeofday" | "current_query" | "pg_tablespace_size" | "pg_collation_actual_version" | "pg_database_collation_actual_version" | "pg_sleep_for"
        | "pg_sleep_until" | "pg_sequence_last_value" | "array_shuffle" | "array_sample" | "pg_export_snapshot")
}

/// Whether a stored expression, such as an index's, can't use it.
pub(super) fn mutable(name: &str) -> bool { is_function(name) && !immutable(name) }

/// Whether the first argument is a `regclass`, which a name converts to.
pub(super) fn takes_relation(name: &str) -> bool {
    matches!(name,"pg_index_has_property" | "pg_index_column_has_property" | "pg_relation_filenode" | "pg_relation_filepath"
        | "pg_get_replica_identity_index" | "pg_sequence_last_value")
}

/// The type of a result that clients see, where its values don't tell.
pub(super) fn wire(name: &str) -> Option<(u32,i16)> {
    Some(match name {
        "getpgusername" | "getdatabaseencoding" => (19,64),
        "pg_relation_filenode" => (26,4),
        "pg_get_replica_identity_index" => (2205,4),
        "pg_basetype" => (2206,4),
        "pg_sleep_for" | "pg_sleep_until" => (2278,4),
        _ => return None,
    })
}

/// The parameters and result of a call with arguments of `types`.
pub(super) fn signature(name: &str, types: &[Type]) -> Option<(Vec<Type>, Type)> {
    use Type::*;
    let first = types.first().copied().unwrap_or(Unknown);
    let whole = matches!(first,Int2 | Int4 | Int8);
    Some(match (name,types.len()) {
        ("timeofday" | "current_query" | "getpgusername" | "getdatabaseencoding" | "unicode_version" | "icu_unicode_version"
            | "system_user" | "pg_export_snapshot",0) => (vec![],Text),
        ("pg_jit_available",0) => (vec![],Bool),
        ("inet_client_addr" | "inet_server_addr",0) => (vec![],Inet),
        ("inet_client_port",0) => (vec![],Int4),
        ("pg_indexam_has_property" | "pg_index_has_property",2) => (vec![Int8,Text],Bool),
        ("pg_index_column_has_property",3) => (vec![Int8,Int4,Text],Bool),
        ("oidvectortypes" | "pg_column_compression",1) => (vec![Unknown],Text),
        ("similar_escape",2) | ("similar_to_escape",1 | 2) => (vec![Text;types.len()],Text),
        ("to_ascii",1) => (vec![Text],Text),
        ("to_ascii",2) => (vec![Text,if types.get(1).is_some_and(|t| matches!(t,Int2 | Int4)) { Int4 } else { Text }],Text),
        ("pg_tablespace_size",1) => (vec![if whole { Int8 } else { Text }],Int8),
        ("pg_is_other_temp_schema",1) => (vec![Int8],Bool),
        ("pg_relation_filenode" | "pg_get_replica_identity_index" | "pg_sequence_last_value" | "pg_basetype",1) => (vec![Int8],Int8),
        ("pg_relation_filepath" | "pg_collation_actual_version" | "pg_database_collation_actual_version",1) => (vec![Int8],Text),
        ("pg_size_bytes",1) => (vec![Text],Int8),
        ("pg_describe_object",3) => (vec![Int8,Int8,Int4],Text),
        ("pg_get_function_arg_default",2) => (vec![Int8,Int4],Text),
        ("pg_sleep_for",1) => (vec![Interval],Text),
        ("pg_sleep_until",1) => (vec![Timestamptz],Text),
        ("mxid_age",1) => (vec![Xid],Int4),
        ("normalize",1 | 2) => (vec![Text;types.len()],Text),
        ("is_normalized",1 | 2) => (vec![Text;types.len()],Bool),
        ("unicode_assigned",1) => (vec![Text],Bool),
        ("array_shuffle",1) if first.element().is_some() => (vec![first],first),
        ("array_sample",2) if first.element().is_some() => (vec![first,Int4],first),
        ("pg_settings_get_flags",1) => (vec![Text],Array(25)),
        _ => return None,
    })
}

/// The functions here whose result has several columns, for a FROM item.
pub(super) fn is_listing(name: &str) -> bool { is_row(name) || name == "pg_get_keywords" || view(name).is_some() }

/// Those that give exactly one row, of NULLs for a NULL argument.
pub(super) fn is_row(name: &str) -> bool {
    matches!(name,"pg_sequence_parameters" | "pg_identify_object" | "pg_split_walfile_name")
}

/// The view that shows what such a function gives.
fn view(name: &str) -> Option<&'static str> {
    Some(match name {
        "pg_cursor" => "pg_cursors",
        "pg_lock_status" => "pg_locks",
        "pg_timezone_names" => "pg_timezone_names",
        "pg_timezone_abbrevs" => "pg_timezone_abbrevs",
        "pg_available_extensions" => "pg_available_extensions",
        "pg_available_extension_versions" => "pg_available_extension_versions",
        _ => return None,
    })
}

/// The parameters and columns of such a function.
pub(super) fn listing(name: &str, n: usize) -> Option<(Vec<Type>, Vec<(&'static str,Type)>)> {
    use Type::{Array, Bool, Int4, Int8, Interval, Numeric, Text, Timestamptz};
    let params = match (name,n) {
        ("pg_sequence_parameters",1) => vec![Int8],
        ("pg_identify_object",3) => vec![Int8,Int8,Int4],
        ("pg_split_walfile_name",1) => vec![Text],
        (_,0) if !is_row(name) => vec![],
        _ => return None,
    };
    let columns = match name {
        "pg_sequence_parameters" => vec![("start_value",Int8),("minimum_value",Int8),("maximum_value",Int8),("increment",Int8),
            ("cycle_option",Bool),("cache_size",Int8),("data_type",Int8)],
        "pg_identify_object" => vec![("type",Text),("schema",Text),("name",Text),("identity",Text)],
        "pg_split_walfile_name" => vec![("segment_number",Numeric),("timeline_id",Int8)],
        "pg_get_keywords" => vec![("word",Text),("catcode",Text),("barelabel",Bool),("catdesc",Text),("baredesc",Text)],
        "pg_cursor" => vec![("name",Text),("statement",Text),("is_holdable",Bool),("is_binary",Bool),("is_scrollable",Bool),
            ("creation_time",Timestamptz)],
        "pg_lock_status" => vec![("locktype",Text),("database",Int8),("relation",Int8),("page",Int4),("tuple",Type::Int2),
            ("virtualxid",Text),("transactionid",Type::Xid),("classid",Int8),("objid",Int8),("objsubid",Type::Int2),
            ("virtualtransaction",Text),("pid",Int4),("mode",Text),("granted",Bool),("fastpath",Bool),("waitstart",Timestamptz)],
        "pg_timezone_names" => vec![("name",Text),("abbrev",Text),("utc_offset",Interval),("is_dst",Bool)],
        "pg_timezone_abbrevs" => vec![("abbrev",Text),("utc_offset",Interval),("is_dst",Bool)],
        "pg_available_extensions" => vec![("name",Text),("default_version",Text),("comment",Text)],
        "pg_available_extension_versions" => vec![("name",Text),("version",Text),("superuser",Bool),("trusted",Bool),
            ("relocatable",Bool),("schema",Text),("requires",Array(25)),("comment",Text)],
        _ => return None,
    };
    Some((params,columns))
}

/// The type that clients see for a column of such a function, if it isn't the usual one.
pub(super) fn column_wire(name: &str, column: &str) -> Option<u32> {
    match (name,column) {
        ("pg_lock_status","database" | "relation" | "classid" | "objid") | ("pg_sequence_parameters","data_type") => Some(26),
        ("pg_available_extensions" | "pg_available_extension_versions","name" | "schema") => Some(19),
        ("pg_available_extension_versions","requires") => Some(1003),
        ("pg_get_keywords","catcode") => Some(18),
        _ => None,
    }
}

fn keywords() -> Vec<Row> {
    let text = |s: &str| Value::Text(s.to_string());
    let mut rows = Vec::new();
    for line in syscat::keywords::KEYWORDS.lines() {
        let mut f = line.split('|');
        let (word,code,bare) = (f.next().unwrap_or(""),f.next().unwrap_or(""),f.next() == Some("b"));
        let about = match code {
            "U" => "unreserved",
            "C" => "unreserved (cannot be function or type name)",
            "T" => "reserved (can be function or type name)",
            _ => "reserved",
        };
        rows.push(vec![text(word),text(code),Value::Bool(bare),text(about),text(if bare { "can be bare label" } else { "requires AS" })]);
    }
    rows
}

/// The bytes that a text such as `1.5 GB` means.
fn size_bytes(s: &str) -> Res<i64> {
    let space = |c: char| matches!(c,' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}');
    let wrong = || refused("22023",format!("invalid size: \"{}\"",s));
    let start = s.trim_start_matches(space);
    let unsigned = start.strip_prefix(|c: char| matches!(c,'+' | '-')).unwrap_or(start);
    let after = |t: &str| t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let mut left = after(unsigned);
    let mut digits = unsigned.len() > left;
    let rest = unsigned.get(unsigned.len().saturating_sub(left)..).unwrap_or("");
    if let Some(fraction) = rest.strip_prefix('.') {
        left = after(fraction);
        digits = digits || fraction.len() > left;
    }
    if !digits { return Err(wrong()); }
    // An `e` without a number after it begins the unit.
    let rest = start.get(start.len().saturating_sub(left)..).unwrap_or("");
    if let Some(power) = rest.strip_prefix(|c: char| matches!(c,'e' | 'E')) {
        let power = power.strip_prefix(|c: char| matches!(c,'+' | '-')).unwrap_or(power);
        if after(power) < power.len() { left = after(power); }
    }
    let number = types::Numeric::parse(start.get(..start.len().saturating_sub(left)).unwrap_or(""))?;
    let unit = start.get(start.len().saturating_sub(left)..).unwrap_or("").trim_matches(space);
    let scale: i64 = match unit.to_ascii_lowercase().as_str() {
        "" | "bytes" | "b" => 1,
        "kb" => 1 << 10,
        "mb" => 1 << 20,
        "gb" => 1 << 30,
        "tb" => 1 << 40,
        "pb" => 1 << 50,
        _ => return Err(wrong().with_detail(format!("Invalid size unit: \"{}\".",unit))
            .with_hint("Valid units are \"bytes\", \"B\", \"kB\", \"MB\", \"GB\", \"TB\", and \"PB\".".to_string())),
    };
    number.mul(&types::Numeric::from_i64(scale))?.to_i64()
}

/// The segment and timeline that a WAL file's name tells, with this server's segments of 1 MB.
fn walfile(s: &str) -> Res<Row> {
    let part = |from: usize| s.get(from..from.saturating_add(8)).and_then(|p| u32::from_str_radix(p,16).ok()).map(i64::from);
    let hex = s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let (Some(timeline),Some(high),Some(low),true) = (part(0),part(8),part(16),hex) else {
        return Err(refused("22023",format!("invalid WAL file name \"{}\"",s)));
    };
    let segment = high.saturating_mul(4096).saturating_add(low);
    Ok(vec![Value::Number(types::Numeric::from_i64(segment)),Value::Int8(timeline)])
}

fn to_ascii(s: &str, encoding: Option<&Value>) -> Res<Value> {
    let number = match encoding {
        None => builtins::encoding::number("UTF8"),
        Some(Value::Int4(n)) => Some(*n),
        Some(v) => {
            let name = types::format_text(v).unwrap_or_default();
            let found = builtins::encoding::number(&name);
            if found.is_none() { return Err(refused("42704",format!("{} is not a valid encoding name",name))); }
            found
        }
    };
    let number = number.unwrap_or(-1);
    let Some(label) = builtins::encoding::label(number) else {
        return Err(refused("42704",format!("{} is not a valid encoding code",number)));
    };
    match builtins::ascii::fold(s,label) {
        Some(text) => Ok(Value::Text(text)),
        None => Err(refused("0A000",format!("encoding conversion from {} to ASCII not supported",label))),
    }
}

/// An index's access method; a B-tree has none of its own here.
#[derive(Clone, Copy, PartialEq)]
enum Kind { Btree, Other(am::Method) }

impl Kind {
    fn of(x: &index::Index) -> Kind { x.extra.access.as_ref().map_or(Kind::Btree,|a| Kind::Other(a.method)) }

    fn is(self, all: &[am::Method]) -> bool { matches!(self,Kind::Other(m) if all.contains(&m)) }

    /// A property of the access method itself.
    fn has(self, property: &str) -> Option<bool> {
        use am::Method::*;
        let tree = self == Kind::Btree;
        Some(match property {
            "can_order" | "can_unique" => tree,
            "can_multi_col" => !self.is(&[Hash,Spgist]),
            "can_exclude" => tree || self.is(&[Gist,Hash,Spgist]),
            "can_include" => tree || self.is(&[Gist,Spgist]),
            _ => return None,
        })
    }

    /// A property of an index as a whole.
    fn index_has(self, property: &str) -> Option<bool> {
        use am::Method::*;
        let tree = self == Kind::Btree;
        Some(match property {
            "clusterable" => tree || self.is(&[Gist]),
            "index_scan" => !self.is(&[Gin,Brin,Bloom]),
            "bitmap_scan" => true,
            "backward_scan" => tree || self.is(&[Hash]),
            _ => return None,
        })
    }

    /// A property of the column at `at`, counted from zero.
    fn column_has(self, x: &index::Index, at: usize, property: &str) -> Option<bool> {
        use am::Method::*;
        let tree = self == Kind::Btree;
        let key = at < x.keys.len();
        let written = x.spec.columns.get(at).filter(|_| tree && key);
        let class = x.extra.access.as_ref().and_then(|a| a.classes.get(at)).and_then(|&c| syscat::methods::class(c)).map_or("",|c| c.name);
        Some(match property {
            "asc" if key => written.is_some_and(|c| !c.desc),
            "desc" if key => written.is_some_and(|c| c.desc),
            "nulls_first" if key => written.is_some_and(|c| c.nulls_first),
            "nulls_last" if key => written.is_some_and(|c| !c.nulls_first),
            "orderable" => tree && key,
            "distance_orderable" if self.is(&[Gist,Spgist]) => {
                if !key { return None; }
                self.is(&[Gist]) && (class == "gist_trgm_ops" || matches!(class,"gist_int2_ops" | "gist_int4_ops" | "gist_int8_ops"
                    | "gist_oid_ops" | "gist_float4_ops" | "gist_float8_ops" | "gist_date_ops" | "gist_time_ops" | "gist_timestamp_ops"
                    | "gist_timestamptz_ops" | "gist_interval_ops" | "gist_cash_ops"))
            }
            "distance_orderable" => false,
            "returnable" => tree || self.is(&[Spgist]) || self.is(&[Gist]) && !(class.contains("trgm") || class.contains("tsvector")
                || class.contains("tsquery") || class.contains("ltree") || class.contains("hstore")
                || matches!(class,"gist_text_ops" | "gist_bpchar_ops" | "gist_bytea_ops" | "gist_numeric_ops" | "gist_bit_ops" | "gist_vbit_ops")),
            "search_array" if key => tree,
            "search_nulls" if key => !self.is(&[Hash,Gin,Bloom]),
            _ => return None,
        })
    }
}

/// This moment, not the start of the transaction.
fn wall_clock() -> Res<types::Temporal> {
    // `settings::micros` counts from the year 2000.
    types::from_unix_micros(settings::micros()?.saturating_add(946_684_800_000_000))
}

impl Engine {
    /// Wait for so many seconds, or until the statement is cancelled.
    pub(super) fn sleep(&self, seconds: f64) -> Res<Value> {
        if !seconds.is_finite() { return Err(refused("22003","sleep duration out of range".to_string())); }
        let mut left = (seconds * 1000000.0) as u64;
        while left != 0 {
            self.check_cancel()?;
            let part = left.min(10000);
            std::thread::sleep(std::time::Duration::from_micros(part));
            left = left.saturating_sub(part);
        }
        Ok(Value::Text(String::new()))
    }

    fn index_at(&self, oid: i64) -> Option<&index::Index> {
        let oid = u32::try_from(oid).ok()?;
        self.tables.holder(oid)?.indexes.iter().find(|x| x.oid == oid)
    }

    fn method_kind(&self, oid: i64) -> Option<Kind> {
        use am::Method::*;
        let oid = u32::try_from(oid).ok()?;
        if oid == 403 { return Some(Kind::Btree); }
        for m in [Hash,Gin,Gist,Bloom,Brin,Spgist] { if m.oid() == oid { return Some(Kind::Other(m)); } }
        let own = self.objects.access_methods.methods.get(&oid)?;
        Some(Kind::Other(match syscat::methods::handler_name(own.handler)? {
            "bthandler" => return Some(Kind::Btree),
            "hashhandler" => Hash, "ginhandler" => Gin, "gisthandler" => Gist, "brinhandler" => Brin, "spghandler" => Spgist,
            "blhandler" => Bloom,
            _ => return None,
        }))
    }

    /// The file a relation would have in PostgreSQL's data folder: here a number that tells it apart.
    fn file_of(&self, oid: i64) -> Res<Option<(u32,String)>> {
        let Some(row) = self.catalog_row("pg_class","oid",oid)? else { return Ok(None); };
        let node = row.id("relfilenode");
        if node == 0 || !matches!(row.text("relkind").as_str(),"r" | "i" | "S" | "m" | "t") { return Ok(None); }
        let path = if row.is("relisshared") { format!("global/{}",node) } else {
            let mine = if row.text("relpersistence") == "t" { format!("t{}_",self.settings.pid) } else { String::new() };
            format!("base/{}/{}{}",self.sec().database,mine,node)
        };
        Ok(Some((node,path)))
    }

    /// The type below a domain, however many lie between.
    fn base_type(&self, oid: i64) -> Res<Value> {
        let mut oid = oid;
        for _ in 0..64 {
            let Some(row) = self.catalog_row("pg_type","oid",oid)? else { return Ok(Value::Null); };
            if row.text("typtype") != "d" { break; }
            oid = i64::from(row.id("typbasetype"));
        }
        Ok(Value::Int8(oid))
    }

    fn shown_default(&self, oid: i64, n: i32) -> Option<String> {
        let oid = u32::try_from(oid).ok()?;
        let at = usize::try_from(n).ok()?.checked_sub(1)?;
        let Some(f) = self.objects.functions.get(&oid) else { return builtin_names::default_of(oid,at); };
        f.args.get(at).filter(|a| !a.default.is_empty()).map(|a| self.default_text(a))
    }

    /// The elements of `a` along its first dimension, in a random order, and at most `count` of them.
    fn shuffled(&self, ty: Type, a: &array::Array<Value>, count: Option<usize>) -> Res<Value> {
        let Some(&(length,low)) = a.shape().first() else { return Ok(Value::Array(ty,std::sync::Arc::new(a.clone()))); };
        let length = usize::try_from(length).unwrap_or(0);
        let wanted = count.unwrap_or(length).min(length);
        if wanted == 0 { return Ok(Value::Array(ty,std::sync::Arc::new(array::Array::empty()))); }
        let size = a.unnest().len().checked_div(length).unwrap_or(0);
        let items: Vec<&Option<Value>> = a.unnest().collect();
        let mut data = Vec::new();
        for i in self.random_places(length,wanted)? {
            let from = i.saturating_mul(size);
            for v in items.get(from..from.saturating_add(size)).unwrap_or(&[]) { data.push((*v).clone()); }
        }
        let mut dims = a.shape().to_vec();
        if let Some(d) = dims.first_mut() { *d = (i32::try_from(wanted).unwrap_or(i32::MAX),if count.is_some() { 1 } else { low }); }
        Ok(Value::Array(ty,std::sync::Arc::new(array::Array::new(dims,data)?)))
    }

    /// The functions of this module. The arguments aren't NULL, but for `similar_escape`.
    pub(super) fn utility_function(&self, name: &str, a: &[Value]) -> Res<Value> {
        use Value::*;
        let text = |s: Option<String>| s.map_or(Null,Text);
        let flag = |b: Option<bool>| b.map_or(Null,Bool);
        let address = |s: &str| types::Inet::parse(types::NetKind::Inet,s).map_or(Null,Inet);
        let settings = &self.settings;
        Ok(match (name,a) {
            ("timeofday",_) => {
                let now = wall_clock()?;
                text(now.to_char("Dy Mon DD HH24:MI:SS.US YYYY TZ",settings.zone)?)
            }
            ("current_query",_) => text(settings.query.as_ref().map(|q| q.to_string()).or_else(|| {
                let node = self.replication.as_ref()?;
                node.sessions.list().into_iter().find(|r| r.pid == settings.pid).map(|r| r.query)
            })),
            ("pg_export_snapshot",_) => self.export_snapshot()?,
            ("getpgusername",_) => Text(settings.identity().0),
            ("getdatabaseencoding",_) => Text("UTF8".to_string()),
            ("unicode_version",_) => Text(normalize::VERSION.to_string()),
            ("pg_jit_available" | "pg_is_other_temp_schema",_) => Bool(false),
            ("system_user",_) => text(Some(settings.system_user.clone()).filter(|s| !s.is_empty())),
            ("inet_client_addr",_) => address(&settings.client_addr),
            ("inet_server_addr",_) => address(&settings.server_addr),
            ("inet_client_port",_) => if settings.client_addr.is_empty() { Null } else { Int4(i32::from(settings.client_port)) },
            ("pg_indexam_has_property",[Int8(m),Text(p)]) => flag(self.method_kind(*m).and_then(|m| m.has(&p.to_ascii_lowercase()))),
            ("pg_index_has_property",[Int8(x),Text(p)]) =>
                flag(self.index_at(*x).and_then(|x| Kind::of(x).index_has(&p.to_ascii_lowercase()))),
            ("pg_index_column_has_property",[Int8(x),Int4(n),Text(p)]) => {
                let at = usize::try_from(*n).ok().and_then(|n| n.checked_sub(1));
                flag(self.index_at(*x).zip(at).filter(|(x,at)| *at < x.keys.len().saturating_add(x.extra.include.len()))
                    .and_then(|(x,at)| Kind::of(x).column_has(x,at,&p.to_ascii_lowercase())))
            }
            ("oidvectortypes",[Array(_,v)]) => {
                let mut names = Vec::new();
                for t in v.unnest() {
                    let oid = match t { Some(Int8(n)) => u32::try_from(*n).unwrap_or(0), _ => 0 };
                    names.push(if oid == 0 { "-".to_string() } else {
                        self.type_label(oid).or_else(|| crate::builtin::format_type(oid,None)).unwrap_or_else(|| "???".to_string())
                    });
                }
                Text(names.join(", "))
            }
            ("similar_escape",[Null,_]) => Null,
            ("similar_escape" | "similar_to_escape",[Text(s)] | [Text(s),Null]) => Text(regex::similar_to_escape(s,None)?),
            ("similar_escape" | "similar_to_escape",[Text(s),Text(e)]) => Text(regex::similar_to_escape(s,Some(e.as_str()))?),
            ("to_ascii",[Text(s),rest @ ..]) => to_ascii(s,rest.first())?,
            ("pg_tablespace_size",[v]) => {
                let oid = match v {
                    Int8(n) => *n,
                    _ => match types::format_text(v).unwrap_or_default().as_str() {
                        "pg_default" => 1663,
                        "pg_global" => 1664,
                        other => return Err(refused("42704",format!("tablespace \"{}\" does not exist",other))),
                    },
                };
                match oid {
                    1663 => {
                        let mut bytes = 0i64;
                        for &id in self.sec().databases.keys() { bytes = bytes.saturating_add(self.store()?.space_bytes(id)?); }
                        Int8(bytes)
                    }
                    // What all databases share is kept with each of them.
                    1664 => Int8(0),
                    _ => Null,
                }
            }
            ("pg_relation_filenode",[Int8(oid)]) => self.file_of(*oid)?.map_or(Null,|f| Int8(i64::from(f.0))),
            ("pg_relation_filepath",[Int8(oid)]) => self.file_of(*oid)?.map_or(Null,|f| Text(f.1)),
            ("pg_size_bytes",[Text(s)]) => Int8(size_bytes(s)?),
            ("pg_describe_object",[Int8(class),Int8(oid),Int4(part)]) => text(self.object_description(*class,*oid,*part)?),
            ("pg_get_function_arg_default",[Int8(oid),Int4(n)]) => text(self.shown_default(*oid,*n)),
            ("pg_sleep_for",[Temporal(t)]) => self.sleep(t.date_part("epoch",settings.zone)?.unwrap_or(0.0))?,
            ("pg_sleep_until",[Temporal(t)]) => {
                let now = wall_clock()?;
                let end = t.date_part("epoch",settings.zone)?.unwrap_or(0.0);
                self.sleep(end - now.date_part("epoch",settings.zone)?.unwrap_or(0.0))?
            }
            // Rows here never carry a multixact, so that the next one is always the first.
            ("mxid_age",[Xid(x)]) => Int4(if *x == 0 { i32::MAX } else { 1u32.wrapping_sub(*x) as i32 }),
            ("pg_sequence_last_value",[Int8(oid)]) => match self.sequence_at(*oid) {
                Some(s) => {
                    let who = self.uid();
                    let may = ["select","usage"].iter().any(|r| self.allowed(who,s.id,"sequence",r,"",false));
                    if !may { return Ok(Null); }
                    let (last,called) = s.state(&self.tx()?)?;
                    if called { Int8(last) } else { Null }
                }
                None => return Err(self.no_sequence(*oid)?),
            },
            ("pg_basetype",[Int8(oid)]) => self.base_type(*oid)?,
            ("normalize",[Text(s),form @ ..]) => Text(normalize::normalize(s,form_of(form)?)?),
            ("is_normalized",[Text(s),form @ ..]) => Bool(normalize::normalize(s,form_of(form)?)? == *s),
            ("unicode_assigned",[Text(s)]) => Bool(normalize::assigned(s)),
            ("pg_get_replica_identity_index",[Int8(oid)]) => {
                let table = u32::try_from(*oid).ok().and_then(|o| self.tables.holder(o)).filter(|t| i64::from(t.oid) == *oid);
                let index = table.and_then(|t| match t.settings.replica {
                    parameters::Replica::Default => t.indexes.iter().find(|x| x.owner == index::Owner::Primary),
                    parameters::Replica::Index => t.indexes.iter().find(|x| x.extra.replica),
                    _ => None,
                });
                index.map_or(Null,|x| Int8(i64::from(x.oid)))
            }
            ("array_shuffle",[Array(t,v)]) => self.shuffled(*t,v,None)?,
            ("array_sample",[Array(t,v),Int4(n)]) => {
                let most = v.shape().first().map_or(0,|d| d.0);
                if *n < 0 || *n > most { return Err(refused("22023",format!("sample size must be between 0 and {}",most))); }
                self.shuffled(*t,v,Some(usize::try_from(*n).unwrap_or(0)))?
            }
            ("pg_settings_get_flags",[Text(name)]) => {
                let name = name.to_ascii_lowercase();
                if name.contains('.') || settings.current(&name).ok().flatten().is_none() { return Ok(Null); }
                let flags = syscat::setting_flags::FLAGS.lines().find_map(|l| l.strip_prefix(name.as_str())?.strip_prefix('|')).unwrap_or("");
                types::arrays::strings(flags.split(',').filter(|f| !f.is_empty()).map(|f| Some(f.to_string())).collect())?
            }
            // `pg_column_compression` and the versions of what isn't here.
            _ => Null,
        })
    }

    fn sequence_at(&self, oid: i64) -> Option<&sequence::Sequence> {
        self.objects.sequences.values().find(|s| i64::from(s.id) == oid)
    }

    /// Why the relation called `oid` has no value of a sequence.
    fn no_sequence(&self, oid: i64) -> Res<SqlError> {
        Ok(match self.catalog_row("pg_class","oid",oid)? {
            None => refused("42P01",format!("relation with OID {} does not exist",oid)),
            Some(row) => refused("42809",format!("cannot open relation \"{}\"",row.text("relname")))
                .with_detail(format!("This operation is not supported for {}.",match row.text("relkind").as_str() {
                    "v" => "views", "m" => "materialized views", "i" => "indexes", "I" => "partitioned indexes",
                    "p" => "partitioned tables", "c" => "composite types", _ => "tables",
                })),
        })
    }

    /// The rows of a function here with several columns; the arguments aren't NULL.
    pub(super) fn utility_rows(&self, name: &str, a: &[Value]) -> Res<Vec<Row>> {
        use Value::*;
        if let Some(view) = view(name) {
            let Some((_,columns)) = listing(name,0) else { return Ok(Vec::new()); };
            let Some(table) = self.virtuals.get(&namespace::key(11,view)) else { return Ok(Vec::new()); };
            let places: Vec<Option<usize>> = columns.iter().map(|c| table.columns.iter().position(|t| t.name == c.0)).collect();
            let rows = self.system_rows(table)?;
            return Ok(rows.into_iter().map(|row| places.iter()
                .map(|p| p.and_then(|p| row.get(p)).cloned().unwrap_or(Null)).collect()).collect());
        }
        Ok(match (name,a) {
            ("pg_get_keywords",_) => keywords(),
            ("pg_identify_object",[Int8(class),Int8(oid),Int4(part)]) => vec![self.object_identity(*class,*oid,*part)?],
            ("pg_split_walfile_name",[Text(s)]) => vec![walfile(s)?],
            ("pg_sequence_parameters",[Int8(oid)]) => {
                let Some(s) = self.sequence_at(*oid) else {
                    return Err(if self.catalog_row("pg_class","oid",*oid)?.is_some() {
                        refused("XX000",format!("cache lookup failed for sequence {}",oid))
                    } else { refused("42P01",format!("relation with OID {} does not exist",oid)) });
                };
                let who = self.uid();
                if !["select","update","usage"].iter().any(|r| self.allowed(who,s.id,"sequence",r,"",false)) {
                    return Err(roles::denied(format!("permission denied for sequence {}",s.name)));
                }
                let ty = match s.width { 2 => 21, 4 => 23, _ => 20 };
                vec![vec![Int8(s.start),Int8(s.min),Int8(s.max),Int8(s.step),Bool(s.cycle),Int8(s.cache),Int8(ty)]]
            }
            _ => Vec::new(),
        })
    }
}

fn form_of(a: &[Value]) -> Res<normalize::Form> {
    normalize::Form::parse(match a.first() { Some(Value::Text(s)) => s, _ => "NFC" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_read_with_their_units() {
        for (text,bytes) in [("1 kB",1024),("1.5GB",1_610_612_736),("-3 mb",-3_145_728),("1e3",1000),(" 7 bytes ",7),(".5 kB",512),
            ("1e2kB",102_400),("+1 KB",1024),("1.",1)] { assert!(size_bytes(text).ok() == Some(bytes), "{}", text); }
        for text in ["","kb","1 xx","1e","0x10","1 kB 2","."] { assert!(size_bytes(text).is_err(), "{}", text); }
        assert!(size_bytes("9999999999 PB").map_err(|e| e.code) == Err("22003"));
    }

    #[test]
    fn wal_file_names_are_checked() {
        assert!(walfile("000000010000000000000003").ok() == Some(vec![Value::Number(types::Numeric::from_i64(3)),Value::Int8(1)]));
        assert!(walfile("00000001000000000000000g").is_err() && walfile("abc").is_err());
    }
}
