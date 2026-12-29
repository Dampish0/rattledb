//! The rules of docs/mvcc.md, "Locks go before the sync", with a sync that is
//! held back or fails. The sessions speak the protocol over sockets.
use crate::activity::Registry;
use crate::spaces::Shared;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use types::SqlError;

#[derive(Clone, Copy, PartialEq)]
enum Sync { Runs, Held, Broken }

/// Stands before each sync of the log.
pub(super) struct Hold { state: Mutex<(Sync, usize)>, changed: Condvar }

impl Default for Hold {
    fn default() -> Hold { Hold { state: Mutex::new((Sync::Runs, 0)), changed: Condvar::new() } }
}

impl Hold {
    pub(super) fn pass(&self) -> Result<(), SqlError> {
        let mut state = ok(self.state.lock());
        state.1 += 1;
        self.changed.notify_all();
        while state.0 == Sync::Held { state = ok(self.changed.wait(state)); }
        state.1 -= 1;
        if state.0 == Sync::Broken { return Err(SqlError::new("58030", "the disk is gone".to_string())); }
        Ok(())
    }

    fn set(&self, to: Sync) {
        ok(self.state.lock()).0 = to;
        self.changed.notify_all();
    }

    /// Until so many sessions wait for the disk.
    fn waiting(&self, n: usize) {
        let mut state = ok(self.state.lock());
        for _ in 0..200 {
            if state.1 == n { return; }
            state = ok(self.changed.wait_timeout(state, Duration::from_millis(100))).0;
        }
        panic!("{} sessions wait for the disk, not {}", state.1, n);
    }
}

fn ok<T, E: std::fmt::Debug>(r: Result<T, E>) -> T {
    match r {
        Ok(v) => v,
        Err(e) => panic!("test failed: {:?}", e),
    }
}

struct Rig { shared: Arc<Shared>, registry: Arc<Registry>, next: AtomicU32 }

impl Rig {
    fn new(name: &str) -> Rig {
        let dir = format!("{}/{}", ok(std::env::var("TEST_TMPDIR")), name);
        let registry = Arc::new(Registry::default());
        let (node, store) = ok(repl::Node::open(&dir, store::Options::default(), false, 0, None, None, registry.clone()));
        let node = Arc::new(node);
        let mut engine = ok(engine::Engine::with_logins(store, Some(node.clone()), Default::default()));
        engine.session_stack();
        ok(node.publish(ok(engine.store())));
        let shared = Arc::new(ok(Shared::new(engine, &dir, node, None, registry.clone())));
        let rig = Rig { shared, registry, next: AtomicU32::new(100) };
        let mut s = rig.session();
        s.ask("create table hot(k int primary key, v int); insert into hot values (1,10),(2,20),(3,30)");
        s.ask("create table child(k int references hot(k))");
        // From here on there is an image, which plain commits go on from.
        s.ask("update hot set v=v where k=3");
        assert!(s.ask("select v from hot order by k") == ["10", "20", "30", "SELECT 3"]);
        rig
    }

    /// The database has outgrown the memory for images and gets none again.
    fn outgrown(name: &str) -> Rig {
        let rig = Rig::new(name);
        rig.outgrow();
        rig
    }

    fn space(&self) -> Arc<crate::spaces::Space> {
        let role = ok(self.shared.admission("rattledb", "rattledb"));
        let Some(oid) = role.database.as_ref().map(|d| d.oid) else { panic!("no database"); };
        let Some(space) = self.shared.space(oid) else { panic!("no database"); };
        space
    }

    /// Whether the database has an image, or gets one.
    fn has_image(&self) -> bool { let space = self.space(); let root = space.lock(); !root.is_vacant() }

    fn outgrow(&self) {
        let space = self.space();
        let mut root = space.lock();
        root.image = None;
        root.retry = u64::MAX;
        root.aground = u64::MAX;
        space.locks.publish(None);
    }

