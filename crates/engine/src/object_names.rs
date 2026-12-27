//! What an object of the system catalogs is called: the sentence that
//! `pg_describe_object()` gives and the exact name that `pg_identify_object()` gives.
//!
//! Both read the catalogs' own rows, so that built-in and user objects need no
//! separate treatment. Names of events in event triggers belong to `event_objects`.
use super::*;
use system::{quote, Sought};
use types::Value;

type Res<T> = Result<T,SqlError>;

/// One row of a catalog, read by the names of its columns.
pub(super) struct Entry { names: Vec<String>, row: Row }

impl Entry {
    fn value(&self, column: &str) -> Option<&Value> { self.names.iter().position(|n| n == column).and_then(|i| self.row.get(i)) }

    pub(super) fn text(&self, column: &str) -> String { self.value(column).and_then(types::format_text).unwrap_or_default() }

    pub(super) fn number(&self, column: &str) -> i64 { self.text(column).parse().unwrap_or(0) }

    pub(super) fn id(&self, column: &str) -> u32 { u32::try_from(self.number(column)).unwrap_or(0) }

    pub(super) fn is(&self, column: &str) -> bool { matches!(self.value(column),Some(Value::Bool(true))) }
}

/// A kind of object that a name, or a schema and a name, tells apart.
struct Simple { class: i64, catalog: &'static str, name: &'static str, space: &'static str, kind: &'static str }

const SIMPLE: [Simple; 20] = [
    Simple { class: 2615, catalog: "pg_namespace", name: "nspname", space: "", kind: "schema" },
    Simple { class: 2612, catalog: "pg_language", name: "lanname", space: "", kind: "language" },
    Simple { class: 2601, catalog: "pg_am", name: "amname", space: "", kind: "access method" },
    Simple { class: 1260, catalog: "pg_authid", name: "rolname", space: "", kind: "role" },
    Simple { class: 1262, catalog: "pg_database", name: "datname", space: "", kind: "database" },
    Simple { class: 1213, catalog: "pg_tablespace", name: "spcname", space: "", kind: "tablespace" },
    Simple { class: 3079, catalog: "pg_extension", name: "extname", space: "", kind: "extension" },
    Simple { class: 3466, catalog: "pg_event_trigger", name: "evtname", space: "", kind: "event trigger" },
    Simple { class: 1417, catalog: "pg_foreign_server", name: "srvname", space: "", kind: "server" },
    Simple { class: 2328, catalog: "pg_foreign_data_wrapper", name: "fdwname", space: "", kind: "foreign-data wrapper" },
    Simple { class: 6104, catalog: "pg_publication", name: "pubname", space: "", kind: "publication" },
    Simple { class: 3456, catalog: "pg_collation", name: "collname", space: "collnamespace", kind: "collation" },
    Simple { class: 2607, catalog: "pg_conversion", name: "conname", space: "connamespace", kind: "conversion" },
    Simple { class: 3381, catalog: "pg_statistic_ext", name: "stxname", space: "stxnamespace", kind: "statistics object" },
    Simple { class: 3600, catalog: "pg_ts_dict", name: "dictname", space: "dictnamespace", kind: "text search dictionary" },
    Simple { class: 3601, catalog: "pg_ts_parser", name: "prsname", space: "prsnamespace", kind: "text search parser" },
    Simple { class: 3764, catalog: "pg_ts_template", name: "tmplname", space: "tmplnamespace", kind: "text search template" },
    Simple { class: 3602, catalog: "pg_ts_config", name: "cfgname", space: "cfgnamespace", kind: "text search configuration" },
    Simple { class: 2616, catalog: "pg_opclass", name: "opcname", space: "opcnamespace", kind: "operator class" },
    Simple { class: 2753, catalog: "pg_opfamily", name: "opfname", space: "opfnamespace", kind: "operator family" },
];

/// What belongs to a relation and has a name of its own there.
struct Part { class: i64, catalog: &'static str, name: &'static str, relation: &'static str, kind: &'static str }

const PARTS: [Part; 3] = [
    Part { class: 2618, catalog: "pg_rewrite", name: "rulename", relation: "ev_class", kind: "rule" },
    Part { class: 2620, catalog: "pg_trigger", name: "tgname", relation: "tgrelid", kind: "trigger" },
    Part { class: 3256, catalog: "pg_policy", name: "polname", relation: "polrelid", kind: "policy" },
];

