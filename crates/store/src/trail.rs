//! Where rows are that a cursor has read, once their transaction writes to the
//! store itself.
//!
//! A cursor keeps addresses, and there an address can change its meaning under
//! the transaction's own hands: an update may move its row to another page,
//! and the place of a row that it deleted goes to the next one that fits.
//! `WHERE CURRENT OF` has to find the row that the cursor was on, or none.
//!
//! So while a cursor is open, the writer notes for the cursor's tables which
//! steps moved a row and which put a new one somewhere. Every other step leaves
//! the rows where they are. What is rolled back is forgotten again, as it has
//! been undone. Without a cursor there is no trail, and nothing to do.
//!
//! A transaction that begins with a private set reads its own rows by the names
//! that they have there. The trail also says what place each name got when the
//! set was replayed, and at which step.
use crate::private::synthetic;
use crate::recovery::Before;
use crate::run::Together;
use std::collections::{BTreeMap, BTreeSet};
use storage::Tid;

/// What to take back when a step is undone.
enum Noted { Place(u32, Tid), Page(u32, u32), Name(u32, Tid), Run }

#[derive(Default)]
pub(crate) struct Trail {
    /// The tables of open cursors, and the files that they have had.
    tables: BTreeSet<u32>,
    files: BTreeSet<u32>,
    /// Tables whose rows moved without steps that say so.
    lost: BTreeSet<u32>,
    /// By file and address: the steps at which the row that was there went to
    /// another place, or a new one came (None).
    places: BTreeMap<(u32, Tid), Vec<(usize, Option<Tid>)>>,
    /// By file and page: the steps at which a run of new rows came, how many
    /// slots the page had, and which of those the run took.
    pages: BTreeMap<(u32, u32), Vec<(usize, u16, Vec<u16>)>>,
    /// By table and name: after which steps the row was where.
    names: BTreeMap<(u32, Tid), Vec<(usize, Tid)>>,
    /// The same for rows that went in together, whose names rise.
    runs: Vec<(usize, Together)>,
    log: Vec<(usize, Noted)>,
}

impl Trail {
    /// Note from now on what happens to `table`, whose file is `file`.
    pub(crate) fn watch(&mut self, table: u32, file: u32) {
        self.tables.insert(table);
        self.files.insert(file);
    }

    pub(crate) fn watches(&self, table: u32) -> bool { self.tables.contains(&table) }

    pub(crate) fn lose(&mut self, table: u32) { if self.watches(table) { self.lost.insert(table); } }

    pub(crate) fn is_lost(&self, table: u32) -> bool { self.lost.contains(&table) }

    /// Step `n` is about to change what `before` tells of.
    pub(crate) fn step(&mut self, n: usize, before: &Before) {
        if !self.files.contains(&before.rel) { return; }
        if let Some(used) = before.used() {
            let page = (before.rel, before.tid.0);
            self.pages.entry(page).or_default().push((n, before.slots(), used.to_vec()));
            self.log.push((n, Noted::Page(page.0, page.1)));
        } else if before.row().is_none() {
            self.place(n, before.rel, before.tid, None);
        }
    }

    /// Step `n` was the last of those that moved a row.
    pub(crate) fn moved(&mut self, n: usize, file: u32, from: Tid, to: Tid) {
        if self.files.contains(&file) { self.place(n, file, from, Some(to)); }
    }

    fn place(&mut self, n: usize, file: u32, tid: Tid, to: Option<Tid>) {
        self.places.entry((file, tid)).or_default().push((n, to));
        self.log.push((n, Noted::Place(file, tid)));
    }

    /// After step `n` the row that the private set calls `name` is at `tid`.
    pub(crate) fn named(&mut self, n: usize, table: u32, name: Tid, tid: Tid) {
        if !self.watches(table) { return; }
        let known = self.names.entry((table, name)).or_default();
        if known.last().map_or(name, |last| last.1) == tid { return; }
        known.push((n, tid));
        self.log.push((n, Noted::Name(table, name)));
    }

    /// The same for the rows of a run, once the whole set is in the store.
    pub(crate) fn ran(&mut self, runs: Vec<(usize, Together)>) {
        for (n, run) in runs {
            if !self.watches(run.rel) { continue; }
            self.runs.push((n, run));
            self.log.push((n, Noted::Run));
        }
        self.log.sort_by_key(|noted| noted.0);
    }

    /// The steps from `n` on have been undone.
    pub(crate) fn undone(&mut self, n: usize) {
        while self.log.last().map_or(false, |noted| noted.0 >= n) {
            match self.log.pop() {
                Some((_, Noted::Place(file, tid))) => { self.places.get_mut(&(file, tid)).and_then(|all| all.pop()); }
                Some((_, Noted::Page(file, page))) => { self.pages.get_mut(&(file, page)).and_then(|all| all.pop()); }
                Some((_, Noted::Name(table, name))) => { self.names.get_mut(&(table, name)).and_then(|all| all.pop()); }
                Some((_, Noted::Run)) => { self.runs.pop(); }
                None => {}
            }
        }
    }

    /// Where the row is that was at `tid` before step `since`. None if it is
    /// gone and another has its place. One that is gone and whose place is
    /// free still has its address, at which there is nothing.
    pub(crate) fn follow(&self, file: u32, mut tid: Tid, mut since: usize) -> Option<Tid> {
        loop {
            let place = self.places.get(&(file, tid)).and_then(|all| all.get(all.partition_point(|e| e.0 < since)));
            let run = self.pages.get(&(file, tid.0)).and_then(|all| {
                all.iter().skip(all.partition_point(|e| e.0 < since)).find(|(_, slots, used)| tid.1 >= *slots || used.contains(&tid.1))
            });
            let Some((n, to)) = place else { return if run.is_some() { None } else { Some(tid) }; };
            if run.map_or(false, |run| run.0 < *n) { return None; }
            tid = (*to)?;
            since = n.saturating_add(1);
        }
    }

