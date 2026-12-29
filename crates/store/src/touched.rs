//! What the log that a running standby repeats has changed, and its images
//! don't show yet. Of a heap it is the numbers of the pages, whose rows are
//! read again (`First::repeat`). Of an index it is the entries, which the undo
//! records name: entries of one page would move to others with each split.
//!
//! All of it says what to look at, not what to do. It can be noted twice, in
//! parts, and beside a change that was taken back, and leads to the same image.
use super::*;
use std::collections::{HashMap, HashSet};

/// So many bytes are noted. Beyond that whole relations are read again.
const MOST: usize = 64 << 20;
/// What a page takes, and an entry besides its key.
const PAGE: usize = 16;
const ENTRY: usize = 64;

/// What is known of one relation.
pub(crate) enum Seen {
    Pages(HashSet<u32>),
    /// Entries that are there now, or aren't.
    Pairs(HashMap<(Vec<u8>, Tid), bool>),
    /// Too much to list.
    All,
}

impl Seen {
    fn size(&self) -> usize {
        match self {
            Seen::Pages(pages) => pages.len().saturating_mul(PAGE),
            Seen::Pairs(pairs) => pairs.keys().fold(0, |n, (key, _)| n.saturating_add(key.len()).saturating_add(ENTRY)),
            Seen::All => 0,
        }
    }

    /// Take in what came after.
    fn add(&mut self, later: Seen) {
        match (&mut *self, later) {
            (Seen::Pages(old), Seen::Pages(new)) => old.extend(new),
            (Seen::Pairs(old), Seen::Pairs(new)) => old.extend(new),
            (Seen::All, _) => {}
            _ => *self = Seen::All,
        }
    }
}

/// By the relations' files.
#[derive(Default)]
pub(crate) struct Touched {
    files: HashMap<u32, Seen>,
    size: usize,
}

impl Touched {
    pub fn page(&mut self, file: u32, block: u32) {
        match self.files.entry(file).or_insert_with(|| Seen::Pages(HashSet::new())) {
            Seen::Pages(pages) => if pages.insert(block) { self.size = self.size.saturating_add(PAGE); },
            Seen::Pairs(_) | Seen::All => return,
        }
        self.bound(file);
    }

    /// Note the entries of an undo record, or with `undone` of its inverse.
    pub fn pairs(&mut self, payload: &[u8], undone: bool) -> Result<(), SqlError> {
        let file = crate::index::relation(payload)?;
        if let Some(Seen::All) = self.files.get(&file) { return Ok(()); }
        let (keys, added) = crate::index::entries(payload)?;
        let Seen::Pairs(pairs) = self.files.entry(file).or_insert_with(|| Seen::Pairs(HashMap::new())) else { return Err(corrupt()) };
        for (key, tid) in keys {
            let size = key.len().saturating_add(ENTRY);
            if pairs.insert((key, tid), added != undone).is_none() { self.size = self.size.saturating_add(size); }
        }
        self.bound(file);
        Ok(())
    }

    /// Give up a file's list if there is no room for more.
    fn bound(&mut self, file: u32) {
        if self.size <= MOST { return; }
        if let Some(old) = self.files.insert(file, Seen::All) { self.size = self.size.saturating_sub(old.size()); }
    }
}

/// The same for one database, by its relations, each with its file then.
#[derive(Default)]
pub struct Repeated {
    pub(crate) relations: BTreeMap<u32, (u32, Seen)>,
}

impl Repeated {
    pub fn is_empty(&self) -> bool { self.relations.is_empty() }

    /// About what the list takes in memory.
    pub fn size(&self) -> usize { self.relations.values().fold(0, |n, (_, seen)| n.saturating_add(seen.size())) }

    /// Take in what came after it.
    pub fn add(&mut self, later: Repeated) {
        for (rel, (file, seen)) in later.relations {
            match self.relations.get_mut(&rel) {
                Some((old, all)) if *old == file => all.add(seen),
                // The old file is gone, and nobody asks for it any more.
                _ => { self.relations.insert(rel, (file, seen)); }
            }
        }
    }
}

