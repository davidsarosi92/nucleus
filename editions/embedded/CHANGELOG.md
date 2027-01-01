# Changelog

## Unreleased

## 0.5.8 — 2027-01-01 (preview)

- As 0.5.7: the fault fixed in the server's 0.5.8 is its clusters' alone.

## 0.5.7 — 2027-01-01 (preview)

- **Security** (GHSA-32v3-m4qv-h6hg): where an application runs statements
  as roles (`SET ROLE`, a login), those that run in transactions of their
  own asked none of the role's rights.  See the server's 0.5.7.

## 0.5.6 — 2027-01-01 (preview)

- A `SYNC` whose connection breaks, or that is cancelled, no longer refuses
  the device's writes (gh #89): an error that is not the write's own
  (cancelled, out of time, memory or disk, a lock, I/O) ends the request
  with nothing recorded, and the device sends them again.  It was kept as a
  refusal, and the write was taken back on the device.

## 0.5.5 — 2026-12-31 (preview)

- A database under a key: `Database::open_with(path, options)` with
  `encryption_key`, `OpenError`, and `nce_open_key` in C (gh #87).  A
  directory open already is shared only with who gives its key.  `BACKUP` of
  an encrypted database asks for a key for backups (`set_backup_key`, in C
  `nce_set_backup_key`).
- A `SYNC` that waits can be cancelled (gh #86).

## 0.5.4 — 2026-12-29 (preview)

- The embedded engine may be built unmodified into closed programs: a
  permission beside its AGPL-3.0, in `COPYRIGHT`, for every version
  published so far.

## 0.5.3 — 2026-12-29 (preview)

- The engine is nucleus 0.5.3: a changed row syncs as its changed columns,
  and a shape may have more than 100,000 rows.

## 0.5.2 — 2026-12-28 (preview)

- The option `checkpoint=<size>` (1 MB at least): how much log is kept
  before it is let go of; 16 MB by default on Android and iOS.
- The engine is nucleus 0.5.2: `CHECKPOINT`; a full disk fails the write
  that finds no room (`53100`), not the database.

## 0.5.1 — 2026-12-28 (preview)

- The engine is nucleus 0.5.1: killed while it committed and then cut from
  its power, a database opens again; a device's round of `SYNC` and its
  writes that conflict (the repository's CHANGELOG).

## 0.5.0 — 2026-12-27 (preview)

- The engine is nucleus 0.5.0: schemas, views, functions, triggers, row locks,
  composite types, domains and ranges (the repository's CHANGELOG).

## 0.4.9 — 2026-12-24 (preview)

- An idle session ended from another by `nc_end_session` goes at once,
  its transaction rolled back; it stayed until its client's next word
  (gh #70).

## 0.4.8 — 2026-12-24 (preview)

- A running statement can be cancelled: `Connection::cancel(request)`, C
  `nce_cancel(c, request)`, from any thread and for that request alone
  (`57014`; the session goes on).

## 0.1.0 — 2026-12-16 (preview)

- Sync's device (nucleus PLAN.md §M16.7): `SYNC SHAPE`, `SYNC REQUEST`,
  `SYNC APPLY` and the server's `SYNC` are statements of the engine, so
  every edition holds shapes, writes offline and syncs through its
  driver (`tests/sync.rs`: a directory closed with writes waiting, a
  round that waits).  A database that devices sync with keeps a
  `history` that covers how long they are away.
- The option `history` (`history=1h`): how long every snapshot stays
  readable for `AS OF` and branches of the past, as the server's
  `--history` (PLAN.md §M14.17 E4: the playground keeps an hour).
- Builds for `wasm32-wasip1` (PLAN.md §M14.23 step 2), the browser's
  edition: sessions without threads (`Database::exchange`, C `nce_exchange`,
  `nce_feed`, `nce_exchange_ended`, `nce_exchange_free`), `nce_alloc` /
  `nce_dealloc` for a WebAssembly host, a directory kept in the host's pool
  of files (imports `nucleus_slots`; `nce_pool_free`); no background
  threads there.

- The embedded edition (PLAN.md §M14.23 step 1): `Database::open(path,
  options)` — a directory or `:memory:` — with the server's maintenance
  and embedding worker, `connect()` sessions over the nucleus protocol
  through pipes in the process, `close()`; the C API
  `include/nucleus_embedded.h` (`nce_open`, `nce_connect`, `nce_send`,
  `nce_recv`, `nce_end`, `nce_disconnect`, `nce_close`, `nce_free_error`,
  `nce_version`); features `embeddings` and `local-models`.
