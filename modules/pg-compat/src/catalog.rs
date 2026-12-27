// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The SQL side of PostgreSQL compatibility, the `pg-compat` module
//! ([`PgCompat`]): the
//! `pg_catalog` and `information_schema` tables PostgreSQL clients query,
//! as views of the nucleus catalog (PLAN.md §M14.5) — enough for `psql`'s
//! `\d` family and for tools that read `information_schema` — and the
//! `pg_*` functions they call.  nucleus's own catalog is `nc_catalog`
//! (`nucleus_sql`'s `ncatalog`); these exist because clients hard-code
//! PostgreSQL's names, and only sessions whose registry has the module
//! see them (the PostgreSQL front end's).
//!
//! The tables are virtual: their rows are made from the catalog when they
//! are scanned, and they cannot be written.  Object ids follow
//! PostgreSQL's where they are fixed (types, namespaces, access methods);
//! a table's oid is `16384 + 1000 × id`, its indexes and constraints are
//! numbered after it:
//!
//! | object | oid |
//! |--------|-----|
//! | table | `t = 16384 + 1000 × table id` |
//! | primary key index | `t + 1` |
//! | index | `t + 1 + index id` |
//! | primary key constraint | `t + 500` |
//! | unique constraint | `t + 500 + index id` |
//! | check constraint `j` | `t + 700 + j` |
//! | foreign key `j` | `t + 800 + j` |
//! | catalog table `k` | PostgreSQL's (`pg_class` 1259, …: [`catalog_oid`]), else `12000 + k` |
//! | sequence | `1000000000 + sequence id` |
//! | function, procedure | `1500000000` and from its name and number ([`proc_oid`]) |
//! | made schema | from its name ([`ns_oid`]): another after a rename |
//!
//! Unique indexes named `…_key` (the names UNIQUE constraints get) are shown
//! as constraints.  Everything belongs to one role, `nucleus` (oid 10).

use std::collections::{BTreeMap, HashMap};
use std::ops::RangeInclusive;
use std::sync::Arc;

use nucleus_kv::KvTxn;
use nucleus_sql::ext::catalog::{self, Column, ConstraintKind, FkAction, Table};
use nucleus_sql::ext::routines::{self, Mode, Routine, RoutineKind};
use nucleus_sql::ext::schemas;
use nucleus_sql::ext::sequences::{self, Sequence};
use nucleus_sql::ext::sessions;
use nucleus_sql::ext::triggers::{self, Event, Object, On, Timing, Trigger};
use nucleus_sql::ext::usertypes;
use nucleus_sql::ext::views::{self, View};
use nucleus_sql::ext::{
    Arg, ArgInfo, CallContext, CatalogView, DataType, Error, Module, Registry, Result, Returns,
    Row, ScalarFunction, Signature, TableFunction, TableSignature, Value, Volatility,
};

/// The `pg_catalog` namespace.
pub const NS_CATALOG: i64 = 11;
/// The `public` namespace.
pub const NS_PUBLIC: i64 = 2200;
/// The `information_schema` namespace.
pub const NS_INFO: i64 = 13_000;
/// The `nc_catalog` namespace (nucleus's own catalog).
pub const NS_NC: i64 = 13_100;
/// The one role.
pub const OWNER: i64 = 10;
/// PostgreSQL's `uuid`.
pub const UUID: i64 = 2950;
/// PostgreSQL's `jsonb` — nucleus's `json`, its binary form kept as
/// `jsonb` keeps it (no text as written).
pub const JSONB: i64 = 3802;
/// PostgreSQL's `json`: accepted from clients, read as nucleus's `json`.
pub const JSON: i64 = 114;
/// PostgreSQL's `jsonpath`.
pub const JSONPATH: i64 = 4072;
/// nucleus's `vector`: an oid of its own, as pgvector's is per database
/// (its clients look it up with `to_regtype('vector')`).
pub const VECTOR: i64 = 13_201;
/// nucleus's `sparsevec`, likewise (pgvector's clients look it up too).
pub const SPARSEVEC: i64 = 13_203;
/// PostgreSQL's `tsvector` (this module's, §M14.21 T8).
pub const TSVECTOR: i64 = 3614;
/// PostgreSQL's `tsquery` (this module's).
pub const TSQUERY: i64 = 3615;
const ROLE: &str = "nucleus";
const DATABASE_OID: i64 = 16_383;

/// The oid of a database beside the main one: of its number, past those of
/// tables.
fn database_oid(d: &nucleus_sql::ext::databases::Database) -> i64 {
    3_000_000_000 + (d.id % 1_000_000_000) as i64
}

const B: DataType = DataType::Bool;
const I: DataType = DataType::BigInt;
const F: DataType = DataType::Float;
const T: DataType = DataType::Text;
const IA: DataType = DataType::Array(&DataType::BigInt);
const TA: DataType = DataType::Array(&DataType::Text);

/// A catalog table: schema, name, columns.
struct Def {
    ns: i64,
    name: &'static str,
    cols: &'static [(&'static str, DataType)],
}

