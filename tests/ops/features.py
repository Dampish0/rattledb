"""Features in the control file (ADR 0017): who opens a directory that uses one, and who refuses it.

    python3 -B tests/ops/run.py features

A feature is set by its record in the log, tag 10, and then by its bit in krait.control, which is version 4 from then
on. Here the record is put behind the end of a stopped server's log, as a server leaves it that is killed between the
two. A primary, its standby, base backups of both kinds and a recovery from the archive all have to end up with the
bit, and with all rows. RATTLEDB_060 names a server of 0.6.0 (default: ~/rattledb-dist-060/rattled): it has to open a
directory that uses no feature, whoever wrote it last, and to refuse the others. Without one that part is left out.

The short keys of dates and times in indexes are the first feature that something uses. Indexes of 0.6.0 keep their
long keys, and the directory stays open to it, until the first index on a time is built. An UPDATE that fills a new
column is the other one: the directory needs bit 0 from the first of them on.
"""
import os
from pathlib import Path
import random
import shutil
import struct
import subprocess
import threading
import time

# run.py of this directory starts this, and `run` is that of tests/replication.
from __main__ import crc32c, restore, stream_backup
from run import BIN, PORT, cluster, connect, position, query, scalar, wait

MAGIC, KNOWN, SEGMENT = 0x4B524149, 4, 64 << 20
FILLS = 1
OLD = Path(os.environ.get("RATTLEDB_060", Path.home() / "rattledb-dist-060/rattled"))
REFUSED = "55000 database files are incompatible with server"


def control(db):
    """Version, needed and noted bits."""
    data = (db / "krait.control").read_bytes()
    version = struct.unpack("<I", data[4:8])[0]
    assert (version, len(data)) in ((3, 37), (4, 53)), data
    assert struct.unpack("<I", data[-4:])[0] == crc32c(data[:-4])
    return (version, *(struct.unpack("<QQ", data[33:49]) if version == 4 else (0, 0)))


def rewrite(db, needed, noted=0):
    data = (db / "krait.control").read_bytes()
    body = struct.pack("<II", MAGIC, 4) + data[8:33] + struct.pack("<QQ", needed, noted)
    (db / "krait.control").write_bytes(body + struct.pack("<I", crc32c(body)))


def log_end(db):
    """Where the log ends, by going through its records from the last checkpoint."""
    at = struct.unpack("<Q", (db / "krait.control").read_bytes()[16:24])[0]
    while True:
        path = db / "wal" / f"{at - at % SEGMENT:016X}"
        if not path.exists():
            return at
        with path.open("rb") as f:
            f.seek(at % SEGMENT)
            head = f.read(4)
        size = struct.unpack("<I", head)[0] if len(head) == 4 else 0
        if size < 26:
            return at
        at += size


def append(db, bits):
    """What `need` logs."""
    at = log_end(db)
    assert at % SEGMENT + 34 <= SEGMENT
    record = struct.pack("<IIBBQQQ", 34, 0, 10, 0, 0, 0, bits)
    record = record[:4] + struct.pack("<I", crc32c(record)) + record[8:]
    with (db / "wal" / f"{at - at % SEGMENT:016X}").open("r+b") as f:
        f.seek(at % SEGMENT)
        f.write(record)


def refused(binary, db, *said):
    """The server ends at once with these words, and leaves the control file as it is."""
    before = (db / "krait.control").read_bytes()
    result = subprocess.run([binary, "--listen", f"127.0.0.1:{PORT + 2}", "--data", db], capture_output=True, text=True, timeout=60)
    assert result.returncode == 1, result
    for text in said:
        assert text in result.stderr, (text, result.stderr)
    assert (db / "krait.control").read_bytes() == before


def rows(i):
    """How many there are, the same by the index and by the table."""
    with connect(i) as c:
        query(c, "begin isolation level repeatable read", "T")
        query(c, "set enable_seqscan = off", "T")
        by_key = query(c, "select id, at from f where id >= 0 order by id", "T").rows
        query(c, "set enable_seqscan = on", "T")
        assert by_key == query(c, "select id, at from f order by id", "T").rows
        return len(by_key)


def add(i, first, n=500):
    with connect(i) as c:
        query(c, f"insert into f select g, timestamp '2026-01-01' + g * interval '1 hour' from generate_series({first}, {first + n - 1}) g")


