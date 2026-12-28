// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The syntax tree the parser produces.

use crate::types::{DataType, Value};

/// `CHANGES … WAIT`'s milliseconds: a number, or a parameter (`$n`).
#[derive(Debug, Clone, PartialEq)]
pub enum Wait {
    /// Written in the statement.
    Ms(u64),
    /// Parameter `$n` (1-based).
    Param(usize),
}

/// The forms of `SYNC` (PLAN.md §M16.7, D24).
#[derive(Clone, Debug, PartialEq)]
pub enum Sync {
    /// `SYNC <request>` on a server: a device's request (`json`) applied
    /// and answered.
    Exchange(SyncArg),
    /// `SYNC SHAPE name AS query` on a device: rows of a server's table
    /// kept here.
    Shape {
        /// The shape's name, on this device.
        name: String,
        /// The query, as its text (run on the server).
        query: String,
    },
    /// `SYNC DROP SHAPE name`: the shape forgotten (its table stays).
    DropShape(String),
    /// `SYNC REQUEST [WAIT ms]` on a device: what to send the server.
    Request(Option<Wait>),
    /// `SYNC APPLY <answer>` on a device: the server's answer applied.
    Apply(SyncArg),
}

/// A `SYNC` statement's `json` argument.
#[derive(Clone, Debug, PartialEq)]
pub enum SyncArg {
    /// A string written in the statement.
    Text(String),
    /// Parameter `$n` (1-based).
    Param(usize),
}

