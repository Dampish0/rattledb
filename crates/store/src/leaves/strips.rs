//! Columns of all rows of a twig, packed (see [`Packed`]).
//!
//! The arrays of single leaves are short, and most of what a query costs is
//! then to go from one to the next. So once all leaves of a twig have the
//! arrays that a query wants, they become one strip for each column, and the
//! leaves forget theirs. The query sees many leaves as one run of rows.
//!
//! A strip is about the very leaves that it was made from. A twig that takes
//! over from another one, after a change, keeps its strips: what they have of
//! leaves that both share is still right, and the others are read by
//! themselves until there are enough of them to make new strips.
use super::*;
use columns::{Dictionary, Packed, Part, Slice};

/// So many leaves are one block, which has its own least and greatest number.
/// A run of rows lies in one of them.
const BLOCK: usize = 32;
/// New strips take the place of others when so many leaves aren't in them and
/// they were used so often, so that writers don't have readers make them all
/// the time.
const CHANGED: usize = 16;
const USES: usize = 8;
/// Fewer leaves aren't worth it.
const SMALL: usize = 4;
/// With so many twigs for each part, a part has whole ones.
const TWIGS: usize = 8;

/// A list of texts that several strips share, and what is charged for it.
struct Listed { words: Arc<Dictionary>, meter: Arc<Meter>, charged: usize }

impl Listed {
    fn new(words: Arc<Dictionary>, meter: &Arc<Meter>) -> Arc<Listed> {
        let charged = words.weight();
        meter.add(charged);
        Arc::new(Listed { words,meter: meter.clone(),charged })
    }
}

impl Drop for Listed {
    fn drop(&mut self) { self.meter.sub(self.charged); }
}

#[derive(Clone)]
struct Strip {
    /// The number of the column.
    slot: usize,
    /// None if it can't be packed. The leaves have their own arrays then.
    packed: Option<Arc<Packed>>,
    list: Option<Arc<Listed>>,
    /// Whether somebody wanted it since the strips were made.
    asked: bool,
}

pub(crate) struct Strips<T: Entry> {
    /// They aren't kept alive, only their addresses.
    leaves: Vec<Weak<Leaf<T>>>,
    /// The list that these were, and which of its parts others stood in for.
    /// Nobody can change it or make another at its address as long as this is here.
    list: Weak<super::Parts<Leaf<T>>>,
    fresh: Vec<usize>,
    /// The first row of each leaf, and the end of the last.
    starts: Vec<usize>,
    columns: Mutex<Vec<Strip>>,
    uses: AtomicUsize,
    used: AtomicBool,
    meter: Arc<Meter>,
    charged: AtomicUsize,
}

impl<T: Entry> Drop for Strips<T> {
    fn drop(&mut self) { self.meter.sub(self.charged.load(Ordering::Relaxed)); }
}

impl<T: Entry> Strips<T> {
    /// Forget the columns, unless somebody used them since the last turn.
    pub(super) fn turn(&self) -> Turn {
        if self.used.swap(false,Ordering::Relaxed) { return Turn::Stays; }
        let Ok(mut columns) = self.columns.try_lock() else { return Turn::Stays; };
        columns.clear();
        drop(columns);
        self.meter.sub(self.charged.swap(0,Ordering::Relaxed));
        Turn::Out
    }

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

/// What strips have for a query.
struct View {
    /// Whether the strips are about the twig's leaves and no others.
    same: bool,
    /// If not, the place in the strips for each leaf of the twig.
    places: Vec<Option<usize>>,
    strips: Option<Arc<Strips<RowEntry>>>,
    /// The wanted columns. None for one that isn't there, or only in the leaves.
    packed: Vec<Option<Arc<Packed>>>,
    /// Whether all of them were found, packed or not.
    known: bool,
    /// Whether all of them are packed.
    whole: bool,
}

impl View {
    fn of(strips: Option<Arc<Strips<RowEntry>>>, wanted: &[usize], leaves: &List<Leaf<RowEntry>>, hints: &mut Vec<(usize,Arc<Listed>)>) -> View {
        let mut view = View { same: false,places: Vec::new(),strips: None,packed: Vec::with_capacity(wanted.len()),known: false,whole: false };
        let Some(strips) = strips else { return view; };
        view.known = true;
        let mut columns = lock(&strips.columns);
        for w in wanted {
            let Some(strip) = columns.iter_mut().find(|s| s.slot == *w) else { view.known = false; view.packed.push(None); continue; };
            strip.asked = true;
            if let Some(list) = &strip.list { hint(hints,*w,list); }
            view.packed.push(strip.packed.clone());
        }
        drop(columns);
        view.whole = view.packed.iter().all(|p| p.is_some());
        view.same = strips.same(leaves);
        if !view.same { view.places = strips.places(leaves); }
        strips.used.store(true,Ordering::Relaxed);
        strips.uses.fetch_add(1,Ordering::Relaxed);
        view.strips = Some(strips);
        view
    }

