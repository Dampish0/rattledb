//! What belongs to each installed extension: the `e` rows of `pg_depend`.
//! They keep pg_dump from writing the members one by one beside its
//! `CREATE EXTENSION`, and `\dx+` lists them.
use super::*;
use types::Type;

const TYPE: u32 = 1247;
const FUNCTION: u32 = 1255;
const RELATION: u32 = 1259;
const ACCESS_METHOD: u32 = 2601;
const LANGUAGE: u32 = 2612;
const OPERATOR_CLASS: u32 = 2616;
const OPERATOR_FAMILY: u32 = 2753;
const DICTIONARY: u32 = 3600;
const TEMPLATE: u32 = 3764;

/// PL/pgSQL is there without being installed.
const PLPGSQL: u32 = 13667;
const PLPGSQL_MEMBERS: [(u32, u32); 4] = [(LANGUAGE, 13671), (FUNCTION, 13668), (FUNCTION, 13669), (FUNCTION, 13670)];

/// The name and the arguments of one of PL/pgSQL's functions, which have no
/// row in `pg_proc` here.
pub(super) fn plpgsql_function(oid: u32) -> Option<(&'static str, &'static str)> {
    Some(match oid {
        13668 => ("plpgsql_call_handler", ""),
        13669 => ("plpgsql_inline_handler", "internal"),
        13670 => ("plpgsql_validator", "oid"),
        _ => return None,
    })
}

/// The operator classes that `ext` adds, and nothing else.
fn alone(ext: &str) -> methods::Installed {
    methods::Installed { btree_gist: ext == "btree_gist", citext: ext == "citext", trgm: ext == "pg_trgm", hstore: ext == "hstore",
        bloom: ext == "bloom", btree_gin: ext == "btree_gin", ltree: ext == "ltree" }
}

/// The OIDs in an access method catalog with these extensions.
fn listed(catalog: &str, with: methods::Installed) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    for row in methods::catalog(catalog, with).unwrap_or_default() {
        for (column, value) in &row {
            if let (&"oid", Value::Int8(n)) = (column, value) { out.extend(u32::try_from(*n).ok()); }
        }
    }
    out
}

impl Engine {
    /// The members of the installed extensions: each one's catalog and OID,
    /// and its extension's OID.
    pub(super) fn extension_members(&self) -> Vec<(u32, u32, u32)> {
        let mut out = Vec::new();
        for (class, oid) in PLPGSQL_MEMBERS { out.push((class, oid, PLPGSQL)); }
        for (oid, ext) in extensions::member_routines() {
            if let Some(e) = self.objects.statistics.extensions.get(ext) { out.push((FUNCTION, oid, e.0)); }
        }
        for (name, e) in self.objects.statistics.extensions.iter() {
            let mut own: Vec<(u32, u32)> = Vec::new();
            for (ext, ty, ..) in extensions::TYPES {
                if ext == name.as_str() { own.extend([(TYPE, ty.oid()), (TYPE, ty.array().oid())]); }
            }
            match name.as_str() {
                crate::tablefunc::NAME => for oid in self.objects.types.keys().copied().filter(|&t| crate::tablefunc::member_type(t)) {
                    own.extend([(TYPE, oid), (TYPE, types::array_oid(oid))]);
                },
                "unaccent" => own.extend([(DICTIONARY, fts::config::UNACCENT_OID), (TEMPLATE, search_configs::UNACCENT_TEMPLATE)]),
                statistics::statements::NAME => for t in self.virtuals.values().filter(|t| t.name.starts_with(statistics::statements::NAME)) {
                    own.push((RELATION, t.oid));
                },
                _ => {}
            }
            let (with, without) = (alone(name), alone(""));
            for (class, catalog) in [(ACCESS_METHOD, "pg_am"), (OPERATOR_CLASS, "pg_opclass"), (OPERATOR_FAMILY, "pg_opfamily")] {
                if !matches!(name.as_str(), "btree_gist" | "citext" | "pg_trgm" | "hstore" | "bloom" | "btree_gin" | "ltree") { continue; }
                let shared = listed(catalog, without);
                own.extend(listed(catalog, with).into_iter().filter(|oid| !shared.contains(oid)).map(|oid| (class, oid)));
            }
            out.extend(own.into_iter().map(|(class, oid)| (class, oid, e.0)));
        }
        out
    }
}
