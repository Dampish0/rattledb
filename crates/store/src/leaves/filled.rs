//! Leaves that a fill has changed (fills.rs).
//!
//! A fill is about all rows of a table, and to put each together for the image
//! would take most of what an UPDATE takes. So every leaf gets a stand-in that
//! has no entries, only the leaf that it takes over from and the place of its
//! rows in the fill. Whoever is the first to read its rows has them put
//! together, and from then on it is a leaf like any other. Whoever reads by
//! column takes the new values from the fill and the others from the leaf before.
use super::*;
use crate::fills::{self, Fill, Finder as Values, Patch, Seat};
use columns::Slice;

/// With so many fills behind one another, the rows are put together first.
const FILLS: usize = 8;

/// The rows of one leaf in one fill.
#[derive(Clone)]
pub(crate) struct Piece {
    fill: Arc<Fill>,
    seat: Seat,
    /// Whether the fill has a value for every row of the leaf, one after the
    /// other in one chunk.
    all: bool,
    /// What the rows that get a value have for their version.
    version: u64,
}

/// What a leaf without entries is made from.
pub(crate) struct Filled<T: Entry> {
    /// It has entries, or a place in the scratch file.
    from: Arc<Leaf<T>>,
    /// In the order of the fills.
    pieces: Vec<Piece>,
}

impl<T: Entry> Filled<T> {
    pub(super) fn rows(&self) -> Result<(Vec<T>,usize),SqlError> {
        let mut items = T::fill(&self.from.glimpse()?,&self.pieces)?;
        let held = tidy(&mut items);
        Ok((items,held))
    }
}

/// The rows of a leaf with the values that these fills have for them.
pub(super) fn put_together(rows: &[RowEntry], pieces: &[Piece]) -> Result<Vec<RowEntry>,SqlError> {
    let mut fills: Vec<(Values,u64)> = pieces.iter().map(|p| (Values::new(&p.fill,p.seat),p.version)).collect();
    let mut made = Vec::with_capacity(rows.len());
    let mut all: Vec<u8> = Vec::with_capacity(rows.iter().fold(0usize,|n,r| n.saturating_add(r.1.2.len()).saturating_add(16)));
    let none = Arc::new(Vec::new());
    let mut patches: Vec<Patch> = Vec::with_capacity(pieces.len());
    for row in rows {
        let (tid,(slot,version,bytes)) = row;
        let mut version = *version;
        patches.clear();
        for (piece,(values,number)) in pieces.iter().zip(&mut fills) {
            let Some(value) = values.next(*tid) else { continue; };
            fills::patch(&mut patches,Patch { fill: &piece.fill,value });
            version = *number;
        }
        let from = all.len();
        if patches.is_empty() { all.extend_from_slice(bytes.as_slice()); } else { all = fills::compose(all,bytes.as_slice(),&patches)?; }
        let len = all.len().saturating_sub(from);
        let bytes = if len > LONG { Bytes::whole(Arc::new(all.split_off(from))) } else { Bytes::part(none.clone(),0,len) };
        made.push((*tid,(*slot,version,bytes)));
    }
    spread(&mut made,&all,&none,&mut Vec::new());
    Ok(made)
}

impl<T: Entry> Leaf<T> {
    /// Whether its entries are still to be put together.
    pub(super) fn waits(&self) -> bool { lock(&self.body).filled.is_some() }

    /// A leaf in the place of `from` that has these pieces. It grows by no
    /// more than `growth`.
    fn stand_in(from: Arc<Leaf<T>>, pieces: Vec<Piece>, growth: usize, home: &Home) -> Leaf<T> {
        home.meter.add(SHELL);
        let newest = pieces.iter().fold(from.newest,|n,p| n.max(p.version));
        Leaf { last: from.last.clone(), newest, len: from.len, bytes: from.bytes.saturating_add(growth), home: home.clone(),
            // Its rows aren't there, so the cache has nothing to forget yet.
            entered: AtomicBool::new(home.cache.is_some()), used: AtomicBool::new(false),
            body: Mutex::new(Body { items: None, notes: Vec::new(), stale: 0, held: 0, place: None, filled: Some(Arc::new(Filled { from, pieces })), columns: Vec::new(), extra: 0 }) }
    }
}

