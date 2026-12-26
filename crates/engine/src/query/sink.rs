//! Where a query puts the rows that it reads, one after the other: into
//! groups, among those that wait for a window, or into the result.
//!
//! The parts of a table that several threads read (see [`super::parallel`])
//! go into one sink each. Merged in the order of the parts, they are what a
//! single one would be after all of the rows.
use super::*;
use std::collections::HashMap;

pub(super) struct Group {
    pub extras: Row,
    pub row: Row,
    pub states: Vec<AggState>,
}

impl Group {
    fn new(row: &[Value], specs: &[AggSpec]) -> Group {
        Group { extras:Vec::new(),row: row.to_vec(), states: specs.iter().map(AggState::new).collect() }
    }

    fn step(&mut self, engine: &Execution, specs: &[AggSpec], row: &[Value], extras: &[Value]) -> Result<(),SqlError> {
        if !extras.is_empty() { self.extras = extras.to_vec(); }
        for (spec, state) in specs.iter().zip(self.states.iter_mut()) { state.step(engine, spec, row,extras)?; }
        Ok(())
    }
}

/// The bytes that a group takes.
fn weight(key: &[u8], row: &[Value], states: usize) -> usize {
    memory::row_bytes(row).saturating_add(key.len()).saturating_add(states.saturating_mul(std::mem::size_of::<AggState>())).saturating_add(KEY)
}

/// What is known about a query's result before it reads any row.
#[derive(Clone,Copy)]
pub(super) struct Shape {
    /// The targets are evaluated for the rows that remain at the end.
    pub late: bool,
    /// How many rows are enough.
    pub enough: usize,
    pub sort: bool,
    /// How many of the first rows in the sort's order are asked for.
    pub top: Option<usize>,
}

pub(super) struct Sink<'p> {
    plan: &'p Plan,
    shape: Shape,
    /// Nothing is lost where the targets are never evaluated for a row.
    bare: bool,
    /// Rows that wait for a window are kept up to the last column that matters.
    ends: usize,
    top: Option<sorting::Top>,
    /// The groups of each grouping set by their keys.
    pub groups: Vec<HashMap<Vec<u8>,Group>>,
    pub pending: Vec<window::Input>,
    /// The rows with their sort keys.
    pub output: Vec<(Row,Row)>,
    /// The values and the key of the last row's group, to use their memory again.
    values: Row,
    key: Vec<u8>,
}