const DEFS: &[Def] = &[
    Def {
        ns: NS_CATALOG,
        name: "pg_namespace",
        cols: &[("oid", I), ("nspname", T), ("nspowner", I), ("nspacl", TA)],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_class",
        cols: &[
            ("oid", I),
            ("relname", T),
            ("relnamespace", I),
            ("reltype", I),
            ("reloftype", I),
            ("relowner", I),
            ("relam", I),
            ("relfilenode", I),
            ("reltablespace", I),
            ("relpages", I),
            ("reltuples", F),
            ("relallvisible", I),
            ("reltoastrelid", I),
            ("relhasindex", B),
            ("relisshared", B),
            ("relpersistence", T),
            ("relkind", T),
            ("relnatts", I),
            ("relchecks", I),
            ("relhasrules", B),
            ("relhastriggers", B),
            ("relhassubclass", B),
            ("relrowsecurity", B),
            ("relforcerowsecurity", B),
            ("relispopulated", B),
            ("relreplident", T),
            ("relispartition", B),
            ("relrewrite", I),
            ("relfrozenxid", I),
            ("relminmxid", I),
            ("relacl", TA),
            ("reloptions", TA),
            ("relpartbound", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_am",
        cols: &[("oid", I), ("amname", T), ("amhandler", T), ("amtype", T)],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_attribute",
        cols: &[
            ("attrelid", I),
            ("attname", T),
            ("atttypid", I),
            ("attlen", I),
            ("attnum", I),
            ("attcacheoff", I),
            ("atttypmod", I),
            ("attndims", I),
            ("attbyval", B),
            ("attalign", T),
            ("attstorage", T),
            ("attcompression", T),
            ("attnotnull", B),
            ("atthasdef", B),
            ("atthasmissing", B),
            ("attidentity", T),
            ("attgenerated", T),
            ("attisdropped", B),
            ("attislocal", B),
            ("attinhcount", I),
            ("attstattarget", I),
            ("attcollation", I),
            ("attacl", TA),
            ("attoptions", TA),
            ("attfdwoptions", TA),
            ("attmissingval", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_attrdef",
        cols: &[("oid", I), ("adrelid", I), ("adnum", I), ("adbin", T)],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_type",
        cols: &[
            ("oid", I),
            ("typname", T),
            ("typnamespace", I),
            ("typowner", I),
            ("typlen", I),
            ("typbyval", B),
            ("typtype", T),
            ("typcategory", T),
            ("typispreferred", B),
            ("typisdefined", B),
            ("typdelim", T),
            ("typrelid", I),
            ("typsubscript", T),
            ("typelem", I),
            ("typarray", I),
            ("typinput", T),
            ("typoutput", T),
            ("typreceive", T),
            ("typsend", T),
            ("typnotnull", B),
            ("typbasetype", I),
            ("typtypmod", I),
            ("typndims", I),
            ("typcollation", I),
            ("typdefault", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_range",
        cols: &[
            ("rngtypid", I),
            ("rngsubtype", I),
            ("rngmultitypid", I),
            ("rngcollation", I),
            ("rngsubopc", I),
            ("rngcanonical", T),
            ("rngsubdiff", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_proc",
        cols: &[
            ("oid", I),
            ("proname", T),
            ("pronamespace", I),
            ("proowner", I),
            ("prolang", I),
            ("procost", F),
            ("prorows", F),
            ("provariadic", I),
            ("prosupport", I),
            ("prokind", T),
            ("prosecdef", B),
            ("proleakproof", B),
            ("proisstrict", B),
            ("proretset", B),
            ("provolatile", T),
            ("proparallel", T),
            ("pronargs", I),
            ("pronargdefaults", I),
            ("prorettype", I),
            ("proargtypes", T),
            ("proallargtypes", IA),
            ("proargmodes", TA),
            ("proargnames", TA),
            ("proargdefaults", T),
            ("prosrc", T),
            ("probin", T),
            ("prosqlbody", T),
            ("proconfig", TA),
            ("proacl", TA),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_language",
        cols: &[
            ("oid", I),
            ("lanname", T),
            ("lanowner", I),
            ("lanispl", B),
            ("lanpltrusted", B),
            ("lanplcallfoid", I),
            ("laninline", I),
            ("lanvalidator", I),
            ("lanacl", TA),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_collation",
        cols: &[
            ("oid", I),
            ("collname", T),
            ("collnamespace", I),
            ("collowner", I),
            ("collprovider", T),
            ("collisdeterministic", B),
            ("collencoding", I),
            ("collcollate", T),
            ("collctype", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_index",
        cols: &[
            ("indexrelid", I),
            ("indrelid", I),
            ("indnatts", I),
            ("indnkeyatts", I),
            ("indisunique", B),
            ("indnullsnotdistinct", B),
            ("indisprimary", B),
            ("indisexclusion", B),
            ("indimmediate", B),
            ("indisclustered", B),
            ("indisvalid", B),
            ("indcheckxmin", B),
            ("indisready", B),
            ("indislive", B),
            ("indisreplident", B),
            ("indkey", IA),
            ("indcollation", IA),
            ("indclass", IA),
            ("indoption", IA),
            ("indexprs", T),
            ("indpred", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_constraint",
        cols: &[
            ("oid", I),
            ("conname", T),
            ("connamespace", I),
            ("contype", T),
            ("condeferrable", B),
            ("condeferred", B),
            ("convalidated", B),
            ("conrelid", I),
            ("contypid", I),
            ("conindid", I),
            ("conparentid", I),
            ("confrelid", I),
            ("confupdtype", T),
            ("confdeltype", T),
            ("confmatchtype", T),
            ("conislocal", B),
            ("coninhcount", I),
            ("connoinherit", B),
            ("conkey", IA),
            ("confkey", IA),
            ("conbin", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_policy",
        cols: &[
            ("oid", I),
            ("polname", T),
            ("polrelid", I),
            ("polcmd", T),
            ("polpermissive", B),
            ("polroles", IA),
            ("polqual", T),
            ("polwithcheck", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_roles",
        cols: &[
            ("oid", I),
            ("rolname", T),
            ("rolsuper", B),
            ("rolinherit", B),
            ("rolcreaterole", B),
            ("rolcreatedb", B),
            ("rolcanlogin", B),
            ("rolreplication", B),
            ("rolconnlimit", I),
            ("rolpassword", T),
            ("rolvaliduntil", DataType::TimestampTz),
            ("rolbypassrls", B),
            ("rolconfig", TA),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_auth_members",
        cols: &[
            ("oid", I),
            ("roleid", I),
            ("member", I),
            ("grantor", I),
            ("admin_option", B),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_statistic_ext",
        cols: &[
            ("oid", I),
            ("stxrelid", I),
            ("stxname", T),
            ("stxnamespace", I),
            ("stxowner", I),
            ("stxstattarget", I),
            ("stxkeys", IA),
            ("stxkind", TA),
            ("stxexprs", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_publication",
        cols: &[
            ("oid", I),
            ("pubname", T),
            ("pubowner", I),
            ("puballtables", B),
            ("pubinsert", B),
            ("pubupdate", B),
            ("pubdelete", B),
            ("pubtruncate", B),
            ("pubviaroot", B),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_publication_namespace",
        cols: &[("oid", I), ("pnpubid", I), ("pnnspid", I)],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_publication_rel",
        cols: &[
            ("oid", I),
            ("prpubid", I),
            ("prrelid", I),
            ("prqual", T),
            ("prattrs", IA),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_trigger",
        cols: &[
            ("oid", I),
            ("tgrelid", I),
            ("tgparentid", I),
            ("tgname", T),
            ("tgfoid", I),
            ("tgtype", I),
            ("tgenabled", T),
            ("tgisinternal", B),
            ("tgconstrrelid", I),
            ("tgconstrindid", I),
            ("tgconstraint", I),
            ("tgdeferrable", B),
            ("tginitdeferred", B),
            ("tgnargs", I),
            ("tgattr", IA),
            ("tgargs", DataType::Bytea),
            ("tgqual", T),
            ("tgoldtable", T),
            ("tgnewtable", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_event_trigger",
        cols: &[
            ("oid", I),
            ("evtname", T),
            ("evtevent", T),
            ("evtowner", I),
            ("evtfoid", I),
            ("evtenabled", T),
            ("evttags", TA),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "triggers",
        cols: &[
            ("trigger_catalog", T),
            ("trigger_schema", T),
            ("trigger_name", T),
            ("event_manipulation", T),
            ("event_object_catalog", T),
            ("event_object_schema", T),
            ("event_object_table", T),
            ("action_order", I),
            ("action_condition", T),
            ("action_statement", T),
            ("action_orientation", T),
            ("action_timing", T),
            ("action_reference_old_table", T),
            ("action_reference_new_table", T),
            ("action_reference_old_row", T),
            ("action_reference_new_row", T),
            ("created", DataType::TimestampTz),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_inherits",
        cols: &[
            ("inhrelid", I),
            ("inhparent", I),
            ("inhseqno", I),
            ("inhdetachpending", B),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_description",
        cols: &[
            ("objoid", I),
            ("classoid", I),
            ("objsubid", I),
            ("description", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_database",
        cols: &[
            ("oid", I),
            ("datname", T),
            ("datdba", I),
            ("encoding", I),
            ("datlocprovider", T),
            ("datistemplate", B),
            ("datallowconn", B),
            ("datconnlimit", I),
            ("datfrozenxid", I),
            ("datminmxid", I),
            ("dattablespace", I),
            ("datcollate", T),
            ("datctype", T),
            ("daticulocale", T),
            ("daticurules", T),
            ("datcollversion", T),
            ("datacl", TA),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_db_role_setting",
        cols: &[("setdatabase", I), ("setrole", I), ("setconfig", TA)],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_prepared_statements",
        cols: &[
            ("name", T),
            ("statement", T),
            ("prepare_time", DataType::TimestampTz),
            ("parameter_types", TA),
            ("result_types", TA),
            ("from_sql", B),
        ],
    },
    // (The advisory locks: nucleus has no others that wait.)
    Def {
        ns: NS_CATALOG,
        name: "pg_locks",
        cols: &[
            ("locktype", T),
            ("database", I),
            ("relation", I),
            ("page", I),
            ("tuple", I),
            ("virtualxid", T),
            ("transactionid", I),
            ("classid", I),
            ("objid", I),
            ("objsubid", I),
            ("virtualtransaction", T),
            ("pid", I),
            ("mode", T),
            ("granted", B),
            ("fastpath", B),
            ("waitstart", DataType::TimestampTz),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_stat_activity",
        cols: &[
            ("datid", I),
            ("datname", T),
            ("pid", I),
            ("leader_pid", I),
            ("usesysid", I),
            ("usename", T),
            ("application_name", T),
            ("client_addr", DataType::Inet),
            ("client_hostname", T),
            ("client_port", I),
            ("backend_start", DataType::TimestampTz),
            ("xact_start", DataType::TimestampTz),
            ("query_start", DataType::TimestampTz),
            ("state_change", DataType::TimestampTz),
            ("wait_event_type", T),
            ("wait_event", T),
            ("state", T),
            ("backend_xid", I),
            ("backend_xmin", I),
            ("query_id", I),
            ("query", T),
            ("backend_type", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_tablespace",
        cols: &[
            ("oid", I),
            ("spcname", T),
            ("spcowner", I),
            ("spcacl", TA),
            ("spcoptions", TA),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_tables",
        cols: &[
            ("schemaname", T),
            ("tablename", T),
            ("tableowner", T),
            ("tablespace", T),
            ("hasindexes", B),
            ("hasrules", B),
            ("hastriggers", B),
            ("rowsecurity", B),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_views",
        cols: &[
            ("schemaname", T),
            ("viewname", T),
            ("viewowner", T),
            ("definition", T),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "views",
        cols: &[
            ("table_catalog", T),
            ("table_schema", T),
            ("table_name", T),
            ("view_definition", T),
            ("check_option", T),
            ("is_updatable", T),
            ("is_insertable_into", T),
            ("is_trigger_updatable", T),
            ("is_trigger_deletable", T),
            ("is_trigger_insertable_into", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_indexes",
        cols: &[
            ("schemaname", T),
            ("tablename", T),
            ("indexname", T),
            ("tablespace", T),
            ("indexdef", T),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "schemata",
        cols: &[("catalog_name", T), ("schema_name", T), ("schema_owner", T)],
    },
    Def {
        ns: NS_INFO,
        name: "tables",
        cols: &[
            ("table_catalog", T),
            ("table_schema", T),
            ("table_name", T),
            ("table_type", T),
            ("is_insertable_into", T),
            ("is_typed", T),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "columns",
        cols: &[
            ("table_catalog", T),
            ("table_schema", T),
            ("table_name", T),
            ("column_name", T),
            ("ordinal_position", I),
            ("column_default", T),
            ("is_nullable", T),
            ("data_type", T),
            ("character_maximum_length", I),
            ("numeric_precision", I),
            ("numeric_scale", I),
            ("datetime_precision", I),
            ("domain_catalog", T),
            ("domain_schema", T),
            ("domain_name", T),
            ("udt_name", T),
            ("is_identity", T),
            ("is_generated", T),
            ("generation_expression", T),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "routines",
        cols: &[
            ("specific_catalog", T),
            ("specific_schema", T),
            ("specific_name", T),
            ("routine_catalog", T),
            ("routine_schema", T),
            ("routine_name", T),
            ("routine_type", T),
            ("data_type", T),
            ("type_udt_catalog", T),
            ("type_udt_schema", T),
            ("type_udt_name", T),
            ("dtd_identifier", T),
            ("routine_body", T),
            ("routine_definition", T),
            ("external_name", T),
            ("external_language", T),
            ("parameter_style", T),
            ("is_deterministic", T),
            ("sql_data_access", T),
            ("is_null_call", T),
            ("schema_level_routine", T),
            ("max_dynamic_result_sets", I),
            ("security_type", T),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "parameters",
        cols: &[
            ("specific_catalog", T),
            ("specific_schema", T),
            ("specific_name", T),
            ("ordinal_position", I),
            ("parameter_mode", T),
            ("is_result", T),
            ("as_locator", T),
            ("parameter_name", T),
            ("data_type", T),
            ("udt_catalog", T),
            ("udt_schema", T),
            ("udt_name", T),
            ("dtd_identifier", T),
            ("parameter_default", T),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "domains",
        cols: &[
            ("domain_catalog", T),
            ("domain_schema", T),
            ("domain_name", T),
            ("data_type", T),
            ("character_maximum_length", I),
            ("numeric_precision", I),
            ("numeric_scale", I),
            ("domain_default", T),
            ("udt_name", T),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "table_constraints",
        cols: &[
            ("constraint_catalog", T),
            ("constraint_schema", T),
            ("constraint_name", T),
            ("table_catalog", T),
            ("table_schema", T),
            ("table_name", T),
            ("constraint_type", T),
            ("is_deferrable", T),
            ("initially_deferred", T),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "key_column_usage",
        cols: &[
            ("constraint_catalog", T),
            ("constraint_schema", T),
            ("constraint_name", T),
            ("table_catalog", T),
            ("table_schema", T),
            ("table_name", T),
            ("column_name", T),
            ("ordinal_position", I),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_sequence",
        cols: &[
            ("seqrelid", I),
            ("seqtypid", I),
            ("seqstart", I),
            ("seqincrement", I),
            ("seqmax", I),
            ("seqmin", I),
            ("seqcache", I),
            ("seqcycle", B),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_depend",
        cols: &[
            ("classid", I),
            ("objid", I),
            ("objsubid", I),
            ("refclassid", I),
            ("refobjid", I),
            ("refobjsubid", I),
            ("deptype", T),
        ],
    },
    Def {
        ns: NS_CATALOG,
        name: "pg_sequences",
        cols: &[
            ("schemaname", T),
            ("sequencename", T),
            ("sequenceowner", T),
            ("data_type", T),
            ("start_value", I),
            ("min_value", I),
            ("max_value", I),
            ("increment_by", I),
            ("cycle", B),
            ("cache_size", I),
            ("last_value", I),
        ],
    },
    Def {
        ns: NS_INFO,
        name: "sequences",
        cols: &[
            ("sequence_catalog", T),
            ("sequence_schema", T),
            ("sequence_name", T),
            ("data_type", T),
            ("numeric_precision", I),
            ("numeric_precision_radix", I),
            ("numeric_scale", I),
            ("start_value", T),
            ("minimum_value", T),
            ("maximum_value", T),
            ("increment", T),
            ("cycle_option", T),
        ],
    },
];

fn ns_name(ns: i64) -> Option<&'static str> {
    Some(match ns {
        NS_CATALOG => "pg_catalog",
        NS_PUBLIC => "public",
        NS_INFO => "information_schema",
        NS_NC => "nc_catalog",
        _ => return None,
    })
}

/// A schema's oid: PostgreSQL's for `public`; of one that was made, from
/// its name, past every other object's.
fn ns_oid(schema: &str) -> i64 {
    if schema == schemas::PUBLIC {
        return NS_PUBLIC;
    }
    1_100_000_000 + name_hash(schema) % (1 << 29)
}

/// A stored function's or procedure's oid: from its name and its number
/// among those of the name.
fn proc_oid(f: &Routine) -> i64 {
    1_500_000_000 + name_hash(&f.object()) % 500_000_000
}

/// The oid of what `f` returns.
fn result_oid(f: &Routine) -> i64 {
    match (f.kind, f.returns) {
        (RoutineKind::Function, _) if f.fires.is_some() => match f.fires {
            Some(routines::Fires::Event) => 3838,
            _ => 2279,
        },
        (RoutineKind::Function, Some(t)) => type_oid(t),
        (RoutineKind::Function, None) | (RoutineKind::Procedure, None) => 2278,
        (RoutineKind::Procedure, Some(_)) => 2249,
    }
}

/// `f`'s arguments as `pg_get_function_arguments` has them: those of a
/// procedure each with its mode.
fn arguments(f: &Routine, defaults: bool) -> String {
    let args = f.args.iter().filter(|a| a.mode != Mode::Table);
    args.map(|a| {
        let mode = match a.mode {
            Mode::In if f.kind == RoutineKind::Procedure => "IN ".to_string(),
            Mode::In => String::new(),
            m => format!("{} ", m.word().to_uppercase()),
        };
        let name = a.name.as_deref().map(|n| schemas::ident(n) + " ");
        let default = a.default.as_ref().filter(|_| defaults);
        format!(
            "{mode}{}{}{}",
            name.unwrap_or_default(),
            routines::type_sql(a.ty, a.domain.as_ref()),
            default.map_or_else(String::new, |d| format!(" DEFAULT {d}"))
        )
    })
    .collect::<Vec<_>>()
    .join(", ")
}

/// `pg_get_functiondef`: `f` as the statement that makes it, laid out as
/// PostgreSQL does (what is nucleus's own is left out).
fn function_def(f: &Routine) -> String {
    let name = |n: &str| {
        let (schema, plain) = (schemas::schema_of(n), schemas::plain(n));
        format!("{}.{}", schemas::ident(schema), schemas::ident(plain))
    };
    let mut s = format!(
        "CREATE OR REPLACE {} {}({})\n",
        f.kind.word().to_uppercase(),
        name(&f.name),
        arguments(f, true)
    );
    if let Some(r) = f.result() {
        s.push_str(&format!(" RETURNS {r}\n"));
    }
    s.push_str(&format!(" LANGUAGE {}\n", schemas::ident(&f.language)));
    let mut says = Vec::new();
    match f.volatility {
        Volatility::Immutable => says.push("IMMUTABLE"),
        Volatility::Stable => says.push("STABLE"),
        Volatility::Volatile => {}
    }
    if f.strict {
        says.push("STRICT");
    }
    if f.definer {
        says.push("SECURITY DEFINER");
    }
    if !says.is_empty() {
        s.push_str(&format!(" {}\n", says.join(" ")));
    }
    for (k, v) in &f.settings {
        let v = match k == schemas::SEARCH_PATH {
            true => (v
                .split(',')
                .map(|p| format!("'{}'", p.trim().trim_matches('"').replace('\'', "''"))))
            .collect::<Vec<_>>()
            .join(", "),
            false => format!("'{}'", v.replace('\'', "''")),
        };
        s.push_str(&format!(" SET {k} TO {v}\n"));
    }
    if f.atomic {
        s.push_str(&format!("BEGIN ATOMIC\n {};\nEND\n", f.body));
    } else {
        let mut tag = f.kind.word().to_string();
        while f.body.contains(&format!("${tag}$")) {
            tag.push('x');
        }
        s.push_str(&format!("AS ${tag}${}${tag}$\n", f.body));
    }
    s
}

/// The routine `args[0]` names by its oid.
fn routine_of(txn: &dyn KvTxn, oid: Option<i64>) -> Result<Option<Routine>> {
    let Some(oid) = oid else { return Ok(None) };
    Ok(routines::all(txn)?.into_iter().find(|f| proc_oid(f) == oid))
}

/// Whether `f` is what its name and types mean on the path, their schema
/// left out.
fn proc_visible(txn: &dyn KvTxn, f: &Routine) -> Result<bool> {
    let all = routines::all(txn)?;
    let same = |x: &Routine| x.given().map(|a| a.ty).eq(f.given().map(|a| a.ty));
    for schema in schemas::effective(txn, &schemas::current_path())? {
        let name = schemas::qualified(&schema, schemas::plain(&f.name));
        if all.iter().any(|x| x.name == name && same(x)) {
            return Ok(name == f.name);
        }
    }
    Ok(false)
}

/// `'name'::regproc`, `'name(types)'::regprocedure`: the routine's oid.
fn regproc_oid(txn: &dyn KvTxn, s: &str, typed: bool) -> Result<i64> {
    if let Ok(n) = s.trim().parse::<i64>() {
        return Ok(n);
    }
    let none = || Error::undefined_function(format!("function \"{s}\" does not exist"));
    let (name, types) = match s.split_once('(') {
        Some((n, t)) if typed => {
            let t = t.trim().strip_suffix(')').ok_or_else(none)?;
            (n, Some(t))
        }
        None if typed => {
            return Err(Error::invalid_text(format!(
                "expected a left parenthesis: \"{s}\""
            )));
        }
        _ => (s, None),
    };
    // (A type by any of its names.)
    let types: Option<Vec<i64>> = match types {
        None => None,
        Some(t) if t.trim().is_empty() => Some(Vec::new()),
        Some(t) => Some(
            t.split(',')
                .map(|t| type_by_name(t.trim()).ok_or_else(none))
                .collect::<Result<_>>()?,
        ),
    };
    let wanted = schemas::of_text(name.trim())?;
    let all = routines::all(txn)?;
    let of = |full: &str| -> Vec<&Routine> {
        all.iter()
            .filter(|f| f.name == full)
            .filter(|f| {
                types
                    .as_ref()
                    .is_none_or(|t| f.given().map(|a| type_oid(a.ty)).eq(t.iter().copied()))
            })
            .collect()
    };
    let mut found = Vec::new();
    if name.contains('.') {
        found = of(&wanted);
    } else {
        for schema in schemas::effective(txn, &schemas::current_path())? {
            found = of(&schemas::qualified(&schema, &wanted));
            if !found.is_empty() {
                break;
            }
        }
    }
    match found.as_slice() {
        [] => Err(none()),
        [f] => Ok(proc_oid(f)),
        _ => Err(Error::ambiguous_function(format!(
            "more than one function named \"{s}\""
        ))),
    }
}

/// A schema for `pg_namespace` and `information_schema.schemata`.
struct Namespace {
    oid: i64,
    name: String,
    owner: String,
}

/// The schemas: the catalogs', `public`, those made.
fn namespaces(txn: &dyn KvTxn) -> Result<Vec<Namespace>> {
    let mut out: Vec<Namespace> = BUILT_IN
        .into_iter()
        .map(|ns| Namespace {
            oid: ns,
            name: ns_name(ns).expect("known").to_string(),
            owner: ROLE.to_string(),
        })
        .collect();
    out.extend(schemas::all(txn)?.into_iter().map(|s| Namespace {
        oid: ns_oid(&s.name),
        name: s.name,
        owner: s.owner,
    }));
    Ok(out)
}

/// The namespaces a name without a schema is looked for in, in order:
/// `pg_catalog`'s, then the `search_path`'s.
fn path_oids(txn: &dyn KvTxn) -> Result<Vec<i64>> {
    let mut out = vec![NS_CATALOG];
    for s in schemas::effective(txn, &schemas::current_path())? {
        let oid = BUILT_IN
            .iter()
            .find(|ns| ns_name(**ns) == Some(s.as_str()))
            .map_or_else(|| ns_oid(&s), |ns| *ns);
        if !out.contains(&oid) {
            out.push(oid);
        }
    }
    Ok(out)
}

/// The namespaces no one made.
const BUILT_IN: [i64; 4] = [NS_CATALOG, NS_PUBLIC, NS_INFO, NS_NC];

/// Whether `rel` is what its name alone means, on the path `path`.
fn visible(rels: &[Rel], path: &[i64], rel: &Rel) -> bool {
    path.iter()
        .find(|ns| rels.iter().any(|x| x.ns == **ns && x.name == rel.name))
        == Some(&rel.ns)
}

fn def_table(k: usize) -> Table {
    let d = &DEFS[k];
    Table {
        id: 0,
        name: format!("{}.{}", ns_name(d.ns).expect("known"), d.name),
        columns: d
            .cols
            .iter()
            .map(|(n, ty)| Column {
                name: (*n).to_string(),
                domain: None,
                ty: *ty,
                nullable: true,
                default: None,
                max_len: None,
                numeric: None,
                comment: None,
                generated: None,
                identity: None,
                number: 0,
            })
            .collect(),
        next_column: 0,
        sync_conflict: None,
        synced: false,
        every: None,
        retention: None,
        materialized: None,
        aggregates: Vec::new(),
        primary_key: Vec::new(),
        primary_key_name: None,
        indexes: Vec::new(),
        checks: Vec::new(),
        unchecked: Vec::new(),
        next_index_id: 1,
        foreign_keys: Vec::new(),
        referenced_by: Vec::new(),
        owner: None,
        row_security: false,
        force_row_security: false,
        comment: None,
        storage: "row".into(),
        columnar: Vec::new(),
        copy: Default::default(),
        partition_by: None,
        partition_of: None,
        storage_policy: None,
        statistics: Vec::new(),
        chunks: None,
        expiry: None,
        subject: Vec::new(),
        converting: None,
        building: Vec::new(),
        dropped: Vec::new(),
        validating: Vec::new(),
        missing: Vec::new(),
        gone: Vec::new(),
        memory: None,
        collection: false,
        stream: None,
        changefeeds: Vec::new(),
        queue: None,
        engine: Default::default(),
        relative_directory: true,
    }
}

/// The `pg-compat` module.
pub struct PgCompat;

impl Module for PgCompat {
    fn name(&self) -> &str {
        "pg-compat"
    }

    fn register(&self, r: &mut Registry) -> Result<()> {
        r.add_schema("pg_catalog", "PostgreSQL-compatible catalog views", true)?;
        r.add_schema("information_schema", "SQL-standard catalog views", false)?;
        // PostgreSQL's names for types nucleus has under others.
        for (alias, ty) in [
            ("oid", DataType::BigInt),
            ("xid", DataType::BigInt),
            ("name", DataType::Text),
            ("bpchar", DataType::Char),
        ] {
            r.add_alias(alias, ty)?;
        }
        for k in 0..DEFS.len() {
            r.add_view(Arc::new(PgView(k)))?;
        }
        for (f, names, arity) in FUNCTIONS {
            r.add_function(
                names,
                Arc::new(PgFunction {
                    f: *f,
                    arity: arity.clone(),
                }),
            )?;
        }
        nucleus_sql::ext::advisory::functions(r, "pg_")?;
        r.add_function(
            &["pg_notify"],
            Arc::new(nucleus_sql::ext::notify::NotifyFn("pg_notify")),
        )?;
        for on in [On::End, On::Drop] {
            r.add_table_function(Arc::new(EventDid(on)))?;
        }
        crate::tsearch::register(r)
    }
}

/// `DEFS[k]` as a view.
struct PgView(usize);

impl CatalogView for PgView {
    fn schema(&self) -> &str {
        ns_name(DEFS[self.0].ns).expect("known")
    }

    fn name(&self) -> &str {
        DEFS[self.0].name
    }

    fn columns(&self) -> Vec<(String, DataType)> {
        DEFS[self.0]
            .cols
            .iter()
            .map(|(n, t)| ((*n).to_string(), *t))
            .collect()
    }

    fn rows(&self, cx: &CallContext<'_>) -> Result<Vec<Row>> {
        rows(self.0, cx.txn(), cx.registry())
    }
}

// ------------------------------------------------------------------ oids

/// A table's oid.
pub fn rel_oid(t: &Table) -> i64 {
    16_384 + 1000 * i64::from(t.id)
}

fn index_oid(t: &Table, index: Option<usize>) -> i64 {
    rel_oid(t) + 1 + index.map_or(0, |i| i64::from(t.indexes[i].id))
}

/// A column's type oid and type modifier, as PostgreSQL reports them.
fn type_of(c: &Column) -> (i64, i64) {
    let typmod = match (c.max_len, c.numeric) {
        (Some(n), _) => i64::from(n) + 4,
        (_, Some((p, s))) => ((i64::from(p) << 16) | i64::from(s)) + 4,
        _ => -1,
    };
    let oid = if c.ty == DataType::Text && c.max_len.is_some() {
        1043
    } else if c.ty == DataType::Char {
        1042
    } else {
        type_oid(c.ty)
    };
    (oid, typmod)
}

/// A session's process id as PostgreSQL's clients know it, an `int4`: its
/// number in `nc_catalog.sessions`, without a cluster's node.
pub fn pid(session: u64) -> i32 {
    (session & 0x7fff_ffff) as i32
}

/// A role's oid: stable, from its name (the bootstrap administrator's is
/// PostgreSQL's 10).
pub fn role_oid(name: &str) -> i64 {
    if name == ROLE {
        return OWNER;
    }
    16_384 + name_hash(name) % (1 << 30)
}

/// FNV-1a of a name, not negative.
fn name_hash(name: &str) -> i64 {
    let h = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    (h % (1 << 31)) as i64
}

/// The oid of a type.
pub fn type_oid(t: DataType) -> i64 {
    match t {
        DataType::Bool => 16,
        DataType::SmallInt => 21,
        DataType::Integer => 23,
        DataType::BigInt => 20,
        DataType::Real => 700,
        DataType::Float => 701,
        DataType::Text => 25,
        DataType::Bytea => 17,
        DataType::Char => 1042,
        DataType::Numeric => 1700,
        DataType::Date => 1082,
        DataType::Time => 1083,
        DataType::Timestamp => 1114,
        DataType::TimestampTz => 1184,
        DataType::Interval => 1186,
        DataType::Inet => 869,
        DataType::Cidr => 650,
        DataType::Ext(t) if t.name() == "uuid" => UUID,
        DataType::Ext(t) if t.name() == "json" => JSONB,
        DataType::Ext(t) if t.name() == "jsonpath" => JSONPATH,
        DataType::Ext(t) if t.name() == "vector" => VECTOR,
        DataType::Ext(t) if t.name() == "sparsevec" => SPARSEVEC,
        DataType::Ext(t) if t.name() == "tsvector" => TSVECTOR,
        DataType::Ext(t) if t.name() == "tsquery" => TSQUERY,
        DataType::Ext(t) if range_oid(t.name()).is_some() => range_oid(t.name()).unwrap_or(25),
        // Registered types PostgreSQL has no oid for are shown as text.
        // Enums too: PostgreSQL gives each its own oid, nucleus sends labels.
        // A composite value is its text.
        DataType::Ext(_) | DataType::Enum(_) | DataType::Composite(_) => 25,
        DataType::Record => 2249,
        DataType::Array(e) => match e {
            DataType::Bool => 1000,
            DataType::SmallInt => 1005,
            DataType::Integer => 1007,
            DataType::BigInt => 1016,
            DataType::Real => 1021,
            DataType::Float => 1022,
            DataType::Text => 1009,
            DataType::Bytea => 1001,
            DataType::Char => 1014,
            DataType::Numeric => 1231,
            DataType::Date => 1182,
            DataType::Time => 1183,
            DataType::Timestamp => 1115,
            DataType::TimestampTz => 1185,
            DataType::Interval => 1187,
            DataType::Inet => 1041,
            DataType::Cidr => 651,
            DataType::Record => 2287,
            // A registered type's, where it has one; else shown as text's.
            DataType::Ext(_) => {
                let e = type_oid(*e);
                (TYPES.iter().find(|t| t.0 == e && t.5 != 0)).map_or(1009, |t| t.5)
            }
            // (An enum's values are shown as text.)
            DataType::Enum(_) | DataType::Composite(_) => 1009,
            DataType::Array(_) => 0,
        },
    }
}

/// The oid of the range type called `name`.
fn range_oid(name: &str) -> Option<i64> {
    let t = TYPES.iter().find(|t| t.3 == "R" && t.1 == name)?;
    Some(t.0)
}

/// The name of the range type `oid`.
pub fn range_name(oid: i64) -> Option<&'static str> {
    let t = TYPES.iter().find(|t| t.3 == "R" && t.0 == oid)?;
    Some(t.1)
}

/// The element type of the array type `oid`.
pub fn element_oid(oid: i32) -> Option<i32> {
    let t = TYPES.iter().find(|t| t.0 == i64::from(oid))?;
    i32::try_from(t.4).ok().filter(|&e| t.3 == "A" && e != 0)
}

/// `(oid, name, length, category, element, array, collation)` of the types
/// `pg_type` lists.
const TYPES: &[(i64, &str, i64, &str, i64, i64, i64)] = &[
    (16, "bool", 1, "B", 0, 1000, 0),
    (17, "bytea", -1, "U", 0, 1001, 0),
    (18, "char", 1, "Z", 0, 1002, 0),
    (19, "name", 64, "S", 0, 1003, 950),
    (20, "int8", 8, "N", 0, 1016, 0),
    (21, "int2", 2, "N", 0, 1005, 0),
    (23, "int4", 4, "N", 0, 1007, 0),
    (25, "text", -1, "S", 0, 1009, 100),
    (26, "oid", 4, "N", 0, 1028, 0),
    (700, "float4", 4, "N", 0, 1021, 0),
    (701, "float8", 8, "N", 0, 1022, 0),
    (1042, "bpchar", -1, "S", 0, 1014, 100),
    (2249, "record", -1, "P", 0, 2287, 0),
    (2278, "void", 4, "P", 0, 0, 0),
    (2279, "trigger", 4, "P", 0, 0, 0),
    (3838, "event_trigger", 4, "P", 0, 0, 0),
    (1043, "varchar", -1, "S", 0, 1015, 100),
    (1082, "date", 4, "D", 0, 1182, 0),
    (1083, "time", 8, "D", 0, 1183, 0),
    (1114, "timestamp", 8, "D", 0, 1115, 0),
    (1184, "timestamptz", 8, "D", 0, 1185, 0),
    (1186, "interval", 16, "T", 0, 1187, 0),
    (869, "inet", -1, "I", 0, 1041, 0),
    (650, "cidr", -1, "I", 0, 651, 0),
    (1700, "numeric", -1, "N", 0, 1231, 0),
    (2205, "regclass", 4, "N", 0, 2210, 0),
    (2950, "uuid", 16, "U", 0, 2951, 0),
    (2951, "_uuid", -1, "A", 2950, 0, 0),
    (JSONB, "jsonb", -1, "U", 0, 3807, 0),
    (3807, "_jsonb", -1, "A", JSONB, 0, 0),
    (JSON, "json", -1, "U", 0, 199, 0),
    (199, "_json", -1, "A", JSON, 0, 0),
    (JSONPATH, "jsonpath", -1, "U", 0, 4073, 0),
    (4073, "_jsonpath", -1, "A", JSONPATH, 0, 0),
    (VECTOR, "vector", -1, "U", 0, VECTOR + 1, 0),
    (VECTOR + 1, "_vector", -1, "A", VECTOR, 0, 0),
    (SPARSEVEC, "sparsevec", -1, "U", 0, SPARSEVEC + 1, 0),
    (SPARSEVEC + 1, "_sparsevec", -1, "A", SPARSEVEC, 0, 0),
    (TSVECTOR, "tsvector", -1, "U", 0, 3643, 0),
    (3643, "_tsvector", -1, "A", TSVECTOR, 0, 0),
    (TSQUERY, "tsquery", -1, "U", 0, 3645, 0),
    (3645, "_tsquery", -1, "A", TSQUERY, 0, 0),
    (3904, "int4range", -1, "R", 0, 3905, 0),
    (3905, "_int4range", -1, "A", 3904, 0, 0),
    (3906, "numrange", -1, "R", 0, 3907, 0),
    (3907, "_numrange", -1, "A", 3906, 0, 0),
    (3908, "tsrange", -1, "R", 0, 3909, 0),
    (3909, "_tsrange", -1, "A", 3908, 0, 0),
    (3910, "tstzrange", -1, "R", 0, 3911, 0),
    (3911, "_tstzrange", -1, "A", 3910, 0, 0),
    (3912, "daterange", -1, "R", 0, 3913, 0),
    (3913, "_daterange", -1, "A", 3912, 0, 0),
    (3926, "int8range", -1, "R", 0, 3927, 0),
    (3927, "_int8range", -1, "A", 3926, 0, 0),
    // PostgreSQL's `bit`, which nucleus does not have: listed because
    // pgvector's clients look it up beside `vector` and require it.  A
    // value sent as `bit` is refused (no type has its oid).
    (1560, "bit", -1, "V", 0, 1561, 0),
    (1561, "_bit", -1, "A", 1560, 0, 0),
    (1000, "_bool", -1, "A", 16, 0, 0),
    (1002, "_char", -1, "A", 18, 0, 0),
    (1003, "_name", -1, "A", 19, 0, 950),
    (1005, "_int2", -1, "A", 21, 0, 0),
    (1007, "_int4", -1, "A", 23, 0, 0),
    (1009, "_text", -1, "A", 25, 0, 100),
    (1014, "_bpchar", -1, "A", 1042, 0, 100),
    (1015, "_varchar", -1, "A", 1043, 0, 100),
    (1016, "_int8", -1, "A", 20, 0, 0),
    (1021, "_float4", -1, "A", 700, 0, 0),
    (1022, "_float8", -1, "A", 701, 0, 0),
    (1028, "_oid", -1, "A", 26, 0, 0),
    (1115, "_timestamp", -1, "A", 1114, 0, 0),
    (1182, "_date", -1, "A", 1082, 0, 0),
    (1185, "_timestamptz", -1, "A", 1184, 0, 0),
    (1187, "_interval", -1, "A", 1186, 0, 0),
    (1231, "_numeric", -1, "A", 1700, 0, 0),
    (2210, "_regclass", -1, "A", 2205, 0, 0),
    (2287, "_record", -1, "A", 2249, 0, 0),
];

/// `to_regtype(name)`: the oid of the type `name` names (as `pg_type`
/// spells it or as `format_type` shows it, `pg_catalog.` allowed).
fn type_by_name(name: &str) -> Option<i64> {
    let n = name.trim().to_ascii_lowercase();
    let n = n.strip_prefix("pg_catalog.").unwrap_or(&n);
    TYPES
        .iter()
        .find(|t| t.1 == n || format_type(t.0, None).as_deref() == Some(n))
        .map(|t| t.0)
}

/// `format_type(oid, typmod)`: a type's SQL name.
pub fn format_type(oid: i64, typmod: Option<i64>) -> Option<String> {
    let m = typmod.filter(|m| *m >= 4).map(|m| m - 4);
    let base = match oid {
        16 => "boolean".into(),
        18 => "\"char\"".into(),
        19 => "name".into(),
        20 => "bigint".into(),
        21 => "smallint".into(),
        23 => "integer".into(),
        25 => "text".into(),
        26 => "oid".into(),
        700 => "real".into(),
        701 => "double precision".into(),
        1042 => match m {
            Some(n) => format!("character({n})"),
            None => "character".into(),
        },
        1043 => match m {
            Some(n) => format!("character varying({n})"),
            None => "character varying".into(),
        },
        1082 => "date".into(),
        1114 => "timestamp without time zone".into(),
        1184 => "timestamp with time zone".into(),
        1186 => "interval".into(),
        1700 => match m {
            Some(m) => format!("numeric({},{})", m >> 16, m & 0xffff),
            None => "numeric".into(),
        },
        2205 => "regclass".into(),
        2249 => "record".into(),
        2278 => "void".into(),
        2279 => "trigger".into(),
        3838 => "event_trigger".into(),
        2950 => "uuid".into(),
        // pgvector's typmod is the dimension count itself.
        VECTOR => match typmod.filter(|n| *n > 0) {
            Some(n) => format!("vector({n})"),
            None => "vector".into(),
        },
        SPARSEVEC => match typmod.filter(|n| *n > 0) {
            Some(n) => format!("sparsevec({n})"),
            None => "sparsevec".into(),
        },
        1560 => "bit".into(),
        TSVECTOR => "tsvector".into(),
        TSQUERY => "tsquery".into(),
        JSONB => "jsonb".into(),
        JSON => "json".into(),
        JSONPATH => "jsonpath".into(),
        o if range_name(o).is_some() => range_name(o)?.into(),
        _ => {
            let (_, _, _, _, elem, _, _) = TYPES.iter().find(|t| t.0 == oid)?;
            return format_type(*elem, typmod).map(|e| format!("{e}[]"));
        }
    };
    Some(base)
}

// ------------------------------------------------------------------ rows

/// A row for `table` from named values (unnamed columns are NULL).
fn row(table: &Table, vals: &[(&str, Value)]) -> Row {
    let mut by: HashMap<&str, &Value> = HashMap::new();
    for (k, v) in vals {
        by.insert(k, v);
    }
    table
        .columns
        .iter()
        .map(|c| {
            by.get(c.name.as_str())
                .map_or(Value::Null, |v| (*v).clone())
        })
        .collect()
}

fn int(i: impl Into<i64>) -> Value {
    Value::Int(i.into())
}

fn text(s: impl Into<String>) -> Value {
    Value::Text(s.into())
}

fn ints(v: impl IntoIterator<Item = i64>) -> Value {
    Value::Array(v.into_iter().map(Value::Int).collect())
}

fn attnums(cols: &[usize]) -> Value {
    ints(cols.iter().map(|&c| c as i64 + 1))
}

fn fk_code(a: FkAction) -> &'static str {
    match a {
        FkAction::NoAction => "a",
        FkAction::Restrict => "r",
        FkAction::Cascade => "c",
        FkAction::SetNull => "n",
        FkAction::SetDefault => "d",
    }
}

/// A relation in `pg_class`: a user table or index, or a catalog table.
struct Rel {
    oid: i64,
    name: String,
    ns: i64,
    kind: &'static str,
    am: i64,
    /// Columns: name, type oid, typmod, not null, has default, collation.
    cols: Vec<(String, i64, i64, bool, bool, i64, &'static str)>,
    checks: i64,
    has_index: bool,
    has_triggers: bool,
    /// The user table it is (or indexes).
    table: Option<(Table, Option<Option<usize>>)>,
    /// The view it is.
    view: Option<View>,
}

/// A view's oid: past the schemas'.
fn view_oid(v: &View) -> i64 {
    view_oid_of(&v.name)
}

fn view_oid_of(name: &str) -> i64 {
    1_700_000_000 + name_hash(name) % (1 << 28)
}

/// `pg_get_viewdef`'s text.
fn view_def(txn: &dyn KvTxn, v: &View) -> Result<String> {
    Ok(format!(" {};", views::definition(txn, v)?))
}

fn column_attrs(t: &Table, c: usize) -> (String, i64, i64, bool, bool, i64, &'static str) {
    let col = &t.columns[c];
    let (oid, typmod) = type_of(col);
    (
        col.name.clone(),
        oid,
        typmod,
        !col.nullable || t.primary_key.contains(&c),
        col.default.is_some() || col.generated.is_some(),
        if col.ty == DataType::Text { 100 } else { 0 },
        // PostgreSQL's mark of a stored generated column.
        if col.generated.is_some() { "s" } else { "" },
    )
}

/// Catalog table `k`'s oid: PostgreSQL's for those whose oid clients
/// compare with (`classid = 'pg_class'::regclass`), else `12000 + k`.
fn catalog_oid(k: usize) -> i64 {
    match DEFS[k].name {
        "pg_class" => 1259,
        "pg_attribute" => 1249,
        "pg_type" => 1247,
        "pg_proc" => 1255,
        "pg_language" => 2612,
        "pg_namespace" => 2615,
        "pg_constraint" => 2606,
        "pg_index" => 2610,
        "pg_description" => 2609,
        "pg_depend" => 2608,
        "pg_sequence" => 2224,
        "pg_trigger" => 2620,
        "pg_event_trigger" => 3466,
        _ => 12_000 + k as i64,
    }
}

/// A sequence's oid: past the tables' and indexes'.
fn seq_oid(s: &Sequence) -> i64 {
    1_000_000_000 + s.id as i64
}

/// A trigger's oid, or an event trigger's (`table`: `None`).
fn trigger_oid(table: Option<&str>, name: &str) -> i64 {
    let of = table.map_or_else(String::new, |t| format!("{t}\0"));
    1_350_000_000 + name_hash(&format!("{of}{name}")) % 100_000_000
}

/// The oid of the function kept as `object`.
fn object_oid(object: &str) -> i64 {
    1_500_000_000 + name_hash(object) % 500_000_000
}

/// `pg_trigger`'s `tgtype`.
fn trigger_type(g: &Trigger) -> i64 {
    let events = [
        (Event::Insert, 4),
        (Event::Delete, 8),
        (Event::Update, 16),
        (Event::Truncate, 32),
    ];
    let of = |(e, bit): &(Event, i64)| if g.runs_for(*e) { *bit } else { 0 };
    let when = match g.timing {
        Timing::Before => 2,
        Timing::After => 0,
        Timing::Instead => 64,
    };
    i64::from(g.each_row) + when + events.iter().map(of).sum::<i64>()
}

/// `pg_event_trigger_ddl_commands()`, `pg_event_trigger_dropped_objects()`.
struct EventDid(On);

impl TableFunction for EventDid {
    fn name(&self) -> &str {
        match self.0 {
            On::Drop => "pg_event_trigger_dropped_objects",
            _ => "pg_event_trigger_ddl_commands",
        }
    }

    fn arity(&self) -> RangeInclusive<usize> {
        0..=0
    }

    fn resolve(&self, _: &[ArgInfo]) -> Result<TableSignature> {
        let columns: &[(&str, DataType)] = match self.0 {
            On::Drop => &[
                ("classid", I),
                ("objid", I),
                ("objsubid", I),
                ("original", B),
                ("normal", B),
                ("is_temporary", B),
                ("object_type", T),
                ("schema_name", T),
                ("object_name", T),
                ("object_identity", T),
            ],
            _ => &[
                ("classid", I),
                ("objid", I),
                ("objsubid", I),
                ("command_tag", T),
                ("object_type", T),
                ("schema_name", T),
                ("object_identity", T),
                ("in_extension", B),
            ],
        };
        Ok(TableSignature {
            args: Vec::new(),
            columns: (columns.iter())
                .map(|(n, t)| ((*n).to_string(), Some(*t)))
                .collect(),
        })
    }

    fn rows(&self, _: &CallContext<'_>, _: &[Value]) -> Result<Vec<Row>> {
        let d = triggers::did(self.0, self.name())?;
        let opt = |s: &Option<String>| s.clone().map_or(Value::Null, Value::Text);
        let ids = || [Value::Int(0), Value::Int(0), Value::Int(0)].into_iter();
        let kind = |o: &Object| Value::Text(o.kind.into());
        let identity = |o: &Object| Value::Text(o.identity.clone());
        Ok(match self.0 {
            On::Drop => (d.dropped.iter())
                .map(|o| {
                    ids()
                        .chain([
                            Value::Bool(o.original),
                            Value::Bool(!o.original),
                            Value::Bool(false),
                            kind(o),
                            opt(&o.schema),
                            opt(&o.name),
                            identity(o),
                        ])
                        .collect()
                })
                .collect(),
            _ => (d.commands.iter())
                .map(|o| {
                    ids()
                        .chain([
                            Value::Text(d.tag.into()),
                            kind(o),
                            opt(&o.schema),
                            identity(o),
                            Value::Bool(false),
                        ])
                        .collect()
                })
                .collect(),
        })
    }
}

fn relations(txn: &dyn KvTxn, tables: &[Table], registry: &Registry) -> Result<Vec<Rel>> {
    let mut out = Vec::new();
    let triggered: std::collections::HashSet<String> =
        triggers::all(txn)?.into_iter().map(|g| g.table).collect();
    // Sequences: relkind S, PostgreSQL's three columns.
    for s in sequences::all(txn)? {
        out.push(Rel {
            oid: seq_oid(&s),
            name: schemas::plain(&s.name).to_string(),
            ns: ns_oid(schemas::schema_of(&s.name)),
            kind: "S",
            am: 0,
            cols: [("last_value", 20), ("log_cnt", 20), ("is_called", 16)]
                .into_iter()
                .map(|(n, ty)| (n.to_string(), ty, -1, true, false, 0, ""))
                .collect(),
            checks: 0,
            has_index: false,
            has_triggers: false,
            table: None,
            view: None,
        });
    }
    for v in views::all(txn)? {
        out.push(Rel {
            oid: view_oid(&v),
            name: schemas::plain(&v.name).to_string(),
            ns: ns_oid(schemas::schema_of(&v.name)),
            kind: "v",
            am: 0,
            cols: v
                .columns
                .iter()
                .map(|(n, ty)| {
                    let coll = if *ty == T { 100 } else { 0 };
                    (n.clone(), type_oid(*ty), -1, false, false, coll, "")
                })
                .collect(),
            checks: 0,
            has_index: false,
            has_triggers: triggered.contains(&v.name),
            table: None,
            view: Some(v),
        });
    }
    for t in tables {
        out.push(Rel {
            oid: rel_oid(t),
            name: schemas::plain(&t.name).to_string(),
            ns: ns_oid(schemas::schema_of(&t.name)),
            kind: "r",
            am: 2,
            cols: (0..t.columns.len()).map(|c| column_attrs(t, c)).collect(),
            checks: t.checks.len() as i64,
            has_index: !t.primary_key.is_empty() || !t.indexes.is_empty(),
            has_triggers: !t.foreign_keys.is_empty()
                || !t.referenced_by.is_empty()
                || triggered.contains(&t.name),
            table: Some((t.clone(), None)),
            view: None,
        });
        let mut indexes: Vec<(Option<usize>, String, Vec<usize>)> = Vec::new();
        if !t.primary_key.is_empty() {
            indexes.push((None, t.key_constraint(), t.primary_key.clone()));
        }
        for (i, ix) in t.indexes.iter().enumerate() {
            indexes.push((Some(i), ix.name.clone(), ix.columns.clone()));
        }
        for (i, name, cols) in indexes {
            out.push(Rel {
                oid: index_oid(t, i),
                name: schemas::plain(&name).to_string(),
                ns: ns_oid(schemas::schema_of(&t.name)),
                kind: "i",
                am: 403,
                cols: cols.iter().map(|&c| column_attrs(t, c)).collect(),
                checks: 0,
                has_index: false,
                has_triggers: false,
                table: Some((t.clone(), Some(i))),
                view: None,
            });
        }
    }
    for (k, d) in DEFS.iter().enumerate() {
        out.push(Rel {
            oid: catalog_oid(k),
            name: d.name.to_string(),
            ns: d.ns,
            kind: if d.ns == NS_INFO { "v" } else { "r" },
            am: if d.ns == NS_INFO { 0 } else { 2 },
            cols: d
                .cols
                .iter()
                .map(|(n, ty)| {
                    (
                        (*n).to_string(),
                        type_oid(*ty),
                        -1,
                        false,
                        false,
                        if *ty == T { 100 } else { 0 },
                        "",
                    )
                })
                .collect(),
            checks: 0,
            has_index: false,
            has_triggers: false,
            table: None,
            view: None,
        });
    }
    let nc = registry
        .views()
        .iter()
        .filter(|v| v.schema() == "nc_catalog");
    for (k, v) in nc.enumerate() {
        out.push(Rel {
            oid: 12_500 + k as i64,
            name: v.name().to_string(),
            ns: NS_NC,
            kind: "v",
            am: 0,
            cols: v
                .columns()
                .into_iter()
                .map(|(n, ty)| (n, type_oid(ty), -1, false, false, 0, ""))
                .collect(),
            checks: 0,
            has_index: false,
            has_triggers: false,
            table: None,
            view: None,
        });
    }
    Ok(out)
}

/// A constraint in `pg_constraint`.
pub(crate) struct Con {
    oid: i64,
    pub(crate) name: String,
    pub(crate) kind: &'static str,
    pub(crate) table: Table,
    index: i64,
    /// The referenced table, for a foreign key.
    references: Option<Table>,
    cols: Vec<usize>,
    ref_cols: Vec<usize>,
    on_update: &'static str,
    on_delete: &'static str,
    pub(crate) def: String,
    validated: bool,
    deferrable: bool,
    deferred: bool,
}

fn quoted_list(t: &Table, cols: &[usize]) -> String {
    cols.iter()
        .map(|&c| t.columns[c].name.clone())
        .collect::<Vec<_>>()
        .join(", ")
}

fn constraints(tables: &[Table]) -> Vec<Con> {
    catalog::constraints(tables)
        .into_iter()
        .map(|c| {
            let t = c.table;
            let base = rel_oid(t);
            let mut con = Con {
                oid: base + 500,
                name: schemas::plain(&c.name).to_string(),
                kind: "p",
                table: t.clone(),
                index: index_oid(t, None),
                references: None,
                cols: t.primary_key.clone(),
                ref_cols: Vec::new(),
                on_update: " ",
                on_delete: " ",
                def: c.definition,
                validated: c.validated,
                deferrable: c.deferrable,
                deferred: c.deferred,
            };
            match c.kind {
                ConstraintKind::PrimaryKey => {}
                ConstraintKind::Unique(i) => {
                    con.oid = base + 500 + i64::from(t.indexes[i].id);
                    con.kind = "u";
                    con.index = index_oid(t, Some(i));
                    con.cols = t.indexes[i].columns.clone();
                }
                ConstraintKind::Check(j) => {
                    con.oid = base + 700 + j as i64;
                    con.kind = "c";
                    con.index = 0;
                    con.cols = Vec::new();
                }
                ConstraintKind::ForeignKey(j) => {
                    let fk = &t.foreign_keys[j];
                    let parent = tables.iter().find(|p| p.name == fk.table).expect("listed");
                    con.oid = base + 800 + j as i64;
                    con.kind = "f";
                    con.index = catalog::referenced_key(parent, &fk.ref_columns)
                        .map_or(0, |(i, _)| index_oid(parent, i));
                    con.references = Some(parent.clone());
                    con.cols = fk.columns.clone();
                    con.ref_cols = fk.ref_columns.clone();
                    con.on_update = fk_code(fk.on_update);
                    con.on_delete = fk_code(fk.on_delete);
                }
            }
            con
        })
        .collect()
}

/// A name's own part, quoted where it must be.
fn quoted(name: &str) -> String {
    schemas::ident(schemas::plain(name))
}

/// `schema.name`, `public`'s too.
fn full_name(name: &str) -> String {
    format!(
        "{}.{}",
        schemas::ident(schemas::schema_of(name)),
        quoted(name)
    )
}

fn index_def(t: &Table, i: Option<usize>) -> String {
    let Some(ix) = i.map(|i| &t.indexes[i]) else {
        return format!(
            "CREATE UNIQUE INDEX {} ON {} USING btree ({})",
            quoted(&t.key_constraint()),
            full_name(&t.name),
            quoted_list(t, &t.primary_key)
        );
    };
    // A registered method's: its operator classes and options too.
    let cols = (0..ix.columns.len())
        .zip(&ix.opclasses)
        .map(|(k, o)| match o {
            Some(o) => format!("{} {o}", ix.part_sql(t, k)),
            None => ix.part_sql(t, k),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let with = if ix.options.is_empty() {
        String::new()
    } else {
        let o: Vec<String> = ix
            .options
            .iter()
            .map(|(k, v)| format!("{k}='{v}'"))
            .collect();
        format!(" WITH ({})", o.join(", "))
    };
    let when = ix
        .predicate
        .as_ref()
        .map_or(String::new(), |p| format!(" WHERE ({})", p.sql));
    format!(
        "CREATE {}INDEX {} ON {} USING {} ({cols}){with}{when}",
        if ix.unique { "UNIQUE " } else { "" },
        quoted(&ix.name),
        full_name(&t.name),
        ix.method.as_deref().unwrap_or("btree"),
    )
}

fn data_type_name(c: &Column) -> String {
    let (oid, _) = type_of(c);
    if c.ty.element().is_some() {
        return "ARRAY".into();
    }
    format_type(oid, None).unwrap_or_else(|| c.ty.name().into())
}

/// The rows of catalog table `DEFS[k]`.
fn rows(k: usize, txn: &dyn KvTxn, registry: &Registry) -> Result<Vec<Row>> {
    let short = DEFS[k].name;
    let def = def_table(k);
    let here = nucleus_sql::ext::databases::here(txn)?;
    let tables = catalog::tables(txn)?;
    let r = |vals: &[(&str, Value)]| row(&def, vals);
    let mut out = Vec::new();
    match short {
        "pg_namespace" => {
            for ns in namespaces(txn)? {
                out.push(r(&[
                    ("oid", int(ns.oid)),
                    ("nspname", text(ns.name)),
                    ("nspowner", int(role_oid(&ns.owner))),
                ]));
            }
        }
        "pg_am" => {
            out.push(r(&[
                ("oid", int(2)),
                ("amname", text("heap")),
                ("amhandler", text("heap_tableam_handler")),
                ("amtype", text("t")),
            ]));
            out.push(r(&[
                ("oid", int(403)),
                ("amname", text("btree")),
                ("amhandler", text("bthandler")),
                ("amtype", text("i")),
            ]));
        }
        // Comments: tables' (objsubid 0) and columns' (their number).
        "pg_views" => {
            for v in views::all(txn)? {
                out.push(r(&[
                    ("schemaname", text(schemas::schema_of(&v.name))),
                    ("viewname", text(schemas::plain(&v.name))),
                    ("viewowner", text(v.owner.clone())),
                    ("definition", text(view_def(txn, &v)?)),
                ]));
            }
        }
        "views" => {
            let there = triggers::all(txn)?;
            for v in views::all(txn)? {
                let instead = |e: Event| {
                    let does = |g: &Trigger| {
                        g.table == v.name && g.timing == Timing::Instead && g.runs_for(e)
                    };
                    text(if there.iter().any(does) { "YES" } else { "NO" })
                };
                let updatable = views::updatable(txn, registry, &v)?;
                let written = || text(if updatable { "YES" } else { "NO" });
                out.push(r(&[
                    ("table_catalog", text(&here)),
                    ("table_schema", text(schemas::schema_of(&v.name))),
                    ("table_name", text(schemas::plain(&v.name))),
                    ("view_definition", text(view_def(txn, &v)?)),
                    (
                        "check_option",
                        text(match v.check {
                            None => "NONE",
                            Some(views::Check::Local) => "LOCAL",
                            Some(views::Check::Cascaded) => "CASCADED",
                        }),
                    ),
                    ("is_updatable", written()),
                    ("is_insertable_into", written()),
                    ("is_trigger_updatable", instead(Event::Update)),
                    ("is_trigger_deletable", instead(Event::Delete)),
                    ("is_trigger_insertable_into", instead(Event::Insert)),
                ]));
            }
        }
        "pg_trigger" => {
            for g in triggers::all(txn)? {
                let table = tables.iter().find(|t| t.name == g.table);
                let relation = match table {
                    Some(t) => rel_oid(t),
                    None => view_oid_of(&g.table),
                };
                let columns = g.columns.iter().filter_map(|c| table?.column(c));
                let waits = g.constraint.unwrap_or_default();
                let args: Vec<u8> = (g.args.iter()).flat_map(|a| a.bytes().chain([0])).collect();
                let opt = |s: &Option<String>| s.clone().map_or(Value::Null, text);
                out.push(r(&[
                    ("oid", int(trigger_oid(Some(&g.table), &g.name))),
                    ("tgrelid", int(relation)),
                    ("tgparentid", int(0)),
                    ("tgname", text(g.name.clone())),
                    ("tgfoid", int(object_oid(&g.function))),
                    ("tgtype", int(trigger_type(&g))),
                    ("tgenabled", text(if g.enabled { "O" } else { "D" })),
                    ("tgisinternal", Value::Bool(false)),
                    ("tgconstrrelid", int(0)),
                    ("tgconstrindid", int(0)),
                    ("tgconstraint", int(0)),
                    ("tgdeferrable", Value::Bool(waits.deferrable)),
                    ("tginitdeferred", Value::Bool(waits.deferred)),
                    ("tgnargs", int(g.args.len() as i64)),
                    (
                        "tgattr",
                        Value::Array(columns.map(|c| int(c as i64 + 1)).collect()),
                    ),
                    ("tgargs", Value::Bytea(args.into())),
                    ("tgqual", opt(&g.when)),
                    ("tgoldtable", opt(&g.old_table)),
                    ("tgnewtable", opt(&g.new_table)),
                ]));
            }
        }
        "pg_event_trigger" => {
            for g in triggers::all_events(txn)?.iter() {
                let tags = g.tags.iter().cloned().map(text).collect();
                out.push(r(&[
                    ("oid", int(trigger_oid(None, &g.name))),
                    ("evtname", text(g.name.clone())),
                    ("evtevent", text(g.on.word())),
                    ("evtowner", int(role_oid(&g.owner))),
                    ("evtfoid", int(object_oid(&g.function))),
                    ("evtenabled", text(if g.enabled { "O" } else { "D" })),
                    (
                        "evttags",
                        if g.tags.is_empty() {
                            Value::Null
                        } else {
                            Value::Array(tags)
                        },
                    ),
                ]));
            }
        }
        "triggers" => {
            let all = triggers::all(txn)?;
            for g in &all {
                // (TRUNCATE is none of the standard's.)
                let events = (triggers::EVENTS.iter()).filter(|e| **e != Event::Truncate);
                for &e in events.filter(|e| g.runs_for(**e)) {
                    let beside = all.iter().filter(|o| {
                        o.table == g.table
                            && o.timing == g.timing
                            && o.each_row == g.each_row
                            && o.runs_for(e)
                            && o.name <= g.name
                    });
                    let definition = g.definition(txn, false)?;
                    let action = definition.rfind("EXECUTE FUNCTION").unwrap_or(0);
                    let opt = |s: &Option<String>| s.clone().map_or(Value::Null, text);
                    let schema = || text(schemas::schema_of(&g.table));
                    out.push(r(&[
                        ("trigger_catalog", text(&here)),
                        ("trigger_schema", schema()),
                        ("trigger_name", text(g.name.clone())),
                        ("event_manipulation", text(e.word())),
                        ("event_object_catalog", text(&here)),
                        ("event_object_schema", schema()),
                        ("event_object_table", text(schemas::plain(&g.table))),
                        ("action_order", int(beside.count() as i64)),
                        (
                            "action_condition",
                            (g.when.as_ref()).map_or(Value::Null, |w| text(format!("({w})"))),
                        ),
                        ("action_statement", text(&definition[action..])),
                        (
                            "action_orientation",
                            text(if g.each_row { "ROW" } else { "STATEMENT" }),
                        ),
                        ("action_timing", text(g.timing.word())),
                        ("action_reference_old_table", opt(&g.old_table)),
                        ("action_reference_new_table", opt(&g.new_table)),
                    ]));
                }
            }
        }
        "pg_description" => {
            for g in triggers::all(txn)? {
                if let Some(c) = &g.comment {
                    out.push(r(&[
                        ("objoid", int(trigger_oid(Some(&g.table), &g.name))),
                        ("classoid", int(2620)),
                        ("objsubid", int(0)),
                        ("description", text(c)),
                    ]));
                }
            }
            for g in triggers::all_events(txn)?.iter() {
                if let Some(c) = &g.comment {
                    out.push(r(&[
                        ("objoid", int(trigger_oid(None, &g.name))),
                        ("classoid", int(3466)),
                        ("objsubid", int(0)),
                        ("description", text(c)),
                    ]));
                }
            }
            for f in routines::all(txn)? {
                if let Some(c) = &f.comment {
                    out.push(r(&[
                        ("objoid", int(proc_oid(&f))),
                        ("classoid", int(1255)),
                        ("objsubid", int(0)),
                        ("description", text(c)),
                    ]));
                }
            }
            for v in views::all(txn)? {
                if let Some(c) = &v.comment {
                    out.push(r(&[
                        ("objoid", int(view_oid(&v))),
                        ("classoid", int(1259)),
                        ("objsubid", int(0)),
                        ("description", text(c)),
                    ]));
                }
            }
            for t in &tables {
                let comments = std::iter::once((0, &t.comment)).chain(
                    t.columns
                        .iter()
                        .enumerate()
                        .map(|(i, c)| (i as i64 + 1, &c.comment)),
                );
                for (sub, comment) in comments {
                    if let Some(c) = comment {
                        out.push(r(&[
                            ("objoid", int(rel_oid(t))),
                            ("classoid", int(1259)),
                            ("objsubid", int(sub)),
                            ("description", text(c)),
                        ]));
                    }
                }
            }
        }
        "pg_class" => {
            for rel in relations(txn, &tables, registry)? {
                out.push(r(&[
                    ("oid", int(rel.oid)),
                    ("relname", text(rel.name)),
                    ("relnamespace", int(rel.ns)),
                    ("reltype", int(0)),
                    ("reloftype", int(0)),
                    (
                        "relowner",
                        int(rel
                            .table
                            .as_ref()
                            .and_then(|(t, _)| t.owner.as_deref())
                            .or(rel.view.as_ref().map(|v| v.owner.as_str()))
                            .map_or(OWNER, role_oid)),
                    ),
                    ("relam", int(rel.am)),
                    ("relfilenode", int(rel.oid)),
                    ("reltablespace", int(0)),
                    ("relpages", int(0)),
                    ("reltuples", Value::Float(-1.0)),
                    ("relallvisible", int(0)),
                    ("reltoastrelid", int(0)),
                    ("relhasindex", Value::Bool(rel.has_index)),
                    ("relisshared", Value::Bool(false)),
                    ("relpersistence", text("p")),
                    ("relkind", text(rel.kind)),
                    ("relnatts", int(rel.cols.len() as i64)),
                    ("relchecks", int(rel.checks)),
                    ("relhasrules", Value::Bool(rel.view.is_some())),
                    ("relhastriggers", Value::Bool(rel.has_triggers)),
                    ("relhassubclass", Value::Bool(false)),
                    ("relrowsecurity", Value::Bool(false)),
                    ("relforcerowsecurity", Value::Bool(false)),
                    ("relispopulated", Value::Bool(true)),
                    (
                        "relreplident",
                        text(if rel.kind == "r" { "d" } else { "n" }),
                    ),
                    ("relispartition", Value::Bool(false)),
                    ("relrewrite", int(0)),
                    ("relfrozenxid", int(0)),
                    ("relminmxid", int(0)),
                ]));
            }
        }
        "pg_attribute" => {
            for rel in relations(txn, &tables, registry)? {
                for (i, (name, typ, typmod, notnull, hasdef, coll, generated)) in
                    rel.cols.into_iter().enumerate()
                {
                    let len = TYPES.iter().find(|t| t.0 == typ).map_or(-1, |t| t.2);
                    // A table's identity column: `a` (ALWAYS), `d` (BY DEFAULT).
                    let identity = rel
                        .table
                        .as_ref()
                        .filter(|(_, ix)| ix.is_none())
                        .and_then(|(t, _)| t.columns.get(i))
                        .and_then(|c| c.identity.as_ref());
                    out.push(r(&[
                        ("attrelid", int(rel.oid)),
                        ("attname", text(name)),
                        ("atttypid", int(typ)),
                        ("attlen", int(len)),
                        ("attnum", int(i as i64 + 1)),
                        ("attcacheoff", int(-1)),
                        ("atttypmod", int(typmod)),
                        ("attndims", int(0)),
                        ("attbyval", Value::Bool(len > 0 && len <= 8)),
                        ("attalign", text("d")),
                        ("attstorage", text(if len < 0 { "x" } else { "p" })),
                        ("attcompression", text("")),
                        ("attnotnull", Value::Bool(notnull)),
                        ("atthasdef", Value::Bool(hasdef)),
                        ("atthasmissing", Value::Bool(false)),
                        (
                            "attidentity",
                            text(match identity {
                                Some(i) if i.always => "a",
                                Some(_) => "d",
                                None => "",
                            }),
                        ),
                        ("attgenerated", text(generated)),
                        ("attisdropped", Value::Bool(false)),
                        ("attislocal", Value::Bool(true)),
                        ("attinhcount", int(0)),
                        ("attstattarget", int(-1)),
                        ("attcollation", int(coll)),
                    ]));
                }
            }
        }
        "pg_attrdef" => {
            for t in &tables {
                for (c, col) in t.columns.iter().enumerate() {
                    // A generated column's expression is its "default"
                    // there, as in PostgreSQL.
                    let d = col
                        .default
                        .as_deref()
                        .or(col.generated.as_ref().map(|g| g.expr()));
                    if let Some(d) = d {
                        out.push(r(&[
                            ("oid", int(rel_oid(t) + 300 + c as i64)),
                            ("adrelid", int(rel_oid(t))),
                            ("adnum", int(c as i64 + 1)),
                            ("adbin", text(d.to_string())),
                        ]));
                    }
                }
            }
        }
        "pg_type" => {
            for &(oid, name, len, cat, elem, array, coll) in TYPES {
                out.push(r(&[
                    ("oid", int(oid)),
                    ("typname", text(name)),
                    ("typnamespace", int(NS_CATALOG)),
                    ("typowner", int(OWNER)),
                    ("typlen", int(len)),
                    ("typbyval", Value::Bool(len > 0 && len <= 8)),
                    ("typtype", text(if cat == "R" { "r" } else { "b" })),
                    ("typcategory", text(cat)),
                    ("typispreferred", Value::Bool(matches!(oid, 25 | 701 | 16))),
                    ("typisdefined", Value::Bool(true)),
                    ("typdelim", text(",")),
                    ("typrelid", int(0)),
                    ("typelem", int(elem)),
                    ("typarray", int(array)),
                    ("typnotnull", Value::Bool(false)),
                    ("typbasetype", int(0)),
                    ("typtypmod", int(-1)),
                    ("typndims", int(0)),
                    ("typcollation", int(coll)),
                ]));
            }
        }
        "pg_range" => {
            let named = |name| nucleus_sql::ext::TypeRef::named(name).map(DataType::Ext);
            for t in TYPES.iter().filter(|t| t.3 == "R") {
                let Some(elem) = named(t.1).and_then(nucleus_sql::ext::ranges::element) else {
                    continue;
                };
                out.push(r(&[
                    ("rngtypid", int(t.0)),
                    ("rngsubtype", int(type_oid(elem))),
                    // (nucleus has no multiranges.)
                    ("rngmultitypid", int(0)),
                    ("rngcollation", int(0)),
                    ("rngsubopc", int(0)),
                    ("rngcanonical", text("-")),
                    ("rngsubdiff", text("-")),
                ]));
            }
        }
        "pg_collation" => {
            for (oid, name, provider) in
                [(100, "default", "d"), (950, "C", "c"), (951, "POSIX", "c")]
            {
                out.push(r(&[
                    ("oid", int(oid)),
                    ("collname", text(name)),
                    ("collnamespace", int(NS_CATALOG)),
                    ("collowner", int(OWNER)),
                    ("collprovider", text(provider)),
                    ("collisdeterministic", Value::Bool(true)),
                    ("collencoding", int(-1)),
                    (
                        "collcollate",
                        if oid == 100 { Value::Null } else { text(name) },
                    ),
                    (
                        "collctype",
                        if oid == 100 { Value::Null } else { text(name) },
                    ),
                ]));
            }
        }
        "pg_index" => {
            for t in &tables {
                // (index, key columns' attribute numbers — 0 for an
                // expression —, unique, primary)
                let mut list: Vec<(Option<usize>, Vec<i64>, bool, bool)> = Vec::new();
                let attnum = |c: usize| c as i64 + 1;
                if !t.primary_key.is_empty() {
                    list.push((
                        None,
                        t.primary_key.iter().map(|&c| attnum(c)).collect(),
                        true,
                        true,
                    ));
                }
                for (i, ix) in t.indexes.iter().enumerate() {
                    let keys = ix
                        .columns
                        .iter()
                        .zip(&ix.exprs)
                        .map(|(&c, e)| if e.is_some() { 0 } else { attnum(c) })
                        .collect();
                    list.push((Some(i), keys, ix.unique, false));
                }
                for (i, cols, unique, primary) in list {
                    let n = cols.len() as i64;
                    out.push(r(&[
                        ("indexrelid", int(index_oid(t, i))),
                        ("indrelid", int(rel_oid(t))),
                        ("indnatts", int(n)),
                        ("indnkeyatts", int(n)),
                        ("indisunique", Value::Bool(unique)),
                        ("indnullsnotdistinct", Value::Bool(false)),
                        ("indisprimary", Value::Bool(primary)),
                        ("indisexclusion", Value::Bool(false)),
                        ("indimmediate", Value::Bool(true)),
                        ("indisclustered", Value::Bool(false)),
                        ("indisvalid", Value::Bool(true)),
                        ("indcheckxmin", Value::Bool(false)),
                        ("indisready", Value::Bool(true)),
                        ("indislive", Value::Bool(true)),
                        ("indisreplident", Value::Bool(false)),
                        ("indkey", ints(cols.iter().copied())),
                        ("indcollation", ints(cols.iter().map(|_| 0))),
                        ("indclass", ints(cols.iter().map(|_| 0))),
                        ("indoption", ints(cols.iter().map(|_| 0))),
                        (
                            "indpred",
                            i.and_then(|i| t.indexes[i].predicate.as_ref())
                                .map_or(Value::Null, |p| text(p.sql.clone())),
                        ),
                    ]));
                }
            }
        }
        "pg_statistic_ext" => {
            for t in &tables {
                for (i, st) in t.statistics.iter().enumerate() {
                    out.push(r(&[
                        ("oid", int(rel_oid(t) + 900 + i as i64)),
                        ("stxrelid", int(rel_oid(t))),
                        ("stxname", text(schemas::plain(&st.name))),
                        ("stxnamespace", int(ns_oid(schemas::schema_of(&t.name)))),
                        ("stxowner", int(t.owner.as_deref().map_or(OWNER, role_oid))),
                        ("stxstattarget", Value::Null),
                        ("stxkeys", attnums(&st.columns)),
                        ("stxkind", Value::Array(vec![text("d"), text("f")])),
                        ("stxexprs", Value::Null),
                    ]));
                }
            }
        }
        "pg_constraint" => {
            for c in constraints(&tables) {
                out.push(r(&[
                    ("oid", int(c.oid)),
                    ("conname", text(c.name)),
                    (
                        "connamespace",
                        int(ns_oid(schemas::schema_of(&c.table.name))),
                    ),
                    ("contype", text(c.kind)),
                    ("condeferrable", Value::Bool(c.deferrable)),
                    ("condeferred", Value::Bool(c.deferred)),
                    ("convalidated", Value::Bool(c.validated)),
                    ("conrelid", int(rel_oid(&c.table))),
                    ("contypid", int(0)),
                    ("conindid", int(c.index)),
                    ("conparentid", int(0)),
                    ("confrelid", int(c.references.as_ref().map_or(0, rel_oid))),
                    ("confupdtype", text(c.on_update)),
                    ("confdeltype", text(c.on_delete)),
                    ("confmatchtype", text(if c.kind == "f" { "s" } else { " " })),
                    ("conislocal", Value::Bool(true)),
                    ("coninhcount", int(0)),
                    ("connoinherit", Value::Bool(false)),
                    (
                        "conkey",
                        if c.cols.is_empty() {
                            Value::Null
                        } else {
                            attnums(&c.cols)
                        },
                    ),
                    (
                        "confkey",
                        if c.ref_cols.is_empty() {
                            Value::Null
                        } else {
                            attnums(&c.ref_cols)
                        },
                    ),
                    (
                        "conbin",
                        if c.kind == "c" {
                            text(c.def)
                        } else {
                            Value::Null
                        },
                    ),
                ]));
            }
        }
        "pg_prepared_statements" => {
            let names = |t: Vec<Option<DataType>>| {
                Value::Array(
                    t.into_iter()
                        .map(|t| text(t.map_or("unknown".into(), |t| t.to_string())))
                        .collect(),
                )
            };
            for (name, p) in nucleus_sql::ext::prepared_statements() {
                let columns = p.columns.as_ref();
                out.push(r(&[
                    ("name", text(&name)),
                    ("statement", text(&p.whole)),
                    ("prepare_time", Value::TimestampTz(p.at)),
                    ("parameter_types", names(p.params.clone())),
                    (
                        "result_types",
                        columns.map_or(Value::Null, |c| {
                            names(c.iter().map(|c| Some(c.ty)).collect())
                        }),
                    ),
                    ("from_sql", Value::Bool(true)),
                ]));
            }
        }
        "pg_locks" => {
            use nucleus_sql::ext::advisory::{Key, all};
            for l in all(txn.instance()) {
                let (class, object, sub) = match l.key {
                    Key::One(k) => ((k as u64 >> 32) as i64, i64::from(k as u32), 1),
                    Key::Two(a, b) => (i64::from(a as u32), i64::from(b as u32), 2),
                };
                let mode = if l.shared {
                    "ShareLock"
                } else {
                    "ExclusiveLock"
                };
                out.push(r(&[
                    ("locktype", text("advisory")),
                    ("database", int(DATABASE_OID)),
                    ("classid", int(class)),
                    ("objid", int(object)),
                    ("objsubid", int(sub)),
                    (
                        "pid",
                        l.session.map_or(Value::Null, |n| int(i64::from(pid(n)))),
                    ),
                    ("mode", text(mode)),
                    ("granted", Value::Bool(l.held)),
                    ("fastpath", Value::Bool(false)),
                ]));
            }
        }
        "pg_stat_activity" => {
            for s in sessions::visible(txn)? {
                let at = |t: Option<i64>| t.map_or(Value::Null, Value::TimestampTz);
                let state = match s.state() {
                    "in transaction" => "idle in transaction",
                    "failed transaction" => "idle in transaction (aborted)",
                    other => other,
                };
                let ran = s.doing.statement != 0;
                let main = s.info.branch == nucleus_kv::MAIN_BRANCH;
                out.push(r(&[
                    ("datid", int(DATABASE_OID)),
                    ("datname", text(if main { &here } else { &s.info.branch })),
                    ("pid", int(i64::from(pid(s.info.id)))),
                    ("usesysid", int(role_oid(&s.info.session_user))),
                    ("usename", text(&s.info.session_user)),
                    ("application_name", text("")),
                    (
                        "client_addr",
                        s.info.client().map_or(Value::Null, Value::Inet),
                    ),
                    ("backend_start", at(Some(s.info.started))),
                    ("xact_start", at(s.doing.transaction)),
                    ("query_start", at(ran.then_some(s.doing.started))),
                    (
                        "state_change",
                        at(Some(if ran { s.doing.changed } else { s.info.started })),
                    ),
                    ("state", text(state)),
                    (
                        "query",
                        text(match &s.doing.text {
                            Some(t) => t,
                            None if ran => "<insufficient privilege>",
                            None => "",
                        }),
                    ),
                    ("backend_type", text("client backend")),
                ]));
            }
        }
        "pg_roles" => {
            let roles = catalog::roles(txn)?;
            if roles.is_empty() {
                // An unclaimed database: its bootstrap administrator.
                out.push(r(&[
                    ("oid", int(OWNER)),
                    ("rolname", text(ROLE)),
                    ("rolsuper", Value::Bool(true)),
                    ("rolinherit", Value::Bool(true)),
                    ("rolcreaterole", Value::Bool(true)),
                    ("rolcreatedb", Value::Bool(true)),
                    ("rolcanlogin", Value::Bool(true)),
                    ("rolreplication", Value::Bool(false)),
                    ("rolconnlimit", int(-1)),
                    ("rolpassword", text("********")),
                    ("rolbypassrls", Value::Bool(true)),
                ]));
            }
            let settings = nucleus_sql::ext::role_settings::visible(txn)?;
            for role in roles {
                let config: Vec<Value> = settings
                    .iter()
                    .filter(|(s, _)| s.database.is_none() && s.role.as_ref() == Some(&role.name))
                    .map(|(s, _)| text(format!("{}={}", s.name, s.value)))
                    .collect();
                out.push(r(&[
                    (
                        "rolconfig",
                        match config.is_empty() {
                            true => Value::Null,
                            false => Value::Array(config),
                        },
                    ),
                    ("oid", int(role_oid(&role.name))),
                    ("rolname", text(&role.name)),
                    ("rolsuper", Value::Bool(role.superuser)),
                    ("rolinherit", Value::Bool(role.inherit)),
                    ("rolcreaterole", Value::Bool(role.createrole)),
                    ("rolcreatedb", Value::Bool(role.superuser || role.createdb)),
                    ("rolcanlogin", Value::Bool(role.login)),
                    ("rolreplication", Value::Bool(role.replication)),
                    (
                        "rolconnlimit",
                        int(role.connection_limit.map_or(-1, i64::from)),
                    ),
                    ("rolpassword", text("********")),
                    (
                        "rolvaliduntil",
                        role.valid_until.map_or(Value::Null, Value::TimestampTz),
                    ),
                    ("rolbypassrls", Value::Bool(role.superuser)),
                ]));
            }
        }
        "pg_auth_members" => {
            for m in catalog::memberships(txn)? {
                out.push(r(&[
                    ("oid", int(role_oid(&format!("{}\0{}", m.role, m.member)))),
                    ("roleid", int(role_oid(&m.role))),
                    ("member", int(role_oid(&m.member))),
                    ("grantor", int(OWNER)),
                    ("admin_option", Value::Bool(m.admin_option)),
                ]));
            }
        }
        "pg_database" => {
            for (name, d) in nucleus_sql::ext::databases::visible(txn)? {
                let limit = d.as_ref().and_then(|d| d.connection_limit);
                out.push(r(&[
                    ("oid", int(d.as_ref().map_or(DATABASE_OID, database_oid))),
                    ("datname", text(&name)),
                    (
                        "datdba",
                        int(d.as_ref().map_or(OWNER, |d| role_oid(&d.owner))),
                    ),
                    ("encoding", int(6)),
                    ("datlocprovider", text("c")),
                    ("datistemplate", Value::Bool(false)),
                    ("datallowconn", Value::Bool(true)),
                    ("datconnlimit", int(limit.map_or(-1, i64::from))),
                    ("datfrozenxid", int(0)),
                    ("datminmxid", int(1)),
                    ("dattablespace", int(1663)),
                    ("datcollate", text("C")),
                    ("datctype", text("C")),
                ]));
            }
        }
        "pg_db_role_setting" => {
            // (0: every database, every role.)
            let ids: BTreeMap<u64, i64> = nucleus_sql::ext::databases::visible(txn)?
                .into_iter()
                .filter_map(|(_, d)| d.map(|d| (d.id, database_oid(&d))))
                .chain([(0, DATABASE_OID)])
                .collect();
            let mut of: BTreeMap<(i64, i64), Vec<Value>> = BTreeMap::new();
            for (s, _) in nucleus_sql::ext::role_settings::visible(txn)? {
                let database = s.database.and_then(|id| ids.get(&id)).copied();
                let role = s.role.as_deref().map_or(0, role_oid);
                of.entry((database.unwrap_or(0), role))
                    .or_default()
                    .push(text(format!("{}={}", s.name, s.value)));
            }
            for ((database, role), config) in of {
                out.push(r(&[
                    ("setdatabase", int(database)),
                    ("setrole", int(role)),
                    ("setconfig", Value::Array(config)),
                ]));
            }
        }
        "pg_tablespace" => {
            for (oid, name) in [(1663, "pg_default"), (1664, "pg_global")] {
                out.push(r(&[
                    ("oid", int(oid)),
                    ("spcname", text(name)),
                    ("spcowner", int(OWNER)),
                ]));
            }
        }
        "pg_sequence" => {
            for s in sequences::all(txn)? {
                out.push(r(&[
                    ("seqrelid", int(seq_oid(&s))),
                    ("seqtypid", int(type_oid(s.ty))),
                    ("seqstart", int(s.start)),
                    ("seqincrement", int(s.increment)),
                    ("seqmax", int(s.max)),
                    ("seqmin", int(s.min)),
                    ("seqcache", int(s.cache)),
                    ("seqcycle", Value::Bool(s.cycle)),
                ]));
            }
        }
        // The dependencies psql reads: a sequence on the column owning it
        // (`a`; `i` for an identity column's).
        "pg_depend" => {
            for s in sequences::all(txn)? {
                let Some((tn, cn)) = &s.owned_by else {
                    continue;
                };
                let Some(t) = tables.iter().find(|t| t.name == *tn) else {
                    continue;
                };
                let Some(c) = t.column(cn) else {
                    continue;
                };
                let identity = t.columns[c]
                    .identity
                    .as_ref()
                    .is_some_and(|i| i.sequence == s.name);
                out.push(r(&[
                    ("classid", int(1259)),
                    ("objid", int(seq_oid(&s))),
                    ("objsubid", int(0)),
                    ("refclassid", int(1259)),
                    ("refobjid", int(rel_oid(t))),
                    ("refobjsubid", int(c as i64 + 1)),
                    ("deptype", text(if identity { "i" } else { "a" })),
                ]));
            }
        }
        "pg_sequences" => {
            for s in sequences::all(txn)? {
                let last = sequences::last_value(txn, &s)?;
                out.push(r(&[
                    ("schemaname", text(schemas::schema_of(&s.name))),
                    ("sequencename", text(schemas::plain(&s.name))),
                    ("sequenceowner", text(s.owner.clone())),
                    ("data_type", text(sequences::type_word(s.ty))),
                    ("start_value", int(s.start)),
                    ("min_value", int(s.min)),
                    ("max_value", int(s.max)),
                    ("increment_by", int(s.increment)),
                    ("cycle", Value::Bool(s.cycle)),
                    ("cache_size", int(s.cache)),
                    ("last_value", last.map_or(Value::Null, int)),
                ]));
            }
        }
        "sequences" => {
            for s in sequences::all(txn)? {
                let bits = match s.ty {
                    DataType::SmallInt => 16,
                    DataType::Integer => 32,
                    _ => 64,
                };
                out.push(r(&[
                    ("sequence_catalog", text(&here)),
                    ("sequence_schema", text(schemas::schema_of(&s.name))),
                    ("sequence_name", text(schemas::plain(&s.name))),
                    ("data_type", text(sequences::type_word(s.ty))),
                    ("numeric_precision", int(bits)),
                    ("numeric_precision_radix", int(2)),
                    ("numeric_scale", int(0)),
                    ("start_value", text(s.start.to_string())),
                    ("minimum_value", text(s.min.to_string())),
                    ("maximum_value", text(s.max.to_string())),
                    ("increment", text(s.increment.to_string())),
                    ("cycle_option", text(if s.cycle { "YES" } else { "NO" })),
                ]));
            }
        }
        "pg_tables" => {
            for t in &tables {
                out.push(r(&[
                    ("schemaname", text(schemas::schema_of(&t.name))),
                    ("tablename", text(schemas::plain(&t.name))),
                    ("tableowner", text(ROLE)),
                    (
                        "hasindexes",
                        Value::Bool(!t.primary_key.is_empty() || !t.indexes.is_empty()),
                    ),
                    ("hasrules", Value::Bool(false)),
                    (
                        "hastriggers",
                        Value::Bool(!t.foreign_keys.is_empty() || !t.referenced_by.is_empty()),
                    ),
                    ("rowsecurity", Value::Bool(false)),
                ]));
            }
        }
        "pg_indexes" => {
            for t in &tables {
                let mut list = Vec::new();
                if !t.primary_key.is_empty() {
                    list.push(None);
                }
                list.extend((0..t.indexes.len()).map(Some));
                for i in list {
                    let name = i.map_or_else(|| t.key_constraint(), |i| t.indexes[i].name.clone());
                    out.push(r(&[
                        ("schemaname", text(schemas::schema_of(&t.name))),
                        ("tablename", text(schemas::plain(&t.name))),
                        ("indexname", text(schemas::plain(&name))),
                        ("indexdef", text(index_def(t, i))),
                    ]));
                }
            }
        }
        "schemata" => {
            for ns in namespaces(txn)? {
                out.push(r(&[
                    ("catalog_name", text(&here)),
                    ("schema_name", text(ns.name)),
                    ("schema_owner", text(ns.owner)),
                ]));
            }
        }
        "tables" => {
            for t in &tables {
                out.push(r(&[
                    ("table_catalog", text(&here)),
                    ("table_schema", text(schemas::schema_of(&t.name))),
                    ("table_name", text(schemas::plain(&t.name))),
                    ("table_type", text("BASE TABLE")),
                    ("is_insertable_into", text("YES")),
                    ("is_typed", text("NO")),
                ]));
            }
            for v in views::all(txn)? {
                out.push(r(&[
                    ("table_catalog", text(&here)),
                    ("table_schema", text(schemas::schema_of(&v.name))),
                    ("table_name", text(schemas::plain(&v.name))),
                    ("table_type", text("VIEW")),
                    (
                        "is_insertable_into",
                        text(if views::updatable(txn, registry, &v)? {
                            "YES"
                        } else {
                            "NO"
                        }),
                    ),
                    ("is_typed", text("NO")),
                ]));
            }
            for d in DEFS {
                out.push(r(&[
                    ("table_catalog", text(&here)),
                    ("table_schema", text(ns_name(d.ns).expect("known"))),
                    ("table_name", text(d.name)),
                    (
                        "table_type",
                        text(if d.ns == NS_INFO {
                            "VIEW"
                        } else {
                            "BASE TABLE"
                        }),
                    ),
                    ("is_insertable_into", text("NO")),
                    ("is_typed", text("NO")),
                ]));
            }
        }
        "pg_proc" => {
            for f in routines::all(txn)? {
                let modes = f.args.iter().any(|a| a.mode != Mode::In);
                let ints = |v: Vec<i64>| Value::Array(v.into_iter().map(int).collect());
                let of = |m: Mode| {
                    text(match m {
                        Mode::In => "i",
                        Mode::Out => "o",
                        Mode::InOut => "b",
                        Mode::Variadic => "v",
                        Mode::Table => "t",
                    })
                };
                let variadic = f.args.iter().find(|a| a.mode == Mode::Variadic);
                let defaults: Vec<&str> =
                    f.args.iter().filter_map(|a| a.default.as_deref()).collect();
                let when = |b: bool, v: Value| if b { v } else { Value::Null };
                out.push(r(&[
                    ("oid", int(proc_oid(&f))),
                    ("proname", text(schemas::plain(&f.name))),
                    ("pronamespace", int(ns_oid(schemas::schema_of(&f.name)))),
                    ("proowner", int(role_oid(&f.owner))),
                    (
                        "prolang",
                        int(if f.language == "sql" { 14 } else { PLPGSQL }),
                    ),
                    ("procost", Value::Float(100.0)),
                    ("prorows", Value::Float(if f.set { 1000.0 } else { 0.0 })),
                    (
                        "provariadic",
                        int(variadic.and_then(|a| a.ty.element()).map_or(0, type_oid)),
                    ),
                    ("prosupport", int(0)),
                    (
                        "prokind",
                        text(match f.kind {
                            RoutineKind::Function => "f",
                            RoutineKind::Procedure => "p",
                        }),
                    ),
                    ("prosecdef", Value::Bool(f.definer)),
                    ("proleakproof", Value::Bool(false)),
                    ("proisstrict", Value::Bool(f.strict)),
                    ("proretset", Value::Bool(f.set)),
                    ("provolatile", text(&f.volatility.word()[..1])),
                    ("proparallel", text("u")),
                    ("pronargs", int(f.given().count() as i64)),
                    ("pronargdefaults", int(defaults.len() as i64)),
                    ("prorettype", int(result_oid(&f))),
                    // (An `oidvector`'s text, which clients take apart.)
                    (
                        "proargtypes",
                        text(
                            f.given()
                                .map(|a| type_oid(a.ty).to_string())
                                .collect::<Vec<_>>()
                                .join(" "),
                        ),
                    ),
                    (
                        "proallargtypes",
                        when(modes, ints(f.args.iter().map(|a| type_oid(a.ty)).collect())),
                    ),
                    (
                        "proargmodes",
                        when(
                            modes,
                            Value::Array(f.args.iter().map(|a| of(a.mode)).collect()),
                        ),
                    ),
                    (
                        "proargnames",
                        when(
                            f.args.iter().any(|a| a.name.is_some()),
                            Value::Array(
                                (f.args.iter())
                                    .map(|a| text(a.name.clone().unwrap_or_default()))
                                    .collect(),
                            ),
                        ),
                    ),
                    (
                        "proargdefaults",
                        when(!defaults.is_empty(), text(defaults.join(", "))),
                    ),
                    (
                        "prosrc",
                        text(if f.atomic {
                            String::new()
                        } else {
                            f.body.clone()
                        }),
                    ),
                    ("prosqlbody", when(f.atomic, text(f.body.clone()))),
                    (
                        "proconfig",
                        when(
                            !f.settings.is_empty(),
                            Value::Array(
                                (f.settings.iter())
                                    .map(|(k, v)| text(format!("{k}={v}")))
                                    .collect(),
                            ),
                        ),
                    ),
                ]));
            }
        }
        "pg_language" => {
            for (oid, name, trusted) in [
                (12, "internal", false),
                (13, "c", false),
                (14, "sql", true),
                (PLPGSQL, "plpgsql", true),
            ] {
                out.push(r(&[
                    ("oid", int(oid)),
                    ("lanname", text(name)),
                    ("lanowner", int(OWNER)),
                    ("lanispl", Value::Bool(oid == PLPGSQL)),
                    ("lanpltrusted", Value::Bool(trusted)),
                    ("lanplcallfoid", int(0)),
                    ("laninline", int(0)),
                    ("lanvalidator", int(0)),
                ]));
            }
        }
        "routines" => {
            for f in routines::all(txn)? {
                let yes = |b: bool| text(if b { "YES" } else { "NO" });
                let function = f.kind == RoutineKind::Function;
                let udt = info_type(result_oid(&f), f.domain.as_deref());
                let returned = |v: Value| if function { v } else { Value::Null };
                out.push(r(&[
                    ("specific_catalog", text(&here)),
                    ("specific_schema", text(schemas::schema_of(&f.name))),
                    ("specific_name", text(specific(&f))),
                    ("routine_catalog", text(&here)),
                    ("routine_schema", text(schemas::schema_of(&f.name))),
                    ("routine_name", text(schemas::plain(&f.name))),
                    ("routine_type", text(f.kind.word().to_uppercase())),
                    ("data_type", returned(text(udt.0))),
                    ("type_udt_catalog", returned(text(&here))),
                    ("type_udt_schema", returned(text(udt.1))),
                    ("type_udt_name", returned(text(udt.2))),
                    ("dtd_identifier", returned(text("0"))),
                    (
                        "routine_body",
                        text(if f.language == "sql" {
                            "SQL"
                        } else {
                            "EXTERNAL"
                        }),
                    ),
                    ("routine_definition", text(f.body.clone())),
                    ("external_language", text(f.language.to_uppercase())),
                    ("parameter_style", text("GENERAL")),
                    (
                        "is_deterministic",
                        yes(f.volatility == Volatility::Immutable),
                    ),
                    ("sql_data_access", text("MODIFIES")),
                    ("is_null_call", returned(yes(f.strict))),
                    ("schema_level_routine", text("YES")),
                    ("max_dynamic_result_sets", int(0)),
                    (
                        "security_type",
                        text(if f.definer { "DEFINER" } else { "INVOKER" }),
                    ),
                ]));
            }
        }
        "parameters" => {
            for f in routines::all(txn)? {
                for (i, a) in f.args.iter().enumerate() {
                    let udt = info_type(type_oid(a.ty), a.domain.as_deref());
                    out.push(r(&[
                        ("specific_catalog", text(&here)),
                        ("specific_schema", text(schemas::schema_of(&f.name))),
                        ("specific_name", text(specific(&f))),
                        ("ordinal_position", int(i as i64 + 1)),
                        (
                            "parameter_mode",
                            text(match a.mode {
                                Mode::In | Mode::Variadic => "IN",
                                Mode::Out | Mode::Table => "OUT",
                                Mode::InOut => "INOUT",
                            }),
                        ),
                        ("is_result", text("NO")),
                        ("as_locator", text("NO")),
                        ("parameter_name", a.name.clone().map_or(Value::Null, text)),
                        ("data_type", text(udt.0)),
                        ("udt_catalog", text(&here)),
                        ("udt_schema", text(udt.1)),
                        ("udt_name", text(udt.2)),
                        ("dtd_identifier", text((i + 1).to_string())),
                        (
                            "parameter_default",
                            a.default.clone().map_or(Value::Null, text),
                        ),
                    ]));
                }
            }
        }
        "domains" => {
            for d in usertypes::all(txn)? {
                let name = d.name.clone();
                let d = d.domain;
                let (precision, scale) =
                    (d.numeric).map_or((Value::Null, Value::Null), |(p, s)| (int(p), int(s)));
                let oid = match d.ty {
                    DataType::Text if d.max_len.is_some() => 1043,
                    DataType::Char => 1042,
                    ty => type_oid(ty),
                };
                let udt = TYPES.iter().find(|x| x.0 == oid).map_or("", |x| x.1);
                out.push(r(&[
                    ("domain_catalog", text(&here)),
                    ("domain_schema", text(schemas::schema_of(&name))),
                    ("domain_name", text(schemas::plain(&name))),
                    (
                        "data_type",
                        text(if d.ty.element().is_some() {
                            "ARRAY".into()
                        } else {
                            format_type(oid, None).unwrap_or_default()
                        }),
                    ),
                    (
                        "character_maximum_length",
                        d.max_len.map_or(Value::Null, int),
                    ),
                    ("numeric_precision", precision),
                    ("numeric_scale", scale),
                    ("domain_default", d.default.map_or(Value::Null, text)),
                    ("udt_name", text(udt)),
                ]));
            }
        }
        "columns" => {
            for v in views::all(txn)? {
                for (c, (name, ty)) in v.columns.iter().enumerate() {
                    let oid = type_oid(*ty);
                    let udt = TYPES.iter().find(|x| x.0 == oid).map_or("", |x| x.1);
                    out.push(r(&[
                        ("table_catalog", text(&here)),
                        ("table_schema", text(schemas::schema_of(&v.name))),
                        ("table_name", text(schemas::plain(&v.name))),
                        ("column_name", text(name.clone())),
                        ("ordinal_position", int(c as i64 + 1)),
                        ("is_nullable", text("YES")),
                        (
                            "data_type",
                            text(format_type(oid, None).unwrap_or_default()),
                        ),
                        ("udt_name", text(udt)),
                        ("is_identity", text("NO")),
                        ("is_generated", text("NEVER")),
                    ]));
                }
            }
            for t in &tables {
                for (c, col) in t.columns.iter().enumerate() {
                    let nullable = col.nullable && !t.primary_key.contains(&c);
                    let (precision, scale) = match (col.ty, col.numeric) {
                        (DataType::BigInt, _) => (Value::Int(64), Value::Int(0)),
                        (DataType::Float, _) => (Value::Int(53), Value::Null),
                        (DataType::Numeric, Some((p, s))) => (int(p), int(s)),
                        _ => (Value::Null, Value::Null),
                    };
                    let (oid, _) = type_of(col);
                    let udt = TYPES.iter().find(|x| x.0 == oid).map_or("", |x| x.1);
                    out.push(r(&[
                        ("table_catalog", text(&here)),
                        ("table_schema", text(schemas::schema_of(&t.name))),
                        ("table_name", text(schemas::plain(&t.name))),
                        ("column_name", text(col.name.clone())),
                        ("ordinal_position", int(c as i64 + 1)),
                        (
                            "column_default",
                            col.default.clone().map_or(Value::Null, text),
                        ),
                        ("is_nullable", text(if nullable { "YES" } else { "NO" })),
                        ("data_type", text(data_type_name(col))),
                        (
                            "character_maximum_length",
                            col.max_len.map_or(Value::Null, int),
                        ),
                        ("numeric_precision", precision),
                        ("numeric_scale", scale),
                        (
                            "datetime_precision",
                            if col.ty.is_datetime() || col.ty == DataType::Interval {
                                int(if col.ty == DataType::Date { 0 } else { 6 })
                            } else {
                                Value::Null
                            },
                        ),
                        (
                            "domain_catalog",
                            col.domain.as_ref().map_or(Value::Null, |_| text(&here)),
                        ),
                        (
                            "domain_schema",
                            (col.domain.as_deref())
                                .map_or(Value::Null, |d| text(schemas::schema_of(d))),
                        ),
                        (
                            "domain_name",
                            (col.domain.as_deref())
                                .map_or(Value::Null, |d| text(schemas::plain(d))),
                        ),
                        ("udt_name", text(udt)),
                        (
                            "is_identity",
                            text(if col.identity.is_some() { "YES" } else { "NO" }),
                        ),
                        (
                            "is_generated",
                            text(if col.generated.is_some() {
                                "ALWAYS"
                            } else {
                                "NEVER"
                            }),
                        ),
                        (
                            "generation_expression",
                            col.generated
                                .as_ref()
                                .map_or(Value::Null, |g| text(g.expr().to_string())),
                        ),
                    ]));
                }
            }
        }
        "table_constraints" | "key_column_usage" => {
            for c in constraints(&tables) {
                let kind = match c.kind {
                    "p" => "PRIMARY KEY",
                    "u" => "UNIQUE",
                    "c" => "CHECK",
                    _ => "FOREIGN KEY",
                };
                let common = [
                    ("constraint_catalog", text(&here)),
                    ("constraint_schema", text(schemas::schema_of(&c.table.name))),
                    ("constraint_name", text(c.name.clone())),
                    ("table_catalog", text(&here)),
                    ("table_schema", text(schemas::schema_of(&c.table.name))),
                    ("table_name", text(schemas::plain(&c.table.name))),
                ];
                if short == "table_constraints" {
                    let mut vals = common.to_vec();
                    vals.push(("constraint_type", text(kind)));
                    let yes = |b: bool| text(if b { "YES" } else { "NO" });
                    vals.push(("is_deferrable", yes(c.deferrable)));
                    vals.push(("initially_deferred", yes(c.deferred)));
                    out.push(r(&vals));
                } else {
                    for (i, &col) in c.cols.iter().enumerate() {
                        let mut vals = common.to_vec();
                        vals.push(("column_name", text(c.table.columns[col].name.clone())));
                        vals.push(("ordinal_position", int(i as i64 + 1)));
                        out.push(r(&vals));
                    }
                }
            }
        }
        // Objects nucleus does not have: always empty.
        _ => {}
    }
    Ok(out)
}

// ------------------------------------------------------------- functions

fn relation_by_oid(
    txn: &dyn KvTxn,
    tables: &[Table],
    registry: &Registry,
    oid: i64,
) -> Result<Option<String>> {
    let rels = relations(txn, tables, registry)?;
    let Some(rel) = rels.iter().find(|r| r.oid == oid) else {
        return Ok(None);
    };
    // With its schema where the name alone means another, or nothing.
    let name = schemas::ident(&rel.name);
    if visible(&rels, &path_oids(txn)?, rel) {
        return Ok(Some(name));
    }
    let schema = namespaces(txn)?
        .into_iter()
        .find(|n| n.oid == rel.ns)
        .map_or_else(String::new, |n| schemas::ident(&n.name) + ".");
    Ok(Some(schema + &name))
}

/// The language's oid in `pg_language` (PostgreSQL's varies).
const PLPGSQL: i64 = 13_301;

/// A routine's name in `information_schema`, unique among overloads.
fn specific(f: &Routine) -> String {
    format!("{}_{}", schemas::plain(&f.name), proc_oid(f))
}

/// A type as `information_schema` names it: `data_type`, `udt_schema`,
/// `udt_name`.
fn info_type(oid: i64, domain: Option<&str>) -> (String, String, String) {
    if let Some(d) = domain {
        let (schema, name) = (schemas::schema_of(d), schemas::plain(d));
        return ("USER-DEFINED".into(), schema.into(), name.into());
    }
    let ty = match i32::try_from(oid).ok().and_then(element_oid) {
        Some(_) => "ARRAY".into(),
        None => format_type(oid, None).unwrap_or_default(),
    };
    let name = TYPES.iter().find(|t| t.0 == oid).map_or("", |t| t.1);
    (ty, "pg_catalog".into(), name.into())
}

/// `'name'::regclass` / `'16384'::regclass`: the relation's oid.
fn regclass_oid(txn: &dyn KvTxn, tables: &[Table], registry: &Registry, s: &str) -> Result<i64> {
    let s = s.trim();
    if let Ok(oid) = s.parse::<i64>() {
        return Ok(oid);
    }
    let (schema, name) = schemas::parts_of(s)?;
    let within = match schema {
        Some(schema) => namespaces(txn)?
            .into_iter()
            .filter(|n| n.name == schema)
            .map(|n| n.oid)
            .collect(),
        None => path_oids(txn)?,
    };
    let rels = relations(txn, tables, registry)?;
    within
        .iter()
        .find_map(|ns| rels.iter().find(|r| r.ns == *ns && r.name == name))
        .map(|r| r.oid)
        .ok_or_else(|| Error::undefined_table(format!("relation \"{s}\" does not exist")))
}

/// The `pg-compat` functions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PgFn {
    /// `x::regclass`: a name (or oid text) to an oid, an oid to a name.
    RegClass,
    /// `oid::regtype`: a type's name.
    RegType,
    /// `x::regproc`: a function's name (or oid text) to an oid, an oid to
    /// a name.
    RegProc,
    /// `x::regprocedure`: the same, with its arguments' types.
    RegProcedure,
    /// `pg_get_functiondef(oid)`.
    GetFunctiondef,
    /// `pg_get_function_arguments(oid)`.
    FunctionArguments,
    /// `pg_get_function_identity_arguments(oid)`.
    FunctionIdentity,
    /// `pg_get_function_result(oid)`.
    FunctionResult,
    /// `pg_get_function_sqlbody(oid)`.
    FunctionBody,
    /// `oid::regnamespace`: a schema's name.
    RegNamespace,
    /// `oid::regrole`: a role's name.
    RegRole,
    /// `pg_get_userbyid(oid)`.
    GetUserById,
    /// `pg_table_is_visible(oid)` (and the type / function variants).
    TableIsVisible,
    /// `format_type(type oid, typmod)`.
    FormatType,
    /// `pg_get_expr(expr, relation [, pretty])`.
    GetExpr,
    /// `pg_get_indexdef(index oid [, column, pretty])`.
    GetIndexdef,
    /// `pg_get_viewdef(view oid | name [, pretty | wrap])`.
    GetViewdef,
    /// `pg_get_constraintdef(constraint oid [, pretty])`.
    GetConstraintdef,
    /// `pg_partition_ancestors(relation)`: the relation (nothing is
    /// partitioned).
    PartitionAncestors,
    /// `pg_get_statisticsobjdef_columns(oid)`: a `CREATE STATISTICS`'s
    /// columns.
    StatisticsObjColumns,
    /// `pg_relation_is_publishable(oid)` (always false).
    RelationIsPublishable,
    /// `pg_trigger_depth()`.
    TriggerDepth,
    /// `pg_get_triggerdef(oid [, pretty])`.
    GetTriggerdef,
    /// `pg_encoding_to_char(encoding)`.
    EncodingToChar,
    /// `obj_description(oid [, catalog])`: a table's comment.
    ObjDescription,
    /// `col_description(table oid, column number)`: a column's comment.
    ColDescription,
    /// `shobj_description(oid, catalog)` (NULL: no shared objects have
    /// comments).
    ShobjDescription,
    /// `has_table_privilege` and friends (always true: one role).
    HasPrivilege,
    /// `pg_backend_pid()`.
    BackendPid,
    /// `pg_cancel_backend(pid)`: stops what the session runs as it is
    /// called.
    CancelBackend,
    /// `pg_terminate_backend(pid [, timeout])`: ends the session (the
    /// timeout, its wait for that, is not used).
    TerminateBackend,
    /// `pg_typeof(x)`: the argument's type name, a constant.
    TypeOf,
    /// `to_regtype(name)`: a type's oid, or NULL when there is none.
    ToRegType,
}

/// The functions: names (the first is shown by `EXPLAIN`) and argument
/// counts.
const FUNCTIONS: &[(PgFn, &[&str], RangeInclusive<usize>)] = &[
    (PgFn::RegClass, &["__regclass"], 1..=1),
    (PgFn::RegType, &["__regtype"], 1..=1),
    (PgFn::RegProc, &["__regproc"], 1..=1),
    (PgFn::RegProcedure, &["__regprocedure"], 1..=1),
    (PgFn::GetFunctiondef, &["pg_get_functiondef"], 1..=1),
    (
        PgFn::FunctionArguments,
        &["pg_get_function_arguments"],
        1..=1,
    ),
    (
        PgFn::FunctionIdentity,
        &["pg_get_function_identity_arguments"],
        1..=1,
    ),
    (PgFn::FunctionResult, &["pg_get_function_result"], 1..=1),
    (PgFn::FunctionBody, &["pg_get_function_sqlbody"], 1..=1),
    (PgFn::RegNamespace, &["__regnamespace"], 1..=1),
    (PgFn::RegRole, &["__regrole"], 1..=1),
    (PgFn::GetUserById, &["pg_get_userbyid"], 1..=1),
    (
        PgFn::TableIsVisible,
        &[
            "pg_table_is_visible",
            "pg_type_is_visible",
            "pg_function_is_visible",
        ],
        1..=1,
    ),
    (PgFn::FormatType, &["format_type"], 2..=2),
    (PgFn::GetExpr, &["pg_get_expr"], 2..=3),
    (PgFn::GetIndexdef, &["pg_get_indexdef"], 1..=3),
    (PgFn::GetViewdef, &["pg_get_viewdef"], 1..=2),
    (PgFn::GetConstraintdef, &["pg_get_constraintdef"], 1..=2),
    (PgFn::PartitionAncestors, &["pg_partition_ancestors"], 1..=1),
    (
        PgFn::StatisticsObjColumns,
        &["pg_get_statisticsobjdef_columns"],
        1..=1,
    ),
    (
        PgFn::RelationIsPublishable,
        &["pg_relation_is_publishable"],
        1..=1,
    ),
    (PgFn::GetTriggerdef, &["pg_get_triggerdef"], 1..=2),
    (PgFn::EncodingToChar, &["pg_encoding_to_char"], 1..=1),
    (PgFn::ObjDescription, &["obj_description"], 1..=2),
    (PgFn::ColDescription, &["col_description"], 2..=2),
    (PgFn::ShobjDescription, &["shobj_description"], 2..=2),
    (
        PgFn::HasPrivilege,
        &[
            "has_table_privilege",
            "has_schema_privilege",
            "has_database_privilege",
            "has_column_privilege",
            "has_sequence_privilege",
            "has_function_privilege",
            "pg_has_role",
        ],
        1..=4,
    ),
    (PgFn::BackendPid, &["pg_backend_pid"], 0..=0),
    (PgFn::TriggerDepth, &["pg_trigger_depth"], 0..=0),
    (PgFn::CancelBackend, &["pg_cancel_backend"], 1..=1),
    (PgFn::TerminateBackend, &["pg_terminate_backend"], 1..=2),
    (PgFn::TypeOf, &["pg_typeof"], 1..=1),
    (PgFn::ToRegType, &["to_regtype"], 1..=1),
];

struct PgFunction {
    f: PgFn,
    arity: RangeInclusive<usize>,
}

impl ScalarFunction for PgFunction {
    fn name(&self) -> &str {
        match self.f {
            PgFn::RegClass => "regclass",
            PgFn::RegType => "regtype",
            PgFn::RegNamespace => "regnamespace",
            PgFn::RegProc => "regproc",
            PgFn::RegProcedure => "regprocedure",
            PgFn::RegRole => "regrole",
            f => FUNCTIONS.iter().find(|(g, ..)| *g == f).expect("listed").1[0],
        }
    }

    fn arity(&self) -> RangeInclusive<usize> {
        self.arity.clone()
    }

    fn resolve(&self, args: &[ArgInfo]) -> Result<Signature> {
        let n = args.len();
        let keep = |t| Ok(Signature::keep(n, Some(t)));
        match self.f {
            // regclass: text (a name) to an oid, an oid to its name.
            PgFn::RegClass
            | PgFn::RegProc
            | PgFn::RegProcedure
            | PgFn::RegType
            | PgFn::RegNamespace
            | PgFn::RegRole => keep(if args[0].ty == Some(I) { T } else { I }),
            PgFn::TableIsVisible | PgFn::RelationIsPublishable | PgFn::HasPrivilege => keep(B),
            PgFn::CancelBackend | PgFn::TerminateBackend => Ok(Signature::new(
                vec![Arg::Untyped(I); n],
                Returns::Type(Some(B)),
            )),
            PgFn::PartitionAncestors => Ok(Signature::new(
                vec![Arg::Untyped(I)],
                Returns::Type(Some(I)),
            )),
            PgFn::BackendPid | PgFn::ToRegType | PgFn::TriggerDepth => keep(I),
            PgFn::TypeOf => Ok(Signature::new(
                vec![Arg::Keep],
                Returns::Constant(Value::Text(match args[0].ty {
                    Some(DataType::BigInt) => "bigint".into(),
                    Some(t) => t.name().into(),
                    None => "unknown".into(),
                })),
            )),
            _ => keep(T),
        }
    }

    /// They take `NULL`s their own way.
    fn strict(&self) -> bool {
        false
    }

    /// They read the catalog.
    fn volatility(&self) -> Volatility {
        match self.f {
            PgFn::BackendPid | PgFn::CancelBackend | PgFn::TerminateBackend => Volatility::Volatile,
            _ => Volatility::Stable,
        }
    }

    fn call(&self, cx: &CallContext<'_>, args: &[Value]) -> Result<Value> {
        call(self.f, args, cx.txn(), cx.registry())
    }
}

/// Evaluates a `pg-compat` function.
fn call(f: PgFn, args: &[Value], txn: &dyn KvTxn, registry: &Registry) -> Result<Value> {
    let as_int = |i: usize| match args.get(i) {
        Some(Value::Int(n)) => Some(*n),
        Some(Value::Numeric(d)) => d.to_i64().ok(),
        Some(Value::Text(s)) => s.trim().parse().ok(),
        _ => None,
    };
    Ok(match f {
        PgFn::RegClass => match args.first() {
            Some(Value::Text(s)) => {
                Value::Int(regclass_oid(txn, &catalog::tables(txn)?, registry, s)?)
            }
            Some(Value::Int(oid)) => Value::Text(
                relation_by_oid(txn, &catalog::tables(txn)?, registry, *oid)?
                    .unwrap_or_else(|| oid.to_string()),
            ),
            _ => Value::Null,
        },
        PgFn::RegProc | PgFn::RegProcedure => match args.first() {
            Some(Value::Text(s)) => Value::Int(regproc_oid(txn, s, f == PgFn::RegProcedure)?),
            Some(Value::Int(0)) => Value::Text("-".into()),
            Some(Value::Int(oid)) => Value::Text(match routine_of(txn, Some(*oid))? {
                Some(r) => {
                    let whole = r.identity().replace(", ", ",");
                    let name = &whole[..whole.find('(').unwrap_or(whole.len())];
                    let plain = schemas::ident(schemas::plain(&r.name));
                    let types = &whole[name.len()..];
                    if f == PgFn::RegProcedure {
                        let short = proc_visible(txn, &r)?;
                        format!("{}{types}", if short { &plain } else { name })
                    } else if regproc_oid(txn, &plain, false).is_ok_and(|o| o == *oid) {
                        plain
                    } else {
                        name.to_string()
                    }
                }
                None => oid.to_string(),
            }),
            _ => Value::Null,
        },
        PgFn::GetFunctiondef => {
            let r = routine_of(txn, as_int(0))?;
            r.map_or(Value::Null, |r| Value::Text(function_def(&r)))
        }
        PgFn::FunctionArguments | PgFn::FunctionIdentity => {
            let r = routine_of(txn, as_int(0))?;
            r.map_or(Value::Null, |r| {
                Value::Text(arguments(&r, f == PgFn::FunctionArguments))
            })
        }
        PgFn::FunctionResult => {
            let r = routine_of(txn, as_int(0))?;
            r.and_then(|r| r.result()).map_or(Value::Null, Value::Text)
        }
        PgFn::FunctionBody => {
            let r = routine_of(txn, as_int(0))?.filter(|r| r.atomic);
            r.map_or(Value::Null, |r| Value::Text(r.body))
        }
        PgFn::RegType => match (args.first(), as_int(0)) {
            (Some(Value::Text(s)), oid) => {
                Value::Int(oid.or_else(|| type_by_name(s)).ok_or_else(|| {
                    Error::undefined_object(format!("type \"{s}\" does not exist"))
                })?)
            }
            (_, Some(oid)) => {
                Value::Text(format_type(oid, None).unwrap_or_else(|| oid.to_string()))
            }
            _ => Value::Null,
        },
        PgFn::ToRegType => match args.first() {
            Some(Value::Text(s)) => type_by_name(s).map_or(Value::Null, Value::Int),
            _ => Value::Null,
        },
        PgFn::RegNamespace => match (args.first(), as_int(0)) {
            (Some(Value::Text(s)), None) => {
                let all = namespaces(txn)?;
                let name = schemas::of_text(s)?;
                let found = all.iter().find(|n| n.name == name);
                Value::Int(found.map(|n| n.oid).ok_or_else(|| {
                    Error::invalid_schema(format!("schema \"{s}\" does not exist"))
                })?)
            }
            (Some(Value::Text(_)), Some(oid)) => Value::Int(oid),
            (_, Some(oid)) => Value::Text(
                namespaces(txn)?
                    .into_iter()
                    .find(|n| n.oid == oid)
                    .map_or_else(|| oid.to_string(), |n| schemas::ident(&n.name)),
            ),
            _ => Value::Null,
        },
        PgFn::RegRole if matches!(args.first(), Some(Value::Text(_))) => match as_int(0) {
            Some(oid) => Value::Int(oid),
            None => {
                let Some(Value::Text(s)) = args.first() else {
                    return Ok(Value::Null);
                };
                let name = schemas::of_text(s)?;
                if !catalog::roles(txn)?.iter().any(|r| r.name == name) {
                    return Err(Error::undefined_object(format!(
                        "role \"{s}\" does not exist"
                    )));
                }
                Value::Int(role_oid(&name))
            }
        },
        PgFn::RegRole | PgFn::GetUserById => match as_int(0) {
            None => Value::Null,
            Some(oid) => {
                let roles = catalog::roles(txn)?;
                Value::Text(
                    roles
                        .into_iter()
                        .map(|r| r.name)
                        .find(|n| role_oid(n) == oid)
                        .unwrap_or_else(|| ROLE.into()),
                )
            }
        },
        // Found by its name alone on the `search_path` (what is no
        // relation — a type, a function — always).
        PgFn::TableIsVisible => match as_int(0) {
            Some(oid) => {
                if let Some(f) = routine_of(txn, Some(oid))? {
                    return Ok(Value::Bool(proc_visible(txn, &f)?));
                }
                let rels = relations(txn, &catalog::tables(txn)?, registry)?;
                let path = path_oids(txn)?;
                Value::Bool(
                    rels.iter()
                        .find(|r| r.oid == oid)
                        .is_none_or(|r| visible(&rels, &path, r)),
                )
            }
            None => Value::Null,
        },
        PgFn::FormatType => match as_int(0) {
            Some(oid) => format_type(oid, as_int(1)).map_or(Value::Null, Value::Text),
            None => Value::Null,
        },
        PgFn::GetExpr => match args.first() {
            Some(Value::Text(s)) => Value::Text(s.clone()),
            _ => Value::Null,
        },
        PgFn::GetIndexdef => {
            let Some(oid) = as_int(0) else {
                return Ok(Value::Null);
            };
            let tables = catalog::tables(txn)?;
            let column = as_int(1).filter(|c| *c > 0);
            relations(txn, &tables, registry)?
                .into_iter()
                .find(|r| r.oid == oid && r.kind == "i")
                .and_then(|r| match column {
                    // pg_get_indexdef(index, n, …): the n-th key column.
                    Some(n) => r.cols.get(n as usize - 1).map(|c| c.0.clone()),
                    None => r.table.map(|(t, i)| index_def(&t, i.flatten())),
                })
                .map_or(Value::Null, Value::Text)
        }
        PgFn::GetViewdef => {
            let oid = match args.first() {
                Some(Value::Text(name)) => {
                    regclass_oid(txn, &catalog::tables(txn)?, registry, name)?
                }
                _ => match as_int(0) {
                    Some(oid) => oid,
                    None => return Ok(Value::Null),
                },
            };
            match views::all(txn)?.iter().find(|v| view_oid(v) == oid) {
                Some(v) => Value::Text(view_def(txn, v)?),
                None => Value::Null,
            }
        }
        PgFn::GetConstraintdef => {
            let Some(oid) = as_int(0) else {
                return Ok(Value::Null);
            };
            constraints(&catalog::tables(txn)?)
                .into_iter()
                .find(|c| c.oid == oid)
                .map_or(Value::Null, |c| Value::Text(c.def))
        }
        // No partitioning: a table is its own (only) ancestor.
        PgFn::PartitionAncestors => args.first().cloned().unwrap_or(Value::Null),
        PgFn::ObjDescription => {
            let class = match args.get(1) {
                Some(Value::Text(c)) => Some(c.as_str()),
                _ => None,
            };
            match as_int(0) {
                Some(oid) if class == Some("pg_proc") => routine_of(txn, Some(oid))?
                    .and_then(|f| f.comment)
                    .map_or(Value::Null, Value::Text),
                Some(oid) if class == Some("pg_trigger") => triggers::all(txn)?
                    .into_iter()
                    .find(|g| trigger_oid(Some(&g.table), &g.name) == oid)
                    .and_then(|g| g.comment)
                    .map_or(Value::Null, Value::Text),
                Some(oid) if class == Some("pg_event_trigger") => triggers::all_events(txn)?
                    .iter()
                    .find(|g| trigger_oid(None, &g.name) == oid)
                    .and_then(|g| g.comment.clone())
                    .map_or(Value::Null, Value::Text),
                Some(oid) if class.is_none_or(|c| c == "pg_class") => catalog::tables(txn)?
                    .into_iter()
                    .find(|t| rel_oid(t) == oid)
                    .map(|t| t.comment)
                    .or(views::all(txn)?
                        .into_iter()
                        .find(|v| view_oid(v) == oid)
                        .map(|v| v.comment))
                    .flatten()
                    .map_or(Value::Null, Value::Text),
                _ => Value::Null,
            }
        }
        PgFn::ColDescription => match (as_int(0), as_int(1)) {
            (Some(oid), Some(n)) if n > 0 => catalog::tables(txn)?
                .into_iter()
                .find(|t| rel_oid(t) == oid)
                .and_then(|t| {
                    t.columns
                        .get(n as usize - 1)
                        .and_then(|c| c.comment.clone())
                })
                .map_or(Value::Null, Value::Text),
            _ => Value::Null,
        },
        PgFn::StatisticsObjColumns => {
            let Some(oid) = as_int(0) else {
                return Ok(Value::Null);
            };
            catalog::tables(txn)?
                .iter()
                .find_map(|t| {
                    let i = usize::try_from(oid - rel_oid(t) - 900).ok()?;
                    let st = t.statistics.get(i)?;
                    let names: Vec<&str> = st
                        .columns
                        .iter()
                        .map(|&c| t.columns[c].name.as_str())
                        .collect();
                    Some(Value::Text(names.join(", ")))
                })
                .unwrap_or(Value::Null)
        }
        PgFn::GetTriggerdef => {
            let all = triggers::all(txn)?;
            let is = |g: &&Trigger| Some(trigger_oid(Some(&g.table), &g.name)) == as_int(0);
            match all.iter().find(is) {
                Some(g) => Value::Text(g.definition(txn, args.get(1) != Some(&Value::Bool(true)))?),
                None => Value::Null,
            }
        }
        PgFn::ShobjDescription => Value::Null,
        PgFn::TriggerDepth => Value::Int(triggers::depth() as i64),
        PgFn::RelationIsPublishable => Value::Bool(false),
        PgFn::EncodingToChar => {
            if as_int(0) == Some(6) {
                Value::Text("UTF8".into())
            } else {
                Value::Text(String::new())
            }
        }
        PgFn::HasPrivilege => Value::Bool(true),
        PgFn::BackendPid => Value::Int(
            sessions::current().map_or_else(|| i64::from(std::process::id()), |n| pid(n).into()),
        ),
        PgFn::CancelBackend | PgFn::TerminateBackend => {
            let Some(p) = as_int(0) else {
                return Ok(Value::Null);
            };
            // (The newest of that number: process ids come again after
            // 2^31 sessions.)
            let id = sessions::numbers()
                .into_iter()
                .rev()
                .find(|&n| i64::from(pid(n)) == p);
            Value::Bool(match id {
                None => false,
                Some(id) if f == PgFn::CancelBackend => sessions::cancel_statement(id, None)?,
                Some(id) => sessions::end(id)?,
            })
        }
        PgFn::TypeOf => unreachable!("a constant"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_names() {
        assert_eq!(format_type(20, None).as_deref(), Some("bigint"));
        assert_eq!(
            format_type(1043, Some(24)).as_deref(),
            Some("character varying(20)")
        );
        assert_eq!(
            format_type(1700, Some(((10 << 16) | 2) + 4)).as_deref(),
            Some("numeric(10,2)")
        );
        assert_eq!(format_type(1009, None).as_deref(), Some("text[]"));
        assert_eq!(format_type(424242, None), None);
        // Every view is registered, pg_catalog's found unqualified too.
        let mut r = Registry::builtin();
        r.add(&PgCompat).unwrap();
        for d in DEFS {
            assert!(r.view(ns_name(d.ns), d.name).is_some());
            assert_eq!(r.view(None, d.name).is_some(), d.ns == NS_CATALOG);
        }
    }
}
