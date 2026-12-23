# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""Django's cache in a nucleus table — in place of Redis or Memcached.

    CACHES = {
        "default": {
            "BACKEND": "django_nucleus.cache.NucleusCache",
            "LOCATION": "django_cache",            # the table
            "OPTIONS": {"DATABASE": "default"},    # the DATABASES alias
        }
    }

The table — ``key text PRIMARY KEY, value bytea, expires timestamptz`` —
is made by the ``django_nucleus`` app's migration (``INSTALLED_APPS``) or
``manage.py nucleus_setup``.  Its rows expire by nucleus's row expiry
(``ALTER TABLE … SET EXPIRY``: deleted in the background), so there is no
culling and ``MAX_ENTRIES`` and ``CULL_FREQUENCY`` mean nothing; an entry
past its time is never returned before it is deleted.  Times are the
server's clock, so the application's machines need not agree on theirs.

The cache uses the connection of its ``DATABASE`` alias, so inside
``transaction.atomic()`` its writes are the transaction's: an entry set
or deleted with the data it caches commits, or rolls back, with them.
``incr`` and ``decr`` are atomic (a conflict tried again).  Values are
pickled, as Django's database cache does.
"""

import pickle
import random
import time

from django.core.cache.backends.base import DEFAULT_TIMEOUT, BaseCache
from django.db import connections, transaction

# Every read sees only live entries: the row expiry deletes the others,
# within a minute.
_LIVE = "(expires IS NULL OR expires > now())"
# A conflict (40001) on a write is tried again this many times, after a
# random wait growing with each (writers of one key part).
_RETRIES = 50


def _marks(keys):
    """``%s, %s, …`` for ``keys``: an ``IN`` list, which reads the keys
    through the primary key (``= ANY(%s)`` of a list parameter scans)."""
    return ", ".join(["%s"] * len(keys))


def sqlstate(error):
    """The SQLSTATE of a database error, Django's (its cause the driver's)
    or the driver's."""
    return getattr(error, "code", None) or getattr(error.__cause__, "code", None)


def _quote(name):
    return '"' + name.replace('"', '""') + '"'


def create_table(connection, table, engine=None):
    """Makes ``table`` for a cache, if it is missing (``nucleus_setup``)."""
    with_ = f" WITH (engine = {engine})" if engine else ""
    with connection.cursor() as c:
        c.execute(
            f"CREATE TABLE IF NOT EXISTS {_quote(table)} (key text PRIMARY KEY, "
            f"value bytea NOT NULL, expires timestamptz){with_}"
        )
        c.execute(f"ALTER TABLE {_quote(table)} SET EXPIRY (expires)")


