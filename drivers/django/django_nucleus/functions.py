# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""Django's expressions on nucleus.  An expression whose SQL differs by
database has an ``as_<vendor>`` method; where nucleus's SQL is
PostgreSQL's — json's operators, casts with ``::``, ``STRPOS`` — the
PostgreSQL one serves as ``as_nucleus`` too.  The rest are written here."""

from django.db.models import DecimalField, FloatField, Func, TextField
from django.db.models.fields import json as json_fields
from django.db.models.functions import comparison, datetime, json, mixins, text
from django.db.models import lookups

try:  # Django 5.2 has no uuid functions.
    from django.db.models.functions import uuid as uuid_functions
except ImportError:  # pragma: no cover
    uuid_functions = None


def _same_as_postgresql(cls):
    cls.as_nucleus = cls.as_postgresql


def _sha(self, compiler, connection, **extra_context):
    # nucleus's digests take and give bytes; Django's give hex text.
    return self.as_sql(
        compiler,
        connection,
        template="ENCODE(%(function)s(CAST(%(expressions)s AS bytea)), 'hex')",
        **extra_context,
    )


def _decimal_input(self, compiler, connection, **extra_context):
    # LOG and MOD take numerics: a float argument is cast to one, of any
    # precision (PostgreSQL's method names a precision past nucleus's).
    clone = self.copy()
    clone.set_source_expressions(
        [
            Func(expression, template="CAST(%(expressions)s AS numeric)", output_field=DecimalField())
            if isinstance(expression.output_field, FloatField)
            else expression
            for expression in self.get_source_expressions()
        ]
    )
    return clone.as_sql(compiler, connection, **extra_context)


def _json_native(self, compiler, connection, **extra_context):
    # nucleus has JSON_ARRAY / JSON_OBJECT … RETURNING JSONB (SQL:2016),
    # PostgreSQL 16's form; the PostgreSQL method picks it by version.
    copy = self.copy()
    copy.set_source_expressions(
        [
            expression if isinstance(expression, comparison.Cast) else comparison.Cast(expression, expression.output_field)
            for expression in copy.get_source_expressions()
        ]
        if isinstance(self, json.JSONArray)
        else [
            comparison.Cast(expression, TextField()) if index % 2 == 0 else expression
            for index, expression in enumerate(copy.get_source_expressions())
        ]
    )
    return copy.as_native(compiler, connection, returning="JSONB", **extra_context)


def register():
    for cls in (
        json_fields.KeyTransform,
        json_fields.HasKeyLookup,
        lookups.PostgresOperatorLookup,
        comparison.Cast,
        datetime.Now,
        text.ConcatPair,
        text.StrIndex,
    ):
        if hasattr(cls, "as_postgresql"):
            _same_as_postgresql(cls)
    if uuid_functions is not None:
        for name in ("UUID4", "UUID7"):
            cls = getattr(uuid_functions, name, None)
            if cls is not None and hasattr(cls, "as_postgresql"):
                _same_as_postgresql(cls)
    mixins.FixDecimalInputMixin.as_nucleus = _decimal_input
    json.JSONArray.as_nucleus = _json_native
    json.JSONObject.as_nucleus = _json_native
    text.PostgreSQLSHAMixin.as_nucleus = _sha
