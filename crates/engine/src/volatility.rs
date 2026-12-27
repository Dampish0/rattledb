//! What a new index, partition key or generated column can't use although it
//! only reads its row: conversions and functions that PostgreSQL holds to be
//! stable, since a setting, a time zone or a renamed label changes what they
//! give. Not part of `stored`, which also reads the definitions that older
//! versions accepted.
use super::*;

/// The functions that are not immutable in any of their forms. `stored`
/// knows more, among them those that read the clock or the session.
const STABLE: [&str; 47] = ["array_sample","array_shuffle","array_to_json","array_to_string","col_description",
    "convert","convert_from","convert_to","enum_first","enum_last","enum_range","format","format_type",
    "json_build_array","json_build_object","json_populate_record","json_populate_recordset","json_to_record",
    "json_to_recordset","jsonb_build_array","jsonb_build_object","jsonb_populate_record","jsonb_populate_recordset",
    "jsonb_to_record","jsonb_to_recordset","money","obj_description","oidvectortypes","row_to_json","shobj_description",
    "to_char","to_date","to_json","to_jsonb","to_number","to_regclass","to_regnamespace","to_regproc","to_regprocedure","to_regoper","to_regoperator","to_regrole",
    "to_regtype","ts_match_tq","ts_match_tt","xml","xml_is_well_formed"];

fn string(t: Type) -> bool { matches!(t,Type::Text | Type::Varchar | Type::Bpchar) }

/// Whether the type's text form depends on a setting or a catalog.
fn unsettled(t: Type) -> bool {
    use Type::*;
    matches!(t,Date | Timestamp | Timestamptz | Interval | Money | Regconfig | Regdictionary | Int4Range | NumRange | TsRange
        | TstzRange | DateRange | Int8Range | Int4Multi | NumMulti | TsMulti | TstzMulti | DateMulti | Int8Multi)
        || matches!(t,Named(id) if id != 2249)
}

fn conversion(from: Type,to: Type) -> bool {
    if from == to || from == Type::Unknown { return false; }
    let (a,b) = (from.element(),to.element());
    // An array's text form is that of `array_out`, whatever it holds.
    if a.is_some() != b.is_some() { return string(from) || string(to); }
    let (from,to) = (a.unwrap_or(from),b.unwrap_or(to));
    if string(from) { return unsettled(to) || matches!(to,Type::Time | Type::Timetz | Type::Xml); }
    if string(to) { return unsettled(from) || from == Type::Named(2249); }
    from != to && (from == Type::Money || to == Type::Money)
}

/// Whether an expression has such a part.
pub(super) fn stable(b: &Bound) -> bool {
    let mut pending = vec![b];
    while let Some(b) = pending.pop() {
        let found = match &b.kind {
            Kind::Cast { operand,.. } => conversion(operand.ty,b.ty),
            Kind::Call(name,args) if name == "#named" => args.iter().any(|a| string(a.ty.element().unwrap_or(a.ty))),
            // The name in a literal is looked up when the definition is written.
            Kind::Call(name,args) if name.starts_with("cast_reg") =>
                args.iter().any(|a| string(a.ty) && !matches!(a.kind,Kind::Const(_))),
            Kind::Call(name,_) => name.starts_with(crate::column_size::CALL) || STABLE.contains(&name.strip_prefix("#ext").unwrap_or(name)),
            _ => false,
        };
        if found { return true; }
        pending.extend(b.children());
    }
    false
}
