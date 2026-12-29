//! Where a query puts the rows that it reads, one after the other: into
//! groups, among those that wait for a window, or into the result.
//!
//! The parts of a table that several threads read (see [`super::parallel`])
//! go into one sink each. Merged in the order of the parts, they are what a
//! single one would be after all of the rows.
use super::*;
use crate::hashing::{self,Seed};

pub(super) struct Group {
    pub extras: Row,
    pub row: Row,
    pub states: Vec<AggState>,
}

impl Group {
    fn new(row: &[Value], specs: &[AggSpec]) -> Group {
        Group { extras:Vec::new(),row: row.to_vec(), states: specs.iter().map(AggState::new).collect() }
    }

    /// `plain` has [`eval::plain`] of each of `specs`.
    fn step(&mut self, engine: &Execution, specs: &[AggSpec], plain: &[Option<eval::Plain>], row: &[Value], extras: &[Value]) -> Result<(),SqlError> {
        if !extras.is_empty() { self.extras = extras.to_vec(); }
        for ((spec, plain), state) in specs.iter().zip(plain).zip(self.states.iter_mut()) {
            match plain {
                Some(plain) => state.count_in(engine,spec,plain,row)?,
                None => state.step(engine,spec,row,extras)?,
            }
        }
        Ok(())
    }
}

/// The place that a free slot names.
const NONE: usize = usize::MAX;

/// The groups of one grouping set, found by their keys. Every row looks for
/// its group, so this does less for it than a `HashMap` (see [`hashing`]).
pub(super) struct Groups {
    /// In the order in which they came.
    pub list: Vec<(Vec<u8>,Group)>,
    /// The hashes of the keys, each with its group's place in `list`, at the
    /// first free slot from where the hash's last bits point. At least half of
    /// the slots are free, and their number is a power of two.
    slots: Vec<(u64,usize)>,
    seed: Seed,
    /// Every key is one whole number or NULL. Then the slots have the numbers
    /// themselves in place of the hashes, so that a row finds its group
    /// without its key being written or compared.
    whole: bool,
    /// The place of the group whose key is NULL, if `whole`.
    null: Option<usize>,
}

impl Groups {
    fn new() -> Groups {
        Groups { list: Vec::new(),slots: Vec::new(),seed: Seed::draw(),whole: false,null: None }
    }

    fn hash(&self, key: &[u8]) -> u64 { self.seed.bytes(key) }

    /// Where the search for the slot with `mark` begins.
    #[inline]
    fn home(&self, mark: u64) -> usize { if self.whole { self.seed.number(mark) as usize } else { mark as usize } }

    /// The place of the group of `v`, if the groups are `whole`.
    #[inline]
    fn seek(&self, v: &Value) -> Option<usize> {
        let Some(number) = hashing::whole(v) else { return if v.is_null() { self.null } else { None }; };
        let mark = number as u64;
        let mask = self.slots.len().saturating_sub(1);
        let mut at = self.home(mark) & mask;
        for _ in 0..self.slots.len() {
            let &(m,n) = self.slots.get(at)?;
            if n == NONE { return None; }
            if m == mark { return Some(n); }
            at = at.saturating_add(1) & mask;
        }
        None
    }

    /// Adds the group of `v`, which isn't there yet, if they are `whole`.
    fn insert(&mut self, v: &Value, key: Vec<u8>, group: Group) {
        match hashing::whole(v) {
            Some(n) => self.add(n as u64,key,group),
            None if v.is_null() => {
                self.null = Some(self.list.len());
                self.list.push((key,group));
            }
            None => {
                self.widen();
                let hash = self.hash(&key);
                self.add(hash,key,group);
            }
        }
    }

