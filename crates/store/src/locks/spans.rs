//! Locks on very many rows of one table, or on all their keys, that a
//! statement takes at once: one entry that knows which ones it has, instead of
//! one for each in `single`. Taking and freeing them one by one is much of what
//! a DELETE of most rows would cost.
//!
//! Whoever wants a lock on a row or key looks here first, if there is any span.
//! When somebody wants one that a span has, it moves to the common table like
//! those of `single`, and the span notes that. To take a span, one keeps `all`
//! locked, says so in `epoch`, and looks through `single` for what others have
//! already. So whoever takes a single lock meanwhile is either seen there, or
//! sees the new `epoch` and looks here again. Lock the common table before
//! `all`, and `all` before a part of `single`.
use super::*;
use std::sync::atomic::AtomicUsize;

/// So many locks of others in the way of a span are told at most, or a few more.
const BUSY: usize = 1000;
/// With more locks of others on the same table or index than this, whether in
/// its way or not, it isn't taken at all: others would wait while it looks.
const MANY: usize = 50_000;

/// What a span has locks on, always in the mode `UPDATE`.
pub(crate) enum Scope {
    /// The slots are sorted.
    Rows { rel: u32, generation: u64, slots: Vec<u64> },
    /// The keys that these rows have in unique indexes.
    Keys { indexes: Vec<u32>, gone: Arc<crate::Erasure> },
    /// The keys that these new rows get in unique indexes.
    New { indexes: Vec<u32>, rows: Arc<crate::Bulk> },
}

/// What came of the wish for a span.
pub enum Claim {
    /// It is there, with all that it was to have.
    Done,
    /// There is none, since others have or await these, or these and more.
    /// It never takes the rest of them: whoever has one of these may want one
    /// of the rest next, and both would wait for each other.
    Busy(Vec<Resource>),
    /// The locks have to be taken one by one.
    Singly,
}

impl Scope {
    /// A row or key that it might have. If that can't be found out, it has it:
    /// who asks waits longer than needed then.
    fn has(&self,r:&Resource) -> bool {
        match (self,r) {
            (Scope::Rows { rel,generation,slots },Resource::Row(of,g,slot)) => of == rel && g == generation && slots.binary_search(slot).is_ok(),
            (Scope::Keys { indexes,gone },Resource::Key(index,key)) => indexes.contains(index) && gone.has_key(*index,key).unwrap_or(true),
            (Scope::New { indexes,rows },Resource::Key(index,key)) => indexes.contains(index) && rows.has_key(*index,key).unwrap_or(true),
            _ => false,
        }
    }

    /// The unique indexes whose keys it has.
    fn indexes(&self) -> &[u32] { match self { Scope::Rows { .. } => &[], Scope::Keys { indexes,.. } | Scope::New { indexes,.. } => indexes } }

    /// Whether new rows have a key that `other` has, or it isn't worth a look.
    fn collides(&self,other:&Scope) -> bool {
        let common = |i: &&u32| other.indexes().contains(i);
        match (self,other) {
            (Scope::New { indexes,rows },Scope::New { rows:theirs,.. }) =>
                indexes.iter().filter(common).any(|i| rows.shares(theirs,*i).unwrap_or(true)),
            (Scope::New { indexes,.. },_) | (Scope::Keys { indexes,.. },Scope::New { .. }) => indexes.iter().find(common).is_some(),
            _ => false,
        }
    }

    /// Where its table or each of its indexes begins among all locks.
    fn starts(&self) -> Vec<Resource> {
        match self {
            Scope::Rows { rel,.. } => vec![Resource::Row(*rel,0,0)],
            Scope::Keys { indexes,.. } | Scope::New { indexes,.. } => indexes.iter().map(|i| Resource::Key(*i,Arc::new(Vec::new()))).collect(),
        }
    }

    /// Up to `most` rows that another span has too. Two that have the keys of
    /// old rows share none: a unique index gets a key again only after the lock
    /// of the one that it had. For those of new rows see `claim`.
    fn shared(&self,other:&Span,most:usize) -> Vec<Resource> {
        let (Scope::Rows { rel,generation,slots },Scope::Rows { rel:of,generation:g,slots:theirs }) = (self,&other.scope) else { return Vec::new() };
        if rel != of || generation != g { return Vec::new(); }
        let mut found = Vec::new();
        let mut theirs = theirs.iter().peekable();
        for slot in slots {
            while theirs.peek().map_or(false,|t| *t < slot) { theirs.next(); }
            if theirs.peek().map_or(false,|t| *t == slot) { found.push(Resource::Row(*rel,*generation,*slot)); }
            if found.len() > most { break; }
        }
        found
    }

    /// All of them.
    fn list(&self) -> Result<Vec<Resource>,SqlError> {
        Ok(match self {
            Scope::Rows { rel,generation,slots } => slots.iter().map(|s| Resource::Row(*rel,*generation,*s)).collect(),
            Scope::Keys { indexes,gone } => {
                let mut all = Vec::new();
                for index in indexes { all.extend(gone.keys_in(*index)?.into_iter().map(|key| Resource::Key(*index,Arc::new(key)))); }
                all
            }
            Scope::New { indexes,rows } => {
                let mut all = Vec::new();
                for index in indexes { all.extend(rows.keys_in(*index)?.into_iter().map(|key| Resource::Key(*index,Arc::new(key)))); }
                all
            }
        })
    }
}

