"""Idle and transaction timeouts end the session as PostgreSQL's do.

Runs unchanged against PostgreSQL 17: timeouts.py [port] [user]."""
import os
from pathlib import Path
import struct
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'e2e'))
import pgclient

addr = ('127.0.0.1', int(sys.argv[1] if len(sys.argv) > 1 else os.environ.get('RATTLEDB_PORT', '47351')))


def ended(c, code, message, least=0.0, most=5.0):
    """The server sends this FATAL error by itself, then closes."""
    start = time.monotonic()
    kind, body = c._read_message()
    took = time.monotonic() - start
    e = pgclient._fields(body)
    assert kind == 'E' and (e['S'], e['C'], e['M']) == ('FATAL', code, message), e
    assert least <= took <= most, took
    try:
        rest = c.sock.recv(1)
    except ConnectionError:
        rest = b''
    assert rest == b'', rest


def message(kind, body):
    return kind + struct.pack('>I', len(body) + 4) + body


def codes(c, *sent):
    """The errors of these messages, up to ReadyForQuery."""
    c.sock.sendall(b''.join(sent) + message(b'S', b''))
    found = []
    while True:
        kind, body = c._read_message()
        if kind == 'E':
            found.append(pgclient._fields(body)['C'])
        if kind == 'Z':
            return found


def parse(name, sql):
    return message(b'P', name + b'\0' + sql + b'\0\0\0')


def run(name):
    return message(b'B', b'\0' + name + b'\0' + bytes(6)) + message(b'D', b'P\0') + message(b'E', bytes(5))


def ok(results):
    results = list(results)
    assert not any(r.error for r in results), [r.error for r in results]
    return results


IDLE = ('57P05', 'terminating connection due to idle-session timeout')
IN_TRANSACTION = ('25P03', 'terminating connection due to idle-in-transaction timeout')
TRANSACTION = ('25P04', 'terminating connection due to transaction timeout')


def connect():
    return pgclient.connect(*addr, timeout=10)


# Outside a transaction only idle_session_timeout counts, from the last reply on.
with connect() as c:
    ok(c.query("set idle_in_transaction_session_timeout = '50ms'"))
    ok(c.query("set idle_session_timeout = '400ms'"))
    for _ in range(3):
        time.sleep(0.2)
        ok(c.query('select 1'))
    ended(c, *IDLE, 0.3)

# Inside one it is the other way round, and the work is rolled back.
with connect() as c, connect() as other:
    ok(c.query('drop table if exists timeout_t'))
    ok(c.query('create table timeout_t (i int)'))
    ok(c.query("set idle_session_timeout = '50ms'; set idle_in_transaction_session_timeout = '300ms'; begin"))
    ok(c.query('insert into timeout_t values (1)'))
    time.sleep(0.15)
    ok(c.query('insert into timeout_t values (2)'))
    ended(c, *IN_TRANSACTION, 0.2)
    assert ok(other.query('select count(*) from timeout_t'))[0].rows == [['0']]
    ok(other.query('alter table timeout_t add j int'))
    # A failed transaction is still one.
    ok(other.query("set idle_in_transaction_session_timeout = '200ms'"))
    ok(other.query('begin'))
    assert other.query('select 1/0')[0].error
    ended(other, *IN_TRANSACTION, 0.1)

# transaction_timeout counts from the start of the transaction, busy or idle.
with connect() as c:
    ok(c.query("set transaction_timeout = '400ms'"))
    for _ in range(3):
        time.sleep(0.2)
        ok(c.query('select 1'))
    ok(c.query('begin'))
    time.sleep(0.2)
    ok(c.query('select 1'))
    ended(c, *TRANSACTION, 0.05, 0.4)
with connect() as c:
    ok(c.query("set transaction_timeout = '100ms'"))
    c._send(b'Q', b'do $$ begin loop null; end loop; end $$\0')
    ended(c, *TRANSACTION, 0.05)

# Each transaction of a procedure or DO block has its own time.
with connect() as c:
    ok(c.query("set transaction_timeout = '300ms'"))
    ok(c.query('do $$ begin for i in 1..4 loop perform pg_sleep(0.12); commit; end loop; end $$'))
    c._send(b'Q', b'do $$ begin commit; loop null; end loop; end $$\0')
    ended(c, *TRANSACTION, 0.2)

