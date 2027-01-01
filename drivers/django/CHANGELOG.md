# Changelog

## Unreleased

## 0.2.10 — 2027-01-01 (preview)

- Released with `nucleus-db` 0.3.10.

## 0.2.9 — 2026-12-31 (preview)

- `OPTIONS["encryption_key"]`: a database in the process kept encrypted under
  a key (gh #87).

## 0.2.8 — 2026-12-29 (preview)

- Released with the Python driver 0.3.8 (nucleus 0.5.4).

## 0.2.7 — 2026-12-29 (preview)

- Released with the Python driver 0.3.7 (nucleus 0.5.3).

## 0.2.6 — 2026-12-28 (preview)

- Released with the Python driver 0.3.6 (nucleus 0.5.2).

## 0.2.5 — 2026-12-28 (preview)

- Released with the Python driver 0.3.5 (nucleus 0.5.1).

## 0.2.4 — 2026-12-27 (preview)

- `select_for_update(skip_locked=True)` on nucleus 0.5.0 and later.
- Introspection knows views (`inspectdb --include-views`), on nucleus
  0.5.0 and later.

## 0.2.3 — 2026-12-24 (preview)

- With the Python driver 0.3.3 (nucleus 0.4.9 in the process).

## 0.2.2 — 2026-12-24 (preview)

- With the Python driver 0.3.2 (`cancel_token()`).
- Fixed: `django_nucleus.__version__` said 0.2.0 in 0.2.1.

## 0.2.1 — 2026-12-23 (preview)

- Fixed: the cache's writes (`set`, `set_many`, `add`, `touch`,
  `delete`, `delete_many`, `clear`) failed `40001` now and then when
  others wrote the same keys at once; each is tried again on a conflict,
  as `incr` was, when it is a transaction of its own.

## 0.2.0 — 2026-12-22 (preview)

- A cache: `django_nucleus.cache.NucleusCache` (`CACHES`), a table whose
  rows the server expires; `add` and `incr` atomic, every write the
  transaction's.  `ENGINE: "lsm"` for an LSM table.
- Django's Tasks: `django_nucleus.tasks.NucleusTaskBackend` (`TASKS`) on
  nucleus task queues, and its worker, `manage.py nucleus_worker`
  (`django_nucleus.worker.Worker`): a task enqueued in a transaction
  only if it commits; a task's writes and its result committed together;
  priority, `run_after`, async tasks, context, results kept
  `RESULT_TTL`; a dead worker's task taken again after `LEASE`, up to
  `MAX_ATTEMPTS`.
- `django_nucleus` as an app (`INSTALLED_APPS`): its migration makes the
  cache's and the tasks' tables; `manage.py nucleus_setup` makes those
  added later.  Each takes `DATABASE`, the alias it lives in — the
  database's own instance, or another.
- A pool: `OPTIONS: {"pool": True}` (or the pool's options, `max_size`,
  `timeout`, …) lends the process's threads their connections from one
  `nucleus.Pool` per alias, given back at each request's end
  (`CONN_MAX_AGE` must be 0), each left clean (`DISCARD ALL`) before it
  is lent again.
- Fixed, by the driver's 0.3.0: `QuerySet.iterator()` lost its rows past
  the first chunk when a query ran inside its loop.
- `django_nucleus.__version__` says 0.2.0 (0.1.1 still said 0.1.0).

## 0.1.1 — 2026-12-21 (preview)

- On PyPI, as `django-nucleus-db` (`django-nucleus` was taken there):
  `pip install django-nucleus-db`.  The package, and `ENGINE`, are
  still `django_nucleus`.  Its licence given as an SPDX expression.

## 0.1.0 — 2026-12-21 (preview)

- The first version, a preview: `ENGINE: "django_nucleus"`, against a
  server (`HOST`, `PORT`, `USER`, `PASSWORD`, `NAME`, TLS in `OPTIONS`)
  or a database in the process (`NAME: "file:app.db"` or `":memory:x"`,
  the embedded engine of `nucleus-db`).  Migrations, the ORM's queries,
  JSONField, time zones (with and without `USE_TZ`), `select_for_update`
  (nucleus's optimistic locking reads), introspection, the
  test runner's databases.  Checked by Django's own test suite
  (tests/README.md).  Needs nucleus 0.4.0 or later and Django 6.1.
