// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The catalog — table definitions — and the keyspace layout.  Both live in
//! the KV store (PLAN.md principle 8), so DDL is transactional like any
//! other write.
//!
//! **Keyspace:**
//!
//! | Key | Value |
//! |-----|-------|
//! | `00 00` | the format record: [`KEYSPACE_VERSION`] and [`KEY_ENCODING_VERSION`], `u16` each |
//! | `00 01 <table name>` | the table definition |
//! | `00 02 <sequence name>` | a `u64` counter (`table_id`) |
//! | `00 03 <table id u32 BE>` | next hidden row id of a table without a primary key (past those reserved, [`next_rowids`]) |
//! | `00 04 <table id u32 BE>` | table statistics (§M13) |
//! | `00 05 <type name> 00 <ordering name>` | an ordering taught to a type (`ALTER TYPE … ADD ORDERING`): its mapping |
//! | `00 06 <symbol> 00 <left type> 00 <right type>` | an operator taught (`ALTER TYPE … ADD OPERATOR`): its function |
//! | `00 07 <from type> 00 <to type>` | a cast taught (`ALTER TYPE … ADD CAST`): its function and context |
//! | `00 08 <type name>` | the oldest encoding version a registered type's stored values may be in (`u16`) |
//! | `01 <table id u32 BE> <index id u32 BE> <key>` | table and index entries |
//!
//! Index 0 of a table is its primary index: key = the primary key columns
//! (or a hidden row id), value = the encoded row.  Secondary index `n`: key =
//! the index columns followed by the primary key, value empty — so entries
//! are unique even for duplicate index values, and the row is one more
//! lookup away.  A `UNIQUE` index checks for an existing entry with the same
//! non-NULL index columns before inserting.

use std::ops::Bound;

use nucleus_kv::{KvTxn, prefix_end};

use crate::ast::FkAction;
use crate::composites::CompositeRef;
use crate::encoding::{Reader, Writer};
use crate::error::{Error, Result};
use crate::types::{DataType, Value};

const FORMAT: &[u8] = &[0x00, 0x00];
const CATALOG: &[u8] = &[0x00, 0x01];
const SEQUENCE: &[u8] = &[0x00, 0x02];
const ROWID: &[u8] = &[0x00, 0x03];
const STATS: &[u8] = &[0x00, 0x04];
/// A table being moved to another engine: the id its keys are copied
/// under ([`moving_to`]).
const MOVING: &[u8] = &[0x00, 0x1C];
const ORDERINGS: &[u8] = &[0x00, 0x05];
const ORDERING_VERSION: u8 = 1;
const OPERATORS: &[u8] = &[0x00, 0x06];
const CASTS: &[u8] = &[0x00, 0x07];
const TYPE_VERSIONS: &[u8] = &[0x00, 0x08];

/// The oldest encoding version values of registered type `name` may be
/// stored in (`None`: no column of it was ever created).
pub fn stored_version(txn: &dyn KvTxn, name: &str) -> Result<Option<u16>> {
    txn.get(&names_key(TYPE_VERSIONS, &[name]))?
        .map(|v| Reader::new(&v).u16())
        .transpose()
}

/// Records that values of `name` may be stored in `version` and later.
pub fn put_stored_version(txn: &mut dyn KvTxn, name: &str, version: u16) -> Result<()> {
    let mut w = Writer::default();
    w.u16(version);
    txn.put(&names_key(TYPE_VERSIONS, &[name]), &w.0)?;
    Ok(())
}

/// Notes the registered types among `columns` as stored: their current
/// encoding version, unless an older one is on record.
pub fn note_stored_types(txn: &mut dyn KvTxn, columns: &[Column]) -> Result<()> {
    for c in columns {
        if let DataType::Ext(t) = c.ty
            && stored_version(&*txn, t.name())?.is_none()
        {
            put_stored_version(txn, t.name(), t.imp().encoding_version())?;
        }
    }
    Ok(())
}
const DATA: u8 = 0x01;
/// The length of [`Table::index_prefix`]: the tag, table id, index id.
pub const INDEX_PREFIX_LEN: usize = 1 + 4 + 4;
/// Version 2 added `NUMERIC(p, s)` modifiers, version 3 foreign keys,
/// version 4 registered types (tag `7F` and the type's name), version 5
/// indexes in taught orderings, version 6 `smallint` and `integer` (type
/// tags 10 and 11: before it, every integer column was `bigint`, tag 2,
/// and still reads as one) and `real` (tag 12; before, `double
/// precision`'s tag 3), `bytea` (tag 13), `time` (14) and `char(n)` (15;
/// before, `text`'s 4, and still read as text), `inet` and `cidr` (16, 17);
/// version 7 an owner, version 8 row-level security, version 9 comments
/// on the table and its columns; version 14 an index's access method,
/// operator classes and options; version 17 a row expiry and a memory
/// store's definition; version 18 the subject columns (a memory store's
/// `subject` before it); version 19 index expressions; version 20 a
/// column's type being changed online ([`Conversion`]); version 21 a
/// memory store's analyzer; version 22 the engine holding its keys
/// ([`TableEngine`]); version 24 the indexes being built online
/// ([`Table::building`], after the others in the index list); version 25
/// the dropped indexes whose entries are left to remove
/// ([`Table::dropped`]); version 26 the type changes being validated
/// ([`Table::validating`]); version 27 the values of columns added since
/// rows were stored ([`Table::missing`]); version 28 the places of
/// columns dropped that rows still store ([`Table::gone`]); version 29
/// whether it is a collection ([`Table::collection`]); version 30 the
/// identity columns; version 31 a stream's retention and the table a
/// changefeed follows ([`Table::stream`]), a table's changefeeds
/// ([`Table::changefeeds`]); version 32 a queue ([`Table::queue`]) and
/// the queue a stream holds the dead letters of ([`StreamSpec::queue`]);
/// version 33 the columns' numbers ([`Column::number`]) and the next
/// (before it, a column's number is its place, 1 first); version 34 the
/// sync rule ([`Table::sync_conflict`]) and whether a device's writes
/// are sent ([`Table::synced`]); version 35 the width of a table's
/// partitions made as rows arrive ([`Table::every`]) and its retention
/// ([`Table::retention`]); version 36 a materialized view's query
/// ([`Table::materialized`]) and the continuous ones a table's writes
/// keep current ([`Table::aggregates`]); older versions still read.
const TABLE_VERSION: u8 = 36;

/// The version a definition is written with that has a foreign key
/// deferrable or not validated, or a check not validated (since 0.5.0):
/// an older release refuses the table (and a write to one it references)
/// rather than take them for ordinary ones and store them so — and is
/// not kept from tables that have none.
const TIMED_VERSION: u8 = 37;

/// The version of the keyspace layout above (PLAN.md principle 6).
pub const KEYSPACE_VERSION: u16 = 1;
/// The version of the key encoding ([`crate::encoding`]).  Version 2: a
/// `NULL` array element sorts after the others (version 1 put it first,
/// which the law kit caught).
pub const KEY_ENCODING_VERSION: u16 = 2;

/// Checks the format record; on a database the SQL layer has not used yet,
/// writes it (unless `txn` is read-only: there is nothing to misread yet).
/// A database written in a newer format is refused rather than misread;
/// one in an older key encoding is upgraded — the keys of every table with
/// an array in a key are rewritten — by the first transaction that may
/// write.  Returns whether the record is in place and current.
pub fn check_format(txn: &mut dyn KvTxn, reg: &crate::ext::Registry) -> Result<bool> {
    let current = || {
        let mut w = Writer::default();
        w.u16(KEYSPACE_VERSION).u16(KEY_ENCODING_VERSION);
        w.0
    };
    let Some(b) = txn.get(FORMAT)? else {
        return match txn.put(FORMAT, &current()) {
            Ok(()) => Ok(true),
            Err(nucleus_kv::Error::ReadOnly) => Ok(false),
            Err(e) => Err(e.into()),
        };
    };
    let mut r = Reader::new(&b);
    let (keyspace, keys) = (r.u16()?, r.u16()?);
    if keyspace > KEYSPACE_VERSION || keys > KEY_ENCODING_VERSION {
        return Err(Error::feature(format!(
            "the database is in a newer SQL format (keyspace {keyspace}, key encoding \
             {keys}) than this build reads (keyspace {KEYSPACE_VERSION}, key encoding \
             {KEY_ENCODING_VERSION}); upgrade nucleus"
        )));
    }
    if keys < KEY_ENCODING_VERSION {
        if let Err(e) = txn.put(FORMAT, &current()) {
            return match e {
                nucleus_kv::Error::ReadOnly => Ok(false),
                e => Err(e.into()),
            };
        }
        for t in tables(&*txn)? {
            let array_key = t
                .primary_key
                .iter()
                .chain(t.indexes.iter().flat_map(|i| &i.columns))
                .any(|&c| t.columns[c].ty.element().is_some());
            if array_key {
                crate::dml::rewrite_keys(txn, reg, &t)?;
            }
        }
    }
    // Registered types: refuse values newer than this build; rewrite those
    // whose upgrade changes their keys before anything uses the keys.
    for (ty, _) in reg.types() {
        let DataType::Ext(t) = *ty else { continue };
        let Some(stored) = stored_version(&*txn, t.name())? else {
            continue;
        };
        let current = t.imp().encoding_version();
        if stored > current {
            return Err(Error::feature(format!(
                "the database stores type {} in encoding version {stored}, newer than this \
                 build's ({current}); upgrade nucleus",
                t.name()
            )));
        }
        if stored < current && t.imp().upgrade_changes_keys(stored) {
            match put_stored_version(txn, t.name(), stored) {
                Err(e) if e.code == "25006" => {
                    return Err(Error::read_only(format!(
                        "type {}'s keys change with its encoding version {current}: a writing \
                         statement (or ALTER TYPE {} UPGRADE) upgrades the database first",
                        t.name(),
                        t.name()
                    )));
                }
                Err(e) => return Err(e),
                Ok(()) => upgrade_type(txn, reg, t)?,
            }
        }
    }
    Ok(true)
}

/// Rewrites every table with a column of registered type `t` — rows in its
/// current encoding version, and their keys — and records the version.
pub fn upgrade_type(
    txn: &mut dyn KvTxn,
    reg: &crate::ext::Registry,
    t: crate::ext::TypeRef,
) -> Result<()> {
    for table in tables(&*txn)? {
        if table.columns.iter().any(|c| c.ty == DataType::Ext(t)) {
            crate::dml::rewrite_keys(txn, reg, &table)?;
        }
    }
    put_stored_version(txn, t.name(), t.imp().encoding_version())
}

/// A column.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    /// Name (lowercase unless quoted).
    pub name: String,
    /// Type.
    pub ty: DataType,
    /// The domain ([`crate::usertypes`]) it was declared of, if one: `ty`
    /// and the modifiers are its base type's, the values held to it.
    pub domain: Option<String>,
    /// Whether `NULL` is allowed.
    pub nullable: bool,
    /// The `DEFAULT` expression, as SQL text.
    pub default: Option<String>,
    /// `VARCHAR(n)`: the longest value allowed, in characters.
    pub max_len: Option<u32>,
    /// `NUMERIC(precision, scale)`.
    pub numeric: Option<(u32, u32)>,
    /// `COMMENT ON COLUMN`.
    pub comment: Option<String>,
    /// A generated column: how its value is made.
    pub generated: Option<crate::ast::Generated>,
    /// An identity column (`GENERATED … AS IDENTITY`): its values its
    /// sequence's (its default calls it).
    pub identity: Option<Identity>,
    /// Its number in the table, given when it is added and kept through
    /// renames, type changes and other columns' drops, never given again
    /// (PostgreSQL's `attnum`) — a gRPC field's number (PLAN.md §M16.6b
    /// P2).  0: not given yet — the table's next is given when it is
    /// stored ([`Table::column_numbers`]).
    pub number: u32,
}

impl Column {
    /// A column that is only a name and a type.
    pub(crate) fn plain(
        name: &str,
        ty: DataType,
        max_len: Option<u32>,
        numeric: Option<(u32, u32)>,
    ) -> Column {
        Column {
            name: name.to_string(),
            ty,
            domain: None,
            nullable: true,
            default: None,
            max_len,
            numeric,
            comment: None,
            generated: None,
            identity: None,
            number: 0,
        }
    }
}

/// An identity column's: `GENERATED ALWAYS` or `BY DEFAULT`, and the
/// sequence (owned by the column) its values come from.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    /// `ALWAYS`: a value given is `428C9`, unless `OVERRIDING SYSTEM
    /// VALUE`.
    pub always: bool,
    /// The sequence.
    pub sequence: String,
}

/// An index.
#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    /// Id within its table (≥ 1; 0 is the primary index).
    pub id: u32,
    /// Name, unique in the database.
    pub name: String,
    /// The indexed columns, by position.
    pub columns: Vec<usize>,
    /// Whether two rows may not share non-NULL index values.
    pub unique: bool,
    /// Whether it is a `UNIQUE` constraint's, not `CREATE UNIQUE INDEX`'s.
    pub constraint: bool,
    /// Per column, the taught ordering of its type the column is indexed
    /// in (`CREATE INDEX … (col USING ordering)`): its entries hold the
    /// column's mapping.  `None`: the value itself.
    pub orderings: Vec<Option<String>>,
    /// Its access method (`CREATE INDEX … USING method`, one registered:
    /// [`crate::index_method`]); `None`: the built-in B-tree.
    pub method: Option<String>,
    /// Per column, the operator class the method indexes it by (`None`:
    /// the B-tree's, or the method's default before it is defined).
    pub opclasses: Vec<Option<String>>,
    /// The method's options (`WITH (name = value, …)`), as the method
    /// defined them.
    pub options: Vec<(String, String)>,
    /// Per key part, the expression it indexes (`CREATE INDEX … ((expr))`,
    /// PLAN.md §M14.15 J4); `None`: the column's value.  An expression's
    /// part has the first column it reads in `columns`.
    pub exprs: Vec<Option<IndexExpr>>,
    /// `WHERE p`: its rows' predicate (a B-tree's alone).
    pub predicate: Option<IndexPredicate>,
}

/// An index's key part that is an expression of the row: a B-tree's,
/// immutable, its value computed on each write.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexExpr {
    /// Its SQL text, over the table's columns.
    pub sql: String,
    /// Its type: the key part's.
    pub ty: DataType,
    /// The columns it reads, by position, ascending.
    pub uses: Vec<usize>,
}

