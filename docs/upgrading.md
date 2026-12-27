<!-- SPDX-FileCopyrightText: 2026 Dávid Sárosi
     SPDX-License-Identifier: AGPL-3.0-only -->

# Upgrading nucleus

A database is moved to a newer nucleus release in place: no dump, no
reload, and — for replicas and clusters — no downtime (PLAN.md §M29; how
it works: DOCS.md §6.3).  This page is the how-to, for each way nucleus
runs.  What changed in a release, and whether its formats move: the
release notes' "Versions and formats", and `compatibility.md` among the
release's files.

## What happens when a newer release opens a database

Each database keeps its **level**: the newest formats it may be written
in.  A release opens every level from the oldest it names
(`nucleus --version`) to its own.  When it opens a database below its
own level:

1. **A backup first** (on by default): the database's directory copied
   to `<dir>.before-level-<n>` beside it — cloned, at once and taking no
   room, where the file system can (APFS, Btrfs, XFS), copied elsewhere,
   and only if the volume has the room.  (A directory that is a volume of
   its own, a container's `/data`, has it within:
   `/data/beside/data.before-level-<n>`.)  Short of room, the database
   opens at its old level and the log says why: the upgrade never runs
   without its backup unless you turn the backup off.
2. **The level raised** — *finalized* —, and only then are the new
   formats written.  What is already there is read as it is and
   rewritten in the new formats as it is written again: an open never
   rewrites the whole database.
3. **The backup kept** until the next upgrade or 30 days, whichever
   comes first.

Until the level is raised, the release before still opens the database:
that is the window to go back in.  After it, the way back is the backup.

> **New in 0.5.0.** A database stays at level 1 until something a release
> before 0.5.0 would miss is first made in it: a view, a schema, a domain
> or composite type, a function, a trigger, a schedule, a deferrable or
> unvalidated foreign key, a role's setting (`ALTER ROLE … SET`), a token
> held to databases, a second database.  That raises it to level 2 at once,
> without a backup, and 0.4.9 refuses it from then on.  Make a backup
> (`BACKUP TO`) before if you may want to go back.  A cluster takes them
> once it is finalized (its level 3).

A release **refuses** a database whose level is above its own, naming
the release that raised it — it never reads a format it does not know.

| setting | server flag / settings file | embedded library's open option | default |
|---|---|---|---|
| raise the level at the open, or hold it | `--upgrade auto\|hold` / `upgrade` | `upgrade=auto\|hold` | `auto` |
| the backup | `--upgrade-backup on\|off\|<dir>` / `upgrade-backup` | `upgrade-backup=…` | `on`, beside the database |
| how long the backup is kept | `--upgrade-backup-keep <duration>` / `upgrade-backup-keep` | `upgrade-backup-keep=…` | `30d` |

Before and after, for a database directory (the server stopped):

```sh
nucleus upgrade <dir> check          # what the next open would do, and whether it can
nucleus upgrade <dir> status         # its level, the release that raised it, the backup
nucleus upgrade <dir> finalize       # raise a held database's level now
nucleus upgrade <dir> forget-backup  # remove the kept backup before its time
```

## An embedded database (an app's file)

Ship the app with the newer library: at its first open the database is
backed up and upgraded, as above.  An app that cannot afford the backup's
time or room at start-up passes `upgrade-backup=off` (it keeps its own
copies) or a directory on another volume.  To keep the window to roll the
app back, open with `upgrade=hold`, and finalize (an open without it) in
a later version of the app.

## One server

1. `nucleus upgrade <dir> check` with the new binary, the server still
   running the old one — what the open will do, and whether the backup
   has room.
2. Stop the server (SIGTERM, or the service manager: it checkpoints).
3. Start the new binary on the same directory.  It backs up and
   finalizes; `nucleus upgrade <dir> status` says so.
4. Going back before it finalized (`--upgrade hold`): start the old
   binary.  After: stop the server, move `<dir>.before-level-<n>` into
   the database's place, start the old binary — the writes since the
   upgrade are not in it.

A server installed as a service (`nucleus service install`): stop the
service, replace the binary (the package manager does both), start it.

## A primary and its replicas

