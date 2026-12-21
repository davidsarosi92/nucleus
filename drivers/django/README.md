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
transaction that read with `FOR UPDATE` and one that wrote those tables
after it, one fails at commit with `40001`
(`django.db.utils.OperationalError`) — retry the transaction.
`skip_locked=True` is refused; a nucleus queue (`CLAIM`) hands rows to
one worker.

A preview: Django's own test suite runs on it (tests/README.md) with a
few dozen of its 2,300 tests in the apps tried still failing — mostly
arithmetic between durations and dates whose parameter types nucleus
does not infer yet, `JSONField`'s SQL-null against JSON-null cases and
`EXPLAIN`'s formats.

## Licence

MIT — see [LICENSE](LICENSE).  The database itself is AGPL-3.0-only; a
program that reaches a nucleus server through this backend is not bound
by it (the repository's [COPYRIGHT](../../COPYRIGHT)).
