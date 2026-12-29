"""Large COPY FROM beside others: long_loads.py PORT [DATABASE [USER]]

Each load is larger than what a server keeps in memory while the data arrives (8 MB), so its
rows are made before the end of the data. The expected results are PostgreSQL's: this passes
on a PostgreSQL server, too."""
import os
from pathlib import Path
import re
import socket
import struct
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "e2e"))
import pgclient
from protocol import bind, execute, parse, sync

PORT = int(sys.argv[1])
DB = sys.argv[2] if len(sys.argv) > 2 else "rattledb"
USER = sys.argv[3] if len(sys.argv) > 3 else "rattledb"
ROWS = 150_000
PAD = "p" * 60
CHUNK = 60_000


def connect():
    return pgclient.connect("127.0.0.1", PORT, user=USER, database=DB, timeout=120)


def rows(c, sql):
    out = c.query(sql)
    for r in out:
        assert not r.error, (sql[:100], r.error)
    return out[-1].rows


def line(n):
    return f"{n}\t{PAD}\n"


def text(first=1, last=ROWS, change={}):
    return "".join(change.get(n, line(n)) for n in range(first, last + 1)).encode()


def start(c, sql, extended=False):
    if extended:
        for kind, body in (parse(sql), bind(), execute()):
            c._send(kind, body)
        c._send(b"H", b"")
    else:
        c._send(b"Q", sql.encode() + b"\0")
    while (kind := c._read_message()[0]) in "12":
        pass
    assert kind == "G", kind


def send(c, data):
    for i in range(0, len(data), CHUNK):
        c._send(b"d", data[i:i + CHUNK])


def finish(c):
    """The command tag, or (SQLSTATE, message, detail, context)."""
    result = None
    while True:
        kind, body = c._read_message()
        if kind == "E":
            f = pgclient._fields(body)
            assert result is None
            result = f["C"], f["M"], f.get("D"), f.get("W")
        elif kind == "C":
            assert result is None
            result = body.cstring()
        elif kind == "Z":
            return result


def copy(c, data, sql="copy load from stdin", extended=False, end=(b"c", b"")):
    start(c, sql, extended)
    send(c, data)
    c._send(*end)
    if extended:
        c._send(*sync)
    return finish(c)


def fresh(c, columns="a int, b text", more=""):
    rows(c, f"drop table if exists load; create table load({columns}){more}")


