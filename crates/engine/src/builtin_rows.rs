//! The built-in rows of `pg_cast`, `pg_operator` and `pg_conversion`.
use super::*;
use Value::{Bool as B, Int4 as I};

/// The conversions that the server can do, as `pg_conversion` lists them:
/// OID, name, source and target encoding.
const CONVERSIONS: [(u32, &str, i32, i32); 68] = [
    (4410, "koi8_r_to_windows_1251", 22, 23),
    (4411, "windows_1251_to_koi8_r", 23, 22),
    (4412, "koi8_r_to_windows_866", 22, 20),
    (4413, "windows_866_to_koi8_r", 20, 22),
    (4414, "windows_866_to_windows_1251", 20, 23),
    (4415, "windows_1251_to_windows_866", 23, 20),
    (4416, "iso_8859_5_to_koi8_r", 25, 22),
    (4417, "koi8_r_to_iso_8859_5", 22, 25),
    (4418, "iso_8859_5_to_windows_1251", 25, 23),
    (4419, "windows_1251_to_iso_8859_5", 23, 25),
    (4420, "iso_8859_5_to_windows_866", 25, 20),
    (4421, "windows_866_to_iso_8859_5", 20, 25),
    (4442, "iso_8859_2_to_windows_1250", 9, 29),
    (4443, "windows_1250_to_iso_8859_2", 29, 9),
    (4454, "utf8_to_koi8_r", 6, 22),
    (4455, "koi8_r_to_utf8", 22, 6),
    (4456, "utf8_to_koi8_u", 6, 34),
    (4457, "koi8_u_to_utf8", 34, 6),
    (4458, "utf8_to_windows_866", 6, 20),
    (4459, "windows_866_to_utf8", 20, 6),
    (4460, "utf8_to_windows_874", 6, 21),
    (4461, "windows_874_to_utf8", 21, 6),
    (4462, "utf8_to_windows_1250", 6, 29),
    (4463, "windows_1250_to_utf8", 29, 6),
    (4464, "utf8_to_windows_1251", 6, 23),
    (4465, "windows_1251_to_utf8", 23, 6),
    (4466, "utf8_to_windows_1252", 6, 24),
    (4467, "windows_1252_to_utf8", 24, 6),
    (4468, "utf8_to_windows_1253", 6, 30),
    (4469, "windows_1253_to_utf8", 30, 6),
    (4470, "utf8_to_windows_1254", 6, 31),
    (4471, "windows_1254_to_utf8", 31, 6),
    (4472, "utf8_to_windows_1255", 6, 32),
    (4473, "windows_1255_to_utf8", 32, 6),
    (4474, "utf8_to_windows_1256", 6, 18),
    (4475, "windows_1256_to_utf8", 18, 6),
    (4476, "utf8_to_windows_1257", 6, 33),
    (4477, "windows_1257_to_utf8", 33, 6),
    (4478, "utf8_to_windows_1258", 6, 19),
    (4479, "windows_1258_to_utf8", 19, 6),
    (4492, "utf8_to_iso_8859_2", 6, 9),
    (4493, "iso_8859_2_to_utf8", 9, 6),
    (4494, "utf8_to_iso_8859_3", 6, 10),
    (4495, "iso_8859_3_to_utf8", 10, 6),
    (4496, "utf8_to_iso_8859_4", 6, 11),
    (4497, "iso_8859_4_to_utf8", 11, 6),
    (4498, "utf8_to_iso_8859_9", 6, 12),
    (4499, "iso_8859_9_to_utf8", 12, 6),
    (4500, "utf8_to_iso_8859_10", 6, 13),
    (4501, "iso_8859_10_to_utf8", 13, 6),
    (4502, "utf8_to_iso_8859_13", 6, 14),
    (4503, "iso_8859_13_to_utf8", 14, 6),
    (4504, "utf8_to_iso_8859_14", 6, 15),
    (4505, "iso_8859_14_to_utf8", 15, 6),
    (4506, "utf8_to_iso_8859_15", 6, 16),
    (4507, "iso_8859_15_to_utf8", 16, 6),
    (4508, "utf8_to_iso_8859_16", 6, 17),
    (4509, "iso_8859_16_to_utf8", 17, 6),
    (4510, "utf8_to_iso_8859_5", 6, 25),
    (4511, "iso_8859_5_to_utf8", 25, 6),
    (4512, "utf8_to_iso_8859_6", 6, 26),
    (4513, "iso_8859_6_to_utf8", 26, 6),
    (4514, "utf8_to_iso_8859_7", 6, 27),
    (4515, "iso_8859_7_to_utf8", 27, 6),
    (4516, "utf8_to_iso_8859_8", 6, 28),
    (4517, "iso_8859_8_to_utf8", 28, 6),
    (4518, "iso_8859_1_to_utf8", 8, 6),
    (4519, "utf8_to_iso_8859_1", 6, 8),
];

