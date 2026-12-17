#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""A release's corpus (PLAN.md §M29 U6): databases its own binary wrote,
every feature used, kept with the release; every later build opens them
and must answer as the writing build did (PostgreSQL's buildfarm and
RocksDB's format tests keep old builds' files so).

    scripts/corpus.py write <nucleus> <corpus.tar.gz>
        this build's corpus: the databases and the answers it gives
    scripts/corpus.py check <nucleus> <corpus.tar.gz | dir>...
        each corpus opened (upgraded) by this build, every answer compared

The databases (each in its own directory of the archive):
  embedded/   written through `nucleus sql <dir>`, closed cleanly, its
              root key the database's own (beside it)
  user-key/   the same under a root key the owner gives (in MANIFEST)
  killed/     written through a server killed (SIGKILL) at the end: its
              last commits in the WAL alone, replayed at the next open
  cluster/    three nodes' directories, SQL on the cluster's ranges,
              stopped (SIGTERM) one after another; started again at the
              ports it was written at (its nodes know each other so)

The SQL is scripts/corpus/features.sql (cluster.sql on the cluster), the
questions scripts/corpus/checks.sql (cluster-checks.sql), one a line;
each answer is the first row's first value.  Every wait is bounded.
"""

import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
HERE = os.path.join(ROOT, "scripts", "corpus")
# A root key the owner gives (64 hex digits): the corpus's, not secret.
USER_KEY = "c0" * 32
KEY_VAR = "NUCLEUS_CORPUS_ROOT_KEY"
TIMEOUT = 120


def die(msg):
    sys.exit(f"corpus: {msg}")


def lines(name):
    with open(os.path.join(HERE, name), encoding="utf-8") as f:
        return [l.rstrip("\n") for l in f if l.strip() and not l.startswith("--")]


def script(name):
    with open(os.path.join(HERE, name), encoding="utf-8") as f:
        return f.read()


def run(nucleus, args, stdin="", env=None, check=True):
    e = dict(os.environ)
    e.update(env or {})
    p = subprocess.run([nucleus, *args], input=stdin, capture_output=True,
                       text=True, env=e, timeout=TIMEOUT)
    out = p.stdout + p.stderr
    if check and (p.returncode != 0 or "ERROR" in out):
        die(f"nucleus {' '.join(args)} failed:\n{out}")
    return out


def answer(out):
    """The first row's first value of `nucleus sql`'s table."""
    rows = out.splitlines()
    return rows[2].strip() if len(rows) > 2 else ""


def free_ports(n):
    socks = [socket.socket() for _ in range(n)]
    for s in socks:
        s.bind(("127.0.0.1", 0))
    ports = [s.getsockname()[1] for s in socks]
    for s in socks:
        s.close()
    return ports


class Server:
    """A `nucleus server`, its log in `log`; up once it says it listens."""

    def __init__(self, nucleus, args, log, env=None):
        e = dict(os.environ)
        e.update(env or {})
        self.log = log
        self.f = open(log, "w")
        self.p = subprocess.Popen([nucleus, "server", *args], stdout=self.f,
                                  stderr=subprocess.STDOUT, env=e)

    def wait_listening(self):
        end = time.time() + TIMEOUT
        while time.time() < end:
            if self.p.poll() is not None:
                die(f"the server stopped:\n{open(self.log).read()}")
            if " listening on " in open(self.log).read():
                return
            time.sleep(0.1)
        die(f"the server did not listen in {TIMEOUT} s:\n{open(self.log).read()}")

    def stop(self, sig):
        if self.p.poll() is None:
            self.p.send_signal(sig)
        try:
            self.p.wait(timeout=TIMEOUT)
        except subprocess.TimeoutExpired:
            self.p.kill()
            self.p.wait(timeout=TIMEOUT)
        self.f.close()


def local_answers(nucleus, db, checks, env=None, key_args=()):
    return [answer(run(nucleus, ["sql", db, *key_args, "-c", q], env=env)) for q in checks]


def remote_answers(nucleus, at, checks):
    return [answer(run(nucleus, ["sql", "-h", at, "-c", q])) for q in checks]


def cluster_up(nucleus, root, ports):
    """The cluster's three nodes started (made first if `root` has none);
    SQL on the cluster at each node's own port."""
    at = [f"127.0.0.1:{p}" for p in ports[:3]]
    sql = [f"127.0.0.1:{p}" for p in ports[3:]]
    node = lambda i: os.path.join(root, f"n{i}")
    if not os.path.exists(node(0)):
        run(nucleus, ["cluster", "init", node(0), "--address", at[0], "--locality", "zone=a"])
    servers = []
    for i in range(3):
        args = [node(i), "--listen", at[i], "--locality", f"zone={'abc'[i]}",
                "--cluster-sql", sql[i]]
        if i > 0:
            args += ["--join", at[0]]
        servers.append(Server(nucleus, args, os.path.join(root, f"n{i}.log")))
    for s in servers:
        s.wait_listening()
    # Every range on all three before SQL (a bounded wait).
    end = time.time() + TIMEOUT
    while time.time() < end:
        out = run(nucleus, ["sql", "-h", at[0], "-c",
                            "SELECT count(*) FROM nc_catalog.nodes"], check=False)
        if answer(out) == "3":
            break
        time.sleep(0.5)
    else:
        logs = "\n".join(open(s.log).read()[-1500:] for s in servers)
        for s in servers:
            s.stop(signal.SIGKILL)
        die(f"the cluster's three nodes not seen in time; the last answer:\n{out}\n{logs}")
    return servers, sql


