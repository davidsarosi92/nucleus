// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nc_catalog`: nucleus's own system catalog, as read-only tables
//! (PLAN.md §M14.5, D13).
//!
//! It describes the database in nucleus's terms — table and index ids,
//! the key prefixes their entries live under, foreign key actions,
//! statistics — and is what nucleus's own tools and documentation use.
//! Its views are registered by the built-in module ([`crate::builtin`]);
//! `pg_catalog` / `information_schema` are another module's, for
//! PostgreSQL clients ([`crate::pgcatalog`]).
//!
//! | table | one row per |
//! |-------|-------------|
//! | `nc_catalog.schemas` | schema (of the session's registry) |
//! | `nc_catalog.tables` | table |
//! | `nc_catalog.collections` | collection (`CREATE COLLECTION`), its JSON Schema |
//! | `nc_catalog.streams` | stream (`CREATE STREAM`, `CREATE CHANGEFEED`): its retention, last `seq` and its time, the table a changefeed follows, the queue whose dead letters it keeps |
//! | `nc_catalog.queues` | task queue (`CREATE QUEUE`): its dead letters' stream, lease, attempts, backoff |
//! | `nc_catalog.consumers` | consumer group of a stream: its position and how far behind it is |
//! | `nc_catalog.columns` | column |
//! | `nc_catalog.views` | view ([`crate::views`]): its query, options and what it reads |
//! | `nc_catalog.view_columns` | column of a view |
//! | `nc_catalog.indexes` | index (the primary index is index 0) |
//! | `nc_catalog.constraints` | primary key, unique, check, foreign key |
//! | `nc_catalog.foreign_keys` | foreign key |
//! | `nc_catalog.foreign_servers` | foreign server (`CREATE SERVER`, PLAN.md §M24): its connector and options |
//! | `nc_catalog.user_mappings` | user mapping of a server — the current role's own and `PUBLIC`'s (an administrator's: all) |
//! | `nc_catalog.foreign_tables` | foreign table: its server, connector and options |
//! | `nc_catalog.foreign_columns` | column of a foreign table |
//! | `nc_catalog.foreign_costs` | a foreign source's measured costs (PLAN.md §M24.5 Y9): reads, until the first row, a row after — this process's |
//! | `nc_catalog.attached` | attached remote schema (`ATTACH SERVER s AS name`, PLAN.md §M24.5 Y8): its server, remote schema and options |
//! | `nc_catalog.statistics` | analyzed column (`ANALYZE`) |
//! | `nc_catalog.statistics_objects` | `CREATE STATISTICS` |
//! | `nc_catalog.column_groups` | set of columns counted together (`ANALYZE`) |
//! | `nc_catalog.dependencies` | functional dependency between two columns (`ANALYZE`) |
//! | `nc_catalog.operators` | operator outside the grammar's own: a type's distance, a module's, or taught (`ALTER TYPE … ADD OPERATOR`) |
//! | `nc_catalog.casts` | cast taught (`ALTER TYPE … ADD CAST`) |
//! | `nc_catalog.orderings` | ordering taught to a type (`ALTER TYPE … ADD ORDERING`) |
//! | `nc_catalog.types` | type (of the session's registry), with its abilities |
//! | `nc_catalog.migrations` | migration applied (`RECORD MIGRATION`, `nucleus migrate`) |
//! | `nc_catalog.advisory_locks` | advisory lock held or waited for ([`crate::advisory`]) |
//! | `nc_catalog.listening_channels` | channel the session listens to (`LISTEN`) |
//! | `nc_catalog.prepared_statements` | statement the session prepared (`PREPARE`) |
//! | `nc_catalog.routines` | stored function or procedure (`CREATE FUNCTION`) |
//! | `nc_catalog.schedules` | schedule ([`crate::schedules`]) the role may see |
//! | `nc_catalog.schedule_runs` | run of one of them |
//! | `nc_catalog.databases` | database of the server the role may enter ([`crate::databases`]) |
//! | `nc_catalog.definitions` | schema object, as the statement that makes it ([`crate::definitions`]) |
//! | `nc_catalog.metrics` | metric series of the process (PLAN.md §M14.18), as the exporters see them |

use std::sync::Arc;

use nucleus_kv::KvTxn;

use crate::catalog::{self, Column, ConstraintKind, Table};
use crate::error::{Error, Result};
use crate::ext::{CallContext, CatalogView, Registry};
use crate::stats::Stats;
use crate::types::{DataType, Row, Value};

const B: DataType = DataType::Bool;
const I: DataType = DataType::BigInt;
const T: DataType = DataType::Text;
const TA: DataType = DataType::Array(&DataType::Text);
const F: DataType = DataType::Float;