    fn session(&self) -> Session {
        let listener = ok(TcpListener::bind("127.0.0.1:0"));
        let client = ok(TcpStream::connect(ok(listener.local_addr())));
        let (raw, _) = ok(listener.accept());
        ok(raw.set_nodelay(true));
        let (shared, registry) = (self.shared.clone(), self.registry.clone());
        let pid = self.next.fetch_add(1, Ordering::Relaxed);
        ok(std::thread::Builder::new().stack_size(engine::SESSION_STACK).spawn(move || {
            let role = ok(shared.admission("rattledb", "rattledb"));
            let Some(space) = role.database.as_ref().and_then(|d| shared.space(d.oid)) else { panic!("no database"); };
            let mut settings = engine::Settings::new("early");
            ok(role.configure(&mut settings, "rattledb"));
            settings.describe_server("max_prepared_transactions", "5");
            settings.begin(false);
            settings.leave();
            let mut stream = Arc::new(tls::Stream::new(raw));
            let _ = crate::protocol::messages(&mut stream, &shared, space, Arc::new(AtomicBool::new(false)), role.admin, settings,
                "rattledb", pid, &registry, Arc::new(AtomicBool::new(false)));
        }));
        Session { client }
    }

    fn hold(&self) { self.shared.hold.set(Sync::Held); }
    fn waiting(&self, n: usize) { self.shared.hold.waiting(n); }
    fn run(&self) { self.shared.hold.set(Sync::Runs); }
    fn fail(&self) { self.shared.hold.set(Sync::Broken); }
}

struct Session { client: TcpStream }

impl Session {
    fn send(&mut self, sql: &str) {
        let mut out = vec![b'Q'];
        out.extend_from_slice(&(sql.len() as u32 + 5).to_be_bytes());
        out.extend_from_slice(sql.as_bytes());
        out.push(0);
        ok(self.client.write_all(&out));
    }

    /// One message: rows as their text, tags, "E" with its code, "A" with its payload.
    fn message(&mut self) -> (u8, String) {
        ok(self.client.set_read_timeout(Some(Duration::from_secs(20))));
        let mut head = [0u8; 5];
        ok(self.client.read_exact(&mut head));
        let mut body = vec![0u8; u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize - 4];
        ok(self.client.read_exact(&mut body));
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
        let said = match head[0] {
            b'D' => {
                let (mut at, mut row) = (2, Vec::new());
                while at < body.len() {
                    let n = i32::from_be_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]).max(0) as usize;
                    at += 4;
                    row.push(text(&body[at..at + n]));
                    at += n;
                }
                row.join(",")
            }
            b'C' => text(&body[..body.len() - 1]),
            b'E' => match body.split(|b| *b == 0).find(|field| field.first() == Some(&b'C')) {
                Some(field) => format!("E {}", text(&field[1..])),
                None => "E".to_string(),
            },
            b'A' => format!("A {}", text(&body[4..]).split('\0').nth(1).unwrap_or("")),
            _ => String::new(),
        };
        (head[0], said)
    }

    fn answer(&mut self) -> Vec<String> {
        let mut all = Vec::new();
        loop {
            match self.message() {
                (b'Z', _) => return all,
                (b'D' | b'C' | b'E' | b'A', said) => all.push(said),
                _ => {}
            }
        }
    }

    fn ask(&mut self, sql: &str) -> Vec<String> { self.send(sql); self.answer() }

    /// Whether the client has heard nothing.
    fn silent(&mut self) -> bool {
        ok(self.client.set_read_timeout(Some(Duration::from_millis(60))));
        self.client.peek(&mut [0u8; 1]).is_err()
    }
}

const ADD: &str = "update hot set v=v+1 where k=1 returning v";
const ALL: &str = "select v from hot order by k";

/// Who follows the first writer builds on it, but hears of it only after the
/// sync. Who takes no lock sees the old state and doesn't wait.
#[test]
fn followers_wait_and_readers_do_not() {
    let rig = Rig::new("early-follow");
    let (mut a, mut b, mut c, mut r) = (rig.session(), rig.session(), rig.session(), rig.session());
    rig.hold();
    a.send(ADD);
    rig.waiting(1);
    b.send(ADD);
    rig.waiting(2);
    c.send(ADD);
    rig.waiting(3);
    assert!(a.silent() && b.silent() && c.silent());
    assert!(r.ask(ALL) == ["10", "20", "30", "SELECT 3"]);
    assert!(r.ask("begin isolation level repeatable read; select v from hot where k=1") == ["BEGIN", "10", "SELECT 1"]);
    rig.run();
    assert!(a.answer() == ["11", "UPDATE 1"]);
    assert!(b.answer() == ["12", "UPDATE 1"]);
    assert!(c.answer() == ["13", "UPDATE 1"]);
    assert!(r.ask("select v from hot where k=1; commit") == ["10", "SELECT 1", "COMMIT"]);
    assert!(r.ask(ALL) == ["13", "20", "30", "SELECT 3"]);
}

