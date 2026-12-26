"""What connections cost: a login, the memory of an idle one, and the CPU time of idle ones.

    python3 -B tests/bench/connections.py --binary PATH [--port N] [login] [memory] [idle]
    python3 -B tests/bench/connections.py --postgres PORT PID   [login] [memory] [idle]

The first form starts that rattledb server itself, on an empty directory in memory, and stops it. The
second measures a PostgreSQL that runs on this machine already: PID is its postmaster's. It needs
`max_connections` of 1100, the superuser `rattledb`, and in pg_hba.conf `scram-sha-256` for the role
`bench_scram` and `trust` for the others. The script creates that role and the tables `bench_1` to
`bench_12`, and drops them at the end. Linux only, since it reads /proc.

login   connect, start up, `select 1`, disconnect: median and p99, with 1 and 16 clients, `trust` and
        SCRAM, alone and beside 8 sessions that run `select 1` all the time. The server's CPU time for each
        login comes with the measurements without those sessions, whose own time couldn't be told apart.
memory  for each number of sessions, what the server holds more than without any. PostgreSQL's is the sum
        of what its backends have for themselves (Private_* in smaps_rollup); rattledb is one process, so
        there it's what that has gained. `used` sessions ran statements over 12 tables, `large` ones also
        read a result of 4 MB, `new` ones only logged in.
idle    the server's CPU time over 20 s with 1,000 used sessions, and with 1,000 that also LISTEN.

The client is several processes with prepared bytes and plain sockets, so that it isn't what is measured.
SCRAM's 4,096 rounds are the client's work. It does them once for a salt, as connection pools do.
"""
import base64, hashlib, hmac, multiprocessing, os, shutil, signal, socket, struct, subprocess, sys, tempfile, time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "e2e"))
import pgclient

TICK = os.sysconf("SC_CLK_TCK")
TABLES = 12
PASSWORD = b"bench"


def message(kind, body): return kind + struct.pack(">I", len(body) + 4) + body


def startup(user):
    body = struct.pack(">I", 196608) + b"user\0" + user + b"\0database\0rattledb\0application_name\0bench\0\0"
    return struct.pack(">I", len(body) + 4) + body


QUERY = message(b"Q", b"select 1\0")
END = message(b"X", b"")


class Wire:
    """A socket and what has arrived on it."""
    def __init__(self, port):
        self.sock = socket.create_connection(("127.0.0.1", port), 60)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.buf = b""

    def next(self):
        while True:
            if len(self.buf) >= 5:
                size = struct.unpack_from(">I", self.buf, 1)[0] + 1
                if len(self.buf) >= size:
                    kind, body = self.buf[:1], self.buf[5:size]
                    self.buf = self.buf[size:]
                    if kind == b"E": raise SystemExit("error: " + body.decode(errors="replace").replace("\0", " "))
                    return kind, body
            got = self.sock.recv(1 << 16)
            if not got: raise SystemExit("the server closed the connection")
            self.buf += got

    def ready(self):
        """Read to ReadyForQuery."""
        while self.next()[0] != b"Z": pass

    def run(self, sql):
        self.sock.sendall(message(b"Q", sql.encode() + b"\0")); self.ready()


salted = {}


def login(port, user):
    """A session that has logged in."""
    w = Wire(port)
    w.sock.sendall(startup(user))
    while True:
        kind, body = w.next()
        if kind == b"Z": return w
        if kind != b"R": continue
        code = struct.unpack_from(">I", body)[0]
        if code == 10:
            bare = b"n=,r=" + base64.b64encode(os.urandom(18))
            first = b"n,," + bare
            w.sock.sendall(message(b"p", b"SCRAM-SHA-256\0" + struct.pack(">I", len(first)) + first))
        elif code == 11:
            challenge = body[4:]
            fields = dict(f.split(b"=", 1) for f in challenge.split(b","))
            key = (fields[b"s"], int(fields[b"i"]))
            if key not in salted: salted[key] = hashlib.pbkdf2_hmac("sha256", PASSWORD, base64.b64decode(key[0]), key[1])
            client = hmac.digest(salted[key], b"Client Key", "sha256")
            last = b"c=biws,r=" + fields[b"r"]
            signature = hmac.digest(hashlib.sha256(client).digest(), bare + b"," + challenge + b"," + last, "sha256")
            proof = base64.b64encode(bytes(a ^ b for a, b in zip(client, signature)))
            w.sock.sendall(message(b"p", last + b",p=" + proof))


