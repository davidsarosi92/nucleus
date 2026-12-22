#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""Django's cache and tasks on nucleus, beside Redis (PLAN.md, 0.4.6).

    python3 bench/django_backends.py --nucleus target/release/nucleus [--redis redis://127.0.0.1:6379/0]

Needs Django 6.1, celery and (for --redis) redis-py in the Python running
it.  A nucleus server of the given binary (its own directory), one client
process, one thread; each figure the median of five rounds.

- **cache** — per operation, a value of 100 bytes: `set`, `get` (a hit),
  `get_many` of 10, `incr`; for `NucleusCache` (default and LSM tables),
  Django's `DatabaseCache` on nucleus (its own backend, for comparison),
  and Django's `RedisCache`.
- **tasks** — `enqueue` (each its own transaction), then one worker
  running them (`tasks/s`, the task an `INSERT`); `NucleusTaskBackend`.
- **celery** — 200 tasks sent, one `solo` worker, the time until the last
  is done (`tasks/s`), with nucleus or Redis as the broker.

Every figure is printed as an `@metric` line, for `bench/method.py run`.
"""

import argparse
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
sys.path[:0] = [os.path.join(ROOT, "drivers/python"), os.path.join(ROOT, "drivers/django"), HERE]

ROUNDS = 5


def metric(name, value, unit):
    print(f"  {name}: {value:.1f} {unit}")
    print(f"@metric {name} {value:.3f} {unit}")


def server(binary, work):
    log = open(os.path.join(work, "server.log"), "w+")
    p = subprocess.Popen([binary, "server", os.path.join(work, "db"), "--listen", "127.0.0.1:0"],
                         stderr=log, stdout=subprocess.DEVNULL)
    for _ in range(200):
        log.seek(0)
        for line in log:
            if "listening on 127.0.0.1:" in line:
                return p, int(line.rsplit(":", 1)[1].split()[0])
        time.sleep(0.05)
    p.kill()
    raise SystemExit("the server did not start")


def configure(port, redis):
    import django
    from django.conf import settings

    caches = {
        "nucleus": {"BACKEND": "django_nucleus.cache.NucleusCache", "LOCATION": "bench_cache"},
        "nucleus_lsm": {"BACKEND": "django_nucleus.cache.NucleusCache", "LOCATION": "bench_cache_lsm",
                        "OPTIONS": {"ENGINE": "lsm"}},
        "database": {"BACKEND": "django.core.cache.backends.db.DatabaseCache",
                     "LOCATION": "bench_dbcache"},
    }
    if redis:
        caches["redis"] = {"BACKEND": "django.core.cache.backends.redis.RedisCache", "LOCATION": redis}
    caches["default"] = caches["nucleus"]
    settings.configure(
        DATABASES={"default": {"ENGINE": "django_nucleus", "NAME": "nucleus", "HOST": "127.0.0.1",
                               "PORT": port, "USER": "nucleus", "PASSWORD": "nucleus"}},
        INSTALLED_APPS=["django_nucleus"],
        CACHES=caches,
        TASKS={"default": {"BACKEND": "django_nucleus.tasks.NucleusTaskBackend"}},
        USE_TZ=True,
        LOGGING={"version": 1, "disable_existing_loggers": False,
                 "loggers": {"django_nucleus.worker": {"level": "CRITICAL"},
                             "django.tasks": {"level": "CRITICAL"}}},
    )
    django.setup()
    from django.core.management import call_command

    call_command("migrate", verbosity=0)
    call_command("createcachetable", "bench_dbcache", verbosity=0)


def per_op(f, n):
    """Microseconds per call of ``f(i)``, the median of ROUNDS rounds."""
    rounds = []
    for _ in range(ROUNDS):
        t = time.perf_counter()
        for i in range(n):
            f(i)
        rounds.append((time.perf_counter() - t) / n * 1e6)
    return statistics.median(rounds)


def bench_cache(names, n):
    from django.core.cache import caches

    value = "x" * 100
    for name in names:
        c = caches[name]
        c.clear()
        print(f"cache {name}")
        metric(f"cache.{name}.set", per_op(lambda i: c.set(f"k{i}", value, 300), n), "us")
        metric(f"cache.{name}.get", per_op(lambda i: c.get(f"k{i}"), n), "us")
        metric(f"cache.{name}.get_many10",
               per_op(lambda i: c.get_many([f"k{(i * 10 + j) % n}" for j in range(10)]), n // 10), "us")
        c.set("counter", 0, 300)
        metric(f"cache.{name}.incr", per_op(lambda i: c.incr("counter"), n), "us")


def bench_tasks(n):
    from django.db import connection
    from django_nucleus.worker import Worker

    import bench_django_tasks as t

    with connection.cursor() as c:
        c.execute("CREATE TABLE IF NOT EXISTS bench_effects (n integer)")
    print("tasks nucleus")
    enq, rate = [], []
    for _ in range(ROUNDS):
        start = time.perf_counter()
        for i in range(n):
            t.effect.enqueue(i)
        enq.append((time.perf_counter() - start) / n * 1e6)
        start = time.perf_counter()
        ran = Worker(batch=10, interval=0.01).run(until_empty=True)
        rate.append(ran / (time.perf_counter() - start))
    metric("tasks.nucleus.enqueue", statistics.median(enq), "us")
    metric("tasks.nucleus.run", statistics.median(rate), "tasks/s")


def bench_celery(name, broker, n, port):
    import celery
    from celery.contrib.testing.worker import start_worker

    import nucleus

    table = "bench_celery_" + uuid.uuid4().hex[:8]
    db = nucleus.connect("127.0.0.1", port)
    db.execute(f"CREATE TABLE {table} (n integer)")
    app = celery.Celery("bench", broker=broker)
    app.conf.update(task_default_queue="b" + uuid.uuid4().hex[:8],
                    broker_connection_retry_on_startup=True, worker_hijack_root_logger=False,
                    worker_prefetch_multiplier=16)
    local = threading.local()

    @app.task
    def record(i):
        if not hasattr(local, "c"):
            local.c = nucleus.connect("127.0.0.1", port)
        local.c.execute(f"INSERT INTO {table} VALUES ($1)", [i])

    print(f"celery {name}")
    rates = []
    with start_worker(app, pool="solo", perform_ping_check=False, shutdown_timeout=30):
        for r in range(ROUNDS):
            db.execute(f"DELETE FROM {table}")
            start = time.perf_counter()
            for i in range(n):
                record.delay(i)
            deadline = time.monotonic() + 120
            while time.monotonic() < deadline:
                if db.execute(f"SELECT count(*) FROM {table}").rows[0][0] >= n:
                    break
                time.sleep(0.005)
            rates.append(n / (time.perf_counter() - start))
    db.close()
    metric(f"celery.{name}.run", statistics.median(rates), "tasks/s")


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--nucleus", required=True, help="the nucleus binary")
    ap.add_argument("--redis", help="a Redis URL, to compare with")
    ap.add_argument("--ops", type=int, default=2000)
    a = ap.parse_args()
    work = tempfile.mkdtemp(prefix="nucleus-django-bench-")
    p, port = server(a.nucleus, work)
    try:
        configure(port, a.redis)
        names = ["nucleus", "nucleus_lsm", "database"] + (["redis"] if a.redis else [])
        bench_cache(names, a.ops)
        bench_tasks(500)
        bench_celery("nucleus", f"nucleus://nucleus:nucleus@127.0.0.1:{port}/nucleus", 200, port)
        if a.redis:
            bench_celery("redis", a.redis, 200, port)
    finally:
        p.terminate()
        p.wait(30)
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    import nucleus.kombu  # noqa: F401 (nucleus://)

    main()
