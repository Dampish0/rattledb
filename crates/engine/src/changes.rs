//! `WITH` queries that write. Every writer runs once, whether or not the body
//! reads what it returns. All of them, and the body, see the tables as they
//! were before the first one: a table that is read after a writer changed it
//! is copied first.
use super::*;
use std::sync::{Arc,Mutex};

#[derive(Default)]
pub(super) struct Changes {
    pub results:BTreeMap<String,(Option<Vec<join::Slot>>,Vec<Row>)>,
    /// By table, and whether without those that inherit from it.
    pub prior:BTreeMap<(u32,bool),Vec<Row>>,
    /// While the statement is only described: the relations and the WITH
    /// queries that the part being described reads.
    pub read:RefCell<BTreeSet<u32>>,
    pub used:RefCell<BTreeSet<String>>,
    /// The tables and events whose BEFORE STATEMENT triggers have fired.
    begun:BTreeSet<(u32,&'static str)>,
    /// While the statements of a WITH run: what they leave for its end.
    pub waiting:Option<settle::Rest>,
}

impl Changes {
    /// Make this a new one. Most routines leave nothing here.
    pub fn renew(&mut self) {
        let Changes { results, prior, read, used, begun, waiting } = self;
        if !results.is_empty() { results.clear(); }
        if !prior.is_empty() { prior.clear(); }
        if !read.get_mut().is_empty() { read.get_mut().clear(); }
        if !used.get_mut().is_empty() { used.get_mut().clear(); }
        if !begun.is_empty() { begun.clear(); }
        if waiting.is_some() { *waiting = None; }
    }

    /// Note that a query reads a table. Says whether it reads the copy.
    pub fn reads(&self,of:(u32,bool)) -> Result<bool,SqlError> {
        self.read.try_borrow_mut().map_err(|_|no_transaction())?.insert(of.0);
        Ok(self.prior.contains_key(&of))
    }

    /// Whether the BEFORE STATEMENT triggers of this event are still to fire.
    pub fn begins(&mut self,table:u32,op:&'static str) -> bool { self.waiting.is_none() || self.begun.insert((table,op)) }
}

/// What one of the WITH queries, or the body, needs.
struct Part {
    /// The tables that it may write, with those below a view.
    writes:Vec<u32>,
    /// None if that can't be told from its text.
    reads:Option<BTreeSet<u32>>,
    /// The WITH queries that it reads.
    uses:Vec<usize>,
}

/// The rows of a table that a statement writes, as they were before its first
/// write. Subqueries that run between its writes read them here. Until then,
/// and for a statement that writes a single row after they ran, it is empty
/// and the table itself is read.
#[derive(Clone,Default)]
pub(super) struct Image(Arc<Mutex<Option<Arc<Vec<Row>>>>>);

impl PartialEq for Image {
    fn eq(&self,other:&Self) -> bool { Arc::ptr_eq(&self.0,&other.0) }
}

impl std::fmt::Debug for Image {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Image") }
}

impl Image {
    pub fn rows(&self) -> Result<Option<Arc<Vec<Row>>>,SqlError> {
        Ok(self.0.lock().map_err(|_|no_transaction())?.clone())
    }
}

/// What the running statement has to keep of the tables that it writes.
#[derive(Default)]
pub(super) struct Images {
    /// A subquery being bound runs between writes.
    between:bool,
    /// The statement inserts one row, so its checks run before every write.
    pub single:bool,
    written:BTreeSet<u32>,
    /// With what the references ask for of the system columns.
    made:BTreeMap<(u32,bool),(Image,u8)>,
    /// The statement's command number, or 0 if it wasn't given one.
    pub command:u64,
    /// The statement is a MERGE.
    pub merge:bool,
    /// The number of the WITH whose statements run now.
    shared:Option<u64>,
    /// The table being written has a trigger that may write to any other one
    /// before a row is written.
    hooked:bool,
    /// Something that runs between the writes reads tables as they were.
    looks:bool,
    /// The tables as they were, for a transaction with a view of its own.
    /// The images serve the others, and temporary tables.
    view:Option<store::SnapshotGuard>,
}

impl Images {
    /// Make this a new one. Most routines leave nothing here.
    pub fn renew(&mut self) {
        let Images { between, single, written, made, command, merge, shared, hooked, looks, view } = self;
        if !written.is_empty() { written.clear(); }
        if !made.is_empty() { made.clear(); }
        *between = false;
        *single = false;
        *command = 0;
        *merge = false;
        *shared = None;
        *hooked = false;
        *looks = false;
        *view = None;
    }
}

impl Engine {
    /// Run a statement that writes with images of its own.
    pub(super) fn writing<T>(&mut self,single:bool,run:impl FnOnce(&mut Engine) -> Result<T,SqlError>) -> Result<T,SqlError> {
        let command=self.journal.begin(self.images.get_mut().shared,false);
        let around=self.images.get_mut();
        // The statements of one WITH all read what it began with.
        let view=if around.shared.is_some() { around.view.clone() } else { None };
        let saved=std::mem::replace(around,Images { single,command,view,..Images::default() });
        let result=run(self);
        self.journal.end();
        *self.images.get_mut()=saved;
        result
    }

