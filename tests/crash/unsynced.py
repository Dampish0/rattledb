"""What a client was told is on disk: after a power loss, not only after a kill.

    python3 -B tests/crash/unsynced.py [ROUNDS] [SECONDS] [MS]

A killed server leaves all that it has written, synced or not, so a kill alone never shows an answer that came too
early. Here the kernel hands every fdatasync of the server to this program (seccomp, x86-64 only). A sync of the log
takes up to MS milliseconds, and this notes how far the log was written when it began. After each kill the log is cut
off there. The sessions, and what is checked, are those of group.py. They run three times: with images of the tables,
without, when one transaction at a time writes, and with a table that leaves no room for images, when snapshots read
the store. In the last two a transaction that changes definitions would hold up all others. RATTLED names the server.
"""
import ctypes
import fcntl
import os
import platform
import random
import select
import socket
import struct
import subprocess
import sys
import threading
import time
from pathlib import Path

import group
import lost_log
import reopen

FDATASYNC, SECCOMP = 75, 317
RECEIVE, SEND = 0xC0502100, 0xC0182101  # SECCOMP_IOCTL_NOTIF_RECV and _SEND
CONTINUE = 1
MOST = 40
BALLAST = ("create table ballast(id int primary key, t text)",
           "insert into ballast select i, repeat(md5(i::text), 8) from generate_series(1, 14000) i")
LOST = []


def supervised(gate, command):
    """Runs in the new process: gives its fdatasync calls away and becomes the server."""
    libc = ctypes.CDLL(None, use_errno=True)

    class Filter(ctypes.Structure):
        _fields_ = [("count", ctypes.c_ushort), ("code", ctypes.c_char_p)]

    # Load the number of the call, and if it is fdatasync ask the supervisor.
    code = b"".join(struct.pack("HBBI", *step) for step in
                    [(0x20, 0, 0, 0), (0x15, 0, 1, FDATASYNC), (0x06, 0, 0, 0x7FC00000), (0x06, 0, 0, 0x7FFF0000)])
    assert libc.prctl(38, 1, 0, 0, 0) == 0
    fd = libc.syscall(SECCOMP, 1, 8, ctypes.byref(Filter(4, code)))
    assert fd >= 0, os.strerror(ctypes.get_errno())
    with socket.socket(fileno=gate) as to:
        socket.send_fds(to, [b"."], [fd])
    os.close(fd)
    os.execv(command[0], command)


class Server(reopen.Server):
    """Loses what was not synced when it is killed."""

    def start(self):
        self.port = reopen.free_port()
        self.lock, self.synced, self.dead = threading.Lock(), None, False
        ours, theirs = socket.socketpair()
        command = [reopen.BINARY, "--listen", f"127.0.0.1:{self.port}", "--data", self.data, *self.options()]
        with open(self.log, "w") as out:
            self.process = subprocess.Popen([sys.executable, "-B", __file__, "--server", str(theirs.fileno()), *command],
                                            stdout=out, stderr=subprocess.STDOUT, pass_fds=[theirs.fileno()])
        theirs.close()
        with ours:
            _, fds, _, _ = socket.recv_fds(ours, 1, 1)
        assert fds, self.said()
        threading.Thread(target=self.watch, args=(fds[0], self.process), daemon=True).start()

    def watch(self, fd, process):
        poll = select.poll()
        poll.register(fd, select.POLLIN)
        while process.poll() is None:
            if not poll.poll(100):
                continue
            call = bytearray(80)
            try:
                fcntl.ioctl(fd, RECEIVE, call)
            except OSError:
                continue
            number, thread, _, _, _, _, file = struct.unpack_from("QIIiIQQ", call)
            threading.Thread(target=self.sync, args=(fd, number, f"/proc/{thread}/fd/{file}"), daemon=True).start()

    def sync(self, fd, number, link):
        def answer(flags):
            try:
                fcntl.ioctl(fd, SEND, struct.pack("QqiI", number, 0, 0, flags))
            except OSError:
                pass  # It has been killed.

        try:
            path = os.readlink(link)
            log = len(name := os.path.basename(path)) == 16 and os.path.basename(os.path.dirname(path)) == "wal"
            end = int(name, 16) + written(link) if log else 0
        except (OSError, ValueError):
            log = False
        if not log:
            return answer(CONTINUE)
        time.sleep(random.random() * MOST / 1000)
        with self.lock:
            if self.dead:
                return
            self.synced = max(self.synced or 0, end)
        answer(0)

    def stop(self):
        with self.lock:
            self.dead = True
        super().stop()
        # Without a sync since the start nobody was told of anything new.
        if self.synced is None:
            return
        ends = [int(f.name, 16) + written(f) for f in Path(self.data, "wal").iterdir() if len(f.name) == 16]
        LOST.append(max(0, max(ends) - self.synced))
        lost_log.harm(self.data, self.synced, False)
        self.synced = None


def written(path):
    """Up to where a segment has log. The rest is zeros."""
    with open(path, "rb") as f:
        return len(f.read().rstrip(b"\0"))


def main():
    global MOST
    rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 6
    seconds = float(sys.argv[2]) if len(sys.argv) > 2 else 2
    MOST = float(sys.argv[3]) if len(sys.argv) > 3 else MOST
    if platform.machine() != "x86_64":
        print("skipped: only for x86-64")
        return
    reopen.Server = Server
    for name, budget in (("with images:", None), ("without images:", "0"), ("without room:", str(1 << 20))):
        if budget:
            os.environ["RATTLEDB_SNAPSHOT_BYTES"] = os.environ["RATTLEDB_SNAPSHOT_SCRATCH_BYTES"] = budget
        LOST.clear()
        group.main(rounds, seconds, define=not budget, often=False, more=BALLAST if name == "without room:" else ())
        print(name, "bytes of log lost after each kill", LOST, flush=True)
        assert any(LOST), "nothing was ever lost, so this tests no more than a kill"


if __name__ == "__main__":
    if sys.argv[1:2] == ["--server"]:
        supervised(int(sys.argv[2]), sys.argv[3:])
    else:
        main()
