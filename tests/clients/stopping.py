"""SIGTERM and SIGINT with sessions that do something: they end with 57P01, what
they hadn't committed is gone, and the server checkpoints and exits with 0. It
starts its own server; reload.py runs it at its end. Alone:

    python3 -B tests/clients/stopping.py [port]"""
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/e2e"))
import pgclient

BIN = os.environ.get("RATTLEDB_BIN", str(ROOT / "bazel-bin/crates/rattled/rattled"))


def one(c, sql):
    r = c.query(sql).results[-1]
    assert r.error is None, r.error
    return r.rows[0][0]


def run(port):
    def connect():
        return pgclient.connect("127.0.0.1", port, timeout=60)

    with tempfile.TemporaryDirectory(dir=os.environ.get("TEST_TMPDIR")) as name:
        data, log = Path(name) / "data", Path(name) / "log"

        def start():
            with log.open("wb") as out:
                server = subprocess.Popen([BIN, "--listen", f"127.0.0.1:{port}", "--data", data], stdout=out, stderr=out)
            deadline = time.monotonic() + 60
            while "listening on" not in log.read_text():
                assert server.poll() is None and time.monotonic() < deadline, log.read_text()
                time.sleep(.01)
            return server

        server = start()
        try:
            with connect() as c:
                c.query("create table kept (i int primary key)")
            for turn, sign in enumerate([signal.SIGTERM, signal.SIGINT]):
                writer, idle, slow, waiting = [connect() for _ in range(4)]
                writer.query(f"insert into kept values ({turn})")
                writer.query(f"begin; insert into kept values ({turn + 100})")
                ends = {}

                def last(who, c, sql=None):
                    """The SQLSTATEs of the errors until the server closes the connection."""
                    ends[who] = []
                    try:
                        if sql:
                            c._send(b"Q", sql.encode() + b"\0")
                        while True:
                            kind, body = c._read_message()
                            if kind == "E":
                                ends[who].append(pgclient._fields(body)["C"])
                    except pgclient.ProtocolError as e:
                        assert "server closed the connection" in str(e), e

                threads = [threading.Thread(target=last, args=a) for a in [
                    ("slow", slow, "select count(*) from generate_series(1, 200000) a, generate_series(1, 200000) b where a # b = 7"),
                    ("waiting", waiting, f"insert into kept values ({turn + 100})")]]
                for t in threads:
                    t.start()
                deadline = time.monotonic() + 30
                while one(idle, "select count(*) from pg_stat_activity where state = 'active' and pid <> pg_backend_pid()") != "2":
                    assert time.monotonic() < deadline, "the statements didn't begin"
                    time.sleep(.01)
                time.sleep(.2)
                began = time.monotonic()
                server.send_signal(sign)
                code = server.wait(60)
                took = time.monotonic() - began
                for t in threads:
                    t.join(30)
                last("idle", idle)
                last("writer", writer)
                text = log.read_text()
                assert code == 0 and "clean shutdown" in text, (code, text)
                assert took < 5, took
                assert ends == dict.fromkeys(["idle", "slow", "waiting", "writer"], ["57P01"]), ends
                server = start()
                with connect() as c:
                    kept = one(c, "select string_agg(i::text, ' ' order by i) from kept")
                    assert kept == " ".join(map(str, range(turn + 1))), kept
            print("the server stops at once and cleanly, whatever its sessions do")
        finally:
            server.terminate()
            server.wait(60)


if __name__ == "__main__":
    run(int(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("RATTLEDB_PORT", "26793")))
