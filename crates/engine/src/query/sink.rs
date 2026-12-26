//! Where a query puts the rows that it reads, one after the other: into
//! groups, among those that wait for a window, or into the result.
//!
//! The parts of a table that several threads read (see [`super::parallel`])
//! go into one sink each. Merged in the order of the parts, they are what a
//! single one would be after all of the rows.
use super::*;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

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

/// The place that a free slot names.
const NONE: usize = usize::MAX;

/// The groups of one grouping set, found by their keys. Every row looks for
/// its group, so this does less for it than a `HashMap`: a short key is
/// hashed with two or three multiplications.
pub(super) struct Groups {
    /// In the order in which they came.
    pub list: Vec<(Vec<u8>,Group)>,
    /// The hashes of the keys, each with its group's place in `list`, at the
    /// first free slot from where the hash's last bits point. At least half of
    /// the slots are free, and their number is a power of two.
    slots: Vec<(u64,usize)>,
    /// Clients can't choose keys with equal hashes without knowing these.
    seed: (u64,u64),
}

/// A number that nobody can foresee.
fn drawn(from: &RandomState, n: u8) -> u64 {
    let mut hasher = from.build_hasher();
    hasher.write(&[n]);
    hasher.finish()
}

/// Every bit of both numbers has a part in every bit of the result.
#[inline]
fn mixed(a: u64, b: u64) -> u64 {
    let product = u128::from(a).wrapping_mul(u128::from(b));
    product as u64 ^ (product >> 64) as u64
}

impl Groups {
    fn new() -> Groups {
        let random = RandomState::new();
        Groups { list: Vec::new(),slots: Vec::new(),seed: (drawn(&random,1),drawn(&random,2) | 1) }
    }

    fn hash(&self, key: &[u8]) -> u64 {
        let (first,factor) = self.seed;
        let mut hash = first ^ key.len() as u64;
        let words = key.chunks_exact(8);
        let rest = words.remainder();
        for word in words {
            if let Ok(w) = word.try_into() { hash = mixed(hash ^ u64::from_le_bytes(w),factor); }
        }
        let mut last = 0u64;
        for &b in rest { last = last << 8 | u64::from(b); }
        mixed(hash ^ last,factor)
    }

    /// The group with this key, whose hash is `hash`.
    fn held(&mut self, hash: u64, key: &[u8]) -> Option<&mut Group> {
        let n = self.find(hash,key)?;
        let (_,group) = self.list.get_mut(n)?;
        Some(group)
    }

    fn find(&self, hash: u64, key: &[u8]) -> Option<usize> {
        let mask = self.slots.len().saturating_sub(1);
        let mut at = hash as usize & mask;
        for _ in 0..self.slots.len() {
            let &(h,n) = self.slots.get(at)?;
            if n == NONE { return None; }
            if h == hash && self.list.get(n)?.0.as_slice() == key { return Some(n); }
            at = at.saturating_add(1) & mask;
        }
        None
    }

    /// Adds a group that isn't there yet.
    fn add(&mut self, hash: u64, key: Vec<u8>, group: Group) {
        let place = self.list.len();
        self.list.push((key,group));
        if self.list.len().saturating_mul(2) > self.slots.len() {
            let size = self.slots.len().saturating_mul(2).max(16);
            let before = std::mem::replace(&mut self.slots,vec![(0u64,NONE); size]);
            for (h,n) in before { if n != NONE { self.put(h,n); } }
        }
        self.put(hash,place);
    }

    /// Adds the group, or what it has to the one with the same key.
    fn unite(&mut self, engine: &Execution, specs: &[AggSpec], key: Vec<u8>, mut group: Group) -> Result<(),SqlError> {
        engine.engine.check_cancel()?;
        let hash = self.hash(&key);
        let Some(held) = self.held(hash,&key) else { self.add(hash,key,group); return Ok(()); };
        for ((spec,a),b) in specs.iter().zip(held.states.iter_mut()).zip(group.states.iter_mut()) {
            engine.engine.memory.sub(a.unite(spec,b)?);
        }
        if !key.is_empty() { engine.engine.memory.sub(weight(&key,&group.row,group.states.len())); }
        Ok(())
    }

    fn put(&mut self, hash: u64, place: usize) {
        let mask = self.slots.len().saturating_sub(1);
        let mut at = hash as usize & mask;
        for _ in 0..self.slots.len() {
            if let Some(slot) = self.slots.get_mut(at) {
                if slot.1 == NONE { *slot = (hash,place); return; }
            }
            at = at.saturating_add(1) & mask;
        }
    }
}

/// The bytes that a group takes.
pub(super) fn weight(key: &[u8], row: &[Value], states: usize) -> usize {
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
    /// The groups of each grouping set.
    pub groups: Vec<Groups>,
    pub pending: Vec<window::Input>,
    /// The rows with their sort keys.
    pub output: Vec<(Row,Row)>,
    /// What was computed for the last row's group, and its key, to use their memory again.
    values: Row,
    key: Vec<u8>,
}