def visitor(port, user, seconds, gate, queue):
    """Log in again and again."""
    w = login(port, user); w.sock.close()
    gate.wait()
    times, end = [], time.perf_counter() + seconds
    while True:
        t = time.perf_counter()
        w = login(port, user)
        w.sock.sendall(QUERY); w.ready()
        w.sock.sendall(END); w.sock.close()
        now = time.perf_counter()
        times.append(now - t)
        if now > end: break
    queue.put(times)


def busy(port, stop):
    w = login(port, b"rattledb")
    while not stop.is_set():
        for _ in range(100): w.sock.sendall(QUERY); w.ready()


def used(w, how):
    """What a session of an application might have done before it sits idle."""
    for i in range(1, TABLES + 1):
        w.run(f"select a, b, c from bench_{i} where a = {i * 7}")
        w.run(f"select c, count(*), sum(b) from bench_{i} where a > 200 group by c order by c")
    w.run("select x.a, y.b from bench_1 x join bench_2 y on y.a = x.a where x.b < 50 order by y.b desc limit 10")
    w.run("begin"); w.run("update bench_3 set b = b where a = 5"); w.run("rollback")
    for i in range(1, 5):
        sql = b"select b, c from bench_%d where a = $1" % i
        w.sock.sendall(message(b"P", b"s%d\0" % i + sql + b"\0\0\0") + message(b"B", b"\0s%d\0" % i + struct.pack(">HHI", 0, 1, 2) + b"42" + b"\0\0")
                       + message(b"E", b"\0\0\0\0\0") + message(b"S", b"")); w.ready()
    if how == "listen": w.run("listen bench")
    if how == "large": w.run("select a, repeat(c, 100) from bench_1, generate_series(1, 4) order by a")


def holder(port, count, how, opened, stop):
    held = [login(port, b"rattledb") for _ in range(count)]
    if how != "new":
        for w in held: used(w, how)
    opened.wait(); stop.wait()


def fields(pid):
    return [int(x) for x in open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()[1:]]


def children(pid):
    out = []
    for p in os.listdir("/proc"):
        if p.isdigit():
            try:
                if fields(p)[0] == pid: out.append(int(p))
            except OSError: pass
    return out


def private(pid):
    """KiB that only this process has."""
    return sum(int(l.split()[1]) for l in open(f"/proc/{pid}/smaps_rollup") if l.startswith("Private_"))


class Server:
    def __init__(self, port, pid, forks): self.port, self.pid, self.forks = port, pid, forks

    def cpu(self):
        """Seconds so far, with those of backends that have ended."""
        total = 0
        for p in [self.pid] + (children(self.pid) if self.forks else []):
            try: f = fields(p)
            except OSError: continue
            total += sum(f[10:14]) if self.forks else f[10] + f[11]
        return total / TICK

    def memory(self):
        if not self.forks: return private(self.pid)
        return sum(private(p) for p in children(self.pid) if b"bench 127.0.0.1" in open(f"/proc/{p}/cmdline", "rb").read()
                   or b"rattledb rattledb" in open(f"/proc/{p}/cmdline", "rb").read())

    def threads(self): return len(children(self.pid)) if self.forks else len(os.listdir(f"/proc/{self.pid}/task"))


def prepare(port):
    c = pgclient.connect("127.0.0.1", port, timeout=120)
    run = lambda sql: c.query(sql)
    for i in range(1, TABLES + 1):
        run(f"drop table if exists bench_{i}")
        run(f"create table bench_{i} (a int primary key, b int not null, c text)")
        run(f"insert into bench_{i} select g, (g * 37) % 1000, 'label ' || g % 20 from generate_series(1, 1000) g")
        run(f"create index on bench_{i} (b)"); run(f"analyze bench_{i}")
    run("drop role if exists bench_scram"); run(f"create role bench_scram login password '{PASSWORD.decode()}'")
    c.close()


def clean(port):
    c = pgclient.connect("127.0.0.1", port, timeout=120)
    for i in range(1, TABLES + 1): c.query(f"drop table bench_{i}")
    c.query("drop role bench_scram"); c.close()


