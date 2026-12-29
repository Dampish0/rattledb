//! Columns of all rows of a twig, packed (see [`Packed`]).
//!
//! The arrays of single leaves are short, and most of what a query costs is
//! then to go from one to the next. So the columns of all leaves of a twig
//! become one strip each, and the query sees many leaves as one run of rows.
//! As long as there is memory, leaves keep the arrays that a query made, and
//! the next query makes strips of them. When memory is short, the rows are
//! mostly in the scratch file, and the first query that reads them all makes
//! the strips at once, because it is dear to read them again.
//!
//! A strip takes a few bytes for each row and the rows take a hundred. So
//! strips stay when rows go: they have a share of the memory of their own,
//! and beyond it those that nobody used lately go to a file. To read one back
//! takes a hundredth of the time that it takes to make it.
//!
//! A strip is about the very leaves that it was made from. A twig that takes
//! over from another one, after a change, keeps its strips: what they have of
//! leaves that both share is still right, and the others are read by
//! themselves until that costs more than new strips. These take the rows of
//! unchanged leaves from the old ones.
use super::*;
use columns::{Dictionary, Line, Packed, Part, Slice};

/// So many leaves are one block, which has its own least and greatest number.
/// A run of rows lies in one of them.
const BLOCK: usize = 32;
/// New strips take the place of others once queries have read so many leaves
/// beside them, and so many more for each column: what it takes to make them.
const CHANGED: usize = 16;
const EACH: usize = 8;
/// Fewer leaves aren't worth it.
const SMALL: usize = 4;
/// With so many twigs for each part, a part has whole ones.
const TWIGS: usize = 8;
/// When memory is short, strips may take this part of it.
pub(super) const STRIPS: usize = 8;
/// A twig that was changed so often since somebody read its strips has none.
const IDLE: usize = 1024;
/// So often a column is packed with another list, because other threads have
/// made theirs meanwhile.
const AGAIN: usize = 4;
/// So many strips may be made again for a query that hopes to be brief.
const BRIEF: usize = 8;

/// Strips and lists in memory, and the file for the others.
#[derive(Default)]
pub(super) struct Rack {
    /// The bytes of those in memory.
    live: AtomicUsize,
    ring: Mutex<(VecDeque<Weak<Kept>>,usize)>,
    pub(super) file: Option<Arc<Scratch>>,
}

impl Rack {
    fn enter(&self, kept: &Arc<Kept>) {
        let mut ring = lock(&self.ring);
        let (held,sweep) = &mut *ring;
        held.push_back(Arc::downgrade(kept));
        if held.len() > *sweep {
            held.retain(|k| k.strong_count() != 0);
            *sweep = held.len().saturating_mul(2).saturating_add(1024);
        }
    }

    /// Lets those go that nobody used lately until the others take no more
    /// than `most` bytes.
    pub(super) fn cut(&self, most: usize) {
        if self.live.load(Ordering::Relaxed) <= most { return; }
        let most = most.saturating_sub(most / 16);
        // Twice around: the first time takes the marks of recent use away.
        // Once more for lists, which go after all strips that use them.
        let mut left = lock(&self.ring).0.len().saturating_mul(3);
        while left > 0 && self.live.load(Ordering::Relaxed) > most {
            left = left.saturating_sub(1);
            let Some(kept) = lock(&self.ring).0.pop_front() else { break; };
            let stays = kept.upgrade().map_or(false,|k| !k.turn(self.file.as_deref()));
            if stays { lock(&self.ring).0.push_back(kept); }
        }
    }
}

/// What can go to the file.
#[derive(Clone)]
enum Thing { Column(Arc<Packed>), List(Arc<Dictionary>) }

/// What stays of it.
enum Trace {
    /// What the strip says without its rows, whether that means something,
    /// and the list of its texts.
    Column(Arc<Packed>,bool,Option<Arc<Kept>>),
    List(Line),
}

/// A strip, or a list of texts that several share, in memory or in the file.
pub(super) struct Kept {
    trace: Trace,
    here: Mutex<(Option<Thing>,Option<Place>)>,
    /// Whether it is in neither, and has to be made again.
    lost: AtomicBool,
    used: AtomicBool,
    cache: Arc<Cache>,
    weight: usize,
    /// What is charged for the trace.
    charged: usize,
}

impl Kept {
    fn new(cache: &Arc<Cache>, thing: Thing, list: Option<Arc<Kept>>) -> Arc<Kept> {
        let (trace,weight,more) = match &thing {
            Thing::Column(p) => { let head = p.head(); let more = head.weight(); (Trace::Column(Arc::new(head),p.numbers(),list),p.weight(),more) }
            Thing::List(d) => (Trace::List(d.line().clone()),d.weight(),0),
        };
        let charged = more.saturating_add(std::mem::size_of::<Kept>()).saturating_add(64);
        cache.meter.add(charged);
        let kept = Arc::new(Kept { trace,here: Mutex::new((Some(thing),None)),lost: AtomicBool::new(false),used: AtomicBool::new(true),cache: cache.clone(),weight,charged });
        kept.come();
        kept
    }

    /// It is in memory now.
    fn come(self: &Arc<Self>) {
        self.cache.meter.add(self.weight);
        self.cache.rack.live.fetch_add(self.weight,Ordering::Relaxed);
        self.cache.rack.enter(self);
        let share = self.cache.share.load(Ordering::Relaxed);
        if self.cache.over(share / 4) { self.cache.rack.cut(share / STRIPS); }
        self.cache.trim();
    }

    /// It isn't any more.
    fn gone(&self) {
        self.cache.meter.sub(self.weight);
        self.cache.rack.live.fetch_sub(self.weight,Ordering::Relaxed);
    }

    /// Reads it back if it is in the file. Others who want it wait for that
    /// and don't read it too. None if it is lost.
    fn get(self: &Arc<Self>) -> Option<Thing> {
        if !self.used.load(Ordering::Relaxed) { self.used.store(true,Ordering::Relaxed); }
        let mut here = lock(&self.here);
        if let Some(thing) = &here.0 { return Some(thing.clone()); }
        let read = here.1.and_then(|place| self.read(place));
        if read.is_none() { self.lost.store(true,Ordering::Relaxed); }
        here.0 = read.clone();
        drop(here);
        if read.is_some() { self.come(); }
        read
    }