/// Every end that rests on the first commit waits, though nothing is written.
#[test]
fn every_final_answer_waits() {
    let rig = Rig::new("early-final");
    let cases: [(&str, &str, &[&str]); 9] = [
        ("update hot set v=v+1 where k=1", "update hot set v=0 where k=1 and v=-1", &["UPDATE 0"]),
        ("update hot set v=100 where k=1", "select v from hot where k=1 for update", &["100", "SELECT 1"]),
        ("update hot set v=101 where k=1", "select v from hot where k=1 for update skip locked", &["101", "SELECT 1"]),
        ("update hot set v=102 where k=1", "select v from hot where k=1 for no key update nowait", &["102", "SELECT 1"]),
        ("insert into hot values (4,40)", "insert into hot values (4,41) on conflict do nothing", &["INSERT 0 0"]),
        ("insert into hot values (5,50)", "insert into hot values (5,51)", &["E 23505"]),
        ("insert into hot values (6,60)", "insert into child values (6)", &["INSERT 0 1"]),
        ("delete from hot where k=3", "insert into hot values (3,31) returning v", &["31", "INSERT 0 1"]),
        ("delete from hot where k=2", "insert into child values (2)", &["E 23503"]),
    ];
    let (mut a, mut b) = (rig.session(), rig.session());
    for (first, second, expected) in cases {
        rig.hold();
        a.send(first);
        rig.waiting(1);
        b.send(second);
        rig.waiting(2);
        assert!(b.silent(), "{}", second);
        rig.run();
        a.answer();
        let heard = b.answer();
        assert!(heard == expected, "{}: {:?}", second, heard);
    }
}

/// So do the ends that aren't a COMMIT, and what leaves the server or the
/// transaction before one.
#[test]
fn other_ways_out_wait() {
    let rig = Rig::new("early-ways");
    let (mut a, mut b) = (rig.session(), rig.session());
    a.ask("create table span(r int4range, exclude using gist (r with &&))");
    a.ask("create table late(k int unique deferrable initially deferred)");
    a.ask("create procedure looks() language plpgsql as $$ begin perform v from hot where k=1 for update; commit; end $$");
    a.ask("update hot set v=v where k=3");
    let see = "begin; select v from hot where k=1 for update";
    let cases: [(&str, &str, &str, &[&str], &str); 6] = [
        ("insert into span values ('[1,5)')", "", "insert into span values ('[3,8)')", &["E 23P01"], ""),
        ("insert into late values (1)", "begin; insert into late values (1)", "commit", &["E 23505"], ""),
        (ADD, "", "call looks()", &["CALL"], ""),
        (ADD, "", "do $$ begin perform v from hot where k=1 for update; commit; end $$", &["DO"], ""),
        (ADD, see, "prepare transaction 'seen'", &["PREPARE TRANSACTION"], "commit prepared 'seen'"),
        (ADD, "", "copy (update hot set v=v where k=1 returning k) to stdout", &["COPY 1"], ""),
    ];
    for (first, before, second, expected, after) in cases {
        rig.hold();
        a.send(first);
        rig.waiting(1);
        if !before.is_empty() { b.ask(before); }
        b.send(second);
        rig.waiting(2);
        assert!(b.silent(), "{}", second);
        rig.run();
        a.answer();
        let heard = b.answer();
        assert!(heard == expected, "{}: {:?}", second, heard);
        if !after.is_empty() { b.ask(after); }
    }
}

/// Whoever takes over the snapshot of such a transaction keeps it, so it is on
/// disk by then.
#[test]
fn a_snapshot_is_handed_on_after_the_sync() {
    let rig = Rig::new("early-export");
    let (mut a, mut b, mut c) = (rig.session(), rig.session(), rig.session());
    rig.hold();
    a.send(ADD);
    rig.waiting(1);
    b.ask("begin; select v from hot where k=1 for update");
    let id = b.ask("select pg_export_snapshot()");
    assert!(id.len() == 2, "{:?}", id);
    c.send(&format!("begin isolation level repeatable read; set transaction snapshot '{}'; select v from hot where k=1", id[0]));
    rig.waiting(2);
    assert!(c.silent());
    rig.run();
    a.answer();
    assert!(c.answer() == ["BEGIN", "SET", "11", "SELECT 1"]);
    assert!(b.ask("commit") == ["COMMIT"] && c.ask("commit") == ["COMMIT"]);
}