    /// From now on, finds the groups by the bytes of their keys.
    fn widen(&mut self) {
        if !self.whole { return; }
        self.whole = false;
        self.null = None;
        self.slots = vec![(0u64,NONE); self.list.len().saturating_mul(2).checked_next_power_of_two().unwrap_or(0).max(16)];
        for n in 0..self.list.len() {
            if let Some((key,_)) = self.list.get(n) {
                let hash = self.hash(key);
                self.put(hash,n);
            }
        }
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
        self.widen();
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
        let mut at = self.home(hash) & mask;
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
    /// The same of the groups, where nobody else needs one of them.
    pub first: Option<usize>,
}

pub(super) struct Sink<'p> {
    plan: &'p Plan,
    shape: Shape,
    /// Nothing is lost where the targets are never evaluated for a row.
    pub bare: bool,
    /// Rows that wait for a window are kept up to the last column that matters.
    ends: usize,
    top: Option<sorting::Top>,
    /// The groups of each grouping set.
    pub groups: Vec<Groups>,
    pub pending: Vec<window::Input>,
    /// How many of the pending rows are in parts that the first window call
    /// has arranged, and their keys if it gave them for all of these.
    pub arranged: usize,
    pub sorted: Option<sorting::Sorted>,
    /// The rows with their sort keys.
    pub output: Vec<(Row,Row)>,
    /// What was computed for the last row's group, and its key, to use their memory again.
    values: Row,
    key: Vec<u8>,
    /// How to step the aggregates that are simple.
    plain: Vec<Option<eval::Plain>>,
    /// The columns that the sort keys are, if they are nothing else.
    slots: Option<Vec<usize>>,
    /// Groups that came after all others and are still arrays of totals.
    pub waiting: Option<super::vector::Found>,
    /// Whether any other row or group came here.
    pub filled: bool,
}

