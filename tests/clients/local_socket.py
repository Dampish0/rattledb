"""The Unix socket of --socket-dir: its files, who gets in by which rule, what
a session there says of itself, cancel requests, reads that sessions share, and
what a killed server leaves behind. It starts its own servers, so it runs where
rattled was built:

    python3 -B tests/clients/local_socket.py [port]"""
import os
from pathlib import Path
import pwd
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / "tests/e2e"), str(ROOT / "tests/clients")]
import pgclient
import shared_reads

BIN = os.environ.get("RATTLEDB_BIN", str(ROOT / "bazel-bin/crates/rattled/rattled"))
RDB = Path(os.environ.get("RDB_BIN", str(ROOT / "bazel-bin/crates/rdb/rdb")))
PORT = int(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("RATTLEDB_PORT", "26793"))
ME = pwd.getpwuid(os.getuid()).pw_name


class Server:
    def __init__(self, work, name, *flags, host="127.0.0.1"):
        self.log = work / f"{name}.log"
        with self.log.open("wb") as out:
            self.process = subprocess.Popen([BIN, "--listen", f"{host}:{PORT}", "--data", work / name, *flags], stdout=out, stderr=out)

    def ready(self):
        deadline = time.monotonic() + 60
        while "Unix socket" not in self.log.read_text():
            assert self.process.poll() is None and time.monotonic() < deadline, self.log.read_text()
            time.sleep(.01)
        return self

    def refused(self, *texts):
        assert self.process.wait(60) == 1
        for text in texts:
            assert text in self.log.read_text(), self.log.read_text()

    def stop(self, how=signal.SIGTERM):
        self.process.send_signal(how)
        self.process.wait(60)


def one(c, sql):
    r = c.query(sql).results[0]
    assert r.error is None, r.error
    return r.rows[0]


def message(sock):
    def exactly(n):
        data = b""
        while len(data) < n:
            more = sock.recv(n - len(data))
            assert more, "the server hung up"
            data += more
        return data
    kind = exactly(1)
    return kind, exactly(struct.unpack("!i", exactly(4))[0] - 4)


