//! What a caller keeps of the routine calls it has made, so that the next one
//! costs less: the engine that the routine ran in, and how to work out the
//! expressions of its body.
//!
//! A kept engine is no memory of the call before. `Engine::refit` gives every
//! field the value that it has in a new one, apart from pure caches. All of
//! this is dropped when definitions change and when the statement of the client
//! ends, because it holds on to definitions that would have to be copied before
//! anyone could change them.
use super::*;
use functions_user::{CallStack, Prepared};
use plpgsql::{Routine, Var};
use settings::Basis;
use std::sync::Arc;

/// How deeply kept engines nest. A deeper call makes its engine anew.
const DEEPEST: usize = 32;
/// How many expressions an engine keeps, and in how many places one can be.
const SITES: usize = 64;
const PROBES: usize = 4;

#[derive(Default)]
pub(super) struct Frames {
    /// The engines that finished calls ran in.
    engines: RefCell<Vec<Box<Engine>>>,
    /// How many callers the engine that this belongs to has.
    depth: usize,
    /// What ran last in the engine that this belongs to.
    call: Option<Call>,
    sites: Vec<Option<Box<Site>>>,
}

/// What stays the same for all calls of a routine.
struct Call {
    id: u32,
    routine: Arc<Routine>,
    label: Arc<String>,
    signature: Arc<String>,
    /// Its code once it has run.
    program: Option<Arc<plpgsql::Program>>,
    /// What the names of types in `signature` depend on.
    basis: Basis,
}

/// Where the value of a parameter comes from.
enum Source {
    Variable(usize),
    Field(usize,usize),
}

/// The name and type of a variable, and those of its fields.
struct Shape {
    name: String,
    ty: Type,
    domain: u32,
    fields: Option<Vec<(String,Type)>>,
}

/// An expression or statement of a routine with its plan, and all that the plan
/// rests on.
pub(super) struct Site {
    /// Where the text is, which only serves to find it.
    place: usize,
    text: String,
    generation: usize,
    basis: Basis,
    shape: Vec<Shape>,
    /// The labels of the variables, if the text may name any.
    labels: Option<Vec<Option<Arc<String>>>>,
    plan: Arc<Prepared>,
    /// Whether it's an expression. The rest is about those.
    value: bool,
    /// Whether it calls routines, which then see the newest commits.
    calls: bool,
    /// Whether it can have no effect but its value, see `quiet`.
    quiet: bool,
    /// The parameters that it reads.
    sources: Vec<(usize,Source)>,
    params: Option<params::Parameters>,
}

/// The type of a variable, as the parameter for it has it.
pub(super) fn wire(v: &Var) -> u32 {
    if builtin_domains::is(v.domain) { builtin_domains::wire_oid(v.domain,v.ty.element().is_some()) } else { v.ty.oid() }
}

fn place(text: &str) -> usize { text.as_ptr().addr() }

/// The first of the places in `sites` where the text at `place` can be.
fn home(place: usize) -> usize { ((place >> 4) ^ (place >> 10)) % SITES }

fn shape(v: &Var) -> Shape {
    let fields = v.fields.as_ref().map(|all| all.iter().map(|f| (f.name.clone(),f.ty)).collect());
    Shape { name: v.name.clone(),ty: v.ty,domain: v.domain,fields }
}

impl Shape {
    fn of(&self, v: &Var) -> bool {
        self.ty == v.ty && self.domain == v.domain && self.name == v.name && match (&self.fields,&v.fields) {
            (None,None) => true,
            (Some(a),Some(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a,b)| a.1 == b.ty && a.0 == b.name),
            _ => false,
        }
    }
}

/// Whether `vars` have the names and types in `shape`.
fn shaped(shape: &[Shape], vars: &[Var]) -> bool { shape.len() == vars.len() && shape.iter().zip(vars).all(|(s,v)| s.of(v)) }

fn labelled(labels: &[Option<Arc<String>>], vars: &[Var]) -> bool {
    labels.len() == vars.len() && labels.iter().zip(vars).all(|(a,v)| match (a,&v.label) {
        (Some(a),Some(b)) => Arc::ptr_eq(a,b) || a == b,
        (None,None) => true,
        _ => false,
    })
}