impl<'p> Sink<'p> {
    pub fn new(plan: &'p Plan, shape: Shape, outer: &[Value]) -> Sink<'p> {
        let mut groups = Vec::new();
        for set in &plan.sets {
            let mut found = Groups::new();
            if let [n] = set.as_slice() { found.whole = plan.group.get(*n).map_or(false,|b| hashing::numbered(b.ty)); }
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
        Sink { plan,shape,bare,ends,top: shape.top.map(sorting::Top::new),groups,pending: Vec::new(),arranged: 0,sorted: None,output: Vec::new(),
            values: Vec::new(),key: Vec::new(),plain: plan.aggregates.iter().map(eval::plain).collect(),
            slots: plan.sort.iter().map(|k| k.bound.kind.column_slot()).collect(),waiting: None,filled: false }
    }

    /// Takes a row of the FROM list and leaves it in any state. False once
    /// there are enough.
    pub fn take(&mut self, engine: &Execution, outer: &[Value], input: &mut Row) -> Result<bool, SqlError> {
        engine.engine.check_cancel()?;
        self.filled = true;
        let plan = self.plan;
        input.extend_from_slice(outer);
        if let Some(f) = &plan.filter {
            if !holds(engine, f, input, &[])? { return Ok(true); }
        }
        if !plan.sets.is_empty() {
            self.group(engine,input)?;
        } else if !plan.windows.is_empty() {
            let row: Row = input.drain(..input.len().min(self.ends)).collect();
            engine.charge(&row)?;
            self.pending.push(window::Input { row,finished:Vec::new(),set:0,keys:Vec::new() });
        } else if plan.srfs.is_empty() {
            if let (true,Some(top),Some(slots)) = (self.bare && engine.missing.is_empty(),&self.top,&self.slots) {
                if top.misses_at(input,&plan.sort,slots) { return Ok(true); }
            }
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

    /// The sort keys of a row that has enough before it already: another one
    /// that isn't before this one isn't needed.
    pub fn bound(&self) -> Option<&Row> { self.top.as_ref().and_then(|t| t.last()) }

    /// Whether `need` of its rows are certainly before all that come later,
    /// if none of those is before `edge`: the values of the first sort keys,
    /// or of all of them if `whole`.
    pub fn settled(&self, need: usize, edge: &[Value], whole: bool) -> bool {
        if self.output.len() < need { return false; }
        let mut before = 0usize;
        for (_,keys) in &self.output {
            let order = compare_keys(keys.get(..edge.len()).unwrap_or_default(),edge,&self.plan.sort);
            if order == Ordering::Less || whole && order == Ordering::Equal { before = before.saturating_add(1); }
        }
        before >= need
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
                    g.1.step(engine,&plan.aggregates,&self.plain,row,extras)?;
                    continue;
                }
            }
            if let (true,[n]) = (found.whole,set.as_slice()) {
                let b = plan.group.get(*n).ok_or_else(scalar::bad)?;
                let v = match eval::there(engine,b,row) {
                    Some(v) => v,
                    None => self.values.get(*n).ok_or_else(scalar::bad)?,
                };
                if let Some((_,g)) = found.seek(v).and_then(|n| found.list.get_mut(n)) {
                    g.step(engine,&plan.aggregates,&self.plain,row,extras)?;
                    continue;
                }
                let mut key = Vec::new();
                catalog::encode_key_part(v,&mut key);
                engine.hold(weight(&key,row,plan.aggregates.len()))?;
                let mut g = Group::new(row,&plan.aggregates);
                g.step(engine,&plan.aggregates,&self.plain,row,extras)?;
                found.insert(v,key,g);
                continue;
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
                g.step(engine,&plan.aggregates,&self.plain,row,extras)?;
                continue;
            }
            engine.hold(weight(&self.key,row,plan.aggregates.len()))?;
            let mut g = Group::new(row, &plan.aggregates);
            g.step(engine,&plan.aggregates,&self.plain,row,extras)?;
            found.add(hash,self.key.clone(),g);
        }
        Ok(())
    }

    /// Brings the rows that it has into the sort's order, so that sorting
    /// them together with others' has little left to do.
    pub fn arrange(&mut self, engine: &Execution) -> Result<(),SqlError> {
        if self.top.is_some() { self.cut(engine); return Ok(()); }
        if let Some(call) = self.plan.windows.first().filter(|w| self.plan.sets.is_empty() && w.divides(engine.engine)) {
            self.sorted = call.arrange(std::slice::from_ref(engine),&mut self.pending)?;
            self.arranged = self.pending.len();
            return Ok(());
        }
        if self.shape.sort && self.plan.windows.is_empty() && self.plan.sets.is_empty() {
            self.output = sorting::sort(std::mem::take(&mut self.output),&self.plan.sort);
        }
        Ok(())
    }

    /// Adds what a group of the only grouping set got from the rows that come
    /// next. `engine` already counts its memory.
    pub fn adopt(&mut self, engine: &Execution, key: Vec<u8>, group: Group) -> Result<(),SqlError> {
        self.filled = true;
        let mine = self.groups.get_mut(0).ok_or_else(scalar::bad)?;
        mine.unite(engine,&self.plan.aggregates,key,group)
    }

    /// Adds what `other` got from the rows that come next. `engine` already
    /// counts the memory of both.
    pub fn merge(&mut self, engine: &Execution, other: Sink) -> Result<(),SqlError> {
        self.filled = self.filled || other.filled;
        for (mine,found) in self.groups.iter_mut().zip(other.groups) {
            if mine.list.is_empty() { *mine = found; continue; }
            for (key,g) in found.list { mine.unite(engine,&self.plan.aggregates,key,g)?; }
        }
        if !other.pending.is_empty() {
            let mine = std::mem::take(&mut self.sorted).filter(|s| s.len() == self.pending.len());
            self.sorted = if self.pending.is_empty() { other.sorted } else { mine.zip(other.sorted).and_then(|(a,b)| a.followed(b)) };
            self.arranged = self.arranged.saturating_add(other.arranged);
            if self.pending.is_empty() { self.pending = other.pending; } else { self.pending.extend(other.pending); }
        }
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

    /// Groups found by a number stay the same ones when their keys are
    /// written out to find them.
    #[test]
    fn whole_numbers_and_their_keys_agree() {
        let group = |n: i64| Group { extras: Vec::new(),row: vec![Value::Int8(n)],states: Vec::new() };
        let key = |v: &Value| { let mut key = Vec::new(); catalog::encode_key_part(v,&mut key); key };
        let mut groups = Groups::new();
        groups.whole = true;
        assert!(groups.seek(&Value::Null).is_none());
        for n in -500..500i64 {
            let v = Value::Int8(n * 4096);
            assert!(groups.seek(&v).is_none());
            groups.insert(&v,key(&v),group(n));
            if n == 0 { groups.insert(&Value::Null,key(&Value::Null),group(9999)); }
        }
        for n in -500..500i64 {
            let place = groups.seek(&Value::Int8(n * 4096));
            assert!(place.and_then(|p| groups.list.get(p)).map(|g| g.1.row.clone()) == Some(vec![Value::Int8(n)]));
        }
        assert!(groups.seek(&Value::Int4(4096)) == groups.seek(&Value::Int8(4096)));
        assert!(groups.seek(&Value::Null) == Some(501));
        groups.widen();
        for v in [Value::Int8(-500 * 4096),Value::Null,Value::Int8(499 * 4096)] {
            let hash = groups.hash(&key(&v));
            let own = groups.held(hash,&key(&v)).map(|g| g.row.clone());
            assert!(own == Some(vec![match v { Value::Int8(n) => Value::Int8(n / 4096),_ => Value::Int8(9999) }]));
        }
    }
}