const DEFS: &[(&str, &[(&str, DataType)])] = &[
    ("schemas", &[("name", T), ("description", T), ("owner", T)]),
    (
        "tables",
        &[
            ("table_id", I),
            ("name", T),
            ("columns", I),
            ("primary_key", TA),
            ("has_row_id", B),
            ("indexes", I),
            ("checks", I),
            ("foreign_keys", I),
            ("referenced_by", I),
            ("key_prefix", T),
            ("analyzed_rows", I),
            ("owner", T),
            ("row_security", B),
            ("force_row_security", B),
            ("comment", T),
            ("storage", T),
            ("engine", T),
        ],
    ),
    ("storages", &[("name", T)]),
    ("text_analyzers", &[("name", T)]),
    (
        "partitions",
        &[
            ("table_name", T),
            ("partition", T),
            ("strategy", T),
            ("key", TA),
            ("bound", T),
            ("storage", T),
        ],
    ),
    (
        "segments",
        &[
            ("table_name", T),
            ("segment", T),
            ("rows", I),
            ("deleted", I),
            ("bytes", I),
        ],
    ),
    (
        "policies",
        &[
            ("table_name", T),
            ("name", T),
            ("permissive", B),
            ("command", T),
            ("roles", TA),
            ("using", T),
            ("with_check", T),
        ],
    ),
    (
        "roles",
        &[
            ("name", T),
            ("superuser", B),
            ("login", B),
            ("inherit", B),
            ("createrole", B),
            ("createdb", B),
            ("replication", B),
            ("connection_limit", I),
            ("has_password", B),
            ("valid_until", DataType::TimestampTz),
        ],
    ),
    (
        "audit",
        &[
            ("seq", I),
            ("at", DataType::TimestampTz),
            ("kind", T),
            ("ok", B),
            ("code", T),
            ("session_user_name", T),
            ("user_name", T),
            ("client_addr", T),
            ("front_end", T),
            ("auth_method", T),
            ("tls", B),
            ("access_rule", T),
            ("detail", T),
            ("hash", T),
            ("erasure", I),
        ],
    ),
    (
        "audit_chain",
        &[
            ("records", I),
            ("intact", B),
            ("broken_at", I),
            ("problem", T),
            ("removed", I),
        ],
    ),
    (
        "erasures",
        &[
            ("erasure", I),
            ("at", DataType::TimestampTz),
            ("session_user_name", T),
            ("user_name", T),
            ("tables", TA),
            ("rows", I),
            ("scrubbed", B),
            ("found", I),
            ("audit_erased", I),
        ],
    ),
    (
        "database_settings",
        &[
            ("name", T),
            ("value", T),
            ("is_set", B),
            ("default", T),
            ("description", T),
        ],
    ),
    (
        "reads",
        &[
            ("request_id", T),
            ("at", DataType::TimestampTz),
            ("user_name", T),
            ("as_of", I),
            ("tables", TA),
            ("ids", TA),
            ("parameters", T),
            ("statement", T),
            ("erasure", I),
        ],
    ),
    (
        "history",
        &[
            ("retention", DataType::Interval),
            ("oldest_time", DataType::TimestampTz),
            ("oldest_commit", I),
            ("newest_commit", I),
        ],
    ),
    ("branches", &[("name", T), ("parent", T), ("current", B)]),
    (
        "databases",
        &[
            ("name", T),
            ("owner", T),
            ("current", B),
            ("connection_limit", I),
            ("created", DataType::TimestampTz),
            ("comment", T),
            ("directory", T),
        ],
    ),
    (
        "ranges",
        &[
            ("range_id", I),
            ("start_key", DataType::Bytea),
            ("end_key", DataType::Bytea),
            ("generation", I),
            ("sticky", B),
            ("forced", B),
            ("table_name", T),
            ("bytes", I),
            ("load", F),
        ],
    ),
    (
        "migrations",
        &[
            ("version", I),
            ("name", T),
            ("checksum", T),
            ("applied_at", DataType::TimestampTz),
            ("applied_by", T),
        ],
    ),
    (
        "definitions",
        &[
            ("position", I),
            ("kind", T),
            ("name", T),
            ("table_name", T),
            ("definition", T),
        ],
    ),
    (
        "metrics",
        &[
            ("name", T),
            ("kind", T),
            ("labels", T),
            ("value", F),
            ("help", T),
        ],
    ),
    (
        "sessions",
        &[
            ("id", I),
            ("user_name", T),
            ("session_user_name", T),
            ("client_addr", T),
            ("front_end", T),
            ("auth_method", T),
            ("tls", B),
            ("access_rule", T),
            ("read_only", B),
            ("as_role", T),
            ("roles", TA),
            ("started", DataType::TimestampTz),
            ("state", T),
            ("state_changed", DataType::TimestampTz),
            ("statement_number", I),
            ("statement", T),
            ("statement_started", DataType::TimestampTz),
            ("transaction_started", DataType::TimestampTz),
            ("branch", T),
            ("node", I),
            ("key_agreement", T),
        ],
    ),
    (
        "advisory_locks",
        &[
            ("key", I),
            ("key2", I),
            ("shared", B),
            ("held", B),
            ("session_id", I),
        ],
    ),
    ("listening_channels", &[("name", T)]),
    (
        "prepared_statements",
        &[
            ("name", T),
            ("statement", T),
            ("prepared", DataType::TimestampTz),
            ("parameter_types", TA),
            ("result_types", TA),
        ],
    ),
    (
        "statements",
        &[
            ("user_name", T),
            ("query", T),
            ("calls", I),
            ("errors", I),
            ("total_ms", F),
            ("mean_ms", F),
            ("min_ms", F),
            ("max_ms", F),
            ("rows_read", I),
            ("rows_returned", I),
            ("model_calls", I),
            ("model_texts", I),
            ("model_cached", I),
            ("model_tokens", I),
            ("model_errors", I),
            ("model_ms", F),
            ("last_call", DataType::TimestampTz),
        ],
    ),
    (
        "index_advice",
        &[
            ("table_name", T),
            ("columns", TA),
            ("create_statement", T),
            ("statements", I),
            ("calls", I),
            ("rows_read", I),
            ("rows_read_with_index", I),
            ("example_query", T),
            ("plan", T),
        ],
    ),
    (
        "access_rules",
        &[
            ("position", I),
            ("name", T),
            ("roles", TA),
            ("addresses", TA),
            ("front_ends", TA),
            ("auth_methods", TA),
            ("tls", B),
            ("action", T),
            ("read_only", B),
            ("as_role", T),
        ],
    ),
    (
        "tokens",
        &[
            ("name", T),
            ("login", T),
            ("role", T),
            ("read_only", B),
            ("tables", TA),
            ("valid_until", DataType::TimestampTz),
            ("created", DataType::TimestampTz),
            ("created_by", T),
            ("max_rows", I),
            ("max_scan", I),
            ("timeout", DataType::Interval),
            ("rate_per_minute", I),
            ("databases", TA),
        ],
    ),
    (
        "role_settings",
        &[("role", T), ("database", T), ("name", T), ("value", T)],
    ),
    (
        "foreign_servers",
        &[
            ("name", T),
            ("wrapper", T),
            ("owner", T),
            ("options", TA),
            ("secured", T),
        ],
    ),
    (
        "user_mappings",
        &[("server", T), ("role", T), ("options", TA)],
    ),
    (
        "foreign_costs",
        &[
            ("source", T),
            ("reads", I),
            ("startup_ms", F),
            ("row_us", F),
        ],
    ),
    (
        "attached",
        &[
            ("name", T),
            ("server", T),
            ("schema", T),
            ("owner", T),
            ("options", TA),
        ],
    ),
    (
        "views",
        &[
            ("name", T),
            ("columns", TA),
            ("definition", T),
            ("owner", T),
            ("security_invoker", B),
            ("security_barrier", B),
            ("check_option", T),
            ("updatable", B),
            ("reads", TA),
            ("comment", T),
        ],
    ),
    (
        "view_columns",
        &[("view_name", T), ("name", T), ("type", T), ("position", I)],
    ),
    (
        "foreign_tables",
        &[
            ("name", T),
            ("server", T),
            ("wrapper", T),
            ("owner", T),
            ("columns", I),
            ("options", TA),
        ],
    ),
    (
        "foreign_columns",
        &[
            ("table_name", T),
            ("name", T),
            ("type", T),
            ("nullable", B),
            ("position", I),
        ],
    ),
    (
        "secrets",
        &[
            ("name", T),
            ("owner", T),
            ("source", T),
            ("env", T),
            ("created", DataType::TimestampTz),
            ("changed", DataType::TimestampTz),
        ],
    ),
    (
        "keys",
        &[
            ("name", T),
            ("role", T),
            ("id", T),
            ("custody", T),
            ("location", T),
            ("created", DataType::TimestampTz),
        ],
    ),
    (
        "models",
        &[
            ("name", T),
            ("owner", T),
            ("provider", T),
            ("dimensions", I),
            ("max_batch", I),
            ("secret", T),
            ("query_prefix", T),
            ("document_prefix", T),
            ("options", TA),
            ("files", TA),
            ("bytes", I),
            ("created", DataType::TimestampTz),
            ("calls", I),
            ("texts", I),
            ("cached", I),
            ("errors", I),
            ("total_ms", F),
            ("tokens", I),
            ("throttled_ms", F),
            ("batch_tokens", I),
            ("requests_per_minute", I),
            ("tokens_per_minute", I),
            ("parallel", I),
        ],
    ),
    ("model_providers", &[("name", T), ("remote", B)]),
    (
        "sequences",
        &[
            ("name", T),
            ("owner", T),
            ("data_type", T),
            ("start_value", I),
            ("min_value", I),
            ("max_value", I),
            ("increment_by", I),
            ("cycle", B),
            ("cache_size", I),
            ("last_value", I),
            ("owned_by", T),
        ],
    ),
    (
        "chunk_tables",
        &[
            ("table_name", T),
            ("source", T),
            ("column_name", T),
            ("by", T),
            ("size", I),
            ("overlap", I),
            ("model", T),
        ],
    ),
    (
        "collections",
        &[
            ("name", T),
            ("owner", T),
            ("schema", T),
            ("storage", T),
            ("engine", T),
        ],
    ),
    (
        "streams",
        &[
            ("name", T),
            ("owner", T),
            ("retention", DataType::Interval),
            ("max_entries", I),
            ("last_seq", I),
            ("last_time", DataType::TimestampTz),
            ("engine", T),
            ("changefeed_of", T),
            ("queue_of", T),
        ],
    ),
    (
        "queues",
        &[
            ("name", T),
            ("owner", T),
            ("dead_letter", T),
            ("lease", DataType::Interval),
            ("max_attempts", I),
            ("backoff", DataType::Interval),
            ("max_backoff", DataType::Interval),
            ("engine", T),
        ],
    ),
    (
        "consumers",
        &[
            ("stream", T),
            ("consumer_group", T),
            ("position", I),
            ("lag", I),
        ],
    ),
    (
        "sync_shapes",
        &[
            ("name", T),
            ("query", T),
            ("table_name", T),
            ("position", I),
            ("whole", B),
        ],
    ),
    (
        "sync_outbox",
        &[
            ("seq", I),
            ("table_name", T),
            ("op", T),
            ("key", T),
            ("after", T),
            ("before", T),
            ("clock", I),
        ],
    ),
    (
        "embedding_jobs",
        &[
            ("table_name", T),
            ("column_name", T),
            ("model", T),
            ("kind", T),
            ("key", T),
            ("state", T),
            ("attempts", I),
            ("enqueued", DataType::TimestampTz),
            ("next_attempt", DataType::TimestampTz),
            ("error", T),
        ],
    ),
    (
        "role_members",
        &[
            ("role", T),
            ("member", T),
            ("admin_option", B),
            ("condition", T),
        ],
    ),
    (
        "grants",
        &[
            ("kind", T),
            ("object", T),
            ("column", T),
            ("grantee", T),
            ("privilege", T),
            ("grantable", B),
        ],
    ),
    (
        "columns",
        &[
            ("table_id", I),
            ("table_name", T),
            ("position", I),
            ("name", T),
            ("type", T),
            ("nullable", B),
            ("default_expr", T),
            ("in_primary_key", B),
            ("comment", T),
            ("generated", T),
            ("generation_expr", T),
            ("model", T),
            ("model_version", I),
            ("next_model", T),
            ("number", I),
            ("domain", T),
        ],
    ),
    (
        "indexes",
        &[
            ("table_id", I),
            ("table_name", T),
            ("index_id", I),
            ("name", T),
            ("columns", TA),
            ("is_unique", B),
            ("is_primary", B),
            ("key_prefix", T),
            ("orderings", TA),
            ("method", T),
            ("opclasses", TA),
            ("options", TA),
            ("is_ready", B),
            ("predicate", T),
        ],
    ),
    (
        "constraints",
        &[
            ("table_id", I),
            ("table_name", T),
            ("name", T),
            ("kind", T),
            ("definition", T),
            ("is_validated", B),
            ("is_deferrable", B),
            ("is_deferred", B),
        ],
    ),
    (
        "foreign_keys",
        &[
            ("table_id", I),
            ("table_name", T),
            ("name", T),
            ("columns", TA),
            ("referenced_table", T),
            ("referenced_columns", TA),
            ("on_delete", T),
            ("on_update", T),
            ("is_validated", B),
            ("is_deferrable", B),
            ("is_deferred", B),
        ],
    ),
    (
        "statistics",
        &[
            ("table_id", I),
            ("table_name", T),
            ("column_name", T),
            ("rows", I),
            ("nulls", I),
            ("distinct_values", I),
            ("histogram", TA),
        ],
    ),
    (
        "statistics_objects",
        &[
            ("table_id", I),
            ("table_name", T),
            ("name", T),
            ("columns", TA),
        ],
    ),
    (
        "column_groups",
        &[
            ("table_id", I),
            ("table_name", T),
            ("columns", TA),
            ("distinct_values", I),
        ],
    ),
    (
        "dependencies",
        &[
            ("table_id", I),
            ("table_name", T),
            ("from_column", T),
            ("to_column", T),
            ("degree", F),
        ],
    ),
    (
        "operators",
        &[
            ("symbol", T),
            ("left_type", T),
            ("right_type", T),
            ("function", T),
            ("source", T),
        ],
    ),
    (
        "casts",
        &[
            ("from_type", T),
            ("to_type", T),
            ("function", T),
            ("context", T),
        ],
    ),
    (
        "orderings",
        &[("type", T), ("name", T), ("mapping", T), ("used_by", TA)],
    ),
    (
        "enums",
        &[("type", T), ("label", T), ("position", I), ("sort_key", T)],
    ),
    (
        "composites",
        &[
            ("name", T),
            ("attributes", TA),
            ("types", TA),
            ("definition", T),
            ("owner", T),
            ("comment", T),
        ],
    ),
    (
        "domains",
        &[
            ("name", T),
            ("type", T),
            ("over", T),
            ("not_null", B),
            ("default_expr", T),
            ("checks", TA),
            ("definition", T),
            ("owner", T),
            ("comment", T),
        ],
    ),
    (
        "routines",
        &[
            ("name", T),
            ("identity", T),
            ("kind", T),
            ("language", T),
            ("argument_names", TA),
            ("argument_types", TA),
            ("argument_modes", TA),
            ("argument_defaults", TA),
            ("arguments", T),
            ("returns", T),
            ("returns_set", B),
            ("volatility", T),
            ("is_strict", B),
            ("is_security_definer", B),
            ("reach", T),
            ("is_enabled", B),
            ("body", T),
            ("definition", T),
            ("owner", T),
            ("comment", T),
        ],
    ),
    (
        "triggers",
        &[
            ("table_name", T),
            ("name", T),
            ("timing", T),
            ("events", TA),
            ("columns", TA),
            ("level", T),
            ("condition", T),
            ("function", T),
            ("arguments", TA),
            ("old_table", T),
            ("new_table", T),
            ("is_constraint", B),
            ("is_deferrable", B),
            ("initially_deferred", B),
            ("is_enabled", B),
            ("definition", T),
            ("comment", T),
        ],
    ),
    (
        "event_triggers",
        &[
            ("name", T),
            ("event", T),
            ("tags", TA),
            ("function", T),
            ("is_enabled", B),
            ("definition", T),
            ("owner", T),
            ("comment", T),
        ],
    ),
    (
        "schedules",
        &[
            ("name", T),
            ("cron", T),
            ("time_zone", T),
            ("every", T),
            ("branch", T),
            ("on_missed", T),
            ("time_limit", T),
            ("statement", T),
            ("is_enabled", B),
            ("reason", T),
            ("next_run", DataType::TimestampTz),
            ("running_since", DataType::TimestampTz),
            ("last_run", DataType::TimestampTz),
            ("last_status", T),
            ("owner", T),
            ("definition", T),
            ("comment", T),
        ],
    ),
    (
        "schedule_runs",
        &[
            ("schedule", T),
            ("run", I),
            ("status", T),
            ("due", DataType::TimestampTz),
            ("started", DataType::TimestampTz),
            ("finished", DataType::TimestampTz),
            ("result", T),
            ("error_code", T),
            ("error", T),
            ("notices", T),
            ("requested_by", T),
            ("node", I),
        ],
    ),
    (
        "property_graphs",
        &[("name", T), ("owner", T), ("tables", TA), ("definition", T)],
    ),
    (
        "types",
        &[
            ("name", T),
            ("aliases", TA),
            ("category", T),
            ("module", T),
            ("equality", B),
            ("hashing", B),
            ("ordering", B),
            ("key_encoding", B),
            ("distance", T),
            ("encoding_version", I),
            ("stored_version", I),
        ],
    ),
];

