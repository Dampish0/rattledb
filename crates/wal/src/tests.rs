use super::*;
use crate::scan::Scan;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::sync::Arc;
use types::SqlError;

fn ok<T, E: std::fmt::Debug>(value: Result<T, E>) -> T {
    match value {
        Ok(v) => v,
        Err(e) => panic!("test failed: {:?}", e),
    }
}

fn scratch(name: &str) -> String {
    let dir = format!("{}/{}", ok(std::env::var("TEST_TMPDIR")), name);
    ok(fs::create_dir(&dir));
    dir
}

fn logical(xid: u64, prev: Lsn, len: usize) -> Record {
    Record::new(xid, prev, Kind::Logical { payload: vec![93; len] })
}

fn page(xid: u64, prev: Lsn) -> Record {
    Record::new(xid, prev, Kind::PageRedo { rel: 7, page_no: 9, payload: vec![1, 2, 3] })
}

fn snapshot(redo_lsn: Lsn, rec_lsn: Lsn) -> Kind {
    Kind::Checkpoint {
        redo_lsn, dirty_pages: vec![(7, 9, rec_lsn)], active_xids: vec![(5, rec_lsn)],
        next_xid: 6, next_rel: 8,
    }
}

#[test]
fn codec() {
    for mut rec in vec![
        logical(77, 42, 133), page(5, 0), Record::new(0, 0, snapshot(10, 55)),
        Record::new(3, 5, Kind::CommitAt(42)), Record::new(0, 0, Kind::Padding(11)), Record::new(0, 0, Kind::Needs(4)),
        Record::new(0, 0, Kind::RestorePoint("before".to_string())),
        Record::new(3, 5, Kind::Commit), Record::new(8, 999, Kind::Abort),
        Record::new(2, 555, Kind::Compensation { original_start: 105, undo_next_lsn: 92 }),
    ] {
        rec.flags = 177;
        let mut bytes = ok(rec.encode());
        assert!(ok(Record::decode(&bytes)) == rec);
        while bytes.pop().is_some() {
            assert!(Record::decode(&bytes).is_err());
        }
    }
}

#[test]
fn malformed() {
    let mut seed = 12u32;
    for len in 0..512 {
        let mut bytes = Vec::new();
        for _ in 0..len {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            bytes.push((seed >> 24) as u8);
        }
        assert!(Record::decode(&bytes).is_err());
        if let Some(prefix) = bytes.get_mut(..4) {
            prefix.copy_from_slice(&(len as u32).to_le_bytes());
            assert!(Record::decode(&bytes).is_err());
        }
    }
    let mut bytes = ok(Record::new(0, 0, snapshot(0, 91)).encode());
    if let Some(count) = bytes.get_mut(46..50) {
        count.copy_from_slice(&u32::MAX.to_le_bytes());
    }
    if let Some(crc) = bytes.get_mut(4..8) {
        crc.fill(0);
    }
    let checksum = crc32c::crc32c(&bytes);
    if let Some(crc) = bytes.get_mut(4..8) {
        crc.copy_from_slice(&checksum.to_le_bytes());
    }
    assert!(Record::decode(&bytes).is_err());
    if let Some(len) = bytes.get_mut(..4) {
        len.copy_from_slice(&u32::MAX.to_le_bytes());
    }
    assert!(Record::decode(&bytes).is_err());
}

#[test]
fn cross_segments() {
    let dir = scratch("cross");
    let size = 16384;
    let wal = ok(Wal::with_segment_size(&dir, size));
    let mut ends = Vec::new();
    let mut last = 0;
    let mut spans = 0;
    for i in 0..10000 {
        let end = ok(wal.append(&logical(1, last, i % 431)));
        if end / size != last / size && end % size != 0 {
            spans += 1;
        }
        ends.push(end);
        last = end;
    }
    assert!(spans > 100);
    ok(wal.flush_to(last));
    drop(wal);
    let reopened = ok(Wal::with_segment_size(&dir, size));
    assert!(ok(reopened.flushed_lsn()) == last);
    let mut reader = ok(Reader::with_segment_size(&dir, 0, size));
    let mut prev = 0;
    for (i, end) in ends.into_iter().enumerate() {
        assert!(ok(reader.next_record()) == Some((end, logical(1, prev, i % 431))));
        prev = end;
    }
    assert!(ok(reader.next_record()).is_none());
}

/// A page that was encoded beforehand is the same record as one that is
/// encoded when it's appended.
#[test]
fn pages_encoded_beforehand() {
    let dir = scratch("frames");
    let wal = ok(Wal::with_segment_size(&dir, 16384));
    let mut expected = Vec::new();
    for n in 0..200u32 {
        let (head, body) = (vec![n as u8; (n % 5) as usize], vec![7; n as usize * 50]);
        let payload = [head.as_slice(), body.as_slice()].concat();
        let record = Record::new(0, 0, Kind::PageRedo { rel: 40, page_no: n, payload });
        let frame = ok(PageFrame::new(40, n, &head, &body));
        assert!(frame.bytes() == ok(record.encode()).as_slice());
        expected.push((ok(wal.append_page(&frame)), record));
    }
    assert!(PageFrame::new(40, 1, &[], &vec![0; crate::record::MAX_RECORD]).is_err());
    ok(wal.flush_to(ok(wal.end_lsn())));
    let mut reader = ok(Reader::with_segment_size(&dir, 0, 16384));
    for pair in expected { assert!(ok(reader.next_record()) == Some(pair)); }
    assert!(ok(reader.next_record()).is_none());
}