impl Leaf<RowEntry> {
    /// What takes the place of this leaf after a fill that has values for
    /// `count` of its rows from `seat` on.
    fn after(this: &Arc<Self>, piece: Piece, home: &Home) -> Result<Leaf<RowEntry>,SqlError> {
        let before = lock(&this.body).filled.clone();
        let (from,mut pieces) = match &before {
            Some(f) if f.pieces.len() < FILLS => (f.from.clone(),f.pieces.clone()),
            Some(_) => { Leaf::load(this,true)?; (this.clone(),Vec::new()) }
            None => (this.clone(),Vec::new()),
        };
        // Nobody sees the values any more that this one replaces.
        if piece.all { pieces.retain(|p| p.fill.column != piece.fill.column); }
        pieces.push(piece);
        let growth = pieces.iter().fold(0usize,|n,p| n.saturating_add(p.fill.growth())).saturating_mul(from.len);
        Ok(Leaf::stand_in(from,pieces,growth,home))
    }

    /// The columns `wanted` of its rows, which nobody has made yet. With
    /// `stay` rows that have to be read may stay in memory.
    pub(crate) fn gather(this: &Arc<Self>, wanted: &[usize], stay: bool) -> Result<Vec<Made>,SqlError> {
        let filled = lock(&this.body).filled.clone();
        let rows = |leaf: &Arc<Self>| if stay { Leaf::load(leaf,true) } else { leaf.glimpse() };
        let Some(f) = filled else { return crate::batch::gather(&rows(this)?,wanted); };
        let mut made = Vec::with_capacity(wanted.len());
        let mut others = Vec::new();
        for w in wanted {
            match f.pieces.iter().rev().find(|p| p.fill.column == *w) {
                Some(p) => {
                    let part = p.fill.chunks.get(p.seat.chunk).filter(|_| p.all).map(|c| Slice::new(&c.values,p.seat.at,p.seat.at.saturating_add(this.len),0).column());
                    // One that has only some of the rows doesn't help.
                    let Some(part) = part else { return crate::batch::gather(&rows(this)?,wanted); };
                    made.push(Some(Arc::new(part)));
                }
                None => { others.push(*w); made.push(None); }
            }
        }
        if others.is_empty() { return Ok(made); }
        let mut known = f.from.columns(&others);
        let missing: Vec<usize> = others.iter().zip(&known).filter(|(_,k)| k.is_none()).map(|(w,_)| *w).collect();
        if !missing.is_empty() {
            let new = crate::batch::gather(&rows(&f.from)?,&missing)?;
            f.from.keep(&missing,&new);
            let mut new = new.into_iter();
            for k in known.iter_mut().filter(|k| k.is_none()) { *k = new.next(); }
        }
        let mut known = known.into_iter();
        for (w,m) in wanted.iter().zip(made.iter_mut()) { if others.contains(w) { *m = known.next().flatten().flatten(); } }
        Ok(made)
    }

    /// Give `each` the addresses of its rows, which takes no look at the rows
    /// where another fill has them.
    fn addresses(&self, each: &mut dyn FnMut(Tid) -> bool) -> Result<bool,SqlError> {
        let filled = lock(&self.body).filled.clone();
        if let Some(f) = &filled {
            for p in f.pieces.iter().filter(|p| p.all) {
                let Some(chunk) = p.fill.chunks.get(p.seat.chunk) else { continue; };
                for n in p.seat.at..p.seat.at.saturating_add(self.len) { if !each(chunk.tids.get(n).ok_or_else(corrupt)?) { return Ok(false); } }
                return Ok(true);
            }
            return f.from.addresses(each);
        }
        for row in self.glimpse()?.iter() { if !each(row.0) { return Ok(false); } }
        Ok(true)
    }
}

