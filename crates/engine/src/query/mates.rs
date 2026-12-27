//! The rows of one side of a join, for the batches of a table that ask for
//! them by a number (see [`join::Meeting`]).
//!
//! Each row of a batch finds the row that it is joined to, its mate, in one
//! step. What the query reads of the mates becomes arrays beside those of the
//! table. What reads nothing else is found out once for each mate, however
//! many rows it is joined to: whether it passes the conditions, and which of
//! the different keys to group by it has.
use super::*;
use by_column::{Cell, Loaded, Names, Test};
use columns::{Column, Maker, Seed, Slots};

/// The mate of a row that has none.
const NOBODY: u32 = u32::MAX;

/// A list of numbers may have so many holes for each of them.
const SPARSE: usize = 4;

/// Which row that waits has a number. No two have the same.
enum Numbers {
    /// From the least number on.
    Near(i64,Vec<u32>),
    Far(Seed,Slots,Vec<(i64,u32)>),
}

impl Numbers {
    /// None if two rows have the same one.
    fn of(list: Vec<(i64,u32)>) -> Option<Numbers> {
        let (low,high) = list.iter().fold((i64::MAX,i64::MIN),|(low,high),(n,_)| (low.min(*n),high.max(*n)));
        let span = high.checked_sub(low).and_then(|n| usize::try_from(n).ok()).and_then(|n| n.checked_add(1)).unwrap_or(usize::MAX);
        if list.is_empty() || span <= list.len().saturating_add(256).saturating_mul(SPARSE) {
            let mut places = Vec::new();
            if !list.is_empty() { places.resize(span,NOBODY); }
            for (n,row) in list {
                let place = places.get_mut(usize::try_from(n.checked_sub(low)?).ok()?)?;
                if *place != NOBODY { return None; }
                *place = row;
            }
            return Some(Numbers::Near(low,places));
        }
        let (seed,mut slots) = (Seed::new(),Slots::default());
        let mut held: Vec<(i64,u32)> = Vec::with_capacity(list.len());
        for (n,row) in list {
            let hash = seed.add(seed.start(),n as u64);
            let mut from = hash as usize;
            while let Some(at) = slots.next(hash,&mut from) { if held.get(at).map_or(false,|h| h.0 == n) { return None; } }
            slots.add(hash);
            held.push((n,row));
        }
        Some(Numbers::Far(seed,slots,held))
    }

    #[inline]
    fn find(&self, n: i64) -> u32 {
        match self {
            Numbers::Near(low,places) => n.checked_sub(*low).and_then(|n| usize::try_from(n).ok()).and_then(|n| places.get(n)).copied().unwrap_or(NOBODY),
            Numbers::Far(seed,slots,held) => {
                let hash = seed.add(seed.start(),n as u64);
                let mut from = hash as usize;
                while let Some(at) = slots.next(hash,&mut from) {
                    if let Some(h) = held.get(at) { if h.0 == n { return h.1; } }
                }
                NOBODY
            }
        }
    }

    /// How many bytes it takes for so many rows, at the most.
    fn size(rows: usize) -> usize { rows.saturating_add(256).saturating_mul(std::mem::size_of::<(i64,u32)>().saturating_mul(2)) }
}

/// The side of a join that waits.
pub(super) struct Mates<'s> {
    meeting: &'s join::Meeting<'s>,
    numbers: Numbers,
    /// Conditions and keys that read nothing but the mate.
    terms: Vec<&'s Bound>,
    keys: Vec<&'s Bound>,
    /// Conditions that read both.
    pub later: Vec<Test<'s>>,
    /// The columns of the mates that become arrays, with a cell for each
    /// mate and then one for the NULLs beside a row that has none.
    cells: Vec<(usize,Vec<Cell>)>,
}

/// What one thread knows about the mates that it has met.
#[derive(Default)]
pub(super) struct Kinds {
    seed: Seed,
    /// For each: 0 before it was looked at, 1 if it doesn't pass, or the
    /// number of its key and 2.
    list: Vec<u32>,
    names: Names,
    /// The numbers of the keys of the batch's rows, 0 where nobody asks.
    made: Vec<i64>,
}

impl Kinds {
    /// The numbers of the keys of the mates that the batch's rows have met.
    pub fn column(&mut self) -> Column { Column::of_whole(Type::Int8,0,std::mem::take(&mut self.made)) }
}