def main(work):
    folder = work / "s"
    folder.mkdir()
    path, lock = folder / f".s.PGSQL.{PORT}", folder / f".s.PGSQL.{PORT}.lock"
    here = lambda user="rattledb", **more: pgclient.connect(str(folder), PORT, user=user, **more)
    hba, users = work / "hba", work / "users"
    hba.write_text(f"local all rattledb trust\nlocal all {ME},someone peer\nlocal all alice password\n"
                   "local all barred reject\nhost all all all trust\n")
    users.write_bytes(subprocess.check_output([BIN, "--make-verifier", "alice"], input=b"secret\n"))
    flags = ("--socket-dir", folder, "--hba", hba, "--users", users, "--max-connections", "150")
    server = Server(work, "data", *flags).ready()

    def refused(user, text):
        try:
            here(user).close()
        except pgclient.ServerError as e:
            assert "28000" in str(e) and text in str(e), e
        else:
            assert False, f"{user} got in"

    try:
        assert stat.S_ISSOCK(path.stat().st_mode) and stat.S_IMODE(path.stat().st_mode) == 0o777
        assert stat.S_IMODE(lock.stat().st_mode) == 0o600
        pid, data, started, port, where = lock.read_text().splitlines()
        assert (int(pid), data, port, where) == (server.process.pid, str((work / "data").resolve()), str(PORT), str(folder))
        assert abs(int(started) - time.time()) < 100

        # What a session there says of itself.
        a = here()
        assert one(a, "select client_addr, client_port, client_hostname from pg_stat_activity where pid = pg_backend_pid()") == [None, "-1", None]
        assert one(a, "select inet_client_addr(), inet_client_port(), inet_server_addr(), inet_server_port()") == [None] * 4
        assert one(a, "select ssl from pg_stat_ssl where pid = pg_backend_pid()") == ["f"]
        assert one(a, "show unix_socket_directories") == [str(folder)]
        tcp = pgclient.connect("127.0.0.1", PORT)
        assert one(tcp, "select host(client_addr), client_port > 0 from pg_stat_activity where pid = pg_backend_pid()") == ["127.0.0.1", "t"]
        assert one(tcp, "select count(*) from pg_stat_activity where client_port = -1") == ["1"]

        # Who gets in.
        for role in {ME, "someone", "barred", "nobody"} - {"rattledb"}:
            a.query(f'create role "{role}" login')
        if ME != "rattledb":
            assert one(here(ME), "select system_user") == [f"peer:{ME}"]
        refused("someone", 'Peer authentication failed for user "someone"')
        refused("barred", 'pg_hba.conf rejects connection for host "[local]", user "barred", database "rattledb", no encryption')
        refused("nobody", 'no pg_hba.conf entry for host "[local]", user "nobody", database "rattledb", no encryption')
        pgclient.connect("127.0.0.1", PORT, user="nobody").close()
        assert one(a, "select count(*) from pg_hba_file_rules where type = 'local' and address is null and error is null") == ["4"]
        for password, reply in (b"secret", b"\0\0\0\0"), (b"wrong", None):
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(str(path))
                # There is no TLS here, but whoever asks gets an answer.
                s.sendall(struct.pack("!ii", 8, 80877103))
                assert s.recv(1) == b"N"
                body = struct.pack("!i", 196608) + b"user\0alice\0database\0rattledb\0\0"
                s.sendall(struct.pack("!i", len(body) + 4) + body)
                assert message(s) == (b"R", struct.pack("!i", 3))
                s.sendall(b"p" + struct.pack("!i", len(password) + 5) + password + b"\0")
                kind, body = message(s)
                assert (kind, body) == (b"R", reply) if reply else kind == b"E" and b"28P01" in body

        # A cancel request.
        def cancel():
            time.sleep(.3)
            with socket.socket(socket.AF_UNIX) as s:
                s.connect(str(path))
                s.sendall(struct.pack("!iiiI", 16, 80877102, a.backend_pid, a.backend_key))
                assert s.recv(1) == b""
        other = threading.Thread(target=cancel)
        other.start()
        began = time.monotonic()
        error = a.query("select pg_sleep(20)").results[0].error
        assert "57014" in str(error) and time.monotonic() - began < 10, error
        other.join()

        if RDB.exists():
            for form in ([f"{folder}:{PORT}"], ["-h", folder, "-p", str(PORT)], [f"postgresql://rattledb@/rattledb?host={folder}&port={PORT}"],
                         [f"postgresql://{str(folder).replace('/', '%2F')}:{PORT}/rattledb"]):
                assert subprocess.check_output([RDB, *form, "-c", "select client_port from pg_stat_activity where pid = pg_backend_pid()"]) == b"-1\n", form
            failed = subprocess.run([RDB, f"{folder}:{PORT}", "--sslmode", "require", "-c", "select 1"], capture_output=True)
            assert failed.returncode == 1 and b"has no TLS" in failed.stderr

        # Another server can't take the socket while this one runs, but may once it was killed.
        Server(work, "second", "--socket-dir", folder, host="127.0.0.2").refused(f'lock file "{lock}" already exists', f"Is another server (PID {pid})")
        assert one(a, "select 1") == ["1"] and one(here(), "select 1") == ["1"]
        server.stop(signal.SIGKILL)
        assert path.exists() and lock.exists()
        server = Server(work, "data", *flags).ready()
        assert one(here(), "select count(*) from pg_roles where rolname = 'someone'") == ["1"]
        assert int(lock.read_text().split()[0]) == server.process.pid
        server.stop()
        assert not path.exists() and not lock.exists()

        # What isn't a server's lock file is left for people to look at, and so is that of any living process but
        # the one that started the server, which has the number of a killed one after a restart in a container.
        living = subprocess.Popen(["sleep", "300"])
        for text, said in ("", "is empty"), ("who\n", 'bogus data in lock file'), (f"{living.pid}\n", "already exists"):
            lock.write_text(text)
            Server(work, "data", *flags).refused(said)
            assert lock.read_text() == text
        living.kill()
        living.wait()
        lock.write_text(f"{os.getpid()}\n")
        Server(work, "data", *flags).ready().stop()
        assert not lock.exists()
        Server(work, "data", "--socket-dir", "/tmp/" + "x" * 120).refused("is too long (maximum 107 bytes)")

        # Many sessions that a few threads read for.
        server = Server(work, "many", "--socket-dir", folder, "--shared-reads", "eager").ready()
        for addr in (str(folder), PORT), ("127.0.0.1", PORT):
            shared_reads.main(addr, server.process.pid)
    finally:
        if server.process.poll() is None:
            server.stop()
    print("the Unix socket: files, rules, peer, cancel, a killed server and shared reads")


def run():
    with tempfile.TemporaryDirectory(dir=os.environ.get("TEST_TMPDIR")) as name:
        main(Path(name))


if __name__ == "__main__":
    run()