# Set inside a transaction it starts then, and 0 stops it. A shorter
# statement_timeout only cancels the statement.
with connect() as c:
    ok(c.query('begin'))
    ok(c.query("set local transaction_timeout = '200ms'"))
    ok(c.query('set local transaction_timeout = 0'))
    time.sleep(0.3)
    ok(c.query('commit'))
    ok(c.query("begin; set local transaction_timeout = '10s'; set local statement_timeout = '50ms'"))
    error = c.query('do $$ begin loop null; end loop; end $$')[0].error
    assert error['C'] == '57014' and error['M'] == 'canceling statement due to statement timeout', error
    ok(c.query('rollback'))
    ok(c.query('begin'))
    ok(c.query("set local transaction_timeout = '200ms'"))
    ended(c, *TRANSACTION, 0.1)

# statement_timeout counts from the messages of a statement: neither the statement before nor a silent client uses it up.
with connect() as c:
    ok(c.query('truncate timeout_t'))
    ok(c.query("set statement_timeout = '300ms'"))
    for block in (b'0', b'1'):
        if block == b'1':
            ok(c.query('begin'))
        assert codes(c, parse(b'a' + block, b'select count(*) from timeout_t'), run(b'a' + block)) == []
        time.sleep(0.5)
        assert codes(c, parse(b'b' + block, b'select max(i) from timeout_t')) == []
        time.sleep(0.5)
        assert codes(c, message(b'D', b'Sb' + block + b'\0')) == []
        time.sleep(0.5)
        assert codes(c, run(b'b' + block)) == []
    ok(c.query('commit'))
    # What ran before the pause is still committed by the Sync after it.
    c.sock.sendall(parse(b'', b'insert into timeout_t values (7)') + run(b'') + message(b'H', b''))
    time.sleep(0.5)
    assert codes(c) == []
    assert ok(c.query('select count(*) from timeout_t'))[0].rows == [['1']]
    # It still ends what takes too long, and the next statement has its own time.
    start = time.monotonic()
    assert codes(c, parse(b'', b'select pg_sleep(5)'), run(b'')) == ['57014']
    assert time.monotonic() - start < 2
    assert codes(c, parse(b'', b'select 1'), run(b'')) == []

with connect() as c:
    ok(c.query('drop table timeout_t'))
# A client may be silent for longer than an idle session keeps its buffers (5 s in rattleDB): between
# statements, within a message, in a COPY, and as a listener. Nothing is lost or ended by that.
with connect() as plain, connect() as copier, connect() as listener, connect() as last:
    for c in (plain, copier, listener):
        assert len(ok(c.query("select repeat('x', 1000) from generate_series(1, 5000)"))[0].rows) == 5000
    ok(copier.query('drop table if exists timeout_t; create table timeout_t (i int)'))
    ok(listener.query('listen timeout_quiet'))
    half = message(b'Q', b"select 'whole'\0")
    plain.sock.sendall(half[:3])
    copier.sock.sendall(message(b'Q', b'copy timeout_t from stdin\0'))
    assert copier._read_message()[0] == 'G'
    copier.sock.sendall(message(b'd', b'1\n') + message(b'd', b'2\n')[:4])
    time.sleep(6)
    plain.sock.sendall(half[3:8])
    time.sleep(6)
    plain.sock.sendall(half[8:])
    kinds = []
    while not kinds or kinds[-1] != 'Z':
        kinds.append(plain._read_message()[0])
    assert kinds == ['T', 'D', 'C', 'Z'], kinds
    copier.sock.sendall(message(b'd', b'2\n')[4:] + message(b'c', b''))
    assert [copier._read_message()[0] for _ in range(2)] == ['C', 'Z']
    assert ok(copier.query('select sum(i) from timeout_t'))[0].rows == [['3']]
    ok(last.query("notify timeout_quiet, 'awake'"))
    kind, body = listener._read_message()
    assert kind == 'A' and (body.int32(), body.cstring(), body.cstring()) == (last.backend_pid, 'timeout_quiet', 'awake')
    assert ok(listener.query('select 1'))[0].rows == [['1']]
    # With a timeout as well, the listener hears and is ended in time.
    ok(listener.query("set idle_session_timeout = '7s'"))
    ended(listener, *IDLE, 6.5, 9.0)
    ok(copier.query('drop table timeout_t'))

print('idle session, idle transaction and transaction timeouts passed')