impl<'s> Mates<'s> {
    /// None if a row can have several.
    pub fn of(engine: &Execution, meeting: &'s join::Meeting<'s>) -> Result<Option<Mates<'s>>,SqlError> {
        let count = meeting.count();
        if u32::try_from(count).map_or(true,|n| n == NOBODY) { return Ok(None); }
        engine.hold(Numbers::size(count))?;
        let mut list = Vec::with_capacity(count);
        for n in 0..count {
            // A NULL equals nothing.
            if let Some(number) = meeting.number(n) { list.push((number,n as u32)); }
        }
        Ok(Numbers::of(list).map(|numbers| Mates { meeting,numbers,terms: Vec::new(),keys: Vec::new(),later: Vec::new(),cells: Vec::new() }))
    }

    /// Where the table's columns begin, and which one of a joined row has the number.
    pub fn start(&self) -> usize { self.meeting.mine }
    pub fn asks(&self) -> usize { self.meeting.mine.saturating_add(self.meeting.ask) }

    /// Conditions to test besides the query's.
    pub fn checks(&self) -> &'s [&'s Bound] { self.meeting.checks }

    /// Whether some of what the query groups by is the mate's.
    pub fn groups(&self) -> bool { !self.keys.is_empty() }

    fn theirs(&self, slot: usize) -> bool { slot.checked_sub(self.meeting.theirs).map_or(false,|n| n < self.meeting.width()) }

    /// Whether `b` reads nothing but the mate.
    fn owns(&self, b: &Bound, outer: &[Value], width: usize) -> bool {
        by_column::read(b,outer,width).map_or(false,|(list,_)| list.into_iter().all(|n| self.theirs(n)))
    }

    /// Takes over a condition, or something to group by, that reads nothing else.
    pub fn term(&mut self, b: &'s Bound, outer: &[Value], width: usize) -> bool {
        let owns = self.owns(b,outer,width);
        if owns { self.terms.push(b); }
        owns
    }
    pub fn key(&mut self, b: &'s Bound, outer: &[Value], width: usize) -> bool {
        let owns = self.owns(b,outer,width);
        if owns { self.keys.push(b); }
        owns
    }

    /// Whether a test reads nothing of the mate.
    pub fn apart(&self, t: &Test) -> bool {
        let mut slots = BTreeSet::new();
        t.slots(&mut slots);
        !slots.into_iter().any(|n| self.theirs(n))
    }

    /// Those of these columns that are the mates' are needed as arrays.
    pub fn needs(&mut self, slots: &BTreeSet<usize>) {
        for &n in slots { if self.theirs(n) { self.cells.push((n,Vec::new())); } }
    }

    /// Gets their values. False if no array holds one of them.
    pub fn fill(&mut self, engine: &Execution) -> Result<bool,SqlError> {
        if self.cells.is_empty() { return Ok(true); }
        let mut row = Vec::new();
        for n in 0..self.meeting.count() {
            engine.engine.check_cancel()?;
            self.meeting.put(n,&mut row);
            let mut bytes = 0usize;
            for (slot,list) in &mut self.cells {
                let Some(cell) = row.get(*slot).and_then(Cell::of) else { return Ok(false); };
                bytes = bytes.saturating_add(std::mem::size_of::<Cell>()).saturating_add(cell.size());
                list.push(cell);
            }
            engine.hold(bytes)?;
        }
        for (_,list) in &mut self.cells { list.push(Cell::Null); }
        Ok(true)
    }

    /// Finds the mates of the rows in `keep`, drops the rows that have none
    /// or one that doesn't pass, and adds the mates' columns to `from`.
    /// False if arrays can't tell; no row was dropped in vain then.
    pub fn meet(&self, engine: &Execution, width: usize, outer: &[Value], from: &mut Loaded, keep: &mut [bool], joined: &mut Vec<u32>, kinds: &mut Kinds) -> bool {
        joined.clear();
        let kindly = !self.terms.is_empty() || !self.keys.is_empty();
        kinds.made.clear();
        if kindly {
            kinds.made.reserve(keep.len());
            if kinds.list.is_empty() { kinds.list.resize(self.meeting.count().saturating_add(1),0); }
        }
        let nulls = self.meeting.count() as u32;
        // Whether both the mates and their kinds were found at once.
        let mut done = false;
        {
            let Some(asks) = from.get(self.asks()) else { return false; };
            let none = asks.ty == Type::Unknown;
            let Some(numbers) = asks.whole().filter(|_| none || asks.scale == 0) else { return false; };
            let gaps = asks.has_gaps();
            if let (Numbers::Near(low,places),false,false) = (&self.numbers,none || gaps,self.meeting.keeps) {
                joined.reserve(keep.len());
                for (k,x) in keep.iter_mut().zip(numbers) {
                    // A number below the least becomes a very large one.
                    let mate = if *k { places.get(x.wrapping_sub(*low) as usize).copied().unwrap_or(NOBODY) } else { NOBODY };
                    joined.push(mate);
                    if !kindly { *k = mate != NOBODY; continue; }
                    if mate == NOBODY { *k = false; kinds.made.push(0); continue; }
                    let mut kind = kinds.list.get(mate as usize).copied().unwrap_or(0);
                    if kind == 0 {
                        // An error belongs to a row that gets this far.
                        let Some(found) = self.kind(engine,mate,width,outer,kinds) else { return false; };
                        kind = found;
                        if let Some(slot) = kinds.list.get_mut(mate as usize) { *slot = kind; }
                    }
                    *k = kind != 1;
                    kinds.made.push(i64::from(kind));
                }
                done = true;
            } else { joined.resize(keep.len(),NOBODY); for (n,((k,mate),x)) in keep.iter_mut().zip(joined.iter_mut()).zip(numbers).enumerate() {
                if !*k { continue; }
                if !none && (!gaps || asks.there(n)) { *mate = self.numbers.find(*x); }
                if *mate == NOBODY { if self.meeting.keeps { *mate = nulls; } else { *k = false; } }
            } }
        }
        if kindly && !done {
            for (k,mate) in keep.iter_mut().zip(joined.iter()) {
                if !*k { kinds.made.push(0); continue; }
                let mut kind = kinds.list.get(*mate as usize).copied().unwrap_or(0);
                if kind == 0 {
                    // An error belongs to a row that gets this far.
                    let Some(found) = self.kind(engine,*mate,width,outer,kinds) else { return false; };
                    kind = found;
                    if let Some(slot) = kinds.list.get_mut(*mate as usize) { *slot = kind; }
                }
                *k = kind != 1;
                kinds.made.push(i64::from(kind));
            }
        }
        for (slot,cells) in &self.cells {
            let mut maker = Maker::new();
            for (k,mate) in keep.iter().zip(joined.iter()) {
                match cells.get(*mate as usize) { Some(cell) if *k => cell.put(&mut maker), _ => maker.gap(false) }
            }
            let Some(column) = maker.done() else { return false; };
            from.with(*slot,column);
        }
        by_column::sifted(&self.later,engine,from,keep)
    }

    fn kind(&self, engine: &Execution, mate: u32, width: usize, outer: &[Value], kinds: &mut Kinds) -> Option<u32> {
        let mut row = self.joined(&[],mate,width);
        row.extend_from_slice(outer);
        for t in &self.terms { if !holds(engine,t,&row,&[]).ok()? { return Some(1); } }
        let mut key = Vec::new();
        for b in &self.keys { catalog::encode_key_part(&eval(engine,b,&row,&[]).ok()?,&mut key); }
        u32::try_from(kinds.names.place(&kinds.seed,&key)).ok()?.checked_add(2)
    }

    /// The mate of a row of the table. None if it is joined to nothing.
    pub fn find(&self, row: &[Value]) -> Option<u32> {
        let mate = row.get(self.meeting.ask).and_then(hashing::whole).map_or(NOBODY,|n| self.numbers.find(n));
        if mate != NOBODY { return Some(mate); }
        self.meeting.keeps.then_some(self.meeting.count() as u32)
    }

    /// The joined row.
    pub fn joined(&self, row: &[Value], mate: u32, width: usize) -> Row {
        let mut all = vec![Value::Null; width];
        for (place,v) in all.iter_mut().skip(self.meeting.mine).zip(row) { *place = v.clone(); }
        self.meeting.put(mate as usize,&mut all);
        all
    }

    /// Whether a joined row passes the conditions that aren't the query's.
    pub fn passes(&self, engine: &Execution, row: &[Value]) -> Result<bool,SqlError> {
        for t in self.meeting.checks { if !holds(engine,t,row,&[])? { return Ok(false); } }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Close numbers and scattered ones, up to the ends of their range.
    #[test]
    fn each_number_has_its_row() {
        for list in [vec![-3i64,0,7,5],vec![i64::MIN,-1,0,1,1 << 40,i64::MAX],Vec::new()] {
            let rows: Vec<(i64,u32)> = list.iter().enumerate().map(|(n,x)| (*x,n as u32)).collect();
            let Some(numbers) = Numbers::of(rows) else { panic!("two are equal"); };
            for (n,x) in list.iter().enumerate() { assert!(numbers.find(*x) == n as u32); }
            for x in [2,-4,8,i64::MIN + 1,i64::MAX - 1] { assert!(numbers.find(x) == NOBODY); }
        }
        assert!(Numbers::of(vec![(1,0),(2,1),(1,2)]).is_none());
        assert!(Numbers::of(vec![(1,0),(i64::MAX,1),(1,2)]).is_none());
    }
}
