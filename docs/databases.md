# Several databases in one server

> **New in 0.5.0.** `CREATE DATABASE`, `ALTER DATABASE`, `DROP DATABASE`,
> and databases beside the server's main one, `nucleus`.

A server starts with one database, `nucleus`.  More are made beside it:

```sql
CREATE DATABASE shop OWNER ann;
```

`shop` is a store of its own: its files, its log, its keys, its tables,
functions and schedules.  Load, damage or removal of one is not
another's, and no transaction spans two.  A client enters it by its name:

```
nucleus sql -h db.example.com -U ann -d shop
psql -h db.example.com -U ann shop
```

## ⚠ Closed by default — unlike PostgreSQL

In PostgreSQL every role may connect to a new database.  **In nucleus
nobody may but its owner and the server's administrators**, until the
owner lets a role in:

```sql
GRANT CONNECT ON DATABASE shop TO bob;
```

Until then `bob` is told that the database does not exist (`3D000`), the
same words as for one that really is not there, and the lists
(`nc_catalog.databases`, `psql`'s `\l`) do not show it: a name may say
much by itself.  A login fails right after the database was made?  This
is the first thing to look at.

Installers written for PostgreSQL may count on its way.  The setting

```sql
ALTER DATABASE nucleus SET new_database_access = 'open';
```

gives databases made *from then on* `CONNECT` to everybody.  It changes
none that is there.  The main database stays open to every role that may
log in, as it always was.

## Who may do what

- **Roles and passwords are the server's.**  `ann` is the same `ann` in
  every database, with one password.
- **Rights are a database's.**  What `GRANT` gives — on tables, columns,
  schemas, functions, by row policies — it gives in the database it is
  said in.  A role that may write everything in `shop` may do nothing in
  `accounts` until told so there.
- **A database's owner** administers that one: its tables, its grants,
  most of its settings.  They learn nothing of the others.  Settings
  that reach outside a database — `external_roots`, `external_urls`,
  `model_urls`, `foreign_secrets`, `routine_reach`, the audit's — remain
  the server administrators'.
- **The server's administrators** (`SUPERUSER`) enter every database, a
  closed one too; each login is in the audit log.

`CREATEDB` lets a role that is no administrator make databases, its own:

```sql
CREATE ROLE ops LOGIN CREATEDB PASSWORD '…';
```

The settings about passwords and logins are the server's: they are set on
`nucleus` (`22023` elsewhere).

Administrators of a newly installed server log in **from its own machine
only** (`superuser_from = 'local'`).  From afar, work as a database's
owner — that is what one is for — or widen the setting:

```sql
ALTER DATABASE nucleus SET superuser_from = 'local, 10.0.5.0/24';
```

If nobody can log in as an administrator any more: stop the server, and on
its machine `nucleus admin password <dir> <name>`, or `nucleus admin add
<dir> <name>` for another one.

## What a role's sessions begin with

> **New in 0.5.0.** `ALTER ROLE r | ALL [IN DATABASE d] SET name = value |
> RESET name | RESET ALL`, `nc_catalog.role_settings`; before, a role had
> no settings.

```sql
ALTER ROLE ann SET timezone = 'Europe/Budapest';
ALTER ROLE ann IN DATABASE shop SET search_path = app, public;
ALTER ROLE ALL IN DATABASE shop SET statement_timeout = '30s';
```

The nearest wins: every role's, every role's in this database, the role's
own, the role's own in this database; over all of them what the client
asks for as it connects.  They hold from the next login on.  `RESET` and
`DISCARD ALL` go back to them, not to the server's defaults.

They are where a session begins, **not a limit**: it may `SET` them
otherwise.  A limit is an access rule's or a token's.  A role may change
its own; every role's in a database, that one's owner; every role's
everywhere, an administrator.

## Tokens held to databases

> **New in 0.5.0.** `CREATE TOKEN … IN DATABASE d[, …]`,
> `nc_catalog.tokens.databases`.

```sql
CREATE TOKEN report FOR ann READ ONLY IN DATABASE shop;
```

It logs in to those alone, whatever its role may, and reads no other from
there (`3D000`, as if there were none).  One made `ON TABLE t` is held to
the database it is made in, whose `t` it is; those of before 0.5.0 to the
main one.

## Reading one database from another

> **New in 0.5.0.** `database.schema.table` in `FROM`: a table or view of
> another database of the same server.

```sql
-- in the database nucleus
SELECT o.id, c.name
FROM shop.public.orders AS o
JOIN crm.public.customers AS c ON c.id = o.customer;
```

All three parts are written: the schema too, `public` as well.  In psql
or a driver nothing is set up; no server is defined, no password kept.
Nothing goes over a network: both are this server's.

### Two tables of one name

The same as with two schemas, a part longer.

| Written | What it means |
|---|---|
| `shop.public.t`, `store.public.t` | two tables |
| `shop.public.t.x` | the column of that one |
| `FROM shop.public.t AS a` … `a.x` | the shortest way.  The alias stands alone: `shop.public.t.x` no longer does |
| `t.x`, `public.t.x` where both have a `t` | refused (`42P09`), naming both: it is **never guessed** |
| `x` where both have an `x` | refused (`42702`) |
| `shop.app.t` beside `shop.public.t`: `app.t.x` | enough: as much of the name as tells them apart |
| the same table twice without an alias; one alias twice | refused (`42712`) |
| `shop.t` | table `t` of the **schema** `shop`, never of the database.  Where there is no such schema the error says how to write the database's |
| `nucleus.public.t` in `nucleus` itself | its own `t`, by its whole name: `nucleus.public.t JOIN shop.public.t` |
| `"My Shop".public."T"` | each part quoted on its own |
| an attached server called as a database is | not confused: a server's tables have two parts (`server.table`), a database's three |

`SELECT *` over both gives both `x` columns.  To make a table or a
subquery of it, name them: `SELECT a.x AS shop_x, b.x AS store_x`
(`CREATE TABLE … AS` with two of one name is `42701`).  `USING (id)` and
`NATURAL JOIN` go by the names, as ever.

`search_path` is this database's and is not looked along there.

### Who may read what

The database read decides, not the one read from:

- `CONNECT` on it, else it "does not exist" (`3D000`), as at a login;
- its grants, on tables and on columns, its row-level security, its
  views' owners.  A right in this database opens nothing there;
- its audit log has the statement, with `-- from database …` after it, if
  its settings ask for what was read; so has this one's, with `-- read:
  database shop`.

A session held to certain tables (a token's) reads no other database.
Rows of an encrypted database are not read into one in the clear
(`55000`), whose temporary files would hold them.

### ⚠ Two databases are two snapshots

Each is read at one snapshot of its own, the same for the whole statement, and for the whole block after
`BEGIN`; but **the two are not of the same moment**.  Money moved from
`shop` to `store` by two commits may be seen in both, or in neither.
What must always agree belongs in one database, in two schemas.

### What a query does not reach

- **Reading writes nothing there**: a function that a view there calls
  does not either (`25006`).  What is read may be written here: `INSERT
  INTO t SELECT … FROM shop.public.t`; and there, the next part.
- `CREATE`, `ALTER`, `DROP` and `TRUNCATE` take no database's name
  (`0A000`): connect to it.
- **A view does not read another database**, nor does a row policy: it
  would lend its owner's rights there, and break when the other is
  renamed.  A **materialized view** does: it keeps the rows, and reads
  them again at `REFRESH`, as who says it.
- **A function or procedure** may, as far as its `REACH` lets it
  (`server`, or `remote`, the default; the setting `routine_reach` bounds
  them all).  One `SECURITY DEFINER` reads as its owner, **there too**.
- A live query, `FOR UPDATE`, `AS OF`, a routine or a trigger that goes on
  from there to a third database: `0A000`.  So is it all from a branch of
  the main database, and on a cluster, which has one database.
- `DROP DATABASE` waits for no reader: `55006` while a statement or a block
  of another database reads it; `WITH (FORCE)` ends those sessions too.

### What comes over

Rows, as any table's.  Types that a database defines itself — an enum, a
composite type — are its own even where this one has one of the same
name: their values come as **text**.  Compare them as text (`a.mood =
b.mood::text`) or convert them (`a.mood::mood`, `22P02` for a label this
one has not).  An enum's order is not the text's.

Conditions on its columns are asked there, by its indexes; then its rows
are collected here, and joined.  So a join of two databases is best led by
a condition on each.  A condition that calls a function of yours is
checked here.  `EXPLAIN` shows which is where:

```
Hash Join …
  Database shop
    Index Scan using orders_day on orders …
  Database crm
    Seq Scan on customers …
Reach: server
```

## Writing to another

> **New in 0.5.0.** `INSERT`, `UPDATE`, `DELETE`, `MERGE` and `COPY … FROM`
> of `database.schema.table`; the setting `write_databases`.

```sql
-- in the database nucleus
INSERT INTO shop.public.orders (customer, total)
SELECT id, 0 FROM new_customers;

UPDATE shop.public.orders AS o SET total = n.total
FROM new_totals AS n WHERE n.id = o.id RETURNING o.id;
```

**The table is that database's, and so is all that belongs to it**: its
defaults and sequences, its constraints, its triggers, its row-level
security, its audit log.  The role needs `CONNECT` there and the
privileges on the table there; one here opens nothing.  An error says
`(in database "shop")`.

**The other names are this database's**, as if the statement were a query
here: `new_customers` above is this one's, even where `shop` has a table
of that name; `shop.public.x` names that one's.  Two exceptions, both in
what is computed for each row there (`SET`, `WHERE`, `ON`, `RETURNING`):
a function of your own, and a type, are looked up there.  What does not
depend on the row, a `VALUES` row or a query, is computed here.

What the statement reads is read first, and kept in memory until it is
written: a `FROM` or `USING` table whole.  Of a large one, name the rows
that count: `FROM (SELECT … WHERE …) AS n`.

### ⚠ A transaction writes in one database, unless told otherwise

A transaction that has written in one database is refused in another,
this one included (`0A000`):

```sql
BEGIN;
INSERT INTO shop.public.orders …;   -- fine, and more of these
INSERT INTO log …;                  -- 0A000: this database's
```

An administrator may let it write in **several**:

```sql
ALTER DATABASE nucleus SET write_databases = 'several';   -- the whole server
```

```sql
BEGIN;
UPDATE shop.public.account SET amount = amount - 10 WHERE id = 1;
UPDATE bank.public.account SET amount = amount + 10 WHERE id = 1;
COMMIT;                             -- in both, or in neither
```

- **All of it commits or none**, also when the server is killed or loses
  its power half way: started again, it finishes what was decided and
  undoes the rest, before anyone is let in.
- A conflict or a constraint violated in one of them undoes it in all
  (`40001`, `23505`, …), nothing left behind.  Two such transactions
  never wait for each other, so there is no deadlock.
- **It costs more**: each database it wrote in but `nucleus` syncs its
  log once more, one after the other, and then `nucleus` does, which keeps
  the decision, so it is written to even if the transaction is not about it.
  A transaction that wrote in one database pays nothing.
- ⚠ **It is not one snapshot.**  Who reads both at that moment may see it
  in one and not yet in the other, and so may a backup: see
  [Backups](#backups).  `SERIALIZABLE` holds within each database, not
  across them.
- Not together with a foreign server's table (`0A000`): that one commits
  by itself.
- `40003`, very rarely: the disk failed at the moment of the decision.
  Whether the transaction committed is known once the server has started
  again; look before you repeat it.

What must always agree still belongs in one database, in two schemas:
that is one commit, and one snapshot.

Inside a block the writes there are seen by the block alone until
`COMMIT`; `ROLLBACK` and savepoints take them back; two transactions on
one row end in `40001` for the later, as ever.  A deferred constraint
there is checked as each statement ends.

### Who may not

- **A function, a procedure, a trigger or a schedule** writes in its own
  database alone (`0A000`), whatever its `REACH`: who calls it may not
  know that it does.
- **A session held to certain tables** (a token's) or to reading.
- **From an encrypted database into one that is not** (`55000`): its rows
  would lie there in the clear.
- **Whom an administrator does not let**: `ALTER DATABASE nucleus SET
  write_databases = 'none'` for the whole server, `ALTER DATABASE shop
  SET …` for the transactions said in one.  `none`, `one` (the default) or
  `several`, as above.  The stricter of the two holds; only an
  administrator sets it.

A foreign table there (another system, in two steps) and `EXPLAIN` of
such a statement are `0A000`.

## Going to one

A client names it as it logs in: `nucleus sql -h host -d shop`, a driver's
`database`, `jdbc:nucleus://host/shop`, `psql -d shop`, the console's
"Database".  In the shell, `\l` lists those you may enter and `\c shop`
goes there, as the same user; `\c` alone comes back to `nucleus`.  JDBC's
`getCatalogs()` and .NET's `GetSchema("Databases")` list them too.

A session is in one database from its login to its end.  A script whose
`\c` fails stops there, rather than go on in the database it meant to
leave.

### A branch of one

> **New in 0.5.0.** `shop@dev` at the login: branch `dev` of database `shop`.

```
nucleus sql -h host -d shop -c "CREATE BRANCH dev"
nucleus sql -h host -d shop@dev
jdbc:nucleus://host/shop@dev
```

`CREATE BRANCH`, `DROP BRANCH` and `nc_catalog.branches` are of the database
they are said in, and need an administrator.  Two databases may each have a
`dev`.  A branch of the main database keeps its short name, `dev`, and is
`nucleus@dev` too.  Who may enter `shop` may enter its branches; to anyone
else, one that is there and one that is not are the same (`3D000`).  The
roles are the server's on a branch of `shop` as in `shop` itself.

## Changing and removing

```sql
ALTER DATABASE shop RENAME TO store;
ALTER DATABASE store OWNER TO bob;
ALTER DATABASE store CONNECTION LIMIT 50;   -- -1: none
COMMENT ON DATABASE store IS 'The web shop';
DROP DATABASE store;                        -- 55006 while anyone is in it
DROP DATABASE store WITH (FORCE);           -- their sessions are ended
```

None of these runs in a transaction block.  `DROP DATABASE` removes the
files and the keys at once: there is no way back but a backup.  A role
that owns a database, or anything in one, is not dropped (`2BP01`).

## Backups

In the main database, `BACKUP TO` takes **every database of the server**, and
so do the server's scheduled backups and restore tests:

```sql
BACKUP TO '/backups/nucleus';
```

It answers with a row for each.  The main one's backups are in the
repository itself, another's in `databases/<number>` inside it, a chain
of its own: `nc_catalog.databases.directory` tells which.  If one cannot be
backed up, the others are, and the statement fails naming it.

```
nucleus restore /backups/nucleus /data/new
nucleus restore /backups/nucleus /data/then --at '2026-12-27 14:00'
```

makes the whole server again, every database as it was when the main one's
backup was made (the others are taken just before it; they are not one
snapshot: a transaction that wrote in several may be in one and not in
another).  One made later is not there; one
whose backup is missing is left out, and said.

One alone, without the rest: `nucleus restore
/backups/nucleus/databases/7df5609b77b0ed1f /data/shop`.  It becomes the main
database of a server of its own, with its tables and rights but no roles
— those are the server's: claim it with `nucleus init`.

`BACKUP TO` said inside another database takes that one alone; give it a
repository of its own.  The backups of a database dropped stay until you
remove them.

## Where they are

Each is a directory in the server's, named by a number, so renaming moves
nothing:

```
data/                          the server's directory: the main database
data/databases/7df5609b77b0ed1f/
data.keyring                   the main database's keys
data.root-key                  the root key (unless you hold it)
data.db-7df5609b77b0ed1f.keyring
```

**One root key** covers them all: a database's keyring is wrapped by a key
in the main one's, so changing the root (`nucleus keys … rotate-root`)
needs nothing more.  A copy of `data/` alone does not open an encrypted
database; keep the keyrings and the root key with a backup of the
directory, apart from it.  Where the main database is encrypted, those
made are too.

**One memory** (`--cache`) serves them all: every two seconds it is shared
out by how much each is asked for, and one that nobody reads keeps its
pages until another needs the room.  An idle database costs little more
than its background threads.

A database whose files are missing or damaged does not keep the server
from starting: the log names it, and the others work.

**One limit of schedules**: eight run at once, all databases' together, and
one database has six of them at the most.

**Metrics** are the server's, and beside them each database's:
`nucleus_database_statements_total{database="shop"}`, its errors, times,
sessions, size and last backup (`DOCS.md` §8.38).

> **WARNING — the metrics name every database**, closed ones too, to who
> can read the server's `/metrics`.  Keep that endpoint to the monitoring's
> network, or start the server with `--no-database-metrics`.  In SQL,
> `nc_catalog.metrics` shows a role only the databases it may enter.

## What is not there

- **A cluster and replicas** have the main database only: `CREATE
  DATABASE` is `0A000` there.
- **A release before 0.5.0** refuses the directory of a server that has,
  or once had, a second database (its level is 2): it would open the main
  one and miss the rest.  A server that never made one is still opened.