/// A statement.
#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    /// An `INSERT`, `UPDATE`, `DELETE`, `MERGE` or `COPY … FROM` whose table
    /// is written with its database, `database.schema.t` (PLAN.md §M30
    /// A14).
    Beside {
        /// The database.
        database: String,
        /// The statement, its table without the database.
        statement: Box<Statement>,
    },
    /// `CREATE TABLE`.
    CreateTable {
        /// Table name.
        name: String,
        /// Columns.
        columns: Vec<ColumnSpec>,
        /// Table constraints.
        constraints: Vec<TableConstraint>,
        /// `LIKE source …`, each.
        like: Vec<Like>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// `WITH (name = value, …)`.
        options: Vec<(String, String)>,
        /// `PARTITION BY RANGE | LIST | HASH (columns)`.
        partition_by: Option<(String, Vec<String>)>,
        /// `… EVERY (width)` after a range partitioning (§M17 TS4).
        every: Option<Expr>,
    },
    /// `CREATE TABLE name [(column, …)] AS query [WITH [NO] DATA]`: a
    /// table of the query's columns, filled with its rows.
    CreateTableAs {
        /// Table name.
        name: String,
        /// The columns' names, if given (else the query's).
        columns: Vec<String>,
        /// The query.
        query: Box<Query>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// `WITH (name = value, …)`.
        options: Vec<(String, String)>,
        /// Not `WITH NO DATA`.
        with_data: bool,
    },
    /// `CREATE TABLE name PARTITION OF parent FOR VALUES … | DEFAULT`.
    CreatePartition {
        /// The partition's name.
        name: String,
        /// The partitioned table.
        parent: String,
        /// Its bound.
        bound: PartitionBoundSpec,
        /// `WITH (name = value, …)`.
        options: Vec<(String, String)>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `DROP TABLE`.
    DropTable {
        /// Tables.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`: drop the foreign keys that reference them too.
        cascade: bool,
    },
    /// `CREATE [UNIQUE] INDEX`.
    CreateIndex {
        /// Index name (`None`: one is made up, `table_column_idx`).
        name: Option<String>,
        /// Table.
        table: String,
        /// Indexed columns (an expression's part: empty).
        columns: Vec<String>,
        /// Per key part, the expression it indexes (`(expr)` or a
        /// function's call), as SQL text; `None`: the column.
        exprs: Vec<Option<String>>,
        /// Per column, `USING ordering`: index it in that ordering.
        orderings: Vec<Option<String>>,
        /// `USING method` (`None`: the B-tree).
        method: Option<String>,
        /// Per column, its operator class (`col opclass`).
        opclasses: Vec<Option<String>>,
        /// `WITH (name = value, …)`: the method's options.
        options: Vec<(String, String)>,
        /// `PARTITION BY (column, …)`: an index method's index, one
        /// structure per value of these columns.
        partition_by: Vec<String>,
        /// `WHERE predicate`, as SQL text: only the rows it holds for are
        /// indexed.
        predicate: Option<String>,
        /// `UNIQUE`.
        unique: bool,
        /// A `UNIQUE` constraint's (`ALTER TABLE … ADD UNIQUE` built
        /// online), not a statement of its own.
        constraint: bool,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// `CONCURRENTLY`: built online, while others write the table
        /// (`crate::online_index`).
        concurrently: bool,
    },
    /// `ALTER TABLE t ATTACH PARTITION p FOR VALUES … | DEFAULT`.
    AttachPartition {
        /// The partitioned table.
        table: String,
        /// The table to become its partition.
        partition: String,
        /// Its bound.
        bound: PartitionBoundSpec,
    },
    /// `ALTER TABLE t DETACH | DROP PARTITION p`.
    DetachPartition {
        /// The partitioned table.
        table: String,
        /// The partition.
        partition: String,
        /// `DROP`: the partition dropped too.
        drop: bool,
    },
    /// `ALTER TABLE t SET EXPIRY (column) | DROP EXPIRY`: rows whose
    /// `column` has passed are deleted in the background.
    SetExpiry {
        /// Table.
        table: String,
        /// The column (a `timestamptz`), or none to drop it.
        column: Option<String>,
    },
    /// `ALTER TABLE t SET RETENTION (interval) | DROP RETENTION` (§M17
    /// TS4): partitions whose range ended longer ago are dropped.
    SetRetention {
        /// Table.
        table: String,
        /// The interval, or none to drop it.
        after: Option<Expr>,
    },
    /// `ALTER TABLE t SET SUBJECT (column, …) | DROP SUBJECT`: the
    /// columns that say whose a row is, for `FORGET SUBJECT`.
    SetSubject {
        /// Table.
        table: String,
        /// The columns; none drops them.
        columns: Vec<String>,
    },
    /// `RECORD MIGRATION version NAME 'name' CHECKSUM 'hex'`: a migration
    /// recorded as applied, in the transaction that applies it (PLAN.md
    /// §M14.16 M2).
    RecordMigration {
        /// Its version.
        version: u64,
        /// Its name.
        name: String,
        /// Its file's checksum.
        checksum: String,
    },
    /// `FORGET MIGRATION version`: a migration's record removed, in the
    /// transaction that reverts it.
    ForgetMigration {
        /// Its version.
        version: u64,
    },
    /// `FORGET SUBJECT value`: every row of the subject erased from every
    /// table with subject columns (PLAN.md §M14.24 R2).
    Forget {
        /// Whose rows.
        subject: Expr,
    },
    /// `CREATE MEMORY STORE [IF NOT EXISTS] name USING model [WITH
    /// (option = value, …)]`: a table of memories (PLAN.md §M14.24 R1).
    CreateMemoryStore {
        /// The store.
        name: String,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// The model of its embedding column.
        model: String,
        /// `merge`, `analyzer`.
        options: Vec<(String, String)>,
    },
    /// `CREATE COLLECTION [IF NOT EXISTS] name [WITH (option = value,
    /// …)]`: a table of documents (PLAN.md §M15 D3).
    CreateCollection {
        /// The collection.
        name: String,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// `schema`, `storage`, `engine`.
        options: Vec<(String, String)>,
    },
    /// `CREATE STREAM [IF NOT EXISTS] name (columns, constraints) [WITH
    /// (retention = …, max_entries = …, engine = …)]`: an append-only
    /// table numbered by its commits (PLAN.md §M16.5 S2).
    CreateStream {
        /// The stream.
        name: String,
        /// Its columns after `seq` and `time`.
        columns: Vec<ColumnSpec>,
        /// Its constraints (`CHECK`, `FOREIGN KEY`).
        constraints: Vec<TableConstraint>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// `WITH (…)`.
        options: Vec<(String, String)>,
    },
    /// `CREATE CHANGEFEED [IF NOT EXISTS] name ON table [WITH (before,
    /// retention = …, max_entries = …, engine = …)]`: a stream of the
    /// table's changes (PLAN.md §M16.5 S3).
    CreateChangefeed {
        /// The feed.
        name: String,
        /// The table.
        table: String,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// `WITH (…)`.
        options: Vec<(String, String)>,
    },
    /// `CREATE MATERIALIZED VIEW [IF NOT EXISTS] name [(columns)] [WITH
    /// (…)] AS query [WITH [NO] DATA]` (§M17 TS5).
    CreateMaterializedView {
        /// The view.
        name: String,
        /// Its columns' names (else the query's).
        columns: Vec<String>,
        /// The query.
        query: Box<Query>,
        /// The query as written.
        text: String,
        /// `WITH (continuous, realtime = …, storage = …)`.
        options: Vec<(String, String)>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// Not `WITH NO DATA`.
        with_data: bool,
    },
    /// `REFRESH MATERIALIZED VIEW [CONCURRENTLY] name [WITH DATA]`.
    RefreshMaterializedView {
        /// The view.
        name: String,
    },
    /// `CREATE [OR REPLACE] [RECURSIVE] VIEW` ([`crate::views`]).
    CreateView(Box<CreateView>),
    /// `ALTER VIEW [IF EXISTS] name change`.
    AlterView {
        /// The view.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
        /// What changes.
        change: ViewChange,
    },
    /// `DROP VIEW [IF EXISTS] name, … [CASCADE | RESTRICT]`.
    DropView {
        /// The views.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`.
        cascade: bool,
    },
    /// `COMMENT ON VIEW name IS 'text' | NULL`.
    CommentView {
        /// The view.
        name: String,
        /// The comment.
        text: Option<String>,
    },
    /// `DROP MATERIALIZED VIEW [IF EXISTS] name, … [CASCADE | RESTRICT]`.
    DropMaterializedView {
        /// The views.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`.
        cascade: bool,
    },
    /// `DROP CHANGEFEED [IF EXISTS] name, …`.
    DropChangefeed {
        /// The feeds.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `DROP STREAM [IF EXISTS] name, …`.
    DropStream {
        /// The streams.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ALTER STREAM name …`.
    AlterStream {
        /// The stream.
        name: String,
        /// What changes.
        action: AlterStream,
    },
    /// `CONSUME [column, …] FROM stream GROUP group [LIMIT n]`: the entries after the
    /// group's position, which moves past them (PLAN.md §M16.5 S2).
    Consume {
        /// The columns returned (empty: all).
        columns: Vec<String>,
        /// The stream.
        stream: String,
        /// The consumer group.
        group: String,
        /// `LIMIT n` (100 by default).
        limit: Option<Expr>,
    },
    /// `CREATE QUEUE [IF NOT EXISTS] name (columns, constraints) [WITH
    /// (lease = …, max_attempts = n, backoff = …, max_backoff = …,
    /// dead_letter = name, engine = …)]`: a task queue (PLAN.md §M16.5 S5).
    CreateQueue {
        /// The queue.
        name: String,
        /// Its columns after its own.
        columns: Vec<ColumnSpec>,
        /// Its constraints.
        constraints: Vec<TableConstraint>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// `WITH (…)`.
        options: Vec<(String, String)>,
    },
    /// `DROP QUEUE [IF EXISTS] name, …`: with its dead letters.
    DropQueue {
        /// The queues.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ALTER QUEUE name SET (…) | RESET (…)`.
    AlterQueue {
        /// The queue.
        name: String,
        /// `SET (key = value, …)`, or `RESET (key, …)` (values empty).
        set: Vec<(String, String)>,
        /// Whether it is a `RESET`.
        reset: bool,
    },
    /// `SUBSCRIBE name AS query`: a live query (PLAN.md §M16.6 S2) — its
    /// first result as `(nc_ts, nc_diff, columns…)`, every row `+1`, and
    /// the session keeps it for [`Changes`](Statement::Changes).
    Subscribe {
        /// The subscription's name, in this session.
        name: String,
        /// The query.
        query: Box<Query>,
    },
    /// `CHANGES name [WAIT ms]`: what changed in subscription `name`'s
    /// result since its last batch, as `(nc_ts, nc_diff, columns…)` —
    /// waiting up to `ms` for a commit that writes a table it reads.
    Changes {
        /// The subscription.
        name: String,
        /// `WAIT ms`: a number, or a parameter.
        wait: Option<Wait>,
    },
    /// `UNSUBSCRIBE name` or `UNSUBSCRIBE ALL` (`None`).
    Unsubscribe(Option<String>),
    /// `SYNC …`: a device kept in sync with a server (PLAN.md §M16.7).
    Sync(Sync),
    /// `TAKE [column, …] FROM queue [LIMIT n] [LEASE interval]`: the next
    /// available tasks, leased (PLAN.md §M16.5 S5).  The expressions as
    /// their text (each a constant or a parameter).
    Take {
        /// The columns returned after `id` and `attempt` (empty: the
        /// queue's own).
        columns: Vec<String>,
        /// The queue.
        queue: String,
        /// `LIMIT n` (1 by default).
        limit: Option<String>,
        /// `LEASE interval` (the queue's by default).
        lease: Option<String>,
    },
    /// `FINISH TASK id OF queue ATTEMPT n` (a delete, in the work's
    /// transaction) or `FAIL TASK id OF queue ATTEMPT n [ERROR text]
    /// [RETRY AFTER interval]`.  The expressions as their text.
    EndTask {
        /// `FAIL` (else `FINISH`).
        fail: bool,
        /// The queue.
        queue: String,
        /// The task's id.
        id: String,
        /// The attempt the taker holds.
        attempt: String,
        /// `ERROR text`.
        error: Option<String>,
        /// `RETRY AFTER interval`.
        retry_after: Option<String>,
    },
    /// `DROP COLLECTION [IF EXISTS] name, … [CASCADE | RESTRICT]`.
    DropCollection {
        /// The collections.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`.
        cascade: bool,
    },
    /// `ALTER COLLECTION name …`.
    AlterCollection {
        /// The collection.
        name: String,
        /// What changes.
        action: AlterCollection,
    },
    /// `REMEMBER content FOR subject IN store [AS kind] [CONFIDENCE c]
    /// [VALID FROM t] [EXPIRES t] [SOURCE s] [REPLACING id]`: a memory
    /// kept — merged into a near-identical one, or added.
    Remember(Box<Remember>),
    /// `ALTER TABLE t SET STORAGE POLICY (kinds AFTER interval) | NONE`.
    SetStoragePolicy {
        /// The partitioned table.
        table: String,
        /// The storage its old partitions take, and after how long.
        policy: Option<(Vec<String>, Expr)>,
    },
    /// `ALTER TABLE t SET (option = value, …)`: `engine` — the table's
    /// keys copied into another engine, online (PLAN.md §M14.28 L3b).
    SetTableOptions {
        /// Table.
        table: String,
        /// The options, as written.
        options: Vec<(String, String)>,
    },
    /// `ALTER TABLE t SET STORAGE row | column | row, column [(columns)]`:
    /// how its rows are stored, converted online.
    SetStorage {
        /// Table.
        table: String,
        /// `row`, `column`, or both.
        kinds: Vec<String>,
        /// The columns a column copy holds (`None`: all).
        columns: Option<Vec<String>>,
    },
    /// `CREATE TABLE c CHUNKS OF t (column) BY how SIZE n [OVERLAP n]
    /// [USING model]`: a table of `t`'s texts' chunks, kept current with
    /// it (PLAN.md §M14.22 E7).
    CreateChunkTable {
        /// The chunk table.
        name: String,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// The documents' table.
        source: String,
        /// Its text column.
        column: String,
        /// `sentences`, `tokens` or `markdown`.
        by: String,
        /// The most a chunk holds.
        size: u32,
        /// What a chunk repeats of the one before.
        overlap: u32,
        /// The model whose tokens sizes are counted in (else words).
        model: Option<String>,
    },
    /// `ALTER TABLE t ALTER [COLUMN] v SET MODEL m`: an embedding column's
    /// vectors made again by another model, online (PLAN.md §M14.22 E5).
    SetColumnModel {
        /// Table.
        table: String,
        /// The embedding column.
        column: String,
        /// The model.
        model: String,
    },
    /// `ALTER TABLE t RENAME …`, `DROP COLUMN`, `ALTER COLUMN … SET /
    /// DROP DEFAULT`, `SET / DROP NOT NULL` (PLAN.md §M14.16 M3).
    AlterTable {
        /// Table.
        table: String,
        /// What changes.
        change: TableChange,
    },
    /// `ALTER INDEX [IF EXISTS] i RENAME TO j`.
    RenameIndex {
        /// The index.
        name: String,
        /// Its new name.
        to: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ALTER TABLE t ALTER [COLUMN] c [SET DATA] TYPE type [USING expr]
    /// [CONCURRENTLY]`.
    AlterColumnType {
        /// Table.
        table: String,
        /// The column.
        column: String,
        /// Its new type.
        ty: SqlType,
        /// The type's modifier.
        typmod: TypeMod,
        /// How each value converts (over the row): else a cast.
        using: Option<Expr>,
        /// `using`'s SQL text.
        using_text: Option<String>,
        /// `CONCURRENTLY`: online, in transactions of its own
        /// ([`crate::retype`]).
        concurrently: bool,
    },
    /// `CREATE ROLE name [WITH] options` (`CREATE USER`: `LOGIN` by
    /// default).
    CreateRole {
        /// The role's name.
        name: String,
        /// Its options, in order.
        options: Vec<RoleOption>,
    },
    /// `ALTER ROLE name [WITH] options`.
    AlterRole {
        /// The role.
        name: String,
        /// The options it changes.
        options: Vec<RoleOption>,
    },
    /// `ALTER ROLE name | ALL [IN DATABASE d] SET … | RESET …`.
    AlterRoleSet(crate::role_settings::Change),
    /// `ALTER ROLE name RENAME TO new`.
    RenameRole {
        /// The role.
        name: String,
        /// Its new name.
        to: String,
    },
    /// `CREATE TOKEN name [FOR role] [READ ONLY] [IN DATABASE d, …] [ON
    /// TABLE t, …] [VALID UNTIL 'ts']`.
    CreateToken {
        /// Its name.
        name: String,
        /// The role it acts as (`None`: the current one).
        role: Option<String>,
        /// `READ ONLY`.
        read_only: bool,
        /// `IN DATABASE …`.
        databases: Option<Vec<String>>,
        /// `ON TABLE …`.
        tables: Option<Vec<String>>,
        /// `VALID UNTIL`.
        valid_until: Option<String>,
        /// `ROWS n`, `SCAN n`, `TIMEOUT '…'`, `RATE n PER MINUTE`.
        budget: crate::tokens::Budgets,
    },
    /// `CREATE ACCESS RULE …` ([`crate::rules`]).
    CreateAccessRule(crate::rules::Rule, crate::rules::Place),
    /// `DROP ACCESS RULE [IF EXISTS] name`.
    DropAccessRule {
        /// The rule.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ALTER DATABASE name SET setting = value | RESET setting`
    /// ([`crate::dbsettings`]).
    AlterDatabaseSet {
        /// The database.
        database: String,
        /// The setting.
        name: String,
        /// Its value (`None`: back to its default).
        value: Option<String>,
    },
    /// `CREATE SECRET [IF NOT EXISTS] name VALUE '…' | FROM ENV 'VAR'`
    /// ([`crate::secrets`]).
    CreateSecret {
        /// Its name.
        name: String,
        /// Its value, or where it comes from.
        given: crate::secrets::Given,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `ALTER SECRET name VALUE '…' | FROM ENV 'VAR'`.
    AlterSecret {
        /// Its name.
        name: String,
        /// Its new value, or where it comes from.
        given: crate::secrets::Given,
    },
    /// `CREATE MODEL [IF NOT EXISTS] name USING provider [WITH (…)]`
    /// ([`crate::models`]).
    CreateModel {
        /// Its name.
        name: String,
        /// Its provider.
        provider: String,
        /// `WITH (option = value, …)`.
        options: Vec<(String, String)>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `CREATE SERVER [IF NOT EXISTS] name FOREIGN DATA WRAPPER w [OPTIONS
    /// (…)]` (PLAN.md §M24, [`crate::foreign`]).
    CreateServer {
        /// Its name.
        name: String,
        /// Its connector.
        wrapper: String,
        /// `OPTIONS (name 'value', …)`.
        options: Vec<(String, String)>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `ALTER SERVER name OPTIONS ([ADD | SET | DROP] …)`.
    AlterServer {
        /// Its name.
        name: String,
        /// What changes.
        changes: Vec<crate::foreign::OptionChange>,
    },
    /// `DROP SERVER [IF EXISTS] name, … [CASCADE | RESTRICT]`.
    DropServer {
        /// Their names.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`.
        cascade: bool,
    },
    /// `CREATE USER MAPPING [IF NOT EXISTS] FOR role SERVER s [OPTIONS
    /// (…)]`.
    CreateUserMapping {
        /// The role (`public`, `current_user`).
        role: String,
        /// The server.
        server: String,
        /// `OPTIONS (…)`.
        options: Vec<(String, String)>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `ALTER USER MAPPING FOR role SERVER s OPTIONS (…)`.
    AlterUserMapping {
        /// The role.
        role: String,
        /// The server.
        server: String,
        /// What changes.
        changes: Vec<crate::foreign::OptionChange>,
    },
    /// `DROP USER MAPPING [IF EXISTS] FOR role SERVER s`.
    DropUserMapping {
        /// The role.
        role: String,
        /// The server.
        server: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `CREATE FOREIGN TABLE [IF NOT EXISTS] name [(column type [NOT
    /// NULL], …)] SERVER s [OPTIONS (…)]`.
    CreateForeignTable {
        /// Its name.
        name: String,
        /// Its columns (none: asked of the source).
        columns: Vec<(String, SqlType, TypeMod, bool)>,
        /// The server.
        server: String,
        /// `OPTIONS (…)`.
        options: Vec<(String, String)>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `DROP FOREIGN TABLE [IF EXISTS] name, …`.
    DropForeignTable {
        /// Their names.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ATTACH [IF NOT EXISTS] SERVER s AS name [OPTIONS (…)]` (PLAN.md
    /// §M24.5 Y8): the server's remote schema read as `name.table`.
    Attach {
        /// The server.
        server: String,
        /// The name its tables are read under.
        name: String,
        /// `OPTIONS (…)`: `schema`, and each table's.
        options: Vec<(String, String)>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `DETACH [IF EXISTS] name`.
    Detach {
        /// The attachment.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `IMPORT FOREIGN SCHEMA remote [LIMIT TO (…) | EXCEPT (…)] FROM
    /// SERVER s INTO local [OPTIONS (…)]`.
    ImportForeignSchema {
        /// The remote schema.
        remote: String,
        /// The server.
        server: String,
        /// Which tables.
        filter: crate::foreign::ImportFilter,
        /// The local schema (`public`).
        into: String,
        /// `OPTIONS (…)`: each table's.
        options: Vec<(String, String)>,
    },
    /// `CREATE SCHEMA [IF NOT EXISTS] name [AUTHORIZATION owner]`
    /// (PLAN.md §M30 A3).
    CreateSchema {
        /// Its name.
        name: String,
        /// Its owner (its maker without `AUTHORIZATION`).
        owner: Option<String>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `DROP SCHEMA [IF EXISTS] name, … [CASCADE | RESTRICT]`.
    DropSchema {
        /// The schemas.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`: what is in them goes too.
        cascade: bool,
    },
    /// `ALTER SCHEMA name RENAME TO new`.
    RenameSchema {
        /// The schema.
        name: String,
        /// Its new name.
        to: String,
    },
    /// `ALTER SCHEMA name OWNER TO role`.
    SchemaOwner {
        /// The schema.
        name: String,
        /// Its new owner.
        owner: String,
    },
    /// `CREATE SEQUENCE [IF NOT EXISTS] name options` (issue #23).
    CreateSequence {
        /// Its name.
        name: String,
        /// Its options.
        options: Vec<crate::sequences::SeqOption>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `ALTER SEQUENCE [IF EXISTS] name …`.
    AlterSequence {
        /// Its name.
        name: String,
        /// What changes.
        action: crate::sequences::AlterSequence,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `DROP SEQUENCE [IF EXISTS] name, … [CASCADE | RESTRICT]`.
    DropSequence {
        /// Their names.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`: the defaults calling them dropped too.
        cascade: bool,
    },
    /// `DROP MODEL [IF EXISTS] name`.
    DropModel {
        /// Its name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `DROP SECRET [IF EXISTS] name`.
    DropSecret {
        /// Its name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `DROP TOKEN [IF EXISTS] name`.
    DropToken {
        /// The token.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `DROP ROLE [IF EXISTS] names`.
    DropRole {
        /// The roles.
        names: Vec<String>,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `GRANT roles TO members [WITH ADMIN OPTION]`.
    GrantRole {
        /// The roles granted.
        roles: Vec<String>,
        /// Who gets them.
        members: Vec<String>,
        /// `WITH ADMIN OPTION`.
        admin_option: bool,
        /// `WHEN (…)`: a condition on the session's connection.
        condition: Option<String>,
    },
    /// `REVOKE [ADMIN OPTION FOR] roles FROM members`.
    RevokeRole {
        /// The roles.
        roles: Vec<String>,
        /// From whom.
        members: Vec<String>,
        /// Only the admin option.
        admin_option_only: bool,
    },
    /// `SET ROLE name`, `SET ROLE NONE`, `RESET ROLE` (`None`).
    SetRole(Option<String>),
    /// `GRANT privileges ON objects TO grantees [WITH GRANT OPTION]`, or
    /// (`revoke`) `REVOKE [GRANT OPTION FOR] privileges ON objects FROM
    /// grantees`.
    Grant {
        /// The privileges.
        items: Vec<crate::privileges::Item>,
        /// The objects.
        target: crate::privileges::Target,
        /// Roles, or `public`.
        grantees: Vec<String>,
        /// `WITH GRANT OPTION`; for `REVOKE`, `GRANT OPTION FOR`.
        grant_option: bool,
        /// A `REVOKE`.
        revoke: bool,
    },
    /// `ALTER DEFAULT PRIVILEGES [FOR ROLE r] [IN SCHEMA s, …] GRANT |
    /// REVOKE … ON TABLES | FUNCTIONS …`.
    AlterDefaultPrivileges {
        /// What they are of.
        kind: crate::privileges::Kind,
        /// `FOR ROLE r` (`None`: the current role).
        for_role: Option<String>,
        /// `IN SCHEMA s, …` (none: in every schema).
        schemas: Vec<String>,
        /// The privileges (`None`: `ALL`).
        privileges: Option<u32>,
        /// Roles, or `public`.
        grantees: Vec<String>,
        /// `WITH GRANT OPTION` / `GRANT OPTION FOR`.
        grant_option: bool,
        /// A `REVOKE`.
        revoke: bool,
    },
    /// `ALTER TABLE t ENABLE | DISABLE ROW LEVEL SECURITY`, `… [NO] FORCE
    /// ROW LEVEL SECURITY`.
    SetRowSecurity {
        /// The table.
        table: String,
        /// `ENABLE` / `DISABLE`.
        enable: Option<bool>,
        /// `FORCE` / `NO FORCE`.
        force: Option<bool>,
    },
    /// `CREATE POLICY …` (validated when run).
    CreatePolicy(crate::policies::Policy),
    /// Of triggers and event triggers.
    Trigger(crate::triggers::Change),
    /// Of schedules.
    Schedule(Box<crate::schedules::Change>),
    /// Of the server's databases.
    Database(crate::databases::Change),
    /// `DROP POLICY [IF EXISTS] name ON table`.
    DropPolicy {
        /// The policy.
        name: String,
        /// Its table.
        table: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `CREATE TYPE name AS ENUM (labels)`.
    CreateEnum {
        /// The type's name.
        name: String,
        /// Its labels, in order.
        labels: Vec<String>,
    },
    /// `CREATE TYPE name AS (attributes)`.
    CreateComposite {
        /// The type.
        name: String,
        /// Its attributes.
        attributes: Vec<crate::composites::NewAttribute>,
    },
    /// `PREPARE name [(types)] AS statement` ([`crate::prepared`]).
    Prepare {
        /// Its name.
        name: String,
        /// Its parameters' types, as many as are said.
        types: Vec<SqlType>,
        /// The statement …
        statement: Box<Statement>,
        /// … and its text.
        text: String,
    },
    /// `EXECUTE name [(arguments)]`.
    Execute {
        /// The prepared statement.
        name: String,
        /// The parameters' values …
        args: Vec<Expr>,
        /// … and their text.
        text: String,
    },
    /// `DEALLOCATE [PREPARE] name | ALL`.
    Deallocate(Option<String>),
    /// `LISTEN channel`.
    Listen(String),
    /// `UNLISTEN channel | *`.
    Unlisten(Option<String>),
    /// `NOTIFY channel [, 'payload']`.
    Notify {
        /// The channel.
        channel: String,
        /// What it says.
        payload: String,
    },
    /// `NOTIFICATIONS [WAIT ms]`: what came on the session's channels.
    Notifications(Option<Wait>),
    /// `CREATE [OR REPLACE] FUNCTION | PROCEDURE` ([`crate::routines`]).
    CreateRoutine(Box<crate::routines::CreateRoutine>),
    /// `ALTER FUNCTION | PROCEDURE | ROUTINE`.
    AlterRoutine {
        /// The routine.
        routine: crate::routines::Naming,
        /// What changes.
        change: crate::routines::RoutineChange,
    },
    /// `DROP FUNCTION | PROCEDURE | ROUTINE [IF EXISTS] name [(types)], …
    /// [CASCADE | RESTRICT]`.
    DropRoutine {
        /// The routines.
        routines: Vec<crate::routines::Naming>,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`.
        cascade: bool,
    },
    /// `COMMENT ON FUNCTION | PROCEDURE | ROUTINE name [(types)] IS …`.
    CommentRoutine {
        /// The routine.
        routine: crate::routines::Naming,
        /// The comment (`None`: no longer any).
        text: Option<String>,
    },
    /// `CALL procedure(arguments)`.
    Call {
        /// The procedure.
        name: String,
        /// Its arguments ([`Expr::marked`]).
        args: Vec<Expr>,
    },
    /// `DO [LANGUAGE language] body`: a routine's body run once.
    Do {
        /// The language (`plpgsql` unless said).
        language: String,
        /// The body.
        body: String,
    },
    /// `CREATE DOMAIN` ([`crate::usertypes`]).
    CreateDomain(Box<crate::usertypes::CreateDomain>),
    /// `ALTER DOMAIN name change`.
    AlterDomain {
        /// The domain.
        name: String,
        /// What changes.
        change: crate::usertypes::DomainChange,
    },
    /// `COMMENT ON DOMAIN | TYPE name IS …`.
    CommentType {
        /// The type.
        name: String,
        /// The comment (`None`: no longer any).
        text: Option<String>,
    },
    /// `DROP TYPE | DOMAIN [IF EXISTS] name, … [CASCADE | RESTRICT]`.
    DropType {
        /// The types' names.
        names: Vec<String>,
        /// `DROP DOMAIN`: another type is refused.
        domain: bool,
        /// `CASCADE`: the columns that have it too.
        cascade: bool,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ALTER TYPE name …`: teaching a type, or making it forget.
    AlterType {
        /// The type's name.
        type_name: String,
        /// What changes.
        action: TypeAction,
    },
    /// `CREATE STATISTICS [IF NOT EXISTS] name [(kinds)] ON a, b, … FROM t`:
    /// statistics of those columns together ([`crate::stats`]).
    CreateStatistics {
        /// Name.
        name: String,
        /// Table.
        table: String,
        /// Columns.
        columns: Vec<String>,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
    },
    /// `CREATE PROPERTY GRAPH name VERTEX TABLES (…) [EDGE TABLES (…)]`
    /// (SQL/PGQ, PLAN.md §M14.34 G4).
    CreatePropertyGraph(Box<CreateGraph>),
    /// `DROP PROPERTY GRAPH [IF EXISTS] name`.
    DropPropertyGraph {
        /// Name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `DROP STATISTICS [IF EXISTS] name`.
    DropStatistics {
        /// Name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `DROP INDEX`.
    DropIndex {
        /// Index name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ALTER TABLE … ADD [COLUMN] [IF NOT EXISTS]`.
    AddColumn {
        /// Table.
        table: String,
        /// The new column.
        column: ColumnSpec,
        /// `IF NOT EXISTS`: a column of that name already there is no
        /// error (and is left as it is).
        if_not_exists: bool,
    },
    /// `ALTER TABLE … ADD [CONSTRAINT name] …`.
    AddConstraint {
        /// Table.
        table: String,
        /// The constraint.
        constraint: TableConstraint,
    },
    /// `ALTER TABLE … DROP CONSTRAINT [IF EXISTS] name`.
    DropConstraint {
        /// Table.
        table: String,
        /// Constraint name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `WITH … statement` where a CTE is an `INSERT`, `UPDATE` or
    /// `DELETE` (a data-modifying CTE), or the statement is one of them.
    /// (A query with only query CTEs is a [`Statement::Query`].)
    WithStatement {
        /// `WITH RECURSIVE`.
        recursive: bool,
        /// The CTEs, in order.
        ctes: Vec<StatementCte>,
        /// The statement: a query, `INSERT`, `UPDATE` or `DELETE`.
        body: Box<Statement>,
    },
    /// `INSERT`.
    Insert {
        /// Table.
        table: String,
        /// `AS alias`: the name the table goes by in `ON CONFLICT` and
        /// `RETURNING`.
        alias: Option<String>,
        /// Target columns, if listed.
        columns: Option<Vec<String>>,
        /// `OVERRIDING SYSTEM | USER VALUE`.
        overriding: Option<Overriding>,
        /// The rows.
        source: Query,
        /// `ON CONFLICT …`: what a row whose key is taken does instead.
        on_conflict: Option<Box<OnConflict>>,
        /// `RETURNING` items.
        returning: Vec<SelectItem>,
    },
    /// `UPDATE`.
    Update {
        /// Table.
        table: String,
        /// `UPDATE t [AS] alias`: what the statement calls it.
        alias: Option<String>,
        /// `SET column = expr`.
        assignments: Vec<(String, Expr)>,
        /// `FROM item, …`: other tables' rows, joined by the `WHERE`.
        from: Vec<TableRef>,
        /// `WHERE`.
        filter: Option<Expr>,
        /// `RETURNING` items.
        returning: Vec<SelectItem>,
    },
    /// `TRUNCATE [TABLE] name, … [CONTINUE | RESTART IDENTITY] [CASCADE |
    /// RESTRICT]`: every row deleted.
    Truncate {
        /// The tables.
        tables: Vec<String>,
        /// `ONLY` was written before one of them.
        only: bool,
        /// `CASCADE`: the tables referencing them by foreign keys too.
        cascade: bool,
        /// `RESTART IDENTITY`: the sequences their columns own restarted.
        restart: bool,
    },
    /// `MERGE INTO t [[AS] alias] USING source ON condition WHEN …`.
    Merge {
        /// Table.
        table: String,
        /// What the statement calls it.
        alias: Option<String>,
        /// The data source.
        source: Box<TableRef>,
        /// `ON`.
        on: Expr,
        /// The `WHEN` clauses, in order.
        clauses: Vec<MergeWhen>,
        /// `RETURNING` items.
        returning: Vec<SelectItem>,
    },
    /// `DELETE`.
    Delete {
        /// Table.
        table: String,
        /// `DELETE FROM t [AS] alias`: what the statement calls it.
        alias: Option<String>,
        /// `USING item, …`: other tables' rows, joined by the `WHERE`.
        using: Vec<TableRef>,
        /// `WHERE`.
        filter: Option<Expr>,
        /// `RETURNING` items.
        returning: Vec<SelectItem>,
    },
    /// A query.
    Query(Query),
    /// A query with a locking clause ([`Query::locking`]) at any level,
    /// a read for a write to come: run as a query, in a transaction that
    /// may write.
    Locking(Box<Query>),
    /// `BEGIN` / `START TRANSACTION`.
    Begin(TxnMode),
    /// `COMMIT` / `END`.
    Commit,
    /// `ROLLBACK`.
    Rollback,
    /// `SAVEPOINT name`.
    Savepoint(String),
    /// `ROLLBACK TO [SAVEPOINT] name`.
    RollbackTo(String),
    /// `RELEASE [SAVEPOINT] name`.
    Release(String),
    /// `SET TRANSACTION …`.
    SetTransaction(TxnMode),
    /// `SET SESSION CHARACTERISTICS AS TRANSACTION …`: the session's
    /// defaults, those given.
    SetCharacteristics(TxnMode),
    /// `SET CONSTRAINTS { ALL | names } { DEFERRED | IMMEDIATE }`.
    SetConstraints {
        /// The constraints, each with the schema given (`None`: all).
        names: Option<Vec<(Option<String>, String)>>,
        /// `DEFERRED`.
        deferred: bool,
    },
    /// `SET name = value`.
    Set {
        /// Variable.
        name: String,
        /// Value, as text.
        value: String,
    },
    /// `SET [LOCAL] search_path = …`, `RESET search_path` — the
    /// transaction's, as in PostgreSQL: a rollback undoes it.
    SetPath {
        /// The path as [`crate::schemas::path_text`] writes it; `None`: the
        /// default.
        path: Option<String>,
        /// `LOCAL`: until the transaction ends.
        local: bool,
    },
    /// `RESET name`, `RESET ALL` (`None`).
    Reset(Option<String>),
    /// `DISCARD ALL`: the session as its login left it — what a pool runs
    /// before it lends a connection again ([`crate::session::Session::discard_all`]).
    DiscardAll,
    /// `SHOW name`.
    Show(String),
    /// `EXPLAIN [ANALYZE]`.
    Explain(Box<Statement>, ExplainOptions),
    /// `ANALYZE [table]`.
    Analyze(Option<String>),
    /// `VACUUM [options] [table, …]`: the database's maintenance (versions
    /// no snapshot sees removed, committed intents made versions) — of all
    /// of it, whatever tables are named; with `ANALYZE` (PostgreSQL's
    /// `VACUUM ANALYZE t` or `VACUUM (ANALYZE) t`) then `ANALYZE` of the
    /// tables named (`tables` empty: of every table).
    Vacuum {
        /// Whether `ANALYZE` follows.
        analyze: bool,
        /// The tables named.
        tables: Vec<String>,
    },
    /// `CHECKPOINT`: what the log holds is in the data files after it, and
    /// the log is let go of (gh #80).
    Checkpoint,
    /// `ROTATE KEY data` (PLAN.md §M14.30 K3f): a new key for the
    /// database's files, the old one's pages sealed again in the
    /// background ([`crate::keys::rotate`]).
    RotateKey {
        /// The data key's purpose (`data`).
        purpose: String,
    },
    /// `BACKUP [FULL] TO 'repo' [KEEP n]` (PLAN.md §M14.24 R6, §M14.18
    /// O3): the database as one snapshot saw it, into a repository of
    /// backups on the server — what changed since its last backup, or all
    /// of it; with `KEEP`, the repository's last `n` full backups kept
    /// (with the incremental ones after them), the older removed.
    Backup {
        /// The repository: an absolute path, or a module's URL.
        to: String,
        /// `FULL`: all of it, a new chain.
        full: bool,
        /// `KEEP n`: the full backups kept.
        keep: Option<u64>,
    },
    /// `ANALYZE QUERY <statement>`: the linter's findings.
    Lint(Box<Statement>),
    /// `CREATE BRANCH name [FROM parent]` (PLAN.md §M14.13): a branch of
    /// the database — of the session's branch, or `parent` — as it is now.
    CreateBranch {
        /// Its name.
        name: String,
        /// The branch it is made from (`None`: the session's).
        from: Option<String>,
        /// `AS OF …`: as that branch was then (B4).
        as_of: Option<AsOf>,
    },
    /// `DROP BRANCH [IF EXISTS] name`.
    DropBranch {
        /// Its name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ALTER BRANCH name RESET`: its parent as it is now.
    ResetBranch {
        /// Its name.
        name: String,
    },
    /// `SUMMARIZE t` or `SUMMARIZE <query>` (DuckDB's): one row a column
    /// of the source, the query's text (`SELECT * FROM t` for a table).
    Summarize(String),
    /// `DESCRIBE <statement>`: its parameters' types and its result
    /// columns' names, types and whether they may be `NULL`, without
    /// running it (PLAN.md §M14.16 M6).
    Describe(Box<Statement>),
    /// `COPY t [(columns)] FROM STDIN [WITH (options)]`.
    Copy {
        /// The table.
        table: String,
        /// The columns the data holds (`None`: every column, in order).
        columns: Option<Vec<String>>,
        /// How the data is written.
        options: CopyOptions,
    },
    /// `COPY t [(columns)] | (query) TO STDOUT [options]`: the rows as
    /// text or CSV, to the client.
    CopyTo {
        /// What is copied.
        source: CopySource,
        /// How the data is written.
        options: CopyOptions,
    },
    /// `COMMENT ON TABLE t | COLUMN t.c IS 'text' | NULL`.
    Comment {
        /// The table.
        table: String,
        /// The column (`None`: the table itself).
        column: Option<String>,
        /// The comment (`None`: removed).
        text: Option<String>,
    },
}

/// What `COPY … TO` copies.
#[derive(Clone, Debug, PartialEq)]
pub enum CopySource {
    /// A table's columns (`None`: every column, in order).
    Table {
        /// The table.
        table: String,
        /// The columns.
        columns: Option<Vec<String>>,
    },
    /// A query's rows.
    Query(Box<Query>),
}

/// How `COPY`'s data is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOptions {
    /// `text` (PostgreSQL's: tab-separated, `\N` for NULL, backslash
    /// escapes) or `csv`.
    pub csv: bool,
    /// The first line names the columns (skipped by `FROM`, written by
    /// `TO`).
    pub header: bool,
    /// Between fields (a tab for text, `,` for CSV).
    pub delimiter: u8,
    /// What a NULL is written as (`\N` for text, an unquoted empty field
    /// for CSV).
    pub null: String,
    /// CSV's quote (`"`).
    pub quote: u8,
    /// CSV's escape within quotes (the quote itself).
    pub escape: u8,
}

impl Default for CopyOptions {
    fn default() -> Self {
        CopyOptions {
            csv: false,
            header: false,
            delimiter: b'\t',
            null: "\\N".into(),
            quote: b'"',
            escape: b'"',
        }
    }
}

/// `EXPLAIN`'s options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExplainOptions {
    /// Run the statement and show what each node did.
    pub analyze: bool,
    /// With `analyze`: time each node.
    pub timing: bool,
}

impl Default for ExplainOptions {
    fn default() -> Self {
        Self {
            analyze: false,
            timing: true,
        }
    }
}

/// What `ALTER STREAM` changes.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterStream {
    /// `SET (retention = …, max_entries = …)`.
    Set(Vec<(String, String)>),
    /// `RESET (retention, max_entries)`.
    Reset(Vec<String>),
    /// `SEEK GROUP g TO n`: the group's position set to `n`.
    Seek {
        /// The group.
        group: String,
        /// The position: the last `seq` consumed.
        to: i64,
    },
    /// `DROP GROUP g`: the group forgotten.
    DropGroup(String),
}

/// `LIKE source [INCLUDING | EXCLUDING part …]` among a new table's
/// columns.
#[derive(Clone, Debug, PartialEq)]
pub struct Like {
    /// How many of the columns written stand before it.
    pub at: usize,
    /// The table, view or foreign table whose columns are taken.
    pub source: String,
    /// What is taken with them ([`crate::like`]'s bits).
    pub parts: u32,
}

/// What `ALTER COLLECTION` changes.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterCollection {
    /// `SET (schema = '…')`: its documents' JSON Schema.
    SetSchema(String),
    /// `RESET (schema)`: none.
    ResetSchema,
    /// `RENAME TO name`.
    Rename(String),
}

/// `ON CONFLICT [target] DO …` of an `INSERT` (PostgreSQL's upsert).
#[derive(Clone, Debug, PartialEq)]
pub struct OnConflict {
    /// Which unique keys' conflicts it is about.
    pub target: ConflictTarget,
    /// What is done with a row whose key is taken.
    pub action: ConflictAction,
}

/// The keys an `ON CONFLICT` is about: its arbiters.
#[derive(Clone, Debug, PartialEq)]
pub enum ConflictTarget {
    /// None named: every unique key (`DO NOTHING` only).
    Any,
    /// `(col | (expr), …) [WHERE predicate]`: the unique indexes whose
    /// key parts are these — a partial one where the predicate implies
    /// its own.
    Parts {
        /// The key parts: a column's name or an expression.
        parts: Vec<Expr>,
        /// `WHERE predicate`.
        filter: Option<Expr>,
    },
    /// `ON CONSTRAINT name`: a primary key's or unique constraint's.
    Constraint(String),
}

/// What an `ON CONFLICT` does with a row whose key is taken.
#[derive(Clone, Debug, PartialEq)]
pub enum ConflictAction {
    /// `DO NOTHING`: the row is not inserted.
    Nothing,
    /// `DO UPDATE SET … [WHERE …]`: the row there is updated instead —
    /// the proposed row read as `excluded`.
    Update {
        /// `SET column = expr`.
        assignments: Vec<(String, Expr)>,
        /// `WHERE`: the row is updated only where it holds.
        filter: Option<Expr>,
    },
}

/// Which rows a `MERGE`'s `WHEN` is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeKind {
    /// `MATCHED`: a target's row and a source row that match.
    Matched,
    /// `NOT MATCHED [BY TARGET]`: a source row matching none.
    NotMatched,
    /// `NOT MATCHED BY SOURCE`: a target's row matching none.
    NotMatchedBySource,
}

/// `WHEN … [AND condition] THEN action`.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeWhen {
    /// Which rows.
    pub kind: MergeKind,
    /// `AND condition`.
    pub condition: Option<Expr>,
    /// `THEN`.
    pub action: MergeAction,
}

/// What a `MERGE` does with a row.
#[derive(Clone, Debug, PartialEq)]
pub enum MergeAction {
    /// `DO NOTHING`.
    Nothing,
    /// `DELETE`.
    Delete,
    /// `UPDATE SET …`.
    Update(Vec<(String, Expr)>),
    /// `INSERT [(columns)] VALUES (…) | DEFAULT VALUES`.
    Insert {
        /// Target columns.
        columns: Option<Vec<String>>,
        /// `OVERRIDING SYSTEM | USER VALUE`.
        overriding: Option<Overriding>,
        /// The values (`None`: `DEFAULT VALUES`).
        values: Option<Vec<Expr>>,
    },
}

/// Transaction characteristics.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TxnMode {
    /// `ISOLATION LEVEL …`, if given.
    pub isolation: Option<IsolationLevel>,
    /// `READ ONLY` (`Some(true)`) / `READ WRITE` (`Some(false)`).
    pub read_only: Option<bool>,
    /// `AS OF …`: a read-only transaction at a past snapshot (PLAN.md
    /// §M14.14).
    pub as_of: Option<AsOf>,
}

/// A past snapshot, as named (PLAN.md §M14.14).
#[derive(Clone, Debug, PartialEq)]
pub enum AsOf {
    /// `AS OF TIMESTAMP expr` (or `AS OF SYSTEM TIME expr`): the last
    /// commit at or before a time.
    Time(Expr),
    /// `AS OF COMMIT expr`: a commit's timestamp.
    Commit(Expr),
}

/// An isolation level as written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolationLevel {
    /// `READ UNCOMMITTED` / `READ COMMITTED` / `REPEATABLE READ` — all run as
    /// snapshot isolation (stronger than asked, as the standard allows).
    Snapshot,
    /// `SERIALIZABLE`.
    Serializable,
}

/// A column definition.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSpec {
    /// Name.
    pub name: String,
    /// Type.
    pub ty: SqlType,
    /// `VARCHAR(n)`.
    pub max_len: Option<u32>,
    /// `NUMERIC(precision, scale)`.
    pub numeric: Option<(u32, u32)>,
    /// `NOT NULL` (or `PRIMARY KEY`).
    pub not_null: bool,
    /// `PRIMARY KEY` on the column.
    pub primary_key: bool,
    /// The name given to it: `CONSTRAINT name PRIMARY KEY`.
    pub primary_key_name: Option<String>,
    /// `UNIQUE` on the column.
    pub unique: bool,
    /// The name given to it.
    pub unique_name: Option<String>,
    /// `DEFAULT expr`, as SQL text.
    pub default: Option<String>,
    /// Each `[CONSTRAINT name] CHECK (expr)` on the column: its name, and
    /// the expression as SQL text.
    pub checks: Vec<(Option<String>, String)>,
    /// `[CONSTRAINT name] REFERENCES …` on the column.
    pub references: Option<(Option<String>, References)>,
    /// `GENERATED …`: how the column's value is made.
    pub generated: Option<Generated>,
    /// `serial` or `GENERATED … AS IDENTITY`: values from a sequence of
    /// its own.
    pub auto: Option<Auto>,
}

/// A column's values from a sequence of its own.
#[derive(Clone, Debug, PartialEq)]
pub enum Auto {
    /// `serial`, `bigserial`, `smallserial`: a default calling it.
    Serial,
    /// `GENERATED ALWAYS | BY DEFAULT AS IDENTITY [(options)]`.
    Identity {
        /// `ALWAYS`.
        always: bool,
        /// `SEQUENCE NAME name`.
        name: Option<String>,
        /// The sequence's options.
        options: Vec<crate::sequences::SeqOption>,
    },
}

/// `OVERRIDING … VALUE` of an `INSERT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overriding {
    /// `SYSTEM VALUE`: the values given for `ALWAYS` identity columns
    /// taken.
    System,
    /// `USER VALUE`: the values given for identity columns ignored.
    User,
}

/// How a generated column's value is made.
#[derive(Clone, Debug, PartialEq)]
pub enum Generated {
    /// `GENERATED ALWAYS AS (expr) STORED`: the expression (SQL text over
    /// the row's other columns), computed on every write of the row.
    Stored(String),
    /// `GENERATED BY EMBEDDING (expr) USING model`: the vector of the
    /// text the expression (SQL text) gives, made by `model` in the
    /// background (PLAN.md §M14.22 E4).
    Embedding {
        /// The source text's expression.
        source: String,
        /// The model.
        model: String,
        /// The models it has had before this one (0 at first; §M14.22 E5).
        version: u32,
        /// The model it is moving to (`ALTER … SET MODEL`), while the new
        /// vectors are made beside the column.
        next: Option<String>,
    },
}

impl Generated {
    /// The expression (SQL text) the column is made from.
    pub fn expr(&self) -> &str {
        match self {
            Generated::Stored(e) => e,
            Generated::Embedding { source, .. } => source,
        }
    }

    /// The model an embedding column is moving to.
    pub fn next_model(&self) -> Option<&str> {
        match self {
            Generated::Embedding { next, .. } => next.as_deref(),
            Generated::Stored(_) => None,
        }
    }

    /// The model of an embedding column.
    pub fn model(&self) -> Option<&str> {
        match self {
            Generated::Stored(_) => None,
            Generated::Embedding { model, .. } => Some(model),
        }
    }

    /// `stored` or `embedding` (as `nc_catalog.columns` shows it).
    pub fn kind(&self) -> &'static str {
        match self {
            Generated::Stored(_) => "stored",
            Generated::Embedding { .. } => "embedding",
        }
    }
}

/// `REFERENCES table [(columns)] [ON DELETE …] [ON UPDATE …]`.
#[derive(Clone, Debug, PartialEq)]
pub struct References {
    /// The referenced table.
    pub table: String,
    /// The referenced columns (empty: its primary key).
    pub columns: Vec<String>,
    /// `ON DELETE`.
    pub on_delete: FkAction,
    /// `ON UPDATE`.
    pub on_update: FkAction,
    /// `DEFERRABLE`: its check may wait for the commit.
    pub deferrable: bool,
    /// `INITIALLY DEFERRED`: it waits unless `SET CONSTRAINTS` says not.
    pub deferred: bool,
    /// `NOT VALID`: the rows there are not checked.
    pub not_valid: bool,
}

/// What a foreign key does when the referenced row goes away or changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FkAction {
    /// Fail at the end of the statement (the default).
    #[default]
    NoAction,
    /// Fail.
    Restrict,
    /// Delete the referencing rows / update their columns too.
    Cascade,
    /// Set the referencing columns to NULL.
    SetNull,
    /// Set the referencing columns to their defaults.
    SetDefault,
}

impl FkAction {
    /// The SQL words.
    pub fn sql(self) -> &'static str {
        match self {
            FkAction::NoAction => "NO ACTION",
            FkAction::Restrict => "RESTRICT",
            FkAction::Cascade => "CASCADE",
            FkAction::SetNull => "SET NULL",
            FkAction::SetDefault => "SET DEFAULT",
        }
    }
}

/// A table constraint.
#[derive(Clone, Debug, PartialEq)]
pub enum TableConstraint {
    /// `PRIMARY KEY (cols)`.
    PrimaryKey(Option<String>, Vec<String>),
    /// `UNIQUE (cols)`.
    Unique(Option<String>, Vec<String>),
    /// `CHECK (expr) [NOT VALID]`: its name, its text, whether the rows
    /// there are left unchecked.
    Check(Option<String>, String, bool),
    /// `FOREIGN KEY (cols) REFERENCES …`.
    ForeignKey {
        /// Name.
        name: Option<String>,
        /// The referencing columns.
        columns: Vec<String>,
        /// What they reference.
        references: References,
    },
}

/// A query: a body with ordering and limits.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    /// `WITH …`: common table expressions.
    pub with: Option<With>,
    /// The rows.
    pub body: SetExpr,
    /// `ORDER BY`.
    pub order_by: Vec<OrderItem>,
    /// `LIMIT`.
    pub limit: Option<Expr>,
    /// `OFFSET`.
    pub offset: Option<Expr>,
    /// `FOR UPDATE …`, each as written: a locking read.
    pub locking: Vec<Locking>,
}

/// A locking clause: `FOR { UPDATE | NO KEY UPDATE | SHARE | KEY SHARE }
/// [OF name, …] [NOWAIT | SKIP LOCKED]`.
#[derive(Clone, Debug, PartialEq)]
pub struct Locking {
    /// How strongly.
    pub strength: crate::claims::Strength,
    /// The items of `FROM` it names; empty: all of them.
    pub of: Vec<String>,
    /// What it does about a row another transaction holds.
    pub wait: LockWait,
}

/// What a locking read does about a row another transaction holds, the
/// one that prevails over the others last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockWait {
    /// Goes on (PostgreSQL waits): one of the two fails at its commit.
    Block,
    /// `SKIP LOCKED`: passes it over.
    Skip,
    /// `NOWAIT`: fails.
    Nowait,
}

/// A `WITH` clause.
#[derive(Clone, Debug, PartialEq)]
pub struct With {
    /// `WITH RECURSIVE`: a CTE may refer to itself.
    pub recursive: bool,
    /// The CTEs, in order (each sees the ones before it).
    pub ctes: Vec<Cte>,
}

/// A CTE of a [`Statement::WithStatement`].
#[derive(Clone, Debug, PartialEq)]
pub enum StatementCte {
    /// A query.
    Query(Cte),
    /// `name [(columns)] AS (INSERT | UPDATE | DELETE …)`.
    Modifying {
        /// Name.
        name: String,
        /// Column aliases.
        columns: Vec<String>,
        /// The statement.
        statement: Box<Statement>,
    },
}

/// A common table expression: `name [(columns)] AS (query)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Cte {
    /// Name.
    pub name: String,
    /// Column aliases.
    pub columns: Vec<String>,
    /// The query.
    pub query: Box<Query>,
    /// `SEARCH DEPTH | BREADTH FIRST BY … SET …` (a recursive one).
    pub search: Option<CteSearch>,
    /// `CYCLE … SET … [TO … DEFAULT …] USING …` (a recursive one).
    pub cycle: Option<Box<CteCycle>>,
    /// `USING KEY (…)` (a recursive one, PLAN.md §M14.34 G3): its rows
    /// kept by key, a round's row replacing the one with its key.
    pub key: Option<Vec<CteKey>>,
}

/// An item of `USING KEY (…)`: a key column, or a payload column and how
/// a key's rows combine in it (`min(c)`, `max(c)`, `sum(c)`; others take
/// the last).
#[derive(Clone, Debug, PartialEq)]
pub struct CteKey {
    /// The column.
    pub column: String,
    /// `min`, `max` or `sum` (a payload column), or none (a key column).
    pub agg: Option<String>,
}

/// `SEARCH DEPTH | BREADTH FIRST BY columns SET column`: a column ordering
/// a recursive query's rows depth or breadth first.
#[derive(Clone, Debug, PartialEq)]
pub struct CteSearch {
    /// `BREADTH FIRST` (else `DEPTH FIRST`).
    pub breadth: bool,
    /// The columns a row is known by.
    pub by: Vec<String>,
    /// The column added.
    pub set: String,
}

/// `CYCLE columns SET mark [TO value DEFAULT value] USING path`: a row
/// that repeats one on its path marked, and not followed further.
#[derive(Clone, Debug, PartialEq)]
pub struct CteCycle {
    /// The columns a row is known by.
    pub columns: Vec<String>,
    /// The mark column added.
    pub set: String,
    /// The mark of a cycle (`TRUE`).
    pub to: Expr,
    /// The mark otherwise (`FALSE`).
    pub default: Expr,
    /// The path column added.
    pub using: String,
}

/// A query body.
#[derive(Clone, Debug, PartialEq)]
pub enum SetExpr {
    /// `SELECT`.
    Select(Box<Select>),
    /// `VALUES (…), (…)`.
    Values(Vec<Vec<Expr>>),
    /// `left UNION | EXCEPT | INTERSECT [ALL] right`.
    SetOp {
        /// Which.
        op: SetOp,
        /// Left side.
        left: Box<SetExpr>,
        /// Right side.
        right: Box<SetExpr>,
        /// `ALL`: keep duplicates.
        all: bool,
    },
}

/// A set operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOp {
    /// `UNION`: rows of either side.
    Union,
    /// `EXCEPT`: rows of the left side not on the right.
    Except,
    /// `INTERSECT`: rows on both sides.
    Intersect,
}

impl SetOp {
    /// The SQL keyword.
    pub fn keyword(self) -> &'static str {
        match self {
            SetOp::Union => "UNION",
            SetOp::Except => "EXCEPT",
            SetOp::Intersect => "INTERSECT",
        }
    }
}

/// A `SELECT`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Select {
    /// `DISTINCT`.
    pub distinct: bool,
    /// `DISTINCT ON (…)`: the first row of each of its keys' values, in the
    /// query's order (§M17 TS7).
    pub distinct_on: Vec<Expr>,
    /// The select list.
    pub items: Vec<SelectItem>,
    /// `FROM` (comma-separated items are cross joined).
    pub from: Vec<TableRef>,
    /// `WHERE`.
    pub filter: Option<Expr>,
    /// `GROUP BY`: its keys (with grouping sets, every key any set has).
    pub group_by: Vec<Expr>,
    /// `GROUPING SETS`, `ROLLUP`, `CUBE`, `()`: the sets, each its keys'
    /// positions in `group_by` (`None`: one grouping by all of them).
    pub grouping_sets: Option<Vec<Vec<usize>>>,
    /// `HAVING`.
    pub having: Option<Expr>,
    /// `WINDOW name AS (…)`, in order.
    pub windows: Vec<(String, WindowSpec)>,
}

/// A window: `OVER (…)`'s contents, or a `WINDOW` clause's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowSpec {
    /// A named window it refines (`OVER (w ORDER BY …)`).
    pub base: Option<String>,
    /// `PARTITION BY`.
    pub partition: Vec<Expr>,
    /// `ORDER BY`.
    pub order: Vec<OrderItem>,
    /// The frame clause.
    pub frame: Option<Frame>,
}

/// A window frame: `ROWS | RANGE | GROUPS BETWEEN start AND end
/// [EXCLUDE …]`.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// How the bounds count.
    pub units: FrameUnits,
    /// The first row's bound.
    pub start: FrameBound,
    /// The last row's bound (`CURRENT ROW` when only a start is given).
    pub end: FrameBound,
    /// `EXCLUDE`.
    pub exclude: FrameExclude,
}

/// What a frame's offsets count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameUnits {
    /// Rows.
    Rows,
    /// Values of the (one) ordering column.
    Range,
    /// Peer groups.
    Groups,
}

/// A frame bound.
#[derive(Clone, Debug, PartialEq)]
pub enum FrameBound {
    /// `UNBOUNDED PRECEDING`.
    UnboundedPreceding,
    /// `offset PRECEDING`.
    Preceding(Box<Expr>),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `offset FOLLOWING`.
    Following(Box<Expr>),
    /// `UNBOUNDED FOLLOWING`.
    UnboundedFollowing,
}

/// `EXCLUDE`: rows of the frame left out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameExclude {
    /// `EXCLUDE NO OTHERS` (the default).
    #[default]
    NoOthers,
    /// `EXCLUDE CURRENT ROW`.
    CurrentRow,
    /// `EXCLUDE GROUP`: the row and its peers.
    Group,
    /// `EXCLUDE TIES`: the row's peers, not the row.
    Ties,
}

/// `OVER name` or `OVER (…)`.
#[derive(Clone, Debug, PartialEq)]
pub enum Over {
    /// A `WINDOW` clause's window, by name.
    Named(String),
    /// A window written out.
    Spec(WindowSpec),
}

/// An item of a select list.
#[derive(Clone, Debug, PartialEq)]
pub enum SelectItem {
    /// `*`.
    Wildcard,
    /// `t.*`.
    QualifiedWildcard(String),
    /// `(expr).*`: a composite value's fields.
    Fields(Expr),
    /// `expr [AS alias]`.
    Expr {
        /// The expression.
        expr: Expr,
        /// The alias.
        alias: Option<String>,
    },
}

/// `TABLESAMPLE method (args) [REPEATABLE (seed)]` after a table.
#[derive(Clone, Debug, PartialEq)]
pub struct TableSample {
    /// The method's name, lowercase (`bernoulli`, `system`).
    pub method: String,
    /// Its arguments (the percentage).
    pub args: Vec<Expr>,
    /// `REPEATABLE (seed)`.
    pub seed: Option<Expr>,
}

/// A `FROM` item.
#[derive(Clone, Debug, PartialEq)]
pub enum TableRef {
    /// A table.
    Table {
        /// `schema.` before the name.
        schema: Option<String>,
        /// Name.
        name: String,
        /// Alias.
        alias: Option<String>,
        /// Column aliases: `AS alias (a, b)` renames the first columns.
        columns: Vec<String>,
        /// `TABLESAMPLE method (args) [REPEATABLE (seed)]`.
        sample: Option<TableSample>,
        /// `AS OF TIMESTAMP | COMMIT expr` (or SQL:2011's `FOR SYSTEM_TIME
        /// AS OF expr`): the table as it was then (PLAN.md §M14.14).
        as_of: Option<Box<AsOf>>,
    },
    /// `database.schema.t`: a table of another database of this server, or
    /// of this one by its whole name (PLAN.md §M30 A8).
    Beside {
        /// The database.
        database: String,
        /// The rest: a [`TableRef::Table`] with its schema.
        table: Box<TableRef>,
    },
    /// `(query) AS alias [(columns)]`.
    Subquery {
        /// The query.
        query: Box<Query>,
        /// Alias.
        alias: String,
        /// Column aliases.
        columns: Vec<String>,
    },
    /// A function in `FROM`: `generate_series(1, 3) [WITH ORDINALITY] [AS]
    /// alias [(columns)]`.
    Function {
        /// Name, lowercase.
        name: String,
        /// Arguments (they may refer to enclosing queries).
        args: Vec<Expr>,
        /// `WITH ORDINALITY`: a row-number column after the others.
        ordinality: bool,
        /// Alias.
        alias: Option<String>,
        /// Column aliases.
        columns: Vec<String>,
        /// Named arguments, `name => value` (a file read's options:
        /// `read_csv('x.csv', delimiter => ';')`, PLAN.md §M24).
        named: Vec<(String, Expr)>,
    },
    /// `LATERAL` before a subquery or a function: it may read the `FROM`
    /// items before it (a join's left side), and runs for each of their
    /// rows.
    Lateral(Box<TableRef>),
    /// `GRAPH_TABLE (…)` (SQL/PGQ).
    GraphTable(Box<GraphTable>),
    /// A graph algorithm's call: `graph_pagerank(g, damping => 0.9)`
    /// (§M17 GR1).
    GraphCall(Box<GraphCall>),
    /// A join.
    Join {
        /// Left side.
        left: Box<TableRef>,
        /// Right side.
        right: Box<TableRef>,
        /// Kind.
        kind: JoinKind,
        /// `ON` condition (none for `CROSS JOIN` and `USING`).
        on: Option<Expr>,
        /// `USING (columns)`: equal columns, resolved by the binder.
        using: Vec<String>,
        /// `NATURAL`: `USING` every column name both sides have.
        natural: bool,
    },
}

/// `CREATE PROPERTY GRAPH` (SQL/PGQ): a graph over tables — its vertices
/// rows of the vertex tables, its edges rows of the edge tables, each
/// joining a source and a destination vertex by keys.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateGraph {
    /// Name.
    pub name: String,
    /// `VERTEX TABLES (…)`.
    pub vertices: Vec<GraphElementDef>,
    /// `EDGE TABLES (…)`.
    pub edges: Vec<GraphElementDef>,
}

/// A vertex or edge table of a [`CreateGraph`]: `table [AS alias] [KEY
/// (columns)] [SOURCE … DESTINATION …] [labels and properties]`.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphElementDef {
    /// The table.
    pub table: String,
    /// `AS alias` (else the table's name).
    pub alias: Option<String>,
    /// `KEY (columns)` (else the primary key).
    pub key: Option<Vec<String>>,
    /// An edge's `SOURCE`.
    pub source: Option<GraphEndpointDef>,
    /// An edge's `DESTINATION`.
    pub destination: Option<GraphEndpointDef>,
    /// `LABEL l [properties]` / `DEFAULT LABEL [properties]`, or the
    /// properties alone (the default label's); none: the default label
    /// with every column.
    pub labels: Vec<GraphLabelDef>,
}

/// `SOURCE | DESTINATION [KEY (columns) REFERENCES] vertex [(columns)]`.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphEndpointDef {
    /// The edge table's columns (else its foreign key's to the vertex
    /// table).
    pub key: Option<Vec<String>>,
    /// The vertex table's alias.
    pub vertex: String,
    /// The vertex table's columns (else its key).
    pub references: Option<Vec<String>>,
}

/// A label of a graph element and its properties.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphLabelDef {
    /// `LABEL name`; `None`: `DEFAULT LABEL` (the alias).
    pub name: Option<String>,
    /// Its properties.
    pub properties: GraphProperties,
}

/// A label's properties.
#[derive(Clone, Debug, PartialEq)]
pub enum GraphProperties {
    /// `PROPERTIES ALL COLUMNS [EXCEPT (columns)]` (or nothing said).
    All {
        /// `EXCEPT (columns)`.
        except: Vec<String>,
    },
    /// `NO PROPERTIES`.
    None,
    /// `PROPERTIES (expr [AS name], …)`: each one's SQL text over the
    /// table's columns, and its name.
    List(Vec<(String, String)>),
}

/// `GRAPH_TABLE (g MATCH pattern [, pattern …] [WHERE cond] COLUMNS
/// (expr [AS name], …)) [AS] alias [(columns)]` (SQL/PGQ): the rows the
/// patterns match in property graph `g`.  Its expressions are kept as
/// their text: the query is rewritten as joins of the graph's tables
/// ([`crate::graphs`]) and parsed again.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphTable {
    /// The property graph.
    pub graph: String,
    /// The path patterns.
    pub paths: Vec<GraphPath>,
    /// `WHERE`'s text.
    pub filter: Option<String>,
    /// `COLUMNS`: each expression's text and name.
    pub columns: Vec<(String, String)>,
    /// Alias.
    pub alias: Option<String>,
    /// Column aliases.
    pub column_aliases: Vec<String>,
}

