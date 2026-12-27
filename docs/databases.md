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
snapshot, as no transaction spans two).  One made later is not there; one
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

## What is not there

- **A cluster and replicas** have the main database only: `CREATE
  DATABASE` is `0A000` there.
- **A release before 0.5.0** refuses the directory of a server that has,
  or once had, a second database (its level is 2): it would open the main
  one and miss the rest.  A server that never made one is still opened.
