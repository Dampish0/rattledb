//! `pg_collation_is_visible` and its relatives for operators, operator
//! classes and families: whether the search path finds an object by its bare
//! name. Relations, types and functions answer in `builtin`.

use super::*;

/// The functions here, each of one `oid`.
pub(super) fn known(name: &str) -> bool {
    matches!(name, "pg_collation_is_visible" | "pg_operator_is_visible" | "pg_opclass_is_visible"
        | "pg_opfamily_is_visible" | "pg_conversion_is_visible")
}

impl Engine {
    /// NULL for an OID that no such object has.
    pub(super) fn object_visible(&self, function: &str, oid: u32) -> Value {
        match function {
            "pg_collation_is_visible" => self.collation_visible(oid).map_or(Value::Null, Value::Bool),
            "pg_operator_is_visible" => self.operator_visible(oid).map_or(Value::Null, Value::Bool),
            // None shares its name and access method with another, so one is
            // found when the path has its schema.
            "pg_opclass_is_visible" => self.listed("pg_opclass", oid),
            "pg_opfamily_is_visible" => self.listed("pg_opfamily", oid),
            "pg_conversion_is_visible" => if builtin_rows::has_conversion(oid) { Value::Bool(true) } else { Value::Null },
            _ => Value::Null,
        }
    }

    fn listed(&self, relation: &str, oid: u32) -> Value {
        let id = Value::Int8(i64::from(oid));
        for row in crate::methods::catalog(relation, self.class_extensions()).unwrap_or_default() {
            if row.iter().any(|(name, v)| *name == "oid" && *v == id) {
                let schema = self.class_schema(relation, &row);
                return Value::Bool(schema.map_or(true, |s| self.session_path(true).contains(&s)));
            }
        }
        Value::Null
    }

    pub(super) fn operator_visible(&self, oid: u32) -> Option<bool> {
        let Some(o) = self.objects.operators.get(&oid) else {
            let prefix = format!("{}|", oid);
            let listed = builtin_rows::has_operator(oid)
                || syscat::opclasses::OPERATORS.lines().any(|l| l.starts_with(&prefix));
            return listed.then_some(true);
        };
        let (left, right) = (operators::sig(&o.def.left), operators::sig(&o.def.right));
        // The first schema on the path with this name and these arguments.
        let first = self.session_path(true).into_iter().find(|&space| self.objects.operators.values().any(|p|
            p.schema == space && p.name == o.name && operators::sig(&p.def.left) == left && operators::sig(&p.def.right) == right)
            || space == 11 && builtin_operator(&o.name, left, right));
        Some(first == Some(o.schema))
    }
}

fn builtin_operator(name: &str, left: u32, right: u32) -> bool {
    builtin_rows::operator_named(name, left, right) || syscat::opclasses::OPERATORS.lines().any(|line| {
        let mut parts = line.split('|').skip(1);
        let number = |p: Option<&str>| p.and_then(|n| n.parse::<u32>().ok());
        parts.next() == Some(name) && number(parts.next()) == Some(left) && number(parts.next()) == Some(right)
    })
}