/// A partial index's predicate (`CREATE INDEX … WHERE p`, PLAN.md §M30
/// A1): the index has entries of the rows it holds for alone.
#[derive(Clone, Debug, PartialEq)]
pub struct IndexPredicate {
    /// The condition, as SQL.
    pub sql: String,
    /// The columns it reads, by position, ascending.
    pub uses: Vec<usize>,
}

/// The method a partial index is stored under: no method of that name
/// exists, so a release that does not know partial indexes (before 0.5.0)
/// passes the index over when it reads the table and refuses to write it,
/// rather than taking the index for one of every row.
const PARTIAL: &str = "partial-btree";

impl Index {
    /// A `UNIQUE` constraint's index.
    pub fn constraint(id: u32, name: String, columns: Vec<usize>) -> Self {
        Self {
            constraint: true,
            ..Self::plain(id, name, columns, true)
        }
    }

    /// Whether its name says it is a constraint's (the usual one ends in
    /// `_key`): all there was to tell by before 0.4.8 (gh #67), and what a
    /// table's record without a word on it still means.
    fn named_as_constraint(&self) -> bool {
        self.unique && !self.has_exprs() && self.name.ends_with("_key")
    }

    /// A plain index (every column by its own value).
    pub fn plain(id: u32, name: String, columns: Vec<usize>, unique: bool) -> Self {
        let orderings = vec![None; columns.len()];
        let opclasses = vec![None; columns.len()];
        let exprs = vec![None; columns.len()];
        Self {
            id,
            name,
            columns,
            unique,
            constraint: false,
            orderings,
            method: None,
            opclasses,
            options: Vec::new(),
            exprs,
            predicate: None,
        }
    }

    /// Whether something of it is SQL text to bind: an expression part or
    /// a predicate.
    pub fn has_texts(&self) -> bool {
        self.has_exprs() || self.predicate.is_some()
    }

    /// Whether some key part is an expression.
    pub fn has_exprs(&self) -> bool {
        self.exprs.iter().any(Option::is_some)
    }

    /// Whether a key part is multi-valued (PLAN.md §M15 D5): a row may
    /// have several entries, so a scan reads each row once.
    pub fn multi(&self) -> bool {
        self.exprs
            .iter()
            .flatten()
            .any(|e| crate::multikey::is_multi_sql(&e.sql))
    }

    /// Whether the index reads column `c`: a key part of it, or a column
    /// an expression part or its predicate reads.
    pub fn uses(&self, c: usize) -> bool {
        self.columns
            .iter()
            .zip(&self.exprs)
            .any(|(&k, e)| e.as_ref().map_or(k == c, |e| e.uses.contains(&c)))
            || self.predicate.as_ref().is_some_and(|p| p.uses.contains(&c))
    }

    /// The columns every key part and its predicate read, by position.
    pub fn reads(&self) -> Vec<usize> {
        let mut out = Vec::new();
        for (&k, e) in self.columns.iter().zip(&self.exprs) {
            match e {
                None => out.push(k),
                Some(e) => out.extend(&e.uses),
            }
        }
        out.extend(self.predicate.iter().flat_map(|p| &p.uses));
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Its key parts' columns where each is a column's own value — what
    /// a uniqueness of those columns follows from; `None` where some part
    /// is an expression, or the index is partial (unique among some rows
    /// only).
    pub fn key_columns(&self) -> Option<&[usize]> {
        (!self.has_texts()).then_some(self.columns.as_slice())
    }

    /// Key part `k`'s type.
    pub fn key_type(&self, t: &Table, k: usize) -> DataType {
        match &self.exprs[k] {
            Some(e) => e.ty,
            None => t.columns[self.columns[k]].ty,
        }
    }

    /// Key part `k` as SQL: the column's name, or the expression in
    /// parentheses.
    pub fn part_sql(&self, t: &Table, k: usize) -> String {
        match &self.exprs[k] {
            Some(e) => format!("({})", e.sql),
            None => t.columns[self.columns[k]].name.clone(),
        }
    }

    /// Whether some column is indexed in a taught ordering.
    pub fn mapped(&self) -> bool {
        self.orderings.iter().any(Option::is_some)
    }

    /// Whether it is a B-tree of the columns' own values: an access path
    /// for predicates on them (not a registered method's, not mapped, no
    /// expression, not partial).
    pub fn ordered(&self) -> bool {
        self.method.is_none() && !self.mapped() && !self.has_texts()
    }
}

/// A foreign key: columns of this table that must match a row of another
/// (or the same) table.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignKey {
    /// Constraint name.
    pub name: String,
    /// The referencing columns, by position.
    pub columns: Vec<usize>,
    /// The referenced table.
    pub table: String,
    /// The referenced columns (its primary key or a unique index), by
    /// position, matching `columns` one to one.
    pub ref_columns: Vec<usize>,
    /// `ON DELETE`.
    pub on_delete: FkAction,
    /// `ON UPDATE`.
    pub on_update: FkAction,
    /// Whether every row is known to hold it: not one added `NOT VALID`,
    /// until `VALIDATE CONSTRAINT` (its writes are checked all the same).
    pub validated: bool,
    /// `DEFERRABLE`: `SET CONSTRAINTS` may make its check wait for the
    /// commit ([`crate::deferred`]).
    pub deferrable: bool,
    /// `INITIALLY DEFERRED`: it waits unless that says not.
    pub deferred: bool,
}

impl ForeignKey {
    /// What its definition says after its actions.
    pub fn attributes(&self) -> String {
        let mut out = String::new();
        if self.deferrable {
            out.push_str(" DEFERRABLE");
        }
        if self.deferred {
            out.push_str(" INITIALLY DEFERRED");
        }
        if !self.validated {
            out.push_str(NOT_VALID);
        }
        out
    }
}

/// How the definition of a constraint not validated ends.
pub const NOT_VALID: &str = " NOT VALID";

/// `CREATE STATISTICS`: columns whose values `ANALYZE` counts together
/// ([`crate::stats`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Statistic {
    /// Name, unique among the database's statistics.
    pub name: String,
    /// The columns by position (two or more, at most
    /// [`crate::stats::GROUP_COLUMNS`]).
    pub columns: Vec<usize>,
}

/// A stream's retention (`CREATE STREAM … WITH (retention = …,
/// max_entries = …)`, [`crate::stream`]): its entries older than
/// `retention`, and those beyond the newest `max_entries`, are trimmed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamSpec {
    /// How long an entry is kept.
    pub retention: Option<crate::datetime::Interval>,
    /// How many entries are kept at most.
    pub max_entries: Option<u64>,
    /// A changefeed (`CREATE CHANGEFEED`, [`crate::changefeed`]): the id
    /// of the table whose changes it holds.
    pub source: Option<u32>,
    /// A queue's dead letters ([`crate::queue`]): the queue's id.
    pub queue: Option<u32>,
}

/// A task queue (`CREATE QUEUE … WITH (…)`, [`crate::queue`]).
#[derive(Clone, Debug, PartialEq)]
pub struct QueueSpec {
    /// How long a taken task is the taker's (`lease`).
    pub lease: crate::datetime::Interval,
    /// How many times a task is taken at most (`max_attempts`).
    pub max_attempts: u32,
    /// The wait before the first retry, doubled for each one after
    /// (`backoff`).
    pub backoff: crate::datetime::Interval,
    /// The longest wait before a retry (`max_backoff`).
    pub max_backoff: crate::datetime::Interval,
    /// The id of the stream its dead letters go to.
    pub dead: u32,
}

/// A changefeed of a table ([`Table::changefeeds`]): the feed's id (its
/// keys' prefix) and whether its entries hold the row before a change.
#[derive(Clone, Debug, PartialEq)]
pub struct Changefeed {
    /// The feed's table id.
    pub id: u32,
    /// `WITH (before)`.
    pub before: bool,
}

/// A table definition.
#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    /// Id, unique in the database, never reused.
    pub id: u32,
    /// Name.
    pub name: String,
    /// Columns in order.
    pub columns: Vec<Column>,
    /// The primary key columns by position; empty: a hidden row id.
    pub primary_key: Vec<usize>,
    /// The name given to it (`None`: `<table>_pkey`,
    /// [`Table::key_constraint`]).
    pub primary_key_name: Option<String>,
    /// Secondary indexes.
    pub indexes: Vec<Index>,
    /// `CHECK` constraints: (name, SQL text of the expression).
    pub checks: Vec<(String, String)>,
    /// The names of the checks added `NOT VALID` and not validated since:
    /// writes pass them, older rows may not.
    pub unchecked: Vec<String>,
    /// The id the next index gets.
    pub next_index_id: u32,
    /// Foreign keys of this table.
    pub foreign_keys: Vec<ForeignKey>,
    /// The foreign keys referencing this table: (table, constraint name).
    pub referenced_by: Vec<(String, String)>,
    /// The role that owns it (`None`: made before roles, owned by the
    /// administrators).
    pub owner: Option<String>,
    /// Row-level security is on ([`crate::policies`]).
    pub row_security: bool,
    /// … for its owner too.
    pub force_row_security: bool,
    /// `COMMENT ON TABLE`.
    pub comment: Option<String>,
    /// How its rows are stored: a registered [`crate::storage::TableStorage`]
    /// (`row` by default).
    pub storage: String,
    /// `row, column`: the columns the column copy holds (empty: all).
    pub columnar: Vec<usize>,
    /// `row, column`: which copy is being built, if one is
    /// ([`crate::column_store::CopyState`]).
    pub copy: crate::column_store::CopyState,
    /// `PARTITION BY …`: a partitioned table (its rows in its partitions).
    pub partition_by: Option<crate::partition::Spec>,
    /// `PARTITION OF parent FOR VALUES …`: a partition, of which table, its
    /// bound.
    pub partition_of: Option<(String, crate::partition::PartBound)>,
    /// A partitioned table's storage policy: its partitions whose range
    /// ended longer ago than `after` are stored as `storage`.
    pub storage_policy: Option<(String, crate::datetime::Interval)>,
    /// `CREATE STATISTICS` on it.
    pub statistics: Vec<Statistic>,
    /// A chunk table: what it holds the chunks of ([`crate::chunk_tables`]).
    pub chunks: Option<ChunkSpec>,
    /// `SET EXPIRY (column)`: rows whose value there has passed are
    /// deleted by the maintenance thread ([`crate::expiry`]).
    pub expiry: Option<usize>,
    /// A memory store ([`crate::memory`]).
    pub memory: Option<MemorySpec>,
    /// A collection (`CREATE COLLECTION`, [`crate::collection`]): a table
    /// `(_id, doc)` whose documents are given an `_id` where they have
    /// none.
    pub collection: bool,
    /// A stream (`CREATE STREAM`, [`crate::stream`]): its retention.
    pub stream: Option<StreamSpec>,
    /// The changefeeds its writes append to ([`crate::changefeed`]).
    pub changefeeds: Vec<Changefeed>,
    /// A task queue (`CREATE QUEUE`, [`crate::queue`]).
    pub queue: Option<QueueSpec>,
    /// `SET SUBJECT (column, …)`: the columns that say whose a row is —
    /// `FORGET SUBJECT` erases the rows any of them names
    /// ([`crate::forget`]).
    pub subject: Vec<usize>,
    /// `ALTER COLUMN … TYPE … CONCURRENTLY` under way ([`crate::retype`]).
    pub converting: Option<Conversion>,
    /// Indexes being built online ([`crate::online_index`]): writers keep
    /// their entries, readers and the planner do not see them.
    pub building: Vec<Index>,
    /// Ids of indexes dropped whose entries are left to remove, after the
    /// drop committed (`crate::online_index::clean_dropped`): removed in
    /// the drop's transaction they met every writer's.
    pub dropped: Vec<u32>,
    /// Definitions its writers obey already while the rows written before
    /// are checked against them (`crate::validating`).
    pub validating: Vec<Validating>,
    /// Columns added with a default whose value is one for every row:
    /// a row stored before (shorter than the table) reads it there, as
    /// if it held it — the column added without the rows rewritten
    /// ([`Table::fill_missing`]).  By the column's place in the stored
    /// row ([`Table::stored_at`]).
    pub missing: Vec<(usize, Value)>,
    /// The places in a stored row of columns dropped without the rows
    /// rewritten, ascending: rows keep a value there (`NULL` in those
    /// written since) that readers pass over — the column dropped without
    /// reading a row (issue #18; PostgreSQL's `attisdropped`).  Empty once
    /// the rows are rewritten whole ([`Table::compact`]).
    pub gone: Vec<usize>,
    /// The engine holding its keys, `WITH (engine = …)`.
    pub engine: TableEngine,
    /// Its column copy's directory keys each segment by the suffix of its
    /// last row key after the table's prefix, and holds its first so —
    /// keys that hold no table id, so they move with the table to
    /// another id (PLAN.md §M14.28 L3b).  A table made before (record
    /// version 23) holds whole row keys until a move rewrites them
    /// ([`crate::column_store::relativize`]).
    pub relative_directory: bool,
    /// The number the next column gets ([`Column::number`]), past every
    /// one given, dropped columns' too.
    pub next_column: u32,
    /// How a device's write that conflicts is resolved on this server
    /// (`ALTER TABLE … SET (sync_conflict = …)`, [`crate::sync`]):
    /// `None` the server wins, else `last_writer_wins` or `merge:f`.
    pub sync_conflict: Option<String>,
    /// On a device, a shape's table: its writes go to the outbox
    /// ([`crate::sync::device`]).
    pub synced: bool,
    /// `PARTITION BY RANGE (c) EVERY (width)`: a row no partition takes
    /// gets one made, of its bucket of `width` (an interval, or an
    /// integer) — §M17 TS4, [`crate::partition::make_missing`].
    pub every: Option<Value>,
    /// `SET RETENTION (interval)`: partitions whose range ended longer ago
    /// are dropped by the maintenance thread (§M17 TS4,
    /// [`crate::partition::apply_retention`]).
    pub retention: Option<crate::datetime::Interval>,
    /// A materialized view: the table of its query's rows (§M17 TS5,
    /// [`crate::matview`]).
    pub materialized: Option<Materialized>,
    /// The continuous materialized views of this table (a partition: of
    /// its table): each write records the buckets it changed for them
    /// (§M17 TS5).
    pub aggregates: Vec<Watched>,
}

/// A materialized view's definition ([`Table::materialized`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Materialized {
    /// Its query, as written.
    pub query: String,
    /// Kept current as its source changes, by bucket.
    pub continuous: Option<Continuous>,
}

/// A continuous materialized view: a `time_bucket` aggregate of one table.
#[derive(Clone, Debug, PartialEq)]
pub struct Continuous {
    /// The table aggregated.
    pub source: String,
    /// The view's column holding the bucket.
    pub bucket: usize,
    /// Reads answer the buckets changed since the last refresh from the
    /// source (`realtime`, the default).
    pub realtime: bool,
}