impl Pages<RowEntry> {
    /// The addresses of the rows of twig `n`. All of them are those of a chunk
    /// if the last fill was about these leaves.
    pub(crate) fn addresses(&self, n: usize) -> Result<Arc<fills::Tids>,SqlError> {
        let twig = self.twigs.at(n).ok_or_else(corrupt)?;
        if let Some(first) = twig.leaves.at(0) {
            let filled = lock(&first.body).filled.clone();
            for p in filled.iter().flat_map(|f| &f.pieces) {
                let Some(chunk) = p.fill.chunks.get(p.seat.chunk).filter(|c| p.all && p.seat.at == 0 && c.len() == twig.count()) else { continue; };
                // The rows between are the same if the ends of all leaves are.
                let mut to = 0usize;
                let mut walk = Walk::of(&twig.leaves);
                let mut same = true;
                while let Some(leaf) = walk.part() {
                    to = to.saturating_add(leaf.len);
                    same = same && leaf.waits() && chunk.tids.get(to.saturating_sub(1)) == Some(leaf.last);
                    walk.step();
                }
                if same { return Ok(chunk.tids.clone()); }
            }
        }
        let mut tids = fills::Tids::default();
        let mut walk = Walk::of(&twig.leaves);
        while let Some(leaf) = walk.part() {
            if !leaf.addresses(&mut |tid| tids.push(tid))? { return Err(corrupt()); }
            walk.step();
        }
        Ok(Arc::new(tids))
    }

    /// The first row of every block of twig `n` (`Strips`), for a column of all
    /// its rows.
    pub(crate) fn edges(&self, n: usize) -> Vec<usize> { self.twigs.at(n).map_or(Vec::new(),|t| strips::edges(&t.leaves)) }

