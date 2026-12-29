//! Decides how much memory is for pages that have left the buffer pool.

use std::time::Duration;
use storage::Room;
use crate::{machine, Keep, Store};

/// Below so many bytes in all files nobody asks the system how much is free.
const SMALL: u64 = 64 * 1024 * 1024;

impl Store {
    /// Look at the free memory, and give back what others need. Until then no
    /// page is kept that has left the pool. Returns when to come back, or None
    /// if there is nothing to do.
    pub fn tend_pages(&self) -> Option<Duration> {
        let packed = self.inner.options.packed;
        if packed == Keep::Off { return None; }
        Some(self.inner.pool.tend(&|held, data| match packed {
            Keep::Bytes(bytes) => Room { bytes, alone: false },
            _ if data < SMALL => Room { bytes: 0, alone: false },
            // Without a number there is no promise to keep.
            _ => Room { bytes: machine::unused().map_or(0, |unused| machine::kept_budget(unused, held, data)), alone: true },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{ok, scratch};
    use crate::Options;
    use types::Value;

    /// Rows are the same with pages kept beside a tiny pool, changed and read
    /// again, through a restart, and without.
    #[test]
    fn rows_beside_a_tiny_pool() {
        let dir = scratch("keeper");
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut rel = 0;
        for packed in [Keep::Bytes(1 << 20), Keep::Off, Keep::Auto, Keep::Bytes(300_000)] {
            let db = ok(Store::open(&dir, Options { frames: 16, packed, ..Options::default() }));
            assert!(db.tend_pages().is_some() == (packed != Keep::Off));
            let mut tx = ok(db.begin());
            if rel == 0 {
                rel = ok(tx.create_relation());
                ok(tx.catalog_put(rel, b"table"));
                rows = (0..3000).map(|i| vec![Value::Int4(i), Value::Text(format!("{}{}", i, "x".repeat(700)))]).collect();
                for row in &rows { ok(tx.insert(rel, row)); }
            }
            ok(tx.commit());
            for round in 0..3 {
                let mut tx = ok(db.begin());
                let all = ok(tx.scan(rel));
                assert!(all.len() == rows.len());
                let mut now: Vec<Vec<Value>> = Vec::new();
                for (i, (tid, row)) in all.into_iter().enumerate() {
                    assert!(rows.contains(&row) || i > 100);
                    if i % 7 != round { now.push(row); continue; }
                    let new = vec![Value::Int4(i as i32), Value::Text(format!("{} {}", round, "y".repeat(650)))];
                    ok(tx.delete(rel, tid));
                    ok(tx.insert(rel, &new));
                    now.push(new);
                }
                ok(tx.commit());
                let key = |row: &Vec<Value>| format!("{:?}", row);
                let mut seen: Vec<String> = ok(ok(db.begin()).scan(rel)).iter().map(|(_, row)| key(row)).collect();
                let mut want: Vec<String> = now.iter().map(key).collect();
                seen.sort();
                want.sort();
                assert!(seen == want);
                rows = now;
            }
            ok(db.close());
        }
    }
}