/// A continuous view as its source's writes see it ([`Table::aggregates`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Watched {
    /// The view's table id (its changed buckets are kept under it).
    pub view: u32,
    /// The source's time column.
    pub time: usize,
    /// The buckets' width.
    pub width: Value,
    /// `time_bucket`'s third argument, if given (an origin or an offset).
    pub third: Option<Value>,
}

/// The engine holding a table's keys — its rows and its indexes (PLAN.md
/// §M14.28 L3): the store's B+tree, or an LSM tree its key range is
/// routed to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TableEngine {
    /// The B+tree: reads in place, every write a page's.
    #[default]
    BTree,
    /// The LSM tree (the storage crate's `lsm`): writes appended, merged
    /// in the background — for tables written far more than read.
    Lsm,
}

impl TableEngine {
    /// Its name in `WITH (engine = …)`.
    pub fn name(self) -> &'static str {
        match self {
            TableEngine::BTree => "btree",
            TableEngine::Lsm => "lsm",
        }
    }

    /// The engine `name` names.
    pub fn named(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "btree" => Ok(TableEngine::BTree),
            "lsm" => Ok(TableEngine::Lsm),
            _ => Err(Error::invalid_parameter(format!(
                "invalid value for parameter \"engine\": \"{name}\" (btree or lsm)"
            ))),
        }
    }
}

/// A column's type being changed online (PLAN.md §M14.18 O5,
/// [`crate::retype`]).  Its converted value is kept as a hidden last
/// value of each row — the table's columns and one more — until the rows
/// are rewritten.
#[derive(Clone, Debug, PartialEq)]
pub struct Conversion {
    /// The column, by position.
    pub column: usize,
    /// Its new type and modifiers.
    pub ty: DataType,
    /// `VARCHAR(n)`.
    pub max_len: Option<u32>,
    /// `NUMERIC(p, s)`.
    pub numeric: Option<(u32, u32)>,
    /// `USING`, as SQL over the row; `None`: a cast.
    pub using: Option<String>,
    /// [`ConversionPhase::Backfill`]: the indexes on the column made again
    /// over the converted value — the hidden value's position in place of
    /// the column's — with ids of their own; they replace the old ones at
    /// the cutover.
    pub shadows: Vec<Index>,
    /// Where it is.
    pub phase: ConversionPhase,
    /// Index ids whose entries are left to remove (the old indexes after
    /// the cutover, the shadows after a failure).
    pub stale: Vec<u32>,
}

/// A definition a table's writers obey while the rows written before are
/// checked against it (`crate::validating`).
#[derive(Clone, Debug, PartialEq)]
pub enum Validating {
    /// Column `column` to take a type that keeps its values.
    Type {
        /// The column, by position.
        column: usize,
        /// Its new type.
        ty: DataType,
        /// `varchar(n)`: the longest value.
        max_len: Option<u32>,
        /// `numeric(precision, scale)`.
        numeric: Option<(u32, u32)>,
    },
    /// Column `column` to be `NOT NULL`.
    NotNull {
        /// The column, by position.
        column: usize,
    },
    /// A `CHECK` constraint to hold.
    Check {
        /// Its name.
        name: String,
        /// Its condition, as written.
        text: String,
    },
}

impl Validating {
    /// The column it is about, by position (a check: none).
    pub fn column_index(&self) -> Option<usize> {
        match self {
            Validating::Type { column, .. } | Validating::NotNull { column } => Some(*column),
            Validating::Check { .. } => None,
        }
    }

    /// What it is, in a message about table `t`.
    pub fn what(&self, t: &Table) -> String {
        let name = |c: &usize| t.columns.get(*c).map_or("?", |c| c.name.as_str());
        match self {
            Validating::Type { column, .. } => format!("the type of column \"{}\"", name(column)),
            Validating::NotNull { column } => format!("NOT NULL of column \"{}\"", name(column)),
            Validating::Check { name, .. } => format!("check constraint \"{name}\""),
        }
    }

    /// Table `t` with it holding.
    pub fn apply(&self, t: &mut Table) {
        match self {
            Validating::Type {
                column,
                ty,
                max_len,
                numeric,
            } => {
                t.columns[*column] =
                    crate::validating::retyped(&t.columns[*column], *ty, *max_len, *numeric)
            }
            Validating::NotNull { column } => t.columns[*column].nullable = false,
            Validating::Check { name, text } => t.checks.push((name.clone(), text.clone())),
        }
    }

    fn encode(&self, w: &mut Writer) {
        match self {
            Validating::Type {
                column,
                ty,
                max_len,
                numeric,
            } => {
                w.u8(0).u32(*column as u32);
                write_type(w, *ty);
                w.u32(max_len.map_or(0, |n| n + 1));
                let (p, s) = numeric.map_or((0, 0), |(p, s)| (p + 1, s));
                w.u32(p).u32(s);
            }
            Validating::NotNull { column } => {
                w.u8(1).u32(*column as u32);
            }
            Validating::Check { name, text } => {
                w.u8(2).str(name).str(text);
            }
        }
    }

    fn decode(r: &mut Reader) -> Result<Self> {
        match r.u8()? {
            0 => {
                let column = r.u32()? as usize;
                let ty = read_type(r)?;
                let max_len = match r.u32()? {
                    0 => None,
                    n => Some(n - 1),
                };
                let numeric = match (r.u32()?, r.u32()?) {
                    (0, _) => None,
                    (p, s) => Some((p - 1, s)),
                };
                Ok(Validating::Type {
                    column,
                    ty,
                    max_len,
                    numeric,
                })
            }
            1 => Ok(Validating::NotNull {
                column: r.u32()? as usize,
            }),
            2 => Ok(Validating::Check {
                name: r.str()?,
                text: r.str()?,
            }),
            _ => Err(Error::internal("unknown validation in a table record")),
        }
    }
}

/// The phases of a [`Conversion`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversionPhase {
    /// Before the cutover: writers store the converted value as the
    /// row's hidden last value (and the shadow indexes' entries); rows
    /// without one are given theirs a part at a time.  Readers ignore it.
    Backfill,
    /// After the cutover: the column has its new type; a row still
    /// holding a hidden value is read with it as the column's, until it
    /// is rewritten.
    Rewrite,
    /// Failed before the cutover: the hidden values are being removed;
    /// readers and writers ignore them.
    Abandon,
}

impl Conversion {
    /// The hidden value's position in a row of `t`.
    pub fn hidden(t: &Table) -> usize {
        t.columns.len()
    }

    fn encode(&self, w: &mut Writer) {
        w.u32(self.column as u32);
        write_type(w, self.ty);
        w.u32(self.max_len.map_or(0, |n| n + 1));
        let (p, s) = self.numeric.map_or((0, 0), |(p, s)| (p + 1, s));
        w.u32(p).u32(s);
        w.opt_str(self.using.as_deref());
        w.u32(self.shadows.len() as u32);
        for i in &self.shadows {
            w.u32(i.id)
                .str(&i.name)
                .u8(u8::from(i.unique))
                .u32(i.columns.len() as u32);
            for &c in &i.columns {
                w.u32(c as u32);
            }
            for o in &i.orderings {
                w.opt_str(o.as_deref());
            }
        }
        w.u8(match self.phase {
            ConversionPhase::Backfill => 0,
            ConversionPhase::Rewrite => 1,
            ConversionPhase::Abandon => 2,
        });
        w.u32(self.stale.len() as u32);
        for &i in &self.stale {
            w.u32(i);
        }
    }

    fn decode(r: &mut Reader) -> Result<Self> {
        let column = r.u32()? as usize;
        let ty = read_type(r)?;
        let max_len = match r.u32()? {
            0 => None,
            n => Some(n - 1),
        };
        let numeric = match (r.u32()?, r.u32()?) {
            (0, _) => None,
            (p, s) => Some((p - 1, s)),
        };
        let using = r.opt_str()?;
        let mut shadows = Vec::new();
        for _ in 0..r.u32()? {
            let id = r.u32()?;
            let name = r.str()?;
            let unique = r.u8()? == 1;
            let m = r.u32()? as usize;
            let columns = (0..m)
                .map(|_| r.u32().map(|c| c as usize))
                .collect::<Result<_>>()?;
            let mut ix = Index::plain(id, name, columns, unique);
            ix.orderings = (0..m).map(|_| r.opt_str()).collect::<Result<_>>()?;
            shadows.push(ix);
        }
        let phase = match r.u8()? {
            0 => ConversionPhase::Backfill,
            1 => ConversionPhase::Rewrite,
            2 => ConversionPhase::Abandon,
            _ => return Err(Error::internal("an unknown conversion phase")),
        };
        let stale = (0..r.u32()?).map(|_| r.u32()).collect::<Result<_>>()?;
        Ok(Self {
            column,
            ty,
            max_len,
            numeric,
            using,
            shadows,
            phase,
            stale,
        })
    }
}

/// What makes a table a memory store (PLAN.md §M14.24 R1).
#[derive(Clone, Debug, PartialEq)]
pub struct MemorySpec {
    /// The model its embedding column uses.
    pub model: String,
    /// `REMEMBER` merges a memory into one of the same subject whose
    /// cosine similarity is at least this.
    pub merge: f64,
    /// The analyzer `recall` ranks its texts by where no text index keeps
    /// it (a sealed store, PLAN.md §M14.30 K4c).
    pub analyzer: Option<String>,
}

/// What a chunk table holds (PLAN.md §M14.22 E7): the chunks of the texts
/// of a column of the table its foreign key `fk` references.
#[derive(Clone, Debug, PartialEq)]
pub struct ChunkSpec {
    /// Its foreign key to the documents' table (by name).
    pub fk: String,
    /// The documents' text column, by position.
    pub column: usize,
    /// `sentences`, `tokens` or `markdown`.
    pub by: String,
    /// The most a chunk holds.
    pub size: u32,
    /// What a chunk repeats of the one before.
    pub overlap: u32,
    /// The model whose tokens sizes are counted in (else words).
    pub model: Option<String>,
}

/// Columns that are only names and types (a view's).
pub(crate) fn plain_columns(columns: &[(String, DataType)]) -> Vec<Column> {
    (columns.iter())
        .map(|(n, t)| Column::plain(n, *t, None, None))
        .collect()
}

impl Table {
    /// A table that is only a name and columns: what is not stored takes
    /// its shape (a view written through its triggers).
    pub(crate) fn shape(name: &str, columns: Vec<Column>) -> Table {
        Table {
            id: 0,
            name: name.to_string(),
            columns,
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
            storage: crate::storage::ROW.into(),
            columnar: Vec::new(),
            copy: Default::default(),
            partition_by: None,
            partition_of: None,
            storage_policy: None,
            statistics: Vec::new(),
            chunks: None,
            expiry: None,
            memory: None,
            collection: false,
            stream: None,
            changefeeds: Vec::new(),
            queue: None,
            subject: Vec::new(),
            converting: None,
            building: Vec::new(),
            dropped: Vec::new(),
            validating: Vec::new(),
            missing: Vec::new(),
            gone: Vec::new(),
            engine: TableEngine::default(),
            relative_directory: true,
            next_column: 0,
            sync_conflict: None,
            synced: false,
            every: None,
            retention: None,
            materialized: None,
            aggregates: Vec::new(),
        }
    }

    /// The position of column `name`.
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// The key prefix of index `index_id` (0 = primary): of
    /// [`INDEX_PREFIX_LEN`] bytes.
    pub fn index_prefix(&self, index_id: u32) -> Vec<u8> {
        let mut k = Vec::with_capacity(INDEX_PREFIX_LEN);
        self.push_index_prefix(&mut k, index_id);
        k
    }

    /// [`index_prefix`](Self::index_prefix) appended to `out`.
    pub fn push_index_prefix(&self, out: &mut Vec<u8>, index_id: u32) {
        push_index_prefix_of(out, self.id, index_id);
    }
}

/// [`Table::index_prefix`] of the table with id `id`.
pub fn index_prefix_of(id: u32, index_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(INDEX_PREFIX_LEN);
    push_index_prefix_of(&mut k, id, index_id);
    k
}

fn push_index_prefix_of(out: &mut Vec<u8>, id: u32, index_id: u32) {
    out.push(DATA);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&index_id.to_be_bytes());
}

impl Table {
    /// The end of index `index_id`'s keys (past every key with its prefix):
    /// the next index's prefix, the prefixes being of one length.
    pub fn index_end(&self, index_id: u32) -> [u8; INDEX_PREFIX_LEN] {
        let next = index_id.checked_add(1).expect("an index id below u32::MAX");
        let mut k = [0; INDEX_PREFIX_LEN];
        k[0] = DATA;
        k[1..5].copy_from_slice(&self.id.to_be_bytes());
        k[5..].copy_from_slice(&next.to_be_bytes());
        k
    }

    /// The prefix of every key of the table.
    pub fn data_prefix(&self) -> Vec<u8> {
        data_prefix_of(self.id)
    }

    /// The table as its writers keep it: the indexes being built online
    /// ([`Table::building`]) among its indexes, after the others.
    pub fn with_building(&self) -> Table {
        let mut t = self.clone();
        let building = std::mem::take(&mut t.building);
        t.indexes.extend(building);
        t
    }

    /// Gives a row stored with `stored` values (decoded to the table's
    /// width, the columns past them `NULL`) the values of the columns
    /// added since ([`Table::missing`]); those `wanted` marks, if given.
    pub fn fill_missing(&self, stored: usize, row: &mut [Value], wanted: Option<&[bool]>) {
        for (c, v) in &self.missing {
            if *c >= stored
                && *c < row.len()
                && wanted.is_none_or(|w| w.get(*c).copied().unwrap_or(false))
            {
                row[*c] = v.clone();
            }
        }
    }

    /// The values a row stored now holds: its columns and the places of
    /// those dropped ([`Table::gone`]).
    pub fn stored_width(&self) -> usize {
        self.columns.len() + self.gone.len()
    }

    /// The place in a stored row of column `c`: past the places of the
    /// columns dropped before it ([`Table::gone`]).
    pub fn stored_at(&self, c: usize) -> usize {
        let mut at = c;
        for &g in &self.gone {
            if g <= at {
                at += 1;
            } else {
                break;
            }
        }
        at
    }