    /// The tables whose rows a statement that names this one may write.
    pub(super) fn reaches(&self,oid:u32) -> Result<Vec<u32>,SqlError> {
        let table=self.trigger_table(oid)?;
        let mut written=self.family(table);
        let mut work:Vec<u32>=table.view.iter().flat_map(|v|v.dependencies.iter().copied()).collect();
        while let Some(oid)=work.pop() {
            if written.contains(&oid) { continue; }
            written.push(oid);
            if let Some(t)=self.tables.of(oid) {
                written.extend(self.family(t));
                if let Some(v)=&t.view { work.extend(v.dependencies.iter().copied()); }
            }
        }
        Ok(written)
    }

    /// Bind expressions that are evaluated while `table` is being written.
    pub(super) fn between_writes<T>(&self,table:&Table,bind:impl FnOnce() -> Result<T,SqlError>) -> Result<T,SqlError> {
        let written=self.reaches(table.oid)?;
        let hooked=self.hooks(&written);
        let before={
            let mut images=self.images.try_borrow_mut().map_err(|_|no_transaction())?;
            images.written.extend(written);
            images.hooked|=hooked;
            std::mem::replace(&mut images.between,true)
        };
        let result=bind();
        self.images.try_borrow_mut().map_err(|_|no_transaction())?.between=before;
        result
    }

    /// Whether a trigger runs before the rows of one of these are written.
    fn hooks(&self,tables:&[u32]) -> bool {
        self.objects.triggers.values().any(|(t,_)| (t.before || t.instead) && tables.contains(&t.table_oid))
    }

    /// `hooks` for all that a statement naming this table may write.
    pub(super) fn hooked(&self,table:&Table) -> Result<bool,SqlError> {
        if !self.objects.triggers.values().any(|(t,_)| t.before || t.instead) { return Ok(false); }
        Ok(self.hooks(&self.reaches(table.oid)?))
    }

    /// Whether a trigger runs before the statement finds its rows.
    pub(super) fn preceded(&self,table:&Table) -> bool {
        self.objects.triggers.values().any(|(t,_)| t.before && !t.row && t.table_oid==table.oid)
    }

    /// Whether the running statement inserts one row that no trigger precedes.
    /// Its checks need no other view than the newest one.
    pub(super) fn lone(&self,table:&Table) -> Result<bool,SqlError> {
        Ok(self.images.try_borrow().map_err(|_|no_transaction())?.single && !self.hooked(table)?)
    }

    /// The running statement needs the tables as they are before its first
    /// write. Called before `take_images`.
    pub(super) fn will_look(&self) -> Result<(),SqlError> {
        self.images.try_borrow_mut().map_err(|_|no_transaction())?.looks=true;
        Ok(())
    }

    /// Whether what is read in the transaction's view is all of this table:
    /// the rows of a temporary one are elsewhere.
    fn viewed(&self,oid:u32) -> Result<bool,SqlError> {
        let slot=self.batch.try_borrow().map_err(|_|no_transaction())?;
        // A statement that is only described reads nothing.
        let Some(tx)=slot.as_ref() else { return Ok(true); };
        if !tx.private_writer() { return Ok(false); }
        Ok(!self.family(self.trigger_table(oid)?).into_iter().any(|t| tx.temp.contains(t)))
    }

    /// Whether the statement reads this table between its writes to it.
    pub(super) fn overlaps(&self,oid:u32) -> Result<bool,SqlError> {
        let images=self.images.try_borrow().map_err(|_|no_transaction())?;
        Ok(images.between && images.written.contains(&oid))
    }

