#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""Replication measured (PLAN.md §M17.5 R7).

    python3 bench/replication.py --nucleus target/release/nucleus [--seconds 5]

A primary and one replica, servers of the given binary on this machine
(127.0.0.1), each over a directory of its own; a table
`t (id bigint PRIMARY KEY, w int, v text)`.  Asynchronous replication,
then synchronous (`--sync-replicas 1`: a commit answered once the
replica applied it), each with a fresh pair; per mode:

- `commit, 1 writer`: one client's `INSERT`s, one at a time (2000), the
  median and the 99th percentile of their times;
- `commit, 8 writers`: eight clients inserting for --seconds, each its
  own connection: commits per second, the median and p99 of a commit's
  time;
- `replica lag, 8 writers`: the replica's lag in commits and in seconds
  (its metrics, `nucleus_replica_lag_commits` and `_seconds`, read every
  50 ms while the eight insert): the median and the largest;
- `caught up`: from the writers' last commit answered to the replica
  having it (its `nc_catalog.replication` row).

The replica's copy is checked against the primary's at the end of each
mode (the rows' count and the ids' sum).  The Python client's clock;
every number printed as an `@metric` line too, for `bench/method.py run`.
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
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "drivers", "python"))
sys.path.insert(0, HERE)

import method  # noqa: E402
import nucleus  # noqa: E402

WRITERS = 8
ALONE = 2000


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def connect(url):
    for _ in range(200):
        try:
            return nucleus.connect(url)
        except Exception:
            time.sleep(0.05)
    return nucleus.connect(url)


def metric(port, name):
    """A metric's value on the listener at `port` (None: not served)."""
    with urllib.request.urlopen(f"http://127.0.0.1:{port}/metrics", timeout=5) as r:
        text = r.read().decode()
    for line in text.splitlines():
        if line.startswith(name + " ") or line.startswith(name + "{"):
            return float(line.rsplit(" ", 1)[1])
    return None


def percentile(xs, p):
    s = sorted(xs)
    return s[min(len(s) - 1, int(len(s) * p))]


class Pair:
    """A primary and its replica, started; stopped by `close`."""

    def __init__(self, binary, sync):
        self.work = tempfile.mkdtemp(prefix="nucleus-replication-")
        self.p, self.mp, self.r, self.mr = free_port(), free_port(), free_port(), free_port()
        log = lambda n: open(os.path.join(self.work, n), "w")  # noqa: E731
        primary = [binary, "server", os.path.join(self.work, "p"), "--listen", f"127.0.0.1:{self.p}",
                   "--metrics", f"127.0.0.1:{self.mp}", "--replication"]
        if sync:
            primary += ["--sync-replicas", "1"]
        self.procs = [subprocess.Popen(primary, stdout=subprocess.DEVNULL, stderr=log("p.log"))]
        self.url = f"nucleus://nucleus:nucleus@127.0.0.1:{self.p}/nucleus"
        self.replica_url = f"nucleus://nucleus:nucleus@127.0.0.1:{self.r}/nucleus"
        connect(self.url).close()
        self.procs.append(subprocess.Popen(
            [binary, "server", os.path.join(self.work, "r"), "--listen", f"127.0.0.1:{self.r}",
             "--metrics", f"127.0.0.1:{self.mr}", "--replica-of", f"127.0.0.1:{self.p}", "--replica-slot", "r"],
            stdout=subprocess.DEVNULL, stderr=log("r.log")))
        until = time.time() + 60
        while True:
            try:
                if metric(self.mr, "nucleus_replica_connected") == 1.0:
                    break
            except OSError:
                pass
            if time.time() > until:
                raise SystemExit("the replica did not follow: " + open(os.path.join(self.work, "r.log")).read())
            time.sleep(0.05)

    def close(self):
        for p in self.procs:
            p.terminate()
        for p in self.procs:
            p.wait()
        shutil.rmtree(self.work, ignore_errors=True)


def caught_up(c):
    """Whether the replica applied the primary's last commit (its view,
    over `c`, logged in already: a login writes an audit record)."""
    rows = c.execute("SELECT applied, last FROM nc_catalog.replication WHERE slot = 'r'").rows
    return bool(rows) and rows[0][0] is not None and int(rows[0][0]) >= int(rows[0][1])


