//! What pg_type, pg_constraint and the information schema say about a domain.

use super::*;

/// Where the OID of a domain's NOT NULL constraint goes, after its CHECKs.
pub(crate) const REQUIRED: usize = 255;

/// A column that is declared as `d` itself is: catalogs describe both alike.
pub(super) fn column(d: &named::Domain) -> ColumnDef {
    ColumnDef { collation: 0,physical: Default::default(),generated: None,identity: None,small: false,domain: d.parent,name: String::new(),
        ty: d.ty,max_length: d.modifier,dimensions: u16::from(d.ty.element().is_some()),not_null: false,default: None }
}

/// The type that a domain is over, as pg_type.typbasetype has it.
pub(crate) fn base(db: &Engine,d: &named::Domain) -> u32 { declared(db,d.ty,d.parent) }

/// The modifier of that type. Another domain keeps its own.
pub(super) fn modifier(d: &named::Domain) -> i32 {
    if builtin_domains::user(d.parent) != 0 { -1 } else { column(d).typmod() }
}

/// The row of `information_schema.domains`.
pub(super) fn information(db: &Engine,rows: &mut Rows,t: &named::Named,d: &named::Domain,default: Value) {
    let c = column(d);
    let array = d.ty.element().is_some();
    let parent = db.objects.types.get(&builtin_domains::user(d.parent));
    let own = match parent {
        Some(p) => {
            let of = array && matches!(&p.kind,named::Data::Domain(x) if x.ty.element().is_none());
            Some((db.space_name(p.schema).to_string(),if of { format!("_{}",p.name) } else { p.name.clone() }))
        }
        None => own_type(db,&c).map(|(schema,name)| (schema,if array { format!("_{}",name) } else { name })),
    };
    let database = text(&db.settings.database);
    let kind = if own.is_some() || added(d.ty.element().unwrap_or(d.ty)) { "USER-DEFINED".to_string() }
        else { builtin::format_type(base(db,d),None).unwrap_or_default() };
    let (space,name) = own.unwrap_or_else(|| (if added(d.ty.element().unwrap_or(d.ty)) { "public" } else { "pg_catalog" }.to_string(),
        match builtin_domains::label(d.parent) {
            Some(n) if array => format!("_{}",n),
            Some(n) => n.to_string(),
            None => d.ty.internal_name().to_string(),
        }));
    let mut fields = vec![("domain_catalog",database.clone()),("domain_schema",text(db.space_name(t.schema))),("domain_name",text(&t.name)),
        ("data_type",text(&kind)),("domain_default",default),("udt_catalog",database.clone()),("udt_schema",text(&space)),("udt_name",text(&name)),
        ("dtd_identifier",text("1"))];
    if let Some((schema,name)) = db.collation_name(db.type_collation(&t.kind)) {
        fields.extend([("collation_catalog",database),("collation_schema",text(&schema)),("collation_name",text(&name))]);
    }
    fields.extend(measures(&c,parent.is_some()));
    rows.push(&fields);
}

/// The rows of a domain's constraints in pg_constraint and in
/// `information_schema.check_constraints`.
pub(super) fn constraints(db: &Engine,rows: &mut Rows,oid: u32,t: &named::Named,d: &named::Domain) {
    let over = base(db,d);
    let checks = d.checks.iter().enumerate().map(|(i,(name,e))| (i,name,Some(e)));
    let required = std::iter::once((REQUIRED,&d.rule,None)).filter(|_| d.required);
    if rows.table.name == "check_constraints" {
        if !db.sec().has(db.uid(),db.owner_id(oid),"usage") { return; }
        for (_,name,e) in checks.chain(required) {
            let clause = match e {
                Some(e) => stored(db,Place::Domain(over),e,false).map_or(N,|s| Value::Text(s.0)),
                None => text("VALUE IS NOT NULL"),
            };
            rows.push(&[("constraint_catalog",text(&db.settings.database)),("constraint_schema",text(db.space_name(t.schema))),
                ("constraint_name",text(name)),("check_clause",clause)]);
        }
        return;
    }
    for (i,name,e) in checks.chain(required) {
        rows.push(&[("oid",id(domain_check_oid(oid,i).unwrap_or(0))),("conname",text(name)),("connamespace",id(t.schema)),
            ("contype",text(if e.is_some() { "c" } else { "n" })),("convalidated",B(true)),("conrelid",id(0)),("contypid",id(oid)),
            ("conindid",id(0)),("conparentid",id(0)),("confrelid",id(0)),("confupdtype",text(" ")),("confdeltype",text(" ")),("confmatchtype",text(" ")),
            ("conislocal",B(true)),("coninhcount",I(0)),
            ("conbin",e.and_then(|e| stored(db,Place::Domain(over),e,false)).map_or(N,|s| Value::Text(s.0)))]);
    }
}
