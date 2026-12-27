//! The character set encodings: the server is UTF8, and a client may also
//! speak SQL_ASCII, whose bytes pass unconverted, or any of PostgreSQL's
//! encodings that have one byte for a character.
use sqlbase::SqlError;

mod pages;

/// PostgreSQL's encodings by number.
const NAMES: [&str; 42] = [
    "SQL_ASCII", "EUC_JP", "EUC_CN", "EUC_KR", "EUC_TW", "EUC_JIS_2004", "UTF8", "MULE_INTERNAL", "LATIN1",
    "LATIN2", "LATIN3", "LATIN4", "LATIN5", "LATIN6", "LATIN7", "LATIN8", "LATIN9", "LATIN10", "WIN1256", "WIN1258",
    "WIN866", "WIN874", "KOI8R", "WIN1251", "WIN1252", "ISO_8859_5", "ISO_8859_6", "ISO_8859_7", "ISO_8859_8",
    "WIN1250", "WIN1253", "WIN1254", "WIN1255", "WIN1257", "KOI8U", "SJIS", "BIG5", "GBK", "UHC", "GB18030",
    "JOHAB", "SHIFT_JIS_2004",
];

/// A supported encoding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Encoding { SqlAscii, Utf8, Single(Charset) }

/// An encoding with one byte for a character: ASCII, and a page of its own
/// for the other bytes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Charset(usize);

/// `pg_char_to_encoding`: the number of an encoding, supported or not.
/// Case and punctuation don't matter.
pub fn number(name: &str) -> Option<i32> {
    let clean: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    Some(match clean.as_str() {
        "sqlascii" => 0,
        "eucjp" => 1,
        "euccn" => 2,
        "euckr" => 3,
        "euctw" => 4,
        "eucjis2004" => 5,
        "unicode" | "utf8" => 6,
        "muleinternal" => 7,
        "iso88591" | "latin1" => 8,
        "iso88592" | "latin2" => 9,
        "iso88593" | "latin3" => 10,
        "iso88594" | "latin4" => 11,
        "iso88599" | "latin5" => 12,
        "iso885910" | "latin6" => 13,
        "iso885913" | "latin7" => 14,
        "iso885914" | "latin8" => 15,
        "iso885915" | "latin9" => 16,
        "iso885916" | "latin10" => 17,
        "win1256" | "windows1256" => 18,
        "abc" | "tcvn" | "tcvn5712" | "vscii" | "win1258" | "windows1258" => 19,
        "alt" | "win866" | "windows866" => 20,
        "win874" | "windows874" => 21,
        "koi8" | "koi8r" => 22,
        "win" | "win1251" | "windows1251" => 23,
        "win1252" | "windows1252" => 24,
        "iso88595" => 25,
        "iso88596" => 26,
        "iso88597" => 27,
        "iso88598" => 28,
        "win1250" | "windows1250" => 29,
        "win1253" | "windows1253" => 30,
        "win1254" | "windows1254" => 31,
        "win1255" | "windows1255" => 32,
        "win1257" | "windows1257" => 33,
        "koi8u" => 34,
        "mskanji" | "shiftjis" | "sjis" | "win932" | "windows932" => 35,
        "big5" | "win950" | "windows950" => 36,
        "gbk" | "win936" | "windows936" => 37,
        "uhc" | "win949" | "windows949" => 38,
        "gb18030" => 39,
        "johab" => 40,
        "shiftjis2004" => 41,
        _ => return None,
    })
}

/// `pg_encoding_to_char`: the name of the encoding with this number.
pub fn label(number: i32) -> Option<&'static str> {
    NAMES.get(usize::try_from(number).ok()?).copied()
}

/// `pg_encoding_max_length`: the most bytes that a character takes.
pub fn max_length(number: i32) -> Option<i32> {
    Some(match number {
        1 | 2 | 3 | 5 | 40 => 3,
        4 | 6 | 7 | 39 => 4,
        35..=38 | 41 => 2,
        0..=41 => 1,
        _ => return None,
    })
}

impl Encoding {
    pub fn parse(name: &str) -> Option<Encoding> {
        match number(name)? {
            0 => Some(Encoding::SqlAscii),
            6 => Some(Encoding::Utf8),
            code => pages::PAGES.iter().position(|p| p.code == code).map(|at| Encoding::Single(Charset(at))),
        }
    }