/// Inside a block the rows come at once. Its end waits, whichever it is, and
/// its later statements never go back behind what it has seen.
#[test]
fn a_block_goes_on_and_its_end_waits() {
    let rig = Rig::new("early-block");
    let (mut a, mut b, mut r) = (rig.session(), rig.session(), rig.session());
    for (end, tag) in [("commit", "COMMIT"), ("rollback", "ROLLBACK")] {
        a.ask("update hot set v=10*k");
        rig.hold();
        a.send("update hot set v=v+1");
        rig.waiting(1);
        assert!(b.ask("begin; select v from hot where k=1 for update") == ["BEGIN", "11", "SELECT 1"]);
        // Another row of the same commit, and without a lock.
        assert!(b.ask(ALL) == ["11", "21", "31", "SELECT 3"]);
        let seen = "select bool_and(pg_visible_in_snapshot(xmin::text::xid8, pg_current_snapshot())) from hot";
        assert!(b.ask(seen) == ["t", "SELECT 1"]);
        assert!(r.ask(ALL) == ["10", "20", "30", "SELECT 3"]);
        assert!(r.ask(seen) == ["t", "SELECT 1"]);
        b.send(end);
        rig.waiting(2);
        assert!(b.silent());
        rig.run();
        a.answer();
        assert!(b.answer() == [tag]);
    }
}

/// An update by key, which goes a short way once it has run, waits for the row
/// and builds on what the other transaction made of it.
#[test]
fn short_updates_take_the_newer_row() {
    let rig = Rig::new("early-short");
    let (mut a, mut b) = (rig.session(), rig.session());
    for s in [&mut a, &mut b] {
        s.ask("create temp table mine(i int)");
        s.ask("drop table mine");
        s.ask("prepare add(int) as update hot set v=v+$1 where k=1; prepare see as select v from hot where k=1");
        for _ in 0..3 { assert!(s.ask("begin; execute add(0); execute see; commit") == ["BEGIN", "UPDATE 1", "10", "SELECT 1", "COMMIT"]); }
    }
    assert!(a.ask("begin; execute add(5); execute see") == ["BEGIN", "UPDATE 1", "15", "SELECT 1"]);
    b.send("begin; execute add(100); execute see; commit");
    assert!(b.silent());
    assert!(a.ask("execute add(1); commit") == ["UPDATE 1", "COMMIT"]);
    assert!(b.answer() == ["BEGIN", "UPDATE 1", "116", "SELECT 1", "COMMIT"]);
    // A row that is gone, or has another key now, isn't updated.
    for change in ["update hot set k=9 where k=1", "delete from hot where k=1"] {
        assert!(a.ask(&format!("begin; {}", change)) == ["BEGIN", if change.starts_with("update") { "UPDATE 1" } else { "DELETE 1" }]);
        b.send("begin; execute add(100); execute see; commit");
        assert!(b.silent());
        a.ask("commit");
        assert!(b.answer() == ["BEGIN", "UPDATE 0", "SELECT 0", "COMMIT"]);
        a.ask("insert into hot values (1,10)");
    }
    // An older snapshot can't go on, and a wait has its limit.
    b.ask("begin isolation level repeatable read; select v from hot where k=2");
    a.ask("execute add(1)");
    assert!(b.ask("execute add(1)") == ["E 40001"]);
    b.ask("rollback");
    a.ask("begin; execute add(1)");
    assert!(b.ask("begin; set local lock_timeout='20ms'; execute add(1)") == ["BEGIN", "SET", "E 55P03"]);
    assert!(b.ask("rollback; begin; set local statement_timeout='20ms'; execute add(1)") == ["ROLLBACK", "BEGIN", "SET", "E 57014"]);
    b.ask("rollback");
    assert!(a.ask("rollback; execute see") == ["ROLLBACK", "11", "SELECT 1"]);
}