/// Kinds of objects that PostgreSQL knows and that this server never has.
const ABSENT: [(i64,&str); 10] = [(1261,"role membership"),(2602,"operator of access method"),(2603,"function of access method"),
    (826,"default acl"),(1418,"user mapping"),(6106,"publication relation"),(6237,"publication namespace"),(6243,"parameter ACL"),
    (3576,"transform"),(6100,"subscription")];

fn relation_kind(code: &str) -> &'static str {
    match code {
        "r" | "p" => "table",
        "i" | "I" => "index",
        "S" => "sequence",
        "t" => "toast table",
        "v" => "view",
        "m" => "materialized view",
        "c" => "composite type",
        "f" => "foreign table",
        _ => "relation",
    }
}

fn unsupported(class: i64) -> SqlError { SqlError::new("XX000",format!("unsupported object class: {}",class)) }

impl Engine {
    /// The row of the system catalog `catalog` whose `column` is `oid`.
    pub(super) fn catalog_row(&self, catalog: &str, column: &str, oid: i64) -> Res<Option<Entry>> {
        Ok(self.catalog_entries(catalog,column,oid)?.into_iter().next())
    }

    fn catalog_entries(&self, catalog: &str, column: &str, oid: i64) -> Res<Vec<Entry>> {
        let mut found = Vec::new();
        let Some(table) = self.virtuals.get(&namespace::key(11,catalog)) else { return Ok(found); };
        let Some(at) = table.columns.iter().position(|c| c.name == column) else { return Ok(found); };
        let mut sought = Sought::default();
        sought.add(table,at,vec![Value::Int8(oid)]);
        for row in self.catalog_rows(table,&sought)? {
            if !matches!(row.get(at),Some(Value::Int8(n)) if *n == oid) { continue; }
            found.push(Entry { names: table.columns.iter().map(|c| c.name.clone()).collect(), row });
        }
        Ok(found)
    }

    /// The name of a relation's column by its number.
    fn attribute_name(&self, relation: i64, part: i64) -> Res<Option<String>> {
        let all = self.catalog_entries("pg_attribute","attrelid",relation)?;
        Ok(all.iter().find(|e| e.number("attnum") == part && !e.is("attisdropped")).map(|e| e.text("attname")))
    }

    fn object_space(&self, id: u32) -> String {
        if id == temporary::TEMP { "pg_temp".to_string() } else { self.space_name(id).to_string() }
    }

    /// A name with its schema, unless the search path has that schema.
    fn path_name(&self, space: u32, name: &str) -> String {
        if self.path_ids(true).contains(&space) { quote(name) } else { format!("{}.{}",quote(self.space_name(space)),quote(name)) }
    }

    fn full_name(&self, space: u32, name: &str) -> String { format!("{}.{}",quote(&self.object_space(space)),quote(name)) }

    fn method_name(&self, oid: u32) -> Res<String> {
        Ok(self.catalog_row("pg_am","oid",i64::from(oid))?.map_or(String::new(),|r| r.text("amname")))
    }

    /// `table t`, as descriptions name a relation.
    fn relation_description(&self, oid: i64) -> Res<Option<String>> {
        let Some(row) = self.catalog_row("pg_class","oid",oid)? else { return Ok(None); };
        let kind = row.text("relkind");
        let name = if kind == "c" { self.path_name(row.id("relnamespace"),&row.text("relname")) } else { self.reg_name(2205,row.id("oid")) };
        Ok(Some(format!("{} {}",relation_kind(&kind),name)))
    }

    fn relation_identity(&self, oid: i64) -> Res<Option<String>> {
        Ok(self.catalog_row("pg_class","oid",oid)?.map(|r| self.full_name(r.id("relnamespace"),&r.text("relname"))))
    }

    /// A type as identities spell it: always with its schema, but for the names that are SQL's own.
    fn type_identity(&self, oid: u32) -> Res<String> {
        let mut oid = oid;
        let mut suffix = "";
        for _ in 0..2 {
            let Some(row) = self.catalog_row("pg_type","oid",i64::from(oid))? else { break; };
            let (name,element) = (row.text("typname"),row.id("typelem"));
            if suffix.is_empty() && (row.text("typcategory") == "A" || oid == 2287) && element != 0 && name.starts_with('_') {
                suffix = "[]";
                oid = element;
                continue;
            }
            let own = matches!(oid,16 | 20 | 21 | 23 | 114 | 700 | 701 | 1042 | 1043 | 1083 | 1114 | 1184 | 1186 | 1266 | 1560 | 1562 | 1700);
            let name = if own { self.reg_name(2206,oid) } else { self.full_name(row.id("typnamespace"),&name) };
            return Ok(format!("{}{}",name,suffix));
        }
        Ok("???".to_string())
    }

