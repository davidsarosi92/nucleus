# django-nucleus-db

> **New in 0.4.0.** Django's database backend for nucleus, a preview.

nucleus as a Django database, over the Python driver (`nucleus-db`):
against a server, or a database inside the process (the embedded
engine) — no server to run, as SQLite is used, but nucleus's SQL.
Django 6.1, Python 3.12+, nucleus 0.4.0 or later.

```sh
pip install django-nucleus-db
```

(`django-nucleus` was taken on PyPI; the package, and `ENGINE`, are
`django_nucleus`.)

```python
DATABASES = {
    "default": {
        "ENGINE": "django_nucleus",
        "HOST": "127.0.0.1", "PORT": 20035,
        "NAME": "nucleus", "USER": "nucleus", "PASSWORD": "nucleus",
        # "OPTIONS": {"tls": True, "tls_ca": "ca.pem"},
    },
}
# or a database in the process:
# DATABASES = {"default": {"ENGINE": "django_nucleus", "NAME": "file:app.db"}}
```

A database in the process is kept encrypted under a key of yours with
`"OPTIONS": {"encryption_key": key}` (32 bytes; `nucleus-db` 0.3.9): a new
one is made under it, an existing one opens with its own alone.  Without
the key the data is lost.

> **New in 0.5.5.** `OPTIONS["encryption_key"]`, in the package's 0.2.9.

What Django asks of a database, nucleus mostly is: migrations (DDL is
transactional, so a failed migration leaves nothing behind), the ORM's
queries (joins, aggregates, window functions, `Subquery`, `union()` with
slices and ordering), `JSONField` (on `jsonb`), `UUIDField`,
`DurationField` (intervals), `GenericIPAddressField` (`inet`), time
zones with `USE_TZ` and without it (the session's zone is `TIME_ZONE`
then), bulk inserts with `RETURNING`, `ignore_conflicts` and
`update_conflicts`, savepoints, introspection, the test
runner's databases (and their clones).

`select_for_update()` is nucleus's locking read: nothing waits; of the
transaction that read with `FOR UPDATE` and one that wrote those rows
(before nucleus 0.5.0: those tables) after it, one fails with `40001`
(`django.db.utils.OperationalError`) — retry the transaction.
`skip_locked=True` works from nucleus 0.5.0 on, but not on a cluster; a
nucleus queue (`TAKE`) hands each task to one worker.

A preview: Django's own test suite runs on it (tests/README.md) with a
few dozen of its 2,300 tests in the apps tried still failing — mostly
arithmetic between durations and dates whose parameter types nucleus
does not infer yet, `JSONField`'s SQL-null against JSON-null cases and
`EXPLAIN`'s formats.

## A pool

> **New in 0.4.6.** `OPTIONS: {"pool": True}` lends connections from a `nucleus.Pool`.

```python
DATABASES = {
    "default": {
        "ENGINE": "django_nucleus", ...,
        "CONN_MAX_AGE": 0,
        "OPTIONS": {"pool": True},   # or {"max_size": 20, "timeout": 10, ...}
    },
}
```

As Django's PostgreSQL backend's pool: the process's threads take their
connections from one pool per alias, and give them back when Django
closes them at each request's end (`CONN_MAX_AGE` must be 0).  A
connection is left as its login left it (`DISCARD ALL`) before another
request has it.  The options are `nucleus.Pool`'s (`min_size`,
`max_size`, `timeout`, `max_lifetime`, `max_idle`; the Python driver's
README).  `connection.close_pool()` closes it.

A cursor's rows are its own: a query run while `QuerySet.iterator()`
reads (a related object, a count) no longer cuts it short (fixed in
0.4.6, by `nucleus-db` 0.3.0).

## A cache

> **New in 0.4.6.** `django_nucleus.cache.NucleusCache`, Django's cache on a nucleus table.

