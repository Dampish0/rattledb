//! What `information_schema` says about the system's own tables and views.
//! Their columns are in `metadata::LAYOUT`.

use super::*;
use std::sync::OnceLock;

/// Columns of a fixed length that can be NULL nevertheless.
const OPTIONAL: [(&str,&str); 11] = [("pg_attribute","attstattarget"),("pg_authid","rolvaliduntil"),
    ("pg_publication_rel","prattrs"),("pg_statistic_ext","stxstattarget"),("pg_subscription","subslotname"),
    ("pg_subscription_rel","srsublsn"),("pg_trigger","tgnewtable"),("pg_trigger","tgoldtable"),
    ("sql_implementation_info","integer_value"),("sql_sizing","sizing_id"),("sql_sizing","supported_value")];

/// Columns of a varying length that are never NULL.
const FILLED: [(&str,&str); 24] = [("pg_attrdef","adbin"),("pg_database","datcollate"),("pg_database","datctype"),
    ("pg_default_acl","defaclacl"),("pg_description","description"),("pg_extension","extversion"),
    ("pg_init_privs","initprivs"),("pg_largeobject","data"),("pg_parameter_acl","parname"),("pg_policy","polroles"),
    ("pg_proc","prosrc"),("pg_replication_origin","roname"),("pg_rewrite","ev_action"),("pg_rewrite","ev_qual"),
    ("pg_seclabel","label"),("pg_seclabel","provider"),("pg_shdescription","description"),("pg_shseclabel","label"),
    ("pg_shseclabel","provider"),("pg_statistic_ext","stxkind"),("pg_subscription","subconninfo"),
    ("pg_subscription","subpublications"),("pg_subscription","subsynccommit"),("pg_trigger","tgargs")];

/// The columns of the system's views whose texts have the collation C, as the
/// catalog columns behind them.
const PLAIN: [(&str,&str); 11] = [("pg_available_extensions","installed_version"),("pg_policies","qual"),
    ("pg_policies","with_check"),("pg_roles","rolconfig"),("pg_seclabels","label"),("pg_seclabels","objname"),
    ("pg_seclabels","provider"),("pg_shadow","passwd"),("pg_shadow","useconfig"),("pg_user","useconfig"),
    ("pg_user_mappings","umoptions")];

/// The columns of the information schema that say yes or no and whose name
/// doesn't start with `is_`.
const FLAGS: [&str; 10] = ["as_locator","cycle_option","enforced","identity_cycle","initially_deferred",
    "new_savepoint_level","nulls_distinct","result_cast_as_locator","schema_level_routine","with_hierarchy"];

/// Whether a column of a system table is declared NOT NULL. A view has none.
pub(crate) fn required(kind: &str,table: &str,column: &str,wire: u32) -> bool {
    if kind != "r" { return false; }
    let listed = |list: &[(&str,&str)]| list.iter().any(|(t,c)| *t == table && *c == column);
    if matches!(wire,22 | 30) || syscat::physical::of(wire).len > 0 { !listed(&OPTIONAL) } else { listed(&FILLED) }
}

/// The domain of the information schema that one of its columns has.
fn domain(table: &str,column: &str,wire: u32) -> Option<&'static str> {
    match wire {
        19 if table == "_pg_foreign_table_columns" && matches!(column,"nspname"|"relname"|"attname") => None,
        19 => Some("sql_identifier"),
        23 => Some("cardinal_number"),
        1184 => Some("time_stamp"),
        25 | 1043 if !matches!(column,"is_verified_by"|"is_generated") && (column.starts_with("is_") || FLAGS.contains(&column)) => Some("yes_or_no"),
        25 | 1043 => Some("character_data"),
        _ => None,
    }
}

/// The internal name and the SQL name of each built-in type, `ARRAY` for one.
fn names(wire: u32) -> Option<(&'static str,&'static str)> {
    static NAMES: OnceLock<BTreeMap<u32,(&'static str,&'static str)>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut out = BTreeMap::new();
        for line in metadata::TYPES.lines() {
            let f: Vec<&'static str> = line.split('|').collect();
            if let [oid,name,sql,_,_,element,_,len,..] = f.as_slice() {
                out.insert(int(oid),(*name,if *element != "0" && *len == "-1" { "ARRAY" } else { *sql }));
            }
        }
        out
    }).get(&wire).copied()
}

/// The views that PostgreSQL can write through, with the columns.
fn writable(view: &str,column: &str) -> bool {
    matches!((view,column),("pg_group","groname"|"grosysid"|"") | ("pg_stat_database_conflicts","datid"|"datname"|""))
}