/// A snapshot that is kept gets 40001. Where that ends the transaction it waits
/// for the commit that caused it. Behind a savepoint the ROLLBACK does.
#[test]
fn kept_snapshots_conflict() {
    let rig = Rig::new("early-kept");
    let (mut a, mut b) = (rig.session(), rig.session());
    for level in ["repeatable read", "serializable"] {
        let begin = format!("begin isolation level {}; select v from hot", level);
        b.ask(&begin);
        rig.hold();
        a.send(ADD);
        rig.waiting(1);
        b.send(ADD);
        rig.waiting(2);
        assert!(b.silent());
        rig.run();
        a.answer();
        assert!(b.answer() == ["E 40001"]);
        assert!(b.ask("rollback") == ["ROLLBACK"]);
        b.ask(&begin);
        b.ask("savepoint x");
        rig.hold();
        a.send(ADD);
        rig.waiting(1);
        assert!(b.ask(ADD) == ["E 40001"]);
        assert!(b.ask("rollback to x") == ["ROLLBACK"]);
        b.send("rollback");
        rig.waiting(2);
        assert!(b.silent());
        rig.run();
        a.answer();
        assert!(b.answer() == ["ROLLBACK"]);
    }
}

/// Listeners can't take back what they hear.
#[test]
fn notifications_wait() {
    let rig = Rig::new("early-notify");
    let (mut a, mut b, mut l) = (rig.session(), rig.session(), rig.session());
    l.ask("listen news");
    rig.hold();
    a.send(ADD);
    rig.waiting(1);
    b.ask("begin; select v from hot where k=1 for update; notify news, 'seen'");
    b.send("commit");
    rig.waiting(2);
    assert!(l.silent() && b.silent());
    rig.run();
    a.answer();
    assert!(b.answer() == ["COMMIT"]);
    assert!(l.message() == (b'A', "A seen".to_string()));
}

/// A transaction that locks a table against writers, or changes definitions,
/// keeps its locks until it is on disk.
#[test]
fn strong_locks_stay() {
    let rig = Rig::new("early-strong");
    let (mut a, mut b) = (rig.session(), rig.session());
    a.ask("begin; lock table hot in share row exclusive mode; update hot set v=v+1 where k=1");
    rig.hold();
    a.send("commit");
    rig.waiting(1);
    assert!(b.ask("set lock_timeout='50ms'; update hot set v=v+1 where k=1") == ["SET", "E 55P03"]);
    rig.run();
    assert!(a.answer() == ["COMMIT"]);
}

/// Nobody hears of success, neither the writer nor who came after it, and the
/// database takes nothing more.
#[test]
fn a_failed_sync_tells_nobody_of_success() {
    let rig = Rig::new("early-broken");
    let (mut a, mut b, mut c, mut d, mut r) = (rig.session(), rig.session(), rig.session(), rig.session(), rig.session());
    rig.hold();
    a.send(ADD);
    rig.waiting(1);
    b.send(ADD);
    rig.waiting(2);
    c.send("update hot set v=0 where k=1 and v=-1");
    rig.waiting(3);
    assert!(d.ask("begin; select v from hot where k=1 for update") == ["BEGIN", "12", "SELECT 1"]);
    d.send("commit");
    rig.waiting(4);
    rig.fail();
    for s in [&mut a, &mut b, &mut c, &mut d] {
        // Rows may come before the error, as in PostgreSQL, but no tag.
        let heard = s.answer();
        assert!(heard.last().map_or(false, |last| last.starts_with("E ")), "{:?}", heard);
        assert!(!heard.iter().any(|said| said.starts_with("UPDATE") || said.starts_with("COMMIT")), "{:?}", heard);
    }
    let after = r.ask(ADD);
    assert!(after.len() == 1 && after[0].starts_with("E "), "{:?}", after);
}

/// Without an image, those who come after a commit that waits for the disk go
/// on from it, whether they write or read, and hear of it only after the sync.
#[test]
fn without_an_image_nobody_waits_with_the_lease() {
    let rig = Rig::outgrown("early-bare");
    let (mut a, mut b, mut c, mut r) = (rig.session(), rig.session(), rig.session(), rig.session());
    rig.hold();
    a.send(ADD);
    rig.waiting(1);
    b.send(ADD);
    rig.waiting(2);
    r.send(ALL);
    rig.waiting(3);
    c.send("begin; update hot set v=v+1 where k=1; update hot set v=v+1 where k=2; commit");
    rig.waiting(4);
    assert!(a.silent() && b.silent() && r.silent());
    // What reads no row has nothing to wait for.
    assert!(rig.session().ask("select 1") == ["1", "SELECT 1"]);
    rig.run();
    assert!(a.answer() == ["11", "UPDATE 1"]);
    assert!(b.answer() == ["12", "UPDATE 1"]);
    assert!(r.answer() == ["12", "20", "30", "SELECT 3"]);
    assert!(c.answer() == ["BEGIN", "UPDATE 1", "UPDATE 1", "COMMIT"]);
    assert!(r.ask(ALL) == ["13", "21", "30", "SELECT 3"]);
}

