//! Open the checkpoint's files while quiescent. Unlink cannot revoke an
//! open descriptor. Concurrent writes are covered by first-change images
//! and redo through a second, quiescent end sampled after the last read.
use super::*;
use transport::*;

pub struct Snapshot {
    pub(super) files: Vec<(u32, File, u64)>,
    pub(super) start: u64,
    pub(super) history: History,
    /// The features that data before `start` may use. The log from there on
    /// says itself what it adds.
    pub(super) needed: u64,
}

impl Node {
    pub fn snapshot(&self, store: &Store, pid: u32) -> Result<Snapshot, SqlError> {
        if !self.standby() {
            store.checkpoint()?;
            self.publish(store)?;
        }
        let start = {
            // `tidy` leaves the log from here on, once it is registered. The
            // log's end from before the checkpoint could be another place: a
            // session may log a needed feature without the installer lease.
            let mut s = self.lock()?;
            let at = store.restarts_at();
            s.backups.insert(pid, at);
            at
        };
        let needed = store.needed();
        let mut files = Vec::new();
        for entry in fs::read_dir(format!("{}/base", self.dir)).map_err(io)? {
            let item = entry.map_err(io)?;
            let name = item.file_name().into_string().map_err(|_| invalid())?;
            if let Ok(rel) = name.parse::<u32>() {
                if rel.to_string() != name { continue; }
                let f = File::open(item.path()).map_err(io)?;
                let len = f.metadata().map_err(io)?.len();
                files.push((rel, f, len));
            }
        }
        Ok(Snapshot { files, start, history: self.lock()?.meta.history.clone(), needed })
    }
}

pub(super) fn send_backup(host: &dyn Host, node: &Node, pid: u32, sock: &mut TcpStream) -> Result<(), SqlError> {
    let snapshot = host.snapshot(pid)?;
    send(sock, b'H', &[0,0,0])?;
    let mut header = vec![b'B'];
    header.extend_from_slice(&snapshot.start.to_be_bytes());
    header.extend_from_slice(&snapshot.history.id.to_be_bytes());
    header.extend_from_slice(snapshot.history.text(snapshot.history.timeline())?.as_bytes());
    send(sock, b'd', &header)?;
    for (rel, mut file, mut left) in snapshot.files {
        let mut info = vec![b'f'];
        info.extend_from_slice(&rel.to_be_bytes());
        info.extend_from_slice(&left.to_be_bytes());
        send(sock, b'd', &info)?;
        while left > 0 {
            let n = left.min(CHUNK as u64) as usize;
            let mut buf = vec![0; n];
            file.read_exact(&mut buf).map_err(io)?;
            send(sock, b'd', &buf)?;
            left = left.saturating_sub(n as u64);
        }
    }
    let (stop, commit) = host.stop_backup()?;
    let mut trailer = vec![b'e'];
    trailer.extend_from_slice(&stop.to_be_bytes());
    trailer.extend_from_slice(&commit.unwrap_or(u64::MAX).to_be_bytes());
    // A build without features refuses the longer message, as it has to.
    if snapshot.needed != 0 { trailer.extend_from_slice(&snapshot.needed.to_be_bytes()); }
    send(sock, b'd', &trailer)?;
    let mut pos = snapshot.start;
    while pos < stop { pos = data(sock, &node.dir, pos, stop)?; }
    send(sock, b'c', &[])?;
    send(sock, b'C', b"BASE_BACKUP\0")
}

fn packet(sock: &mut TcpStream, limit: usize) -> Result<Vec<u8>, SqlError> {
    let (tag, body) = frame(sock, limit)?;
    if tag != b'd' { return Err(bad()); }
    Ok(body)
}

