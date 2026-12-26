# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""What nucleus can do, as Django asks it.  Each flag was set by Django's
own test suite run against nucleus (tests/README.md)."""

from django.db.backends.base.features import BaseDatabaseFeatures
from django.utils.functional import cached_property


class DatabaseFeatures(BaseDatabaseFeatures):
    # Time zones, parenthesised set-operation members, FOR UPDATE.
    minimum_database_version = (0, 4, 0)

    # Types.
    has_native_boolean_field = True
    has_native_uuid_field = True
    has_native_duration_field = True
    has_native_json_field = True
    has_real_datatype = True
    supports_unlimited_charfield = True
    supports_temporal_subtraction = True
    supports_timezones = True
    can_introspect_json_field = True
    has_json_operators = True
    supports_json_field_contains = True
    has_json_object_function = True
    supports_primitives_in_json_field = True
    json_key_contains_list_matching_requires_list = True

    # Statements.
    can_return_columns_from_insert = True
    can_return_rows_from_bulk_insert = True
    can_return_rows_from_update = True
    has_bulk_insert = True
    supports_ignore_conflicts = True
    supports_update_conflicts = True
    supports_update_conflicts_with_target = True
    can_distinct_on_fields = True
    supports_aggregate_filter_clause = True
    supports_aggregate_order_by_clause = True
    supports_over_clause = True
    supports_frame_range_fixed_distance = True
    supports_any_value = True
    greatest_least_ignores_nulls = True
    supports_bit_aggregations = False
    # A set operation's member parenthesised, with its own ORDER BY / LIMIT.
    supports_slicing_ordering_in_compound = True
    supports_parentheses_in_compound = True
    requires_casted_case_in_updates = True
    supports_tuple_lookups = True
    supports_uuid4_function = True
    supports_uuid4_function_in_default = True
    supports_uuid7_function = True
    supports_uuid7_function_in_default = True

    # SELECT … FOR UPDATE: the rows returned (before 0.5.0 the tables read)
    # are premises of the commit: a concurrent write fails one of the two
    # with 40001; nothing waits.
    has_select_for_update = True
    has_select_for_update_nowait = True
    has_select_for_update_of = True
    has_select_for_no_key_update = True
    supports_select_for_update_with_limit = True

    # Transactions.
    uses_savepoints = True
    can_release_savepoints = True
    atomic_transactions = True
    can_rollback_ddl = True

    # Constraints and indexes.
    can_defer_constraint_checks = False
    supports_deferrable_unique_constraints = False
    supports_partial_indexes = False
    supports_functions_in_partial_indexes = False
    supports_index_column_ordering = False
    supports_covering_indexes = False
    supports_expression_indexes = True
    can_rename_index = True
    supports_comments = True
    supports_comments_inline = False
    supports_stored_generated_columns = True
    supports_nulls_distinct_unique_constraints = False
    supports_collation_on_charfield = False
    supports_collation_on_textfield = False
    supports_non_deterministic_collations = False
    supports_tablespaces = False
    indexes_foreign_keys = True
    supports_on_delete_db_default = False
    schema_editor_uses_clientside_param_binding = True

    # Ordering.
    nulls_order_largest = True
    supports_order_by_nulls_modifier = True
    order_by_nulls_first = False

    # The test runner.
    can_clone_databases = True
    test_db_allows_multiple_connections = True
    supports_sequence_reset = True

    @cached_property
    def has_select_for_update_skip_locked(self):
        # (On a cluster the server refuses it.)
        return self.connection.get_database_version() >= (0, 5, 0)

    @cached_property
    def django_test_skips(self):
        return {
            "nucleus does not lock rows: a write meeting a FOR UPDATE fails one "
            "of the two transactions at commit (40001) instead of waiting, so "
            "NOWAIT has nothing to refuse.": {
                "select_for_update.tests.SelectForUpdateTests.test_nowait_raises_error_on_block",
                "select_for_update.tests.SelectForUpdateTests.test_raw_lock_not_available",
            },
        }

    @cached_property
    def introspected_field_types(self):
        return {
            **super().introspected_field_types,
            "PositiveBigIntegerField": "BigIntegerField",
            "PositiveIntegerField": "IntegerField",
            "PositiveSmallIntegerField": "SmallIntegerField",
            "GenericIPAddressField": "GenericIPAddressField",
            "DurationField": "DurationField",
        }