/// The views whose rows are about something in a schema, and the columns
/// that name it or what is beside it (its index, its table): these show
/// plain names, their schema in a last column, `schema_name`.  A relation
/// any other column or text names is shown with its schema (`app.orders`;
/// `public`'s without).
const IN_SCHEMAS: &[(&str, &[&str])] = &[
    ("tables", &["name"]),
    ("partitions", &["table_name", "partition"]),
    ("segments", &["table_name"]),
    ("policies", &["table_name"]),
    ("definitions", &["name", "table_name"]),
    ("ranges", &["table_name"]),
    ("index_advice", &["table_name"]),
    ("views", &["name"]),
    ("view_columns", &["view_name"]),
    ("foreign_tables", &["name"]),
    ("foreign_columns", &["table_name"]),
    ("sequences", &["name"]),
    ("chunk_tables", &["table_name"]),
    ("collections", &["name"]),
    ("streams", &["name"]),
    ("queues", &["name"]),
    ("consumers", &["stream"]),
    ("sync_outbox", &["table_name"]),
    ("embedding_jobs", &["table_name"]),
    ("columns", &["table_name"]),
    ("indexes", &["table_name", "name"]),
    ("constraints", &["table_name", "name"]),
    ("foreign_keys", &["table_name"]),
    ("statistics", &["table_name"]),
    ("statistics_objects", &["table_name", "name"]),
    ("column_groups", &["table_name"]),
    ("dependencies", &["table_name"]),
    ("enums", &["type"]),
    ("composites", &["name"]),
    ("domains", &["name"]),
    ("routines", &["name"]),
    ("triggers", &["table_name"]),
    ("property_graphs", &["name"]),
    ("grants", &["object"]),
];

/// The view whose rows name another relation too, in columns of its own.
const FOREIGN_KEYS: &str = "foreign_keys";

/// `rows` of `view` as they are shown: see [`IN_SCHEMAS`].
fn with_schemas(view: &str, columns: &[(&str, DataType)], rows: &mut [Row]) {
    use crate::schemas::split;
    let at = |name: &str| columns.iter().position(|(n, _)| *n == name);
    let own: Vec<usize> = IN_SCHEMAS
        .iter()
        .find(|(v, _)| *v == view)
        .map(|(_, cols)| cols.iter().filter_map(|c| at(c)).collect())
        .unwrap_or_default();
    let referenced = (view == FOREIGN_KEYS)
        .then(|| at("referenced_table"))
        .flatten();
    // The schema of a name, taken off it.
    let take = |v: &mut Value| match v {
        Value::Text(t) => {
            let (schema, name) = split(t);
            let (schema, name) = (schema.to_string(), name.to_string());
            *t = name;
            Value::Text(schema)
        }
        _ => Value::Null,
    };
    for row in rows {
        // (A schema, a model, a server or a cast is in none.)
        let kind = match view {
            "definitions" => Some(&row[1]),
            "grants" => Some(&row[0]),
            _ => None,
        };
        let outside = matches!(kind, Some(Value::Text(k)) if matches!(
            k.as_str(),
            "schema" | "model" | "ordering" | "operator" | "cast" | "secret" | "function"
                | "foreign server" | "database" | "event trigger" | "event trigger state"
                | "event trigger comment" | "schedule" | "schedule owner" | "schedule state"
                | "schedule comment"
        ));
        // (These are named within their table: the schema is the table's.)
        let within = view == "definitions"
            && matches!(kind, Some(Value::Text(k)) if matches!(
                k.as_str(),
                "constraint" | "foreign key" | "policy" | "column" | "statistics" | "trigger"
                    | "trigger state" | "trigger comment"
            ));
        let mut order = own.clone();
        if within {
            order.reverse();
        }
        let mut schema = Value::Null;
        for c in order {
            // (An empty catalog field stays so.)
            let whole = row[c].clone();
            let s = take(&mut row[c]);
            if schema == Value::Null && !outside {
                schema = s;
            } else if s != Value::Null && s != schema {
                // (A partition in another schema than its table's.)
                row[c] = whole;
            }
        }
        let other = referenced.map(|c| take(&mut row[c]));
        for v in row.iter_mut() {
            show(v);
        }
        if !own.is_empty() {
            row.push(schema);
        }
        row.extend(other);
    }
}

/// Every engine's name in `v`'s texts as people write it.
pub(crate) fn show(v: &mut Value) {
    match v {
        Value::Text(t) if t.contains(crate::schemas::SEPARATOR) => {
            *t = crate::schemas::for_people(std::mem::take(t));
        }
        Value::Array(items) => items.iter_mut().for_each(show),
        _ => {}
    }
}

/// An `nc_catalog` view.
struct NcView {
    name: &'static str,
    columns: &'static [(&'static str, DataType)],
}

impl CatalogView for NcView {
    fn schema(&self) -> &str {
        "nc_catalog"
    }

    fn name(&self) -> &str {
        self.name
    }

    fn columns(&self) -> Vec<(String, DataType)> {
        let mut out: Vec<(String, DataType)> = self
            .columns
            .iter()
            .map(|(n, t)| ((*n).to_string(), *t))
            .collect();
        if IN_SCHEMAS.iter().any(|(v, _)| *v == self.name) {
            out.push(("schema_name".into(), T));
        }
        if self.name == FOREIGN_KEYS {
            out.push(("referenced_schema".into(), T));
        }
        out
    }

    fn rows(&self, cx: &CallContext<'_>) -> Result<Vec<Row>> {
        let mut out = rows(self.name, cx.txn(), cx.registry())?;
        with_schemas(self.name, self.columns, &mut out);
        Ok(out)
    }
}

/// Every `nc_catalog` view.
pub fn views() -> Vec<Arc<dyn CatalogView>> {
    DEFS.iter()
        .map(|(name, columns)| Arc::new(NcView { name, columns }) as Arc<dyn CatalogView>)
        .collect()
}

/// A column's type as SQL declares it: its domain, else [`base_text`].
pub fn type_text(c: &Column) -> String {
    match &c.domain {
        Some(d) => crate::definitions::ident(d),
        None => base_text(c),
    }
}

/// A column's type — a domain's base type — as nucleus writes it.
pub fn base_text(c: &Column) -> String {
    type_with(c.ty, c.max_len, c.numeric)
}

/// Type `ty` with its modifiers, as nucleus writes it.
pub fn type_with(ty: DataType, max_len: Option<u32>, numeric: Option<(u32, u32)>) -> String {
    match (ty, max_len, numeric) {
        (DataType::Text, Some(n), _) => format!("varchar({n})"),
        (DataType::Char, Some(n), _) => format!("char({n})"),
        (DataType::Numeric, _, Some((p, s))) => format!("numeric({p},{s})"),
        (DataType::Ext(t), Some(n), _) => format!("{}({n})", t.name()),
        (DataType::Timestamp, ..) => "timestamp".into(),
        (DataType::TimestampTz, ..) => "timestamptz".into(),
        (t, ..) => sql_name(t),
    }
}