def bits():
    """A primary, a running standby, copies of both, and recovery from the archive."""
    with cluster() as (a, b, r):
        root = a.db.parent
        archive = root / "archive"
        a.start(None, "--wal-archive", archive)
        with connect(0) as c:
            query(c, "create table f(id int primary key, at timestamp)")
        add(0, 0)
        b.backup()
        seed = root / "seed"
        shutil.copytree(b.db, seed)
        b.start(0)
        b.logged("streaming from")
        assert [control(n.db)[0] for n in (a, b)] == [3, 3]
        a.stop()
        assert control(a.db)[0] == 3
        a.start(None, "--wal-archive", archive)
        add(0, 500)
        with connect(0) as c:
            before = scalar(c, "pg_current_wal_lsn()")
        a.stop(True)
        assert control(a.db)[0] == 3
        append(a.db, KNOWN)
        a.start(None, "--wal-archive", archive)
        assert control(a.db) == (4, KNOWN, 0)
        add(0, 1000)
        # The standby gets the record as part of the log.
        wait(lambda: control(b.db) == (4, KNOWN, 0))
        with connect(0) as p, connect(1) as s:
            end = scalar(p, "pg_current_wal_lsn()")
            wait(lambda: scalar(s, f"pg_last_wal_replay_lsn() >= '{end}'") == "t")
        assert rows(1) == 1500
        b.stop(True)
        b.start(0)
        assert control(b.db) == (4, KNOWN, 0) and rows(1) == 1500
        # Both kinds of base backup, from the primary and from the standby.
        r.backup()
        assert control(r.db) == (4, KNOWN, 0)
        r.start(0)
        wait(lambda: rows(2) == 1500)
        r.stop()
        for source in (0, 1):
            r.db = root / f"tar{source}"
            stream_backup(source, "features", r.db)
            assert control(r.db) == (4, KNOWN, 0)
            r.start()
            assert rows(2) == 1500 and control(r.db) == (4, KNOWN, 0)
            r.stop()
        with connect(0) as c:
            scalar(c, "pg_switch_wal()")
            wait(lambda: int(scalar(c, "archived_count from pg_stat_archiver")) >= 1)
        b.stop()
        a.stop()
        # The copy is from before the record: only a recovery that passes it has the bit.
        for n, (target, want, found) in enumerate((("latest", (4, KNOWN, 0), 1500), ("lsn=" + before, (3, 0, 0), 1000))):
            result, copy = restore(seed, root, archive, target, 900 + n)
            assert result.returncode == 0, result.stderr[-600:]
            assert control(copy) == want, (target, control(copy))
            r.db = copy
            r.start(None, "--restore-from", archive, "--recovery-target", target, "--recovery-action", "promote")
            assert rows(2) == found and control(r.db) == want
            r.stop()
    print("primary, standby, four base backups and two recoveries from the archive have the bit where they need it")


def strangers():
    """Bits that this build doesn't know, and damaged bytes."""
    with cluster() as (a, _, _):
        root = a.db.parent
        a.start()
        with connect(0) as c:
            query(c, "create table f(id int primary key, at timestamp)")
        add(0, 0)
        a.stop()
        plain = a.db
        a.db = root / "needed"
        shutil.copytree(plain, a.db)
        rewrite(a.db, 1 << 45 | KNOWN)
        refused(BIN, a.db, REFUSED, "feature", "bit 45.")
        a.db = root / "logged"
        shutil.copytree(plain, a.db)
        append(a.db, 1 << 46)
        for _ in range(2):
            refused(BIN, a.db, REFUSED, "bit 46.")
        a.db = root / "noted"
        shutil.copytree(plain, a.db)
        rewrite(a.db, 0, 1 << 47)
        a.start()
        assert control(a.db) == (3, 0, 0) and rows(0) == 500
        a.stop()
        seed = random.randrange(1 << 30)
        rng = random.Random(seed)
        a.db = root / "damaged"
        shutil.copytree(plain, a.db)
        rewrite(a.db, KNOWN)
        good = (a.db / "krait.control").read_bytes()
        for _ in range(12):
            bad = bytearray(good)
            for _ in range(rng.randrange(1, 4)):
                bad[rng.randrange(len(bad))] ^= rng.randrange(1, 256)
            if rng.random() < .3:
                del bad[rng.randrange(len(bad)):]
            if bytes(bad) == good:
                continue
            (a.db / "krait.control").write_bytes(bad)
            refused(BIN, a.db, "cannot open")
        (a.db / "krait.control").write_bytes(good)
        a.start()
        assert control(a.db) == (4, KNOWN, 0) and rows(0) == 500
        a.stop()
    print("unknown needed bits and damaged control files refused, unknown noted bits cleared, seed", seed)


