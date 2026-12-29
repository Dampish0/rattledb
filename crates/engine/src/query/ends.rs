//! `min(x)` and `max(x)` of a whole table or of the rows with one key, where
//! an index has them in the order of `x`: only the rows at its ends count.
//! The aggregates see these alone and give what they would for all of them.
use super::*;
use join::sooner::{self,Lead};

/// How many aggregates are looked up one by one at most.
const MOST: usize = 8;

impl Plan {
    /// The condition on the rows that may hold the least or the greatest
    /// value, and the order that begins with it, for each aggregate. None if
    /// there is another aggregate, or more than one group.
    fn extremes(&self) -> Option<Vec<(Bound,bool,&Bound)>> {
        let one = matches!(self.sets.as_slice(),[set] if set.is_empty()) && self.group.is_empty();
        if !one || !self.joins_only() || !self.marks.is_empty() || self.aggregates.is_empty() || self.aggregates.len() > MOST { return None; }
        let steady = |b: &Bound| repeatable(b) && !b.can_call() && !b.queries();
        if !self.filter.as_ref().map_or(true,steady) { return None; }
        let mut all = Vec::with_capacity(self.aggregates.len());
        for a in &self.aggregates {
            let greatest = match a.func { bind::AggFunc::Min => false, bind::AggFunc::Max => true, _ => return None };
            if a.filter.is_some() || !a.order.is_empty() { return None; }
            let arg = a.arg.as_ref().filter(|b| steady(b))?;
            let there = Bound::new(Kind::IsNull { operand: Box::new(arg.clone()),negated: true },Type::Bool,0);
            let filter = match &self.filter {
                Some(f) => Bound::new(Kind::And(Box::new(f.clone()),Box::new(there)),Type::Bool,0),
                None => there,
            };
            all.push((filter,greatest,arg));
        }
        Some(all)
    }

    /// The index that knows where to find it.
    fn end<'a>(&self, engine: &Execution<'a>, outer: &[Value], (filter,greatest,arg): &(Bound,bool,&Bound)) -> Result<Option<Lead<'a>>,SqlError> {
        // No row is NULL there, so it doesn't matter where the index has these.
        for nulls_first in [*greatest,!*greatest] {
            let key = SortKey { bound: (*arg).clone(),descending: *greatest,nulls_first };
            if let Some(lead) = sooner::lead(engine,&self.inputs,outer,Some(filter),&[key],1)? { return Ok(Some(lead)); }
        }
        Ok(None)
    }

    /// Rows whose least and greatest values are those of all rows that pass
    /// the filter. None if no index tells soon which they are.
    pub(super) fn ends(&self, engine: &Execution, outer: &[Value]) -> Result<Option<Vec<Row>>,SqlError> {
        if !matches!(self.base(engine.engine)?,Some((t,_)) if t.oid >= join::FIRST_USER) { return Ok(None); }
        let Some(all) = self.extremes() else { return Ok(None); };
        let mut rows = Vec::new();
        for one in &all {
            let Some(lead) = self.end(engine,outer,one)? else { return Ok(None); };
            let mut found = Vec::new();
            let done = lead.parts(engine,&mut |tids,_| {
                join::stream_part(engine,&self.inputs,outer,Some(&one.0),self.columns_read(self.width),&lead,tids,&mut |row| {
                    let mut all = row.clone();
                    all.extend_from_slice(outer);
                    if holds(engine,&one.0,&all,&[])? { found.push(std::mem::take(row)); }
                    Ok(true)
                })?;
                Ok(!found.is_empty())
            })?;
            if !done { return Ok(None); }
            rows.append(&mut found);
        }
        Ok(Some(rows))
    }

    /// Shows how `ends` finds the rows. False if it doesn't.
    pub(super) fn explain_ends(&self, planning: &Execution, lines: &mut Vec<String>, depth: usize) -> Result<bool,SqlError> {
        let Some((table,only)) = self.base(planning.engine)?.filter(|(t,_)| t.oid >= join::FIRST_USER) else { return Ok(false); };
        let Some(all) = self.extremes() else { return Ok(false); };
        let mut leads = Vec::with_capacity(all.len());
        for one in &all {
            let Some(lead) = self.end(planning,&[],one)? else { return Ok(false); };
            leads.push(lead);
        }
        explain::node(lines,depth,"Result");
        for (n,lead) in leads.into_iter().enumerate() {
            lines.push(format!("{}InitPlan {}"," ".repeat(depth.saturating_add(2)),n.saturating_add(1)));
            explain::node(lines,depth.saturating_add(8),"Limit");
            explain::scan(planning.engine,lines,depth.saturating_add(14),&self.around(table),join::shown::alias(&self.names,&table.name),
                &lead.into_path(),self.filter.as_ref(),only);
        }
        Ok(true)
    }
}
