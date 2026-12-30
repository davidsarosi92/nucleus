# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The connection: Django's ``DatabaseWrapper`` on the nucleus driver.

A server — ``HOST``, ``PORT``, ``USER``, ``PASSWORD``, ``NAME`` (the
database, or a branch of it), ``OPTIONS`` passed to ``nucleus.connect``
(``tls``, ``tls_ca``, ``token``, …) — or a database in this process, the
embedded edition: ``NAME = "file:/path/app.db"`` or ``":memory:"``,
encrypted under ``OPTIONS["encryption_key"]`` (32 bytes) if there is one.

``OPTIONS["pool"]``: ``True``, or the pool's options (``min_size``,
``max_size``, ``timeout``, ``max_lifetime``, ``max_idle``) — the
connections of the process's threads lent from one ``nucleus.Pool`` per
alias and given back when Django closes them (at each request's end:
``CONN_MAX_AGE`` must be 0), each left as its login left it before it
is lent again (``DISCARD ALL``).
"""

import datetime
import re
import zoneinfo
from functools import lru_cache

from django.conf import settings
from django.core.exceptions import ImproperlyConfigured
from django.db.backends.base.base import BaseDatabaseWrapper

try:
    import nucleus as Database
except ImportError as e:  # pragma: no cover
    raise ImproperlyConfigured(f"Error loading the nucleus driver (pip install nucleus-db): {e}")

from .client import DatabaseClient
from .creation import DatabaseCreation
from .embedded import embedded_database, is_embedded
from .features import DatabaseFeatures
from .functions import register as register_functions
from .introspection import DatabaseIntrospection
from .operations import DatabaseOperations
from .schema import DatabaseSchemaEditor


register_functions()

# Django writes parameters as the format style (%s, %(name)s) and a
# literal % as %%; nucleus's are numbered ($1, $2, …).
_PLACEHOLDER = re.compile(r"%(?:(%)|s|\((\w+)\)s)")


@lru_cache(maxsize=1024)
def _positional(sql):
    """``sql`` with its ``%s`` numbered, ``%%`` as ``%``."""
    n = 0

    def number(m):
        nonlocal n
        if m.group(1):
            return "%"
        if m.group(2) is not None:
            raise ValueError("a named parameter in a statement given a sequence")
        n += 1
        return f"${n}"

    return _PLACEHOLDER.sub(number, sql)


@lru_cache(maxsize=256)
def _named(sql):
    """``sql`` with its ``%(name)s`` numbered — one number per name —, and
    the names in their numbers' order."""
    names = []

    def number(m):
        if m.group(1):
            return "%"
        name = m.group(2)
        if name is None:
            raise ValueError("a positional parameter in a statement given a mapping")
        if name not in names:
            names.append(name)
        return f"${names.index(name) + 1}"

    return _PLACEHOLDER.sub(number, sql), tuple(names)


def convert(sql, params):
    """The statement and parameters as nucleus takes them."""
    if params is None:
        return sql, []
    if isinstance(params, dict):
        sql, names = _named(sql)
        return sql, [params[n] for n in names]
    return _positional(sql), list(params)


def _zone_of(wrapper):
    """The session's zone as a tzinfo: Django's ``connection.timezone`` with
    USE_TZ, TIME_ZONE's without (where Django gives None)."""
    if settings.USE_TZ:
        return wrapper.timezone
    return zoneinfo.ZoneInfo(wrapper.timezone_name)


