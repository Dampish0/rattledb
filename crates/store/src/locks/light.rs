//! The locks that almost every statement takes: weak modes on tables, on the
//! definitions and on the place among the writers. They don't conflict with
//! each other, so a session notes them in a list of its own and leaves the
//! common lock table alone, whose mutex all sessions would have to share.
//!
//! Whoever wants a mode that conflicts with them says so first, in `strong`.
//! From then on nobody takes one of these locks here. Then it moves those that
//! are here to the common table, and goes on there as ever.
//!
//! A session's part also counts its grants, light ones and others, for
//! savepoints, and lists its locks on rows and keys, whether `single` has them
//! or the common table. Lock the common table before a session's part, never
//! after.
use super::*;
use std::sync::atomic::AtomicUsize;

/// Sessions are divided over this many mutexes.
const PARTS: usize = 64;
/// Resources with the same number share a counter.
const KINDS: usize = 256;

/// Whether `mode` on `r` can be noted here.
pub(super) fn light(r:&Resource,mode:u8) -> bool { mode <= ROW_EXCLUSIVE && number(r).is_some() }

/// Whether `mode` on `r` conflicts with a light one.
pub(super) fn heavy(r:&Resource,mode:u8) -> bool { mode >= SHARE && number(r).is_some() }

fn number(r:&Resource) -> Option<usize> {
    match r {
        Resource::Schema => Some(0),
        Resource::Writers => Some(1),
        Resource::Table(oid) => Some((*oid as usize % KINDS.saturating_sub(2)).saturating_add(2)),
        _ => None,
    }
}

/// A light lock that a session has.
pub(super) struct Noted {
    pub(super) resource: Resource,
    pub(super) mode: u8,
    /// Its place among the session's grants.
    pub(super) at: usize,
    /// Whether the common table has it too.
    pub(super) moved: bool,
}

/// A lock on a row or key with its mode and its place among the grants.
pub(super) type RowGrant = (Resource,u8,usize);

/// What a session gives up when it goes back to a savepoint.
#[derive(Default)]
pub(super) struct Gone {
    pub(super) noted: Vec<Noted>,
    pub(super) rows: Vec<RowGrant>,
    pub(super) spans: Vec<(Arc<Span>,usize)>,
    /// Whether the common table may have others.
    pub(super) common: bool,
}

#[derive(Default)]
pub(super) struct Held {
    pub(super) noted: Vec<Noted>,
    /// Apart from the others, because there can be very many.
    pub(super) rows: Vec<RowGrant>,
    /// Locks on many rows or keys at once, each with its place among the grants.
    pub(super) spans: Vec<(Arc<Span>,usize)>,
    /// How many grants the transaction has had, as savepoints count them.
    pub(super) count: usize,
    /// Whether the common table has anything else of the transaction, but for
    /// what `noted` and `rows` list.
    pub(super) common: bool,
    /// The transaction ID, if it has one.
    pub(super) xid: Option<u64>,
}

impl Held {
    fn has(&self,r:&Resource,mode:u8) -> bool { self.noted.iter().any(|n| n.mode == mode && n.resource == *r) }

    fn note(&mut self,r:&Resource,mode:u8,moved:bool) {
        self.noted.push(Noted { resource:r.clone(),mode,at:self.count,moved });
        self.count = self.count.saturating_add(1);
    }
}

impl Manager {
    /// Whether nobody has or wants a lock that keeps others from reading
    /// `table`. Who reads a published image right after this answer, and then
    /// never comes back to it, is as good as one who was done before.
    pub fn readable(&self,table:u32) -> bool {
        !self.light.opposed(&Resource::Schema) && !self.light.opposed(&Resource::Table(table))
    }
}

/// Two sessions that run on different processors don't share a cache line, nor
/// two lines next to each other, which processors fetch together.
#[derive(Default)]
struct Part {
    held: Mutex<BTreeMap<u32,Held>>,
    _apart: [u64;13],
}

pub(super) struct Light {
    strong: Vec<AtomicUsize>,
    parts: Vec<Part>,
}

