//! How a value of any type is stored, as `pg_type` and `pg_attribute` say.
use super::*;
use named::Data;
use syscat::physical::{self,Physical};

/// Types hold each other a few levels deep at most: a domain over a range
/// over a domain, or an array of them.
const DEPTH: u32 = 32;

pub(super) fn of(db: &Engine,oid: u32) -> Physical { nested(db,oid,DEPTH) }

/// The array type of `element`, or a range over it.
fn around(element: Physical) -> Physical { physical::varying(if element.align == "d" { "d" } else { "i" }) }

fn nested(db: &Engine,oid: u32,depth: u32) -> Physical {
    if oid < 16384 { return physical::of(oid); }
    let Some(depth) = depth.checked_sub(1) else { return physical::varying("i") };
    match db.objects.types.get(&oid).map(|t| &t.kind) {
        Some(Data::Enum(_)) => physical::of(23),
        Some(Data::Domain(d)) if builtin_domains::is(d.parent) =>
            nested(db,builtin_domains::wire_oid(d.parent,d.ty.element().is_some()),depth),
        Some(Data::Domain(d)) => nested(db,if d.parent != 0 { d.parent } else { db.type_oid(d.ty) },depth),
        Some(Data::Range(r)) => around(nested(db,db.type_oid(r.subtype),depth)),
        Some(Data::Multirange(range)) => nested(db,*range,depth),
        // A row starts like its widest member could.
        Some(Data::Composite(_)) => physical::varying("d"),
        None => {
            let element = oid.saturating_sub(1);
            if types::array_oid(element) == oid && db.objects.types.contains_key(&element) { around(nested(db,element,depth)) }
            else { physical::varying("d") }
        }
    }
}

/// `pg_attribute` rows of the columns that every table has.
pub(super) fn system_columns(rows: &mut Rows,table: u32) {
    for (name,ty,number) in physical::SYSTEM_COLUMNS {
        let p = physical::of(ty);
        rows.push(&[("attrelid",id(table)),("attname",text(name)),("atttypid",id(ty)),("attnum",I(number)),
            ("attlen",I(i32::from(p.len))),("attcacheoff",I(-1)),("atttypmod",I(-1)),("attndims",I(0)),
            ("attbyval",B(p.by_value)),("attalign",text(p.align)),("attstorage",text(p.storage)),
            ("attcompression",text("")),("attnotnull",B(true)),("attidentity",text("")),("attgenerated",text("")),
            ("attislocal",B(true)),("attinhcount",I(0)),("attcollation",id(0))]);
    }
}
