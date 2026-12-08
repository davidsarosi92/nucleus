#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""Sync measured (PLAN.md §M16.7 Y5).

    python3 bench/sync.py --nucleus target/release/nucleus [--rows 10000]
        [--lib target/release/libnucleus_embedded.dylib]

A server (the given binary, `--history 1h`) with a table `t (id int
PRIMARY KEY, g int, n int, v text)` of --rows rows; a device, a database
in this process (the embedded edition, through the Python driver), with
two shapes: `SELECT * FROM t`, and `SELECT * FROM w` of a table the
writes go to.  Each round on a server and a device of its own.
Measured, in ms:
- `round, nothing to send`: a whole round (`SYNC REQUEST`, `SYNC $1`,
  `SYNC APPLY $1`) with no change on either side — the median of 200;
- `round, 1,000 rows changed`: a round after one commit on the server
  that updated 1,000 of the shape's rows;
- `reconnect after 10,000 writes`: the device inserted 10,000 rows
  offline (one statement); the rounds until all are answered (1,000
  writes a request);
- `10,000 inserts, shape's table` and `…, a plain table`: the device's
  insert itself, with its writes captured into the outbox and without,
  so the capture's cost.
Each case the median of five such rounds; every result checked.  Every time
is printed as an `@metric` line too, for `bench/method.py run`.
"""

import argparse
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "drivers", "python"))
sys.path.insert(0, HERE)

import method  # noqa: E402
import nucleus  # noqa: E402

ROUNDS = 5


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def connect(url):
    for _ in range(120):
        try:
            return nucleus.connect(url)
        except Exception:
            time.sleep(0.25)
    raise SystemExit("no server")


def timed(f):
    t = time.perf_counter()
    f()
    return time.perf_counter() - t


def count(c, sql):
    return c.query(sql)[-1].rows[0][0]


def one_round(args, cases):
    """A round on a server and a device of their own, so that each starts
    alike (a kept history makes the versions of rows written before part
    of every later read)."""
    work = tempfile.mkdtemp(prefix="nucleus-sync-")
    port = free_port()
    url = f"nucleus://nucleus:nucleus@127.0.0.1:{port}/nucleus"
    server_proc = subprocess.Popen(
        [args.nucleus, "server", os.path.join(work, "db"), "--listen", f"127.0.0.1:{port}", "--history", "1h"],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        server = connect(url)
        server.execute("CREATE TABLE t (id int PRIMARY KEY, g int NOT NULL, n int NOT NULL, v text)")
        server.execute(f"INSERT INTO t SELECT x, x % 10, 0, md5(x::text) FROM generate_series(1, {args.rows}) x")
        server.execute("CREATE TABLE w (id int PRIMARY KEY, g int NOT NULL, n int NOT NULL, v text)")
        device = nucleus.connect("file:" + os.path.join(work, "device"))
        device.execute("CREATE TABLE plain (id int PRIMARY KEY, g int NOT NULL, n int NOT NULL, v text)")
        device.execute("SYNC SHAPE all_t AS SELECT * FROM t")
        device.execute("SYNC SHAPE all_w AS SELECT * FROM w")
        device.sync(server)
        assert count(device, "SELECT count(*) FROM t") == args.rows
        idle = [timed(lambda: device.sync(server)) for _ in range(200)]
        cases.setdefault("round, nothing to send", []).append(method.median(idle))
        changed = []
        for _ in range(5):
            server.execute("UPDATE t SET n = n + 1 WHERE id <= 1000")
            changed.append(timed(lambda: device.sync(server)))
        assert count(device, "SELECT sum(n) FROM t") == 1000 * 5
        cases.setdefault("round, 1,000 rows changed", []).append(method.median(changed))
        ins = "INSERT INTO {} SELECT x, x % 10, 0, md5(x::text) FROM generate_series(1, 10000) x"
        cases.setdefault("10,000 inserts, a plain table", []).append(
            timed(lambda: device.execute(ins.format("plain"))))
        cases.setdefault("10,000 inserts, shape's table", []).append(
            timed(lambda: device.execute(ins.format("w"))))
        assert device.sync_pending() == 10_000
        cases.setdefault("reconnect after 10,000 writes", []).append(
            timed(lambda: device.sync_settle(server, 100)))
        assert device.sync_pending() == 0
        assert count(server, "SELECT count(*) FROM w") == 10_000 == count(device, "SELECT count(*) FROM w")
        assert count(device, "SELECT count(*) FROM nc_sync_refused") == 0
        device.close()
        server.close()
    finally:
        server_proc.terminate()
        server_proc.wait()
        shutil.rmtree(work, ignore_errors=True)


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--nucleus", required=True)
    a.add_argument("--rows", type=int, default=10_000)
    lib = "libnucleus_embedded." + ("dylib" if sys.platform == "darwin" else "so")
    a.add_argument("--lib", default=os.path.join(HERE, "..", "target", "release", lib))
    args = a.parse_args()
    # The device's library, found when its first database opens.
    os.environ["NUCLEUS_EMBEDDED_LIB"] = os.path.abspath(args.lib)
    cases = {}
    for _ in range(ROUNDS):
        one_round(args, cases)
    print(f"rows {args.rows}; the median of {ROUNDS} rounds, ms")
    for name, t in cases.items():
        method.emit(name, [x * 1000 for x in t], unit="ms", system="nucleus", phase="warm")
        print(f"{name:32} {method.median(t) * 1000:10.3f}")


if __name__ == "__main__":
    main()
