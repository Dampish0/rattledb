//! Which columns of a query have a user's domain, so that a view or a table
//! made of it has it too. Whatever computes a value gives the base type.
use super::*;
use sql::{Expr,ExprKind};

impl Engine {
    /// The domain that the item `expr`, bound as `b`, has or is an array of,
    /// or 0. `columns` are those that `b` refers to.
    pub(super) fn domain_of(&self,b: &Bound,expr: &Expr,columns: &[join::Slot]) -> u32 {
        if let ExprKind::Cast { type_name,.. } = &expr.kind {
            // Not `cast_type`, which counts as a use of the type.
            let id = match stored_types::pin_of(&type_name.name) {
                Some(pin) => pin.oid,
                None if builtin_domains::lookup(&type_name.name).is_some() || self.plain_type(type_name).is_some() => 0,
                None => self.named(&type_name.name).map_or(0,|(id,_)| id),
            };
            return if self.domain_chain(id).is_empty() { 0 } else { id };
        }
        match (&b.kind,&expr.kind) {
            (Kind::Column(i) | Kind::WireColumn(i,_),ExprKind::Column { .. }) => columns.get(*i).map_or(0,|c| c.domain),
            // A field of a composite value.
            (Kind::Column(i) | Kind::WireColumn(i,_),ExprKind::Function { name,.. }) if name.starts_with("#field") =>
                columns.get(*i).map_or(0,|c| c.domain),
            (Kind::Call(name,row),ExprKind::Function { .. }) if name.starts_with("#attr") => {
                let field = name.strip_prefix("#attr").and_then(|n| n.parse::<usize>().ok());
                let of = row.first().and_then(|r| self.row_columns(r.ty.oid()));
                field.zip(of).and_then(|(i,of)| of.get(i).map(|f| f.domain)).unwrap_or(0)
            },
            // The type that all alternatives have. If they differ, it's a base type.
            (Kind::Coalesce(bound) | Kind::Extreme { args: bound,.. },ExprKind::Function { args,.. }) => self.shared_domain(bound.iter().collect(),args.iter().collect(),columns),
            (Kind::Case { whens,else_result: Some(other) },ExprKind::Case { whens: written,else_result: Some(last),.. }) => {
                let mut bound: Vec<&Bound> = whens.iter().map(|w| &w.1).collect();
                let mut exprs: Vec<&Expr> = written.iter().map(|w| &w.result).collect();
                bound.push(other);
                exprs.push(last);
                self.shared_domain(bound,exprs,columns)
            }
            (Kind::Call(call,bound),ExprKind::Function { name,args,.. }) if call == "array" && name == "array" => {
                let id = self.shared_domain(bound.iter().collect(),args.iter().collect(),columns);
                // There is no array of a domain over an array here.
                if self.domain_chain(id).last().map_or(false,|d| d.2.ty.element().is_none()) { id } else { 0 }
            }
            (Kind::Scalar(plan),_) => plan.targets.first().filter(|t| t.bound.ty == b.ty).map_or(0,|t| t.domain),
            // An element of an array of the domain.
            (Kind::Call(name,args),ExprKind::Function { .. }) if name.trim_start_matches("#ext") == "#geti" => match args.first() {
                Some(Bound { kind: Kind::Column(i),ty,.. }) if ty.element() == Some(b.ty) =>
                    columns.get(*i).map(|c| c.domain).filter(|&id| self.domain_chain(id).last().map_or(false,|d| d.2.ty == b.ty)).unwrap_or(0),
                _ => 0,
            },
            _ => 0,
        }
    }

    /// The domain that each of these has, or 0.
    fn shared_domain(&self,bound: Vec<&Bound>,exprs: Vec<&Expr>,columns: &[join::Slot]) -> u32 {
        if bound.len() != exprs.len() { return 0; }
        let mut found = None;
        for (b,e) in bound.into_iter().zip(exprs) {
            let id = self.domain_of(b,e,columns);
            if id == 0 || found.map_or(false,|f| f != id) { return 0; }
            found = Some(id);
        }
        found.unwrap_or(0)
    }

    /// The type that keeps the values of the domain `id` in a column of this
    /// type where a new constraint can't check them: the domain itself, or
    /// one over it. `None` if the column has none or has the domain directly.
    pub(super) fn buried(&self,ty: Type,domain: u32,id: u32) -> Option<u32> {
        self.buried_in(ty,domain,id,false,0)
    }

    fn buried_in(&self,ty: Type,domain: u32,id: u32,inside: bool,depth: u32) -> Option<u32> {
        if depth > named::DEPTH { return None; }
        let next = depth.saturating_add(1);
        if domain != 0 {
            let chain = self.domain_chain(domain);
            let direct = chain.last().map_or(false,|d| d.2.ty == ty);
            if chain.iter().any(|d| d.0 == id) { return if direct && !inside { None } else { Some(domain) }; }
        }
        let Type::Named(of) = ty.element().unwrap_or(ty) else { return None; };
        match self.objects.types.get(&of).map(|t| (&t.kind,&t.domains)) {
            Some((named::Data::Range(r),_)) => self.buried_in(r.subtype,r.domain,id,true,next),
            Some((named::Data::Multirange(range),_)) => self.buried_in(Type::Named(*range),0,id,true,next),
            Some((named::Data::Composite(fields),domains)) =>
                fields.iter().zip(domains).find_map(|(f,d)| self.buried_in(f.1,*d,id,true,next)),
            Some(_) => None,
            None => self.tables.of(of).and_then(|t| t.columns.iter().find_map(|c| self.buried_in(c.ty,c.domain,id,true,next))),
        }
    }

    /// Give each column of a domain the length or precision that it has.
    pub(super) fn domain_sizes(&self,columns: &mut [ColumnDef]) {
        for c in columns.iter_mut() {
            if builtin_domains::user(c.domain) == 0 { continue; }
            if let Some((_,_,d)) = self.domain_chain(c.domain).last() { c.max_length = d.modifier; }
        }
    }
}