impl Default for Light {
    fn default() -> Light {
        Light { strong:(0..KINDS).map(|_| AtomicUsize::new(0)).collect(), parts:(0..PARTS).map(|_| Part::default()).collect() }
    }
}

impl Light {
    /// `f` on the part that has `pid`. There always is one.
    fn part<T: Default>(&self,pid:u32,f:impl FnOnce(&mut BTreeMap<u32,Held>) -> T) -> T {
        match self.parts.get(pid as usize % PARTS) {
            Some(part) => f(&mut part.held.lock().unwrap_or_else(|e|e.into_inner())),
            None => T::default(),
        }
    }

    /// Somebody wants a mode on `r` that conflicts with light ones, or has it.
    /// Say so before looking for them.
    pub(super) fn oppose(&self,r:&Resource) {
        if let Some(n) = number(r).and_then(|n| self.strong.get(n)) { n.fetch_add(1,Ordering::SeqCst); }
    }

    pub(super) fn relent(&self,r:&Resource) {
        if let Some(n) = number(r).and_then(|n| self.strong.get(n)) { n.fetch_sub(1,Ordering::SeqCst); }
    }

    fn opposed(&self,r:&Resource) -> bool {
        number(r).and_then(|n| self.strong.get(n)).map_or(true,|n| n.load(Ordering::SeqCst) != 0)
    }

    /// Take a light lock, unless somebody opposes it: then the common table
    /// decides. True if `pid` has it now, or had it already.
    pub(super) fn take(&self,pid:u32,r:&Resource,mode:u8) -> bool {
        self.part(pid,|all| {
            if all.get(&pid).map_or(false,|held| held.has(r,mode)) { return true; }
            if self.opposed(r) { return false; }
            all.entry(pid).or_default().note(r,mode,false);
            true
        })
    }

    pub(super) fn has_noted(&self,pid:u32,r:&Resource,mode:u8) -> bool {
        self.part(pid,|all| all.get(&pid).map_or(false,|held| held.has(r,mode)))
    }

    /// Whether `pid` has a light lock on `r` in any mode.
    pub(super) fn touches(&self,pid:u32,r:&Resource) -> bool {
        self.part(pid,|all| all.get(&pid).map_or(false,|held| held.noted.iter().any(|n| n.resource == *r)))
    }

    /// Note a light lock that the common table has granted.
    pub(super) fn granted(&self,pid:u32,r:&Resource,mode:u8) {
        self.part(pid,|all| {
            let held = all.entry(pid).or_default();
            if !held.has(r,mode) { held.note(r,mode,true); }
        })
    }

    /// Count another grant, which the common table keeps. Returns its place.
    pub(super) fn counted(&self,pid:u32,more:usize) -> usize {
        self.part(pid,|all| {
            let held = all.entry(pid).or_default();
            held.common = true;
            let at = held.count;
            held.count = at.saturating_add(more);
            at
        })
    }

    /// The common table has something of `pid` that is no grant.
    pub(super) fn known(&self,pid:u32) { self.part(pid,|all| all.entry(pid).or_default().common = true) }

    /// `pid` has a transaction ID now. Returns the one it had before.
    pub(super) fn own(&self,pid:u32,xid:u64) -> Option<u64> {
        self.part(pid,|all| all.entry(pid).or_default().xid.replace(xid))
    }

    /// Who has a transaction ID, and which.
    pub(super) fn xids(&self) -> Vec<(u32,u64)> {
        let mut found = Vec::new();
        for part in &self.parts {
            for (pid,held) in part.held.lock().unwrap_or_else(|e|e.into_inner()).iter() {
                if let Some(xid) = held.xid { found.push((*pid,xid)); }
            }
        }
        found.sort_unstable();
        found
    }

    /// List these new locks on rows or keys in one mode.
    pub(super) fn rows(&self,pid:u32,all_of:Vec<Resource>,mode:u8) {
        self.part(pid,|all| {
            let held = all.entry(pid).or_default();
            for r in all_of {
                held.rows.push((r,mode,held.count));
                held.count = held.count.saturating_add(1);
            }
        })
    }