    fn read(&self, place: Place) -> Option<Thing> {
        let bytes = self.cache.rack.file.as_ref()?.read(place).ok()?;
        match &self.trace {
            Trace::List(line) => Dictionary::read(line,&bytes).map(|d| Thing::List(Arc::new(d))),
            Trace::Column(head,_,list) => {
                let words = match list { Some(l) => Some(l.words()?), None => None };
                head.filled(words,&bytes).map(|p| Thing::Column(Arc::new(p)))
            }
        }
    }

    fn column(self: &Arc<Self>) -> Option<Arc<Packed>> { match self.get()? { Thing::Column(p) => Some(p), Thing::List(_) => None } }

    fn words(self: &Arc<Self>) -> Option<Arc<Dictionary>> { match self.get()? { Thing::List(d) => Some(d), Thing::Column(_) => None } }

    /// Whether it is a list of the same line.
    fn follows(&self, other: &Kept) -> bool { match (&self.trace,&other.trace) { (Trace::List(a),Trace::List(b)) => Arc::ptr_eq(a,b), _ => false } }

    /// The column, or at least what it says without its rows if it is in the
    /// file. Whoever asks for no more doesn't make it stay.
    fn told(self: &Arc<Self>) -> Option<Arc<Packed>> {
        let Trace::Column(head,true,_) = &self.trace else { return self.column(); };
        Some(head.clone())
    }

    /// Goes to the file, unless somebody used it since the last turn. True if
    /// it isn't in memory any more. Without room in the file it is lost.
    fn turn(&self, file: Option<&Scratch>) -> bool {
        if self.used.swap(false,Ordering::Relaxed) { return false; }
        // Somebody reads it just now.
        let Ok(mut here) = self.here.try_lock() else { return false; };
        let bytes = match &here.0 {
            None => return true,
            // The strips that use the list have it.
            Some(Thing::List(d)) if Arc::strong_count(d) > 1 => return false,
            Some(_) if here.1.is_some() => None,
            Some(Thing::List(d)) => Some(d.write()),
            Some(Thing::Column(p)) => Some(p.write()),
        };
        if let Some(bytes) = bytes { here.1 = file.and_then(|f| f.write(&bytes)); }
        if here.1.is_none() { self.lost.store(true,Ordering::Relaxed); }
        here.0 = None;
        drop(here);
        self.gone();
        true
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        let (thing,place) = std::mem::take(inside(&mut self.here));
        if thing.is_some() { self.gone(); }
        self.cache.meter.sub(self.charged);
        if let (Some(place),Some(file)) = (place,&self.cache.rack.file) { file.free(place); }
    }
}

struct Strip {
    /// The number of the column.
    slot: usize,
    /// None if it can't be packed. The leaves have their own arrays then.
    kept: Option<Arc<Kept>>,
    /// Whether somebody wanted it since the strips were made.
    asked: AtomicBool,
}

impl Strip {
    fn new(slot: usize, kept: Option<Arc<Kept>>) -> Strip { Strip { slot,kept,asked: AtomicBool::new(false) } }

    /// The list of its texts.
    fn list(&self) -> Option<&Arc<Kept>> { match &self.kept.as_ref()?.trace { Trace::Column(_,_,list) => list.as_ref(), Trace::List(_) => None } }

    fn lost(&self) -> bool { self.kept.as_ref().map_or(false,|k| k.lost.load(Ordering::Relaxed)) }
}

pub(super) struct Strips<T: Entry> {
    /// They aren't kept alive, only their addresses.
    leaves: Vec<Weak<Leaf<T>>>,
    /// The list that these were, and which of its parts others stood in for.
    /// Nobody can change it or make another at its address as long as this is here.
    list: Weak<super::Parts<Leaf<T>>>,
    fresh: Vec<usize>,
    /// The first row of each leaf, and the end of the last.
    starts: Vec<usize>,
    columns: Vec<Strip>,
    /// How many leaves queries have read beside these.
    beside: AtomicUsize,
    /// No leaf has a later version.
    newest: u64,
    meter: Arc<Meter>,
    charged: usize,
}

impl<T: Entry> Drop for Strips<T> {
    fn drop(&mut self) { self.meter.sub(self.charged); }
}

impl<T: Entry> Strips<T> {
    /// Whether it was made from one of these leaves, as far as the first and
    /// the last tell.
    pub(super) fn knows(&self, leaves: &[Arc<Leaf<T>>]) -> bool {
        for leaf in [leaves.first(),leaves.last()].into_iter().flatten() {
            if self.place(leaf,0).is_some() { return true; }
        }
        false
    }

    /// The first place of a leaf that isn't before `from`.
    fn place(&self, leaf: &Arc<Leaf<T>>, from: usize) -> Option<usize> {
        let asked = Arc::as_ptr(leaf);
        for (n,w) in self.leaves.iter().enumerate().skip(from) {
            if std::ptr::eq(w.as_ptr(),asked) { return Some(n); }
        }
        None
    }

    /// Whether these are the very leaves that it was made from, which takes
    /// no look at each of them.
    fn same(&self, leaves: &List<Leaf<T>>) -> bool {
        if self.list.as_ptr().addr() != Arc::as_ptr(&leaves.parts).addr() || self.fresh.len() != leaves.fresh.len() { return false; }
        for (n,f) in self.fresh.iter().zip(&leaves.fresh) {
            let Some(known) = self.leaves.get(*n) else { return false; };
            if *n != f.0 || known.as_ptr().addr() != Arc::as_ptr(&f.1).addr() { return false; }
        }
        true
    }

    /// Where each of the leaves is in here.
    fn places(&self, leaves: &List<Leaf<T>>) -> Vec<Option<usize>> {
        let mut out = Vec::with_capacity(leaves.len());
        let mut walk = Walk::of(leaves);
        let mut next = 0usize;
        while let Some(leaf) = walk.part() {
            let place = self.place(leaf,next);
            if let Some(p) = place { next = p.saturating_add(1); }
            out.push(place);
            walk.step();
        }
        out
    }
}

/// The first row of every block of these leaves.
pub(super) fn edges(leaves: &List<Leaf<RowEntry>>) -> Vec<usize> { starts(leaves).iter().take(leaves.len()).step_by(BLOCK).copied().collect() }

/// The first row of each leaf, and the end of the last.
fn starts(leaves: &List<Leaf<RowEntry>>) -> Vec<usize> {
    let mut starts = Vec::with_capacity(leaves.len().saturating_add(1));
    let mut rows = 0usize;
    let mut walk = Walk::of(leaves);
    while let Some(leaf) = walk.part() {
        starts.push(rows);
        rows = rows.saturating_add(leaf.len);
        walk.step();
    }
    starts.push(rows);
    starts
}