/// A database whose snapshot has gone gets one with the next statement, also
/// with one that finds it lost, and then nobody waits for an open transaction.
#[test]
fn whoever_needs_rows_makes_a_snapshot() {
    let rig = Rig::outgrown("early-revived");
    let (mut a, mut b) = (rig.session(), rig.session());
    for begin in ["begin; insert into hot values (4,40)", "begin; select v from hot where k=1"] {
        rig.outgrow();
        rig.space().lock().aground = 0;
        // What reads no row needs none.
        assert!(b.ask("select 1") == ["1", "SELECT 1"]);
        assert!(!rig.has_image());
        a.ask(begin);
        assert!(rig.has_image());
        assert!(b.ask(ALL) == ["10", "20", "30", "SELECT 3"]);
        assert!(b.ask("update hot set v=v where k=2") == ["UPDATE 1"]);
        a.ask("rollback");
    }
    // Not while somebody has locks that go by the old numbers of the rows.
    a.ask("begin; update hot set v=v where k=3");
    rig.outgrow();
    rig.space().lock().aground = 0;
    b.send("set statement_timeout='200ms'; select count(*) from hot");
    assert!(b.answer() == ["SET", "E 57014"]);
    assert!(!rig.has_image());
}

/// Whatever the end is, it waits for the commit that it rests on.
#[test]
fn without_an_image_every_final_answer_waits() {
    let rig = Rig::outgrown("early-bare-final");
    let cases: [(&str, &str, &str, &[&str]); 13] = [
        ("update hot set v=100 where k=1", "", "select v from hot where k=1", &["100", "SELECT 1"]),
        ("update hot set v=101 where k=1", "", "update hot set v=0 where k=1 and v=-1", &["UPDATE 0"]),
        ("update hot set v=102 where k=1", "", "select 1/(v-102) from hot where k=1", &["E 22012"]),
        ("insert into hot values (4,40)", "", "insert into hot values (4,41) on conflict do nothing", &["INSERT 0 0"]),
        ("insert into hot values (5,50)", "", "insert into hot values (5,51)", &["E 23505"]),
        ("delete from hot where k=3", "", "insert into child values (3)", &["E 23503"]),
        ("update hot set v=103 where k=1", "", "copy (select v from hot where k=1) to stdout", &["COPY 1"]),
        ("update hot set v=104 where k=1", "begin; select v from hot where k=1", "commit", &["COMMIT"]),
        ("update hot set v=105 where k=1", "begin; select v from hot where k=1", "rollback", &["ROLLBACK"]),
        ("update hot set v=106 where k=1", "begin; update hot set v=0 where k=1", "rollback", &["ROLLBACK"]),
        ("update hot set v=107 where k=1", "begin isolation level repeatable read; select v from hot where k=1", "commit", &["COMMIT"]),
        ("update hot set v=108 where k=1", "begin; select v from hot where k=1", "prepare transaction 'seen'", &["PREPARE TRANSACTION"]),
        ("update hot set v=109 where k=1", "", "begin isolation level serializable; select v from hot where k=1; commit",
            &["BEGIN", "109", "SELECT 1", "COMMIT"]),
    ];
    let (mut a, mut b) = (rig.session(), rig.session());
    for (first, before, second, expected) in cases {
        rig.hold();
        a.send(first);
        rig.waiting(1);
        if !before.is_empty() { b.ask(before); }
        b.send(second);
        rig.waiting(2);
        assert!(b.silent(), "{}", second);
        rig.run();
        a.answer();
        let heard = b.answer();
        assert!(heard == expected, "{}: {:?}", second, heard);
    }
    assert!(b.ask("rollback prepared 'seen'") == ["ROLLBACK PREPARED"]);
}

