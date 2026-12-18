# Changelog — nucleus

The server, the CLI (`nucleus`, `ncsql`), the Rust crates (the Rust
driver, `nucleus-client`, among them) and the embedded library share one
version (`Cargo.toml`, PLAN.md D15).  The modules keep their own
(`modules/*/CHANGELOG.md`), and so do the drivers
(`drivers/*/CHANGELOG.md`).  Which versions work together, and each
format's and the protocol's version: `docs/compatibility.md`; each
release's notes list what changed in them (`scripts/compat.py release`).

## Unreleased

- Clusters: a node whose address refuses a connection — or, behind a
  proxy or load balancer, resets it before the handshake — is taken for
  gone at once, not after the adaptive election timeout: the longest
  stall after a node is killed 3–4.7 s → 1.2–2.6 s in the Jepsen test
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