/// A graph algorithm in `FROM` (§M17 GR1): `graph_pagerank(g [, name =>
/// value, …])`.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphCall {
    /// The function, lowercase.
    pub function: String,
    /// The property graph.
    pub graph: String,
    /// The options, by name.
    pub args: Vec<(String, Expr)>,
    /// Alias.
    pub alias: Option<String>,
    /// Column aliases.
    pub columns: Vec<String>,
}

/// A path pattern: `[p =] [ANY SHORTEST] (v) -[e]-> (w) …`.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphPath {
    /// `p =`: the path's variable.
    pub var: Option<String>,
    /// Its search prefix: which of the matching paths are kept.
    pub search: PathSearch,
    /// Its mode: which walks are paths (§M17 GR3).
    pub mode: PathMode,
    /// Vertices and edges, in order (a vertex first and last, one between
    /// two edges).
    pub elements: Vec<GraphPattern>,
}

/// A path pattern's search prefix (SQL/PGQ).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathSearch {
    /// `ALL` (or none): every matching path.
    All,
    /// `ANY SHORTEST`: one of the fewest edges for each pair of ends.
    AnyShortest,
    /// `ALL SHORTEST`: every one of the fewest edges for each pair.
    AllShortest,
    /// `ANY [k]`: `k` paths for each pair (any: here the shortest).
    Any(u32),
    /// `SHORTEST k`: the `k` of fewest edges for each pair.
    Shortest(u32),
}