def old(node, *options):
    """Starts a server of 0.6.0."""
    with node.log.open("wb") as out:
        node.proc = subprocess.Popen([OLD, "--listen", f"0.0.0.0:{PORT + node.i}", "--data", node.db, *options], stdout=out, stderr=out)
    wait(lambda: node.proc.poll() is not None or b"listening on" in node.log.read_bytes())
    assert node.proc.poll() is None, node.log.read_text()


def before():
    """0.6.0 beside this build."""
    with cluster() as (a, b, _):
        root = a.db.parent
        old(a)
        with connect(0) as c:
            query(c, "create table f(id int primary key, at timestamp)")
        add(0, 0)
        a.stop()
        written = (a.db / "krait.control").read_bytes()
        a.start()
        add(0, 500)
        # A standby of the old build follows this one until a feature is used.
        result = subprocess.run([OLD, "basebackup", "--from", f"127.0.0.1:{PORT}", "--data", b.db], capture_output=True, text=True, timeout=90)
        assert result.returncode == 0, result.stderr
        old(b, "--standby-of", f"127.0.0.1:{PORT}")
        add(0, 1000)
        wait(lambda: rows(1) == 1500)
        a.stop()
        assert len(written) == 37 and control(a.db)[0] == 3
        old(a)
        assert rows(0) == 1500
        add(0, 1500)
        a.stop(True)
        append(a.db, KNOWN)
        logged = root / "logged"
        shutil.copytree(a.db, logged)
        refused(OLD, logged, "0A000", "unknown WAL record type 10")
        a.start()
        assert control(a.db) == (4, KNOWN, 0) and rows(0) == 2000
        add(0, 2000)
        wait(lambda: "unknown WAL record type 10" in b.log.read_text())
        # It goes on with what it has, and has nothing from behind the record.
        assert control(b.db)[0] == 3 and rows(1) <= 2000
        b.stop(True)
        a.stop()
        refused(OLD, a.db, "wrong control file length")
        # This build takes the refused directories, and the standby where it stopped.
        a.db = logged
        a.start()
        assert rows(0) == 2000
        a.stop()
    print("0.6.0 opened the unused directory after this build and followed it as a standby, and refused both once the feature was set")


def moments(i, first, n=2000):
    """Rows of `g` in no order, with both infinities, years BC and NULLs."""
    with connect(i) as c:
        query(c, f"""insert into g select g, case g % 40 when 0 then null when 1 then 'infinity' when 2 then '-infinity' when 3 then date '0044-03-15 BC' - g
            else date '2026-01-01' + g * 7919 % 4001 - 2000 end, case g % 45 when 0 then null when 1 then 'infinity' when 2 then '-infinity'
            else timestamptz '2026-01-01 00:00+00' + (g * 7919 % 4001 - 2000) * interval '1 hour 1 microsecond' end
            from generate_series({first}, {first + n - 1}) g""")


def answers(i):
    """What `g` has, the same by its indexes and without them."""
    with connect(i) as c:
        query(c, "begin isolation level repeatable read", "T")
        found = []
        for on in ("off", "on"):
            query(c, f"set enable_seqscan = {on}", "T")
            query(c, f"set enable_indexscan = {'on' if on == 'off' else 'off'}", "T")
            found.append([query(c, text, "T").rows for text in (
                "select d, id from g order by d, id", "select at, id from g order by at desc, id", "select id from g where d < '2020-10-01' order by id",
                "select id from g where at >= timestamp '2026-03-01' order by id", "select id from g where d = 'infinity' or at = '-infinity' order by id")])
        assert found[0] == found[1]
        return found[0]