def logins(start, seconds):
    print(f"{'login':<8}{'clients':>8}{'beside':>8}{'median ms':>11}{'p99 ms':>9}{'per s':>8}{'cpu ms':>9}", flush=True)
    s = start()
    for others in (0, 8):
        stop = multiprocessing.Event()
        load = [multiprocessing.Process(target=busy, args=(s.port, stop), daemon=True) for _ in range(others)]
        for p in load: p.start()
        for user in (b"rattledb", b"bench_scram"):
            for clients in (1, 16):
                queue, gate = multiprocessing.Queue(), multiprocessing.Barrier(clients + 1)
                ps = [multiprocessing.Process(target=visitor, args=(s.port, user, seconds, gate, queue), daemon=True) for _ in range(clients)]
                for p in ps: p.start()
                gate.wait(60); before, t = s.cpu(), time.perf_counter()
                times = sorted(x for _ in ps for x in queue.get(timeout=120))
                took = time.perf_counter() - t
                for p in ps: p.join()
                time.sleep(.3)
                spent = f"{(s.cpu() - before) * 1000 / len(times):9.3f}" if not others else f"{'-':>9}"
                print(f"{'trust' if user == b'rattledb' else 'scram':<8}{clients:>8}{others:>8}{times[len(times) // 2] * 1000:>11.3f}"
                      f"{times[len(times) * 99 // 100] * 1000:>9.3f}{len(times) / took:>8.0f}{spent}", flush=True)
        stop.set()
        for p in load: p.join()
    s.stop()


def held(s, count, how):
    """Open so many sessions from up to 8 processes, and return what closes them."""
    parts = min(8, count) or 1
    opened, stop = multiprocessing.Barrier(parts + 1), multiprocessing.Event()
    ps = [multiprocessing.Process(target=holder, args=(s.port, count // parts, how, opened, stop), daemon=True) for _ in range(parts)] if count else []
    for p in ps: p.start()
    if ps: opened.wait(600)
    # Longer than rattledb waits before an idle session gives memory back.
    time.sleep(8)

    def close():
        stop.set()
        for p in ps: p.join()
    return close


def memory(start):
    print(f"{'sessions':<10}{'':<8}{'MB':>9}{'KB each':>9}{'threads':>9}{'after MB':>10}", flush=True)
    for count, how in ((200, "used"), (1000, "used"), (1000, "new"), (200, "large")):
        s = start()
        # What the first session costs once isn't a session's own.
        held(s, 8, how)(); time.sleep(1)
        base = s.memory()
        close = held(s, count, how)
        gained = s.memory() - base
        threads = s.threads()
        close(); time.sleep(3)
        print(f"{count:<10}{how:<8}{gained / 1024:>9.1f}{gained / count:>9.0f}{threads:>9}{(s.memory() - base) / 1024:>10.1f}", flush=True)
        s.stop()


def idle(start):
    s = start()
    for count, how in ((0, "used"), (1000, "used"), (1000, "listen")):
        close = held(s, count, how)
        time.sleep(5)
        before = s.cpu(); time.sleep(20)
        print(f"idle for 20 s with {count} {how} sessions: {(s.cpu() - before) * 1000:.0f} ms of the server's CPU time", flush=True)
        close()
    s.stop()


def main():
    args = sys.argv[1:]
    seconds, port = 4.0, 29300
    if "--seconds" in args: i = args.index("--seconds"); seconds = float(args[i + 1]); del args[i:i + 2]
    if "--port" in args: i = args.index("--port"); port = int(args[i + 1]); del args[i:i + 2]
    if args[:1] == ["--postgres"]:
        port, pid, args = int(args[1]), int(args[2]), args[3:]
        prepare(port)

        def start():
            s = Server(port, pid, True); s.stop = lambda: None
            return s
        finish = lambda: clean(port)
    elif args[:1] == ["--binary"]:
        binary, args = args[1], args[2:]

        def start():
            data = tempfile.mkdtemp(prefix="connections-", dir="/dev/shm")
            Path(data, "hba").write_text("host all bench_scram all scram-sha-256\nhost all all all trust\n")
            log = open(f"{data}/log", "w")
            child = subprocess.Popen([binary, "--listen", f"127.0.0.1:{port}", "--data", f"{data}/db", "--hba", f"{data}/hba",
                                      "--max-connections", "1100"], stdout=log, stderr=log)

            def stop():
                child.send_signal(signal.SIGTERM); child.wait(60); shutil.rmtree(data, ignore_errors=True)
            for _ in range(200):
                try: pgclient.connect("127.0.0.1", port).close(); break
                except (OSError, pgclient.ProtocolError): time.sleep(.05)
            else: stop(); raise SystemExit("the server didn't start")
            prepare(port)
            s = Server(port, child.pid, False); s.stop = stop
            return s
        finish = lambda: None
    else: raise SystemExit(__doc__)
    what = args or ["login", "memory", "idle"]
    try:
        if "login" in what: logins(start, seconds)
        if "memory" in what: memory(start)
        if "idle" in what: idle(start)
    finally: finish()


if __name__ == "__main__": main()