    /// Give rows the values that `fill` has for them, in versions with this
    /// number. No row is read for it. Returns what the rows weighed at most
    /// before and what they weigh at most now.
    pub(crate) fn fill(&mut self, fill: &Arc<Fill>, version: u64, home: &Home) -> Result<(usize,usize),SqlError> {
        let (mut before,mut after,mut rows) = (0usize,0usize,0usize);
        let mut through = fills::Through::new(fill);
        let mut twigs = Vec::with_capacity(self.twigs.len());
        for twig in self.twigs.all() {
            let old = twig.leaves.all();
            let mut leaves = Vec::with_capacity(old.len());
            let mut first = None;
            let mut whole = true;
            for leaf in &old {
                let (seat,count) = through.upto(leaf.last,leaf.len);
                first = first.or(Some(seat));
                rows = rows.saturating_add(count);
                if count == 0 { whole = false; leaves.push(leaf.clone()); continue; }
                let all = count == leaf.len && fill.chunks.get(seat.chunk).is_some_and(|c| seat.at.saturating_add(count) <= c.len());
                whole = whole && all && first.is_some_and(|f| f.chunk == seat.chunk);
                let new = Leaf::after(leaf,Piece { fill: fill.clone(),seat,all,version },home)?;
                before = before.saturating_add(leaf.bytes);
                after = after.saturating_add(new.bytes);
                leaves.push(Arc::new(new));
            }
            let mut new = Twig::new(leaves,&home.meter)?;
            let chunk = first.filter(|f| whole && f.at == 0).and_then(|f| fill.chunks.get(f.chunk));
            if let Some(strips) = chunk.and_then(|c| Strips::after(&twig,&new.leaves,fill.column,&c.values,new.newest,home)) { new.strips = Slot::with(Some(strips)); }
            new.strips.seen(twig.strips.was_seen());
            twigs.push(Arc::new(new));
        }
        // One that isn't here.
        if rows != fill.rows() { return Err(corrupt()); }
        self.twigs = Arc::new(List::of(twigs));
        self.fills = self.fills.with(fill);
        Ok((before,after))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use types::Value;

    type Model = BTreeMap<Tid,(u64,u64,Vec<Value>)>;

    struct Dice(u64);
    impl Dice {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) % n.max(1)
        }
    }

    fn home(name: &str, share: usize) -> Home {
        let dir = std::env::var("TEST_TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        let file = |n: &str| match Scratch::open(&format!("{}/fill_{}{}",dir,name,n),1 << 30) { Ok(s) => Some(Arc::new(s)), Err(e) => panic!("{}",e.message) };
        let meter = Arc::new(Meter::new(1 << 30,None));
        let cache = Cache::new(meter.clone(),Arc::new(AtomicUsize::new(share)),file("")).stowing(file("_strips"));
        Home { meter,cache: Some(Arc::new(cache)) }
    }

    fn entry(tid: Tid, slot: u64, version: u64, values: &[Value], number: u32) -> RowEntry {
        let Ok(bytes) = crate::codec::encode_stamped(values,7,&[]) else { panic!("not encoded"); };
        let bytes = if number == 0 { bytes } else {
            let mut out = crate::codec::add_numbered(Vec::new(),7,number);
            out.extend_from_slice(&bytes[5..]);
            out
        };
        (tid,(slot,version,Bytes::whole(Arc::new(bytes))))
    }

    /// What columns that a row lacks are.
    fn missing(column: usize) -> Value { if column == 4 { Value::Int8(44) } else { Value::Null } }

    fn whole(row: &[Value], width: usize) -> Vec<Value> {
        let mut all = row.to_vec();
        for n in all.len()..width { all.push(missing(n)); }
        all
    }

    /// Every way to read the rows gives what the model has.
    fn check(pages: &Pages<RowEntry>, now: &Model, dice: &mut Dice) {
        let way = dice.next(4);
        if way != 0 {
            let columns = [&[0usize][..],&[3],&[1,3],&[2,4,5],&[0,1,2,3,4,5]][dice.next(5) as usize];
            let parts = 1 + dice.next(3) as usize;
            let mut seen: Vec<Vec<Value>> = Vec::new();
            for part in 0..parts {
                let done = pages.runs(part,parts,columns,[Haste::All,Haste::Some,Haste::Brief][dice.next(3) as usize],&mut |_| Ok(false),|run| {
                    let made = run.columns(columns,|leaf,wanted| { let made = Leaf::gather(leaf,wanted,true)?; leaf.keep(wanted,&made); Ok(made) })?;
                    let mut all = Vec::new();
                    for (c,part) in columns.iter().zip(&made) {
                        let column = match part { Some(columns::Part::Made(m)) => m.as_ref().clone(), Some(columns::Part::Packed(s)) => s.column(), None => return Err(corrupt()) };
                        // Rows that were stored without it have its default, or NULL.
                        let default = Column::repeated(types::Type::Int8,0,44,1);
                        all.push(if column.absent && *c == 4 { column.filled(&default).ok_or_else(corrupt)? } else { column });
                    }
                    for n in 0..run.rows() { seen.push(all.iter().map(|c| c.value_at(n).unwrap_or(Value::Bool(true))).collect()); }
                    Ok(true)
                });
                assert!(done.is_ok());
            }
            let expected: Vec<Vec<Value>> = now.values().map(|r| { let all = whole(&r.2,6); columns.iter().map(|c| all[*c].clone()).collect() }).collect();
            assert!(seen == expected,"columns {:?}",columns);
            let mut hints = Hints::default();
            let mut from = 0usize;
            for n in 0..pages.twig_count() {
                let rows = pages.rows_of(n);
                if let Some(all) = pages.whole(n,columns,&mut hints) {
                    for (c,column) in columns.iter().zip(&all.columns) {
                        let mut sum = 0i128;
                        for r in &expected[from..from + rows] {
                            let at = columns.iter().position(|x| x == c).unwrap_or(0);
                            sum += match &r[at] { Value::Int4(x) => i128::from(*x), Value::Int8(x) if *c != 4 => i128::from(*x), _ => 0 };
                        }
                        assert!(*c == 1 || *c == 4 || column.total().0 == sum,"total of {}",c);
                        // A block says no less than what its rows are.
                        let edges = pages.edges(n);
                        for (b,start) in edges.iter().enumerate().filter(|_| column.numbers() && *c != 4) {
                            let end = edges.get(b + 1).copied().unwrap_or(rows);
                            let slice = Slice::new(column,*start,end,b);
                            let at = columns.iter().position(|x| x == c).unwrap_or(0);
                            for r in &expected[from + start..from + end] {
                                let x = match &r[at] { Value::Int4(x) => i64::from(*x), Value::Int8(x) => *x, _ => continue };
                                assert!(slice.bounds().0 <= x && x <= slice.bounds().1);
                            }
                        }
                    }
                }
                from += rows;
            }
        }
        if way == 1 { return; }
        for _ in 0..30 {
            let key = (dice.next(130) as u32,1 + dice.next(70) as u16);
            let row = if dice.next(2) == 0 { pages.get(&key) } else {
                match pages.glance(&key,true,|e| (e.0 == key).then(|| e.clone())) { Some(e) => Ok(Some(e)), None => pages.finder().seek(&key).map(|e| e.cloned()) }
            };
            let Ok(row) = row else { panic!("not read"); };
            let got = row.map(|r| (r.1.0,r.1.1,crate::decode_row(r.1.2.as_slice()).unwrap_or_default()));
            assert!(got == now.get(&key).cloned(),"{:?}: {:?} and not {:?}",key,got,now.get(&key));
        }
        if way > 1 {
            let mut all = now.iter();
            let done = pages.scan(|(tid,(slot,version,bytes))| {
                let row = crate::decode_row(bytes.as_slice())?;
                assert!(all.next() == Some((tid,&(*slot,*version,row))));
                Ok(true)
            });
            assert!(done.is_ok() && all.next().is_none());
            let after = dice.next(40);
            let mut later = 0usize;
            assert!(pages.since(after,|e| { later += usize::from(e.1.1 > after); Ok(true) }).is_ok());
            assert!(later == now.values().filter(|r| r.1 > after).count());
        }
    }

    /// Rows change one by one and by fills, for images, the ones before them,
    /// and private copies of them.
    fn play(seed: u64, share: usize) {
        let home = home(&format!("{}_{}",seed,share),share);
        let Some(cache) = home.cache.clone() else { return; };
        let mut dice = Dice(seed);
        let (mut pages,mut now): (Pages<RowEntry>,Model) = (Pages::default(),Model::new());
        for n in 0..6000u32 {
            let values = vec![Value::Int4(n as i32),Value::Text(["a","bc",""][n as usize % 3].to_string()),if n % 5 == 0 { Value::Null } else { Value::Int4(n as i32 * 3) }];
            now.insert((n / 60,1 + (n % 60) as u16),(u64::from(n),1,values));
        }
        let rows: Vec<RowEntry> = now.iter().map(|(t,r)| entry(*t,r.0,r.1,&r.2,0)).collect();
        assert!(pages.merge(rows,&home,0).is_ok());
        pages.publish(&cache);
        let mut held: Vec<(Pages<RowEntry>,Model)> = Vec::new();
        let (mut version,mut number) = (1u64,0u32);
        for round in 0..60u32 {
            // Now and then the changes are those of a private copy.
            let private = round % 9 == 5;
            let meter = Arc::new(Meter::new(1 << 30,None));
            let at = if private { Home { meter: meter.clone(),cache: None } } else { home.clone() };
            let shared = (pages.clone(),now.clone());
            for _ in 0..1 + dice.next(3) {
                if dice.next(5) < 2 {
                    for _ in 0..[1,20,400][dice.next(3) as usize] {
                        version += 1;
                        let key = (dice.next(130) as u32,1 + dice.next(70) as u16);
                        let old = now.get(&key).cloned();
                        if old.is_some() && dice.next(4) == 0 {
                            assert!(pages.change(&key,None,&at).is_ok());
                            now.remove(&key);
                            continue;
                        }
                        let width = 3 + dice.next(4) as usize;
                        let values: Vec<Value> = (0..width).map(|c| if c == 1 { Value::Text("new".to_string()) } else if c == 4 { Value::Int8(5) } else { Value::Int4(dice.next(1000) as i32) }).collect();
                        let slot = old.map_or(version,|o| o.0);
                        assert!(pages.change(&key,Some(entry(key,slot,version,&values,number)),&at).is_ok());
                        now.insert(key,(slot,version,values));
                    }
                } else {
                    version += 1;
                    number += 1;
                    let column = [0,2,3,4,5][dice.next(5) as usize];
                    let some = if dice.next(3) == 0 { 1 + dice.next(90) as u32 } else { 0 };
                    let mut rows = Vec::new();
                    for (tid,row) in &mut now {
                        if some != 0 && tid.0 % some == 0 { continue; }
                        let v = if dice.next(11) == 0 { Value::Null } else if column == 4 { Value::Int8(dice.next(1 << 40) as i64) } else { Value::Int4(dice.next(300) as i32 + number as i32 * 70_000) };
                        rows.push((*tid,v.clone()));
                        row.1 = version;
                        for n in row.2.len()..column { row.2.push(missing(n)); }
                        match row.2.get_mut(column) { Some(x) => *x = v, None => row.2.push(v) }
                    }
                    if rows.is_empty() { continue; }
                    let before: Vec<Value> = (0..column).map(missing).collect();
                    // Mostly each chunk has the rows of a twig.
                    let each = if dice.next(4) == 0 { 777 } else { rows.len() };
                    let new = crate::fills::tests::fill(number,column,&before,&rows,each);
                    assert!(pages.fill(&new,version,&at).is_ok());
                }
                if !private { pages.publish(&cache); assert!(cache.trim()); }
            }
            if dice.next(3) != 0 { check(&pages,&now,&mut dice); }
            let weight: usize = now.iter().map(|(t,r)| entry(*t,r.0,r.1,&r.2,0).weight()).sum();
            assert!(pages.count() == now.len() && pages.bytes() >= weight);
            check(&shared.0,&shared.1,&mut dice);
            for (pages,now) in &held { check(pages,now,&mut dice); }
            assert!(cache.trim());
            if private {
                (pages,now) = shared;
                assert!(meter.live() == 0);
            } else if dice.next(4) == 0 {
                held.push(shared);
                if held.len() > 3 { held.remove(0); }
            }
        }
        // Addresses come from the last fill or from the rows.
        let mut all = Vec::new();
        for n in 0..pages.twig_count() {
            let Ok(tids) = pages.addresses(n) else { panic!("not read"); };
            for n in 0..tids.len() { all.extend(tids.get(n)); }
        }
        assert!(all.iter().eq(now.keys()));
        assert!(!cache.failed());
        drop(held);
        drop(pages);
        assert!(cache.meter.live() == 0);
    }

    #[test]
    fn a_fill_is_read_like_rows() { for seed in 1..=6 { play(seed,1 << 30); } }

    /// Most of the rows are in the scratch file.
    #[test]
    fn a_fill_is_read_without_memory() { for seed in 11..=16 { play(seed,900_000); } }

    /// The leaves that the first of many fills has replaced don't stay.
    #[test]
    fn many_fills_hold_one_leaf() {
        let home = home("many",1 << 30);
        let rows: Vec<RowEntry> = (0..500u32).map(|n| entry((n,1),u64::from(n),1,&[Value::Int4(n as i32)],0)).collect();
        let mut pages: Pages<RowEntry> = Pages::default();
        assert!(pages.merge(rows,&home,0).is_ok());
        let mut most = 0usize;
        for round in 1..200u32 {
            let values: Vec<(Tid,Value)> = (0..500u32).map(|n| ((n,1),Value::Int4((n * round) as i32))).collect();
            let done = pages.fill(&crate::fills::tests::fill(round,1,&[Value::Null],&values,500),u64::from(round) + 1,&home);
            assert!(done.is_ok());
            if round == 20 { most = home.meter.live(); }
            assert!(round <= 20 || home.meter.live() <= most.saturating_add(most / 4) && pages.bytes() < 500 * 160);
        }
        let Ok(Some(row)) = pages.get(&(7,1)) else { panic!("no row"); };
        assert!(crate::decode_row(row.1.2.as_slice()) == Ok(vec![Value::Int4(7),Value::Int4(7 * 199)]) && row.1.1 == 200);
        // One that is behind all others.
        assert!(pages.fill(&crate::fills::tests::fill(200,1,&[Value::Null],&[((600,1),Value::Null)],1),300,&home).is_err());
        drop(pages);
        assert!(home.meter.live() == 0);
    }
}