class NucleusCache(BaseCache):
    """A cache in table ``LOCATION`` of the ``OPTIONS["DATABASE"]``
    database (``"default"``); ``OPTIONS["ENGINE"]`` (``"lsm"`` or
    ``"btree"``) the table's storage engine when ``nucleus_setup`` makes
    it, the database's default otherwise."""

    def __init__(self, location, params):
        options = dict(params.get("OPTIONS") or {})
        self.database = options.pop("DATABASE", "default")
        self.engine = options.pop("ENGINE", None)
        if self.engine not in (None, "lsm", "btree"):
            raise ValueError(f"NucleusCache ENGINE must be 'lsm' or 'btree', not {self.engine!r}")
        params = dict(params, OPTIONS=options)
        super().__init__(params)
        self.table = location or "django_cache"
        self._t = _quote(self.table)

    # --- connection --------------------------------------------------------

    @property
    def _connection(self):
        return connections[self.database]

    def _execute(self, sql, params=()):
        with self._connection.cursor() as c:
            c.execute(sql, params)
            return c.fetchall() if c.description else []

    def _retried(self, work):
        """``work()``, tried again on a conflict (``40001``) when it is a
        transaction of its own — not inside the caller's, whose whole
        transaction must be tried again — after a random wait growing with
        each: writers of one key part, as PostgreSQL's would wait on the
        row's lock (16 threads setting and deleting the same keys failed
        once in a while before)."""
        own = not self._connection.in_atomic_block
        for attempt in range(_RETRIES):
            try:
                return work()
            except Exception as e:
                if not own or sqlstate(e) != "40001" or attempt == _RETRIES - 1:
                    raise
                time.sleep(random.uniform(0, 0.001 * min(2 ** attempt, 64)))

    def _write(self, sql, params=()):
        """A statement that writes, tried again on a conflict
        (``_retried``)."""
        return self._retried(lambda: self._execute(sql, params))

    def _expires(self, timeout):
        """The SQL for when an entry set now with ``timeout`` expires, and
        its parameters: ``None`` never; 0 or less already."""
        if timeout == DEFAULT_TIMEOUT:
            timeout = self.default_timeout
        if timeout is None:
            return "NULL", []
        return "now() + %s * interval '1 second'", [float(timeout)]

    @staticmethod
    def _dumps(value):
        return pickle.dumps(value, pickle.HIGHEST_PROTOCOL)

    @staticmethod
    def _loads(value):
        return pickle.loads(bytes(value))

    @staticmethod
    def _gone(timeout):
        """Whether ``timeout`` expires an entry at once (Django: 0 or less)."""
        return timeout is not None and timeout != DEFAULT_TIMEOUT and timeout <= 0

    # --- Django's cache API --------------------------------------------------

    def get(self, key, default=None, version=None):
        key = self.make_and_validate_key(key, version=version)
        rows = self._execute(f"SELECT value FROM {self._t} WHERE key = %s AND {_LIVE}", [key])
        return self._loads(rows[0][0]) if rows else default

    def get_many(self, keys, version=None):
        made = {self.make_and_validate_key(k, version=version): k for k in keys}
        if not made:
            return {}
        rows = self._execute(
            f"SELECT key, value FROM {self._t} WHERE key IN ({_marks(made)}) AND {_LIVE}", list(made))
        return {made[k]: self._loads(v) for k, v in rows}

    def set(self, key, value, timeout=DEFAULT_TIMEOUT, version=None):
        key = self.make_and_validate_key(key, version=version)
        if self._gone(timeout):
            self._write(f"DELETE FROM {self._t} WHERE key = %s", [key])
            return
        expires, p = self._expires(timeout)
        self._write(
            f"INSERT INTO {self._t} (key, value, expires) VALUES (%s, %s, {expires}) "
            "ON CONFLICT (key) DO UPDATE SET value = excluded.value, expires = excluded.expires",
            [key, self._dumps(value), *p])

    def set_many(self, data, timeout=DEFAULT_TIMEOUT, version=None):
        if not data:
            return []
        if self._gone(timeout):
            self.delete_many(list(data), version=version)
            return []
        expires, p = self._expires(timeout)
        rows = [[self.make_and_validate_key(k, version=version), self._dumps(v), *p]
                for k, v in data.items()]

        def put():
            with transaction.atomic(using=self.database):
                with self._connection.cursor() as c:
                    c.executemany(
                        f"INSERT INTO {self._t} (key, value, expires) VALUES (%s, %s, {expires}) "
                        "ON CONFLICT (key) DO UPDATE SET value = excluded.value, "
                        "expires = excluded.expires",
                        rows)

        self._retried(put)
        return []

    def add(self, key, value, timeout=DEFAULT_TIMEOUT, version=None):
        key = self.make_and_validate_key(key, version=version)
        expires, p = self._expires(timeout)
        if self._gone(timeout):
            # Added and expired at once: true if no live entry was there.
            return not self._execute(f"SELECT 1 FROM {self._t} WHERE key = %s AND {_LIVE}", [key])
        # An entry past its time, not yet deleted, is replaced.
        return bool(self._write(
            f"INSERT INTO {self._t} AS c (key, value, expires) VALUES (%s, %s, {expires}) "
            "ON CONFLICT (key) DO UPDATE SET value = excluded.value, expires = excluded.expires "
            "WHERE c.expires IS NOT NULL AND c.expires <= now() RETURNING key",
            [key, self._dumps(value), *p]))

    def touch(self, key, timeout=DEFAULT_TIMEOUT, version=None):
        key = self.make_and_validate_key(key, version=version)
        if self._gone(timeout):
            return bool(self._write(
                f"DELETE FROM {self._t} WHERE key = %s AND {_LIVE} RETURNING key", [key]))
        expires, p = self._expires(timeout)
        return bool(self._write(
            f"UPDATE {self._t} SET expires = {expires} WHERE key = %s AND {_LIVE} RETURNING key",
            [*p, key]))

    def delete(self, key, version=None):
        key = self.make_and_validate_key(key, version=version)
        return bool(self._write(
            f"DELETE FROM {self._t} WHERE key = %s AND {_LIVE} RETURNING key", [key]))

    def delete_many(self, keys, version=None):
        made = [self.make_and_validate_key(k, version=version) for k in keys]
        if made:
            self._write(f"DELETE FROM {self._t} WHERE key IN ({_marks(made)})", made)

    def has_key(self, key, version=None):
        key = self.make_and_validate_key(key, version=version)
        return bool(self._execute(f"SELECT 1 FROM {self._t} WHERE key = %s AND {_LIVE}", [key]))

    def incr(self, key, delta=1, version=None):
        """Adds ``delta`` to the entry's value, atomically: read and written
        in one transaction (a savepoint inside the caller's), tried again
        on a conflict when it is a transaction of its own.  ``ValueError``
        when there is no live entry, as Django's backends say."""
        made = self.make_and_validate_key(key, version=version)

        def add():
            with transaction.atomic(using=self.database):
                rows = self._execute(
                    f"SELECT value FROM {self._t} WHERE key = %s AND {_LIVE}", [made])
                if not rows:
                    raise ValueError(f"Key '{key}' not found")
                value = self._loads(rows[0][0]) + delta
                self._execute(f"UPDATE {self._t} SET value = %s WHERE key = %s",
                              [self._dumps(value), made])
            return value

        return self._retried(add)

    def clear(self):
        self._write(f"DELETE FROM {self._t}")