/// A path pattern's mode (SQL/PGQ).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathMode {
    /// `WALK` (or none): any walk.
    Walk,
    /// `TRAIL`: no edge twice.
    Trail,
    /// `ACYCLIC`: no vertex twice.
    Acyclic,
    /// `SIMPLE`: no vertex twice, but the first may be the last.
    Simple,
}

/// A vertex or edge pattern.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphPattern {
    /// Its variable.
    pub var: Option<String>,
    /// `IS labels` / `:labels`.
    pub label: Option<LabelExpr>,
    /// `WHERE`'s text inside it.
    pub filter: Option<String>,
    /// An edge's direction (`None`: a vertex).
    pub edge: Option<EdgeDirection>,
    /// An edge's `{m,n}` (`*` = `{0,}`, `+` = `{1,}`); `None` above: no
    /// bound.
    pub quantifier: Option<(u32, Option<u32>)>,
}

/// An edge pattern's direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeDirection {
    /// `-[ ]->`: source on the left.
    Right,
    /// `<-[ ]-`: source on the right.
    Left,
    /// `-[ ]-`: either.
    Any,
}

/// A label expression.
#[derive(Clone, Debug, PartialEq)]
pub enum LabelExpr {
    /// A label.
    Name(String),
    /// `%`: any label.
    Any,
    /// `!l`.
    Not(Box<LabelExpr>),
    /// `a & b`.
    And(Box<LabelExpr>, Box<LabelExpr>),
    /// `a | b`.
    Or(Box<LabelExpr>, Box<LabelExpr>),
}