/// A type's name as SQL reads it: a type in a schema by both names, each
/// quoted where it must be.
pub fn sql_name(t: DataType) -> String {
    match t {
        DataType::Array(e) => format!("{}[]", sql_name(*e)),
        t if t.name().contains(crate::schemas::SEPARATOR) => crate::definitions::ident(t.name()),
        t => t.name().into(),
    }
}

/// Options as `key=value` texts (PostgreSQL's `srvoptions` form).
fn options_array(o: &[(String, String)]) -> Value {
    Value::Array(
        o.iter()
            .map(|(k, v)| Value::Text(format!("{k}={v}")))
            .collect(),
    )
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn text(s: impl Into<String>) -> Value {
    Value::Text(s.into())
}

fn names(t: &Table, cols: &[usize]) -> Value {
    Value::Array(
        cols.iter()
            .map(|&c| text(t.columns[c].name.clone()))
            .collect(),
    )
}

fn id(t: &Table) -> Value {
    Value::Int(i64::from(t.id))
}

/// The rows of `nc_catalog.<name>`.
fn rows(name: &str, txn: &dyn KvTxn, registry: &Registry) -> Result<Vec<Row>> {
    let tables = catalog::tables(txn)?;
    let mut out: Vec<Row> = Vec::new();
    match name {
        "schemas" => {
            for s in registry.schemas() {
                out.push(vec![
                    text(s.name.clone()),
                    text(s.description.clone()),
                    Value::Null,
                ]);
            }
            for s in crate::schemas::all(txn)? {
                out.push(vec![text(s.name), text(""), text(s.owner)]);
            }
        }
        "tables" => {
            let stats = Stats::new(txn);
            for t in &tables {
                out.push(vec![
                    id(t),
                    text(t.name.clone()),
                    Value::Int(t.columns.len() as i64),
                    names(t, &t.primary_key),
                    Value::Bool(t.primary_key.is_empty()),
                    Value::Int(t.indexes.len() as i64),
                    Value::Int(t.checks.len() as i64),
                    Value::Int(t.foreign_keys.len() as i64),
                    Value::Int(t.referenced_by.len() as i64),
                    text(hex(&t.data_prefix())),
                    stats
                        .of(t)
                        .map_or(Value::Null, |s| Value::Int(s.rows as i64)),
                    t.owner.clone().map_or(Value::Null, text),
                    Value::Bool(t.row_security),
                    Value::Bool(t.force_row_security),
                    t.comment.clone().map_or(Value::Null, text),
                    text(t.storage.clone()),
                    text(t.engine.name().to_string()),
                ]);
            }
        }
        "partitions" => {
            for t in &tables {
                let Some(spec) = &t.partition_by else {
                    continue;
                };
                let strategy = match spec.kind {
                    crate::partition::Kind::Range => "range",
                    crate::partition::Kind::List => "list",
                    crate::partition::Kind::Hash => "hash",
                };
                for p in crate::partition::partitions(txn, t)? {
                    let bound = p
                        .partition_of
                        .as_ref()
                        .map(|(_, b)| b.render())
                        .unwrap_or_default();
                    out.push(vec![
                        text(t.name.clone()),
                        text(p.name.clone()),
                        text(strategy),
                        names(t, &spec.columns),
                        text(bound),
                        text(p.storage.clone()),
                    ]);
                }
            }
        }
        "storages" => {
            for name in crate::storage::names() {
                out.push(vec![text(name)]);
            }
        }
        "text_analyzers" => {
            for name in crate::text::names() {
                out.push(vec![text(name)]);
            }
        }
        "segments" => {
            for t in tables
                .iter()
                .filter(|t| t.storage == crate::column_store::COLUMN)
            {
                for (id, rows, gone, bytes) in crate::column_store::segment_info(txn, t)? {
                    out.push(vec![
                        text(t.name.clone()),
                        text(format!("{id:016x}")),
                        Value::Int(rows as i64),
                        Value::Int(gone as i64),
                        Value::Int(bytes as i64),
                    ]);
                }
            }
        }
        "roles" => {
            for r in crate::roles::all(txn)? {
                out.push(vec![
                    text(r.name),
                    Value::Bool(r.superuser),
                    Value::Bool(r.login),
                    Value::Bool(r.inherit),
                    Value::Bool(r.createrole),
                    Value::Bool(r.createdb),
                    Value::Bool(r.replication),
                    r.connection_limit
                        .map_or(Value::Null, |n| Value::Int(i64::from(n))),
                    Value::Bool(r.password.is_some()),
                    r.valid_until.map_or(Value::Null, Value::TimestampTz),
                ]);
            }
        }
        // The audit log is an administrator's.
        "audit" if crate::access::current().superuser => {
            for r in crate::audit::all(txn)? {
                out.push(vec![
                    Value::Int(r.seq as i64),
                    Value::TimestampTz(r.at),
                    text(r.kind),
                    Value::Bool(r.ok),
                    if r.code.is_empty() {
                        Value::Null
                    } else {
                        text(r.code)
                    },
                    text(r.session_user),
                    text(r.user),
                    r.context
                        .client_addr
                        .map_or(Value::Null, |a| text(crate::rules::host(a).host_text())),
                    text(r.context.front_end),
                    text(r.context.auth_method),
                    Value::Bool(r.context.tls),
                    r.rule.map_or(Value::Null, text),
                    if r.erased.is_some() {
                        Value::Null
                    } else {
                        text(r.detail)
                    },
                    text(crate::audit::hex(&r.hash)),
                    r.erased.map_or(Value::Null, |e| Value::Int(e as i64)),
                ]);
            }
        }
        "audit_chain" if crate::access::current().superuser => {
            let c = crate::audit::check(txn)?;
            out.push(vec![
                Value::Int(c.records as i64),
                Value::Bool(c.intact),
                c.broken_at.map_or(Value::Null, |n| Value::Int(n as i64)),
                c.problem.map_or(Value::Null, text),
                Value::Int(c.removed as i64),
            ]);
        }
        "audit" | "audit_chain" => {}
        // An administrator's, and each role's own.
        "erasures" => {
            let who = crate::access::current();
            for e in crate::forget::all(txn)? {
                if !who.superuser && e.user != who.user {
                    continue;
                }
                out.push(vec![
                    Value::Int(e.seq as i64),
                    Value::TimestampTz(e.at),
                    text(e.session_user),
                    text(e.user),
                    Value::Array(
                        e.tables
                            .into_iter()
                            .map(|(t, n)| text(format!("{t}: {n}")))
                            .collect(),
                    ),
                    Value::Int(e.rows as i64),
                    Value::Bool(e.scrubbed),
                    e.found.map_or(Value::Null, |n| Value::Int(n as i64)),
                    Value::Int(e.audit as i64),
                ]);
            }
        }
        "database_settings" => {
            for (k, value, set) in crate::dbsettings::all(txn)? {
                out.push(vec![
                    text(k.name.to_string()),
                    text(value),
                    Value::Bool(set),
                    text(k.default.to_string()),
                    text(k.description.to_string()),
                ]);
            }
        }
        "reads" => {
            // The read records (§M14.24 R5): an administrator's all, a
            // role's own; an erased one's fields gone, its erasure named.
            let who = crate::access::current();
            let list = |s: &str| {
                Value::Array(
                    s.split(", ")
                        .filter(|x| !x.is_empty())
                        .map(|x| text(x.to_string()))
                        .collect(),
                )
            };
            for r in crate::audit::all(txn)? {
                if r.kind != "read" || (!who.superuser && r.user != who.user) {
                    continue;
                }
                let erasure = r.erased.map_or(Value::Null, |e| Value::Int(e as i64));
                let mut row = match crate::audit::read_fields(&r.detail) {
                    Some([request, at, tables, ids, params, statement]) => vec![
                        text(request),
                        Value::TimestampTz(r.at),
                        text(r.user.clone()),
                        at.parse().map_or(Value::Null, Value::Int),
                        list(&tables),
                        list(&ids),
                        text(params),
                        text(statement),
                    ],
                    None => vec![
                        Value::Null,
                        Value::TimestampTz(r.at),
                        text(r.user.clone()),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        Value::Null,
                        Value::Null,
                    ],
                };
                row.push(erasure);
                out.push(row);
            }
        }
        "history" => {
            // How far back a time reaches (PLAN.md §M14.14): one row.
            if let Some(kv) = crate::datetime::current_kv() {
                let commit = |ts: nucleus_kv::Timestamp| {
                    ts.to_string()
                        .parse::<i64>()
                        .map_or(Value::Null, Value::Int)
                };
                let keep = kv.history_time();
                let reach = kv.reach()?;
                out.push(vec![
                    if keep.is_zero() {
                        Value::Null
                    } else {
                        let us = i64::try_from(keep.as_micros()).unwrap_or(i64::MAX);
                        Value::Interval(crate::datetime::Interval {
                            months: 0,
                            days: (us / 86_400_000_000) as i32,
                            micros: us % 86_400_000_000,
                        })
                    },
                    reach.map_or(Value::Null, |(_, t)| {
                        Value::TimestampTz(crate::datetime::from_system(t))
                    }),
                    reach.map_or(Value::Null, |(ts, _)| commit(ts)),
                    kv.newest().map_or(Value::Null, commit),
                ]);
            }
        }
        "migrations" => {
            for m in crate::migrations::all(txn)? {
                out.push(vec![
                    Value::Int(m.version as i64),
                    text(m.name),
                    text(m.checksum),
                    Value::TimestampTz(m.applied_at),
                    text(m.applied_by),
                ]);
            }
        }
        "definitions" => {
            for (i, d) in crate::definitions::all(txn)?.into_iter().enumerate() {
                out.push(vec![
                    Value::Int(i as i64 + 1),
                    text(d.kind),
                    text(d.name),
                    d.table.map_or(Value::Null, text),
                    text(d.sql),
                ]);
            }
        }
        "ranges" => {
            // The ranges the database's store is cut into (PLAN.md §M18):
            // none when it is not; each with the table its start lies in
            // about how many bytes it holds (§M18 S3) and its requests a
            // second at the last check (S4).
            if let Some(kv) = crate::datetime::current_kv()
                && let Some(ranges) = kv.ranges()?
            {
                let prefix = |t: &Table| t.data_prefix();
                for r in ranges {
                    let table = tables
                        .iter()
                        .find(|t| r.start.starts_with(&prefix(t)))
                        .map_or(Value::Null, |t| text(t.name.clone()));
                    out.push(vec![
                        Value::Int(i64::try_from(r.id).unwrap_or(i64::MAX)),
                        Value::Bytea(r.start.into()),
                        r.end.map_or(Value::Null, |e| Value::Bytea(e.into())),
                        Value::Int(i64::try_from(r.generation).unwrap_or(i64::MAX)),
                        Value::Bool(r.sticky),
                        Value::Bool(r.forced),
                        table,
                        r.bytes.map_or(Value::Null, |n| {
                            Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
                        }),
                        r.load.map_or(Value::Null, Value::Float),
                    ]);
                }
            }
        }
        "branches" => {
            // The database's branches (PLAN.md §M14.13).
            if let Some(kv) = crate::datetime::current_kv() {
                for (name, parent, current) in crate::branches::rows(&*kv)? {
                    out.push(vec![
                        text(name),
                        parent.map_or(Value::Null, text),
                        Value::Bool(current),
                    ]);
                }
            }
        }
        "metrics" => {
            // The process's metrics, as the exporters see them (PLAN.md
            // §M14.18); histograms as Prometheus has them: `_bucket` by
            // `le`, `_sum`, `_count`.
            // A database's own: of those the role may enter, for the others
            // are not to be known of.
            let mut snapshot = nucleus_platform::metrics::global().snapshot();
            let known: Vec<String> = crate::databases::visible(txn)?
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            for f in snapshot.families.values_mut() {
                f.samples.retain(|s| {
                    (s.labels.iter()).all(|(k, v)| k != "database" || known.contains(v))
                });
            }
            for (name, row) in metric_rows(&snapshot) {
                let (kind, labels, value, help) = row;
                out.push(vec![
                    text(name),
                    text(kind.to_string()),
                    text(labels),
                    Value::Float(value),
                    text(help),
                ]);
            }
        }
        "advisory_locks" => {
            for l in crate::advisory::all(txn.instance()) {
                let (key, key2) = match l.key {
                    crate::advisory::Key::One(k) => (Value::Int(k), Value::Null),
                    crate::advisory::Key::Two(a, b) => (Value::Int(a.into()), Value::Int(b.into())),
                };
                out.push(vec![
                    key,
                    key2,
                    Value::Bool(l.shared),
                    Value::Bool(l.held),
                    l.session.map_or(Value::Null, |n| Value::Int(n as i64)),
                ]);
            }
        }
        "listening_channels" => {
            out.extend(
                crate::notify::listening()
                    .into_iter()
                    .map(|c| vec![text(c)]),
            );
        }
        "prepared_statements" => {
            let named = |t: Option<DataType>| {
                text(t.map_or("unknown".into(), |t| crate::schemas::shown(&t.to_string())))
            };
            for (name, p) in crate::prepared::all() {
                out.push(vec![
                    text(name),
                    text(p.whole.clone()),
                    Value::TimestampTz(p.at),
                    Value::Array(p.params.iter().map(|t| named(*t)).collect()),
                    (p.columns.as_ref()).map_or(Value::Null, |c| {
                        Value::Array(c.iter().map(|c| named(Some(c.ty))).collect())
                    }),
                ]);
            }
        }
        "sessions" => {
            let node = crate::sessions::node();
            for s in crate::sessions::visible(txn)? {
                let (state, doing) = (s.state(), s.doing);
                let s = s.info;
                let ran = doing.statement != 0;
                let client = s.client();
                let keys = s.context.key_agreement.filter(|k| !k.is_empty());
                out.push(vec![
                    Value::Int(s.id as i64),
                    text(s.user),
                    text(s.session_user),
                    client.map_or(Value::Null, |a| text(a.host_text())),
                    text(s.context.front_end),
                    text(s.context.auth_method),
                    Value::Bool(s.context.tls),
                    s.rule.map_or(Value::Null, text),
                    Value::Bool(s.read_only),
                    s.as_role.map_or(Value::Null, text),
                    Value::Array(s.roles.into_iter().map(text).collect()),
                    Value::TimestampTz(s.started),
                    text(state.to_string()),
                    Value::TimestampTz(if ran { doing.changed } else { s.started }),
                    if ran {
                        Value::Int(doing.statement as i64)
                    } else {
                        Value::Null
                    },
                    doing.text.map_or(Value::Null, text),
                    if ran {
                        Value::TimestampTz(doing.started)
                    } else {
                        Value::Null
                    },
                    doing.transaction.map_or(Value::Null, Value::TimestampTz),
                    text(s.branch),
                    node.map_or(Value::Null, |n| Value::Int(n as i64)),
                    keys.map_or(Value::Null, text),
                ]);
            }
        }
        "statements" => {
            let who = crate::access::current();
            let kv = crate::datetime::current_kv();
            let ms = |d: std::time::Duration| Value::Float(d.as_secs_f64() * 1000.0);
            for s in kv
                .map(|kv| crate::statements::all(&kv, (!who.superuser).then_some(&who.user)))
                .unwrap_or_default()
            {
                out.push(vec![
                    text(s.user),
                    text(s.query),
                    Value::Int(s.calls as i64),
                    Value::Int(s.errors as i64),
                    ms(s.total),
                    Value::Float(s.total.as_secs_f64() * 1000.0 / s.calls.max(1) as f64),
                    ms(s.min),
                    ms(s.max),
                    Value::Int(s.rows_read as i64),
                    Value::Int(s.rows_returned as i64),
                    Value::Int(s.models.calls as i64),
                    Value::Int(s.models.texts as i64),
                    Value::Int(s.models.cached as i64),
                    Value::Int(s.models.tokens as i64),
                    Value::Int(s.models.errors as i64),
                    Value::Float(s.models.micros as f64 / 1000.0),
                    Value::TimestampTz(s.last),
                ]);
            }
        }
        "index_advice" => {
            let who = crate::access::current();
            let stats = crate::datetime::current_kv()
                .map(|kv| crate::statements::all(&kv, (!who.superuser).then_some(&who.user)))
                .unwrap_or_default();
            for a in crate::advisor::advise(txn, registry, &stats)? {
                out.push(vec![
                    text(a.table),
                    Value::Array(a.columns.into_iter().map(text).collect()),
                    text(a.create),
                    Value::Int(a.statements as i64),
                    Value::Int(a.calls as i64),
                    Value::Int(a.rows_read.round() as i64),
                    Value::Int(a.rows_read_with.round() as i64),
                    text(a.example),
                    text(a.plan.join("\n")),
                ]);
            }
        }
        "access_rules" => {
            let list = |v: Vec<String>| Value::Array(v.into_iter().map(text).collect());
            for r in crate::rules::all(txn)? {
                let (action, read_only, as_role) = match r.action {
                    crate::rules::Action::Reject => ("REJECT", false, None),
                    crate::rules::Action::Allow { read_only, as_role } => {
                        ("ALLOW", read_only, as_role)
                    }
                };
                out.push(vec![
                    Value::Int(i64::from(r.position)),
                    text(r.name),
                    list(r.roles),
                    list(r.from),
                    list(r.via),
                    list(r.auth),
                    r.tls.map_or(Value::Null, Value::Bool),
                    text(action.to_string()),
                    Value::Bool(read_only),
                    as_role.map_or(Value::Null, text),
                ]);
            }
        }
        "tokens" => {
            let names: std::collections::HashMap<u64, String> = (crate::databases::all(txn)?)
                .into_iter()
                .map(|d| (d.id, d.name))
                .chain([(0, crate::privileges::DATABASE.to_string())])
                .collect();
            for t in crate::tokens::visible(txn)? {
                let held = t.ceiling().databases.map_or(Value::Null, |d| {
                    Value::Array(
                        d.iter()
                            .filter_map(|id| names.get(id).cloned())
                            .map(text)
                            .collect(),
                    )
                });
                out.push(vec![
                    text(t.name),
                    text(t.login),
                    text(t.role),
                    Value::Bool(t.read_only),
                    t.tables.map_or(Value::Null, |ts| {
                        Value::Array(ts.into_iter().map(text).collect())
                    }),
                    t.valid_until.map_or(Value::Null, Value::TimestampTz),
                    Value::TimestampTz(t.created),
                    text(t.created_by),
                    t.budget.rows.map_or(Value::Null, |n| Value::Int(n as i64)),
                    t.budget.scan.map_or(Value::Null, |n| Value::Int(n as i64)),
                    t.budget.timeout.map_or(Value::Null, |us| {
                        Value::Interval(crate::datetime::Interval {
                            months: 0,
                            days: 0,
                            micros: us,
                        })
                    }),
                    t.budget
                        .rate
                        .map_or(Value::Null, |n| Value::Int(i64::from(n))),
                    held,
                ]);
            }
        }
        "role_settings" => {
            for (s, database) in crate::role_settings::visible(txn)? {
                out.push(vec![
                    s.role.map_or(Value::Null, text),
                    database.map_or(Value::Null, text),
                    text(s.name),
                    text(s.value),
                ]);
            }
        }
        "streams" => {
            for t in tables.iter().filter(|t| crate::stream::is_stream(t)) {
                let spec = t.stream.clone().unwrap_or_default();
                let (last, at) = crate::stream::last(txn, t)?;
                out.push(vec![
                    text(t.name.clone()),
                    t.owner.clone().map_or(Value::Null, text),
                    spec.retention.map_or(Value::Null, Value::Interval),
                    spec.max_entries
                        .map_or(Value::Null, |n| Value::Int(n as i64)),
                    Value::Int(last),
                    at.map_or(Value::Null, Value::TimestampTz),
                    text(t.engine.name().to_string()),
                    crate::changefeed::source_of(txn, t)?.map_or(Value::Null, text),
                    match spec.queue {
                        Some(id) => crate::changefeed::table_by_id(txn, id)?
                            .map_or(Value::Null, |q| text(q.name)),
                        None => Value::Null,
                    },
                ]);
            }
        }
        "queues" => {
            for t in &tables {
                let Some(spec) = &t.queue else { continue };
                let dead = crate::changefeed::table_by_id(txn, spec.dead)?;
                out.push(vec![
                    text(t.name.clone()),
                    t.owner.clone().map_or(Value::Null, text),
                    dead.map_or(Value::Null, |d| text(d.name)),
                    Value::Interval(spec.lease),
                    Value::Int(i64::from(spec.max_attempts)),
                    Value::Interval(spec.backoff),
                    Value::Interval(spec.max_backoff),
                    text(t.engine.name().to_string()),
                ]);
            }
        }
        "consumers" => {
            for t in tables.iter().filter(|t| crate::stream::is_stream(t)) {
                let (last, _) = crate::stream::last(txn, t)?;
                for (group, at) in crate::stream::groups(txn, t)? {
                    out.push(vec![
                        text(t.name.clone()),
                        text(group),
                        Value::Int(at),
                        Value::Int((last - at).max(0)),
                    ]);
                }
            }
        }
        "sync_shapes" => out.extend(crate::sync::device::shape_rows(txn)?),
        "sync_outbox" => out.extend(crate::sync::device::outbox_rows(txn)?),
        "collections" => {
            for t in tables.iter().filter(|t| t.collection) {
                out.push(vec![
                    text(t.name.clone()),
                    t.owner.clone().map_or(Value::Null, text),
                    crate::collection::schema(t).map_or(Value::Null, text),
                    text(t.storage.clone()),
                    text(t.engine.name().to_string()),
                ]);
            }
        }
        "chunk_tables" => {
            for t in &tables {
                let Some(spec) = &t.chunks else { continue };
                let Some(fk) = t.foreign_keys.iter().find(|f| f.name == spec.fk) else {
                    continue;
                };
                let column = catalog::get_table(txn, &fk.table)?
                    .and_then(|s| s.columns.get(spec.column).map(|c| c.name.clone()))
                    .unwrap_or_default();
                out.push(vec![
                    text(t.name.clone()),
                    text(fk.table.clone()),
                    text(column),
                    text(spec.by.clone()),
                    Value::Int(i64::from(spec.size)),
                    Value::Int(i64::from(spec.overlap)),
                    spec.model.clone().map_or(Value::Null, text),
                ]);
            }
        }
        "embedding_jobs" => {
            // The jobs of the tables the current role may read (a job
            // names its row's key).
            let checker = crate::privileges::Checker::new();
            let visible = |t: &Table| {
                checker
                    .has_any_column(txn, &t.name, crate::privileges::SELECT)
                    .unwrap_or(false)
            };
            for j in crate::embedding::jobs(txn, &visible)? {
                out.push(vec![
                    text(j.table),
                    text(j.column),
                    text(j.model),
                    text(if j.next { "next" } else { "current" }),
                    text(j.key),
                    text(j.state),
                    Value::Int(i64::from(j.attempts)),
                    Value::TimestampTz(j.enqueued),
                    j.next_attempt.map_or(Value::Null, Value::TimestampTz),
                    j.error.map_or(Value::Null, text),
                ]);
            }
        }
        "sequences" => {
            // The sequences the current role may use or read.
            let checker = crate::privileges::Checker::new();
            for s in crate::sequences::all(txn)? {
                if !checker.has(
                    txn,
                    crate::privileges::Kind::Sequence,
                    &s.name,
                    crate::privileges::USAGE
                        | crate::privileges::SELECT
                        | crate::privileges::UPDATE,
                    None,
                )? {
                    continue;
                }
                let last = crate::sequences::last_value(txn, &s)?;
                out.push(vec![
                    text(s.name.clone()),
                    text(s.owner.clone()),
                    text(crate::sequences::type_word(s.ty).to_string()),
                    Value::Int(s.start),
                    Value::Int(s.min),
                    Value::Int(s.max),
                    Value::Int(s.increment),
                    Value::Bool(s.cycle),
                    Value::Int(s.cache),
                    last.map_or(Value::Null, Value::Int),
                    s.owned_by
                        .map_or(Value::Null, |(t, c)| text(format!("{t}.{c}"))),
                ]);
            }
        }
        "models" => {
            // The models the current role may call.
            let checker = crate::privileges::Checker::new();
            for m in crate::models::all(txn)? {
                if !checker.has(
                    txn,
                    crate::privileges::Kind::Model,
                    &m.name,
                    crate::privileges::USAGE,
                    None,
                )? {
                    continue;
                }
                let c = crate::models::calls_of(&m.name);
                let limit = |n: u32| {
                    if n == 0 {
                        Value::Null
                    } else {
                        Value::Int(i64::from(n))
                    }
                };
                let opt = |o: Option<String>| o.map_or(Value::Null, text);
                out.push(vec![
                    text(m.name),
                    text(m.owner),
                    text(m.provider),
                    Value::Int(i64::from(m.dimensions)),
                    Value::Int(i64::from(m.max_batch)),
                    opt(m.secret),
                    opt(m.query_prefix),
                    opt(m.document_prefix),
                    Value::Array(
                        m.options
                            .0
                            .into_iter()
                            .map(|(k, v)| text(format!("{k}={v}")))
                            .collect(),
                    ),
                    Value::Array(m.files.iter().map(|f| text(f.name.clone())).collect()),
                    Value::Int(m.files.iter().map(|f| f.len as i64).sum()),
                    Value::TimestampTz(m.created),
                    Value::Int(c.calls as i64),
                    Value::Int(c.texts as i64),
                    Value::Int(c.cached as i64),
                    Value::Int(c.errors as i64),
                    Value::Float(c.micros as f64 / 1000.0),
                    Value::Int(c.tokens as i64),
                    Value::Float(c.throttled as f64 / 1000.0),
                    limit(m.limits.batch_tokens),
                    limit(m.limits.requests_per_minute),
                    limit(m.limits.tokens_per_minute),
                    limit(m.limits.parallel),
                ]);
            }
        }
        "model_providers" => {
            for name in crate::models::provider_names() {
                let remote = crate::models::provider(&name)?.remote();
                out.push(vec![text(name), Value::Bool(remote)]);
            }
        }
        "keys" if crate::access::current().superuser => {
            // The key hierarchy (PLAN.md §M14.30 K1): ids, custody, where,
            // when made — never a key.  Empty without a custody installed.
            if let Some(c) = crate::keys::custody_of(txn.instance()) {
                for k in c
                    .list()
                    .map_err(|e| Error::prerequisite(format!("keys: {e}")))?
                {
                    out.push(vec![
                        text(k.name),
                        text(k.role),
                        text(k.id),
                        text(k.custody),
                        text(k.location),
                        k.created.map_or(Value::Null, Value::TimestampTz),
                    ]);
                }
            }
        }
        "foreign_servers" => {
            for sv in crate::foreign::servers(txn)? {
                let secured = crate::foreign::secured(&sv);
                out.push(vec![
                    text(sv.name),
                    text(sv.wrapper),
                    text(sv.owner),
                    options_array(&sv.options),
                    secured.map_or(Value::Null, text),
                ]);
            }
        }
        "user_mappings" => {
            // A mapping names a remote login (never a password: that is a
            // secret's): the current role's own and PUBLIC's.
            let who = crate::access::current();
            for m in crate::foreign::mappings(txn)? {
                if !who.superuser && m.role != who.user && m.role != crate::foreign::PUBLIC {
                    continue;
                }
                out.push(vec![
                    text(m.server),
                    text(m.role),
                    options_array(&m.options),
                ]);
            }
        }
        "foreign_costs" => {
            for (k, c) in crate::foreign::source_costs() {
                out.push(vec![
                    text(k),
                    Value::Int(c.reads as i64),
                    Value::Float(c.startup_us / 1e3),
                    c.row_us.map_or(Value::Null, Value::Float),
                ]);
            }
        }
        "attached" => {
            for a in crate::foreign::attachments(txn)? {
                out.push(vec![
                    text(a.name.clone()),
                    text(a.server.clone()),
                    text(a.schema().to_string()),
                    text(a.owner),
                    options_array(&a.options),
                ]);
            }
        }
        "views" => {
            let texts = |v: Vec<String>| Value::Array(v.into_iter().map(text).collect());
            for v in crate::views::all(txn)? {
                let updatable = crate::binder::view_write::updatable(txn, registry, &v)?;
                let definition = text(crate::views::definition(txn, &v)?);
                let reads: std::collections::BTreeSet<String> = v
                    .bases
                    .iter()
                    .map(|b| crate::schemas::shown(&b.now))
                    .collect();
                out.push(vec![
                    text(v.name),
                    texts(v.columns.into_iter().map(|(n, _)| n).collect()),
                    definition,
                    text(v.owner),
                    Value::Bool(v.invoker),
                    Value::Bool(v.barrier),
                    match v.check {
                        None => Value::Null,
                        Some(crate::views::Check::Local) => text("local"),
                        Some(crate::views::Check::Cascaded) => text("cascaded"),
                    },
                    Value::Bool(updatable),
                    texts(reads.into_iter().collect()),
                    v.comment.map_or(Value::Null, text),
                ]);
            }
        }
        "view_columns" => {
            for v in crate::views::all(txn)? {
                for (i, (name, ty)) in v.columns.into_iter().enumerate() {
                    out.push(vec![
                        text(v.name.clone()),
                        text(name),
                        text(ty.name().to_string()),
                        Value::Int(i as i64 + 1),
                    ]);
                }
            }
        }
        "foreign_tables" => {
            let servers = crate::foreign::servers(txn)?;
            for t in crate::foreign::tables(txn)? {
                let wrapper = servers
                    .iter()
                    .find(|sv| sv.name == t.server)
                    .map_or(Value::Null, |sv| text(sv.wrapper.clone()));
                out.push(vec![
                    text(t.name),
                    text(t.server),
                    wrapper,
                    text(t.owner),
                    Value::Int(t.columns.len() as i64),
                    options_array(&t.options),
                ]);
            }
        }
        "foreign_columns" => {
            for t in crate::foreign::tables(txn)? {
                for (i, c) in t.columns.iter().enumerate() {
                    out.push(vec![
                        text(t.name.clone()),
                        text(c.name.clone()),
                        text(c.ty.name().to_string()),
                        Value::Bool(c.nullable),
                        Value::Int(i as i64 + 1),
                    ]);
                }
            }
        }
        "secrets" => {
            // The secrets the current role may use; never a value.
            let checker = crate::privileges::Checker::new();
            for s in crate::secrets::all(txn)? {
                if !checker.has(
                    txn,
                    crate::privileges::Kind::Secret,
                    &s.name,
                    crate::privileges::USAGE,
                    None,
                )? {
                    continue;
                }
                let env = match &s.source {
                    crate::secrets::Source::Env(v) => text(v.clone()),
                    crate::secrets::Source::Sealed { .. } => Value::Null,
                };
                out.push(vec![
                    text(s.name.clone()),
                    text(s.owner.clone()),
                    text(s.kind().to_string()),
                    env,
                    Value::TimestampTz(s.created),
                    Value::TimestampTz(s.changed),
                ]);
            }
        }
        "policies" => {
            for p in crate::policies::all(txn)? {
                out.push(vec![
                    text(p.table),
                    text(p.name),
                    Value::Bool(p.permissive),
                    text(p.command.word()),
                    Value::Array(p.roles.into_iter().map(text).collect()),
                    p.using.map_or(Value::Null, text),
                    p.check.map_or(Value::Null, text),
                ]);
            }
        }
        "grants" => {
            for (kind, object, acl) in crate::privileges::all(txn)? {
                for (grantee, e) in acl {
                    let mut row = |column: Option<&str>, bits: u32, grantable: u32| {
                        for name in crate::privileges::names(bits) {
                            let bit = crate::privileges::by_name(name).expect("a privilege");
                            out.push(vec![
                                text(kind.word()),
                                text(object.clone()),
                                column.map_or(Value::Null, text),
                                text(grantee.clone()),
                                text(name),
                                Value::Bool(grantable & bit != 0),
                            ]);
                        }
                    };
                    row(None, e.privileges, e.grantable);
                    for (c, (p, g)) in &e.columns {
                        row(Some(c), *p, *g);
                    }
                }
            }
        }
        "role_members" => {
            for m in crate::roles::memberships(txn)? {
                out.push(vec![
                    text(m.role),
                    text(m.member),
                    Value::Bool(m.admin_option),
                    m.condition.map_or(Value::Null, text),
                ]);
            }
        }
        "columns" => {
            for t in &tables {
                let numbers = t.column_numbers();
                for (c, col) in t.columns.iter().enumerate() {
                    let in_pk = t.primary_key.contains(&c);
                    out.push(vec![
                        id(t),
                        text(t.name.clone()),
                        Value::Int(c as i64 + 1),
                        text(col.name.clone()),
                        text(base_text(col)),
                        Value::Bool(col.nullable && !in_pk),
                        col.default.clone().map_or(Value::Null, text),
                        Value::Bool(in_pk),
                        col.comment.clone().map_or(Value::Null, text),
                        col.generated
                            .as_ref()
                            .map_or(Value::Null, |g| text(g.kind())),
                        col.generated
                            .as_ref()
                            .map_or(Value::Null, |g| text(g.expr().to_string())),
                        col.generated
                            .as_ref()
                            .and_then(|g| g.model())
                            .map_or(Value::Null, |m| text(m.to_string())),
                        match &col.generated {
                            Some(crate::ast::Generated::Embedding { version, .. }) => {
                                Value::Int(i64::from(*version))
                            }
                            _ => Value::Null,
                        },
                        col.generated
                            .as_ref()
                            .and_then(|g| g.next_model())
                            .map_or(Value::Null, |m| text(m.to_string())),
                        Value::Int(i64::from(numbers[c])),
                        col.domain
                            .as_deref()
                            .map_or(Value::Null, |d| text(crate::schemas::shown(d))),
                    ]);
                }
            }
        }
        "indexes" => {
            for t in &tables {
                if !t.primary_key.is_empty() {
                    out.push(vec![
                        id(t),
                        text(t.name.clone()),
                        Value::Int(0),
                        text(t.key_constraint()),
                        names(t, &t.primary_key),
                        Value::Bool(true),
                        Value::Bool(true),
                        text(hex(&t.index_prefix(0))),
                        Value::Array(vec![Value::Null; t.primary_key.len()]),
                        text(crate::index_method::BTREE),
                        Value::Array(vec![Value::Null; t.primary_key.len()]),
                        Value::Array(Vec::new()),
                        Value::Bool(true),
                        Value::Null,
                    ]);
                }
                // An index being built online is not ready (`is_ready`).
                let all = t.indexes.iter().map(|ix| (ix, true));
                for (ix, ready) in all.chain(t.building.iter().map(|ix| (ix, false))) {
                    out.push(vec![
                        id(t),
                        text(t.name.clone()),
                        Value::Int(i64::from(ix.id)),
                        text(ix.name.clone()),
                        Value::Array(
                            (0..ix.columns.len())
                                .map(|k| text(ix.part_sql(t, k)))
                                .collect(),
                        ),
                        Value::Bool(ix.unique),
                        Value::Bool(false),
                        text(hex(&t.index_prefix(ix.id))),
                        Value::Array(
                            ix.orderings
                                .iter()
                                .map(|o| o.clone().map_or(Value::Null, text))
                                .collect(),
                        ),
                        text(ix.method.as_deref().unwrap_or(crate::index_method::BTREE)),
                        Value::Array(
                            ix.opclasses
                                .iter()
                                .map(|o| o.clone().map_or(Value::Null, text))
                                .collect(),
                        ),
                        Value::Array(
                            ix.options
                                .iter()
                                .map(|(k, v)| text(format!("{k}={v}")))
                                .collect(),
                        ),
                        Value::Bool(ready),
                        ix.predicate
                            .as_ref()
                            .map_or(Value::Null, |p| text(p.sql.clone())),
                    ]);
                }
            }
        }
        "constraints" => {
            for c in catalog::constraints(&tables) {
                let kind = match c.kind {
                    ConstraintKind::PrimaryKey => "primary key",
                    ConstraintKind::Unique(_) => "unique",
                    ConstraintKind::Check(_) => "check",
                    ConstraintKind::ForeignKey(_) => "foreign key",
                };
                out.push(vec![
                    id(c.table),
                    text(c.table.name.clone()),
                    text(c.name),
                    text(kind),
                    text(c.definition),
                    Value::Bool(c.validated),
                    Value::Bool(c.deferrable),
                    Value::Bool(c.deferred),
                ]);
            }
        }
        "foreign_keys" => {
            for t in &tables {
                for fk in &t.foreign_keys {
                    let parent = tables.iter().find(|p| p.name == fk.table);
                    out.push(vec![
                        id(t),
                        text(t.name.clone()),
                        text(fk.name.clone()),
                        names(t, &fk.columns),
                        text(fk.table.clone()),
                        parent.map_or(Value::Null, |p| names(p, &fk.ref_columns)),
                        text(fk.on_delete.sql().to_lowercase()),
                        text(fk.on_update.sql().to_lowercase()),
                        Value::Bool(fk.validated),
                        Value::Bool(fk.deferrable),
                        Value::Bool(fk.deferred),
                    ]);
                }
            }
        }
        "statistics" => {
            let stats = Stats::new(txn);
            for t in &tables {
                let Some(s) = stats.of(t) else { continue };
                for (c, cs) in s.columns.iter().enumerate() {
                    let Some(col) = t.columns.get(c) else {
                        continue;
                    };
                    out.push(vec![
                        id(t),
                        text(t.name.clone()),
                        text(col.name.clone()),
                        Value::Int(s.rows as i64),
                        Value::Int(cs.nulls as i64),
                        Value::Int(cs.distinct as i64),
                        Value::Array(cs.bounds.iter().map(|b| text(b.render())).collect()),
                    ]);
                }
            }
        }
        "statistics_objects" => {
            for t in &tables {
                for st in &t.statistics {
                    out.push(vec![
                        id(t),
                        text(t.name.clone()),
                        text(st.name.clone()),
                        names(t, &st.columns),
                    ]);
                }
            }
        }
        "column_groups" => {
            let stats = Stats::new(txn);
            for t in &tables {
                let Some(s) = stats.of(t) else { continue };
                for g in &s.groups {
                    out.push(vec![
                        id(t),
                        text(t.name.clone()),
                        names(t, &g.columns),
                        Value::Int(g.distinct as i64),
                    ]);
                }
            }
        }
        "dependencies" => {
            let stats = Stats::new(txn);
            for t in &tables {
                let Some(s) = stats.of(t) else { continue };
                let name = |c: usize| {
                    t.columns
                        .get(c)
                        .map_or(Value::Null, |col| text(col.name.clone()))
                };
                for d in &s.dependencies {
                    out.push(vec![
                        id(t),
                        text(t.name.clone()),
                        name(d.from),
                        name(d.to),
                        Value::Float(d.degree),
                    ]);
                }
            }
        }
        "operators" => {
            let name = |t: DataType| text(crate::builtin::type_of(t).name());
            for (ty, _) in registry.types() {
                if let Some(d) = crate::builtin::type_of(*ty).distance() {
                    let f = crate::ext::DistanceFn::of(*ty);
                    out.push(vec![
                        text(d.operator()),
                        name(*ty),
                        name(*ty),
                        text(f.name()),
                        text("distance"),
                    ]);
                }
            }
            for (symbol, l, r, f) in registry.operators() {
                out.push(vec![
                    text(symbol),
                    name(l),
                    name(r),
                    text(f.name()),
                    text("registered"),
                ]);
            }
            for o in catalog::operators(txn)? {
                out.push(vec![
                    text(o.symbol),
                    text(o.left),
                    text(o.right),
                    text(o.function),
                    text("taught"),
                ]);
            }
        }
        "enums" => {
            for e in crate::enums::all(txn)? {
                for (i, (key, label)) in e.labels.iter().enumerate() {
                    out.push(vec![
                        text(e.name.clone()),
                        text(label.clone()),
                        Value::Int(i as i64 + 1),
                        text(hex(key)),
                    ]);
                }
            }
        }
        "composites" => {
            for t in crate::composites::all(txn)? {
                let list = |f: &dyn Fn(&crate::composites::Attribute) -> String| {
                    Value::Array(t.attributes.iter().map(|a| text(f(a))).collect())
                };
                out.push(vec![
                    text(t.name.clone()),
                    list(&|a| a.name.clone()),
                    list(&|a| a.type_text()),
                    text(crate::composites::definition(&t)),
                    text(t.owner.clone()),
                    t.comment.clone().map_or(Value::Null, text),
                ]);
            }
        }
        "domains" => {
            for t in crate::usertypes::all(txn)? {
                let d = &t.domain;
                out.push(vec![
                    text(t.name.clone()),
                    text(type_with(d.ty, d.max_len, d.numeric)),
                    d.over
                        .as_deref()
                        .map_or(Value::Null, |o| text(crate::schemas::shown(o))),
                    Value::Bool(d.not_null),
                    d.default.clone().map_or(Value::Null, text),
                    Value::Array(
                        d.checks
                            .iter()
                            .map(|c| text(crate::usertypes::check_sql(c)))
                            .collect(),
                    ),
                    text(crate::usertypes::definition(&t)),
                    text(t.owner.clone()),
                    t.comment.clone().map_or(Value::Null, text),
                ]);
            }
        }
        "routines" => {
            for r in crate::routines::all(txn)? {
                let list = |f: &dyn Fn(&crate::routines::Argument) -> Value| {
                    Value::Array(r.args.iter().map(f).collect())
                };
                let opt = |s: Option<String>| s.map_or(Value::Null, text);
                out.push(vec![
                    text(r.name.clone()),
                    text(r.identity()),
                    text(r.kind.word()),
                    text(r.language.clone()),
                    list(&|a| opt(a.name.clone())),
                    list(&|a| text(crate::routine_uses::type_sql(a.ty, a.domain.as_ref()))),
                    list(&|a| text(a.mode.word())),
                    list(&|a| opt(a.default.clone())),
                    text(r.arguments(true)),
                    opt(r.result()),
                    Value::Bool(r.set),
                    text(r.volatility.word()),
                    Value::Bool(r.strict),
                    Value::Bool(r.definer),
                    text(r.reach.word()),
                    Value::Bool(r.enabled),
                    text(r.body.clone()),
                    text(r.definition()),
                    text(r.owner.clone()),
                    opt(r.comment.clone()),
                ]);
            }
        }
        "triggers" => {
            let opt = |s: Option<String>| s.map_or(Value::Null, text);
            let list = |l: Vec<String>| Value::Array(l.into_iter().map(text).collect());
            for g in crate::triggers::all(txn)? {
                let definition = g.definition(txn, false)?;
                let function = crate::triggers::function_name(txn, &g.function)?;
                let events = crate::triggers::EVENTS.iter().filter(|e| g.runs_for(**e));
                let events = events.map(|e| e.word().to_string()).collect();
                let waits = g.constraint.unwrap_or_default();
                out.push(vec![
                    text(g.table),
                    text(g.name),
                    text(g.timing.word()),
                    list(events),
                    list(g.columns),
                    text(if g.each_row { "ROW" } else { "STATEMENT" }),
                    opt(g.when),
                    text(function),
                    list(g.args),
                    opt(g.old_table),
                    opt(g.new_table),
                    Value::Bool(g.constraint.is_some()),
                    Value::Bool(waits.deferrable),
                    Value::Bool(waits.deferred),
                    Value::Bool(g.enabled),
                    text(definition),
                    opt(g.comment),
                ]);
            }
        }
        "event_triggers" => {
            for g in crate::triggers::events::all(txn)?.iter() {
                out.push(vec![
                    text(g.name.clone()),
                    text(g.on.word()),
                    Value::Array(g.tags.iter().cloned().map(text).collect()),
                    text(crate::triggers::function_name(txn, &g.function)?),
                    Value::Bool(g.enabled),
                    text(g.definition(txn)?),
                    text(g.owner.clone()),
                    g.comment.clone().map_or(Value::Null, text),
                ]);
            }
        }
        "schedules" => out = crate::schedules::rows(txn)?,
        "databases" => out = crate::databases::rows(txn)?,
        "schedule_runs" => out = crate::schedules::run_rows(txn)?,
        "property_graphs" => {
            for g in crate::graphs::all(txn)? {
                let tables = g.elements.iter().map(|e| text(e.table.clone())).collect();
                out.push(vec![
                    text(g.name.clone()),
                    text(g.owner.clone()),
                    Value::Array(tables),
                    text(crate::graphs::definition(&g)),
                ]);
            }
        }
        "casts" => {
            for c in catalog::casts(txn)? {
                out.push(vec![
                    text(c.from),
                    text(c.to),
                    text(c.function),
                    text(c.context.sql()),
                ]);
            }
        }
        "orderings" => {
            for o in catalog::orderings(txn)? {
                let mut users = Vec::new();
                for t in &tables {
                    for ix in &t.indexes {
                        let uses = ix.columns.iter().zip(&ix.orderings).any(|(&c, u)| {
                            u.as_deref() == Some(o.name.as_str())
                                && crate::builtin::type_of(t.columns[c].ty).name() == o.type_name
                        });
                        if uses {
                            users.push(text(ix.name.clone()));
                        }
                    }
                }
                out.push(vec![
                    text(o.type_name),
                    text(o.name),
                    text(o.mapping),
                    Value::Array(users),
                ]);
            }
        }
        "types" => {
            for (ty, module) in registry.types() {
                let ty = *ty;
                let t = crate::builtin::type_of(ty);
                let mut aliases: Vec<Value> = t.aliases().iter().map(|a| text(*a)).collect();
                aliases.extend(
                    registry
                        .type_aliases(ty)
                        .into_iter()
                        .filter(|a| a != t.name() && !t.aliases().contains(&a.as_str()))
                        .map(text),
                );
                out.push(vec![
                    text(t.name()),
                    Value::Array(aliases),
                    text(t.category()),
                    text(module.clone()),
                    Value::Bool(t.equality().is_some()),
                    Value::Bool(t.hashing().is_some()),
                    Value::Bool(t.ordering().is_some()),
                    Value::Bool(t.key_encoding().is_some()),
                    t.distance().map_or(Value::Null, |d| text(d.operator())),
                    Value::Int(i64::from(t.encoding_version())),
                    match ty {
                        DataType::Ext(r) => catalog::stored_version(txn, r.name())?
                            .map_or(Value::Null, |v| Value::Int(i64::from(v))),
                        _ => Value::Null,
                    },
                ]);
            }
        }
        _ => return Err(Error::internal(format!("no nc_catalog table {name}"))),
    }
    Ok(out)
}

/// A snapshot's series as `nc_catalog.metrics` rows: `(name, (kind,
/// labels, value, help))`, labels as Prometheus writes them
/// (`kind="read"`).
fn metric_rows(
    snap: &nucleus_platform::metrics::Snapshot,
) -> Vec<(String, (&'static str, String, f64, String))> {
    use nucleus_platform::metrics::Value as M;
    let labels = |l: &[(String, String)], extra: Option<(&str, String)>| {
        l.iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .chain(extra)
            .map(|(k, v)| format!("{k}=\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut out = Vec::new();
    for (name, f) in &snap.families {
        let kind = f.kind.name();
        for s in &f.samples {
            match &s.value {
                M::Counter(v) => out.push((
                    name.clone(),
                    (kind, labels(&s.labels, None), *v as f64, f.help.clone()),
                )),
                M::Gauge(v) => out.push((
                    name.clone(),
                    (kind, labels(&s.labels, None), *v, f.help.clone()),
                )),
                M::Histogram {
                    buckets,
                    sum,
                    count,
                } => {
                    for (le, n) in buckets {
                        let le = if le.is_infinite() {
                            "+Inf".to_string()
                        } else {
                            le.to_string()
                        };
                        out.push((
                            format!("{name}_bucket"),
                            (
                                kind,
                                labels(&s.labels, Some(("le", le))),
                                *n as f64,
                                f.help.clone(),
                            ),
                        ));
                    }
                    out.push((
                        format!("{name}_sum"),
                        (kind, labels(&s.labels, None), *sum, f.help.clone()),
                    ));
                    out.push((
                        format!("{name}_count"),
                        (kind, labels(&s.labels, None), *count as f64, f.help.clone()),
                    ));
                }
            }
        }
    }
    out
}
