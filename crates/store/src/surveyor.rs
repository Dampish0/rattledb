//! Learns in the background how much room the pages of large tables have,
//! after a start: that isn't on disk, and an insert that read the pages itself
//! would hold up all other writers while it waits for the disk.

use std::time::{Duration, Instant};
use types::SqlError;
use crate::{Shared, Store};

/// Does nothing until an insert has made the file of such a table grow without
/// that knowledge. A standby has none that insert.
impl Store {
    /// Look at all pages of the table that has waited longest, if one has.
    /// After each run of them `rest` hears how long that took, and says
    /// whether to go on. A read that fails ends it: whoever needs the page
    /// gets the error.
    pub fn survey_wanted(&self, rest: &mut dyn FnMut(Duration) -> bool) -> Result<(), SqlError> {
        let db: &Shared = &self.inner;
        let Some(rel) = db.pool.wanted_survey() else { return Ok(()); };
        // If the file is dropped meanwhile, the next read fails. One that gets
        // its number has another `Heap`, which asks for itself.
        let Some(heap) = db.lock()?.heaps.get(&rel).cloned() else { return Ok(()); };
        loop {
            let begun = Instant::now();
            if !heap.survey_run()? || !rest(begun.elapsed()) { return Ok(()); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, tests::{ok, scratch}};
    use types::Value;

    /// Room for a whole table in one segment of the log: with small ones this
    /// waits for thousands of syncs, a minute or more on a slow disk.
    fn open(path: &str) -> Store {
        ok(Store::open(path, Options { frames: 64, segment_size: 1 << 24, checkpoint_bytes: 0, synchronous_commit: true, packed: crate::Keep::Auto }))
    }

    fn row(i: i32) -> Vec<Value> { vec![Value::Int4(i), Value::Text("x".repeat(1900))] }

    /// Rows deleted before a restart make room for new ones after it, once
    /// the background has seen them, and the table stops growing.
    #[test]
    fn room_from_before_a_restart() {
        let dir = scratch("surveyor");
        let db = open(&dir);
        let mut tx = ok(db.begin());
        let (table, gone) = (ok(tx.create_relation()), ok(tx.create_relation()));
        for rel in [table, gone] {
            ok(tx.catalog_put(rel, b"table"));
            let tids: Vec<_> = (0..1200).map(|i| ok(tx.insert(rel, &row(i)))).collect();
            for tid in tids.iter().take(1000) { ok(tx.delete(rel, *tid)); }
        }
        ok(tx.commit());
        ok(db.close());
        let db = open(&dir);
        let size = |rel: u32| {
            let s = ok(db.inner.lock());
            ok(db.inner.pool.files().num_pages(s.names.phys(db.space(), rel).unwrap()))
        };
        let add = |rel: u32, count: i32| {
            let mut tx = ok(db.begin());
            for i in 0..count { ok(tx.insert(rel, &row(i))); }
            ok(tx.commit());
        };
        let before = size(table);
        assert!(before >= 300);
        add(gone, 40);
        add(table, 40);
        // Nobody has looked yet.
        assert!(size(table) == before + 10);
        // One that is dropped before its turn, or while others look, is no error.
        let mut tx = ok(db.begin());
        ok(tx.drop_relation(gone));
        ok(tx.commit());
        ok(db.survey_wanted(&mut |_| panic!("looked at a dropped table")));
        let mut runs = 0;
        ok(db.survey_wanted(&mut |_| { runs += 1; runs < 3 }));
        assert!(runs == 3);
        // Told to stop, it has done three runs of 64 pages, which had room for
        // 4 rows each.
        add(table, 3 * 64 * 4);
        assert!(size(table) == before + 10);
        add(table, 400);
        assert!(size(table) > before + 10);
        ok(db.survey_wanted(&mut |_| panic!("asked for twice")));
        let mut tx = ok(db.begin());
        let rows: Vec<_> = ok(tx.scan(table)).into_iter().map(|(tid, _)| tid).collect();
        for tid in rows { ok(tx.delete(table, tid)); }
        ok(tx.commit());
        ok(db.close());
        // After another restart all of it is found, and the table is filled
        // before it grows again.
        let db = open(&dir);
        let size = || { let s = ok(db.inner.lock()); ok(db.inner.pool.files().num_pages(s.names.phys(db.space(), table).unwrap())) };
        let add = |count: u32| {
            let mut tx = ok(db.begin());
            for i in 0..count { ok(tx.insert(table, &row(i as i32))); }
            ok(tx.commit());
        };
        let full = size();
        add(40);
        let grown = size();
        assert!(grown > full && grown <= full + 10);
        ok(db.survey_wanted(&mut |_| true));
        add((full - 10) * 4);
        assert!(size() == grown);
    }
}