    fn type_identities(&self, oids: &str) -> Res<String> {
        let mut names = Vec::new();
        for t in oids.split_whitespace() { names.push(self.type_identity(t.parse().unwrap_or(0))?); }
        Ok(names.join(","))
    }

    /// What `pg_describe_object` says; none if there is no such object.
    pub(super) fn object_description(&self, class: i64, oid: i64, part: i32) -> Res<Option<String>> {
        if class == 0 && oid == 0 && part == 0 { return Ok(None); }
        if let Some(s) = SIMPLE.iter().find(|s| s.class == class) {
            let Some(row) = self.catalog_row(s.catalog,"oid",oid)? else { return Ok(None); };
            let name = row.text(s.name);
            let name = if s.space.is_empty() { name } else { self.path_name(row.id(s.space),&name) };
            let of = match class { 2616 => row.id("opcmethod"), 2753 => row.id("opfmethod"), _ => 0 };
            let of = if of == 0 { String::new() } else { format!(" for access method {}",self.method_name(of)?) };
            return Ok(Some(format!("{} {}{}",s.kind,name,of)));
        }
        if let Some(p) = PARTS.iter().find(|p| p.class == class) {
            let Some(row) = self.catalog_row(p.catalog,"oid",oid)? else { return Ok(None); };
            let relation = self.relation_description(row.number(p.relation))?.unwrap_or_default();
            return Ok(Some(format!("{} {} on {}",p.kind,row.text(p.name),relation)));
        }
        if ABSENT.iter().any(|a| a.0 == class) { return Ok(None); }
        let label = |oid: u32| self.reg_name(2206,oid);
        if class == 1259 {
            if part == 0 { return self.relation_description(oid); }
            let (Some(column),Some(relation)) = (self.attribute_name(oid,i64::from(part))?,self.relation_description(oid)?) else { return Ok(None); };
            return Ok(Some(format!("column {} of {}",column,relation)));
        }
        let catalog = match class {
            1247 => "pg_type", 1255 => "pg_proc", 2617 => "pg_operator", 2605 => "pg_cast", 2604 => "pg_attrdef",
            2606 => "pg_constraint", 2613 => "pg_largeobject_metadata",
            _ => return Err(unsupported(class)),
        };
        if class == 1255 && u32::try_from(oid).is_ok_and(|id| extension_members::plpgsql_function(id).is_some()) {
            return Ok(Some(format!("function {}",self.reg_name(2202,u32::try_from(oid).unwrap_or(0)))));
        }
        let Some(row) = self.catalog_row(catalog,"oid",oid)? else { return Ok(None); };
        let id = row.id("oid");
        Ok(Some(match class {
            1247 => format!("type {}",label(id)),
            1255 => format!("function {}",self.reg_name(2202,id)),
            2617 => format!("operator {}",self.reg_name(2204,id)),
            2605 => format!("cast from {} to {}",label(row.id("castsource")),label(row.id("casttarget"))),
            2604 => {
                let relation = row.number("adrelid");
                let column = self.attribute_name(relation,row.number("adnum"))?.unwrap_or_default();
                format!("default value for column {} of {}",column,self.relation_description(relation)?.unwrap_or_default())
            }
            2606 => match row.number("conrelid") {
                0 => format!("constraint {}",row.text("conname")),
                relation => format!("constraint {} on {}",row.text("conname"),self.relation_description(relation)?.unwrap_or_default()),
            },
            _ => format!("large object {}",id),
        }))
    }