/// A join kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    /// `[INNER] JOIN`, `CROSS JOIN`, `,`.
    Inner,
    /// `LEFT [OUTER] JOIN`.
    Left,
    /// `RIGHT [OUTER] JOIN`.
    Right,
    /// `FULL [OUTER] JOIN`.
    Full,
    /// `ASOF JOIN` (§M17 TS3).
    AsOf,
    /// `ASOF LEFT [OUTER] JOIN`.
    AsOfLeft,
}

/// An option of `CREATE ROLE` / `ALTER ROLE`.
#[derive(Clone, Debug, PartialEq)]
pub enum RoleOption {
    /// `SUPERUSER` / `NOSUPERUSER`.
    Superuser(bool),
    /// `LOGIN` / `NOLOGIN`.
    Login(bool),
    /// `INHERIT` / `NOINHERIT`.
    Inherit(bool),
    /// `CREATEROLE` / `NOCREATEROLE`.
    CreateRole(bool),
    /// `CREATEDB` / `NOCREATEDB`.
    CreateDb(bool),
    /// `REPLICATION` / `NOREPLICATION`.
    Replication(bool),
    /// `CONNECTION LIMIT n` (`-1`: none).
    ConnectionLimit(Option<u32>),
    /// `PASSWORD 'p'` / `PASSWORD NULL`.
    Password(Option<String>),
    /// `VALID UNTIL 'timestamp'` (`'infinity'`: never).
    ValidUntil(String),
    /// `IN ROLE r, …`: member of these from the start.
    InRole(Vec<String>),
}

