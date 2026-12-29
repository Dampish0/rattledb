//! Packed page images (images.rs) through a whole store: what a restart makes
//! of them is what plain ones give.
use super::*;
use std::collections::BTreeSet;
use crate::relay_tests::{number, ok, open, row, spec, values, Case};
use crate::tests::scratch;
use std::io::{Seek, Write};
use types::Value;

/// The whole pages in the log from `from` on, each with its file, its number
/// and the first bytes of its payload, and the length of all records.
fn images(db: &Store, dir: &str, from: u64) -> (Vec<(u32, u32, [u8; 2])>, usize) {
    ok(db.inner.wal.flush_to(ok(db.inner.wal.end_lsn())));
    let mut reader = ok(wal::Reader::with_segment_size(dir, from, 1 << 24));
    let (mut found, mut size) = (Vec::new(), 0);
    while let Some((_, record)) = ok(reader.next_record()) {
        size += ok(record.encode()).len();
        if let Kind::PageRedo { rel, page_no, payload } = record.kind {
            if !redo::is_image(&payload) { continue; }
            let first = payload.first_chunk::<2>().copied().unwrap_or_default();
            found.push((rel, page_no, if first[0] == 9 { first } else { [first[0], 0] }));
        }
    }
    (found, size)
}

fn needed(dir: &str) -> u64 { ok(Control::read(dir)).map_or(0, |c| c.needed) }

/// Overwrite the first half of a page in its file.
fn tear(dir: &str, rel: u32, n: u32) {
    let mut file = ok(fs::OpenOptions::new().write(true).open(format!("{}/base/{}", dir, rel)));
    ok(file.seek(std::io::SeekFrom::Start(u64::from(n) * 8192)));
    ok(file.write_all(&[255; 4096]));
}

/// Rows here and there, a new file with its index, a load that goes in, and
/// one that is taken back: each way in which an image gets into the log. Then
/// the power fails, and the pages that had images are torn.
#[test]
fn packed_images_are_the_pages() {
    let mut results = Vec::new();
    for packs in [false, true] {
        let dir = scratch(&format!("images_{packs}"));
        let case = Case::new(&dir);
        let root = case.root();
        ok(case.db.checkpoint());
        let from = ok(case.db.inner.wal.end_lsn());
        assert!(needed(&dir) == 0);

        // Made beforehand, and when the turn has come.
        let before = case.stored();
        let mut tx = case.start(&root);
        tx.pack_images(&case.db, packs);
        for (tid, row) in before.0.iter().step_by(100) { case.set(&mut tx, *tid, number(row), number(row) + 10_000, 40); }
        case.db.warm(&mut tx);
        assert!(!tx.images.is_empty());
        let root = case.commit(&root, &mut tx);
        drop(tx);
        let (few, _) = images(&case.db, &dir, from);
        assert!(few.iter().any(|i| i.0 == case.rel) && few.iter().any(|i| i.0 == case.index));

        // Every row changes, so there are new files.
        let mut tx = case.start(&root);
        tx.pack_images(&case.db, packs);
        for (tid, row) in &case.stored().0 { case.set(&mut tx, *tid, number(row), number(row) + 20_000, 70); }
        tx.prebuild(&case.db, 2);
        let file = case.file();
        case.commit(&root, &mut tx);
        drop(tx);
        assert!(case.file() != file);

        // The writer itself, with helpers and without. The next transaction
        // doesn't pack unless it says so.
        ok(case.db.checkpoint());
        for helpers in [0, 2] {
            let mut tx = ok(case.db.begin());
            assert!(!case.db.inner.packs());
            tx.pack_images(&case.db, packs);
            assert!(case.db.inner.packs() == packs);
            tx.helpers = helpers;
            let rel = ok(tx.create_relation());
            ok(tx.catalog_put(rel, b"table"));
            let index = ok(tx.create_relation());
            ok(tx.catalog_put(index, b"index"));
            let rows: Vec<Vec<Value>> = (0..3000).map(|n| row(n, 60)).collect();
            let mut pairs = Vec::new();
            for r in &rows { pairs.push((vec![r[0].clone()], ok(tx.insert(rel, r)))); }
            ok(tx.fill_index(index, spec(), &pairs, || Ok(())));
            ok(tx.commit());
        }
        let last = case.stored();
        let mut undone = ok(case.db.begin());
        undone.pack_images(&case.db, packs);
        for (tid, _) in last.0.iter().step_by(50) { ok(undone.delete(case.rel, *tid)); }
        ok(undone.abort());
        assert!(case.stored() == last);

        let (all, size) = images(&case.db, &dir, from);
        let packed = all.iter().filter(|i| i.2[0] == 9).count();
        if packs {
            assert!(packed * 10 > all.len() * 9 && needed(&dir) == 8, "{} of {}", packed, all.len());
            assert!(all.iter().any(|i| i.2 == [9, 6]) && all.iter().any(|i| i.2 == [9, 33]) && all.iter().any(|i| i.2 == [9, 42]));
        } else { assert!(packed == 0 && needed(&dir) == 0); }

        let redo = case.db.inner.redo.load(std::sync::atomic::Ordering::Relaxed);
        let torn: BTreeSet<(u32, u32)> = images(&case.db, &dir, redo).0.iter().map(|i| (i.0, i.1)).collect();
        let Case { db, rel, index, csn } = case;
        drop(db);
        for (rel, n) in torn { if fs::metadata(format!("{}/base/{}", dir, rel)).is_ok_and(|m| m.len() > u64::from(n) * 8192) { tear(&dir, rel, n); } }
        let case = Case { db: open(&dir), rel, index, csn };
        assert!(case.stored() == last && case.db.has(Feature::PackedImages) == packs);
        results.push((values(&last), all.len(), size));
    }
    let [plain, packed] = results.as_slice() else { panic!("two") };
    assert!(plain.0 == packed.0 && plain.1 == packed.1, "{} {}", plain.1, packed.1);
    assert!(packed.2 < plain.2 / 2, "{} {}", packed.2, plain.2);
}
