//! The catalogs' one-byte type `"char"`, held as the text that it prints: a
//! byte above 127 as a backslash and three octal digits, and zero as nothing.

/// The byte that a text stands for: its first one, or the one in octal.
pub fn code(s: &str) -> u8 {
    let bytes = s.as_bytes();
    if let [b'\\', a @ b'0'..=b'7', b @ b'0'..=b'7', c @ b'0'..=b'7'] = bytes {
        return ((a & 7) << 6) | ((b & 7) << 3) | (c & 7);
    }
    bytes.first().copied().unwrap_or(0)
}

/// The text of a byte.
pub fn written(byte: u8) -> String {
    match byte {
        0 => String::new(),
        1..=127 => char::from(byte).to_string(),
        _ => format!("\\{:03o}", byte),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_comes_back() {
        for byte in 0..=255u8 { assert!(code(&written(byte)) == byte); }
        assert!(code("relation") == b'r');
        assert!(code("é") == 0xc3);
        assert!(code("\\141") == b'a');
        assert!(code("\\14") == b'\\');
        assert!(written(255) == "\\377");
    }
}
