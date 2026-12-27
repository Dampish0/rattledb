//! The binary form of values of the types that a database defines, as clients
//! send it in parameters and COPY: enums, composite types, domains, ranges and
//! arrays of all these, in one another. A built-in type's is read by `types`.
use super::*;
use named::{Data, Named};

/// The first OID that isn't fixed for all databases. Only two types below it
/// can be told apart by their OIDs.
const FIRST_OPEN: u32 = 10000;

fn short() -> SqlError { SqlError::new("22P03","insufficient data left in message".to_string()) }

fn word(input: &mut &[u8]) -> Result<u32,SqlError> {
    let (head,rest) = input.split_first_chunk::<4>().ok_or_else(short)?;
    *input = rest;
    Ok(u32::from_be_bytes(*head))
}

/// PostgreSQL believes a mismatch only of two built-in types; for others it
/// reads the bytes as the type that it expects.
fn expect(sent: u32,expected: u32,what: &str,place: &str) -> Result<(),SqlError> {
    if sent == expected || sent >= FIRST_OPEN || expected >= FIRST_OPEN { return Ok(()); }
    let name = |oid: u32| builtin::format_type(oid,None).unwrap_or_else(|| "???".to_string());
    Err(SqlError::new("42804",format!("binary data has {}type {} ({}) instead of expected {} ({}){}",
        what,sent,name(sent),expected,name(expected),place)))
}

impl Engine {
    /// The value of the type `ty` in `bytes`. The caller checks a domain.
    pub(super) fn own_binary(&self,ty: Type,bytes: &[u8],depth: u32) -> Result<Value,SqlError> {
        if depth > named::DEPTH { return Err(SqlError::new("54001","stack depth limit exceeded".to_string())); }
        let deeper = depth.saturating_add(1);
        if let Some(element) = ty.element() {
            // The dimensions, whether there are nulls, and the element's type.
            let mut head = bytes.get(8..).ok_or_else(short)?;
            let sent = word(&mut head)?;
            expect(sent,element.oid(),"array element ","")?;
            // Each element takes up to this much beside its bytes.
            self.room(crate::memory::received_bytes(ty,bytes))?;
            let items = types::Array::recv_with(bytes,sent,|b| self.own_binary(element,b,deeper))?;
            return Ok(Value::Array(element,std::sync::Arc::new(items)));
        }
        let Type::Named(id) = ty else { return types::receive(ty,bytes); };
        if self.range_family(ty).is_some() { return self.range_receive(ty,bytes,deeper); }
        if matches!(self.objects.types.get(&id),Some(Named { kind:Data::Enum(_),.. })) {
            return self.named_value(ty,&Value::Text(types::utf8(bytes)?.to_string()));
        }
        let Some(fields) = self.row_columns(id) else {
            return Err(SqlError::new("0A000","input of anonymous composite types is not implemented".to_string()));
        };
        let mut input = bytes;
        let count = word(&mut input)?;
        if usize::try_from(count).ok() != Some(fields.len()) {
            return Err(SqlError::new("42804",format!("wrong number of columns: {}, expected {}",count,fields.len())));
        }
        let mut parts = Vec::new();
        for (i,f) in fields.iter().enumerate() {
            let array = f.ty.element().is_some();
            let wire = builtin_domains::column_wire(f.domain,f.ty);
            let expected = wire.unwrap_or_else(|| if f.domain != 0 { builtin_domains::wire_oid_or_next(f.domain,array) } else { self.type_oid(f.ty) });
            expect(word(&mut input)?,expected,"",&format!(" in record column {}",i.saturating_add(1)))?;
            let length = word(&mut input)?;
            if length == u32::MAX { parts.push((f.ty,Value::Null)); continue; }
            let (data,rest) = usize::try_from(length).ok().and_then(|n| input.split_at_checked(n)).ok_or_else(short)?;
            input = rest;
            // An `oid` or `reg*` is held as a bigint, but sent as four bytes.
            let value = match (wire,f.ty) {
                (Some(_),Type::Int8) => {
                    let mut data = data;
                    let n = word(&mut data)?;
                    if !data.is_empty() { return Err(improper(i)); }
                    Value::Int8(i64::from(n))
                }
                (Some(_),_) if array => return Err(SqlError::new("0A000",
                    format!("binary input of type {} in a composite type is not supported",self.type_name(f.ty)))),
                _ => self.own_binary(f.ty,data,deeper)?,
            };
            parts.push((f.ty,value));
        }
        if !input.is_empty() { return Err(SqlError::new("22P03","incorrect binary data format".to_string())); }
        self.record_as(id,&fields,&parts,false,depth)
    }
}

fn improper(i: usize) -> SqlError {
    SqlError::new("22P03",format!("improper binary format in record column {}",i.saturating_add(1)))
}