    /// Run something between two writes that reads what the statement began with.
    pub(super) fn as_before<T>(&self,run:impl FnOnce() -> Result<T,SqlError>) -> Result<T,SqlError> {
        let kept=self.images.try_borrow().map_err(|_|no_transaction())?.view.is_some();
        if kept { self.beside_rows(true,run) } else { run() }
    }

    /// Run the part of a statement that finds and locks its rows, after the
    /// triggers that precede it.
    pub(super) fn finding<T>(&self,run:impl FnOnce() -> Result<T,SqlError>) -> Result<T,SqlError> {
        let back=self.go_back()?;
        let result=run();
        self.go_on(back)?;
        result
    }

    /// The start of `finding`, for what needs all of the engine.
    pub(super) fn go_back(&self) -> Result<bool,SqlError> {
        let back=self.images.try_borrow().map_err(|_|no_transaction())?.view.is_some() && !self.reading.open.get() && !self.confined();
        if back { self.look_back()?; self.reading.open.set(true); }
        Ok(back)
    }

    /// Its end, also after an error.
    pub(super) fn go_on(&self,back:bool) -> Result<(),SqlError> {
        if !back { return Ok(()); }
        self.reading.open.set(false);
        if let Some(tx)=self.batch.try_borrow_mut().map_err(|_|no_transaction())?.as_mut() { tx.join_view(); }
        Ok(())
    }

    /// Read from the view that the running statement keeps, if it does.
    pub(super) fn look_back(&self) -> Result<(),SqlError> {
        let images=self.images.try_borrow().map_err(|_|no_transaction())?;
        let Some(view)=&images.view else { return Ok(()); };
        if let Some(tx)=self.batch.try_borrow_mut().map_err(|_|no_transaction())?.as_mut() { tx.look_back(view)?; }
        Ok(())
    }

    fn keep_view(&self) -> Result<(),SqlError> {
        let mut images=self.images.try_borrow_mut().map_err(|_|no_transaction())?;
        if !images.looks || images.view.is_some() || self.confined() { return Ok(()); }
        if let Some(tx)=self.batch.try_borrow_mut().map_err(|_|no_transaction())?.as_mut() { images.view=tx.keep_view()?; }
        Ok(())
    }

    /// The image of a table with, or for true without, those that inherit from it.
    pub(super) fn image(&self,of:(u32,bool),system:u8) -> Result<Option<Image>,SqlError> {
        let mut images=self.images.try_borrow_mut().map_err(|_|no_transaction())?;
        if !images.between || !images.hooked && !images.written.contains(&of.0) || of.0<16384 || self.viewed(of.0)? { return Ok(None); }
        let made=images.made.entry(of).or_default();
        made.1=made.1.max(system);
        Ok(Some(made.0.clone()))
    }

    /// Fill the images. The statement's first write follows.
    pub(super) fn take_images(&self) -> Result<(),SqlError> {
        self.keep_view()?;
        let images:Vec<_>=self.images.try_borrow().map_err(|_|no_transaction())?.made.iter().map(|(&of,i)|(of,i.clone())).collect();
        for ((oid,only),(image,system)) in images {
            if image.rows()?.is_some() { continue; }
            let table=self.input_table(oid)?;
            let mut rows=Vec::new();
            for part in self.members(table,only) {
                for (tid,mut row) in part.scan(&*self.tx()?,self.cancel.as_deref())? {
                    system_columns::extend(&*self.tx()?,part.table,system,tid,&mut row)?;
                    rows.push(row);
                }
            }
            *image.0.lock().map_err(|_|no_transaction())?=Some(Arc::new(rows));
        }
        Ok(())
    }

