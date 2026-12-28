//! PostgreSQL send/receive formats. The engine's result interface supplies
//! shortest round-trip floats and fixed-point decimal strings.
use super::{utf8, WireError};

fn invalid() -> WireError { WireError::new("22P03", "incorrect binary data format") }

pub fn text(bytes: &[u8]) -> Result<String, WireError> { utf8(bytes) }

pub fn receive(oid: u32, bytes: &[u8]) -> Result<String, WireError> {
    Ok(match oid {
        16 if bytes.len() == 1 => String::from(if bytes.first() == Some(&0) { "f" } else { "t" }),
        21 => i16::from_be_bytes(bytes.try_into().map_err(|_| invalid())?).to_string(),
        23 => i32::from_be_bytes(bytes.try_into().map_err(|_| invalid())?).to_string(),
        20 => i64::from_be_bytes(bytes.try_into().map_err(|_| invalid())?).to_string(),
        26 => u32::from_be_bytes(bytes.try_into().map_err(|_| invalid())?).to_string(),
        700 => (f32::from_be_bytes(bytes.try_into().map_err(|_| invalid())?) as f64).to_string(),
        701 => f64::from_be_bytes(bytes.try_into().map_err(|_| invalid())?).to_string(),
        18 if bytes.len() == 1 => types::char_type::written(bytes.first().copied().unwrap_or(0)),
        19 if bytes.len() >= 64 => return Err(WireError::new("42622", "identifier too long")),
        19 | 25 | 1042 | 1043 => text(bytes)?,
        22 => vector(21, bytes)?,
        30 => vector(26, bytes)?,
        _ => {
            let ty = types::Type::extended(oid).ok_or_else(invalid)?;
            types::format_text(&types::receive(ty, bytes).map_err(|_| invalid())?).ok_or_else(invalid)?
        }
    })
}

/// The text of an `int2vector` or `oidvector`: an array of one dimension that
/// starts at 0 and has no nulls.
fn vector(element: u32, bytes: &[u8]) -> Result<String, WireError> {
    let mut rest = bytes;
    let mut take = |n: usize| -> Result<&[u8], WireError> {
        let (part, more) = rest.split_at_checked(n).ok_or_else(invalid)?;
        rest = more;
        Ok(part)
    };
    let (dimensions, nulls, of) = (receive(23, take(4)?)?, receive(23, take(4)?)?, receive(26, take(4)?)?);
    let (count, lower) = (receive(23, take(4)?)?, receive(23, take(4)?)?);
    if dimensions != "1" || nulls != "0" || of != element.to_string() || lower != "0" { return Err(invalid()); }
    let mut out = String::new();
    // Each item takes bytes of the message, so a false count ends early.
    for _ in 0..count.parse::<usize>().map_err(|_| invalid())? {
        let size = receive(23, take(4)?)?.parse::<usize>().map_err(|_| invalid())?;
        if !out.is_empty() { out.push(' '); }
        out.push_str(&receive(element, take(size)?)?);
    }
    if !take(1).is_err() { return Err(invalid()); }
    Ok(out)
}

fn send_vector(element: u32, value: &str) -> Result<Vec<u8>, WireError> {
    let mut items = Vec::new();
    let mut count = 0i32;
    for item in value.split_ascii_whitespace() {
        let item = send(element, item)?;
        items.extend_from_slice(&i32::try_from(item.len()).map_err(|_| invalid())?.to_be_bytes());
        items.extend_from_slice(&item);
        count = count.checked_add(1).ok_or_else(invalid)?;
    }
    let mut out = Vec::new();
    for n in [1,0,i32::try_from(element).map_err(|_| invalid())?,count,0] { out.extend_from_slice(&n.to_be_bytes()); }
    out.append(&mut items);
    Ok(out)
}

pub fn send(oid: u32, value: &str) -> Result<Vec<u8>, WireError> {
    Ok(match oid {
        16 => vec![u8::from(value == "t")],
        21 => value.parse::<i16>().map_err(|_| invalid())?.to_be_bytes().to_vec(),
        23 => value.parse::<i32>().map_err(|_| invalid())?.to_be_bytes().to_vec(),
        20 => value.parse::<i64>().map_err(|_| invalid())?.to_be_bytes().to_vec(),
        26 => value.parse::<u32>().map_err(|_| invalid())?.to_be_bytes().to_vec(),
        700 => value.parse::<f32>().map_err(|_| invalid())?.to_be_bytes().to_vec(),
        701 => value.parse::<f64>().map_err(|_| invalid())?.to_be_bytes().to_vec(),
        18 => vec![types::char_type::code(value)],
        19 | 25 | 1042 | 1043 => value.as_bytes().to_vec(),
        22 => send_vector(21, value)?,
        30 => send_vector(26, value)?,
        _ if types::Type::extended(oid).is_some() => {
            let ty = types::Type::extended(oid).ok_or_else(invalid)?;
            types::send(&types::parse_text(ty, value).map_err(|_| invalid())?).map_err(|_| invalid())?
        }
        _ => return Err(invalid()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        for (oid, s) in [(16,"t"), (21,"-18"), (23,"456"), (20,"-9876543210"), (26,"4294967295"),
                         (700,"1.5"), (701,"-2.25"), (25,"x"), (1042,"x "), (1043,"y"), (19,"col"), (18,"r"), (18,""), (18,"\\377")] {
            let bytes = send(oid, s).unwrap_or_default();
            assert!(receive(oid, &bytes) == Ok(String::from(s)));
            if !matches!(oid, 19 | 25 | 1042 | 1043) {
                for i in 0..bytes.len() { assert!(receive(oid, bytes.get(..i).unwrap_or_default()).is_err()); }
            }
        }
        for (oid, s) in [(22,""), (22,"1 -2"), (30,"4294967295 0 7")] {
            let bytes = send(oid, s).unwrap_or_default();
            assert!(receive(oid, &bytes) == Ok(String::from(s)));
            for i in 0..bytes.len() { assert!(receive(oid, bytes.get(..i).unwrap_or_default()).is_err()); }
        }
        assert!(receive(22, &[0,0,0,1,0,0,0,0,0,0,0,21,127,255,255,255,0,0,0,0]).is_err());
        assert!(receive(25, &[255]).is_err());
        assert!(receive(19, &[0;64]).is_err());
        assert!(send(1700,"-0.00001200") == Ok(vec![0,1,255,254,64,0,0,8,4,176]));
        assert!(send(1700,"0.00") == Ok(vec![0,0,0,0,0,0,0,2]));
    }
}
