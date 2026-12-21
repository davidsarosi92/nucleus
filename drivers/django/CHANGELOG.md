# Changelog

## Unreleased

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