    /// The type, schema, name and identity that `pg_identify_object` gives. Of an object that
    /// doesn't exist only the type is known.
    pub(super) fn object_identity(&self, class: i64, oid: i64, part: i32) -> Res<Row> {
        let row = |kind: &str, space: Option<u32>, name: Option<&str>, identity: String| vec![Value::Text(kind.to_string()),
            space.map_or(Value::Null,|s| Value::Text(quote(self.space_name(s)))),name.map_or(Value::Null,|n| Value::Text(quote(n))),Value::Text(identity)];
        let missing = |kind: &str| Ok(vec![Value::Text(kind.to_string()),Value::Null,Value::Null,Value::Null]);
        if let Some(s) = SIMPLE.iter().find(|s| s.class == class) {
            let Some(e) = self.catalog_row(s.catalog,"oid",oid)? else { return missing(s.kind); };
            let name = e.text(s.name);
            if s.space.is_empty() { return Ok(row(s.kind,None,Some(&name),quote(&name))); }
            let space = e.id(s.space);
            let of = match class { 2616 => e.id("opcmethod"), 2753 => e.id("opfmethod"), _ => 0 };
            let of = if of == 0 { String::new() } else { format!(" USING {}",quote(&self.method_name(of)?)) };
            return Ok(row(s.kind,Some(space),Some(&name),format!("{}{}",self.full_name(space,&name),of)));
        }
        if let Some(p) = PARTS.iter().find(|p| p.class == class) {
            let Some(e) = self.catalog_row(p.catalog,"oid",oid)? else { return missing(p.kind); };
            let relation = self.relation_identity(e.number(p.relation))?.unwrap_or_default();
            return Ok(row(p.kind,None,None,format!("{} on {}",quote(&e.text(p.name)),relation)));
        }
        if let Some(a) = ABSENT.iter().find(|a| a.0 == class) { return missing(a.1); }
        let (catalog,kind) = match class {
            1259 => ("pg_class","relation"), 1247 => ("pg_type","type"), 1255 => ("pg_proc","routine"), 2617 => ("pg_operator","operator"),
            2605 => ("pg_cast","cast"), 2604 => ("pg_attrdef","default value"), 2606 => ("pg_constraint","constraint"),
            2613 => ("pg_largeobject_metadata","large object"),
            _ => return Err(unsupported(class)),
        };
        let column = if class == 1259 && part != 0 { " column" } else { "" };
        let Some(e) = self.catalog_row(catalog,"oid",oid)? else { return missing(kind); };
        Ok(match class {
            1259 => {
                let kind = format!("{}{}",relation_kind(&e.text("relkind")),column);
                let (space,name) = (e.id("relnamespace"),e.text("relname"));
                let mut identity = self.full_name(space,&name);
                if part != 0 {
                    let Some(column) = self.attribute_name(oid,i64::from(part))? else { return missing(&kind); };
                    identity = format!("{}.{}",identity,quote(&column));
                }
                row(&kind,Some(space),Some(&name),identity)
            }
            1247 => row(kind,Some(e.id("typnamespace")),Some(&e.text("typname")),self.type_identity(e.id("oid"))?),
            1255 => {
                let kind = match e.text("prokind").as_str() { "a" => "aggregate", "p" => "procedure", _ => "function" };
                let space = e.id("pronamespace");
                let args = self.type_identities(&e.text("proargtypes").rsplit('=').next().unwrap_or("").replace(|c: char| !c.is_ascii_digit()," "))?;
                row(kind,Some(space),None,format!("{}({})",self.full_name(space,&e.text("proname")),args))
            }
            2617 => {
                let space = e.id("oprnamespace");
                let side = |oid: u32| if oid == 0 { Ok("NONE".to_string()) } else { self.type_identity(oid) };
                let (left,right) = (side(e.id("oprleft"))?,side(e.id("oprright"))?);
                row(kind,Some(space),None,format!("{}.{}({},{})",quote(&self.object_space(space)),e.text("oprname"),left,right))
            }
            2605 => row(kind,None,None,format!("({} AS {})",self.type_identity(e.id("castsource"))?,self.type_identity(e.id("casttarget"))?)),
            2604 => {
                let relation = e.number("adrelid");
                let column = self.attribute_name(relation,e.number("adnum"))?.unwrap_or_default();
                row(kind,None,None,format!("for {}.{}",self.relation_identity(relation)?.unwrap_or_default(),quote(&column)))
            }
            2606 => {
                let name = quote(&e.text("conname"));
                let space = Some(e.id("connamespace"));
                match e.number("conrelid") {
                    0 => row("domain constraint",space,None,format!("{} on {}",name,self.type_identity(e.id("contypid"))?)),
                    relation => row("table constraint",space,None,format!("{} on {}",name,self.relation_identity(relation)?.unwrap_or_default())),
                }
            }
            _ => row(kind,None,None,quote(&oid.to_string())),
        })
    }
}
