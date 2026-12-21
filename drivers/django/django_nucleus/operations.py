# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""The SQL Django's queries need, as nucleus writes it."""

import datetime
import ipaddress
import json
import re as _re
import zoneinfo

from django.conf import settings
from django.db.backends.base.operations import BaseDatabaseOperations
from django.db.backends.utils import split_tzname_delta
from django.db.models.constants import OnConflict
from django.utils import timezone

import nucleus



def _zone(tzname):
    """``tzname`` as nucleus's ``AT TIME ZONE`` reads it.  Django writes an
    offset east of UTC as ``+`` (``UTC+05:30``); a zone's text with an
    offset is a POSIX rule, which counts west: the sign turns."""
    name, sign, offset = split_tzname_delta(tzname)
    if not offset:
        return name
    return f"{name}{'-' if sign == '+' else '+'}{offset}"


class DatabaseOperations(BaseDatabaseOperations):
    # EXTRACT's fields: a name, nothing else in it.
    _extract_format_re = _re.compile(r"[A-Z_]+")
    cast_char_field_without_max_length = "varchar"
    explain_prefix = "EXPLAIN"
    cast_data_types = {
        "AutoField": "integer",
        "BigAutoField": "bigint",
        "SmallAutoField": "smallint",
    }
    integer_field_ranges = {
        **BaseDatabaseOperations.integer_field_ranges,
    }

    # --- names and limits

    def quote_name(self, name):
        if name.startswith('"') and name.endswith('"'):
            return name
        return '"%s"' % name.replace('"', '""')

    def max_name_length(self):
        # PostgreSQL's, so that names Django truncates match there too.
        return 63

    def no_limit_value(self):
        return None

    def prepare_sql_script(self, sql):
        return [sql]

    # --- dates and times

    def date_extract_sql(self, lookup_type, sql, params):
        if lookup_type == "week_day":
            return f"EXTRACT(DOW FROM {sql}) + 1", params
        if lookup_type == "iso_week_day":
            return f"EXTRACT(ISODOW FROM {sql})", params
        if lookup_type == "iso_year":
            return f"EXTRACT(ISOYEAR FROM {sql})", params
        lookup_type = lookup_type.upper()
        if not self._extract_format_re.fullmatch(lookup_type):
            raise ValueError(f"Invalid lookup type: {lookup_type!r}")
        return f"EXTRACT({lookup_type} FROM {sql})", params

    def _in_zone(self, sql, params, tzname):
        """``sql`` (a timestamptz) as the local time in ``tzname`` — with
        ``USE_TZ``; without it the session's zone is ``TIME_ZONE`` and the
        value is read on its clock as it is."""
        if tzname and settings.USE_TZ:
            return f"({sql} AT TIME ZONE %s)", (*params, _zone(tzname))
        return sql, params

    def date_trunc_sql(self, lookup_type, sql, params, tzname=None):
        sql, params = self._in_zone(sql, params, tzname)
        return f"CAST(DATE_TRUNC(%s, {sql}) AS date)", (lookup_type, *params)

    def datetime_cast_date_sql(self, sql, params, tzname):
        sql, params = self._in_zone(sql, params, tzname)
        return f"CAST({sql} AS date)", params

    def datetime_cast_time_sql(self, sql, params, tzname):
        sql, params = self._in_zone(sql, params, tzname)
        return f"CAST({sql} AS time)", params

    def datetime_extract_sql(self, lookup_type, sql, params, tzname):
        sql, params = self._in_zone(sql, params, tzname)
        if lookup_type == "second":
            # Whole seconds, as Django's ExtractSecond means.
            return f"EXTRACT(SECOND FROM DATE_TRUNC(%s, {sql}))", ("second", *params)
        return self.date_extract_sql(lookup_type, sql, params)

    def datetime_trunc_sql(self, lookup_type, sql, params, tzname):
        sql, params = self._in_zone(sql, params, tzname)
        return f"DATE_TRUNC(%s, {sql})", (lookup_type, *params)

    def time_extract_sql(self, lookup_type, sql, params):
        if lookup_type == "second":
            return f"EXTRACT(SECOND FROM DATE_TRUNC(%s, {sql}))", ("second", *params)
        return self.date_extract_sql(lookup_type, sql, params)

    def time_trunc_sql(self, lookup_type, sql, params, tzname=None):
        sql, params = self._in_zone(sql, params, tzname)
        return f"CAST(DATE_TRUNC(%s, {sql}) AS time)", (lookup_type, *params)

    def format_for_duration_arithmetic(self, sql):
        return sql

    def subtract_temporals(self, internal_type, lhs, rhs):
        lhs_sql, lhs_params = lhs
        rhs_sql, rhs_params = rhs
        params = (*lhs_params, *rhs_params)
        if internal_type == "DateField":
            # date - date is a count of days in nucleus, as in PostgreSQL.
            return f"(INTERVAL '1 day' * ({lhs_sql} - {rhs_sql}))", params
        return f"({lhs_sql} - {rhs_sql})", params

    # --- lookups

    def lookup_cast(self, lookup_type, internal_type=None):
        lookup = "%s"
        if lookup_type in (
            "iexact", "contains", "icontains", "startswith", "istartswith",
            "endswith", "iendswith", "regex", "iregex",
        ):
            if internal_type in ("GenericIPAddressField", "IPAddressField"):
                lookup = "HOST(%s)"
            else:
                lookup = "%s::text"
        if lookup_type in ("iexact", "icontains", "istartswith", "iendswith"):
            lookup = "UPPER(%s)" % lookup if lookup_type == "iexact" else lookup
        return lookup

    def prep_for_iexact_query(self, x):
        return x

    def regex_lookup(self, lookup_type):
        return "%s ~ %s" if lookup_type == "regex" else "%s ~* %s"

    # --- statements

    def distinct_sql(self, fields, params):
        if fields:
            params = [p for ps in params for p in ps]
            return ["DISTINCT ON (%s)" % ", ".join(fields)], params
        return ["DISTINCT"], []

    # Django 5.2's names for what 6.0's base class does itself
    # (returning_columns, fetch_returned_rows).
    def return_insert_columns(self, fields):
        if not fields:
            return "", ()
        columns = [
            "%s.%s" % (self.quote_name(f.model._meta.db_table), self.quote_name(f.column))
            for f in fields
        ]
        return "RETURNING %s" % ", ".join(columns), ()

    def fetch_returned_insert_rows(self, cursor):
        return cursor.fetchall()

    def fetch_returned_insert_columns(self, cursor, returning_params):
        return cursor.fetchone()

    def bulk_insert_sql(self, fields, placeholder_rows):
        values = ", ".join("(%s)" % ", ".join(row) for row in placeholder_rows)
        return "VALUES " + values

    def on_conflict_suffix_sql(self, fields, on_conflict, update_fields, unique_fields):
        if on_conflict == OnConflict.IGNORE:
            return "ON CONFLICT DO NOTHING"
        if on_conflict == OnConflict.UPDATE:
            return "ON CONFLICT(%s) DO UPDATE SET %s" % (
                ", ".join(map(self.quote_name, unique_fields)),
                ", ".join(
                    f"{field} = EXCLUDED.{field}"
                    for field in map(self.quote_name, update_fields)
                ),
            )
        return super().on_conflict_suffix_sql(fields, on_conflict, update_fields, unique_fields)

    def explain_query_prefix(self, format=None, **options):
        if format and format.upper() != "TEXT":
            raise ValueError(
                "%s is not a recognized format. nucleus does not support any formats."
                % format.upper()
            )
        if options.pop("analyze", False):
            prefix = "EXPLAIN ANALYZE"
        else:
            prefix = "EXPLAIN"
        if options:
            raise ValueError("Unknown options: %s" % ", ".join(sorted(options)))
        return prefix

    def max_in_list_size(self):
        return None

    # --- transactions

    def savepoint_create_sql(self, sid):
        return "SAVEPOINT %s" % self.quote_name(sid)

    def savepoint_commit_sql(self, sid):
        return "RELEASE SAVEPOINT %s" % self.quote_name(sid)

    def savepoint_rollback_sql(self, sid):
        return "ROLLBACK TO SAVEPOINT %s" % self.quote_name(sid)

    # --- flush and sequences

    def sql_flush(self, style, tables, *, reset_sequences=False, allow_cascade=False):
        if not tables:
            return []
        sql = "%s %s%s" % (
            style.SQL_KEYWORD("TRUNCATE"),
            ", ".join(style.SQL_FIELD(self.quote_name(t)) for t in tables),
            style.SQL_KEYWORD(" RESTART IDENTITY") if reset_sequences else "",
        )
        if allow_cascade:
            sql += style.SQL_KEYWORD(" CASCADE")
        return [sql + ";"]

    def sequence_reset_by_name_sql(self, style, sequences):
        sql = []
        for info in sequences:
            sql.append(
                "%s %s %s;"
                % (
                    style.SQL_KEYWORD("ALTER TABLE"),
                    style.SQL_TABLE(self.quote_name(info["table"])),
                    "ALTER COLUMN %s RESTART WITH 1" % self.quote_name(info["column"] or "id"),
                )
            )
        return sql

    def sequence_reset_sql(self, style, model_list):
        from django.db import models

        out = []
        for model in model_list:
            for f in model._meta.local_fields:
                if isinstance(f, models.AutoField) or getattr(f, "db_returning", False) and f.primary_key:
                    table = self.quote_name(model._meta.db_table)
                    column = self.quote_name(f.column)
                    out.append(
                        "%s setval(pg_get_serial_sequence('%s','%s'), "
                        "coalesce(max(%s), 1), max(%s) %s null) %s %s;"
                        % (
                            style.SQL_KEYWORD("SELECT"),
                            model._meta.db_table,
                            f.column,
                            style.SQL_FIELD(column),
                            style.SQL_FIELD(column),
                            style.SQL_KEYWORD("IS NOT"),
                            style.SQL_KEYWORD("FROM"),
                            style.SQL_TABLE(table),
                        )
                    )
                    break
        return out

    # --- values in and out

    def adapt_datefield_value(self, value):
        return value

    def adapt_datetimefield_value(self, value):
        if value is None or hasattr(value, "resolve_expression"):
            return value
        # An aware datetime is its instant; a naive one the session zone's
        # local time (UTC with USE_TZ, TIME_ZONE without).
        return value

    def adapt_timefield_value(self, value):
        if value is None or hasattr(value, "resolve_expression"):
            return value
        if timezone.is_aware(value):
            raise ValueError("nucleus does not take aware times.")
        return value

    def adapt_durationfield_value(self, value):
        # The driver binds a timedelta as an interval.
        return value

    def adapt_decimalfield_value(self, value, max_digits=None, decimal_places=None):
        return value

    def adapt_ipaddressfield_value(self, value):
        if value:
            return ipaddress.ip_address(value)
        return None

    def adapt_json_value(self, value, encoder):
        return nucleus.Ext("json", json.dumps(value, cls=encoder).encode())

    def adapt_integerfield_value(self, value, internal_type):
        return value

    def get_db_converters(self, expression):
        converters = super().get_db_converters(expression)
        internal_type = expression.output_field.get_internal_type()
        if internal_type in ("GenericIPAddressField", "IPAddressField"):
            converters.append(self.convert_ipaddress)
        elif internal_type == "DurationField":
            converters.append(self.convert_durationfield_value)
        elif internal_type == "DateTimeField" and not settings.USE_TZ:
            converters.append(self.convert_naive_datetime)
        return converters

    def convert_ipaddress(self, value, expression, connection):
        if isinstance(value, (ipaddress.IPv4Interface, ipaddress.IPv6Interface)):
            if value.network.prefixlen == value.max_prefixlen:
                return str(value.ip)
            return str(value)
        return value

    def convert_durationfield_value(self, value, expression, connection):
        if isinstance(value, nucleus.Interval):
            # A month as 30 days, as PostgreSQL's drivers have it.
            return datetime.timedelta(
                days=value.months * 30 + value.days, microseconds=value.microseconds
            )
        return value

    def convert_naive_datetime(self, value, expression, connection):
        # Without USE_TZ a datetime is the local time of the session's zone
        # (TIME_ZONE); the driver gives a timestamptz as UTC.
        if isinstance(value, datetime.datetime) and value.tzinfo is not None:
            return value.astimezone(zoneinfo.ZoneInfo(connection.timezone_name)).replace(tzinfo=None)
        return value
