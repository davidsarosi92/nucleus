# nucleus — the full edition

The `nucleus` and `ncsql` binaries: everything nucleus has, chosen here
(nucleus PLAN.md §M14.19 — editions are the builds that choose modules).

- `nucleus kv <dir> …` — the KV store.
- `nucleus sql` / `ncsql` — the SQL shell, on a local database or a
  server.
- `nucleus server <dir>` — the server: the nucleus protocol, plus every
  front end this edition includes, each started by its own option
  (`--pg-compat`, `--console`, …; `nucleus --help` lists them).
- `nucleus init`, `nucleus admin` — a database's first administrator, and
  another when access was lost.
- `nucleus service` — the server as this machine's service.
- `nucleus migrate`, `dump`, `codegen` — versioned schema changes, the
  schema as SQL, typed code from it.
- `nucleus restore`, `status`, `cluster`, `promote`, `witness` — backups,
  health, replicas and clusters.
- `nucleus mcp` — a Model Context Protocol server on stdin and stdout
  (`modules/mcp`), for AI assistants: a local database or a server.

See the repository's [README](../../README.md) and [DOCS.md](../../DOCS.md)
§6 and §9.  `tests/cli.rs` drives the binaries.
