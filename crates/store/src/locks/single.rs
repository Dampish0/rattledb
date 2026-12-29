//! Locks on rows and keys that one transaction has and nobody else wants, as
//! almost all of them are. They are divided over many small tables, so that
//! those who change different rows don't share a mutex.
//!
//! When somebody else wants such a lock, it moves to the common table, which
//! knows how to wait, and stays there until nobody has or wants it. This table
//! only says that it is there. Lock the common table before one of these,
//! never after.
use super::*;

/// The locks are divided over this many mutexes.
pub(super) const PARTS: usize = 64;

/// Whether locks on `r` can be here.
pub(super) fn single(r:&Resource) -> bool { matches!(r,Resource::Row(..) | Resource::Key(..)) }

enum Place {
    /// Who has it, and a bit for each of the modes.
    Here(u32,u8),
    Common,
}

/// What came of a request.
pub(super) enum Taken {
    /// The lock is new, and has to be noted among the grants.
    New,
    /// What the transaction has already is enough.
    Had,
    /// The common table decides.
    Common,
}

fn bit(mode:u8) -> u8 { 1u8.checked_shl(u32::from(mode)).unwrap_or(0) }

fn enough(modes:u8,wanted:u8) -> bool { (0..8u8).any(|m| modes & bit(m) != 0 && covers(m,wanted)) }

/// Two that run on different processors don't share a cache line, nor two
/// lines next to each other.
#[derive(Default)]
struct Part {
    places: Mutex<BTreeMap<Resource,Place>>,
    _apart: [u64;13],
}

pub(super) struct Single {
    parts: Vec<Part>,
    /// Locks on many rows or keys at once.
    pub(super) spans: Spans,
}

impl Default for Single {
    fn default() -> Single { Single { parts:(0..PARTS).map(|_| Part::default()).collect(),spans:Spans::default() } }
}

fn number(r:&Resource) -> u64 {
    const PRIME: u64 = 0x100_0000_01b3;
    let mut n = 0xcbf2_9ce4_8422_2325u64;
    match r {
        Resource::Row(rel,generation,slot) => {
            for word in [u64::from(*rel),*generation,*slot] { n = (n ^ word).wrapping_mul(PRIME); }
        }
        Resource::Key(index,key) => {
            n = (n ^ u64::from(*index)).wrapping_mul(PRIME);
            for byte in key.iter() { n = (n ^ u64::from(*byte)).wrapping_mul(PRIME); }
        }
        _ => {}
    }
    n ^ (n >> 32)
}

impl Single {
    /// `f` on the part that `r` belongs to. There always is one.
    fn part<T>(&self,r:&Resource,none:T,f:impl FnOnce(&mut BTreeMap<Resource,Place>) -> T) -> T {
        match self.parts.get(number(r) as usize % PARTS) {
            Some(part) => f(&mut part.places.lock().unwrap_or_else(|e|e.into_inner())),
            None => none,
        }
    }

    /// Take the lock, unless the common table has it or has to have it now.
    pub(super) fn take(&self,pid:u32,r:&Resource,mode:u8) -> Taken {
        loop {
            let epoch = self.spans.epoch();
            match self.spans.owned(pid,r) {
                Some(true) => return Taken::Had,
                Some(false) => return Taken::Common,
                None => {}
            }
            let taken = self.part(r,Some(Taken::Common),|all| {
                // A span that is new since then may have it.
                if self.spans.epoch() != epoch { return None; }
                Some(match all.get_mut(r) {
                    None => {
                        all.insert(r.clone(),Place::Here(pid,bit(mode)));
                        Taken::New
                    }
                    Some(Place::Here(owner,modes)) if *owner == pid => {
                        if enough(*modes,mode) { return Some(Taken::Had); }
                        *modes |= bit(mode);
                        Taken::New
                    }
                    Some(_) => Taken::Common,
                })
            });
            if let Some(taken) = taken { return taken; }
        }
    }

    /// Up to `most` locks of others than `pid` in one of the parts, from
    /// `start` on as long as they are `beside` it, and those that the common
    /// table has.
    pub(super) fn others(&self,part:usize,pid:u32,start:&Resource,most:usize,beside:&dyn Fn(&Resource,&Resource) -> bool) -> Vec<Resource> {
        let Some(part) = self.parts.get(part) else { return Vec::new() };
        let places = part.places.lock().unwrap_or_else(|e|e.into_inner());
        let mut found = Vec::new();
        for (r,place) in places.range(start.clone()..) {
            if !beside(r,start) || found.len() > most { break; }
            if !matches!(place,Place::Here(owner,_) if *owner == pid) { found.push(r.clone()); }
        }
        found
    }

    /// `pid` gets the lock in the mode `UPDATE` that it has in a span already.
    pub(super) fn unfold(&self,pid:u32,r:&Resource) {
        self.part(r,(),|all| match all.get_mut(r) {
            None => { all.insert(r.clone(),Place::Here(pid,bit(UPDATE))); }
            Some(Place::Here(owner,modes)) if *owner == pid => *modes |= bit(UPDATE),
            Some(_) => {}
        })
    }

    /// Give up one mode. True if the common table has it.
    pub(super) fn free(&self,pid:u32,r:&Resource,mode:u8) -> bool {
        self.part(r,true,|all| {
            let left = match all.get_mut(r) {
                Some(Place::Here(owner,modes)) if *owner == pid => { *modes &= !bit(mode); *modes }
                Some(Place::Common) => return true,
                _ => return false,
            };
            if left == 0 { all.remove(r); }
            false
        })
    }

    /// Whether `pid` has this mode. None if only the common table knows.
    pub(super) fn has(&self,pid:u32,r:&Resource,mode:u8) -> Option<bool> {
        if mode == UPDATE && self.spans.owned(pid,r) == Some(true) { return Some(true); }
        self.part(r,None,|all| match all.get(r) {
            Some(Place::Here(owner,modes)) => Some(*owner == pid && *modes & bit(mode) != 0),
            Some(Place::Common) => None,
            None => Some(false),
        })
    }

    /// The common table, which is locked, takes over `r`. Returns who has it.
    pub(super) fn hand(&self,r:&Resource) -> Vec<(u32,u8)> {
        let old = self.part(r,None,|all| all.insert(r.clone(),Place::Common));
        let mut found = self.spans.hand(r);
        if let Some(Place::Here(owner,modes)) = old {
            for m in (0..8u8).filter(|m| modes & bit(*m) != 0) { if !found.contains(&(owner,m)) { found.push((owner,m)); } }
        }
        found
    }

    /// Nobody has or wants `r` in the common table any more, which is locked.
    pub(super) fn done(&self,r:&Resource) { self.part(r,(),|all| { all.remove(r); }) }

    /// What `pid` has on `r` is `owner`'s now. True if the common table has it.
    pub(super) fn rename(&self,pid:u32,owner:u32,r:&Resource) -> bool {
        self.part(r,true,|all| match all.get_mut(r) {
            Some(Place::Here(who,_)) => { if *who == pid { *who = owner; } false }
            Some(Place::Common) => true,
            None => false,
        })
    }

    /// The locks that only these tables have.
    pub(super) fn all(&self,rows:&mut Vec<(Resource,u32,u8,bool)>) {
        for part in &self.parts {
            for (r,place) in part.places.lock().unwrap_or_else(|e|e.into_inner()).iter() {
                let Place::Here(owner,modes) = place else { continue };
                for m in 0..8u8 { if modes & bit(m) != 0 { rows.push((r.clone(),*owner,m,true)); } }
            }
        }
    }
}
