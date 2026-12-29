"""Many sessions that do nothing but one read by key each, one after the other.
From some number on the server does them for many sessions on one thread, and
nobody may be able to tell: no answer goes to another session, each session
keeps its own rights, and whatever else it is sent or happens to it comes out
as it would alone. Runs by itself too: shared_reads.py PORT."""
import os
from pathlib import Path
import random
import select
import socket
import struct
import sys
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'e2e'))
import pgclient
from protocol import bind, execute, parse, portal, simple, sync, together

CPUS = len(os.sched_getaffinity(0)) if hasattr(os, 'sched_getaffinity') else os.cpu_count() or 1
SESSIONS = min(90, max(64, CPUS // 4 * 16 + 24))  # The server allows 100, and shares reads from CPUs / 4 * 16 on.
ROWS = 400
FORMS = [  # What each kind of session asks for, and what the row with key n has.
    ('select s from shared_a where id = $1', lambda n, own: [b'a%d' % n]),
    ('select id, s from shared_b where id = $1', lambda n, own: [n, b'b%d' % n]),
    ('select s, n, id from shared_a where id = $1', lambda n, own: [b'a%d' % n, None if n % 7 == 0 else n * 10, n]),
    ('select s from shared_rows where id = $1', lambda n, own: [b'r%d' % n] if n % 8 == own else None),
]


def messages(data):
    """The whole messages at the start of `data`, and how long they are."""
    out, at = [], 0
    while len(data) - at >= 5:
        length = struct.unpack_from('!I', data, at + 1)[0] + 1
        if len(data) - at < length:
            break
        out.append((bytes(data[at:at + 1]), bytes(data[at + 5:at + length])))
        at += length
    return out, at


class Reader:
    def __init__(self, addr, i):
        self.i, self.role = i, 'shared_%d' % i
        self.sql, self.row = FORMS[i % len(FORMS)]
        self.own, self.binary, self.describe = i // 4 % 8, i % 3 == 0, i % 5 != 0
        self.c = pgclient.connect(*addr, user=self.role)
        self.pid, self.sock, self.data = self.c.backend_pid, self.c.sock, bytearray()
        if self.sock.family != getattr(socket, 'AF_UNIX', None):
            self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.sock.settimeout(20)
        self.reads = 0
        self.send(parse(self.sql, 'read', [23]), sync)
        assert [k for k, _ in self.answer()] == [b'1', b'Z']

    def send(self, *all):
        self.sock.sendall(together(*all)[1])

    def ask(self, n):
        self.n = n
        self.reads += 1
        self.send(bind([b'%d' % n], 'read', results=[1] if self.binary else [0]), *([portal] if self.describe else []), execute(), sync)

    def answer(self):
        """All up to ReadyForQuery."""
        while True:
            found, _ = messages(self.data)
            for i, (kind, _) in enumerate(found):
                if kind == b'Z':
                    del self.data[:sum(len(b) + 5 for _, b in found[:i + 1])]
                    return found[:i + 1]
            more = self.sock.recv(65536)
            assert more, (self.i, 'the server has hung up', found)
            self.data += more

    def value(self, v):
        return v if v is None or isinstance(v, bytes) else struct.pack('!i', v) if self.binary else b'%d' % v

    def check(self, row=False):
        got = self.answer()
        wanted = self.row(self.n, self.own) if row is False else row
        if self.n > ROWS or self.n < 1:
            wanted = None
        shape = b'2' + (b'T' if self.describe else b'') + (b'D' if wanted else b'') + b'CZ'
        assert b''.join(k for k, _ in got) == shape, (self.i, self.sql, self.n, got)
        if wanted:
            body = b''.join(struct.pack('!i', -1) if v is None else struct.pack('!i', len(v)) + v for v in map(self.value, wanted))
            assert dict(got)[b'D'] == struct.pack('!H', len(wanted)) + body, (self.i, self.sql, self.n, got)
        if self.describe:
            assert struct.unpack('!h', dict(got)[b'T'][-2:])[0] == self.binary, got
        assert dict(got)[b'C'] == (b'SELECT 1\0' if wanted else b'SELECT 0\0'), got


def rounds(all, seconds, chance, seen=lambda r: False):
    """All ask at once, again and again, so that they are all busy."""
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        for r in all:
            r.ask(chance.randrange(-3, ROWS + 9))
        for r in all:
            r.check(seen(r))


def slept(pid):
    """How often each thread of the server has gone to sleep."""
    found = {}
    for task in Path('/proc/%d/task' % pid).iterdir():
        try:
            lines = (task / 'status').read_text().splitlines()
        except (FileNotFoundError, ProcessLookupError):
            # It ended since the threads were listed.
            continue
        found[task.name] = next(int(line.split()[1]) for line in lines if line.startswith('voluntary'))
    return found


def main(addr, eager=None):
    """`eager` is the process of a server that shares all reads that it can (--shared-reads eager)."""
    chance = random.Random(7)
    with pgclient.connect(*addr) as admin:
        def do(sql):
            for result in admin.query(sql):
                assert not result.error, (sql, result.error)
            return result.rows

        roles = ['shared_%d' % i for i in range(SESSIONS)]

        def clear():
            admin.query('drop table if exists shared_a, shared_b, shared_rows, shared_wide')
            for role in roles:
                admin.query('drop role if exists ' + role)

        clear()
        do("create table shared_a(id int primary key, s text, n int); insert into shared_a select n, 'a' || n, case when n %% 7 = 0 then null else n * 10 end from generate_series(1, %d) n; "
           "create table shared_b(id int primary key, s text); insert into shared_b select n, 'b' || n from generate_series(1, %d) n; "
           "create table shared_rows(id int primary key, s text, own int); insert into shared_rows select n, 'r' || n, n %% 8 from generate_series(1, %d) n; "
           "alter table shared_rows enable row level security; "
           "create table shared_wide(id int primary key, s text); insert into shared_wide select n, repeat(chr(64 + n), 30000) from generate_series(1, 9) n" % (ROWS, ROWS, ROWS))
        for i, role in enumerate(roles):
            table = ('shared_a', 'shared_b', 'shared_a', 'shared_rows')[i % 4]
            do('create role %s login; grant select on %s to %s' % (role, table, role))
            if i % 4 == 3:
                do('create policy own_%d on shared_rows for select to %s using (own = %d)' % (i, role, i // 4 % 8))
        all = [Reader(addr, i) for i in range(SESSIONS)]
        try:
            rounds(all, 2, chance)
            plain = [r for r in all if r.i % 4 == 0]

            # What has been committed when a read is sent, it sees.
            for k in range(60):
                do("update shared_a set s = 'v%d' where id = 5" % k)
                for r in all:
                    r.ask(5)
                for r in all:
                    r.check([b'v%d' % k] if r.i % 4 == 0 else [b'v%d' % k, 50, 5] if r.i % 4 == 2 else False)
            do("update shared_a set s = 'a5' where id = 5")

            # A right that is gone is gone for the next read, and only for that role.
            for k in range(4):
                lost = plain[k]
                do('revoke select on shared_a from ' + lost.role)
                for r in all:
                    r.ask(9)
                for r in all:
                    if r is lost:
                        got = r.answer()
                        assert [x for x, _ in got] == [b'E', b'Z'] and b'C42501\0' in got[0][1], got
                    else:
                        r.check()
                do('grant select on shared_a to ' + lost.role)
                rounds(all, 0.3, chance)

            # Nobody reads a table that somebody has locked, and the others go on.
            for _ in range(2):
                do('begin; lock table shared_a in access exclusive mode; update shared_a set s = $$locked$$ where id = 9')
                for r in all:
                    r.ask(9)
                for r in all:
                    if r.i % 4 % 2:
                        r.check()
                time.sleep(0.2)
                for r in plain:
                    r.sock.setblocking(False)
                    try:
                        raise AssertionError(('read a locked table', r.sock.recv(100)))
                    except BlockingIOError:
                        pass
                    r.sock.settimeout(20)
                do('commit')
                for r in all:
                    if r.i % 4 in (0, 2):
                        r.check([b'locked'] if r.i % 4 == 0 else [b'locked', 90, 9])
                do("update shared_a set s = 'a9' where id = 9")
                rounds(all, 0.3, chance)

            # The table changes under them, and so does the way to its rows.
            do('alter table shared_a add column more int default 3; alter table shared_b drop constraint shared_b_pkey')
            rounds(all, 0.3, chance)
            do('alter table shared_b add primary key (id); truncate shared_wide; insert into shared_wide select n, repeat(chr(64 + n), 30000) from generate_series(1, 9) n')
            rounds(all, 0.5, chance)

            # Something else in between: another statement, one in pieces, many at a time, a setting, a transaction.
            for k in range(40):
                odd = {all[(k * 11 + j) % SESSIONS]: j for j in range(6)}
                for r in all:
                    j = odd.get(r)
                    if j == 0:
                        r.send(simple('select current_user, %d' % k))
                    elif j == 1:
                        whole = together(bind([b'8'], 'read'), execute(), sync)[1]
                        r.sock.sendall(whole[:k % len(whole)])
                    elif j == 2:
                        r.send(*(m for n in range(1, 6) for m in (bind([b'%d' % n], 'read'), execute())), sync)
                    elif j == 3:
                        r.send(simple("set application_name = 'k%d'" % k))
                    elif j == 4:
                        r.send(simple('begin'))
                    elif j == 5:
                        r.send(bind([b'no number'], 'read'), execute(), sync)
                    else:
                        r.ask(k + 1)
                for r in all:
                    j = odd.get(r)
                    if j is None:
                        r.check()
                        continue
                    if j == 1:
                        r.sock.sendall(whole[k % len(whole):])
                    got = r.answer()
                    kinds = b''.join(x for x, _ in got)
                    if j == 0:
                        assert kinds == b'TDCZ' and (b'%s' % r.role.encode()) in got[1][1], got
                    elif j == 2:
                        assert kinds.count(b'2') == 5 and kinds.count(b'C') == 5 and kinds[-1:] == b'Z', got
                    elif j == 5:
                        assert kinds == b'EZ' and b'C22P02\0' in got[0][1], got
                    else:
                        assert b'E' not in kinds and kinds[-1:] == b'Z', got
                    if j == 4:
                        r.send(simple('rollback'))
                        r.answer()

            # Canceling one that waits for its client does nothing. Ending it does.
            for r in plain[:6]:
                do('select pg_cancel_backend(%d)' % r.pid)
            rounds(all, 0.3, chance)
            ended = plain[6:10]
            for r in ended:
                assert do('select pg_terminate_backend(%d, 5000)' % r.pid) == [['t']]
                r.sock.settimeout(5)
                rest = b''
                while more := r.sock.recv(4096):
                    rest += more
                assert b'C57P01\0' in rest, rest
                all.remove(r)
                rounds(all, 0.1, chance)
            # So does a client that just goes.
            gone = all.pop(4)
            gone.sock.close()
            rounds(all, 0.3, chance)
            assert do('select count(*) from pg_stat_activity where pid = %d' % gone.pid) == [['0']]

            # What is seen of them.
            state, query = do('select state, query from pg_stat_activity where pid = %d' % all[8].pid)[0]
            assert (state, query) == ('idle', all[8].sql), (state, query)

            # The threads of the sessions sleep through it, but for those that read a table with row security.
            if eager:
                old, before = slept(eager), {r: r.reads for r in all}
                rounds(all, 1.5, chance)
                own = sum(r.reads - before[r] for r in all if r.i % 4 == 3)
                shared = sum(r.reads - before[r] for r in all if r.i % 4 != 3)
                woken = sorted(n - old.get(task, 0) for task, n in slept(eager).items())[:-max(2, CPUS // 4 * 2)]
                assert sum(woken) < own * 2.2 + shared / 5, (sum(woken), own, shared)

            # Some don't take what they have asked for, and nobody waits for them.
            slow = [pgclient.connect(*addr) for _ in range(3)]
            for c in slow:
                c.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 65536)
                c.sock.sendall(together(parse('select s from shared_wide where id = $1', 'wide', [23]), sync)[1])
                got, data = [], b''
                while not got:
                    data += c.sock.recv(100)
                    got = [k for k, _ in messages(data)[0] if k == b'Z']
            taken = [bytearray() for _ in slow]

            def drink():
                # All of them at once: while one of them takes nothing, the loop below may wait for it.
                left = {c.sock: i for i, c in enumerate(slow)}
                while left:
                    ready = select.select(list(left), [], [], 20)[0]
                    assert ready, [len(t) for t in taken]
                    for s in ready:
                        i = left[s]
                        taken[i] += s.recv(1 << 20)
                        if len(taken[i]) >= 300 * (5 + 30011 + 14 + 6):
                            del left[s]
            thread = threading.Thread(target=drink)
            for k in range(300):
                # A Unix socket takes about 70 messages that nobody reads.
                if k == 50:
                    thread.start()
                for c in slow:
                    c.sock.sendall(together(bind([b'%d' % (k % 9 + 1)], 'wide'), execute(), sync)[1])
                for r in all:
                    r.ask(k % ROWS + 1)
                for r in all:
                    r.check()
            thread.join(60)
            for i in range(len(slow)):
                rows = [b for k, b in messages(taken[i])[0] if k == b'D']
                assert len(rows) == 300 and all_same(rows), i
            for c in slow:
                c.close()

            # All that was read is counted, a while later: wait for what is still to come from before.
            count = lambda: int(do("select idx_scan from pg_stat_user_tables where relname = 'shared_b'")[0][0])
            old, end = -1, time.monotonic() + 60
            while (new := count()) != old:
                assert time.monotonic() < end, (old, new)
                old = new
                time.sleep(6)  # A session that falls silent counts its last ones after 5 s.
            do('select pg_stat_reset()')
            before = sum(r.reads for r in all if r.i % 4 == 1)
            rounds(all, 1.5, chance)
            total = sum(r.reads for r in all if r.i % 4 == 1) - before
            end = time.monotonic() + 12
            while (got := count()) < total:
                assert time.monotonic() < end, (got, total)
                time.sleep(0.05)
            assert total <= got <= total + SESSIONS, (got, total)
        finally:
            for r in all:
                r.sock.close()
        time.sleep(0.2)
        clear()
    print('shared reads passed: %d sessions' % SESSIONS)


def all_same(rows):
    return all_of(row[2:] == struct.pack('!i', 30000) + bytes([65 + k % 9]) * 30000 for k, row in enumerate(rows))


all_of = all

if __name__ == '__main__':
    main(('127.0.0.1', int(sys.argv[1] if len(sys.argv) > 1 else os.environ.get('RATTLEDB_PORT', '47351'))))