impl<'p> Sink<'p> {
    pub fn new(plan: &'p Plan, shape: Shape, outer: &[Value]) -> Sink<'p> {
        let mut groups = Vec::new();
        for set in &plan.sets {
            let mut found = Groups::new();
            if set.is_empty() {
                let mut empty = vec![Value::Null; plan.width];
                empty.extend_from_slice(outer);
                let hash = found.hash(&[]);
                found.add(hash,Vec::new(),Group::new(&empty,&plan.aggregates));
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
        for b in &plan.group {
            // A column is read where it is.
            let made = if eval::there(engine,b,row).is_some() { Value::Null } else { eval(engine,b,row,extras)? };
            self.values.push(made);
        }
        for (set,found) in plan.sets.iter().zip(self.groups.iter_mut()) {
            if set.is_empty() {
                // The one group that there is from the start.
                if let Some(g) = found.list.get_mut(0) {
                    g.1.step(engine,&plan.aggregates,row,extras)?;
                    continue;
                }
            }
            self.key.clear();
            for i in set {
                let b = plan.group.get(*i).ok_or_else(scalar::bad)?;
                let v = match eval::there(engine,b,row) {
                    Some(v) => v,
                    None => self.values.get(*i).ok_or_else(scalar::bad)?,
                };
                catalog::encode_key_part(v,&mut self.key);
            }
            let hash = found.hash(&self.key);
            if let Some(g) = found.held(hash,&self.key) {
                g.step(engine,&plan.aggregates,row,extras)?;
                continue;
            }
            engine.hold(weight(&self.key,row,plan.aggregates.len()))?;
            let mut g = Group::new(row, &plan.aggregates);
            g.step(engine,&plan.aggregates,row,extras)?;
            found.add(hash,self.key.clone(),g);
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

    /// Adds what a group of the only grouping set got from the rows that come
    /// next. `engine` already counts its memory.
    pub fn adopt(&mut self, engine: &Execution, key: Vec<u8>, group: Group) -> Result<(),SqlError> {
        let mine = self.groups.get_mut(0).ok_or_else(scalar::bad)?;
        mine.unite(engine,&self.plan.aggregates,key,group)
    }

    /// Adds what `other` got from the rows that come next. `engine` already
    /// counts the memory of both.
    pub fn merge(&mut self, engine: &Execution, other: Sink) -> Result<(),SqlError> {
        for (mine,found) in self.groups.iter_mut().zip(other.groups) {
            if mine.list.is_empty() { *mine = found; continue; }
            for (key,g) in found.list { mine.unite(engine,&self.plan.aggregates,key,g)?; }
        }
        if self.pending.is_empty() { self.pending = other.pending; } else { self.pending.extend(other.pending); }
        if self.output.is_empty() { self.output = other.output; } else { self.output.extend(other.output); }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every key finds its own group, also after the slots were spread anew,
    /// and the groups stay in the order in which they came.
    #[test]
    fn each_key_has_a_group() {
        let mut keys: Vec<Vec<u8>> = vec![Vec::new()];
        for n in 0..3000i64 {
            let mut key = Vec::new();
            catalog::encode_key_part(&Value::Int8(n * 256),&mut key);
            if n % 3 == 0 { catalog::encode_key_part(&Value::Text("x".repeat((n % 40) as usize)),&mut key); }
            keys.push(key);
        }
        // Keys that only their length tells apart.
        for n in 1..20 { keys.push(vec![0u8; n]); }
        let mut groups = Groups::new();
        for (n,key) in keys.iter().enumerate() {
            let hash = groups.hash(key);
            assert!(groups.find(hash,key).is_none());
            groups.add(hash,key.clone(),Group { extras: Vec::new(),row: vec![Value::Int8(n as i64)],states: Vec::new() });
        }
        for (n,key) in keys.iter().enumerate() {
            let hash = groups.hash(key);
            assert!(groups.find(hash,key) == Some(n));
            assert!(groups.held(hash,key).map(|g| g.row.clone()) == Some(vec![Value::Int8(n as i64)]));
        }
        assert!(groups.find(groups.hash(b"none"),b"none").is_none());
        assert!(groups.slots.len() >= groups.list.len() * 2);
    }

    /// Groups whose hashes are equal are told apart by their keys.
    #[test]
    fn equal_hashes_are_no_match() {
        let mut groups = Groups::new();
        for n in 0..50u8 { groups.add(u64::MAX,vec![n],Group { extras: Vec::new(),row: Vec::new(),states: Vec::new() }); }
        for n in 0..50u8 { assert!(groups.find(u64::MAX,&[n]) == Some(usize::from(n))); }
        assert!(groups.find(u64::MAX,&[50]).is_none());
    }
}
