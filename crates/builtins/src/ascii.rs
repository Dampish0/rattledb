//! `to_ascii()`: letters without their accents, read byte by byte from text in one of four
//! single-byte encodings, as PostgreSQL does. Text here is UTF-8, so that each byte of a
//! letter that isn't ASCII gives a character, which is what PostgreSQL gives too.

/// The characters for the bytes that UTF-8 uses: 128 to 191, then 194 to 244.
const TABLES: [(&str, &str); 4] = [
    ("LATIN1", "                                  cL Y  \"Ca  -R     'u .,      ?AAACEEEEIIII NOOOOOxOUUUUYTBaaaaaaaaaceeeeiiii nooo"),
    ("LATIN2", "                                 A L LS \"SSTZ-ZZ a,l'ls ,sstz\"zzALCCCEEEEIIDDNNOOOOxRUUUUYTBrrraaaalccceeeeiiddnnoo"),
    ("LATIN9", "                                  cL YS sCa  -R     Zu .z   EeY?AAACEEEEIIII NOOOOOxOUUUUYTBaaaaaaaaaceeeeiiii nooo"),
    ("WIN1250", "  ' \"    %S<STZZ `'\"\".--  s>stzz   L A  \"CS  -RZ  ,l'u .,as L\"lzALCCCEEEEIIDDNNOOOOxRUUUUYTBrrraaaalccceeeeiiddnnoo"),
];

/// `s` read as text in the encoding called `encoding`; none if it has no table.
pub fn fold(s: &str, encoding: &str) -> Option<String> {
    let (_, table) = TABLES.iter().find(|t| t.0 == encoding)?;
    let table = table.as_bytes();
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let place = match b { 0..=127 => { out.push(char::from(b)); continue; } 128..=191 => b.saturating_sub(128), _ => b.saturating_sub(130) };
        out.push(table.get(usize::from(place)).map_or(' ', |&c| char::from(c)));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_lose_their_accents() {
        assert!(fold("abc", "LATIN1") == Some("abc".to_string()));
        assert!(fold("\u{e9}", "LATIN1") == Some("AC".to_string()));
        assert!(fold("a", "UTF8").is_none());
        for (_, table) in TABLES { assert!(table.len() == 115); }
    }
}