impl Strips<RowEntry> {
    /// For `leaves`, which are those of `old` after a fill of column `slot`
    /// with `values`: the strips of the other columns are still right. None if
    /// the values aren't about just these rows.
    pub(super) fn after(old: &Twig<RowEntry>, leaves: &List<Leaf<RowEntry>>, slot: usize, values: &Arc<Packed>, newest: u64, home: &Home) -> Option<Arc<Strips<RowEntry>>> {
        let cache = home.cache.as_ref().filter(|c| c.scratch.is_some() && leaves.len() >= SMALL)?;
        let (starts,edges) = (starts(leaves),edges(leaves));
        if starts.last() != Some(&values.len()) || !values.divided(&edges) { return None; }
        let mut columns = vec![Strip::new(slot,Some(Kept::new(cache,Thing::Column(values.clone()),None)))];
        if let Some(known) = old.strips.now().filter(|s| s.same(&old.leaves)) {
            for s in known.columns.iter().filter(|s| s.slot != slot && !s.lost()) {
                columns.push(Strip { slot: s.slot,kept: s.kept.clone(),asked: AtomicBool::new(s.asked.load(Ordering::Relaxed)) });
            }
        }
        columns.sort_by_key(|s| s.slot);
        let charged = charged(leaves.len(),columns.len());
        cache.meter.add(charged);
        Some(Arc::new(Strips { leaves: leaves.all().iter().map(Arc::downgrade).collect(),list: Arc::downgrade(&leaves.parts),fresh: leaves.fresh.iter().map(|f| f.0).collect(),
            starts,columns,beside: AtomicUsize::new(0),newest,meter: cache.meter.clone(),charged }))
    }
}

/// What strips take beside their columns.
fn charged(leaves: usize, columns: usize) -> usize {
    leaves.saturating_mul(16).saturating_add(columns.saturating_mul(std::mem::size_of::<Strip>())).saturating_add(std::mem::size_of::<Strips<RowEntry>>())
}

/// Where a twig and those that take over from it have their strips.
pub(super) struct Slot<T: Entry> {
    held: Mutex<Option<Arc<Strips<T>>>>,
    /// Who makes strips has this, so that nobody else makes the same.
    making: Mutex<()>,
    /// Whether somebody has read the twig by its columns.
    seen: AtomicBool,
    /// How many changes there were since somebody did.
    idle: AtomicUsize,
}

impl<T: Entry> Default for Slot<T> {
    fn default() -> Self { Slot { held: Mutex::new(None),making: Mutex::new(()),seen: AtomicBool::new(false),idle: AtomicUsize::new(0) } }
}

impl<T: Entry> Slot<T> {
    pub(super) fn with(strips: Option<Arc<Strips<T>>>) -> Arc<Slot<T>> { Arc::new(Slot { held: Mutex::new(strips),..Slot::default() }) }

    pub(super) fn now(&self) -> Option<Arc<Strips<T>>> { lock(&self.held).clone() }

    pub(super) fn was_seen(&self) -> bool { self.seen.load(Ordering::Relaxed) }

    pub(super) fn seen(&self, seen: bool) { self.seen.store(seen,Ordering::Relaxed); }

    /// Another twig takes over. Strips that nobody reads any more go, also
    /// because they keep the memory of the leaves that they were made from.
    pub(super) fn passed(&self) {
        if self.idle.fetch_add(1,Ordering::Relaxed) != IDLE { return; }
        let old = lock(&self.held).take();
        drop(old);
    }
}

/// Which strips a visitor of all rows has made if they aren't there.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Haste {
    /// All: it reads all rows.
    All,
    /// It may stop at an early row, so the first twig isn't packed for it,
    /// unless somebody has read that one before.
    Some,
    /// None: it wants only what is known already.
    Brief,
}

/// The list of texts for each column that was made last for a relation. Several
/// threads that pack its twigs at the same time find the same one here, so
/// that a group is at one place in most twigs.
#[derive(Default)]
pub(super) struct Lists(Mutex<Vec<(usize,Weak<Kept>)>>);

impl Lists {
    fn get(&self, slot: usize) -> Option<Arc<Kept>> { lock(&self.0).iter().find(|l| l.0 == slot).and_then(|l| l.1.upgrade()) }

    /// Makes `list` the last one. But if somebody else was faster since
    /// `known` was looked at, that one is returned, unless it is of no use for
    /// whoever has begun with `known`.
    fn put(&self, slot: usize, list: &Arc<Kept>, known: Option<&Arc<Kept>>) -> Option<Arc<Kept>> {
        let mut all = lock(&self.0);
        if let Some(l) = all.iter_mut().find(|l| l.0 == slot) {
            if let Some(now) = l.1.upgrade() {
                let near = match known { None => true, Some(k) => !Arc::ptr_eq(k,&now) && now.follows(k) };
                if near { return Some(now); }
            }
            l.1 = Arc::downgrade(list);
            return None;
        }
        all.push((slot,Arc::downgrade(list)));
        None
    }
}

/// What strips have for a query.
struct View {
    /// Whether the strips are about the twig's leaves and no others.
    same: bool,
    /// If not, the place in the strips for each leaf of the twig.
    places: Vec<Option<usize>>,
    strips: Option<Arc<Strips<RowEntry>>>,
    /// The wanted columns. None for one that isn't there, or only in the leaves.
    kept: Vec<Option<Arc<Kept>>>,
    /// The same with their rows, after `fill`.
    packed: Vec<Option<Arc<Packed>>>,
    /// Those of all leaves that were just made and can't be packed.
    own: Vec<(usize,Vec<Made>)>,
    /// Whether they were made for this query.
    new: bool,
    /// Whether all of them were found, packed or not.
    known: bool,
    /// Whether all of them are packed.
    whole: bool,
}

impl View {
    fn of(strips: Option<Arc<Strips<RowEntry>>>, wanted: &[usize], leaves: &List<Leaf<RowEntry>>, hints: &mut Hints) -> View {
        let mut view = View { same: false,places: Vec::new(),strips: None,kept: Vec::with_capacity(wanted.len()),packed: Vec::new(),own: Vec::new(),new: false,known: false,whole: false };
        let Some(strips) = strips else { return view; };
        view.known = true;
        for w in wanted {
            let Some(strip) = strips.columns.iter().find(|s| s.slot == *w && !s.lost()) else { view.known = false; view.kept.push(None); continue; };
            if !strip.asked.load(Ordering::Relaxed) { strip.asked.store(true,Ordering::Relaxed); }
            if let Some(list) = strip.list() { hints.list(*w,list); }
            view.kept.push(strip.kept.clone());
        }
        view.whole = view.kept.iter().all(|p| p.is_some());
        view.same = strips.same(leaves);
        if !view.same { view.places = strips.places(leaves); }
        view.strips = Some(strips);
        view
    }

