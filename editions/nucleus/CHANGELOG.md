# Changelog

## Unreleased

## 0.1.0 — 2026-12-16 (preview)

- `nucleus server --ranges` cuts the database's keyspace into ranges,
  the distributed layer's unit (PLAN.md §M18): `ALTER TABLE t SPLIT AT
  VALUES (…)`, `UNSPLIT AT VALUES (…)`, `UNSPLIT ALL`, and
  `nc_catalog.ranges`.  Ranges never cut a row's long values or a column
  segment; a table on the LSM engine has ranges of its own.  Ranges split
  and merge by size in the background: past `--range-split` (default
  256MB) a range is split — at a table's start first — and below a
  quarter of it merged with the next while the two hold under half,
  checked every `--range-check` (default 10s); `nc_catalog.ranges.bytes`
  says about how many bytes each holds.  A range serving more than
  `--range-load` requests a second (default 2500) at two checks in a row
  is split by load where its sampled requests are, in up to eight parts
  at once — not for a sequential insert, scans crossing every cut, or
  one hot key; `nc_catalog.ranges.load` says what each serves.  Reads,
  writes and scans through ranges cost within the noise of a server
  without them (TPC-H at scale 1: 1.004×).
- A cluster's vote weighs the epoch of the candidate's last commit
  before its timestamp (Raft's election restriction whole, PLAN.md
  §M17.5): a former primary with commits past the fork no longer refuses
  a newer epoch's replica, and a replica that followed it past the fork
  is no longer elected by a member holding the newer epoch's commits.
  The vote request (`V`) carries the epoch; a member from before it
  refuses the longer request, so upgrade a cluster between elections.
- `nucleus cluster status`: every member of a cluster, each asked — role,
  epoch, lease, lag or replicas, and who takes writes (PLAN.md §M17.5 R6).
  `--max-slot-log <MiB>` caps the log a replica's slot may hold;
  `nc_drop_slot(name)`, `nc_catalog.cluster`, and the replication's
  metrics (`nucleus_replication_*`, `nucleus_replica_*`,
  `nucleus_cluster_*`); alert rules in `docs/alerts/replication.yml`.
  `--replication-timeout <s>`: a replica's stream silent that long is cut;
  `--peer-tls-ca <file>`: the members reach each other over TLS.
- A replica keeps a table of the LSM engine in its LSM tree too: the
  primary sends its routes in the stream (protocol 13, PLAN.md §M17.5).
- A replica follows every branch of its primary, not only `main`: each
  on a stream of its own (protocol 14), made and dropped as there, its
  commits at the primary's timestamps; promoted, they all take writes.
  `nc_catalog.replication` gains `branch`; branch DDL on a replica fails
  `25006` (PLAN.md §M17.5).  A branch made while the replica follows is
  made there of its parent, in constant time, not seeded (protocol 15).
  Fixed: a branch opened again in the same process, every handle dropped
  before, could reuse a commit timestamp.
- A huge transaction no longer costs the primary its size in memory per
  replica: the stream's decoder holds 64 MiB of its intents, the rest in
  scratch files (sealed when encrypted).
- `--rejoin` (with `--cluster`): a primary a newer epoch replaced exits
  (75); started again, it sets its directory aside
  (`<dir>.forked-<epoch>`) and follows the new primary, seeded anew
  (PLAN.md §M17.5 R7).  A primary's lease ends in its database: past it no
  commit, even with the lease's thread held back; a primary without its
  lease asks again only after two leases, and a member votes only for a
  candidate with every commit it has (a primary voted for any: answered
  commits could be lost).  `AS OF` on a replica before its seed is
  `72000` (it read an empty database).  A replica makes its applied
  commits durable once a batch (a synchronous commit 2.28 → 0.32 ms), and
  its lag in seconds is measured without `--history`.
- `nucleus server --console [addr]`: the web console (the `console` module).
- `:memory:` for `nucleus sql` and `nucleus kv`: a database in the process.
- `nucleus init`: given no password, makes one and shows it once; says how
  to start the server and connect.
- `nucleus server`: `NUCLEUS_PASSWORD` is `--password`'s default; says how
  to connect once listening.
- Packages: `.deb`, `.rpm`, a container image, `scripts/install.sh` and
  `install.ps1`, a Homebrew formula and winget manifests per release.
- `nucleus branch <dir> create|list|drop|reset`, `--at <time> --history
  <duration>`.

- `nucleus server` runs a maintenance thread that applies the tables'
  storage policies (`ALTER TABLE … SET STORAGE POLICY`) every minute.

- `ncsql \copy <table> [(<columns>)] FROM '<file>' [WITH (…)]`: loads a
  text or CSV file through `COPY … FROM STDIN`, locally or remotely.
- `nucleus mcp`: the `mcp` module's Model Context Protocol server over
  stdin and stdout, for a local database or a server; reads checked by the
  parser and run read-only.
- `ncsql`: `\lint`, `\statements`; errors with a `HINT:` line; comments
  in `\d`.

- The full edition: `nucleus kv`, `nucleus sql` / `ncsql`, `nucleus server`
  with the `ncp` front end and pg-compat's (`--pg-compat`, `--front-end`).