def alone(pair):
    c = connect(pair.url)
    times = []
    for k in range(ALONE):
        sent = time.perf_counter()
        c.execute("INSERT INTO t VALUES ($1, 0, 'alone')", [k + 1])
        times.append(time.perf_counter() - sent)
    c.close()
    return times


def under_load(pair, seconds):
    stop = threading.Event()
    times = [[] for _ in range(WRITERS)]
    lag_commits, lag_seconds = [], []
    errors = []

    def write(w):
        try:
            c = connect(pair.url)
            k = 10_000_000 * (w + 1)
            while not stop.is_set():
                k += 1
                sent = time.perf_counter()
                c.execute("INSERT INTO t VALUES ($1, $2, 'load')", [k, w])
                times[w].append(time.perf_counter() - sent)
            c.close()
        except Exception as e:  # noqa: BLE001
            errors.append(repr(e))

    def watch():
        while not stop.is_set():
            try:
                a = metric(pair.mr, "nucleus_replica_lag_commits")
                b = metric(pair.mr, "nucleus_replica_lag_seconds")
                if a is not None:
                    lag_commits.append(a)
                if b is not None:
                    lag_seconds.append(b)
            except OSError:
                pass
            time.sleep(0.05)

    poll = connect(pair.url)
    threads = [threading.Thread(target=write, args=(w,)) for w in range(WRITERS)]
    watcher = threading.Thread(target=watch)
    started = time.perf_counter()
    for t in threads:
        t.start()
    watcher.start()
    time.sleep(seconds)
    stop.set()
    for t in threads:
        t.join()
    done = time.perf_counter()
    watcher.join()
    if errors:
        raise SystemExit("writers failed: " + "; ".join(errors[:3]))
    while not caught_up(poll):
        time.sleep(0.001)
    caught = time.perf_counter() - done
    poll.close()
    all_times = [x for ts in times for x in ts]
    return all_times, len(all_times) / (done - started), lag_commits, lag_seconds, caught


def same(pair):
    a, b = connect(pair.url), connect(pair.replica_url)
    q = "SELECT count(*), sum(id) FROM t"
    want = a.execute(q).rows
    until = time.time() + 30
    while b.execute(q).rows != want:
        if time.time() > until:
            raise SystemExit(f"the replica's copy differs: {b.execute(q).rows} against {want}")
        time.sleep(0.05)
    a.close()
    b.close()


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("--nucleus", required=True)
    a.add_argument("--seconds", type=float, default=5.0)
    args = a.parse_args()
    out = []
    for mode, sync in (("async", False), ("sync", True)):
        pair = Pair(args.nucleus, sync)
        try:
            c = connect(pair.url)
            c.execute("CREATE TABLE t (id bigint PRIMARY KEY, w int, v text)")
            c.close()
            t = alone(pair)
            # (One value a run, as each figure's: a run's thousands of
            # commit times made the bootstrap over all runs take hours.)
            out.append((f"{mode}: commit, 1 writer (median)", [method.median(t) * 1000], "ms",
                        method.median(t) * 1000))
            out.append((f"{mode}: commit, 1 writer (p99)", [percentile(t, 0.99) * 1000], "ms",
                        percentile(t, 0.99) * 1000))
            t, rate, lc, ls, caught = under_load(pair, args.seconds)
            out.append((f"{mode}: commits/s, {WRITERS} writers", [rate], "1/s", rate))
            out.append((f"{mode}: commit, {WRITERS} writers (median)", [method.median(t) * 1000], "ms",
                        method.median(t) * 1000))
            out.append((f"{mode}: commit, {WRITERS} writers (p99)", [percentile(t, 0.99) * 1000], "ms",
                        percentile(t, 0.99) * 1000))
            if lc:
                out.append((f"{mode}: replica lag, commits (median)", [method.median(lc)], "commits",
                            method.median(lc)))
                out.append((f"{mode}: replica lag, commits (max)", [max(lc)], "commits", max(lc)))
            if ls:
                out.append((f"{mode}: replica lag, s (max)", [max(ls)], "s", max(ls)))
            out.append((f"{mode}: caught up after the load", [caught * 1000], "ms", caught * 1000))
            same(pair)
        finally:
            pair.close()
    print(f"a primary and a replica on this machine; {WRITERS} writers for {args.seconds} s")
    for name, values, unit, shown in out:
        method.emit(name, values, unit=unit, system="nucleus", phase="warm")
        print(f"{name:44} {shown:12.3f} {unit}")


if __name__ == "__main__":
    main()