    /// Has the rows of the columns in memory. One that is lost is read as if
    /// it had never been there.
    fn fill(&mut self) {
        if !self.packed.is_empty() { return; }
        for k in &self.kept { self.packed.push(k.as_ref().and_then(|k| k.column())); }
        self.whole = self.whole && self.packed.iter().all(|p| p.is_some());
    }

    /// The columns as far as they are known without their rows.
    fn told(&self, rows: usize) -> Option<Whole> {
        let mut columns = Vec::with_capacity(self.kept.len());
        for k in &self.kept { columns.push(k.as_ref()?.told()?); }
        Some(Whole { rows,columns })
    }

    /// The place of leaf `n` of the twig in the strips.
    fn place(&self, n: usize) -> Option<usize> { if self.same { Some(n) } else { self.places.get(n).copied().flatten() } }

    /// How many leaves aren't in the strips.
    fn changed(&self) -> usize { self.places.iter().filter(|p| p.is_none()).count() }

    /// Counts the leaves that the query has to read by themselves. True if
    /// there were so many by now that new strips are worth it.
    fn stale(&self) -> bool {
        let (changed,Some(strips)) = (self.changed(),&self.strips) else { return false; };
        if changed == 0 { return false; }
        let beside = strips.beside.fetch_add(changed,Ordering::Relaxed).saturating_add(changed);
        // One that couldn't be packed may be another one by now.
        beside >= CHANGED.saturating_add(strips.columns.len().saturating_mul(EACH)) && (self.whole || changed.saturating_mul(2) >= self.places.len())
    }

    /// Where the run ends that leaf `from` begins.
    fn end(&self, from: usize, to: usize) -> usize {
        let mut next = from.saturating_add(1);
        let Some(place) = self.place(from).filter(|_| self.whole) else { return next; };
        if self.same { return (place / BLOCK).saturating_add(1).saturating_mul(BLOCK).min(to); }
        let mut there = place.saturating_add(1);
        while next < to && there % BLOCK != 0 && self.place(next) == Some(there) {
            next = next.saturating_add(1);
            there = there.saturating_add(1);
        }
        next
    }

    /// Wanted column `n` of `count` leaves from place `from` of the strips on.
    fn slice(&self, n: usize, from: usize, count: usize) -> Option<Slice> {
        let starts = &self.strips.as_ref()?.starts;
        Some(Slice::new(self.packed.get(n)?.as_ref()?,*starts.get(from)?,*starts.get(from.saturating_add(count))?,from / BLOCK))
    }

    /// Wanted column `n` of leaf `leaf` of the twig, if it was just made.
    fn made(&self, n: usize, leaf: usize) -> Option<Made> { self.own.iter().find(|o| o.0 == n).and_then(|o| o.1.get(leaf)).cloned() }
}

/// What a reader has learned from one twig that helps it to pack the next.
#[derive(Default)]
pub struct Hints {
    /// The list of a column's texts.
    lists: Vec<(usize,Arc<Kept>)>,
    /// Columns that couldn't be packed, and the most rows of a twig for which
    /// that was so.
    refused: Vec<(usize,usize)>,
}

impl Hints {
    fn list(&mut self, slot: usize, list: &Arc<Kept>) {
        match self.lists.iter_mut().find(|h| h.0 == slot) {
            Some(h) => if !Arc::ptr_eq(&h.1,list) { h.1 = list.clone(); },
            None => self.lists.push((slot,list.clone())),
        }
    }

    /// `rows` rows of the column couldn't be packed.
    fn refuse(&mut self, slot: usize, rows: usize) {
        match self.refused.iter_mut().find(|r| r.0 == slot) {
            Some(r) => r.1 = r.1.max(rows),
            None => self.refused.push((slot,rows)),
        }
    }
}

/// Some neighbouring leaves of one twig.
pub(crate) struct Run<'a> {
    leaves: &'a List<Leaf<RowEntry>>,
    /// The first of them, and the one behind the last.
    from: usize,
    to: usize,
    view: &'a View,
    /// The place of the first in the strips.
    place: Option<usize>,
}

/// The columns of all rows of a twig, for a query that can do without the
/// single rows.
pub struct Whole {
    pub rows: usize,
    /// Those that were asked for, in this order. Whoever is asked first
    /// ([`crate::Txn::stretches`]) may get some that have no rows, but say
    /// everything else.
    pub columns: Vec<Arc<Packed>>,
}

impl<'a> Run<'a> {
    /// How many leaves these are.
    pub fn len(&self) -> usize { self.to.saturating_sub(self.from) }

    pub fn leaf(&self, n: usize) -> Option<&'a Arc<Leaf<RowEntry>>> { self.leaves.at(self.from.checked_add(n).filter(|n| *n < self.to)?) }

    /// How many rows they have.
    pub fn rows(&self) -> usize {
        // It takes a while to ask each of them.
        if let (Some(place),Some(strips)) = (self.place,&self.view.strips) {
            if let (Some(from),Some(to)) = (strips.starts.get(place),strips.starts.get(place.saturating_add(self.len()))) { return to.saturating_sub(*from); }
        }
        let mut n = 0usize;
        for at in 0..self.len() { n = n.saturating_add(self.leaf(at).map_or(0,|l| l.count())); }
        n
    }

    /// The columns `wanted`, which are those that the run was made for. For
    /// one leaf, `make` has to get those that nobody made before.
    pub fn columns<F>(&self, wanted: &[usize], mut make: F) -> Result<Vec<Option<Part>>,SqlError>
    where F: FnMut(&Arc<Leaf<RowEntry>>,&[usize]) -> Result<Vec<Made>,SqlError> {
        let mut out = Vec::with_capacity(wanted.len());
        let Some(leaf) = self.leaf(0).filter(|_| self.len() == 1) else {
            for n in 0..wanted.len() { out.push(self.place.and_then(|p| self.view.slice(n,p,self.len())).map(Part::Packed)); }
            return Ok(out);
        };
        let mut own = leaf.columns(wanted);
        let mut missing = Vec::new();
        for (n,(w,own)) in wanted.iter().zip(own.iter_mut()).enumerate() {
            if own.is_none() { *own = self.view.made(n,self.from); }
            if own.is_some() { continue; }
            if self.place.is_none() || self.view.packed.get(n).map_or(true,|p| p.is_none()) { missing.push(*w); }
        }
        let mut made = if missing.is_empty() { Vec::new() } else { make(leaf,&missing)? }.into_iter();
        for (n,own) in own.into_iter().enumerate() {
            out.push(match own {
                Some(c) => c.map(Part::Made),
                None => match self.place.and_then(|p| self.view.slice(n,p,1)) {
                    Some(s) => Some(Part::Packed(s)),
                    None => made.next().flatten().map(Part::Made),
                },
            });
        }
        Ok(out)
    }

