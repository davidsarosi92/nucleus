#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""Live queries measured (PLAN.md §M16.6 S5).

    python3 bench/live.py --nucleus target/release/nucleus [--rows 10000]

A table `t (id int PRIMARY KEY, g int, n int, v text)` of --rows rows,
`g` = `id % 100`; each commit updates one row of `g = 7` (its `v`, and
`n` by one).  Two queries:
- `filter`: `SELECT id, v FROM t WHERE g = 7` — kept by the rows a
  commit wrote (applied);
- `group`: `SELECT g, count(*), sum(n) FROM t GROUP BY g` — run whole
  after a commit, the run shared by its subscribers.

Measured, as the median of the commits' times (200 commits, 50 for 100
subscribers) and of five such rounds:
- `delivered (n)`: from the commit's `UPDATE` sent to the last of n
  subscribers (each its own connection, waiting in `CHANGES … WAIT`)
  holding its batch: 1, 10 and 100 subscribers;
- `commit`: the same `UPDATE` with no subscriber, the floor;
- `query`: the query run once by a client after a commit — what each
  subscriber would pay to poll it.
nucleus as a server of the given binary, the Python client's clock;
every result checked against the query.  Every time is printed as an
`@metric` line too, for `bench/method.py run`.
"""

import argparse
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "drivers", "python"))
sys.path.insert(0, HERE)

import method  # noqa: E402
import nucleus  # noqa: E402

QUERIES = {
    "filter": "SELECT id, v FROM t WHERE g = 7",
    "group": "SELECT g, count(*), sum(n) FROM t GROUP BY g",
}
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


def delivered(url, query, n, commits, writer, ids):
    """Per commit, seconds from the UPDATE sent to the last of n
    subscribers holding its batch."""
    subs = []
    for _ in range(n):
        c = nucleus.connect(url)
        subs.append((c, c.subscribe(query)))
    got = [0] * n
    times = []
    start = threading.Barrier(n + 1)
    end = threading.Barrier(n + 1)
    stop = False

    def wait(i):
        c, s = subs[i]
        while True:
            start.wait()
            if stop:
                return
            while not s.changes(10_000):
                pass
            got[i] = time.perf_counter()
            end.wait()

    threads = [threading.Thread(target=wait, args=(i,)) for i in range(n)]
    for t in threads:
        t.start()
    for k in range(commits):
        start.wait()
        # The subscribers are in their wait (or about to be: a commit
        # before it is answered at once).
        time.sleep(0.002)
        sent = time.perf_counter()
        writer.execute("UPDATE t SET v = $1, n = n + 1 WHERE id = $2", [f"c{k}", ids[k % len(ids)]])
        end.wait()
        times.append(max(got) - sent)
    stop = True
    start.wait()
    for t in threads:
        t.join()
    want = sorted(writer.execute(query).rows)
    for c, s in subs:
        assert sorted(s.rows) == want, query
        s.close()
        c.close()
    return times


def commit_alone(writer, commits, ids):
    times = []
    for k in range(commits):
        time.sleep(0.002)
        sent = time.perf_counter()
        writer.execute("UPDATE t SET v = $1, n = n + 1 WHERE id = $2", [f"a{k}", ids[k % len(ids)]])
        times.append(time.perf_counter() - sent)
    return times


def query_after(writer, reader, query, commits, ids):
    times = []
    for k in range(commits):
        writer.execute("UPDATE t SET v = $1, n = n + 1 WHERE id = $2", [f"q{k}", ids[k % len(ids)]])
        time.sleep(0.002)
        sent = time.perf_counter()
        reader.execute(query)
        times.append(time.perf_counter() - sent)
    return times


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--nucleus", required=True)
    a.add_argument("--rows", type=int, default=10_000)
    args = a.parse_args()
    work = tempfile.mkdtemp(prefix="nucleus-live-")
    port = free_port()
    url = f"nucleus://nucleus:nucleus@127.0.0.1:{port}/nucleus"
    server = subprocess.Popen([args.nucleus, "server", os.path.join(work, "db"), "--listen", f"127.0.0.1:{port}"],
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    cases = {}
    try:
        writer = connect(url)
        reader = nucleus.connect(url)
        writer.execute("CREATE TABLE t (id int PRIMARY KEY, g int NOT NULL, n int NOT NULL, v text)")
        writer.execute(f"INSERT INTO t SELECT x, x % 100, 0, md5(x::text) FROM generate_series(1, {args.rows}) x")
        ids = [i for i in range(1, args.rows + 1) if i % 100 == 7]
        for _ in range(ROUNDS):
            cases.setdefault("commit", []).append(method.median(commit_alone(writer, 200, ids)))
            for name, q in QUERIES.items():
                for n in (1, 10, 100):
                    t = delivered(url, q, n, 50 if n == 100 else 200, writer, ids)
                    cases.setdefault(f"{name}: delivered ({n})", []).append(method.median(t))
                cases.setdefault(f"{name}: query", []).append(
                    method.median(query_after(writer, reader, q, 200, ids)))
        reader.close()
        writer.close()
    finally:
        server.terminate()
        server.wait()
        shutil.rmtree(work, ignore_errors=True)
    print(f"rows {args.rows}; per commit, the median of {ROUNDS} rounds' medians, ms")
    for name, t in cases.items():
        method.emit(name, [x * 1000 for x in t], unit="ms", system="nucleus", phase="warm")
        print(f"{name:24} {method.median(t) * 1000:8.3f}")


if __name__ == "__main__":
    main()
