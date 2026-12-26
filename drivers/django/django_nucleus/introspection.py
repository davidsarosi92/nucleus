# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The schema as Django reads it back (inspectdb, migrations' checks,
tests): from nucleus's own catalog, ``nc_catalog`` (DOCS.md §8.11)."""

import re
from collections import namedtuple

from django.db.backends.base.introspection import BaseDatabaseIntrospection
from django.db.backends.base.introspection import FieldInfo as BaseFieldInfo
from django.db.backends.base.introspection import TableInfo as BaseTableInfo
from django.db.models import Index

FieldInfo = namedtuple("FieldInfo", BaseFieldInfo._fields + ("is_autofield", "comment"))
TableInfo = namedtuple("TableInfo", BaseTableInfo._fields + ("comment",))

_TYPE = re.compile(r"^([a-z ]+?)(?:\((\d+)(?:\s*,\s*(\d+))?\))?(\[\])?$")


def parse_type(text):
    """A catalog type — ``varchar(100)``, ``numeric(10,2)`` — as its name,
    length or precision, and scale."""
    m = _TYPE.match(text.strip().lower())
    if not m:
        return text, None, None
    name, a, b, array = m.groups()
    return name + (array or ""), int(a) if a else None, int(b) if b else None


class DatabaseIntrospection(BaseDatabaseIntrospection):
    data_types_reverse = {
        "boolean": "BooleanField",
        "bytea": "BinaryField",
        "smallint": "SmallIntegerField",
        "integer": "IntegerField",
        "bigint": "BigIntegerField",
        "real": "FloatField",
        "double precision": "FloatField",
        "numeric": "DecimalField",
        "text": "TextField",
        "varchar": "CharField",
        "character varying": "CharField",
        "char": "CharField",
        "character": "CharField",
        "date": "DateField",
        "time": "TimeField",
        "time without time zone": "TimeField",
        "timestamp": "DateTimeField",
        "timestamp without time zone": "DateTimeField",
        "timestamptz": "DateTimeField",
        "timestamp with time zone": "DateTimeField",
        "interval": "DurationField",
        "uuid": "UUIDField",
        "inet": "GenericIPAddressField",
        "json": "JSONField",
        "jsonb": "JSONField",
    }

    index_default_access_method = "btree"
    ignored_tables = []

    def get_field_type(self, data_type, description):
        field_type = super().get_field_type(data_type, description)
        if description.is_autofield:
            field_type = {
                "IntegerField": "AutoField",
                "BigIntegerField": "BigAutoField",
                "SmallIntegerField": "SmallAutoField",
            }.get(field_type, field_type)
        return field_type

    def get_table_list(self, cursor):
        cursor.execute("SELECT name, comment FROM nc_catalog.tables ORDER BY name")
        out = [TableInfo(name, "t", comment) for name, comment in cursor.fetchall()]
        if self._has_views(cursor):
            cursor.execute(
                "SELECT name, comment FROM nc_catalog.views "
                "WHERE schema_name = 'public' ORDER BY name"
            )
            out += [TableInfo(name, "v", comment) for name, comment in cursor.fetchall()]
        return out

    def _has_views(self, cursor):
        """Whether the server has views: from 0.5.0 (no error on one before:
        ``owner`` is then the outer query's)."""
        cursor.execute(
            "SELECT (SELECT count(*) FROM nc_catalog.schemas WHERE owner IS DISTINCT FROM '') "
            "FROM (SELECT '' AS owner) AS none"
        )
        return cursor.fetchone()[0] != 0

    def _columns(self, cursor, table_name):
        cursor.execute(
            "SELECT name, type, nullable, default_expr, comment, generated "
            "FROM nc_catalog.columns WHERE table_name = %s ORDER BY position",
            [table_name],
        )
        columns = cursor.fetchall()
        if not columns and self._has_views(cursor):
            cursor.execute(
                "SELECT name, type, true, NULL, NULL, NULL FROM nc_catalog.view_columns "
                "WHERE schema_name = 'public' AND view_name = %s ORDER BY position",
                [table_name],
            )
            columns = cursor.fetchall()
        return columns

    def _sequences(self, cursor, table_name):
        """The sequences of ``table_name``'s columns: {column: sequence}."""
        cursor.execute("SELECT name, owned_by FROM nc_catalog.sequences")
        out = {}
        for name, owned_by in cursor.fetchall():
            if owned_by and "." in owned_by:
                table, column = owned_by.rsplit(".", 1)
                if table == table_name:
                    out[column] = name
        return out

    def get_table_description(self, cursor, table_name):
        sequences = self._sequences(cursor, table_name)
        out = []
        for name, type_text, nullable, default, comment, generated in self._columns(
            cursor, table_name
        ):
            type_name, a, b = parse_type(type_text)
            is_numeric = type_name == "numeric"
            out.append(
                FieldInfo(
                    name=name,
                    type_code=type_name,
                    display_size=None,
                    internal_size=None if is_numeric else a,
                    precision=a if is_numeric else None,
                    scale=b if is_numeric else None,
                    null_ok=nullable,
                    # A sequence's default is the identity's, not a value.
                    default=None if name in sequences else default,
                    collation=None,
                    is_autofield=name in sequences,
                    comment=comment,
                )
            )
        return out

    def get_sequences(self, cursor, table_name, table_fields=()):
        return [
            {"name": seq, "table": table_name, "column": column}
            for column, seq in self._sequences(cursor, table_name).items()
        ]

    def get_relations(self, cursor, table_name):
        cursor.execute(
            "SELECT columns, referenced_table, referenced_columns "
            "FROM nc_catalog.foreign_keys WHERE table_name = %s",
            [table_name],
        )
        out = {}
        for columns, referenced_table, referenced_columns in cursor.fetchall():
            if len(columns) == 1:
                out[columns[0]] = (referenced_columns[0], referenced_table)
        return out

    def get_constraints(self, cursor, table_name):
        constraints = {}
        foreign_keys = {}
        cursor.execute(
            "SELECT name, columns, referenced_table, referenced_columns "
            "FROM nc_catalog.foreign_keys WHERE table_name = %s",
            [table_name],
        )
        for name, columns, ref_table, ref_columns in cursor.fetchall():
            foreign_keys[name] = (columns, ref_table, ref_columns)
        cursor.execute(
            "SELECT name, kind, definition FROM nc_catalog.constraints WHERE table_name = %s",
            [table_name],
        )
        kinds = {}
        for name, kind, definition in cursor.fetchall():
            kinds[name] = (kind, definition)
        cursor.execute(
            "SELECT name, columns, is_unique, is_primary, method, orderings "
            "FROM nc_catalog.indexes WHERE table_name = %s",
            [table_name],
        )
        indexes = cursor.fetchall()
        index_columns = {row[0]: row[1] for row in indexes}
        for name, (kind, definition) in kinds.items():
            columns = []
            if kind == "foreign key":
                columns = list(foreign_keys.get(name, ((), None, ()))[0])
            elif name in index_columns:
                columns = list(index_columns[name])
            elif kind == "check":
                columns = self._check_columns(cursor, table_name, definition)
            fk = foreign_keys.get(name)
            constraints[name] = {
                "columns": columns,
                "primary_key": kind == "primary key",
                "unique": kind in ("primary key", "unique"),
                "foreign_key": (fk[1], fk[2][0]) if fk else None,
                "check": kind == "check",
                "index": False,
                "definition": None,
                "options": None,
            }
        for name, columns, is_unique, is_primary, method, orderings in indexes:
            if name in constraints:
                continue
            expression = any(not re.fullmatch(r"\w+", c) for c in columns)
            constraints[name] = {
                "columns": [None] * len(columns) if expression else list(columns),
                "orders": ["ASC"] * len(columns),
                "primary_key": is_primary,
                "unique": is_unique,
                "foreign_key": None,
                "check": False,
                "index": True,
                "type": Index.suffix if (method or "btree") == "btree" else method,
                "definition": None,
                "options": None,
            }
        return constraints

    def _check_columns(self, cursor, table_name, definition):
        """The table's columns a check's definition names."""
        names = [row[0] for row in self._columns(cursor, table_name)]
        body = definition or ""
        return [n for n in names if re.search(r'(?<![\w"])"?%s"?(?![\w"])' % re.escape(n), body)]
