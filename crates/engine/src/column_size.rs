//! `pg_column_size`: the bytes that PostgreSQL needs for a value, before any
//! compression. It is worked out from the value's binary form and the storage
//! rules of its type, since rattleDB's own row format is another one.
use super::*;
use syscat::physical::Physical;

/// The bound call's name up to the argument's type, as an OID. An `s` after
/// that says that the argument is a column as it is stored.
pub(super) const CALL: &str = "#extpg_column_size@";

/// Rows and arrays that hold each other.
const DEPTH: u32 = 64;

/// The big-endian fields of a binary value. Reading past the end gives zeros.
struct Fields<'a> { rest: &'a [u8] }

impl<'a> Fields<'a> {
    fn take(&mut self,n: usize) -> &'a [u8] {
        let n = n.min(self.rest.len());
        let head = self.rest.get(..n).unwrap_or_default();
        self.rest = self.rest.get(n..).unwrap_or_default();
        head
    }

    fn number(&mut self,width: usize) -> usize { self.take(width).iter().fold(0,|n,&b| n.wrapping_mul(256).wrapping_add(usize::from(b))) }

    /// A value after its length word; `None` for NULL.
    fn item(&mut self) -> Option<&'a [u8]> {
        let n = self.number(4);
        if n > i32::MAX as usize { None } else { Some(self.take(n)) }
    }

    /// The bytes before a zero byte, which is read too.
    fn string(&mut self) -> usize {
        let n = self.rest.iter().position(|&b| b == 0).unwrap_or(self.rest.len());
        self.take(n.saturating_add(1));
        n
    }
}

fn aligned(at: usize,align: &str) -> usize {
    let step: usize = match align { "d" => 8, "i" => 4, "s" => 2, _ => 1 };
    at.saturating_add(step - 1) / step * step
}

/// A value in a row or a range: a short one has a length byte, not a word,
/// and starts anywhere.
fn packed(size: usize,p: Physical) -> (usize,&'static str) {
    if p.len < 0 && p.storage != "p" && size <= 130 { (size.saturating_sub(3),"c") } else { (size,p.align) }
}

fn physical(db: &Engine,oid: u32) -> Physical { crate::system::physical_of(db,oid) }

/// The type of a row's column where the row itself has the type that rattleDB
/// holds it as, such as `bigint` for an `oid`.
fn held_type(fields: &[crate::rows::Field],i: usize) -> Option<u32> {
    fields.get(i).and_then(|f| builtin_domains::column_wire(f.domain,f.ty))
}

fn row(db: &Engine,oid: u32,mut f: Fields,depth: u32) -> usize {
    let fields = if oid >= 16384 { db.row_columns(oid).unwrap_or_default() } else { Vec::new() };
    let mut i: usize = 0;
    let count = f.number(4);
    let mut nulls = false;
    let mut end: usize = 0;
    while f.rest.len() >= 8 {
        let written = f.number(4) as u32;
        let oid = held_type(&fields,i).unwrap_or(written);
        i = i.saturating_add(1);
        let Some(bytes) = f.item() else { nulls = true; continue; };
        let (size,align) = packed(full(db,oid,bytes,depth),physical(db,oid));
        end = aligned(end,align).saturating_add(size);
    }
    let bitmap = if nulls { count.saturating_add(7) / 8 } else { 0 };
    aligned(bitmap.saturating_add(23),"d").saturating_add(end)
}

/// The element's type if `oid` is an array: 0 if the value itself says it.
fn element(db: &Engine,oid: u32) -> Option<u32> {
    if let Some(element) = builtin_domains::element_parameter(oid) { return Some(element); }
    if oid < 16384 { return crate::system::plain(oid).and_then(|t| t.element()).map(|_| 0); }
    let known = |id: u32| db.objects.types.contains_key(&id);
    let before = oid.saturating_sub(1);
    (!known(oid) && (oid & 0x4000_0000 != 0 || types::array_oid(before) == oid && known(before))).then_some(0)
}

fn array(db: &Engine,element: u32,mut f: Fields,depth: u32) -> usize {
    let dimensions = f.number(4);
    let nulls = f.number(4) != 0;
    let written = f.number(4) as u32;
    let oid = if element != 0 { element } else { written };
    if dimensions == 0 { return 16; }
    let mut count: usize = 1;
    for _ in 0..dimensions.min(6) {
        count = count.saturating_mul(f.number(4));
        f.number(4);
    }
    let bitmap = if nulls { count.saturating_add(7) / 8 } else { 0 };
    let mut end = aligned(dimensions.saturating_mul(8).saturating_add(16).saturating_add(bitmap),"d");
    let p = physical(db,oid);
    while f.rest.len() >= 4 {
        if let Some(bytes) = f.item() { end = aligned(end.saturating_add(full(db,oid,bytes,depth)),p.align); }
    }
    end
}