Replicas first, the primary last (MongoDB's order):

1. Upgrade each replica as a single server (above), one at a time; each
   reconnects to the primary and tells it its build.
2. Restart the primary on the new release.  It raises its own level only
   when every replica it knows reads it: a primary whose replicas lag
   holds its upgrade, and says which replica held it (the log,
   `nucleus upgrade <dir> status`) — upgrade that replica, then restart
   the primary again.

A replica refused by its primary with "upgrade the replica to this
primary's release" is older than the level the primary writes: upgrade
the replica.

## A cluster

Node by node, while the cluster serves (a rolling upgrade):

1. For each node in turn: stop it (SIGTERM — it hands its leaderships
   to the other nodes first, so no range waits for an election), replace
   the binary, start it, and wait until it serves again
   (`nucleus cluster nodes` shows its new release) before the next.
2. While the nodes run different releases, the cluster is *mixed*:
   ranges are not split, merged or evened out (a range short of
   replicas is still placed), and **schema changes are refused** until
   the upgrade is done.  Plan them before or after.
3. Once every node runs the new release, the cluster **finalizes** on
   its own: the cluster's level is raised once every node has heard it
   will be (`nc_catalog.nodes`: `release`, `reads_level`,
   `cluster_level`).
4. A node down and not decommissioned holds finalization back: bring it
   back on the new release, or decommission it.
   0.4.8 raises the cluster's level to 2; the nodes' databases stay at
   level 1, and no backup is made of them.
   A 0.4.7 node started after that does not come up; once old versions
   were collected its message is "a range's descriptor unreadable", not
   the level: run 0.4.8 on it, its files are whole.
5. To keep the window to roll back, start one node with
   `--upgrade hold`: the cluster's level is not raised while it runs so.
   Going back before finalization: each node in turn on the old binary
   again.  After it, an old binary's node is refused ("run its release,
   or a later one") and stops.

## To 0.5.0: servers that speak to each other

From 0.5.0 on nothing goes from one server to another in the clear (DOCS.md
§8.53, "Another nucleus", and §9, "Between servers nothing goes in the
clear").  What ran so before does not go on by itself; look at these first:

- **Members of a cluster, a primary and its replicas, on several
  machines.**  Without `--peer-tls-ca`, `--tls-cert` and `--tls-key` a
  server does not start (`--insecure` lets it, and its log and metrics say
  so).  If yours run without, turn TLS on first, on the release you have:
  all stopped, then all started with certificates.  If they run with it,
  look at the certificates: `openssl x509 -in node.crt -noout -ext
  extendedKeyUsage` must name `TLS Web Client Authentication` beside the
  server's, or nothing at all.  Then upgrade one after another as above.
- **Foreign servers of another nucleus.**  `tls` is on unless `off` is
  written, and `off` is for this machine alone.  Give the other server a
  certificate, and `ALTER SERVER hq OPTIONS (ADD tls_ca '…')` or `(ADD
  tls_pin '…')` if no public authority issued it.
- **Foreign servers of PostgreSQL** on another machine check its
  certificate unless `sslmode` says less: `ALTER SERVER sales OPTIONS (ADD
  tls_ca '…')`, or, by an administrator, `(ADD sslmode 'require')`.
- **Tables that go elsewhere than their server.**  A foreign table, a user
  mapping or an attachment with a `host`, a `port` or TLS options of its
  own is refused: make a server for it.

The server's log names at each start the foreign servers it no longer
takes, and `SELECT name, secured FROM nc_catalog.foreign_servers` shows how
each is reached.

## What may run together

- **A single database or an embedded file**: from any older release to
  the newest in one step, as long as its level is one the new release
  opens (`nucleus --version`).
- **A cluster's nodes, a primary and its replicas**: one release apart
  at most, and no release skipped while mixed — finish one upgrade
  (finalized) before starting the next.  This is what is tested
  (consecutive releases, two upgrades in quick succession); nodes two
  releases apart are not refused, but not supported.
- **Drivers and modules**: `compatibility.md` — a driver works with
  every server that still speaks one of its protocol versions.

## How it is tested

Every release keeps a *corpus* — databases its own binary wrote, every
feature used, embedded, under a key the owner gives, a server killed
mid-write, and a cluster — and every later build's CI opens each and must
answer as the release that wrote it did.  Builds of other levels open one
store after another through torn crashes; rolling upgrades run in the
simulator under faults, with rollbacks, a node down, a new node on the new
release, and an old node refused after finalization.  DOCS.md §6.3,
"Upgrades tested".