impl<'p> Sink<'p> {
    pub fn new(plan: &'p Plan, shape: Shape, outer: &[Value]) -> Sink<'p> {
        let mut groups = Vec::new();
        for set in &plan.sets {
            let mut found = HashMap::new();
            if set.is_empty() {
                let mut empty = vec![Value::Null; plan.width];
                empty.extend_from_slice(outer);
                found.insert(Vec::new(),Group::new(&empty,&plan.aggregates));
            }
            groups.push(found);
        }
        let ends = if plan.windows.is_empty() || !outer.is_empty() { usize::MAX } else {
            let read = plan.columns_read(plan.width);
            if read.is_empty() { usize::MAX } else { read.iter().rposition(|r| *r).map_or(0,|n| n.saturating_add(1)) }
        };
        let bare = shape.late || plan.targets.iter().all(|t| matches!(t.bound.kind,Kind::Column(_) | Kind::WireColumn(..) | Kind::Const(_)));
        Sink { plan,shape,bare,ends,top: shape.top.map(sorting::Top::new),groups,pending: Vec::new(),output: Vec::new(),
            values: Vec::new(),key: Vec::new() }
    }

    /// Takes a row of the FROM list and leaves it in any state. False once
    /// there are enough.
    pub fn take(&mut self, engine: &Execution, outer: &[Value], input: &mut Row) -> Result<bool, SqlError> {
        engine.engine.check_cancel()?;
        let plan = self.plan;
        input.extend_from_slice(outer);
        if let Some(f) = &plan.filter {
            if !is_true(&eval(engine, f, input, &[])?) { return Ok(true); }
        }
        if !plan.sets.is_empty() {
            self.group(engine,input)?;
        } else if !plan.windows.is_empty() {
            let row: Row = input.drain(..input.len().min(self.ends)).collect();
            engine.charge(&row)?;
            self.pending.push(window::Input { row,finished:vec![Value::Null;plan.extra],set:0,keys:Vec::new() });
        } else if plan.srfs.is_empty() {
            let (item,keys) = if self.bare {
                let keys = plan.sort_keys(engine,input,&[])?;
                if self.top.as_ref().map_or(false,|t| t.misses(&keys,&plan.sort)) { return Ok(true); }
                (if self.shape.late { std::mem::take(input) } else { plan.projected(engine,input)? },keys)
            } else {
                let item = plan.project(engine,input,&[])?;
                if self.top.as_ref().map_or(false,|t| t.misses(&item.1,&plan.sort)) { return Ok(true); }
                item
            };
            engine.charge(&item)?;
            if !keys.is_empty() { engine.hold(memory::row_bytes(&keys))?; }
            self.output.push((item,keys));
            if self.top.as_ref().map_or(false,|t| t.full(self.output.len())) { self.cut(engine); }
        } else {
            plan.emit(engine,input,&mut vec![Value::Null;plan.extra],&mut self.output,self.shape.enough)?;
        }
        Ok(self.output.len() < self.shape.enough)
    }

    /// Drops the rows that can't be among the first any more.
    fn cut(&mut self, engine: &Execution) {
        let Some(top) = self.top.as_mut() else { return; };
        let mut dropped = 0usize;
        for (row,keys) in top.cut(&mut self.output,&self.plan.sort) {
            dropped = dropped.saturating_add(memory::row_bytes(&row)).saturating_add(memory::row_bytes(&keys));
        }
        engine.engine.memory.sub(dropped);
    }

    fn group(&mut self, engine: &Execution, row: &[Value]) -> Result<(),SqlError> {
        let plan = self.plan;
        if plan.group_srfs.is_empty() { return self.step(engine,row,&[]); }
        let mut sets = Vec::new();
        let mut count = 0usize;
        for (slot,f) in &plan.group_srfs {
            let rows = f.rows(engine,row,&[])?;
            count = count.max(rows.len());
            sets.push((*slot,rows));
        }
        let mut extra = vec![Value::Null;plan.extra];
        for n in 0..count {
            engine.engine.check_cancel()?;
            for (slot,rows) in &sets {
                let v = rows.get(n).and_then(|r|r.first()).cloned().unwrap_or(Value::Null);
                window::put(&mut extra,*slot,v)?;
            }
            self.step(engine,row,&extra)?;
        }
        Ok(())
    }

    /// Adds a row to its group in every grouping set.
    fn step(&mut self, engine: &Execution, row: &[Value], extras: &[Value]) -> Result<(),SqlError> {
        let plan = self.plan;
        self.values.clear();
        for b in &plan.group { self.values.push(eval(engine,b,row,extras)?); }
        for (set,found) in plan.sets.iter().zip(self.groups.iter_mut()) {
            self.key.clear();
            for i in set {
                catalog::encode_key_part(self.values.get(*i).ok_or_else(scalar::bad)?,&mut self.key);
            }
            if let Some(g) = found.get_mut(&self.key) {
                g.step(engine,&plan.aggregates,row,extras)?;
                continue;
            }
            engine.hold(weight(&self.key,row,plan.aggregates.len()))?;
            let mut g = Group::new(row, &plan.aggregates);
            g.step(engine,&plan.aggregates,row,extras)?;
            found.insert(self.key.clone(),g);
        }
        Ok(())
    }

    /// Brings the rows that it has into the sort's order, so that sorting
    /// them together with others' has little left to do.
    pub fn arrange(&mut self, engine: &Execution) -> Result<(),SqlError> {
        if self.top.is_some() { self.cut(engine); return Ok(()); }
        if let Some(call) = self.plan.windows.first().filter(|w| self.plan.sets.is_empty() && w.divides(engine.engine)) {
            return call.arrange(std::slice::from_ref(engine),&mut self.pending);
        }
        if self.shape.sort && self.plan.windows.is_empty() && self.plan.sets.is_empty() {
            self.output = sorting::sort(std::mem::take(&mut self.output),&self.plan.sort);
        }
        Ok(())
    }

    /// Adds what `other` got from the rows that come next. `engine` already
    /// counts the memory of both.
    pub fn merge(&mut self, engine: &Execution, other: Sink) -> Result<(),SqlError> {
        for (mine,found) in self.groups.iter_mut().zip(other.groups) {
            if mine.is_empty() { *mine = found; continue; }
            for (key,mut g) in found {
                engine.engine.check_cancel()?;
                let Some(held) = mine.get_mut(&key) else { mine.insert(key,g); continue; };
                for ((spec,a),b) in self.plan.aggregates.iter().zip(held.states.iter_mut()).zip(g.states.iter_mut()) {
                    engine.engine.memory.sub(a.unite(spec,b)?);
                }
                if !key.is_empty() { engine.engine.memory.sub(weight(&key,&g.row,g.states.len())); }
            }
        }
        if self.pending.is_empty() { self.pending = other.pending; } else { self.pending.extend(other.pending); }
        if self.output.is_empty() { self.output = other.output; } else { self.output.extend(other.output); }
        Ok(())
    }
}