/// The numbers of the parameters in `b`. `None` if it reads anything else, or
/// has a part that `children` leaves out.
fn numbers(b: &Bound, out: &mut Vec<usize>) -> Option<()> {
    match &b.kind {
        Kind::Param(n) => {
            let i = n.checked_sub(1)?;
            if !out.contains(&i) { out.push(i); }
        }
        Kind::Column(_) | Kind::WireColumn(..) | Kind::Extra(_) | Kind::Agg(_) | Kind::OuterAgg(_) | Kind::Grouping(_)
            | Kind::Quantify { .. } | Kind::Rows { .. } => return None,
        _ => {}
    }
    for c in b.children() { numbers(c,out)?; }
    Some(())
}

/// Whether `b` only computes with the values of its parameters. Such an
/// expression calls nothing, sets nothing and takes no memory but for its value.
fn quiet(b: &Bound) -> bool {
    use Type::*;
    let plain = |t: Type| matches!(t,Bool | Int2 | Int4 | Int8 | Float4 | Float8 | Numeric | Text | Varchar | Unknown);
    plain(b.ty) && match &b.kind {
        Kind::Param(_) | Kind::Const(_) | Kind::NumericLiteral(_) => true,
        Kind::Cast { .. } | Kind::Arith(..) | Kind::Neg(_) | Kind::Cmp(..) | Kind::Distinct { .. } | Kind::Concat(..) | Kind::Not(_)
            | Kind::And(..) | Kind::Or(..) | Kind::IsNull { .. } | Kind::IsBool { .. } | Kind::Coalesce(_) | Kind::NullIf { .. }
            | Kind::Case { .. } => b.children().into_iter().all(quiet),
        _ => false,
    }
}

/// Where the parameter `i` comes from: one for each variable, and after them
/// one for each field.
fn source(i: usize, vars: &[Var]) -> Option<Source> {
    if i < vars.len() { return Some(Source::Variable(i)); }
    let mut left = i.saturating_sub(vars.len());
    for (n,v) in vars.iter().enumerate() {
        let count = v.fields.as_ref().map_or(0,Vec::len);
        if left < count { return Some(Source::Field(n,left)); }
        left = left.saturating_sub(count);
    }
    None
}

impl Site {
    /// Whether the text in the same place means the same for these variables.
    fn fits(&self, text: &str, vars: &[Var]) -> bool {
        self.text == text && shaped(&self.shape,vars) && self.labels.as_ref().map_or(true,|l| labelled(l,vars))
    }

    /// Set the parameters that it reads. The others are left NULL.
    fn fill(&mut self, vars: &[Var]) {
        let Some(params) = &mut self.params else { return; };
        for (i,source) in &self.sources {
            let value = match source {
                Source::Variable(n) => vars.get(*n).map(Var::whole),
                Source::Field(n,f) => vars.get(*n).and_then(|v| v.fields.as_ref()?.get(*f)).map(|f| f.value.clone()),
            };
            params.set(*i,value.unwrap_or(Value::Null));
        }
    }

    /// Don't hold on to values between the uses.
    fn drain(&mut self) {
        let Some(params) = &mut self.params else { return; };
        for (i,_) in &self.sources { params.set(*i,Value::Null); }
    }
}

impl Frames {
    /// Forget everything about the calls made from here, but not where the
    /// code that runs here is.
    pub(super) fn clear(&mut self) {
        if !self.engines.get_mut().is_empty() { self.engines.get_mut().clear(); }
        if !self.sites.is_empty() { self.sites.clear(); }
        self.call = None;
    }

    /// How many engines are kept here. Calls branch, so there are few of them
    /// further down.
    fn room(&self) -> usize { if self.depth < 2 { 4 } else { usize::from(self.depth < DEEPEST) } }

    /// An engine that ran the routine `id` before, or if there's no more room,
    /// any other.
    fn take(&self, id: u32) -> Option<Box<Engine>> {
        let mut engines = self.engines.try_borrow_mut().ok()?;
        let same = engines.iter().position(|e| e.frames.call.as_ref().map_or(false,|c| c.id == id));
        match same {
            Some(i) => Some(engines.swap_remove(i)),
            None if engines.len() >= self.room() => engines.pop(),
            None => None,
        }
    }