```python
INSTALLED_APPS = [..., "django_nucleus"]      # its migration makes the tables
CACHES = {
    "default": {
        "BACKEND": "django_nucleus.cache.NucleusCache",
        "LOCATION": "django_cache",           # the table
        # "OPTIONS": {"DATABASE": "default", "ENGINE": "lsm"},
    },
}
```

Where Redis would be: entries in a table of their own (`key text PRIMARY
KEY, value bytea, expires timestamptz`) whose rows the server deletes
when their time is past (`SET EXPIRY`) — no culling, no
`createcachetable`.  `DATABASE` is the `DATABASES` alias it lives in
(`default`); `ENGINE: "lsm"` keeps it in an LSM table, for caches written
more than read.  `add` and `incr` are atomic (one statement; a
transaction of its own); a write that conflicts with another's of the
same key is tried again, unless it is inside your `transaction.atomic()`
(then your transaction gets the `40001`, to try again whole); every write is the transaction's, so an entry written
in `transaction.atomic()` is gone with its rollback, and a cache cleared
in the transaction that changed the data is cleared only if the change
commits.  The application's migration makes the tables (`migrate`); a
cache added later is made by `manage.py nucleus_setup`.

> **Changed in 0.2.1.** Every write of the cache is tried again on a conflict when it is a transaction of its own, as `incr` was; before, `set_many`, `delete_many` and the others could fail with `40001` when others wrote the same keys at once.

## Tasks

> **New in 0.4.6.** `django_nucleus.tasks.NucleusTaskBackend`, Django's Tasks on a nucleus queue, and `manage.py nucleus_worker`, its worker.

```python
TASKS = {
    "default": {
        "BACKEND": "django_nucleus.tasks.NucleusTaskBackend",
        "QUEUES": ["default", "emails"],
        # "OPTIONS": {"DATABASE": "default", "LEASE": 300, "MAX_ATTEMPTS": 3},
    },
}
```

```sh
python manage.py nucleus_worker [--queue-name emails] [--batch-size 10]
```

Django 6.1's `@task` / `.enqueue()` / `get_result()` on nucleus's task
queues (`CREATE QUEUE`): each backend queue a nucleus queue
(`django_tasks_<name>`), each result a row of `django_tasks` — priority,
`run_after`, async tasks, `takes_context`, results kept a week
(`RESULT_TTL`, seconds; `None`: kept).  A task enqueued in a
transaction is there only if it commits: the outbox pattern without an
outbox.  The worker runs a task in a transaction with its result
(`ATOMIC`, on by default), so what the task wrote to the database and
its `SUCCESSFUL` commit together, once; a task that raises is `FAILED`
with its traceback and what it wrote rolled back.  A worker that dies
holds its task for `LEASE` seconds; then another takes it, up to
`MAX_ATTEMPTS` times, and then it is `FAILED`
(`django_nucleus.tasks.LeaseExpired`).  `SIGTERM` stops the worker after
its task.  Options: `DATABASE`, `PREFIX` (`django_tasks`), `ATOMIC`,
`LEASE`, `MAX_ATTEMPTS`, `RESULT_TTL`.  `django_nucleus.worker.Worker`
runs one in a program of your own (`run()`, `run_once()`).

## One instance for all

The database, the cache and the task queues can be one nucleus — the
same `DATABASES` alias — or each its own server (`DATABASE` in a cache's
or a backend's `OPTIONS` names another alias).  One instance is one
thing to run and back up, and the cache and the tasks are the data's
transactions: an order saved, its confirmation enqueued and the
customer's cached page cleared commit together or not at all.  Separate
ones keep a cache's writes from loading the database (a cache's writes
are durable and, in a cluster, replicated — more than a cache needs) and
fail on their own.  Measured: bench/django_backends.py.

## Licence

MIT — see [LICENSE](LICENSE).  The database itself is AGPL-3.0-only; a
program that reaches a nucleus server through this backend is not bound
by it (the repository's [COPYRIGHT](../../COPYRIGHT)).