/// A page that gets its number later is the same record as with it from the start.
#[test]
fn pages_numbered_later() {
    let image: Vec<u8> = (0..8192u32).map(|n| (n % 251) as u8).collect();
    let mut frame = ok(PageFrame::new(7, 0, &[2], &image));
    for n in [0u32, 1, 5, 4095, 65_536, 0x8000_0001, u32::MAX, 3] {
        ok(frame.renumber(n));
        assert!(frame.bytes() == ok(PageFrame::new(7, n, &[2], &image)).bytes());
    }
    // One of another length has no table for it.
    let mut short = ok(PageFrame::new(7, 9, &[2], &image[..100]));
    ok(short.renumber(77));
    assert!(short.bytes() == ok(PageFrame::new(7, 77, &[2], &image[..100])).bytes());
    let mut long = ok(PageFrame::new(7, 9, &[2, 3], &image));
    ok(long.renumber(77));
    assert!(long.bytes() == ok(PageFrame::new(7, 77, &[2, 3], &image)).bytes() && long.payload() == [&[2, 3], image.as_slice()].concat());
}

/// With a thread that syncs the log behind a load, everything still gets to
/// the disk, and what counts as flushed is never ahead of what is written.
#[test]
fn a_thread_syncs_behind_a_load() {
    let dir = scratch("followed");
    let size = 32 * 1024 * 1024;
    let wal = std::sync::Arc::new(ok(Wal::with_segment_size(&dir, size)));
    let behind = wal.clone();
    std::thread::spawn(move || loop { if behind.follow().is_err() { return; } });
    let mut last = 0;
    let mut ends = Vec::new();
    for i in 0..100 {
        last = ok(wal.append(&logical(1, last, (1 << 20) + i)));
        ends.push(last);
        assert!(ok(wal.flushed_lsn()) <= last);
    }
    // Nobody asked for a sync, but it comes.
    for _ in 0..6000 {
        if last - ok(wal.flushed_lsn()) < 24 << 20 { break; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(last - ok(wal.flushed_lsn()) < 24 << 20);
    ok(wal.flush_to(last));
    assert!(ok(wal.flushed_lsn()) == last);
    let mut reader = ok(Reader::with_segment_size(&dir, 0, size));
    for end in ends { assert!(ok(reader.next_record()).map(|r| r.0) == Some(end)); }
    assert!(ok(reader.next_record()).is_none());
}

/// Records that make room for others reach the files, but count as flushed
/// only after a sync, which a load doesn't wait for at every batch.
#[test]
fn room_without_a_sync() {
    let dir = scratch("room");
    let size = 64 * 1024 * 1024;
    let wal = ok(Wal::with_segment_size(&dir, size));
    let mut ends = Vec::new();
    let mut last = 0;
    for i in 0..80 {
        last = ok(wal.append(&logical(1, last, (1 << 20) + i)));
        ends.push(last);
        if i == 11 { assert!(ok(wal.flushed_lsn()) == 0 && ok(wal.sync_count()) == 0); }
    }
    let flushed = ok(wal.flushed_lsn());
    assert!(flushed > 0 && flushed < last);
    // One for each 16 MiB, and one for the segment that is full.
    let calls = ok(wal.sync_count());
    assert!(calls > 2 && calls < 8);
    ok(wal.flush_to(last));
    assert!(ok(wal.flushed_lsn()) == last && ok(wal.sync_count()) == calls + 1);
    ok(wal.flush_to(last));
    assert!(ok(wal.sync_count()) == calls + 1);
    drop(wal);
    let reopened = ok(Wal::with_segment_size(&dir, size));
    assert!(ok(reopened.flushed_lsn()) == last);
    let mut reader = ok(Reader::with_segment_size(&dir, 0, size));
    let mut prev = 0;
    for (i, end) in ends.into_iter().enumerate() {
        assert!(ok(reader.next_record()) == Some((end, logical(1, prev, (1 << 20) + i))));
        prev = end;
    }
    assert!(ok(reader.next_record()).is_none());
}

#[test]
fn torn_tail() {
    let dir = scratch("torn");
    let wal = ok(Wal::with_segment_size(&dir, 1024));
    let good = ok(wal.append(&logical(0, 0, 996)));
    let torn = ok(wal.append(&logical(0, 0, 250)));
    ok(wal.flush_to(torn));
    drop(wal);
    let mut f = ok(OpenOptions::new().write(true).open(segment::path(&dir, 1024)));
    ok(f.seek(SeekFrom::Start(torn - 1024 - 100)));
    ok(f.write_all(&[0xee; 100]));
    drop(f);
    let mut scan = ok(Reader::with_segment_size(&dir, 0, 1024));
    assert!(ok(scan.next_record()).is_some());
    assert!(ok(scan.next_record()).is_none());
    assert!(scan.position() == good);
    let wal = ok(Wal::with_segment_size(&dir, 1024));
    assert!(ok(wal.end_lsn()) == good);
    let end = ok(wal.commit(1, 0, true));
    let mut scan = ok(Reader::with_segment_size(&dir, good, 1024));
    assert!(ok(scan.next_record()) == Some((end, Record::new(1, 0, Kind::Commit))));
    assert!(ok(scan.next_record()).is_none());
    let tail = ok(fs::read(segment::path(&dir, 1024)));
    assert!(tail.iter().skip(24).all(|b| *b == 0));
}

#[test]
fn shared_commits() {
    let dir = scratch("group");
    let wal = Arc::new(ok(Wal::open(&dir)));
    let mut threads = Vec::new();
    for i in 0..8u64 {
        let shared = Arc::clone(&wal);
        threads.push(ok(std::thread::Builder::new().spawn(move || {
            for j in 1..=500 {
                let end = ok(shared.commit(i * 500 + j, 0, true));
                assert!(ok(shared.flushed_lsn()) >= end);
            }
        })));
    }
    for handle in threads {
        assert!(handle.join().is_ok());
    }
    let calls = ok(wal.sync_count());
    println!("4000 synchronous commits, {} segment sync_data calls", calls);
    assert!(ok(wal.flushed_lsn()) == 4000 * 26);
    assert!(calls > 0 && calls < 2000);
}

/// Threads that need a sync and threads that only need room hand the writing
/// to each other. Nobody is forgotten, and nobody hears `Done` too early.
#[test]
fn commits_among_large_records() {
    let dir = scratch("mixed");
    let size = 64 * 1024 * 1024;
    let wal = Arc::new(ok(Wal::with_segment_size(&dir, size)));
    let mut threads = Vec::new();
    for i in 0..8u64 {
        let shared = Arc::clone(&wal);
        threads.push(ok(std::thread::Builder::new().spawn(move || {
            for j in 0..40 {
                if i < 3 {
                    ok(shared.append(&logical(i * 1000 + j + 1, 0, 700_000)));
                } else {
                    let end = ok(shared.commit(i * 1000 + j + 1, 0, true));
                    assert!(ok(shared.flushed_lsn()) >= end);
                }
            }
        })));
    }
    for handle in threads {
        assert!(handle.join().is_ok());
    }
    let end = ok(wal.end_lsn());
    ok(wal.flush_to(end));
    assert!(ok(wal.flushed_lsn()) == end);
    drop(wal);
    let mut reader = ok(Reader::with_segment_size(&dir, 0, size));
    let mut count = 0;
    while let Some((at, _)) = ok(reader.next_record()) {
        count += 1;
        assert!(at <= end);
    }
    assert!(count == 8 * 40);
}

#[test]
fn lone_decisions_and_commit_time() {
    let dir = scratch("lone");
    let wal = ok(Wal::open(&dir));
    assert!(ok(wal.last_commit()) == Some(0));
    // A version 2 commit (34 bytes) is still a lone decision.
    let end = ok(wal.append(&Record::new(1, 0, Kind::CommitAt(500))));
    assert!(end == 34 && ok(wal.lone_decision()));
    assert!(ok(wal.last_commit()) == Some(500));
    ok(wal.append(&page(2, 0)));
    assert!(!ok(wal.lone_decision()));
    ok(wal.flush_to(ok(wal.end_lsn())));
    assert!(!ok(wal.lone_decision()));
    ok(wal.append(&page(2, 0)));
    ok(wal.flush_to(ok(wal.end_lsn())));
    ok(wal.append(&Record::new(2, 34, Kind::Abort)));
    assert!(ok(wal.lone_decision()) && ok(wal.last_commit()) == Some(500));
    ok(wal.flush_to(ok(wal.end_lsn())));
    ok(wal.commit(3, 0, true));
    assert!(ok(wal.last_commit()).is_none());
    ok(wal.append(&Record::new(4, 0, Kind::CommitAt(900))));
    ok(wal.flush_to(ok(wal.end_lsn())));
    let at = ok(wal.end_lsn());
    ok(checkpoint(&wal, at, Kind::Checkpoint { redo_lsn: at, dirty_pages: vec![], active_xids: vec![], next_xid: 5, next_rel: 8 }));
    assert!(ok(Control::read(&dir)).map(|c| c.commit_time) == Some(Some(900)));
    ok(wal.append(&Record::new(5, 0, Kind::CommitAt(950))));
    ok(wal.flush_to(ok(wal.end_lsn())));
    drop(wal);
    // Reopening resumes from control and scans later commits.
    assert!(ok(ok(Wal::open(&dir)).last_commit()) == Some(950));
}

#[test]
fn sticky_failure() {
    let dir = scratch("sticky");
    let wal = ok(Wal::open(&dir));
    let end = ok(wal.commit(1, 0, false));
    assert!(ok(wal.flushed_lsn()) == 0);
    // Force create_new to fail. Removing the obstacle must not permit retry.
    let path = segment::path(&dir, 0);
    ok(fs::create_dir(&path));
    let failure = wal.flush_to(end);
    assert!(failure.is_err());
    ok(fs::remove_dir(&path));
    assert!(wal.flush_to(end) == failure);
    assert!(wal.commit(2, 0, false).is_err());
}

#[test]
fn control_file() {
    let dir = scratch("control");
    assert!(ok(Control::read(&dir)).is_none());
    let mut c = Control::at(90, 42, None);
    ok(c.write(&dir));
    assert!(ok(Control::read(&dir)) == Some(c));
    c.clean_shutdown = true;
    c.commit_time = Some(77);
    ok(c.write(&dir));
    assert!(ok(Control::read(&dir)) == Some(c));
    assert!(ok(fs::metadata(format!("{}/krait.control", dir))).len() == 37);
    // Version 3 is written. Version 2 (same layout) still opens; others fail.
    let current = ok(fs::read(format!("{}/krait.control", dir)));
    assert!(current.get(4..8) == Some(3u32.to_le_bytes().as_slice()));
    for (version, accepted) in [(2u32, true), (4, false), (1, false)] {
        let mut body = current.get(..33).unwrap_or_default().to_vec();
        if let Some(v) = body.get_mut(4..8) { v.copy_from_slice(&version.to_le_bytes()); }
        let crc = crc32c::crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        ok(fs::write(format!("{}/krait.control", dir), &body));
        assert!(Control::read(&dir).is_ok() == accepted);
    }
    // Version 1 (29 bytes) still opens, with an unknown commit time.
    let mut v1 = Vec::new();
    v1.extend_from_slice(&0x4b524149u32.to_le_bytes());
    v1.extend_from_slice(&1u32.to_le_bytes());
    v1.extend_from_slice(&90u64.to_le_bytes());
    v1.extend_from_slice(&42u64.to_le_bytes());
    v1.push(0);
    let crc = crc32c::crc32c(&v1);
    v1.extend_from_slice(&crc.to_le_bytes());
    ok(fs::write(format!("{}/krait.control", dir), &v1));
    assert!(ok(Control::read(&dir)) == Some(Control::at(90, 42, None)));
    // A version 2 header on a 29-byte file is rejected, and vice versa.
    if let Some(v) = v1.get_mut(4) { *v = 2; }
    ok(fs::write(format!("{}/krait.control", dir), &v1));
    assert!(Control::read(&dir).is_err());
    ok(c.write(&dir));
    let mut file = ok(OpenOptions::new().write(true).open(format!("{}/krait.control", dir)));
    ok(file.seek(SeekFrom::Start(24)));
    ok(file.write_all(&[0]));
    assert!(Control::read(&dir).is_err());
}

fn control_path(dir: &str) -> String { format!("{}/krait.control", dir) }

/// A control file with these features, whatever this build knows.
fn features(needed: u64, noted: u64) -> Control { Control { needed, noted, ..Control::at(90, 42, Some(7)) } }

/// Without a feature the file has the bytes of version 3. With one it says which.
#[test]
fn control_file_with_features() {
    let dir = scratch("features");
    let mut plain = Vec::new();
    plain.extend_from_slice(&0x4b524149u32.to_le_bytes());
    plain.extend_from_slice(&3u32.to_le_bytes());
    for n in [90u64, 42] { plain.extend_from_slice(&n.to_le_bytes()); }
    plain.push(0);
    plain.extend_from_slice(&7u64.to_le_bytes());
    let crc = crc32c::crc32c(&plain);
    plain.extend_from_slice(&crc.to_le_bytes());
    assert!(ok(features(0, 0).encode()) == plain);

    ok(features(4, 0).write(&dir));
    let bytes = ok(fs::read(control_path(&dir)));
    assert!(bytes.len() == 53 && bytes.get(4..8) == Some([4, 0, 0, 0].as_slice()) && bytes.get(8..33) == plain.get(8..33));
    assert!(bytes.get(33..49) == Some([4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].as_slice()));
    assert!(ok(Control::read(&dir)) == Some(features(4, 0)));

    // The error names what this build lacks, and only that.
    for (needed, named) in [(1u64 << 40 | 4, "feature bit"), (1 << 63 | 1 << 41, "41, 63")] {
        ok(features(needed, 0).write(&dir));
        let e = Control::read(&dir).err();
        assert!(e.as_ref().map(|e| (e.code, e.message.as_str())) == Some(("55000", "database files are incompatible with server")));
        let detail = e.and_then(|e| e.detail).unwrap_or_default();
        assert!(detail.contains(named) || detail.contains("bit 40."), "{}", detail);
    }
    assert!(supported(15).is_ok() && supported(Feature::Nobodys.bit() | 8).is_err_and(|e| e.detail.unwrap_or_default().ends_with(": bit 60.")));
    // So does a later version of the file, however long it is.
    let mut later = ok(features(4, 0).encode());
    if let Some(v) = later.get_mut(4) { *v = 5; }
    later.extend_from_slice(&[1; 30]);
    ok(fs::write(control_path(&dir), &later));
    assert!(Control::read(&dir).is_err_and(|e| e.code == "55000" && e.detail.unwrap_or_default().contains("version 5")));

    // A noted feature that nobody knows: read, but gone once somebody opens the log.
    ok(fs::remove_file(control_path(&dir)));
    let wal = ok(Wal::open(&dir));
    ok(checkpoint(&wal, 0, Kind::Checkpoint { redo_lsn: 0, dirty_pages: vec![], active_xids: vec![], next_xid: 1, next_rel: 1 }));
    drop(wal);
    let published = ok(Control::read(&dir)).unwrap_or(features(0, 0));
    for needed in [0, 4] {
        ok(Control { needed, noted: 1 << 33, ..published }.write(&dir));
        assert!(ok(Control::read(&dir)).map(|c| c.noted) == Some(1 << 33));
        drop(ok(Wal::open(&dir)));
        assert!(ok(Control::read(&dir)) == Some(Control { needed, ..published }));
        assert!(ok(fs::read(control_path(&dir))).len() == if needed == 0 { 37 } else { 53 });
    }
}

/// Damaged bytes are an error, whatever they are.
#[test]
fn damaged_control_files() {
    let dir = scratch("damaged");
    let mut seed = 77u32;
    let mut random = |below: usize| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as usize % below.max(1)
    };
    for control in [features(0, 0), features(4, 0), features(4, 9)] {
        let good = ok(control.encode());
        for round in 0..1500 {
            let mut bytes = good.clone();
            match round % 3 {
                0 => { let at = random(bytes.len()); bytes[at] ^= 1 << random(8); }
                1 => bytes.truncate(random(good.len())),
                _ => {
                    let from = random(bytes.len());
                    let end = from + random(60);
                    bytes.resize(bytes.len().max(end), 0);
                    for b in &mut bytes[from..end] { *b = random(256) as u8; }
                }
            }
            if bytes == good { continue; }
            ok(fs::write(control_path(&dir), &bytes));
            assert!(Control::read(&dir).is_err(), "{:?}", bytes);
        }
    }
}

/// The record comes first, then the file. Whatever is on disk in between, an
/// open afterwards has the bit, or nothing has used it.
#[test]
fn a_feature_is_set_once_and_kept() {
    let dir = scratch("need");
    let point = |at: Lsn| Kind::Checkpoint { redo_lsn: at, dirty_pages: vec![], active_xids: vec![], next_xid: 1, next_rel: 1 };
    let bits = || ok(Control::read(&dir)).map(|c| c.needed);
    let wal = ok(Wal::open(&dir));
    ok(checkpoint(&wal, 0, point(0)));
    assert!(!wal.has(Feature::TimeKeys) && bits() == Some(0));
    // What this build can't read it can't set either.
    let end = ok(wal.end_lsn());
    assert!(wal.need(Feature::Nobodys).is_err_and(|e| e.code == "55000") && ok(wal.end_lsn()) == end);

    // The control file can't be written: the feature isn't there yet.
    let tmp = format!("{}/krait.control.tmp", dir);
    ok(fs::create_dir(&tmp));
    assert!(wal.need(Feature::TimeKeys).is_err() && !wal.has(Feature::TimeKeys) && bits() == Some(0));
    ok(fs::remove_dir(&tmp));
    // Killed here, or while the temporary file was written.
    ok(fs::write(&tmp, b"half"));
    drop(wal);
    let wal = ok(Wal::open(&dir));
    assert!(wal.has(Feature::TimeKeys) && bits() == Some(4));
    let end = ok(wal.end_lsn());
    ok(wal.need(Feature::TimeKeys));
    ok(wal.adopt(4));
    assert!(ok(wal.end_lsn()) == end && wal.needed() == 4);
    // A checkpoint keeps it, and so does the next start, for which its record is long gone.
    ok(checkpoint(&wal, end, point(end)));
    assert!(ok(Control::read(&dir)).map(|c| (c.needed, c.redo_lsn)) == Some((4, end)));
    drop(wal);
    assert!(ok(Wal::open(&dir)).has(Feature::TimeKeys));
}

/// Checkpoints at the same time never publish a start behind the record
/// without the bit.
#[test]
fn a_feature_beside_checkpoints() {
    for round in 0..20 {
        let dir = scratch(&format!("beside{}", round));
        let wal = Arc::new(ok(Wal::open(&dir)));
        ok(checkpoint(&wal, 0, Kind::Checkpoint { redo_lsn: 0, dirty_pages: vec![], active_xids: vec![], next_xid: 1, next_rel: 1 }));
        let other = wal.clone();
        let writer = std::thread::spawn(move || {
            for _ in 0..8 {
                let at = ok(other.end_lsn());
                match checkpoint(&other, at, Kind::Checkpoint { redo_lsn: at, dirty_pages: vec![], active_xids: vec![], next_xid: 1, next_rel: 1 }) {
                    Err(e) => assert!(e.code == "40001"),
                    Ok(_) => {}
                }
            }
        });
        let users: Vec<_> = (0..3).map(|_| {
            let wal = wal.clone();
            std::thread::spawn(move || { ok(wal.need(Feature::TimeKeys)); assert!(wal.has(Feature::TimeKeys)); })
        }).collect();
        for user in users { ok(user.join()); }
        ok(writer.join());
        assert!(ok(Control::read(&dir)).map(|c| c.needed) == Some(4));
        drop(wal);
        let mut reader = ok(Reader::open(&dir, 0));
        let mut logged = 0;
        while let Some((_, rec)) = ok(reader.next_record()) { if rec.kind == Kind::Needs(4) { logged += 1; } }
        assert!(logged == 1);
    }
}

/// A log that needs what this build lacks isn't cut off there, but refused.
#[test]
fn a_foreign_feature_in_the_log() {
    let dir = scratch("foreign");
    let wal = ok(Wal::open(&dir));
    ok(wal.commit(1, 0, true));
    let end = ok(wal.append(&Record::new(0, 0, Kind::Needs(1 << 40))));
    ok(wal.flush_to(ok(wal.commit(2, 0, true)).max(end)));
    drop(wal);
    let log = ok(fs::read(segment::path(&dir, 0)));
    assert!(Wal::open(&dir).is_err_and(|e| e.code == "55000" && e.detail.unwrap_or_default().contains("bit 40")));
    let mut mock = Mock { events: Vec::new(), live: Vec::new(), fail: false };
    assert!(recover(&dir, &mut mock).is_err_and(|e| e.code == "55000"));
    assert!(ok(fs::read(segment::path(&dir, 0))) == log);
    let mut frames = Frames::new(0);
    assert!(frames.push(&log[..end as usize]).is_err_and(|e| e.code == "55000"));
}

struct Mock {
    events: Vec<(bool, Lsn)>,
    live: Vec<Lsn>,
    fail: bool,
}

impl RecoveryHandler for Mock {
    fn redo(&mut self, lsn: Lsn, _: &View<'_>) -> Result<(), SqlError> {
        self.events.push((true, lsn));
        if !self.live.contains(&lsn) {
            self.live.push(lsn);
        }
        Ok(())
    }

    fn undo(&mut self, lsn: Lsn, _: &Record) -> Result<(), SqlError> {
        if self.fail {
            return Err(invalid("interrupted undo"));
        }
        self.events.push((false, lsn));
        self.live.retain(|v| *v != lsn);
        Ok(())
    }
}

#[test]
fn recover_twice() {
    let dir = scratch("recover");
    let wal = ok(Wal::open(&dir));
    let before = ok(wal.append(&page(0, 0)));
    let a = ok(wal.append(&page(5, 0)));
    assert!(checkpoint(&wal, before, snapshot(0, before)).is_err());
    ok(checkpoint(&wal, a, snapshot(before, a)));
    let b = ok(wal.append(&logical(5, a, 16)));
    let c = ok(wal.append(&page(6, 0)));
    ok(wal.commit(6, c, true));
    drop(wal);
    let mut handler = Mock { events: Vec::new(), live: Vec::new(), fail: false };
    let report = ok(recover(&dir, &mut handler));
    let calls = vec![(true, a), (true, b), (true, c), (false, b), (false, a)];
    assert!(handler.events == calls);
    assert!(report.committed == 1 && report.in_flight == 1);
    assert!(report.undone == 2 && report.redone == 3 && report.dirty_pages == 1);
    assert!(handler.live == vec![c]);
    handler.events.clear();
    let again = ok(recover(&dir, &mut handler));
    assert!(again.aborted == 1 && again.in_flight == 0 && again.undone == 0);
    assert!(again.end_lsn == report.end_lsn && again.replayed_clrs == 2);
    assert!(handler.live == vec![c] && handler.events == calls);
}

/// A checkpoint beside a transaction, once the log before it is gone.
#[test]
fn undo_without_the_beginning_of_the_log() {
    let dir = scratch("undo_pruned");
    let wal = ok(Wal::with_segment_size(&dir, 1024));
    for _ in 0..40 { ok(wal.append(&logical(3, 0, 100))); }
    let redo = ok(wal.commit(3, 0, true));
    let a = ok(wal.append(&logical(5, 0, 100)));
    let active = Kind::Checkpoint { redo_lsn: redo, dirty_pages: vec![], active_xids: vec![(5, a)], next_xid: 6, next_rel: 8 };
    ok(checkpoint(&wal, a, active));
    let b = ok(wal.append(&logical(5, a, 100)));
    ok(wal.flush_to(b));
    ok(wal.prune(redo));
    assert!(!fs::exists(segment::path(&dir, 0)).unwrap_or(true));
    drop(wal);
    let mut handler = Mock { events: Vec::new(), live: Vec::new(), fail: false };
    let report = ok(recover_with_segment_size(&dir, 1024, &mut handler));
    assert!(report.undone == 2 && report.in_flight == 1 && handler.live.is_empty());
    // One that began before the redo boundary is found while the log is whole.
    let dir = scratch("undo_earlier");
    let wal = ok(Wal::with_segment_size(&dir, 1024));
    let a = ok(wal.append(&logical(5, 0, 100)));
    let active = Kind::Checkpoint { redo_lsn: a, dirty_pages: vec![], active_xids: vec![(5, a)], next_xid: 6, next_rel: 8 };
    ok(checkpoint(&wal, a, active));
    drop(wal);
    let mut handler = Mock { events: Vec::new(), live: vec![a], fail: false };
    let report = ok(recover_with_segment_size(&dir, 1024, &mut handler));
    assert!(report.undone == 1 && handler.live.is_empty());
}

#[test]
fn interrupted_undo() {
    let dir = scratch("interrupted");
    let wal = ok(Wal::open(&dir));
    let first = ok(wal.append(&logical(7, 0, 9)));
    let second = ok(wal.append(&logical(7, first, 9)));
    ok(wal.flush_to(second));
    drop(wal);
    let mut handler = Mock { events: Vec::new(), live: Vec::new(), fail: true };
    assert!(recover(&dir, &mut handler).is_err());
    handler.fail = false;
    let report = ok(recover(&dir, &mut handler));
    assert!(report.replayed_clrs == 1 && report.undone == 1);
    assert!(handler.live.is_empty());
}

/// A handler that gives up after so many inverses.
struct Tired { left: usize, redone: Vec<Lsn>, undone: Vec<Lsn> }

impl RecoveryHandler for Tired {
    fn redo(&mut self, lsn: Lsn, view: &View<'_>) -> Result<(), SqlError> {
        assert!(!matches!(&view.body, Body::Other(_)));
        self.redone.push(lsn);
        Ok(())
    }

    fn undo(&mut self, lsn: Lsn, record: &Record) -> Result<(), SqlError> {
        assert!(matches!(&record.kind, Kind::Logical { .. }) && record.xid == 3);
        self.left = self.left.checked_sub(1).ok_or_else(|| invalid("interrupted undo"))?;
        self.undone.push(lsn);
        Ok(())
    }
}

/// Redo runs along with analysis, over segments that records cross. It has to
/// find the same end and last commit as a scan of its own, give each record to
/// the handler once, and take back a long loser over several kills.
#[test]
fn one_pass_over_many_segments() {
    let dir = scratch("one_pass");
    let size = 4096;
    let wal = ok(Wal::with_segment_size(&dir, size));
    let old = ok(wal.append(&page(1, 0)));
    ok(wal.append(&Record::new(1, old, Kind::CommitAt(100))));
    let redo_lsn = ok(wal.end_lsn());
    // Before the checkpoint's record, but redo needs them. The page change is
    // in its file already.
    let first = ok(wal.append(&logical(3, 0, 5000)));
    ok(wal.append(&page(0, 0)));
    ok(wal.flush_to(ok(wal.end_lsn())));
    ok(checkpoint(&wal, ok(wal.end_lsn()), Kind::Checkpoint {
        redo_lsn, dirty_pages: vec![], active_xids: vec![(3, first)], next_xid: 4, next_rel: 8,
    }));
    let mut chain = vec![first];
    for i in 0..2500 {
        let last = chain.last().copied().unwrap_or(0);
        chain.push(ok(wal.append(&logical(3, last, if i % 500 == 7 { 9000 } else { i % 90 }))));
    }
    let other = ok(wal.append(&page(4, 0)));
    ok(wal.append(&Record::new(4, other, Kind::CommitAt(777))));
    let end = ok(wal.end_lsn());
    ok(wal.flush_to(end));
    // The start of a record that never became whole.
    ok(wal.append(&logical(5, 0, 3000)));
    ok(wal.flush_to(ok(wal.end_lsn())));
    drop(wal);
    let base = end - end % size;
    let mut file = ok(OpenOptions::new().write(true).open(segment::path(&dir, base)));
    ok(file.seek(SeekFrom::Start(end - base + 30)));
    ok(file.write_all(&[1; 5]));
    drop(file);

    let mut redone = chain.clone();
    redone.push(other);
    let mut undone = Vec::new();
    let mut clrs = 0;
    for left in [0, 1, 1500, 5000] {
        let mut handler = Tired { left, redone: Vec::new(), undone: Vec::new() };
        let result = recover_and_open(&dir, size, &mut handler);
        assert!(handler.redone == redone);
        // What was logged as undone is only repeated, in the same order.
        let repeated = handler.undone.len().min(clrs);
        let expected: Vec<Lsn> = chain.iter().rev().copied().collect();
        assert!(expected.starts_with(&handler.undone));
        if let Ok((report, wal)) = result {
            assert!(left == 5000 && report.replayed_clrs as usize == clrs && repeated == clrs);
            assert!(report.undone as usize == chain.len() - clrs && report.dirty_pages == 1);
            assert!(report.committed == 1 && report.in_flight == 1 && report.next_xid == 5);
            assert!(ok(wal.last_commit()) == Some(777) && ok(wal.end_lsn()) == report.end_lsn);
            // The writer goes on where recovery ended.
            let next = ok(wal.append(&Record::new(6, 0, Kind::CommitAt(888))));
            ok(wal.flush_to(next));
            drop(wal);
            let wal = ok(Wal::with_segment_size(&dir, size));
            assert!(ok(wal.end_lsn()) == next && ok(wal.last_commit()) == Some(888));
        } else {
            assert!(left != 5000);
        }
        undone = handler.undone;
        // A group is logged as a whole before the first of it is applied.
        let mut reader = ok(Reader::with_segment_size(&dir, end, size));
        clrs = 0;
        while let Some((_, record)) = ok(reader.next_record()) {
            if matches!(&record.kind, Kind::Compensation { .. }) { clrs += 1; }
        }
    }
    assert!(undone.len() == chain.len());
}

/// The ends of the records from `from` on, and the error or the end after them.
fn walk(dir: &str, from: Lsn, size: u64, until: Lsn, threads: Option<usize>) -> (Vec<(Lsn, u64)>, Option<SqlError>, Lsn) {
    let mut seen = Vec::new();
    let Some(threads) = threads else {
        let mut reader = ok(Reader::with_segment_size(dir, from, size));
        loop {
            match reader.next_view() {
                Ok(Some((end, view))) => seen.push((end, view.xid)),
                Ok(None) => return (seen, None, reader.position()),
                Err(e) => return (seen, Some(e), reader.position()),
            }
        }
    };
    let mut scan = ok(Scan::with(dir, from, size, until, threads, 0));
    loop {
        match scan.next_view() {
            Ok(Some((end, view))) => seen.push((end, view.xid)),
            Ok(None) => return (seen, None, scan.position()),
            Err(e) => return (seen, Some(e), scan.position()),
        }
    }
}

/// `Scan` finds the same records as `Reader`, the same end behind damage, and
/// the same error, with and without threads.
#[test]
fn scan_like_a_reader() {
    let dir = scratch("scan");
    let size = 512 * 1024;
    let wal = ok(Wal::with_segment_size(&dir, size));
    let mut middle = 0;
    for i in 0..12000u64 {
        // One is longer than what is read at first.
        let len = if i == 20 { 300_000 } else { (i * i % 700) as usize };
        let end = ok(wal.append(&logical(i + 1, 0, len)));
        if i == 8000 { middle = end; }
    }
    let end = ok(wal.end_lsn());
    ok(wal.flush_to(end));
    drop(wal);
    let compare = |from: Lsn, some: usize| {
        let expected = walk(&dir, from, size, Lsn::MAX, None);
        assert!(expected.0.len() == some);
        for threads in [0, 1, 2, 5] { assert!(walk(&dir, from, size, Lsn::MAX, Some(threads)) == expected); }
        expected
    };
    assert!(compare(0, 12000).2 == end);
    compare(middle, 3999);
    // Up to a place, which is a boundary or not.
    for threads in [0, 2] {
        for until in [middle, middle - 1] {
            let (seen, error, _) = walk(&dir, 0, size, until, Some(threads));
            assert!(error.is_none() && seen.len() >= 8001 && seen.contains(&(middle, 8001)));
        }
    }
    // A later segment that is too long: an error, but only after the records before.
    let last = segment::path(&dir, end - end % size);
    let whole = ok(fs::read(&last));
    ok(fs::write(&last, vec![0u8; size as usize + 1]));
    let expected = walk(&dir, 0, size, Lsn::MAX, None);
    assert!(expected.1.is_some());
    compare(0, expected.0.len());
    // Damage before it ends the log, and nobody sees that error.
    let damaged = segment::path(&dir, middle - middle % size);
    let mut file = ok(OpenOptions::new().write(true).open(&damaged));
    ok(file.seek(SeekFrom::Start(middle % size + 9)));
    ok(file.write_all(&[0xff; 3]));
    drop(file);
    assert!(compare(0, 8001).1.is_none());
    // So does a segment that is missing.
    ok(fs::write(&last, whole));
    ok(fs::remove_file(segment::path(&dir, size)));
    let expected = walk(&dir, 0, size, Lsn::MAX, None);
    assert!(expected.1.is_none() && expected.2 <= size);
    compare(0, expected.0.len());
}

/// A log that ends before the checkpoint does isn't one to start from.
#[test]
fn checkpoint_missing_from_the_log() {
    let dir = scratch("lost_checkpoint");
    let wal = ok(Wal::open(&dir));
    let at = ok(wal.append(&logical(0, 0, 50)));
    ok(checkpoint(&wal, at, Kind::Checkpoint { redo_lsn: 0, dirty_pages: vec![], active_xids: vec![], next_xid: 5, next_rel: 8 }));
    drop(wal);
    let mut file = ok(OpenOptions::new().write(true).open(segment::path(&dir, 0)));
    ok(file.seek(SeekFrom::Start(30)));
    ok(file.write_all(&[1; 5]));
    drop(file);
    let mut counter = Count(0);
    assert!(recover(&dir, &mut counter).is_err() && counter.0 == 0);
}

struct Count(u64);

impl RecoveryHandler for Count {
    fn redo(&mut self, _: Lsn, _: &View<'_>) -> Result<(), SqlError> {
        self.0 += 1;
        Ok(())
    }

    fn undo(&mut self, _: Lsn, _: &Record) -> Result<(), SqlError> {
        Err(invalid("unexpected undo"))
    }
}

#[test]
fn recovery_time() {
    let dir = scratch("timing");
    let wal = ok(Wal::open(&dir));
    let record = page(0, 0);
    for _ in 0..100000 {
        ok(wal.append(&record));
    }
    ok(wal.flush_to(ok(wal.end_lsn())));
    drop(wal);
    let mut counter = Count(0);
    let report = ok(recover(&dir, &mut counter));
    assert!(counter.0 == 100000 && report.analyzed == 100000);
    println!("100000 records recovered in {} us", report.elapsed.as_micros());
}

/// Segments that were prepared beforehand hold the same log, and what is left
/// of one that wasn't used is never taken for a segment.
#[test]
fn prepared_segments() {
    let dir = scratch("prepared");
    let size = 16u64 << 20;
    let wal = ok(Wal::with_segment_size(&dir, size));
    let has = |name: &str| fs::symlink_metadata(format!("{}/wal/{}", dir, name)).is_ok();
    assert!(!ok(wal.reserve()));
    let record = page(0, 0);
    let mut written = 0u64;
    let mut made = 0;
    while ok(wal.end_lsn()) < 5 * size / 2 {
        for _ in 0..2000 { ok(wal.append(&record)); written += 1; }
        ok(wal.flush_to(ok(wal.end_lsn())));
        // The second one is left to the commits.
        if ok(wal.end_lsn()) / size != 1 { while ok(wal.reserve()) { made += 1; } }
        assert!(made <= 16 || has("0000000001000000"));
    }
    assert!(made > 16 && has("spare.tmp") && !has("spare"));
    // One that was in use when the system stopped may have records in it.
    ok(fs::write(format!("{}/wal/spare", dir), b"junk"));
    drop(wal);
    let mut counter = Count(0);
    let report = ok(recover_with_segment_size(&dir, size, &mut counter));
    assert!(counter.0 == written && report.analyzed == written);
    assert!(!has("spare") && !has("spare.tmp"));
}

/// Two records in one step are the same as one after the other, nothing comes
/// between them, and neither may end a transaction.
#[test]
fn two_in_one_step() {
    let dir = scratch("two");
    let size = 64 * 1024 * 1024;
    let wal = Arc::new(ok(Wal::with_segment_size(&dir, size)));
    let (first, second) = (logical(5, 0, 33), page(0, 0));
    let whole = ok(first.encode()).len() as u64;
    let start = ok(wal.end_lsn());
    let (a, b, c) = ok(wal.append_two(&first, &second));
    assert!(a == start && b == start + whole && c == b + ok(second.encode()).len() as u64);
    assert!(ok(wal.end_lsn()) == c);
    for kind in [Kind::Commit, Kind::CommitAt(1), Kind::Abort] {
        let end = Record::new(5, 0, kind);
        assert!(wal.append_two(&end, &second).is_err() && wal.append_two(&first, &end).is_err());
    }
    assert!(ok(wal.end_lsn()) == c);
    let mut threads = Vec::new();
    for i in 1..=4u64 {
        let shared = Arc::clone(&wal);
        threads.push(ok(std::thread::Builder::new().spawn(move || {
            for j in 0..300u64 {
                let long = if j % 100 == 7 { 700_000 } else { j as usize };
                let mark = Record::new(0, i * 1000 + j, Kind::PageRedo { rel: 1, page_no: 1, payload: vec![4; 9] });
                let (_, _, end) = ok(shared.append_two(&logical(i, i * 1000 + j, long), &mark));
                // The buffer that was written is used again.
                if j % 10 == 0 { ok(shared.flush_to(end)); }
            }
        })));
    }
    for t in threads { assert!(t.join().is_ok()); }
    ok(wal.flush_to(ok(wal.end_lsn())));
    let mut reader = ok(Reader::with_segment_size(&dir, c, size));
    let mut pairs = 0;
    while let Some((_, one)) = ok(reader.next_record()) {
        let Some((_, two)) = ok(reader.next_record()) else { panic!("a record without the other") };
        assert!(matches!(one.kind, Kind::Logical { .. }) && matches!(two.kind, Kind::PageRedo { .. }));
        assert!(one.prev_lsn == two.prev_lsn && one.xid == one.prev_lsn / 1000);
        pairs += 1;
    }
    assert!(pairs == 1200);
}
