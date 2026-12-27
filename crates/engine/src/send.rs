//! PostgreSQL's send functions, `int4send(5)` for example: the bytes in which
//! a value goes to a client that asked for binary results.
use super::*;

/// What a send function takes; `None` if there is no such function. The ones
/// for whole families take the argument as it is.
fn taken(name: &str,given: Type,ranges: bool) -> Option<Type> {
    use Type::*;
    Some(match name {
        "boolsend" => Bool,
        "byteasend" => Bytea,
        "int2send" => Int2,
        "int4send" => Int4,
        "int8send" => Int8,
        "float4send" => Float4,
        "float8send" => Float8,
        "numeric_send" => Numeric,
        "cash_send" => Money,
        "textsend" | "namesend" | "charsend" | "varcharsend" => Text,
        "bpcharsend" => Bpchar,
        "oidsend" | "regprocsend" | "regproceduresend" | "regopersend" | "regoperatorsend" | "regclasssend" | "regtypesend"
        | "regcollationsend" | "regnamespacesend" | "regrolesend" => Int8,
        "xidsend" => Xid,
        "tidsend" => Tid,
        "date_send" => Date,
        "time_send" => Time,
        "timetz_send" => Timetz,
        "timestamp_send" => Timestamp,
        "timestamptz_send" => Timestamptz,
        "interval_send" => Interval,
        "uuid_send" => Uuid,
        "json_send" => Json,
        "jsonb_send" => Jsonb,
        "jsonpath_send" => JsonPath,
        "xml_send" => Xml,
        "inet_send" => Inet,
        "cidr_send" => Cidr,
        "macaddr_send" => Macaddr,
        "macaddr8_send" => Macaddr8,
        "bit_send" => Bit,
        "varbit_send" => Varbit,
        "pg_lsn_send" => Lsn,
        "xid8send" => Xid8,
        "pg_snapshot_send" => Snapshot,
        "txid_snapshot_send" => TxidSnapshot,
        "tsvectorsend" => TsVector,
        "tsquerysend" => TsQuery,
        "regconfigsend" => Regconfig,
        "point_send" => Point,
        "lseg_send" => Lseg,
        "path_send" => Path,
        "box_send" => Rect,
        "poly_send" => Polygon,
        "line_send" => Line,
        "circle_send" => Circle,
        "array_send" if given.element().is_some() => given,
        "range_send" | "multirange_send" if ranges => given,
        "enum_send" | "record_send" if matches!(given,Named(_)) => given,
        _ => return None,
    })
}

pub(super) fn signature(name: &str,args: &[Bound],ranges: bool) -> Option<(Vec<Type>,Type)> {
    if !name.ends_with("send") { return None; }
    let [a] = args else { return None };
    Some((vec![taken(name,a.ty,ranges)?],Type::Bytea))
}

pub(super) fn apply(name: &str,v: &Value) -> Result<Value,SqlError> {
    let bytes = match (name,v) {
        ("charsend",Value::Text(s) | Value::Bpchar(s)) => vec![types::char_type::code(s)],
        // An oid is held in eight bytes and sent in four.
        (_,Value::Int8(n)) if name != "int8send" => (*n as u32).to_be_bytes().to_vec(),
        _ => types::send(v)?,
    };
    Ok(Value::Bytea(bytes))
}