    fn publish_change(&self,c:&sql::Cte,columns:Option<Vec<Column>>,rows:Vec<Row>) -> Result<(),SqlError> {
        let mut slots = None;
        if let Some(cols) = columns {
            if c.columns.len()>cols.len() {
                return Err(SqlError::at("42P10",format!("WITH query \"{}\" has {} columns available but {} columns specified",
                    c.name.name,cols.len(),c.columns.len()),c.name.position));
            }
            let mut list = Vec::new();
            for (i,col) in cols.into_iter().enumerate() {
                let ty = match self.user_parameter(col.type_oid) { Some((ty,_)) => ty, None => parameter_type(col.type_oid)? };
                list.push(join::Slot { name:c.columns.get(i).map_or(col.name,|id|id.name.clone()),
                    table:c.name.name.clone(),ty,
                    wire:Some(col.type_oid).filter(|&oid| matches!(oid,22 | 30) || builtin_domains::is_wire(oid)),typmod:col.type_modifier,origin:None,domain:0 });
            }
            slots = Some(list);
        }
        self.memory.add(crate::memory::rows_bytes(&rows))?;
        let mut frame = self.changes.try_borrow_mut().map_err(|_|no_transaction())?;
        if frame.results.insert(c.name.name.clone(),(slots,rows)).is_some() {
            return Err(SqlError::at("42712",format!("WITH query name \"{}\" specified more than once",c.name.name),c.name.position));
        }
        Ok(())
    }

    /// The plan of a query of the WITH that writes nothing. One that can read
    /// itself is planned as a query's own WITH, which knows how.
    fn read_plan(&self,c:&sql::Cte) -> Result<query::Plan,SqlError> {
        if !c.recursive { return self.plan(&c.query,None,None); }
        let name = c.name.name.replace('"',"\"\"");
        let Some(Statement::Select(mut query)) = sql::parse(&format!("SELECT * FROM \"{}\"",name))?.pop() else { return Err(no_transaction()); };
        query.ctes = vec![c.clone()];
        self.plan(&query,None,None)
    }

    /// Check the entire statement before invoking any triggers or defaults.
    pub(super) fn describe_changes(&self,ctes:&[sql::Cte],body:&Statement) -> Result<Option<Vec<Column>>,SqlError> {
        Ok(self.outline(ctes,body)?.0)
    }

    /// The columns of the result, and what each query and then the body needs.
    fn outline(&self,ctes:&[sql::Cte],body:&Statement) -> Result<(Option<Vec<Column>>,Vec<Part>),SqlError> {
        if matches!(body,Statement::Merge(_)) && ctes.iter().any(|c| c.recursive) {
            return Err(SqlError::new("42601","WITH RECURSIVE is not supported for MERGE statement".to_string()));
        }
        let saved = std::mem::take(&mut *self.changes.try_borrow_mut().map_err(|_|no_transaction())?);
        let result = (|| {
            let mut parts = Vec::new();
            for c in ctes {
                let cols = match &c.change {
                    Some(stmt) => self.analyze(stmt)?,
                    None => Some(self.result_columns(&self.read_plan(c)?)),
                };
                parts.push(self.part(ctes,c.change.as_deref())?);
                self.publish_change(c,cols,Vec::new())?;
            }
            let columns = self.analyze(body)?;
            parts.push(self.part(ctes,Some(body))?);
            Ok((columns,parts))
        })();
        *self.changes.try_borrow_mut().map_err(|_|no_transaction())? = saved;
        result
    }

    /// What the query that was just described needs.
    fn part(&self,ctes:&[sql::Cte],statement:Option<&Statement>) -> Result<Part,SqlError> {
        let (read,used) = {
            let frame = self.changes.try_borrow().map_err(|_|no_transaction())?;
            let read = std::mem::take(&mut *frame.read.try_borrow_mut().map_err(|_|no_transaction())?);
            let used = std::mem::take(&mut *frame.used.try_borrow_mut().map_err(|_|no_transaction())?);
            (read,used)
        };
        let mut part = Part { writes:Vec::new(),reads:None,
            uses:ctes.iter().enumerate().filter(|(_,c)| used.contains(&c.name.name)).map(|(i,_)| i).collect() };
        let mut plain = true;
        let target = match statement {
            Some(Statement::Insert(s)) => Some((&s.table,rules::INSERT)),
            Some(Statement::Delete(s)) => Some((&s.table.name,rules::DELETE)),
            Some(Statement::Update(s)) => Some((&s.table.name,rules::UPDATE)),
            Some(Statement::Merge(s)) => Some((&s.table.name,rules::UPDATE)),
            _ => None,
        };
        if let Some((name,event)) = target {
            part.writes = self.reaches(self.writable(name)?.oid)?;
            if self.ruled(name,event)?.is_some() {
                // The rule's action decides what is written and read.
                part.uses = (0..ctes.len()).collect();
                plain = false;
            }
        }
        // A policy's subqueries aren't bound until the query runs.
        let policy = |oid:&u32| self.sec().acls.get(oid).map_or(false,|a| a.enabled);
        if plain && !read.iter().chain(&part.writes).any(policy) { part.reads = Some(read); }
        Ok(part)
    }

