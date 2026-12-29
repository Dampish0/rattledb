//! The rows of a FROM list that a query locks, each with the parts it is made
//! of. This finds them as [`super::joined`] does, with what WHERE asks of two
//! inputs as a join condition. Pairing all rows first and testing WHERE after
//! that would take as much memory as all pairs do.
use super::*;

/// What the rows of the inputs so far are joined for.
struct Around<'a,'e> {
    engine: &'a Execution<'e>,
    outer: &'a [Value],
    load: Load<'a>,
    keep: Keep<'a>,
}

/// One condition that asks for all of `terms`, each of which reads columns as
/// if they followed `skip` others. It leaves out those that can't be moved.
fn all_of(terms: &[&Bound], skip: usize, width: usize) -> Option<Bound> {
    let places: Vec<usize> = (0..skip.saturating_add(width)).map(|i| i.saturating_sub(skip)).collect();
    let mut all = None;
    for t in terms {
        let mut t = (*t).clone();
        if skip != 0 && !relocate(&mut t,&places) { continue; }
        all = Some(match all {
            Some(a) => Bound::new(Kind::And(Box::new(a),Box::new(t)),Type::Bool,0),
            None => t,
        });
    }
    all
}

/// Those of `rows` for which every term can be true. See [`passing`].
fn admitted(engine: &Execution, rows: Tracked, skip: usize, terms: &[&Bound]) -> Result<Tracked,SqlError> {
    if terms.is_empty() { return Ok(rows); }
    let mut kept = Vec::new();
    for one in rows {
        engine.engine.check_cancel()?;
        if admits(engine,terms,skip,&one.1)? { kept.push(one); }
    }
    Ok(kept)
}

/// The rows of `inputs` side by side. Parts of `filter` leave some out; the
/// caller still has to apply all of it. `first` is the place of the first
/// part among the query's row marks.
pub(in super::super) fn beside(e: &Execution, inputs: &[Input], outer: &[Value], filter: Option<&Bound>, first: usize, load: Load, keep: Keep) -> Result<Tracked,SqlError> {
    let mut marks = Vec::with_capacity(inputs.len());
    let mut next = first;
    for input in inputs {
        marks.push(next);
        next = next.saturating_add(input.leaves());
    }
    if let [input] = inputs { return input.tracked(e,outer,outer,first,filter,load,keep); }
    let total = inputs.iter().fold(0usize,|n,i| n.saturating_add(i.width));
    let tests = implied::tests(e,inputs,filter,total,0,outer)?;
    let all = tests.all();
    let Some(found) = usable(e,inputs,outer.is_empty(),&tests,&all,false,0,total)? else { return Ok(Vec::new()); };
    let terms: Vec<&Bound> = found.iter().filter_map(|n| all.get(*n).copied()).collect();
    let at = Around { engine: e,outer,load,keep };
    let Some(order) = linked(inputs,&terms,0) else {
        let written: Vec<(&Input,usize)> = inputs.iter().zip(marks).collect();
        return at.joined(&written,&terms);
    };
    let Moved { taken,terms,.. } = moved_to(inputs,&order,&terms,0,total);
    let terms: Vec<&Bound> = terms.iter().collect();
    let mut moved = Vec::with_capacity(taken.len());
    for (input,n) in taken.into_iter().zip(&order) { moved.push((input,marks.get(*n).copied().unwrap_or(first))); }
    let mut rows = at.joined(&moved,&terms)?;
    // The caller makes the joined row from its parts, as they are written.
    for (parts,_) in &mut rows {
        e.engine.check_cancel()?;
        let mut back: Vec<(usize,Vec<Part>)> = Vec::with_capacity(moved.len());
        let mut rest = std::mem::take(parts);
        for ((input,_),n) in moved.iter().zip(&order) {
            let more = rest.split_off(input.leaves().min(rest.len()));
            back.push((*n,std::mem::replace(&mut rest,more)));
        }
        back.sort_by_key(|b| b.0);
        for (_,own) in back { parts.extend(own); }
    }
    Ok(rows)
}

impl Around<'_,'_> {
    /// `inputs` joined one after the other, each with the place of its first
    /// part among the row marks.
    fn joined(&self, inputs: &[(&Input,usize)], terms: &[&Bound]) -> Result<Tracked,SqlError> {
        let e = self.engine;
        let mut terms = Terms::new(terms);
        let mut rows: Tracked = vec![(Vec::new(),Vec::new())];
        let (mut left,mut before) = (0usize,0usize);
        for (n,(input,mark)) in inputs.iter().enumerate() {
            let ready = terms.ready(left,left.saturating_add(input.width));
            rows = if input.first.lateral() { self.for_each(input,*mark,rows,&ready)? }
                else if n == 0 {
                    let own: Vec<&Bound> = ready.terms.iter().map(|t| t.0).collect();
                    let read = input.tracked(e,self.outer,self.outer,*mark,all_of(&own,0,input.width).as_ref(),self.load,self.keep)?;
                    admitted(e,read,0,&own)?
                } else { self.next(input,*mark,rows,before,Joint::of(input,ready,left))? };
            left = left.saturating_add(input.width);
            before = before.saturating_add(input.leaves());
        }
        Ok(rows)
    }

    /// Joins an input that has rows of its own for each row of `left`.
    fn for_each(&self, input: &Input, mark: usize, left: Tracked, ready: &Ready) -> Result<Tracked,SqlError> {
        let e = self.engine;
        let all: Vec<&Bound> = ready.terms.iter().map(|t| t.0).chain(&ready.guides).collect();
        let mut out = Vec::new();
        for (parts,row) in left {
            let mut context = row.clone();
            context.extend_from_slice(self.outer);
            let held = e.engine.memory.mark();
            let right = input.tracked(e,self.outer,&context,mark,None,self.load,self.keep)?;
            e.engine.memory.release(held);
            for (more,own) in right {
                e.engine.check_cancel()?;
                let mut joined = row.clone();
                joined.extend(own);
                if !admits(e,&all,0,&joined)? { continue; }
                e.charge(&joined)?;
                let mut p = parts.clone();
                p.extend(more);
                out.push((p,joined));
            }
        }
        Ok(out)
    }

    /// Joins `left`, whose rows have `before` parts, to `input`.
    fn next(&self, input: &Input, mark: usize, left: Tracked, before: usize, joint: Joint) -> Result<Tracked,SqlError> {
        let e = self.engine;
        if left.is_empty() { return Ok(left); }
        if let Some(lookups) = &joint.lookups {
            if lookups.by_index(e.engine,left.len(),Also::default())?.is_some() {
                let found = lookups.tracked(e,self.outer,left,before,mark,self.load,self.keep)?;
                return admitted(e,found,0,&joint.unsure());
            }
        }
        let skip = joint.step.left_width;
        let own: Vec<&Bound> = joint.own().iter().map(|t| t.0).collect();
        let read = input.tracked(e,self.outer,self.outer,mark,all_of(&own,skip,input.width).as_ref(),self.load,self.keep)?;
        let read = admitted(e,read,skip,&own)?;
        let mut out = Vec::new();
        joint.step.paired(e,self.outer,left,read,before,&mut out)?;
        admitted(e,out,0,&joint.shaky)
    }
}