    /// One of its leaves.
    pub fn one(&self, n: usize) -> Option<Run<'a>> {
        if n >= self.len() { return None; }
        let from = self.from.saturating_add(n);
        Some(Run { leaves: self.leaves,from,to: from.saturating_add(1),view: self.view,place: self.place.map(|p| p.saturating_add(n)) })
    }
}

/// A strip in the making.
struct Task { slot: usize, old: Option<Arc<Packed>>, list: Option<Arc<Kept>>, parts: Vec<Made> }

impl Twig<RowEntry> {
    /// What the strips have of the columns `wanted`, after making them if they
    /// are missing (`first`), or if too many leaves have changed (`again`).
    fn view(&self, wanted: &[usize], hints: &mut Hints, lists: &Lists, first: bool, again: bool) -> View {
        let slot = &self.strips;
        slot.idle.store(0,Ordering::Relaxed);
        let mut view = View::of(slot.now(),wanted,&self.leaves,hints);
        if wanted.is_empty() || self.leaves.len() < SMALL { return view; }
        let wants = if view.known { view.stale() && again } else { first };
        if !wants { return view; }
        // Who can do with the old ones doesn't wait for new ones.
        let turn = if view.known { slot.making.try_lock().ok() } else { Some(lock(&slot.making)) };
        if turn.is_none() { return view; }
        // Somebody else may have made them in the meantime.
        let now = slot.now();
        if now.as_ref().map(|s| Arc::as_ptr(s).addr()) != view.strips.as_ref().map(|s| Arc::as_ptr(s).addr()) {
            let other = View::of(now,wanted,&self.leaves,hints);
            if other.known { return other; }
            view = other;
        }
        let Some((made,own)) = self.pack(&view,wanted,hints,lists) else { return view; };
        let mut held = lock(&slot.held);
        // A reader of older rows leaves the others theirs.
        let old = if held.as_ref().map_or(true,|h| h.newest <= made.newest) { held.replace(made.clone()) } else { None };
        drop(held);
        drop(old);
        view = View::of(Some(made),wanted,&self.leaves,hints);
        view.own = own;
        view.new = true;
        view
    }

    /// Makes strips of the columns `wanted` and of those that there are.
    /// Those of the leaves come along that can't be packed. None if a later
    /// query has to do it, or if the rows can't be read.
    fn pack(&self, view: &View, wanted: &[usize], hints: &mut Hints, lists: &Lists) -> Option<(Arc<Strips<RowEntry>>,Vec<(usize,Vec<Made>)>)> {
        let cache = self.leaves.at(0)?.home.cache.as_ref().filter(|c| c.scratch.is_some())?;
        let short = cache.over(cache.share.load(Ordering::Relaxed) / 4);
        let leaves = self.leaves.all();
        for (n,leaf) in leaves.iter().enumerate() {
            if !leaf.entered.load(Ordering::Acquire) { return None; }
            // With enough memory the leaves keep what this query makes of them.
            if short || view.known { continue; }
            let mut missing = Vec::new();
            for (at,w) in wanted.iter().enumerate() { if view.place(n).is_none() || view.kept.get(at).map_or(true,|k| k.is_none()) { missing.push(*w); } }
            // One that waits for its rows can't keep columns.
            if !missing.is_empty() && leaf.columns(&missing).iter().any(|c| c.is_none()) && !leaf.waits() { return None; }
        }
        let none = Vec::new();
        let old = view.strips.as_ref().map_or(&none,|s| &s.columns);
        let same = view.strips.as_ref().map_or(false,|s| s.leaves.len() == leaves.len()) && (0..leaves.len()).all(|n| view.place(n) == Some(n));
        let (mut columns,mut tasks) = (Vec::with_capacity(old.len()),Vec::new());
        for s in old {
            let asked = wanted.contains(&s.slot);
            // Those that nobody asks for go when it is some work to keep them.
            if !asked && (s.lost() || !same && !s.asked.load(Ordering::Relaxed)) { continue; }
            if !s.lost() && (same || s.kept.is_none() && !asked) { columns.push(Strip::new(s.slot,s.kept.clone())); continue; }
            tasks.push(Task { slot: s.slot,old: s.kept.as_ref().and_then(|k| k.column()),list: s.list().cloned(),parts: Vec::with_capacity(leaves.len()) });
        }
        for w in wanted { if !old.iter().any(|s| s.slot == *w) { tasks.push(Task { slot: *w,old: None,list: None,parts: Vec::with_capacity(leaves.len()) }); } }
        tasks.sort_by_key(|t| t.slot);
        let mut starts = Vec::with_capacity(leaves.len().saturating_add(1));
        let mut rows = 0usize;
        for (n,leaf) in leaves.iter().enumerate() {
            starts.push(rows);
            rows = rows.saturating_add(leaf.len);
            self.gather(leaf,view,n,&mut tasks)?;
        }
        let edges: Vec<usize> = starts.iter().step_by(BLOCK).copied().collect();
        starts.push(rows);
        let mut own = Vec::new();
        for task in tasks {
            let (slot,made) = (task.slot,strip(cache,&task,&edges,rows,hints,lists));
            if made.is_none() { hints.refuse(slot,rows); }
            if let (None,Some(n)) = (&made,wanted.iter().position(|w| *w == slot)) { own.push((n,task.parts)); }
            columns.push(Strip::new(slot,made));
        }
        columns.sort_by_key(|s| s.slot);
        for leaf in &leaves { leaf.forget(&|slot| columns.iter().any(|s| s.slot == slot && s.kept.is_some())); }
        let charged = charged(leaves.len(),columns.len());
        cache.meter.add(charged);
        let made = Arc::new(Strips { leaves: leaves.iter().map(Arc::downgrade).collect(),list: Arc::downgrade(&self.leaves.parts),
            fresh: self.leaves.fresh.iter().map(|f| f.0).collect(),starts,columns,beside: AtomicUsize::new(0),newest: self.newest,meter: cache.meter.clone(),charged });
        cache.trim();
        Some((made,own))
    }