/// A snapshot that is kept is lost with the next commit and not with the sync
/// of one that it has. The error waits as well.
#[test]
fn without_an_image_a_kept_snapshot_outlives_the_sync() {
    let rig = Rig::outgrown("early-bare-kept");
    let (mut a, mut b) = (rig.session(), rig.session());
    for (n, begin) in ["select 7", "select v from hot where k=1"].into_iter().enumerate() {
        rig.hold();
        a.send(ADD);
        rig.waiting(1);
        b.ask(&format!("begin isolation level repeatable read; {}", begin));
        // Longer than a transaction keeps the lease without a statement.
        std::thread::sleep(Duration::from_millis(300));
        rig.run();
        a.answer();
        assert!(b.ask("select v from hot where k=1") == [format!("{}", 11 + 2 * n), "SELECT 1".to_string()]);
        std::thread::sleep(Duration::from_millis(300));
        rig.hold();
        a.send(ADD);
        rig.waiting(1);
        b.send("select v from hot where k=1");
        rig.waiting(2);
        assert!(b.silent());
        rig.run();
        a.answer();
        assert!(b.answer() == ["E 40001"]);
        b.ask("rollback");
    }
}

/// Strong locks stay until the disk has the commit, and changes of definitions
/// and prepared transactions follow only what is there.
#[test]
fn without_an_image_others_wait_for_the_sync() {
    let rig = Rig::outgrown("early-bare-others");
    let (mut a, mut b) = (rig.session(), rig.session());
    a.ask("begin; lock table hot in share row exclusive mode; update hot set v=v+1 where k=1");
    rig.hold();
    a.send("commit");
    rig.waiting(1);
    // The error waits too, as this one had the store when it came.
    b.send("set lock_timeout='50ms'; update hot set v=v+1 where k=1");
    rig.waiting(2);
    assert!(b.silent());
    rig.run();
    assert!(a.answer() == ["COMMIT"]);
    assert!(b.answer() == ["SET", "E 55P03"]);
    b.ask("reset lock_timeout");
    for (second, expected) in [("begin; insert into hot values (4,40); prepare transaction 'late'", "PREPARE TRANSACTION"),
        ("vacuum hot", "VACUUM"), ("create table more(i int)", "CREATE TABLE")] {
        rig.hold();
        a.send("update hot set v=v+1 where k=3");
        rig.waiting(1);
        b.send(second);
        // For the disk as well, or for a lock of the first one.
        for _ in 0..5 { if !b.silent() { panic!("{} is answered: {:?}", second, b.answer()); } }
        rig.run();
        a.answer();
        assert!(b.answer().last().map(|s| s.as_str()) == Some(expected), "{}", second);
        if expected == "PREPARE TRANSACTION" { assert!(b.ask("commit prepared 'late'") == ["COMMIT PREPARED"]); }
    }
    assert!(b.ask(ALL) == ["11", "20", "33", "40", "SELECT 4"]);
}

/// A failed sync is told to all who have seen what waited for it.
#[test]
fn without_an_image_a_failed_sync_tells_nobody_of_success() {
    let rig = Rig::outgrown("early-bare-broken");
    let (mut a, mut b, mut c, mut r) = (rig.session(), rig.session(), rig.session(), rig.session());
    rig.hold();
    a.send(ADD);
    rig.waiting(1);
    b.send(ADD);
    rig.waiting(2);
    r.send("select count(*) from hot where v=12");
    rig.waiting(3);
    c.ask("begin; select v from hot where k=1");
    c.send("commit");
    rig.waiting(4);
    rig.fail();
    for s in [&mut a, &mut b, &mut c, &mut r] {
        let heard = s.answer();
        assert!(heard.last().map_or(false, |last| last.starts_with("E ")), "{:?}", heard);
        assert!(!heard.iter().any(|said| said.starts_with("UPDATE") || said.starts_with("COMMIT") || said.starts_with("SELECT")), "{:?}", heard);
    }
    let after = r.ask(ALL);
    assert!(after.len() == 1 && after[0].starts_with("E "), "{:?}", after);
}

