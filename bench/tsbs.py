#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""Time series shaped as TSBS's `cpu-only` use case, on nucleus and on
PostgreSQL (PLAN.md §M17 TS7, by §M14.31 P1's method).

    bench/tsbs.py --nucleus target/release/nucleus [--hosts 100] [--hours 24]
                  [--storage row|column|both] [--runs 5] [--timeout 600]
                  [--pg-data target/bench-pg | --psql "psql …" | --no-pg]
                  [--cache dir] [--out bench/results/tsbs.json]

The data is made here, as TSBS describes its `cpu-only` use case (the
Time Series Benchmark Suite, MIT, github.com/timescale/tsbs; its
generator is not used): --hosts hosts each reporting ten CPU metrics
every 10 s for --hours, each metric a random walk in [0, 100] of full
precision, a row a reading with its host and two of the host's tags.
The queries are TSBS's `cpu-only` query types, written once for both
systems with `date_bin` (PostgreSQL has it; nucleus has it and
`time_bucket`): single-groupby (1 or 5 metrics, 1 or 8 hosts, 1 or 12
hours, by minute), cpu-max-all (8 hosts, 8 hours, by hour),
double-groupby (all hosts, 12 hours, by hour and host; 1 or all
metrics), high-cpu (readings above 90, counted), lastpoint (each host's
latest reading) and groupby-orderby-limit (the last five minutes' max).
Both tables have TSBS's index on (hostname, time).  Loads are `COPY …
FROM STDIN` of the same file, then `VACUUM ANALYZE`; each query --runs
rounds, the systems in turn, cold then warm (bench/method.py).  The
sizes reported: nucleus's column segments' bytes (`nc_catalog.segments`)
and PostgreSQL's heap (`pg_relation_size`), the data without indexes.
"""

import argparse
import datetime
import os
import random
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import method  # noqa: E402
from common import (COLD, NucleusSystem, PostgresSystem, check_answers, loads,  # noqa: E402
                    queries_by_method, report)

METRICS = ["usage_user", "usage_system", "usage_idle", "usage_nice", "usage_iowait",
           "usage_irq", "usage_softirq", "usage_steal", "usage_guest", "usage_guest_nice"]
REGIONS = ["us-east-1", "us-west-1", "us-west-2", "eu-west-1", "eu-central-1",
           "ap-southeast-1", "ap-southeast-2", "ap-northeast-1", "sa-east-1"]
START = datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc)
EVERY = 10  # seconds between readings

SCHEMA = ("CREATE TABLE cpu (time TIMESTAMPTZ NOT NULL, hostname TEXT NOT NULL, region TEXT, "
          "datacenter TEXT, " + ", ".join(f"{m} DOUBLE PRECISION" for m in METRICS) + ")")
INDEX = "CREATE INDEX cpu_hostname_time ON cpu (hostname, time)"


def data(cache, hosts, hours):
    """The readings, as a COPY text file (made once, kept)."""
    path = os.path.join(cache, f"cpu-{hosts}h{hours}.tsv")
    if os.path.exists(path):
        return path
    rng = random.Random(1)
    tags = [(f"host_{h}", REGIONS[h % len(REGIONS)], f"{REGIONS[h % len(REGIONS)]}{'abc'[h % 3]}")
            for h in range(hosts)]
    walk = [[rng.uniform(0, 100) for _ in METRICS] for _ in range(hosts)]
    with open(path + ".part", "w") as f:
        for step in range(hours * 3600 // EVERY):
            t = (START + datetime.timedelta(seconds=step * EVERY)).strftime("%Y-%m-%d %H:%M:%S+00")
            for h in range(hosts):
                w = walk[h]
                for i in range(len(w)):
                    w[i] = min(100.0, max(0.0, w[i] + rng.uniform(-1, 1)))
                f.write(f"{t}\t{tags[h][0]}\t{tags[h][1]}\t{tags[h][2]}\t"
                        + "\t".join(repr(x) for x in w) + "\n")
    os.rename(path + ".part", path)
    return path


def queries(hosts, hours):
    """TSBS's cpu-only query types, at fixed times and hosts."""
    def at(h):
        return (START + datetime.timedelta(hours=h)).strftime("'%Y-%m-%d %H:%M:%S+00'")

    def bucket(width):
        return f"date_bin('{width}', time, TIMESTAMPTZ '2000-01-01 00:00:00+00')"

    some = lambda n: ", ".join(f"'host_{(i * 7) % hosts}'" for i in range(n))  # noqa: E731
    mid = max(0, hours // 2 - 6)
    q = {}
    for metrics, nhosts, span in [(1, 1, 1), (1, 1, 12), (1, 8, 1), (5, 1, 1), (5, 1, 12), (5, 8, 1)]:
        span = min(span, hours)
        cols = ", ".join(f"max({m})" for m in METRICS[:metrics])
        q[f"single-groupby-{metrics}-{nhosts}-{span}"] = (
            f"SELECT {bucket('1 minute')} AS minute, {cols} FROM cpu "
            f"WHERE hostname IN ({some(nhosts)}) AND time >= {at(mid)} AND time < {at(mid + span)} "
            "GROUP BY 1 ORDER BY 1")
    span = min(8, hours)
    q["cpu-max-all-8"] = (
        f"SELECT {bucket('1 hour')} AS hour, " + ", ".join(f"max({m})" for m in METRICS)
        + f" FROM cpu WHERE hostname IN ({some(8)}) AND time >= {at(mid)} AND time < {at(mid + span)} "
        "GROUP BY 1 ORDER BY 1")
    span = min(12, hours)
    for name, cols in [("double-groupby-1", METRICS[:1]), ("double-groupby-5", METRICS[:5]),
                       ("double-groupby-all", METRICS)]:
        q[name] = (
            f"SELECT {bucket('1 hour')} AS hour, hostname, " + ", ".join(f"avg({m})" for m in cols)
            + f" FROM cpu WHERE time >= {at(mid)} AND time < {at(mid + span)} GROUP BY 1, 2 ORDER BY 1, 2")
    q["high-cpu-all"] = (
        f"SELECT count(*), max(usage_user) FROM cpu WHERE usage_user > 90.0 "
        f"AND time >= {at(mid)} AND time < {at(mid + span)}")
    q["high-cpu-1"] = (
        f"SELECT time, usage_user FROM cpu WHERE usage_user > 90.0 AND hostname = 'host_0' "
        f"AND time >= {at(mid)} AND time < {at(mid + span)} ORDER BY time")
    q["lastpoint"] = ("SELECT DISTINCT ON (hostname) hostname, time, usage_user FROM cpu "
                      "ORDER BY hostname, time DESC")
    q["groupby-orderby-limit"] = (
        f"SELECT {bucket('1 minute')} AS minute, max(usage_user) FROM cpu "
        f"WHERE time < {at(mid + 1)} GROUP BY 1 ORDER BY 1 DESC LIMIT 5")
    return q


def load(system, path, column=False):
    system.fresh(["cpu"])
    ddl = SCHEMA + (" WITH (storage = column)" if column else "")
    system.script([ddl])
    system.copy("cpu", path)
    system.script([INDEX, system.after_load])


def sizes(systems):
    """Bytes on disk: nucleus's directory (after a restart: a stop
    checkpoints) and its column segments; PostgreSQL's table (heap) and
    its index."""
    out = {}
    for s in systems:
        if s.name.startswith("nucleus"):
            s.restart()
            segments = s.results("SELECT sum(bytes) FROM nc_catalog.segments WHERE table_name = 'cpu'")
            out[s.name] = {"directory": sum(os.path.getsize(os.path.join(d, f))
                                            for d, _, fs in os.walk(s.work) for f in fs),
                           "segments": int(float(segments[0][0])) if segments and segments[0][0] else 0}
        else:
            r = s.results("SELECT pg_table_size('cpu'), pg_indexes_size('cpu')")
            out[s.name] = {"table": int(float(r[0][0])), "index": int(float(r[0][1]))}
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--nucleus", required=True)
    ap.add_argument("--hosts", type=int, default=100)
    ap.add_argument("--hours", type=int, default=24)
    ap.add_argument("--storage", choices=["row", "column", "both"], default="both")
    ap.add_argument("--pg-data", default=os.path.join(method.ROOT, "target", "bench-pg"))
    ap.add_argument("--psql", default=None, help="a running PostgreSQL's psql command instead")
    ap.add_argument("--no-pg", action="store_true")
    ap.add_argument("--runs", type=int, default=method.RUNS)
    ap.add_argument("--retries", type=int, default=method.RETRIES)
    ap.add_argument("--timeout", type=float, default=600, help="seconds per query run")
    ap.add_argument("--cache", default=os.path.join(method.ROOT, "target", "tsbs"))
    ap.add_argument("--queries", default=None, help="some of the queries (comma-separated names)")
    ap.add_argument("--out", "--json", dest="out", default=None)
    a = ap.parse_args()

    # PostgreSQL's sessions in UTC, as nucleus's are: times print alike.
    os.environ["PGTZ"] = "UTC"
    os.makedirs(a.cache, exist_ok=True)
    path = data(a.cache, a.hosts, a.hours)
    qs = queries(a.hosts, a.hours)
    if a.queries:
        qs = {q: sql for q, sql in qs.items() if q in a.queries.split(",")}
    storages = ["row", "column"] if a.storage == "both" else [a.storage]
    systems = []
    try:
        for storage in storages:
            systems.append(NucleusSystem(a.nucleus, f"nucleus ({storage})"))
        if not a.no_pg:
            systems.append(PostgresSystem(a.pg_data, a.psql))
        env = method.environment({s.name: s.describe() for s in systems}, data=[path], where=systems[0].work)
        env["cold"] = COLD
        env["tsbs"] = {"hosts": a.hosts, "hours": a.hours, "rows": a.hosts * a.hours * 3600 // EVERY}
        load_samples = loads(systems, lambda s: load(s, path, s.name == "nucleus (column)"), a.runs)
        env["bytes"] = sizes(systems)
        plans = {}
        samples, answers = queries_by_method(systems, qs, a.runs, a.timeout, a.retries, plans)
    finally:
        for s in systems:
            s.close()

    checks = check_answers(answers, qs)
    baseline = None if a.no_pg else "postgresql"
    rows = a.hosts * a.hours * 3600 // EVERY
    report(f"TSBS cpu-only shapes, {a.hosts} hosts × {a.hours} h ({rows:,} rows)", samples,
           load_samples, checks, env, baseline, "load (COPY, index, VACUUM ANALYZE)")
    print(f"data bytes: {env['bytes']}")
    if a.out:
        method.write(a.out, "tsbs", env, samples + load_samples,
                     {"baseline": baseline, "rows": rows, "checks": checks, "plans": plans})
    if any("DIFFERENT" in c for c in checks.values()):
        sys.exit("some results differ")


if __name__ == "__main__":
    main()