    pub fn name(self) -> &'static str {
        match self { Encoding::SqlAscii => "SQL_ASCII", Encoding::Utf8 => "UTF8", Encoding::Single(set) => set.title() }
    }

    /// The character set to convert from and to, if there's one.
    pub fn charset(self) -> Option<Charset> {
        match self { Encoding::Single(set) => Some(set), _ => None }
    }
}

/// The error for an encoding that PostgreSQL has and rattleDB doesn't.
pub fn unsupported(name: &str) -> Option<SqlError> {
    let label = label(number(name)?)?;
    Some(SqlError::new("0A000", format!("encoding \"{}\" is not supported", label)))
}

/// PostgreSQL's 22021 for the character that starts `bytes`.
pub fn invalid(encoding: Encoding, bytes: &[u8]) -> SqlError {
    if encoding == Encoding::Utf8 { sqlbase::invalid_utf8(bytes) } else { sqlbase::invalid_bytes(encoding.name(), 1, bytes) }
}

pub use sqlbase::utf8;

/// 22P05: `character` isn't in the encoding `to`.
fn untranslatable(character: &[u8], from: &str, to: &str) -> SqlError {
    let mut sequence = String::new();
    for &byte in character { sequence.push_str(&format!(" 0x{:02x}", byte)); }
    SqlError::new("22P05", format!(
        "character with byte sequence{} in encoding \"{}\" has no equivalent in encoding \"{}\"", sequence, from, to))
}

impl Charset {
    pub fn title(self) -> &'static str {
        pages::PAGES.get(self.0).map_or("", |p| p.name)
    }

    fn page_code(self) -> i32 {
        pages::PAGES.get(self.0).map_or(-1, |p| p.code)
    }

    /// Text in this encoding as UTF8, or 22P05 for the first byte that has no
    /// character. Zero bytes are kept: the protocol uses them to end strings.
    pub fn to_utf8(self, bytes: &[u8]) -> Result<Vec<u8>, SqlError> {
        let Some(page) = pages::PAGES.get(self.0) else { return Ok(bytes.to_vec()) };
        let mut out = Vec::with_capacity(bytes.len());
        let mut buffer = [0u8; 4];
        for &byte in bytes {
            if byte < 0x80 {
                out.push(byte);
                continue;
            }
            let point = page.upper.get(usize::from(byte & 0x7f)).copied().unwrap_or(0);
            match char::from_u32(u32::from(point)) {
                Some(c) if point != 0 => out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes()),
                _ => return Err(untranslatable(&[byte], page.name, "UTF8")),
            }
        }
        Ok(out)
    }

    /// How many bytes come before the first that has no character.
    pub fn known(self, bytes: &[u8]) -> usize {
        let Some(page) = pages::PAGES.get(self.0) else { return bytes.len() };
        bytes.iter().position(|&b| b >= 0x80 && page.upper.get(usize::from(b & 0x7f)) == Some(&0)).unwrap_or(bytes.len())
    }

    /// UTF8 text in this encoding, or 22P05 for the first character that has
    /// no place there.
    pub fn from_utf8(self, text: &str) -> Result<Vec<u8>, SqlError> {
        let Some(page) = pages::PAGES.get(self.0) else { return Ok(text.as_bytes().to_vec()) };
        let mut out = Vec::with_capacity(text.len());
        for c in text.chars() {
            let point = u32::from(c);
            if point < 0x80 {
                out.push(c as u8);
                continue;
            }
            // Many characters are at the byte of their own number.
            let own = usize::try_from(point.saturating_sub(0x80)).unwrap_or(usize::MAX);
            let at = if page.upper.get(own).is_some_and(|&u| u32::from(u) == point) { Some(own) }
                else { page.upper.iter().position(|&u| u32::from(u) == point) };
            match at.and_then(|at| u8::try_from(at).ok()) {
                Some(at) => out.push(at | 0x80),
                None => {
                    let mut buffer = [0u8; 4];
                    return Err(untranslatable(c.encode_utf8(&mut buffer).as_bytes(), "UTF8", page.name));
                }
            }
        }
        Ok(out)
    }

    /// Text in this encoding rewritten in `to`: PostgreSQL has a few pairs.
    fn directly(self, bytes: &[u8], to: Charset) -> Result<Vec<u8>, SqlError> {
        let (from, target) = (self.page_code(), to.page_code());
        let Some(pair) = pages::PAIRS.iter().find(|p| p.from == from && p.to == target) else {
            return Err(SqlError::new("42883", format!(
                "default conversion function for encoding \"{}\" to \"{}\" does not exist", self.title(), to.title())));
        };
        let mut out = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            let other = if byte < 0x80 { byte } else { pair.upper.get(usize::from(byte & 0x7f)).copied().unwrap_or(0) };
            if other == 0 { return Err(untranslatable(&[byte], self.title(), to.title())); }
            out.push(other);
        }
        Ok(out)
    }
}