    /// The columns of leaf `n` for these strips: its own, or what the old
    /// strips have of it, or else from its rows. None if these can't be read.
    fn gather(&self, leaf: &Arc<Leaf<RowEntry>>, view: &View, n: usize, tasks: &mut [Task]) -> Option<()> {
        let place = view.place(n);
        let slots: Vec<usize> = tasks.iter().map(|t| t.slot).collect();
        let mut missing = Vec::new();
        for (task,own) in tasks.iter_mut().zip(leaf.columns(&slots)) {
            if let Some(own) = own { task.parts.push(own); continue; }
            let known = || {
                let starts = &view.strips.as_ref()?.starts;
                let place = place?;
                Some(Slice::new(task.old.as_ref()?,*starts.get(place)?,*starts.get(place.saturating_add(1))?,place / BLOCK).apart())
            };
            let known = known();
            if known.is_none() { missing.push(task.slot); }
            task.parts.push(known.map(Arc::new));
        }
        if missing.is_empty() { return Some(()); }
        let mut made = Leaf::gather(leaf,&missing,false).ok()?.into_iter();
        for task in tasks.iter_mut().filter(|t| missing.contains(&t.slot)) {
            if let (Some(part),Some(made)) = (task.parts.last_mut(),made.next()) { *part = made; }
        }
        Some(())
    }
}

/// Packs one column of all leaves. None if that can't be.
fn strip(cache: &Arc<Cache>, task: &Task, edges: &[usize], rows: usize, hints: &mut Hints, lists: &Lists) -> Option<Arc<Kept>> {
    let mut parts = Vec::with_capacity(task.parts.len());
    for p in &task.parts { parts.push(p.clone()?); }
    let refused = hints.refused.iter().find(|r| r.0 == task.slot).map_or(0,|r| r.1);
    let mut known = hints.lists.iter().find(|h| h.0 == task.slot).map(|h| h.1.clone()).or_else(|| lists.get(task.slot)).or_else(|| task.list.clone());
    let mut more = AGAIN;
    loop {
        let had = known.as_ref().and_then(|l| l.words());
        let mut words = had.clone();
        // Each has as many rows as it says, or it isn't packed.
        let packed = Packed::after(&parts,edges,&mut words,refused).filter(|p| p.len() == rows)?;
        let list = match (packed.dictionary(),&had,&known) {
            (None,..) => None,
            (Some(d),Some(had),Some(known)) if Arc::ptr_eq(d,had) => Some(known.clone()),
            (Some(d),..) => {
                let list = Kept::new(cache,Thing::List(d.clone()),None);
                if let Some(other) = lists.put(task.slot,&list,known.as_ref()) {
                    more = more.saturating_sub(1);
                    if more != 0 { known = Some(other); continue; }
                }
                Some(list)
            }
        };
        if let Some(list) = &list { hints.list(task.slot,list); }
        return Some(Kept::new(cache,Thing::Column(Arc::new(packed)),list));
    }
}

impl Pages<RowEntry> {
    pub(crate) fn twig_count(&self) -> usize { self.twigs.len() }

    /// How many rows twig `n` has.
    pub(crate) fn rows_of(&self, n: usize) -> usize { self.twigs.at(n).map_or(0,|t| t.count()) }

    /// The columns `wanted` of twig `n`, if all of them are packed.
    pub(crate) fn whole(&self, n: usize, wanted: &[usize], hints: &mut Hints) -> Option<Whole> {
        let twig = self.twigs.at(n)?;
        let mut view = twig.view(wanted,hints,&self.lists,true,true);
        if !view.whole || !view.same { return None; }
        view.fill();
        if !view.whole { return None; }
        Some(Whole { rows: twig.count(),columns: view.packed.into_iter().flatten().collect() })
    }

    /// Visits the leaves of these twigs as `runs` does.
    pub(crate) fn some_runs(&self, twigs: &[usize], wanted: &[usize], each: &mut dyn FnMut(Run) -> Result<bool,SqlError>) -> Result<(),SqlError> {
        let mut hints = Hints::default();
        for twig in twigs.iter().filter_map(|n| self.twigs.at(*n)) {
            let mut view = twig.view(wanted,&mut hints,&self.lists,true,true);
            view.fill();
            let mut n = 0usize;
            while n < twig.leaves.len() {
                let stop = view.end(n,twig.leaves.len());
                if !each(Run { leaves: &twig.leaves,from: n,to: stop,view: &view,place: view.place(n) })? { return Ok(()); }
                n = stop;
            }
        }
        Ok(())
    }