    /// Whether the engine that this belongs to runs the routine `id` as it's
    /// defined, `f`, and not one made for the types of a call.
    pub(super) fn runs(&self, id: u32, f: &Routine) -> bool {
        let Some(c) = &self.call else { return false; };
        let own: &Routine = &c.routine;
        c.id == id && std::ptr::from_ref(own).addr() == std::ptr::from_ref(f).addr()
    }

    /// The code of the routine `id`, if it ran here as `f`.
    pub(super) fn program(&self, id: u32, f: &Routine) -> Option<Arc<plpgsql::Program>> {
        if self.runs(id,f) { self.call.as_ref()?.program.clone() } else { None }
    }

    /// Keep the code of the routine that runs here.
    pub(super) fn keep_program(&mut self, program: &Arc<plpgsql::Program>) {
        if let Some(c) = &mut self.call { if c.program.is_none() { c.program = Some(program.clone()); } }
    }

    fn give(&self, engine: Box<Engine>) {
        let room = self.room();
        if let Ok(mut engines) = self.engines.try_borrow_mut() {
            if engines.len() < room { engines.push(engine); }
        }
    }

    /// Take out what is known about `text` for `vars`.
    fn find_site(&mut self, text: &str, vars: &[Var]) -> Option<Box<Site>> {
        let at = place(text);
        for n in 0..PROBES {
            let slot = self.sites.get_mut(home(at).saturating_add(n))?;
            if slot.as_ref().map_or(false,|s| s.place == at && s.fits(text,vars)) { return slot.take(); }
        }
        None
    }

    pub(super) fn keep_site(&mut self, site: Box<Site>) {
        if self.sites.is_empty() { self.sites.resize_with(SITES.saturating_add(PROBES),|| None); }
        let first = home(site.place);
        let mut to = first;
        for n in 0..PROBES {
            let i = first.saturating_add(n);
            if self.sites.get(i).map_or(false,|s| s.as_ref().map_or(true,|s| s.place == site.place)) {
                to = i;
                break;
            }
        }
        if let Some(slot) = self.sites.get_mut(to) { *slot = Some(site); }
    }
}

impl Engine {
    /// The engine for a call of the routine `id`: a kept one if there is any.
    pub(super) fn frame(&self, id: u32, stack: CallStack) -> Box<Engine> {
        // The state of temporary objects goes back and forth, which only a new
        // engine is ready for.
        let plain = !self.has_temporary() && self.returned.try_borrow().map_or(false,|r| r.is_none());
        let mut child = match self.frames.take(id).filter(|_| plain) {
            Some(mut kept) => { kept.refit(self,stack); kept }
            None => Box::new(self.callee(stack)),
        };
        child.frames.depth = self.frames.depth.saturating_add(1);
        child
    }

    /// Keep the engine of a call that ended well for a later one.
    pub(super) fn keep_frame(&self, child: Box<Engine>) {
        if child.changed_catalog || child.stale || child.edits != self.edits || child.has_temporary()
            || child.temporary.referenced.get() || self.has_temporary() { return; }
        self.frames.give(child);
    }

    /// Bring everything here to what `from.callee(stack)` gives. What isn't
    /// mentioned stays the same as long as the caller does (`virtuals`,
    /// `started`, `reserved`), or is a cache that depends on nothing else
    /// (`patterns`, `zone_memo`, and `frames`, which checks what it finds).
    fn refit(&mut self, from: &Engine, stack: CallStack) {
        self.settings.refit(&from.settings);
        self.tx_start = from.tx_start;
        self.stmt_start = from.stmt_start;
        self.temporary.refit(&from.temporary);
        *self.returned.get_mut() = None;
        if !self.engine_checks.get_mut().is_empty() { self.engine_checks.get_mut().clear(); }
        self.edits = from.edits;
        self.reading = advance::Reading { nested: from.reading.nested, apart: from.reading.apart, ..Default::default() };
        self.view_depth.set(0);
        *self.tallies.get_mut() = None;
        self.view_role.set(None);
        self.cleared.set(false);
        *self.path.get_mut() = None;
        self.defining_view.set(false);
        self.failed_build = None;
        self.exports = None;
        *self.bindings.get_mut() = None;
        *self.literals.get_mut() = None;
        self.subplans.set(0);
        self.momentary.set(false);
        self.spaces.follow(&from.spaces);
        self.tables.follow(&from.tables);
        self.objects.follow(&from.objects);
        self.store = from.store.clone();
        self.replication = from.replication.clone();
        self.admin = from.admin;
        self.changed_catalog = false;
        self.counters.follow(&from.counters);
        *self.batch.get_mut() = None;
        self.runtime.follow(&from.runtime);
        self.stack = stack;
        self.locals = Default::default();
        self.sql_arguments = false;
        self.plans.follow(&from.plans);
        self.explicit = false;
        self.implicit_block = false;
        self.changes.get_mut().renew();
        self.images.get_mut().renew();
        self.reach.get_mut().renew();
        self.journal.follow(&from.journal);
        self.transitions = Default::default();
        self.event = from.event.clone();
        self.timing.follow(&from.timing);
        self.savepoints.clear();
        self.stale = false;
        self.dirty = false;
        self.params = None;
        shared::follow(&mut self.memory,&from.memory);
        self.cancel = from.cancel.clone();
    }

