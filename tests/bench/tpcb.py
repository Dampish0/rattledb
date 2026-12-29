"""pgbench's TPC-B transaction from several clients at once, each statement prepared and sent alone.

    python3 -B tests/bench/tpcb.py --binary PATH [--port N] [--clients N] [--seconds S] [--branches N] [--accounts N]
                                   [--image BYTES] [--scratch BYTES] [--data NEWDIR] [--reads] [--waits] [--simple]

It starts that rattledb server itself, on an empty directory in memory (or NEWDIR, which must not exist),
and stops it and deletes the directory at the end. `--image` and `--scratch` are
RATTLEDB_SNAPSHOT_BYTES and RATTLEDB_SNAPSHOT_SCRATCH_BYTES: with 1048576 for both, the database has no
image in memory. `--reads` runs only the SELECT, `--simple` one UPDATE of an account without BEGIN.
`--waits` samples what the sessions wait for.

It prints transactions per second, how long they took, how long each statement did, and what the server spent.
At the end the three sums of balances and the history have to agree with what was committed. The clients
are a few processes with prepared bytes and plain sockets, so that they aren't what is measured. Linux only.
"""
import argparse, collections, multiprocessing, os, random, selectors, shutil, signal, socket, struct, subprocess, sys, tempfile, time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "e2e"))
import pgclient

SQL = {
    "begin": ("BEGIN", 0),
    "account": ("UPDATE pgbench_accounts SET abalance = abalance + $1 WHERE aid = $2", 2),
    "read": ("SELECT abalance FROM pgbench_accounts WHERE aid = $1", 1),
    "teller": ("UPDATE pgbench_tellers SET tbalance = tbalance + $1 WHERE tid = $2", 2),
    "branch": ("UPDATE pgbench_branches SET bbalance = bbalance + $1 WHERE bid = $2", 2),
    "history": ("INSERT INTO pgbench_history (tid, bid, aid, delta, mtime) VALUES ($1, $2, $3, $4, CURRENT_TIMESTAMP)", 4),
    "end": ("END", 0),
}
WHOLE = ["begin", "account", "read", "teller", "branch", "history", "end"]


def message(kind, body): return kind + struct.pack(">I", len(body) + 4) + body


def bound(name, values):
    body = b"\0" + name.encode() + b"\0" + struct.pack(">HH", 0, len(values))
    for v in values:
        v = str(v).encode()
        body += struct.pack(">I", len(v)) + v
    return message(b"B", body + struct.pack(">H", 0)) + message(b"E", b"\0" + bytes(4)) + message(b"S", b"")


class Client:
    def __init__(self, port, steps, branches, accounts, rng):
        self.c = pgclient.connect("127.0.0.1", port, timeout=120)
        self.sock, self.buf, self.steps, self.rng = self.c.sock, b"", steps, rng
        self.branches, self.accounts = branches, accounts
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        for name in steps:
            self.sock.sendall(message(b"P", name.encode() + b"\0" + SQL[name][0].encode() + b"\0\0\0") + message(b"S", b""))
            while not self.ready(): pass
        self.at, self.began, self.sent, self.failed = 0, 0.0, 0.0, None

    def ready(self):
        """Take what has arrived. Whether the answer is complete."""
        self.buf += self.sock.recv(1 << 16)
        at = 0
        while len(self.buf) >= at + 5:
            size = struct.unpack_from(">I", self.buf, at + 1)[0] + 1
            if len(self.buf) < at + size: break
            kind = self.buf[at:at + 1]
            if kind == b"E": self.failed = self.buf[at + 5:at + size].decode(errors="replace").replace("\0", " ")
            at += size
            if kind == b"Z":
                self.buf = self.buf[at:]
                return True
        self.buf = self.buf[at:]
        return False

    def send(self, now):
        name = self.steps[self.at]
        if self.at == 0:
            r = self.rng
            self.aid, self.bid = r.randint(1, self.accounts), r.randint(1, self.branches)
            self.tid, self.delta, self.began = r.randint(1, self.branches * 10), r.randint(-5000, 5000), now
        values = {"account": (self.delta, self.aid), "read": (self.aid,), "teller": (self.delta, self.tid),
                  "branch": (self.delta, self.bid), "history": (self.tid, self.bid, self.aid, self.delta)}.get(name, ())
        self.sent = now
        self.sock.sendall(bound(name, values))


def work(n, count, port, steps, branches, accounts, seconds, gate, out):
    rng = random.Random(n)
    clients = [Client(port, steps, branches, accounts, rng) for _ in range(count)]
    sel = selectors.DefaultSelector()
    for c in clients: sel.register(c.sock, selectors.EVENT_READ, c)
    gate.wait()
    now = time.perf_counter()
    end, whole, parts, errors, live = now + seconds, [], [0.0] * len(steps), collections.Counter(), len(clients)
    delta = 0
    for c in clients: c.send(now)
    while live:
        for key, _ in sel.select():
            c = key.data
            if not c.ready(): continue
            now = time.perf_counter()
            parts[c.at] += now - c.sent
            if c.failed:
                errors[c.failed[:120]] += 1
                c.failed, c.at = None, 0
                c.sock.sendall(message(b"Q", b"ROLLBACK\0"))
                while not c.ready(): pass
                c.failed = None
            else:
                c.at += 1
                if c.at == len(steps):
                    whole.append(now - c.began)
                    delta += c.delta
                    c.at = 0
            if c.at == 0 and now > end:
                sel.unregister(c.sock)
                live -= 1
            else:
                c.send(now)
    out.put((whole, parts, errors, delta))