/// Where the bounds of a range end if they start at `at`.
fn bounds(db: &Engine,oid: u32,mut f: Fields,at: usize,depth: u32) -> usize {
    f.number(1);
    let mut end = at;
    while f.rest.len() >= 4 {
        let Some(bytes) = f.item() else { continue; };
        let (size,align) = packed(full(db,oid,bytes,depth),physical(db,oid));
        end = aligned(end,align).saturating_add(size);
    }
    end
}

fn multirange(db: &Engine,oid: u32,mut f: Fields,depth: u32) -> usize {
    let count = f.number(4);
    if count == 0 { return 12; }
    let mut end = aligned(count.saturating_mul(5).saturating_add(8),physical(db,oid).align);
    while f.rest.len() >= 4 {
        if let Some(bytes) = f.item() { end = bounds(db,oid,Fields { rest: bytes },end,depth); }
    }
    end
}

fn vector(mut f: Fields) -> usize {
    let count = f.number(4);
    let mut end: usize = 0;
    while !f.rest.is_empty() {
        end = end.saturating_add(f.string());
        let positions = f.number(2);
        f.take(positions.saturating_mul(2));
        if positions > 0 { end = aligned(end,"s").saturating_add(positions.saturating_mul(2)).saturating_add(2); }
    }
    count.saturating_mul(4).saturating_add(8).saturating_add(end)
}

fn query(mut f: Fields) -> usize {
    let count = f.number(4);
    let mut words: usize = 0;
    while !f.rest.is_empty() {
        if f.number(1) == 1 {
            f.take(2);
            words = words.saturating_add(f.string()).saturating_add(1);
        } else if f.number(1) == 4 { f.take(2); }
    }
    count.saturating_mul(12).saturating_add(8).saturating_add(words)
}

/// The size of a value of the type `oid` on its own, with a length word of
/// four bytes if the type has one.
fn full(db: &Engine,oid: u32,bytes: &[u8],depth: u32) -> usize {
    let p = physical(db,oid);
    if let Ok(n) = usize::try_from(p.len) { return n; }
    let plain = bytes.len().saturating_add(4);
    let Some(depth) = depth.checked_sub(1) else { return plain };
    let f = Fields { rest: bytes };
    match oid {
        705 | 2275 => return bytes.len().saturating_add(1),
        1700 => return bytes.len().saturating_sub(2),
        650 | 869 => return bytes.len().saturating_add(2),
        602 => return bytes.len().saturating_add(11),
        604 => return bytes.len().saturating_add(36),
        3802 => return bytes.get(1..).and_then(|b| std::str::from_utf8(b).ok()).and_then(|s| json::Jsonb::parse(s).ok())
            .map_or(plain,|j| j.stored_size()),
        3614 => return vector(f),
        3615 => return query(f),
        2249 => return row(db,oid,f,depth),
        _ => {}
    }
    if let Some(element) = element(db,oid) { return array(db,element,f,depth); }
    match crate::system::plain(oid).or((oid >= 16384).then_some(Type::Named(oid))) {
        Some(t) => match db.range_family(t) {
            Some((single,_,base)) if single == t => bounds(db,db.type_oid(base),f,8,depth).saturating_add(1),
            Some((_,_,base)) => multirange(db,db.type_oid(base),f,depth),
            None if matches!(t,Type::Named(_)) => row(db,oid,f,depth),
            None => plain,
        },
        None => plain,
    }
}

/// The call for an argument. Only an expression that is refused anyway, such
/// as an index's, is bound without a database.
pub(super) fn call(db: Option<&Engine>,b: &Bound) -> String {
    let oid = b.wire().or_else(|| crate::builtin::wire(b).map(|w| w.0))
        .unwrap_or_else(|| db.map_or_else(|| b.ty.oid(),|db| db.type_oid(b.ty)));
    format!("{}{}{}",CALL,oid,if matches!(b.kind,Kind::Column(_) | Kind::WireColumn(..)) { "s" } else { "" })
}

/// `spec` is what follows `CALL`.
pub(super) fn apply(db: &Engine,spec: &str,v: &Value) -> Result<Value,SqlError> {
    if v.is_null() { return Ok(Value::Null); }
    let (oid,stored) = match spec.strip_suffix('s') { Some(oid) => (oid,true), None => (spec,false) };
    let oid = oid.parse::<u32>().map_err(|_| crate::scalar::bad())?;
    let size = full(db,oid,&types::send(v)?,DEPTH);
    let size = if stored { packed(size,physical(db,oid)).0 } else { size };
    Ok(Value::Int4(i32::try_from(size).unwrap_or(i32::MAX)))
}