    /// The label of the arguments of the routine `id`.
    pub(super) fn call_label(&self, id: u32, f: &Routine) -> Arc<String> {
        match &self.frames.call {
            Some(c) if c.id == id && *c.label == f.name => c.label.clone(),
            _ => Arc::new(f.name.clone()),
        }
    }

    /// How error contexts name the routine `id`, which is `f`.
    pub(super) fn call_signature(&mut self, id: u32, f: &Arc<Routine>, label: &Arc<String>) -> Arc<String> {
        if let Some(c) = &self.frames.call {
            if c.id == id && Arc::ptr_eq(&c.routine,f) && self.settings.rests_on(&c.basis) { return c.signature.clone(); }
        }
        let signature = Arc::new(self.signature(&f.name,&f.args));
        self.frames.call = Some(Call { id,routine: f.clone(),label: label.clone(),signature: signature.clone(),program: None,basis: self.settings.basis() });
        signature
    }

    /// What there is to keep of the expression `text`. `None` if `plan` does
    /// more than work out one expression.
    pub(super) fn site(&self, text: &str, vars: &[Var], generation: usize, basis: Basis, plan: Arc<Prepared>,
        mut params: params::Parameters) -> Option<Box<Site>> {
        let b = plan.expression()?;
        let mut read = Vec::new();
        numbers(b,&mut read)?;
        let ready = |i: &usize| params.oid(*i).map_or(false,|oid| self.user_parameter(oid).is_none() && builtin_domains::of_wire(oid).is_none());
        let ready = read.iter().all(ready);
        if ready { params.readied(); }
        let mut sources = Vec::new();
        for i in read { sources.push((i,source(i,vars)?)); }
        let (calls,quiet) = (b.can_call(),ready && quiet(b));
        let labels = text.contains('.').then(|| vars.iter().map(|v| v.label.clone()).collect());
        Some(Box::new(Site { place: place(text),text: text.to_string(),generation,basis,shape: vars.iter().map(shape).collect(),labels,
            plan,value: true,calls,quiet,sources,params: Some(params) }))
    }

    /// Whether plans may be kept by the text alone: without temporary tables
    /// or the relations of a trigger, which could take the place of others.
    fn ordinary(&mut self) -> bool {
        self.path.get_mut().is_none() && !self.has_temporary() && self.transitions.shape().is_empty()
    }

    /// The plan of a statement that ran here before with the same kinds of
    /// variables.
    pub(super) fn known_query(&mut self, text: &str, vars: &[Var]) -> Option<Arc<Prepared>> {
        let site = self.frames.find_site(text,vars)?;
        if site.value || site.generation != self.plan_generation() || !self.settings.rests_on(&site.basis) || !self.ordinary() { return None; }
        let plan = site.plan.clone();
        self.frames.keep_site(site);
        Some(plan)
    }

    /// Keep the plan of a statement, which is still in force, for `known_query`.
    pub(super) fn keep_query(&mut self, text: &str, vars: &[Var], plan: &Arc<Prepared>) {
        if !self.ordinary() { return; }
        let labels = text.contains('.').then(|| vars.iter().map(|v| v.label.clone()).collect());
        self.frames.keep_site(Box::new(Site { place: place(text),text: text.to_string(),generation: self.plan_generation(),
            basis: self.settings.basis(),shape: vars.iter().map(shape).collect(),labels,plan: plan.clone(),value: false,calls: true,
            quiet: false,sources: Vec::new(),params: None }));
    }