class Cursor:
    """A cursor of the driver, given Django's placeholders; in a
    transaction Django opened (autocommit off), the block begun before
    its first statement."""

    def __init__(self, wrapper):
        self.wrapper = wrapper
        self.connection = wrapper.connection
        self.cursor = self.connection.cursor()
        # The driver gives a timestamptz in UTC; Django wants it in the
        # connection's zone (aware with USE_TZ, a naive local time without),
        # as PostgreSQL's backend gives it.  None: as it comes.
        zone = _zone_of(wrapper)
        utc = zone is datetime.timezone.utc or str(zone) == "UTC"
        self._zone = None if settings.USE_TZ and utc else zone

    def _row(self, row):
        if row is None or self._zone is None:
            return row
        if not any(isinstance(v, datetime.datetime) and v.tzinfo is not None for v in row):
            return row
        out = []
        for v in row:
            if isinstance(v, datetime.datetime) and v.tzinfo is not None:
                v = v.astimezone(self._zone)
                if not settings.USE_TZ:
                    v = v.replace(tzinfo=None)
            out.append(v)
        return type(row)(out) if isinstance(row, tuple) else out

    def _begin(self):
        if not self.wrapper.autocommit and not self.connection.in_transaction:
            self.connection.execute("BEGIN")

    def execute(self, sql, params=None):
        self._begin()
        sql, params = convert(sql, params)
        return self.cursor.execute(sql, params)

    def executemany(self, sql, param_list):
        self._begin()
        rows = list(param_list)
        if not rows:
            self.cursor.rowcount = 0
            return
        if isinstance(rows[0], dict):
            sql, names = _named(sql)
            rows = [[r[n] for n in names] for r in rows]
        else:
            sql = _positional(sql)
            rows = [list(r) for r in rows]
        return self.cursor.executemany(sql, rows)

    @property
    def description(self):
        return self.cursor.description

    @property
    def rowcount(self):
        return self.cursor.rowcount

    @property
    def lastrowid(self):
        return None

    def fetchone(self):
        return self._row(self.cursor.fetchone())

    def fetchmany(self, size=None):
        rows = self.cursor.fetchmany(size or 100)
        return rows if self._zone is None else [self._row(r) for r in rows]

    def fetchall(self):
        rows = self.cursor.fetchall()
        return rows if self._zone is None else [self._row(r) for r in rows]

    def __iter__(self):
        if self._zone is None:
            return iter(self.cursor)
        return (self._row(r) for r in self.cursor)

    def close(self):
        self.cursor.close()

    def __getattr__(self, name):
        return getattr(self.cursor, name)