    /// Where the row is that the private set called `name`, if `file` is its
    /// table's.
    pub(crate) fn find(&self, table: u32, file: u32, name: Tid) -> Option<Tid> {
        if let Some((n, tid)) = self.names.get(&(table, name)).and_then(|all| all.last()) {
            return self.follow(file, *tid, n.saturating_add(1));
        }
        if !synthetic(name) { return self.follow(file, name, 0); }
        let after = self.runs.partition_point(|r| r.1.names.first().map_or(true, |first| *first <= name));
        let (n, run) = self.runs.get(after.checked_sub(1)?).filter(|r| r.1.rel == table)?;
        self.follow(file, run.find(name)?, n.saturating_add(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: u32 = 20000;

    fn trail() -> Trail {
        let mut trail = Trail::default();
        trail.watch(FILE, FILE);
        trail
    }

    fn page() -> Box<storage::Page> {
        let mut page = Box::new([0; storage::PAGE_SIZE]);
        storage::heap_page::init(&mut page);
        page
    }

    /// A new row at `tid`, on a page that has no such slot yet.
    fn fresh(tid: Tid) -> Before {
        match Before::capture(FILE, tid, &page()) { Ok(b) => b, Err(e) => panic!("{}", e.message) }
    }

    #[test]
    fn a_row_is_followed_through_its_moves_and_not_to_another() {
        let mut t = trail();
        assert!(t.follow(FILE, (0, 3), 0) == Some((0, 3)));
        t.step(1, &fresh((5, 0)));
        t.moved(2, FILE, (0, 3), (5, 0));
        assert!(t.follow(FILE, (0, 3), 0) == Some((5, 0)));
        // Another row gets the first place, and then the row leaves the second.
        t.step(3, &fresh((0, 3)));
        assert!(t.follow(FILE, (0, 3), 0) == Some((5, 0)));
        assert!(t.follow(FILE, (0, 3), 4) == Some((0, 3)));
        t.moved(5, FILE, (5, 0), (0, 9));
        assert!(t.follow(FILE, (0, 3), 0) == Some((0, 9)));
        t.step(6, &fresh((0, 9)));
        assert!(t.follow(FILE, (0, 3), 0).is_none());
        // Back to each of the steps.
        t.undone(6);
        assert!(t.follow(FILE, (0, 3), 0) == Some((0, 9)));
        t.undone(4);
        assert!(t.follow(FILE, (0, 3), 0) == Some((5, 0)));
        t.undone(1);
        assert!(t.follow(FILE, (0, 3), 0) == Some((0, 3)));
        assert!(t.log.is_empty());
    }

    #[test]
    fn a_row_may_come_back_to_its_first_place() {
        let mut t = trail();
        t.moved(0, FILE, (0, 1), (1, 1));
        t.moved(1, FILE, (1, 1), (0, 1));
        assert!(t.follow(FILE, (0, 1), 0) == Some((0, 1)));
        t.moved(2, FILE, (0, 1), (2, 2));
        assert!(t.follow(FILE, (0, 1), 0) == Some((2, 2)));
    }

    #[test]
    fn a_run_takes_the_slots_that_it_names_and_all_new_ones() {
        let mut t = trail();
        t.step(4, &Before::run(FILE, 7, 10, &[2, 5]));
        for (slot, stays) in [(1u16, true), (2, false), (5, false), (9, true), (10, false)] {
            assert!(t.follow(FILE, (7, slot), 0).is_some() == stays, "{}", slot);
            assert!(t.follow(FILE, (7, slot), 5).is_some(), "{}", slot);
        }
        assert!(t.follow(FILE, (8, 2), 0).is_some());
        // A row that left before the run is elsewhere.
        t.undone(0);
        t.moved(3, FILE, (7, 2), (8, 0));
        t.step(4, &Before::run(FILE, 7, 10, &[2, 5]));
        assert!(t.follow(FILE, (7, 2), 0) == Some((8, 0)));
    }

    #[test]
    fn names_lead_to_places_and_back_after_a_rollback() {
        let mut t = trail();
        let (own, many) = ((0, u16::MAX), (1, u16::MAX));
        t.named(1, FILE, own, (3, 0));
        t.named(4, FILE, own, (3, 0));
        t.named(6, FILE, own, (4, 0));
        t.named(7, FILE, (0, 2), (4, 1));
        t.ran(vec![(5, Together { rel: FILE, names: vec![many], tids: vec![(9, 9)] })]);
        assert!(t.find(FILE, FILE, own) == Some((4, 0)));
        assert!(t.find(FILE, FILE, (0, 2)) == Some((4, 1)));
        assert!(t.find(FILE, FILE, many) == Some((9, 9)));
        t.step(8, &fresh((4, 0)));
        assert!(t.find(FILE, FILE, own).is_none());
        t.undone(6);
        assert!(t.find(FILE, FILE, own) == Some((3, 0)));
        assert!(t.find(FILE, FILE, (0, 2)) == Some((0, 2)));
        assert!(t.find(FILE, FILE, many) == Some((9, 9)));
        t.undone(5);
        assert!(t.find(FILE, FILE, many).is_none());
        t.undone(0);
        assert!(t.find(FILE, FILE, own).is_none());
    }

    #[test]
    fn other_tables_leave_nothing() {
        let mut t = trail();
        t.moved(0, FILE + 1, (0, 1), (1, 1));
        t.step(1, &Before::run(FILE + 1, 7, 10, &[2]));
        t.named(2, FILE + 1, (0, 1), (1, 1));
        assert!(t.log.is_empty());
    }
}
