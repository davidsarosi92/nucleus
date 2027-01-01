# Changelog — nucleus

The server, the CLI (`nucleus`, `ncsql`), the Rust crates (the Rust
driver, `nucleus-client`, among them) and the embedded library share one
version (`Cargo.toml`, PLAN.md D15).  The modules keep their own
(`modules/*/CHANGELOG.md`), and so do the drivers
(`drivers/*/CHANGELOG.md`).  Which versions work together, and each
format's and the protocol's version: `docs/compatibility.md`; each
release's notes list what changed in them (`scripts/compat.py release`).

## Unreleased

## 0.5.8 — 2027-01-01 (preview)

- **Data loss fixed** in clusters made with `--timestamps hlc` (gh #90): a
  transaction's write sent again while a node was cut off, paused or slow,
  and arriving after the transaction had ended, could put its value back
  above those committed since: acknowledged updates of that row were lost.
  Every release before has the fault.  **Upgrade every node of such a
  cluster**, one after another; the fix holds for the ranges an upgraded
  node leads.  Clusters with the oracle's timestamps (the default) and
  single servers do not have it.

## 0.5.7 — 2027-01-01 (preview)

- **Security** (GHSA-32v3-m4qv-h6hg): statements that run in transactions of
  their own (`CREATE INDEX CONCURRENTLY`, `ALTER COLUMN … TYPE …
  CONCURRENTLY`, `ALTER TABLE … SET (…)`, `SET STORAGE`, `SET STORAGE
  POLICY`, `SET RETENTION`) did not check the rights of the role that ran
  them.  They run as the role now and ask what the same statement in one
  transaction asks; so does describing a query.  **Upgrade every server that
  more than one role logs in to.**
- A change of definitions that nobody is named to ask is refused, rather than
  run with the system's rights.
- A column's type change or an index build that was cut short is finished
  with the table owner's rights.
- `VACUUM t` needs the rights of `t`'s owner.
- Event triggers run for these statements too, and the audit log has them.
- `ALTER COLUMN … TYPE … USING f(x) CONCURRENTLY` whose function fails is
  given up, and the table as before; it stayed half changed.

## 0.5.6 — 2027-01-01 (preview)

- A `SYNC` whose connection breaks, or that is cancelled, no longer refuses
  the device's writes (gh #89): an error that is not the write's own
  (cancelled, out of time, memory or disk, a lock, I/O) ends the request
  with nothing recorded, and the device sends them again.  It was kept as a
  refusal, and the write was taken back on the device.

## 0.5.5 — 2026-12-31 (preview)

- `= ANY ($1)`, `<> ALL ($1)` and `IN` of a long list no longer compare each
  row with each value: the list is looked up by hash or in sorted order, for
  every type (gh #88).  The time grew with the square of the list where the
  rows came through a key: 16,000 `uuid`s of 200,000 rows took 5 s, and take
  40 ms.
- An embedded database can be kept under a key the application gives:
  `nucleus_embedded::Database::open_with`, in C `nce_open_key`.  A key that
  is missing, wrong or not needed is an error of its own (gh #87).  So in
  the Python, JavaScript (Node and the browser), Dart, Swift and Android
  packages; `nce_set_backup_key` sets the key of its backups.
- `BACKUP` of an encrypted database is refused (`55000`) where neither a
  backup key nor a key hierarchy is set, as in a program that opens the
  engine itself; it was made in the clear.  The server's are as before.
- Rust: `nucleus_storage::Error::Key` says which trouble it is
  (`KeyProblem`), `nucleus_kv::Error::key_problem` too.
- A `SYNC` that waits (`"wait"`) ends with `57014` when it is cancelled; it
  waited to its end and answered as if nothing had happened (gh #86).  It
  and `CHANGES … WAIT` are woken by the cancellation: at once, where
  `CHANGES` took up to a second.

## 0.5.4 — 2026-12-29 (preview)

- The Dart package's box in memory encodes a value when it is written, not
  at each put, where the caller promises not to change it (`frozen`);
  `nucleus_graphql` does (gh #85).
- The embedded edition may be built into closed programs, app stores
  included, as long as the engine is unmodified: an additional permission
  beside the AGPL-3.0 (its section 7), in `COPYRIGHT`.  It holds for every
  version published so far.  A modified engine, and a module compiled into
  it, stay under the AGPL alone.
- The Dart package's `LICENSE` holds the engine's licence and notices too:
  Flutter's licence page shows them.

## 0.5.3 — 2026-12-29 (preview)

- A release publishes the Dart package `nucleus_graphql` as well, when its
  version is new; `docs/compatibility.md` lists it.
- `GET DIAGNOSTICS … = PG_CONTEXT` tells the whole stack of calls, as
  PostgreSQL does: each routine under way, and the SQL that called it (gh
  #84).  An error's context names functions in SQL too (`SQL function "f"
  statement 2`), and `PERFORM`'s statement as a `SELECT`.
- Sync: a changed row is sent as its key and its changed columns, a
  device's update likewise beside the row as it was, and a row the server
  has as the device wrote it is not sent back.  One cell changed in rows of
  5, 20 and 100 columns: 95, 445 and 2,365 bytes → 29; written on the
  device, both ways: 550, 1,950 and 9,630 → 327, 677
  and 2,597 (gh #79).
- Sync: a shape may have more than 100,000 rows.  Its first copy comes in
  parts of 10,000, each kept as it comes, so that a copy broken off goes on
  where it was; 1,000,000 rows took 100 exchanges, the longest answer
  39 ms.  `SYNC APPLY`'s tag is `SYNC APPLY MORE` while there are parts to
  come, which every driver's `sync` follows; `nc_catalog.sync_shapes` has
  the column `whole` (gh #79).
- Sync: an answer that comes twice or late, after another was applied, is
  let go.  It could leave a row on the device as it was not on the server,
  until the row changed again.
- `nucleus_db` 0.1.7 and `nucleus_graphql` 0.1.1 on pub.dev have an example
  each, and their sources are formatted (160 of 160 points, from 140).

## 0.5.2 — 2026-12-28 (preview)

- Faster: an `INSERT`, `UPDATE` or `DELETE` that comes again by the same
  text — in a routine, or prepared — is bound once, as a query's plan is
  kept; a row read by its whole primary key is fetched, not scanned; a call
  of a PL/pgSQL function and an expression in one cost less.  A loop in
  `DO` of 20,000 `UPDATE`s by key: 285 → 85 ms, `INSERT`s 178 → 67,
  `DELETE`s 200 → 86, 50,000 `SELECT … INTO` 138 → 83; 120,000 calls of
  a PL/pgSQL function 137 → 58 (gh #74).
- Faster: a PL/pgSQL expression that reads no table and calls no routine is
  compiled: a loop of 1,000,000 `s := s + i` 166 → 29 ms (gh #74).
- The embedded edition's option `checkpoint=16MB`: how much log (`wal/`) is
  kept before it is let go of.  **On Android and iOS it is 16 MB unless
  given**, where it was 1 GB; elsewhere it stays 1 GB (gh #80).
- `CHECKPOINT` (a superuser's): what the log holds is written to the data
  files and the log let go of (gh #80).
- Fixed: on a full disk a write that found no room took the whole database
  with it, reads too, until it was opened again.  Now the log is let go of
  first and the write tried again; if there is no room still, that
  transaction alone fails, with `53100` instead of `58030`, and the next
  may succeed.  After a failed sync of the log writes are refused as
  before, but reads go on (gh #81).
- Fixed: in a cluster, after the server that hands out the timestamps was
  killed, one that holds no copy of the system range could go without them
  for minutes: its logins and statements failed (`58030`, "the cluster's
  ranges could not be reached in time") while the others went on.

## 0.5.1 — 2026-12-28 (preview)

- The .NET driver's package is `NucleusDB.Data` (0.5.0's notes call it
  `Nucleus.Data`, a name it was never published under: names that begin
  with `Nucleus.` are another owner's on nuget.org).  Its namespace stays
  `Nucleus.Data`.
- `ATTACH SERVER … OPTIONS (writable 'true')`: an attached server's tables
  written as an imported one's are.  Without it they are only read, and a
  write says so (`0A000`) and how to; it said that the table does not
  exist (gh #77).
- `sync_conflict = 'merge:f'` takes a stored function, so an application
  gives its own rule for a device's write that conflicts; `DOCS.md` has
  one that merges the columns changed on both sides (gh #75).
- `SYNC` finds a connected device's changes from the rows written since its
  position, not by reading its shapes whole twice: a round after one
  changed row takes the server 0.03 ms whatever the shape's size (4.1 ms
  for 10,000 rows before, 44 ms for 100,000).  `sync_changes = whole` keeps the old
  way; `nucleus_sync_keys_total`, `nucleus_sync_whole_total` (gh #76).
- Fixed: a device's write to a table with a generated column, or with a
  `GENERATED ALWAYS AS IDENTITY` key, was refused (`428C9`).
- Fixed: `nucleus migrate diff` left a
  `sync_conflict` set where the other schema has none.
- Fixed: a server killed while it committed, started again, and then cut
  from its power before its next commit could leave a database that did not
  open ("the WAL does not line up with the checkpoint").  What the log's
  opening read was taken for durable; it is synced first now.
- Fixed: a login while a transaction that changes the schema was open ended
  it with `40001`, and so did any other audit record; statements recorded
  by `audit_statements`, `audit_roles` or `audit_tables` ended each other
  the same way (gh #78).

## 0.5.0 — 2026-12-27 (preview)

- Something a release before 0.5.0 would miss (a view, a schema, a function,
  a trigger, a schedule, a deferrable foreign key, …) raises its database to
  level 2 when it is first made: 0.4.9 refuses that database from then on,
  where it would have written its tables without running their triggers.  A
  database without such things is still opened by 0.4.9.  A cluster takes
  them once it is finalized (its level 3; `docs/upgrading.md`).
- Partial indexes (§M30 A1): `CREATE [UNIQUE] INDEX … WHERE p`, unique
  among the rows `p` holds for alone, used where a query's conditions
  imply `p`, an arbiter of `ON CONFLICT (…) WHERE p`;
  `nc_catalog.indexes.predicate`.  A release before 0.5.0 opens such a
  database and reads its tables, but refuses to write a table with a
  partial index until the index is dropped.
- `MERGE` (§M30 A2), as PostgreSQL 18's: `WHEN MATCHED`, `NOT MATCHED [BY
  TARGET]`, `NOT MATCHED BY SOURCE`, conditions, `RETURNING` with
  `merge_action()`; `UPDATE … FROM`, `DELETE … USING`; `SET (a, b) = (x,
  y) | ROW (…) | (SELECT …)`, in `ON CONFLICT DO UPDATE` too.
- Schemas (§M30 A3): `CREATE SCHEMA`, `ALTER SCHEMA … RENAME TO | OWNER
  TO`, `DROP SCHEMA … [CASCADE]`, `ALTER TABLE … SET SCHEMA`, names with a
  schema in every statement, `search_path` (transactional; `SET LOCAL`),
  `current_schema()`, `current_schemas()`, `USAGE` and `CREATE` on a
  schema, `GRANT … ON ALL TABLES | SEQUENCES IN SCHEMA`, default
  privileges per schema.  `schema_name` in the views of `nc_catalog`,
  `nc_catalog.schemas.owner`.  `ncsql`'s `\d`, `\dt`, `\dn`,
  `\di` and `\fks` name the schema.  A sync shape may read a table of any
  schema.
- The last administrator who can log in can no longer be dropped,
  demoted, or left without `LOGIN` or a password (`55000`): the database
  was then unclaimed again, and the server's configured credentials — by
  default `nucleus` / `nucleus` — were an administrator's.
- Security: what a role may no longer read, it does not read in the past
  either.  A role with `SELECT` on some of a table's columns read the
  others by `FROM t AS OF …`; a privilege taken away, or a row-level
  security policy made since, did not hold in `BEGIN … AS OF` nor under
  `read_as_of`.  Now both hold, then's and today's (DOCS §8.7).  It
  concerns servers that keep history (`--history`) in every release with
  `AS OF`.
- Deferrable foreign keys (§M30 A4): `DEFERRABLE`, `INITIALLY DEFERRED`,
  `SET CONSTRAINTS { ALL | names } { DEFERRED | IMMEDIATE }`, `ALTER TABLE
  … ALTER CONSTRAINT`: checked as the transaction commits, so tables that
  reference each other can be filled in any order.
- `ALTER TABLE … ADD CONSTRAINT … NOT VALID` for foreign keys and checks,
  and `VALIDATE CONSTRAINT`, which holds up no writer.
  `nc_catalog.constraints` and `foreign_keys` have `is_validated`,
  `is_deferrable`, `is_deferred`.
- MySQL's and MariaDB's tables as foreign tables (§M30 A15): the foreign
  data wrapper `mysql`, read and written in one transaction with the local
  one's; conditions, joins, aggregates sent, texts compared as here
  whatever their collation.
- ClickHouse's and Trino's tables as foreign tables (§M30 A15): the foreign
  data wrappers `clickhouse` (read, `INSERT`) and `trino` (read, and written
  as its catalog's connector allows).  They have no transactions: a write to
  one inside a block is refused.
- SQL Server's tables as foreign tables (§M30 A15): the foreign data wrapper
  `sqlserver` (2019 or later), read and written in one transaction with the
  local one's, encrypted from the first byte where the server can.
- Whatever has an ODBC driver as foreign tables (§M30 A15): the foreign data
  wrapper `odbc`, through the bridge `nucleus-odbc`, a program of its own
  with an archive of its own, which loads the drivers and opens only the
  sources its configuration names.
- How links to other systems are secured is one option, `tls` = `verify`
  (the default), `unverified` or `off`, the last two an administrator's;
  `foreign_tls` = `any`, `encrypted` or `verified` is the least the server
  takes; weaker links are named in its log as it starts.
- `SELECT … FOR UPDATE SKIP LOCKED` (§M30 A5), on one server: workers
  each take other rows of a table, without conflicts; under a `LIMIT` it
  goes on past the rows others hold.  `NOWAIT` fails on a row another
  transaction holds (`55P03`); locking clauses work in subqueries and
  `WITH` queries.  On a cluster `SKIP LOCKED` is `0A000`.
- **Changed:** `FOR UPDATE` and its weaker forms hold the rows returned,
  not every row of the tables read.  They need the `UPDATE` privilege,
  and are refused with `DISTINCT`, `GROUP BY`, aggregates, `UNION` and on
  the nullable side of an outer join (`0A000`), as in PostgreSQL.
- `USAGE` on schema `public` is asked for: `REVOKE USAGE ON SCHEMA public
  FROM PUBLIC` was recorded and had no effect.
- `schema.table.column` and `schema.table.*` name that schema's table
  alone (`42P01`), and no alias, subquery or `WITH` query called as the
  table is; the schema was passed over.  `RETURNING t.*` of a table
  that is not there is refused.
- Fixed: `nucleus migrate diff` dropped a `serial` column's sequence a
  second time after its table, so that `down` failed.
- Fixed: in a container, `/data` a volume, `CREATE SECRET` and whatever else
  makes a key failed, or, run as root, kept the key outside the volume.
  A directory that is a volume of its own, or beside which the server may
  not write, has its keys and backups before upgrades in `beside/` within.
- A server given an empty `NUCLEUS_PASSWORD` and `--insecure` beyond
  loopback does not start on an unclaimed database; its password was the
  default one.
- `CREATE TABLE t (LIKE source INCLUDING …)`, `ALTER TABLE … OWNER TO` (a
  table, a view, a foreign table), `SELECT FROM t`, `to_hex`, `convert_to`
  and `convert_from`; a scalar subquery's column is named as its value is
  (`?column?` before).
- Foreign tables: `UPDATE … SET n = n + 1` and `SET a = b`, computed by the
  source; `RETURNING` from PostgreSQL's.  `IMPORT FOREIGN SCHEMA` of a
  schema that is not there fails (`3F000`; it made nothing and said so by
  nothing), and a live query over a foreign table is refused (it was
  answered once and never again).
- `OWNER TO CURRENT_USER` and `AUTHORIZATION CURRENT_USER` mean who runs
  the statement, after a `SET ROLE` too; `CREATE USER MAPPING FOR
  CURRENT_USER` works before the database has an administrator of its own;
  a view given away keeps nothing for its old owner.
- In WebAssembly a statement nests 450 levels deep at most, 500 before: the
  deepest came within 6 % of the stack a browser gives.
- A Helm chart (`packaging/helm/nucleus`, §M30 B4): a single server or a
  cluster of three nodes or more, with TLS, health checks, and the
  Prometheus Operator's scrape job and alerts, and one key for the
  secrets of all nodes.
- The Grafana dashboard is in the form grafana.com takes; its Version
  panel shows the version, not 1.
- Drivers for Go (`nucleus-go`: an API of its own and `database/sql`) and
  .NET (`Nucleus.Data`: ADO.NET), each written on nucleus's protocol,
  without dependencies (§M30 B2, B3).
- Fixed: `CHANGES … WAIT` could not be cancelled; it waited to its end.
- The Rust client refuses a server that asked for the password and never
  proved it knows it (RFC 5802), as every driver does now; it was taken
  for the real one.
- A column of `RETURNING` without an alias is named as a `SELECT`'s is
  (`upper`, not `?column?`).
- Dollar-quoted strings (§M30 A9): `$$ … $$` and `$tag$ … $tag$`,
  wherever a string is taken.  `nucleus sql` ends a statement at its own
  `;` alone: one at a line's end inside a string or a comment ended it.
- Views (§M30 A9): `CREATE [OR REPLACE] VIEW`, `ALTER VIEW`, `DROP VIEW`,
  `security_invoker`, `security_barrier`, `WITH CHECK OPTION`; `INSERT`,
  `UPDATE` and `DELETE` through a simple view; `nc_catalog.views` and
  `view_columns`, `ncsql`'s `\dv`, PostgreSQL's catalogs, the metadata of
  the JDBC, .NET and Django drivers, GraphQL, REST, gRPC, MCP and
  `codegen`.
- Set-returning functions in the select list (§M30 A9): `SELECT id,
  unnest(tags) FROM t`, `generate_series`, `json_array_elements`, …, with
  PostgreSQL's meaning: side by side, after grouping, before `DISTINCT`.
- Arrays of registered types (§M30 A9): `json[]`, `uuid[]`, `vector[]`,
  in columns and expressions, over every protocol.  A release before 0.5.0
  refuses a table that has one (its other tables it reads and writes, but
  cannot list or drop any).
- Arrays of enums (§M30 A6): `mood[]`, in columns, keys and expressions.
  A release before 0.5.0 refuses a table that has one.
- Domains (§M30 A6): `CREATE DOMAIN`, `ALTER DOMAIN`, `DROP DOMAIN`,
  `COMMENT ON DOMAIN`: a type with `NOT NULL`, `DEFAULT` and `CHECK`
  conditions, held by every write and cast; `nc_catalog.domains`,
  `nc_catalog.columns.domain`, `information_schema.domains`.
- `PREPARE`, `EXECUTE`, `DEALLOCATE` (§M30 A7), `EXPLAIN EXECUTE`,
  `nc_catalog.prepared_statements`.
- Advisory locks (§M30 A7): `nc_advisory_lock` and its family (`_shared`,
  `_xact_`, `try_`, `unlock`), `lock_timeout`, deadlocks found
  (`40P01`), `nc_catalog.advisory_locks`.
- `LISTEN`, `UNLISTEN`, `NOTIFY` (§M30 A7), `nc_notify()`, heard at the
  commit and in the commits' order; `NOTIFICATIONS [WAIT ms]` asks for
  them, `nc_catalog.listening_channels`.
- Range types (§M30 A6): `int4range`, `int8range`, `numrange`,
  `daterange`, `tsrange`, `tstzrange`, PostgreSQL's operators and
  functions of them, `pg_range` for its clients.  `EXCLUDE` constraints
  and multiranges are not there.
- Array functions: `array_prepend`, `array_cat`, `array_position`,
  `array_positions`, `array_remove`, `array_replace`, `array_reverse`,
  `trim_array`, `string_to_array`.
- Stored functions and procedures in SQL (§M30 A8): `CREATE [OR REPLACE]
  FUNCTION | PROCEDURE … LANGUAGE sql`, `RETURN`, `BEGIN ATOMIC`, `CALL`,
  `IN` / `OUT` / `INOUT` / `VARIADIC` arguments, defaults and calls by
  name, `RETURNS TABLE | SETOF`, `STRICT`, `SECURITY DEFINER`, `SET` while
  one runs, overloading, `GRANT EXECUTE ON FUNCTION | ALL FUNCTIONS IN
  SCHEMA`, `ALTER DEFAULT PRIVILEGES … ON FUNCTIONS`, `ALTER … DISABLE |
  ENABLE`, `DROP … CASCADE`.  They read other systems and write none.
- PL/pgSQL (§M30 A8 F4): `LANGUAGE plpgsql` and `DO`, with variables,
  `%TYPE` and `%ROWTYPE`, records, `IF`, `CASE`, every loop, cursors,
  `EXECUTE`, `RETURN NEXT | QUERY`, `RAISE`, `ASSERT`, `EXCEPTION` blocks,
  diagnostics, and `COMMIT` and `ROLLBACK` in a procedure.
- Triggers (§M30 A8 F3): `CREATE [CONSTRAINT] TRIGGER`, `BEFORE | AFTER |
  INSTEAD OF`, `INSERT`, `UPDATE [OF …]`, `DELETE`, `TRUNCATE`, for each
  row or statement, `WHEN`, transition tables (`REFERENCING`), deferred to
  the commit; `ALTER TABLE … DISABLE | ENABLE TRIGGER`, `ALTER | DROP |
  COMMENT ON TRIGGER`; `CREATE EVENT TRIGGER` for statements of
  definitions, with `nc_ddl_commands()` and `nc_dropped_objects()`;
  `nc_trigger_depth()`, `nc_catalog.triggers`,
  `nc_catalog.event_triggers`; for PostgreSQL's clients `pg_trigger`,
  `pg_event_trigger`, `information_schema.triggers`, `pg_get_triggerdef()`.
- Small writes in a long transaction are about 10% faster than in 0.4.8.
- A guide to functions, procedures and triggers, `docs/procedures.md`.
- A table's name in an expression is its row (`to_jsonb(t)`, `t.*` within
  a call or `ROW(…)`).
- `REFRESH MATERIALIZED VIEW`, the refresh of continuous views, row
  expiry and the texts of embedding columns run with the rights of the
  table's owner, not of who asks or the system's: they may call functions
  the owner wrote.  An error of one table or view no longer keeps the
  others from expiring or refreshing.
- Notices reach the client (`client_min_messages`), and errors say more:
  a detail, where in a routine they came about, the table, column and
  constraint they concern — to PostgreSQL's clients, to `ncsql`, and to
  the Rust driver (`Client::take_notices`, `ServerError::said`): protocol
  version 18.
- `format()`, `quote_nullable()`; `quote_literal()` of any type.
- `SELECT * FROM f()` of a function that returns a composite type gives
  its fields as columns, and `(f()).field` reads one of a function that
  returns a table's row.
- Fixed: `SAVEPOINT` on a cluster, refused before (`58030`).
- Fixed: `boolean || text` writes `true` and `false`, as PostgreSQL; it
  wrote `t` and `f`.
- `nc_catalog.routines`, `\df` in `nucleus sql`; for PostgreSQL's clients
  `pg_proc`, `pg_language`, `pg_get_functiondef()` and its family,
  `::regproc`, `::regprocedure`, `information_schema.routines` and
  `parameters`.  `'name'::regnamespace`, `::regtype`, `::regrole` give the
  oid; they gave `NULL`.
- `REACH database | server | remote` on a routine, the furthest it may
  read, and the database setting `routine_reach`, the limit for all;
  `EXPLAIN` ends with `Reach: remote` where a statement reads past the
  database.
- A cast between types that have none is `42846`; it was `22P02`.
- Composite types (§M30 A6): `CREATE TYPE … AS (…)`, `(value).field`,
  `(value).*`, `SET column.field = …`, `ALTER TYPE … ADD | DROP | ALTER |
  RENAME ATTRIBUTE`, arrays of them, JSON objects of their fields;
  `nc_catalog.composites`.
- `ALTER TYPE … RENAME TO | SET SCHEMA | OWNER TO`, of enums too, and
  `ALTER SCHEMA … RENAME` with types in it.
- Fixed: `SET column[i] = …` in `ON CONFLICT DO UPDATE` and `UPDATE …
  FROM` was ambiguous (`42702`) where what is read beside the table has a
  column of the name.
- `DROP TYPE` takes several names and `CASCADE`.  Fixed: it dropped an
  enum that a default, a check, an index or a policy names, whose table
  could then not be written.
- Fixed: `ALTER SCHEMA … OWNER TO` left the old owner's rights with it
  where the schema's rights had been changed, and the new owner without.
- Fixed: `ALTER COLUMN … TYPE text[]` of an array column asked for `USING`
  where its elements cast by themselves; `tags || '{a,b}'` took the text
  for one element where the array is not of text.
- Fixed (security): `RETURNING` gave columns to a role that may write a
  table and not read it.  It asks for `SELECT` on what it returns, as
  PostgreSQL's does (`42501`).
- Schedules (§M30 A10): `CREATE SCHEDULE name CRON '30 2 * * *' [TIME ZONE
  …] | EVERY '15 minutes' [ON BRANCH …] [ON MISSED RUN | SKIP] [TIME LIMIT
  …] AS statement`, `ALTER | DROP | RUN SCHEDULE`: run by the server as
  their owner, on a cluster by one server, once per time due.
  `nc_catalog.schedules`, `nc_catalog.schedule_runs`, the database's
  setting `schedule_history`, `nucleus server --no-schedules`, the
  embedded option `schedules=on`, `nucleus_schedule_runs_total`.
- Several databases in one server (§M30 A11): `CREATE DATABASE [OWNER]`,
  `ALTER DATABASE … RENAME TO | OWNER TO | CONNECTION LIMIT`, `COMMENT ON
  DATABASE`, `DROP DATABASE [WITH (FORCE)]`, `CREATEDB`,
  `nc_catalog.databases`, `pg_database`; each with its files, log and
  keys, roles and passwords the server's, rights a database's.  **A new
  database is closed**, unlike PostgreSQL's: `GRANT CONNECT` lets a role
  in (`new_database_access`).  Not on a cluster or with replicas yet.  A
  release before 0.5.0 refuses a server that has had a second database.
  `docs/databases.md`.
- `database.schema.table` in `FROM` reads another database of the server
  (§M30 A8, A11), joined with this one's like any table, also where both
  have one of the same name; by the role's rights there, never written,
  at a snapshot of its own.  `docs/databases.md` has every case.
- `ALTER ROLE r | ALL [IN DATABASE d] SET name = value | RESET name | RESET
  ALL`: what a role's sessions begin with; `nc_catalog.role_settings`,
  `pg_db_role_setting`, `pg_roles.rolconfig`.
- `CREATE TOKEN … IN DATABASE d[, …]`: a token enters and reads those
  alone; `nc_catalog.tokens.databases`.
- Security: a role renamed kept its memberships without their `WHEN`
  conditions, so that they held for every connection.  Now with them.  It
  concerns every release with `GRANT … WHEN`: look at
  `nc_catalog.role_members` for conditions missing.
- `NATURAL [INNER | LEFT | RIGHT | FULL] JOIN`.
- **Changed:** `SELECT *` over `JOIN … USING (k)` begins with the merged
  columns, as PostgreSQL's; they were where the left table has them.
  `b.*` of a joined table includes its merged column (it was left out).
- One name or alias twice in a `FROM` is refused (`42712`) with schemas
  too; `t.x` where two tables called `t` are read names both in its hint.
- **Changed:** once a server has several databases, a PostgreSQL client
  that names one that is not there is refused (`3D000`); the user's name
  and `postgres`, clients' defaults, still mean the main one, as every
  name does on a server with one database.
- Where administrators log in from: the server's setting `superuser_from`
  (`local`, networks, `any`), `--superuser-from`,
  `NUCLEUS_SUPERUSER_FROM`.  **Changed:** a database claimed by `nucleus
  init`, `nucleus service install` or an installer has `local`: its
  administrators log in on that machine only (or through an SSH tunnel);
  one that is there keeps `any`.
- `nucleus admin add | password <dir> <name>`: the way back in when no
  administrator can log in, on a stopped server's directory.
- `REPLICATION` for roles: a replica or a cluster's node no longer needs an
  administrator's login.
- **Fixed:** `pg_roles.rolcreatedb` said no for a role that may.
- Fixed: a query with `AS OF TIMESTAMP now()` (or another time that moves)
  sent again and again as the same text read the time of its first run.
- Fixed: a view over two tables of one name in two schemas could not be
  made, even with each column's schema written.
- **Changed:** `BACKUP TO` in the main database backs up every database of
  the server, each into a repository of its own inside the one named, a row
  for each (its last column, `database`); `nucleus restore`, scheduled
  backups and restore tests too.
- **Changed:** a table's name or an alias written twice in one `FROM` is
  refused (`42712`), as in PostgreSQL; it was taken, and what a name then
  meant was unclear.  `t.x`, where two schemas' tables called `t` are
  joined, is `42P09` and says how to tell them apart.
- **Security, changed** (§M30 A13): what goes from one server to another is
  encrypted, or not sent.  TLS 1.3 alone, its keys agreed on afresh for
  each connection; the certificate checked or pinned; the login bound to
  that connection (`tls-exporter`, RFC 9266) and the password never sent.
  - Foreign servers of another nucleus: `tls` was `off` unless given, now
    `on`; `off` to loopback alone; `tls_ca`, `tls_pin`; `no-verify` removed.
    Of PostgreSQL: `sslmode` was `prefer`, now `verify-full`; less is an
    administrator's to write.  `nc_catalog.foreign_servers.secured` shows
    each, and the log names at start those that are refused now.
  - Clusters, and primaries with replicas, across machines need
    `--peer-tls-ca`, `--tls-cert`, `--tls-key`, or do not start without
    `--insecure`, which `nucleus_replication_unencrypted` then shows.  Their
    certificates must be good for a client too.  With `--peer-tls-ca` a
    login alone no longer makes a member, node or replica: it shows a
    certificate.  The Helm chart refuses a cluster without TLS
    (`cluster.unencrypted` allows it).
- **Post-quantum key agreement** in every TLS connection, a client's too:
  X25519MLKEM768 with whoever has it, X25519 or P-256 with the others, as
  before.  What is recorded today is not read once a quantum computer breaks
  X25519.  `nc_catalog.sessions.key_agreement` shows how each session's keys
  were agreed on.  The cryptography is AWS-LC's in place of ring's: building
  the server needs a C compiler for the target.
- **Security, fixed:** a role with `USAGE` on a foreign server could make a
  foreign table of it that named another host, and whoever read the table
  sent their own login there.  Where a server is and how the link to it is
  secured is now the server's alone to say.
- Fixed: a TLS connection cost another round trip and 1 ms more of both
  ends' work since 0.4.7: the TLS library (rustls 0.23.47 on) has a server
  ask for P-384 whatever the client began with.  X25519, or P-256, is taken
  as offered; a client with P-384 alone is no longer answered.
- The page cache takes memory for its bookkeeping as it fills: an empty
  server with `--cache 8GB` used 334 MB, now 31 MB.
- Metrics by database (§M30 A11): `nucleus_database_…{database}` —
  statements, errors, times, sessions, file size, last backup; not with
  `nucleus server --no-database-metrics`.  `nc_catalog.metrics` shows a
  role those of the databases it may enter.
- Of several databases, one's failed backup was hidden in
  `nucleus_backup_failing` by the next one's success, and
  `nucleus_oldest_transaction_seconds` was their sum: now 1 while any
  fails, the oldest last backup, the oldest transaction.
- The schedules of a server's databases have its eight places together,
  one database six at the most.
- `ncsql` / `nucleus sql`: `\l` lists the databases, `\c` goes to another
  one or a branch; the prompt names where it is.
- A login that met a `DROP DATABASE` could enter the database as it went.
- Where administrators log in from at an install: the Windows installer's
  `SUPERUSERFROM`, the Helm chart's `auth.superuserFrom`.
- What a server is, asked without a login (§M30 A12): the protocol's
  message `i`, `nucleus identify <host[:port]> …`,
  `nucleus_client::identify`: that it is nucleus, the versions it speaks,
  whether it speaks TLS; its release only with the setting `show_release`.
- A branch of any of a server's databases is entered by both names:
  `shop@dev` (`nucleus sql -d`, `\c`, every driver's `database`).
- `nc_try_server('name')` tries a foreign server from the server that uses
  it, with the asking role's mapping: whether it answers, in how long, or
  where it failed (name, network, TLS, protocol, login).
  `nc_try_address('host:port')`, an administrator's, asks any address what
  it is.
- `docs/cluster.md`: a cluster started, an existing database moved into it,
  what its progress shows.
- `nc_catalog.replication.seeded_bytes`: how much of a new replica's
  content its primary sent.
- Fixed: `ATTACH SERVER … OPTIONS (schema '…')` was refused for another
  nucleus (`22023`).
- A replica and a cluster's node log in to the others with their own
  `--user` and password unless `--replica-user` and
  `NUCLEUS_REPLICA_PASSWORD` are given; before, as `nucleus` / `nucleus`,
  so a cluster started with `NUCLEUS_PASSWORD` did not come together.  A
  node refused by another says so in its log.
- `INSERT`, `UPDATE`, `DELETE`, `MERGE` and `COPY … FROM` write a table of
  another database of the server, `database.schema.table`, by the role's
  privileges there, its constraints and triggers with it; a transaction
  writes in one database — or, with `write_databases = 'several'`, in
  several, whole or not at all, after a crash too.  `'none'` turns it
  off, for the server or for a database's transactions
  (docs/databases.md).
- `nucleus server --announce`: found on the local network by DNS-SD, saying
  no more than the protocol's answer to who it is.  Off unless asked for.
- A cluster's node that is stopped closes its free connections to the others.

## 0.4.9 — 2026-12-24 (preview)

- **A `READ ONLY` token or access rule could still write** by the
  statements that work in transactions of their own, given the role's
  privilege for them: `ALTER TABLE … SET (…)`, `SET STORAGE`, `SET
  STORAGE POLICY` and `SET RETENTION` (which deletes rows), `CREATE INDEX
  CONCURRENTLY`, `ALTER COLUMN … TYPE … CONCURRENTLY`, `CREATE`, `DROP`
  and `ALTER BRANCH`, `ROTATE KEY`, and `SYNC`'s writes.  They are
  refused now (`25006`), as every other write was (found with #71).
- `SET default_transaction_read_only = on` and `SET SESSION
  CHARACTERISTICS AS TRANSACTION READ ONLY` make the session's
  transactions read-only unless they say `READ WRITE`; both were accepted
  and did nothing (#71).  `SHOW` and `SET transaction_read_only`; `SET
  SESSION CHARACTERISTICS` leaves the isolation level alone when it does
  not name one.
- An idle session of an embedded database that `nc_end_session` ended
  stayed listed, its transaction open, until its client's next word; it
  goes at once now, in the browser edition too (#70).

## 0.4.8 — 2026-12-24 (preview)

- **Before upgrading a cluster:** once every node runs 0.4.8 the
  cluster's level becomes 2, and a 0.4.7 node no longer starts in it
  (`docs/upgrading.md`; `--upgrade hold` keeps the way back open).  A
  single server and an embedded database are not affected.
- **To check after upgrading:** a column written with several `CHECK`s
  before 0.4.8 kept only the last, and the others were never enforced.
  Add the missing ones by hand (`ALTER TABLE … ADD CONSTRAINT … CHECK`);
  it is refused (`23514`) while a row that got in meanwhile breaks it.
- A running statement can be cancelled (protocol version 17, `q`): over
  a connection of its own, with the session's number and a secret, and
  naming one request — a cancellation that comes late stops nothing, not
  the statement after it.  It ends with `57014` and the session goes on.
  In every driver (`Client::cancel_token()` in the Rust one) and, in
  `ncsql`, Ctrl-C; on the embedded edition `Connection::cancel` and C
  `nce_cancel`, and the Rust, Python, JavaScript, Dart, Swift and
  Android drivers' tokens; over PostgreSQL's protocol its
  `CancelRequest` (gh #63).
- Fixed: a statement went on, and its write was committed, after its
  client was gone — killed, or its network lost (gh #68).  The server
  looks every second whether a running statement's client is still there
  (`--client-check <seconds>`, 0: never) and stops the statement as a
  cancellation does; over the nucleus protocol, PostgreSQL's and
  MongoDB's.  HTTP requests still run to their end.
- What each session runs is seen, and stopped, from another (gh #69):
  `nc_catalog.sessions` has `state`, `state_changed`, `statement_number`,
  `statement`, `statement_started`, `transaction_started`, `branch` and
  `node`; `nc_session_id()` is one's own number; `nc_cancel_statement(session
  [, statement])` stops a statement (`57014`, the session goes on) and
  `nc_end_session(session)` the session (`57P01`, rolled back, its
  connection closed) — an administrator's any, a role's its own, both in
  the audit log.  Members of the roles in `monitor_roles` (`ALTER DATABASE
  nucleus SET …`) see every session.  Over PostgreSQL's protocol,
  `pg_stat_activity`, `pg_cancel_backend` and `pg_terminate_backend`.
- Changed: sessions on other branches are listed for the main branch's
  administrator and counted by `--max-connections`, and a role's
  `CONNECTION LIMIT` holds on a branch; they were neither listed nor
  counted.
- `stream_wait` and `nc_wait_commit` look at the statement's deadline
  while they wait (`statement_timeout` did not end them before).
- Fixed: DDL sent through several of a cluster's servers at once
  conflicted, and one statement could lose for seconds, as long as the
  others had any to run (gh #62).  The servers take turns now, in the
  order the statements came (`Kv::schema_turn`), and a process's own
  sessions do as well.
- Fixed: a cluster kept every version of every key for good, on each
  replica, and what was deleted in a node's own store as well (gh #61).
  Versions written over are removed once older than `--node-history`
  (4 hours): how far back `AS OF` reads there, and how long a transaction
  may run.  Behind the cluster's level 2: from when every node runs this
  release.  A cluster's level is counted apart from a database's, which
  stays 1.  5,000 updates of 50 rows: 5,465 versions stored on each of
  three nodes → 60.
- Fixed: a cluster kept the record of every transaction that wrote to
  several ranges for good (gh #64).  They go with the old versions, a
  committed one's once none of its intents is left.  2,000 transfers
  between two ranges: 2,005 records on each of three nodes → 0 to 487,
  those left waiting for the range's next look.
  A committed transaction's record written by an earlier release stays.
- Fixed: the Rust client's `Value` as text (`Display`) wrote an array's
  elements without quotes — `{"a,b",c}` as `{a,b,c}`, which reads back as
  three — an interval as `14 mons 2 days 11045500 us`, and floats, vectors
  and years BC otherwise than the server (gh #65).  It is the server's text
  now, in the C, C++ and Swift drivers too.
- Fixed: `CREATE TABLE` dropped the name given to a primary key without a
  word (`CONSTRAINT my_pk PRIMARY KEY (id)` was `<table>_pkey`), and the
  names of a column's own `UNIQUE` and `CHECK`; of several checks on one
  column only the last was kept — the others were never checked (gh #66).
  The key's name is kept, shown, reported by a duplicate's error, taken by
  `ON CONFLICT ON CONSTRAINT` and renamed (`ALTER TABLE … RENAME
  CONSTRAINT`, `ALTER INDEX … RENAME`).  A table made before keeps the
  names, and the checks, it has.
- Fixed: a `UNIQUE` constraint whose name does not end in `_key` was shown
  as an index in the catalogs and written as one in the schema's dump, and
  a `CREATE UNIQUE INDEX` named so as a constraint (gh #67).  What made it
  is stored now; one made before goes by its name as it did.
- Fixed: a server built without optimization (`cargo run`) ended on a
  statement nested a few hundred levels deep, its stack overflown; a
  session's is 128 MB there.  Release builds were not affected.
- Releases: every Maven Central artifact (the Java driver, the Android
  library, the Hibernate dialect, the Spring Boot starter) is held until
  2027-01-21, when Maven Central's grace period for December's releases
  ends; the first release from then on publishes the newest of each
  (`scripts/registries.py` `HELD_REGISTRIES`).

## 0.4.7 — 2026-12-23 (preview)

- A pool in the Rust driver: `nucleus_client::Pool` (`execute`, `rows`,
  `transaction`, `get` — a `Pooled`, given back when dropped; threads
  share it), each connection rolled back and `DISCARD ALL`ed when given
  back, as the Python driver's; and in the JavaScript (0.1.3) and Dart
  (0.1.2) drivers.
- Fixed: deleted rows stayed — their tombstones and the values under
  them, on disk (in memory for `:memory:`) and under every scan of their
  range — until a `VACUUM`: a dropped, truncated or emptied table's, a
  queue's taken jobs' (the task queues, the Django cache's culled rows,
  the Celery broker's messages).  The engine counts each commit's deletes
  by table; the maintenance thread (and, without threads, the session
  after its messages) sweeps a table once a thousand and a fifth of its
  entries were deleted, as PostgreSQL's autovacuum does.  A 1 000-job
  queue after 100 000 jobs: 191 795 versions → ~3 000, 0.63–1.09 s →
  0.34 s.
- Fixed: after a server restart, a pool (Python's, Rust's) lent each
  idle connection once more, and each failed its borrower's first
  statement; one the server ended is now seen before it is lent, with
  no round trip (`Client::hung_up` in Rust: a peek), and the pool topped
  back up to `min_size` (JavaScript's and Dart's too).
- Fixed: a `TAKE` outside a transaction block that lost all its ten
  tries to other takers failed with `40001` — the Celery transport (and
  any consumer that does not retry) saw an error; it now returns no task,
  as a `SKIP LOCKED` read finds none.  Found by a stress of 16 consumers
  on one queue (every task still done exactly once, none lost).
- Fixed: a connection that never logged in — saying nothing, or a byte
  at a time — held its server thread for ever (1 000 silent connections:
  1 000 threads).  Now one not logged in 60 s after it came is shut
  down (`--login-timeout <seconds>`, `Config::login_timeout`; 0: none),
  on the nucleus, PostgreSQL and MongoDB front ends, as PostgreSQL's
  `authentication_timeout`.
- Fixed: a database opened in a process after another closed could see
  the closed one's statement statistics (`nc_catalog.statements`, with
  their text) — they were kept by the database's address, which the next
  one often reuses (198 of 200 in a loop).  They, HNSW indexes' state,
  sequences' reservations and the embedding worker's state are now let
  go when a database closes (`nucleus_kv::on_close`), not kept for the
  process's life.
- Fixed: the HTTP front ends (`web`, the console) kept a connection whose
  request head came a byte at a time, or as blank lines, for ever — each
  read was within the timeout; TLS's handshake and each head now have
  30 s (the console's 60 s) as a whole, as nginx's
  `client_header_timeout`.
- Fixed: DDL from many sessions at once failed `40001` past its retries —
  even `CREATE TABLE/QUEUE IF NOT EXISTS` of what was there (its audit
  record, written in its transaction, was all it wrote, and every record
  writes the audit chain's head); Kombu's transport, each connection
  declaring its queue, failed with 16 consumers.  Such a statement's
  record is now written apart, the process's records apart take turns,
  and DDL on its own is tried 40 times (a data statement 10): 20
  sessions × 20 declarations, 0 failed (134 before); 20 sessions making
  tables of their own, 1 of 400 (135) — gh #62 has the rest.
- Fixed (Django 0.2.1): the cache's writes failed `40001` now and then
  when others wrote the same keys at once (16 threads, `set_many` and
  `delete_many` of overlapping keys: 10 failures in a run); each is tried
  again on a conflict when it is a transaction of its own, as `incr` was.
  `incr`, `add` and `get_or_set` held under 16 threads (1 600 of 1 600;
  one winner per key).
- Fixed: DDL from many sessions of one server at once (each creating
  tables of its own) could still fail `40001` on a slow machine (CI's
  musl runners: 6 of 160); a process's DDL statements now run one at a
  time (two at once never both commit — each writes the audit chain's
  head), waited for 30 s at most and let go before an online index build.
  40 sessions × 20 tables on a server: none of 800 failed.
- Added: the audit log's retention — `audit_retention` (an interval,
  default `30 days`; `infinity` keeps every record).  The server's
  maintenance removes older records, oldest first, and records that it
  did (kind `retention`); the hash chain starts after the last removed
  (kept beside its head) and `nc_catalog.audit_chain` still holds, with
  a new `removed` column; records removed otherwise still show.
  **Upgrading:** a database keeps only its last 30 days of audit records
  unless `ALTER DATABASE nucleus SET audit_retention = 'infinity'` is run
  first.  Back on 0.4.6 after records were removed, its
  `nc_catalog.audit_chain` shows the chain broken at its first record
  (it does not know the chain's new start); nothing else differs.
- Fixed: `abs`, `round`, `trunc`, `floor`, `ceil` and `sign` of an
  untyped argument — `NULL`, a string literal, a parameter not yet
  typed — returned an unknown type, which clients read as text, and
  `abs('-2.5')` was `42883`; they are now a double's, as PostgreSQL
  resolves them (`round(x, n)` and `trunc(x, n)` a numeric's).
- Tests: an idle TLS connection is not taken for one its server ended
  (`Client::hung_up`, the pools' check; `modules/tls/tests/tls.rs`), and
  the Python pool over TLS lends the same connection again.
- Fuzzing: the targets that take SQL (`sql_parse`, `ncp`, `pg_wire`) run
  each input on a session's stack (four times over, for the sanitizer),
  as nucleus runs a statement: on the fuzzer's own 8 MB thread the
  deepest statement nucleus takes overflowed it under AddressSanitizer —
  the harness's finding, not nucleus's; the input is a seed now.
- Releases wait for the Central Portal to validate each Maven bundle
  (`registries.py maven-upload`: its state PUBLISHING or PUBLISHED, else
  the release fails with the portal's errors); before, an upload the
  portal turned down passed for published.

## 0.4.6 — 2026-12-22 (preview)

- Django and Celery where Redis would be: `django-nucleus-db` 0.2.0 has a
  cache (`django_nucleus.cache.NucleusCache`, a table the server
  expires) and Django 6.1's Tasks on nucleus task queues
  (`django_nucleus.tasks.NucleusTaskBackend`, `manage.py
  nucleus_worker`: a task enqueued in a transaction only if it commits,
  run once with its writes); `nucleus-db` 0.3.0 a Kombu transport,
  Celery's broker (`nucleus.kombu`, `nucleus-db[celery]`).  On the
  database's own instance or another.  Tested by `driver-tests.sh
  django` (in CI), measured by `bench/django_backends.py`.
- `DISCARD ALL`: a session left as its login left it — settings, default
  isolation, `SET ROLE`, live queries, presented subject keys, `currval`
  — what a pool runs before it lends a connection again (`25001` in a
  transaction block).
- A pool in the Python driver, `nucleus.Pool` (`execute`, `transaction()`,
  `connection()`, `getconn`/`putconn`; each connection given back rolled
  back and `DISCARD ALL`ed), and Django's `OPTIONS: {"pool": …}` on it.
- Fixed in every driver that streams: a result cut short by another
  statement on its connection ended as if all its rows were read.  Python
  (0.3.0): a DB-API cursor's rows are read in first, so cursors stay
  independent (Django's `QuerySet.iterator()` with a query in its loop read
  100 rows of 5,000); a `stream` stopped so raises when read again — as do
  JavaScript's streams (0.1.2), Java's cursors (0.2.2; JDBC was not
  affected), C's (0.1.1: `nc_cursor_next` -1, not 0), C++'s and Swift's
  (0.1.1), Dart's (0.1.1).  Rust's could not be: its cursor borrows the
  client.
- `scripts/advisories.sh`: a pom depending on a version of ours not on
  Maven Central yet (the Hibernate dialect 0.1.2 on the Java driver 0.2.2
  it is released with) is scanned without that dependency — OSV-Scanner
  resolved it there and failed (404); its own dependencies are its own
  pom's scan.  Only an answered 404 drops it: an error keeps it.
- Maven Central takes seven releases a month: the Java driver's 0.2.2
  takes December's last; the Android library 0.2.2 and the Hibernate
  dialect 0.1.2 (its tests on jackson-databind 2.23.1, the sixteen
  advisories' exception gone) wait for January (`scripts/registries.py`
  `HELD`; the first release from 2027-01-01 publishes them).
- Fixed: concurrent `INSERT`s into a table without a primary key
  conflicted (`40001`) on its hidden row id's counter, read and written by
  each inserting transaction — 4 of 8 threads of the pool's test failed.
  The ids are now reserved ahead in runs by a transaction of their own,
  as a sequence's values are, never handed out twice (across nodes,
  restarts and engine moves), gaps allowed (gh #60).
- `col = ANY ($1)` of an array reads through the primary key or an index
  on `col`, a range an element, as `col IN (…)` does — it scanned the
  table (gh #59; found by the cache's `get_many`, which uses `IN` and
  keeps doing so for older servers).
- The release waits for the npm addons it lists: v0.4.5's darwin-arm64
  addon, built after the release was made (no macOS runner for an
  hour), is missing from its files and its SHA256SUMS — on npm it is
  there (0.1.1, unchanged since 0.4.1).

## 0.4.5 — 2026-12-22 (preview)

- Dependencies: serde_json 1.0.157 (RUSTSEC-2026-0649, -0650, -0659: none
  reaches nucleus — the first two need serde_json's `raw_value` feature,
  which nothing here enables, the third a map keyed by `bool`, which
  nothing here reads into), serde 1.0.230 (1.0.229 was yanked: its
  `rust-version` disagreed with serde_derive's), rustls 0.23.49
  (0.23.47 fixed a TLS 1.3 server's early data check, GHSA-2mjx-qc3c-rqvc;
  no nucleus server takes early data), pin-project-lite 0.2.19 (0.2.17
  and 0.2.18 were yanked) — in the workspace, fuzz/, bench/json and
  examples/axum.
- `scripts/advisories.sh`: known vulnerabilities in every Cargo.lock
  (cargo-audit, RustSec; yanked crates too) and in what the drivers and
  examples pull in from Maven, npm, PyPI and pub (OSV-Scanner) fail it.
  CI runs it on every push and every Monday
  (`.github/workflows/advisories.yml`), precheck the parts whose tools
  are installed.  One exception, until 2027-01-15
  (`scripts/osv-scanner.toml`): the Hibernate dialect's tests use
  jackson-databind 2.19.2 (and so jackson-core 2.19.2), with sixteen
  advisories between them — test scope only,
  the dialect ships without it — raised with the dialect's next version
  in January (Maven Central's releases for December are used up).

## 0.4.4 — 2026-12-22 (preview)

- The Rust client's TLS is a crate of its own, `nucleus-tls-client`
  (MIT, as the client is): a program reaching a server over TLS no
  longer builds the server's crates, which `nucleus-tls` (AGPL-3.0-only,
  the server's side) brought; `nucleus_tls::ClientTls` re-exports it.
  `examples/axum` uses it.
- The Java driver's README gives the JDBC `timeout` property's unit as
  it is, milliseconds (it said seconds): Java driver 0.2.1, Hibernate
  dialect 0.1.1, Android 0.2.1, nothing else changed in them.
- Tests: the paused-primary cluster test waits for the elected replica
  to be the only one writing rather than checking who writes at one
  moment (gh #58; not seen again in 690 runs under load, the safety
  check — never two writers — unchanged).  The driver tests build
  `examples/axum` without `--locked`: its lock file names this
  checkout's crates by the release before's version.

## 0.4.3 — 2026-12-21 (preview)

- The release publishes to crates.io by trusted publishing alone, as to
  npm: no token (`docs/release-secrets.md`).
- Example applications whose settings come from the environment — where,
  who, TLS and a client certificate, a cluster's members, a pool — on
  Spring Boot, Django, Express, Axum and Python's standard library
  (`examples/README.md`), each tested against a server with the defaults
  and with TLS, a client certificate and a cluster's list
  (`scripts/driver-tests.sh … apps`, in CI).
- The Hibernate dialect and Django's backend have read-only repositories
  of their own too, `nucleus-hibernate` and `nucleus-django`, mirrored
  from `drivers/` (`scripts/drivers-mirror.py`).
- The SQL parser finds each parenthesis's match once, when it reads a
  statement: deeply nested parentheses were quadratic in their depth
  (found by the `sql_parse` fuzzer: 3000 levels took 123 ms, and over
  10 s in its instrumented build; now 0.5 ms).
- Parquet and Avro read Zstandard with a decoder of nucleus's own (RFC
  8878), 2.8 times as fast as before (gh #56; `nucleus-files`).  A new
  fuzz target, `codecs`, gives every decompressor any bytes.
- A replica whose history went past a promoted primary's fork (it took
  its old primary's commits after a promotion by hand) seeds itself
  again from the new primary and follows on; before, it was refused
  (`55000`) until seeded again by hand.  A primary taking no writes (its
  lease out, stepped down) commits no record of its own either: a
  login's audit record begun before goes to its log (gh #57).
- Tests: the failover test checks its synchronous commit by the commit's
  own timestamp, not the database's last — a login's audit record, which
  waits for no replica, may come after it (gh #48).  The cluster tests
  of `editions/nucleus` take their servers' ports outside the systems'
  ephemeral ranges, as `cli.rs` already did (a Jepsen run's node found
  its port taken).
- Tests: the write watch's waiter test times its wait from before the
  writer starts, so a writer already asleep when `spawn` returns no
  longer makes it fail.

## 0.4.2 — 2026-12-21 (preview)

- The release publishes to npm by npm's trusted publishing: no token
  (`docs/release-secrets.md`); `nucleus-db` 0.1.1 and its addons the
  first versions so published.  The server and its crates as 0.4.1.

## 0.4.1 — 2026-12-21 (preview)

- The release publishes the npm packages (`nucleus-db` and its
  addons): 0.4.0's npm job stopped before uploading any, npm 11 having
  taken the tarball's path for a GitHub repository.  The server and
  its crates as 0.4.0.
- Django's backend on PyPI, as `django-nucleus-db` 0.1.1
  (`drivers/django/CHANGELOG.md`).

## 0.4.0 — 2026-12-21 (preview)

- Time zones: the IANA database compiled in (and POSIX rules); `SET TIME
  ZONE` (`SET timezone`, `SHOW timezone`), a `timestamptz` written and
  read in the session's zone, `AT TIME ZONE` / `AT LOCAL` /
  `timezone()`, `date_trunc(unit, x, zone)`, `timestamptz ± interval`
  across daylight saving by the local calendar, `extract` and the casts
  to `date` / `time` / `timestamp` on the local clock, a `timestamptz`
  compared with a `date` or a `timestamp` as the local time — PostgreSQL's
  rules throughout.  A PostgreSQL client's startup `TimeZone` is taken.
  Sessions were in UTC.
- Mathematical functions: `exp`, `ln`, `log` (and `log(b, x)`), `log10`,
  `sin`, `cos`, `tan`, `cot`, `asin`, `acos`, `atan`, `atan2`, `pi`,
  `degrees`, `radians`, and the `^` operator; `chr`, `ascii`; `sha1`,
  `sha224`, `sha384`, `sha512`.
- `statement_timestamp()` is each statement's start (it was the
  transaction's, as `now()`).
- Forms ORMs write: a parenthesised member of `UNION` / `EXCEPT` /
  `INTERSECT` with its own `ORDER BY` and `LIMIT`; `OFFSET n ROWS FETCH
  FIRST n ROWS ONLY`; `LIKE … ESCAPE c` (and `like_escape`); `UPDATE t
  alias` and `DELETE FROM t alias`; `SELECT … FOR UPDATE | NO KEY UPDATE
  | SHARE | KEY SHARE [OF t] [NOWAIT]`, the tables read made premises of
  the commit (nothing waits; a concurrent write fails one of the two
  with `40001`); `date_trunc` of an interval (and of a time).
  `date_trunc`'s unknown unit is `22023`, as PostgreSQL's (it was
  `0A000`).
- Drivers: the Java driver is a JDBC driver too (`jdbc:nucleus://…`), and
  there is a Hibernate dialect (`org.nucleusdb:nucleus-hibernate`) and a
  Django backend (`django-nucleus`, a preview) — Spring Boot, JPA and
  Django on nucleus.
- The Java and Android drivers' Maven group and packages are
  `org.nucleusdb` (`org.nucleusdb:nucleus-client`, `:nucleus-android`),
  nucleus's own domain, before their first version on Maven Central;
  `nucleus codegen`'s Java names them so.
- A grouped query's `x IN (subquery)` (in its select list or `HAVING`)
  no longer overflows the stack, and a correlated subquery there reads
  the group's key, not the column at its place before grouping (it
  panicked, or read another column).

- `nucleus sql` (and `ncsql`, and the other commands that connect): given
  no password and refused the default, it asks for one on a terminal,
  its echo off, and tries again — `docker exec -it … nucleus sql` in a
  server's container failed with "password authentication failed".

- Packages: `THIRD_PARTY_CRATES.md` (the licences of the crates compiled
  in) was readable by its owner alone in the tarballs, the `.deb` and the
  container image (0600, from a temporary file); now 0644, and
  `scripts/package.sh` refuses a package with a file not readable by all.

- The container image carries OCI's labels for its licence, commit, time,
  title, description and links.

## 0.3.1 — 2026-12-20 (preview)

- The apt repository: on Debian 14 and Ubuntu 26.04, which have a
  package named `nucleus` of their own (a periodic table, with a higher
  version), `apt install nucleus` installed that one.  The repository
  now publishes a pin, `nucleus.pref`, for `/etc/apt/preferences.d`; its
  page, the documentation and the DigitalOcean script set it.

- DigitalOcean: `packaging/digitalocean/user-data.sh`, a Droplet's user
  data that puts the database on a Block Storage volume, installs nucleus
  from the signed repository and runs it as the service on the Droplet's
  VPC address; how-to in `docs/digitalocean.md`, tested in CI by
  `scripts/digitalocean-test.sh`.

## 0.3.0 — 2026-12-19 (preview)

- Releases publish the drivers to their registries — crates.io
  (`nucleus-client` and the MIT crates it needs), npm (`nucleus-db`, the
  embedded edition's addon as `nucleus-db-<platform>-<arch>`), PyPI
  (`nucleus-db`, a wheel per platform), Maven Central
  (`io.github.davidsarosi92:nucleus-client`, `:nucleus-android`),
  SwiftPM (`nucleus-swift`'s tags) and pub.dev (`nucleus_db`) — and the
  image to Docker Hub with its SBOM and provenance, each once its
  account is set up.
- The root key can be released only to an attested trusted execution
  environment: `--root-kms attested-aws-kms:<key>` (a Nitro enclave,
  KMS's key policy on its measurement), `attested-azure-kv:<vault>/<key>/
  <version>?maa=…` (an SEV-SNP guest, Azure Attestation and Key Vault's
  release policy), `attested-kbs:<url>/<repository>/<type>/<tag>` (SEV-SNP
  or TDX, a Trustee key broker); `nucleus server --confidential` refuses
  to start without such a root, TLS and authentication (the new
  `nucleus-confidential` module).
- On a cluster of hybrid clocks, `FROM t AS OF SYSTEM TIME
  follower_read_timestamp()` (or any time in the past) is read by the
  nearest member of each range, not its leader: a leader closes a range
  read in the past 2 s behind its clock, and each member then answers
  reads below that itself (`nc_catalog.nodes.follower_reads`).
- `nc_place(table, replicas, require, lead)` places a cluster's table:
  its replicas' count and the localities they must stand in, and where
  its leaders go (`'region=eu'`); the cluster splits its ranges at the
  table's edges and moves replicas and leaders so (`NULL`: every
  table).
- A PostgreSQL foreign table can be read from a live copy:
  `OPTIONS (live_slot '…', publication '…', freshness_ms '…')` — read
  once, then kept by logical replication (`pgoutput`), reads within the
  freshness local (0.37 ms against 8.75 ms there).
- A join with many local keys (over 1000, up to 100 000) sends a foreign
  source a Bloom filter of them besides their range: files test it as
  they read, another nucleus with the new `bloom_contains(filter,
  value)` — 1 000 000 remote rows and 50 000 keys: 55 023 rows sent, not
  all, 2.8× faster over loopback.
- Foreign reads are timed (until the first row, a row after) and kept
  by source: `nc_catalog.foreign_costs`; the join order weighs a slow
  source's rows by them.
- `ATTACH SERVER sales AS sales_db OPTIONS (schema 'public')`: a
  PostgreSQL or nucleus server's schema read as `sales_db.orders` with
  nothing imported, its tables asked when first named; `DETACH`;
  `nc_catalog.attached`.
- `http_json` asks again when an API is busy or briefly down (`429`,
  `502`–`504`, by its `Retry-After`), sends POST bodies with key columns
  and page cursors in them (`method`, `body`), and keeps answers for a
  while (`cache_ttl_ms`).
- MCP servers' tools as tables: `read_mcp('https://…/mcp')` lists the
  tools, `read_mcp(…, tool => 'search', arguments => '{…}')` or a foreign
  table of the `mcp` wrapper reads a tool's results as rows, key columns
  sent as arguments.
- Apache Iceberg tables: `read_iceberg('s3://bucket/table')`, the
  `iceberg` wrapper or a REST catalog (`catalog_uri`), at any snapshot
  (`snapshot_id`, `as_of`), files pruned, position and equality deletes
  applied, renamed columns read by field id.
- Delta Lake tables: `read_delta('s3://bucket/table')` or a foreign
  table of the `delta` wrapper reads a table at its newest version or
  any earlier one (`version`), its checkpoints and commits, partition
  values and statistics leaving files unread, deletion vectors applied.
- Files by a pattern at any depth: `*` and `?` in any part of a path,
  `**` for any run of directories, local and on S3.  Partitioned files
  (`year=2025/month=3/…`, as Hive and Spark write them) read with their
  keys as columns, a condition on a key leaving its other files unread;
  `filename_column` adds each row's file.  Fixed: a pattern under an S3
  prefix (`s3://bucket/dir/*.csv`) listed the bucket's top instead.
- The audit log names the places of foreign data a statement read
  (files, patterns, URLs without their queries); `audit_sources`
  records every statement reading under a prefix.  `foreign_secrets`
  gives a secret to the reads under a prefix that name none (when the
  reader may use it).
- `hf://` reads files of the Hugging Face Hub (datasets, spaces, models;
  a revision after `@`), a pattern listing the repository's tree.
- A CSV file's delimiter (`,`, tab, `;`, `|`) and header are guessed
  from its start where the options name none.
- A Parquet file's footer is kept while the file is unchanged: a
  statement over the same files reads each footer once (over S3, a third
  fewer requests).

- A PostgreSQL foreign table's `GROUP BY` and `count`, `sum`, `min`,
  `max` computed by PostgreSQL when they are right above it: the groups
  come back, not the rows (a million rows in 50 groups: 160 ms, not
  620 ms).
- A join of two PostgreSQL foreign tables of one server (inner or left,
  on equal columns) done by PostgreSQL: the joined rows come back, read
  in one snapshot (a million rows joined to 50: 215 ms, not 690 ms).
- `ANALYZE` of a foreign table: statistics from a sample (PostgreSQL's
  own `TABLESAMPLE` for a large PostgreSQL table), the planner's
  estimates of its rows and conditions from them; `EXPLAIN` shows a
  foreign scan's estimated rows.
- `INSERT`, `UPDATE` and `DELETE` on a PostgreSQL foreign table, in one
  remote transaction with the local one: committed just before it,
  rolled back with it, its savepoints shared; a block's reads of a
  server share one snapshot and see its own writes.

- The install scripts at `https://download.nucleusdb.org/install.sh`
  and `/install.ps1` (the newest release's); they download from the
  release mirror, from the GitHub release when the mirror lacks a
  release (before 0.2.2) or does not answer.

## 0.2.2 — 2026-12-18 (preview)

- The Windows installer shows nucleus's logo: its icon in Programs and
  Features and on the Start menu, its pictures on the dialogs;
  `nucleus.exe` and `ncsql.exe` carry the icon and their version details.
- Releases mirrored to DigitalOcean Spaces (`releases/<tag>/`,
  `latest/`), where the repository configures a bucket.

## 0.2.1 — 2026-12-18 (preview)

- Red Hat Enterprise Linux (gh #52): the `.rpm` and the dnf repository
  tested in CI on Red Hat's Universal Base Images 8, 9 and 10, and on
  AlmaLinux 9 with SELinux enforcing.  An SELinux policy of nucleus's
  own, in the new noarch package `nucleus-selinux` (recommended by
  `nucleus` where SELinux's targeted policy is installed): the service
  runs as `nucleus_t`, its files and ports 20035–20040 labelled, instead
  of `unconfined_service_t`; removing the package stops the services,
  gives back ports an administrator gave `nucleus_port_t`, and starts
  them again unconfined.  `nucleus service install` restores the SELinux
  labels of what it makes and, with the policy installed, names a
  directory or port the policy does not cover.  DOCS.md: supported RHEL
  versions (8, 9, 10 and rebuilds; not 7), firewalld, the policy's
  booleans.
- Fixed: 0.2.0's `.rpm`s were built in rpm 6's v6 format and signed as
  rpm 6 signs it — with no signature rpm 4 reads, so dnf on RHEL 8 and 9
  refused them from the repository ("not signed").  They are v4 again,
  with a v4 header signature, checked in CI.
- Fixed: `nucleus service install --address …` on a running service
  refused its own port as taken; and a restart asked for by `service
  install` is no longer refused by systemd's limit on starts.
- Clusters: a node whose address refuses a connection — or, behind a
  proxy or load balancer, resets it before the handshake — is taken for
  gone at once, not after the adaptive election timeout: the longest
  stall after a node is killed 3–4.7 s → about 1 s in the Jepsen test
  (gh #49).  So is one silent for an election timeout that does not
  answer a ping within 1 s (paused, hung): the longest stall after a
  node is paused about 3 s → 0.3–2.4 s.

## 0.2.0 — 2026-12-17 (preview)

- Federation (PLAN.md §M24): servers, user mappings and foreign tables;
  files read by name (`FROM 'data/*.parquet'`, `read_csv(…)`) — CSV,
  NDJSON, JSON and Parquet, local, over HTTP(S) and from S3 — PostgreSQL
  tables (pgvector's nearest rows among what is sent), another nucleus's
  tables and paged HTTP JSON APIs as tables; conditions, limits and
  top-n sent where the source decides them as nucleus does, a join's
  keys sent to a foreign side; sources as MCP resources.  New modules:
  `nucleus-files`, `nucleus-pg-fdw`, `nucleus-ncp-fdw`.
- Foreign scans as column batches into the vectorized executor, its
  parts read on several threads: Parquet decoded straight into columns
  (`count(*)` from the footer), CSV parsed into columns and a large file
  split at line breaks — whole Parquet scans 0.75 → 0.026 s, CSV 1.9 →
  0.15 s on 5 million rows (gh #54).
- Windows: the installer and Programs and Features show Nucleus, the
  Services list Nucleus database server; a Start menu folder (a command
  prompt with the programs, the uninstaller); the settings dialog laid out on a grid, its paths
  shown filled in (they showed `%ProgramData%`).

## 0.1.1 — 2026-12-17 (preview)

- Windows: the programs and the embedded library carry the C runtime
  (`+crt-static`), so nothing need be installed beside them.  0.1.0's
  were built against the Visual C++ runtime's DLL (VCRUNTIME140.dll),
  which a fresh Windows does not have: its `.msi` failed there, the
  service unable to start.  Packaging now refuses a Windows program or
  library that imports that runtime.

## 0.1.0 — 2026-12-16 (preview)

- The first release: what `DOCS.md` describes.