def whole(c, n=ROWS):
    got = rows(c, "select count(*), sum(a), count(distinct b), min(length(b)) from load")
    assert got == [[str(n), str(n * (n + 1) // 2), "1", str(len(PAD))]], got


def nothing(c):
    assert rows(c, "select count(*) from load") == [["0"]]


def errors(c):
    """Something is wrong in the middle: nothing of the load stays, and the session goes on."""
    at = ROWS // 2
    shown = f"{at}\t{PAD}"
    cases = [
        ("a int, b text", {at: f"x{at}\t{PAD}\n"},
         ("22P02", f'invalid input syntax for type integer: "x{at}"', None, f'COPY load, line {at}, column a: "x{at}"')),
        ("a int, b text", {at: f"{at}\n"},
         ("22P04", 'missing data for column "b"', None, f'COPY load, line {at}: "{at}"')),
        ("a int, b text", {at: f"{at}\t{PAD}\tz\n"},
         ("22P04", "extra data after last expected column", None, f'COPY load, line {at}: "{shown}\tz"')),
        ("a int not null, b text", {at: f"\\N\t{PAD}\n"},
         ("23502", 'null value in column "a" of relation "load" violates not-null constraint',
          f"Failing row contains (null, {PAD}).", f'COPY load, line {at}: "\\N\t{PAD}"')),
        ("a int, b text check (b <> 'no')", {at: f"{at}\tno\n"},
         ("23514", 'new row for relation "load" violates check constraint "load_b_check"',
          f"Failing row contains ({at}, no).", f'COPY load, line {at}: "{at}\tno"')),
        ("a int primary key, b text", {at: f"{at - 7}\t{PAD}\n"},
         ("23505", 'duplicate key value violates unique constraint "load_pkey"',
          f"Key (a)=({at - 7}) already exists.", f"COPY load, line {at}")),
        # The first error counts.
        ("a int, b varchar(60)", {at: f"{at}\t{PAD}{PAD}\n", at + 90: "y\tz\n"},
         ("22001", "value too long for type character varying(60)", None, f'COPY load, line {at}, column b: "{(PAD + PAD)[:100]}..."')),
    ]
    for columns, change, expected in cases:
        for extended in (False, True):
            fresh(c, columns)
            got = copy(c, text(change=change), extended=extended)
            assert got == expected, (got, expected)
            nothing(c)
    fresh(c)
    for extended in (False, True):
        got = copy(c, text(), extended=extended, end=(b"f", b"enough\0"))
        assert got == ("57014", "COPY from stdin failed: enough", None, f"COPY load, line {ROWS + 1}"), got
        nothing(c)
    assert copy(c, text()) == f"COPY {ROWS}"
    whole(c)


def blocks(c):
    """In a block, a load is there for what follows, and goes with a savepoint."""
    fresh(c, "a int primary key, b text")
    rows(c, "begin; insert into load select g, repeat('p', 60) from generate_series(1, 10) g; savepoint s")
    assert copy(c, text(11, ROWS)) == f"COPY {ROWS - 10}"
    whole(c)
    rows(c, "rollback to s")
    whole(c, 10)
    assert copy(c, text(11, ROWS)) == f"COPY {ROWS - 10}"
    rows(c, "update load set b = b where a % 1000 = 0; delete from load where a > 149000; "
            "insert into load select g, repeat('p', 60) from generate_series(149001, 150000) g; commit")
    whole(c)
    assert rows(c, "set enable_seqscan = off; select b from load where a = 77777; ")[0] == [PAD]
    rows(c, "reset enable_seqscan; begin isolation level repeatable read; select count(*) from load")
    with connect() as o:
        rows(o, "insert into load values (0, 'other')")
    assert copy(c, text(ROWS + 1, 2 * ROWS)) == f"COPY {ROWS}"
    assert rows(c, "select count(*), min(a) from load") == [[str(2 * ROWS), "1"]]
    rows(c, "commit")
    assert rows(c, "select count(*), min(a) from load") == [[str(2 * ROWS + 1), "0"]]


def formats(c):
    """What a value means can depend on the time, the line it is on and the options."""
    fresh(c, "a int, b text, at timestamptz, day date, n numeric(9,2) default 1.5, c char(4), s smallint")
    data = "".join(f"{n}\t{PAD}\tnow\ttoday\tab\t{n % 100}\n" for n in range(1, ROWS + 1)).encode()
    assert copy(c, data, "copy load(a, b, at, day, c, s) from stdin") == f"COPY {ROWS}"
    whole(c)
    assert rows(c, "select count(distinct at), count(distinct day), min(n)::text, max(octet_length(c)), "
                   "max(at) > now() - interval '1 hour' and max(at) <= now(), sum(s) from load") == [["1", "1", "1.50", "4", "t", str(ROWS // 100 * 4950)]]
    rows(c, "truncate load; begin")
    assert copy(c, data, "copy load(a, b, at, day, c, s) from stdin") == f"COPY {ROWS}"
    assert rows(c, "select count(*) from load where at = now() and day = current_date") == [[str(ROWS)]]
    rows(c, "rollback")
    for newline in ("\n", "\r\n"):
        def record(n):
            return f'{n},"{PAD}{newline}""q"""{newline}'
        fresh(c)
        head = "a,b" + newline
        good = (head + "".join(record(n) for n in range(1, ROWS + 1))).encode()
        assert copy(c, good, "copy load from stdin (format csv, header match)") == f"COPY {ROWS}"
        assert rows(c, "select count(*), sum(a), count(distinct b), min(length(b)) from load") == \
            [[str(ROWS), str(ROWS * (ROWS + 1) // 2), "1", str(len(PAD) + len(newline) + 3)]]
        rows(c, "truncate load")
        at = 100_000
        bad = (head + "".join(record(n) if n != at else record("oops") for n in range(1, ROWS + 1))).encode()
        got = copy(c, bad, "copy load from stdin (format csv, header match)")
        # The last line of the record, after the header and two lines for each one before it.
        assert got == ("22P02", 'invalid input syntax for type integer: "oops"', None, f'COPY load, line {2 * at + 1}, column a: "oops"'), got
        nothing(c)
    fresh(c)
    field = lambda v: struct.pack("!i", len(v)) + v
    data = b"PGCOPY\n\xff\r\n\0" + bytes(8) + b"".join(
        b"\0\2" + field(struct.pack("!i", n)) + field(PAD.encode()) for n in range(1, ROWS + 1)) + b"\xff\xff"
    assert copy(c, data, "copy load from stdin (format binary)") == f"COPY {ROWS}"
    whole(c)
    # Nothing special about the rows, but about the table.
    fresh(c, "a int, b text, d int generated always as (a * 2) stored")
    assert copy(c, text()) == f"COPY {ROWS}"
    whole(c)
    assert rows(c, "select count(*) from load where d = a * 2") == [[str(ROWS)]]
    rows(c, "drop table load; create table load(a int, b text) partition by range (a); "
            "create table load_low partition of load for values from (minvalue) to (70000); create table load_high partition of load default")
    assert copy(c, text()) == f"COPY {ROWS}"
    whole(c)
    assert rows(c, "select count(*) from load_low") == [["69999"]]
    fresh(c)
    rows(c, "create or replace function load_row() returns trigger language plpgsql as $$ begin new.a := new.a + 1; return new; end $$; "
            "create trigger t before insert on load for each row execute function load_row()")
    assert copy(c, text(0, ROWS - 1)) == f"COPY {ROWS}"
    whole(c)
    rows(c, "drop table load; drop function load_row()")


def silent(c, o):
    """The client has sent much and says nothing for a while. Others go on."""
    fresh(c)
    start(c, "copy load from stdin")
    send(c, text())
    time.sleep(.3)
    before = time.monotonic()
    rows(o, "insert into load select g, repeat('p', 60) from generate_series(150001, 150010) g")
    assert rows(o, "select count(*) from load") == [["10"]]
    rows(o, "drop table if exists load_other; create table load_other(i int); insert into load_other values (1); drop table load_other")
    assert time.monotonic() - before < 20
    c._send(b"c", b"")
    assert finish(c) == f"COPY {ROWS}"
    whole(c, ROWS + 10)

    # Cancelled while it is silent. The rest of the data is skipped.
    for extended in (False, True):
        fresh(c)
        start(c, "copy load from stdin", extended)
        send(c, text())
        time.sleep(.2)
        with pgclient.transport(("127.0.0.1", PORT), timeout=5) as sock:
            sock.sendall(struct.pack("!IIII", 16, 80877102, c.backend_pid, c.backend_key))
            sock.recv(1)
        time.sleep(.2)
        send(c, text())
        c._send(b"c", b"")
        if extended:
            c._send(*sync)
        got = finish(c)
        assert got[:2] == ("57014", "canceling statement due to user request"), got
        nothing(c)

    # Gone without a word.
    for _ in range(3):
        gone = connect()
        start(gone, "copy load from stdin")
        send(gone, text())
        gone.sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        gone.sock.close()
    rows(o, "set lock_timeout = '20s'; alter table load add column late int; reset lock_timeout")
    nothing(o)


def altered(c, o):
    """The table changes while the data arrives: the rows are made for the table as it then is."""
    for change, check in (("add column d numeric(5,1) default 5", "d = 5"), ("alter column a type bigint", "pg_typeof(a)::text = 'bigint'"),
                          ("alter column b type varchar(60)", "true"), ("add primary key (a)", "true")):
        fresh(c)
        start(c, "copy load(a, b) from stdin")
        send(c, text())
        time.sleep(.2)
        # PostgreSQL has it wait for the end of the COPY.
        o._send(b"Q", f"alter table load {change}\0".encode())
        time.sleep(.2)
        c._send(b"c", b"")
        assert finish(c) == f"COPY {ROWS}"
        assert finish(o) == "ALTER TABLE"
        whole(c)
        assert rows(c, f"select count(*) from load where {check}") == [[str(ROWS)]]
        if "key" in change:
            assert rows(c, "set enable_seqscan = off; select count(*) from load where a between 100 and 199") == [["100"]]
            rows(c, "reset enable_seqscan")
            assert o.query("insert into load values (5, 'again')")[0].error["C"] == "23505"


def clashes(c, o):
    """Another session has one of the keys."""
    at = ROWS - 1000
    expected = ("23505", 'duplicate key value violates unique constraint "load_pkey"', f"Key (a)=({at}) already exists.", f"COPY load, line {at}")
    fresh(c, "a int primary key, b text")
    start(c, "copy load from stdin")
    send(c, text(1, at - 5000))
    rows(o, f"insert into load values ({at}, 'mine')")
    send(c, text(at - 4999))
    c._send(b"c", b"")
    assert (got := finish(c)) == expected, got
    assert rows(c, "select a, b from load") == [[str(at), "mine"]]
    # One that isn't decided yet.
    for end in ("commit", "rollback"):
        rows(c, "truncate load")
        rows(o, f"begin; insert into load values ({at}, 'mine')")
        start(c, "copy load from stdin")
        send(c, text())
        c._send(b"c", b"")
        time.sleep(.5)
        rows(o, end)
        got = finish(c)
        if end == "commit":
            assert got == expected, got
            assert rows(c, "select a, b from load") == [[str(at), "mine"]]
        else:
            assert got == f"COPY {ROWS}", got
            whole(c)


def beside(c, o):
    """Two loads of one table at once."""
    fresh(c, "a int primary key, b text", "; create index on load(b, a)")
    start(c, "copy load from stdin")
    start(o, "copy load from stdin")
    one, two = text(1, ROWS), text(ROWS + 1, 2 * ROWS)
    for i in range(0, max(len(one), len(two)), CHUNK):
        for conn, data in ((c, one), (o, two)):
            if data[i:i + CHUNK]:
                conn._send(b"d", data[i:i + CHUNK])
    c._send(b"c", b"")
    o._send(b"c", b"")
    assert finish(c) == f"COPY {ROWS}" and finish(o) == f"COPY {ROWS}"
    whole(c, 2 * ROWS)
    assert rows(c, "set enable_seqscan = off; select count(*), sum(a) from load where b >= ''")[0] == [str(2 * ROWS), str(ROWS * (2 * ROWS + 1))]
    rows(c, "reset enable_seqscan")


def main():
    with connect() as c, connect() as o:
        for test in (errors, blocks, formats):
            began = time.monotonic()
            test(c)
            print(f"{test.__name__} {time.monotonic() - began:.1f}s", flush=True)
        for test in (silent, altered, clashes, beside):
            began = time.monotonic()
            test(c, o)
            print(f"{test.__name__} {time.monotonic() - began:.1f}s", flush=True)
        rows(c, "drop table load")
    print("large loads with errors, silent clients and other writers passed")


if __name__ == "__main__":
    main()