class DatabaseWrapper(BaseDatabaseWrapper):
    vendor = "nucleus"
    display_name = "nucleus"

    # The column types of Django's fields (DOCS.md §8 for nucleus's types).
    data_types = {
        "AutoField": "integer",
        "BigAutoField": "bigint",
        "BinaryField": "bytea",
        "BooleanField": "boolean",
        "CharField": lambda data: (
            "varchar" if data.get("max_length") is None else "varchar(%(max_length)s)" % data
        ),
        "DateField": "date",
        "DateTimeField": "timestamp with time zone",
        "DecimalField": "numeric(%(max_digits)s, %(decimal_places)s)",
        "DurationField": "interval",
        "FileField": "varchar(%(max_length)s)",
        "FilePathField": "varchar(%(max_length)s)",
        "FloatField": "double precision",
        "IntegerField": "integer",
        "BigIntegerField": "bigint",
        "IPAddressField": "inet",
        "GenericIPAddressField": "inet",
        "JSONField": "jsonb",
        "OneToOneField": "integer",
        "PositiveBigIntegerField": "bigint",
        "PositiveIntegerField": "integer",
        "PositiveSmallIntegerField": "smallint",
        "SlugField": "varchar(%(max_length)s)",
        "SmallAutoField": "smallint",
        "SmallIntegerField": "smallint",
        "TextField": "text",
        "TimeField": "time",
        "UUIDField": "uuid",
    }
    data_types_suffix = {
        "AutoField": "GENERATED BY DEFAULT AS IDENTITY",
        "BigAutoField": "GENERATED BY DEFAULT AS IDENTITY",
        "SmallAutoField": "GENERATED BY DEFAULT AS IDENTITY",
    }
    data_type_check_constraints = {
        "PositiveBigIntegerField": '"%(column)s" >= 0',
        "PositiveIntegerField": '"%(column)s" >= 0',
        "PositiveSmallIntegerField": '"%(column)s" >= 0',
    }
    # Lookups: the right-hand side; the left is cast by
    # DatabaseOperations.lookup_cast.  A pattern's backslash escapes, as
    # nucleus's LIKE has it with no ESCAPE clause.
    operators = {
        "exact": "= %s",
        "iexact": "= UPPER(%s)",
        "contains": "LIKE %s",
        "icontains": "ILIKE %s",
        "regex": "~ %s",
        "iregex": "~* %s",
        "gt": "> %s",
        "gte": ">= %s",
        "lt": "< %s",
        "lte": "<= %s",
        "startswith": "LIKE %s",
        "endswith": "LIKE %s",
        "istartswith": "ILIKE %s",
        "iendswith": "ILIKE %s",
    }
    # An expression's value as a pattern: its \, % and _ escaped.
    pattern_esc = r"REPLACE(REPLACE(REPLACE({}, '\', '\\'), '%%', '\%%'), '_', '\_')"
    pattern_ops = {
        "contains": "LIKE '%%' || {} || '%%'",
        "icontains": "ILIKE '%%' || {} || '%%'",
        "startswith": "LIKE {} || '%%'",
        "istartswith": "ILIKE {} || '%%'",
        "endswith": "LIKE '%%' || {}",
        "iendswith": "ILIKE '%%' || {}",
    }

    Database = Database
    SchemaEditorClass = DatabaseSchemaEditor
    client_class = DatabaseClient
    creation_class = DatabaseCreation
    features_class = DatabaseFeatures
    introspection_class = DatabaseIntrospection
    ops_class = DatabaseOperations

    def get_database_version(self):
        with self.temporary_connection() as cursor:
            cursor.execute("SELECT version()")
            text = cursor.fetchone()[0]
        m = re.search(r"(\d+)\.(\d+)\.(\d+)", text)
        return tuple(int(x) for x in m.groups()) if m else (0,)

    # The pools of the process, by alias: (their connection's params, the pool).
    _pools = {}

    @property
    def pool(self):
        """The alias's ``nucleus.Pool`` (``OPTIONS["pool"]``), or None."""
        options = self.settings_dict["OPTIONS"].get("pool")
        if not options:
            return None
        if self.settings_dict["CONN_MAX_AGE"] != 0:
            raise ImproperlyConfigured(
                "a pool lends a connection for each request: CONN_MAX_AGE must be 0 with OPTIONS['pool']"
            )
        params = self.get_connection_params()
        key = repr(sorted(params.items()))
        held = self._pools.get(self.alias)
        if held is not None and held[0] == key:
            return held[1]
        if held is not None:
            # Its settings changed (the test database's name): a pool anew.
            held[1].close()
        made = Database.Pool(
            connect=lambda: self._connect(params),
            **({} if options is True else dict(options)),
        )
        self._pools[self.alias] = (key, made)
        return made

    def close_pool(self):
        """Closes the alias's pool, if it has one (its lent connections as
        they are given back)."""
        held = self._pools.pop(self.alias, None)
        if held is not None:
            held[1].close()

    def get_connection_params(self):
        s = self.settings_dict
        name = s["NAME"] or "nucleus"
        if is_embedded(name):
            params = {"embedded": name, "user": s["USER"] or "nucleus"}
            if s["OPTIONS"].get("encryption_key") is not None:
                params["encryption_key"] = s["OPTIONS"]["encryption_key"]
            return params
        params = {
            "host": s["HOST"] or "127.0.0.1",
            "database": name,
            "user": s["USER"] or "nucleus",
        }
        if s["PORT"]:
            params["port"] = int(s["PORT"])
        if s["PASSWORD"]:
            params["password"] = s["PASSWORD"]
        params.update({k: v for k, v in s["OPTIONS"].items() if k != "pool"})
        return params

    def get_new_connection(self, conn_params):
        pool = self.pool
        if pool is not None:
            return pool.getconn()
        return self._connect(conn_params)

    def _connect(self, conn_params):
        params = dict(conn_params)
        name = params.pop("embedded", None)
        if name is not None:
            connection = embedded_database(name, params.get("encryption_key")).connect(
                user=params["user"], client_name="django-nucleus-db"
            )
        else:
            connection = Database.connect(**params)
        return connection

    def init_connection_state(self):
        super().init_connection_state()
        # json as its text: JSONField decodes it, with its own decoder.
        self.connection.json_as_text = True
        self.ensure_timezone()

    def ensure_timezone(self):
        """The session's zone made ``timezone_name``: UTC with USE_TZ, else
        TIME_ZONE (a naive datetime is a local time there) — what Django
        asks again when the settings change.  Whether it was set."""
        if self.connection is None:
            return False
        zone = self.timezone_name
        if not zone:
            return False
        (now,) = self.connection.execute("SHOW timezone").rows[0]
        if now == zone:
            return False
        self.connection.execute("SET TIME ZONE '%s'" % zone.replace("'", "''"))
        return True

    def create_cursor(self, name=None):
        return Cursor(self)

    def _set_autocommit(self, autocommit):
        # Autocommit on: each statement its own transaction (nucleus's way
        # outside a block).  Off: Cursor begins the block before the next
        # statement; Django turns it on again after the commit.
        with self.wrap_database_errors:
            if autocommit and self.connection.in_transaction:
                self.connection.commit()

    def is_usable(self):
        try:
            self.connection.execute("SELECT 1")
        except Database.Error:
            return False
        return True

    def _close(self):
        if self.connection is not None:
            with self.wrap_database_errors:
                pool = self.pool
                try:
                    if pool is None:
                        raise ValueError
                    pool.putconn(self.connection)
                except ValueError:
                    # No pool, or not this one's (made anew meanwhile).
                    self.connection.close()