/// Whether two resources are on the same table or index.
fn beside(a:&Resource,b:&Resource) -> bool {
    match (a,b) {
        (Resource::Row(a,..),Resource::Row(b,..)) | (Resource::Key(a,_),Resource::Key(b,_)) => a == b,
        _ => false,
    }
}

pub(super) struct Span {
    pid: u32,
    scope: Scope,
    /// Those that its session had already, which aren't in here.
    except: BTreeSet<Resource>,
    /// Those that the common table has too.
    moved: Mutex<BTreeSet<Resource>>,
}

impl Span {
    fn owns(&self,r:&Resource) -> bool { !self.except.contains(r) && self.scope.has(r) }

    fn moved(&self) -> MutexGuard<'_,BTreeSet<Resource>> { self.moved.lock().unwrap_or_else(|e|e.into_inner()) }

    /// All that it has, one by one.
    pub(super) fn list(&self) -> Result<Vec<Resource>,SqlError> {
        let mut all = self.scope.list()?;
        if !self.except.is_empty() { all.retain(|r| !self.except.contains(r)); }
        Ok(all)
    }
}

#[derive(Default)]
pub(super) struct Spans {
    all: Mutex<Vec<Arc<Span>>>,
    /// How many there are, or are being taken.
    count: AtomicUsize,
    /// It rises with each that is taken.
    epoch: AtomicU64,
}

impl Spans {
    fn lock(&self) -> MutexGuard<'_,Vec<Arc<Span>>> { self.all.lock().unwrap_or_else(|e|e.into_inner()) }

    pub(super) fn epoch(&self) -> u64 { self.epoch.load(Ordering::SeqCst) }

    /// The sessions whose spans have `r`.
    pub(super) fn owners(&self,r:&Resource) -> Vec<Arc<Span>> {
        if self.count.load(Ordering::SeqCst) == 0 { return Vec::new(); }
        // Looking up a key may have to read a page.
        let all: Vec<Arc<Span>> = self.lock().clone();
        all.into_iter().filter(|s| s.owns(r)).collect()
    }

    /// Whether `pid` has `r` in a span, or somebody else has. None if nobody has.
    pub(super) fn owned(&self,pid:u32,r:&Resource) -> Option<bool> {
        let owners = self.owners(r);
        if owners.is_empty() { None } else { Some(owners.iter().any(|s| s.pid == pid)) }
    }

    /// The common table takes over `r` from the spans that have it.
    pub(super) fn hand(&self,r:&Resource) -> Vec<(u32,u8)> {
        let mut found = Vec::new();
        for span in self.owners(r) {
            // One that has been freed meanwhile has nothing any more.
            let all = self.lock();
            if !all.iter().any(|s| Arc::ptr_eq(s,&span)) { continue; }
            span.moved().insert(r.clone());
            drop(all);
            found.push((span.pid,UPDATE));
        }
        found
    }

    /// The span is gone. Returns what the common table has of it.
    pub(super) fn free(&self,span:&Arc<Span>) -> Vec<Resource> {
        let mut all = self.lock();
        let before = all.len();
        all.retain(|s| !Arc::ptr_eq(s,span));
        if all.len() != before { self.count.fetch_sub(1,Ordering::SeqCst); }
        drop(all);
        std::mem::take(&mut *span.moved()).into_iter().collect()
    }

    /// Take a span for `pid`, if nobody else is in its way. It has `had` already.
    pub(super) fn claim(&self,single:&Single,pid:u32,scope:Scope,had:BTreeSet<Resource>) -> (Claim,Option<Arc<Span>>) {
        let mut all = self.lock();
        // New rows may have any keys, also those of another span.
        if all.iter().any(|s| s.pid != pid && scope.collides(&s.scope)) { return (Claim::Singly,None); }
        self.count.fetch_add(1,Ordering::SeqCst);
        self.epoch.fetch_add(1,Ordering::SeqCst);
        let mut busy = BTreeSet::new();
        for other in all.iter().filter(|s| s.pid != pid) { busy.extend(scope.shared(other,BUSY)); }
        let mut seen = 0usize;
        for part in 0..PARTS {
            if busy.len() > BUSY || seen > MANY { break; }
            for start in scope.starts() {
                let found = single.others(part,pid,&start,MANY,&beside);
                seen = seen.saturating_add(found.len());
                if seen > MANY { break; }
                busy.extend(found.into_iter().filter(|r| !had.contains(r) && scope.has(r)));
            }
        }
        if busy.is_empty() && seen <= MANY {
            let span = Arc::new(Span { pid,scope,except:had,moved:Mutex::default() });
            all.push(span.clone());
            return (Claim::Done,Some(span));
        }
        self.count.fetch_sub(1,Ordering::SeqCst);
        drop(all);
        (if seen <= MANY { Claim::Busy(busy.into_iter().collect()) } else { Claim::Singly },None)
    }
}

/// `single` is divided into so many parts.
const PARTS: usize = super::single::PARTS;