/// Without an image, the pages of a message's later statements come from the
/// disk before the first one runs. While that one waits for a lock, the
/// table's file is ruined: only rows whose pages are in memory can be read.
#[test]
fn later_statements_have_their_pages_loaded() {
    let rig = Rig::outgrown("early-ahead");
    let (mut a, mut b) = (rig.session(), rig.session());
    // Far more pages than the pool has. Both keys below are in early ones.
    a.ask("create table wide(k int primary key, pad text); insert into wide select n,repeat('x',1000) from generate_series(1,4000) n");
    assert!(a.ask("checkpoint") == ["CHECKPOINT"]);
    // Reads by key of more pages than there are frames push those two out.
    for _ in 0..2 {
        for k in (1000..4000).step_by(7) { a.ask(&format!("select k from wide where k={} and pad<>''", k)); }
    }
    // A change of definitions is a reason to try for an image again.
    rig.outgrow();
    assert!(!rig.has_image());
    assert!(a.ask("select pg_advisory_lock(5)").last().map_or(false, |tag| tag == "SELECT 1"));
    b.send("select pg_advisory_lock(5); select k,length(pad) from wide where k=77");
    let mut tries = 0;
    while a.ask("select count(*) from pg_locks where locktype='advisory' and not granted") != ["1", "SELECT 1"] {
        tries += 1;
        assert!(tries < 1000, "nobody waits");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut largest = (0, None);
    for entry in ok(std::fs::read_dir(format!("{}/early-ahead/base", ok(std::env::var("TEST_TMPDIR"))))) {
        let entry = ok(entry);
        let size = ok(entry.metadata()).len();
        if size > largest.0 { largest = (size, Some(entry.path())); }
    }
    let Some(file) = largest.1 else { panic!("no table"); };
    let mut file = ok(std::fs::OpenOptions::new().write(true).open(file));
    ok(file.write_all(&vec![0xa5u8; largest.0 as usize]));
    a.ask("select pg_advisory_unlock(5)");
    let heard = b.answer();
    assert!(heard.last().map_or(false, |tag| tag == "SELECT 1") && heard.iter().any(|row| row == "77,1000"), "{:?}", heard);
    // A page that nobody loaded is an error, and only of who reads it.
    assert!(b.ask("select 1/0; select k from wide where k=300 and pad<>''") == ["E 22012"]);
    let heard = b.ask("select k from wide where k=300 and pad<>''");
    assert!(heard == ["E XX001"], "{:?}", heard);
    assert!(b.ask("select v from hot where k=1") == ["10", "SELECT 1"]);
}

/// What a later statement seems to look for goes by the state before the
/// message. If an earlier statement changes that, or there is nothing to
/// find, every answer is as with an image, where nothing is loaded ahead.
#[test]
fn a_wrong_guess_changes_no_answer() {
    let (bare, full) = (Rig::outgrown("early-guess"), Rig::new("early-guess-image"));
    let (mut a, mut b) = (bare.session(), full.session());
    let cases: [(&str, &[&str]); 11] = [
        ("delete from hot where k=2; insert into hot values (2,99); select v from hot where k=2", &["DELETE 1", "INSERT 0 1", "99", "SELECT 1"]),
        ("update hot set k=9 where k=3; select v from hot where k=3; select v from hot where k=9", &["UPDATE 1", "SELECT 0", "30", "SELECT 1"]),
        ("select 1; select v from hot where k=12345; select v from missing where k=1", &["1", "SELECT 1", "SELECT 0", "E 42P01"]),
        ("select 1; select v from hot where k='x'", &["1", "SELECT 1", "E 22P02"]),
        ("select 1; select v from hot where k=99999999999", &["1", "SELECT 1", "SELECT 0"]),
        ("create table other(k int primary key, v int); insert into other values (7,70)", &["CREATE TABLE", "INSERT 0 1"]),
        ("alter table other add w int default 5; select w from other where k=7", &["ALTER TABLE", "5", "SELECT 1"]),
        ("alter table other drop constraint other_pkey; update other set v=71 where k=7; select v from other where k=7",
            &["ALTER TABLE", "UPDATE 1", "71", "SELECT 1"]),
        ("drop table other; create table other(k text primary key, v int); insert into other values ('7',72); select v from other where k='7'",
            &["DROP TABLE", "CREATE TABLE", "INSERT 0 1", "72", "SELECT 1"]),
        ("truncate other; select v from other where k='7'", &["TRUNCATE TABLE", "SELECT 0"]),
        ("drop table other; select v from other where k='7'", &["DROP TABLE", "E 42P01"]),
    ];
    for (text, expected) in cases {
        bare.outgrow();
        assert!(!bare.has_image() && full.has_image(), "{}", text);
        let (guessed, plain) = (a.ask(text), b.ask(text));
        assert!(guessed == expected, "{}: {:?}", text, guessed);
        assert!(plain == expected, "with an image, {}: {:?}", text, plain);
    }
    // The last one was undone as a whole.
    assert!(a.ask("select count(*) from other") == ["0", "SELECT 1"]);
}