    /// The order in which the queries run; the body is the last number. First
    /// those that the body reads, then the body, and at the end the other
    /// writers from the last to the first, each after those that it reads.
    fn order(ctes:&[sql::Cte],parts:&[Part]) -> Vec<usize> {
        let body = ctes.len();
        let mut done = Vec::new();
        for root in std::iter::once(body).chain((0..body).rev().filter(|&i| ctes.get(i).map_or(false,|c| c.change.is_some()))) {
            let mut needed = BTreeSet::new();
            let mut work = vec![root];
            while let Some(i) = work.pop() {
                if done.contains(&i) || !needed.insert(i) { continue; }
                if let Some(p) = parts.get(i) { work.extend(p.uses.iter().copied()); }
            }
            done.extend(needed);
        }
        done
    }

    /// Copy what a query that runs later reads of the tables that this one writes.
    fn copy_prior(&mut self,part:&Part,later:&[&Part]) -> Result<(),SqlError> {
        if later.is_empty() { return Ok(()); }
        for &oid in &part.writes {
            if !later.iter().any(|p| p.reads.as_ref().map_or(true,|r| r.contains(&oid))) { continue; }
            for only in [false,true] {
                if self.changes.get_mut().prior.contains_key(&(oid,only)) { continue; }
                let table = self.trigger_table(oid)?;
                if table.view.is_some() || only && !table.part.heirs { continue; }
                let mut rows = Vec::new();
                for member in self.members(table,only) {
                    rows.extend(member.scan(&*self.tx()?,self.cancel.as_deref())?.into_iter().map(|(_,r)|r));
                }
                self.changes.get_mut().prior.insert((oid,only),rows);
            }
        }
        Ok(())
    }

    pub(super) fn with_changes(&mut self,ctes:&[sql::Cte],body:&Statement) -> Result<QueryResult,SqlError> {
        let (_,parts) = self.outline(ctes,body)?;
        let waiting = Changes { waiting:Some(settle::Rest::default()),..Changes::default() };
        let saved = std::mem::replace(self.changes.get_mut(),waiting);
        let command = self.journal.begin(None,true);
        self.journal.watch(parts.iter().flat_map(|p| p.writes.iter().copied()).collect());
        let images = std::mem::replace(self.images.get_mut(),Images { shared:Some(command),looks:true,..Images::default() });
        let result = self.keep_view().and_then(|_| self.run_parts(ctes,body,&parts));
        *self.images.get_mut() = images;
        self.journal.end();
        let frame = std::mem::replace(self.changes.get_mut(),saved);
        let result = result?;
        self.conclude(frame.waiting.unwrap_or_default())?;
        Ok(result)
    }

    fn run_parts(&mut self,ctes:&[sql::Cte],body:&Statement,parts:&[Part]) -> Result<QueryResult,SqlError> {
        for stmt in ctes.iter().filter_map(|c| c.change.as_deref()) { self.check_rules_in_with(stmt,true)?; }
        self.check_rules_in_with(body,false)?;
        let order = Self::order(ctes,parts);
        let mut result = None;
        for (at,&i) in order.iter().enumerate() {
            let later: Vec<&Part> = order.iter().skip(at.saturating_add(1)).filter_map(|&i| parts.get(i)).collect();
            self.copy_prior(parts.get(i).ok_or_else(no_transaction)?,&later)?;
            let Some(c) = ctes.get(i) else {
                result = Some(self.run(body)?);
                if let Some(waiting) = &mut self.changes.get_mut().waiting { waiting.main_done(); }
                continue;
            };
            let (columns,rows) = match &c.change {
                Some(stmt) => { let r = self.run(stmt)?; (r.columns,r.typed_rows) }
                None => {
                    let plan = self.read_plan(c)?;
                    (Some(self.result_columns(&plan)),self.as_before(|| plan.execute(&Execution::new(self),&[]))?)
                }
            };
            self.publish_change(c,columns,rows)?;
        }
        result.ok_or_else(no_transaction)
    }
}