/// Only numeric OIDs and LSN-derived segment names become local paths.
/// Publish control last so a truncated transfer cannot boot.
pub fn basebackup(address: &str, dir: &str) -> Result<(), SqlError> {
    let mut sock = connect(address)?;
    sock.set_read_timeout(Some(Duration::from_secs(60))).map_err(io)?;
    fs::create_dir_all(dir).map_err(io)?;
    if fs::read_dir(dir).map_err(io)?.next().is_some() { return Err(error("backup target must be empty")); }
    fs::create_dir(format!("{}/base", dir)).map_err(io)?;
    fs::create_dir(format!("{}/wal", dir)).map_err(io)?;
    query(&mut sock, "BASE_BACKUP")?;
    if frame(&mut sock, 3)? != (b'H', vec![0,0,0]) { return Err(bad()); }
    let bytes = packet(&mut sock, 1048576)?;
    let mut body = bytes.as_slice();
    if take(&mut body, 1)? != b"B" { return Err(bad()); }
    let start = long(&mut body)?;
    let id = long(&mut body)?;
    let history = History::parse(id, utf8(body)?)?;
    let (stop, commit_time, needed) = loop {
        let bytes = packet(&mut sock, 25)?;
        let mut body = bytes.as_slice();
        let kind = take(&mut body, 1)?;
        if kind == b"e" && matches!(body.len(), 16 | 24) {
            let stop = long(&mut body)?;
            let commit = long(&mut body)?;
            let needed = if body.is_empty() { 0 } else { long(&mut body)? };
            wal::supported(needed)?;
            break (stop, if commit == u64::MAX { None } else { Some(commit) }, needed);
        }
        if kind == b"e" && body.len() == 8 { break (long(&mut body)?, None, 0); }
        if kind != b"f" || body.len() != 12 { return Err(bad()); }
        let rel = word(&mut body)?;
        let mut left = long(&mut body)?;
        if (rel != 1 && rel < 16384) || left % 8192 != 0 || left > (1u64 << 45) { return Err(bad()); }
        let mut f = OpenOptions::new().write(true).create_new(true).open(format!("{}/base/{}", dir, rel)).map_err(io)?;
        while left > 0 {
            let bytes = packet(&mut sock, CHUNK)?;
            if bytes.is_empty() { return Err(bad()); }
            left = left.checked_sub(bytes.len() as u64).ok_or_else(bad)?;
            f.write_all(&bytes).map_err(io)?;
        }
        f.sync_all().map_err(io)?;
    };
    if stop <= start { return Err(bad()); }
    let mut at = start;
    while at < stop {
        let mut f = OpenOptions::new().write(true).create_new(true).open(segment(dir, at)).map_err(io)?;
        f.set_len(wal::DEFAULT_SEGMENT_SIZE).map_err(io)?;
        f.seek(SeekFrom::Start(at % wal::DEFAULT_SEGMENT_SIZE)).map_err(io)?;
        loop {
            let bytes = packet(&mut sock, CHUNK + 25)?;
            let mut body = bytes.as_slice();
            if take(&mut body, 1)? != b"w" || long(&mut body)? != at || long(&mut body)? != stop { return Err(bad()); }
            long(&mut body)?;
            if body.len() != chunk(at, stop) { return Err(bad()); }
            f.write_all(body).map_err(io)?;
            at = at.checked_add(body.len() as u64).ok_or_else(bad)?;
            if at == stop || at % wal::DEFAULT_SEGMENT_SIZE == 0 { break; }
        }
        f.sync_all().map_err(io)?;
    }
    if frame(&mut sock, 0)?.0 != b'c' || frame(&mut sock, 64)?.0 != b'C' ||
        frame(&mut sock, 1)?.0 != b'Z' { return Err(bad()); }
    let mut scan = wal::Reader::open(dir, start)?;
    while scan.position() < stop { scan.next_record()?.ok_or_else(invalid)?; }
    if scan.position() != stop { return Err(invalid()); }
    for sub in ["base", "wal"] {
        File::open(format!("{}/{}", dir, sub)).and_then(|d| d.sync_all()).map_err(io)?;
    }
    Meta { history, received: Some(stop), slots: BTreeMap::new(), timestamp: 0 }.write(dir)?;
    wal::Control { needed, ..wal::Control::at(start, start, commit_time) }.write(dir)?;
    println!("base backup checkpoint/start={} stop={}", lsn(start), lsn(stop));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use store::Feature;

    struct Nobody;

    impl Sessions for Nobody {
        fn list(&self) -> Vec<Activity> { Vec::new() }
        fn lock_tables(&self) -> Vec<(u32, std::sync::Arc<store::locks::Manager>)> { Vec::new() }
        fn signal(&self, _: u32, _: bool, _: u64, _: &dyn Fn(u32, bool) -> bool) -> Result<bool, SqlError> { Ok(false) }
        fn running(&self, _: u32, _: &str) {}
        fn reload(&self) -> bool { false }
        fn loaded(&self) -> Option<i64> { None }
        fn access_rules(&self) -> Option<String> { None }
    }

    struct Bench {
        node: Node,
        store: Store,
        rel: u32,
    }

    impl Bench {
        fn add(&self) {
            let mut tx = self.store.begin().unwrap();
            tx.insert(self.rel, &[Value::Int4(1)]).unwrap();
            tx.commit().unwrap();
        }
    }

    impl Host for Bench {
        fn offer(&self) -> Result<(), SqlError> { Ok(()) }
        fn snapshot(&self, pid: u32) -> Result<Snapshot, SqlError> { self.node.snapshot(&self.store, pid) }
        /// The feature gets set while the files are being copied.
        fn stop_backup(&self) -> Result<(u64, Option<u64>), SqlError> {
            self.store.need(Feature::TimeKeys)?;
            self.add();
            Ok((self.node.publish(&self.store)?, self.store.consistent()?.0))
        }
        fn install(&self, _: &History, _: &mut Range, _: bool) -> Result<(), SqlError> { Err(bad()) }
    }

    /// A copy made while a feature gets set finds that in its log. One made
    /// later has it in its control file.
    #[test]
    fn copies_have_the_features() {
        let root = std::env::var("TEST_TMPDIR").unwrap();
        let dir = format!("{}/copied", root);
        let (node, store) = Node::open(&dir, store::Options::default(), false, 0, None, None, std::sync::Arc::new(Nobody)).unwrap();
        let mut tx = store.begin().unwrap();
        let rel = tx.create_relation().unwrap();
        tx.catalog_put(rel, b"table").unwrap();
        tx.commit().unwrap();
        let bench = Bench { node, store, rel };
        bench.add();
        let door = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = door.local_addr().unwrap().to_string();
        std::thread::scope(|scope| {
            scope.spawn(|| for pid in 1..=2 {
                let mut sock = TcpStream::new(door.accept().unwrap().0);
                let mut head = [0; 4];
                sock.read_exact(&mut head).unwrap();
                sock.read_exact(&mut vec![0; u32::from_be_bytes(head) as usize - 4]).unwrap();
                let mut out = Vec::new();
                wire::put_authentication_ok(&mut out);
                wire::put_ready_for_query(&mut out, b'I');
                sock.write_all(&out).unwrap();
                let (tag, _) = frame(&mut sock, 64).unwrap();
                assert!(tag == b'Q');
                send_backup(&bench, &bench.node, pid, &mut sock).unwrap();
                send(&mut sock, b'Z', b"I").unwrap();
            });
            for (copy, before) in [(1, 0), (2, 4)] {
                let to = format!("{}/copy{}", root, copy);
                basebackup(&address, &to).unwrap();
                assert!(wal::Control::read(&to).unwrap().unwrap().needed == before);
                let received = Meta::read(&to).unwrap().received;
                assert!(received.is_some());
                let opened = Store::open_managed(&to, store::Options::default(), || Ok(received)).unwrap();
                assert!(opened.needed() == 4 && wal::Control::read(&to).unwrap().unwrap().needed == 4);
                let tx = opened.begin().unwrap();
                assert!(tx.scan(rel).unwrap().len() == 1 + copy);
            }
        });
    }
}