    /// Visits the leaves of one part, as `leaves_part` does, but
    /// several together where strips have the columns `wanted` of them. If
    /// they have all of a twig's, `whole` is asked first, and if it says true,
    /// nobody has to visit its leaves.
    pub(crate) fn runs<F>(&self, part: usize, of: usize, wanted: &[usize], haste: Haste, whole: &mut dyn FnMut(&Whole) -> Result<bool,SqlError>, mut each: F) -> Result<(),SqlError>
    where F: FnMut(Run) -> Result<bool,SqlError> {
        let all = self.leaf_count();
        let edge = |n: usize| if n >= of { all } else { all.saturating_mul(n) / of.max(1) };
        let (from,to) = (edge(part),edge(part.saturating_add(1)));
        let twigs = self.twigs.len() >= of.saturating_mul(TWIGS);
        let mut hints = Hints::default();
        // How many twigs it has met, and for how many it had strips made.
        let (mut at,mut met,mut made) = (0usize,0usize,0usize);
        for i in 0..self.twigs.len() {
            let Some(twig) = self.twigs.at(i) else { break; };
            let next = at.saturating_add(twig.leaves.len());
            let (mut n,mut end) = (from.saturating_sub(at),to.saturating_sub(at).min(twig.leaves.len()));
            // The part where a twig begins has all of it then.
            if twigs { (n,end) = (0,if at >= from && at < to { twig.leaves.len() } else { 0 }); }
            if next > from && n < end {
                let seen = twig.strips.seen.swap(true,Ordering::Relaxed);
                let first = match haste { Haste::All => true, Haste::Some => seen || met != 0, Haste::Brief => false };
                let mut view = twig.view(wanted,&mut hints,&self.lists,first,haste != Haste::Brief || made < BRIEF);
                made = made.saturating_add(usize::from(view.new));
                met = met.saturating_add(1);
                if n == 0 && end == twig.leaves.len() && view.whole && (view.same || wanted.is_empty()) {
                    // What they say without their rows may be enough.
                    let mut more = true;
                    if let Some(told) = view.told(twig.count()) {
                        more = told.columns.iter().any(|c| c.is_empty());
                        if whole(&told)? { n = end; }
                    }
                    if more && n < end {
                        view.fill();
                        let columns: Vec<Arc<Packed>> = view.packed.iter().flatten().cloned().collect();
                        if columns.len() == wanted.len() && whole(&Whole { rows: twig.count(),columns })? { n = end; }
                    }
                }
                if n < end { view.fill(); }
                while n < end {
                    let stop = view.end(n,end);
                    if !each(Run { leaves: &twig.leaves,from: n,to: stop,view: &view,place: view.place(n) })? { return Ok(()); }
                    n = stop;
                }
            }
            if next >= to { break; }
            at = next;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use types::Value;

    fn row(n: u32, version: u64, text: &str) -> RowEntry {
        let number = if n % 7 == 0 { Value::Null } else { Value::Int4(n as i32 - 5000) };
        // The last column is one that nobody can pack.
        let Ok(bytes) = crate::encode_row(&[number,Value::Text(text.to_string()),Value::Text(format!("{}-{}",n,version))]) else { panic!("not encoded"); };
        ((n,1),(u64::from(n),version,Bytes::whole(Arc::new(bytes))))
    }

    /// All rows as the runs show them, and the most leaves that one had.
    fn seen(pages: &Pages<RowEntry>, wanted: &[usize], parts: usize) -> (Vec<Vec<Value>>,usize) {
        let (mut out,mut most,mut whole) = (Vec::new(),0,0usize);
        for part in 0..parts {
            let done = pages.runs(part,parts,wanted,Haste::All,&mut |all: &Whole| {
                assert!(all.columns.len() == wanted.len() && all.columns.iter().all(|c| c.is_empty() || c.len() == all.rows));
                if all.columns.iter().all(|c| !c.is_empty()) { whole = whole.saturating_add(all.rows); }
                // What a column says without its rows is what it says with them.
                for c in all.columns.iter().filter(|c| c.is_empty()) { assert!(c.numbers() && c.there() <= all.rows && c.total().1 == c.there() as i64); }
                Ok(false)
            },|run| {
                most = most.max(run.len());
                let columns = run.columns(wanted,|leaf,wanted| {
                    let made = crate::batch::gather(&Leaf::load(leaf,true)?,wanted)?;
                    leaf.keep(wanted,&made);
                    Ok(made)
                })?;
                let mut all: Vec<Arc<Column>> = Vec::new();
                for c in columns {
                    all.push(match c { Some(Part::Made(c)) => c, Some(Part::Packed(s)) => Arc::new(s.column()), None => return Err(corrupt()) });
                }
                let rows = (0..run.len()).fold(0,|n,at| n + run.leaf(at).map_or(0,|l| l.len));
                assert!(rows == run.rows() && run.leaf(run.len()).is_none());
                for c in &all { assert!(c.len() == rows); }
                for n in 0..rows { out.push(all.iter().map(|c| c.value_at(n).unwrap_or(Value::Bool(true))).collect()); }
                Ok(true)
            });
            assert!(done.is_ok());
        }
        assert!(whole <= out.len());
        (out,most)
    }

    /// All rows as single twigs show them, and how many of these were packed.
    fn by_twig(pages: &Pages<RowEntry>, wanted: &[usize]) -> (Vec<Vec<Value>>,usize) {
        let (mut out,mut packed,mut hints) = (Vec::new(),0usize,Hints::default());
        for n in 0..pages.twig_count() {
            let before = out.len();
            if let Some(all) = pages.whole(n,wanted,&mut hints) {
                packed = packed.saturating_add(1);
                assert!(all.columns.len() == wanted.len() && all.rows == pages.rows_of(n));
                let columns: Vec<Column> = all.columns.iter().map(|c| Slice::new(c,0,c.len(),0).column()).collect();
                for n in 0..all.rows { out.push(columns.iter().map(|c| c.value_at(n).unwrap_or(Value::Bool(true))).collect()); }
            } else {
                let done = pages.some_runs(&[n],wanted,&mut |run| {
                    for at in 0..run.len() {
                        let Some(leaf) = run.leaf(at) else { return Err(corrupt()); };
                        let made = crate::batch::gather(&Leaf::load(leaf,true)?,wanted)?;
                        for n in 0..leaf.len { out.push(made.iter().map(|c| c.as_ref().and_then(|c| c.value_at(n)).unwrap_or(Value::Bool(true))).collect()); }
                    }
                    Ok(true)
                });
                assert!(done.is_ok());
            }
            assert!(out.len().saturating_sub(before) == pages.rows_of(n));
        }
        assert!(pages.whole(pages.twig_count(),wanted,&mut hints).is_none() && pages.rows_of(pages.twig_count()) == 0);
        (out,packed)
    }

    fn file(name: &str, cap: u64) -> Arc<Scratch> {
        let dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        match Scratch::open(&format!("{}/{}",dir,name),cap) { Ok(s) => Arc::new(s), Err(e) => panic!("{}",e.message) }
    }

    /// A home for `share` bytes, with a file for strips that takes `cap`.
    fn home(name: &str, share: usize, cap: u64) -> Home {
        let meter = Arc::new(Meter::new(1 << 30,None));
        let cache = Cache::new(meter.clone(),Arc::new(AtomicUsize::new(share)),Some(file(name,1 << 30))).stowing(Some(file(&format!("{}_strips",name),cap)));
        Home { meter,cache: Some(Arc::new(cache)) }
    }

    fn cache(home: &Home) -> Arc<Cache> { match &home.cache { Some(c) => c.clone(), None => panic!("no cache") } }

    fn expected(now: &BTreeMap<u32,RowEntry>, wanted: &[usize]) -> Vec<Vec<Value>> {
        let mut out = Vec::new();
        for r in now.values() {
            let Ok(all) = crate::decode_row(r.1.2.as_slice()) else { panic!("corrupt"); };
            out.push(wanted.iter().map(|w| all.get(*w).cloned().unwrap_or(Value::Null)).collect());
        }
        out
    }

    /// Changes `count` rows anywhere, and takes some away.
    fn change(pages: &mut Pages<RowEntry>, now: &mut BTreeMap<u32,RowEntry>, dice: &mut u64, version: u64, count: usize, home: &Home) {
        for _ in 0..count {
            *dice = dice.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let n = (*dice >> 33) as u32 % 41_000;
            let new = if *dice >> 60 == 0 { None } else { Some(row(n,version,["a","c","new"][n as usize % 3])) };
            if new.is_none() && !now.contains_key(&n) { continue; }
            assert!(pages.change(&(n,1),new.clone(),home).is_ok());
            match new { Some(r) => { now.insert(n,r); } None => { now.remove(&n); } }
        }
        pages.publish(&cache(home));
        assert!(cache(home).trim());
    }

    fn filled(home: &Home) -> (Pages<RowEntry>,BTreeMap<u32,RowEntry>) {
        let mut pages: Pages<RowEntry> = Pages::default();
        let mut now: BTreeMap<u32,RowEntry> = BTreeMap::new();
        for n in 0..20_000u32 { now.insert(n * 2,row(n * 2,1,["a","b","","long one"][n as usize % 4])); }
        assert!(pages.merge(now.values().cloned().collect(),home,0).is_ok());
        pages.publish(&cache(home));
        (pages,now)
    }

    /// Hardly any memory: rows and strips are in their files, or have no room there.
    #[test]
    fn strips_go_to_a_file() {
        for (name,cap) in [("stowed",1u64 << 30),("lost",1 << 16),("none",0)] {
            let home = home(name,600_000,cap);
            let cache = cache(&home);
            let (mut pages,mut now) = filled(&home);
            let mut dice = 5u64;
            for round in 0..40u32 {
                for wanted in [&[0usize][..],&[0,1],&[1],&[1,2]] {
                    let parts = 1 + round as usize % 3;
                    assert!(seen(&pages,wanted,parts).0 == expected(&now,wanted));
                    let (all,packed) = by_twig(&pages,wanted);
                    assert!(all == expected(&now,wanted));
                    // The first query makes them when memory is short.
                    // Without room in the file they may be gone again.
                    let complete = packed == pages.twig_count();
                    assert!(round > 0 || if wanted.contains(&2) { !complete } else { complete || cap < 1 << 20 },"{} of {} packed: {:?} of {}",packed,pages.twig_count(),wanted,name);
                    assert!(cache.meter.live() <= 600_000,"{} with {} of strips after {:?} in round {} of {}",cache.meter.live(),cache.rack.live.load(Ordering::Relaxed),wanted,round,name);
                }
                let old = pages.clone();
                let before = expected(&now,&[0,1]);
                change(&mut pages,&mut now,&mut dice,u64::from(round) + 2,[1,10,300][round as usize % 3],&home);
                assert!(seen(&old,&[0,1],1).0 == before && by_twig(&old,&[1,2]).0.len() == before.len());
            }
            assert!(cache.trim());
            assert!(cap < 1 << 20 || cache.stowed() > 0);
            assert!(cache.stowed() <= cap);
            // With no share at all, the last one goes too.
            cache.rack.cut(0);
            assert!(cache.rack.live.load(Ordering::Relaxed) == 0);
            assert!(by_twig(&pages,&[0,1]).0 == expected(&now,&[0,1]));
            drop(pages);
            assert!(cache.meter.live() == 0 && cache.stowed() == 0);
        }
    }

    /// Several queries at once make each strip once, and the leaves of rows
    /// that somebody reads by their keys stay in memory.
    #[test]
    fn strips_are_made_once() {
        let home = home("once",1_500_000,1 << 30);
        let cache = cache(&home);
        let (pages,now) = filled(&home);
        let expected = expected(&now,&[0,1]);
        let read = |pages: &Pages<RowEntry>| {
            let mut places = Vec::new();
            let mut hints = Hints::default();
            for n in 0..pages.twig_count() {
                assert!(pages.whole(n,&[0,1],&mut hints).is_some());
                places.push(pages.twigs.at(n).and_then(|t| t.strips.now()).map_or(0,|s| Arc::as_ptr(&s).addr()));
            }
            places
        };
        let mut threads = Vec::new();
        for _ in 0..4 {
            let pages = pages.clone();
            threads.push(std::thread::spawn(move || { let mut all = Vec::new(); for _ in 0..5 { all.push(read(&pages)); } all }));
        }
        let first = read(&pages);
        for t in threads {
            let Ok(all) = t.join() else { panic!("a thread failed"); };
            for places in all { assert!(places == first); }
        }
        // They agree on one list of texts.
        let mut lines = Vec::new();
        for n in 0..pages.twig_count() {
            let Some(d) = pages.whole(n,&[1],&mut Hints::default()).and_then(|w| w.columns.first().and_then(|c| c.dictionary().cloned())) else { panic!("no list"); };
            lines.push(Arc::as_ptr(d.line()).addr());
        }
        assert!(lines.len() > 2 && lines.iter().all(|l| Some(l) == lines.first()));
        assert!(seen(&pages,&[0,1],1).0 == expected);
        drop(pages);
        assert!(cache.meter.live() == 0);
    }

    #[test]
    fn strips_follow_the_leaves() {
        let home = home("strips",1 << 30,1 << 30);
        let cache = cache(&home);
        let (share,meter) = (cache.share.clone(),home.meter.clone());
        let (mut pages,mut now) = filled(&home);
        let mut dice = 1u64;
        for round in 0..60u32 {
            for wanted in [&[0usize][..],&[0,1],&[1,2],&[]] {
                let parts = 1 + round as usize % 3;
                if wanted.is_empty() { assert!(seen(&pages,wanted,parts).0.len() == now.len()); continue; }
                let (first,_) = seen(&pages,wanted,parts);
                assert!(first == expected(&now,wanted));
                let (second,most) = seen(&pages,wanted,parts);
                assert!(second == first);
                let (third,packed) = by_twig(&pages,wanted);
                assert!(third == first);
                // As the runs left them: no text of the last column is packed.
                assert!(if wanted.contains(&2) { packed == 0 } else { packed > 0 || round > 0 });
                // Nearly all texts of the last column are different.
                assert!((most > 1) == !wanted.contains(&2) || round > 0);
            }
            let old = pages.clone();
            let before = expected(&now,&[0,1]);
            change(&mut pages,&mut now,&mut dice,u64::from(round) + 2,[1,10,300][round as usize % 3],&home);
            // Whoever holds the former ones sees nothing of it.
            assert!(seen(&old,&[0,1],1).0 == before);
            if round == 40 {
                // Memory gets short: the strips go, and the answers stay.
                share.store(1 << 16,Ordering::Relaxed);
                cache.trim();
                assert!(seen(&pages,&[0,1],2).0 == expected(&now,&[0,1]));
                share.store(1 << 30,Ordering::Relaxed);
            }
        }
        drop(pages);
        assert!(meter.live() == 0);
    }
}