fn number(field: &str) -> u32 {
    field.parse().unwrap_or(0)
}

pub(super) fn casts(rows: &mut system::Rows) {
    for line in builtin_objects::casts() {
        if let [oid, source, target, function, context, method] = line.split('|').collect::<Vec<_>>().as_slice() {
            rows.push(&[("oid", system::id(number(oid))), ("castsource", system::id(number(source))),
                ("casttarget", system::id(number(target))), ("castfunc", system::id(number(function))),
                ("castcontext", system::text(context)), ("castmethod", system::text(method))]);
        }
    }
}

pub(super) fn operators(rows: &mut system::Rows) {
    for line in builtin_objects::operators() {
        if let [oid, name, kind, merges, hashes, left, right, result, com, neg, code, rest, join] =
            line.split(' ').collect::<Vec<_>>().as_slice()
        {
            rows.push(&[("oid", system::id(number(oid))), ("oprname", system::text(name)),
                ("oprnamespace", system::id(11)), ("oprowner", system::id(10)), ("oprkind", system::text(kind)),
                ("oprcanmerge", B(*merges == "t")), ("oprcanhash", B(*hashes == "t")),
                ("oprleft", system::id(number(left))), ("oprright", system::id(number(right))),
                ("oprresult", system::id(number(result))), ("oprcom", system::id(number(com))),
                ("oprnegate", system::id(number(neg))), ("oprcode", system::id(number(code))),
                ("oprrest", system::id(number(rest))), ("oprjoin", system::id(number(join)))]);
        }
    }
}

/// Whether `pg_operator` has a built-in row of this OID.
pub(super) fn has_operator(oid: u32) -> bool {
    let prefix = format!("{} ", oid);
    builtin_objects::operators().any(|line| line.starts_with(&prefix))
}

/// The built-in operators of this name: OID, left and right type.
pub(super) fn operators_named(name: &str) -> Vec<(u32, u32, u32)> {
    let mut found: Vec<(u32, u32, u32)> = builtin_objects::operators().filter_map(|line| {
        let parts: Vec<_> = line.split(' ').collect();
        let at = |i: usize| parts.get(i).map_or(0, |p| number(p));
        (parts.get(1) == Some(&name)).then(|| (at(0), at(5), at(6)))
    }).collect();
    for line in syscat::opclasses::OPERATORS.lines() {
        let parts: Vec<_> = line.split('|').collect();
        let at = |i: usize| parts.get(i).map_or(0, |p| number(p));
        if parts.get(1) == Some(&name) && !found.iter().any(|f| f.0 == at(0)) { found.push((at(0), at(2), at(3))); }
    }
    found
}

/// The name of a built-in operator.
pub(super) fn operator_symbol(oid: u32) -> Option<&'static str> {
    let key = oid.to_string();
    let named = |mut parts: std::str::Split<'static, char>| (parts.next() == Some(key.as_str())).then(|| parts.next()).flatten();
    builtin_objects::operators().find_map(|line| named(line.split(' ')))
        .or_else(|| syscat::opclasses::OPERATORS.lines().find_map(|line| named(line.split('|'))))
}

/// Whether a built-in operator has this name and these operand types.
pub(super) fn operator_named(name: &str, left: u32, right: u32) -> bool {
    builtin_objects::operators().any(|line| {
        let mut parts = line.split(' ').skip(1);
        parts.next() == Some(name) && parts.nth(3).map(number) == Some(left) && parts.next().map(number) == Some(right)
    })
}

pub(super) fn conversions(rows: &mut system::Rows) {
    for (oid, name, source, target) in CONVERSIONS {
        rows.push(&[("oid", system::id(oid)), ("conname", system::text(name)), ("connamespace", system::id(11)),
            ("conowner", system::id(10)), ("conforencoding", I(source)), ("contoencoding", I(target)),
            ("conproc", system::id(0)), ("condefault", B(true))]);
    }
}

pub(super) fn has_conversion(oid: u32) -> bool {
    CONVERSIONS.iter().any(|c| c.0 == oid)
}