/// The qualifier of the column that `SET col[i] = x` and `SET col.f = x`
/// change: the written table's, though another of the name is read too.
pub(crate) const ASSIGNED: &str = "\u{0}assigned";

/// What `ALTER TYPE` changes.
#[derive(Clone, Debug, PartialEq)]
pub enum TypeAction {
    /// `ADD ORDERING name BY mapping`: an ordering by a mapping of `value`
    /// into an ordered type.
    AddOrdering {
        /// Its name.
        name: String,
        /// The mapping, as SQL over `value`.
        mapping: String,
    },
    /// `ALTER ORDERING name BY mapping`: redefined (what uses it is
    /// rebuilt).
    AlterOrdering {
        /// Its name.
        name: String,
        /// The new mapping.
        mapping: String,
    },
    /// `DROP ORDERING [IF EXISTS] name [CASCADE]`.
    DropOrdering {
        /// Its name.
        name: String,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`: drop what uses it too.
        cascade: bool,
    },
    /// `ADD OPERATOR symbol (left, right) [RETURNS type] AS function`.
    AddOperator {
        /// The symbol (`<->`).
        symbol: String,
        /// The left operand's type.
        left: SqlType,
        /// The right operand's type.
        right: SqlType,
        /// The function it calls.
        function: String,
    },
    /// `DROP OPERATOR [IF EXISTS] symbol (left, right)`.
    DropOperator {
        /// The symbol.
        symbol: String,
        /// The left operand's type.
        left: SqlType,
        /// The right operand's type.
        right: SqlType,
        /// `IF EXISTS`.
        if_exists: bool,
    },
    /// `ADD CAST TO type AS function [EXPLICIT | ASSIGNMENT | IMPLICIT]`.
    AddCast {
        /// The target type.
        to: SqlType,
        /// The function converting.
        function: String,
        /// `ASSIGNMENT` 1, `IMPLICIT` 2, else 0.
        context: u8,
    },
    /// `UPGRADE`: every stored value rewritten in the type's current
    /// encoding version.
    Upgrade,
    /// A composite type's attributes.
    Attributes(Vec<crate::composites::AttributeChange>),
    /// `RENAME TO name`, `SET SCHEMA s` of an enum or a composite type:
    /// the engine's new name.
    Rename(String),
    /// `OWNER TO role`.
    Owner(String),
    /// An enum's `ADD VALUE [IF NOT EXISTS] label [BEFORE | AFTER label]`.
    AddValue {
        /// The new label.
        label: String,
        /// `IF NOT EXISTS`.
        if_not_exists: bool,
        /// Where it goes.
        place: crate::enums::Place,
    },
    /// An enum's `RENAME VALUE from TO to`.
    RenameValue {
        /// The label now.
        from: String,
        /// Its new text.
        to: String,
    },
    /// `DROP CAST [IF EXISTS] TO type`.
    DropCast {
        /// The target type.
        to: SqlType,
        /// `IF EXISTS`.
        if_exists: bool,
    },
}

/// An `ORDER BY` item.
#[derive(Clone, Debug, PartialEq)]
pub struct OrderItem {
    /// The expression.
    pub expr: Expr,
    /// `DESC`.
    pub desc: bool,
    /// `NULLS FIRST` / `NULLS LAST`, if given.
    pub nulls_first: Option<bool>,
    /// `USING ordering`: sort in a taught ordering of the type.
    pub using: Option<String>,
}

/// An expression.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// A literal.
    Literal(Value),
    /// A column, maybe qualified.
    Column {
        /// The table or alias.
        table: Option<String>,
        /// The column.
        name: String,
    },
    /// `$n`.
    Param(usize),
    /// A name in a statement of PL/pgSQL that means a variable of its
    /// routine — or a column, where the statement has one of the name.
    Variable {
        /// It as a column's.
        column: Box<Expr>,
        /// The parameter (0-based) that is the variable's value, or why it
        /// has none.
        place: std::result::Result<usize, Box<crate::error::Error>>,
        /// What the name means where it could be both.
        conflict: crate::plpgsql::Conflict,
    },
    /// `DEFAULT`: a column's default, in a `VALUES` row of an `INSERT` or
    /// an `UPDATE`'s `SET`.
    Default,
    /// A row constructor: `(a, b, …)` or `ROW(…)`.
    Row(Vec<Expr>),
    /// A prefix operator: `-`, `+`, `NOT`.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// The operand.
        expr: Box<Expr>,
    },
    /// An infix operator.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
    },
    /// `expr IS [NOT] NULL`.
    IsNull {
        /// The operand.
        expr: Box<Expr>,
        /// `IS NOT NULL`.
        negated: bool,
    },
    /// `expr [NOT] BETWEEN low AND high`.
    Between {
        /// The operand.
        expr: Box<Expr>,
        /// Low bound.
        low: Box<Expr>,
        /// High bound.
        high: Box<Expr>,
        /// `NOT BETWEEN`.
        negated: bool,
    },
    /// `expr [NOT] IN (list)`.
    InList {
        /// The operand.
        expr: Box<Expr>,
        /// The list.
        list: Vec<Expr>,
        /// `NOT IN`.
        negated: bool,
    },
    /// `expr [NOT] IN (subquery)`.
    InSubquery {
        /// The operand.
        expr: Box<Expr>,
        /// The subquery.
        query: Box<Query>,
        /// `NOT IN`.
        negated: bool,
    },
    /// `[NOT] EXISTS (subquery)`.
    Exists {
        /// The subquery.
        query: Box<Query>,
        /// `NOT EXISTS`.
        negated: bool,
    },
    /// `(subquery)` used as a value.
    Subquery(Box<Query>),
    /// `expr [NOT] LIKE / ILIKE pattern`.
    Like {
        /// The operand.
        expr: Box<Expr>,
        /// The pattern.
        pattern: Box<Expr>,
        /// `NOT LIKE`.
        negated: bool,
        /// `ILIKE`.
        case_insensitive: bool,
    },
    /// `CASE [operand] WHEN … THEN … [ELSE …] END`.
    Case {
        /// The operand of a simple `CASE`.
        operand: Option<Box<Expr>>,
        /// `WHEN` / `THEN` pairs.
        whens: Vec<(Expr, Expr)>,
        /// `ELSE`.
        otherwise: Option<Box<Expr>>,
    },
    /// `CAST(expr AS type)` / `expr::type` / `type 'literal'`.
    Cast {
        /// The operand.
        expr: Box<Expr>,
        /// The type.
        ty: SqlType,
        /// Its modifier: `VARCHAR(n)`, `NUMERIC(p, s)`.
        typmod: TypeMod,
    },
    /// `left op right` with an operator outside the grammar's own (`a <->
    /// b`): a registered or taught one, found by symbol and types.
    Operator {
        /// The symbol.
        op: String,
        /// The left operand.
        left: Box<Expr>,
        /// The right operand.
        right: Box<Expr>,
    },
    /// `expr COLLATE name`: compared and sorted in text ordering `name`.
    Collate {
        /// The operand.
        expr: Box<Expr>,
        /// The ordering (collation) name.
        collation: String,
    },
    /// `ARRAY[a, b, …]`.
    Array(Vec<Expr>),
    /// `ARRAY(subquery)`: the subquery's single column as an array.
    ArraySubquery(Box<Query>),
    /// `array[index]` (1-based): an array's element, or one of a type
    /// with elements (a vector's component).
    Subscript {
        /// The array.
        expr: Box<Expr>,
        /// The position.
        index: Box<Expr>,
    },
    /// `array[lower:upper]` (1-based, inclusive; a bound left out is the
    /// first or the last).
    Slice {
        /// The array.
        expr: Box<Expr>,
        /// The first position.
        lower: Option<Box<Expr>>,
        /// The last position.
        upper: Option<Box<Expr>>,
    },
    /// `expr` with element `index` replaced by `value`: what `UPDATE …
    /// SET col[index] = value` assigns to `col`.
    WithElement {
        /// The array.
        expr: Box<Expr>,
        /// The position.
        index: Box<Expr>,
        /// The new element.
        value: Box<Expr>,
    },
    /// `(expr).field`: a composite value's field.
    Field {
        /// The value.
        expr: Box<Expr>,
        /// The attribute.
        field: String,
    },
    /// `expr` with field `field` replaced by `value`: what `UPDATE … SET
    /// col.field = value` assigns to `col`.
    WithField {
        /// The composite value.
        expr: Box<Expr>,
        /// The attribute.
        field: String,
        /// Its new value.
        value: Box<Expr>,
    },
    /// `left op ANY (array)` / `left op ALL (array)` (a subquery stands for
    /// the array of its rows).
    AnyAll {
        /// The left operand.
        left: Box<Expr>,
        /// The comparison.
        op: BinaryOp,
        /// The array.
        right: Box<Expr>,
        /// `ALL` (else `ANY` / `SOME`).
        all: bool,
    },
    /// A window function call: `func(…) OVER …` (`func` a
    /// [`Expr::Function`]).
    Window {
        /// The call.
        func: Box<Expr>,
        /// The window.
        over: Over,
        /// `IGNORE NULLS` (SQL:2011's null treatment: `lag`, `lead`,
        /// `first_value`, `last_value`, `nth_value` skip `NULL`s).
        ignore_nulls: bool,
    },
    /// A function call; `count(*)` has `star`.
    Function {
        /// Name, lowercase.
        name: String,
        /// Arguments.
        args: Vec<Expr>,
        /// `DISTINCT` inside an aggregate.
        distinct: bool,
        /// `count(*)`.
        star: bool,
        /// `ORDER BY` inside an aggregate's parentheses, or its `WITHIN
        /// GROUP (ORDER BY …)`.
        order_by: Vec<OrderItem>,
        /// `order_by` is `WITHIN GROUP`'s (an ordered-set aggregate's).
        within_group: bool,
        /// An aggregate's `FILTER (WHERE …)`: the rows it is fed.
        filter: Option<Box<Expr>>,
    },
}

/// A type modifier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TypeMod {
    /// `VARCHAR(n)`: the longest value, in characters.
    pub max_len: Option<u32>,
    /// `NUMERIC(precision, scale)`.
    pub numeric: Option<(u32, u32)>,
}