    /// `row` as stored: `NULL` in the places of the columns dropped
    /// ([`Table::gone`]).  Values past the table's columns (a type
    /// change's hidden one) stay after them.
    pub fn to_stored<'a>(&self, row: &'a [Value]) -> std::borrow::Cow<'a, [Value]> {
        if self.gone.is_empty() {
            return std::borrow::Cow::Borrowed(row);
        }
        let mut out = Vec::with_capacity(row.len() + self.gone.len());
        let mut gone = self.gone.iter().peekable();
        for v in row {
            while gone.next_if(|&&g| g == out.len()).is_some() {
                out.push(Value::Null);
            }
            out.push(v.clone());
        }
        while gone.next_if(|&&g| g == out.len()).is_some() {
            out.push(Value::Null);
        }
        std::borrow::Cow::Owned(out)
    }

    /// A stored row (decoded to [`Table::stored_width`]) as the table's
    /// columns: the places of those dropped taken out.
    pub fn from_stored(&self, mut row: Vec<Value>) -> Vec<Value> {
        for &g in self.gone.iter().rev() {
            if g < row.len() {
                row.remove(g);
            }
        }
        row
    }

    /// `wanted` (by column) as places in a stored row.
    pub fn stored_wanted(&self, wanted: &[bool]) -> Vec<bool> {
        let mut out = vec![false; self.stored_width().max(wanted.len() + self.gone.len())];
        for (c, &w) in wanted.iter().enumerate() {
            if w {
                out[self.stored_at(c)] = true;
            }
        }
        out
    }

    /// Forgets the places of columns dropped and the values of columns
    /// added: for a table whose rows are all written again, whole.
    pub fn compact(&mut self) {
        self.gone.clear();
        self.missing.clear();
    }

    /// The value a row stored with `stored` values reads for column `c`,
    /// when it holds none: added since with a value ([`Table::missing`]),
    /// else `NULL`.
    pub fn missing_value(&self, stored: usize, c: usize) -> Value {
        if c < stored {
            return Value::Null;
        }
        self.missing
            .iter()
            .find(|(m, _)| *m == c)
            .map_or(Value::Null, |(_, v)| v.clone())
    }

    /// The ids its keys may be under besides the rows': its indexes', those
    /// being built online, and those dropped whose entries are left.
    pub fn index_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.indexes
            .iter()
            .chain(&self.building)
            .map(|i| i.id)
            .chain(self.dropped.iter().copied())
            // A continuous view's changed buckets (§M17 TS5).
            .chain(
                self.materialized
                    .as_ref()
                    .and_then(|m| m.continuous.as_ref())
                    .into_iter()
                    .flat_map(|_| [crate::matview::CHANGED_INDEX, crate::matview::CHANGED_HEAD]),
            )
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        // A foreign key deferrable or not validated, a check not
        // validated: a definition an older release refuses, since it would
        // take them for ordinary ones and store them so.
        let unchecked: Vec<&String> = (self.unchecked.iter())
            .filter(|n| self.checks.iter().any(|c| c.0 == **n))
            .collect();
        let timed = !unchecked.is_empty()
            || (self.foreign_keys.iter()).any(|f| f.deferrable || !f.validated);
        w.u8(if timed { TIMED_VERSION } else { TABLE_VERSION })
            .u32(self.id)
            .str(&self.name)
            .u32(self.columns.len() as u32);
        for c in &self.columns {
            w.str(&c.name);
            if let Some(d) = &c.domain {
                w.u8(DOMAIN_TAG).str(d);
            }
            write_type(&mut w, c.ty);
            w.u8(u8::from(c.nullable))
                .opt_str(c.default.as_deref())
                .u32(c.max_len.map_or(0, |n| n + 1));
            let (p, s) = c.numeric.map_or((0, 0), |(p, s)| (p + 1, s));
            w.u32(p).u32(s);
        }
        w.u32(self.primary_key.len() as u32);
        for &p in &self.primary_key {
            w.u32(p as u32);
        }
        // The indexes being built after the others (their number last).
        let all: Vec<&Index> = self.indexes.iter().chain(&self.building).collect();
        w.u32(all.len() as u32);
        for i in &all {
            w.u32(i.id)
                .str(&i.name)
                .u8(u8::from(i.unique))
                .u32(i.columns.len() as u32);
            for &c in &i.columns {
                w.u32(c as u32);
            }
            for o in &i.orderings {
                w.opt_str(o.as_deref());
            }
            w.opt_str(match &i.predicate {
                Some(_) => Some(PARTIAL),
                None => i.method.as_deref(),
            });
            for o in &i.opclasses {
                w.opt_str(o.as_deref());
            }
            w.u32(i.options.len() as u32);
            for (k, v) in &i.options {
                w.str(k).str(v);
            }
        }
        w.u32(self.checks.len() as u32);
        for (name, expr) in &self.checks {
            w.str(name).str(expr);
        }
        w.u32(self.next_index_id);
        w.u32(self.foreign_keys.len() as u32);
        for fk in &self.foreign_keys {
            w.str(&fk.name).u32(fk.columns.len() as u32);
            for &c in &fk.columns {
                w.u32(c as u32);
            }
            w.str(&fk.table).u32(fk.ref_columns.len() as u32);
            for &c in &fk.ref_columns {
                w.u32(c as u32);
            }
            w.u8(action_tag(fk.on_delete)).u8(action_tag(fk.on_update));
        }
        w.u32(self.referenced_by.len() as u32);
        for (t, c) in &self.referenced_by {
            w.str(t).str(c);
        }
        w.opt_str(self.owner.as_deref());
        w.u8(u8::from(self.row_security) | u8::from(self.force_row_security) << 1);
        w.opt_str(self.comment.as_deref());
        for c in &self.columns {
            w.opt_str(c.comment.as_deref());
        }
        w.str(&self.storage);
        w.u32(self.columnar.len() as u32);
        for &c in &self.columnar {
            w.u32(c as u32);
        }
        w.u8(self.copy.tag());
        match &self.partition_by {
            None => {
                w.u8(0);
            }
            Some(spec) => {
                w.u8(1);
                spec.encode(&mut w);
            }
        }
        match &self.partition_of {
            None => {
                w.u8(0);
            }
            Some((parent, bound)) => {
                w.u8(1).str(parent);
                bound.encode(&mut w);
            }
        }
        match &self.storage_policy {
            None => {
                w.u8(0);
            }
            Some((storage, after)) => {
                w.u8(1).str(storage).value(&Value::Interval(*after));
            }
        }
        w.u32(self.statistics.len() as u32);
        for st in &self.statistics {
            w.str(&st.name).u32(st.columns.len() as u32);
            for &c in &st.columns {
                w.u32(c as u32);
            }
        }
        for c in &self.columns {
            match &c.generated {
                None => {
                    w.u8(0);
                }
                Some(crate::ast::Generated::Stored(e)) => {
                    w.u8(1).str(e);
                }
                Some(crate::ast::Generated::Embedding {
                    source,
                    model,
                    version,
                    next,
                }) => {
                    w.u8(2)
                        .str(source)
                        .str(model)
                        .u32(*version)
                        .opt_str(next.as_deref());
                }
            }
        }
        match &self.chunks {
            None => {
                w.u8(0);
            }
            Some(c) => {
                w.u8(1)
                    .str(&c.fk)
                    .u32(c.column as u32)
                    .str(&c.by)
                    .u32(c.size)
                    .u32(c.overlap)
                    .opt_str(c.model.as_deref());
            }
        }
        match self.expiry {
            None => w.u8(0),
            Some(c) => w.u8(1).u32(c as u32),
        };
        match &self.memory {
            None => {
                w.u8(0);
            }
            Some(m) => {
                w.u8(1)
                    .str(&m.model)
                    .u64(m.merge.to_bits())
                    .opt_str(m.analyzer.as_deref());
            }
        }
        w.u32(self.subject.len() as u32);
        for &c in &self.subject {
            w.u32(c as u32);
        }
        for i in &all {
            for e in &i.exprs {
                match e {
                    None => {
                        w.u8(0);
                    }
                    Some(e) => {
                        w.u8(1).str(&e.sql);
                        write_type(&mut w, e.ty);
                        w.u32(e.uses.len() as u32);
                        for &c in &e.uses {
                            w.u32(c as u32);
                        }
                    }
                }
            }
        }
        match &self.converting {
            None => {
                w.u8(0);
            }
            Some(c) => {
                w.u8(1);
                c.encode(&mut w);
            }
        }
        w.u8(match self.engine {
            TableEngine::BTree => 0,
            TableEngine::Lsm => 1,
        });
        w.u8(u8::from(self.relative_directory));
        w.u32(self.building.len() as u32);
        w.u32(self.dropped.len() as u32);
        for &id in &self.dropped {
            w.u32(id);
        }
        w.u32(self.validating.len() as u32);
        for v in &self.validating {
            v.encode(&mut w);
        }
        w.u32(self.missing.len() as u32);
        for (c, v) in &self.missing {
            w.u32(*c as u32).value(v);
        }
        w.u32(self.gone.len() as u32);
        for &g in &self.gone {
            w.u32(g as u32);
        }
        w.u8(u8::from(self.collection));
        for c in &self.columns {
            match &c.identity {
                None => {
                    w.u8(0);
                }
                Some(i) => {
                    w.u8(if i.always { 1 } else { 2 }).str(&i.sequence);
                }
            }
        }
        match &self.stream {
            None => {
                w.u8(0);
            }
            Some(s) => {
                w.u8(1);
                match s.retention {
                    None => w.u8(0),
                    Some(i) => w.u8(1).value(&Value::Interval(i)),
                };
                match s.max_entries {
                    None => w.u8(0),
                    Some(n) => w.u8(1).u64(n),
                };
                match s.source {
                    None => w.u8(0),
                    Some(id) => w.u8(1).u32(id),
                };
                match s.queue {
                    None => w.u8(0),
                    Some(id) => w.u8(1).u32(id),
                };
            }
        }
        w.u32(self.changefeeds.len() as u32);
        for f in &self.changefeeds {
            w.u32(f.id).u8(u8::from(f.before));
        }
        match &self.queue {
            None => {
                w.u8(0);
            }
            Some(q) => {
                w.u8(1)
                    .value(&Value::Interval(q.lease))
                    .u32(q.max_attempts)
                    .value(&Value::Interval(q.backoff))
                    .value(&Value::Interval(q.max_backoff))
                    .u32(q.dead);
            }
        }
        let numbers = self.column_numbers();
        w.u32(self.next_column_number(&numbers));
        for n in numbers {
            w.u32(n);
        }
        match &self.sync_conflict {
            None => w.u8(0),
            Some(rule) => w.u8(1).str(rule),
        };
        w.u8(u8::from(self.synced));
        match &self.every {
            None => w.u8(0),
            Some(v) => w.u8(1).value(v),
        };
        match &self.retention {
            None => w.u8(0),
            Some(i) => w.u8(1).value(&Value::Interval(*i)),
        };
        match &self.materialized {
            None => {
                w.u8(0);
            }
            Some(m) => {
                w.u8(1).str(&m.query);
                match &m.continuous {
                    None => {
                        w.u8(0);
                    }
                    Some(c) => {
                        w.u8(1)
                            .str(&c.source)
                            .u32(c.bucket as u32)
                            .u8(u8::from(c.realtime));
                    }
                }
            }
        }
        w.u32(self.aggregates.len() as u32);
        for a in &self.aggregates {
            w.u32(a.view).u32(a.time as u32).value(&a.width);
            match &a.third {
                None => w.u8(0),
                Some(v) => w.u8(1).value(v),
            };
        }
        // What follows version 36, only where there is any: a release that
        // does not know it reads up to here and passes over the rest (it
        // is lost if that release writes the definition again).  A version
        // after 36 has it always.
        let otherwise: Vec<u32> = all
            .iter()
            .filter(|i| i.constraint != i.named_as_constraint())
            .map(|i| i.id)
            .collect();
        let partial: Vec<(u32, &IndexPredicate)> = all
            .iter()
            .filter_map(|i| Some((i.id, i.predicate.as_ref()?)))
            .collect();
        if timed || self.primary_key_name.is_some() || !otherwise.is_empty() || !partial.is_empty()
        {
            w.opt_str(self.primary_key_name.as_deref());
            // The unique indexes whose names do not tell whether they are
            // constraints'.
            w.u32(otherwise.len() as u32);
            for id in otherwise {
                w.u32(id);
            }
            // The partial indexes' predicates (since 0.5.0).
            if timed || !partial.is_empty() {
                w.u32(partial.len() as u32);
                for (id, p) in partial {
                    w.u32(id).str(&p.sql).u32(p.uses.len() as u32);
                    for &c in &p.uses {
                        w.u32(c as u32);
                    }
                }
            }
        }
        if timed {
            for fk in &self.foreign_keys {
                w.u8(u8::from(!fk.validated)
                    | u8::from(fk.deferrable) << 1
                    | u8::from(fk.deferred) << 2);
            }
            w.u32(unchecked.len() as u32);
            for n in unchecked {
                w.str(n);
            }
        }
        w.0
    }

    /// Its primary key's name, as a constraint and as an index.
    pub fn key_constraint(&self) -> String {
        self.primary_key_name
            .clone()
            .unwrap_or_else(|| format!("{}_pkey", self.name))
    }

    /// Whether it has a primary key, named `name`.
    pub fn is_key_constraint(&self, name: &str) -> bool {
        // (The name of its index, so in the table's schema.)
        !self.primary_key.is_empty() && self.key_constraint() == name
    }

    fn decode(b: &[u8]) -> Result<Self> {
        let mut r = Reader::new(b);
        let version = r.u8()?;
        if !(1..=TIMED_VERSION).contains(&version) {
            return Err(Error::internal("unknown table definition version"));
        }
        let id = r.u32()?;
        let name = r.str()?;
        let n = r.u32()? as usize;
        let mut columns = Vec::with_capacity(n);
        for _ in 0..n {
            let name = r.str()?;
            let domain = match r.peek() {
                Some(DOMAIN_TAG) => {
                    r.u8()?;
                    Some(r.str()?)
                }
                _ => None,
            };
            let ty = read_type(&mut r)?;
            let nullable = r.u8()? == 1;
            let default = r.opt_str()?;
            let max_len = match r.u32()? {
                0 => None,
                n => Some(n - 1),
            };
            let numeric = if version >= 2 {
                match (r.u32()?, r.u32()?) {
                    (0, _) => None,
                    (p, s) => Some((p - 1, s)),
                }
            } else {
                None
            };
            columns.push(Column {
                name,
                ty,
                domain,
                nullable,
                default,
                max_len,
                numeric,
                comment: None,
                generated: None,
                identity: None,
                number: 0,
            });
        }
        let n = r.u32()? as usize;
        let primary_key = (0..n)
            .map(|_| r.u32().map(|p| p as usize))
            .collect::<Result<_>>()?;
        let n = r.u32()? as usize;
        let mut indexes = Vec::with_capacity(n);
        for _ in 0..n {
            let id = r.u32()?;
            let name = r.str()?;
            let unique = r.u8()? == 1;
            let m = r.u32()? as usize;
            let columns = (0..m)
                .map(|_| r.u32().map(|c| c as usize))
                .collect::<Result<_>>()?;
            let orderings = if version >= 5 {
                (0..m).map(|_| r.opt_str()).collect::<Result<_>>()?
            } else {
                vec![None; m]
            };
            let (method, opclasses, options) = if version >= 14 {
                let method = r.opt_str()?;
                let opclasses = (0..m).map(|_| r.opt_str()).collect::<Result<_>>()?;
                let options = (0..r.u32()?)
                    .map(|_| Ok((r.str()?, r.str()?)))
                    .collect::<Result<_>>()?;
                (method, opclasses, options)
            } else {
                (None, vec![None; m], Vec::new())
            };
            indexes.push(Index {
                id,
                name,
                columns,
                unique,
                constraint: false, // told at the end
                orderings,
                method,
                opclasses,
                options,
                exprs: vec![None; m],
                predicate: None, // told at the end
            });
        }
        let n = r.u32()? as usize;
        let checks = (0..n)
            .map(|_| Ok((r.str()?, r.str()?)))
            .collect::<Result<_>>()?;
        let next_index_id = r.u32()?;
        let (mut foreign_keys, mut referenced_by) = (Vec::new(), Vec::new());
        if version >= 3 {
            let positions = |r: &mut Reader| -> Result<Vec<usize>> {
                let n = r.u32()? as usize;
                (0..n).map(|_| r.u32().map(|c| c as usize)).collect()
            };
            for _ in 0..r.u32()? {
                let name = r.str()?;
                let columns = positions(&mut r)?;
                let table = r.str()?;
                let ref_columns = positions(&mut r)?;
                foreign_keys.push(ForeignKey {
                    name,
                    columns,
                    table,
                    ref_columns,
                    on_delete: action_of_tag(r.u8()?)?,
                    on_update: action_of_tag(r.u8()?)?,
                    validated: true, // told at the end
                    deferrable: false,
                    deferred: false,
                });
            }
            for _ in 0..r.u32()? {
                referenced_by.push((r.str()?, r.str()?));
            }
        }
        let owner = if version >= 7 { r.opt_str()? } else { None };
        let rls = if version >= 8 { r.u8()? } else { 0 };
        let mut comment = None;
        if version >= 9 {
            comment = r.opt_str()?;
            for c in &mut columns {
                c.comment = r.opt_str()?;
            }
        }
        let storage = if version >= 10 {
            r.str()?
        } else {
            crate::storage::ROW.to_string()
        };
        let (mut columnar, mut copy) = (Vec::new(), crate::column_store::CopyState::Ready);
        if version >= 11 {
            for _ in 0..r.u32()? {
                columnar.push(r.u32()? as usize);
            }
            copy = crate::column_store::CopyState::of_tag(r.u8()?)?;
        }
        let (mut partition_by, mut partition_of, mut storage_policy) = (None, None, None);
        if version >= 12 {
            if r.u8()? == 1 {
                partition_by = Some(crate::partition::Spec::decode(&mut r)?);
            }
            if r.u8()? == 1 {
                let parent = r.str()?;
                partition_of = Some((parent, crate::partition::PartBound::decode(&mut r)?));
            }
            if r.u8()? == 1 {
                let storage = r.str()?;
                let Value::Interval(after) = r.value()? else {
                    return Err(Error::internal("a storage policy without its interval"));
                };
                storage_policy = Some((storage, after));
            }
        }
        let mut statistics = Vec::new();
        if version >= 13 {
            for _ in 0..r.u32()? {
                let name = r.str()?;
                let columns = (0..r.u32()?)
                    .map(|_| r.u32().map(|c| c as usize))
                    .collect::<Result<_>>()?;
                statistics.push(Statistic { name, columns });
            }
        }
        if version >= 15 {
            for c in &mut columns {
                c.generated = match r.u8()? {
                    0 => None,
                    1 => Some(crate::ast::Generated::Stored(r.str()?)),
                    2 => Some(crate::ast::Generated::Embedding {
                        source: r.str()?,
                        model: r.str()?,
                        version: r.u32()?,
                        next: r.opt_str()?,
                    }),
                    _ => return Err(Error::internal("unknown kind of generated column")),
                };
            }
        }
        let chunks = if version >= 16 && r.u8()? == 1 {
            Some(ChunkSpec {
                fk: r.str()?,
                column: r.u32()? as usize,
                by: r.str()?,
                size: r.u32()?,
                overlap: r.u32()?,
                model: r.opt_str()?,
            })
        } else {
            None
        };
        let expiry = if version >= 17 && r.u8()? == 1 {
            Some(r.u32()? as usize)
        } else {
            None
        };
        let memory = if version >= 17 && r.u8()? == 1 {
            Some(MemorySpec {
                model: r.str()?,
                merge: f64::from_bits(r.u64()?),
                analyzer: if version >= 21 { r.opt_str()? } else { None },
            })
        } else {
            None
        };
        let subject = if version >= 18 {
            let n = r.u32()? as usize;
            (0..n)
                .map(|_| Ok(r.u32()? as usize))
                .collect::<Result<Vec<_>>>()?
        } else if memory.is_some() {
            // A memory store made before subjects were marked.
            columns
                .iter()
                .position(|c| c.name == "subject")
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        if version >= 19 {
            for ix in &mut indexes {
                for e in &mut ix.exprs {
                    if r.u8()? == 1 {
                        let sql = r.str()?;
                        let ty = read_type(&mut r)?;
                        let uses = (0..r.u32()?)
                            .map(|_| r.u32().map(|c| c as usize))
                            .collect::<Result<_>>()?;
                        *e = Some(IndexExpr { sql, ty, uses });
                    }
                }
            }
        }
        let converting = if version >= 20 && r.u8()? == 1 {
            Some(Conversion::decode(&mut r)?)
        } else {
            None
        };
        let engine = if version >= 22 {
            match r.u8()? {
                0 => TableEngine::BTree,
                1 => TableEngine::Lsm,
                _ => return Err(Error::internal("unknown table engine")),
            }
        } else {
            TableEngine::BTree
        };
        let relative_directory = version >= 23 && r.u8()? != 0;
        let building_n = if version >= 24 { r.u32()? as usize } else { 0 };
        let dropped = if version >= 25 {
            (0..r.u32()?).map(|_| r.u32()).collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        let validating = if version >= 26 {
            (0..r.u32()?)
                .map(|_| Validating::decode(&mut r))
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        let missing = if version >= 27 {
            (0..r.u32()?)
                .map(|_| {
                    let c = r.u32()? as usize;
                    Ok((c, r.value()?))
                })
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        let gone = if version >= 28 {
            (0..r.u32()?)
                .map(|_| Ok(r.u32()? as usize))
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        let collection = version >= 29 && r.u8()? != 0;
        if version >= 30 {
            for c in &mut columns {
                c.identity = match r.u8()? {
                    0 => None,
                    k @ (1 | 2) => Some(Identity {
                        always: k == 1,
                        sequence: r.str()?,
                    }),
                    _ => return Err(Error::internal("unknown kind of identity column")),
                };
            }
        }
        let stream = if version >= 31 && r.u8()? == 1 {
            let retention = match r.u8()? {
                0 => None,
                _ => match r.value()? {
                    Value::Interval(i) => Some(i),
                    _ => return Err(Error::internal("a stream's retention is no interval")),
                },
            };
            let max_entries = match r.u8()? {
                0 => None,
                _ => Some(r.u64()?),
            };
            let source = match r.u8()? {
                0 => None,
                _ => Some(r.u32()?),
            };
            let queue = if version >= 32 && r.u8()? == 1 {
                Some(r.u32()?)
            } else {
                None
            };
            Some(StreamSpec {
                retention,
                max_entries,
                source,
                queue,
            })
        } else {
            None
        };
        let changefeeds = if version >= 31 {
            let n = r.u32()?;
            let mut out = Vec::new();
            for _ in 0..n {
                out.push(Changefeed {
                    id: r.u32()?,
                    before: r.u8()? == 1,
                });
            }
            out
        } else {
            Vec::new()
        };
        let queue = if version >= 32 && r.u8()? == 1 {
            let interval = |r: &mut Reader| match r.value()? {
                Value::Interval(i) => Ok(i),
                _ => Err(Error::internal("a queue's setting is no interval")),
            };
            let lease = interval(&mut r)?;
            let max_attempts = r.u32()?;
            let backoff = interval(&mut r)?;
            let max_backoff = interval(&mut r)?;
            Some(QueueSpec {
                lease,
                max_attempts,
                backoff,
                max_backoff,
                dead: r.u32()?,
            })
        } else {
            None
        };
        let (next_column, numbers): (u32, Vec<u32>) = if version >= 33 {
            let next = r.u32()?;
            let numbers = (0..columns.len()).map(|_| r.u32()).collect::<Result<_>>()?;
            (next, numbers)
        } else {
            let n = columns.len() as u32;
            (n + 1, (1..=n).collect())
        };
        for (c, n) in columns.iter_mut().zip(numbers) {
            c.number = n;
        }
        let (sync_conflict, synced) = if version >= 34 {
            let rule = if r.u8()? == 1 { Some(r.str()?) } else { None };
            (rule, r.u8()? == 1)
        } else {
            (None, false)
        };
        let (mut every, mut retention) = (None, None);
        if version >= 35 {
            if r.u8()? == 1 {
                every = Some(r.value()?);
            }
            if r.u8()? == 1 {
                let Value::Interval(i) = r.value()? else {
                    return Err(Error::internal("a retention without its interval"));
                };
                retention = Some(i);
            }
        }
        let (mut materialized, mut aggregates) = (None, Vec::new());
        if version >= 36 {
            if r.u8()? == 1 {
                let query = r.str()?;
                let continuous = if r.u8()? == 1 {
                    Some(Continuous {
                        source: r.str()?,
                        bucket: r.u32()? as usize,
                        realtime: r.u8()? == 1,
                    })
                } else {
                    None
                };
                materialized = Some(Materialized { query, continuous });
            }
            for _ in 0..r.u32()? {
                let view = r.u32()?;
                let time = r.u32()? as usize;
                let width = r.value()?;
                let third = if r.u8()? == 1 { Some(r.value()?) } else { None };
                aggregates.push(Watched {
                    view,
                    time,
                    width,
                    third,
                });
            }
        }
        let (primary_key_name, otherwise) = if version < 36 || r.is_empty() {
            (None, Vec::new())
        } else {
            let name = r.opt_str()?;
            let ids = (0..r.u32()?).map(|_| r.u32()).collect::<Result<_>>()?;
            (name, ids)
        };
        if version >= 36 && !r.is_empty() {
            for _ in 0..r.u32()? {
                let id = r.u32()?;
                let sql = r.str()?;
                let uses = (0..r.u32()?)
                    .map(|_| r.u32().map(|c| c as usize))
                    .collect::<Result<_>>()?;
                if let Some(i) = indexes.iter_mut().find(|i| i.id == id) {
                    i.method = None;
                    i.predicate = Some(IndexPredicate { sql, uses });
                }
            }
        }
        let mut unchecked = Vec::new();
        if version >= TIMED_VERSION {
            for fk in &mut foreign_keys {
                let f = r.u8()?;
                fk.validated = f & 1 == 0;
                fk.deferrable = f & 2 != 0;
                fk.deferred = f & 4 != 0;
            }
            unchecked = (0..r.u32()?).map(|_| r.str()).collect::<Result<_>>()?;
        }
        for i in &mut indexes {
            i.constraint = i.named_as_constraint() != otherwise.contains(&i.id);
        }
        let building = if version >= 24 {
            let n = building_n;
            if n > indexes.len() {
                return Err(Error::internal("more indexes being built than indexes"));
            }
            indexes.split_off(indexes.len() - n)
        } else {
            Vec::new()
        };
        Ok(Self {
            id,
            name,
            columns,
            primary_key,
            primary_key_name,
            indexes,
            checks,
            unchecked,
            next_index_id,
            foreign_keys,
            referenced_by,
            owner,
            row_security: rls & 1 != 0,
            force_row_security: rls & 2 != 0,
            comment,
            storage,
            columnar,
            copy,
            partition_by,
            partition_of,
            storage_policy,
            statistics,
            chunks,
            expiry,
            memory,
            collection,
            stream,
            changefeeds,
            queue,
            subject,
            converting,
            building,
            dropped,
            validating,
            missing,
            gone,
            engine,
            relative_directory,
            next_column,
            sync_conflict,
            synced,
            every,
            retention,
            materialized,
            aggregates,
        })
    }

    /// Its columns' numbers, in order: each column's, and for one not
    /// given yet (0) the next, in order — what storing it gives them.
    pub fn column_numbers(&self) -> Vec<u32> {
        let mut next = self.next_column_number(&[]);
        self.columns
            .iter()
            .map(|c| {
                if c.number != 0 {
                    c.number
                } else {
                    next += 1;
                    next - 1
                }
            })
            .collect()
    }

    /// The number after every one given: the table's next, past its
    /// columns' and `numbers`.
    fn next_column_number(&self, numbers: &[u32]) -> u32 {
        let most = self
            .columns
            .iter()
            .map(|c| c.number)
            .chain(numbers.iter().copied())
            .max()
            .unwrap_or(0);
        self.next_column.max(most + 1)
    }
}

fn action_tag(a: FkAction) -> u8 {
    match a {
        FkAction::NoAction => 0,
        FkAction::Restrict => 1,
        FkAction::Cascade => 2,
        FkAction::SetNull => 3,
        FkAction::SetDefault => 4,
    }
}

fn action_of_tag(t: u8) -> Result<FkAction> {
    Ok(match t {
        0 => FkAction::NoAction,
        1 => FkAction::Restrict,
        2 => FkAction::Cascade,
        3 => FkAction::SetNull,
        4 => FkAction::SetDefault,
        _ => return Err(Error::internal("unknown foreign key action tag")),
    })
}

/// A registered type's column tag; its name follows.
const EXT_TAG: u8 = 0x7F;
/// The tag of an array of a registered type; the element's name follows.
const EXT_ARRAY_TAG: u8 = 0x80 | EXT_TAG;
const RECORD_TAG: u8 = 0x7D;
/// An enum's column tag; its name follows.
const ENUM_TAG: u8 = 0x7E;
/// Before the type of a column of a domain (since 0.5.0, unknown to older
/// releases as the arrays' are): the domain's name follows, then the type.
const DOMAIN_TAG: u8 = 0x7C;
/// The tag of an array of an enum; the enum's name follows.
const ENUM_ARRAY_TAG: u8 = 0x80 | ENUM_TAG;
/// A composite type's tag and its array's (since 0.5.0); its name follows.
const COMPOSITE_TAG: u8 = 0x7B;
const COMPOSITE_ARRAY_TAG: u8 = 0x80 | COMPOSITE_TAG;

/// A type as a column's is written: its tag, then a registered type's
/// or an enum's name.  (An array of one, since 0.5.0, is
/// [`EXT_ARRAY_TAG`] or [`ENUM_ARRAY_TAG`] and the element's name: tags
/// older releases do not know, so they refuse the table.)
pub(crate) fn write_type(w: &mut Writer, t: DataType) {
    w.u8(type_tag(t));
    if let DataType::Ext(e) = t.element().unwrap_or(t) {
        w.str(e.name());
    }
    if let DataType::Enum(e) = t.element().unwrap_or(t) {
        w.str(e.name());
    }
    if let DataType::Composite(c) = t.element().unwrap_or(t) {
        w.str(c.name());
    }
}

/// A type [`write_type`] wrote.
pub(crate) fn read_type(r: &mut Reader) -> Result<DataType> {
    Ok(match r.u8()? {
        EXT_TAG => DataType::Ext(crate::ext::TypeRef::named_or_missing(&r.str()?)),
        EXT_ARRAY_TAG => {
            DataType::Array(crate::ext::TypeRef::named_or_missing(&r.str()?).as_element())
        }
        ENUM_TAG => DataType::Enum(crate::enums::EnumRef::named(&r.str()?)),
        ENUM_ARRAY_TAG => DataType::Array(crate::enums::EnumRef::named(&r.str()?).as_element()),
        COMPOSITE_TAG => DataType::Composite(CompositeRef::named(&r.str()?)),
        COMPOSITE_ARRAY_TAG => DataType::Array(CompositeRef::named(&r.str()?).as_element()),
        tag => type_of_tag(tag)?,
    })
}

fn type_tag(t: DataType) -> u8 {
    match t {
        DataType::Ext(_) => EXT_TAG,
        DataType::Enum(_) => ENUM_TAG,
        DataType::Composite(_) => COMPOSITE_TAG,
        // A query's value, refused for a column (`CREATE TABLE … AS`);
        // a tag all the same.
        DataType::Record => RECORD_TAG,
        DataType::Array(e) => 0x80 | type_tag(*e),
        DataType::Bool => 1,
        DataType::BigInt => 2,
        DataType::Float => 3,
        DataType::Text => 4,
        DataType::Numeric => 5,
        DataType::Date => 6,
        DataType::Timestamp => 7,
        DataType::TimestampTz => 8,
        DataType::Interval => 9,
        DataType::SmallInt => 10,
        DataType::Integer => 11,
        DataType::Real => 12,
        DataType::Bytea => 13,
        DataType::Time => 14,
        DataType::Char => 15,
        DataType::Inet => 16,
        DataType::Cidr => 17,
    }
}

fn type_of_tag(t: u8) -> Result<DataType> {
    if t & 0x80 != 0 {
        return type_of_tag(t & 0x7f)?
            .array_of()
            .ok_or_else(|| Error::internal("unknown column type tag"));
    }
    Ok(match t {
        1 => DataType::Bool,
        2 => DataType::BigInt,
        3 => DataType::Float,
        4 => DataType::Text,
        5 => DataType::Numeric,
        6 => DataType::Date,
        7 => DataType::Timestamp,
        8 => DataType::TimestampTz,
        9 => DataType::Interval,
        10 => DataType::SmallInt,
        11 => DataType::Integer,
        12 => DataType::Real,
        13 => DataType::Bytea,
        14 => DataType::Time,
        15 => DataType::Char,
        16 => DataType::Inet,
        17 => DataType::Cidr,
        RECORD_TAG => DataType::Record,
        _ => return Err(Error::internal("unknown column type tag")),
    })
}

/// The key range to route to the LSM engine before `key`'s table is
/// restored (PLAN.md §M14.28 L3): `key`, `value` the definition of a
/// table of that engine.  Its keys come after it, the catalog's keys
/// sorting first.
pub fn lsm_range_of(key: &[u8], value: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if !key.starts_with(CATALOG) || value.len() <= 1 {
        return None;
    }
    let t = Table::decode(value).ok()?;
    if t.engine != TableEngine::Lsm {
        return None;
    }
    let start = t.data_prefix();
    let end = prefix_end(&start)?;
    Some((start, end))
}

pub(crate) fn table_key(name: &str) -> Vec<u8> {
    let mut k = CATALOG.to_vec();
    k.extend_from_slice(name.as_bytes());
    k
}

fn id_key(prefix: &[u8], id: u32) -> Vec<u8> {
    let mut k = prefix.to_vec();
    k.extend_from_slice(&id.to_be_bytes());
    k
}

/// Reads table `name`'s definition validated: the transaction's commit
/// fails if it changed since its snapshot — what a write does, so it does
/// not commit over a definition changed under it (a storage conversion's
/// switch, §M14.20).
pub fn validate_table(txn: &dyn KvTxn, name: &str) -> Result<()> {
    txn.get_validated(&table_key(name))?;
    Ok(())
}

/// The table named `name`, if it exists.
pub fn get_table(txn: &dyn KvTxn, name: &str) -> Result<Option<Table>> {
    if let Some(t) = HYPOTHETICAL.with(|h| h.borrow().clone())
        && t.name == name
    {
        return Ok(Some(t));
    }
    crate::catalog_cache::memo(txn, crate::catalog_cache::Part::Table, name, || {
        txn.get(&table_key(name))?
            .map(|b| Table::decode(&b))
            .transpose()
    })
}

thread_local! {
    static HYPOTHETICAL: std::cell::RefCell<Option<Table>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` with `table` read in place of the stored table of its name —
/// a definition with a hypothetical index, for the index advisor to plan
/// with (`f` plans only; nothing is written).
pub fn with_hypothetical<T>(table: Table, f: impl FnOnce() -> T) -> T {
    let before = HYPOTHETICAL.with(|h| h.replace(Some(table)));
    let out = f();
    HYPOTHETICAL.with(|h| *h.borrow_mut() = before);
    out
}

/// Runs `f` with no such table: in another database.
pub(crate) fn without_hypothetical<T>(f: impl FnOnce() -> T) -> T {
    let before = HYPOTHETICAL.with(std::cell::RefCell::take);
    let out = f();
    HYPOTHETICAL.with(|h| *h.borrow_mut() = before);
    out
}

/// The table named `name`, or `42P01`.
pub fn table(txn: &dyn KvTxn, name: &str) -> Result<Table> {
    match get_table(txn, name)? {
        Some(t) => Ok(t),
        None if crate::views::get(txn, name)?.is_some() => Err(Error::wrong_object_type(format!(
            "\"{name}\" is a view, not a table"
        ))),
        None => Err(no_such_table(txn, name, &[])),
    }
}

/// `42P01` for `name`, with a hint: the table (or one of `views`) meant,
/// or the tables there are.
pub fn no_such_table(txn: &dyn KvTxn, name: &str, views: &[String]) -> Error {
    let tables: Vec<String> = tables(txn)
        .map(|ts| ts.into_iter().map(|t| t.name).collect())
        .unwrap_or_default();
    let mut names: Vec<&str> = tables.iter().map(String::as_str).collect();
    let e = Error::undefined_table(format!("relation \"{name}\" does not exist"));
    let hint = crate::hint::closest(
        name,
        names
            .iter()
            .copied()
            .chain(views.iter().map(String::as_str)),
    )
    .map(|c| format!("Perhaps you meant table \"{c}\"."))
    .or_else(|| {
        names.sort_unstable();
        match names.len() {
            0 => Some("There are no tables yet: CREATE TABLE makes one.".into()),
            1..=12 => Some(format!("The tables: {}.", names.join(", "))),
            _ => Some("SELECT name FROM nc_catalog.tables lists the tables.".into()),
        }
    });
    match hint {
        Some(h) => e.with_hint(h),
        None => e,
    }
}

/// Every table, by name.
pub fn tables(txn: &dyn KvTxn) -> Result<Vec<Table>> {
    let end = prefix_end(CATALOG).expect("catalog prefix");
    let mut out = Vec::new();
    for e in txn.scan(Bound::Included(CATALOG), Bound::Excluded(&end))? {
        out.push(Table::decode(&e?.1)?);
    }
    Ok(out)
}

/// The next value of sequence `name`.
pub fn next_sequence(txn: &mut dyn KvTxn, name: &str) -> Result<u64> {
    let mut key = SEQUENCE.to_vec();
    key.extend_from_slice(name.as_bytes());
    let next = txn
        .get(&key)?
        .map_or(1, |b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
    txn.put(&key, &(next + 1).to_le_bytes())?;
    Ok(next)
}

/// The next `n` hidden row ids of `table`: the first of them.
///
/// Handed out ahead of the transactions using them, as `nextval`'s
/// values are (gh #60): a run of ids is reserved by a transaction of its
/// own — the counter read and advanced past it, committed before an id
/// of it is used — and handed out from memory, shared by the database's
/// sessions.  So two transactions inserting into one table without a
/// primary key neither wait on each other nor conflict; an id is never
/// handed out twice (a run's start is past the counter and past this
/// process's last run), and the ids of a transaction rolled back, or of
/// a run left when the process ends, go unused — a hidden row id is not
/// seen.  The run starts at 32 ids and doubles while runs go fast, up to
/// [`crate::sequences::MOST_RESERVED`] (a batch of more rows reserves its
/// own).  Outside a statement of a database told apart
/// ([`nucleus_kv::Kv::instance`]), the counter is the transaction's own,
/// as before: one read and one write for a batch.
pub fn next_rowids(txn: &mut dyn KvTxn, table: &Table, n: u64) -> Result<i64> {
    if let Some(kv) = crate::datetime::current_kv()
        && kv.instance() != 0
        && kv.instance() == txn.instance()
    {
        return reserved_rowids(&kv, table.id, n);
    }
    let key = id_key(ROWID, table.id);
    let next = txn
        .get(&key)?
        .map_or(1, |b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
    txn.put(&key, &(next + n).to_le_bytes())?;
    Ok(next as i64)
}

/// A run of hidden row ids in memory ([`next_rowids`]).
#[derive(Default)]
struct RowIds {
    /// The next id to hand out.
    next: u64,
    /// Past the run's last.
    end: u64,
    /// The next run's length.
    run: u64,
    /// When the last run was reserved.
    at: Option<std::time::Instant>,
}

/// Runs by database ([`nucleus_kv::Kv::instance`]) and table id.
type RowIdRuns = std::sync::Mutex<
    std::collections::HashMap<(u64, u32), std::sync::Arc<std::sync::Mutex<RowIds>>>,
>;

fn rowid_runs() -> &'static RowIdRuns {
    static R: std::sync::OnceLock<RowIdRuns> = std::sync::OnceLock::new();
    R.get_or_init(Default::default)
}

fn reserved_rowids(kv: &std::sync::Arc<dyn nucleus_kv::Kv>, id: u32, n: u64) -> Result<i64> {
    let run = {
        let mut all = rowid_runs().lock().unwrap_or_else(|e| e.into_inner());
        all.entry((kv.instance(), id)).or_default().clone()
    };
    let mut r = run.lock().unwrap_or_else(|e| e.into_inner());
    if r.end - r.next < n {
        r.run = if r
            .at
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(1))
        {
            (r.run * 2).clamp(32, crate::sequences::MOST_RESERVED)
        } else {
            32
        };
        let want = r.run.max(n);
        let key = id_key(ROWID, id);
        let mut attempt = 0;
        let start = loop {
            let mut t = kv.begin(nucleus_kv::TxnOptions::default())?;
            let stored = t
                .get(&key)?
                .map_or(1, |b| u64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
            let start = stored.max(r.end);
            t.put(&key, &(start + want).to_le_bytes())?;
            match t.commit() {
                Ok(_) => break start,
                Err(e) if e.is_retryable() && attempt < 50 => attempt += 1,
                Err(e) => return Err(e.into()),
            }
        };
        r.next = start;
        r.end = start + want;
        r.at = Some(std::time::Instant::now());
    }
    let first = r.next;
    r.next += n;
    Ok(first as i64)
}

/// Stores a new table, giving it an id; fails if the name is taken.
///
/// An id is a range of keys ([`Table::data_prefix`]), which for a table
/// of the LSM engine is routed to one (PLAN.md §M14.28 L3) — routed at
/// once, for good, on every branch: a later table of that id (this
/// transaction rolled back, or another branch's) finds it so.  An id
/// whose range is not the table's engine's — routed to another, or not
/// free to route — is passed over for the next.  Two branches making
/// their table of one id at once, one of each engine, may leave the
/// B+tree one's keys in the LSM tree: the right rows, the other engine.
pub fn create_table(txn: &mut dyn KvTxn, mut table: Table) -> Result<Table> {
    crate::schemas::holds_new(&*txn, &table.name)?;
    if get_table(txn, &table.name)?.is_some()
        || crate::sequences::get(txn, &table.name)?.is_some()
        || crate::views::get(txn, &table.name)?.is_some()
    {
        return Err(Error::duplicate_table(format!(
            "relation \"{}\" already exists",
            table.name
        )));
    }
    crate::sealed::check_table(&*txn, &table)?;
    table.id = claim_id(txn, table.engine)?;
    let numbers = table.column_numbers();
    for (c, n) in table.columns.iter_mut().zip(numbers) {
        c.number = n;
    }
    put_table(txn, &table)?;
    Ok(table)
}

/// A new table id whose key range is `engine`'s: the next of the
/// sequence, an id routed to another engine passed over (see
/// [`create_table`]).
pub fn claim_id(txn: &mut dyn KvTxn, engine: TableEngine) -> Result<u32> {
    for _ in 0..PASSED_OVER {
        let id = u32::try_from(next_sequence(txn, "table_id")?)
            .map_err(|_| Error::out_of_range("too many tables"))?;
        let start = data_prefix_of(id);
        let end = prefix_end(&start).expect("a table's prefix below the last");
        let fits = match (engine, txn.engine_of(&start, &end)?.as_deref()) {
            (TableEngine::BTree, None) | (TableEngine::Lsm, Some("lsm")) => true,
            (TableEngine::Lsm, None) => txn
                .add_engine(&start, &end, "lsm")
                .map_err(|e| Error::feature(format!("engine = lsm: {e}")))?,
            _ => false,
        };
        if fits {
            return Ok(id);
        }
    }
    Err(Error::program_limit(format!(
        "no table id of the {} engine found in {PASSED_OVER}",
        engine.name()
    )))
}

/// The prefix of every data key of table `id` (rows, indexes, column
/// copy, values out of line): [`Table::data_prefix`].
pub fn data_prefix_of(id: u32) -> Vec<u8> {
    let mut k = vec![DATA];
    k.extend_from_slice(&id.to_be_bytes());
    k
}

/// The prefixes of every key under table `id`: its data, its next
/// hidden row id, its statistics (and sample), its embedding jobs and
/// next model's vectors — what moves with it to another id (PLAN.md
/// §M14.28 L3b).
pub fn id_prefixes(id: u32) -> Vec<Vec<u8>> {
    let mut out = vec![data_prefix_of(id), id_key(ROWID, id), id_key(STATS, id)];
    out.extend(crate::embedding::id_prefixes(id));
    out
}

/// The id table `id`'s keys are being copied under, by a move to
/// another engine (`ALTER TABLE … SET (engine = …)`), if one is under
/// way or was cut short.
pub fn moving_to(txn: &dyn KvTxn, id: u32) -> Result<Option<u32>> {
    Ok(match txn.get(&id_key(MOVING, id))? {
        Some(v) => Some(u32::from_be_bytes(v.as_slice().try_into().map_err(
            |_| Error::internal("a moving table's record does not decode"),
        )?)),
        None => None,
    })
}

/// Records (or clears) the id table `id`'s keys are being copied under.
pub fn set_moving(txn: &mut dyn KvTxn, id: u32, to: Option<u32>) -> Result<()> {
    match to {
        Some(to) => txn.put(&id_key(MOVING, id), &to.to_be_bytes())?,
        None => txn.delete(&id_key(MOVING, id))?,
    }
    Ok(())
}

/// How many table ids [`create_table`] passes over, at most, before it
/// gives up finding one of the table's engine.
const PASSED_OVER: usize = 1000;

/// Writes a table's definition.
fn put_table(txn: &mut dyn KvTxn, table: &Table) -> Result<()> {
    let record = table.encode();
    if record[0] == TIMED_VERSION {
        txn.sql_objects()?;
    }
    Ok(txn.put(&table_key(&table.name), &record)?)
}

/// Replaces a table's definition (same name).  Refused while a column's
/// type is being changed online, but for the conversion's own switches
/// ([`crate::retype::allows_change`]).
pub fn update_table(txn: &mut dyn KvTxn, table: &Table) -> Result<()> {
    if let Some(old) = txn.get(&table_key(&table.name))?
        && old.len() > 1
    {
        let old = Table::decode(&old)?;
        crate::retype::allows_change(&old, table)?;
        crate::online_index::allows_change(&old, table)?;
        crate::validating::allows_change(&old, table)?;
    }
    crate::sealed::check_table(&*txn, table)?;
    put_table(txn, table)?;
    Ok(())
}

/// Stores `table` under its (new) name, its definition under `from`
/// removed (`ALTER TABLE from RENAME TO …`).
pub fn rename_table(txn: &mut dyn KvTxn, from: &str, table: &Table) -> Result<()> {
    if let Some(t) = get_table(&*txn, from)?
        && let Some(cv) = &t.converting
    {
        return Err(Error::object_in_use(format!(
            "the type of column \"{}\" of \"{from}\" is being changed; it can be renamed when that is done",
            t.columns[cv.column].name
        )));
    }
    if let Some(t) = get_table(&*txn, from)?
        && let Some(ix) = t.building.first()
    {
        return Err(Error::object_in_use(format!(
            "index \"{}\" of \"{from}\" is being built; the table can be renamed when that is done",
            ix.name
        )));
    }
    if let Some(t) = get_table(&*txn, from)?
        && let Some(v) = t.validating.first()
    {
        return Err(Error::object_in_use(format!(
            "{} of \"{from}\" is being checked; the table can be renamed when that is done",
            v.what(&t)
        )));
    }
    txn.delete(&table_key(from))?;
    update_table(txn, table)
}

/// Deletes every entry in `[start, end)`; returns how many.
pub fn delete_range(txn: &mut dyn KvTxn, start: &[u8], end: Option<&[u8]>) -> Result<u64> {
    let end_bound = end.map_or(Bound::Unbounded, Bound::Excluded);
    let keys: Vec<Vec<u8>> = txn
        .scan(Bound::Included(start), end_bound)?
        .map(|e| e.map(|(k, _)| k))
        .collect::<nucleus_kv::Result<_>>()?;
    for k in &keys {
        txn.delete(k)?;
    }
    txn.emptied(start, end);
    Ok(keys.len() as u64)
}

/// Drops a table and all its data.
pub fn drop_table(txn: &mut dyn KvTxn, table: &Table) -> Result<()> {
    let prefix = table.data_prefix();
    delete_range(txn, &prefix, prefix_end(&prefix).as_deref())?;
    txn.delete(&table_key(&table.name))?;
    txn.delete(&id_key(ROWID, table.id))?;
    txn.delete(&id_key(STATS, table.id))?;
    crate::embedding::forget_table(txn, table.id)?;
    // A move to another engine cut short: its copy goes too.
    if let Some(to) = moving_to(&*txn, table.id)? {
        for p in id_prefixes(to) {
            delete_range(txn, &p, prefix_end(&p).as_deref())?;
        }
        set_moving(txn, table.id, None)?;
    }
    delete_stats_sample(txn, table)
}

/// The table holding index `name`, if any.
pub fn find_index(txn: &dyn KvTxn, name: &str) -> Result<Option<(Table, usize)>> {
    for t in tables(txn)? {
        if let Some(i) = t.indexes.iter().position(|i| i.name == name) {
            return Ok(Some((t, i)));
        }
    }
    Ok(None)
}

/// The table whose index being built online is named `name`, and its
/// position among [`Table::building`], if any.
pub fn find_building(txn: &dyn KvTxn, name: &str) -> Result<Option<(Table, usize)>> {
    for t in tables(txn)? {
        if let Some(i) = t.building.iter().position(|i| i.name == name) {
            return Ok(Some((t, i)));
        }
    }
    Ok(None)
}

/// Whether an index — built or being built online — or a primary key given
/// a name is named `name`.
pub fn index_name_taken(txn: &dyn KvTxn, name: &str) -> Result<bool> {
    Ok(tables(txn)?.iter().any(|t| {
        t.indexes.iter().chain(&t.building).any(|i| i.name == name)
            || t.primary_key_name.as_deref() == Some(name)
    }))
}

/// The table whose primary key is named `name`, if any.
pub fn find_key(txn: &dyn KvTxn, name: &str) -> Result<Option<Table>> {
    Ok(tables(txn)?
        .iter()
        .find(|t| t.is_key_constraint(name))
        .cloned())
}

/// Refuses `name` for a primary key where an index, or another primary
/// key by its name, usual or given, has it.
pub fn key_name_free(txn: &dyn KvTxn, name: &str) -> Result<()> {
    if index_name_taken(txn, name)? || find_key(txn, name)?.is_some() {
        return Err(Error::duplicate_table(format!(
            "relation \"{name}\" already exists"
        )));
    }
    Ok(())
}

/// The table holding statistics `name` (`CREATE STATISTICS`), if any.
pub fn find_statistic(txn: &dyn KvTxn, name: &str) -> Result<Option<(Table, usize)>> {
    for t in tables(txn)? {
        if let Some(i) = t.statistics.iter().position(|s| s.name == name) {
            return Ok(Some((t, i)));
        }
    }
    Ok(None)
}

/// The statistics key of a table.
pub fn stats_key(table: &Table) -> Vec<u8> {
    id_key(STATS, table.id)
}

/// The key of a table's kept sample rows (`ANALYZE`'s, for estimates
/// the statistics cannot make): the statistics key and `01`, holding
/// their count; each column's values under it and the column's number
/// (`u16`), so an estimate reads the columns it needs only.
pub fn stats_sample_key(table: &Table) -> Vec<u8> {
    let mut k = stats_key(table);
    k.push(0x01);
    k
}

/// Deletes a table's kept sample rows, every column's.
pub fn delete_stats_sample(txn: &mut dyn KvTxn, table: &Table) -> Result<()> {
    let k = stats_sample_key(table);
    delete_range(txn, &k, prefix_end(&k).as_deref())?;
    Ok(())
}

/// What a constraint is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstraintKind {
    /// The primary key.
    PrimaryKey,
    /// A `UNIQUE` constraint: `table.indexes[index]`.
    Unique(usize),
    /// `table.checks[index]`.
    Check(usize),
    /// `table.foreign_keys[index]`.
    ForeignKey(usize),
}

/// A constraint, described.
#[derive(Clone, Debug)]
pub struct Constraint<'a> {
    /// Its table.
    pub table: &'a Table,
    /// Its name.
    pub name: String,
    /// What it is.
    pub kind: ConstraintKind,
    /// Its definition, as SQL (`PRIMARY KEY (id)`, `CHECK (a > 0)`, …).
    pub definition: String,
    /// Whether every row is known to hold it.
    pub validated: bool,
    /// Whether its check may wait for the commit …
    pub deferrable: bool,
    /// … and does unless told not to.
    pub deferred: bool,
}

impl Table {
    /// Whether `indexes[i]` is a `UNIQUE` constraint rather than an index
    /// (a partition's are its parent's).
    pub fn is_unique_constraint(&self, i: usize) -> bool {
        self.indexes[i].constraint && self.partition_of.is_none()
    }
}

fn column_list(t: &Table, cols: &[usize]) -> String {
    cols.iter()
        .map(|&c| t.columns[c].name.clone())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every constraint of `tables`: per table its primary key, unique
/// constraints, checks and foreign keys, in that order.
pub fn constraints(tables: &[Table]) -> Vec<Constraint<'_>> {
    let mut out = Vec::new();
    for t in tables {
        // (A constraint is its table's: its index's schema is not said.)
        let con = |name: String, kind, definition| Constraint {
            table: t,
            name: crate::schemas::plain(&name).to_string(),
            kind,
            definition,
            validated: true,
            deferrable: false,
            deferred: false,
        };
        if !t.primary_key.is_empty() {
            out.push(con(
                t.key_constraint(),
                ConstraintKind::PrimaryKey,
                format!("PRIMARY KEY ({})", column_list(t, &t.primary_key)),
            ));
        }
        for (i, ix) in t.indexes.iter().enumerate() {
            if t.is_unique_constraint(i) {
                out.push(con(
                    ix.name.clone(),
                    ConstraintKind::Unique(i),
                    format!("UNIQUE ({})", column_list(t, &ix.columns)),
                ));
            }
        }
        for (j, (name, check)) in t.checks.iter().enumerate() {
            let validated = !t.unchecked.contains(name);
            let suffix = if validated { "" } else { NOT_VALID };
            out.push(Constraint {
                validated,
                ..con(
                    name.clone(),
                    ConstraintKind::Check(j),
                    format!("CHECK ({check}){suffix}"),
                )
            });
        }
        for (j, fk) in t.foreign_keys.iter().enumerate() {
            let Some(parent) = tables.iter().find(|p| p.name == fk.table) else {
                continue;
            };
            let mut def = format!(
                "FOREIGN KEY ({}) REFERENCES {}({})",
                column_list(t, &fk.columns),
                crate::schemas::shown(&parent.name),
                column_list(parent, &fk.ref_columns)
            );
            if fk.on_update != FkAction::NoAction {
                def.push_str(&format!(" ON UPDATE {}", fk.on_update.sql()));
            }
            if fk.on_delete != FkAction::NoAction {
                def.push_str(&format!(" ON DELETE {}", fk.on_delete.sql()));
            }
            def.push_str(&fk.attributes());
            out.push(Constraint {
                validated: fk.validated,
                deferrable: fk.deferrable,
                deferred: fk.deferred,
                ..con(fk.name.clone(), ConstraintKind::ForeignKey(j), def)
            });
        }
    }
    out
}

/// An ordering taught to a type: `ALTER TYPE t ADD ORDERING name BY
/// mapping`.  Values sort as their mappings do.
#[derive(Clone, Debug, PartialEq)]
pub struct TaughtOrdering {
    /// The type's name.
    pub type_name: String,
    /// The ordering's name.
    pub name: String,
    /// The mapping, as SQL over `value`.
    pub mapping: String,
}

fn ordering_key(type_name: &str, name: &str) -> Vec<u8> {
    let mut k = ORDERINGS.to_vec();
    k.extend_from_slice(type_name.as_bytes());
    k.push(0);
    k.extend_from_slice(name.as_bytes());
    k
}

/// The ordering `name` taught to `type_name`.
pub fn get_ordering(
    txn: &dyn KvTxn,
    type_name: &str,
    name: &str,
) -> Result<Option<TaughtOrdering>> {
    let Some(b) = txn.get(&ordering_key(type_name, name))? else {
        return Ok(None);
    };
    let mut r = Reader::new(&b);
    if r.u8()? != ORDERING_VERSION {
        return Err(Error::internal("unknown ordering record version"));
    }
    Ok(Some(TaughtOrdering {
        type_name: type_name.into(),
        name: name.into(),
        mapping: r.str()?,
    }))
}

/// Every taught ordering, by type and name.
pub fn orderings(txn: &dyn KvTxn) -> Result<Vec<TaughtOrdering>> {
    let end = prefix_end(ORDERINGS).expect("orderings prefix");
    let mut out = Vec::new();
    for e in txn.scan(Bound::Included(ORDERINGS), Bound::Excluded(&end))? {
        let (k, v) = e?;
        let rest = &k[ORDERINGS.len()..];
        let split = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| Error::internal("malformed ordering key"))?;
        let text =
            |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| Error::internal("bad name"));
        let mut r = Reader::new(&v);
        r.u8()?;
        out.push(TaughtOrdering {
            type_name: text(&rest[..split])?,
            name: text(&rest[split + 1..])?,
            mapping: r.str()?,
        });
    }
    Ok(out)
}

/// Stores (or replaces) a taught ordering.
pub fn put_ordering(txn: &mut dyn KvTxn, o: &TaughtOrdering) -> Result<()> {
    let mut w = Writer::default();
    w.u8(ORDERING_VERSION).str(&o.mapping);
    txn.put(&ordering_key(&o.type_name, &o.name), &w.0)?;
    Ok(())
}

/// Forgets a taught ordering.
pub fn delete_ordering(txn: &mut dyn KvTxn, type_name: &str, name: &str) -> Result<()> {
    txn.delete(&ordering_key(type_name, name))?;
    Ok(())
}

/// The parts of a key `prefix name 00 name …`.
fn key_parts(k: &[u8], prefix: &[u8]) -> Result<Vec<String>> {
    k[prefix.len()..]
        .split(|&b| b == 0)
        .map(|p| String::from_utf8(p.to_vec()).map_err(|_| Error::internal("bad name")))
        .collect()
}

fn names_key(prefix: &[u8], names: &[&str]) -> Vec<u8> {
    let mut k = prefix.to_vec();
    for (i, n) in names.iter().enumerate() {
        if i > 0 {
            k.push(0);
        }
        k.extend_from_slice(n.as_bytes());
    }
    k
}

pub(crate) fn scan_prefix(txn: &dyn KvTxn, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let end = prefix_end(prefix).expect("a catalog prefix");
    let mut out = Vec::new();
    for e in txn.scan(Bound::Included(prefix), Bound::Excluded(&end))? {
        out.push(e?);
    }
    Ok(out)
}

/// An operator taught: `ALTER TYPE t ADD OPERATOR symbol (left, right) AS
/// function`.
#[derive(Clone, Debug, PartialEq)]
pub struct TaughtOperator {
    /// The symbol (`<->`).
    pub symbol: String,
    /// The left operand's type name.
    pub left: String,
    /// The right operand's type name.
    pub right: String,
    /// The function it calls with the two operands.
    pub function: String,
}

/// The operator `symbol` taught for these operand type names.
pub fn get_operator(
    txn: &dyn KvTxn,
    symbol: &str,
    left: &str,
    right: &str,
) -> Result<Option<TaughtOperator>> {
    txn.get(&names_key(OPERATORS, &[symbol, left, right]))?
        .map(|v| {
            Reader::new(&v).str().map(|function| TaughtOperator {
                symbol: symbol.into(),
                left: left.into(),
                right: right.into(),
                function,
            })
        })
        .transpose()
}

/// Every taught operator.
pub fn operators(txn: &dyn KvTxn) -> Result<Vec<TaughtOperator>> {
    scan_prefix(txn, OPERATORS)?
        .into_iter()
        .map(|(k, v)| {
            let p = key_parts(&k, OPERATORS)?;
            let [symbol, left, right] = <[String; 3]>::try_from(p)
                .map_err(|_| Error::internal("malformed operator key"))?;
            Ok(TaughtOperator {
                symbol,
                left,
                right,
                function: Reader::new(&v).str()?,
            })
        })
        .collect()
}

/// Stores a taught operator.
pub fn put_operator(txn: &mut dyn KvTxn, o: &TaughtOperator) -> Result<()> {
    let mut w = Writer::default();
    w.str(&o.function);
    txn.put(&names_key(OPERATORS, &[&o.symbol, &o.left, &o.right]), &w.0)?;
    Ok(())
}

/// Forgets a taught operator.
pub fn delete_operator(txn: &mut dyn KvTxn, symbol: &str, left: &str, right: &str) -> Result<()> {
    txn.delete(&names_key(OPERATORS, &[symbol, left, right]))?;
    Ok(())
}

/// Where a taught cast applies on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CastContext {
    /// Only written: `CAST(x AS t)`, `x::t`.
    Explicit,
    /// Also when a value is stored in a column (`INSERT`, `UPDATE`).
    Assignment,
    /// Also wherever the types meet.
    Implicit,
}

impl CastContext {
    /// Its SQL keyword.
    pub fn sql(self) -> &'static str {
        match self {
            CastContext::Explicit => "explicit",
            CastContext::Assignment => "assignment",
            CastContext::Implicit => "implicit",
        }
    }
}

/// A cast taught: `ALTER TYPE t ADD CAST TO target AS function`.
#[derive(Clone, Debug, PartialEq)]
pub struct TaughtCast {
    /// The source type's name.
    pub from: String,
    /// The target type's name.
    pub to: String,
    /// The function converting.
    pub function: String,
    /// Where it applies on its own.
    pub context: CastContext,
}

fn decode_cast(from: String, to: String, v: &[u8]) -> Result<TaughtCast> {
    let mut r = Reader::new(v);
    let function = r.str()?;
    let context = match r.u8()? {
        0 => CastContext::Explicit,
        1 => CastContext::Assignment,
        _ => CastContext::Implicit,
    };
    Ok(TaughtCast {
        from,
        to,
        function,
        context,
    })
}

/// The cast taught from `from` to `to` (type names).
pub fn get_cast(txn: &dyn KvTxn, from: &str, to: &str) -> Result<Option<TaughtCast>> {
    txn.get(&names_key(CASTS, &[from, to]))?
        .map(|v| decode_cast(from.into(), to.into(), &v))
        .transpose()
}

/// Every taught cast.
pub fn casts(txn: &dyn KvTxn) -> Result<Vec<TaughtCast>> {
    scan_prefix(txn, CASTS)?
        .into_iter()
        .map(|(k, v)| {
            let p = key_parts(&k, CASTS)?;
            let [from, to] =
                <[String; 2]>::try_from(p).map_err(|_| Error::internal("malformed cast key"))?;
            decode_cast(from, to, &v)
        })
        .collect()
}

/// Stores a taught cast.
pub fn put_cast(txn: &mut dyn KvTxn, c: &TaughtCast) -> Result<()> {
    let mut w = Writer::default();
    w.str(&c.function).u8(match c.context {
        CastContext::Explicit => 0,
        CastContext::Assignment => 1,
        CastContext::Implicit => 2,
    });
    txn.put(&names_key(CASTS, &[&c.from, &c.to]), &w.0)?;
    Ok(())
}

/// Forgets a taught cast.
pub fn delete_cast(txn: &mut dyn KvTxn, from: &str, to: &str) -> Result<()> {
    txn.delete(&names_key(CASTS, &[from, to]))?;
    Ok(())
}

/// A row's primary index key.
pub fn row_key(table: &Table, pk: &[Value]) -> Vec<u8> {
    // `index_prefix(0)` and the values' key encoding, in one buffer.
    let mut k = Vec::with_capacity(9 + 10 * pk.len());
    k.push(DATA);
    k.extend_from_slice(&table.id.to_be_bytes());
    k.extend_from_slice(&0u32.to_be_bytes());
    for v in pk {
        crate::encoding::encode_key_value(&mut k, v);
    }
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_roundtrip() {
        let t = Table {
            id: 7,
            name: "people".into(),
            next_column: 6,
            sync_conflict: None,
            synced: false,
            every: Some(Value::Interval(crate::datetime::Interval {
                months: 0,
                days: 1,
                micros: 0,
            })),
            retention: Some(crate::datetime::Interval {
                months: 3,
                days: 0,
                micros: 0,
            }),
            materialized: Some(Materialized {
                query: "SELECT 1".into(),
                continuous: Some(Continuous {
                    source: "events".into(),
                    bucket: 0,
                    realtime: true,
                }),
            }),
            aggregates: vec![Watched {
                view: 9,
                time: 2,
                width: Value::Interval(crate::datetime::Interval {
                    months: 0,
                    days: 0,
                    micros: 3_600_000_000,
                }),
                third: Some(Value::Timestamp(30)),
            }],
            columns: vec![
                Column {
                    name: "id".into(),
                    ty: DataType::BigInt,
                    domain: None,
                    nullable: false,
                    default: Some("nextval('people_id_seq')".into()),
                    max_len: None,
                    numeric: None,
                    comment: None,
                    generated: None,
                    identity: Some(Identity {
                        always: true,
                        sequence: "people_id_seq".into(),
                    }),
                    number: 1,
                },
                Column {
                    name: "name".into(),
                    ty: DataType::Text,
                    domain: None,
                    nullable: true,
                    default: Some("'anon'".into()),
                    max_len: Some(20),
                    numeric: None,
                    comment: Some("who".into()),
                    generated: None,
                    identity: None,
                    number: 4,
                },
                Column {
                    name: "price".into(),
                    ty: DataType::Numeric,
                    domain: None,
                    nullable: true,
                    default: None,
                    max_len: None,
                    numeric: Some((10, 2)),
                    comment: None,
                    generated: Some(crate::ast::Generated::Stored("1".into())),
                    identity: None,
                    number: 2,
                },
            ],
            primary_key: vec![0],
            primary_key_name: Some("people_id".into()),
            indexes: vec![
                Index {
                    id: 1,
                    name: "people_name".into(),
                    columns: vec![1],
                    unique: true,
                    constraint: true,
                    orderings: vec![Some("ci".into())],
                    method: None,
                    opclasses: vec![None],
                    options: Vec::new(),
                    exprs: vec![None],
                    predicate: Some(IndexPredicate {
                        sql: "id > 5".into(),
                        uses: vec![0],
                    }),
                },
                Index {
                    id: 2,
                    name: "people_price".into(),
                    columns: vec![2],
                    unique: false,
                    constraint: false,
                    orderings: vec![None],
                    method: Some("someday".into()),
                    opclasses: vec![Some("numeric_ops".into())],
                    options: vec![("m".into(), "16".into())],
                    exprs: vec![Some(IndexExpr {
                        sql: "price * 2".into(),
                        ty: DataType::Numeric,
                        uses: vec![2],
                    })],
                    predicate: None,
                },
            ],
            checks: vec![("id_positive".into(), "id > 0".into())],
            unchecked: vec!["id_positive".into()],
            next_index_id: 3,
            foreign_keys: vec![ForeignKey {
                name: "people_boss_fkey".into(),
                columns: vec![0],
                table: "bosses".into(),
                ref_columns: vec![0],
                on_delete: FkAction::Cascade,
                on_update: FkAction::SetNull,
                validated: false,
                deferrable: true,
                deferred: true,
            }],
            referenced_by: vec![("pets".into(), "pets_owner_fkey".into())],
            owner: Some("alice".into()),
            row_security: true,
            force_row_security: false,
            comment: Some("everyone we know".into()),
            storage: "row,column".into(),
            columnar: vec![0, 2],
            copy: crate::column_store::CopyState::BuildingColumns,
            partition_by: Some(crate::partition::Spec {
                kind: crate::partition::Kind::Range,
                columns: vec![1],
            }),
            partition_of: Some((
                "all".into(),
                crate::partition::PartBound::Range {
                    from: vec![Some(Value::Int(1))],
                    to: vec![None],
                },
            )),
            storage_policy: Some((
                "column".into(),
                crate::datetime::Interval {
                    months: 0,
                    days: 30,
                    micros: 0,
                },
            )),
            statistics: vec![Statistic {
                name: "people_dep".into(),
                columns: vec![0, 1],
            }],
            chunks: Some(ChunkSpec {
                fk: "people_doc_fkey".into(),
                column: 1,
                by: "markdown".into(),
                size: 200,
                overlap: 20,
                model: Some("e5".into()),
            }),
            expiry: Some(2),
            subject: vec![0, 2],
            memory: Some(MemorySpec {
                model: "e5".into(),
                merge: 0.95,
                analyzer: Some("english".into()),
            }),
            collection: true,
            stream: Some(StreamSpec {
                retention: Some(crate::datetime::Interval {
                    months: 0,
                    days: 7,
                    micros: 0,
                }),
                max_entries: Some(1000),
                source: Some(9),
                queue: Some(14),
            }),
            changefeeds: vec![Changefeed {
                id: 12,
                before: true,
            }],
            queue: Some(QueueSpec {
                lease: crate::datetime::Interval {
                    months: 0,
                    days: 0,
                    micros: 30_000_000,
                },
                max_attempts: 5,
                backoff: crate::datetime::Interval {
                    months: 0,
                    days: 0,
                    micros: 1_000_000,
                },
                max_backoff: crate::datetime::Interval {
                    months: 0,
                    days: 1,
                    micros: 0,
                },
                dead: 15,
            }),
            converting: Some(Conversion {
                column: 1,
                ty: DataType::Numeric,
                max_len: None,
                numeric: Some((12, 2)),
                using: Some("round(dept * 1.5, 2)".into()),
                shadows: vec![Index::plain(7, "people_dept".into(), vec![3, 0], true)],
                phase: ConversionPhase::Rewrite,
                stale: vec![2, 4],
            }),
            building: vec![{
                let mut ix = Index::plain(9, "people_new".into(), vec![1, 0], true);
                ix.exprs = vec![
                    Some(IndexExpr {
                        sql: "lower(name)".into(),
                        ty: DataType::Text,
                        uses: vec![1],
                    }),
                    None,
                ];
                ix
            }],
            dropped: vec![5, 6],
            missing: vec![(1, Value::Int(5)), (2, Value::Text("x".into()))],
            gone: vec![0, 3],
            validating: vec![
                Validating::Type {
                    column: 0,
                    ty: DataType::SmallInt,
                    max_len: None,
                    numeric: None,
                },
                Validating::NotNull { column: 1 },
                Validating::Check {
                    name: "c".into(),
                    text: "a > 0".into(),
                },
            ],
            engine: TableEngine::Lsm,
            relative_directory: true,
        };
        assert_eq!(Table::decode(&t.encode()).unwrap(), t);
        // A column not numbered yet takes the next, past those dropped.
        let mut u = t.clone();
        let mut c = u.columns[1].clone();
        c.name = "added".into();
        c.number = 0;
        u.columns.push(c);
        u.columns.remove(1);
        let back = Table::decode(&u.encode()).unwrap();
        assert_eq!(
            back.columns.iter().map(|c| c.number).collect::<Vec<_>>(),
            [1, 2, 6]
        );
        assert_eq!(back.next_column, 7);
        // One stored before 0.4.8: nothing after version 36's fields, the
        // key's name the usual, a unique index a constraint by its name.
        let mut before = t.clone();
        before.primary_key_name = None;
        // (Nor what the version after is for: written as before it.)
        assert_eq!(t.encode()[0], TIMED_VERSION);
        before.unchecked.clear();
        for fk in &mut before.foreign_keys {
            (fk.validated, fk.deferrable, fk.deferred) = (true, false, false);
        }
        for (name, constraint) in [("people_name", false), ("people_name_key", true)] {
            before.indexes[0].name = name.into();
            before.indexes[0].constraint = constraint;
            let b = before.encode();
            assert_eq!(b[0], TABLE_VERSION);
            assert_eq!(b.last_chunk::<4>(), Some(&[0; 4]), "no aggregates, the end");
            assert_eq!(Table::decode(&b).unwrap(), before);
        }
        // One stored before columns were numbered: 1, 2, … in order.
        let mut old = before.encode();
        old.truncate(old.len() - 4 * (t.columns.len() + 1));
        old[0] = 32;
        let back = Table::decode(&old).unwrap();
        assert_eq!(
            back.columns.iter().map(|c| c.number).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(back.next_column, 4);
        assert!(t.index_prefix(0) < t.index_prefix(1));
        assert!(t.data_prefix().len() == 5 && t.index_prefix(1).starts_with(&t.data_prefix()));
    }
}