    /// The value of an expression of PL/pgSQL code that has been worked out
    /// before with the same kinds of variables, and whether it had no other
    /// effect. `None` if it's new.
    pub(super) fn known_value(&mut self, text: &str, vars: &[Var]) -> Option<(Result<(Type,Value),SqlError>,bool)> {
        let mut site = self.frames.find_site(text,vars)?;
        if !site.value || site.generation != self.plan_generation() || !self.settings.rests_on(&site.basis) || self.path.get_mut().is_some() { return None; }
        let result = self.site_value(&mut site,vars);
        let quiet = site.quiet;
        self.frames.keep_site(site);
        Some((result,quiet))
    }

    /// See `Spi::append`. The second answer is that of `known_value`. Only an
    /// expression that has been worked out before is done like this.
    pub(super) fn append_known(&mut self, text: &str, vars: &mut [Var], at: usize) -> Result<(bool,bool),SqlError> {
        let Some(mut site) = self.frames.find_site(text,vars) else { return Ok((false,true)); };
        let known = site.value && site.generation == self.plan_generation() && self.settings.rests_on(&site.basis)
            && self.path.get_mut().is_none();
        let done = if known { self.append_site(&mut site,vars,at) } else { Ok((false,true)) };
        self.frames.keep_site(site);
        done
    }

    fn append_site(&mut self, site: &mut Site, vars: &mut [Var], at: usize) -> Result<(bool,bool),SqlError> {
        let no = Ok((false,true));
        let plan = site.plan.clone();
        let Some(Kind::Call(name,args)) = plan.leading().map(|b| &b.kind) else { return no; };
        let [array,item] = args.as_slice() else { return no; };
        let Kind::Param(n) = &array.kind else { return no; };
        let place = n.saturating_sub(1);
        let own = site.sources.iter().any(|(i,s)| *i == place && matches!(s,Source::Variable(v) if *v == at));
        if !own || name.trim_start_matches("#ext") != "array_append" || array.ty.element() != Some(item.ty) { return no; }
        site.fill(vars);
        let outside = std::mem::replace(&mut self.params,site.params.take());
        let silent = quiet(item);
        let item = if silent { self.quiet_value(item) } else { self.loud_value(item,site.calls) };
        site.params = std::mem::replace(&mut self.params,outside);
        site.drain();
        let item = types::arrays::item(item?.1);
        if let Some(Value::Array(_,a)) = vars.get_mut(at).map(|v| &mut v.value) {
            // The variable has the only copy, unless something else took one.
            if !Arc::get_mut(a).map_or(false,|a| a.put_last(&item)) { *a = Arc::new(a.append(item)?); }
        }
        Ok((true,silent))
    }

    /// What `Spi::query` does for a plan that only works out an expression.
    pub(super) fn site_value(&mut self, site: &mut Site, vars: &[Var]) -> Result<(Type,Value),SqlError> {
        site.fill(vars);
        let outside = std::mem::replace(&mut self.params,site.params.take());
        let result = match site.plan.leading() {
            Some(b) if site.quiet => self.quiet_value(b),
            Some(b) => self.loud_value(b,site.calls),
            None => Err(functions_user::invalid()),
        };
        site.params = std::mem::replace(&mut self.params,outside);
        site.drain();
        result
    }

    fn quiet_value(&self, b: &Bound) -> Result<(Type,Value),SqlError> {
        self.stack.check()?;
        let value = eval(&Execution::new(self),b,&[],&[])?;
        self.memory.admit(&value)?;
        Ok((b.ty,value))
    }

    fn loud_value(&mut self, b: &Bound, calls: bool) -> Result<(Type,Value),SqlError> {
        let _memory = memory::scope(&self.memory);
        if calls { self.advance()?; }
        self.stack.check()?;
        let value = self.beside_rows(false,|| eval(&Execution::new(self),b,&[],&[]))?;
        self.memory.admit(&value)?;
        Ok((b.ty,value))
    }
}