/// A type as written: a built-in one, or a name the binder resolves in
/// the session's registry (`uuid`, a module's type).
#[derive(Clone, Debug, PartialEq)]
pub enum SqlType {
    /// A built-in type (the grammar knows their multi-word names).
    Builtin {
        /// `schema.` before it (`pg_catalog.int4`).
        schema: Option<String>,
        /// The type.
        ty: DataType,
    },
    /// A name, maybe schema-qualified.
    Named {
        /// `schema.` before it.
        schema: Option<String>,
        /// The name.
        name: String,
        /// `[]` after it: an array of the type.
        array: bool,
    },
}

impl SqlType {
    /// An unqualified built-in type.
    pub fn builtin(ty: DataType) -> Self {
        SqlType::Builtin { schema: None, ty }
    }
}

/// The name of the call that marks an argument given by name, before the
/// argument's own ([`Expr::marked`]).
const NAMED: &str = "\u{1}named ";
/// The name of the call that marks one written `VARIADIC`.
const VARIADIC: &str = "\u{1}variadic";

impl Expr {
    /// `self` as a call's argument given by `name`, or, without one, as
    /// `VARIADIC`: a call of a name no function has.
    pub fn marked(self, name: Option<&str>) -> Expr {
        Expr::Function {
            name: match name {
                Some(n) => format!("{NAMED}{n}"),
                None => VARIADIC.into(),
            },
            args: vec![self],
            distinct: false,
            star: false,
            order_by: Vec::new(),
            within_group: false,
            filter: None,
        }
    }