def times():
    """Indexes on times that 0.6.0 made, under both builds, and then new ones."""
    os.environ["RATTLEDB_CHECK_INDEX"] = "1"
    try:
        with cluster() as (a, b, _):
            old(a)
            with connect(0) as c:
                query(c, "create table f(id int primary key, at timestamp)")
                query(c, "create table g(id int primary key, d date, at timestamptz)")
                query(c, "create index g_d on g(d)")
                query(c, "create index g_at on g(at desc)")
            moments(0, 0)
            a.stop()
            # This build writes to them and is killed; 0.6.0 goes on with them.
            a.start()
            moments(0, 2000)
            with connect(0) as c:
                query(c, "delete from g where id % 9 = 0")
                query(c, "update g set d = d + 1, at = at - interval '1 day' where id % 7 = 0 and isfinite(d) and isfinite(at)")
                query(c, "create temporary table brief(d date primary key)")
            wanted = answers(0)
            a.stop(True)
            a.start()
            assert answers(0) == wanted
            with connect(0) as c:
                query(c, "vacuum g")
                query(c, "vacuum full g")
            a.stop()
            assert control(a.db)[0] == 3
            old(a)
            assert answers(0) == wanted
            moments(0, 4000)
            wanted = answers(0)
            a.stop(True)
            a.start()
            assert answers(0) == wanted and control(a.db)[0] == 3
            b.backup()
            b.start(0)
            b.logged("streaming from")
            assert control(b.db)[0] == 3
            with connect(0) as c:
                query(c, "create index g_new on g(at)")
                assert control(a.db) == (4, KNOWN, 0)
                sizes = [int(scalar(c, f"pg_relation_size('{n}')")) for n in ("g_new", "g_d")]
                query(c, "reindex index g_d")
                sizes.append(int(scalar(c, "pg_relation_size('g_d')")))
                assert sizes[2] < sizes[1], sizes
            moments(0, 6000)
            wanted = answers(0)
            a.stop(True)
            refused(OLD, a.db, "wrong control file length")
            a.start()
            assert answers(0) == wanted
            # The standby has the bit and the new trees, after a kill as well.
            for _ in range(2):
                with connect(0) as p, connect(1) as s:
                    end = scalar(p, "pg_current_wal_lsn()")
                    wait(lambda: scalar(s, f"pg_last_wal_replay_lsn() >= '{end}'") == "t")
                assert answers(1) == wanted and control(b.db) == (4, KNOWN, 0)
                b.stop(True)
                b.start(0)
            b.stop()
            a.stop()
        with cluster() as (a, _, _):
            # Killed at any point of the first new index.
            seed = random.randrange(1 << 30)
            rng = random.Random(seed)
            built, span = 0, 0
            for n in range(6):
                a.db = a.db.parent / f"killed{n}"
                a.start()
                with connect(0) as c:
                    query(c, "create table f(id int primary key, at timestamp)")
                    query(c, "create table g(id int primary key, d date, at timestamptz)")
                moments(0, 0, 60000)
                assert control(a.db)[0] == 3

                def build():
                    try:
                        with connect(0) as c:
                            query(c, "create index g_d on g(d, at desc)")
                    except Exception:
                        pass  # The server is gone.

                builder = threading.Thread(target=build)
                builder.start()
                if n:
                    time.sleep(rng.random() * span)
                else:
                    # The first one shows how long it takes.
                    began = time.monotonic()
                    builder.join()
                    span = (time.monotonic() - began) * 1.2
                a.stop(True)
                builder.join()
                a.start()
                with connect(0) as c:
                    found = int(scalar(c, "count(*) from pg_indexes where indexname = 'g_d'"))
                assert not found or control(a.db) == (4, KNOWN, 0)
                built += found
                answers(0)
                with connect(0) as c:
                    query(c, "drop index if exists g_d")
                    query(c, "create index g_d on g(d, at desc)")
                answers(0)
                a.stop()
                assert control(a.db) == (4, KNOWN, 0)
    finally:
        del os.environ["RATTLEDB_CHECK_INDEX"]
    print("old indexes on times stay open to 0.6.0 until the first new one, of 6 killed builds", built, "were complete, seed", seed)


def packed():
    """Whole pages packed in the log: nothing changes for who doesn't set wal_compression. Then the primary, killed
    now and then, its standby and base backups of both kinds have the bit and the rows."""
    images = 1 << 3

    def change(turn, on):
        with connect(0, wal_compression="on" if on else "off") as c:
            query(c, "checkpoint")
            before = position(scalar(c, "pg_current_wal_lsn()"))
            query(c, f"update p set n = n + 1 where id % 100 = {turn}")
            query(c, f"insert into p select g, g % 10, 'new ' || g from generate_series({20001 + turn * 1000}, {21000 + turn * 1000}) g")
            query(c, f"delete from p where id % 100 = {50 + turn}")
            return position(scalar(c, "pg_current_wal_lsn()")) - before

    def content(i):
        with connect(i) as c:
            return query(c, "select count(*), sum(n), sum(hashtext(t)::bigint), sum(id) from p").rows + query(c, "select id from p where n = 3 order by id").rows

    def caught_up():
        with connect(0) as p, connect(1) as s:
            end = scalar(p, "pg_current_wal_lsn()")
            wait(lambda: scalar(s, f"pg_last_wal_replay_lsn() >= '{end}'") == "t")

    with cluster() as (a, b, r):
        root = a.db.parent
        a.start()
        with connect(0) as c:
            query(c, "create table p(id int primary key, n int, t text)")
            query(c, "create index p_n on p(n)")
            query(c, "insert into p select g, g % 10, 'some words ' || g from generate_series(1, 20000) g")
        b.backup()
        b.start(0)
        b.logged("streaming from")
        plain = change(0, False)
        caught_up()
        assert [control(n.db) for n in (a, b)] == [(3, 0, 0)] * 2
        short = change(1, True)
        assert short < plain / 2, (short, plain)
        caught_up()
        assert [control(n.db) for n in (a, b)] == [(4, images, 0)] * 2
        for turn in range(2, 6):
            change(turn, turn != 4)
            if turn % 2:
                a.stop(True)
                a.start()
            else:
                b.stop(True)
                b.start(0)
            caught_up()
            assert content(0) == content(1)
        wanted = content(0)
        r.backup()
        r.start(0)
        assert control(r.db) == (4, images, 0) and content(2) == wanted
        r.stop()
        for source in (0, 1):
            r.db = root / f"packed{source}"
            stream_backup(source, "packed", r.db)
            r.start()
            assert control(r.db) == (4, images, 0) and content(2) == wanted
            r.stop()
        b.stop()
        a.stop()
        if OLD.exists():
            refused(OLD, a.db, "wrong control file length")
    print("packed page images on a primary, its standby and three base backups;", plain, "bytes of log became", short)


