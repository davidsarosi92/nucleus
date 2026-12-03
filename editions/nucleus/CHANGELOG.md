# Changelog

## Unreleased

- `nucleus cluster status`: every member of a cluster, each asked — role,
  epoch, lease, lag or replicas, and who takes writes (PLAN.md §M17.5 R6).
  `--max-slot-log <MiB>` caps the log a replica's slot may hold;
  `nc_drop_slot(name)`, `nc_catalog.cluster`, and the replication's
  metrics (`nucleus_replication_*`, `nucleus_replica_*`,
  `nucleus_cluster_*`); alert rules in `docs/alerts/replication.yml`.
  `--replication-timeout <s>`: a replica's stream silent that long is cut;
  `--peer-tls-ca <file>`: the members reach each other over TLS.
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

## 0.1.0 — 2026-10-18

- The full edition: `nucleus kv`, `nucleus sql` / `ncsql`, `nucleus server`
  with the `ncp` front end and pg-compat's (`--pg-compat`, `--front-end`).