/// Checks that `bytes` are text in `encoding`, and counts the characters.
pub fn length(bytes: &[u8], encoding: Encoding) -> Result<usize, SqlError> {
    if encoding == Encoding::Utf8 { return Ok(utf8(bytes)?.chars().count()); }
    match bytes.iter().position(|&b| b == 0) {
        Some(at) => Err(invalid(encoding, bytes.get(at..).unwrap_or(&[]))),
        None => Ok(bytes.len()),
    }
}

/// `bytes`, which are in `from`, rewritten in `to`, as `convert` does.
pub fn convert(bytes: &[u8], from: Encoding, to: Encoding) -> Result<Vec<u8>, SqlError> {
    length(bytes, from)?;
    match (from, to) {
        _ if from == to => Ok(bytes.to_vec()),
        (_, Encoding::SqlAscii) => Ok(bytes.to_vec()),
        // SQL_ASCII declares nothing, so the other side says what the bytes must be.
        (Encoding::SqlAscii, _) => { length(bytes, to)?; Ok(bytes.to_vec()) }
        (Encoding::Single(set), Encoding::Single(other)) => set.directly(bytes, other),
        (Encoding::Single(set), _) => set.to_utf8(bytes),
        (Encoding::Utf8, Encoding::Single(set)) => set.from_utf8(utf8(bytes)?),
        (Encoding::Utf8, Encoding::Utf8) => Ok(bytes.to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(name: &str) -> Charset {
        Encoding::parse(name).and_then(Encoding::charset).unwrap_or(Charset(usize::MAX))
    }

    #[test]
    fn converts_latin1_both_ways() {
        assert!(Encoding::parse("ISO_8859-1") == Encoding::parse("latin1"));
        assert!(set("latin1").to_utf8(b"a\xe9\xff").is_ok_and(|b| b == "a\u{e9}\u{ff}".as_bytes()));
        assert!(set("latin1").from_utf8("a\u{e9}").is_ok_and(|b| b == b"a\xe9"));
        assert!(set("latin1").from_utf8("\u{20ac}").is_err_and(|e| e.code == "22P05"));
        assert!(utf8(b"a\x00").is_err());
    }

    #[test]
    fn every_page_goes_both_ways() {
        let mut pages = 0;
        for code in 0..42 {
            let name = label(code).unwrap_or("");
            assert!(number(name) == Some(code));
            let Some(set) = Encoding::parse(name).and_then(Encoding::charset) else { continue };
            pages += 1;
            assert!(set.title() == name);
            for byte in 1..=255u8 {
                match set.to_utf8(&[byte]) {
                    Ok(text) => assert!(std::str::from_utf8(&text).is_ok_and(|t| set.from_utf8(t).is_ok_and(|b| b == [byte]))),
                    Err(e) => assert!(byte >= 0x80 && e.code == "22P05"),
                }
            }
        }
        assert!(pages == 27);
        assert!(set("win1252").from_utf8("\u{20ac}").is_ok_and(|b| b == b"\x80"));
    }

    #[test]
    fn refuses_what_it_lacks() {
        assert!(Encoding::parse("EUC_JP").is_none());
        assert!(unsupported("euc-jp").is_some_and(|e| e.code == "0A000"));
        assert!(unsupported("nope").is_none());
        let found = |f: &str, t: &str| match (Encoding::parse(f), Encoding::parse(t)) {
            (Some(f), Some(t)) => convert(b"\xc1", f, t).map_err(|e| e.code),
            _ => Err("XX000"),
        };
        assert!(found("koi8r", "win1251") == Ok(b"\xe0".to_vec()));
        assert!(found("latin2", "win1252") == Err("42883"));
    }
}