/// Whether the information schema shows the current user a table, or one of
/// its columns: the owner's roles see it, and whoever has a right on it.
pub(crate) fn shown(db: &Engine,t: &Table,column: Option<&str>) -> bool {
    let who = db.uid();
    if owned(db,t) { return true; }
    let any = |kind: &str,name: &str| grants::rights(kind).iter()
        .any(|r| *r != "maintain" && db.allowed(who,t.oid,"table",r,name,false));
    match column {
        Some(name) => any("column",name),
        None => any("table","") || t.columns.iter().any(|c| any("column",&c.name)),
    }
}

/// Whether the current user has the rights of the table's owner. Only then
/// the information schema shows defaults and the text of views.
pub(crate) fn owned(db: &Engine,t: &Table) -> bool { db.sec().has(db.uid(),db.owner_id(t.oid),"usage") }

/// Rows of `tables`, `views` and `columns` for the system's own relations.
pub(crate) fn information(db: &Engine,rows: &mut Rows) -> Result<(),SqlError> {
    let about = rows.table.name.as_str();
    if !matches!(about,"tables"|"views"|"columns") { return Ok(()); }
    for t in db.virtuals.values() {
        let schema = db.space_name(t.schema);
        if !rows.takes_name("table_name",&t.name) || !rows.takes_name("table_schema",schema) { continue; }
        if db.extension_hidden(&t.name) || !shown(db,t,None) { continue; }
        db.check_cancel()?;
        let Some((kind,layout)) = layout(t.oid) else { continue; };
        let catalog = text(&db.settings.database);
        let written = kind == "r" || writable(&t.name,"");
        let base = [("table_catalog",catalog.clone()),("table_schema",text(schema)),("table_name",text(&t.name))];
        let mut fields = base.to_vec();
        match about {
            "tables" => {
                fields.extend([("table_type",text(if kind == "r" { "BASE TABLE" } else { "VIEW" })),
                    ("is_insertable_into",yn(written)),("is_typed",yn(false))]);
                rows.push(&fields);
            }
            "views" if kind == "v" => {
                fields.extend([("check_option",text("NONE")),("is_updatable",yn(written)),("is_insertable_into",yn(written)),
                    ("is_trigger_updatable",yn(false)),("is_trigger_deletable",yn(false)),("is_trigger_insertable_into",yn(false))]);
                rows.push(&fields);
            }
            "columns" => for (n,(c,word)) in t.columns.iter().zip(layout.split_whitespace()).enumerate() {
                if !rows.takes_name("column_name",&c.name) || !shown(db,t,Some(&c.name)) { continue; }
                let wire = word.split_once(':').map_or(0,|(_,w)| int(w));
                let (name,sql) = names(wire).unwrap_or(("",""));
                let over = if t.schema == 13317 { domain(&t.name,&c.name,wire) } else { None };
                let mut c = c.clone();
                if over == Some("yes_or_no") { c.max_length = Some(3); }
                let mut fields = base.to_vec();
                if let Some(over) = over {
                    fields.extend([("domain_catalog",catalog.clone()),("domain_schema",text(schema)),("domain_name",text(over))]);
                    if over == "time_stamp" { fields.push(("datetime_precision",I(2))); }
                }
                // The catalogs keep names and texts in the C collation.
                if matches!(wire,19 | 194 | 1003 | 3361 | 3402 | 5017) || matches!(wire,25 | 1009) && (kind == "r" || t.schema == 13317 || PLAIN.contains(&(t.name.as_str(),c.name.as_str()))) || over.is_some() && wire == 1043 {
                    fields.extend([("collation_catalog",catalog.clone()),("collation_schema",text("pg_catalog")),("collation_name",text("C"))]);
                }
                let place = n.saturating_add(1);
                fields.extend([("udt_catalog",catalog.clone()),("udt_schema",text("pg_catalog")),("udt_name",text(name)),("data_type",text(sql)),
                    ("column_name",text(&c.name)),("ordinal_position",num(place)),("dtd_identifier",text(&place.to_string())),
                    ("is_nullable",yn(!required(kind,&t.name,&c.name,wire))),("is_self_referencing",yn(false)),("is_identity",yn(false)),
                    ("identity_cycle",yn(false)),("is_generated",text("NEVER")),("is_updatable",yn(kind == "r" || writable(&t.name,&c.name)))]);
                if matches!(wire,20 | 21 | 23 | 25 | 700 | 701 | 1043 | 1184 | 1186 | 1700) { fields.extend(measures(&c,false)); }
                rows.push(&fields);
            },
            _ => {}
        }
    }
    Ok(())
}
