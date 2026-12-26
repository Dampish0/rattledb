//! How PostgreSQL stores a value of each built-in type: `typlen`, `typbyval`,
//! `typalign` and `typstorage`, which `pg_attribute` repeats per column.
//! `metadata::TYPES` has them too, in text that would have to be read once
//! per column; a test keeps the two the same.

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Physical {
    /// Bytes, or -1 if they vary.
    pub len: i16,
    pub by_value: bool,
    pub align: &'static str,
    pub storage: &'static str,
}

const fn new(len: i16, by_value: bool, align: &'static str, storage: &'static str) -> Physical {
    Physical { len, by_value, align, storage }
}

/// A type of varying length whose largest part needs `align`.
pub fn varying(align: &'static str) -> Physical { new(-1, false, align, "x") }

pub fn of(oid: u32) -> Physical {
    match oid {
        16 | 18 => new(1, true, "c", "p"),
        19 => new(64, false, "c", "p"),
        21 => new(2, true, "s", "p"),
        27 => new(6, false, "s", "p"),
        23 | 24 | 26 | 28 | 29 | 700 | 1082 | 2202..=2206 | 3734 | 3769 | 4089 | 4096 | 4191 => new(4, true, "i", "p"),
        20 | 701 | 790 | 1083 | 1114 | 1184 | 3220 | 5069 => new(8, true, "d", "p"),
        600 | 1033 | 1186 => new(16, false, "d", "p"),
        601 | 603 => new(32, false, "d", "p"),
        628 | 718 => new(24, false, "d", "p"),
        774 => new(8, false, "i", "p"),
        829 => new(6, false, "i", "p"),
        1266 => new(12, false, "d", "p"),
        2950 => new(16, false, "c", "p"),
        22 | 30 | 3615 | 3642 => new(-1, false, "i", "p"),
        650 | 869 | 1700 => new(-1, false, "i", "m"),
        // path, polygon, record, snapshots, and the ranges and arrays of
        // types that need eight bytes.
        602 | 604 | 210 | 270..=273 | 629 | 719 | 791 | 1016..=1020 | 1022 | 1027 | 1034 | 1115 | 1183 | 1185 | 1187 | 1270
        | 2249 | 2287 | 2949 | 2970 | 3221 | 3908..=3911 | 3926 | 3927 | 4533 | 4534 | 4536 | 5038 | 5039
        | 6152 | 6153 | 6157 => varying("d"),
        _ => varying("i"),
    }
}

/// The columns that every table has beyond its own: name, type and number.
pub const SYSTEM_COLUMNS: [(&str, u32, i32); 6] = [
    ("ctid", 27, -1), ("xmin", 28, -2), ("cmin", 29, -3), ("xmax", 28, -4), ("cmax", 29, -5), ("tableoid", 26, -6),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agrees_with_the_type_catalog() {
        let mut seen = 0;
        for line in crate::metadata::TYPES.lines() {
            let f: Vec<&str> = line.split('|').collect();
            if let [oid, name, _, kind, _, _, _, len, byval, align, storage, ..] = f.as_slice() {
                // Pseudo-types have no columns, a catalog's rows one shape.
                if *kind == "p" || name.starts_with("_pg_") && *align == "d" { continue; }
                let got = of(oid.parse().unwrap());
                let want = (len.parse::<i16>().unwrap(), *byval == "t", *align, *storage);
                assert!((got.len, got.by_value, got.align, got.storage) == want, "{}", line);
                seen += 1;
            }
        }
        assert!(seen > 100);
    }
}