def cpu(pid):
    f = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()
    return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--binary", required=True)
    p.add_argument("--port", type=int, default=26990)
    p.add_argument("--clients", type=int, default=64)
    p.add_argument("--seconds", type=float, default=10)
    p.add_argument("--branches", type=int, default=1000)
    p.add_argument("--accounts", type=int, default=1000000)
    p.add_argument("--image"); p.add_argument("--scratch"); p.add_argument("--data")
    p.add_argument("--reads", action="store_true"); p.add_argument("--simple", action="store_true"); p.add_argument("--waits", action="store_true")
    a = p.parse_args()
    if a.data and os.path.lexists(a.data): raise SystemExit(f"--data {a.data} exists already: name a new folder, it is deleted afterwards")
    root = a.data or tempfile.mkdtemp(prefix="tpcb.", dir="/dev/shm")
    env = dict(os.environ)
    if a.image: env["RATTLEDB_SNAPSHOT_BYTES"] = a.image
    if a.scratch: env["RATTLEDB_SNAPSHOT_SCRATCH_BYTES"] = a.scratch
    os.makedirs(root, exist_ok=True)
    log = open(f"{root}/log", "w")
    server = subprocess.Popen([a.binary, "--listen", f"127.0.0.1:{a.port}", "--data", f"{root}/data"], stdout=log, stderr=log, env=env)
    try:
        for _ in range(400):
            try: c = pgclient.connect("127.0.0.1", a.port, timeout=600); break
            except (OSError, pgclient.ProtocolError): time.sleep(.05)
        def run(sql):
            r = c.query(sql).results[-1]
            if r.error: raise SystemExit((sql, r.error))
            return r.rows
        for sql in ("CREATE TABLE pgbench_history (tid int, bid int, aid int, delta int, mtime timestamp, filler char(22))",
                    "CREATE TABLE pgbench_tellers (tid int not null, bid int, tbalance int, filler char(84))",
                    "CREATE TABLE pgbench_accounts (aid int not null, bid int, abalance int, filler char(84))",
                    "CREATE TABLE pgbench_branches (bid int not null, bbalance int, filler char(88))",
                    f"INSERT INTO pgbench_branches SELECT i, 0, '' FROM generate_series(1, {a.branches}) i",
                    f"INSERT INTO pgbench_tellers SELECT i, (i - 1) / 10 + 1, 0, '' FROM generate_series(1, {a.branches * 10}) i",
                    f"INSERT INTO pgbench_accounts SELECT i, (i - 1) % {a.branches} + 1, 0, '' FROM generate_series(1, {a.accounts}) i",
                    "ALTER TABLE pgbench_branches ADD PRIMARY KEY (bid)", "ALTER TABLE pgbench_tellers ADD PRIMARY KEY (tid)",
                    "ALTER TABLE pgbench_accounts ADD PRIMARY KEY (aid)", "CHECKPOINT"): run(sql)
        steps = ["read"] if a.reads else ["account"] if a.simple else WHOLE
        procs = min(a.clients, 6)
        gate, out = multiprocessing.Barrier(procs + 1), multiprocessing.Queue()
        ps = [multiprocessing.Process(target=work, args=(n, len(range(n, a.clients, procs)), a.port, steps, a.branches, a.accounts, a.seconds, gate, out), daemon=True)
              for n in range(procs)]
        for q in ps: q.start()
        gate.wait(120)
        before, began, waits, samples = cpu(server.pid), time.perf_counter(), collections.Counter(), 0
        while a.waits and time.perf_counter() - began < a.seconds:
            for r in run("SELECT coalesce(wait_event, '-') || ' in ' || split_part(query, ' ', 1) || ' ' || split_part(query, ' ', 2), count(*) FROM pg_stat_activity WHERE pid <> pg_backend_pid() AND state <> 'idle' GROUP BY 1"):
                waits[r[0]] += int(r[1])
            samples += 1
            time.sleep(.05)
        got = [out.get(timeout=a.seconds + 300) for _ in ps]
        took, spent = time.perf_counter() - began, cpu(server.pid) - before
        whole = sorted(t for g in got for t in g[0])
        errors = sum((g[2] for g in got), collections.Counter())
        n = max(len(whole), 1)
        at = lambda q: whole[min(int(len(whole) * q), len(whole) - 1)] * 1000 if whole else 0
        print(f"{len(whole) / took:.0f} transactions/s, {a.clients} clients; ms: median {at(.5):.2f}, p99 {at(.99):.2f}, longest {at(1):.1f}; server cpu {spent * 1000 / n:.3f} ms each")
        print("  mean ms: " + ", ".join(f"{s} {sum(g[1][i] for g in got) * 1000 / n:.3f}" for i, s in enumerate(steps)))
        if samples: print("  waiting (mean sessions): " + ", ".join(f"{k} {v / samples:.1f}" for k, v in waits.most_common(10)))
        for text, count in errors.most_common(5): print(f"  {count} x {text}")
        if not a.reads:
            delta = sum(g[3] for g in got)
            sums = {t: int(run(f"SELECT coalesce(sum({v}), 0) FROM pgbench_{t}")[0][0]) for t, v in
                    (("accounts", "abalance"), ("tellers", "tbalance"), ("branches", "bbalance"), ("history", "delta"))}
            if a.simple: sums = {"accounts": sums["accounts"]}
            else: assert int(run("SELECT count(*) FROM pgbench_history")[0][0]) == len(whole), "the history has other rows than were committed"
            assert all(v == delta for v in sums.values()), (delta, sums)
            print("  balances agree")
        for q in ps: q.join()
    finally:
        server.send_signal(signal.SIGTERM); server.wait(120)
        text = open(f"{root}/log").read()
        if "panicked" in text: print(text[-3000:])
        shutil.rmtree(root, ignore_errors=True)


main()