def filled(i):
    """The rows of `h`: how many, and what the columns that came later have."""
    with connect(i) as c:
        return query(c, "select c, d, count(*), sum(id) from h group by c, d order by c, d").rows


def fills():
    """A directory of 0.6.0 is open to both builds until an UPDATE fills a column of it."""
    with cluster() as (a, b, r):
        root = a.db.parent
        old(a)
        with connect(0) as c:
            query(c, "create table h(id int primary key, a int)")
            query(c, "insert into h select g, g % 10 from generate_series(1, 5000) g")
            query(c, "alter table h add c int, add d int default 7")
        a.stop()
        # This build writes to it, also to the new columns, but row by row: with a trigger there is no fill.
        a.start()
        with connect(0) as c:
            query(c, "create function same() returns trigger language plpgsql as 'begin return new; end'")
            query(c, "create trigger each before update on h for each row execute function same()")
            query(c, "update h set c = 1")
            query(c, "drop trigger each on h")
            query(c, "alter table h drop c")
            query(c, "alter table h add c int")
        wanted = filled(0)
        a.stop()
        assert control(a.db)[0] == 3
        old(a)
        assert filled(0) == wanted
        a.stop()
        a.start()
        b.backup()
        b.start(0)
        b.logged("streaming from")
        assert control(b.db)[0] == 3
        with connect(0) as c:
            query(c, "update h set c = 5")
        assert control(a.db) == (4, FILLS, 0)
        assert [row[0] for row in filled(0)] == ["5"], filled(0)
        # One with another value for each row takes a file of its own.
        with connect(0) as c:
            query(c, "update h set d = id * 3 + a")
        wanted = filled(0)
        assert len(wanted) == 5000 and ["5", "30", "1", "10"] in wanted, wanted[:20]
        a.stop(True)
        refused(OLD, a.db, "wrong control file length")
        a.start()
        assert filled(0) == wanted and control(a.db) == (4, FILLS, 0)
        # The standby has the bit and the values, after a kill as well.
        for _ in range(2):
            with connect(0) as p, connect(1) as s:
                end = scalar(p, "pg_current_wal_lsn()")
                wait(lambda: scalar(s, f"pg_last_wal_replay_lsn() >= '{end}'") == "t")
            assert filled(1) == wanted and control(b.db) == (4, FILLS, 0)
            b.stop(True)
            b.start(0)
        # So have both kinds of base backup, from the primary and from the standby.
        r.backup()
        assert control(r.db) == (4, FILLS, 0)
        refused(OLD, r.db, "wrong control file length")
        r.start(0)
        wait(lambda: filled(2) == wanted)
        r.stop()
        for source in (0, 1):
            r.db = root / f"tar{source}"
            stream_backup(source, "fills", r.db)
            assert control(r.db) == (4, FILLS, 0)
            r.start()
            assert filled(2) == wanted
            r.stop()
        b.stop()
        a.stop()
    print("0.6.0 opened the directory until the first fill and refused it after that; standby and three base backups have the bit")


def main():
    bits()
    strangers()
    packed()
    if OLD.exists():
        before()
        times()
        fills()
    else:
        print("no server of 0.6.0 at", OLD, "so it wasn't tried")


if __name__ == "__main__":
    main()