impl Store {
    /// Note from now on what the log changes, or stop that. The caller has the
    /// installer lease, as for the others here.
    pub fn note(&self, on: bool) -> Result<(), SqlError> {
        let mut s = self.inner.state.lock().map_err(|_| offline())?;
        if on { s.touched.get_or_insert_with(Touched::default); } else { s.touched = None; }
        Ok(())
    }

    /// What was noted since the last call, for each database.
    pub fn noted(&self) -> Result<BTreeMap<u32, Repeated>, SqlError> {
        let mut s = self.inner.lock()?;
        let touched = match &mut s.touched { Some(touched) => std::mem::take(touched), None => return Ok(BTreeMap::new()) };
        let mut spaces: BTreeMap<u32, Repeated> = BTreeMap::new();
        for (file, seen) in touched.files {
            // A file without a name was dropped, or is the catalog's.
            let Some((space, rel)) = s.names.of(file) else { continue };
            spaces.entry(space).or_default().relations.insert(rel, (file, seen));
        }
        Ok(spaces)
    }

    /// Whether this standby has more log to repeat than it has received.
    pub fn is_behind(&self) -> bool { self.inner.state.lock().map_or(false, |s| s.behind) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use btree::{Column, Spec};
    use types::{Type, Value};

    /// What is noted last counts, and too much of it isn't kept.
    #[test]
    fn notes_are_bounded_and_the_last_ones_count() {
        let spec = Spec { name: "i".to_string(), unique: false, columns: vec![Column { ty: Type::Int4, desc: false, nulls_first: false, short: false }] };
        let one = |n: i32| crate::index::pair(20001, &spec, &[Value::Int4(n)], (1, 2), false).unwrap();
        let mut t = Touched::default();
        t.pairs(&one(7), false).unwrap();
        t.pairs(&one(8), false).unwrap();
        t.pairs(&one(7), true).unwrap();
        t.page(20000, 3);
        t.page(20000, 3);
        let Some(Seen::Pairs(pairs)) = t.files.get(&20001) else { panic!() };
        assert!(pairs.len() == 2);
        assert!(pairs.get(&(spec.key(&[Value::Int4(7)]).unwrap(), (1, 2))) == Some(&false));
        assert!(pairs.get(&(spec.key(&[Value::Int4(8)]).unwrap(), (1, 2))) == Some(&true));
        let keys = [spec.key(&[Value::Int4(9)]).unwrap()];
        let full: Vec<Vec<u8>> = keys.iter().map(|k| { let mut k = k.clone(); k.extend_from_slice(&[0, 0, 0, 5, 0, 6]); k }).collect();
        t.pairs(&crate::index::run(20001, &spec, full.iter().map(|k| k.as_slice())).unwrap(), false).unwrap();
        let Some(Seen::Pairs(pairs)) = t.files.get(&20001) else { panic!() };
        assert!(pairs.get(&(keys[0].clone(), (5, 6))) == Some(&true));
        let before = t.size;
        t.size = MOST;
        t.pairs(&one(10), false).unwrap();
        assert!(matches!(t.files.get(&20001), Some(Seen::All)) && t.size < MOST);
        t.pairs(&one(11), false).unwrap();
        assert!(matches!(t.files.get(&20001), Some(Seen::All)) && before > 0);
        assert!(matches!(t.files.get(&20000), Some(Seen::Pages(p)) if p.len() == 1));
    }

    #[test]
    fn a_new_file_replaces_what_was_noted_of_the_old_one() {
        let part = |file, pages: &[u32]| Repeated { relations: BTreeMap::from([(5, (file, Seen::Pages(pages.iter().copied().collect())))]) };
        let mut all = part(100, &[1, 2]);
        all.add(part(100, &[2, 3]));
        assert!(matches!(all.relations.get(&5), Some((100, Seen::Pages(p))) if p.len() == 3));
        all.add(part(101, &[9]));
        assert!(matches!(all.relations.get(&5), Some((101, Seen::Pages(p))) if p.len() == 1));
        assert!(all.size() == PAGE && !all.is_empty() && Repeated::default().is_empty());
    }
}