    /// The place of leaf `n` of the twig in the strips.
    fn place(&self, n: usize) -> Option<usize> { if self.same { Some(n) } else { self.places.get(n).copied().flatten() } }

    /// How many leaves aren't in the strips.
    fn changed(&self) -> usize { self.places.iter().filter(|p| p.is_none()).count() }

    fn stale(&self) -> bool {
        self.strips.as_ref().map_or(true,|s| s.uses.load(Ordering::Relaxed) > USES) && self.changed() >= CHANGED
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
}

fn hint(hints: &mut Vec<(usize,Arc<Listed>)>, slot: usize, list: &Arc<Listed>) {
    match hints.iter_mut().find(|h| h.0 == slot) {
        Some(h) => if !Arc::ptr_eq(&h.1,list) { h.1 = list.clone(); },
        None => hints.push((slot,list.clone())),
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
    /// Those that were asked for, in this order.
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
        let own = leaf.columns(wanted);
        let mut missing = Vec::new();
        for (n,w) in wanted.iter().enumerate() {
            if own.get(n).map_or(false,|c| c.is_some()) { continue; }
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

impl Twig<RowEntry> {
    /// What the strips have of the columns `wanted`, after making them if all
    /// that it takes is there and memory isn't short.
    fn view(&self, wanted: &[usize], hints: &mut Vec<(usize,Arc<Listed>)>) -> View {
        let mut held = lock(&self.strips);
        let view = View::of(held.clone(),wanted,&self.leaves,hints);
        if wanted.is_empty() || self.leaves.len() < SMALL || view.known && !view.stale() { return view; }
        let Some(made) = self.pack(&view,wanted,hints) else { return view; };
        *held = Some(made);
        View::of(held.clone(),wanted,&self.leaves,hints)
    }

    fn pack(&self, view: &View, wanted: &[usize], hints: &mut Vec<(usize,Arc<Listed>)>) -> Option<Arc<Strips<RowEntry>>> {
        let home = &self.leaves.at(0)?.home;
        let cache = home.cache.as_ref().filter(|c| c.scratch.is_some() && !c.over(c.share.load(Ordering::Relaxed) / 4))?;
        let leaves = self.leaves.all();
        let place = |n: usize| view.place(n);
        for (n,leaf) in leaves.iter().enumerate() {
            let missing: Vec<usize> = wanted.iter().enumerate().filter(|(at,_)| place(n).is_none() || view.packed.get(*at).map_or(true,|p| p.is_none())).map(|w| *w.1).collect();
            if !leaf.entered.load(Ordering::Acquire) || !missing.is_empty() && leaf.columns(&missing).iter().any(|c| c.is_none()) { return None; }
        }
        let same = view.strips.as_ref().map_or(false,|s| s.leaves.len() == leaves.len()) && (0..leaves.len()).all(|n| place(n) == Some(n));
        let mut old = view.strips.as_ref().map_or(Vec::new(),|s| lock(&s.columns).clone());
        // Those that nobody asks for go when it is some work to keep them.
        if view.known { old.retain(|s| s.asked || wanted.contains(&s.slot)); }
        for w in wanted { if !old.iter().any(|s| s.slot == *w) { old.push(Strip { slot: *w,packed: None,list: None,asked: false }); } }
        let mut starts = Vec::with_capacity(leaves.len().saturating_add(1));
        let mut rows = 0usize;
        for leaf in &leaves { starts.push(rows); rows = rows.saturating_add(leaf.len); }
        let edges: Vec<usize> = starts.iter().step_by(BLOCK).copied().collect();
        starts.push(rows);
        let mut charged = leaves.len().saturating_mul(16).saturating_add(std::mem::size_of::<Strips<RowEntry>>());
        let mut columns = Vec::with_capacity(old.len());
        for strip in old {
            let slot = strip.slot;
            let made = if strip.packed.is_some() && same || strip.packed.is_none() && !wanted.contains(&slot) { Strip { asked: false,..strip } }
                else { self.strip(&leaves,view,&strip,&edges,rows,hints,&home.meter)? };
            charged = charged.saturating_add(made.packed.as_ref().map_or(0,|p| p.weight())).saturating_add(std::mem::size_of::<Strip>());
            columns.push(made);
        }
        columns.sort_by_key(|s| s.slot);
        for leaf in &leaves { leaf.forget(&|slot| columns.iter().any(|s| s.slot == slot && s.packed.is_some())); }
        home.meter.add(charged);
        let made = Arc::new(Strips { leaves: leaves.iter().map(Arc::downgrade).collect(),list: Arc::downgrade(&self.leaves.parts),
            fresh: self.leaves.fresh.iter().map(|f| f.0).collect(),starts,columns: Mutex::new(columns),uses: AtomicUsize::new(0),
            used: AtomicBool::new(true),meter: home.meter.clone(),charged: AtomicUsize::new(charged) });
        cache.enter(Held::Strips(Arc::downgrade(&made)));
        Some(made)
    }

    /// One column of all leaves. None if the rows can't be read.
    fn strip(&self, leaves: &[Arc<Leaf<RowEntry>>], view: &View, before: &Strip, edges: &[usize], rows: usize, hints: &mut Vec<(usize,Arc<Listed>)>, meter: &Arc<Meter>) -> Option<Strip> {
        let slot = before.slot;
        let refused = Strip { slot,packed: None,list: None,asked: false };
        let mut parts = Vec::with_capacity(leaves.len());
        for (n,leaf) in leaves.iter().enumerate() {
            let made = match leaf.columns(&[slot]).pop().flatten() {
                Some(made) => made,
                None => {
                    let known = || {
                        let starts = &view.strips.as_ref()?.starts;
                        let place = view.place(n)?;
                        Some(Slice::new(before.packed.as_ref()?,*starts.get(place)?,*starts.get(place.saturating_add(1))?,place / BLOCK).apart())
                    };
                    match known() {
                        Some(c) => Some(Arc::new(c)),
                        None => crate::batch::gather(Leaf::load(leaf,true).ok()?.as_slice(),&[slot]).ok()?.pop().flatten(),
                    }
                }
            };
            let Some(made) = made else { return Some(refused); };
            // Each has as many rows as it says.
            if made.len() != leaf.len { return Some(refused); }
            parts.push(made);
        }
        let known = hints.iter().find(|h| h.0 == slot).map(|h| h.1.clone()).or_else(|| before.list.clone());
        let mut words = known.as_ref().map(|l| l.words.clone());
        let Some(packed) = Packed::of(&parts,edges,&mut words) else { return Some(refused); };
        if packed.len() != rows { return Some(refused); }
        let list = match (packed.dictionary(),known) {
            (None,_) => None,
            (Some(d),Some(k)) if Arc::ptr_eq(d,&k.words) => Some(k),
            (Some(d),_) => Some(Listed::new(d.clone(),meter)),
        };
        if let Some(list) = &list { hint(hints,slot,list); }
        Some(Strip { slot,packed: Some(Arc::new(packed)),list,asked: false })
    }
}

/// What a reader has learned from one twig that helps it to pack the next.
#[derive(Default)]
pub struct Hints(Vec<(usize,Arc<Listed>)>);

impl Pages<RowEntry> {
    pub(crate) fn twig_count(&self) -> usize { self.twigs.len() }

    /// How many rows twig `n` has.
    pub(crate) fn rows_of(&self, n: usize) -> usize { self.twigs.at(n).map_or(0,|t| t.count()) }

    /// The columns `wanted` of twig `n`, if all of them are packed.
    pub(crate) fn whole(&self, n: usize, wanted: &[usize], hints: &mut Hints) -> Option<Whole> {
        let twig = self.twigs.at(n)?;
        let view = twig.view(wanted,&mut hints.0);
        if !view.whole || !view.same { return None; }
        Some(Whole { rows: twig.count(),columns: view.packed.into_iter().flatten().collect() })
    }

    /// Visits the leaves of these twigs as `runs` does.
    pub(crate) fn some_runs(&self, twigs: &[usize], wanted: &[usize], each: &mut dyn FnMut(Run) -> Result<bool,SqlError>) -> Result<(),SqlError> {
        let mut hints = Vec::new();
        for twig in twigs.iter().filter_map(|n| self.twigs.at(*n)) {
            let view = twig.view(wanted,&mut hints);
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
    pub(crate) fn runs<F>(&self, part: usize, of: usize, wanted: &[usize], whole: &mut dyn FnMut(&Whole) -> Result<bool,SqlError>, mut each: F) -> Result<(),SqlError>
    where F: FnMut(Run) -> Result<bool,SqlError> {
        let all = self.leaf_count();
        let edge = |n: usize| if n >= of { all } else { all.saturating_mul(n) / of.max(1) };
        let (from,to) = (edge(part),edge(part.saturating_add(1)));
        let twigs = self.twigs.len() >= of.saturating_mul(TWIGS);
        let mut hints = Vec::new();
        let mut at = 0usize;
        for i in 0..self.twigs.len() {
            let Some(twig) = self.twigs.at(i) else { break; };
            let next = at.saturating_add(twig.leaves.len());
            let (mut n,mut end) = (from.saturating_sub(at),to.saturating_sub(at).min(twig.leaves.len()));
            // The part where a twig begins has all of it then.
            if twigs { (n,end) = (0,if at >= from && at < to { twig.leaves.len() } else { 0 }); }
            if next > from && n < end {
                let view = twig.view(wanted,&mut hints);
                if n == 0 && end == twig.leaves.len() && view.whole && (view.same || wanted.is_empty()) {
                    let columns = view.packed.iter().flatten().cloned().collect();
                    if whole(&Whole { rows: twig.count(),columns })? { n = end; }
                }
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
            let done = pages.runs(part,parts,wanted,&mut |all: &Whole| {
                assert!(all.columns.len() == wanted.len() && all.columns.iter().all(|c| c.len() == all.rows));
                whole = whole.saturating_add(all.rows);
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

    #[test]
    fn strips_follow_the_leaves() {
        let dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let Ok(folder) = Scratch::open(&format!("{}/strips",dir),1 << 30) else { panic!("no scratch file"); };
        let meter = Arc::new(Meter::new(1 << 30,None));
        let share = Arc::new(AtomicUsize::new(1 << 30));
        let cache = Arc::new(Cache::new(meter.clone(),share.clone(),Some(Arc::new(folder))));
        let home = Home { meter: meter.clone(),cache: Some(cache.clone()) };
        let mut pages: Pages<RowEntry> = Pages::default();
        let mut now: BTreeMap<u32,RowEntry> = BTreeMap::new();
        for n in 0..20_000u32 { now.insert(n * 2,row(n * 2,1,["a","b","","long one"][n as usize % 4])); }
        assert!(pages.merge(now.values().cloned().collect(),&home).is_ok());
        pages.publish(&cache);
        let expected = |now: &BTreeMap<u32,RowEntry>, wanted: &[usize]| -> Vec<Vec<Value>> {
            let mut out = Vec::new();
            for r in now.values() {
                let Ok(all) = crate::decode_row(r.1.2.as_slice()) else { panic!("corrupt"); };
                out.push(wanted.iter().map(|w| all.get(*w).cloned().unwrap_or(Value::Null)).collect());
            }
            out
        };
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
            for _ in 0..[1,10,300][round as usize % 3] {
                dice = dice.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let n = (dice >> 33) as u32 % 41_000;
                let new = if dice >> 60 == 0 { None } else { Some(row(n,u64::from(round) + 2,["a","c","new"][n as usize % 3])) };
                if new.is_none() && !now.contains_key(&n) { continue; }
                assert!(pages.change(&(n,1),new.clone(),&home).is_ok());
                match new { Some(r) => { now.insert(n,r); } None => { now.remove(&n); } }
            }
            pages.publish(&cache);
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