def write(nucleus, archive):
    work = tempfile.mkdtemp(prefix="nucleus-corpus-")
    try:
        c = os.path.join(work, "corpus")
        os.makedirs(c)
        version = run(nucleus, ["--version"]).strip()
        features, checks = script("features.sql"), lines("checks.sql")
        # embedded/ and user-key/: through `nucleus sql <dir>`.
        for name, env, key_args in [
            ("embedded", None, ()),
            ("user-key", {KEY_VAR: USER_KEY}, ("--root-key-env", KEY_VAR)),
        ]:
            db = os.path.join(c, name, "db")
            os.makedirs(os.path.dirname(db))
            run(nucleus, ["sql", db, *key_args], stdin=features, env=env)
        # killed/: a server killed after its last commit.
        ports = free_ports(1)
        db = os.path.join(c, "killed", "db")
        os.makedirs(os.path.dirname(db))
        s = Server(nucleus, [db, "--listen", f"127.0.0.1:{ports[0]}"],
                   os.path.join(work, "killed.log"))
        s.wait_listening()
        run(nucleus, ["sql", "-h", f"127.0.0.1:{ports[0]}"], stdin=features)
        s.stop(signal.SIGKILL)
        # cluster/: SQL on three nodes' ranges.
        root = os.path.join(c, "cluster")
        os.makedirs(root)
        # (Its nodes know each other by address: started again at the same.)
        ports = free_ports(6)
        servers, sql = cluster_up(nucleus, root, ports)
        run(nucleus, ["sql", "-h", sql[0]], stdin=script("cluster.sql"))
        for s in reversed(servers):
            s.stop(signal.SIGTERM)
        for f in os.listdir(root):
            if f.endswith(".log"):
                os.remove(os.path.join(root, f))
        # The answers, from a copy (opening may change what it opens).
        answers = {}
        probe = os.path.join(work, "probe")
        shutil.copytree(c, probe)
        answers["embedded"] = local_answers(nucleus, os.path.join(probe, "embedded", "db"), checks)
        answers["user-key"] = local_answers(nucleus, os.path.join(probe, "user-key", "db"), checks,
                                            {KEY_VAR: USER_KEY}, ("--root-key-env", KEY_VAR))
        answers["killed"] = local_answers(nucleus, os.path.join(probe, "killed", "db"), checks)
        servers, sql = cluster_up(nucleus, os.path.join(probe, "cluster"), ports)
        try:
            answers["cluster"] = remote_answers(nucleus, sql[1], lines("cluster-checks.sql"))
        finally:
            for s in reversed(servers):
                s.stop(signal.SIGTERM)
        for name, a in answers.items():
            if not all(a):
                die(f"{name}: a question without an answer: {a}")
        manifest = {"version": version, "user_key": USER_KEY, "cluster_ports": ports,
                    "answers": answers,
                    "checks": checks, "cluster_checks": lines("cluster-checks.sql")}
        with open(os.path.join(c, "MANIFEST.json"), "w") as f:
            json.dump(manifest, f, indent=1, ensure_ascii=False)
        with tarfile.open(archive, "w:gz") as t:
            t.add(c, arcname="corpus")
        print(f"corpus: {archive} written by {version.splitlines()[0]}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def check(nucleus, source):
    work = tempfile.mkdtemp(prefix="nucleus-corpus-check-")
    try:
        if os.path.isdir(source):
            c = os.path.join(work, "corpus")
            shutil.copytree(source, c)
        else:
            with tarfile.open(source) as t:
                t.extractall(work, filter="data")
            c = os.path.join(work, "corpus")
        m = json.load(open(os.path.join(c, "MANIFEST.json"), encoding="utf-8"))
        got = {
            "embedded": local_answers(nucleus, os.path.join(c, "embedded", "db"), m["checks"]),
            "user-key": local_answers(nucleus, os.path.join(c, "user-key", "db"), m["checks"],
                                      {KEY_VAR: m["user_key"]}, ("--root-key-env", KEY_VAR)),
            "killed": local_answers(nucleus, os.path.join(c, "killed", "db"), m["checks"]),
        }
        ports = m["cluster_ports"]
        for p in ports:
            with socket.socket() as t:
                # (As the server binds: a port in TIME_WAIT is free.)
                t.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                try:
                    t.bind(("127.0.0.1", p))
                except OSError:
                    die(f"port {p}, the corpus's cluster's, is taken: free it, then check again")
        servers, sql = cluster_up(nucleus, os.path.join(c, "cluster"), ports)
        try:
            got["cluster"] = remote_answers(nucleus, sql[2], m["cluster_checks"])
        finally:
            for s in reversed(servers):
                s.stop(signal.SIGTERM)
        bad = []
        for name, want in m["answers"].items():
            qs = m["cluster_checks"] if name == "cluster" else m["checks"]
            for q, w, g in zip(qs, want, got[name]):
                if w != g:
                    bad.append(f"  {name}: {q}\n    written: {w}\n    now:     {g}")
        written_by = m["version"].splitlines()[0]
        if bad:
            die(f"{source} (written by {written_by}) answers differently:\n" + "\n".join(bad))
        n = sum(len(a) for a in got.values())
        print(f"corpus: {source} (written by {written_by}): {n} answers the same")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main():
    a = sys.argv[1:]
    if len(a) >= 3 and a[0] == "write":
        write(os.path.abspath(a[1]), os.path.abspath(a[2]))
    elif len(a) >= 3 and a[0] == "check":
        for s in a[2:]:
            check(os.path.abspath(a[1]), os.path.abspath(s))
    else:
        die(__doc__)


if __name__ == "__main__":
    main()