    /// List a new lock on many rows or keys.
    pub(super) fn spanned(&self,pid:u32,span:Arc<Span>) {
        self.part(pid,|all| {
            let held = all.entry(pid).or_default();
            held.spans.push((span,held.count));
            held.count = held.count.saturating_add(1);
        })
    }

    /// The locks of `pid` on many rows or keys at once.
    pub(super) fn spans_of(&self,pid:u32) -> Vec<(Arc<Span>,usize)> { self.part(pid,|all| all.get(&pid).map_or_else(Vec::new,|held| held.spans.clone())) }

    /// It has those one by one now.
    pub(super) fn unspanned(&self,pid:u32) { self.part(pid,|all| if let Some(held) = all.get_mut(&pid) { held.spans.clear(); }) }

    pub(super) fn count(&self,pid:u32) -> usize { self.part(pid,|all| all.get(&pid).map_or(0,|held| held.count)) }

    /// Whether the common table has anything of `pid` that isn't listed.
    pub(super) fn is_common(&self,pid:u32) -> bool { self.part(pid,|all| all.get(&pid).map_or(false,|held| held.common)) }

    /// Go back to `count` grants. Returns those that go.
    pub(super) fn back(&self,pid:u32,count:usize) -> Gone {
        self.part(pid,|all| {
            let Some(held) = all.get_mut(&pid) else { return Gone::default() };
            // They are in the order of their places.
            let mut gone = Gone { common:held.common,..Gone::default() };
            while held.noted.last().map_or(false,|n| n.at >= count) {
                if let Some(n) = held.noted.pop() { gone.noted.push(n); }
            }
            while held.rows.last().map_or(false,|n| n.2 >= count) {
                if let Some(n) = held.rows.pop() { gone.rows.push(n); }
            }
            while held.spans.last().map_or(false,|n| n.1 >= count) {
                if let Some(n) = held.spans.pop() { gone.spans.push(n); }
            }
            held.count = held.count.min(count);
            gone
        })
    }

    /// What `pid` gives up on `r`, which is no row or key.
    pub(super) fn drop_noted(&self,pid:u32,r:&Resource) -> Gone {
        self.part(pid,|all| {
            let Some(held) = all.get_mut(&pid) else { return Gone::default() };
            let mut gone = Gone { common:held.common,..Gone::default() };
            for n in std::mem::take(&mut held.noted) {
                if n.resource == *r { gone.noted.push(n); } else { held.noted.push(n); }
            }
            gone
        })
    }

    pub(super) fn leave(&self,pid:u32) -> Option<Held> { self.part(pid,|all| all.remove(&pid)) }

    /// All that `held` lists is in the common table under the name of `owner`.
    pub(super) fn stand(&self,owner:u32,held:Held) { self.part(owner,|all| { all.insert(owner,held); }) }

    /// The common table takes over the light locks on `r`: call this with it
    /// locked, after `oppose`.
    pub(super) fn hand(&self,r:&Resource) -> Vec<(u32,u8)> {
        let mut found = Vec::new();
        for part in &self.parts {
            for (pid,held) in part.held.lock().unwrap_or_else(|e|e.into_inner()).iter_mut() {
                for n in &mut held.noted {
                    if !n.moved && n.resource == *r { n.moved = true; found.push((*pid,n.mode)); }
                }
            }
        }
        found
    }

    /// The locks of `pid` that are listed here, with their places.
    pub(super) fn noted_of(&self,pid:u32) -> Vec<(usize,(Resource,u8))> {
        self.part(pid,|all| all.get(&pid).map_or_else(Vec::new,|held|
            held.noted.iter().map(|n| (n.at,(n.resource.clone(),n.mode)))
                .chain(held.rows.iter().map(|(r,mode,at)| (*at,(r.clone(),*mode)))).collect()))
    }

    /// The light locks that only this list has.
    pub(super) fn apart(&self) -> Vec<(Resource,u32,u8,bool)> {
        let mut rows = Vec::new();
        for part in &self.parts {
            for (pid,held) in part.held.lock().unwrap_or_else(|e|e.into_inner()).iter() {
                for n in &held.noted { if !n.moved { rows.push((n.resource.clone(),*pid,n.mode,true)); } }
            }
        }
        rows
    }
}
