"""The suites for sessions side by side, on a server whose databases have no room in memory: neither in the images nor
in the scratch file. Their snapshots read the store itself, which others change meanwhile.

    python3 -B tests/isolation/unfit.py [--alone] [SUITE ...]

Not all of them can pass with so little: what changes definitions or outgrows the allowance of 256 KiB has the store
alone, so schedules that expect others to go on time out, and two such transactions of loads end in 40P01.

--alone is for a server that lets only one transaction write at a time then, to see what else differs.
SUITE is one of those below; without any, all of them run. Arguments for one follow it after commas, as in
schedules,--only,bulk-delete/. RATTLEDB_BIN and RATTLEDB_PORT override the defaults."""
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests/e2e"))
import pgclient

BIN = os.environ.get("RATTLEDB_BIN", str(ROOT / "bazel-bin/crates/rattled/rattled"))
PORT = int(os.environ.get("RATTLEDB_PORT", "26796"))
SUITES = {
    "schedules": ["tests/isolation/run.py", "--port", str(PORT), "--most", "1000"],
    "serializable": ["tests/isolation/serializable.py", str(PORT), "--seconds", "30"],
    "alterations": ["tests/isolation/alterations.py", str(PORT), "20"],
    "loads": ["tests/isolation/loads.py", str(PORT)],
    "exclusion": ["tests/clients/exclusion_race.py", str(PORT)],
    "e2e": ["tests/e2e/run.py", "--check", "--server", f"127.0.0.1:{PORT}"],
}
# All databases that are made get it, and are larger than both limits then.
BALLAST = ("CREATE SCHEMA ballast; CREATE TABLE ballast.stone(id int PRIMARY KEY, t text); "
           "INSERT INTO ballast.stone SELECT i, repeat(md5(i::text), 8) FROM generate_series(1, 14000) i")


def connect(database="rattledb"):
    return pgclient.connect("127.0.0.1", PORT, user="rattledb", database=database, timeout=30)


def run(c, sql):
    for r in c.query(sql).results:
        assert r.error is None, (sql[:80], r.error)
    return r.rows


def side_by_side(database):
    """Two transactions that write are open at once."""
    a, b = connect(database), connect(database)
    # Whoever commits while nobody else writes finds out that there is no room.
    run(a, "UPDATE ballast.stone SET t = t WHERE id = 3")
    for c, n in ((a, 1), (b, 2)):
        run(c, "SET statement_timeout = 2000")
        run(c, "BEGIN")
        run(c, f"UPDATE ballast.stone SET t = t WHERE id = {n}")
    for c in (a, b):
        run(c, "COMMIT")
        c.close()


def main(names):
    alone = "--alone" in names
    names = [n for n in names if n != "--alone"] or list(SUITES)
    env = dict(os.environ, RATTLEDB_SNAPSHOT_BYTES=str(1 << 20), RATTLEDB_SNAPSHOT_SCRATCH_BYTES=str(1 << 20))
    failed = []
    with tempfile.TemporaryDirectory(dir=os.environ.get("TEST_TMPDIR")) as work, open(Path(work) / "log", "wb") as log:
        server = subprocess.Popen([BIN, "--data", work + "/data", "--listen", f"127.0.0.1:{PORT}"],
                                  stdin=subprocess.DEVNULL, stdout=log, stderr=log, env=env)
        try:
            for _ in range(600):
                try:
                    connect().close()
                    break
                except (OSError, pgclient.ProtocolError):
                    assert server.poll() is None, "the server ended"
                    time.sleep(0.1)
            for database in ("template1", "rattledb"):
                c = connect(database)
                run(c, BALLAST)
                c.close()
                alone or side_by_side(database)
            for name in names:
                began = time.monotonic()
                suite, *more = name.split(",")
                code = subprocess.run([sys.executable, "-B", *SUITES[suite], *more], cwd=ROOT).returncode
                ok = not code and server.poll() is None
                print(f"{'ok  ' if ok else 'FAIL'} {name} {time.monotonic() - began:.0f}s", flush=True)
                if not ok:
                    failed.append(name)
                assert server.poll() is None, "the server ended"
                alone or side_by_side("rattledb")
            server.send_signal(signal.SIGTERM)
            assert server.wait(60) == 0
        finally:
            if server.poll() is None:
                server.kill()
            text = (Path(work) / "log").read_text(errors="replace")
            if failed or "panicked" in text:
                print(text[-3000:], file=sys.stderr)
    return failed


if __name__ == "__main__":
    sys.exit(1 if main(sys.argv[1:]) else 0)