    /// An argument as it was given: its name, whether it is `VARIADIC`,
    /// and its value.
    pub fn as_argument(&self) -> (Option<&str>, bool, &Expr) {
        if let Expr::Function { name, args, .. } = self
            && let [value] = args.as_slice()
        {
            if let Some(n) = name.strip_prefix(NAMED) {
                return (Some(n), false, value);
            }
            if name == VARIADIC {
                return (None, true, value);
            }
        }
        (None, false, self)
    }
}

/// A prefix operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-`.
    Neg,
    /// `+`.
    Plus,
    /// `NOT`.
    Not,
    /// `~`: an integer's bits inverted.
    BitNot,
}

/// An infix operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    /// `OR`.
    Or,
    /// `AND`.
    And,
    /// `=`.
    Eq,
    /// `<>`.
    NotEq,
    /// `<`.
    Lt,
    /// `<=`.
    LtEq,
    /// `>`.
    Gt,
    /// `>=`.
    GtEq,
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
    /// `/`.
    Div,
    /// `%`.
    Mod,
    /// `||`.
    Concat,
    /// `~`: matches a regular expression.
    Match,
    /// `!~`.
    NotMatch,
    /// `~*`: matches, ignoring case.
    IMatch,
    /// `!~*`.
    NotIMatch,
}

impl BinaryOp {
    /// The operator as SQL.
    pub fn symbol(self) -> &'static str {
        match self {
            BinaryOp::Or => "OR",
            BinaryOp::And => "AND",
            BinaryOp::Eq => "=",
            BinaryOp::NotEq => "<>",
            BinaryOp::Lt => "<",
            BinaryOp::LtEq => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::GtEq => ">=",
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Mod => "%",
            BinaryOp::Concat => "||",
            BinaryOp::Match => "~",
            BinaryOp::NotMatch => "!~",
            BinaryOp::IMatch => "~*",
            BinaryOp::NotIMatch => "!~*",
        }
    }
}

/// A partition's bound as written.
#[derive(Clone, Debug, PartialEq)]
pub enum PartitionBoundSpec {
    /// `FROM (…) TO (…)`: `None` for `MINVALUE` / `MAXVALUE`.
    Range {
        /// The lower bound.
        from: Vec<Option<Expr>>,
        /// The upper bound.
        to: Vec<Option<Expr>>,
    },
    /// `IN (…)`.
    List(Vec<Expr>),
    /// `WITH (MODULUS m, REMAINDER r)`.
    Hash {
        /// m.
        modulus: u32,
        /// r.
        remainder: u32,
    },
    /// `DEFAULT`.
    Default,
}

/// A `REMEMBER` statement's clauses (PLAN.md §M14.24 R1).
#[derive(Clone, Debug, PartialEq)]
pub struct Remember {
    /// The memory store.
    pub store: String,
    /// What is remembered.
    pub content: Expr,
    /// Whose memory it is.
    pub subject: Expr,
    /// `AS kind` (`fact` by default).
    pub kind: Option<Expr>,
    /// `CONFIDENCE c` (1 by default).
    pub confidence: Option<Expr>,
    /// `VALID FROM t` (now by default).
    pub valid_from: Option<Expr>,
    /// `EXPIRES t`.
    pub expires: Option<Expr>,
    /// `SOURCE s`: where it came from.
    pub source: Option<Expr>,
    /// `REPLACING id`: the memory it replaces (closed, kept as history).
    pub replacing: Option<Expr>,
}

/// A change [`Statement::AlterTable`] makes.
#[derive(Clone, Debug, PartialEq)]
pub enum ViewChange {
    /// `RENAME TO name`.
    Rename(String),
    /// `SET SCHEMA s`.
    SetSchema(String),
    /// `OWNER TO role` (`CURRENT_USER`: `None`).
    Owner(Option<String>),
    /// `RENAME [COLUMN] a TO b`.
    RenameColumn {
        /// The column.
        from: String,
        /// Its new name.
        to: String,
    },
    /// `SET (option [= value], …)`.
    Set(Vec<(String, String)>),
    /// `RESET (option, …)`.
    Reset(Vec<String>),
}

/// What `CREATE VIEW` makes.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateView {
    /// Its name.
    pub name: String,
    /// `OR REPLACE`.
    pub or_replace: bool,
    /// Its columns' names, where given.
    pub columns: Vec<String>,
    /// `WITH (security_invoker, security_barrier, check_option = …)`.
    pub options: Vec<(String, String)>,
    /// Its query.
    pub query: Box<Query>,
    /// The query's text.
    pub text: String,
    /// `WITH [LOCAL | CASCADED] CHECK OPTION`.
    pub check: Option<crate::views::Check>,
}

/// What an `ALTER TABLE` changes.
#[derive(Clone, Debug, PartialEq)]
pub enum TableChange {
    /// `RENAME TO name`.
    Rename(String),
    /// `SPLIT AT VALUES (…), …` — ranges made to start at these primary
    /// key values (a prefix of the key may be given), kept from merges —
    /// or `UNSPLIT AT VALUES …` / `UNSPLIT ALL`: those starts given back
    /// to the merges (PLAN.md §M18; CockroachDB's statements).
    SplitAt {
        /// The key values, a row each; empty with `UNSPLIT ALL`.
        rows: Vec<Vec<Expr>>,
        /// `UNSPLIT`.
        unsplit: bool,
    },
    /// `SET SCHEMA s`: the table, its indexes and the sequences its
    /// columns own.
    SetSchema(String),
    /// `OWNER TO role`: the table and the sequences its columns own.
    Owner(String),
    /// `VALIDATE CONSTRAINT name`.
    ValidateConstraint(String),
    /// `ALTER CONSTRAINT name [[NOT] DEFERRABLE] [INITIALLY …]`.
    AlterConstraint {
        /// The foreign key.
        name: String,
        /// Whether it is deferrable, and deferred at first (`None`: as
        /// it was).
        timing: Option<(bool, bool)>,
    },
    /// `RENAME [COLUMN] a TO b`.
    RenameColumn {
        /// The column.
        from: String,
        /// Its new name.
        to: String,
    },
    /// `RENAME CONSTRAINT a TO b`: a check, a foreign key, or the index
    /// behind a primary key or `UNIQUE`.
    RenameConstraint {
        /// The constraint.
        from: String,
        /// Its new name.
        to: String,
    },
    /// `DROP [COLUMN] [IF EXISTS] c [RESTRICT | CASCADE]`.
    DropColumn {
        /// The column.
        column: String,
        /// `IF EXISTS`.
        if_exists: bool,
        /// `CASCADE`: foreign keys of other tables and policies that name
        /// it go too.
        cascade: bool,
    },
    /// `ALTER [COLUMN] c SET DEFAULT expr` (SQL text) / `DROP DEFAULT`.
    SetDefault {
        /// The column.
        column: String,
        /// The expression; `None`: dropped.
        default: Option<String>,
    },
    /// `ALTER [COLUMN] c SET NOT NULL` / `DROP NOT NULL`.
    SetNotNull {
        /// The column.
        column: String,
        /// `SET NOT NULL`.
        not_null: bool,
    },
    /// An identity column's change: `ALTER [COLUMN] c ADD GENERATED …
    /// AS IDENTITY`, `SET GENERATED …`, `SET option`, `RESTART`, `DROP
    /// IDENTITY`.
    Identity {
        /// The column.
        column: String,
        /// The change.
        change: IdentityChange,
    },
}

/// What `ALTER COLUMN` changes of an identity column.
#[derive(Clone, Debug, PartialEq)]
pub enum IdentityChange {
    /// `ADD GENERATED ALWAYS | BY DEFAULT AS IDENTITY [(options)]`.
    Add(Auto),
    /// `SET GENERATED ALWAYS | BY DEFAULT`, its sequence's options and
    /// `RESTART` — each as written, in order.
    Set {
        /// `SET GENERATED ALWAYS` (`Some(true)`) or `BY DEFAULT`.
        always: Option<bool>,
        /// The sequence's options.
        options: Vec<crate::sequences::SeqOption>,
    },
    /// `DROP IDENTITY [IF EXISTS]`.
    Drop {
        /// `IF EXISTS`.
        if_exists: bool,
    },
}
