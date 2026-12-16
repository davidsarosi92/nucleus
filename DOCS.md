# nucleus — documentation

> **What this file is:** the *current state* — every component that exists,
> its API and its quirks.  The roadmap is [PLAN.md](PLAN.md); when a
> milestone ships, its design notes move here.

## Contents

| § | Section |
|---|---------|
| 1 | Repository layout |
| 2 | Building and testing |
| 3 | Platform layer (`nucleus-platform`) |
| 4 | Storage layer (`nucleus-storage`) |
| 5 | Transaction layer (`nucleus-txn`) |
| 6 | KV contract (`nucleus-kv`) and the CLI |
| 7 | d-os settings store (`integrations/d-os`) |
| 8 | SQL layer (`nucleus-sql`) |
| 9 | Server (`nucleus-server`) |
| 10 | The nucleus protocol (`ncp`) |
| 11 | Drivers (`drivers/`) |
| 12 | Change log |

---

## 1. Repository layout

| Path | Crate | Contents | Milestone |
|------|-------|----------|-----------|
| `crates/platform` | `nucleus-platform` | file system, clock and randomness traits; real and simulated implementations; simulation harness | §M0 |
| `crates/storage` | `nucleus-storage` | page format, pager, buffer pool, B+tree, WAL, store, engines behind it (§4.6) | §M1–§M4 ✅, §M14.28 L1 |
| `crates/txn` | `nucleus-txn` | MVCC, snapshot isolation, GC | §M5 ✅ |
| `crates/kv` | `nucleus-kv` | the KV contract and the local `Database` | §M6 ✅ |
| `crates/range` | `nucleus-range` | the keyspace cut into ranges: descriptors, the router, splits and merges — a KV implementation over the local one (§6.6) | §M18 |
| `crates/kernels` | `nucleus-kernels` | the vectorized executor's batch kernels, compiled per CPU level and chosen at run time; a neural network's forward pass (f32 matrix product, GELU, softmax, layer normalization) | §M14.20, §M14.22 |
| `crates/sql` | `nucleus-sql` | types, encodings, catalog (`nc_catalog`), parser, binder, optimizer, executor, sessions; the extension API (`ext`) | §M7–§M14.5, §M14.19 |
| `crates/wire` | `nucleus-wire` | the nucleus protocol's wire format, for both ends: versions, message kinds, value tags, frames, values, the columnar layout (§10) | §M14.20 W8 |
| `crates/server` | `nucleus-server` | front ends (the nucleus protocol), authentication | §M12, §M14.7, §M14.19 |
| `crates/client` | `nucleus-client` | the Rust driver | §M14.6–§M14.8 ✅ |
| `crates/testkit` | `nucleus-testkit` | the sqllogictest runner and the SQL layer's scripts, for the core, front ends and modules | §M14.19 |
| `modules/pg-compat` | `nucleus-pg-compat` | PostgreSQL compatibility: the protocol, `pg_catalog`, `information_schema`, the `pg_*` functions (its own README) | §M12, §M14.5, §M14.19 |
| `modules/mongo-compat` | `nucleus-mongo-compat` | MongoDB compatibility: the wire protocol's CRUD and queries over collections, BSON as Extended JSON (§8.42; its own README) | §M16 Q5 |
| `modules/ndjson` | `nucleus-ndjson` | the sample protocol adapter: newline-delimited JSON over TCP onto streams' appends and entries from a `seq` (§8.46; its own README) | §M16.5 S6 |
| `modules/tls` | `nucleus-tls` | TLS over rustls, for the front ends and the Rust client | §M14.25 ✅ |
| `modules/oidc` | `nucleus-oidc` | OpenID Connect: logins by identity tokens | §M14.25 ✅ |
| `modules/ldap` | `nucleus-ldap` | LDAP: passwords checked by a directory | §M14.25 ✅ |
| `modules/http` | `nucleus-http` | just enough HTTP/1.1 over TLS for the modules that call out (oidc, embeddings) | §M14.22 |
| `modules/embeddings` | `nucleus-embeddings` | embedding model providers: OpenAI-compatible endpoints, Cohere, Voyage (§8.23) | §M14.22 |
| `modules/local-models` | `nucleus-local-models` | the `local` model provider: models run inside nucleus — WordPiece and Unigram tokenizers, BERT and XLM-RoBERTa encoders on `ext::kernels`, files from Hugging Face or a directory kept in the database (§8.23) | §M14.22 |
| `modules/mcp` | `nucleus-mcp` | a Model Context Protocol server: AI models list, describe and query a database (§6.5) | §M14.10 |
| `modules/console` | `nucleus-console` | the web console: a front end serving a page to browse tables, run SQL, see plans drawn and the linter's findings (§9) | §M14.17 |
| `modules/prometheus` | `nucleus-prometheus` | Prometheus: the metrics as `GET /metrics` (text format, OpenMetrics) and the health checks `/health/live`, `/health/ready`, `/health/primary`, `/health/replica` (§8.38, §9) | §M14.18, §M17.5 |
| `modules/otlp` | `nucleus-otlp` | OpenTelemetry: the metrics pushed to a collector over OTLP/HTTP (§8.38) | §M14.18 |
| `modules/signals` | `nucleus-signals` | stop requests: `SIGTERM`, `SIGINT`, `SIGHUP` (Ctrl-C, Ctrl-Break, a console closing on Windows) handed to the server as a call, through the `ctrlc` crate — the core has no signal handling (§9) | issue #17 |
| `modules/aws` | `nucleus-aws` | what the AWS modules share: Signature Version 4, credentials, region and endpoint from the AWS SDKs' variables | §M14.18, §M14.30 |
| `modules/s3` | `nucleus-s3` | Backups in S3-compatible object storage (`s3://bucket/prefix`), AWS Signature Version 4 (§8.30) | §M14.18 |
| `modules/pkcs11` | `nucleus-pkcs11` | the keyring's root key in an HSM or any PKCS#11 token (`--root-kms 'pkcs11:token=<t>;object=<k>?module-path=<lib>&pin-source=<file>'`, RFC 7512): data keys encrypted in the token by an AES-256 key with AES-GCM, the purpose as additional authenticated data; through `cryptoki`; tests against SoftHSM2 | §M14.30 |
| `modules/azure-kv` | `nucleus-azure-kv` | the keyring's root key in Azure Key Vault (`--root-kms azure-kv:<vault>/<key>`): data keys encrypted by the vault's RSA key (RSA-OAEP-256), the purpose bound inside; tokens from a service principal, workload identity or a managed identity; a stand-in Key Vault for tests (`mock`) | §M14.30 |
| `modules/gcp-kms` | `nucleus-gcp-kms` | the keyring's root key in Google Cloud KMS (`--root-kms gcp-kms:projects/…/cryptoKeys/<k>`): data keys encrypted there, the purpose as additional authenticated data; tokens from application default credentials; a stand-in Cloud KMS for tests (`mock`) | §M14.30 |
| `modules/vault-transit` | `nucleus-vault-transit` | the keyring's root key in Vault's or OpenBao's Transit engine (`--root-kms vault-transit:[<mount>/]<key>`): data keys encrypted there, the purpose as associated data; a stand-in engine for tests (`mock`) | §M14.30 |
| `modules/aws-kms` | `nucleus-aws-kms` | the keyring's root key in AWS KMS (`--root-kms aws-kms:<key>`): data keys wrapped by `Encrypt`, unwrapped by `Decrypt`; a stand-in KMS for tests (`mock`) | §M14.30 |
| `editions/nucleus` | `nucleus-cli` (binaries `nucleus`, `ncsql`) | the full edition: `nucleus kv`, `nucleus sql` / `ncsql`, `nucleus server` with every front end, `nucleus mcp` | §M6, §M12, §M14.6 ✅ |
| `editions/embedded` | `nucleus-embedded` (a `cdylib`, `staticlib` and `rlib`) | the embedded edition: a database in memory or in a directory inside the application, its sessions over the nucleus protocol through a pipe in the process, behind a C API (`include/nucleus_embedded.h`) that Python and Node load (§11, *In the process*); for `wasm32-wasip1` the browser's, its sessions stepped (§11, *In the browser*) | §M14.23 |
| `integrations/d-os` | `nucleus-dos-settings` (binary `nucleus-settings`) | the d-os settings service and app manifest | §M6, §M6.5 ◐ |
| `drivers` | — | drivers for C, C++, Python, JS/TS, Java, Swift (§11); Python's platform wheel (`build_wheel.py`) and JavaScript's Node-API addon (`native/`) for the embedded edition; JavaScript's browser entry (`src/browser.ts`, the engine in WebAssembly, `wasm/build.sh`); iOS — the Swift package's `NucleusEmbedded` over `NucleusEmbedded.xcframework` (`swift/build-xcframework.sh`) — and Android, a Kotlin library (`android/`, an AAR) | §M14.8 ✅, §M14.23 |
| `examples` | `nucleus-example` (Rust) | the quickstart in every driver's language | §M14.8 ✅ |
| `playground` | — | the console's page on the browser edition, the tutorial as its tour; `build.sh` (a static site), `test.mjs` (headless Chrome) | §M14.17 |
| `examples/extension` | `nucleus-example-extension` (binary `geo-demo`) | the sample module `geo`: a type, a function, a catalog view; the guide for writing a module (its README) | §M14.19 ✅ |
| `scripts` | — | `package.sh` (archives, `.deb`, `.rpm`), `install.sh` / `install.ps1` (a release installed, its sums checked), `manifests.sh` (the Homebrew formula, the winget manifests), `image-context.sh` (the image's build context), `psql-smoke.sh`, `driver-tests.sh`, `ci-tools.sh` (CI's tools for running its scripts locally), `precheck.sh` (what CI would find on other platforms, before a push), `s3-test.sh`, `kms-test.sh`; `gen-word-breaks.py`, `gen-stop-words.py` (the text analyzers' tables, §8.19) | §M6, §M12, §M14.8, §M14.17, §M14.21 |
| `packaging` | — | the container image's `Dockerfile` (§6.3) | §M14.17 |
| `monitoring` | — | Prometheus alert rules and their `promtool` tests, a Grafana dashboard, `test.sh` (the real Prometheus and OpenTelemetry Collector against a server; MIT, to copy from) (§8.39) | §M14.18 |
| `docs/llm.md` | — | the dialect for AI models: what there is, what is missing and what to use instead, the catalog, hints, the analyzer | §M14.10 ✅ |
| `docs/memory.md` | — | the guide to memory for AI applications: a knowledge base with citations, a memory per user, read records, erasure, backups — in SQL, Python, JavaScript and over MCP | §M14.24 ✅ |
| `docs/benchmarks.md`, `bench/` | — | the benchmark suite against PostgreSQL (`bench/run.py`, run in CI, `--engines btree,lsm` a system a table engine; `wamp/wamp.py`, write amplification, `--engine=lsm`, `--values=random`; `crates/sql/tests/ycsb.rs`, YCSB A, B and E on either engine; `tpch.py`, `clickbench.py`; `phases.py`, one build against another step by step; `bench/ann/`, the HNSW storage models on the KV with hnswlib and pgvector as references, and `sql.py`, the index through SQL; `bench/text/`, the full-text data), its latest results and targets | §M14.11, §M14.12 V4, §M14.21 |

`crates/` is the core and the public API crates; `modules/` are modules,
each a folder built to leave the repository (its own README, changelog,
licence and version; dependencies on the public API crates only, by
version and path; in code, of `nucleus-sql` only `nucleus_sql::ext`);
`editions/` are the builds that choose modules.  `scripts/check-boundaries.py`
checks this both ways and `scripts/detach-test.sh` builds and tests every
module from its packaged form alone (§2).

Workspace-wide: Rust edition 2024, toolchain pinned in `rust-toolchain.toml`
(rustup installs it on first use), `unsafe_code` forbidden, `missing_docs`
warned, clippy warnings are errors in CI.  One exception to the first:
`nucleus-kernels` denies unsafe code instead and allows it in its
`kernel!` macro alone, to call a kernel's copy compiled for a CPU feature
once the CPU was found to have it (§8.5).

## 2. Building and testing

```sh
cargo test --workspace                           # everything
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo build --target i686-unknown-linux-musl     # any target in PLAN.md "Build targets"
```

CI (`.github/workflows/ci.yml`) runs fmt and clippy, then builds every build
target and runs the tests on all of them except `x86_64-apple-darwin` (built
only); on Linux it also runs the real `psql` against `--pg-compat`
(`scripts/psql-smoke.sh`, §9) and `mongosh` and pymongo against
`--mongo-compat` (`scripts/mongo-smoke.sh`, §8.42), the `drivers` job runs every driver's
tests and every example against a server (`scripts/driver-tests.sh`, §11),
and the `modules` job checks the module boundaries and detaches every
module (§1):

Before a push, `scripts/precheck.sh` finds what CI would find on the
platforms the machine does not run — most of CI's failures were code
that builds on one platform and not another (`std::os::unix` outside
`cfg(unix)`, a C `unsigned long` taken for 64 bits, a warning only
another platform's `cfg` shows, under CI's `-D warnings`) or a test
that starts a thread under WASI: format, clippy, the module boundaries,
`cargo check` of the workspace for Windows and 32-bit Linux and of the
core crates and the embedded edition for WASI, Android and iOS (ring's
C code compiled for the check by LLVM against stand-in headers), then
the wasm job's tests under Node's WASI (`--quick` leaves them out).

```sh
scripts/precheck.sh                              # before a push (~5 min; --quick ~30 s)
cargo build --release -p nucleus-cli
scripts/driver-tests.sh target/release/nucleus [rust python js java c cpp]
scripts/psql-smoke.sh target/release/nucleus     # needs psql
scripts/check-boundaries.py                      # core ↛ modules; modules → public API only
scripts/detach-test.sh [<module package> …]      # cargo package, then test each unpacked copy
scripts/ci-tools.sh                              # CI's tools, pinned and checked, into target/ci-tools
T=target/ci-tools; PROMTOOL=$T/promtool PROMETHEUS=$T/prometheus OTELCOL=$T/otelcol \
  monitoring/test.sh target/release/nucleus      # the rules' tests, a real Prometheus and collector
RCLONE=$T/rclone scripts/s3-test.sh target/release/nucleus   # backups in a real S3 server
MOTO_PYTHON=$T/moto/bin/python VAULT=$T/vault \
  scripts/kms-test.sh target/release/nucleus      # the root in AWS KMS (moto), Vault Transit, SoftHSM2
```

A test-kit script whose results claim PostgreSQL's is checked against a
real one (Docker's `postgres:18-alpine`, or `--psql`): `scripts/slt-pg.py
check crates/testkit/slt/65_json.slt`; `fill` writes PostgreSQL's results
in.  Records after `# nucleus-only:` are nucleus's on purpose, and left
out.

The detachability test packages the core crates and the modules
(`cargo package`, which also builds each from its package against the
others'; in a target directory of its own, fresh each run, since cargo
reuses a registry crate of an unchanged version), unpacks each module
into an empty directory, points its nucleus dependencies at the packaged
core crates (`[patch.crates-io]`) and runs its tests there.

  The `i686` musl tests run as 32-bit binaries on a 64-bit Linux
kernel, which is what catches 64-bit `usize` assumptions.  The `tls` module's
cryptography (ring) has C and assembly, so a musl target needs a C
compiler for it: `musl-gcc` (Debian / Ubuntu `musl-tools`) for x86_64 and
aarch64, the multilib `gcc` for i686 — CI sets `CC_<target>`, e.g.
`CC_x86_64_unknown_linux_musl=musl-gcc`.

**Simulation tests** take their seeds from `harness::run` (§3.4).  The test
profile builds with `opt-level = 1` (debug assertions on), because the crash
sweeps replay workloads thousands of times:

```sh
NUCLEUS_SEED=0xf4a13e02e1757317 cargo test crash_keeps   # rerun one failing seed
NUCLEUS_SIM_CASES=10000 cargo test -p nucleus-platform   # search more seeds
```

**Fuzzing** (PLAN.md §M14.29 S2; `fuzz/README.md`): `fuzz/` is a crate of
its own (its own workspace, built only by `cargo fuzz` on a nightly
toolchain with AddressSanitizer) with a target for every input that
crosses a trust boundary — `sql_parse`, `values` (every type's text
input), `text_search`, `copy`, `ncp`, `pg_wire`, `scram`, `jwt`, `disk`
(a real database's pages and WAL patched, checksums sealed again or not,
then opened, checked and read) and `model_files`.  An error is an answer;
a panic, a hang, a memory error or an allocation past the limit is a
finding.  The front ends serve any byte stream
(`nucleus_server::handle_native_stream`, `nucleus_pg_compat::handle_stream`:
no TLS, no client address), so the protocol targets need no socket;
their database is in memory under the machine's clock with
`statement_timeout` at 250 ms.  Seeds are kept in `fuzz/seeds/`
(`fuzz/seeds.py` makes them: the sqllogictest statements, recorded
driver and psycopg sessions, a computed SCRAM exchange, tiny model
files); CI's `fuzz` job runs each target three minutes a change, its
corpus kept between runs:

```sh
cd fuzz && cargo +nightly fuzz run -O ncp corpus/ncp seeds/ncp -- -max_total_time=300 -rss_limit_mb=2048 -timeout=10
```

## 3. Platform layer (`nucleus-platform`)

The only way any nucleus code reaches files, time or randomness (PLAN.md
principle 4).

### 3.1 Interface

- `Platform` — `fs()`, `clock()`, `rng()`, `parallelism()` (the threads
  work can usefully run on: the CPUs on the real platform, asked of the
  OS once, when it is made; 1 in the simulation).
- `FileSystem` — `open(path, OpenMode)`, `remove_file`, `rename` (atomic
  replace), `create_dir_all`, `list_dir` (sorted names), `exists`,
  `sync_dir`.
- `File` — positional only, no cursor, all `&self` (shareable between
  threads): `read_at`, `write_at`, `read_exact_at`, `write_all_at`, `sync`,
  `sync_order` (the writes so far ordered before any later one, whatever
  the sync policy — a barrier on macOS, `sync` elsewhere and by default:
  for a sync whose writes a later full sync makes durable anyway),
  `size`, `set_len`.
- `OpenMode` — `ReadOnly`, `ReadWrite`, `Create`, `CreateNew`; none
  truncates.
- `Rng::fill_unpredictable(buf)` — the operating system's generator on
  the real platform (UUIDs, tokens); the simulation's seed in a
  simulation.  `Kv::random_bytes` (§6.1) and `CallContext::random` reach it.
- `Clock` — `now()` monotonic since platform creation, `wall()`, `sleep(d)`
  (the simulated clock advances by `d` at once and waits at most 1 ms of
  real time, so threads backing off on the simulation still spread out).
- `Rng` — `next_u64`, `below`, `chance_ppm`, `fill_bytes`.  **Not
  cryptographic.**  `SplitMix64` is the implementation everywhere.

**Durability rule** (enforced by the simulation): a write is visible at once
but durable only after `File::sync`; a directory entry change (create,
remove, rename) is durable only after `sync_dir` of its parent.  **A failed
`sync` means the unsynced writes are lost**, even if a later `sync`
succeeds — callers must treat it as fatal for that data.

### 3.2 Real platform (`real::RealPlatform`)

`std`, but for one call.  `sync` follows the platform's `SyncPolicy`
(PLAN.md D17; `RealPlatform::with_sync`, the KV's `Options::sync`, the
server's `--sync`): `Full` is `File::sync_data`, which std implements as
`fdatasync` on Linux/d-os (a length change made durable, the file's
times not — PostgreSQL's and SQLite's choice there; PLAN.md §M14.28 L0),
`fcntl(F_FULLFSYNC)` on macOS (verified in std's `sys/fs/unix.rs`) and
`FlushFileBuffers` on Windows; `Ordered`, the
default, is the same except on macOS, where it is
`fcntl(F_BARRIERFSYNC)` — the writes before it reach the drive before any
after it, without flushing the drive's cache, so files are never left
inconsistent and a crash of the process or the OS loses nothing synced,
while a power loss may lose the last syncs (as PostgreSQL's and SQLite's
macOS defaults).  A file system without barriers gets the full sync.
That `fcntl` and macOS's `sysctlbyname("hw.memsize")` are the crate's
only unsafe code (std has neither call; `barrier_sync`,
`real::physical_memory` — the memory the process may use: the machine's,
or a container's cgroup limit below it, read from `/proc` and
`/sys/fs/cgroup` on Linux; `None` elsewhere).  The simulation's sync is the full one: a power loss
under `Ordered` leaves the files as a crash before the last syncs would,
which the simulation tests.  Positional I/O is
`pread`/`pwrite`, on Windows `seek_read`/`seek_write` (std maps
`ERROR_HANDLE_EOF` to `Ok(0)`).  `sync_dir` opens and `fsync`s the directory
on POSIX (the full `fsync`: what `fdatasync` makes of a directory is not
specified; on macOS by the policy) and only checks that it exists on
Windows (directories cannot be opened as files there; NTFS journals
metadata).  `FileSystem::writes_in_place` is true but on Apple's systems:
APFS writes a changed block elsewhere (copy-on-write), so a synced
overwrite costs it more than an append (measured: 16 KiB written a small
commit against 10–11); the simulation answers by its seed (or
`SimFs::set_writes_in_place`), so the seeded tests run both ways.  The
RNG seed comes from `getrandom`.

### 3.3 Simulated platform (`sim::SimPlatform`)

In memory, deterministic from `SimPlatform::new(seed)` while one thread
drives it.

- **Two images per file**, current (reads) and durable (survives a crash);
  `sync` applies the queued operations to the durable one.  The namespace
  has the same two layers; `sync_dir` makes one directory's entries durable.
- **Crashes**: `sim_fs().crash()` now, or `crash_after_ops(n)` — the n-th
  operation from now crashes instead of running and fails with
  `SimFault::Crash`; `crash()` cancels a scheduled crash.  After a crash every old handle fails with
  `SimFault::StaleHandle`; the file system itself carries on, as after a
  restart.  An entry whose parent directory did not survive is gone too.
- **`CrashMode`**: `DropUnsynced` (default) loses everything unsynced.
  `Torn` keeps a random subset: each unsynced write survives, is lost, or
  survives in some of its 512-byte sectors (`SECTOR_SIZE`), never part of
  one; each length and directory change survives or not.
- **`Faults`**: per-million probabilities of read, write and sync errors
  (`SimFault::Injected`).  An injected write error changes nothing; an
  injected sync error forgets the pending writes ("fsyncgate").
- `sim_fault(&io::Error)` tells simulated failures apart from real errors.
- Paths are component lists (`/a/b` = `a/b`); `..` is refused; directories
  cannot be renamed.
- `sim_clock().advance(d)` (and `clock().sleep(d)`) is the only thing
  that moves time.  Wall time
  starts at 2026-01-01T00:00:00Z.

### 3.4 Harness (`harness`)

`harness::run(name, default_cases, |seed| …)` runs a case per seed.  Seeds
are fixed per test name, so `cargo test` is reproducible.  On failure it
prints the seed and the command to rerun it; `NUCLEUS_SEED` runs one seed,
`NUCLEUS_SIM_CASES` changes the count.

### 3.5 Tests

- `tests/conformance.rs` — the same assertions against the real OS (temp
  dir), the simulation and the file system in memory: I/O semantics, open modes, rename, directories,
  clock, RNG.  Runs on every CI target.
- `tests/sim.rs` — durability, directory sync, rename atomicity, fsyncgate,
  injected faults, scheduled crashes, determinism, torn sectors, and a
  proptest property: after a torn crash every byte is either its last-synced
  value or one a later write put there.  Checked against mutations of the
  crash logic (keeping unsynced writes whole, or in part): each fails a test.

### 3.6 In memory (`memory::MemoryPlatform`)

A database in memory as a product (§M14.23: `:memory:` in the embedded
edition): `MemoryFs` keeps each file as one byte vector, shared by the
file's open handles (a removed or renamed file stays readable through a
handle opened before, as on POSIX) — no durable second image and no
faults, as the simulation has, so a database in memory costs what its
files hold (`MemoryFs::bytes`).  `sync` and `sync_dir` do nothing (the
files go with the process); locks are exclusive per path while held;
`writes_in_place` is true.  Time and randomness come from another
platform — `MemoryPlatform::new()` the machine's (`RealPlatform`),
`MemoryPlatform::with(p)` any.  `tests/conformance.rs` runs its
assertions against it too.

### 3.7 A pool of slots (`slots::SlotPlatform`)

The browser edition's files (§M14.23): a browser opens an OPFS file for
synchronous access only in a worker and only by an asynchronous call,
which the synchronous engine cannot wait for mid-statement — so the host
opens a pool of files ahead (the `Slots` trait: `count`, `read`, `write`,
`size`, `truncate`, `flush`, by slot number; slots may be added between
calls) and `SlotFs` keeps the database's files in them, SQLite's
`opfs-sahpool` idea.  Each slot is one file: a 4 KiB header, then its
bytes.  The header is two 2 KiB copies, each `NCSLOT01`, a generation,
the path's length and bytes, and an FNV-1a checksum; a write goes to the
copy not holding the latest, with a generation above every other in the
pool, and is flushed at once.  So a torn header write leaves the other
copy (the slot as it was), and a rename — the moved file's header
rewritten with the new path, then the replaced file's slot freed — that
a crash cuts between leaves two slots naming the path, of which the
newer wins when the pool is next read (the stale one freed).  Opening,
creating, renaming and removing are header writes on handles already
open; directories are not stored (one exists where it was made in this
run or where a file lies under it); `sync_dir` does nothing (headers are
flushed as written).  A removed or replaced file stays readable through
handles opened before: its slot is reused only when they are dropped.
With every slot taken a new file fails with `StorageFull`;
`free_slots()` tells the host when to add more (it keeps eight free,
adding sixteen).  Locks are per path within the pool, which one page
holds at a time (OPFS's handles are exclusive).  `MemorySlots` is a pool
in memory for tests; `tests/conformance.rs` runs against a pool of
sixteen, and `nucleus-kv`'s contract test opens a database on one, then
again on the same slots.

## 4. Storage layer (`nucleus-storage`)

Bottom to top: page format → pager → buffer pool → B+tree → WAL → store.
Every layer reaches files only through `nucleus-platform`.

### 4.1 Page format (`page`)

A database file is an array of 8 KiB pages (`PAGE_SIZE`); page `n` is at
offset `n × 8192`.  Every page starts with a 24-byte header (little-endian):

| Offset | Size | Field |
|-------:|-----:|-------|
| 0  | 4 | CRC-32C of bytes `4..8192` |
| 4  | 1 | page type |
| 5  | 3 | reserved, zero |
| 8  | 8 | birth: the commit (pager `seq`) that made the page durable (§M14.13; 0 in files from before) |
| 16 | 8 | the page's own id |

Payload: 8168 bytes (`PAYLOAD_SIZE`).  Types below 16 belong to the pager
(0 unused, 1 header, 2 free list); the B+tree uses 16 leaf, 17 internal,
18 overflow.  Verification names the failure: `checksum mismatch`, `never
written (all zeros)`, `page id mismatch (misdirected write)`.  `crc32c` is
CRC-32C by the CPU's instructions where it has them (ARMv8 CRC, SSE 4.2;
`nucleus_kernels::crc32c`; three streams over neighbouring blocks at
once, joined by shifting with tables — Mark Adler's `crc32c.c`, Intel's
iSCSI paper —, an 8 KiB page in 353 ns rather than one stream's 934 on
Apple M-series, §M14.20 W5), else portable and table-driven — the same
value, checked against the RFC 3720 vectors and against each other.

### 4.2 Pager (`pager::Pager`)

**The rule: the durable state is immutable.**  `write_page` accepts only
pages allocated since the last `sync` (else `Error::Immutable`).  Changing a
committed page means copying it; a freed committed page goes to *pending*
and becomes free after the next commit.  A page allocated and freed within
one epoch is free at once.  So a crash at any moment leaves the last
committed state untouched, and `sync` moves to a new one with one header
write.

**API.**  `create`, `open`; `read_page`, `read_pages` (a run of
neighbouring pages in one read, each verified; reads go through a buffer
each thread keeps, so a page is copied once into its own memory and
nothing is zeroed first), `write_page`, `is_writable`,
`allocate` (lowest free page, else grows the file — on disk ahead of
the pages, by zeros an eighth of its length at a time, 1 to 64 MiB: a
write into blocks the file has costs a fraction of one that makes APFS
allocate them; zeros past the header's page count are not the
database's — but a run of 16 pages or more written past the end
(`write_run`, a checkpoint's appended pages) grows the file by its own
write, since zeros ahead of it wrote its pages twice; pages it skips
read as never written), `free` (refuses double
frees); `meta`/`set_meta` (16 `u64` slots committed atomically with the
pages); `sync`, `close`; `check` (on-disk free list vs. memory, no page in
two places), `accounting` (free / pending / free-list pages / allocated).
A read checks its page id against the page count and the poisoned flag
mirrored in atomics, not under the pager's lock (§M14.20 W5: a parallel
scan's workers queued on it — 14 % of TPC-H Q1's time on row tables).

**Header** — pages 0 and 1; copy `seq % 2` holds sequence number `seq`; a
commit writes the older copy, `open` takes the valid copy with the highest
`seq`.  Payload: magic `NUCLEUS\0`, format version (4, 5 encrypted;
files of versions 1 — before compressed values and key prefixes — and 2
and 3 — before key heads — are read, and say 4 or 5 from their next
commit on, so an older build refuses them rather than misreads them),
page size, `seq`, page count, first free-list page, free count, 16 meta
slots.

**Free list** — a chain of free-list pages (`next u64, count u32`, then up
to 1019 page numbers each), rewritten by every commit into pages the
previous state does not use; the previous free-list pages are free in the
new state.  Nothing leaks: after a crash every page is live, free, or
beyond the page count.

**`sync` order:** write the new free list; extend the file to the page
count (unwritten allocated pages become zeros); a sync ordering the
pages before the header (`sync_order`); write the header copy; `fsync`.
Any failure poisons the pager.

**A commit in two halves** (§M14.20 W4): `sync` is `freeze(meta)` then
`commit_frozen`.  `freeze`, under the pager's lock, takes the state as it
is — the pages allocated so far, the meta slots — as the next to commit,
computes its free list (its pages taken out of the free set, or past the
end) and returns at once; its pages are *frozen*: no longer writable (a
writer copies them, as it copies durable pages), still written back
(`write_page` accepts them; `is_frozen`).  Writing goes on meanwhile in
pages the frozen state does not use — allocated from its free pages or
past its end; a page freed after the freeze is free only after the next
commit.  `commit_frozen` writes the free list and the header without the
lock.  A write past the pages the file is known to hold takes the lock,
as the commit's extension of the file does, so the two never race (by
construction; a single-threaded simulation cannot interleave them).  One
commit in flight at a time.  `create` builds the file as
`<path>.creating`, syncs it, renames it into place and syncs the directory.

**Births and dead lists** (§M14.13, ZFS's).  `write_page` stamps a page
with its *birth*, the commit that makes it durable — the next one for a
page allocated now, the one in flight for a frozen page, the one after
it for a page allocated while one is in flight — in the header's LSN
field; fixed at allocation, so a page copied on write is never older
than its children.  `set_space(branch, Space { origin, points })` tells
the pager what a free in a branch means (none: a plain free, as for the
main branch without branches and `NO_BRANCH`): `release(id, branch,
birth)` keeps a page born at or before the branch's origin (an
ancestor's), puts one of its own born at or before its latest branch
point on that point's *dead list* (`take_dead`, `dead`), and frees the
rest as `free` does; `keeps` says which, beforehand.  `next_seq` is the
commit the next freeze makes.

### 4.3 Buffer pool (`buffer::BufferPool`)

`fetch(id) -> PageRef` pins a page (dropping the `PageRef` unpins);
`PageRef::read()` / `write()` take the frame's reader/writer latch, and
`write()` marks it dirty — after checking the pager's rule, so a missing
copy-on-write fails at once.  `create(type)` allocates a page into a frame;
`free(id)` drops it (must be unpinned; a dirty page of a commit in flight
is written back first — the frozen state still holds it: from the
commit's freeze until its `flush_frozen` ends, kept for that flush to
write with its other pages, in the file's order, and else at once).
`free_in(id, branch)` is a branch's free (§M14.13): with the page's
`birth(id)` (the pager's for a page not durable yet, else the header's)
it asks `Pager::keeps` and leaves a page another branch still reads
cached, then `Pager::release`s it.  A write-back stamps the birth into
the cached page too, so the header in memory says what the file does.
`flush_frozen` writes back the dirty pages of the commit in flight while
writers go on — and readers: in the file's order, each run of
neighbouring pages (up to 1 MiB) with one write (`Pager::write_run`;
PostgreSQL's checkpointer sorts its buffers so), each page copied under
its shard's read lock, so hits go on and a load or an eviction waits for
one page's copy, not the shard's write (holding the shard's write lock
through it, a checkpoint after a large build held searches up for
seconds).  A frozen page does not change, so its dirty flag is cleared
once its run is written: an eviction meanwhile writes the same contents
again rather than dropping a page the file lacks.  One flush at a time.  Eviction is the clock algorithm
over unpinned frames; dirty victims are written back first.  `flush`
writes every dirty frame, `sync` = flush + pager commit.  The frames are
split into up to 16 shards (at least 256 frames each; a page always in the
shard of its id), each with its own page table, free frames, clock hand and
reader/writer lock, so a parallel scan's workers do not queue on one lock.
A hit takes no lock: it finds the frame in its shard's index (an
open-addressed table of atomic words, written under the shard's lock,
read without it), pins it, and checks the frame's owner is still the
page — an eviction (or a free) clears the owner before it looks at the
pins, a hit pins before it looks at the owner, so one of the two sees
the other; a page not in the index (or found changing) is looked for
under the shard's read lock.  Hits are counted on stripes, a cache line
each, a thread adding to its own; a frame's pin count and reference bit
are atomics, the bit written only when it changes, and the page table
hashes a page id with one multiplication.  Each shard and each frame
takes a 128-byte cache line of its own, so threads pinning neighbouring
frames or finding pages in neighbouring shards do not write one line.
A tree's root, read by every descent, is read from the thread's own copy
(`read_copy`; a few a thread, made the second time a root is met
unchanged): good while its frame holds the page with the same version —
a frame's version moves with every write latch and every page put in it
— two loads, no pin, no latch.  A tree's pages change only under its
store's lock held for writing, which its readers exclude, so a copy
found good stays so while the reader holds the tree.  The store's lock
is striped (`striped::Striped`, 16 stripes): a reader takes its thread's
stripe's read lock, a writer every stripe's — tried, never waited for:
the stripes taken kept while the others are tried again, and readers
holding no read guard wait meanwhile, asleep on a door the writer holds
shut (an `RwLock<()>`) until it has let every stripe go, then woken
together by one opening — not asleep on the stripes, each of which,
let go, woke its readers, who took the processor from the writer while
it held the others (gh #19, #21: 99 % of a write's time, 23 ms on two
cores) — (else readers coming back at once starved the writer: CI's Windows and
iOS runners hung; and readers waiting by spinning took the processor from
those the writer waited for: Windows and Android stalled); the writer
itself spins briefly, never yielding (on Windows a yield gave a busy
reader the processor for a whole time slice: ~390 ms a write), then
sleeps until a reader letting a stripe go wakes it (not polling with
sleeps, whose length is a timer's tick on some systems), and lets all
go after 5 ms —
a window doubled each time — to take them again later (so a reader
that reads again never waits for a writer, and one waiting for a
thread that reads waits a while at most); the tables sit in an `Arc` in
each stripe, which a writer holding them all takes out to change them.
Ten threads' reads by key (`crates/kv/examples/lookups.rs`, 2,000,000
keys cached) went from 1.6× one thread's speed to 5.7×: the one lock
word, the root's pin and latch and its shard's lock, written by every
read, had been most of their time (the Linux kernel's big-reader lock
and BRAVO's reader slots; LeanStore's and Umbra's version-checked
reads, safely, as a validated copy).  A read by key that needs only the
first entry at or after a key — a row's newest version at a snapshot,
where no intent is in sight — descends without a cursor
(`BTree::seek_one`: no path kept, the entry read into buffers its thread
keeps), a range made only where that entry does not settle it: one
thread's reads 860 → 780 ns.  A miss reads
the page without any (and reads again if a page was written back
meanwhile), so threads reading cold pages do not wait on each other.
`read_ahead(ids)` reads a run of consecutive page ids (up to 16, 128 KiB —
PostgreSQL's `io_combine_limit`) with one read, into frames not yet
referenced, so the clock takes them first if unused; pages cached
meanwhile are kept, and a write-back meanwhile drops the rest.  A run
in the clear is read into one buffer its pages share (`Page::of_run`, an
`Arc`): one allocation a run and no copy (8 KiB allocations serialized a
cold scan's threads in the system allocator); a page is copied out when
written to, and one kept while half or more of its run has gone is
copied out at its next hit, the buffer left to the rest (a page in use
holds 8 KiB, not the run's 128).  A B+tree
cursor moving to a leaf that is not cached reads the parent's next leaves
with it, the window growing with the leaves it has moved through since
its last seek (1, 2, 4 … 16, as Linux's read-ahead ramps up), so an index
lookup's entries across a leaf's end read one page and a scan soon reads
16 at a time (§M14.20 W5: with the pager's lock gone, `pread` 23 % →
10 % of TPC-H Q1's time on row tables).  A leaf a scan moves on to (not
the first after a seek) is read whole before its entries, a byte of
each 64 (`View::touch`): its lines' misses overlapped, not left to the
hardware prefetcher, whose cover of a leaf read entry by entry turned
on the page's layout (issue #1: TPC-H Q6 on one worker 806 → ~711 ms).  Errors: `PoolExhausted` (every
frame pinned), `Pinned`.  `stats()`: hits, misses, evictions, write-backs.

### 4.4 B+tree (`btree::BTree`, `node`)

Byte-string keys (≤ `MAX_KEY` = 1024) compared bytewise, values of any
size.  **Node format** (format version 4): kind (5 leaf, 6 internal),
count, the key prefix's length and offset, leftmost child, the key prefix
all the node's keys share, then a slot a key — its cell's offset and its
*head*, the first four bytes of the key past the prefix, big-endian —
and cells packed from the end.  A search compares the slots' heads as
integers and reads a cell only where a head ties with the key sought's
(`View::search`; LeanStore's heads, prefix truncation in internal nodes
as in leaves): a point lookup in a 2-million-row tree 1045 → ~800 ns.
Nodes of versions 1–3 (kinds 1–3: no heads, a 12-byte header, an
internal node without a prefix) are read as they are and rewritten in
the new form when changed.  Leaf cell `klen u16, flags u8, vlen u32, key, value`;
a cell over 2048 bytes moves its value to an overflow chain (`next u64,
len u32, data`) and stores `first page, length`.  Internal cell `klen u16,
child u64, key`; child `i` holds keys in `[keys[i-1], keys[i])`.

**Compression** (§M14.20 V5).  *Key prefixes:* a leaf (kind 3) stores the
prefix its first and last keys share — so all its keys — once, its cells
only the rest; sizes, splits and packing count the prefix once, so a leaf
holds more rows (a table's keys share their table and index ids and the
high bytes of their primary keys: a million-row table's file 93 → 61 MB).
Readers compare a key as prefix and rest (`node::KeyRef`).  *Values:* a
value of 1 KiB or more is stored compressed when that saves an eighth
(shorter ones save little and would be decompressed at every read — a
TPC-H scan spent a third of its time so; values stored compressed before
read as they were)
— an LZ block (LZ4's block format, `lz.rs`, no dependency), flag 2 in the
cell (`length u32, block`) or flag 3 in an overflow chain (`first page,
block length, length`); reads decompress, checking every length and
offset, so a damaged block is an error.  The decoder copies as LZ4's
does, in fixed 16-byte pieces that may run past a sequence's end into
room left after the output (a match overlapping itself a byte at a time
for 16 bytes, then 8 at a time a multiple of its period back), so a
short sequence is a few loads and stores, not a call to `memmove`:
2–2.5× the plain decoder on `hits`' text (1.2 → 2.4 GB/s in 1 KiB
blocks, 1.7 → 4.1 in 64 KiB), tested against it on blocks whole, cut
and damaged.  Large text and documents shrink;
rows of a few short columns do not (too little repeats within one).

**Checksums:** CRC-32C — the CPU's instructions where there are (chosen at
run time), else slicing-by-8 (eight bytes a step, tables built at compile
time); the same values as the bytewise definition, tested.

**Copy-on-write:** a node is rewritten in place only if its page is
writable; otherwise copied to a new page (old one freed) and the parent
updated, up to a new root.  **Balance:** split by bytes; a non-root node
under `MIN_FILL` (¼ page) after an insert or delete is merged with a
sibling, or the pair is split evenly; an internal root with one child is
replaced by it.

**API:** `create`, `open(root)`, `root`, `get`, `insert`, `remove`,
`set_workers(n)`, `apply_sorted(ops)` / `insert_sorted(entries)` (sets and removals sorted
by key, without repeats: each node read and written once for all the keys
reaching it; full leaves and full internal nodes packed to about 7/8, a
small last piece evened out with the one before — a sorted build's
appends leave its pages full, as PostgreSQL's `nbtsort` does; neighbours a batch of
removals left under `MIN_FILL` merged until they are not, seams of merged
internal nodes included; two leaves too large together are cut as a batch
cuts them, by their size as stored — two leaves whose keys each shared a
long prefix may share none together, so their even halves could each
outgrow a page), `range` / `range_rev` (bounds; going forward a
range checks its end on a key before reading the key's value, so the first
entry past the end — perhaps long, compressed, in overflow pages — is not
read), `cursor`
(`seek`, `seek_after`, `seek_near`, `seek_end`, `next_entry`, `prev_entry`),
`seek_group` (up to `GROUP` = 8 keys' first entries, the descents a
level at a time: each level's pages and their first kilobyte read for the
whole group before any is searched, so that their cache misses overlap —
group prefetching, AMAC; a page the keys next to each other share — the
root always — fetched and latched once; what a secondary index's row
fetches use), `destroy`,
`check` (ordering, separators, equal leaf depth, minimum fill, overflow
lengths, no page used twice; returns the pages used).  `&self` reads,
`&mut self` writes: callers wrap the tree in an `RwLock` (D11).  **Reads
in place:** `get` and cursors read pages through `node::View` (binary
search over the slots' key heads, a key, a child or an entry checked as
`decode` checks it) and copy out only the entry returned; a cursor keeps
its leaf pinned and its path as page ids, and `seek_near` stays in its
leaf when the key falls inside it (seeks to nearby keys in order — a
commit's checks — mostly without a descent).  Writes decode nodes into
structs, but a sorted batch's leaves (`apply_sorted`, so every commit):
a leaf's cells and the new entries are merged by reference and encoded
straight into the page (`node::encode_leaf`; the pieces cut as before,
checked against the decoded packing), so a commit that touches every leaf
allocates nothing per entry.  A batch reaching many leaves (64 or more)
prepares them on workers (`set_workers`; the store gives the platform's
CPUs, the simulation one): the leaves it reaches found first, then the
workers claim them in order (a counter) and merge and encode each into
a page of its own, at most 128 per worker ahead of the walk, while the
walk installs each as it reaches it — the page swapped into the pool's
frame, not copied — and rebuilds the internal nodes; pages freed and
taken in the order one thread takes them, so the tree is the same page
for page (tested so, with a filter and without, and through a pool of
48 frames that evicts all the time).  A worker reads only its leaf and
the leaf's overflow pages, which the walk touches only once it installs
that leaf; the two sides meet without a shared lock per leaf (each
result in its own slot; a condition variable only for a worker too far
ahead, or the walk finding its leaf not ready).  **Compaction filter:**
`apply_sorted_filtered(ops, &dyn LeafFilter)` lets the layer above drop
entries of the leaves the batch rewrites anyway — `drops(entries, drop)`
sees a leaf's keys and short values after the batch went in, one leaf at
a time on whichever thread prepares it, so it must be a pure function of
them (the MVCC engine drops the versions no snapshot sees, §5); a dropped
entry's overflow pages are freed with the rest.

### 4.5 Write-ahead log (`wal::Wal`)

Segments named by start LSN (20 digits, `.wal`); an LSN is a byte position
in the log.  Record: `len u32, crc u32 (CRC-32C of LSN ‖ payload), lsn u64,
payload`.  `append` → LSN past the record; `sync_to(lsn)` is group commit
(one `fsync` for everything appended; waiters for earlier LSNs return at
once); `replay(from, f)`; `truncate_before(lsn)`; `size`, `start`, `end`,
`durable`.  For erasure (§M14.24 R2b): `roll()` starts a new segment if
the current one holds a record (PostgreSQL's `pg_switch_wal`), so a
checkpoint after it can drop every older record; `truncate_before_zeroed`
overwrites the dropped segments and every spare with zeros, synced,
before they are deleted or kept as spares (in place; on APFS the old
blocks are the file system's).

**Preallocated and recycled segments** (where `writes_in_place`; PLAN.md
§M14.28 L0).  A segment is grown ahead of its records by zeros, a
mebibyte at a time up to the segment size, so a commit's sync writes its
block and no length; the segments a checkpoint drops are renamed to
spares (`<20 digits>.spare`, kept up to as many as that checkpoint
dropped, the rest deleted) and renamed into the next segments
(PostgreSQL's recycled segments).  A spare's old records carry older
LSNs, which the checksum folds in, so none passes for a record at its new
place.  Elsewhere (APFS) segments grow as written and dropped ones are
deleted, as before; spares found there are deleted.

**Crash rules.**  `open` cuts a torn tail of the last segment — in a
preallocated one holding anything but zeros past its last whole record
(a torn record, a recycled file's older ones, or a record of its own that
a crash kept while losing one before it), the log goes on in a new
segment from there (synced first, the directory too), so that end stays
the log's end: written over, a record of the same length as the one lost
would make the kept one read as the next — a commit back without those
before it (found by the store's torn crashes one after another, §M29 U5;
RocksDB starts a new log after recovery so).  The first sync after an
open also syncs the directory (the entries found may not be durable),
and a spare renamed into a segment is made durable before it is written
(where a rename's two halves can survive apart, a crash could keep both
names and the spare be taken again over live records) — both found by
that test.  A segment before the last must end where the next begins, or
it is corruption.  Before a new segment is created, the previous
one is synced — an ordering sync (`sync_order`): the sync that makes a
record of the new segment durable flushes it too, and a barrier orders it
before the new segment's directory entry, so a non-last segment is never
torn — and so is its directory entry.  (Kept, not dropped as §M14.20 W4
first planned: it is what lets `open` tell a torn tail from corruption;
PostgreSQL also syncs a finished segment.)  Segments wholly before a
checkpoint are deleted together with one directory sync (W4; they were
one sync each): a crash may keep any of them, and `open_from(…, from)` —
the store opens from its checkpoint's LSN — deletes again those before
the segment holding it; a log left with no segment starts at `from` (a
segment created there whose entry a crash lost held nothing durable).
Before dropping any, `truncate_before` syncs the directory: the segment
holding the checkpoint may be new, its entry not yet durable, and a crash
that kept an older segment but lost it would leave a log ending before
the checkpoint (found by the simulation with recycling, 2026-11-06; the
deletions before had the same window).  A failed `fsync` poisons the log.

### 4.6 Store (`store::Store`)

The B+tree made durable by the WAL.  `Store::open(platform, dir, opts)`
takes an exclusive lock on `dir/LOCK` (`FileSystem::lock`: `flock` /
`LockFileEx` on the OS, a lock table in the simulation that a crash
clears) and holds it as long as the store — a second process (or store)
fails with `Error::Locked` ("in use by another process") instead of
corrupting the database — then creates `dir/data` and `dir/wal/` if
needed and recovers; returns `Recovery { meta, replayed }`.  The lock
also tells whether `dir/LOCK` is still the file it locked
(`Lock::still_here`: the same device and inode on Unix; elsewhere
always true — Windows will not move a directory with files open in it): a checkpoint
asks before it writes and removes files by their names, an opening
before it removes stale ones, and a store whose directory was removed
or replaced while open — another store made at the path — poisons
itself rather than touch that one's files.  `write(&Batch)` appends the batch to the
WAL and applies it under the tree's write lock (visible at once);
`wait_durable(lsn)`; `commit` = both.  Each write takes the batch
borrowed or owned (`WriteBatch`): an owned one's keys and values move
into the leaves' cells instead of being copied (the transaction
layer's commits and vacuums hand theirs over).  `write_filtered(&Batch, filter)`
applies it through a `LeafFilter` (§4.4) — not logged: replay applies the
batch without it, so what a filter drops must be garbage its layer can
find again after a crash.  `write_covering(&Batch, covered)` logs a
batch of deletes with key ranges it *covers* — ranges whose entries, in
the tree as it is, are all among its deletes: replay deletes everything
left in them, what a filtered write dropped there and replay brought
back too, all of a batch's ranges at once (`Tables::remove_ranges`: the
B+tree's entries in one sorted pass, an LSM tree's range tombstones
merged into its memtable's in one — a vacuum's batch covers a range
per key, and a descent from the root for each entry made a recovery
replay ~13 MB of WAL a second, now ~55) (WAL batch version 2: version
1's layout, then the ranges; version 1 is still written and read for a
batch without).
`write_deferring(&Batch, deferred, filter)` logs puts with a batch but
keeps them out of the tree (WAL batch version 3: version 2's layout,
its ranges maybe none, then the puts): they wait in memory
(`Store::deferred()`, a `BTreeMap`; taken while `read()`'s guard is
held, the two agree — an entry is in one or the other) and go into the
tree together at the next checkpoint's freeze, or with the batch that
brings more than `DEFERRED_MAX` (4096); replay puts them back in memory
(and `open` checkpoints after a replay); a later batch's put or delete
of the key replaces the deferred entry.  A memtable for entries read
seldom — the commit times (§5.2), each of which would otherwise rewrite
a leaf of its own per commit.  `write_moving(&Batch, covered, moves)`
logs some of a batch's puts as *moves* (WAL batch version 4: version
3's layout, an op tagged 2 a put without its value, the key it moves
from given instead — the bytes it shares with the put's key counted):
the batch carries the value the source key holds, which the caller read
with writes held off, and replay reads it from the tree, where the log
replayed in order has brought it (gathered writes applied first; a
source gone puts nothing).  The vacuum's versions made of committed
intents (§5.3): their keys logged, not their rows again — the vacuum
after TPC-H's load wrote 0.94 GiB instead of 1.81.  Every batch is now
written as version 5: version 4's sections, each op's key given by the
bytes it shares with the key before it and the rest, every length in an
op a LEB128 number. A batch's keys are sorted, so each key repeats most
of the one before (versions 1–4 are still read).  `write_rekeying(&Batch,
covered, &Rekeying)` (WAL batch version 6: version 5's sections, then
key ranges and pairs of an old and a new key end, all of one length)
rewrites, in each range, every key ending with an old end to end with
its new one, the value kept (`BTree::rekey`): the leaves in the range
listed by a walk of the internal nodes, looked through on the tree's
workers (read only), then each leaf patched in place on one thread — the
key's last bytes written over, and its slot's head where the end reaches
into it, where the new key keeps its order between its neighbours and
separators and the end lies past the leaf's prefix; a leaf a checkpoint
holds copied to a new page, its parent's pointer changed so. A key that
cannot be patched so is moved (deleted and put). The log holds only the
ranges and the ends: replay rewrites the same keys, the log having
brought the tree to them. The vacuum makes committed intents versions
so (§5.3): after TPC-H's load it logs almost nothing (0.27 GiB with
moves before) and takes ~1.4 s instead of 3.3 (issue #4).  A batch whose keys are all
distinct (every batch the engine writes) is applied in one sorted pass
(`apply_sorted`); otherwise op by op, in order.  `write_unlogged(&Batch)`
applies a batch without logging it (D16): durable only once a checkpoint
after it is, lost by a crash before — the transaction layer marks what it
writes so first, in a logged record, and checkpoints before the commit
that needs it (§5.2).  `read()` gives the tree's read
guard; `get`.  `checkpoint()` is `checkpoint_begin()` then `finish()`
(§M14.20 W4): `checkpoint_begin`, under the writer lock, freezes the tree
as it is — root, the LSN applied, the last batch's `meta` —
(`Pager::freeze`) and returns; `finish`, writes going on, syncs the WAL
up to that LSN, writes back the frozen pages (`flush_frozen`), commits
the pager (`commit_frozen`) and truncates the WAL.  Writers wait only for
the freeze; one checkpoint at a time; `checkpoint_past(bytes)` runs one
only if the WAL since the last (after any running ends) is past
`bytes`.  `wal_since_checkpoint()` tells callers when to
checkpoint.  A `Batch` is `meta: u64` (the transaction layer's commit
timestamp) and ordered puts/deletes; its WAL encoding is versioned.  Keys
over `MAX_KEY` are refused before logging.  Any failure poisons the store.
Recovery gathers the replayed batches' puts and deletes, up to
`redo_bytes`, and applies them sorted by key — for each key the last
logged — in one pass over the tree (`apply_sorted`), each leaf read and
written once a pass rather than once a row; a batch removing ranges is
applied as logged, after what was gathered (page-ordered redo, issue
#14).  A gathered write is counted as the memory it takes — its key and
value and 136 bytes beside (its tuple, the stable sort's buffer, the
allocations'): measured, the peak stays near `redo_bytes` (gh #40).  On
the main branch the leaves a pass rewrites drop what `redo_filter`
(made by the transaction layer for each pass) says: the engine's
`recovery_filter` drops what its commits dropped — a key's versions
under its newest at or below the retention's watermark, reckoned from
the last commit replayed — so the data file does not grow to the log's
size (a probe: 210 000 commits over 600 keys, 129 MiB of log, reopened
after a crash: a 155 MiB data file and 414 MB at the peak before, 1 MiB
and 301 MB after).  Recovery checkpoints once if it replayed anything; a checkpoint
the WAL does not line up with (ahead of its end, or its start after
it) is corruption.  Options: `cache_pages` (default 1024),
`wal_segment_size` (default 16 MiB), `redo_bytes` (default 64 MiB; the
kv layer gives it an eighth of the machine's memory; 0: each batch as
logged).  Meta slots: 0 the main tree's root, 1 its checkpoint
LSN, 2 its last `meta`, 3 the branch directory's root.

**Branches** (§M14.13 B1).  A `Store` is one branch of the database in
`dir`; `open` gives the main one (`MAIN`, named `MAIN_NAME` = `main`) and
opens and recovers every other.  `create_branch(name)` makes a branch of
this one in a checkpoint: its tree starts as this one's root at the
freeze (constant time and space), its origin the commit the freeze
makes; `branch(name)`, `branches()` (`BranchInfo { id, name, parent,
origin }`), `info()`, `recovery()` (a new branch's meta its parent's).
Each branch has its own tree, writer lock and WAL (`wal/` the main
branch's, `branches/<id>/wal/` another's); all share the pager and the
buffer pool, and a checkpoint takes every writer lock in id order,
settles every tree's deferred puts and freezes them all in one commit.
The *branch directory*, a tree of its own (meta slot 3, frees plain):
`b`+id → parent, origin, root, checkpoint LSN, meta, name (rewritten only
when changed); `n`+name → id; `i` → the next id (ids are never reused);
`d`+branch+point+page → birth, the dead lists, drained from the pager at
every checkpoint.  A free in a branch follows the pager's rules above:
a page an ancestor still has stays, one a branch of it may read waits on
the dead list of the branch's latest branch point.
`drop_branch(name)` (not the main one, not one with branches: `Error::Branch`)
in a checkpoint: the branch's pages born after its origin freed
(`BTree::release_younger`, a walk that skips a subtree whose root is
older — it costs what the branch changed), its records gone, its
parent's dead list for its point either moved to the parent's previous
point (the pages born by it, still read through it) or freed — unless
another branch shares the point —, its WAL files deleted after the
commit (and, by `open`, those of branches the directory does not
know); its handles fail with `Error::Branch` from then on.
`reset_branch(name)` drops and makes it again from its parent in one
checkpoint (a new id, the old handles fail).  A branch costs what it
changed plus what its parent freed since that it still reads.
`diff_ranges(base)` (§M14.18 O3, an incremental backup's) gives the key
ranges this branch's tree and `base`'s may differ in: this tree walked,
a subtree whose root was born by base's origin skipped, then base's,
a subtree skipped only where this tree reaches the same page between
the same separators — exact for any two trees of the file, whatever
either wrote since, and costing what changed (`BTree::diff_ranges`).
`check_pages()` checks every tree and that every page is in exactly one
place — in use (a tree, the directory, a dead list, allocated) or free
(free, pending, holding the free list).  Branch names: 1–63 ASCII
letters, digits, `-`, `_`, `.` (`valid_branch_name`).  A branch's *tag*
(`create_branch_tagged(name, tag)`, `tag()`, `set_tag(t)`) is a number
the layer above keeps in its record — committed with the branch, a
change with the next checkpoint — for work a crash must not leave half
done (B4's roll-back).

**Scrub** (§M14.24 R2b).  `scrub()` → `Scrubbed { pages, wal_bytes }`
removes from the files what the tree no longer holds: a checkpoint, the
WAL rolled, a second checkpoint (it frees the pages the first replaced;
every checkpoint while a scrub runs truncates with zeroing), then
`Pager::zero_free` writes a zeroed `UNUSED` page over every free page
under the state lock and syncs (SQLite's `secure_delete`, at once rather
than at each free).  Writes go on meanwhile.  What then remains is in the
process's memory and, on a copy-on-write file system or a remapping
disk, in blocks no file names.  Before it, an erasure renews the tree's
separators in the ranges it reached (`BTree::renew_separators`, issue
#25): a separator is a leaf's first key as a split found it, kept in the
internal nodes however that key was removed since — a row's primary key,
an index entry's — so each that is not the first key of the subtree
after it is made that key (one the tree holds), the nodes on the way
written anew and split where a longer key no longer fits; the scrub's
checkpoints then free and zero the old ones.  It reads the internal
nodes and only the first key of each leaf below them (in place): ~3% of
a `FORGET SUBJECT` on 100,000 rows.  **`scan::find(fs, dir, needles)`**
is the proof: every file but `LOCK` searched raw (a mebibyte at a time),
and the data file's leaves and internal nodes — reachable or free —
decoded: keys put together from their shared prefix (a separator split
across it is found whole), packed values decompressed, overflow chains
read; results once per file offset (per page for the data file).  An LSM
tree's runs keep deleted entries until merged, so the scrub first has
each engine merge all its files into one without them
(`Engine::compact_all`: for an LSM tree, every run merged into the last
level, its tombstones and the versions its garbage filter drops left
out; one merge at a time with compaction), and the checkpoint after
removes the runs no manifest names any more, each overwritten with
zeros and synced first while a scrub runs (issue #26).  On an LSM table
of 100,000 rows a `FORGET SUBJECT` takes ≈440 ms (≈360 ms on the
B+tree).  `Store::find_bytes` (what `Kv::find_bytes` calls) also reads
each run's blocks, decompressed, through the store's file system for the
engines (sealed on an encrypted database).  Needles
under 4 bytes are not looked for; each is anchored at the four-byte
window the fewest other needles share (then the least like zeros and
runs), and a place reaches the map of anchors only through a bitmap of
their hashes (2^20 bits) — ~80 ms for 100 needles over 96 MiB.

**Engines** (`engines`, §M14.28 L1).  A key range — a table, an index,
a partition — can be routed to an engine other than the B+tree:
`add_engine(start, end, kind)` → the route's id, `routes()`.  Routes are
the store's, apart and sorted (`engines/routes`, CRC-32C, written
atomically); every key outside them — the reserved keys, the catalog,
every table not routed — stays the B+tree's.  A branch's tree is
`Tables`: its B+tree and one engine a route (`read()` hands it out;
`tree()` the B+tree, `get`, `range`, `range_rev`, `cursor` across all of
them).  A commit stays one WAL record whatever engines it touches —
the record is the store's, written before any engine sees it — so it is
atomic across engines without two-phase commit; replay routes its ops
the same way.  The engines hold apart ranges, so a scan is their pieces
one after another (`Scan`, `TablesCursor`), no merge.  An engine keeps
its state in memory between checkpoints, as dirty pages are; a
checkpoint saves each branch's in `engines/<branch>-<route>-<lsn>`,
written and synced before the checkpoint commits, the older ones
removed after it (and at open: of checkpoints that never committed, of
branches gone); open loads the file of the checkpoint it starts from and
replays the WAL after it.  A branch starts with a copy of its parent's
engines (`Engine::fork`).  `diff_ranges` adds a routed range whole where
either side's engine holds anything (an engine keeps no births).
`add_engine` refuses (`Error::Engine`) an empty range, one meeting
another route, and one the B+tree holds entries in on any branch; it holds
every writer and tree while it writes the routes, then checkpoints.  The
`Engine` trait: `get`, `scan(start, end, reverse)`, `apply(ops)`,
`remove_range`, `is_empty`, `fork`, `prepare` and `saver` (the state as
of a checkpoint, taken under the writers' locks and saved in
`Checkpoint::finish` without them), `files`, and `job` / `install` for
background work (§M14.28 L4a).  `EngineKind::Map` is the
trivial engine that proves the boundary — a sorted map saved whole at
each checkpoint, not for tables of any size; the LSM tree (L2) is the
engine the boundary is for.  With no route, every call goes straight to
the B+tree.  On an encrypted database the engines' files — runs,
manifests, the map engine's, the routes — are sealed by the file system
the store hands them (`sealed::SealedFs`, §M14.28 L4e; *Encrypted data
files* below), so no engine knows.

**The LSM tree** (`lsm`, §M14.28 L2; `EngineKind::Lsm`).  Writes go to a
memtable (puts, point tombstones, range tombstones for a removed range);
the store's WAL is its log.  A checkpoint sets the memtable apart under
the branch's write lock (`Engine::prepare`, a swap; `Engine::saver`
takes it and the runs as they are) and writes it as an immutable sorted
run with no lock held — reads and writes go on (L4a) — and a manifest
naming the runs in `engines/<branch>-<route>-<lsn>` before the
checkpoint commits; the run joins the levels at the engine's next
change.  Runs are `engines/run-<branch>-<route>-<lsn>-0` (a flush) and
`…-<wal end>-c<n>` (a compaction), shared between branches by name (a
branch forks its parent's), removed once no branch's engine names them
(`Engine::files`: the runs of its levels and of its last manifest).  Reads merge the
memtable(s) and the runs newest first: the first source holding a key
decides, a range tombstone hides the key in every older source, and a
source's own points are newer than its own range tombstones.  A run's
file: blocks of about 4 KiB (a key, put or tombstone, a value), each
compressed by `lz` when that saves an eighth and closed by a CRC-32C;
the block index (each block's first key), the last key, a split-block
Bloom filter (Parquet's: a 256-bit block a key, eight bits set, one per
32-bit word — one cache line a probe, ~1 % false positives at 10 bits a
key), the range tombstones, a CRC-32C, a 32-byte footer with the magic
`ncrun\0\0\x01`.  Compaction is lazy leveling with a fan-in of 4: tiered
upper levels (four runs merge into one run of the next), one run at the
last level, which the runs arriving from above merge into while it is at
most four times their size (a level forms above it when larger); a merge
into the last level drops tombstones.  **Compaction is background work**
(L4a): `Engine::job` plans the next merge from the levels as they are
(under the branch's read lock), the job writes its run with no lock held
— within `StoreOptions::compaction_bytes_per_sec` (0, the default: no
limit), told the bytes as it goes and stopping when asked — and
`Engine::install` takes it in under the write lock: the inputs are
still the oldest runs of their tier (flushes since went first; one job
at a time, `Store::compact`), or nothing is changed.  A job's file is
in flight (`Shared::in_flight`, held while stale files are removed)
until installed, so a checkpoint meanwhile does not take it for stale.
Its run is durable with the next checkpoint's manifest; a crash before
opens the last manifest, whose runs are kept.  The transaction layer
runs `Store::compact` on a thread of its own (`nucleus-compact`), woken
after each checkpoint; without threads to spare, after the checkpoint
where it falls due.  **Bulk loads** (L4b): keys a memtable is given in
ascending order past all it holds — D16's writes into a fresh range
always come so — are appended to a sorted vector at its end instead of
its map (a key among them moves them into the map); past 64 MiB
(`lsm::SPILL`) the vector is spilled as a run by the loader in
`Store::write_unlogged` (`Engine::spill`: the writer lock held, readers
going on; installed below the memtable when nothing of the memtable's
range tombstones or of the memtable set apart touches its keys), so a
load is not held in memory whole.  A run's file is written in 1 MiB
writes.  A flush takes the first free name `run-<branch>-<route>-<lsn>-<n>`
(two checkpoints may share an LSN when only unlogged writes came
between).  **The block cache** (L4c): a block read is decoded once —
its bytes and each entry's key offset, searched in place — and kept in
one cache for the process (`lsm::CACHE`: CLOCK in 16 shards, as large
as the largest store's `StoreOptions::lsm_cache_bytes`, 64 MiB by
default; `nucleus-kv` gives it `cache_bytes`, a budget it shares with the
page cache: it holds what the buffer pools' frames leave of it —
`buffer::FRAME_BYTES`, the frames made so far — and at least a quarter,
so a store of LSM tables has the whole of it for their blocks, issues
#11 and #13).  A look-up
takes its shard's lock shared — a block's use marked by an atomic flag,
the key hashed by `mix` — so a parallel scan's workers do not wait on
each other (issue #11).  A forward scan reads a run's blocks ahead (`Ahead`,
issue #13): a part of a parallel scan whose blocks fit in 256 KiB reads
them in one call, a longer range one block first and then reads doubled
each time up to 256 KiB, never past the block that holds the range's end
— each block then checked, decompressed and decoded on the scan's worker
as it reaches it.  Lookups and
scans fill it, compactions read through it without filling it; blocks
are keyed by a run's number in the process, so a run reopened after a
crash is never served another's.  **Versions dropped by merges** (L4d):
`Store::set_compaction_filter` takes a maker of a `LeafFilter` as of
when a merge begins — the transaction layer sets its `Collect`, the
filter its commits apply to the B+tree leaves they rewrite — and a merge
shows it 512 entries at a time (those with values); above the last
level it asks `drops_above`, which keeps a key's newest tombstone at or
below the watermark (older versions may be in runs not merged).
**Versions dropped by commits** (L5): a commit's filter reaches the
engines too (`Engine::apply_filtered`, `apply` by default); the LSM tree
shows it, as `drops_above`, the memtable's entries sharing the `escape(user)
00 00` prefix of each key written — so a key written over and over keeps
a few versions in memory, as in a B+tree leaf, not one a write until a
save (a read steps over each one kept: 5000 versions of a key made its
read 12 → 420 µs).  A commit hands its ops over (`Engine::apply_owned`:
keys and values moved into the memtable, not copied), and where its user
keys are many beside the memtable's keys (one in 32 or more) their
versions are found by one walk over the memtable from the first, a merge
join, not two descents of the map for each (issue #12).  The memtable's
ascending tail is left as it is.
**Scans in parallel** (L5): `Engine::split_keys` cuts a range into parts
for a parallel scan's morsels — the B+tree's leaf separators where no
route is, and within one engine's range that engine's: the LSM tree's
runs' blocks' first keys and its memtables' sampled keys (a key put in
the map is kept in a sample when its hash is a multiple of 64; the
ascending tail every 64th, by index), evenly chosen; across engines one
part.  A merge compares its sources' next entries where they lie — a
memtable's by reference, a run's in its decoded block (`Src::ready`,
`key`, `value`, `bump`) —, each source's key once an entry (the older
sources holding the same key marked as it goes and passed over), a run's
block checked against the range's end once when its last key is within
it; an entry is copied only into the buffers it is given in.  A forward
scan takes the merged entries 256 at a time, as a B+tree leaf
(`Entries::leaf_entries`, through `Tables`' pieces, to the transaction
layer's callback); one source is read straight, unmerged — a run's
block, or 256 of a memtable's entries, a call (issue #11); a scan leaves out the sources that hold nothing in its range
(an empty memtable, a run whose keys are all outside it and that has no
range tombstone).

**Tables of the LSM engine** (§M14.28 L3).  `CREATE TABLE … WITH (engine
= lsm)` (or `btree`, the default; the session setting
`default_table_engine` names the engine of a table that names none, a
partition takes its parent's unless its own `WITH` names one) routes the
table's key range — its data prefix `01 | id`, rows, indexes and column
segments alike — to an LSM tree: `catalog::create_table` asks the
transaction (`KvTxn::engine_of`, `KvTxn::add_engine`, on the store's
`add_engine_if_free`, the user keys escaped — the escaping keeps
prefixes and order, so every version of every key in the range is in
it).  The route is durable at once, on every branch, whatever becomes of
the transaction; table ids come from a per-branch sequence, so a later
table of that id — the transaction rolled back, or another branch's —
finds the range routed: an LSM table takes the id, a B+tree table passes
it over, as an LSM table passes over an id whose range is not free (up
to 1000 ids, then `54000`).  Two branches making a table of one id at
once, one of each engine, may leave the B+tree one's keys in the LSM tree
— the right rows in the other engine.  The record keeps the engine
(table record version 22), `nc_catalog.tables.engine` shows it, and a
restore routes an LSM table's range when its definition comes, before
its keys (the catalog's sort first).  On an encrypted database the
runs are sealed (§M14.28 L4e).
DROP TABLE, DELETE and a vacuum delete key by key — tombstones in the LSM
tree, merged away by compaction; range tombstones there wait for L4's
compaction by the oldest snapshot.

**A table's engine changed online** (§M14.28 L3b).  `ALTER TABLE t SET
(engine = lsm | btree)` (`convert::set_engine`; outside a transaction
block, `25001`; an unknown option `22023`) moves the table's keys to a
new table id whose range is the other engine's (`catalog::claim_id`, as
`CREATE TABLE` takes one), while other sessions read and write it — as
MySQL's `ALTER TABLE … ENGINE=` copies a table, but without stopping its
writers.  Everything under the old id moves: `catalog::id_prefixes` —
the data prefix, the hidden row id's counter (`00 03`), the statistics
and their sample (`00 04`), the embedding jobs and next model's vectors
(`00 17`, `00 18`).  Four steps, each its own transactions:

1. *The claim* takes the new id, records it (`00 1C <old id>` → the new
   id, `catalog::moving_to`) and writes the table's record again — a
   write that read the record validated before (every DML statement's
   writer does, and the vector and text indexes' upkeep) fails and runs
   again — and, before it commits, has the transaction layer mirror the
   old prefixes onto the new ones (`Kv::mirror`, `txn::Engine::mirror`):
   from then on a transaction's write of a key under an old prefix, in
   any transaction, holds the same write under the new one, in the same
   write set (so it spills, logs and commits with it).  A mirrored write
   is not checked for conflicts at its destination, and no fresh range
   (D16) is taken within a mirrored prefix.
2. *The copy* reads the old keys a part a transaction and writes them
   under the new prefixes — each part from where the last one ended,
   1024 keys at first, doubled after a part that commits at once (up to
   65 536, or 16 MiB), halved on each retry (down to 64).  Its writes are checked
   as any are: a part that read a key before a mirrored write of it
   committed fails and runs again; a mirrored write committed after the
   part wins, being newer — so the copy ends equal to the source.
3. *The switch* reads the record validated and writes it with the new id
   and engine, clearing the move's record; writes begun before fail and
   run again on the new keys.  The mirror ends after it.
4. *The clean* deletes the old keys, a part a transaction; snapshots
   older than the switch read them as any deleted keys until the vacuum
   takes them.

Values hold no table id (index entries hold primary keys, a row's
chunks and a vector or text index's entries are keyed by them), but a
column copy's directory once keyed segments by whole row keys: it now
keys them by the keys' suffixes after the table's prefix
(`relative_directory`, table record version 23; new tables), and a move
first rewrites an older table's directory (`column_store::relativize`,
in one transaction — a directory has an entry per segment).  Refused: a
`sealed` table (each row is sealed with its key as associated data,
§8.40), a table whose storage or a column's type is being changed.  A
partitioned table moves each partition, then takes the engine for its
next ones.  One move of a table at a time per process; the mirror is
the process's, so a move cut short (a crash) leaves the table where it
was and its copy stale — the next move, or `DROP TABLE`, removes the
copy first, and the consistency check (`check::check`) knows a moving
table's copy.

### 4.7 Tests

- `pager.rs` — round trips (simulated and real), the immutability rule,
  flipped bits, misdirected and unwritten pages, foreign files, header
  copies, free list reuse and spanning pages, poisoning, torn writes, and a
  crash at every I/O point (both modes): exact committed state, every live
  page intact, every page accounted for.
- `buffer.rs` — hits, write-back on eviction, pinning, the copy-on-write
  check, reopen, and an 8-thread stress test on real and simulated files.
- `btree.rs` — model-based property test with commits between epochs,
  deep trees, oversized keys, megabyte values, crashes after a commit, a
  crash at every I/O point of a 4-commit workload (exactly the last commit
  or the one in flight), and the million-operation test (`--ignored`; CI
  runs it on x86_64 Linux).
- `store.rs` — replay, acknowledged vs. unacknowledged writes, WAL
  truncation, corruption, poisoning, concurrency, real files, and a crash
  at every I/O point (both modes, 8 seeds) of batches with unsynced writes
  piling up across segments and checkpoints; the same with batches written
  between a checkpoint's halves (W4), and writers with a checkpointer
  thread on real files.
- `branch.rs` (§M14.13) — a branch as a copy in constant space, writes
  on each side invisible to the other, names, a drop giving back what
  the branch changed, dead lists over several branch points dropped in
  either order, branches of branches, reset, real files, writers on two
  branches while a thread makes, writes, checkpoints and drops branches,
  and a crash at every I/O point (both modes) of writes, makes, a drop
  and a reset — the steps done or the one in flight, every page in one
  place.
- `engines.rs` (§M14.28 L1) — a routed range read as one map (gets,
  scans either way, a cursor; the routed keys not in the B+tree; after a
  crash), the refusals, branches with engines of their own (and their
  files gone with a dropped branch), and a crash at every I/O point (both
  modes) of batches across the B+tree and the map engine with
  checkpoints between: a prefix of the batches, every acknowledged one,
  in both engines alike.  The unit tests: every bound of a scan across
  two routes, either way, and a range removed across them; a map
  engine's file saved, loaded and refused when damaged.

Mutations each caught by these tests: writing committed pages in place,
reusing freed committed pages before a commit, header before data, skipped
rebalancing, wrong split separators, segment creation without a directory
sync, checkpoint without a WAL sync, a checkpoint that does not save the
engines (and, by `pager.rs`'s first version:
allocating from the durable free list, in-place create, no file extension).

## 5. Transaction layer (`nucleus-txn`)

### 5.1 Versions (`mvcc`)

Each version of a user key is a store entry
`escape(key) 00 00 ‖ (u64::MAX − ts) big-endian → tag ‖ value` (tag 1
value, 0 tombstone).  `escape` doubles `00` into `00 FF`, so the encoding
is prefix-free and bytewise order is (user key ascending, timestamp
descending).  A read at `ts` is one seek to `encode_key(k, ts)`.
`first_version(k)` and `after_versions(k)` bound all versions of `k`.  A
user key may be at most 1014 bytes after escaping.

**Intents.**  A large transaction's spilled writes are versions too —
*write intents* — stamped not with a commit timestamp but with the
transaction's id from the top of the range (`intent_ts(id) = u64::MAX -
id`, at or above `INTENT_FLOOR` = 2⁶³), so a key's intents come before its
versions.

**Reserved keys.**  No encoded key starts with `00` and a byte other than
`00` or `FF`, so store keys from `00 01` to `00 FF` are the engine's own:
*status records* `00 02 ‖ id → commit ts` (a large transaction that
committed), the next transaction id `00 03 → id` (written before a
transaction's first intents, so no later one is given an id an intent
has), the *marks* of fresh ranges a running transaction writes without
the WAL `00 04 ‖ start → end` (§5.2), *commit times* `00 05 ‖ ts (u64
BE) → µs (u64 BE)` while a retention by time is set (§5.2), where the
*history begins* `00 06 → ts` (a replica's seed: no snapshot before it,
§9 "Read replicas"), and an older engine's *side area*
`00 01 ‖ id (u64 BE) ‖ user key → tag ‖ value`, moved into versions when
such a database opens.  Every walk over versions skips them.

### 5.2 Engine and transactions

`Engine::open(platform, dir, EngineOptions)` (cheap to clone).
`begin()` / `begin_with(TxnOptions { isolation, read_only, at })`.
`Transaction`: `get`, `put`, `delete`, `scan(start, end)` (ascending;
merges the transaction's own writes), `commit() -> Timestamp`,
`rollback()`; dropping it rolls back.  `savepoint()`,
`release_savepoint()`, `rollback_to_savepoint()` (nested; issue #24):
from a savepoint on, each key's first write notes the transaction's own
write of it before — held in memory, else its spilled intent (read from
the tree), else none — and a rollback to it puts those back, deleting the
intents spilled since of keys it had none of (under the commit lock); a
release hands its notes to the savepoint outside it, the older note
kept.  While one is set, a fresh range's writes go through the write set
(not the WAL-less path, D16), a range written so before looked up in the
tree by `put_new`.  `Timestamp` is opaque outside the
crate (principle 3): compared, printed and parsed (`Display`, `FromStr`),
never computed with.  `Engine`: `visible`, `checkpoint`,
`vacuum`, `intents_pending`, `version_count`, `intent_count`,
`side_count`, `store`, `oldest_snapshot` (the oldest running
transaction's start, else the visible timestamp), `purge_range(start,
end)` (a range's versions below that, history or not — erasure's).

**Branches** (§M14.13 B2).  An engine per branch of the store (§4.6):
`create_branch(name)` makes one of this engine's branch — every commit
applied so far, made durable by the branch's checkpoint — and starts
its engine, its clock at this one's last commit (each side's next
commit takes the next timestamp, and from then on neither sees the
other's); `branch(name)` gives the engine running for a branch, or
starts one (a registry the engines share, of weak references, keeps
one per branch: two would hand out the same timestamps);
`drop_branch`, `reset_branch`, `branches`, `branch_info`.  A new
engine reads its store as after a crash (`recover_side`): what
transactions running in the parent at the branch point wrote — spilled
intents, unlogged fresh ranges — is no one's there (an unlogged range
deleted at once, intents vacuumed as aborted ones).  Each branch's
engine has its own checkpointer thread, waking at its own WAL's size
(a checkpoint commits them all).  `create_branch_at(name, at)` (B4)
makes a branch as this one was at snapshot `at` — refused with
`SnapshotTooOld` unless the history kept reaches it, and a read-only
transaction at `at` held meanwhile so vacuum keeps it —: the branch is
made of the present, tagged `at + 1`, and its engine, before anything
else, takes out every commit after `at` (`roll_back_to`: versions
newer than `at`, the intents and status records of transactions
committed after it, the commit times after it), logged under the
store's last meta so the clock stays, then checkpoints with the tag
cleared.  A crash midway leaves the tag: the next start does it again
(idempotent).  A pass over the branch's entries — the commits after
`at` are not listed anywhere.

**Snapshot isolation.**  A transaction reads at its start timestamp — the
engine's *visible* timestamp, which advances only once a commit is durable,
so nobody reads what a crash could undo.  Writes are buffered — the
newest of each key, in key order: a sorted vector while they come in
order (a statement writes the rows a scan found; a write past the last
key is a push, the question whether a key was written already one
comparison), a write a little out of order moved into place, and a
B-tree map from the first far out of order on (`writes.rs`).  Commit,
under the commit lock: for each written key, if its newest version (durable
or not) is newer than the snapshot → `Error::Conflict` (retryable; first
committer wins); else one WAL batch with the next timestamp, applied at
once (its ops built in key order, as the write set is: not sorted
again); then the group-commit wait, then *visible* moves.  `put_new` (an
`INSERT`'s write: set the key unless it has a value) looks at the key's
versions — and, finding no entry of the key at all, notes the run of
keys up to the tree's next entry: the next `put_new` inside it needs no
look (whatever committed before the snapshot was in the tree then, and a
later commit of such a key conflicts at commit as it would have at the
look).  A bulk insert of new keys in key order looks at the tree once,
not once a row; the run ends at a spill, where its own intents enter the
tree.  A checkpoint is due
when the WAL since the last one exceeds `checkpoint_wal_bytes` (1 GiB, as
PostgreSQL's `max_wal_size`; 64 MiB on 32-bit targets), or what the
branch wrote without the WAL (D16) an eighth of that
(`Store::unlogged_since_checkpoint`) — asked in one place after every
write to the store (a commit's, a spill's, an unlogged batch's; §M14.20
W4: it was two, both under the commit lock).  Writes without the WAL only
wake the checkpointer, never wait for a checkpoint: the checkpoint their
commit waits for then finds most of them written (issue #9).  Where the platform has
threads to spare (`parallelism() > 1`) a checkpointer thread is woken
and runs it — its slow half while commits go on (§4.6) —; in the
simulation, or when the WAL passes twice the limit (the thread fell
behind), it runs where it fell due, waiting for one running.  The
thread stops with the engine, after the checkpoint it may be running.
Write skew is possible under snapshot isolation (tested and documented).

**Large transactions** (§M14.11, §M14.20 V11).  A transaction keeps its
writes in memory up to `txn_memory` (64 MiB); past it they *spill* into the
store as its *intents*, under the commit lock, in 1 MiB batches: each key
is checked as a commit checks it (a newer version, or another running
transaction's intent of it → `Conflict`; told by the recent commits'
keys where they tell, else by the tree), and from then on any commit —
any write, even — of that key conflicts.  A reader resolves an intent by
its transaction's status: its own (above every version; writes still in
memory above that), committed at a timestamp (a version at that
timestamp, ranked with the others), or neither — running or aborted — and
passed over.  The commit is one batch as always — the writes in memory as
versions (the intents of those inside the spilled span deleted) and the
status record (`id → ts`) — so
it is atomic however large the transaction, and **each write is written
once**: nothing moves after the commit.  `vacuum()` later rewrites
committed intents as versions at their timestamps and deletes aborted
ones — a committed intent's key ends `00 00 ‖ id` and its version's
`00 00 ‖ MAX − ts`, so the vacuum rekeys each swept range's keys from
the one end to the other (`Store::write_rekeying`), its rows left where
they are; once a whole sweep is done (durable), the statuses of the
transactions committed before it began are dropped.  Meanwhile reads pay
a little for them (a read of a key with intents walks them before its
versions; a scan merges them in one streaming pass), and vacuum leaves
alone the keys that have one.  So does a commit's collection for a
key's newest tombstone while committed intents are pending: an intent
sorts before the versions but may have committed before the tombstone,
which alone hides it — a key's first in a leaf may have its intent in
the leaf before, so there too.  Only the reads its intents can reach pay
(§M14.20 W5): a spilled transaction keeps the ranges of its intents' keys
— up to eight, disjoint; a key past them starts one of its own, and
beyond eight the two neighbours whose facing keys share the longest
prefix become one, so a load's catalog key, its rows and its index stay
apart and the tables between them stay out — running and, once
committed, until vacuum (after a restart they are not known: every read
counts them).  The statuses and the running ranges are read under a
reader-writer lock, so the workers sharing a transaction's reads look
at them at once (a mutex queued them: TPC-H Q19's lookups on a just
loaded `lineitem`, §M14.20 W6), and a read flushes pending unlogged
writes (D16) only in a transaction that has a fresh range.  A scan or a
key's read that no range reaches takes the plain path, as with no
intents at all; a write's conflict check looks at
the tree only for keys another's running ranges cover (or a large
commit's span).  The merging pass decodes each key into the batch once,
its value replaced by a better ranked version's (TPC-H Q6 over a just
loaded `lineitem`: 385 → 330 ms, 301 ms vacuumed; a query of `orders`
loaded before it, 67 → 51 ms, as fast as vacuumed).  A rollback (or a drop)
aborts the transaction — its intents nobody sees from then — and deletes
them in the key span it spilled; on opening, the status records say which
transactions committed, every other's intents are aborted (vacuum sweeps
them).  Serializable reads validate against the key span a large commit
wrote (lowest to highest key) beside the recent keys.  Store reads let a
waiting writer go first (a few hundred yields at most), so a stream of
scans over a large transaction's intents does not keep it from spilling.

**Fresh ranges without the WAL** (D16, §M14.20 W4; PostgreSQL's
`wal_level = minimal` and `COPY FREEZE`, CockroachDB's `AddSSTable`).
`fresh(start, end)` declares a range no version is in, no other
transaction writes before this one ends and none reads before it commits
(a new index's keys): its writes skip the conflict checks.  With
`EngineOptions::wal_minimal` (the default; `--wal full` turns it off, as
anything replaying the whole WAL — a replica, a point-in-time restore —
will) its values skip the WAL too.  The first write registers the range,
under the commit lock: declined — the writes logged as any — when another
running transaction writes an overlapping range so, or the store holds
any entry in it (a commit after this snapshot's, anyone's intent: what a
rollback would delete); else its mark `00 04 ‖ start → end` is logged.
Then each value above the highest key the transaction wrote in the range
(by either path: a key above it has no entry anywhere) goes into the
store as a **final version at the transaction's snapshot** — not an
intent a vacuum rewrites — gathered into 1 MiB batches
(`Store::write_unlogged`) — where there are threads, a full batch goes in
on a thread of its own while the next is gathered, and every other
flush (a read's, the commit's, a rollback's) waits for it first; a key
at or below it (out of order, or written again) takes the regular path,
whose write wins.  The transaction's reads write the gathered batch
first; `put_new`'s run of keys found empty and
`first`'s empty ranges forget where such a write enters them.  The commit
writes the rest, **checkpoints** (commits go on meanwhile, §4.6) and then
logs its commit record, which deletes the marks: what the commit record
says committed is in the database file before it.  A spill or a commit
of anyone else with a key inside a registered range conflicts.  A
rollback deletes every entry of the range (logged deletes, in batches)
and then its mark; on opening, every mark left — a transaction a crash
ended — has its range deleted the same way.  Before its commit the range
is readable at snapshots from the transaction's on — no one reads it,
which the caller answers for (a new index nobody else's catalog shows);
after it, it is an ordinary one.  A rollback writes a delete per entry to
the WAL (rollbacks of index builds are rare; a range delete would make
it one record).

**Serializable** (`Isolation::Serializable`, §M14).  The transaction also
records the keys it read and the key ranges its scans consumed (a scan
counts up to the last row taken).  The engine keeps the keys of recent
commits with their timestamps (`recent.rs`): a small commit's in a map, a
large one's (256 keys or more) as the sorted run its write set already
is, moved — no key inserted one by one —, a spilled one's as its span;
the commits before a snapshot are skipped as a whole when a question is
asked for it.  Pruned below the oldest running transaction — and the
visible snapshot, which a transaction may still begin at while a commit
waits to be durable — once the map holds 4096 keys, or there are 64
spans or 32 runs; runs a long snapshot keeps past that go into the map.
At commit, if any recorded key or
range was written by a commit newer than the snapshot, the commit fails
with a retryable `Conflict`.  Read-only transactions never conflict.  This
is FoundationDB's read-conflict check rather than Cahill's SSI (D12): more
aborts in some patterns, much less state, and it distributes.  A write
whose key already has a newer version fails at the write, under both
levels — told by the recent commits' keys (every commit after a running
snapshot is among them), without a look at the tree, unless another
running transaction's intents' ranges or a large commit's span cover the
key;
the commit's own check — told the same way under the commit lock, the
tree read, with one cursor, only for the keys the recent ones cannot
answer — stays the guarantee.

**Validated reads** (§M14.5).  `get_validated` / `scan_validated` record
the key or consumed range in the same read set at *any* isolation level, so
a snapshot-isolation transaction can make one decision safe without
becoming serializable: its commit fails if a newer commit wrote what it
read.  Foreign key checks use them (§8.10).  `validate_range(start, end)`
records a range unread, as a `scan_validated` read to its end would: DDL
that depends on a table's rows validates the whole table (§8.7).

**Garbage collection.**  Watermark = the oldest running snapshot (or
*visible*) minus `history` commits.  Garbage is every version but the
newest at or below the watermark (and that one if it is a tombstone).  A
commit drops it from the leaves it rewrites anyway — a compaction filter
on its batch (`Collect`, §4.4), for every key in those leaves, with no read
or write of its own: a leaf may hold only part of a key's versions, which
is enough (newer ones in an earlier leaf only make one more garbage), but a
tombstone a leaf ends with stays (older versions of its key may go on in
the next leaf).  What it drops is not logged; after a crash, replay brings
it back, invisible still — under a newer version replay brings back as
well.  `vacuum()` sweeps all keys, in chunks; a sweep's deletes of a key
are its versions from the first it removes to the last, so it logs them
covering that range (`Store::write_covering`, §4.5): replay deletes the
older versions a commit dropped there too.  Without it a tombstone the
sweep removed — the commit having dropped the value under it, and so
the sweep finding the tombstone alone — let replay's value under it
back: a deleted row back after a crash (the embedding queue's crash test
found it, its range vacuumed after each round, §8.24).  A sweep reads
every entry, so it copies none: keys compared escaped, the few it writes
built from the escaped bytes, a value read only for an intent it
rewrites or to tell a tombstone (its one byte).
Snapshots register under the same lock the watermark is read under, so GC
never removes a version a snapshot can see: the running transactions are
kept in 32 stripes (`Running`, gh #30), a transaction counted in its
thread's stripe under that stripe's lock alone (with its start time, for
the oldest's age), the visible snapshot read under it; the watermark,
the oldest start and the count take every stripe's lock in order, as an
older snapshot's begin does (PostgreSQL's ProcArray keeps a slot a
backend for the same reason).  Eight threads of one-read transactions:
607 → 140 ms for 400,000 (one thread's 50,000: 58 ms).  `begin_with(at)` reads an older
snapshot within the history window (read-only), else `SnapshotTooOld`.

**Time travel's engine** (§M14.14 TT1).  `EngineOptions::history_time`
(µs; 0 by default: off) keeps old versions for a time as `history` does
for a number of commits — the watermark is the lower of the two.  While
it is set, each commit records its time with its own batch (`00 05 ‖ ts
→ µs`, a deferred put — `Store::write_deferring`, §4.5: logged with the
commit, into the tree four thousand at a time or at a checkpoint, so a
commit rewrites no leaf of times; the readers look at both; the
platform's wall clock, never before the last time recorded, so
the times are monotonic in the timestamps — a clock stepping back, a
restart on a slower clock, takes the last), exactly, as PostgreSQL's
`track_commit_timestamp` does rather than Oracle's sampled SCN↔time map:
a time then names its commit exactly.  `Engine::snapshot_at(time)` is
the last commit at or before `time` (a binary search over the records by
seeks, up to the visible commit — 5.5 µs measured; the newest snapshot
past the last commit; `SnapshotTooOld` before
the first known), `commit_time(ts)` a commit's recorded time, `reach()`
the oldest snapshot readable with its time.  The retention's floor — the
last commit at or before now − retention — is found again at most once a
second (`refresh_time_floor`, from a commit, a past `begin_with`, a
reach; never under a lock: it reads the store), and an older floor only
keeps more.  A whole vacuum then deletes the time records below the
watermark (the one at it maps the times since).  Tests:
`crates/txn/tests/time.rs` (a time reads the last commit at or before it
against a logged workload, the retention kept and no more, nothing
recorded without it, the times through a crash at every I/O point);
`crates/sql/tests/time_travel.rs`
`a_logged_workload_reads_back_at_random_times_through_every_index`
(TT5: 80 rounds of writes, upkeep, vacuums and a reopen, then 150
queries at random times — a block's and a table's — through a B-tree
index made halfway, the text index, HNSW and a column table, against
the log).  The cost (`crates/kv/examples/bench.rs`, `NUCLEUS_HISTORY`):
none measurable — one-row commits from 8 threads 15.2k/s with times,
15.9k/s without, within the runs' spread.

**Scans** read the store in batches — 8 visible keys at first, twice as
many each time up to 128, and no more than 4096 entries passed over
(intents nobody sees, versions too new) — re-seeking each time, so no
store lock is held between calls; MVCC makes the re-seek consistent.  Reverse scans are not implemented yet.

**Watched ranges** (§M14.20 W8; SQLite's schema cookie, made
snapshot-aware).  `Engine::watch(start, end)` adds a key range to the
watched ones; a commit that wrote into one — in memory, spilled or into
a fresh range — raises one mark, `watched_at`, to its timestamp under the
commit lock, before the commit is visible, and a range begins to be
watched with the mark at the last commit.  `watched_as_at(at)` answers
whether a transaction reads the watched keys as a snapshot at `at` did:
the mark at or below both its snapshot and `at`, and none of its own
writes in a watched range; never for a serializable transaction that
writes (its reads must be recorded).  A snapshot at or past a commit
sees its mark, so what a reader derived from the watched keys at `at`
(the SQL layer's catalog, §8.2) holds for every transaction that answers
yes.

**Watches of writes** (§M16.6 S1; what live queries re-run on).

- `Engine::watch_writes(ranges)` returns a `WriteWatch` that has a mark
  of its own. The mark is the timestamp of the newest commit that wrote
  into one of its ranges. Writes in memory, spilled spans, fresh ranges
  and stream appends all count.
- A watch begins under the commit lock with its mark at the newest
  commit assigned then. So a reader that read at a snapshot S, then
  waits with `WriteWatch::wait(S, timeout)` until the mark is past S,
  misses no commit it did not see.
- A commit looks at the watches only while one lives (one atomic read
  otherwise). It raises the marks of those it wrote into after it is
  visible, then wakes the waiters under the mutex they check their
  marks under.
- With 100 watches a single-row commit takes ≈0.8 µs more on the
  in-memory platform. On a real disk the difference is within fsync's
  noise.
- `Engine::write_watches()` counts the live watches.

Errors: `Storage`, `Conflict { key }`, `SnapshotTooOld`, `ReadOnly`,
`KeyTooLarge`, `Corrupt`; `is_retryable()`.

### 5.3 Tests (`tests/mvcc.rs`)

Own writes and rollback; stable snapshots (no dirty or non-repeatable
reads, no phantoms); uncommitted writes invisible; first committer wins;
write skew possible; no lost updates (6 threads incrementing with retries);
transfers between 8 accounts from 4 threads keep the total in every
snapshot a concurrent reader takes; GC with pinned snapshots, tombstones
and vacuum; commits collecting over many leaves, batches of every size,
snapshots of every age reading what they began with, through a crash and
replay, about a version a key left (the filter's own cases — a tombstone a
leaf ends with, a leaf beginning inside a key's versions, intents,
reserved keys — in `engine.rs`); a large commit (its keys one run)
conflicting as a small one does, at the write, at the commit and for
validated key and range reads (the write set's and the recent keys' own
cases in `writes.rs`, `recent.rs`); history; zero bytes and prefixes in keys; model-based scans
inside transactions; recovery of data and timestamps; a crash at every I/O
point (both modes).  Mutations caught: no conflict check; a GC watermark
that ignores running snapshots; a commit's collection dropping a tombstone
a leaf ends with, or a version at the watermark plus one; the recent
keys' runs left out of a key's or a range's question.  `tests/large.rs`: transactions past their
budget read, overwrite and delete their spilled writes and commit them
(their intents read as versions, then vacuumed into them, the same after
reopening); rollbacks and drops leave no intent, crashes leave aborted
ones vacuum removes; conflicts with intents both ways; committed intents
ranked with newer and older versions for readers at three snapshots,
through vacuum, and by a row table's scan with its keys left escaped (a
leaf at a time, batches of 1 to 1024 entries); an older engine's side area moved into versions on
opening (its uncommitted one dropped, new ids past its ids); serializable
reads against a large commit's span; a concurrent reader never sees part
of a large commit, and does not keep the writer from spilling; a crash at
every third I/O point (both modes) with spilling transactions, each state
a commit's, vacuumed to no intent.  `tests/unlogged.rs` (D16): a fresh
range's load writes almost no WAL (and the same load with `wal_minimal`
off writes it all), reads back pending and stored, commits versions — no
intent, no mark left — and survives a crash after its commit; a rollback,
a drop, and a crash before the commit (with a checkpoint midway, half of
the range in the database file) delete the range, which is free again
after; declined for a snapshot older than a commit into the range (whose
entry its rollback keeps) and for a range overlapping another's; others'
commits and spills into a range being written so conflict; `put_new`
sees an unlogged write inside a run it found empty; a model test (8
seeds) of in-order, out-of-order and repeated writes, deletes, `put_new`,
`get`, `first` and scans, with spills, through commit, crash and vacuum;
a crash at every I/O point (both modes) of loads past the cache with a
rollback among them, each state a commit's, no mark left.  Mutations
caught (14): no checkpoint at the commit, a rollback keeping the range,
recovery ignoring marks, no check of the store at registration, others'
commits or spills into the range let through, reads not writing the
pending batch first (`get`, `scan`), `first`'s empty ranges or
`put_new`'s run kept across an unlogged write, marks left by the commit,
the highest key not raised by logged writes, overlapping ranges both
registered, `put_new` looking at the tree before the pending batch is in
it.

**Checked by Elle** (§M14.29 S5; `crates/sql/tests/elle.rs`).  Eight
sessions run transactions of appends to and reads of short lists
(Jepsen's list-append workload: eight lists at a time, each retired
after 32 appends; a list a row, an append `UPDATE … SET v = v || 'x,'`,
a read a key's lookup or a scan of a range) at one isolation level, on
real files; the history — each transaction's invocation and its
completion, committed or failed with `40001`, in real-time order — is
written in Elle's format and checked by Jepsen's checker, Elle, through
elle-cli (CI's `elle` job, 8,000 transactions a level).  `SERIALIZABLE`
is checked as *strict* serializability and `REPEATABLE READ` and
`READ COMMITTED` as *strong* snapshot isolation: on one node a
transaction begins at the visible snapshot and a commit returns once it
is visible, so real-time order holds too.  The snapshot-isolation
histories, checked for serializability, show `G2-item` — the write skew
the level allows.  A control makes a write skew on purpose: Elle must
find it under `REPEATABLE READ` asked for serializability, and under
`SERIALIZABLE` the second commit fails.  Without Java the test checks
what needs no graph: each list's reads are prefixes of one another, and
every element read was appended once, by a committed transaction.

`tests/branch.rs` (§M14.13): a branch from its parent's commits, its
own way after, the engine one per branch, both through a crash;
transactions running at the branch point (spilled, unlogged) not in
it; drop and reset failing the old handles.

### 5.4 The log decoded into commits (`decode`, §M17.5 R1, D25)

What a replica applies: the primary's own WAL, read beside the writer
and turned back into commits of user keys (PostgreSQL's logical
decoding).  Only with `EngineOptions::replication` (`kv::Options` too),
which turns `wal_minimal` off: a fresh range written without the WAL
(D16) would not be in it.

- **The store's side.**  `Wal::read(from, until, f)` reads records from
  a record's start across segments, up to the durable end only (a torn
  tail's LSNs are reused after a crash).  `Wal::hold(lsn)` keeps
  segments from `lsn` through checkpoints; the hold is persisted in the
  log's `hold` file (an LSN and a CRC-32C, written and renamed at the
  truncation that needs it), so a restarted database keeps what a
  replica will read.  `Wal::wait_durable` lets a reader wait for more.
  The store passes these on (`read_log`, `hold_log`, `wait_log`,
  `log_start`, `log_end`, `log_durable`); `decode_logged` turns a
  record into its batch (meta, ops, deferred writes, covered ranges).
- **What a record is.**  A batch whose `meta` passes every one before it
  is a commit at that timestamp; every other batch carries the last
  commit's (a spill's intents, a savepoint's or an abort's undoing of
  them, the vacuum's rewrites and deletes).  A commit's writes are its
  versions at its timestamp, and for a transaction that spilled, its
  intents (`ts = u64::MAX - id`), gathered by id in the `Decoder` until
  its status record (`00 02 | id → ts`) comes with the commit; an intent
  deleted before then is dropped.  A key written again after it spilled
  is in the commit as a version, with its intent's delete.  A version
  deleted is the vacuum's: passed over.  The commit-time record gives
  `Commit::time`.  A batch that moves values is an error (no transaction
  makes one).
- **Where decoding starts again.**  The decoder holds a spilled
  transaction's intents from its first one; `Decoder::restart(at)` is
  the oldest such first intent, or `at` (PostgreSQL's `restart_lsn`).
  Each `Read` carries it: a replica keeps the last one with its last
  commit and starts there again, passing over the commits it had.
- **Where a replica starts.**  `Engine::replication_start(slot)` gives a
  snapshot `S` (the last commit, visible) and the record `L` to read
  from: the log's end, or a spilling transaction's first intent before
  it.  Under the commit lock, so no commit after `S` began to be logged
  before `L`.  The engine keeps where each spilling transaction began
  (`Holds::spills`, from its first spill to its end) for this.
- **Slots.**  `Engine::hold_log(slot, lsn)` holds the log for a replica
  from where it reads again; the log is held from the oldest slot or
  spill.  After a restart the persisted hold stands for every slot as
  `RESTORED_SLOT`, until the slots are given again and it is dropped.
- **Transactions that end without committing.**  An abort deletes its
  intents in logged batches; one cut short by a crash leaves them to the
  next vacuum.  Until then the reader would hold them and the log from
  them, so `LogReader` takes a horizon while it holds any (under the
  commit lock: the log's end, the next transaction id, the spilling
  ones). Once past its end, it drops a held transaction below that id
  and not spilling then. A commit's record is logged before its
  transaction stops spilling, so such a transaction never committed.
- **Memory** (§M17.5, R2's, done in R7).  The decoder keeps a spilled
  transaction's intents until its commit, in memory up to a limit
  (`Decoder::spill_to`; a primary's stream: 64 MiB,
  `Primary::set_decode_memory`, PostgreSQL's
  `logical_decoding_work_mem`). Past it, the largest transactions' go
  to a space of their own — the database's scratch files, sealed when
  it is encrypted — as sorted runs, until half the limit is held. An
  intent deleted after its transaction has runs stays as a mark that
  hides the key in them. At the commit, its writes are its own record's,
  the intents in memory and the runs merged in key order — the first
  holding a key decides, the newest run before older ones (an external
  sort's k-way merge) — and read as they are sent
  (`Commit::into_writes`, `CommitPart`s of 4 MiB): never whole in
  memory. A 400 MiB transaction replicated: the primary's peak 820 →
  360 MiB. Tests: the decoder's random workloads run with a 512-byte
  limit on every other seed (the same commits; three mutants of the
  merge killed); the server's 6 MiB transaction crosses through scratch
  files.
- **Applying on a replica** (R2).  `Engine::set_replica(true)` makes
  every transaction begun after it read only, so a write fails with
  `ReadOnly` at once; `set_replica(false)` is a promotion.  The applier
  writes in `Engine::begin_replicated()` and commits with
  `Transaction::commit_replicated(ts, time)`.  That is the ordinary commit,
  so watches, the catalog cache and live queries see it, but at the
  primary's timestamp: after the last one here, not necessarily the
  next, so a seed lands at the snapshot's `S`.  With a retention by time,
  the commit takes the primary's commit time when it had one (its own
  clock otherwise), never before the last.  Snapshots, `AS OF` and
  `snapshot_at` on a replica are the primary's.  Its history and vacuum
  are its own.  Stream heads are cached at append time only and read
  from the store otherwise, so a promoted replica's first append finds
  them.  A demoted primary reopens its engine.  `nucleus_kv::Database::engine()`
  gives the engine to the server's replication.
- **Each branch decoded on its own:** a branch (§M14.13) has its own
  log, so its slots are its own (`replication-slots-b<id>` beside the
  main branch's file); `Primary::for_branch` gives a branch's, made when
  a replica first asks for it or its parent's stream first tells of it
  (`n`, §10). `nc_drop_slot` drops the branches' slots of its name too.

`tests/replication.rs` checks the decoded commits against what each
transaction wrote. The workloads are random: big spilling transactions,
savepoints rolled back, aborts, deletes, vacuums, checkpoints and
restarts. The tests cover:

- a reader starting while a big transaction spills: its snapshot and
  the commits after it make the database now;
- a reader that stops and starts again from its restart point,
  across the primary's restarts;
- a transaction cut short by a crash, let go by the reader without a
  vacuum, while one that began to spill after the horizon keeps its
  intents.
- a replica seeded while a large transaction spills, then fed the
  commits: at every applied timestamp its snapshot and commit time are
  the primary's, its own transactions cannot write, and the applier
  cannot write at or before its last commit.

Each was mutation-checked: restart ignoring held intents, spills not
holding the log, the sweep and each of its conditions; the applied
timestamp, the primary's time and the replica's refusal.
`crates/storage/tests/store.rs` checks a reader following the log
through checkpoints while it holds it, and a hold outliving a restart.

## 6. KV contract (`nucleus-kv`) and the CLI

### 6.1 The contract

What every layer above the core uses (principle 1), and what the
distributed implementation will provide (§F3).

- `trait Kv`: `begin(&self, TxnOptions) -> Result<Box<dyn KvTxn>>`;
  `wall_clock()` — the time as the implementation keeps it (the local
  one's platform clock), the only clock layers above read (principle 4);
  `elapsed()` — monotonic time, for measuring how long something took
  (`EXPLAIN ANALYZE`, statement statistics; simulated in a simulation);
  `back_off(attempt)` — the wait before a retry: first until the
  commits already past their conflict check are visible
  (`Engine::settle`, joining their log sync — the visible snapshot lags
  a commit until it is durable, so a retry begun at once would start
  before the commit it lost to and lose again for as long as the sync
  takes), then exponential with jitter, through the platform, so a
  simulation does not wait;
  `random_bytes(buf)` — unpredictable bytes from the platform;
  `parallelism()` — the threads a statement may split its work across
  (default 1; the local implementation's platform's);
  `instance()` — which open database this is, unique in the process
  (`KvTxn::instance()` is its transaction's): what a layer above keys
  state it keeps in memory for one database by (an HNSW index's upkeep,
  §8.18); 0 by default (not told apart), one per `Database::open` and
  branch;
  `branch_name()`, `branches()` (`Branch { name, parent }`, the main
  one — `MAIN_BRANCH`, `main` — first), `branch(name)`,
  `create_branch(name)` (of this handle's branch, as it is now),
  `create_branch_at(name, at)` (as this one was at snapshot `at`),
  `drop_branch(name)`, `reset_branch(name)` — a database's branches
  (§M14.13; `branch`, `create_branch` and `reset_branch` give an
  `Arc<dyn Kv>` that is a database of its own: its own instance, the
  same for every handle to the branch; by default only the main one);
  `scratch()` — scratch space for work too large for memory (a
  `Scratch`: `write_at`, `read_at`), private, gone when dropped; by
  default in memory (`MemoryScratch`), for the local implementation files
  in `<dir>/scratch/` (left-overs removed on opening).
- `Kv::vacuum()` / `Kv::vacuum_wanted()`: the store's maintenance and
  whether it has work (committed intents to make versions); by default
  none.  `Kv::snapshot_at(time)` → the `Timestamp` to begin at for a
  time, `Kv::commit_time(ts)`, `Kv::reach()` → the oldest snapshot a time
  reaches and its time (§5.2's time travel; by default none known), with
  `Options::history_time` (a `Duration`; zero by default).
  `Kv::vacuum_range(start, end)`: the versions no snapshot sees
  removed from those keys alone (keys with an intent left whole) — for a
  range used as a queue, keys put then deleted and never written again,
  whose tombstones a scan would otherwise step over until the whole
  vacuum runs (RocksDB's queue pattern; an HNSW index's delta, §8.18);
  `Engine::vacuum_range`, a chunk of the vacuum's sweep (`sweep_chunk`)
  bounded by the range.  A whole vacuum (`Engine::vacuum`) sweeps the
  keyspace in parts cut at user keys' first versions where the B+tree's
  internal nodes cut its leaves evenly (`Tables::split_keys`; one part
  where another engine holds keys), a window of them at once on up to 8
  threads (the platform's parallelism), each up to a chunk of writes,
  their writes one batch in key order; the background vacuum one chunk
  at a time (issue #4).  `Kv::scrub(ranges, wait)` → `Option<Scrub {
  complete, versions, pages, wal_bytes }>` (erasure, §8.29): the full
  vacuum if intents are pending, then — once no snapshot older than the
  call runs (polled every 2 ms up to `wait`; else `complete: false`) —
  every version of those ranges no snapshot sees removed past any
  history kept (`Engine::purge_range`: the watermark is the oldest
  snapshot, `Engine::oldest_snapshot`), then the store's scrub (§4.6).
  `Kv::find_bytes(needles)` → the places in the files holding one
  (`nucleus_storage::scan::find`, re-exported as `nucleus_kv::scan`).
  Both `None` by default (an implementation with no files of its own).
  `Kv::files()` → the file system its files are on (`BACKUP TO` writes
  beside them, §8.30); `None` by default.  `Kv::vacuum_background(go_on)`: the same in small batches (2 048
  entries), `go_on` asked between them — `false` stops the sweep there,
  and the next call goes on from it (with the transactions it began
  with: their statuses go when a sweep has passed every key).
  `Kv::activity()`: transactions begun so far; `Kv::running()`: running
  now.  `Kv::rekey(key)` makes `key` the one the files are sealed under
  (§9, *A new data key*), `Kv::rekey_state()` says where sealing again
  under it stands, `Kv::reseal_background(go_on)` does it 256 pages a
  batch; `Options::previous_encryption_key` opens a database midway.
  The server's maintenance thread (`nucleus_server::maintain`)
  vacuums when no transaction began in the last 10 s and none is running
  (a long `COPY` is), stopping at the first one that begins; after 10 minutes
  without such a pause, paced instead (each batch followed by a pause
  four times as long).  Reads resolve intents by their status meanwhile,
  at about the cost of versions; vacuuming during a load's next
  statements (an index build, `ANALYZE`) or queries slowed them more.
- `trait KvTxn`: `read_ts`, `get(&self)`, `scan(&self, start, end) ->
  KvIter` (ascending), `get_validated` / `scan_validated` (reads checked
  at commit at any isolation level, §5.2), `validate_range` (a range
  checked so, unread — by default it is read), `scan_chunks` /
  `scan_chunks_validated` (the same entries a `Chunk` at a time — up to
  `CHUNK_ENTRIES` keys and values packed into one buffer the caller
  reuses, so a large read allocates nothing per entry — the first chunk,
  and the first after a seek, `FIRST_CHUNK` (64) entries, each next twice
  the last, so a query that wants a few rows reads a few; provided over
  `scan`, the local implementation fills chunks straight from the
  engine; a chunk scan may also `seek` forward to a key — `false` where
  it cannot — and fill a chunk with only the keys a `want` predicate
  takes, passing the others by their keys, their values not read, up to
  `most` of them: `next_chunk_where`), `shared()` (the transaction's
  reads as a `KvRead` — the same read methods, `Sync` — for worker threads to share while it is borrowed,
  `first` among them without the empty ranges remembered, which the
  workers would contend for; default `None`), `split_points(start, end, parts)` (up to `parts - 1`
  keys cutting a range into parts of about equal size, from the B+tree's
  internal nodes — each node's children in the range found by binary
  search —, none smaller than 64 leaves; default none), `first(start,
  end)` (the range's first entry, without a scan's read-ahead; the
  engine's transaction, outside `SERIALIZABLE`, remembers up to 8 ranges
  it found the store empty in — where none of its own writes lay — until
  its intents next enter the store, and answers a look inside one from
  its write set: a load's look past the stored rows reads the store once,
  not once a row),
  `put(&mut self)`,
  `delete(&mut self)`, `put_new(key, value) -> bool` (sets a key that has
  no value, else `false`; by default `get` then `put`, locally one look at
  the key's versions decides both the value seen and the write's
  conflict), `fresh(start, end)` (declares a range no version and no other
  transaction's write can be in until this one ends, and no one else reads
  before it commits — a new index's keys: locally, their writes skip the
  conflict checks, and their values the WAL, §5.2; by default ignored),
  `watched_as_at(at)` (whether it reads the keys `Kv::watch(start, end)`
  watches as a snapshot at `at` did — no commit between the two, nor
  this transaction, wrote one; §5.2; by default `false`, and `Kv::watch`
  does nothing),
  `commit(self: Box<Self>) -> Timestamp`, `rollback`.  Reads take `&self`
  so a scan can stay open while the same transaction reads keys.  A scan
  reads ahead 8 entries at first, twice as many at each refill up to 128,
  so one that wants a single entry reads few.
- `TxnOptions { isolation, read_only, at }` (`read_only()`,
  `serializable()`).
- `Error`: `Conflict { key }` (the only retryable one — `is_retryable()`),
  `SnapshotTooOld`, `ReadOnly`, `KeyTooLarge`, `Storage(boxed)`.
- Helpers: `transact(kv, opts, f)` runs `f` and commits, retrying on
  conflicts (100 attempts, `back_off` between them); `prefix_end(prefix)` gives the exclusive upper
  bound of a prefix scan.
- Not yet in the contract: reverse scans, scan limits pushed down.  They
  will be added as provided methods, so implementations keep compiling.

`Database` is the local implementation: `Database::open(dir, Options)` on
the real file system, `open_on(platform, dir, Options)` on any platform;
`checkpoint`, `vacuum`, `latest`, `pages` (the data file's pages and the free ones among them), `scratch_files_made`, `close`.  `Options`: `cache_bytes` (128 MiB — 16 MiB on 32-bit targets —, a frame allocated when first used — made with the page read into it, so a cold scan after a start allocates no empty page only to replace it (issue #2: TPC-H Q6 cold 226.6 → 187.3 ms); LSM tables' block cache shares it — it takes what the page cache's frames leave, at least a quarter —, filled only as they are read),
`checkpoint_wal_bytes` (1 GiB — 64 MiB on 32-bit targets), `wal_segment_bytes` (16 MiB), `history`
(0), `txn_memory_bytes` (64 MiB: a transaction's writes held in memory
before they spill, §5.2).  `tests/contract.rs` holds the contract as a suite any implementation
must pass (run on the simulation and on real files, plus 8 threads through
`Arc<dyn Kv>`).

### 6.2 The `nucleus` CLI

```
nucleus --version
nucleus kv <dir> get <key> | put <key> <value> | delete <key> | scan [<prefix>]
nucleus kv <dir> checkpoint | vacuum
nucleus kv <dir>              # shell: the same commands, plus begin/commit/rollback
nucleus sql [<dir> | :memory:] [-h <host[:port]>] [-p <port>] [-U <user>] [-d <db>] [--password <pw>] [-c <sql>]
ncsql …                       # the same shell under its own name
nucleus server <dir> [--listen <addr:port>] [--password <pw>] [--log-queries]   # §9
nucleus restore <repository> <dir> [--at <commit|backup|time>] [--subject-keys <file>] [--backup-key <file>]   # §8.30
nucleus restore <repository> --test [--subject-keys <file>] [--backup-key <file>]   # a restore test, §8.30
nucleus branch <dir> create <name> [--from <branch>] [--at <time> --history <duration>] | list | drop <name> | reset <name>   # §8.32
nucleus dump --schema [<dir> | :memory:] [connection options of nucleus sql]   # §8.33
nucleus migrate new <name> | status | up [--to <v>] [--dry-run] | down [--to <v> | --all] [--dry-run] | diff [--new <name>] [<dir>] [connection options] [--dir <migrations>]   # §8.34, §8.36
nucleus codegen <ts|rust|python|java|proto> [<dir> | :memory:] [connection options] [--out <file>] [--tables <a,b> | --queries <file|dir> …] [--import <module>] [--package <name>] [--class <name>]   # §8.37
nucleus status [<dir>] [connection options]   # a server's health for people, §8.38
nucleus keys <dir> list | import | encrypt | rotate-root --to-… | rotate <data|secrets|subjects|backup> [root key options]   # the key hierarchy, §9
```

`nucleus sql <dir> -d <branch>` opens a local database's branch.
`:memory:` in place of a directory (`nucleus sql`, `nucleus kv`) is a
database in the process, gone when it ends — the embedded editions'
name (`Database::open_in_memory`, `Options::in_memory`: the memory
platform's files, smaller WAL segments, sooner checkpoints; no key
files for secrets beside it).

Keys and values are text; any byte can be written as `\xNN` (`\\` for a
backslash), and output escapes non-printable bytes the same way.  Outside
`begin` each command is its own transaction; an open transaction at the end
of input is rolled back.  `crates/cli/tests/cli.rs` drives the binaries.

**`ncsql`** (§M14.6) is nucleus's SQL shell: with a directory it opens
that database itself; otherwise it connects to a nucleus server over the
nucleus protocol (default `127.0.0.1:20035`, user, password and database
`nucleus`; the password also from `NCPASSWORD`).  An error prints its hint
on a `HINT:` line.  Statements end with `;` (a script on stdin,
or one `-c` command); the prompt shows `*` in a transaction block and `!`
in a failed one.  A line beginning `db.` is a request on a collection's
documents as MongoDB's shell writes it (§M16 Q4) — `db.<collection>.`
`find(filter, projection)` with `.sort(…)`, `.skip(n)`, `.limit(n)` on the
same line, `findOne`, `countDocuments`, `insertOne`, `insertMany`,
`updateOne`, `updateMany`, `replaceOne` (`{upsert: true}` as the third
argument), `deleteOne`, `deleteMany` — its arguments JSON or the shell's
relaxed form (unquoted keys, single quotes, trailing commas; their order
kept), over lines until its brackets close; it is compiled to the
statement a driver's `O` is (§10 *Documents*) and its result printed as
a statement's.  Its backslash commands read `nc_catalog` (§8.11), so they
work the same locally and remotely:

| Command | Shows |
|---------|-------|
| `\d`, `\dt`, `\tables` | tables, with index, foreign key and statistics counts |
| `\d <table>` | columns, then indexes (with index ids), foreign keys, referencing tables, checks; the title has the table id, key prefix and whether it is analyzed |
| `\indexes [<table>]`, `\di` | indexes |
| `\fks [<table>]` | foreign keys from or to a table |
| `\stats <table>` | `ANALYZE` statistics |
| `\lint <statement>` | the linter's findings (`ANALYZE QUERY`, §8.13), or "No findings." |
| `\statements` | the 20 statements that took the most time (`nc_catalog.statements`) |
| `\copy <table> [(<columns>)] FROM '<file>' [WITH (…)]` | loads the file (text, or CSV with `FORMAT csv`) through `COPY … FROM STDIN` (§8.7), locally or over the network |
| `\schemas`, `\dn` · `\types`, `\dT` | schemas, types |
| `\wait <stream> [<after> [<ms>]]` | waits for a stream's entry after `seq` `<after>` (by default its newest now: the next one), at most `<ms>` (30 s by default): its newest `seq` — no transaction held (the `w` message over the network, `Session::wait_stream` locally; §8.43) |
| `\live [<batches> [<ms>]] <query>` | subscribes to the query (`SUBSCRIBE`, §8.47) and prints its result, then each commit's change as it comes — `(nc_ts, nc_diff, columns…)` rows — until `<batches>` came (10 by default) or `<ms>` passed without one (30 s by default); then `UNSUBSCRIBE` |
| `\timing [on|off]` · `\echo TEXT` · `\conninfo` · `\?` · `\q` | timing, a printed marker, connection, help, quit |

The network side is `nucleus-client` (`crates/client`), the Rust driver
(§11).

### 6.3 Packaging

`scripts/package.sh <rust-target> [<out>]` builds a release and writes, per
PLAN.md "Packaging and install": `nucleus-<v>-linux-<arch>.tar.gz` (gnu),
`…-linux-<arch>-musl.tar.gz`, `…-macos-<arch>.tar.gz`,
`…-windows-<arch>.zip`, and for musl targets `nucleus-<v>-d-os-<arch>.tar.gz`
(`<arch>` `x86_64`, `aarch64`, `i386`).  Every archive has one top directory
`nucleus-<v>/` with `bin/` (`nucleus` and `ncsql`), `LICENSE`, `COPYRIGHT`,
`THIRD_PARTY.md`, `THIRD_PARTY_CRATES.md`, `AUTHORS`, `README.md`;
the d-os one adds the `.dos-app` manifest from `integrations/d-os/` (linking
`/bin/nucleus`, `/bin/ncsql`, `/bin/nucleus-settings`).  CI packages every
tested target, unpacks it and runs `nucleus --version` and `ncsql --help`.  `.github/workflows/
release.yml` does the same for every target on a `v<version>` tag (the tag
must match `Cargo.toml`) and attaches the archives to a GitHub release.  No
release has been tagged yet.

**Licence notices in every package (§M28).**  What carries the database
carries its licence's text (`LICENSE`, AGPL-3.0-only), `COPYRIGHT` (with
its section 7(b) term, which must travel with every copy),
`THIRD_PARTY.md` and `THIRD_PARTY_CRATES.md` — the licences' texts and
notices (Apache-2.0's `NOTICE` files among them) of the 51 third-party
crates compiled into the programs and libraries on any platform, made
by `scripts/sbom.py notices` from `Cargo.lock` and the crates as cargo
fetched them (a crate that ships no licence file: its authors and the
licence's standard text from `LICENSES/`); what carries a driver
carries the MIT licence's text.
Where: the archives' top directory; the `.deb`'s
`/usr/share/doc/nucleus/copyright` (the three in one), the `.rpm`'s
`/usr/share/licenses/nucleus/`; the image's `/usr/share/doc/nucleus/`;
the XCFramework's top directory; the AAR's `META-INF/nucleus/` (Java
resources, so an app built with it carries them too; the driver's MIT
text as `LICENSE-MIT`); the wheel's `.dist-info/` (`COPYING`,
`COPYRIGHT`, `THIRD_PARTY.md`, the driver's `LICENSE`); the npm
package's `wasm/` and its `LICENSE`; the Java driver's jar's
`META-INF/LICENSE`.  `scripts/package-notices.py database|driver|both
<package>…` opens a package — a directory, `.tar.gz`, `.tgz`, `.zip`,
`.whl`, `.jar`, `.aar` (its `classes.jar` too), `.deb`, `.rpm`, or
`docker:<image>` — and looks for each notice by its text; CI runs it on
every package it builds, and the release workflow on every package it
publishes.

**The bill of materials (§M28).**  `scripts/sbom.py cyclonedx <out>`
writes a CycloneDX 1.6 SBOM of the crates compiled into what is shipped
(`nucleus-cli`'s `nucleus` and `ncsql`, `nucleus-embedded`, d-os's
`nucleus-settings`; `cargo tree --target all -e normal,no-proc-macro`:
procedural macros and build-only dependencies are not shipped): each
crate's name, version, package URL, licence expression and the SHA-256
`Cargo.lock` holds.  The release attaches it
(`nucleus-<v>.cdx.json`, in `SHA256SUMS`).  `scripts/sbom.py check`
fails when a crate anywhere in `Cargo.lock` (development ones too) is
under a licence off the allowed list — MIT, MIT-0, Apache-2.0 (with the
LLVM exception too), BSD-2-Clause, BSD-3-Clause, ISC, Zlib, Unicode-3.0,
Unicode-DFS-2016, BSL-1.0, the Unlicense, CDLA-Permissive-2.0, CC0-1.0;
an `OR` needs one of its terms allowed, an `AND` all; CI runs it.  The
drivers have no runtime dependencies (the JavaScript package's are for
its build), so nothing of theirs is listed.

**Versions and what works with what (§M28 D1).**  The server, the CLI,
the Rust crates and the embedded library share one version (`Cargo.toml`,
D15); each module has its own (`modules/*/Cargo.toml`, with the
extension API it is written for in `[package.metadata.nucleus]
extension-api`), and so does each driver (its own manifest:
`package.json`, `pyproject.toml`, `pom.xml`, `gradle.properties`,
`nucleus.h`, `nucleus.hpp`, `Connection.swift`), speaking a protocol
version of its own (C++ and Swift the C driver's, Android the Java one's).
Each has a changelog (`CHANGELOG.md` for the server, beside each module
and driver).  `scripts/compat.py` reads all of them, and the constants the
code checks — the protocol's range (`nucleus_wire::MIN_VERSION` to
`VERSION`), the store's (`OLDEST_FORMAT_VERSION` to `FORMAT_VERSION`), the
extension API's, and the version of each of 31 formats a database, its
WAL or a cluster's nodes keep (`FORMATS` names where each is read; `check`
fails on a version constant in neither it nor `NOT_FORMATS`, so a new
format is not left out):

- `docs/compatibility.md` — this tree's versions; `docs --check` in CI
  fails when it is not what the manifests give;
- `check` (CI) — every module on the server's extension API, every
  driver's protocol inside the server's range, every version semantic,
  every changelog with a heading for its version or `Unreleased`;
- `release <tag>` — `release.yml`'s first job, before anything is built:
  against the release before, the server's version raised as far as its
  changes need (breaking when a protocol version or a store format stops
  being read, or the extension API changes; a minor at least for a new
  protocol version or a new format, which an older release does not
  read), each module and driver changed since raised too (a module
  breaking on another extension API, a driver a minor for a new protocol
  version), and each of their changelogs with its version's heading and
  nothing left under `Unreleased`; it writes the release notes' part on
  versions and formats (what changed, from what to what);
- `matrix <md> <json>` — every release tag's versions and, per driver
  version, the protocol it agrees on with each server release (the lower
  of the two, if the server still speaks it): `compatibility.md` and
  `compatibility.json`, attached to each release and in its sums;
- `oldest-server` — the first release every network driver still works
  with: CI's drivers job runs the network drivers' tests against that
  release's server as well as this build's (none released yet: this
  build is both).

Versions are semantic, read as Cargo reads 0.y.z (y the breaking digit);
the rules are at the end of `docs/compatibility.md`.  `nucleus --version`
prints the protocol range, the store format and the extension API beside
the version.

**The drivers' own repositories (§M28 D2).**  Each driver is developed
here and mirrored, read-only, to a repository of its own —
`nucleus-android`, `nucleus-c`, `nucleus-cpp`, `nucleus-java`,
`nucleus-js`, `nucleus-python`, `nucleus-swift` — by
`scripts/drivers-mirror.py` (`list`, `export <driver|all> <repo>`,
`snapshot <driver|all> <folder>`).  A mirror's root is the driver's
folder, with what it uses from beside it (the encrypted columns'
vectors; the C driver for C++ in `c/`, the Java driver for Android in
`java/`), symbolic links replaced by their targets, links out of the
folder pointed here, and a note and `CONTRIBUTING.md` sending issues and
pull requests here.  Its history is this one's: a commit for each commit
here (first parent) that changed what the mirror holds, author,
committer, dates and message kept, with a `nucleus-commit:` line — the
same commits on any machine, so a mirror is continued from its last
`nucleus-commit:` and pushed fast-forward only.  `mirror.yml` pushes on
every push to main (secret `DRIVERS_MIRROR_TOKEN` of the `mirror`
environment, which only main may use; skipped without it);
`driver-tests.sh mirror-<driver>` runs a driver's tests from its mirror's
tree, and the Android job builds the mirror's AAR, so a mirror always
stands alone.  The embedded engines (JS, Python, Android, Swift) are
built here and come with this repository's releases.

**A database's level (§M29 U1).**  `nucleus_storage::compat`: a
database keeps its *level* — the newest formats it may be written in — in
the data file header's meta slots 4–6 with the release that raised it and
the last release that opened it (21 bits each of major, minor and patch).
A new database starts at the build's `LEVEL`; a file from before levels
(slot 4 zero) reads as level 1 and is given it.  `Store::open` reads the
level before anything is replayed or written and refuses one above
`LEVEL` (`Error::Newer`, naming the release that raised it and this
build's), or below `OLDEST_LEVEL`.  Each new version of a format, a Raft
command or a message between nodes is behind a `Gate` (name, level, kind
— `Wire`, `Persisted`, `External` —, the formats it changes); its writer
checks `compat::open(level, gate)`.  None yet: level 1 is the first
release's formats.  `scripts/compat.py` reads `LEVEL`, `OLDEST_LEVEL` and
`GATES`: `check` fails on a gate naming no known format or outside
2…`LEVEL`; `release` fails on a format whose version rose since the
release before without a gate above that release's level, and asks a
minor version for a raised level, a major one for a raised oldest level.
`docs/compatibility.md` and `nucleus --version` show the level.

**Upgrading a database in place (§M29 U2).**  `nucleus_storage::upgrade`:
an open of a database below the build's level, before anything is
replayed or written, (1) drops the last upgrade's backup — one is kept —,
(2) backs the store's directory up (all but its lock) to
`<dir>.before-level-<to>` beside it, or where `UpgradeOptions::backup_dir`
says: each file cloned where the file system shares blocks
(`FileSystem::clone_file` — APFS's `clonefile`, Btrfs's and XFS's
`FICLONE`: at once, no room used until either side is written), copied
elsewhere and then only if the volume has the room (`free_space` —
`statfs`, `statvfs`, `GetDiskFreeSpaceExW`; the files' size and a tenth
more, at least 64 MiB), the `BACKUP-DONE` marker last (a backup without
it, cut short by a crash, is removed and made again), and (3) raises the
level, synced before a gated format can be written.  Walking a tree
(the backup's files, a backup removed), only a listing that fails as
`NotADirectory` is taken for a file — every file system says so of a
file (`list_dir`; the OS's error mapped where it names it otherwise) —;
any other failure to list is the error (found by U6's builds through
crashes: an I/O error there came back as "not empty", or not at all).  Short of room, with
`finalize` off (`upgrade = hold`), or a backup already at the path, the
database opens at its own level — the release before still opens it —
and the log and the record say why.  The record of the last upgrade is
`UPGRADE` in the store's directory (`key=value`: from, to, release, when,
the backup and when it was made, why held); a backup older than
`backup_keep` (30 days) is removed at an open.  The backup is a database
directory as the release before left it: that release opens it (the way
back — none after finalization, D33).  The settings — `upgrade`
`auto`/`hold`, `upgrade-backup` `on`/`off`/a directory,
`upgrade-backup-keep` (`30d`) — are the server's `--upgrade…` flags and
settings-file keys (a new service's file names them), the embedded
library's open options, and `nucleus_kv::Options::upgrade`.
`nucleus upgrade <dir> status` shows the level, the releases and the
record (the header read without opening: `peek_meta`); `check` what an
open would do; `finalize` opens it to upgrade now (the server stopped);
`forget-backup` drops the backup.  Tests: `crates/storage/tests/upgrade.rs`
(a level not yet released stands in: `UpgradeOptions::target_level`).

**What a node cannot read stops it (§M29 U3).**  A Raft command a range
cannot decode — neither a client's command (`0xB7`) nor an admin one
(`0xB8`), or one of these with an unknown kind or more bytes than it
knows (the decoders read the whole entry) — is an error of
`Range::apply`: the batch's transaction is not committed, its entries
stay unapplied, and the node stops (`Fault::Store`, the message naming
the range, the bytes and this build's release).  It used to be skipped
(`Effect::None`), which, the others applying it, would part this member
from them for good.  A release that reads it goes on from that entry.
A snapshot is decoded whole when it is let in (`Node::admit`): one this
build cannot read stops the node the same way.  A frame from a peer that
does not decode is dropped, as Raft takes a lost message, and the host
says so in the log (at most every 10 s, with the count).  What keeps a
newer release from sending what an older node cannot read is the gates
and the cluster's level (U5).

**Replicas first, the primary last (§M29 U4).**  A replica says its
build as it asks to replicate: after the `L` message's start, `0xB1`,
its release and the newest level it reads (`replication::Build`,
`Client::replicate_built`; a primary that does not read them reads the
start, and a replica that does not send them reads level 1).  The
primary refuses (`55000`) a replica that reads less than its database's
level — "upgrade the replica to this primary's release" — and keeps what
each said in its slot (the slots file's lines carry the level and the
release once said).  Before it opens the database, a server whose slots
name a replica reading less than its build writes holds its own upgrade
(`UpgradeOptions::held_by`, named in the log, the record and `nucleus
upgrade check`): the replicas are upgraded first — each opens its own
copy at the new build, backed up and raised —, then the primary is
restarted, and finds them reading its level.  A primary's level is
raised at its open only; the replicas reconnecting do not raise a
running one (§M29 U5 raises a cluster's while it runs).

**A cluster's level (§M29 U5).**  Each node says its build in its
heartbeat — its release, the newest level it reads, the highest fence it
heard, and whether it holds the level (`--upgrade hold`) — kept in its
node record (`nc_catalog.nodes`: `release`, `reads_level`,
`cluster_level`).  The cluster record carries the cluster's level and a
fence (CockroachDB's cluster version and its fences).  The driver
finalizes: once every node not gone reads a higher level and none holds,
that level becomes the fence, told in each node's answer; once each says
it heard it, the level is raised, and told once the record raising it is
applied.  A node joining or restarting that reads less than the
cluster's level is refused, and stops with the reason ("run its release,
or a later one" — Kafka's fencing of old binaries); a node down, not
decommissioned, holds finalization back (its build stays as last said).
While the nodes run different releases or a level is being raised, the
cluster is *mixed* (the driver's view, and each node's from its
directory): ranges are not reshaped (split, merged, evened out) — a
range under-replicated is still placed —, a schema change (a commit
writing the catalog) is refused, "waits until the cluster's upgrade is
done" (TiDB's and Cassandra's rule), and a new replica goes to a node at
least as new as the range's others where one fits (Elasticsearch's: a
newer node's copy not sent to an older one).  A server asked to stop
hands its ranges' leaderships to the other voters first (2 s at most;
`KvNode::leave`), so none waits out an election while it is upgraded —
node by node, as CockroachDB drains one.

**The upgrade guide (§M29 U7)** is `docs/upgrading.md`: what an open
by a newer release does, the settings, and the steps for an embedded
database, one server, a primary and its replicas, and a cluster; what
may run together.  The release notes' "Upgrading" part comes from
`compat.py release` (`upgrade_notes`): the level a release raises a
database to and its gates, or none, and what that asks of replicas and
clusters.

**Upgrades tested (§M29 U6).**  Three ways, each with faults:
- *Every release's corpus* (`scripts/corpus.py`): databases a release's
  own binary wrote, every feature used — tables of every kind of value,
  indexes (B-tree, unique, expression, text, HNSW), an enum, a sequence,
  a continuous materialized view, a role, a policy, updates and deletes
  — `embedded/` (through `nucleus sql <dir>`), `user-key/` (under a root
  key the owner gives), `killed/` (a server killed, its last commits in
  the WAL alone) and `cluster/` (three nodes, SQL on the cluster's
  ranges, started again at the ports it was written at); with the
  answers the writing build gave to its questions
  (`scripts/corpus/checks.sql`, kept in the archive, so a later change
  to them leaves older corpora their own).  The release workflow writes
  `nucleus-<v>-corpus.tar.gz` beside the packages; CI writes this
  build's, downloads every release's and opens each with this build,
  every answer compared (PostgreSQL's buildfarm, RocksDB's format
  tests).
- *Builds of other levels one after another through crashes*
  (`crates/storage/tests/store.rs`): ten lives a seed, each a build one
  level up, the same or one down, finalizing or holding, backing up or
  not, crashed torn between and during — a level never lowered, a build
  below it refused naming the newer one and nothing else, the state the
  one after a batch past every one acknowledged (FoundationDB's restart
  tests: the old build's run, then the new build over its files).
- *Rolling upgrades under faults* (`crates/raft/tests/sim.rs`, the
  simulator; CockroachDB's mixed-version runs, TigerBeetle's findings):
  three nodes, clients all the while, each node in turn started on a
  release reading a level more — the level never raised while one runs
  the older build (down or up); rolled back before the end; a new node
  on the new release joining the old cluster; release 1 again after the
  level is raised, refused and stopped; two upgrades in quick succession;
  the history linearizable, the stores whole.  (A mutation raising the
  level by the newest node's build instead of the oldest's is caught.)

**Installing (§M14.17 E1).**  Where `dpkg-deb` / `rpmbuild` are
installed, the musl targets also give `nucleus_<v>_<amd64|arm64|i386>.deb`
and `nucleus-<v>-1.<arch>.rpm`: the static binaries in `/usr/bin`, any
distribution's (`sudo apt install ./….deb`, `sudo dnf install ./….rpm` —
unsigned yet: rpm 6 refuses `rpm -i` without `--nosignature`, dnf takes
a local file with a warning).  The release adds `SHA256SUMS`, the
Homebrew formula `nucleus.rb` and the winget manifests
(`scripts/manifests.sh <dist>`: macOS's archives and Linux's static ones
for brew; the zip's two programs as portable commands for winget —
published to a tap and to `winget-pkgs` by the maintainer), and pushes
the container image `ghcr.io/<owner>/nucleus:<v>` / `:latest`, amd64
and arm64 (`packaging/Dockerfile` on `scripts/image-context.sh`'s
context: the static `nucleus` on distroless's static base — a `/tmp`,
CA certificates, the user 65532 owning `/data`, 33 MB; `ENTRYPOINT
nucleus`, `CMD server /data --listen 0.0.0.0:20035`, so it refuses to
start without `NUCLEUS_PASSWORD` or a claimed database, and `docker run
--rm -it <image> sql :memory:` is a shell).  `scripts/install.sh`
(Linux, macOS; `sh`, `curl` or `wget`, `sha256sum` or `shasum`) and
`scripts/install.ps1` (Windows) take the release's `SHA256SUMS`, pick
the platform's archive — Linux's static one, macOS's native one under
Rosetta too —, check its SHA-256 and put the binaries in
`~/.nucleus/bin` (`%LOCALAPPDATA%\nucleus\bin`, added to the user's
PATH; `install.sh` tells the PATH, edits nothing): `NUCLEUS_VERSION`,
`NUCLEUS_INSTALL` and `NUCLEUS_DOWNLOAD_URL` (a mirror or a directory)
change where from and to.  CI runs them on every push against the
packages it just built (Linux musl, macOS, Windows), installs the
`.deb` and, in a Fedora container, the `.rpm`, and builds and runs the
image: a query in memory, then the server reached from the host.

**d-os:** the archives are built and checked in CI (layout, manifest), but
installing and running them on d-os needs the d-os harness and has not been
done yet.

**Running as a service** (PLAN.md §M14.35; `editions/nucleus/src/service.rs`,
`supervise.rs`, `modules/service`).  `nucleus service install` makes
nucleus the machine's service — systemd on Linux, launchd on macOS, the
Service Control Manager on Windows — run by its own account, started now
and at boot; `uninstall`, `check` (what install would find in its way,
changing nothing; exit 78 if something blocks it) and `status` (exit 0
running, 3 not, 4 not installed) go with it.  The `.deb` and `.rpm` call
it from their scripts (`NUCLEUS_SERVICE=no` skips it,
`NUCLEUS_SERVICE_OPTIONS` adds options, `NUCLEUS_PASSWORD` gives the first
password; a service that cannot be installed is said, and does not fail
the package; a removal keeps the settings and the data, a purge the data).

| | Linux | macOS | Windows |
|---|---|---|---|
| registered | `/etc/systemd/system/<s>.service` (`Type=notify`) | `/Library/LaunchDaemons/org.nucleus.<s>.plist` | the SCM |
| account | system user `nucleus` | hidden `_nucleus` | virtual `NT SERVICE\<s>` |
| home (the database in `data`) | `/var/lib/<s>` | `/usr/local/var/<s>` | `%ProgramData%\nucleus\<s>` |
| settings | `/etc/nucleus/<s>.conf` | `/etc/nucleus/<s>.conf` | `%ProgramData%\nucleus\<s>.conf` |
| log | `journalctl -u <s>` | `<home>/nucleus.log` | `<home>\nucleus.log` |

`<s>` is `nucleus`, or `nucleus-<name>` with `--instance <name>` (its own
port, home and settings).  The options: `--listen` (default
`127.0.0.1:20035`), `--dir` (the home), `--start auto|manual|disabled`
(default auto: at boot, and now unless `--no-start`), `--user` (the
first administrator, default `admin`), `--password-file`.  The database
is claimed at install with the password given or a random one (20
letters and digits, `nucleus init`'s) written to
`<settings dir>/<s>.initial-password`, which only administrators can
read (as Elasticsearch's install makes its `elastic` password); a
database claimed before keeps its users.  What is there already:
- the default port taken: the next free one (not another front end's
  default, 20036–20040), said aloud — Debian's `pg_createcluster` picks
  ports so; a port given and taken: refused, naming whoever holds it and
  the next free port, nothing changed;
- nucleus installed before: an upgrade in place — the service stopped
  cleanly, its definition written again, its settings (the options given
  change them) and data kept, started again;
- a service of that name that is not nucleus's (its files lack
  nucleus's mark): left alone, another `--instance` asked for;
- the home's database held by a running server (its `LOCK`): refused.

The program the service runs is this one, or — run from a user's
directory, which a service's account may not reach — a copy:
`/usr/local/lib/nucleus/nucleus`, or `%ProgramFiles%\nucleus\bin` (left
as it is when it is the same program; on Windows one that runs —
another instance's — moved aside, since Windows does not write over a
running program).  The home is the account's alone (`0750`; on Windows ACLs for the system,
administrators and the virtual account), the settings readable by it,
the first password by administrators.

The server under a service manager: **`nucleus server --config <file>`**
reads `key = value` lines — a server flag's name without `--` (`listen`,
`pg-compat`, `log-file`, …), a value in double quotes if it likes, a
flag alone or `= true`; `data` is the directory; `#` lines are comments;
the command line's flags come after the file's.  **`--service`**: run
by the manager — on Windows under the SCM's dispatcher (running once it
listens, stop and shutdown as `SIGTERM`, stopped told before it exits,
so a clean stop is never taken for a crash); on Linux it tells systemd
`READY=1` once it listens and `STOPPING=1` when it stops (always, when
`NOTIFY_SOCKET` is set: the `sd_notify` datagram written with `std`).
**`--log-file <file>`**: the log there instead of standard error, each
line with its UTC time, moved to `<file>.1` past 64 MiB (Windows and
macOS; journald keeps Linux's).  **Exit code 78** (`EX_CONFIG`) for a
configuration error — a port taken (its holder named where the system
says: `/proc`, `lsof`, `netstat`), not ours to take, or the directory in
use by another server: systemd's `RestartPreventExitStatus=78` and the
SCM's failure actions (for crashes only) do not restart it; launchd
restarts whatever does not exit 0, so under `--service` on macOS such an
error is logged and exits 0.  A crash or a kill is restarted: systemd
`Restart=on-failure` after 5 s, launchd's `KeepAlive` after 5 s, the SCM
after 5, 10 and 30 s (the count reset after a day).  `brew services
start nucleus` runs a user's own server on loopback (the formula's
`service` block); per-user installs (`install.sh`, `install.ps1`,
winget) install no service.  CI installs, queries, kills, upgrades,
doubles (a second instance on the next port), conflicts (a port given
and taken: 78) and removes the service on Linux (from the `.deb`),
macOS and Windows (`scripts/service-test.sh`).

### 6.4 Benchmark baseline

`cargo run --release -p nucleus-kv --example bench` (real files).  First
numbers, 2026-10-17, Apple Silicon laptop, APFS (`F_FULLFSYNC`), 100-byte
values:

| Workload | Rate |
|----------|-----:|
| single-row commits (one fsync each) | 242 /s |
| rows in 500-row commits | 23 184 /s |
| single-row commits, 8 threads (group commit) | 698 /s |
| point reads (one read-only snapshot) | 98 881 /s |
| full scan | 3.6 M rows/s |

Commits are fsync-bound, as they should be on a durable store.  Point reads
are bounded by decoding whole nodes per level (§4.4).

### 6.5 `nucleus mcp` (`modules/mcp`)

`nucleus mcp [<dir>] [nucleus sql's connection options] [--allow-writes]
[--memory] [--allow-erasure] [--max-rows <n>] [--timeout <ms>]` serves the Model Context Protocol on
standard input and output (JSON-RPC 2.0, one message per line; protocol
versions 2025-06-18, 2025-03-26, 2024-11-05), for a local database
directory or a server.  An MCP client — an AI assistant, an IDE — starts
it as a command (`{"command": "nucleus", "args": ["mcp", "/path/to/db"]}`)
and gets the tools: `list_tables` (name, comment, analyzed rows),
`describe_table` (columns with type, nullability, default and comment;
primary key, indexes, foreign keys, referencing tables), `sample_rows`,
`summarize_table` (`SUMMARIZE`), `query` (`$1`… from `params`, bound as literals), `explain` (and
`analyze`), `lint` (`ANALYZE QUERY`), and with `--allow-writes`
`execute`.  With `--memory` (§8.28), independent of `--allow-writes`:
`remember` (store, subject, content; kind, confidence, `expires_in` an
interval, source, `replaces` — a `REMEMBER`, its id and action back),
`recall` (store, subject, query, `k` up to `--max-rows`; read-only, as
the other reads), `forget` (store, id: a `DELETE`, how many back) and
`cite` (store, ids, `as_of`: the memories `AS OF COMMIT as_of` — id, kind,
content, confidence, `valid_from`, `valid_to`, source; read-only) — an
agent keeps memories without being given every write.  With
`--allow-erasure` (`Options::erasure`), on its own: `forget_subject`
(subject: `FORGET SUBJECT`, §8.29, its row back).  A tool not
offered is unknown (`-32602`).  The initialize answer's instructions
tell the model where to start.

Reads cannot write: the edition parses a read tool's SQL with nucleus's
parser and refuses it (`25006`, with a hint pointing at `execute`) unless
every statement is a read (a query, `EXPLAIN`, `SHOW`, `ANALYZE QUERY`),
and the module runs it in `BEGIN READ ONLY` … `ROLLBACK`, after `SET
statement_timeout` (default 5000 ms).  At most `--max-rows` rows (default
100) are returned, `row_count` and `truncated` saying how many there were.
Results are JSON (`structuredContent` and the same as text): booleans and
integers as JSON's, `real` and `double precision` as numbers, a `json`
column's value as the JSON itself (its text instead where a number in it
has more than 15 significant digits and is not a 64-bit integer — what
a JSON reader's `f64` would change), the rest — `numeric` too — as
strings, NULL as null.  A failure is the tool's
(`isError`), its text `ERROR: … (SQLSTATE)` and `HINT: …`; an unknown tool
or method is a JSON-RPC error.  The module is the protocol over a
`Database` trait (SQL text in, answers with column types out); the
edition implements it for `nucleus sql`'s backends.

**Over HTTP** (the module's `http` feature, `nucleus_mcp::http::Mcp`;
§M16.6b, D19): `nucleus server --web` serves the same tools at `/mcp`,
MCP's Streamable HTTP transport, for a client that cannot start
`nucleus mcp` on the database's machine (`{"url":
"https://db.example:20039/mcp", "headers": {"Authorization": "Basic
…"}}`).  A `POST` of JSON-RPC (one message or a batch) is answered as
JSON; one of notifications and responses only is `202`.  Each request
logs in as the web front end's services do (`Basic` or `Bearer`,
`?database=`, the roles, access rules and budgets) and runs the tools in
that session, reads read-only as above.  No MCP session is kept (no
`Mcp-Session-Id`) and no stream opened: `GET` and `DELETE` are `405`.
Refused: an `Origin` that is not the loopback's (`http://localhost:…`,
`127.0.0.1`, `[::1]`) nor named by `--mcp-origin` (`403`, against DNS
rebinding; a request without one is not a browser's and is taken); an
`MCP-Protocol-Version` not spoken (`400`); a body not
`application/json` (`415`) or not JSON (`400`, `-32700`); an `Accept`
without JSON (`406`).  The tools offered: `--mcp-allow-writes`,
`--mcp-memory`, `--mcp-allow-erasure` (as `nucleus mcp`'s flags);
`--max-rows` and `--timeout` keep their defaults.  OAuth's discovery
(resource metadata) is not served.  Checked with the official
TypeScript SDK's Streamable HTTP client.

### 6.6 Ranges (`nucleus-range`, §M18)

The keyspace cut into **ranges** — the unit §F3 replicates and places
(PLAN.md D26).  On one node they are logical: a range is a span of keys
and its descriptor, its keys stay in the one store, and a split or a
merge is a transaction over descriptors that moves nothing.

**Descriptors are keys** (principle 8, DOCS §8.2): `00 26 02 01 <end>`
holds the range ending at `<end>` (`00 26 02 02` the last one) — keyed
by end key, as CockroachDB's meta2 records and Bigtable's METADATA rows,
so the first record after `01 <key>` names the range holding `key`.  A
descriptor holds its id, start and end, a *generation* raised by every
split and merge (TiKV's region epoch), and two flags: its start set by
hand (*sticky*) or a boundary no merge takes away (*forced*).  A new database has one range, `[ , )`, id 1.  Being
keys, the descriptors are copied with a branch (it begins with its
parent's ranges and splits on its own) and by a backup, and replicated.

**`RangeStore`** — one per open branch in a process — holds the ranges
as they are, loaded from their records, and makes the changes: `split
(at, sticky)` (the left keeps its id, the right takes the next one, both
a generation on; at a range's start it does nothing but set sticky) and
`merge(key, force)` (the range holding `key` consumes the next, keeping
its id, a generation past both; a sticky start stays unless forced) —
each one transaction over the records, made in memory once it
committed.  `serve(id, generation, key)` is a range server's check: a
request cut for that range at that generation runs; any other is
refused with the range holding its key now.

**`Ranged`** is a `Kv` over the local one (principle 12): its
transactions route every read and write through the **router** — a
location cache in front of the servers, filled by lookups, corrected by
each refusal (the refused part cut again; CockroachDB's `DistSender`,
TiKV's region cache).  A scan, chunked or not, a `first`, a range's
validation are cut at each range's end and go on in the next, looked up
as it is reached; each part runs within its range's keys alone, as its
server would hold them once ranges live apart (a router that did not go
on loses rows: what the tests see).  The parts run on the store's one
transaction, so commits stay atomic across ranges as the store's are
(§M21 replaces this when ranges live apart).  Parallel scans' workers
read the store's snapshot directly (cutting their work by range is
§M22's).

**The router's cost** (§M18 S5).  A router's location cache is a
*view* of the ranges, kept by each thread for each store (by the store's
id, at most eight): every change of the ranges publishes a new view and
then raises the store's *epoch*.  A request whose thread's view is of the
epoch now is routed in it — the range servers' check of each range's
generation, short-cut on one node: no range changed since the view was
taken — at the cost of one load of a word only splits and merges write.
In the view: the range the transaction routed to last, tried first by
the view's own ends; else a search over the ends kept in one buffer, the
eight bytes past their common prefix as big-endian words searched
branch-free, ends compared whole only between equal words.  A request
whose view is older asks the range's server ([`RangeStore::serve`]), is
refused and cut again if the range changed, and the thread takes the view
afresh.  Nothing shared is written per request but the range's counter: a
stripe of it a thread (eight, on a cache line each, the stripe also
holding whether the range is sampled), and a transaction counts its
reference on one of eight handles on the router, not on the router
itself.  The first router took a lock and a reference count on shared
lines and allocated per request: 8 threads reading one range ran 60 %
slower than the local store.  Measured (`crates/range/tests/cost.rs`,
1M keys of 100 B, in memory, rounds interleaved, medians; percent against
the local `Kv`):

| | one range | 1,000 ranges |
|---|---:|---:|
| point reads, 100 a transaction, 1 thread | +1.6 % | +8.6 % |
| the same, 8 threads | +1.1 % | +12.0 % |
| point reads, one a transaction, 1 thread | −2.7 % | +2.5 % |
| the same, 8 threads | +0.3 % | +2.5 % |
| single-key commits | −1.0 % | +0.4 % |
| full scans | +1.4 % | +8.2 % |

The round-to-round spread is ±3 %.  A thousand ranges of a thousand keys
(116 kB each) is a stress, not a layout: at the default sizes (256 MiB)
that many ranges hold 64 GB or more.  There each read pays a search over
a thousand ends and a counter line of its own (about 18 ns in all,
measured apart), and a scan opens a piece at each range's end.  TPC-H at
scale 1 through `nucleus server --ranges` against the same
build without (`bench/phases.py reads --nucleus-args=--ranges`, five
runs): every query within the noise, the geometric mean 1.004.  Splits
and merges while 8 threads read across 100 ranges: 79 a second cost the
reads 8 %, 733 a second 20 % (each change makes every thread's view
stale once); the background check takes 34 ms a pass over 1,000 ranges,
every 10 s by default.

**Tests.** The ranged KV against the store under random reads, writes,
scans (bounds of every kind, chunked, seeks across ranges) and
`get_many`, ranges split and merged at random between operations —
inside transactions, so their caches go stale; a stale cache refused
and corrected; ranges across a reopen and in a branch.  Every
sqllogictest script also runs through it with **changing ranges**
(`Ranged::with_chaos`): after about a third of the commits a split at a
key the commit wrote, after a tenth a merge — 462 splits, 201 merges and
585 parts refused and cut again over the scripts, every answer the
same.

**Where a range may end** (§M18 S2).  The layer above lays out its keys,
so it says: a `KeyLayout` (KV contract; the SQL layer's is
`nucleus_sql::ranges::layout()`, given with `Ranged::with_layout`) has
`unit_start(txn, key)` — the start of the *unit* holding a key, keys
never cut apart — and `boundaries(txn, start, end)` — where ranges
should end, each forced or not.  SQL's units are a row's long values'
chunks (`01 <table> FFFFFFFF <pk> …`: the primary key read with the
table's key columns from the catalog) and a column segment's columns
(`… FFFFFFFE <segment> …`); a row and an index entry are one key each.
Its boundaries are each table's start and where the tables begin, a
partition's start and end forced.  A split rounds down to a unit's
start; a merge leaves a forced boundary — a descriptor's (a route's: the
ranged store makes a table's route ends forced as `add_engine` makes the
route, one engine a range) or the layout's — even when forced over a
sticky one.  `check()` also finds a range starting inside a unit.

**SQL.**  `ALTER TABLE t SPLIT AT VALUES (v, …), …` makes ranges start at
those primary key values — a prefix of the key may be given, so a split
falls between rows — kept from merges (sticky; CockroachDB's statement);
`UNSPLIT AT VALUES …` gives them back to the merges, `UNSPLIT ALL` every
sticky start inside the table.  Done as the statement runs, not with its
transaction (as a branch is made); a partitioned table's partitions are
split each on its own (`42809`); a database not cut into ranges refuses
(`0A000`).  **`nc_catalog.ranges`** (`range_id`, `start_key`, `end_key`
— `bytea`, the last one's end null —, `generation`, `sticky`, `forced`,
`table_name` — the table its start lies in, `bytes` — about how many it
holds, `load` — the requests a second its server counted at the last
check): empty when the database is not cut into ranges.  The KV contract carries it: `Kv::ranges()`,
`split_range(at)`, `unsplit_range(at)` (the local store: none, refused).

**Sizes** (§M18 S3).  A range's size is estimated, not counted on a
commit (TiKV's approximate sizes, FoundationDB's sampled ones): the KV
contract's `approx_bytes(start, end)` — every version kept, keys and
values as stored — asked of each engine over its part.  The B+tree
counts the leaves over the range from its internal nodes (a level of
more than 1024 nodes thinned evenly, the count scaled back) and reads up
to 64 of them, evenly spread, for their bytes in the range, an
overflowing value's chain counted by the length its cell holds:
"pages × fill", about a hundred pages read, exact over a range of a few
dozen leaves; noisier (within ±25 % in the tests) where a few large
values hold most of the bytes.  An LSM tree adds its runs' blocks over
the range from their indexes in memory and its memtables' entries (the
first 4096 summed, past them its sampled keys standing for the rest).
`RangeStore::balance(sizes)` is one pass of the periodic check: each
range past `split` bytes split once — **tables first**, at the table
start (the layout's boundary) that balances it best, so a large table
comes apart from the small ones beside it; within one table about its
middle by bytes (the store's split points), rounded to a unit — then,
from the first range on, a range below `merge` merged with the next
while the two hold under `merged`, across a table's start too (small
tables share a range) but never across a forced or sticky one.  The
defaults: split past 256 MiB, merge below 64 MiB into under 128 MiB —
the gap between them keeps a merged range from splitting again.  A
replica's pass does nothing (its primary's records rule).

**Load** (§M18 S4).  A range's server counts the requests it serves —
each key read or written, each piece of a scan — in counters striped
over cache lines (threads serving one hot range do not share one), kept
beside the descriptor and counted afresh from each split or merge.  Each
check takes every range's rate (requests a second since the check
before).  A range past `LoadRules::per_second` is *hot*: from then on one
request in four is offered to a reservoir of 128 (Vitter's algorithm R)
— a key, or a scan's span.  Hot at two checks in a row, it is split
where the sample says: the distinct sampled keys weighted by their
requests, a cut allowed only where at most a quarter of the requests
cross it (CockroachDB's test of few requests crossing the new boundary),
cut into up to `parts` parts — `⌈rate / threshold⌉` of them, not halved
round after round — whose heaviest is as light as can be: exact
**chains-on-chains partitioning** (Pınar and Aykanat, JPDC 2004: a binary
search over the bottleneck, each tried by a greedy probe cutting each part
as late as allowed).  Refused, with the reason in the check's result:
one direction (more than 80 % of the offers a new highest or lowest key —
a sequential insert, which a split moves along), requests crossing every
cut (scans of the whole range: each part's load counts every request
that touches it), one key holding nine tenths of the load (a key at less
than that ends in a part of its own, as Spanner isolates a hot row).  A
load split's parts count as hot from the split on, so a part still hot
is split again at the next check, and are kept from merges for
`hold`; ranges merge only when together they serve under half the
threshold.  Defaults (`LoadRules::DEFAULT`): 2,500 requests a second
(CockroachDB's `load_qps_threshold`), 8 parts, held 5 minutes
(its `by_load_merge_delay`); the hold is in memory (a restart lets them
merge).  Measured (`crates/range/tests/load.rs`, 80 % of the reads on a
tenth of 10,000 keys, a test clock, five seeds): at 8× the threshold `k`
parts settle in 5.4 checks against halving's 8.0, at 32× in 11.0 against
13.8, as many ranges in the end.

**The server**: `nucleus server --ranges` cuts its database into ranges
(its branches too) with the SQL layer's layout, and runs the size check
in the background (`Ranged::balance_every`, a thread, a pass over every
branch of the database open in the process): `--range-split <size>`
(default `256MB`; merges below a quarter of it into under half), by load
past `--range-load <requests/s>` (default `2500`, `0` none) every
`--range-check <duration>` (default `10s`).  Without `--ranges` the store
is the local one, unchanged.  A replica keeps its ranges in memory, as
loaded.  On TPC-H SF1's column tables (1.2 GB estimated) a first pass
found four ranges — the catalog and small tables (74 MiB), `orders`,
`lineitem` in two of 484 and 562 MiB — and the next two cut `lineitem`
into six of 129 to 243 MiB within seconds, `orders` and the small tables
left whole.

**Crashes.**  A crash at every I/O operation of a workload of writes,
splits, merges and unsplits (dropped unsynced writes, torn writes):
reopened, the ranges cover the keys and are those some step left, with
that step's data — a split or a merge is one transaction (a mutant
writing a split's two records in two is caught).

**Size tests.**  The B+tree's estimate against the bytes summed entry by
entry (random ranges of trees past 1024 leaves, one value in fifty in
overflow pages), the LSM tree's in its map, its tail, its runs written
by a save and by spills; ranges loaded past the split size split until
each fits, settle (another pass changes nothing), emptied and vacuumed
merge again, every key read through them; a small range left beside one
the two would make too large; the background check under three writers
reading what they wrote; in SQL, a large table cut apart from five small
ones and a middle-sized one, the small ones sharing a range; the server
splitting in the background.  Mutants, all killed: splits blind to
tables, merges past `merged`, overflow chains not counted, the thinned
level not scaled back, the memtable's sampled rest not counted, a run's
blocks counted from its first.

**Load tests.**  Chains-on-chains against brute force (3,000 random
weight sequences with forbidden cuts); a hot range split where its load
is, until no range is hot, `k` parts against halving; a sequential
insert, scans of the whole range and one hot key left whole, each with
its reason; a load split's parts held from merges, then merged once cool
and the hold over; a part still hot split again at the next check; the
rates requests a second; in SQL, reads on 500 of a table's rows cutting
it among them.  Mutants killed: spans counted as points, no direction
test, no hold, the greedy probe cutting early, rates not per second, no
counting, a split's parts not taken as hot.

### 6.7 Raft (`nucleus-raft`, §M19)

Ranges are to be replicated by Raft, a group a range (D27).  The crate
holds the protocol, its storage, membership changes, reads, a
key-value store with client sessions, a linearizability checker and
the simulator it is all tested in; R5 adds the groups of a node's
ranges.

**The protocol** (`nucleus_raft::Raft`) is a pure state machine, as
etcd's raft library is (its documentation; written fresh): fed messages
(`step`), ticks of the caller's clock (`tick`) and commands (`propose`),
it does no I/O and keeps no clock.  What it needs done it hands out as a
`Ready`: the entries and the hard state (term, vote, commit) to
persist, the entries first — `entries[0]` and after replace what is
persisted from its index — the
messages to send once they are, the committed entries to apply; then
`advance`.  So nothing is promised before it is durable: a vote, a
follower's acknowledgment, and a leader's count of its own entry all
wait for the write they rest on.

Raft as the paper has it (Ongaro and Ousterhout, 2014) — terms,
randomized election timeouts (`election_ticks` to twice it), the log
replicated by appends checked at their previous entry, commit once a
majority holds an entry *of the leader's term* (§5.4.2; a new leader
appends a no-op so its predecessors' entries commit) — with the thesis's
additions (Ongaro, 2014):

- **Pre-vote**: a member asks whether it could win at the next term
  before raising its own; one cut off and back does not depose a
  working leader by its raised term.
- **CheckQuorum**: a leader that heard no majority for an election
  timeout steps down; a member that heard its leader within one ignores
  votes (the leader still holds its lease).
- **Leadership transfer** (thesis §3.10; §M23 B1,
  `Raft::transfer_leadership`): the leader gives its lease up at once,
  takes no proposals (refused, naming the target) and no membership
  change, brings the target's log up to date and sends it `TimeoutNow`;
  the target stands at once, past its timer and pre-vote, and its vote
  requests (`TransferVote`) carry the leader's word, so members that
  heard the leader within their lease vote anyway — as long as their log
  is no newer and they promised no one else.  Given up after an election
  timeout, the leader then serving again.  A leader whose lease is
  given up serves no lease read, so two leaders never read at once.
- Appends sent ahead while a follower keeps up (`next` optimistic), one
  probe at a time after a refusal; a refusal names where the logs may
  agree (the last index at most the refused term's — etcd's
  `findConflictByTerm`), a whole term skipped a round trip; a follower
  whose appends are out but untaken for three heartbeats is probed again
  (lost, or slow).  A follower commits only what it is known to share:
  an append's last entry, a heartbeat's commit at most what the leader
  knows it holds.  An append repeated, late or out of order changes
  nothing; one that differs replaces the tail from where it differs,
  never a committed entry.

**Storage** (`nucleus_raft::LogStore`): a node keeps all its groups in
one append-only file of records — `[length u32][crc32c u32][group
u64][tag u8][body]`, a hard state, a run of entries or a snapshot — on
the platform's `FileSystem`.  Each group's `Ready` is saved, and all are
written with one write and one sync a round (TiKV's batch system: the
cost of a sync shared by every group with something to persist) — a
sync only when a group's ready holds entries, a snapshot, or a new term
or vote (etcd's `MustSync`): a commit index alone is written and synced
with the next, since one lost in a crash is learned again and what was
applied is found in the store (§M21 T8).
Recovery reads the records in order and stops at the first that is
short or whose checksum fails (a torn write's zeros make an empty
record, refused by its length), truncating the file there: what follows
was never synced, so never acknowledged.  A round's records are written
entries before hard state, as etcd's WAL saves them: a torn write keeps
a prefix, and a hard state's commit kept over a log that lost what it
commits would apply the entries it was replacing (the simulator found
this in §M20 C3 — seed 1793, after the order had held for every run
before).  Once a segment is past its
limit — or twice the live state last rewritten, if that is more — the
live state of every group is written to a new segment between a
*begin* and an *end* record, synced, and the older segments removed;
recovery starts at the newest segment that is whole, so a rewrite cut
short, or older segments half removed, leave the state as it was.  A
directory the store makes is synced into its parent.

**Snapshots**: the caller persists its state machine's snapshot at an
applied index and hands it to `Raft::compact`, which drops the log up
to it.  A leader whose member needs entries it no longer holds sends
the snapshot instead (one at a time, as a probe).  The member ignores
it if it committed as far, takes it as a commit if its log holds the
snapshot's last entry (the log matching property: then everything
before matches), and otherwise installs it in place of its log —
handed out as `Ready::snapshot`, persisted and installed in the state
machine before anything after it.

**Membership** (`Raft::change_membership`): a group's members are
voters and learners (which take the log and never vote or stand).  The
membership is an entry of the log, in effect as soon as a member holds
it, committed or not (the thesis, §4.1) — so a member whose log is cut
back returns to the membership before it, and a snapshot carries the
membership as of its index.  A change of voters passes through a
*joint* membership (the paper, §6): old and new voters both vote, and an
election or a commit needs a majority of each; once the joint entry
commits, the leader appends the new membership by itself.  One change at
a time: the leader refuses another while the last is not committed (or
is joint).  A node added later starts knowing no membership — it learns
it from its leader's appends or snapshot — and does not stand until it
is a voter.  A leader not among the new voters keeps leading until the
new membership commits, then steps down (§4.2.2); a member removed
stands only while its removal is not yet committed in its log — it may
be the one needed to commit it (a leader that lost its lease before the
new membership committed, the only member holding it).  Replacing a
member: add the new node as a learner, wait until it is caught up
(`Raft::caught_up`), then change the voters.  Caught up is measured in
rounds (the thesis, §4.2.1): a round runs from the leader's last index
when it began until the member holds that index; a member whose last
round took less than an election timeout, and whose round under way is
not yet older, keeps up — under steady writes a member is always a few
entries short of the commit, so holding the commit alone is rarely seen.

**Reads** without a write to the log (the thesis, §6.4).  *ReadIndex*
(`Raft::read_index(ctx)`): the leader notes its commit — or, if it has
not yet committed an entry of its term (it may not know the latest
commit), the commit once it has — and confirms it still leads by a
round of heartbeats sent after the read was asked: heartbeats carry a
round number, answers echo it, and once a majority (of each set, if
joint) answered that round or a later one the read is handed out as a
`ReadState` in `Ready::reads`, to be served when the state machine has
applied its index.  Reads asked between two `ready`s share one round.
A leader that steps down drops the reads not yet confirmed; their
callers ask again elsewhere.  *Lease reads* (`Raft::lease_read`): with
CheckQuorum, a member that heard a leader ignores votes for an election
timeout of its own ticks — counted from when it last heard one, not
reset by a term raised meanwhile, and from its start, since it may have
answered a leader just before a crash.  So once a majority answered a
round, no other leader can be elected for that long; the leader serves
reads at its commit without a round trip while fewer than
`Config::lease_ticks` of its ticks passed since it sent the round — the
election timeout less one tick (the first may come at once), cut by the
ticks' possible drift (`clock_drift_percent`, 10 % by default).  The
ticks must count the time that passed: after a pause, every tick
missed.  A host (`host::Run::due`) ticks once after a pause — a burst
of timers would start elections at once — but first moves every
group's lease clock by the ticks it missed (`MultiNode::lease_ticks`,
`Raft::quiet_ticks`), also when it wakes inside its wait for input,
before the input that waited is served (gh #47: a leader paused
through another's election served a read from what it held) — and
before each input of a batch and each round of calls served
(`host::Run::lease_clock`): a batch of up to 256 frames and calls, a
snapshot installed among them, or a round's log write may outlast the
lease's margin over an election (30 ms of 100), and a read late in it
would be weighed by the ticks of its start.  The leases' clock and the
timers' are kept apart (`host::Clock`: when the next tick is due, and
the time the leases' clocks counted to): moving the leases' clocks
takes no tick from the timers — it once did, and a node busy without a
pause hardly ticked: no heartbeat, its followers standing for election
every second, the driver (run at a tick) never ending a decommission
(gh #51, found on Windows CI by a traced run).

**Many groups on a node** (`nucleus_raft::multi::MultiNode`, multi-raft):
a node holds a member of each of its ranges' groups, and shares what is
costly per group.  A *round* persists the ready of every group touched
since the last with one write and one sync (the `LogStore`), advances
each, and packs the messages one *packet* a destination node — a tick's
heartbeats of a thousand groups between two nodes are one packet
(CockroachDB's coalesced heartbeats, generalized to every message of a
round); every node sends every peer node a packet each tick, empty if
need be, so its peers hear it is alive.  *Quiescence* (CockroachDB's;
TiKV's hibernate regions): a leader whose group is idle
(`Raft::is_idle` — every member holds its whole log, all committed,
applied and persisted, nothing waiting, no membership change under way)
stops ticking it and sends its followers a notice, on which a follower
whose log ends at the leader's commit with an entry of the leader's term
stops too (`Raft::quiesce`: its log is then the leader's, so it may take
that commit).  Any message for the group, a proposal or a read wakes it;
the quiesced followers of a node silent for an election timeout wake and
elect another leader, and a quiesced leader one of whose voters' nodes
falls silent wakes to look (CheckQuorum).  A leader quiesces only while
it hears a majority of its voters' nodes (itself among them): a leader
cut off from what comes in — its packets still out, so the others hear
its node — once led its quiesced groups on, never ticked, while every
call to them failed (gh #41).  A quiesced group's timers stand (a follower keeps
its promise, a leader its CheckQuorum window) but its lease clock is
caught up when it wakes (`Raft::quiet_ticks`), before it serves
anything.  A round looks only at the groups touched since the last, a
tick only at those awake: an idle group costs nothing.  Measured
(`multi_raft_costs`, 3 nodes, 100 commands a second, a simulated second):

| groups | packets | messages | wall time, awake | wall time, quiesced |
|---|---|---|---|---|
| 1 | 1,410–1,560 | 880–1,160 | 3.6 ms | 2.5 ms |
| 10 | 1,410–1,940 | 890–4,640 | 3.1 ms | 1.4 ms |
| 100 | 1,410–1,940 | 880–39,600 | 23.2 ms | 1.8 ms |
| 1,000 | 1,410–1,940 | 880–390,000 | 317 ms | 1.4 ms |

Packets stay at one a destination a round whatever the groups (without
packing, they would be the messages); quiesced, 1,000 groups cost what
one does.

**A key-value store** (`nucleus_raft::kv`): puts, compare-and-swaps
(from a value or from nothing, to a value or to nothing — each
returning what the key held), deletes (returning what was removed) and
reads through the log, on byte keys and values, each a client's
numbered command.  Client sessions (the thesis, §6.3): the
state machine keeps each client's last command number and its result;
a command committed again — its answer lost, the client retrying
elsewhere — is answered with the first's result and not applied again,
and an older one is ignored, so each takes effect at most once, between
its call and its answer.

**Ranges as groups** (`nucleus_raft::range`): each range of keys is one
group's state machine — a §M18 `Descriptor` (its keys `[start, end)`,
its id the group's, a *generation* raised by every split and merge) —
and it splits and merges by commands of its own log.  A client's command for a key the
range no longer holds (it split or merged since the client looked) is
refused (*moved*), not applied, and the client asks again where the
routing now says; a range frozen for a merge refuses everything.  So a
key's history runs unbroken across splits and merges.

*On the storage engine* (§M19 R6): a node's ranges share its one store
(a `nucleus_kv::Database`, the simulator's on each node's simulated
disk beside its Raft log), as §M18's ranges do: a range's keys are the
store's keys in its span, and beside them, by range id, what its log
made of it (CockroachDB's range-ID-local keys, `00 27 <id>`): the last
entry applied, the descriptor and whether frozen, each client's session,
the members it started with, and — once removed here — a tombstone.  An
entry applies in one transaction with what it writes, so a crash
leaves a range at an entry's edge and a node restarted goes on from
there.  The commit is **not synced** (gh #35; CockroachDB applies to
Pebble so): the entries are durable in the Raft log, and a crash that
loses applied batches leaves the store's applied index behind — the
node applies them again from the log, or, below a snapshot the log
holds, installs that first.  A batch that splits, freezes or merges a
range is synced at once: the groups started or ended are persisted in
the log's store, and a merge reads the right range as its freeze left
it (a restart applies the groups one by one, the left one's merge maybe
before the right one's freeze).  A round of consensus syncs once a side
instead of twice (on one Mac: a put 0.82–0.89 → 0.46–0.47 ms).  The Raft log and the store are two
files; wherever they change together the store goes first — a split
writes the new range there before its group starts, a member removed
goes from the store before its log's tombstone — and a node starting
reconciles them: a range the store removed is removed from the log, a
snapshot the log persisted and the store has not is installed, a range
the store holds and the log does not is started, and entries committed
past what the store applied are applied.  A snapshot is the range read
from the store in one transaction (its keys, sessions and applied
index together); installed, it replaces in one transaction what the
member held and the keys of its span.

- *Split* (`Admin::Split`): the range keeps `[start, at)`; the new
  range's descriptor, members and a copy of the sessions are written in
  the same transaction, its keys left where they are.  A split applied
  late on a node that removed the right-hand range already (merged
  away) deletes the right-hand keys: they are no range's here (the merge
  to come brings them back) — as CockroachDB's split trigger clears the
  right-hand data of a replica destroyed before it.  Every member
  applies the split at the same index, so each starts the new group
  from the same state, as a snapshot at a fixed first index (10, term
  5) with the same members — CockroachDB's split trigger and initial
  log index.  Every range starts so, the first ones too, so a member
  added later always starts from a snapshot of the range as it is,
  never by replaying the range's past.
- *Merge*, with the keys in place (CockroachDB's, §M19 R6b): the two
  ranges' members on the same nodes, the right-hand range is frozen by a
  command of its own log (`Admin::Freeze`; it answers nothing more);
  once every member of it applied the freeze (CockroachDB's wait for
  application), the left one proposes `Admin::Merge`, naming the frozen
  descriptor and carrying no data: on each node the right-hand member's
  keys stay where they are, the left's now, its sessions join the
  left's (each client's later command kept), and it is removed for good
  — a tombstone in the store and in the node's log store, so a late
  message never brings it back.  A node's right-hand member is so kept
  until its left one applied the merge: the routing's garbage
  collection spares it while a member of the range it merged into is
  behind the merge here (CockroachDB's replica GC does so), and a
  snapshot replaces a member of a range merged away only where the two
  share keys.  A left-hand member that found its right-hand one not
  frozen as the merge names it would be a bug — the store refuses, the
  simulator panics; 5,000 seeds never did.
- Each admin command names the generation it expects: a copy committed
  twice, or late, takes no effect.

*A node's ranges never share a key*, as no store shared by them may —
checked after every event; and the store itself is checked after every
restart and at the end of every run: each range it holds is a member's
of the node as that member has it, no key lies outside its ranges, and
the members of a range that applied as far hold the same keys and
sessions.  The danger is a snapshot: a range's
snapshot may meet, on a node, another range's member over keys it holds
or *will* hold once its log catches up — taking keys in by a merge, or
splitting off a range that will.  `range::overlap` decides from the
routing's history of splits and merges — on both sides, for the
snapshot too may be older than a merge its range's log will apply: a
member of a range merged away goes (CockroachDB's replica GC queue; the
merge carried its state); a member of a live range makes the snapshot
refused until the two agree.  Neither containment nor generations alone
tell the cases apart (a range that took a neighbour in and split again
holds part of its keys only): the simulator found each simpler rule
wrong in turn.  A leader whose
member needs a snapshot first takes a fresh one (`Raft::needs_snapshot`)
and sends only that (`Config::fresh_snapshots`, `Raft::send_snapshots`)
— CockroachDB sends snapshots made at the moment; an old one may name
keys that moved since and be refused for ever, or predate a merge its
member could not then apply (its right-hand member long gone).  "Fresh"
means of the range as it is: the last snapshot made is sent again while
the range neither split nor merged since (its generation the same;
`Node::send_snapshots`) — taken anew for each, two members behind took
turns, each snapshot compacting the log past what the other had just
installed: hundreds a second, neither caught up, a decommission
waiting on them never ended (gh #51; a host's `Status::snapshots`
counts them, `Status::installs` those installed).  Nor does a leader's
own compaction pass a member heard from lately that still catches up by
entries (`Raft::catching_up_from`), while the log is under four times
its due: on a slow machine each compaction during the catch-up cost the
two another snapshot (as CockroachDB's log truncation spares followers
recently active, within a size).  The
members a snapshot replaces go when it is installed, in the same
transaction of the store — not when it arrives: a member whose log
holds what the snapshot carries already ignores it.  A node restarted applies
again at once what its persisted commit covers, as a durable store
would hold it, so its ranges never go back before a split or merge.

A new range has a leader at once: the node leading the range it split
from stands for it on applying the split (`Raft::campaign_now`,
CockroachDB's way), and a member that never answered a leader of the
range promised no lease, so it votes at once (`Raft::promised_none`);
a member removed by a merge tells the clients waiting on it that the
range is not here, and they ask again where the routing says.  Measured
(`range_change_costs`, 3 nodes, a calm network, five clients on 8 keys
at 200 operations a second, 20 simulated seconds):

| changes a second | split | merge | commands moved | p50 | p99 | max |
|---|---|---|---|---|---|---|
| 0 | — | — | 0 | 2.0 ms | 3.5 ms | 18.3 ms |
| 1 | 6 ms | 34 ms | 8 | 2.0 ms | 3.7 ms | 41.4 ms |
| 4 | 8 ms | 34 ms | 71 | 2.1 ms | 27.3 ms | 67.4 ms |

A split is a commit and an election; a merge two commits (the freeze,
then the merge) and the wait for every member to apply the freeze,
during which the right-hand range's keys wait — the tail (a merge
carrying the frozen state took 27 ms, the slowest operation 38 ms).  First, without the eager election, the promise forgone and the
removed member's answer, a split took 28 ms, a merge 132 ms, and the
slowest operation 785 ms.

**A node** (`nucleus_raft::node::Node`, §M20 C1) is all of this for
one node — its groups (a `MultiNode`), their ranges and the store they
share — driven from outside by whoever owns the clock and the network:
`tick`; `admit` then `step` for a packet (a member made for a group it
does not hold, a snapshot let in only where it fits the node's other
ranges, as the routing's history says); `persist` and `take` for a
round (one sync; the packets are the caller's to send, the snapshots
installed, the committed entries queued); `apply` (at once, or later:
a state machine may lag its log); `send_snapshots`; and a client's
read by `ask_read` with ReadIndex or `lease_read`.  What it has to tell
comes out as events — a client answered or sent elsewhere, a member
removed — and an error is a fault of its disk: it stops, and `open`
reconciles its log and store when it starts again.  It knows nothing of
the simulator, the network or the time: the simulator drives it, and
the server is to run the same code.  Moved out of the simulator without
changing a run: 1,000 seeds gave the same counts to the last command,
election and crash before and after (which found one slip — a lease
read through the member as it is, not woken: a quiesced group's lease
clock is behind until it wakes, so a lease run out looks held; 1,000
seeds of the history checker did not see it.  `Raft::lease_read` now
takes the member mutably, so a `MultiNode`'s is reached only through
`raft_mut`, which wakes it).

**The system range and the driver** (`nucleus_raft::driver`, §M20 C2,
D28).  Group 1 holds the span `00 28`–`01` — clients' keys start at
`01` — and in it the cluster's records: the cluster (its id, the next
range id), each node (address, locality, state: active,
decommissioning, gone), the history of splits and merges, each range's
descriptor, and the change under way.  They are written through its log
like any range's keys.  The **driver** is a state machine on that
range's leader: it starts once an entry of the leader's term has
committed and the node applied everything — before that, a new
leader's commit index may be behind the cluster's — and stops when the
node no longer leads.  It writes one `Op::Batch` at a time, each
applied before the next, each holding the state it changes whole.

Every node sends it a **heartbeat**: that it is alive, the ranges it
leads (term, descriptor, membership, whether frozen), which of its
members are frozen, and how much of the split-and-merge history it
holds.  The answer carries the history it lacks.  A node's routing —
what it asks before a snapshot may replace a member — is that cached
history, a prefix of the driver's: a stale one only refuses more.  A
node unknown is registered on its first heartbeat under the random
64-bit id it chose (as FoundationDB's processes do: no allocation
round); one of another cluster, or whose id another address holds, is
refused.  A node unheard turns suspect, then dead.

**Splits and merges** are the driver's: it writes the intent first (a
split's new range id taken with it), sends the admin command to the
range's leader and again after a while, sees it applied in the
leader's report (the generation past), then writes the history, the
descriptors and the intent's removal at once.  A merge first freezes the
right-hand range and waits until every voter reports its member frozen.
A driver elected mid-change finds the intent and carries it on.  Data
never waits for the driver: ranges elect, serve and lease without it.

**Placement** (§M20 C3).  A **rule** covers a span of keys: how many
voters its ranges have, and the locality tiers their nodes must stand
in (`region=eu`); a new cluster starts with one rule for every key, and
a rule set over part of another cuts it back.  From each range's latest
report the driver decides, one step at a time, what the range needs —
TiKV's PD has the same split, decisions in the driver, operators carried
out by the ranges' leaders:

- a voter on a node dead, leaving or outside the rule, or too few
  voters: a learner added on the best node — fitting the rule, live, the
  most diverse from the voters kept (the fewest locality tiers shared,
  outermost first), then the one holding fewest replicas, as
  CockroachDB's allocator ranks them;
- the learner caught up: swapped in for that voter (a joint
  membership), or added;
- too many voters: the most crowded, then the most loaded, removed;
- placed by count, but crowded — a node outside the range would share
  fewer locality tiers with the others than the most crowded voter
  does: a learner added there, then swapped in for that voter
  (CockroachDB's allocator rebalances for diversity so).  Each swap
  lowers what the voters share, so swaps end.

**Balance** (§M23 B2).  Once every range is placed by its rule and no
change is under way, the driver evens the nodes' replica counts out: a
range's most loaded voter whose count is *uneven* with the best target's
— two more or more, and 5 % of its own (CockroachDB's band around the
mean; by one, a move only swaps them) — gets a learner on that target,
then swapped in for the most loaded voter, never making the range less
spread.  One move at a time; a node that joins gets its share.
Leaderships are evened the same way by the ranges' reports: a range
led by a node uneven with one of its other voters (live, where the rule
wants it) is handed to it (`Control::Lead`, carried out by the leader's
transfer) — up to 8 at a driver's turn, each counted as done until the
reports show it or a while passes.  The system range's leadership stays:
its leader runs the driver.  Nothing is evened while the driver has its
own changes to make.

**Sizes and loads** (§M23 B3, `node::Shape`).  Every 20 heartbeats
(10 s in a server) a range's leader measures it: its bytes, from the
store's estimate over its keys and their versions, and its requests a
second — each command applied and read served counted, and while it
runs hot a sample of their keys kept (§M18 S4's `nucleus_range::Load`,
the same sampler and cut choice: CockroachDB's load-based splitting).
Past 256 MiB it reports a key about its middle by bytes; hot (past
2,500 requests a second, two measures in a row) the cut the sample
chose; the driver, when it has nothing else to do, splits the range
there.  Two neighbours on the same voters, each under 64 MiB and under
half that load together, are merged back — unless the right one's
start was a split *asked for* (`Request::Split`: recorded kept, the
`00 28 08` records) or a part of a split for load is still held (5
minutes); the gap between the thresholds keeps a range from splitting
and merging back and forth.  (Ranges on different voters are not
merged: moving one's replicas to the other's first is a later step.)

**Slow nodes** (§M23 B4: gray failure).  A node times its rounds' write
and sync (`Node::note_sync`; the host around each `persist`) and judges
itself at each heartbeat: three windows in a row averaging past
`slow_sync` (100 ms in a server) make it *slow*, ten at half of it or
less (or with nothing to sync) well again — quick to suspect, slow to
trust again, as TiKV's slow score.  It says so in its heartbeat.  The
driver then hands every leadership it holds to the least-led voter
that is not slow, before any evening out — the system range's too, the
driver moving with it — and places a new replica there only where no
other node may (a replica on a slow node rather than none), never to
even counts out or spread a range.  A slow follower costs a majority
quorum nothing; a slow leader slows every write of its ranges.  (A node
a quorum needs whose syncs take longer than an election timeout elects
no one, in any Raft: the election timeout must stay well past a sync
and a round trip, as etcd's tuning guide asks.)  So the timeout adapts:
every node measures, in its own ticks, the longest gap each peer's
packets came with lately (a node pings its peers every tick; a sync
holds its loop, and its pings, for as long as it takes), and waits on a
node twice that — at most 30 election timeouts, the gap halving every
50 it is not seen again (`MultiNode::patience`).  A follower stands
only after its leader's node's patience (on top of its random timeout,
so members waiting on the same node still spread), votes for no one
for so long after hearing it, and a leader checks its quorum only
every slowest-voter's patience (`Raft::set_patience`).  On a fast disk
nothing changes (gaps of a tick or two); on a disk whose syncs stall a
second — as a CI runner's under Windows did, five nodes on one disk —
the elections that followed every stall of a leader's node stop once
the first stalls were seen.  A pause of its own ticks a node once, so
a peer heard late because this node stalled is not judged slow.  The
same as the φ accrual failure detector (Hayashibara et al., 2004),
which judges a node by the gaps it was heard with; holding a vote back
longer only makes a lease safer.

Each step is sent to the range's leader as a membership change *from*
the members it was decided on: stale, it is ignored.  A step is not
recorded — the range's own membership is the state, so a new driver
picks up from the reports.  A node unheard is suspect, never a place for
a replica, and dead only after `dead_after` (5 minutes in a server,
`--node-dead-after`).
Silence is measured by every node too — ticks since it last had a packet
from each node it hears from — and sent in its heartbeats: a driver just
elected takes the least silence the nodes it hears measured (a node any
of them heard lately is not dead), so drivers following each other
quickly still find a dead node dead.  A learner no longer needed is kept while a voter
may yet be found dead.  **Decommissioning** a node moves every replica
off it; once no range reports it, it is recorded gone, and its
heartbeats are refused — answered *gone*: the node then lets every
member it still holds go (one removed while it lagged, say) and takes no
more messages — to the cluster, the same as a node stopped for good, as
no range holds it and none will.  A node that knows no driver asks the
nodes it joined by, then those its directory names, in turn (the first
node joined by none, and the driver may have moved off it).  Splits need a range's members steady; merges,
the two ranges on the same voters — the keys merge in place.  A merge
whose member's node dies, or leaves, before every member froze is
**given up**: an `Unfreeze` thaws the right range and moves its
generation on, so a freeze still on its way finds nothing to freeze
(CockroachDB aborts a merge so).

**Collecting removed members.**  A member removed while its node was
away, or lagging, never learns it: it stays — and, still a voter as it
knows, stands for election over and over (without pre-vote it deposes
the range's leaders).  A node tells the driver of its *orphans* —
members that heard no leader for two election timeouts — each with the
log index it knows its members as of.  The driver has one dropped when
the range's leader reported lately, as of that index or later, that the
node is no member, nothing changing (TiKV's PD has a store's stale peers
removed so; CockroachDB has a replica GC queue).  The node drops it only
if it still hears no leader and learned no newer members meanwhile: a
follower that hears a leader is that leader's, which keeps what it
acknowledged — a follower losing it would never be sent it again.
Dropped is **forgotten**, not refused: the log store records the group
forgotten — first, durably; then its keys go (a crash between finishes
it) — keeping its term and vote, so a member made again later starts
from them; and until a snapshot gives it the range again it votes for
no one (its log is gone: members lagging in an old membership still
count it a voter, and it would vote as if it never held what it helped
commit).  A node the cluster started with never makes a forgotten
range again from its initial ones.

**On the wire** (`nucleus_raft::wire`, §M20 C4).  What nodes send each
other is a `Frame`: a round's packet of Raft messages, or a control
message — `[tag u8][from u64][to u64][stamp u64][body]`, fixed-width
and little-endian as the log store writes, refused unless it decodes
whole; the stamp is the sender's hybrid clock (below).
The simulator sends every frame through its bytes.  The driver's answers
carry a **directory** when the node's is out of date: every node's
address, locality and state, every range's descriptor, voters and leader, with a
version (the driver's term, then a count of changes) — what a server
routes by.  A node that is not the driver answers a heartbeat with the
leader it knows of the system range, and its address.

**A node in a server** (`nucleus_raft::host`, `nucleus_server::kvnode`,
§M20 C4b).  A `Host` drives a `Node` on a thread of its own as the
simulator does: ticks of a real clock (10 ms), frames and calls in —
every one waiting taken (up to 256) before one round for all, so
calls at once share a sync (group commit, §M21 T8) — what the round
came to told at once (an answer, a timestamp), its heartbeat to the
driver (every 50 ticks), the driver's turn.
Frames go to other nodes over `ncp` (version 16): a superuser's login,
as §M17.5's members have, then `T` messages, one frame each, never
answered — a thread and a connection a peer, a second for frames of
256 KiB or more (snapshots) so they do not hold back heartbeats; frames
for a peer that is down are dropped (Raft sends again).  The node's
files are under `<dir>/cluster-node`: its id, its Raft log, its ranges'
store, and `peers` — the other nodes' addresses as its directory last
named them, asked besides `--join`'s when it knows no driver (after a
restart its directory is gone, and the nodes it joined by may be too;
CockroachDB keeps its gossip's addresses so).  The addresses are kept
in its ranges' store too (unsynced, a hint), read when it opens: a node
restarted learns a range's leader from its votes, and with these it
knows at once where that leader is; without them it knew only when the
driver answered — seconds, while every call it was asked waited (gh
#51).  `nucleus cluster init <dir> --address host:port` makes a new
cluster's first node (the system range and one range of every key from
`01`, 3 voters wanted); `nucleus server <dir> --join host:port
--locality region=…,zone=…` makes a node that joins — it asks the
address it was given, which answers with where the driver is.
`--advertise` is the address others reach it at (default `--listen`);
`--node-dead-after <s>` how long a node is unheard before its replicas
are replaced (default 300; give every node the same — any may run the
driver).

**The replicated key-value store.**  `M` (version 16): get, put,
delete, compare-and-set on a key from `01` (below are the cluster's
own), and a transaction's command (§M21: its bytes as the cluster
encodes them; answered *moved* when its span is no longer one range's);
a superuser for now.  Any server takes a call: it runs it if it
leads the key's range, else forwards it to the leader it knows or a
voter from the directory (at most 3 hops), asking again while no leader
is known; the answer is the value, *unknown* (no answer in time, or the
member removed under it: it may have taken effect — never run twice by
the server), or *unavailable* (not taken effect).  A call that may run
twice — a read, a refresh, an intent resolved, a write looked for, a
record pushed, a transaction's every command but a one-phase commit
(`kv::Op::repeatable`) — forwarded to a node that falls silent while it
waits (its node no longer hears it for 250 ms), or that its node no
longer takes for the key's leader, is given up and asked again where
the routing then says; a host's lane holding such a call answers it
*unknown* at once when its range's Raft group here stops leading (gh
#41: a paused or deposed leader held every such call until it woke or
5 s passed, though another was elected in 200 ms).  Any other call
whose group here applied past the index its command was proposed at,
unanswered, is settled then (`host::Run::settle`, gh #51): the client's
session in the range says whether it was taken in — by a snapshot — and
what it returned; else the entry at its index is another's, the command
was not applied and never will be, and it is asked again where the
range is led now, not answered *unknown* at its deadline (a replica or
leadership moved off a node made `cluster kv put` fail so on Windows
CI).  A node not heard for
250 ms is not sent to at all, and routing by the directory passes it
over for a voter of the range heard, in turn, which serves the call or
names the leader it follows (CockroachDB's DistSender tries a range's
next replica so): the directory names a range's leader as the driver
last heard it, seconds late after a node is killed or paused.  A call
forwarded its 3 hops and led elsewhere still is given back *unavailable*
at once, for the first node to route again (held, its caller waited up
to 10 s).  A forward's handshake waits at most 1 s
(`Config::hello_timeout`): a paused node takes the connection, and held
it for its pause.  The answers after it wait the read timeout, set
again on the very handle the reads use (`SharedTcp`): a timeout set on
a socket's clone is the clone's alone on Windows, where every forward
longer than 1 s failed — its caller told *unknown* while the node it
went to still ran it (gh #51; with TLS, whose layer holds the socket,
the handshake waits as long as any answer there).  A ping
(`M` op 7) is answered by the node itself.  A host runs calls on
16 client ids of its own, one command out on each — a range keeps one
result a client to answer a command sent again — so a range keeps hosts
× 16 sessions.  `nucleus cluster kv get|put|delete|cas …` calls it.

**Seeing and managing the nodes** (§M20 C4c), as the server asked knows
them — its node's directory, not asked of the driver:
- **`nc_catalog.nodes`**: `node_id`, `address`, `locality`, `state`
  (`active`, `decommissioning`, `gone`), `self`, `driver` (runs the
  driver, as last heard), `voters` (the ranges it is a voter of),
  `leaders` (those it leads), `silent_ms` (since this node last had a
  packet from it; null: never — nodes that share no range need not
  talk), `release` (its build's, as it said; null: not yet),
  `reads_level` (the newest level its build reads), `cluster_level` (the
  cluster's, as this node was told; null: not yet) — §M29 U5.
- **`nc_catalog.cluster_ranges`**: `range_id`, `start_key`, `end_key`
  (null: the last), `voters` (ids, comma-separated), `leader` (the node
  that last reported it), `role` (this node's member: `leader`,
  `follower`, …; null: none).  (`nc_catalog.ranges` is a database's own
  ranges, §6.6.)
- **`nc_decommission(node)`** (a superuser): asked of the server whose
  node runs the driver — elsewhere refused, naming it; a node not in the
  cluster, or gone, refused.  It is answered once the node's record is
  written in the system range (`Host::ask`: the driver counts the writes
  it queued and those applied); the driver moving first, it is refused
  as elsewhere — answered at once, a decommission was lost when the
  driver moved before writing it, the next driver holding the node
  active.  **`nucleus cluster nodes`** prints the
  first (with each node's release, §M29); **`nucleus cluster decommission <node> [--wait]`** finds the
  driver's server through the one it connects to and asks it there
  (again, if the driver moved), and with `--wait` follows the node's
  voters down to gone.  The leaving node may be the driver's own: the
  system range moves off it, and the driver with it.

**Timestamps for transactions** (`nucleus_raft::time`, §M21 T1, D29).
A cluster takes them from one of two sources, chosen at `nucleus cluster
init … --timestamps oracle|hlc[:ms]` and kept in its record:
- **The oracle** (the default; TiDB's PD keeps one so): the driver hands
  them out — `Control::Time` asks for a count, `Control::Timestamps`
  answers with the first (a request unanswered for 200 ms is asked
  next of the driver heard of since, if another, else of the system
  range's leader, else of every other node heard lately in turn — the
  one taken for silent among them, as it may be a driver slow to
  start —, which says
  where the driver is, gh #41: a node whose driver's node was cut off
  from what comes in once asked only it, for the call's 5 s).
  It never hands one out at or above a
  **ceiling** the system range holds (`00 28 07`), raised 3 s of
  timestamps ahead, half a window early, and only once it is asked (an
  idle cluster writes none); a new driver starts at the ceiling it
  loads, so each timestamp is unique and above every one handed out
  before, by any driver.  And it answers only when no later driver can
  have answered anyone: while its node holds the system range's lease,
  or else to requests that came before a round of heartbeats a majority
  answered (ReadIndex's argument).  A request a host's caller makes is
  sent again every 200 ms until answered.  Nothing is assumed of clocks.
- **Hybrid logical clocks** (Kulkarni et al., 2014; as CockroachDB and
  YugabyteDB): every node keeps one, stamps every frame it sends and
  moves past every stamp it takes, so a timestamp is above every one it
  could have seen, and gives its own timestamps at once.  A frame
  stamped further ahead of the receiver's wall clock than the cluster's
  bound (500 ms by default) is refused (`clock_refused` in the host's
  status): a node whose clock runs ahead is cut off — its frames, and
  so its timestamps, reach no one, and the others elect without it.
  For clusters across regions: no round trip to the driver.

Both are a **hybrid timestamp**: microseconds since the Unix epoch in
the high 52 bits, a counter in the low 12 — the two kinds compare, and
say roughly when they were taken (until 2112).  `Host::timestamps(n)`
asks either.  The simulator asks through every node under its faults,
from either source as the seed says (the oracle's seeds with wall clocks
anywhere within 10 s), and checks that with the oracle no timestamp is
handed out twice and a request asked after another was answered gets
higher ones — real time's order through driver failovers, partitions
and crashes — and with hybrid clocks that it gets none more than the
bound below it.

**Versions, intents and records** (`nucleus_raft::mvcc`, §M21 T2a).
A range's plain keys hold one value each; a transaction's keys are kept
apart, under `00 25`: for key `k`, `00 25 · esc(k) · 00 01` then `00`
for its **intent** (a provisional value naming its transaction, its
timestamp and its record's key), `01 · !ts` for each **version** (the
value as of a commit, newest first, a deletion as none), and `02 · txn`
for a transaction's **record** beside its first key (pending, committed
or aborted; its timestamp; its last heartbeat).  `esc` writes `00` as
`00 ff`, so the layout keeps the keys' order and a range's entries are
one span — splits, merges and snapshots carry them as they carry plain
keys.  `Op::Txn` commands go through a range's log: write an intent
(refused while another transaction's is there, or when a version at or
above its timestamp exists), read at a timestamp (a transaction sees
its own intent; another's at or below the timestamp is in the way),
resolve an intent (a version at the commit's timestamp, or nothing),
and begin, heartbeat, end or read a record — an ended record never
changes.  Their results travel as bytes in the command's answer.  A
scan reads its span's entries in one pass, in order (issue #39): each
key's intent first, then its versions newest first, decided as a read
of the key alone would be, the rest of its entries passed over.  Read
key by key — a scan of the store for the next key, a lookup for the
intent, another for the version — a row cost ~4 µs on a range,
3.5 times what it costs now.

Each key also keeps a **read mark** (`03`): the highest timestamp it
was read at and by which transaction; a range keeps a **scan floor** in
its state for its scans (gaps included).  A write by another
transaction at or below a mark is pushed just above it; a
transaction's own read does not push its own write.  Marks go through
the log with the reads, so a new leader has them; a split gives the
right range the left's floor, a merge keeps the higher.  Further
commands: read several keys of one range at once (each as a read of it
alone, §M22 Q3), scan several spans of one range at once (each as a scan
of it alone), scan a span (rows, and where to go on), refresh reads from
one timestamp to another (no version and no other's intent between:
then marked there), one-phase commit (every write a version at once,
refused when it would have to move), and a record's push (below).

**Transactions across ranges** (`nucleus_raft::txn`, §M21 T3–T6).  A
coordinator — `async` over a transport, polled step by step by the
simulator, run to its end on a host — reads at the timestamp it took
when it began and keeps its writes until it commits (its own reads see
them).  Commit: no writes, nothing to do; writes on one range, one
command; on several, a **parallel commit**: the record *staged* beside
the first write's key — its timestamp and the keys it writes — and an
intent on each key, all sent at once.  Once every intent is there at
or below the staged timestamp the transaction is committed and
answered; the record is marked committed and the intents resolved
after.  A staging record met by an older transaction, or silent, is
recovered: each listed key queried — all intents there, committed;
one missing, that key marked so it never can be written below the
timestamp, and aborted.  An intent's write asked again (a call given
up and asked elsewhere, or a round's come late) leaves the intent where
it stands — same value, at or above the write's timestamp — so an
intent counted at the staged timestamp stays there after the answer;
the record marked after the answer is resolved as it then stands
(gh #47: an intent moved above a read by its write's late twin made a
recovery abort a transaction already answered committed).  A write pushed above the transaction's
timestamp, or a version within its read's uncertainty interval (hybrid
clocks: `ts + max_offset`), moves the transaction there: every read is
refreshed — unchanged up to the new timestamp, and marked there — or
it aborts to be retried.  A key is read once a transaction: read again
(a statement's catalog keys, read by every statement), its value comes
from the transaction's own record of what it read — unchanged, as no
write goes in below a read mark and a move refreshes the key first —
and the keys read are refreshed all at once, one round, the spans
scanned after them.  Conflicts on an intent are settled by age,
wound-wait (a staging record is recovered rather than aborted): the
older transaction (by the timestamp its first attempt
began at, kept through retries) aborts the younger's pending record,
the younger waits — waits are always on an older one, so they form no
cycle; a record silent for 2 s is aborted by whoever meets it.  A wait
does not always run that long (gh #41): a younger waiter on a staging
record looks, after 16 ms, whether every write is there — the same
query as a recovery's, but preventing nothing — and if so the
transaction committed already and is marked so; and a cluster's
transaction id carries its coordinator's node in its high half, so a
waiter asks that node (a ping, answered by the node itself, its answer
kept 100 ms): not answering within 200 ms — killed, paused, cut off —
its record is aborted (pending) or recovered (staging) at once.  A
coordinator alive but taken for gone only retries.  An
intent of a transaction committed through the same node, its marking
and resolving still running (a client's next transaction on the keys
of its last), is waited for there — woken when that finish ends, at
most 1 s — not pushed and polled (gh #36); the waiter resolves
nothing itself: an intent resolved before its record says committed
would read, to another recovering the record, as a write never made.
An intent of another node's transaction (gh #36, CockroachDB's wait
queue): its record is first looked at on its range's leader, off the
log (`RecordOp::Watch`: one message, no round of consensus) — ended
already, its finish not yet done, the intent is resolved without a
push; else pushed, and a waiter's wait is a *watch* there: the leader
holds the answer until the record's status changes (each applied round
of its range looks) or the wait is up, instead of a sleep.  A record's
ended status is final, so a look at any applied copy is safe.  A
committed transaction's timestamp is passed by the source before its
answer (the oracle asked until past it; with hybrid clocks the
coordinator's own clock waits past it — a write pushed above a new
lease's floor commits ahead of the clocks, and a later reader, its
clock within the bound of this one, must find it within its
uncertainty: CockroachDB's commit wait for future timestamps).  The
source unreachable then, its answer is *unknown* (`40003`), never
*not committed*: the transaction committed, and a client told so would
run it again (the Jepsen test's lists on CI's runners, gh #41).

With hybrid clocks a transaction's reads — reads, scans, refreshes —
take no round of consensus (gh #37, CockroachDB's timestamp cache on a
lease): the range's leader holding its Raft lease, having applied its
whole log (nothing in flight a read could miss) and the read's
timestamp not past its wall clock, answers from its store at once and
keeps the read's mark in memory (each key's, at most 65 536 of them,
folded into one mark past that; a range's scans' as one).  A write it
is to propose is pushed above those marks first — an intent's
timestamp raised; a one-phase commit carries the floor in the command
(`above`), so its apply answers *pushed*, one answer for every copy of
the command.  A mark in memory is lost with the node or the lease, so
a lease taken (a new term, a split or merge — a new generation) starts
with a floor above any read another node's lease could have served:
its wall clock plus the clocks' bound plus 1 ms (reads above their
server's wall go by the log for this).  A write the node cannot push —
restarted, its clocks' bound not yet told by the driver — is refused,
to be sent again; a write whose keys its range does not (yet) hold — a
merge's or split's entry ahead of it in the log — is pushed above every
floor on the node.  Reads with the oracle, and the stored marks the
log's reads leave, are as before.  `tests/txn_bench.rs`: a transaction
reading one key 0.48 → 0.022 ms (hybrid clocks).  Every wait is bounded: past its
deadline (10 s) a transaction gives up, unavailable.  With hybrid
clocks a node measures the others' clocks from their frames' stamps
(the highest offset of each second, a late frame being only further
behind) and stops when most are off from its own by more than 80 % of
the bound for 3 s (CockroachDB's rule).

The simulator runs clients' list-append transactions (appends, reads,
scans — Elle's workload, 32 appends a key) through crashes,
partitions, lost and late messages, and ranges split and merged; then
checks that every one ended, the replicas agree, and the history
replays one transaction at a time in timestamp order with every read
seeing what the replay holds — a scan's keys exactly the replay's;
transactions of one timestamp in the order their reads of each other's
appends give, or, where a filtered scan hides that, in any order that
replays —
strictly in real time's order with the oracle, and with no stale read
with hybrid clocks (no append to a key acknowledged before a
transaction touching it began is above it).  With `NUCLEUS_ELLE_OUT`
each seed's history is written in Elle's list-append EDN, which
`scripts/sim-elle.sh` checks with elle-cli: strict serializability with
the oracle, serializability with hybrid clocks (§M21 T8).

**SQL on the cluster** (`nucleus_server::clusterkv`, §M21 T7).  `nucleus
server <dir> --join … --cluster-sql <host:port>` serves SQL there on the
cluster's ranges: every transaction a coordinator's (above), the
catalog and the tables under `01` in ranges spread over the nodes, so
a table made through one server is there through every other.  The
node's own port (`--listen`) keeps its logins on the server's own
store: the nodes' traffic never waits for the cluster it carries.
Not yet served there: snapshots at a timestamp (`AS OF`).

The catalog's cache (§M14.20 W8) holds on the cluster too (§M22 Q0):
a commit that writes the catalog also writes the *catalog's epoch*
(`02 00 cat`, a value no other commit writes), and a transaction uses
what a session cached at a snapshot when it reads the epoch there the
same — one read a transaction instead of the catalog's keys each
statement (17 for a simple one).  The epoch's read leaves its read
mark, so a catalog change committing later is pushed above the
transaction: what it took from the cache stays serializable, a writing
transaction's too.  A statement's budget reads the database's settings
through the statement's own transaction (autocommit; `budget::settle`),
not one begun apart before it.  A scan asks a range for 256 rows, then
twice the last page's, up to 16,384 rows or about 1 MiB a page.  A
point read through the cluster: 10.6 → 1.9 ms through a node not
leading its range (`dist_query_bench`).

**Scan fragments** (`nucleus_sql::fragment`, §M22 Q1).  A scan of a row
table's primary index on a cluster carries a *fragment*: the scan's
conditions and the columns it wants.  The node answering a range's scan
runs it on the rows it read before they are sent: rows that fail a
condition are passed over, and columns not wanted are left out.  A
fragment carries what a node can run alone: columns by position,
constants and the statement's parameters, operators, `LIKE`, `IN`,
`CASE`, arrays, and built-in functions that always give the same result
for the same arguments.  It never carries an enum's column, or the scan
of a table whose stored rows differ from its columns (a column dropped
or added since, or changing its type).

A fragment only narrows.  It keeps every row that could pass, and sends
whole a row it cannot judge (a condition that fails with an error, a
value stored out of line).  The executor still checks every row it
reads, so the answer is the same whether a store runs the fragment, runs
part of it, or ignores it (`KvTxn::scan_chunks_where`; the node
protocol's op 6).  A node cuts a narrowed answer at about 1 MiB, and the
scan goes on after its last row.  A fragment casts too, to the types a
value casts to the same way whatever the session (`boolean`, the
integers, `real`, `double precision`, `numeric`): the binder wraps an
integer column's arithmetic in one.

**Aggregates on the ranges** (§M22 Q2).  `GROUP BY` and aggregates over
such a scan run where its rows are kept when all of it can: only scans,
filters and projections under the aggregate, every condition, group and
argument a fragment carries, every aggregate a built-in one whose
states combine (`count`, `sum`, `avg`, `min`, `max`, `bool_and`,
`string_agg`, `array_agg` and the others a parallel aggregation
combines), none with `DISTINCT` or `ORDER BY` inside, and none of the
transaction's own writes in the span (a range does not see them).  The
fragment then decides instead of narrowing: the node answering a page of
a range's scan sends each group's key and its aggregates' partial
states, and the gateway combines them as a parallel aggregation combines
its morsels' (`KvTxn::scan_aggregated`).  A group comes keyed by its
first row's key, so the groups come in the order one pass meets them.  A
page holds at most 4,096 groups; past them it ends at the row before.
What a node cannot run — a value stored out of line, an error in a
condition or an argument — it says, and the executor aggregates the
statement's rows itself, so an error is raised as on one server.  So do
groups past `work_mem` on the gateway, and a combination that fails.
A `DISTINCT` is not aggregated so: it streams its first rows at once
(a `LIMIT` above stops it), where a grouping reads every row first.

**A hash join's key filters on the ranges** (§M22 Q3).  The key
filters a hash join hands its probe side's scan (the integer keys its
narrowed table holds: a range, and a short list or a Bloom filter) go
into the scan's fragment too, and the node passes over a row whose
column the filter does not hold — as the executor passes it over first,
before any condition.

**A lookup join's reads at once** (§M22 Q3).  A lookup join reading its
right rows by their whole primary key reads a batch of left rows' rows
together on a cluster (`KvTxn::get_many`): the coordinator cuts the keys
where their ranges end and sends each range one command reading its
keys, every range's at once; a key locked by another transaction or
read uncertainly is handled as a single read's is, and its keys asked
again.  A thousand rows' lookups cost 31 ms on three nodes, not 776.
A lookup by a prefix of the primary key (an order's lines) reads its
batch's spans so (`KvTxn::scan_many`): each range one command reading
its spans, every range's at once.  A lookup through a secondary index
reads its batch's index spans so, then takes the columns wanted from the
entries where they hold them, or reads every entry's row at once (a
sealed table's lookups read as before: a destroyed row's entries are
passed over).  The row executor's lookup joins, an adaptive hash join's
lookups among them, batch their left rows as the pipelines do.

**An insert's keys looked at together.**  An insert's rows are new
only if their keys hold nothing — a primary key's, a unique index's.  On
a cluster a statement's keys are read together (`KvTxn::put_new_many`,
and `get_many` for the unique entries): one command for each range,
every range's at once, not a round a row.  A key held already, or twice
in the statement, is a duplicate (`23505`) as on one server.  A
thousand rows' insert costs 12 ms on three nodes, not 750 (a slow host,
a CI runner on Windows, ran out of the transaction's 10 s).  A row with a
value stored out of line, or a table whose column is being retyped, is
stored on its own, as before.

**A statement's ranges read together** (§M22).  A scan on a cluster cuts
its span where its ranges end, as the routing has it, and reads several
ranges' pieces at once (`Txn::scan_pieces`): one piece first, twice as
many each round after (a scan stopped early reads little more than it
gives), up to sixteen; an aggregate's all at once.  The rows come in key
order.  A piece whose range moved or was cut is read as a scan of its
own, after every other piece's reads are recorded, so a timestamp it
moves refreshes them too.  While every read is applied by every replica
on its node's one host thread (#37), the requests overlap their rounds
of consensus, not the reading: a table on six ranges scans no faster
than on one.

**What the reader keeps** (§M22 Q2).  A `DISTINCT`, and a sort under a
`LIMIT` (a top-N, the rows `OFFSET` skips counted), tell the scan below
them what they keep of its rows; its fragment then carries that, with
every condition on the rows' way up (or nothing of it).  The node passes
over a row that surely passes every condition and repeats one before it
in the page (`DISTINCT`), or that has n rows of the page before it in
the sort's order, all surely passing (a top-n; ties with the n-th
kept).  Such a row is one the reader drops too, whatever its order
among ties, so the answer is the same; a row whose values fail to
compute stays.  A node that does not read this part of a fragment does
not read the fragment, and sends every row.  A `LIMIT` without an order
needs no fragment: the scan's pages start at 256 rows.

**Not yet:** rebalancing ranges over nodes that joined (§M23).

**Linearizability** (`nucleus_raft::linearizable`): whether a history of
operations — each with its call, its answer if one came, and what it
returned — could have taken effect one at a time in an order that
respects real time and a sequential model.  Wing and Gong's search
(1993) with Lowe's pruning of states already seen (2017), checked key
by key (Horn and Kroening's P-compositionality, 2015: a store of
registers is linearizable if each register's history is), written
fresh from the papers.  An operation never answered may have taken
effect at any time after its call, or never.  It lives in the raft
crate, not `nucleus-testkit`, which depends on the SQL engine.

**The simulator** (`nucleus_raft::sim`) runs nodes as state machines
driven by one loop, every event at a simulated time — FoundationDB's
and TigerBeetle's way (their documentation) — not threads the OS
schedules: each node's clock ticks a little fast or slow (within 5 %),
messages arrive after a random delay (so out of order), are lost,
duplicated, cut on one link or both ways, nodes are cut off,
partitioned, paused, and crashed.  Each node persists through a
`LogStore` on its own simulated file system (§M2's `SimFs`): a crash
loses what was not synced — all of it, or torn by sectors, as the seed
says — and may strike at any of a disk's next operations, inside a
sync, a segment's rewrite or a recovery; writes and syncs fail now and
then (the node stops then, as at a crash: a failed sync forgets its
writes).  A node starts again from what its disk holds — its snapshot,
hard state and log.  Snapshots are taken every 5, 20 or 100 applied
entries or never, segments rewritten past 2 KB, 20 KB or never, by the
seed.  Voters are replaced under the same faults: a new node joins as
a learner, is caught up, is swapped in by a joint membership, and the
node it replaces is stopped once the change commits.  All of it from one seed: a failure is replayed by its seed
(`NUCLEUS_SEED`).  After every event its checker asserts one leader a
term (election safety), a new leader holding every committed entry
(leader completeness), every node's committed and applied entries one
sequence (state-machine safety), and every two logs the same up to
their last common entry (log matching).  `settle` heals every fault and
requires the group to elect a leader, commit a new command and bring
every node to it (liveness).  Clients of the key-value store run
through it all: one to five, each a command at a time on one to three
keys — puts, swaps from the value it last saw, reads by ReadIndex, by
lease or through the log, as the seed says — sent where the client
thinks the leader is, to the leader a node names, and again after
300 ms without an answer.  Clients reach nodes directly, so a leader cut
off from its group still hears them — what ReadIndex and leases must
withstand.  Every call and answer is recorded at its simulated time,
and the history is checked for linearizability at the end of each run.

**Tests** (`crates/raft/tests/sim.rs`, `core::tests`): a calm group;
a leader cut off stepping down and another elected; a node back from a
partition not deposing the leader with pre-vote (and raising its term
without); and 1,000 seeds of faults (`NUCLEUS_SIM_CASES`) — a group of
1, 3 or 5, a network losing up to 20 % and duplicating up to 5 %,
delays up to 30 ms, appends of 1, 3 or 64 entries, pre-vote and
CheckQuorum on or off — in 5 to 7 s.  2,000 seeds: 970,000 commands
committed through 6,600 elections, 84,000 faults and 10,000 crashes.
Mutants killed: a vote without the log's check, two votes in a term, an
append without its previous entry's check, a heartbeat's commit not
bounded by the follower's match, a leader without its no-op, an older
term's entry committed by counting (Figure 8: by the simulator once
appends of one entry let a leader's match stop at an older term's entry,
and by a direct test), a follower committing past what it shares (a
direct test), a repeated append truncating.  An equivalent mutant: a
late refusal taken (slower, not wrong).  Storage and snapshots (R2):
1,000 seeds in 4 s (release); 10,000 commit 3.8 M commands through
132,000 crashes, 589,000 snapshots, 84,000 installed and 365,000
segments rewritten, in 43 s.  Mutants killed: a ready's sync skipped, a
rewrite's segment not synced, a new directory not synced into its parent
(by `store::tests`), checksums ignored at recovery, a snapshot taken as a
commit without its term's check, an older snapshot installed over a
committed log, an install keeping a conflicting log, and a torn tail not
cut off at recovery (survived the simulator — its leftovers come back
only when the next write ends exactly at a sound record among them — and
killed by a direct test).  Membership (R3): 10,000 seeds replace 12,654 voters
among 3.8 M commands in 58 s; mutants killed: a quorum, a commit or a
refusal blind to the outgoing voters, the joint membership left before
it commits, changes not serialized, voters changed without a joint
membership, a membership kept after its entry was cut back, learners
standing, a removed leader never standing or leading on, a snapshot's
membership wrong or ignored.  Reads and the store (R4): besides the
history, the simulator checks the promises reads rest on after every
event — no leader holds its lease while a leader of a later term exists,
no leader confirms a read if a leader of a later term was elected before
it was asked — and is harsher: now and then a message a second late,
and state machines up to 4 entries a tick behind (by seed).  1,000
seeds in 8 s; 10,000 check 2.18 M client operations (1.01 M by
ReadIndex, 151,000 by lease) linearizable, in 89 s.  Mutants killed, 13
of 13: ReadIndex without its round or before the leader's own commit, an
earlier round's answer taken for the latest, reads kept across a step
down, a lease too long, without its margin or without a majority's
answer, a restarted member voting at once, the promise forgotten at a
raised term, a same-term vote within it, a retried command applied
again, an older one applied late (`kv`'s test; equivalent under the
simulator), a read served before its index is applied.  The first round
killed 4: the history alone is a weak witness of a stale read (it needs
a write completed elsewhere, on the same key, in a narrow window) — the
promises are checked directly since.

**Jepsen-style, on real processes** (§M23 B5;
`editions/nucleus/tests/jepsen.rs`).  What the simulator cannot reach —
the real server, its sockets, its files, its threads — is tested as
Jepsen tests a database: five `nucleus server` processes on 127.0.0.1
(three voters a range, the oracle's timestamps, SQL on the ranges at
every node), each node's way in through a proxy of the test's (its
`--advertise` address), and a nemesis doing one fault at a time, held
1–4 s: a node killed (`SIGKILL`) and started again, paused (`SIGSTOP`,
`SIGCONT` — its clock jumps), cut off from what comes in (a one-way
partition) or slow to reach (20–200 ms a chunk).  Clients of every
server run three workloads all along, each checked as Jepsen checks it:

- **bank** — transfers between eight accounts, and reads of the total:
  every total read, and the end's through every server, is the whole;
- **list-append** — Elle's workload (a list a row, six at a time, 24
  appends each): with `ELLE_JAR`, elle-cli checks the history for
  strict serializability; without, the reads are prefixes of one
  another, every element read was appended (by a transaction that may
  have committed), none twice, and every committed one is there at the
  end;
- **registers** — reads, writes and compare-and-sets, a statement each,
  on independent registers (100 operations each, as Jepsen's
  `independent` keys keep histories short): each register's history
  checked linearizable by the simulator's checker
  (`nucleus_raft::linearizable`) and, with `ELLE_JAR`, by Knossos
  (elle-cli's `cas-register`).

An operation whose outcome is unknown — its answer lost with its
connection, an I/O error, `40003` — is `:info`, as Jepsen's: it may have
happened.  Only `40001` and the cluster's "not committed" say it did
not.  Every check runs and the test fails with all they found: a mutant
(the refresh of a transaction's reads always clean) is caught by each —
bank totals off, a list's reads not prefixes, Elle's lost updates,
`G0`, `G-single-item` and incompatible orders, 16 of 21 registers not
linearizable by both checkers.  CI's `elle` job
runs a minute of faults with elle-cli; `NUCLEUS_JEPSEN_SECS` (20 s by
default) and `NUCLEUS_JEPSEN_SEED` run longer and again.  Clocks set
apart are the simulator's (§M21 T5): processes on one machine share
its clock.

The first long runs found no anomaly but a node's restart: killed after
a few hundred MiB of the range store's log, it replayed it in 2 GiB and
its data file grew to 400 MiB (gh #40: recovery gathers the writes, up
to an eighth of the machine's memory, and writes again the old versions
the commits had collected).  The range store is now checkpointed every
64 MiB of log, not 1 GiB as a database is: the same restart takes
379 MiB.

**Measured** (§M23 B6; `docs/benchmarks.md`, *Fault tolerance*).  Two
nodes joining three, 24 ranges: replicas and leaderships even in 5.1 s
of simulated time.  A node leading two of eight ranges with 80 ms
syncs: the clients' p99 91 ms while it leads, its leaderships shed
0.2 s after it is judged slow, 12 ms after (20 ms healthy).  On real
processes, the longest time no client succeeds after a fault: a slow
link 0.18 s; a cut, a pause or a kill 0.23–0.38 s at the median (0.33–0.80
before gh #41: the faulted node's transactions held hot keys until
their records expired, 2 s), up to 1.4–5.1 s — a write forwarded to a
paused leader, a killed node's restart.

## 7. d-os settings store (`integrations/d-os`, §M6.5)

`nucleus-dos-settings`: `Layer` (`machine`, `user/<uid>`), `Settings` over
any `&dyn Kv` — `get`, staged `set` / `unset`, `commit` (one transaction),
`discard`, `snapshot`, `dump`, `dump_at(ts)`, `layers`, `import` / `export`
(the `d-os.conf` format).  Keys `cfg/machine/<k>`, `cfg/user/<uid>/<k>`.
The `nucleus-settings <dir>` binary serves it over a line protocol on
stdin/stdout (commands and replies in `integrations/d-os/README.md`); it
keeps 10 000 commits of history.  Packaged in the d-os archive and linked
into `/bin` by the manifest; CI starts it from the unpacked archive.

Tests (`integrations/d-os/tests/settings.rs`): layer separation (including
`user/10` vs `user/1000`), import/export round trip, reading old settings,
the protocol through the binary, and a crash at every I/O point of a
multi-key save (both modes): the old or the new set, never a mix, and never
losing an acknowledged save.

What remains is d-os's: starting the service and wiring it to the kernel
cache (see the README's "Switching d-os over").

## 8. SQL layer (`nucleus-sql`)

Entry point: `Session::new(Arc<dyn Kv>)`, then `execute(sql)` or
`run(&Statement, params)`; results are `Output::Rows { columns, rows }` or
`Output::Command(tag)`.  Errors carry PostgreSQL SQLSTATE codes
(`Error { code, message }`).

### 8.1 Types and encodings (`types`, `encoding`, `decimal`, `datetime`)

A value in memory (`types::Value`) is 32 bytes on 64-bit targets — a
tag and up to 24: a string, a decimal (its 128-bit mantissa aligned to 8
bytes, `repr(C, packed(8))`), an address; an enum's value behind an `Arc` —
checked when the crate compiles (§M14.20 W5: it was 64, which every row
and batch paid).

| Type | Names | Value |
|------|-------|-------|
| boolean | `BOOLEAN`, `BOOL` | |
| smallint | `SMALLINT`, `INT2` | 16-bit |
| integer | `INTEGER`, `INT`, `INT4` | 32-bit |
| bigint | `BIGINT`, `INT8` (and, with pg-compat, `OID`) | 64-bit |
| real | `REAL`, `FLOAT4` | 32-bit IEEE 754 |
| double precision | `DOUBLE PRECISION`, `FLOAT`, `FLOAT8` | 64-bit IEEE 754 |
| numeric | `NUMERIC [(p, s)]`, `DECIMAL`, `DEC` | exact: 128-bit mantissa and a scale, ≤ 38 digits |
| text | `TEXT`, `VARCHAR(n)` (and, with pg-compat, `NAME`) | `VARCHAR(n)` length enforced |
| character | `CHAR(n)`, `CHARACTER(n)` (`CHAR` is `CHAR(1)`; with pg-compat, `BPCHAR`) | blank-padded |
| bytea | `BYTEA` | a binary string |
| date | `DATE` | days since 2000-01-01, 4713 BC – 294276 AD |
| time | `TIME [WITHOUT TIME ZONE]` | µs since midnight, `00:00` – `24:00` |
| timestamp | `TIMESTAMP [WITHOUT TIME ZONE]` | µs since 2000-01-01 |
| timestamptz | `TIMESTAMPTZ`, `TIMESTAMP WITH TIME ZONE` | µs since 2000-01-01 UTC |
| interval | `INTERVAL` | months, days, µs (kept apart) |
| inet | `INET` | an IPv4 or IPv6 address, optionally with a mask length |
| cidr | `CIDR` | an IPv4 or IPv6 network (host bits zero) |
| arrays | `type[]` | one dimension, elements of the type or NULL |
| uuid | `UUID` | 16 bytes, a registered type (§8.12) |
| vector | `VECTOR`, `VECTOR(n)` | 1–16000 `float4` components, a registered type (§8.12) |
| sparsevec | `SPARSEVEC`, `SPARSEVEC(n)` | up to 10⁹ dimensions, 16000 of them non-zero, a registered type (§8.12) |
| json | `JSON`, `JSONB` | a JSON value in a binary form read in place, a registered type (§8.31) |
| enums | `CREATE TYPE name AS ENUM (…)` | a label of the database's enum |
| registered types | their name (`geopoint`) | a module's type: its canonical bytes (§8.12) |

**`uuid`** is the first type built as a registered one (`uuid.rs`):
input as 32 hex digits in either case, a hyphen allowed after any group of
four, optionally in braces; output lower case `8-4-4-4-12`; equality,
hashing, ordering (byte order, as PostgreSQL's) and a fixed 16-byte key
encoding, so it can be a primary key or indexed; casts to and from
`text`; `min` / `max` (from its ordering — PostgreSQL has none).
Functions: `gen_random_uuid()` / `uuidv4()` (version 4, from the
platform's unpredictable randomness), `uuidv7()` (version 7: unix
milliseconds, 12 bits of the millisecond's fraction, random bits;
increasing within a process — the recommended key, new rows land at the
end of the index), `uuid_extract_version(u)` (for RFC 9562 variants),
`uuid_extract_timestamp(u)` (versions 1 and 7).  `crates/testkit/slt/20_uuid.slt`'s
expected results came from PostgreSQL 18.

**`vector`** (`vectors.rs`, §M14.12) is built the same way, on every
capability a type can have.  Its canonical bytes are its components as
little-endian `f32`s (`-0` stored as `0`, so equal vectors are equal
bytes); text `'[1,2.5,-3]'`, each component printed in the shorter of its
shortest decimal and exponent forms (`1e-7`); NaN, infinities, an empty
vector and more than 16000 components refused — a driver's parameter or
loaded value checked from its bytes as the text is (`Type::wire_input`;
a `sparsevec`'s too), not formatted and parsed again.  `vector(n)` checks the
dimensions on every write and cast (`22000`, "expected 3 dimensions, not
2"; `nc_catalog.columns` shows `vector(3)`).  Casts to and from `real[]`
(and from any numeric array; a NULL element is `23502`) and `text`.
Equality and hashing on the bytes (`DISTINCT`, `GROUP BY`, `UNIQUE`,
hash joins); a total order — component by component, then the shorter
first — with an order-preserving key encoding (`01`, then per component
its sortable big-endian bits, `00` at the end), so a vector can be a
primary key, sorted and B-tree indexed.  Distances: `<->` Euclidean (the
type's `Distance`), and as operators `<=>` cosine (NaN for a zero vector,
as pgvector), `<#>` the negated inner product, `<+>` taxicab; as functions
`l2_distance`, `cosine_distance`, `negative_inner_product`,
`inner_product`, `l1_distance`.  Each is a `nucleus-kernels` kernel over
the stored bytes — sixteen running `f32` sums added in a fixed order, so
the result is the same bits at every SIMD level (NEON, AVX2, AVX-512) —
and `ORDER BY v <-> $1 LIMIT k` is an exact nearest-neighbour search (a
top-k over the scan).  Vectors of different dimensions are `22000`.
Arithmetic component by component (`+`, `-`, `*`) and `||`
(concatenation), the type's `Arithmetic`; functions `vector_dims` /
`dims`, `vector_norm` / `l2_norm` / `norm`, `l2_normalize` / `normalize`
(a zero vector stays zero), `subvector(v, from, count)`.  Components by
position (the type's `Elements`, the same mechanism as arrays'): `v[i]`
a `real`, 1-based, NULL out of range; `v[lo:hi]` a vector, bounds
clamped, an empty slice `22023`; `UPDATE … SET v[i] = x` inside the
vector's dimension (`2202E` outside it, `22000` for a NULL component).
Aggregates `sum`
and `avg` (centroids), each component summed exactly (`fsum::ExactSum`,
§M14.27) and rounded once.  `crates/testkit/slt/45_vector.slt` follows
pgvector's definitions.

**`sparsevec`** (`sparse.rs`, §M14.12 V6b): a vector of many dimensions
of which few are not zero — a learned sparse model's term weights
(SPLADE), a bag of words — kept as its non-zero components.  Its
canonical bytes are its dimensions and its non-zero count (little-endian
`u32`s), their positions (0-based, ascending, `u32`s) and their values
(`f32`s); text pgvector's `'{1:0.5,4:2}/10'` (positions from 1, in any
order; zeros, `-0` too, dropped).  At most 1,000,000,000 dimensions and
16,000 non-zero components; a position outside the dimensions or twice,
NaN, infinities `22000` / `22003`.  `sparsevec(n)` checks the dimensions
on every write.  Bytes from a driver (`ncp` tag 11, pgvector's binary form
on pg-compat) are checked as text is and kept canonical (§10).  Equality and hashing on the bytes (no order).  Distances
over the positions merged, read in place from the stored bytes (`View`:
nothing allocated): `<->` Euclidean (the type's), `<=>` cosine (NaN for a
zero vector), `<#>` the negated inner product, `<+>` taxicab — the same
operators and functions as `vector`'s (`l2_distance`, `cosine_distance`,
`inner_product`, `negative_inner_product`, `l1_distance`, `l2_norm`,
`l2_normalize` take either: `vectors::VectorFn` resolves by its
arguments' type).  Casts to and from `vector`.  `ORDER BY v <#> q LIMIT
k` is an exact search (a scan and a top-k per morsel on the workers,
merged — `vector::sorted`, as every `ORDER BY … LIMIT` over a scan:
100,000 SPLADE-like rows in `docs/benchmarks.md`); an HNSW index refuses the type (`0A000`) — sparse
vectors' index is an inverted one, `USING sparse` (§8.21), which ranks
`<#>` exactly.
`crates/testkit/slt/54_sparsevec.slt` follows pgvector's definitions; the
law kit generates them.

**Integers by width.**  An integer literal is `integer` if it fits, else
`bigint` (PostgreSQL's rule).  Arithmetic on two integers has the wider
operand's type (`smallint + smallint` is `smallint`, `smallint + integer`
`integer`) and overflows at that width (`22003`, `integer out of range`);
so does a function whose result is a narrow integer (`abs(-32768::smallint)`).
Casts between widths and from `numeric` (half away from zero) or `double
precision` (half to even, as PostgreSQL's `rint`) check the range; text
input takes an optional sign, decimal digits, or `0x` / `0o` / `0b` ones,
`_` between digits (PostgreSQL 16), and spaces around — out of range is
`22003` (`value "40000" is out of range for type smallint`).  `sum` of
`smallint` or `integer` is `bigint`, `avg` of any integer `numeric`;
`count` is `bigint`; `length`, `strpos`, `array_length` and `date - date`
are `integer`.  Columns are range-checked on every write.  Values are one
64-bit integer in memory; the row encoding stores each in the fewest of 2,
4 or 8 bytes that holds it, and keys hold every width in 8, so an index
serves a comparison across widths and widening a column keeps its keys.
`crates/testkit/slt/23_integers.slt` (and pg-compat's `02_types.slt` for
the types, through `pg_typeof`) came from PostgreSQL 18.

**`real` and `double precision`.**  A float prints as PostgreSQL 12+
prints it: the shortest digits that read back to the same value, in fixed
notation when the leading digit's power of ten is from −4 up to 14 (a
double) or 5 (a real), else as `1.2345679e+08`; `-0`, `NaN`,
`Infinity`.  Input out of range — beyond the largest, or nonzero digits
that round to zero — is `22003` (`"1e40" is out of range for type
real`), as is an arithmetic result that overflows or underflows (`value
out of range: overflow`).  `real` with `real` is computed in 32 bits and
is `real`; `real` with any other number is `double precision`
(PostgreSQL has no mixed real operators), but `CASE`, `UNION` and
`greatest` unify `real` with integers and `numeric` as `real`.  `sum` of
reals is `real`, `avg` a double; `round`, `trunc`, `floor`, `ceil` and
`sign` of a real are a double's, and `round` of a float is half to even
(`rint`).  A real becomes `numeric` through 6 significant digits, a double
through 15.  A real is stored in 4 bytes (row tag 14); keys widen it to a
double's encoding, so an index on a real serves double bounds.
`crates/testkit/slt/24_real.slt` came from PostgreSQL 18.

**`bytea`** (`bytea.rs`): input as `\x` and hex digit pairs (spaces
between pairs allowed) or the escape form (characters as their UTF-8
bytes, `\\` a backslash, `\ooo` an octal byte); output the hex form
(`\xdeadbeef`); a text literal or text casts to it by its input form, and
it casts to text as its output.  Byte-wise order (a shorter prefix
first), key tag `0C` (its bytes escaped as text's), row tag `15`.  `||`,
`length` and `octet_length` (bytes), `substring` / `substr` (also
`substring(x FROM a FOR b)`), `position(sub IN x)`, `get_byte`,
`set_byte`, `encode(b, 'hex' | 'base64' | 'escape')` (base64 lines of 76
characters, as PostgreSQL's) and `decode`, `sha256` (bytea) and `md5`
(text or bytea, a hex text) — the digests built in, without a
dependency.  `crates/testkit/slt/25_bytea.slt` came from PostgreSQL 18.

**`char(n)`** follows the standard: a value is stored padded with blanks
to `n`; a longer one is `22001` unless the excess is blanks, and an
explicit cast truncates.  Trailing blanks do not count: in comparisons
(with another `char`, or as text with text), keys (stored without them),
`length`, `||` and the cast to text (which drop them), and functions
taking text; `octet_length` and `LIKE` see the padded value, as
PostgreSQL's.  `char` with `text` unifies to `text`.  Key tag `0E`, row
tag `18`.  Columns declared `char(n)` before §M14.26 were text and open
as text.  `crates/testkit/slt/27_char.slt` came from PostgreSQL 18.

**`inet` and `cidr`** (`inet.rs`): input as PostgreSQL's — dotted IPv4,
IPv6 with `::` and an embedded IPv4 tail, `/bits`; a `cidr` refuses host
bits set (`22P02`) and takes abbreviated IPv4 (`10`, `192.168/16`, the
mask from the address class when omitted).  Output: an `inet` without
`/bits` at a full mask, a `cidr` always with it, IPv6 lower case with the
longest run of zero groups as `::` and `::ffff:a.b.c.d` dotted.  Order:
IPv4 first, then the address masked to its mask length, the mask length,
the whole address — PostgreSQL's — in which a network's addresses are one
contiguous range; keys follow it (tag `0F`), and an `inet` equals a
`cidr` of the same value.  Operators `<<`, `<<=`, `>>`, `>>=`, `&&`;
functions `host`, `network`, `masklen`, `family`, `broadcast`, `netmask`,
`hostmask`, `abbrev`, `set_masklen`, `inet_same_family`; casts between
them (to `cidr` clears the host bits) and from text.  `x <<= net` and
`x << net` imply `x` lies between `net` and its broadcast address at a
full mask: the binder adds those bounds (the functions'
`implied_range`, §8.12), so an index on `x` serves containment as a
range scan.  `crates/testkit/slt/28_inet.slt` came from PostgreSQL 18.

**Enums** (`enums.rs`): `CREATE TYPE mood AS ENUM ('sad', 'ok',
'happy')`, ordered by declaration; `ALTER TYPE mood ADD VALUE [IF NOT
EXISTS] 'meh' [BEFORE | AFTER 'ok']`, `ALTER TYPE mood RENAME VALUE 'sad'
TO 'blue'`, `DROP TYPE [IF EXISTS] mood` (refused, `2BP01`, while a column
has it).  An enum is the database's, in its catalog (`00 09 <name>`), and
transactional as the rest of it.  Each label has a sort key, a base-256
fraction between 0 and 1 without trailing zero bytes (byte order is its
order); a value is stored as its key alone (key tag `10`, row tag `21`),
and there is always room between two keys, so a new label goes anywhere
and a renamed one keeps its key: neither rewrites a row (a test compares
the table's bytes).  Reading a row gives each value its label
(`enums::Labels`, one catalog read per enum and scan); text becomes an
enum where a transaction is at hand — binding, a cast as it runs,
assignment to a column — and a parameter for one arrives as its label.
Values of different enums do not compare (`42883`); an unknown label is
`22P02`.  Arrays of enums: not yet.  `nc_catalog.enums` lists the labels
with their keys.  `crates/testkit/slt/29_enum.slt` came from PostgreSQL
18.

**`time`**: input as `HH:MM[:SS[.f]]`, `HHMM`, `HHMMSS`, with `AM` /
`PM`, or `allballs` (a zone after it is ignored, as PostgreSQL's `time`
does; `24:00:00` is the end of the day, a leap second rounds into it);
out of range is `22008`, bad syntax `22007`.  `time ± interval` (the
interval's time part, around the clock), `time - time` (an interval),
`date + time` (a timestamp); casts from timestamps and intervals (their
time of day) and to an interval; `extract` / `date_part` of `hour`,
`minute`, `second`, `milliseconds`, `microseconds`, `epoch` (others are
`0A000`, as PostgreSQL's); `make_time(h, m, s)`, `localtime`.  Key tag
`0D`, row tag `17`.  `time(p)` is accepted and µs are kept (as for
timestamps); `time with time zone` is refused (`0A000`) — `timestamptz`
covers what it would.  `crates/testkit/slt/26_time.slt` came from
PostgreSQL 18.

`INSERT … VALUES` binds each value against its target column, as
PostgreSQL does: an untyped literal takes the column's type, and each row's
value is converted as it is stored rather than unified with the other rows'
(`VALUES ('-inf'), (1.5)` into a `real` column).

Before widths (table record version 5 and older), `INT`, `INTEGER` and
`SMALLINT` columns were 64-bit with `BIGINT`'s column tag, so the catalog
cannot tell them apart: such a database opens with them as `bigint`, its
values intact; `ALTER TABLE … ALTER c TYPE integer` narrows one, checking
every value.  Likewise `REAL` columns were `double precision` and open as
one.

Decimal literals (`1.5`, `1e3`) are `numeric`, as in PostgreSQL; integers
too big for bigint too; only values beyond numeric's 38 digits fall back to
double.  Numeric arithmetic is exact and never rounds silently (overflow is
`22003`): `+`/`-` keep the larger scale, `*` adds them, `/` keeps at least
16 significant digits (PostgreSQL's rule); rounding is half away from zero;
`NUMERIC(p, s)` rounds to `s` and checks `p`.  Numbers compare across
types (numeric against double as doubles); dates and timestamps compare
across each other (a date as its midnight); intervals by their span (a
month as 30 days).  `avg` of integers is numeric.

Date/time: sessions are in UTC.  Input `YYYY-MM-DD`, `YYYY-MM-DD[ T]HH:MM[:SS
[.f]][zone]` (`Z`, `UTC`, `±HH[:MM]`; ignored for `timestamp`), `epoch`,
` BC`; intervals as `N unit …` (µs to millennia, fractions spill into
smaller units), `[-]H:M[:S]`, `@ … ago`, ISO 8601 `P…`.  Output is
PostgreSQL's ISO style (`2024-03-10 12:05:06+00`, `1 year 2 mons 3 days
04:05:06`).  Arithmetic: `date ± int`, `date - date`, `± interval` (months
by the calendar, the day clamped), `timestamp - timestamp` (days and
time), `interval × / number`.  Typed literals: `DATE '…'`, `INTERVAL '…'`,
any `type 'text'`.  Arrays: `'{a,"b c",NULL}'`, `ARRAY[…]`,
`ARRAY(subquery)`, `a[i]` (1-based, NULL out of range), slices
`a[lo:hi]` / `a[:hi]` / `a[lo:]` (bounds clamped, PostgreSQL's), `UPDATE …
SET a[i] = x` (the array grown with NULLs, a NULL array taken as empty,
`2202E` below 1 or for a NULL position), `||`.

Key encoding (order-preserving, self-delimiting): `00` NULL; `01` bool;
`02` + `i ^ i64::MIN` big-endian; `03` + sign-flipped/inverted IEEE bits
(`-0` = `0`, one `NaN` above everything); `04` + text with `00` → `00 FF`,
terminated `00 01`; `05` numeric (sign class, decimal exponent, digits;
equal values of different scale share a key); `06` date; `07`/`08`
timestamps; `09` interval (its span); `0A` arrays (each element after
`01`, a `NULL` element as `02` — after the others, as comparisons have
it — then `00`); `0B` a registered type (its stable id, then its own key
encoding).  Key encoding version 2 (the format record, §8.2): version 1
wrote a `NULL` array element as `01 00`, before the others — the law kit
caught the disagreement — and the first write to a version-1 database
rewrites the keys of every table with an array in a key
(`dml::rewrite_keys`; the decoder reads both).  Row encoding: version `04`, column count, the
offsets of columns 16, 32, … (`u16` from the row's start; `FFFF` for one
past 64 KiB, reached by reading on from the mark before it), tagged values
(missing trailing columns read as NULL — or as a column's value kept
for the rows stored before it was added, `Table::missing` — so `ADD
COLUMN` needs no rewrite unless its default differs from row to row); an integer is tag `12` (2 bytes), `13` (4) or
`2` (8), the fewest that hold it (version `01`, still read, had only `2`);
a real is tag `14`, a bytea `15`; a registered type's value is tag `11`,
its id, its encoding version and its canonical bytes; tag `16` (a
`u32` length) is a value stored out of line; text, `char(n)`, bytea and
an enum shorter than 256 bytes are tags `22`–`25` with a `u8` length
rather than a `u32`; a decimal is tag `26` (its scale, then its mantissa
in 4 bytes) or `27` (in 8) where the mantissa fits, else `05` (16 bytes
and the scale) — 6 or 10 bytes for most where `05` took 18 (issue #2:
TPC-H `lineitem`'s four decimals 72 → 24 bytes a row) (`encoding::RowWriter`,
`encode_row_value`; the wire keeps `encode_value`'s).  A scan reading a few of a row's columns jumps
to the mark before each and skips the values between (`RowHeader::seek`,
for the row-at-a-time and the batch decoders alike: a value of a tag of
one length, or a short text, passed over by the length its tag gives —
a table, `encoding::FIXED` — the row's end checked once; issue #2: TPC-H
Q6, seven values passed over a row, −8 %).  Versions `02` (no
offsets, no tags `22`–`25`) and `03` (no tags `26`, `27`) still read; a
row is written in `04` when next written (§M14.20 W7, D18).

**Large values out of line** (`large`).  A value whose encoding is longer
than 2 000 bytes (`large::THRESHOLD`) — a file in a `bytea`, a document
in a `text`, any type but one whose values are read with their row
(`Type::stored_with_row`: `vector`, `sparsevec` — kept in the row, on
the KV's overflow pages past 2,048 bytes, one read with its key;
`large::out_of_line_value`, §M14.12 V7.2) — is stored in chunks of up to 32 KiB under the
table's reserved index id `FFFFFFFF`, keyed by the row's primary key, the
column and the chunk number; the row keeps tag 16 and the length, and
reads (`large::read_row`) put the value back.  The chunks are written and
removed with their row, in its transaction: a snapshot sees the chunks of
the row version it sees, a rollback or a crash leaves none behind (the
crash test writes large values), a changed primary key moves them, and
dropping the table removes them.  An update that leaves a large value as
it was writes none of its chunks.  A batch scan of the rows
(`RowBatches`) reads the values it needs through `large::Chunks`: one
scan of the chunks from the first row holding one to the scan's end,
walked beside the rows' (the chunks' keys follow the rows'), each
value's chunks read until they hold its length and a one-chunk value
decoded from the chunk as read — a step a value where a seek was
(§M14.12 V2: a scan of 768-float vectors 2.3× faster on its own); the
row-at-a-time executor looks each value up (`large::fetch`).  The
consistency check finds a value missing chunks and chunks without their
value.  A registered type's id is
the FNV-1a hash of its name, the same in every process (two names with
one id are refused when registered).

**Every type is a `Type`** (§8.12), the built-in ones included: the
binder, DDL and aggregates ask a type's abilities before relying on them,
and refuse what it lacks at bind or DDL time, naming the ability — `type
geopoint has no ordering, which ORDER BY needs; it has a distance: ORDER
BY x <-> value` (`42883`), `… no key encoding, which a primary key needs`
(`42704`).  Equality: `=`, `<>`, `IN`, simple `CASE`, `JOIN USING`;
equality and hashing: `DISTINCT` (also in aggregates), `GROUP BY`, `UNION`
(not `ALL`), `INTERSECT`, `EXCEPT`; ordering: `<` …, `ORDER BY` (also in
aggregates), `min`, `max`; key encoding (and equality for a primary key
or `UNIQUE`): keys and indexes.  The built-in types have every ability
(their values are native, and the hot paths run native code).

### 8.2 Catalog and keyspace (`catalog`)

| Key | Value |
|-----|-------|
| `00 00` | the format record: keyspace layout (1) and key encoding (2) versions, `u16` each |
| `00 01 <table name>` | table definition (columns, primary key, indexes, checks) |
| `00 02 <sequence>` | counter (`table_id`) |
| `00 03 <table id>` | next hidden row id (tables without a primary key) |
| `00 04 <table id>` | statistics (§8.8) |
| `00 04 <table id> 01` | the rows `ANALYZE` keeps for estimates (§8.8) |
| `00 05 <type> 00 <ordering>` | an ordering taught to a type: its mapping (SQL over `value`) |
| `00 06 <symbol> 00 <left> 00 <right>` | an operator taught: its function |
| `00 07 <from> 00 <to>` | a cast taught: its function and context |
| `00 08 <type>` | the oldest encoding version a registered type's stored values may be in |
| `00 09 <enum>` | an enum: its labels and their sort keys, in order |
| `00 0A <role>` | a role: its attributes and password verifier (§9) |
| `00 0B <role> 00 <member>` | a membership: its admin option |
| `00 0C <kind> <object>` | an object's ACL (privileges per grantee, and per column) |
| `00 0D <role> 00 <kind>` | a role's default privileges for objects it makes |
| `00 0E <table> 00 <policy>` | a row-level security policy |
| `00 0F <login>` | a token: its role, ceiling, expiry and secret's verifier (§9) |
| `00 14 <name>` | a secret: its owner and its sealed value, or the environment variable it names (§9) |
| `00 15 <name>` | a model: its provider, options, secret, prefixes, dimensions, batch and files (§8.23) |
| `00 16 <SHA-256> <chunk>` | a model's file, by content: 32 KiB chunks, shared by the models made from it (§8.23) |
| `00 17 <table id> <column u16> <pk>` | an embedding column's job: the row's vector to make; column bit `0x8000`: its next model's (§8.24) |
| `00 18 <table id> <column u16> <pk>` | a moving embedding column's next model's vector, until the swap (§8.24) |
| `00 19 <seq>` | an erasure record (§8.29); `00 1A` the last number |
| `00 1B <version u64>` | a migration applied: its name, checksum, when and by whom (§8.34) |
| `00 1C <table id>` | a table being moved to another engine: the id its keys are copied under (§4.6) |
| `00 1D <name>` | a property graph: its owner, vertex and edge tables, keys, ends, labels and properties (§M14.34 G4) |
| `00 1E <name>` | a sequence: its id, owner, type, increment, bounds, start, cache, cycle, `OWNED BY` and version (issue #23) |
| `00 1F <id u64>` | a sequence's reservation: the furthest value it may have handed out, and whether one was; `00 1F` alone the next sequence id |
| `00 25 00` | a replica's position in its primary's log, in each commit it applies: version, restart LSN, commit, slot (§9, §M17.5) |
| `00 25 01` | the database's epochs: version, then each epoch after the first and the last commit before it (§9 "Failover", §M17.5 R4) |
| `00 25 02` | the database's identity: 8 random bytes, made when a primary first serves replicas (§9 "Failover", §M17.5 R4b) |
| `00 26 00` | the next range id (`u64`) (§6.6, §M18) |
| `00 26 02 01 <end>`, `00 26 02 02` | a range's descriptor, keyed by its end key (`02`: the last range): version, id, generation, sticky, start, end (§6.6) |
| `00 27 <id u64> 01` … `05` | a replicated range's state on its node: `01` the last entry applied, `02` frozen and its descriptor, `03 <client>` a client's last command and its result, `04` removed here for good, `05` the members it started with (§6.7, §M19 R6) |
| `01 <table id> 00000000 <pk>` | the row |
| `01 <table id> <index id> <index values> [<pk>]` | index entry → encoded pk |
| `01 <table id> FFFFFFFF <pk> <column u16> <chunk u32>` | a chunk of a value stored out of line |

A unique index entry is keyed by the index values alone (unless one is
NULL), so two transactions inserting the same value write the same key and
the second conflicts; other entries append the primary key.  The catalog is
read through the statement's own transaction, so DDL is transactional.

**A session's catalog cache** (`catalog_cache`, §M14.20 W8) keeps what
its statements derived from the catalog — tables' definitions, database
settings, objects' ACLs and owners, an identity's effective roles — for
the statements after.  A session asks the KV store to watch the catalog's
keys (`00 00`–`00 01` and `00 04`–`00 11`: not the counters, which
inserts change, nor the audit log) and lends its cache to the thread
running its statement; a lookup (`memo`) uses the cache when the
transaction reads the catalog as the snapshot the cache was filled at
(`KvTxn::watched_as_at`, §5.2), else empties it and fills it at the
transaction's snapshot if that reads the current catalog, else reads the
catalog itself: an older snapshot (a transaction begun before another's
DDL, `AS OF`), a transaction that wrote the catalog, a serializable one
that writes.  Work on other threads, and any other implementation of the
KV contract, read the catalog as before.  A parameterized point read on
one connection: 52 → 42 µs.

The same cache keeps **a query's plan** (bound, checked, optimized,
pruned: `session::Planned`) and **a statement's description**
(`Session::describe(stmt, text)`) by the statement's text — the text a
front end notes for a statement it runs (`note_text`), and gives when it
describes one.  An entry holds its statement and
serves an equal one only; a kept plan replays the tables its privilege
checks looked at (`audit_tables`).  A text is kept the second time it
comes (its hash remembered the first, up to 4 096), at most 512 of them,
all dropped past that; the cache empties when the session's identity
changes (`SET ROLE`, a login).  Only the statement a session runs is
kept by its text (`catalog_cache::with_text`), not those a function runs
inside it.

**A read by key is kept by its shape** (`shape::by_key`, PLAN.md §M14.33
R2): a key inline makes every text new, so such a read was bound and
planned each time (16.5 of its 23.6 µs in the process).  A `SELECT` of
one stored table — not partitioned, no `WITH`, `GROUP BY`, window,
sample or `AS OF` — whose `WHERE` is only equalities of a column and a
literal naming every column of the primary key runs as its shape: those
literals become parameters `$1`, `$2`, … and the plan is kept by the
normalized text (`statements::normalize`), so one plan serves every key
(9.2 µs).  Only where the plan cannot depend on the value — at most one
row, found by the key — as SQL Server's simple parameterization; and only
where the parameter carries what the literal did: an integer for a
`smallint`, `integer` or `bigint` column it fits, a string for a `text`
column.  Anything else is planned as it comes.

A session keeps two more things by a statement's text, with the same
admission and bound (`by_text::ByText`, the one type every entry by a
text is kept in): what the text parses to (`Session::parse`, which
`execute` and both front ends use) and its key in the statement
statistics (`statements::normalize`).  Neither reads the catalog, so
neither empties with it, nor with the session's identity.

The format record (principle 6) is checked by a session's first
statement and written by the first write to a database the SQL layer has
not used; a newer format than the build reads is refused with `0A000`
rather than misread.  `check::check(txn)` lists every inconsistency between
the catalog, the rows and the indexes (rows under their primary key, `NOT
NULL`, index entries exactly as the rows imply, unique indexes, values
stored out of line whole and no chunks without one, foreign keys, no keys
of unknown tables or indexes).

### 8.3 Parser (`lexer`, `parser`, `ast`)

How deep a statement may nest is bounded (`parser::MAX_NESTING`, 1000;
500 in WebAssembly, where the host's stack bounds it too): every stage
after the parser walks the statement by recursion, so its tree's height
bounds the stack they take.  A level of an expression counts 1 —
parentheses, operators chained (`a OR b OR …`), casts, subscripts,
joins —, a subquery 8 and a set operation 3, as they take that much more
stack; past it the statement fails with `54001`.  Threads that run
statements (sessions, parallel workers) have
`nucleus_platform::SESSION_STACK`, 16 MB (8 MB on 32-bit), which the
deepest statement allowed fits in (about 6 MB measured).

Statements: `CREATE TABLE [IF NOT EXISTS]` (column constraints `PRIMARY
KEY`, `NOT NULL`, `UNIQUE`, `DEFAULT`, `CHECK`, `REFERENCES`; table
constraints `PRIMARY KEY (…)`, `UNIQUE (…)`, `CHECK (…)`, `FOREIGN KEY (…)
REFERENCES …`, each with an optional `CONSTRAINT name`), `CREATE TABLE
[IF NOT EXISTS] t [(names)] [WITH (…)] AS query [WITH [NO] DATA]` (the
query's columns, names given replacing theirs from the left, with their
types — without a length or a numeric's precision — and no constraints;
filled by the query unless `WITH NO DATA`; tagged `SELECT n`), `DROP TABLE [IF
EXISTS] … [CASCADE]`, `CREATE [UNIQUE] INDEX [CONCURRENTLY] [IF NOT
EXISTS]` (of columns and expressions; `CONCURRENTLY`: built online, §8.7),
`DROP INDEX
[IF EXISTS]`, `ALTER TABLE … ADD [COLUMN] [IF NOT EXISTS] …`, `ALTER TABLE … ADD
[CONSTRAINT n] FOREIGN KEY | CHECK | UNIQUE …`, `ALTER TABLE … DROP
CONSTRAINT [IF EXISTS] n`, `ALTER TABLE … RENAME …`, `… DROP COLUMN …`,
`… ALTER COLUMN … SET / DROP DEFAULT | SET / DROP NOT NULL`, `ALTER INDEX
… RENAME TO` (§8.35), `INSERT INTO t [AS a] … VALUES | SELECT | DEFAULT VALUES
[ON CONFLICT …] [RETURNING]` (`OVERRIDING SYSTEM | USER VALUE` after the columns; `DEFAULT` in a `VALUES` row: the column's default), `UPDATE … SET … [WHERE] [RETURNING]` (`SET c = DEFAULT`), `DELETE … [WHERE]
[RETURNING]`, `TRUNCATE [TABLE] t, … [CONTINUE | RESTART IDENTITY]
[CASCADE | RESTRICT]` (every row deleted as `DELETE` deletes them — in
the transaction's snapshot, under `DELETE`'s privilege and row policies;
a table another references by a foreign key only with that one, named or
by `CASCADE`; `RESTART IDENTITY` restarts the sequences their columns
own, at once), queries (`SELECT … INTO [TABLE] t …`: `CREATE TABLE t AS`
the query, as PostgreSQL's), `BEGIN`/`START TRANSACTION` (`ISOLATION LEVEL …`,
`READ ONLY|WRITE`, `AS OF TIMESTAMP|COMMIT …`), `COMMIT`/`END`, `ROLLBACK`, `SET TRANSACTION …`, `SET
name = value`, `SHOW name`, `EXPLAIN`, `ANALYZE [table]`, `CREATE
STATISTICS [IF NOT EXISTS] name [(ndistinct, dependencies, mcv)] ON a, b
[, …] FROM t` (2–8 columns counted together by `ANALYZE`; the kinds are
accepted, every group gets the same; names the database's, the owner's),
`DROP STATISTICS [IF EXISTS] name`, `COMMENT ON
TABLE t | COLUMN t.c IS 'text' | NULL` (the owner's; `''` removes it too;
kept in the table's record, shown in `nc_catalog.tables` and `.columns`,
`ncsql \d` and pg-compat's `obj_description` / `col_description` /
`pg_description`), `COPY t [(columns)] FROM STDIN [[WITH] (FORMAT text |
csv, HEADER [bool], DELIMITER 'c', NULL 'n', QUOTE 'q', ESCAPE 'e')]` (or
the older `WITH CSV HEADER DELIMITER ';' …`; §8.7), `COPY t [(columns)]
| (query) TO STDOUT [options]` (§8.7).  Table names may
be qualified with `public.` (and, to read, `nc_catalog.`, `pg_catalog.`,
`information_schema.`).

Queries: `WITH [RECURSIVE] name [(cols)] AS (…)` — at the statement's
top also before `INSERT`, `UPDATE` and `DELETE`, and with a CTE that is
one of them (`WITH d AS (DELETE … RETURNING *) INSERT INTO t SELECT *
FROM d`; inside a subquery `0A000`, as PostgreSQL's).  Such a CTE's
statement runs once, before what comes after it, read or not; its
`RETURNING` rows are what a reference reads (without `RETURNING` a
reference is `0A000`).  A query CTE beside them is read once, where it
stands, as PostgreSQL materializes it: what comes after it reads what it
read, not what was written since — `WITH m AS (SELECT …), i AS (INSERT
… WHERE NOT EXISTS (SELECT 1 FROM m)) SELECT (SELECT count(*) FROM m)`
counts the rows before the insert (`WITH RECURSIVE`'s queries excepted:
bound where they are read).  Unlike PostgreSQL's, which all read the
statement's snapshot, a part that reads a table itself sees the writes
of the CTEs before it.
A recursive one may end in `SEARCH DEPTH | BREADTH FIRST BY c… SET s`
and `CYCLE c… SET m [TO v DEFAULT d] USING p` (PostgreSQL 14's, written
as its rewrite: `crates/sql/src/search_cycle.rs`).  Depth first, `s` is
the `record[]` path of `ROW(c…)` from the base row; breadth first, `s` is
`ROW(depth, c…)` (the depth, from 0, carried in a hidden column); `ORDER
BY s` lists the rows in that order.  `CYCLE` adds `p`, the path of
`ROW(c…)`, and `m` (`true`/`false` unless given), `v` on the row whose
`ROW(c…)` is already on its parent's path: that row is given but not
followed, so `UNION ALL` ends on a graph with cycles.  The recursive term
must read the query in its own `FROM` (a join there too), not in a
subquery (`0A000`, as PostgreSQL's).  `WITH RECURSIVE name [(cols)]
USING KEY (k…, [min(c) | max(c) | sum(c)]…) AS (base UNION [ALL] step)` (DuckDB's,
from Hirn and Grust's "A Fix for the Fixation on Fixpoints"; not in
PostgreSQL) keeps the query's rows as a table by key: each round's rows
(the base's first) are applied to it — a key's row replaced, its columns
the last row's, or the least / greatest non-NULL value of those named
with `min` / `max`, or for `sum` (a `bigint`, nucleus's) the old value and
the new ones added up (`22003` past its range) —, a key's rows in one
round combined the same way.
The next round reads all of the round's rows (`UNION ALL`) or the rows of
the keys new or changed (`UNION`, so a cycle ends when nothing
improves); the query's rows are the table's, in the order keys first
came.  In the step, `recurring.name` reads the table as the round began
(in `FROM`, a derived table's too; not in an expression's subquery,
`42P19`).  Shortest paths are `USING KEY (node,
min(dist))` with `UNION`; NULL keys are one key; no `SEARCH` / `CYCLE`
with it (`0A000`); `min`, `max` and `sum` only (`0A000`); a key column
must hash (`42883`).
Property graphs (SQL/PGQ, ISO/IEC 9075-16; `crates/sql/src/graphs.rs`):
`CREATE PROPERTY GRAPH g VERTEX TABLES (t [AS a] [KEY (c…)] [labels], …)
[EDGE TABLES (t [AS a] [KEY (c…)] SOURCE [KEY (c…) REFERENCES] v [(c…)]
DESTINATION [KEY (c…) REFERENCES] w [(c…)] [labels], …)]`, labels
`LABEL l [PROPERTIES (expr [AS name], …) | PROPERTIES ARE ALL COLUMNS
[EXCEPT (c…)] | NO PROPERTIES]` (or `DEFAULT LABEL`, or bare
`PROPERTIES …` for the table's own label); `DROP PROPERTY GRAPH [IF
EXISTS] g` (its owner or a superuser, `42501`).  A graph is a definition
over tables, not data: the standard's defaults are resolved when it is
made — a table's key its primary key, its label its alias, its properties
all its columns, an edge's end the edge table's one foreign key to that
vertex table (two are ambiguous, `42P17`) — and kept spelled out
(`nc_catalog.property_graphs`: name, owner, tables, definition; the
schema's dump).  A label has the same property names wherever it is
(`42P17`).  While a graph names a table or a column of it, `DROP TABLE`,
`ALTER TABLE … DROP COLUMN` and the renames are refused (`2BP01`); with
`CASCADE` the drops take the graph too; a role owning a graph is not
dropped.  In `FROM`, `GRAPH_TABLE (g MATCH pattern [, pattern…] [WHERE
cond] COLUMNS (expr [AS name], …)) [AS alias [(names)]]` is the table of
the pattern's matches.  A pattern alternates vertices `(v [IS label]
[WHERE cond])` and edges `-[e …]->`, `<-[e …]-`, `-[e …]-` (either way)
or bare `->`, `<-`, `-`; `:label` is the same as `IS label`; label
expressions combine with `|`, `&`, `!` and `%` (any label).  A variable
named twice is one element; two patterns sharing a variable are joined
by it; patterns match as joins do (two edge variables may be one edge).
A property a table of the variable's labels lacks is `NULL`.  An edge
quantified `{m,n}`, `{n}`, `{m,}`, `{,n}`, `+` or `*` is a walk of that
many edges (each walk a row; either way round, `-[e]-`, a loop is one
edge), over edge tables that each join one vertex
table to itself by the same columns (else `0A000`); `p = …` names the
path and `path_length(p)` is its number of edges; a quantified edge's
variable is not read outside it (`0A000`).  A path of one quantified
edge takes a search prefix and a mode (§M17 GR3): `p = [search] [mode]
[PATH | PATHS] (a)-[e]->+(b)`, the search `ALL` (the default), `ANY
SHORTEST` (one path of the fewest edges for each pair of ends), `ALL
SHORTEST` (every one of the fewest), `ANY [k]` (`k` paths for each pair:
the shortest `k`, a choice the standard leaves open) or `SHORTEST k`; the
mode `WALK` (the default), `TRAIL` (no edge twice — parallel edges are
two), `ACYCLIC` (no vertex twice) or `SIMPLE` (no vertex twice, but the
last may be the first; the path ends there).  Without an upper bound the
paths kept must be finitely many: a search, or a mode other than `WALK`
(else `0A000`).  A prefix or mode on any other path is
`0A000`.  `GRAPH_TABLE` is rewritten into the query it means
before binding — for each choice of tables for its variables whose edges
join them (at most 4,096, `54000`), one join of derived tables over them,
`UNION ALL`; a quantified edge a recursive CTE over its edge tables
(`ANY SHORTEST` with `USING KEY (start, end, min(len))`), started at its
first vertex's own conditions — so the optimizer, every executor,
privileges (the reader's, on the tables) and row security treat it as the
same query written by hand.  A walk of the fewest edges between two
vertices is a path in every mode (a shorter walk would cut out a repeat),
so with at most one edge required `ANY` / `ALL SHORTEST` carry no mode
(`ACYCLIC` drops only walks back to their start; an undirected `TRAIL` is
enumerated, its shortest walk back may be one edge out and back); `ALL SHORTEST` joins
each step to those fewest edges (every prefix of a shortest walk is one).
`SHORTEST k` and `ANY k` over walks count them instead of listing them
(§M17 GR5): a row is a pair of ends, a length and its number of walks
(`USING KEY (ends, len, sum(n))`), and a step reaches a vertex only while
fewer than `k` shorter walks reached it — a prefix of one of the `k`
shortest walks is one of the `k` shortest to where it ends; under the
least length each length counts on its own —, read from `recurring`; each
pair's lengths then give `k` rows.  Otherwise the walks carry the
vertices (or edges, `TRAIL`) they met, as a text array no step may meet
again, and `row_number()` / `rank()` over
each pair of ends, by length, keeps the `k` asked for.  Not taken:
quantified groups of several edges, prefixes and modes on paths of fixed
edges, `SHORTEST k GROUP`, `ALTER PROPERTY GRAPH`.
`SELECT [DISTINCT | DISTINCT ON (expr, …)]` (`DISTINCT ON`: §8.49),
`FROM` with comma joins, `[INNER|LEFT|RIGHT|FULL|CROSS] JOIN … ON | USING`,
`ASOF [LEFT] JOIN` (§8.49),
subqueries and functions in `FROM` (`generate_series`, `unnest`, any
scalar function; `WITH ORDINALITY`), `LATERAL` before a subquery or a
function (functions are lateral without it, as PostgreSQL's), alias
column lists (`AS t (a, b)`),
`WHERE`, `GROUP BY` (expressions, positions, aliases — a bare name a
column of the `FROM` first, as in SQL-92 and PostgreSQL; `GROUPING SETS`,
`ROLLUP`, `CUBE`, `()`, `GROUP BY DISTINCT`, with `GROUPING(…)` — a
grouping per set, their rows together, §8.4), `HAVING`, `WINDOW
name AS (…)`, `UNION |
EXCEPT | INTERSECT [ALL]` (INTERSECT binding tighter), `VALUES`, `ORDER BY`
(`ASC|DESC`, `NULLS FIRST|LAST`, positions, aliases, expressions), `LIMIT`,
`OFFSET`.  Expressions: arithmetic, `||`, the integers' bitwise `& | #
~ << >>` (shifts wrapping as PostgreSQL's), comparisons, `AND/OR/NOT`, `IS
[NOT] NULL|TRUE|FALSE|UNKNOWN|DISTINCT FROM`, `[NOT] BETWEEN`, `[NOT] IN (list |
subquery)` (of an empty subquery, `IN` is false and `NOT IN` true, a
NULL operand's too), `[NOT] EXISTS`, `op ANY|SOME|ALL (array | subquery)`, scalar
subqueries, `[NOT] LIKE / ILIKE`, `~ ~* !~ !~*` (regular expressions,
linear-time), `CASE`, `CAST` / `::`, typed literals (`INTERVAL '90' DAY`,
`INTERVAL '5' DAY TO HOUR`: a bare number counts the last field, the
value cut below it, as in PostgreSQL), `E'…'` strings,
`COLLATE` (accepted, ignored: text compares bytewise), `OPERATOR(op)`,
`$n`, an array's `@>`, `<@` and `&&` (PostgreSQL's: two arrays of one
type, else `42883`; every element of the right found in the left, or
one in both, by equality — a `NULL` element equal to none, duplicates
and dimensions ignored; issue #24), `extract(field FROM x)`, `position(sub IN s)`, `substring(s FROM n
FOR m)`, `overlay(s PLACING r FROM n [FOR m])`, `trim([LEADING | TRAILING |
BOTH] [chars] FROM s)`.  Functions: `lower upper length trim substr
left right replace repeat strpos concat lpad rpad ltrim rtrim btrim
split_part concat_ws translate reverse initcap overlay quote_ident quote_literal cbrt coalesce nullif greatest least abs round trunc floor
ceil sign mod sqrt power regexp_replace version now current_timestamp
current_date localtimestamp clock_timestamp extract date_part date_trunc
make_date age justify_days justify_hours justify_interval to_timestamp
array_length array_upper array_lower cardinality array_append
arraycontains arraycontained arrayoverlap array_to_string pg_typeof current_user current_database current_schema
current_setting snapshot_commit` (the last: the commit the statement's
transaction reads, §8.28; and the catalog functions of §8.11); aggregates `count
sum avg min max string_agg array_agg bool_and bool_or every any_value` (the
last SQL:2023's: a value of the group's that is not `NULL`, the first
seen; with
`DISTINCT`, `count(*)`, `ORDER BY` inside the call, `FILTER (WHERE …)` after
it — also on an aggregate over a window); window calls `f(…)
OVER name | ([name] [PARTITION BY …] [ORDER BY …] [ROWS | RANGE | GROUPS
{start | BETWEEN start AND end} [EXCLUDE CURRENT ROW | GROUP | TIES | NO
OTHERS]])`, a bound `UNBOUNDED PRECEDING | n PRECEDING | CURRENT ROW | n
FOLLOWING | UNBOUNDED FOLLOWING` (§8.5).

Not yet: `COPY … TO` or `FROM` a server-side file, `TIMETZ`, time zones other than
UTC, multi-dimensional arrays, user functions,
the rest of issue #16's forms.

### 8.4 Binder (`binder`)

Resolves names through nested scopes — a subquery sees enclosing rows as
`Outer { depth, index }`, which makes it *correlated* — reports ambiguous
(`42702`) and unknown (`42703`, `42P01`) names, infers types (an untyped
string literal or `NULL` takes the other side's type in comparisons and
arithmetic, never in `||`; a `$n` takes its context's type — including
`INSERT`/`UPDATE` target columns, for `describe` — one for the statement,
its first place's: `date ± $1` a number of days, `timestamp + $1` an
interval, `interval * $1` a float, a later coercion to the other side's
type not changing it), lifts aggregates into an
`Aggregate` node (grouped expressions matched structurally; other column
references are `42803`), and places `ORDER BY` keys (output name or
position, else a hidden extra column, refused under `DISTINCT`).  A
lateral `FROM` item (`LATERAL (subquery)`, or a function) is bound with
the items before it — a join's left side, or the comma-separated items
before it — visible as the row it runs for (`Outer` at depth 1, the
enclosing queries' rows a level further); reading them, its join runs it
for each left row (`binder::lateral_join`: an index nested loop's
`JoinAlgo::Lookup`, below), else it is an item like any other.  A lateral
item cannot be the side a `RIGHT` or `FULL` join keeps whole (`42P10`,
PostgreSQL's rule); a subquery not marked `LATERAL` that names an item
before it is `42P01` with a hint to mark it.

Grouping sets (`grouping_sets`): the parser turns `GROUPING SETS`,
`ROLLUP`, `CUBE` and `()` into the list of sets (the items' sets
crossed; `GROUP BY DISTINCT` drops repeated sets), each its keys'
positions among all the keys named.  The binder binds the keys once, and
one more key after them, the set's mask (a bit per key the set leaves
out); the select list, `HAVING` and `ORDER BY` are bound over that layout
as over one grouping, `GROUPING(k, …)` a call over the mask.  The plan is
a `UNION ALL` of an `Aggregate` per set over the same input, each
projected to the layout — its keys, `NULL` for the others, its mask a
constant, the aggregates — so every executor runs it as ordinary
groupings.

Row constructors (`rows`): `(a, b, …)` and `ROW(…)` compared — `=`,
`<>`, `<`, `<=`, `>`, `>=`, `IS [NOT] DISTINCT FROM`, `[NOT] IN (rows)`,
`IS [NOT] NULL` — are rewritten before binding to comparisons of their
fields with PostgreSQL's meaning: `=` every pair equal, `<>` one
unequal, the ordering ones decided by the first pair not equal (`a1 < b1
OR (a1 = b1 AND …)`, a `NULL` pair before it making the result `NULL`),
with the first pair's bound (`a1 <= b1`, implied) before it, so an index
on the first column bounds the scan.  Unequal lengths are `42601`.  A
row `[NOT] IN (subquery)` (as many columns as fields, else `42601`) is
`CASE WHEN EXISTS (… WHERE row = (cols)) THEN true WHEN EXISTS (… WHERE
(row = (cols)) IS NULL) THEN NULL ELSE false END` — the row comparison's
meaning, so `NOT IN` leaves out a row a `NULL` might equal; `= ANY` /
`ALL (subquery)` with a row is `0A000`.  Anywhere else a row is a value of its own,
a `record` (`DataType::Record`, `Value::Record`): compared field by
field, a `NULL` field after the others and equal to a `NULL` (PostgreSQL's
record values; so `DISTINCT (a, b)`, `GROUP BY (a, b)` and `ORDER BY
(a, b)` work, also vectorized, in parallel and spilled), written as
`record_out` does (`(1,"a b",)`); it has key, row and spill encodings
but is never a column's type (`CREATE TABLE … AS` of one: `42P16`).

A statement's own `WITH` with a data-modifying CTE, or before `INSERT`,
`UPDATE` or `DELETE`, is a `Statement::WithStatement`: the session runs
the CTEs' statements in order and gives each part bound after them —
the next CTE's statement, then the statement itself — the CTEs before
it (`binder::GivenCte`): a query CTE run where it stands, as its rows
(under `WITH RECURSIVE` bound there), a data-modifying one as its
`RETURNING` rows (a `Values`).  `DESCRIBE` gives them as their
columns, with no rows, and runs nothing.  An aggregate's `FILTER (WHERE c)` (`agg_filter`) is bound as
an aggregate of its own wrapping the inner one, fed `c` first and passing
on the rows it holds for.

### 8.5 Plans and the executor (`plan`, `exec`, `expr`)

Plan nodes: `Scan` (table, access path, filter), `Values`, `Filter`,
`Project`, `Join` (inner, left, full; nested loop or hash), `Aggregate`,
`Sort`, `Limit`, `Distinct`, `SetOp` (union, except, intersect),
`Cte` (computed once per execution, shared by its references),
`Recursive` / `WorkTable` (`WITH RECURSIVE`: the step re-runs over the
previous round until it yields nothing; `UNION` drops repeats, so cycles
end; `USING KEY` keeps a table by key, `exec::keyed_rounds`, its
`recurring.name` a work table lent to each round and taken back, not
copied), `Function` (functions in `FROM`), `Virtual` (catalog tables),
`Window` (below).  The executor runs them as iterators; a join
stashes its right input, sorts and aggregates take their input — each
within `work_mem`, below.  A `Project` run by the session's thread
evaluates, on its first row, each call that reads no row — not
volatile, its arguments constants, parameters or the enclosing rows'
values (fixed for the plan's run: it is built again for each) — and
uses the value for every row (`exec::row_free_evaluated`; PostgreSQL
folds stable functions of constants at execution start the same way): a
stable function is the same within a statement, so `embed(q, m)` beside
each row's vector in a ranking is one model-cache lookup, not one a row
(§M14.24 R4).  A call that fails then is left to fail on its row; an
expression holding a subquery is left whole (a copy's plan is not the
one the statement's maps know by address: columns needed,
measurements, cached rows).

**Window functions** (`window`, §M14.27 S4).  `f(…) OVER (PARTITION BY
… ORDER BY … frame)`, a `WINDOW` clause's named windows (one refining
another as PostgreSQL allows), every aggregate over its frame and
`row_number`, `rank`, `dense_rank`, `percent_rank`, `cume_dist`,
`ntile`, `lag`, `lead`, `first_value`, `last_value`, `nth_value` — the
last five with SQL:2011's null treatment, `IGNORE NULLS` / `RESPECT
NULLS` after the call (§8.49).  The
binder puts the windows above the grouping and `HAVING`, below the
projection, `DISTINCT` and `ORDER BY`: for each window (the calls with
the same partition and order, in the order they first appear) a `Sort`
by its partition's keys, then its order's — the one sort every `ORDER
BY` uses, in parallel over a pipeline and past `work_mem` by runs — and
a `Window` node, whose output is its input's columns followed by one per
call.  The node takes a partition at a time — held in memory — and finds
its peer groups once, comparing the keys in the rows (a key that is not
a column computed into the row while it waits).  Frames are
PostgreSQL's: `ROWS`, `RANGE` (an offset by the one ordering value:
numbers, dates and times with an interval; its bounds found by binary
search) and `GROUPS`, `EXCLUDE CURRENT ROW | GROUP | TIES`, offsets
evaluated once, the default frame from the partition's start to the
current row's last peer (the whole partition without `ORDER BY`).  An
aggregate's frames are evaluated by the cheapest way that fits them
(Leis et al., VLDB 2015): the whole partition — one state; frames from
the partition's start — one state grown row by row and finished at each
distinct frame end, in place where the aggregate's `finish` keeps its
state (`GroupAccumulator::finish_keeps_state`: every built-in but
`string_agg` and `array_agg`), else a copy (its partial combined into a
fresh group); a frame of up to 64 rows — its rows added to a fresh
group; larger frames — a segment tree of partial states over the
partition's rows, built when first needed, a frame the in-order
combination of O(log n) nodes, for every aggregate whose states combine
(the same `partial` / `combine` parallel aggregation uses, so the exact
sums stay exact, and `array_agg`'s order is kept); otherwise
(`string_agg`, an extension's aggregate without partial states) each
distinct frame's rows added to a fresh state.  Consecutive equal frames
reuse the last result; frames' groups are taken from an accumulator
renewed every 1024, so a long partition does not hold a state a row;
each row's frame is computed where it is wanted, not kept for the
partition.  A pipeline under the node gives its rows with room for the
calls' values (`vector::rows_spare`), so a row is not grown again.  An
exact sum is finished from an `i128` where its chunks make one
(`ExactSum::total_small`: the cast rounds once, the scaling by a power
of two exact), which a running total does at every row.
Errors are PostgreSQL's (42P20 for a window where none is allowed, a
nested call or a conflicting window; 42803 for a window inside an
aggregate; 22013, 22014, 22016 for a negative frame offset, `ntile` or
`nth_value` below one).

**Ordered sets** (`quantile`, `buckets`, §M14.27 S5).
`percentile_cont(f)`, `percentile_disc(f)` and `mode()` `WITHIN GROUP
(ORDER BY x [DESC])` — PostgreSQL's ordered-set aggregates — and
`median(x)` (DuckDB's: `percentile_cont(0.5)` of numbers and intervals,
`percentile_disc(0.5)` of any other ordered type).  The binder gives an
ordered-set aggregate (`Aggregate::ordered_set`) the arguments `[x, f…,
descending]` and shows the call as written in `EXPLAIN`; `WITHIN GROUP`
on another aggregate, an ordered-set one without it, or `OVER` one are
errors (42809, 42809, 0A000).  A fraction may be an array (an array
results); a constant one is checked when the call is bound
(`Aggregate::check_direct`), a computed one from the group's first row;
a fraction outside `[0, 1]` is 22003.  Exact, by selection rather than
by a sort: a group's values are kept as they come — integers, booleans,
dates, times and doubles as order-preserving 8-byte keys (a double's
bits, its sign flipped or all bits if negative, one NaN), other types as
values — and its result is the values at a few ranks, each found by
`select_nth_unstable` (introselect, O(n)), the next above the last;
`mode` sorts its group and counts runs (ties to the first in the call's
order).  States combine: a partial state is the fraction and the
group's values (keys as bytes), so values are collected on every worker
and gathered for the selection.  Past `work_mem` an accumulator moves
its values to scratch space and adds to them there.  Keys go as (group,
key) records into a run, read back by partitions of half of `work_mem`:
groups that fit are packed whole, a larger group is split by a count of
its keys over 2¹⁶ slices of their range into ranges that fit — a slice
of one key kept as a count, not a value — so each rank is selected in
the one partition that holds it: each key written twice and read three
times (to count, to partition, to select) whatever the run's size —
radix selection, not a merge sort's log-many passes.  Other values go into a `Sorter` of (group,
value), read once in group order.  `percentile_cont` interpolates as
PostgreSQL does — the values at `floor` and `ceil` of `f·(n − 1)` in the
call's order, `lo + t·(hi − lo)` — with `t` and the interpolation each a
fused multiply-add (PostgreSQL's results as its arm64 build computes
them; an x86-64 build rounds twice).  `width_bucket(x, low,
high, count)` is PostgreSQL's over doubles (its steps, its errors:
2201G) and over decimals (exact: `floor(count·(x − low) / (high − low))
+ 1` in wide integers), integers taking the doubles'; `width_bucket(x,
bounds)` counts the array's lower bounds at or below `x`, any ordered
type.  `histogram(x, low, high, count)` is the `count + 2` counts of
`width_bucket`'s buckets (below the range first, past it last),
`histogram(x, bounds)` the `len + 1`; counts combine, so a histogram
aggregates in parallel.

**Sketches** (`stablehash`, `hll`, `ddsketch`, `topk`, §M14.27 S6).
Approximate only by name, each within a stated bound and fixed in size.
A sketch keeps hashes from `stablehash` — xxHash64 (seed 0) of a value's
key encoding, so equal values hash alike in any form (`1.0`, `1.00`) and
the hash is the same on every machine and version: a format, unlike
`fasthash`'s per-process seed.  `approx_count_distinct(x)` is
HyperLogLog++: sparse (the set of 25-bit hash prefixes with their ranks,
near exact) up to 4096 prefixes, then 2¹⁴ registers (16 KiB, a standard
error of 0.81 %), read by Ertl's improved estimator — `+`, `*`, `/`, `√`
only, no bias tables, so an estimate is the same bits everywhere.
`approx_percentile(x, f)` (`approx_quantile`, `f` a fraction or an
array) is DDSketch: buckets of a factor `(1 + α) / (1 − α)` (α = 1 %),
found by DDSketch's cubically interpolated logarithm (exponent plus a
cubic of the significand) — a quantile within `α` of the value at rank
`⌊f · (n − 1)⌋`; at most 2048 buckets a sign (about 17 decades at 1 %),
the smallest magnitudes folded into the least kept past that; zero, the
infinities and NaN counted apart and ordered as SQL orders them.  Its
error is relative to the value, so on data far from zero (timestamps,
`1e9 + …`) a bucket spans millions and `percentile_cont` is the one to
use.  Both merge by maximum or by adding counts, and a sketch is a
function of the values it saw — their order, the workers, row or column
storage do not change its bytes (tested as a law in every executor).  As
values: the registered types `hll` and `ddsketch` (text form their
canonical bytes in hex, casts to and from `bytea`), made by `hll_agg(x)`
and `ddsketch_agg(x [, α])`, merged by `hll_merge` and `ddsketch_merge`,
read by `hll_count` (`hll_cardinality`), `ddsketch_quantile(s, f)` and
`ddsketch_count` — a rollup keeps a day's sketch and merges a month from
them.  `approx_top_k(x, k)` and `approx_top_k_counts(x, k)` are the
most frequent values and their counts, ties to the least value:
Misra–Gries counts in the mergeable form (exact until more than `2C`
distinct values, `C = max(1024, 8k)`, then the `(C + 1)`-th greatest
count taken from all), each count low by at most `(n − Σ counts) / (C +
1)`; exact and order-free while `x` has at most `2C` distinct values,
otherwise the same in every run of a plan (its states merge in the
morsels' order: it is not `order_free`).

**Sampling** (`sample`, §M14.27 S7).  `FROM t TABLESAMPLE BERNOULLI (p)`
or `SYSTEM (p)`, `p` a percentage, optionally `REPEATABLE (seed)` —
PostgreSQL's grammar and error codes (`2202H` a percentage outside 0–100
or NULL, `2202G` a NULL seed, `42704` another method, `42809` on a CTE
or a view).  The binder puts a filter over the table's scan, so the
sample composes with everything a scan does (columns, pushed-down
predicates, partitions).  With `REPEATABLE`, a row is in the sample when
`stablehash` of its primary key (all its columns without one), seeded
by the seed's bits, falls below `p / 100` of the hash space: the same
rows on every run, worker count, executor, version and machine, in row
and column storage alike, and a smaller `p`'s sample within a larger
one's.  Without it, each row is taken with probability `p / 100` from a
per-thread SplitMix64 seeded from the database's random source — a new
sample each statement.  `SYSTEM` samples rows as `BERNOULLI` does (no
block of storage is skipped yet).  `hash_unit(key [, seed])` is the same
hash as a `double precision` in `[0, 1)` — `WHERE hash_unit(id) < 0.8`
a training set and `>= 0.8` its test set, stable everywhere.
`random()` is PostgreSQL's, a double in `[0, 1)` from the same
per-thread generator.  Both draws are volatile but parallel-safe
(`ScalarFunction::parallel_safe`, PostgreSQL's `PARALLEL SAFE`; by
default a function is unless it is volatile): their calls do not depend
on one another, so a scan sampled without `REPEATABLE` runs on every
CPU.
`reservoir_sample(x, n [, seed])` returns `n` of the non-NULL values
(all of them when fewer) as an array, every set of `n` equally likely:
Li's Algorithm L, the reservoir `ANALYZE` samples with (`sample::Reservoir`),
seeded by `seed` (0 by default); reservoirs from the workers merge by
drawing without replacement how many values each gives (from the rows
each saw), so the result is uniform and the same every run of a plan —
not `order_free`, its gaps computed with `ln` and `exp`.  `n` is 1 to
10⁶ (`22023` otherwise).

**Drift and tests** (`drift`, §M14.27 S8).  Two samples of one column
told apart by a boolean `side` — `false` the reference, `true` the
sample compared (an integer 0 / 1 converts); a row with either `NULL`
is left out, and a side without rows gives `NULL`.  Named as scipy and
scikit-learn name their counterparts, with their answers.
`ks_test(x, side)` is the two-sample Kolmogorov–Smirnov test
(`ks_2samp`): `{statistic, p-value}`, the statistic — the largest gap
between the two empirical distribution functions, ties stepping
together — found in integers (`max |a·n − b·m|` over `m·n`, rounded
once); the p-value exact while neither side has more than 10,000 values
(the share of random interleavings that leave the band, by the
lattice-path recurrence, the outside counted directly so a small p
keeps its digits), past that the Kolmogorov distribution at
`(√e + 0.12 + 0.11/√e)·D`, `e = m·n/(m + n)` (Stephens; scipy's
`asymp` takes the finite-sample distribution — at 15,000 a side 0.4134
where this gives 0.4144).  `auc(score, label)` is the area under the ROC curve,
`label` true for the positives (`roc_auc_score`): the Mann–Whitney rank
sum, ties counted half, in integers.  `psi(x, side [, bins])` is the
population stability index over `bins` (10; 1 to 10,000) bins of equal
frequency in the reference — the edges the reference's values at ranks
`⌊k·m/bins⌋`, a value in the bin of the edges at or below it, ties in
one bin — `Σ (q − p)·ln(q/p)`, an empty bin's share counted as 10⁻⁴
when the other side's is not.  These three keep each side's values as
the ordered sets do (`quantile::Doubles`, `work_mem`, spilling,
combined from the workers) and walk both in ascending order once, the
compared side's distinct values held in memory up to half of `work_mem`
and read back from scratch space past it.  Over categories (any type,
equal by the key encoding): `js_divergence(x, side)`, the
Jensen–Shannon divergence of the two sides' distributions in base 2 (0
to 1; scipy's `jensenshannon(p, q, base=2)` squared), and
`chisq_test(x, side)`, Pearson's χ² test of homogeneity on the 2 × k
table (`chi2_contingency`, Yates' correction at one degree of freedom):
`{statistic, p-value, degrees of freedom}`, the p-value the regularized
upper incomplete gamma function (series below `a + 1`, Lentz's continued
fraction above, `ln Γ` by Lanczos).  Their counts are a map per group,
at most `work_mem` of distinct values (`54000` past it: bin first with
`width_bucket`), summed in the values' order, so neither result depends
on the rows' order.  The ordered sets' 8-byte keys are sorted by an LSD
radix sort (`quantile::sort_keys`): a byte a pass, the bytes every key
shares skipped, the standard library's sort for fewer than 4096 keys or
more than six differing bytes.

**`SUMMARIZE`** (`summarize`, §M14.27 S8b).  `SUMMARIZE t` or
`SUMMARIZE <query>` (DuckDB's statement) returns one row a column of
the source: `column_name`, `column_type`, `min` and `max` (as text, for
numbers, text, enums, dates and times), `approx_unique`
(`approx_count_distinct`), `avg` and `std` (numbers), `approx_q25`,
`approx_q50`, `approx_q75` (`approx_percentile`, numbers), `count` (the
rows) and `null_percentage` (two decimals) — DuckDB's columns, except
that its approximate quartiles `q25` … are named `approx_` here, as
nucleus names everything approximate.  It is one aggregate query over
the source (`SELECT count(*), count(c0), approx_count_distinct(c0),
min(c0)::text, … FROM (<source>) AS summarized(c0, …)`), so one scan
of every column, in parallel, its result turned into rows; a read (the
MCP tool `summarize_table` runs it).  Not yet a `FROM` item.

**`DESCRIBE`** (§M14.16 M6).  `DESCRIBE <statement>` binds the statement
without running it and returns a row for each parameter (`kind`
`parameter`, its `position`, its `type` — the one its place gives it, as
the extended protocol's describe does; `NULL` when nothing tells) and for
each result column (`column`, `position`, `name`, `type`, `nullable`):
what `nucleus codegen --queries` reads (§8.37).  A column is `nullable =
false` only when it is known never to be `NULL` (the binder's
`ScopeCol::not_null`): a `NOT NULL` column read as it is — through
subqueries, CTEs, inner joins and `GROUP BY` keys, not on the side an
outer join pads (`LEFT`: the right; `RIGHT`: the left; `FULL`: both) —,
`RETURNING`'s, a non-`NULL` literal, `count`, an `ORDINALITY`; a set
operation's column when every branch's is; else `true` (an expression, an
aggregate over no rows, a scalar subquery: may be `NULL`).  A statement
that does not check fails as it would (`42703`, `42P01`, …); a
`DESCRIBE` of a write writes nothing.  `nucleus`'s own (PostgreSQL has
none; MySQL's `DESCRIBE t` describes a table).

**Columns** (`prune`, §M14.11).  Before a query runs, its plan is walked
from the top with the output columns wanted, each node adding what its
expressions read (an uncorrelated subquery's none of the row: it runs
once — only its operand's; a correlated one's the columns of the row it
reads — TPC-H Q16's `ps_suppkey NOT IN (SELECT …)` had every column of
`partsupp` decoded, its comments too: one worker 162.9 → 143.3 ms); a
scan then decodes only the columns needed — the rest
read as NULL, skipped in the encoding without being built (an out-of-line
value not even fetched), and a row's encoding not read at all past the
last column wanted (`count(*)` reads none of it).  A row table's scan
whose first step is a filter decodes the filter's columns first and the
other columns wanted for the rows it keeps only (*late
materialization*, `BatchSource::next_batch_tested`): `SELECT * … WHERE
url LIKE '%x%'` builds its hundred columns for the few rows that match.
It runs when the other columns cost — one of variable length, or four
or more, a decimal counting as two — and stops once more than half of a scan's first two batches
pass; a filter that fails has its rows decoded whole, to fail or be
decided a row at a time as before.  A column table's scan does the same
by segment run: the filter's columns decoded (a dictionary's codes
where the filter tests them on its entries), the rows tested, and the
other columns read for the rows kept — a value at a time from the
segment's stored column when at most a sixteenth are kept, else whole
and gathered (ClickBench Q23 on column tables, ten workers, 109 → ~10–20
ms).  Otherwise a row table's batch decodes
each row where the store keeps it (`KvChunks::visit`: the leaf held, the
value in its cell, not copied into a chunk first — a row over 256
bytes copied alone first, `WIDE_ROW`, as a wide row's column found by
walking its encoding misses the cache); a row with a value
stored out of line is taken back and read by chunk (its value fetched
from the store, which a visit does not read), as is a scan merging side
areas or the transaction's own writes.  An expression with a correlated
subquery needs the columns of the row it reads; `DISTINCT`, set
operations, CTEs and recursion need every column.  Subqueries' own plans decode only
their columns too (a correlated index lookup into a column table, say,
decodes the two columns it reads, not the segment's every one).  In a
query, a correlated subquery's result is kept by the values it reads of
the rows around it (each level's): a row with the same ones reuses it —
`WHERE l_quantity < (SELECT 0.2 * avg(…) WHERE l_partkey = p_partkey)` runs
once per part, not per line — unless it calls a volatile function or reads
a table function (results of up to 1 024 rows, 65 536 per subquery).  A grand total (an aggregate without `GROUP BY`) keeps one state,
hashing no key.

**Batches** (`vector`, §M14.20).  A table scan by the primary key (or of
every row) and the filters and projections above it run as a *pipeline*,
a batch at a time: a vector per column — integers, doubles and booleans
typed, with a `NULL` mask; decimals of one scale their mantissas
(`Vector::Dec`: a column store's decimal segment as stored, a row table's
numeric column when its rows share a scale — 64-bit while each fits,
`Mantissas::Narrow`, so a cached decimal column takes half the memory,
else 128-bit; the kernels read either, widening as they go, §M14.20 W5);
other types a
value per row; a column nothing
reads a `NULL` constant — and a selection of the rows still in play.  The
first batch is 64 rows, each next one twice the last, up to `batch_size`
(default 1024; `SET batch_size = 0` runs everything a row at a time).
Rows are decoded from the stored encoding straight into the vectors.
Expressions are evaluated a batch per call: kernels for integer and
double arithmetic and comparisons (an integer widened against a double,
as a row widens it), decimal `+`, `-`, `*` and comparisons on the
mantissas (an integer a decimal of scale 0; `+`, `-` and comparisons at
the larger scale, `*` at the sum — `Decimal`'s rules, a result past 38
digits failing on a row in play; a comparison whose raising would
overflow compared value by value; a 64-bit column against a constant
that fits 64 bits by the integers' comparison kernel), text and `char(n)` comparisons (a `char(n)` side
without its trailing blanks, as a row compares it) and `LIKE` whose only
wildcard is `%` (at the ends: a prefix, suffix or substring; within too:
its parts found in order, each after the last — `'%special%requests%'`;
substrings searched for by their first and last bytes, 32 places at a
time), `IN` lists of constants over text, `char(n)` and integers (in a
hash set past eight; other lists value by value, over the operand and the
items only), comparisons of dates, times and timestamps of one kind,
`AND` / `OR` / `NOT` (a filter's `AND` narrows the rows a term at a
time: each term over the rows no term before it held FALSE for — where
a row's `AND` evaluates it, so a term's error is raised where a row's
is — and a row a term held `NULL` for dropped at the end; issue #2:
TPC-H Q6 −8.6 %), `IS NULL`; an uncorrelated scalar, `EXISTS` or
`ARRAY` subquery once (its rows are cached for the statement), an
uncorrelated `IN (subquery)` as the list of its rows; function calls
through the function's batch kernel when it has one
(`ScalarFunction::call_batch`, §8.12: `substr` over text and `char(n)`
with constant positions), else casts and calls a value at a time over
the batch's vectors; `CASE` a branch at a time — each `WHEN` over the
rows no earlier one took, its `THEN` over the rows it takes, `ELSE` over
the rest, so each row evaluates what it would alone; an expression of
constants (an operator, cast or immutable call of constant operands, an
`ARRAY[0.5, 0.95]` of literals) once per batch, as a constant vector —
not a value per row; anything else
(correlated subqueries, decimal `/`, `ILIKE`, …) a row at a time, each
row holding only the columns the expression reads (a long text it does
not read is not copied).  A row at a time, `Expr::eval` takes
its common nodes (columns, literals, parameters, operators, `IS NULL`)
itself and the others in a function of their own (`eval_other`), so each
node of a row's expression takes a small frame (480 bytes, not 1.7 kB).
Text is a column of offsets and bytes
(Arrow's layout), `char(n)` the same as stored (blank-padded), a vector
of its own from row and column storage alike; dates and times their
integers (a date compared with a timestamp as microseconds, the date at
midnight, as a row's comparison has it).  The kernels
(`nucleus-kernels`) are dense loops over every position of a batch,
written so the compiler vectorizes them and compiled once per CPU level —
AVX2 and AVX-512 on x86-64, chosen at run time by feature detection;
NEON, the baseline, on AArch64 — what can fail (an overflow, a division
by zero) coming back as a mask the executor checks on the rows in play.
Each has a scalar reference; `crates/sql/tests/kernels.rs` runs every
kernel at every level the CPU has against it, on edge values, and the
references against the SQL layer's own definitions.  Grand totals over a
whole batch sum and compare integers in a kernel (exact, in two 32-bit
halves); group keys hash through a seeded multiplicative hash.  `AND` and `OR` evaluate their right side
only on the rows the left one leaves undecided.  Aggregates over a
pipeline are vectorized when none has `DISTINCT` or `ORDER BY` (most
`DISTINCT` calls the optimizer makes two groupings, §8.6): group
numbers by key — one integer key by a direct index while the keys lie in
a range of up to 65 536 values (the range found as they come, grown
twofold), hashed as an integer past it; any other key by a salted table
(`keytable`, DuckDB's: slots of a group's number and the upper half of
its key's hash, so a slot of another salt is passed over unread), the
row's key hashed and compared from the batch's vectors as they are — no
key built to look a group up, only a new group's —, and each
aggregate fed a batch at a time through `Aggregate::grouped()` — the
built-ins' states a column each, of the kind the aggregate and its
argument need — a value for `min`, `max`, `bool_and`, `bool_or`, an
exact sum and a row count for a `sum` or `avg` of integers or of
decimals at one scale (their mantissas added), else a general state a
group, which such a sum becomes when it meets another scale or kind —,
updated in place from typed vectors — or row by row
through its accumulators; past `work_mem`, rows of new groups go to
partitions as below.  A pipeline whose output becomes rows (for a sort,
a join, the client) runs vectorized only when it filters.  The result is
the row-at-a-time one, errors included: a batch whose evaluation fails is
run again a row at a time — the rows before the first failing one, then
its error, so a `LIMIT` that ends first still ends without it.  Under a
limit on the rows read (a token's ceiling) a statement runs a row at a
time, since batches read ahead.  `EXPLAIN ANALYZE` shows each node of a
pipeline with its rows (times include the inputs').  The test kit's
scripts run with batches of the default size, of 3 rows and with none
(`crates/sql/tests/slt.rs`); `crates/sql/tests/vector.rs` compares the
three on chosen, failing and random queries.  Integer `sum` and `avg`
accumulate exactly (128 bits), so a sum overflows only when its result
does, whatever the order.

**Parallelism** (`vector`, `parallel`, §M14.20).  A pipeline's scan
(not one of a single key of a unique index: a row at most) splits into
morsels at the KV's split points (`split_points`), run by
worker threads — up to `parallel_workers` (default 0: as many as the
database's CPUs, `Kv::parallelism`; 1 turns it off; the simulation
offers one) — each with its own execution context over the
transaction's shared reads (`KvTxn::shared`) and the statement's
ambient state (who runs it, its time, its budget and deadline).  An
aggregate's morsels are aggregated apart and their partial states
combined in key order (`GroupAccumulator::partial` / `combine`, a
capability: an aggregate without it — `string_agg`, whose separators
belong to rows — runs in one pass).  Many groups (16 384 partial ones or
more) in no order of their keys are merged on the workers too: each
morsel splits its groups into 64 parts by their keys' hashes, and each
part is merged on a worker (ClickHouse's two-level tables) — the rows
then put in the order a single pass first saw them, the first error by
that order (a combining one before any finishing one).  All of it within
`work_mem` (DuckDB's radix-partitioned aggregation): the running morsels
share half of it, a share each — past its share a morsel writes its
groups' partial states to scratch space, part by part, and goes on with
an empty table —, a morsel done keeps its groups in memory only while
those kept fit in the other half, and a part reads a morsel's spilled
groups back before those it kept, so each group's place and the errors
are those of a merge in memory.  Merged rows past half of `work_mem` in
all come a part at a time, each part's in the order first seen, those
that did not fit beside the others from scratch space.  When every
aggregate is order-free (not `array_agg`, not `string_agg`), a worker
keeps one table across the morsels it takes, unless its second morsel
shows its groups do not recur (then each morsel's table is handed over
as before); a group's rank is its morsel and its place in it, a merge
takes a group's least, and the merged groups are finished in rank
order — a single pass's order whichever worker took which morsel.
Groups in key order are merged as §8.6 says.  The builtin states pass between workers compactly: `count` an
integer (its own accumulator, a count a group), `min`, `max`,
`bool_and`, `bool_or` their value, a `sum` of no doubles its value (or
its integer sum's bytes), an `avg` of no doubles the pair of its rows
and that; what a group's states take counts against `work_mem` as each
accumulator says (`GroupAccumulator::group_bytes`: 24 bytes for such a
sum, 32 for a value, 8 for a count); a group's accumulators grow by half again, not
a group at a time, and a single integer key is found and placed in one
probe.  A pipeline whose output becomes rows
runs in rounds of a morsel per worker, each round's rows given in morsel
order (a morsel's rows held for its round: once they pass its share of
`work_mem` and are eight times the rows it read — a join that multiplies
them — it and the morsels after it run on the statement's thread, their
rows given as they come) — one that only projects, too, unless a `LIMIT` stops it within
65 536 rows (`vector::SERIAL_ROWS`: then it streams on the statement's
thread, a round's morsels would read more; the limit marks the chain
below it) — a filter counts there only if it drops rows: one whose
conditions are all the scan's key range's own (`Access::serves`: `k >=
$1` over a scan from `$1`) does not.  So the result is a single pass's — groups in the order first
seen, rows in key order, the first error the one a single pass meets, a
`LIMIT` stopping after the round it needs.  `UPDATE` and `DELETE` find
their rows the same way (vectorized, in parallel when they can be) when
the table is keyed by a primary key — each row's key computed from its
values; a policy, or a table keyed by hidden row ids, scans row by row.
A `DELETE` that needs no more of a row than its key — a row table with
a primary key and nothing derived from its rows (no secondary index, no
referencing foreign key, no embedding column, no column's type being
changed, not partitioned), no policy, no `RETURNING`, and no value
stored out of line in its snapshot (one `first` of the table's chunks;
a row another transaction made long since conflicts with that write) —
scans only the key's and the filter's columns and deletes by the keys
(`dml::deletes_by_key`, issue #7).  Sums of doubles and reals are
exact (`fsum::ExactSum`, §M14.27 S1: Neal's superaccumulator — the sum
as an integer in units of 2⁻¹⁰⁷⁵, in 32-bit chunks held in 64-bit
words, only the chunks touched kept; an addition or subtraction is three
integer additions, `add_product` adds x·y exactly — the significands'
106-bit product from one 128-bit multiplication, added as five chunks;
a long sum — past 16,384 additions — also keeps Neal's *large*
accumulator over a window of 256 exponents: a bin per exponent field,
each value's significand one integer addition into its bin, and a
product split by `fma` into its rounded value and its error (both exact
doubles where its bits lie at or above 2⁻¹⁰⁷⁴), the bins folded into
the chunks every 1,024 additions and before any read — a read (a
running sum's, after every row) folding into a copy of the chunks only
the bins added to since the last fold, a bit each (gh #32), not the
whole sum copied with its 256 bins;
the result rounded once to nearest even from the integer;
a worker's state passed as bytes — the chunks carried, all but the top
in four bytes, without the zeros at either end — and added from them
without building a state), so they do not depend on the order either;
`avg` of doubles is the exact sum divided by the count and rounded once
(`ExactSum::mean`), not the rounded sum divided (PostgreSQL's, which
rounds twice).  So do the moments (`moments`, §M14.27 S2): `var_samp` / `variance`,
`var_pop`, `stddev_samp` / `stddev`, `stddev_pop`, `skewness`,
`kurtosis`, one `GroupAccumulator` for all, combinable, its state the
row count and the power sums.  Over doubles Σx … Σx⁴ are `ExactSum`s,
each power added exactly (x² one `add_product`; x² = h + l by a fused
multiply-add, then x³ as h·x + l·x and x⁴ as h² + 2hl + l²), so
the central sums are exact integers — C₂ = nΣx² − (Σx)², C₃, C₄ — formed
in `bigint::BigInt` (sign and magnitude, base 2³², only at the end) and
rounded once: the variance as C₂/(n(n−1)) rounded from the integer
quotient and its remainder; the standard deviation the square root of
that; skewness √(n(n−1))/(n−2) · C₃/C₂^1.5 and kurtosis
(n−1)((n+1)C₄ − 3(n−1)C₂²)/((n−2)(n−3)C₂²) from the exact numerators,
NULL below 3 (4) rows or with no spread, as DuckDB's.  Over integers and
decimals the variance and standard deviation are PostgreSQL's
`numeric_stddev_internal`: Σx and Σx² exact in `bigint::Wide<8>`
(512-bit two's complement, no allocation a row), at the inputs' largest
scale; the result at PostgreSQL's scale (`select_div_scale`: 16
significant digits, at least twice the input's), half away from zero,
the root an integer square root — the same digits, up to `numeric`'s 38
(beyond: 22003, where PostgreSQL prints 39).  The two-variable
aggregates (`regression`, §M14.27 S3) — `corr`, `covar_pop`,
`covar_samp`, `regr_slope`, `regr_intercept`, `regr_r2`, `regr_count`,
`regr_avgx`, `regr_avgy`, `regr_sxx`, `regr_syy`, `regr_sxy`,
PostgreSQL's, arguments `(y, x)`, doubles — keep n and only the sums
their result needs of Σx, Σy, Σx², Σy², Σxy (`ExactSum`s; integers read
from their vectors without a `Value` each), so Cxx = nΣx² − (Σx)², Cyy
and Cxy = nΣxy − ΣxΣy are exact integers, and each result is one ratio
of them rounded once (`moments::ratio`, Knuth's long division in
`BigInt::div_big`); `corr` the root of the exact Cxy²/(CxxCyy), rounded
once (`moments::sqrt_ratio`: the floor of the root of the floor is the
floor of the root, exact only if both steps were).  PostgreSQL's rules:
a row with either value `NULL` left out; `NULL` without rows, for
`covar_samp` with one, and where x does not vary (and y, for `corr`);
r² 1 for a horizontal line; `NaN` where an infinite or `NaN` input
enters.  Not in parallel: an enclosing row (a correlated
subquery's own plan), `EXPLAIN ANALYZE`, a volatile function or a
subquery the workers cannot run in the pipeline (below), groups in key
order past `work_mem` in a morsel, or merged on the statement's thread
past it (then the single pass partitions).  The buffer pool reads a
missing page without holding its lock, so workers reading cold pages do
not wait on each other; its shards and frames take a cache line each
(128 bytes), and a hit is counted in its shard, so workers finding pages
do not write one line (a lookup's every descent starts at the same
root).

Subqueries where workers evaluate (`expr::ready_subqueries`): an
uncorrelated one runs once on the statement's thread first, its rows
cached and given to the workers; one that reads a volatile function or
fails keeps the work on one thread, which meets it where a single pass
would.  A correlated one runs on the workers for each row, as it would
on the statement's thread, when the statement is a query (nothing it
runs writes), no rows it inserted into a column table are held unstored
on the thread, and the subquery reads only the row it runs for (not one
further out) and nothing that differs by thread or run — no volatile
function, no table function, no CTE, recursive CTE's work table or
catalog view, its own subqueries included (PostgreSQL's rule for a
correlated `SubPlan` in a parallel plan, the check recursing into it).
A filter or projection whose subquery runs for each row over rows that
are not a pipeline's — a join's (TPC-H Q20: a condition with a
correlated subquery stays above a semi join) — runs on worker threads
the way an index nested loop's lookups do (`exec::OnWorkers`, below):
its input read in blocks, each block's pieces evaluated on the workers,
the rows given in the input's order, its error where a single pass
would stop, and none from rows a `LIMIT` stops short of.

**Memory** (`spill`, §M14.11).  What an operator holds is bounded by
`work_mem` (`SET work_mem = '256MB'`, or the database's setting; default
64 MiB): past it, the rest goes to scratch space — the KV contract's
`scratch()` (§6.1), files in the data directory's `scratch/` — and is read
back.  Sorts sort records in chunks, each kept in memory while the
sort's chunks fit in `work_mem` and written to scratch space past it,
then merge them by key ranges (`sorter`, below; ties keep the input's
order) — under a `LIMIT` (a sort right below it), only the rows
it takes and skips, kept in a heap of that many once twice as many
came (`spill::Top`, PostgreSQL's bounded sort) while it fits, a row turned away by one
comparison, and the full sort past `work_mem`; materialised CTEs, recursive CTEs' rounds and results,
and the rows a write collects before writing (`INSERT … SELECT`,
`UPDATE`, `DELETE`, rewrites) are kept in memory up to the limit, the
rest in a run; writes then apply them 4096 rows at a time.  Index builds
sort their entries within the same limit (§8.7, *Index builds*).
Table functions stream (`generate_series` makes its rows as they are
read).  Hash aggregation, `DISTINCT`, `UNION` and `INTERSECT` / `EXCEPT`
keep their groups, the rows seen, or the right side's counts in memory up
to the limit; past it, rows of new groups (rows not yet seen; both sides
of a set operation) go to 32 partitions by a hash of their key, each
taken in turn after the input — a partition too large splits again, up to
four levels — so no aggregate's state ever leaves memory, and each
partition holds every row of its keys.  Joins stash their right input:
in memory, a hash join probes it by key and a nested loop reads it all
for each left row (a full join marks the right rows matched and gives
the rest after); past the limit, a hash join is a grace hash join (both
sides partitioned by key, each pair joined in turn — a right side still
too large splits again; rows with a NULL key match nothing, coming out
padded for LEFT and FULL) and a nested loop reads the right side once per
`work_mem`'s worth of left rows (a block nested loop, the matched right
rows of a full join in a bitmap) — as a grace hash join's partition does
when four splits leave it too large (one key's rows); its rows are given
as they are found, never gathered (`BlockJoin`: a `LIMIT` stops it, and
a join of 30,000 rows on a dozen keys no longer writes 2.4 GB of scratch
space for its `count(*)`).  A recursive `UNION`'s rows seen are a hash
set up to the limit (by the executor's own hash, `fasthash`, as
`DISTINCT`'s and an aggregate's `DISTINCT` arguments are — SipHash was a
fifth of a breadth-first walk's time, gh #45; its rows charged to the
statement's budget 64 at a time); past it the same 32 partitions, each a list of runs:
a round's rows go to their partitions as they come and, at its end, each
partition's are checked against the runs it holds, the new ones given
(to the result and the next round) and added as a run of their own
(`exec::Seen`) — a 2,000,000-row walk's peak +432 → +225 MB under 4 MB,
its time unchanged; under the default 64 MB +5 %, 240 MB less.  Still
held whole: the validated reads of a transaction (§5.2), and a recursive
query's table `USING KEY` (one row a key; a round's rows themselves
spill).
Subqueries run per row when correlated, once per execution otherwise
(cached in the execution context) — unless unnested into a join (§8.6).
Their rows are kept by which subquery it is (`SubPlan::id`, made by the
binder and kept by copies), a correlated one's by that and the outer
values it reads — not by the address of its plan: a scan copies its
filter while it runs (once per partition), and a dropped copy's address
went to the next, whose subqueries could lie the other way round.
A **hash join whose left side is a pipeline** (a scan, its filters and
projections) and whose right side fits in work_mem runs vectorized: the
right rows hashed once (`vector::JoinTable`, its keys found as a
grouping finds its groups — `keytable`: one integer key in `IntKeys`, a
direct index over a narrow range; other keys in `KeyTable`, a probe's
key hashed and compared from the batch's vectors with no key built; two
integers as a pair in the executor's own hash, `fasthash` —; each key's
row numbers side by side in one array, no allocation per key), the left side's keys evaluated a batch at a time
and probed — the batch's lookups all first, then its output, so lookups
that depend only on their keys overlap their cache misses (what
prefetching does in a hash probe; no `unsafe` prefetch instruction), no
key built for a lookup — on worker threads,
morsels of the left scan in key order, when it is large — with the rows,
their order and errors of the row-at-a-time join; a condition that is just
the integer keys' equality is not checked again per row.  When the right
side is a pipeline too, the workers collect it — morsels in key order,
their rows and keys' values joined in order, so the table is a single
pass's — a column at a time (`columns::Columns`: an array a column, typed
while its values are of one kind — an integer 9 bytes, not a `Value`'s
32 —, no allocation per row), unless it passes work_mem (then it is
stashed, and spills).  A right side that is not a pipeline (a join's
output, a group's) is gathered in columns the same way, its keys then
evaluated — after every row, as when stashed —, and probed as above;
once the columns pass work_mem, the rows gathered so far and the rest
are stashed instead.  **Joins inside pipelines**: an inner, left, semi or
anti hash join whose left side is such a pipeline is itself a step of
it (`vector::Step::Probe`), so joins over joins, and the grouping, sort
or projection above them, run as one pipeline, on the workers' morsels
of the lowest scan.  Before it runs, `vector::prepare` makes each join's
table in turn — outermost first, as the row-at-a-time join runs its
right sides —, with its key filter; the workers' contexts get the
tables (`Ctx::join_tables`), which drop once the pipelines that probe
them are made.  A probe step joins a batch into a batch: each left row's
matches in the table's order, its columns gathered from the left batch
and from the table's columns (`Columns::gather`), a left join's
unmatched rows with `NULL`s, a semi or anti join's rows by the
selection alone; an `on` beyond the keys is evaluated over every
candidate pair at once, and an error there runs the batch again a row
at a time, so the rows before it and the error are the row-at-a-time
join's.  A right side past work_mem is stashed, the pipeline above it
does not run as one, and the row-at-a-time join takes the stashed rows
and the tables made above them (`vector::take_built`) — nothing runs
twice.  Not with an enclosing row (a correlated subquery's plan, which
runs again per row); a recursive CTE's term makes its tables each
round.  **Key filters** (`keyfilter`): once an inner or
semi join that hashes its right side has that side in hand — narrowed by
a filter, a join or a group, not a whole table — the integer values of
each key go into a filter (their least and greatest; the values
themselves when 64 or fewer, else a Bloom filter, a word a key, three
bits in it) for the table scans below the probe side that key's column
comes from (through projections, filters, sorts, partitions and the
joins that keep their rows: not a limit, a group, the padded side of an
outer join).  The scan drops a row whose key no right row has, before
its own filter — that row would leave at the join —, and a column store
skips the segments whose least and greatest values miss the keys'
range.  The filter is made in every executor alike (a row at a time,
by batches, on workers, past work_mem), so their rows and errors agree;
an error on a row only the key filter drops does not come.  `EXPLAIN
ANALYZE` marks the scan `(join key filter)`.  A **sort** (`sorter`,
§M14.27 S4·sort) takes each row and its keys as one record of bytes:
the keys *normalized* — each a byte placing a `NULL` first or last, then
its index encoding (`encoding::encode_key_value`), a descending key's
bytes inverted, so the records' bytewise order is the keys' —, then the
keys' values and the row's (the scratch codec).  A record is a few dozen
bytes where a row of values is hundreds, and two compare by their first
eight bytes as an integer, then by `memcmp`.  Where a key column holds
values whose encoding does not order as the comparison does (intervals,
enums, registered types, arrays) or of two kinds (a `UNION`'s integers
and doubles), records compare by their key values.  A sort of a
pipeline runs a sorter a morsel on the workers (keys a batch at a time);
a sorter fills a chunk of records (`work_mem` shared by twice the
workers), sorts it stably and keeps it — in memory while the sort's
chunks fit in `work_mem` (`sorter::Budget`), else in scratch space with
every 128th record's key as an index.  The merge cuts the keys into
ranges by splitters sampled from the chunks (their indexes, on disk),
finds each chunk's share of a range by binary search (or through its
index), and merges the ranges on worker threads, two a worker ahead of
the reader, their rows given in order; ties go to the earlier chunk —
the morsels' order —, so the order is a single pass's stable sort.
Under 32 768 rows, or on one worker, one heap merge streams.  Under a
`LIMIT` each morsel keeps its own heap of the rows taken, a row built
only when its keys enter it, and the heaps are merged the same way.
A sort is **not run** when its input is already in its order
(`optimizer::sorted`): a table is read in primary-key order — a row
table's tree, a column table's segments and delta merged, a parallel
scan's morsels in key order —, through filters and projections, so an
`ORDER BY` of a prefix of the key, ascending, is that order (the key is
never `NULL`; ties, in a stable sort, keep the input's order — the
key's — too; past the whole key, further keys change nothing), for keys
of kinds whose encoding orders as `ORDER BY` does.  A key column the
scan's range pins by an equality of its prefix has one value in every row
it reads: an `ORDER BY` of it is passed over, in either direction, and
the order goes on past it, through projections that leave it out too
(`ORDER BY at` after `sensor = 's1' AND day = …` on the key `(sensor,
day, at)`, gh #44; a range of `IN (…)` values pins nothing).  `ORDER BY id LIMIT
10` then reads ten rows.  The order **reversed** — every key `DESC` —
under a `LIMIT` (and `OFFSET`) of constants taking at most 1,000 rows,
on a row table, is a **backward scan** (`EXPLAIN`: `Index Scan
Backward`, as PostgreSQL's; gh #44): the key range, a primary or
secondary index's, `IN (…)`'s ranges in reverse, read last key first —
each next row `Transaction::last_before` the one before, the newest key
below among the store's versions and the transaction's own writes, read
as a `get` reads it (a deleted key, another's intent passed over).
Where it cannot tell so — the transaction's writes spilled, a committed
transaction's side area not yet resolved in the range, serializable
reads, a cluster's ranges (`KvTxn::scan_rev` is `None`) — the range is
read forward and reversed.  A row read backward is a descent each (~2
µs, a forward scan's ~0.1): past a thousand rows the sort wins.  Vector
pipelines, morsels and fragments decline it (row by row).  A projection left giving its input's rows as
they are is dropped (`optimizer::same_rows`).
An **index nested loop** (`JoinAlgo::Lookup`, `EXPLAIN`: `Index Nested
Loop`) runs its right side — a table's scan by an index on the join keys,
the left row's values as `Outer` references — once per left row (inner,
left, semi and anti joins).  A lateral item's join is one too (`EXPLAIN`:
`Nested Loop (per row)`), its right side any plan; the optimizer's
passes keep it whole (not reordered, no semi join moved into its right
side) and the column pruning keeps the left columns it reads.  It runs on worker threads when it can — a
lateral item's right side too, where it is a scan (by a key range or an
index method's ranking, `Access::Method`) under filters, projections, a
sort and a limit, each worker running it whole for its left rows (a
worker's statement work is not shared out again: `budget::workers` is 1
on a worker, whose transaction gives the index methods the shared reads
and the database's instance, `parallel::SharedTxn`): the
left rows read in blocks (256 at first, each next twice the last, up to
16 384), a block cut into pieces the workers look up over the shared
reads, the pieces' rows given in the left rows' order — a single pass's
rows, and its error where it would stop (`exec::OnWorkers`, which a
filter's or projection's subqueries share, §8.5 "Subqueries where
workers evaluate").  A block starts `√(rows · cost / start)` threads at
most — the least of `k · start + rows · cost / k` — with a row's cost
measured as it runs (`exec::RowCost`, gh #31): while it is not known, a
block's first rows run on the calling thread, timed one by one, until
they took a thread's start in all (at least three, their median the
cost, so that a row the system paused counts as no more than one) or one
took 250 µs alone (a costly row's block waits for no other); then rows
on one thread, and the workers' pieces by their own time (their start
left out), keep it current, averaged.  A thread's start is taken at 20
µs (measured 10–17 on an idle machine).  The cost is kept with a
session's kept plan, by the node's address, so the next run starts with
the threads its rows want.  So a recursive query's small rounds of cheap
lookups (each round a block, a lookup 2 µs) run on the calling thread,
and four `JSON_TABLE` rows over 2 MB documents (70 ms each) or a lateral
nearest-neighbour search (850 µs a row) get every worker; a pipeline's
lookup step takes its batch the same way.  (Before, a lookup's cost was
assumed, `exec::threads_for`'s `√(rows / 5)`, which it still is where
nothing measured it.)  Not under `EXPLAIN ANALYZE`, for an enclosing row,
for a lookup or condition with a volatile call or a subquery the workers
cannot run (`vector::parallel_safe_in`), or while a statement on the
thread holds rows it inserted into a column table unstored (only that
thread's reads see them).
Where its left side is a pipeline (a scan through filters, projections
and hash joins' probes) the join is that pipeline's step
(`vector::Lookup`, as a probe is): each left row of a batch looked up as
above, the rows given made a batch again — so the steps above it, and an
aggregate over it, run on the workers with the scan, morsel by morsel
(same conditions; `exec::lookups_parallel_safe`).  A lateral table
function (`JSON_TABLE`'s rows, `json_path_query`, `generate_series`,
`unnest`, …) is such a lookup when it says it is a function of its
arguments alone (`TableFunction::parallel_safe`, false unless a function
says so): each left row's call runs on a worker.  A lookup's own scan,
by its one key value, runs a row at a time (`vector::rows` declines a
scan by an enclosing row's key: a pipeline made for each lookup cost
more than its few rows) — and where it reads by a key equal to the left
row's values, its range open beyond them (the whole primary key, a
prefix of it, or a secondary index's columns: `exec::KeyLookup`), not
even that: the key is encoded from the left row once and its rows read —
the whole primary key's one row by the storage's `get`, any other key's
range as the scan reads it — the scan's filter and projection applied
to them, no plan built (the right side's plan is built for a left row
after all where a value is not its key column's type exactly, under
`EXPLAIN ANALYZE`, for a validated read, or with a hash join's key
filter on the scan).  A pipeline with a lookup step is cut into morsels
as small as two leaves' rows (`KvRead::split_points_fine`, where others
take 64 leaves at least): a lookup costs a hundred times a row's read,
so a left table of a few thousand rows runs on the workers once rather
than starting the lookups' threads batch by batch — unless its range
cuts into fewer morsels than there are workers (a few leaves of wide
rows, as 1,000 rows of 1536-dimension vectors are: four morsels kept 4
of 10 workers busy), when its batches' lookups are spread on the
workers instead (gh #31).  On a probe of 20,000
keys into 2,000,000 rows they took a primary-key join from 46 to 24 ms
on one worker and 27.5 to 7 ms on ten (PostgreSQL 18's index nested
loop: 27 ms, not run in parallel), a secondary index's from 52 to 38 ms
on one and 28 to 13 on ten (PostgreSQL's: 31) (PLAN.md, the perf
phase's reads by key, steps 2 and 3).
A **semi join** gives each left row some right row matches, once; an
**anti join** each left row none matches (a NULL key matches nothing, so
its row comes out of an anti join); both give only the left's columns,
by hash, grace hash or block nested loop like the others.  Where the left
side is the smaller by estimate (half the right's or less) a hash join
hashes it instead (`EXPLAIN`: `Hash Join (left hashed)`): the right
pipeline probes the left rows' table a batch at a time, on worker threads
when large, marking the rows it matches; then the left rows in order,
those marked (semi) or not (anti).  A probe gives at most four batches'
rows at a time (`vector::probe_limit`, 4,096 at least): a batch's left
rows whose matches pass it wait for the next step (a pipeline keeps them,
the last part first, before it reads on) — a join that multiplies its
rows gives them as the row-at-a-time join does, never a batch's matches
all at once (DuckDB's probe gives a vector and keeps its place;
PostgreSQL's a tuple): a self-join of 60,000 rows on 12 values held 1.8
GB, now 32 MB, and runs 10 % faster.  Expressions use three-valued logic,
checked integer arithmetic (`22003`), division by zero (`22012`).

### 8.6 Optimizer (`optimizer`)

Predicate pushdown (through projections, into join sides, outer-join safe;
a condition with a correlated subquery stays above a semi or anti join,
which only drops rows — an uncorrelated one runs once and goes below; an
`OR` across both sides of an inner join pushes down to each the OR of its
branches' conjuncts on it, when every branch has one, the `OR` itself
kept; a scan's filter holds each conjunct once), WHERE conjuncts into join conditions — the conjuncts every
branch of an `OR` has taken out of it first (`(a AND b) OR (a AND c)` is
`a AND (b OR c)`; not volatile calls or subqueries), so a join condition
repeated in each branch joins —, hash joins on equality conjuncts,
access paths: primary key or index with an equality prefix and a range on
the next column — or, on the column after the prefix, `IN (…)` of up to
1,024 constants (gh #42): a range a value, read in the key's order (a
value twice, or `NULL`, read once or not at all; one value is an
equality), the range on the column after it kept in each
(`Access::Key::any`, `exec::key_ranges`; PostgreSQL's `= ANY` with an
index descent a value) —; the filter always stays, so an access path only narrows.
A condition whose correlated subquery reads this row's columns goes only
where they all are, and moving it (a join side, a reordered join, through
a projection) rewrites the subquery's references with it.  A scan
filter's comparisons with constant expressions compare with their values,
computed when the plan is made (`o_orderdate < DATE '1993-07-01' +
INTERVAL '3' MONTH` with `1993-10-01 00:00:00`; not volatile calls,
parameters or subqueries): estimated from the histogram, checked against
a segment's least and greatest, and not computed per row.

**Unnesting** (`unnest`): a `WHERE` or scan-filter conjunct `EXISTS (…)`,
`NOT EXISTS (…)` or `x IN (…)` becomes a semi or anti join with the
subquery's rows — one pass over each, hashed on the correlation's
equalities — when the subquery's rows do not depend on the row
(uncorrelated `IN`), or when it reads one table or a CTE's rows (under
projections, `DISTINCT`, sorts) and refers to the row only in its
filter's top-level conjuncts, which become the join condition — a CTE's
rows are made once a statement however often they are read, so the join
never costs more than the subquery run per row (`EXISTS (SELECT 1 FROM d
WHERE d.id = t.id)` over a walk's rows and 200,000 rows: 2.4 s → 1.4 ms);
not a derived table's, whose run per row may look its tables up — unless
it ends in `LIMIT` / `OFFSET`, which no condition passes (each run would
make all its rows).  The right side keeps only
the columns the condition reads.  Once the inner joins are ordered, each
semi and anti join moves down among them, as far as the columns it reads
allow and while the rows it meets there are no more (a subquery filtering
one table filters it before the joins that multiply it, after those that
narrow it; without statistics, as deep as it goes).  A comparison with a
scalar subquery aggregating one table's rows that match the row — TPC-H
Q20's `ps_availqty > (SELECT 0.5 * sum(l_quantity) FROM lineitem WHERE
l_partkey = ps_partkey AND l_suppkey = ps_suppkey …)` — becomes, after
the semi and anti joins, an inner join of the rows with the table's on
those equalities, grouped by the row's columns, the comparison on each
group's value (Galindo-Legaria and Joshi's Apply removal; Neumann and
Kemper's unnesting): when the row's columns compared are its own key (a
primary key, through filters, projections, semi and anti joins:
`eager::unique`), the aggregates give NULL over no rows (`sum`, `avg`,
`min`, `max` — not `count`) and the value stays NULL with them
(arithmetic; division by a constant other than zero), so a row nothing
matches, which has no group, is dropped as its NULL comparison would
drop it.  Otherwise the subquery stays, its results kept by the values
it reads (TPC-H Q17's, whose part repeats over its lines).

**Narrow rows** (`narrow`, last): the columns nothing above a join reads
are cut from its inputs by projections, every reference above moved with
them, so a join copies only what is used.

**The output after the limit** (`postponed`, last; §M14.21 T8b): under
`LIMIT`, a projection below the sort has its expressions the sort does
not order by — not columns or constants — computed above the limit
instead, the sort carrying the columns they read (PostgreSQL's
`make_sort_input_target`, which does it for expensive or volatile ones
only): `SELECT id, ts_headline(…) … ORDER BY ts_rank(…) DESC LIMIT 10`
computes ten headlines, not one a match, and a value of a row the limit
drops is never computed (nor its error raised).  A projection right
above the limit takes the expressions in.

**Index nested loops** (`lookups`): a hash join whose right side is an
analyzed table's scan becomes an index nested loop when an index (the
primary key or a secondary one) leads with the join keys and the lookups
cost less than hashing the table — each lookup counted as 55 rows of a
scan, each row a secondary index finds 60 more (its fetch; measured on
TPC-H, §M14.12 V3, the lookup again in §M14.33 R4), against the table's rows read once; a column table's
lookups count 1.2 times as much and its rows scanned a quarter (its
scans read batches of the columns wanted, its lookups segments' values);
the rows a lookup reads are all of its key value's, whatever the filter
keeps — a semi or anti join's stop at the first match.  An inner join
may look up its left side instead (the columns put back in order above),
and so may a semi join whose right side has each key once (its columns
the primary key of the one table it reads, `eager::unique`): an inner
join then, each left row matching one right row at most, the left's
columns kept (PostgreSQL turns such a semi join into an inner one, its
inner side unique).  TPC-H Q20's subquery looks `partsupp` up by its
parts.
A lookup join's rows are estimated as the left side's times a lookup's.
Its condition drops its key equalities (`optimizer::without_keys`): the
right side's scan holds them in its filter, applied by its range or
checked on each row where the range cannot apply them (`Access::rest`),
so a join wanting no other column of the right rows reads none — a count
of matches by a secondary index reads its entries alone, no row fetched
(as PostgreSQL's index-only scan).  A scan by a secondary index wanting
only columns its entries hold — the primary key's, and the index's own
held by their values (not an expression's, nor in a taught ordering) —
reads them from the entries too, where their key encoding gives them
back as they were: integers, booleans, text, bytes, dates and times, not
a `real`, a `numeric`'s scale, a `char`'s padding or an enum's label
(`exec::FromEntries`; no visibility map needed: the entries are
versioned as the rows are).  A lookup's range of a secondary index is
read by one descent of the store's tree, the entries of the leaf it ends
in taken in place, each user key's newest version at the snapshot
(`Transaction::scan_few`, 64 at most; the rest, where there is more, a
scan's from past the last) — none of a scan's buffers, cursor or
refills (gh #20).  An adaptive join's
lookups want the left columns read above the join and by their own
condition, not its hash keys (`prune`).

**Adaptive joins** (`adaptive`, last, after narrowing): an inner hash
join whose left side such an index could look up keeps that plan beside
the hash join's (`plan::Adaptive`; `EXPLAIN`: `Hash Join (…) or lookups
up to N rows`), N the right rows below which the lookups cost less.
The join makes its right side first, as a hash join does (on the workers,
gathered, or stashed); with at most N rows they look the left side's
table up, each right row outside (an index nested loop, its rows put
back left columns first), the left side never scanned; with more, the
hash join runs.  A right side estimated larger than it is — TPC-H Q18's
`HAVING sum(l_quantity) > 300`, a third of the orders by estimate, 57 in
fact — then costs what the right estimate would have (Oracle 12c's
adaptive plans, SQL Server 2017's adaptive joins).  The rows are the hash
join's, in the right rows' order; the choice is the same in every
executor (`vector::prepare` makes it for a pipeline, `exec`'s join
otherwise).  Not where the left side reads an enclosing row.
A recursive query's step joining its last round to a table is made one
(PLAN.md §M14.34 G1): `lookups` leaves the hash join whose right side
reads the round (`binder::reads_work_table`) rather than looking the
table up for a round estimated at a constant, so each round chooses —
few rows look the table up, many hash the round and scan the table
once — and a round's rows, at hand (`exec::is_round`), are counted
before a table is made of them.  A 2,000,000-row tree walked whole:
3.0 s → 0.68 s (PostgreSQL 18's index nested loop: 1.30 s); its small
walks still by lookups, as fast as before.  A join reading a recursive
query's rows is one too, for the same reason (`optimizer::rows_unknown`:
the estimate a guess) — the walk's 2,000,000 rows joined to the table by
its key hashed, not looked up 2,000,000 times (2.4 → 0.74 s; PostgreSQL
2.5 s) —, and a semi join over them (`IN`, `EXISTS`) where nothing past
its keys tells their rows apart: each distinct key looked up once, a
left row given once (2,047 rows' `IN` 20 → 7 ms).  Other semi joins keep
their estimated plans: TPC-H Q18's, made lookups, left the join above it
without its pipeline (146 → 164 ms on column tables).

**Parallel aggregates in key order**: grouped by (at least) the leading
column of the primary key a scan reads in order, the morsels' groups meet
only at their edges — the groups of a morsel's first and last prefix —
so each morsel finishes the others itself, on its worker, and hands over
only its edges' partial states, merged in the morsel order (TPC-H Q18's
`GROUP BY l_orderkey`, 1.5 million groups: 600 → 240 ms).  A million
groups do not have to fit in `work_mem` at once (they would, merging into
one table, and the run fell back to one thread partitioning); a group
that fails to finish is the one a single pass finishes first.

**Eager aggregation** (`eager`; Yan & Larson): a grouping by a join's
left key — the key of the left side's single table, its primary key —
whose aggregates read only right columns and cannot fail
(`Aggregate::infallible`: `count`, `min`, `max`, `bool_and`, `bool_or`)
is computed on the right side first, by its join key, and then joined:
`c LEFT JOIN o … GROUP BY c.id` becomes `c LEFT JOIN (SELECT cid,
count(…) FROM o GROUP BY cid)`, a group a customer through the join
rather than a row an order (TPC-H Q13, 367 → 111 ms on column tables).
A left row no right row matches gets what its aggregate gives for the
padded row (`count(x)` 0, `count(*)` 1, `min(x)` `NULL`).  It holds when
the join is inner or left on key equalities only, the right side has at
most half as many groups as rows, and the join keeps at least half of
them (else its key filter narrows the right side more cheaply than a
grouping of all of it); an inner join is tried both ways round, and
through a projection of columns.  Not for a unique index (its `NULL`s
repeat) or an aggregate that can fail (the right rows no left row
matches are aggregated too, and their error would come where the join
gave none).

**`DISTINCT` over a key left out** (`distinct::needless`): a call's
`DISTINCT` over a column that is its table's primary key of one column,
read by a scan through filters, sorts, limits and projections (no join,
which repeats rows), is dropped — the values are distinct already (as
SQL Server simplifies `COUNT(DISTINCT key)`); not over a `real` or
`double precision` key.  The statistics suite's `count(DISTINCT id)` on
ten million rows 806 → 90 ms.

**`DISTINCT` inside aggregates as groupings** (`distinct`, §M14.20 W6):
`SELECT g, count(DISTINCT x), sum(y) … GROUP BY g` is aggregated twice —
by `g, x`, the other aggregates giving their partial states
(`partial sum(y)` in `EXPLAIN`), then by `g`, the `DISTINCT` one fed
each `x` once and the others combining the partial states (`combined
sum`) — so both are the vectorized, parallel grouping within
`work_mem`, where a `DISTINCT` call kept a set of values a group, a row
at a time on one thread (ClickBench Q4, `count(DISTINCT UserID)`, 558 →
15 ms).  It holds when the `DISTINCT` calls share their arguments, no
call has an `ORDER BY`, every aggregate's result is the same in any
order of its rows (`Aggregate::order_free`: not `array_agg` or
`string_agg`), the others have partial states and the input is a
pipeline (a scan through filters and projections — over a join's rows,
a row at a time, the two groupings would only hash each row twice:
TPC-H Q16 127 → 192 ms); the result is the set's, `NULL`s and errors
included.  Over hash joins the pipeline probes — known only when it
runs, its tables built — the executor groups twice itself when every
call is `DISTINCT` over the same arguments and order-free
(`vector::distinct_aggregate`: the distinct rows by the vectorized,
parallel grouping, then a batch at a time by the group; TPC-H Q16 on
ten workers 100.7 → 80.2 ms).  `NOT IN` stays a subquery (its NULL
semantics are not an anti join's); so do correlated scalar subqueries.
`EXPLAIN` prints the plan (columns as `#n`); `EXPLAIN ANALYZE` runs it
too (§8.13).

### 8.7 Writes, constraints and sessions (`dml`, `session`)

Writes collect their rows first, then write (no Halloween problem).
Constraint errors: `23502` NOT NULL, `22001` too long, `23514` CHECK (a
NULL check passes), `23505` duplicate key, `23503` foreign key; `42804`
wrong assignment type (assignment converts within numbers, within dates
and timestamps, and from or to text).
`CREATE INDEX` backfills (and refuses existing duplicates for `UNIQUE`).

**`ADD COLUMN`** (issue #18, step 4) reads no row when the rows stored
before can take the new column's value as theirs: with no default (a
column that may be `NULL`: they read `NULL`), or a default the same for
every row — immutable, of a type whose stored value is the value itself
(booleans, numbers, text, `char`, `bytea`, dates and times) — without a
`CHECK` or `REFERENCES` of its own.  The default's value, made once, is
kept in the table's record (`Table::missing`, by the column's place in a
stored row): a row stored with fewer values than the column's place reads it there — in
the row decoder (`large::read_some`), the vectorized one, and a column
segment written before (`column_store`); a row written after holds its
own; a later `SET DEFAULT` changes neither.  No row read, no row is a
premise of the commit: a write committed meanwhile under the old
definition stored a row that reads the value as the others do, so no
write to the table makes the change fail.  Otherwise (a volatile
default — `random()`, `now()`, a sequence —, a check, a foreign key, `NOT
NULL` without a default) every row is rewritten, its default made for it
(a volatile one's values differ from row to row, as in PostgreSQL) and
the row checked.  The design is PostgreSQL 11's fast `ADD COLUMN` (a
non-volatile default kept as the attribute's missing value).

**`DROP COLUMN`** (issue #18, steps 2b and 2c) of a table stored in
rows, in columns or in both (not partitioned, a memory store or a chunk
table, no column's type being changed) reads and rewrites no row: the column
leaves the definition, its place stays in the stored rows
(`Table::gone`, the places ascending, record version 28).  A row is
stored with a value in every place — `NULL` in a dropped column's, for a
row written after (`Table::to_stored`) — and read by places, the dropped
ones taken out (`large::read_some`, the vectorized decoder by each
column's place, `Table::stored_at`).  A dropped column's value stored out
of line keeps its chunks until its row is rewritten or deleted (a delete
reads the stored row for them); its indexes' entries are removed after
the drop commits, as `DROP INDEX`'s.  No row read, none is a premise: a
write committed meanwhile under the old definition stored a row in the
old places, which read as the others.  The places go when the rows are
written again whole — a `DROP COLUMN` or a type change that rewrites
them (`Table::compact`); the online type change (`… CONCURRENTLY`, the
fallback of one meeting writes) is refused while rows keep a dropped
column's place, its transactional form compacting them.  A column
copy's segments (`column`, `row,column`) hold each column by its place
in a stored row too (`column_store::place`: the chunk's key, the
segment's list of columns, its cache entries, its zone-map bounds), so a
dropped column's chunk stays in the segments written before, passed
over, and goes when a merge writes them again; its delta store's rows
are rows.  The
design is PostgreSQL's `attisdropped` (a dropped attribute stays in the
tuples, as its documentation describes `DROP COLUMN`).

**DDL over a table's rows** — an index built, an `ADD COLUMN` that
rewrites them, a `DROP COLUMN` that does, `ALTER COLUMN … TYPE`, `SET NOT NULL`, `ADD CONSTRAINT` — makes
the rows as its snapshot has them a premise of its commit
(`dml::rows_are_premise`: the table's whole key range validated, at any
isolation level).  A write the table's validated definition does not
stop — one that commits before the DDL, under the old definition — would
otherwise keep no entries in a new index, break a new check, `NOT NULL`
or foreign key, miss a new column's default, or keep a dropped column;
instead the DDL's commit fails (`40001`), an autocommit DDL running again
(up to ten times) and then seeing the write.  On a table written without
pause such a DDL can fail every time; the forms that work in parts of
their own do not: an index built online (below), `ALTER COLUMN … TYPE …
CONCURRENTLY` and storage conversions (§M14.20).  A statement run alone
falls back to one of them when its transaction met a write (issue #18):
`CREATE INDEX` and `ADD [CONSTRAINT name] UNIQUE (…)` to an index built
online, `ALTER COLUMN … TYPE` to a type checked online (below) or a
conversion online, and `SET NOT NULL` and `ADD [CONSTRAINT name] CHECK
(…)` to a constraint checked online.

**Constraints checked online** (`validating`, issue #18, step 3): one
transaction records the constraint as being validated
(`Table::validating`: `NOT NULL` of a column, or a check) — from then on
every writer obeys it (`23502`, `23514`; a check bound with the table's
own), its transaction reading the table's record validated, so one begun
before fails and runs again — then one read-only snapshot, taken after,
holds every row written without obeying it and is checked whole
(`23502` "contains null values", `23514` "is violated by some row"), and
a last transaction makes the constraint the table's.  A row that breaks
it abandons it: the record cleared, the statement failing with what was
found.  While one is validated the table's other changes wait
(`55006`); one cut short is taken over by the same statement run again
(in its transaction or online), else abandoned by the maintenance
thread or a restore.  It is PostgreSQL's `ADD CONSTRAINT … NOT VALID`
followed by `VALIDATE CONSTRAINT`, made one statement that needs no
lock, and F1's write-only state for constraints.

**Indexes built online** (`online_index`, issue #18): `CREATE [UNIQUE]
INDEX CONCURRENTLY name ON t (…)` — and a `CREATE INDEX` run alone whose
build in one transaction failed over a write committed under it (it is
built online then, instead of again) — builds the index while other
sessions write the table, in transactions of its own; not inside a
transaction block (`25001`); it returns when the index is ready.
First the index joins the table's indexes *being built*
(`Table::building`, after the others in the table record): every writer
— whose transaction reads the table's record validated, so one begun
before fails `40001` and runs again — keeps its entries as any index's,
a unique one refusing a duplicate it sees (`23505`), while queries and
the planner do not see it (`nc_catalog.indexes.is_ready` is false).
Then every row's entry is written a part at a time in primary key order
(`retype::in_parts`: a part that meets a writer runs again smaller): a
part reads its rows validated, so it commits only if they stayed as it
read them, and a row's entry may be there already — its writer's — or,
in a unique index, another row's: a duplicate, which fails the build.
Last, one transaction moves the index among the table's indexes.  A row
written after the first step has its entry from its writer, one written
before from the part that read it.  The one entry a writer may meet that
is not its row's is a unique index's, of another row with the same value
before the build finds the duplicate: so a writer removes a unique entry
of an index being built only when it is its row's, a look validated
(`dml::drop_entry`; a build's entry written after the writer's snapshot
fails it, where a removal would have met the build's write).  A failed
build (a duplicate, the statement's timeout or cancel) removes the index
and its entries; `DROP INDEX` of one being built stops its build
(`55006`).  While an index is built, other changes of the table's
definition wait (`55006`).  A build cut short by a crash leaves an index
being built — written, not read; running the statement again finishes
it, and so does the server's maintenance thread
(`online_index::resume_all`); a restore builds it with the table's other
indexes.  Not built online (`0A000` for `CONCURRENTLY`, the one
transaction's build for a fallback): an index method's index, a
partitioned table's or a partition's, a memory store's, and a table
whose column's type or storage is being changed.  The design is
PostgreSQL's `CREATE INDEX CONCURRENTLY` (an index first committed as
kept by writers and not read, then filled, then made valid) and F1's
online schema change (Rae et al., VLDB 2013: a write-only state between
absent and public); here no second pass over the rows written meanwhile
is needed — each part's rows are a premise of its commit — and no wait
for older transactions — the validated table record turns them away.
**`DROP INDEX`** (and `DROP CONSTRAINT` of a unique one) changes only the
table record in its transaction: the index's id joins the table's
*dropped* list (`Table::dropped`, record version 25), and its entries
are removed after the drop commits, a part a transaction
(`online_index::clean_dropped`: by the session after the statement or
the block's `COMMIT`, by the maintenance thread for a drop cut short);
then the id leaves the list.  Deleted in the drop's own transaction, the
entries met every concurrent writer of the index's keys (`40001`).  The
integrity check and backups know the dropped ids; a restore leaves their
entries out.
`crates/sql/tests/online_index.rs` builds indexes on a twin table in one
transaction and online, with writes between the parts, duplicates
written or resolved meanwhile, other changes refused, a crash at thirty
points, and writes that do not pause, on row, column and LSM tables.

**Index builds** (`dml::IndexBuild`, §M14.20 W2) — a new index's
entries, and every index's when `ALTER … TYPE` or a key change rewrites
a table's rows — are gathered, sorted and written in key order.
`CREATE INDEX` reads only the index's columns, in up to 1024 parts of the
table (`split_points`) scanned a round at a time on the statement's
workers, and computes only that index's keys.  The entries lie in one
buffer — keys and primary keys side by side, no allocation per entry —
with, per entry, its place and its key's first sixteen bytes past the
index's prefix (which every entry shares) as a number, on which most
comparisons end (PostgreSQL's abbreviated keys, DuckDB's normalized-key
prefix).  Up to `work_mem` (shared by the indexes built at once) they
are sorted in memory by a sample sort: dealt into as many buckets as
the statement has threads by ranges of those numbers (bounds from a
sample), each bucket sorted on a thread of its own, the buckets in
order with no merge after; past it each `work_mem`'s worth becomes one sorted run
of byte records in scratch space (`spill::Run::push_record`; a large
run's records laid out on the workers, a few MiB each, written in
order), and the
runs are merged by a heap of run positions, the keys left where they
are.  A unique index's duplicates are neighbours in that order — found
without a look at the tree (`23505`).  A large build (spilled, or 65,536
entries in memory, with workers) merges on a thread of its own, handing
the writer 1 MiB blocks of entries while it writes the ones before.  The
writes go to the index's
`fresh` range in key order: into the store as they come, without the WAL
(D16, §5.2), `apply_sorted` packing them into full pages — or, with
`--wal full`, through the write set, which keeps them as appends.

**Bulk load** (`copy`, §M14.11).  `COPY t [(columns)] FROM STDIN` loads
rows the client sends, in one statement: PostgreSQL's text format
(fields split by a tab, `\N` for NULL, backslash escapes `\t \n \\
\x41 \101 …`, `\.` ending the data) or CSV (`,`, `"` quoting — newlines
inside quotes are the field's —, an unquoted empty field NULL, `HEADER`
skipping the first line), parsed as the data arrives; or typed rows the
front end decoded (`ncp`'s batches, §10).  Each row is checked and stored
as an `INSERT`'s: defaults for the columns not named, assignment from
text, NOT NULL, lengths, CHECK, unique keys and indexes, row-level
security, the `INSERT` privilege on the columns; foreign keys a chunk of
4096 rows at a time.  A failing row fails the statement — nothing is
stored — with the data's line in the message (`… (COPY data, line 3)`);
`22P04` for a record with too few or too many fields.  It runs in the
session's transaction (or its own) and is never retried, its data having
been read; a load larger than the transaction's memory spills (§5.2), so
its size is not bound by memory.

`COPY` and `INSERT` build their rows through one builder
(`dml::RowBuilder`, §M14.20 W3): the target columns bound once, a text
field parsed straight to its column's type (`Value::from_text` — no
string per field for numbers, dates and timestamps; anything else as a
cast from text), the record's fields in one buffer, and when the fields
come in the table's column order the row built as they are read; then
the defaults, the checks and the policies.  `COPY` collects up to 4 MiB
of records and — when every default, check and policy is safe off the
statement's thread and the transaction can share its reads — parses and
builds them in parts of 2048 on the statement's workers (DuckDB's
parallel CSV reader, Instant Loading), a row table's rows encoded there
too (`TableStorage::encode_new`); the rows are stored in order on the
statement's thread, so a failure names the first failing line as a
serial load would.  Parsing and storing overlap (§M14.20 W3b): a parser
thread parses on the workers, reading through the writer's transaction
behind a lock (`nucleus_kv::Locked`), while the statement's thread stores
what was parsed; the chunks waiting to be parsed are bounded (4), the
parsed batches drained before each read.  `ncp`'s binary batches (§10)
are built into rows on the same parser thread.

Every insert — `INSERT`, `COPY`, an `UPDATE` moving rows between
partitions — stores through one batch path (`dml::insert_batch`): rows
handed over owned, routed to their partitions by bounds, their row ids
reserved per batch (`catalog::next_rowids`), their index entries and
foreign-key keys computed first, then handed to the storage
(`TableStorage::insert_batch`; by default row by row).  A foreign key's
keys are deduplicated by their encoding and checked once each.  The
first error in row order wins, and a statement failing on its own data
skips the foreign-key checks, so a bad record is reported before a
missing parent (PostgreSQL's order).  A column table (§8.15) takes an
ascending batch into its gathered rows at once when nothing stored lies
between its first and last key.  A front end without a client to read from refuses it
(`0A000`); `Session::run_copy(stmt, params, reader)` reads it from any
`Read`.  From a server-side file is not supported (the client sends
files).

**Upsert** (`INSERT … ON CONFLICT`, PLAN.md §M15 D2; PostgreSQL's
statement and meaning).  `ON CONFLICT [(part, …) [WHERE predicate] | ON
CONSTRAINT name] DO NOTHING | DO UPDATE SET col = expr, … [WHERE cond]`.
The *arbiters* are the unique keys the target names: the primary key or
unique B-tree indexes whose parts are exactly those listed — columns or
expressions, in any order (`42P10` when none is; an expression matches
an expression index's bound the same way) —, the one key `ON CONSTRAINT`
names (`t_pkey` or a unique index's name; `42704` otherwise), or with no
target every unique key (`DO NOTHING` only: `DO UPDATE` needs a target,
`42601`).  nucleus has no partial indexes, so a target's `WHERE` is
accepted and any matching index serves (as PostgreSQL lets a non-partial
index serve).  `INSERT INTO t AS a` names the table in the clause and in
`RETURNING`.  The proposed rows are built first (defaults, generated
columns, `CHECK`s and the insert policy's check, as PostgreSQL checks
them before looking for a conflict), then taken in order
(`dml::Upsert::run`): each arbiter's key of the row — the row key, or a
unique index's entry (none where a part is `NULL`: such a row conflicts
with nothing) — looked up in the transaction; none taken: the row joins
the batch being inserted (stored through `insert_batch`, 4,096 at a
time); one taken: `DO NOTHING` leaves the row out (it looks only
whether a key is taken, `dml::taken`: the row there is not read), `DO UPDATE` evaluates
`SET` and `WHERE` over the row there and the proposed row as `excluded`
(a column's name alone is ambiguous, `42702`, as PostgreSQL's), the
result checked as an `UPDATE`'s (`CHECK`s, unique keys, foreign keys,
the update policy's `WITH CHECK`) and written by the `UPDATE` path — the
batch inserted so far stored first, so the update's checks see it.  The
keys of every row the statement inserted or updated are kept: a later
row taking one is left out by `DO NOTHING` and refused by `DO UPDATE`
(`21000`, "cannot affect row a second time": the outcome would depend on
the rows' order).  `RETURNING` gives the rows inserted and updated, in
order; the count is theirs.  Privileges: `INSERT` on the columns
inserted, and for `DO UPDATE` `UPDATE` on the columns set and `SELECT`
on those read; row-level security: the row there must pass the update
policy's `USING` (`42501` otherwise, not skipped — PostgreSQL's rule).
A partitioned table's rows go to their partitions, an arbiter index
found in each by its parts (its name there is `name_partition`).
*Concurrent upserts* of one key: the second writer either finds the
first's row in its snapshot or does not; if not, its insert's key — row
key or unique entry — is written by both and the second to commit gets
`40001`, never `23505`: outside a block the statement runs again (up to
10 times, §8.7's sessions) and then updates the row; inside a block the
client runs the transaction again, as with PostgreSQL's `REPEATABLE
READ`.  (`tests/upsert.rs` races four writers on twelve keys, in every
storage and isolation level, and counts every update.)

`COPY t [(columns)] | (query) TO STDOUT [options]` (`copy::copy_to`)
runs the query (`SELECT columns FROM t` for a table) and writes each row
as a line in PostgreSQL's text format (a backslash before itself and the
delimiter, control characters escaped, `\N` for `NULL`) or CSV (a field
quoted when it holds the delimiter, the quote or an end of line, reads
as the `NULL` string, or is `\.` alone), `HEADER` naming the columns
first; the same options as `FROM`.  The lines go to the front end
through `Sink::copy_out` / `copy_line`: pg-compat sends them as
PostgreSQL's `CopyOutResponse`, `CopyData` and `CopyDone` (psql's
`\copy … to`, drivers' copy-out); any other front end gets them, by
default, as rows of one text column, `copy`.  To a server-side file:
`0A000`.

**Sequences** (issue #23).  `CREATE SEQUENCE [IF NOT EXISTS] name [AS
smallint | integer | bigint] [INCREMENT [BY] n] [MINVALUE n | NO
MINVALUE] [MAXVALUE n | NO MAXVALUE] [START [WITH] n] [CACHE n] [[NO]
CYCLE] [OWNED BY t.c | NONE]`, `ALTER SEQUENCE [IF EXISTS] name options
| RESTART [[WITH] n] | RENAME TO new`, `DROP SEQUENCE [IF EXISTS] name,
… [CASCADE]`; `nextval(name)`, `currval(name)`, `setval(name, n [,
is_called])`, `lastval()` — PostgreSQL's defaults, checks and messages
(`22023` for a bad option, `2200H` past a bound without `CYCLE`, `22003`
for `setval` out of bounds, `55000` for `currval` / `lastval` before a
`nextval` in the session, `25006` in a transaction read-only as declared;
the name read as `regclass` reads it).  A sequence shares the tables'
names (`42P07`).  Privileges: `USAGE` or `UPDATE` for `nextval`, `SELECT`
or `USAGE` for `currval`, `UPDATE` for `setval` (`GRANT … ON SEQUENCE`);
the maker owns it.  `DROP SEQUENCE` refuses while a default calls it
(`2BP01`), `CASCADE` drops those defaults; `RENAME` rewrites them.  DDL
never spends a value: a volatile default is bound, not evaluated, when a
table is made or a column's type or default changes, and a column added
with one gets each row's own value.  The definition is the catalog's,
transactional; the value is not, as PostgreSQL's — a value is handed out
once whatever becomes of its transaction, and takers never wait on one
another.  It lives in memory, shared by the database's sessions, exact
(`ALTER` makes no gap): what the store holds is a *reservation*, a value
no smaller in the sequence's direction than any handed out, written by a
transaction of its own before a value past the last one is handed out
— 32 values at first, doubling while reservations come within a second,
up to 4,096 (PostgreSQL logs 32 values ahead, `SEQ_LOG_VALS`).  After a
crash or a restart a sequence goes on past its reservation: values may be
skipped, never repeated.  `setval` and `RESTART` act at once, not with
the transaction (PostgreSQL's `RESTART` is transactional).  A sequence's
id comes from a counter advanced by a transaction of its own, so two
made at once never share one.  The definition and the privilege decision
are read through the session's catalog cache, the state kept by the
session: `SELECT count(nextval('s')) FROM generate_series(1, 1000000)`
281 ms (PostgreSQL 18: 194 ms), an `INSERT` of 200,000 rows keyed by one
141 ms (PostgreSQL 18: 229 ms).

**`serial` and identity columns** (issue #23).  `serial` / `serial4`,
`bigserial` / `serial8`, `smallserial` / `serial2` are `integer`,
`bigint`, `smallint` `NOT NULL DEFAULT nextval('t_c_seq')`, the sequence
(of the column's type) made with the table and owned by the column.
`GENERATED ALWAYS | BY DEFAULT AS IDENTITY [(SEQUENCE NAME s, sequence
options)]` is the same, the column `NOT NULL`, of `smallint`, `integer`
or `bigint` (`22023` otherwise), the column marked: an `ALWAYS` one takes
no value given — an `INSERT`'s (but `DEFAULT`) or an `UPDATE`'s or
upsert's `SET` (but `= DEFAULT`) is `428C9` — unless `INSERT …
OVERRIDING SYSTEM VALUE`; `OVERRIDING USER VALUE` ignores the values
given for identity columns of either kind.  `COPY` takes the values
given, as PostgreSQL's.  An identity column's default is its sequence's
(`SET` / `DROP DEFAULT`: `42601`), and its sequence is not dropped alone
(`2BP01`, `CASCADE` or not).  A sequence's name is `table_column_seq`,
with `1`, `2`, … after it when that is taken (PostgreSQL's).  A sequence
owned by a column (`OWNED BY`, `serial`, identity) goes with the column
or its table — `2BP01` if another table's default calls it, that default
dropped with `CASCADE` — and follows their renames; `TRUNCATE … RESTART
IDENTITY` restarts it.  `pg_get_serial_sequence(table, column)` names it
(`public.s`).  The definitions write an identity column `GENERATED …
AS IDENTITY (SEQUENCE NAME s options)`, a sequence another column owns
`ALTER SEQUENCE s OWNED BY t.c` after the tables; pg-compat shows
`pg_attribute.attidentity` (`a`, `d`) and `information_schema.columns
.is_identity`.  The table record (version 30 on) keeps each column's
identity after the rest: `0`, `1 <sequence>` (`ALWAYS`) or `2
<sequence>`.  `ALTER TABLE t ALTER [COLUMN] c ADD GENERATED ALWAYS | BY
DEFAULT AS IDENTITY [(options)]` makes a column one (`NOT NULL` already,
without a default: `55000` otherwise, `22023` not an integer); `SET
GENERATED ALWAYS | BY DEFAULT`, `SET option` and `RESTART [[WITH] n]`
(in any number, one after another) change it and its sequence; `DROP
IDENTITY [IF EXISTS]` makes it a plain column (`NOT NULL` kept), its
sequence dropped — `55000` on a column that is not one.  Not on a
partitioned table or a partition yet (`0A000`).

Sessions: outside `BEGIN` every statement is its own transaction, retried
up to 10 times on `40001` (with the KV contract's `back_off`); inside, the KV transaction starts with the
first statement (so `SET TRANSACTION` may follow `BEGIN`), an error moves
the block to *failed* (`25P02` until `ROLLBACK`; `COMMIT` then rolls
back).  Savepoints as PostgreSQL's: `SAVEPOINT name`, `ROLLBACK [WORK |
TRANSACTION] TO [SAVEPOINT] name` (the writes after it taken back, the
savepoints inside it gone, the block no longer failed), `RELEASE
[SAVEPOINT] name` (it and those inside it gone, their writes kept); a
name used twice means the newest; outside a block `25P01`, an unknown
name `3B001` (the block failed).  The block's savepoints before its first
statement are set on its transaction when it begins.  What a statement
read stays read: a serializable block validates it at `COMMIT` still.  `REPEATABLE READ`, `READ COMMITTED` and `READ UNCOMMITTED` all run
as snapshot isolation; `SERIALIZABLE` as §5.2.  `SET
default_transaction_isolation`; `SHOW transaction_isolation |
server_version | …`.

**At a past time** (§M14.14 TT2).  `BEGIN [READ ONLY] AS OF TIMESTAMP
expr` (also `AS OF SYSTEM TIME`, CockroachDB's words), `AS OF COMMIT n`,
or `SET TRANSACTION AS OF …` before the block's first statement: the
block's transaction reads the snapshot of the last commit at or before
that time (`Kv::snapshot_at`, §5.2) — read-only (`25006` on a write).
`SET read_as_of = '2026-11-13 10:00:00+00'` (or `'commit n'`; `RESET`
ends it) puts every following statement and block of the session there.
The expression is evaluated when the transaction begins, in a
transaction of its own (`now() - interval '1 hour'` works; a parameter
does not); a time in the future, NULL or a commit not positive is
`22023`; one before the retention by time (§5.2; the server's `--history`,
§9; how far back: `nc_catalog.history`), or with none set, `72000`
(snapshot too old).  The statement binds against the catalog as
it was then — the session's catalog cache serves only snapshots that
read the catalog as it was filled (`watched_as_at`) — so a table since
altered reads in its old shape and a dropped one is there; index
methods answer from their stored state at that snapshot (the text index
and HNSW, `tests/time_travel.rs`).

**A table at a past time** (§M14.14 TT3).  `FROM t AS OF TIMESTAMP expr`
(or `AS OF SYSTEM TIME`, `AS OF COMMIT n`, SQL:2011's `FOR SYSTEM_TIME
AS OF expr`; before the alias) reads one table at its own snapshot,
beside the present in the same statement: `SELECT … FROM t AS OF … JOIN
t …` compares, `INSERT INTO t SELECT … FROM t AS OF …` or `CREATE TABLE
t2 AS SELECT * FROM t AS OF …` restores.  The binder evaluates the
expression (`time_travel::snapshot`, as for a block), begins a read-only
transaction there, and binds the table against that snapshot's catalog
— its past shape, a table dropped since included — in a sub-binder of
its own (checked as the outer one is); the plan is `Plan::Past { at,
plan }`, which the executor runs in a transaction of its own at `at`
and materializes, as a CTE's rows (`EXPLAIN` shows `As Of commit n`) —
the whole table: the statement's filters and its indexes do not reach
into it yet, so an indexed lookup at a past time is a block's `AS OF`.
Privileges are the present's: a table that still exists needs `SELECT`
now; one dropped since is readable only to whom the past catalog's
grants allowed.  A CTE's name with `AS OF` is `0A000`.  `WITH` is a
reserved word (as in PostgreSQL), so it ends a table's alias.

### 8.8 Statistics and costs (`stats`)

`VACUUM` (PostgreSQL's options and tables accepted; the whole database
either way; not in a transaction block, `25001`) runs the KV's maintenance
(`Kv::vacuum`: versions no snapshot sees removed, committed intents made
versions, §5.2).  With `ANALYZE` — `VACUUM ANALYZE t`, `VACUUM (ANALYZE)
t, u` — it then analyzes the tables named, or every table when none is
named (`VACUUM (ANALYZE false)` does not); after a bulk load it is what
PostgreSQL's documentation advises there too: until a vacuum (the
server's runs when the database is idle) a load's spilled writes are
read through their transaction's status.

`ROTATE KEY data` (a superuser's; not in a transaction block, `25001`)
gives the database a new data key with it running (§9, *A new data
key*): the key custody's new key at once, what the old one sealed
sealed again by the maintenance thread.  A second one while the first
runs is `55006`; another purpose (`secrets`, `subjects`, `backup`) is
`0A000`, naming `nucleus keys <dir> rotate <purpose>`; a database in the
clear is `0A000` too.

`ANALYZE [table]` stores rows, and per column NULLs, distinct values and a
16-bucket equi-depth histogram — from every row of a table up to 30 000
rows, else from a uniform sample of 30 000 (reservoir sampling by Li's
Algorithm L — the gap to the next row taken drawn at once, about
k·(1 + ln(N/k)) draws for N rows rather than one each, from SplitMix64
seeded once from `Kv::random_bytes`: lineitem's `ANALYZE` 11.5 → 5.5 s;
NULLs scaled, distinct values by PostgreSQL's Duj1 estimator) — and its
`correlation` (gh #43, statistics version 3): how the values' order
follows the rows' as the storage keeps them, from −1 through 0 to 1, the
sample's rows taken in the order they were offered (a parallel sample's
parts in key order) and each value's rank set against its position
(Pearson's coefficient of the ranks, ties ranked by position: PostgreSQL's
`pg_stats.correlation`, as `compute_scalar_stats` makes it); the row
count is exact.  The storage samples (`TableStorage::sample`, offered
rows through `stats::Sample`, which builds a row only when it takes it):
a row table reads every entry but decodes only the rows taken, a column
table decodes a segment's columns only when the sample takes one of its
rows (§M14.20 W3b: `lineitem` 5.5 → 2.7 s in a row table, the column
load's `ANALYZE` 5.7 → 2.9 s).  On the statement's workers: a row
table's range is cut at its split points
(`TableStorage::samples_in_parts`) and each part is sampled on a worker
over the transaction's shared reads. The parts' samples are merged in
one pass (`sample::merge_uniform_many`): the count each part gives is a
multivariate hypergeometric draw over their row counts, then that many
are taken from each part's shuffled sample, so the merged sample is
uniform still and the count exact. The rows not taken are dropped on a
thread of their own. The columns' statistics are worked out a run of
columns a worker (TPC-H SF 1's `ANALYZE` 1.70 → 0.76 s, issue #4).  Selectivities: `=` 1/ndv, ranges from the
histogram (a column's lower and upper bound in one AND together: the
histogram between them, not each side's product), `IS NULL` the null
fraction, `IN` n/ndv, combined by AND/OR/NOT.  What the statistics cannot
estimate — `LIKE`, a distance below a bound, `id % 7 = 0`, any function
of a column — is counted on a sample `ANALYZE` keeps (§M14.12 V3; Oracle's
dynamic sampling, stored rather than read at planning): up to 1,000 of
its sampled rows, at most 1 MiB, under `00 04 <table id> 01`, read once
per planning and evaluated by the predicate itself (matches / rows, at
least half a row); a predicate with a subquery or a volatile call, one
that fails on a sampled row, or a table whose columns changed since
falls back to the defaults (`LIKE` 0.1, `NOT LIKE` 0.9, other
comparisons 0.33, the rest 0.5).  A condition an index method serves is
asked of the method first (`index_method::selectivity`, §8.12): the text
index tells `@@`'s share from its words' document counts (§8.19), where
the sample would analyze each kept row's text at every planning.  For analyzed tables the access path is the cheapest of a
full scan and every index: a scan of the table or of a range of its
primary key runs on the statement's workers (measured 5.9 times faster on
10, `scan_speedup`), a secondary index fetches its rows on one, each 12
times a scanned row (1.29 against 0.109 µs, `SECONDARY_FETCH`; gh #42); a
column table scans a row for a quarter (`COLUMN_SCAN`), fetches one by an
index for 30 (3.1 µs, `COLUMN_FETCH`), and its full scan reads only the
segments the scan's bounds on a column cannot rule out — the bounds'
share of the rows where the column's order follows the rows' (its
`correlation` ±1), all of them where it does not (0; `column_scan`, gh
#43),
`EXPLAIN` shows `rows=`, and chains of up to 8 inner joins are reordered by
dynamic programming (no cross products unless nothing connects; the
smaller input becomes the hash build side; a projection restores the
column order).  A join's equalities multiply their selectivities, except
several between the same two inputs whose columns on one side cover a key
of its table (the primary key, a unique index): those select 1 / its rows
(each row of the other side meets at most one), where the product would
take a join on a two-column key for nearly empty.

Columns are also counted together (§M14.20 V12), per group: the columns
of the primary key and of each index with two or more (an index's first
8), and each `CREATE STATISTICS`.  For every set of two or more of a
group's columns `ANALYZE` stores its distinct combinations (NULL a value;
Duj1 on a sample), and for each two its functional dependency's degree —
of the sampled rows whose value of one repeats, the fraction whose group
agrees on the other (a value seen once tells nothing of a sample; in a
whole table it determines).  Equalities of columns to values in one AND
are then estimated together: one row if they cover a key; else by the
chain rule, from a set counted together (1 / its combinations), each other
column given those before it — `combinations(T) / combinations(T and it)`
for the largest T counted with it, else the strongest dependency on one
of them (`degree + (1 − degree) · its own`, PostgreSQL's), else its own;
of the sets to start from, the likeliest outcome.  A join's equalities
between two inputs whose columns on a side were counted together select
1 / the combinations of the side with more; a `GROUP BY` of columns (and
a `DISTINCT`) makes, per table, its columns' combinations (counted, or
their distinct values multiplied), at most its input's rows.
`nc_catalog.statistics_objects`, `.column_groups` and `.dependencies`
show them.  Without statistics the rule-based plan is kept.

### 8.9 Tests

- The SQL layer's sqllogictest scripts live in the test kit,
  `crates/testkit/slt/*.slt` (one per area, numbered: basics,
  expressions, joins, aggregates, subqueries, indexes, constraints,
  transactions, plans, statistics, … through the types, roles,
  privileges, row-level security, tokens, access rules, protection and
  the analyzer),
  embedded in `nucleus-testkit` (`core_scripts()`) with its runner
  (`nucleus_testkit::slt`), so the client's tests and modules run them
  without reading files outside their folders.  `tests/slt.rs` runs them
  locally, `SLT=<name>` one of them.  The expected results of scripts
  12–18 were produced by PostgreSQL 16 (records marked `nucleus-only`
  excepted: concurrency, and what PostgreSQL does not do).
  `no_postgresql_without_pg_compat` checks that a session without the
  module sees nothing of PostgreSQL's catalog.
- `tests/encoding.rs`: key order and round trips, property-tested (every
  type).
- `tests/crash.rs`: random DDL and DML (in autocommit and in blocks)
  through `Session` on the simulation, with a crash at every I/O operation
  in both crash modes; after reopening, the state is the one after every
  statement that returned (or the one in flight) and `check` finds
  nothing.  `tests/format.rs`: the format record.  `tests/slt.rs` also
  checks that `now()` is the simulated clock and fixed within a
  transaction (`clock_timestamp()` is not).
- `cargo run -p nucleus-sql --example sql_script -- file.sql` prints the
  results of a script.

### 8.10 Foreign keys (`fk`)

A foreign key references the primary key or a unique constraint of a table
(itself allowed), with columns of the same types; MATCH SIMPLE (a row with
a NULL in its key references nothing).  Checks run at the end of each
statement, so a statement may insert a parent after its child, or swap
keys:

- **child side** — every inserted row, and every updated row whose key
  changed, must find its referenced row: a point lookup on the parent's
  primary or unique index;
- **parent side** — for every deleted row, or updated row whose referenced
  key changed (unless another row now holds the key), the referencing rows
  are found (through an index whose leading columns are the foreign key, or
  a full scan) and the action runs: `NO ACTION` / `RESTRICT` fail
  (`23503`), `CASCADE` deletes them or updates their columns, `SET NULL` /
  `SET DEFAULT` update them (a default must reference a row too).  Cascaded
  writes run the same checks, recursively.

Both lookups are validated reads (§5.2): an insert racing the delete of its
parent fails one of the two transactions at commit with `40001`, at any
isolation level, while children of one parent do not conflict with each
other.  PostgreSQL blocks on row locks instead.  Index the foreign key
columns: a parent-side check without such an index reads, and so
validates, the whole child table.  Not supported: deferrable constraints,
MATCH FULL.  `DROP TABLE` of a referenced table needs `CASCADE` (which
drops the referencing constraints); dropping an index a foreign key needs
is refused (`2BP01`).

### 8.11 System catalogs (`ncatalog`; `modules/pg-compat`)

nucleus's own catalog is **`nc_catalog`**: read-only views made from the
catalog when scanned (D13), registered by the built-in module (§8.12).

| Table | Rows |
|-------|------|
| `nc_catalog.schemas` | `name`, `description` (the session registry's schemas) |
| `nc_catalog.tables` | `table_id`, `name`, `columns`, `primary_key` (names), `has_row_id`, `indexes`, `checks`, `foreign_keys`, `referenced_by`, `key_prefix` (hex), `analyzed_rows`, `owner`, `row_security`, `force_row_security`, `comment`, `storage` (§8.15), `engine` (`btree` or `lsm`, §4.6) |
| `nc_catalog.storages` | `name` (the table storages registered, §8.15) |
| `nc_catalog.text_analyzers` | `name` (the text analyzers registered, §8.19) |
| `nc_catalog.partitions` | `table_name`, `partition`, `strategy` (`range`, `list`, `hash`), `key` (names), `bound` (`FOR VALUES …` or `DEFAULT`), `storage` (§8.16) |
| `nc_catalog.segments` | `table_name`, `segment` (id, hex), `rows`, `deleted`, `bytes` (encoded) — each segment of each `column` table (§8.15) |
| `nc_catalog.columns` | `table_id`, `table_name`, `position`, `name`, `type`, `nullable`, `default_expr`, `in_primary_key`, `comment`, `generated` (`stored`, `embedding`, or NULL), `generation_expr`, `model`, `model_version`, `next_model` (§8.24), `number` (the column's number: given when it is added, kept through renames, type changes and other columns' drops, never given again — gRPC's field numbers, §M16.6b P2) |
| `nc_catalog.indexes` | `table_id`, `table_name`, `index_id` (0 = primary), `name`, `columns`, `is_unique`, `is_primary`, `key_prefix`, `orderings` (per column, the taught ordering it is indexed in, or NULL), `method` (`btree` or a registered method's, §8.17), `opclasses` (per column, its operator class, or NULL), `options` (`name=value`), `is_ready` (false while it is built online: writers keep it, queries do not use it) |
| `nc_catalog.constraints` | `table_id`, `table_name`, `name`, `kind`, `definition` |
| `nc_catalog.foreign_keys` | `table_id`, `table_name`, `name`, `columns`, `referenced_table`, `referenced_columns`, `on_delete`, `on_update` |
| `nc_catalog.statistics` | `table_id`, `table_name`, `column_name`, `rows`, `nulls`, `distinct_values`, `histogram` |
| `nc_catalog.statistics_objects` | `table_id`, `table_name`, `name`, `columns` — each `CREATE STATISTICS` |
| `nc_catalog.column_groups` | `table_id`, `table_name`, `columns`, `distinct_values` — each set of columns `ANALYZE` counted together |
| `nc_catalog.dependencies` | `table_id`, `table_name`, `from_column`, `to_column`, `degree` (0–1) |
| `nc_catalog.orderings` | `type`, `name`, `mapping`, `used_by` (the indexes in it) |
| `nc_catalog.operators` | `symbol`, `left_type`, `right_type`, `function`, `source` (`distance`: a type's ability; `registered`: a module's; `taught`) |
| `nc_catalog.casts` | `from_type`, `to_type`, `function`, `context` |
| `nc_catalog.enums` | `type`, `label`, `position`, `sort_key` (hex) |
| `nc_catalog.roles` | `name`, `superuser`, `login`, `inherit`, `createrole`, `connection_limit`, `has_password`, `valid_until` |
| `nc_catalog.role_members` | `role`, `member`, `admin_option`, `condition` (a `WHEN` condition, or NULL) |
| `nc_catalog.access_rules` | `position`, `name`, `roles`, `addresses`, `front_ends`, `auth_methods`, `tls`, `action`, `read_only`, `as_role` (in order) |
| `nc_catalog.audit` | `seq`, `at`, `kind` (`login`, `ddl`, `statement`), `ok`, `code`, `session_user_name`, `user_name`, `client_addr`, `front_end`, `auth_method`, `tls`, `access_rule`, `detail` (NULL once an erasure blanked it), `hash`, `erasure` (the one that blanked it) (an administrator's; empty for others) |
| `nc_catalog.audit_chain` | `records`, `intact`, `broken_at`, `problem` (the chain walked) |
| `nc_catalog.erasures` | `erasure`, `at`, `session_user_name`, `user_name`, `tables` (text[], `'name: rows'`), `rows`, `scrubbed`, `found`, `audit_erased` — each `FORGET SUBJECT` (an administrator's all, a role's own; §8.29) |
| `nc_catalog.database_settings` | `name`, `value`, `is_set`, `default`, `description` (`ALTER DATABASE nucleus SET …`) |
| `nc_catalog.statements` | `user_name`, `query` (constants as `$n`), `calls`, `errors`, `total_ms`, `mean_ms`, `min_ms`, `max_ms`, `rows_read`, `rows_returned`, `model_calls`, `model_texts`, `model_cached`, `model_tokens`, `model_errors`, `model_ms`, `last_call` (statement statistics, §8.13; an administrator sees all, others their own; the model columns §8.27) |
| `nc_catalog.index_advice` | `table_name`, `columns`, `create_statement`, `statements`, `calls`, `rows_read`, `rows_read_with_index`, `example_query`, `plan` (the index advisor, §8.13) |
| `nc_catalog.reads` | `request_id`, `at`, `user_name`, `as_of` (the commit read), `tables`, `ids` (returned), `parameters`, `statement`, `erasure` (the `FORGET` that blanked it) — the queries run under `SET request_id` (an administrator's all, a role's own; §8.28) |
| `nc_catalog.migrations` | `version`, `name`, `checksum`, `applied_at`, `applied_by` — each migration applied (`RECORD MIGRATION`, `nucleus migrate`, §8.34) |
| `nc_catalog.definitions` | `position`, `kind`, `name`, `table_name`, `definition` — every schema object as the statement that makes it, in an order that replays (§8.33) |
| `nc_catalog.history` | `retention` (the retention by time; NULL without one), `oldest_time`, `oldest_commit` (how far back `AS OF` reaches: the oldest snapshot whose commit time is recorded), `newest_commit` — one row (§8.7, §M14.14) |
| `nc_catalog.sessions` | `id`, `user_name`, `session_user_name`, `client_addr`, `front_end`, `auth_method`, `tls`, `access_rule`, `read_only`, `as_role`, `roles` (active at login), `started` (the sessions a front end admitted; an administrator sees all, others their own) |
| `nc_catalog.policies` | `table_name`, `name`, `permissive`, `command`, `roles`, `using`, `with_check` |
| `nc_catalog.tokens` | `name`, `login`, `role`, `read_only`, `tables`, `valid_until`, `created`, `created_by`, `max_rows`, `max_scan`, `timeout`, `rate_per_minute` (the tokens the current role may manage; never a secret) |
| `nc_catalog.models` | `name`, `owner`, `provider`, `dimensions`, `max_batch`, `secret`, `query_prefix`, `document_prefix`, `options`, `files`, `bytes`, `created`, `calls`, `texts`, `cached`, `errors`, `total_ms`, `tokens`, `throttled_ms`, `batch_tokens`, `requests_per_minute`, `tokens_per_minute`, `parallel` (the models the current role may call; the calls since the process started, §8.23, §8.27) |
| `nc_catalog.model_providers` | `name`, `remote` (whether its calls reach the network) |
| `nc_catalog.sequences` | `name`, `owner`, `data_type`, `start_value`, `min_value`, `max_value`, `increment_by`, `cycle`, `cache_size`, `last_value` (the last handed out; NULL before one), `owned_by` (the sequences the current role may use, read or set) |
| `nc_catalog.chunk_tables` | `table_name`, `source`, `column_name`, `by`, `size`, `overlap`, `model` (the chunk tables and what they chunk, §8.26) |
| `nc_catalog.embedding_jobs` | `table_name`, `column_name`, `model`, `kind` (`current`, `next`), `key`, `state` (`pending`, `retrying`, `failed`), `attempts`, `enqueued`, `next_attempt`, `error` (the embedding columns' queue, §8.24; the tables the current role may read) |
| `nc_catalog.secrets` | `name`, `owner`, `source` (`value`, `env`), `env`, `created`, `changed` (the secrets the current role may use; never a value) |
| `nc_catalog.grants` | `kind`, `object`, `column`, `grantee`, `privilege`, `grantable` (the ACLs written out) |
| `nc_catalog.types` | `name`, `aliases`, `category`, `module` (which registered it), `equality`, `hashing`, `ordering`, `key_encoding`, `distance` (its operator), `encoding_version` |

**PostgreSQL compatibility: the `pg-compat` module** (`modules/pg-compat`,
`nucleus_pg_compat::PgCompat`, §8.12).  Only sessions whose registry has it see any of what follows —
the PostgreSQL front end's (§9); `ncp` sessions and the embedded
`Session::new` do not (principle 11).  PostgreSQL clients hard-code
PostgreSQL's catalog names, so the same catalog is also shown as
`pg_catalog` (`pg_namespace`, `pg_class`, `pg_attribute`, `pg_attrdef`,
`pg_type`, `pg_index`, `pg_constraint`, `pg_am`, `pg_collation`,
`pg_roles`, `pg_database`, `pg_tablespace`, `pg_tables`, `pg_indexes`,
`pg_statistic_ext` (each `CREATE STATISTICS`, its columns by
`pg_get_statisticsobjdef_columns`), `pg_sequence`, `pg_sequences`
(`last_value` the last handed out), `pg_depend` (only a sequence's on
the column owning it: `a`, `i` for an identity's), and empty `pg_policy`, `pg_trigger`,
`pg_inherits`, `pg_publication*`, `pg_description`, `pg_auth_members`) and
`information_schema` (`schemata`, `tables`, `columns`,
`table_constraints`, `key_column_usage`, `sequences`), with the functions their queries
call (`format_type`, `pg_get_expr`, `pg_get_indexdef`,
`pg_get_constraintdef`, `pg_get_userbyid`, `pg_table_is_visible`,
`pg_partition_ancestors`, `has_*_privilege`, `obj_description`, …) and
`::regclass` / `regtype` / `regnamespace` casts (`regclass` maps a name to
an oid and an oid to a name).  Unqualified `pg_*` names resolve to these
unless a user table has the name.  Oids: PostgreSQL's for types,
namespaces, access methods and the catalog tables clients compare with
(`pg_class` 1259, `pg_attribute`, `pg_type`, `pg_namespace`,
`pg_constraint`, `pg_index`, `pg_description`, `pg_depend`,
`pg_sequence`); a table is `16384 + 1000 × table id`, its indexes and
constraints numbered after it; a sequence `1000000000 + its id`,
relkind `S` in `pg_class` (the module's `catalog.rs` has the table).
One role, `nucleus`.  This is what makes `psql`'s `\d`, `\d table`,
`\d+`, `\dt`, `\di`, `\dv`, `\dn`, `\du`, `\l`, `\ds` and `\d sequence`
(its owner column too) work; `\df` and others that need functions or
permissions do not.  `pg_typeof(x)` and
`to_regtype(name)` (a type's oid by its `pg_type` or SQL name, NULL when
there is none) are among its functions too.  PostgreSQL's text search —
`tsvector`, `tsquery`, `to_tsvector`, `to_tsquery`, `@@` — is the
module's too, served by the text index where it can be (§8.22).

**Teaching a type an ordering** (§M14.19): `ALTER TYPE t ADD ORDERING
name BY mapping` — `mapping` is SQL over `value` (a `t`), into a type with
an order, and must be immutable (no subqueries, parameters, or functions
that are not `Volatility::Immutable`: `22023` otherwise).  Values then
sort as their mappings: `ORDER BY x USING name [DESC]` (in aggregates
too), and an index can hold the mappings: `CREATE INDEX [name] ON t (col
USING name)` (not `UNIQUE`: a mapping may have ties, which the primary key
breaks; such an index is kept current by every write but is no access
path for predicates on the column).  `ALTER TYPE t ALTER ORDERING name BY
mapping` redefines it and rebuilds the indexes in it; `ALTER TYPE t DROP
ORDERING [IF EXISTS] name` is refused while an index uses it (`2BP01`,
naming the index) unless `CASCADE`, which drops those indexes.  A plain
`ORDER BY` of a type without an order names the orderings taught to it.
**Collations are text orderings:** `x COLLATE name` sorts and compares
(`=`, `<`, …) in text ordering `name` — `C`, `default`, `POSIX`,
`ucs_basic` are text's own byte order, any other one taught (`ALTER TYPE
text ADD ORDERING ci BY lower(value)`); the value itself is unchanged.
Orderings live in the catalog (key `00 05`), so teaching is transactional
DDL; indexes record them per column (table record version 5).
`CREATE INDEX` without a name makes one up (`table_columns_idx`; an
expression's part named by the function it calls, or `expr`).

**Expression indexes** (§M14.15 J4a): `CREATE [UNIQUE] INDEX [name] ON t
((expr), col, lower(c), …)` — a key part is a column, an expression in
parentheses, or a function's call; any type whose values keys encode
(and compare, for `UNIQUE`), not JSON only (`((doc->>'kind'))`,
`(((doc->>'age')::int))`, `((JSON_VALUE(doc, '$.id' RETURNING int)))`).
The expression is kept as SQL text with its type and the columns it
reads (`catalog::IndexExpr`, table record version 19); it must be
immutable — no subquery, parameter, function that may vary, or
conversion to or of a `timestamptz` (`42P17`) — and read a column.
`dml::IndexKeys` binds it once per writer and computes each row's key
(as a taught ordering's mapping is), so inserts, updates, deletes and
builds keep it; a `UNIQUE` one refuses two rows with equal non-NULL
values (`23505`).  The optimizer binds it with the built-in functions
(`Stats::key_parts`, once a statement) and matches a condition's side
to it structurally — `lower(email) = $1`, `(doc->>'age')::int >= 30`;
the same function on another `RETURNING` type is another expression —
so it is an access path like a column's, costed by the statistics'
sample (which evaluates the condition on its rows).  `ALTER COLUMN …
TYPE` binds it again against the new type and rebuilds the index.  An
expression part is no uniqueness of its columns (the optimizer's and
foreign keys' inferences ignore it), and an index method's index takes
columns only (`0A000`).  `nc_catalog.indexes.columns` and pg-compat's
`indexdef` show `(expr)`; `pg_index.indkey` holds 0 for it, as
PostgreSQL's.

**Conditions a key range applies exactly** (§M14.33 S17): of a scan
through a secondary index, the filter's conjuncts that bound a key part
of an integer or boolean (or equal a text's) by a value computed once
are recorded on the path (`Access::Key::exact`).  The rows the range
reads pass them, so they are not checked again (`Access::rest`, which
`EXPLAIN` shows as the filter) and no column is read for them; where a
value at run time is `NULL` or would not convert exactly
(`exec::key_range_exact`), all are checked on whole rows.  A range
below a bound only starts past the part's `NULL` keys.  An index scan
that wants no column — `count(*)` over the range — reads the entries
alone (`exec::FromEntries`; not a sealed table's, whose destroyed
rows its fetch tells): an entry is visible exactly when its row version
is, so the count needs no visibility map.

**Encoding versions** (registered types): each stored value carries its
type's encoding version.  A value in an older one is upgraded as it is
read (`Type::upgrade(from, bytes)`), and writes use the current one, so
old and new values live side by side; `ALTER TYPE t UPGRADE` rewrites
every row and key holding `t` in one transaction.  The catalog records the
oldest version stored (`00 08`; `nc_catalog.types.stored_version`).  An
upgrade that changes the type's keys (`Type::upgrade_changes_keys`) is
done by the first transaction that may write, before anything reads those
keys (a read-only statement before it gets `25006`); a database storing a
version newer than the build is refused (`0A000`).  `tests/upgrade.rs`
plays successive builds of one type, crashes `UPGRADE` at every I/O
operation (all old or all new afterwards), and changes keys.

**`ALTER TABLE t ALTER [COLUMN] c [SET DATA] TYPE type [USING expr]`**:
every value converted — by `expr` over the row, else by a taught cast of
context `ASSIGNMENT` or `IMPLICIT`, else a built-in assignment cast
(between numbers, between dates and timestamps, to text; anything else
needs `USING`: `42804`) — and stored as the column now says (lengths,
precision), every row, key and index entry rewritten, checks, defaults,
keys and uniqueness holding afterwards (`22001`, `23505`, `23514`).  One
transaction: readers keep the old column until it commits.  A column a
foreign key uses cannot change type yet.  `22_alter_column_type.slt`'s
results came from PostgreSQL 18.

**A type that keeps the values** (`validating`, issue #18) rewrites no
row: values are stored as what they are, not by the column's type, so an
`integer` and a `bigint` hold the same value, a `varchar(n)` a text.
Without `USING`, on a column no index reads through anything but its
values (an expression, a method, an ordering or operator class):

- the **same** type changes nothing;
- a **wider** one — `smallint` → `integer` → `bigint`, `varchar(n)` to a
  longer one or `text`, `numeric(p, s)` → `numeric` — changes the catalog
  alone, reading no row, so no write to the table makes it fail;
- a **narrower** one — the other way — checks every value fits (`22003`,
  `22001`) and the default too, then changes the catalog.  In the
  statement's transaction the rows are a premise of its commit, so a
  write committed meanwhile fails it (`40001`); a statement run alone
  then checks them online instead of again: one transaction records the
  new type as being validated (`Table::validating`), which every writer
  obeys from then on — its transaction reads the table's record
  validated, so one begun before fails and runs again — then one
  read-only snapshot, taken after, holds every row written under the old
  type and is checked whole, and a last transaction gives the column its
  type.  A value that does not fit abandons it: the record cleared, the
  statement failing with what was found.  While a type is validated, the
  table's other changes wait (`55006`); one cut short (a crash, its
  session gone) is taken over by the same statement run again, else
  abandoned by the server's maintenance thread
  (`validating::abandon_all`) or a restore.

Any other change run alone whose rewrite in one transaction met a write
is converted online instead (the `CONCURRENTLY` form below), when that
form can take it.  The design is PostgreSQL's binary-coercible type
changes (no rewrite) and its `NOT VALID` constraint with `VALIDATE
CONSTRAINT` made one statement, and F1's online schema change (Rae et
al., VLDB 2013: a state writers obey before the data is known to).

**Online: `ALTER TABLE t ALTER COLUMN c TYPE type [USING expr]
CONCURRENTLY`** (`retype`, §M14.18 O5) converts the same way while other
sessions read and write the table — in transactions of its own, a part
at a time; not inside a transaction block (`25001`); it returns when
done.  The table's record holds the conversion (`catalog::Conversion`),
and each switch of phase is a small transaction rewriting it, which a
write begun under the old phase meets as `40001` (the write's own
retry runs it under the new one):

- *Backfill.*  The converted value is kept as a hidden last value of
  each row — the row stores the table's columns and one more, which
  readers do not decode — and the indexes on the column are made again
  over it as *shadow indexes* with ids of their own.  Writers compute it
  for every row they write (`retype::Shadow`, bound once per statement
  in `dml::Writer`): a value that does not convert, a `NULL` under `NOT
  NULL`, a check broken under the new type or a shadow unique index's
  duplicate fails their statement (`22…`, `23502`, `23514`, `23505`).  An
  updated or deleted row's shadow entries are found from the hidden value
  it has stored.  The rows without one are given theirs a part at a time
  in key order; a part that conflicts with writers runs again smaller
  (down to a row), one that commits lets the next grow back (to 512).
- *Cutover* (one transaction): the column takes its new type, the shadow
  indexes take the old ones' places and names, the checks and default
  are bound against the new type, the statistics go.
- *Rewrite.*  A row still holding a hidden value is read with it as the
  column's — the row's length says which, without a lookup
  (`retype::read_some` under `large::read_some` and the vectorized
  scan) — until it is rewritten, a part at a time; then the old indexes'
  entries are removed a part at a time and the record cleared.

A backfill that finds a value that does not convert (or a duplicate, or
a check broken) abandons the change: the shadows' entries and the hidden
values are removed, the table is as before, and the statement fails with
what was found.  While a change runs, other changes of the table's
definition wait (`55006`), and so does a second change of the same table
(`55006`).  A change cut short (a crash, the session gone) leaves a
table that reads and writes correctly in its phase; running the statement
again finishes it, and so does the server's maintenance thread
(`retype::resume_all`); a restore finishes a backed-up one, abandoning
one caught before its cutover (its shadow indexes are not backed up).
The conversion is computed by every writer in its own session, so it
must be immutable: `CONCURRENTLY` refuses (`0A000`, pointing at the
transactional form) a `USING` with a function that may vary, a
subquery or a parameter, a change from or to `timestamptz` (it depends
on the time zone), and — first cut — primary key columns, columns a
foreign key or a chunk table uses or a generated column reads,
generated and expiry columns, indexes on the column that are an
expression's, a method's or in a taught ordering, tables not stored as
rows alone, chunk tables and memory stores, and partitioned tables and
partitions.
`crates/sql/tests/retype.rs` converts a twin of a table through
several types and compares it with the transactional form, converts
while another session writes (inserts, deletes, updates of the column and
of a value stored out of line), provokes each failure, and crashes a
change at I/O points: the rows read the same, the integrity check holds
(it knows the shadow indexes and the hidden values), and running it
again or resuming it finishes it.  `tests/retype_bench.rs` measures it
(docs/benchmarks.md, "Changing a column's type").

**Operators outside the grammar's own.**  The lexer reads operators as
PostgreSQL does — the longest run of `+-*/<>=~!@#%^&|`?`, not into a
comment, a run of more than one not ending in `+` or `-` unless it holds
one of `~!@#%^&|`?` — so `a=-1` is `=` and `-`, `a<->b` one operator.
Those the grammar does not know (`<->`, `@>`) all parse at one precedence,
PostgreSQL's for "any other operator" (that of `||`), and the binder finds
them by symbol and operand types: a type's distance (its `Distance`
ability's operator: `ORDER BY at <-> '(47.5,19.04)'`), a module's
(`Registry::add_operator`), or one taught: `ALTER TYPE t ADD OPERATOR
symbol (left, right) [RETURNS type] AS function` / `DROP OPERATOR [IF
EXISTS] symbol (left, right)` (the grammar's own operators cannot be
taught: `22023`).  **Casts taught:** `ALTER TYPE t ADD CAST TO target AS
function [EXPLICIT | ASSIGNMENT | IMPLICIT]` / `DROP CAST [IF EXISTS] TO
target`, between types one of which is registered (the built-in casts are
fixed); `CAST(x AS target)` and `x::target` then call the function, and
`ALTER COLUMN … TYPE` without `USING` takes an `ASSIGNMENT` or `IMPLICIT`
one.  (`INSERT` and `UPDATE` do not apply taught casts unwritten yet.)  Naming a type's distances
in SQL (`ADD DISTANCE`) comes with the nearest-neighbour indexes of
§M14.12; today a type's distance is its ability's.
`crates/testkit/slt/21_orderings.slt` and `tests/types.rs` (`geopoint`
taught `by_geohash`) test it.

### 8.12 Extension API (`ext`, `builtin`)

What a module adds to the SQL layer (principle 12), versioned
(`ext::API_VERSION`, 1).  **The guide for writing one is
[`examples/extension/README.md`](examples/extension/README.md)**, with the
sample module `geo` (`geopoint`, `geohash`, `geo.cities`) built on this
API alone, embedded and as a custom server build (`geo-demo serve`).

- `Module` — `name()`, `register(&mut Registry)`.
- `ScalarFunction` — `name()` (for `EXPLAIN`), `arity()`,
  `resolve(&[ArgInfo]) -> Signature` (bind-time typing: per argument
  `Keep`, `Untyped(t)` — an untyped literal, `NULL` or parameter takes
  `t` —, `Convert(t)` or `Common`; the result a type, the arguments'
  common type, or a `Constant`), `strict()` (default true: a `NULL`
  argument gives `NULL` without a call), `volatility()` (`Immutable`,
  `Stable`, `Volatile` — the default; only immutable functions may define
  an ordering), `parallel_safe()` (default: unless volatile; a volatile
  function whose calls do not depend on one another, such as `random()`,
  returns true so workers call it), `found(args)` (the condition whose
  rows a ranking function ranks: `text_score`'s are `@@`'s; §8.20),
  `rewrite(args)` (a call giving the same value on every row, bound in
  this one's place — pg-compat's `to_tsvector(cfg, col) @@
  to_tsquery(cfg, q)` as the text index's `col @@ q'`, §8.22),
  `of_condition()` and
  `bind_condition(operands, rest)` (a function of an operator's
  condition, `highlight(body @@ q)`: the operator, and the call bound in
  its place from the operator's operands — typed as its signature
  converted them — and the other arguments), `implied_range()` (for a function of two arguments true
  only when the first lies in a range computed from the second: two
  functions giving the bounds; the binder adds the comparisons beside the
  call, for index ranges — `inet <<= cidr` uses it), `call(&CallContext,
  &[Value])`, and optionally `call_batch(&CallContext, &[&Vector], len,
  &Sel) -> Option<Result<Vector>>`: a batch kernel for the vectorized
  executor (§8.5), the values for the rows in play — `NULL`s and errors
  as `call` gives them; `None` (the default) for arguments it has no
  kernel for, and `call` is made a row at a time.
  `CallContext` gives the statement's transaction, the registry,
  `now()`, `clock()` and `random(buf)` (all through the database's
  platform).
- `Aggregate` — `name()`, `arity()`, `accepts_star()` (`count(*)`),
  `keeps_nulls()` (default false: rows whose first argument is `NULL` are
  skipped), `resolve` (as a function's), `start() -> Box<dyn
  Accumulator>` (`add(&[Value])`, `finish()`), one per group.  The engine
  does the grouping, `DISTINCT` (over the arguments) and `ORDER BY` inside
  the call.  Optionally `grouped() -> Option<Box<dyn GroupAccumulator>>`
  (`resize(groups)`, `update(rows, groups, &[&Vector])`, `finish(group)`,
  and `group_bytes()`, about the bytes a group's state takes — by
  default 96 —, what a grouping counts against `work_mem`):
  the states of many groups fed a batch at a time by the vectorized
  executor (§8.5) — a capability; without it the accumulators are fed row
  by row, with the same result.  With `combinable()`, `partial(group)` and
  `combine(group, partial)` too, its groups are aggregated in parallel:
  each worker's state as a value, combined in key order (`resize` may be
  asked for more groups than are used: room for them); a window frame
  over any rows of its partition then combines a segment tree's partial
  states (§8.5, *Window functions*).  `finish_keeps_state()` (default
  false): `finish(group)` leaves the state as it was, so a window frame
  growing from its partition's start reads each row's result from one
  state.  `infallible()`
  (default false): no input makes it fail, so the optimizer may compute
  it below a join, over rows the join would drop (eager aggregation,
  §8.6).  `order_free()` (default false): its result is the same in any
  order of its rows, so a `DISTINCT` call of it may be fed its values
  grouped first (§8.6).
- `TableFunction` — `name()`, `arity()`, `resolve(&[ArgInfo]) ->
  TableSignature` (per argument, and the output columns: one is named
  after the function or its alias, several by their own names, qualified
  by the alias), `rows(&CallContext, &[Value])`.  `ext::common_type` is the binder's rule for `Common`
  arguments, for a `resolve` that needs it.
- `CatalogView` — `schema()`, `name()`, `columns()`, `rows(&CallContext)`.
- `Type` — `name()`, `aliases()`, `category()`, `input(text)`,
  `output(&Value)`, and its abilities, each its own interface it has or
  not: `equality()` (`Equality`), `hashing()` (`Hashing`), `ordering()`
  (`TotalOrder`), `key_encoding()` (`KeyEncoding`: order-preserving,
  self-delimiting), `distance()` (`Distance`: an operator and a
  distance), `arithmetic()` (`Arithmetic`: the binary operators it
  defines — `+`, `-`, `*`, `||` … — and `apply(op, a, b)`; the binder
  calls it through `ArithmeticFn`), `elements()` (`Elements`:
  `element_type()`, `count`, `get`, `slice`, `with` — 0-based and in
  range, the binder and evaluator doing SQL's 1-based positions and
  clamping — for `x[i]`, `x[lo:hi]` and `SET x[i] = v`; a type without
  it cannot be subscripted, `42804`); a modifier — `modifier(n)` checks
  `type(n)` when a column or cast names it (by default: the type takes
  none, `42601`), `fit(v, n)` checks or fits a value to it on every write
  and on a cast (`FitFn`); casts — `cast_from(v)` from another type,
  `cast_to(v, t)` to one (`None`: not this type's cast, the built-in
  rules apply); `aggregate(name)` (its own `sum`, `avg`, … — chosen by
  the first argument's type before the built-in one); `stored_with_row()`
  (a value read with its row nearly always — `vector`, `sparsevec` —
  stays in the row however long instead of out of line, §8.1's large
  values; by default false); `encoding_version()`; `examples()` (on which registration
  checks the laws: a type that breaks one is not registered).  A
  registered type's values are
  `Value::Ext(TypeRef, bytes)` — `Value::ext(t, bytes)`, `v.ext_bytes()`
  — whose bytes are canonical: equality and hashing are on them
  (`CanonicalBytes` implements both), so they agree by construction; its
  type is `DataType::Ext(TypeRef)`.  `TypeRef` is the type interned once
  per name (small, `Copy`): `name()`, `id()`, `imp()`,
  `TypeRef::named(name)`, `TypeRef::by_id(id)` (each thread keeps the
  real type it last looked up either way, so decoding a column of a
  registered type takes the interning table's lock once, not a value —
  §M14.12 V2, where every worker of a parallel scan waited on it).  The catalog stores a registered type by name;
  a database naming a type this process has never registered still opens
  (`TypeRef::named_or_missing`: values print as hex, input fails naming
  the missing type).  `ncp` sends registered types as text for now (their
  binary form with §M14.19's `UUID`), `pg-compat` as `text`.
- `Registry` — `empty()`, `builtin()` (the `builtin` module: every
  built-in function, aggregate and table function, the schemas `public`
  and `nc_catalog`, the `nc_catalog` views), `shared_builtin()`,
  `add(&dyn Module)` (refused, and the registry unchanged, if the module
  or anything it registers is already there), `add_function(names, f)`,
  `add_aggregate(names, a)` (functions and aggregates share one
  namespace), `add_table_function(f)`, `add_schema(name,
  description, searched)` (a searched schema's views are found by
  unqualified names after the user's tables, as `pg_catalog`'s),
  `add_view(v)`, `add_type(t)`, `add_storage(s)` (a table storage, §8.15),
  `add_index_method(m)` (an index access method, §8.17),
  `add_alias(name, ty)` (pg-compat's
  `oid`, `name`, `bpchar`, …), and the lookups `function`, `aggregate`,
  `table_function`, `view`, `type_named`, `schemas`, `views`, `types`,
  `modules`.  A session can name only its registry's types; a type is
  written `name`, `schema.name`, `name 'literal'` or `x::name`, and
  `x::name` where `name` is no type but a function `__name` exists calls
  it (pg-compat's `::regclass`).

**Laws** (`nucleus_sql::laws`, run property-based by the test kit's
`nucleus_testkit::laws`): for each ability a type has — equality is an
equivalence; hashing agrees with equality; the order is total and agrees
with equality; the key encoding's byte order is the type's order, it
decodes back and is self-delimiting — and always: text output parses back
to an equal value, the row encoding reads back what it wrote, and the
engine's own comparisons and hashing (`Value`'s) agree with the type's.
`Registry::add_type` checks them on the type's examples;
`laws::check(ty, generator, cases)` on generated values (`laws::Gen`, a
seeded generator; `laws::generator(ty)` for the built-in types, their
arrays, `uuid`, `json`, `vector` and `sparsevec`).  `crates/sql/tests/laws.rs` runs the kit on every
built-in type and array, and shows a broken type caught and refused.

`tests/extension.rs` is a module from outside the crate adding a
function, an aggregate, a table function and a view, used through SQL;
`tests/types.rs` one adding the `geopoint` type (equality and a distance,
no order, no key encoding) — stored, reread, compared, grouped, and
refused exactly where an ability is missing.

A session runs against one registry: `Session::new(kv)` the built-in one,
`Session::with_registry(kv, registry)` any.  The binder finds functions
and views there; bound calls and view scans hold the registered objects,
so execution needs no lookup.  The built-in functions share one
implementation behind the same interface.

### 8.13 The SQL analyzer (`profile`, `statements`, `lint`, `advisor`)

**`EXPLAIN ANALYZE <query>`** (also `EXPLAIN (ANALYZE [bool], TIMING
[bool]) …`; other options are refused with `0A000`) runs the query and
prints the plan with, on every node, the optimizer's estimate beside what
the node did: `(rows=40) (actual rows=38 loops=1 time=0.120 ms)` — rows
over all its starts, the starts (a nested loop's inner side, a correlated
subquery: once per outer row), and the time spent in it, its inputs
included; a scan a hash join's key filter narrowed adds `(join key
filter)` (§8.5).  A node the run never reached says `(never executed)`; a
query that called embedding models has a line `Models: n calls, n texts
sent, n cached, n tokens, n errors, t ms` (§8.27); the last
line is `Execution: n rows in t ms`.  `TIMING OFF` leaves the times out
(repeatable output, for tests).  Time is the database's monotonic clock
(`Kv::elapsed`).  The query runs with the session's privileges, budget and
row-level security, like the query itself; only queries for now (`UPDATE`
and `DELETE` have plain `EXPLAIN`); it reads the columns the query
reads, as it would run.  A large gap between `rows=` and
`actual rows=` points at stale or missing statistics (`ANALYZE`).

**Statement statistics** (`nc_catalog.statements`): every statement a
front end (or `Session::execute`) gave the text of, per role
(`current_user`) and normalized text — constants replaced by `$n`
(numbered after the statement's own parameters), white space as one
space; case and spacing do not split a statement, and the text shown is
the first run's.  Per statement: calls, failures, total, mean, shortest
and longest time (ms), rows read (scanned) and rows returned or changed,
its calls to embedding models (calls, texts sent, cache hits, tokens,
errors, time: §8.27), the last call.  An administrator sees every role's, anyone else their
own; `nc_statements_reset()` forgets every role's (an administrator) or
the caller's own.  They live in the process, by database (a restart
starts over), at most 5000 statements (the least called makes room);
statements of the database's own probe sessions are not counted.

**The linter: `ANALYZE QUERY <statement>`** (a query, `UPDATE` or
`DELETE`; `ANALYZE query` alone still analyzes a table named `query`)
plans the statement without running it and returns one row per finding:
`rule`, `place` (the table and the condition, with column names; the
join; the subquery), `finding` and `fix`.  Rules, over the optimized plan
and its subqueries:

| Rule | Fires on | Fix |
|------|----------|-----|
| `full_scan` | a table read in full for a filter that keeps a tenth of it or less (by the statistics, else the default selectivities) and that an index could serve; not for an analyzed table under 1000 rows | `CREATE INDEX ON t (…)`: the equality columns, then one range column |
| `index_defeated` | a comparison with a value where the first column of an index (or the primary key) is under a function, arithmetic or a cast (the binder's too), and the scan uses neither that index nor an expression index | compare the column itself; move the arithmetic; cast the other side; or index the expression (`CREATE INDEX ON t ((expr))`) |
| `foreign_key_without_index` | a foreign key whose columns lead no index, of a table the statement reads — or, for `UPDATE` / `DELETE`, of a table referencing the one changed | `CREATE INDEX ON t (…)` |
| `cartesian_product` | a join with no condition (or `ON true`) between inputs estimated at more than one row each | a join condition (ignore when every pair is meant) |
| `not_in_nullable` | `NOT IN (subquery)` whose column can be NULL (nullability followed through scans, filters that reject NULLs, projections, joins, aggregates) | `NOT EXISTS`, or `IS NOT NULL` in the subquery |

`SELECT *` in views comes with views.

**The index advisor** (`nc_catalog.index_advice`): from the statement
statistics (the caller's own, or every role's for an administrator) and
`ANALYZE` data, the indexes that would have paid off.  Each recorded
query, `UPDATE` and `DELETE` is planned again from its last run's text;
its full scans of analyzed tables of 1000 rows or more give candidates
(the filter's equality columns, then one range column).  Each candidate
is put on its table as a hypothetical index — the catalog reads a
definition with it in place of the stored one
(`catalog::with_hypothetical`), so the binder and optimizer plan as if it
existed — and every statement is planned again: where the optimizer
picks it and the estimated rows read fall by a tenth or more, it serves
that statement.  Each statement counts, by its calls, for the candidate
that serves it best (a tie goes to the one of more columns), so one index
on `(region, score)` stands for statements on `region` alone too.
Columns: `table_name`, `columns`, `create_statement` (`CREATE INDEX ON
t (…)`), `statements`, `calls`, `rows_read` and `rows_read_with_index`
(estimated, over the calls), `example_query` (the one it helps most,
normalized) and `plan` (that statement's plan with the index, with its
constants).  Most rows saved first.  Joins do not give candidates yet
(the executor has no index nested loop).

### 8.15 Table storage (`storage`, §M14.20)

How a table's rows are kept is a module (principle 12): an implementation
of `TableStorage` among those registered — `row`, `column`, `row,column` and `sealed` (§8.40) built in, others added
through `Registry::add_storage` (process-wide, so every database's tables
may name them; `nc_catalog.storages` lists them).  A table names its
storage: `CREATE TABLE … WITH (storage = name)` (`row` by default; an
unknown storage is `42704`, an unknown option `22023`), kept in its
record (table record version 10) and shown in `nc_catalog.tables.storage`.
Beside it, `WITH (engine = lsm)` puts the table's keys in the LSM tree
instead of the B+tree (§4.6).

The SQL layer reads and writes rows only through the trait, by *row key* —
the table's primary index prefix and the row's primary key or hidden row
id — and by ranges of row keys: `write(txn, t, key, row, old)`,
`remove`, `exists(…, validated)` (primary key and foreign key checks),
`get(…, wanted, labels)` (a secondary index's rows, which the index finds
by row key), `get_many` (a group of them at once: the row storage's
through `KvTxn::get_many`, their descents overlapped), `rows(Scan)` (a range ascending, only the wanted columns
decoded), `batches(Scan)` (the same a batch at a time for the vectorized
executor — by default from `rows`), `check` (the integrity check's part:
rows as stored, problems noted), `index_ids` (the key spaces it uses
under the table's data prefix).  Secondary indexes, constraints,
foreign keys, policies, parallel splits and the executor stay above it,
the same for every storage; a storage keeps all it stores under the
table's data prefix, so dropping or truncating a table removes it.

`row` encodes a row's values together under its key (§8.1), a long value
in chunks under the table's index `u32::MAX` (§M14.26); its batches decode
the encoding straight into vectors (§8.5).

`column` (`column_store`, `segment`) keeps rows as column segments: up to
32 768 rows with consecutive keys (fewer when wide), one KV value per
column and one for the row keys, segments covering disjoint key ranges in
key order, listed in a directory keyed by each one's last key — after
the table's prefix, so a table moved to another id keeps it (§4.6; whole
in a table made before record version 23) — (index
`u32::MAX - 3`; with its first key, rows, and each column's least and
greatest values and `NULL`s).  Columns are encoded by what they hold:
integers, dates, times and timestamps by frame of reference and bit
packing, by runs, or by the differences between neighbours (frame of
reference over them: a clock's readings every 10 s are 24 bytes a
segment) — the least; doubles by ALP when they were decimals (an integer
and a power of ten each: the integers by frame of reference; `NaN`,
infinities, `-0.0` and too many digits kept as they are with their rows),
by ALP-RD's split when not (the high 1–16 bits from a dictionary of at
most eight, the rest as they are) when that saves an eighth, else as they
are (§M17 TS6: prices of two decimals 2.1 bytes a row, decoded at about
2 ns a row); booleans a bit each; text (and
`char(n)`, as kinds of its own) as a dictionary and bit-packed codes when
values repeat, else Arrow's offsets and bytes; decimals of one scale whose unscaled values fit 64 bits as
those integers, by frame of reference and bit packing; anything else value
by value; `NULL`s a bitmap (a segment
lists the table columns it holds: a partial column copy holds some).  A
segment's id is a hash of its contents, so it never changes and its decoded columns
are cached by id (in 16 shards by key, a hit locking its shard only to
read; the size bound, all shards' together, is an eighth of the memory
the process may use — half the index objects' budget, a bound, not
memory taken — at least 256 MiB; past it the columns used longest ago
in any shard go, an eighth of the bound at a time) — its directory entry decoded too, once (a lookup's), and its row
keys with every 32nd key's first 8 bytes as a number beside them (a
search narrows to 32 keys in that small array first, ClickHouse's marks).
A read of one row (by its key: an index lookup, a
correlated subquery's) takes each column's value from the column decoded
if it is cached, else from its encoding as stored — cached instead of the
column decoded, smaller — read where the value lies (`segment::value_at`:
every layout but value by value's).  A scan reads only the wanted columns of the segments
its range overlaps, skips a segment the filters right above it rule out
(column-constant comparisons against the segment's least and greatest
values), and hands each run of a segment's rows to the vectorized executor
as vectors.  A dictionary column is decoded — and cached — as it is
stored, its entries and each row's code (`Vector::Dict`, a fraction of
its text's memory); a scan gives it as text, or as codes to a filter right
above that asked for them (`Scan::dicts`): the filter's leading conjuncts
that test the column against constants by what cannot fail (comparisons,
`IN`, `LIKE`, `IS NULL`, `NOT`, `AND`, `OR`) are tested on the entries,
once a segment, and a row whose entry one holds FALSE for is dropped
before the filter runs — the rows an `AND` would drop reading no further,
so no later conjunct's error is skipped.  The rows left are made text
(gathered into a batch of their own when at most half are left), and
when every such conjunct held TRUE for each, only the filter's other
conjuncts are tested (lineitem's 6 million rows: `l_shipmode = 'MAIL'`
16 → 12 ms, `IN` 20 → 14 ms, `LIKE '%PERSON'` 29 → 8 ms).  *Writes:* rows a statement inserts — and the new versions of
segment rows it updates — are gathered until it ends (4 segments' worth
at most, then written at once); then, 4096 or more go to segments
directly, fewer to a *delta store* in the row storage's format (index
`u32::MAX - 4`, the rows' key suffixes).  An update or delete of a
segment row marks it deleted: a marker keyed by the row (index `u32::MAX -
2`), not by its place in a segment, so it stays right when a merge
rewrites the segment — deletes do not conflict with merges or with each
other.  A merge rewrites the segments the incoming rows' key range overlaps —
deleted rows dropped, delta rows moved — so appends make new segments
and updates rewrite the segments they touch.  Scans merge the segments'
rows with the delta store's in key order; a key lookup checks the delta
store, then the segment whose range holds the key.  The rows an index
finds are fetched a group at a time (`get_many`): the delta store's and
the markers' keys read together — or, where the transaction sees none of
the table's, not at all, a loaded table's usual case — and the keys in
order, so the keys of one segment find it once.  A snapshot's lookups
that ask the directory often enough — 64 keys, or a quarter of its
segments when it was last read — read it whole once and look segments up
in memory from then on: kept by (database, table, snapshot), 16 at a
time, for transactions whose reads are their snapshot's alone
(`KvTxn::reads_snapshot`: nothing written, reads not recorded); a
transaction that wrote looks its own segments up in the store (issue
#5).  MVCC and crash safety
are the KV's: segments, markers and delta rows are versioned keys written
in their transactions; a delete and a merge of one segment, in either
order, both commit and the delete holds (`crates/sql/tests/column.rs`).
*Concurrent writes* conflict as a row table's do: the directory is keyed
by a segment's last key, so two segments over the same keys need not
share a key to conflict on — instead a merge reads the directory
*validated* from its first incoming key through the first entry past its
last (to the directory's end without one) and the delta store's keys in
that range, and a statement that stores rows in the delta store reads the
directory the same way for its keys.  A segment another transaction
commits over those keys meanwhile, or a delta row among them, fails the
later commit with a retryable `40001`, and no committed row is lost;
small writes to different keys never conflict.  A scan read validated
(a backfill's part, issue #18) validates the deletion markers of the
rows it read alone, a batch at a time, not its segments' whole: a write
to another row of the segment does not fail it.  A write past the last
segment claims the directory to its end, so two writers appending there
at once may conflict even with different keys (one retries); tested for
every pair of large and small writes, overlapping or not, in either order
(`crates/sql/tests/column.rs`).  A statement that fails part way leaves
nothing gathered: a table is registered for the statement's clean-up
when its first row is gathered, so the rows of a statement that fails —
say on a unique index while updating — are dropped with it, never
stored by the next statement on the thread.  What a statement keeps per
table it writes — the rows written and gathered — is one statement
context (`storage::TableWrites`, behind `with_writes` / `peek_writes` /
`take_writes`; §M14.20 W3), cleared when the statement ends, whatever
its outcome.  An existence check (a key's uniqueness on insert) looks at
the gathered rows — past the last one, a load's every key, one
comparison — then at the directory's first segment ending at or after
the key and, when none does, at the delta store's first row at or after
it: both `first` reads, which the transaction answers from memory inside
a range it found empty (§6.1), so a load's ascending keys read the store
once each time rows are stored, not once a row.  A batch (§8.7) that is
strictly ascending and meets no stored row — none gathered between its
first and last key, no segment there, no delta row — is gathered whole
without a check per row; any other batch goes row by row.  A segment is
built from typed vectors (§M14.20 W3b): the rows moved, not copied, into
columns transposed in parts on threads, each column joined and encoded on
threads of its own (`Vector::typed`, the one row-to-column builder;
integer least and greatest values from the kernels; a text column's
dictionary chosen by a distinct count that stops past a quarter of the
rows).  Values read from a segment are stored values; an enum's labels
come from the reading transaction's catalog (`Labels::fill`), so a
renamed label reads renamed.  The same SQL runs on both storages with
the same results: the tests run loads, updates, key changes and deletes on
a `row` and a `column` table and compare every query, a row and a batch
at a time and in parallel, and the integrity check.  On a million rows
(`docs/benchmarks.md`): a `sum` 22 → 2 ms (one thread 81 → 13 ms), a
filtered count 23 → 2.4 ms, a 1000-group `GROUP BY` 35 → 19 ms, the file
of its columns 32 MB against 61; key lookups 0.1 → 0.3–1.7 ms.  The delta
store's deleted rows stay as versions until `vacuum`.

`row,column` keeps both copies (HTAP): the rows whole in the row storage —
which key lookups, row scans and constraint checks read — and a column
copy of every column or of some, which scans whose columns it holds read.
Writes go to the row copy and note their keys among the *changed* (index
`u32::MAX - 5`; a segment row they replace marked), and the column copy
reads a changed key's row from the row copy; merges take changed keys
into segments as the `column` storage's merges its delta store.

**Changing a table's storage** (`convert`): `ALTER TABLE t SET STORAGE
row | column | row, column | column (a, b, …) | sealed` (`column (a, b,
…)` a column copy of those columns beside the rows; `sealed`, §8.40)
converts the table online — in transactions
of its own, a part at a time, while other sessions read and write it; not
inside a transaction block (`25001`).  Building a column copy, the table is
`row,column` with the copy being built (writes note their keys) and
segments are written from the rows a segment at a time; building a row
copy, the table is `row,column` with reads from the column copy and the
segments' rows not written since copied a thousand at a time; dropping a
copy, the table switches at once and the copy's keys go afterwards, a
part at a time.  Between `column` and `row,column` the delta moves over a
part at a time after the switch (the table reads both meanwhile; writes go
to the new one), so no step has to catch up with writes.  Each switch is a
small transaction that rewrites the table's record, and every write reads
the record validated, so a write begun under the old state fails (`40001`)
and runs again; a conversion cut short leaves a state that reads and
writes correctly, and running it again finishes it (the table's record
keeps the state, `nc_catalog.tables` its storage).
`crates/sql/tests/convert.rs` converts through every pair with writes
between, converts while another thread writes (each write retried on
`40001`), and crashes conversions at I/O points, comparing a row table's
results and running the integrity check each time.  On a million rows, a
row table gets its column copy in 0.7 s.  `crates/sql/tests/storage.rs`
registers a module's storage and runs writes, unique and foreign key
checks, index lookups, scans a row and a batch at a time, in parallel,
and the integrity check through it, against `row` tables.

### 8.16 Partitioning (`partition`, §M14.20)

`CREATE TABLE t (…) PARTITION BY RANGE | LIST | HASH (columns)` makes a
partitioned table: it holds no rows; its partitions do —
`CREATE TABLE p PARTITION OF t FOR VALUES FROM (…) TO (…)` (the lower
bound included, the upper excluded; `MINVALUE` / `MAXVALUE` open; several
key columns compare in order), `FOR VALUES IN (…)` (list: one column),
`FOR VALUES WITH (MODULUS m, REMAINDER r)` (hash: `partition_hash(key,
m)` = `r`, a hash of the key's encoding, the same in every build), or
`DEFAULT` (range or list: the keys no other partition takes).  A partition
gets the table's definition — columns, keys, checks, indexes, foreign keys
— and its own storage (`WITH (storage = …)`, §8.15); overlapping bounds
are refused, and so is a new bound a default partition already holds rows
of.  A partitioned table's primary key and unique keys must include its
partition key (so each lives in one partition); `CREATE INDEX` on it makes
the index on every partition (`name_partition`); `ADD COLUMN` adds the
column to every partition; dropping it drops its partitions.  Other schema
changes of a partitioned table or a partition, and foreign keys
referencing a partitioned table, are refused for now (`0A000`).

`ALTER TABLE t ATTACH PARTITION p FOR VALUES …` makes an existing table a
partition: it must have the table's columns (names, types, nullability)
and primary key (`22023` otherwise); its rows must fall in the bound
(`23514`) and pass the table's checks; its own indexes and foreign keys
give way to the table's, built over its rows.  `ALTER TABLE t DETACH
PARTITION p` makes a partition a table of its own again (`42809` when it
is not one of `t`'s); `ALTER TABLE t DROP PARTITION p` detaches and drops
it.

A table partitioned by range of a date or timestamp may have a **storage
policy**: `ALTER TABLE t SET STORAGE POLICY (column AFTER interval '30
days')` (any storage `SET STORAGE` names, without columns; `NONE` takes
it away; not in a transaction block, `25001`).  A partition whose range
ends at least the interval before now is converted online to that
storage (§8.15) — when the policy is set, and every minute by the
server's maintenance thread (`nucleus_server::maintain`;
`nucleus_sql::partition::apply_policies` for embedders) — so recent data
stays in rows, for writes, and old data goes to columns, for scans.

**Partitions as time goes on** (§M17 TS4).  `PARTITION BY RANGE (c)
EVERY (width)` — one column, a date or timestamp with an interval of
days and time or of months (`22023` for a mix, or none above zero), or
an integer with a positive integer (a list or several columns, `42809`)
— makes a partition for each bucket of `width` a row arrives in that no
partition takes (Oracle's interval partitioning, TimescaleDB's chunks):

- Its bound is the bucket's (`time_bucket(width, c)` to the next),
  cut where a partition made by hand overlaps it; its name is the
  table's with `_p` and the bucket's start — `ev_p20261211`,
  `ev_p20261211_1030` past midnight, `n_p100`, `n_pm100` below zero (a
  table of that name already there, `42P07`).
- It is made in the writing transaction, before the rows are written —
  an `INSERT`'s rows once they are all built, a `COPY`'s each batch —
  owned by the table's owner, not by the role writing.  Two transactions
  making the same partition at once: one commits, the other gets
  `40001` and, tried again, finds it.
- An `UPDATE` that moves a row to a bucket with no partition fails
  (`23514`), as without `EVERY`.  A default partition is refused
  (`0A000`): it would take the rows.
- `ALTER TABLE t SET RETENTION (interval)` (a date or timestamp
  partitioning, `42809` otherwise; `DROP RETENTION` takes it away) drops
  the partitions whose range ended at least the interval before now —
  whole partitions, as `ALTER TABLE t DROP PARTITION p` does, not rows —
  when it is set and every minute by the server's maintenance
  (`partition::apply_retention`).  With the storage policy above, a
  table's lifecycle is TimescaleDB's: recent buckets in rows, older ones
  in columns, the oldest gone.
- The schema's definitions (§8.33) give `EVERY` and `SET RETENTION`.

A query of the partitioned table is an `Append` of its partitions' scans
(under the table's policies), each partition read when reached.  The
optimizer pushes the predicates into each partition and, from those
comparing the key's first column (range) or the key (list, hash `=`) with
a value of no row, derives what a partition must satisfy to hold a match:
evaluated now when it is a constant (a partition ruled out is not in the
plan), else kept as a guard evaluated when the plan runs — parameters,
enclosing rows (`EXPLAIN` shows `Append (pruned when run: …)`).  A row
inserted into it goes to the partition its key falls in (`23514` when
none does); one written to a partition directly must fall in its bound
(`23514`).  `UPDATE` and `DELETE` of it change its partitions' rows — all
chosen before any is written — and an update that changes a row's key to
another partition's moves the row (deleted there, inserted in the other).
`crates/sql/tests/partition.rs` runs random inserts, key-moving updates
and deletes on a partitioned table (of `row`, `column` and `row,column`
partitions) and a plain one, compares queries and parameter-pruned ones,
and runs the integrity check, and applies a storage policy at chosen
times; `42_partitions.slt` covers the statements.

### 8.17 Index access methods (`index_method`, §M14.12 V4b)

An index is the built-in B-tree (an entry a row: the indexed values, then
the primary key, holding the primary key) or an `IndexMethod` registered
through `Registry::add_index_method` (process-wide, as storages):
`CREATE INDEX [name] ON t [USING method] (col [opclass], …) [WITH (name =
value, …)]` names it (`USING btree`, or none, the B-tree; an unknown
method `42704`; the B-tree takes no operator class, `42704`, and no
option, `22023`; a method's index is never `UNIQUE` nor in a taught
ordering, `0A000`).  The index record (table record version 14) keeps
the method, the operator classes and the options as the method's
`define` left them — it checks the columns' types, refuses what it does
not know and fills in defaults — and `ALTER … TYPE` of an indexed column
asks it again.

A method keeps everything under its index's prefix, so `DROP INDEX`,
`DROP TABLE` and deleting the table's data need nothing of it.
`dml::IndexKeys` tells it every change in the writing statement's
transaction (`write(txn, t, i, old, new)`: the row as it was and as it
is, primary key bytes and values; `None` for an insert's old and a
delete's new) — after the storage took the row, so a refused row never
reaches it; a rollback undoes its writes with the rest.  `build` makes
it over the rows a table has (`CREATE INDEX`, and after a rewrite of the
table's rows: `ALTER … TYPE`, a key encoding upgrade; `index_method::rows`
reads them), and `check` checks it for the integrity check against the
table's rows.  The optimizer's key ranges take only plain B-trees
(`Index::ordered`); a method's own search is an access path of its own
(`Access::Method`: the condition it serves, the order it ranks by, or
both).

Two hooks let a method serve a filter's condition and decide what an
operator means on its column (§M14.21 T3, the text index's, §8.19).
`operand(ix, op)`: a value the binder appends to operator `op`'s call
when its left side is a table column the index is on (`ScopeCol::origin`,
`Binder::index_operand`) — the text index's analyzer for `@@`, so the
operator means the same through the index and on the rows; the first
index that gives one wins.  `serves(ix, function)` and
`rows_where(txn, t, i, function, args)`: a conjunct of a scan's filter
`f(col, args…)` with `col` the index's first column and the arguments
fixed for the scan (`optimizer::fixed`) — and the operand the index
gives, so a statement bound before the index existed is not served —
becomes `Access::Method` with `served: Served { function, args, cond }`
(`optimizer::method_filters`: a full scan, or a key range estimated past
`METHOD_OVER_RANGE` rows, 1,000 — without statistics, any key range but
an equality on every column of its index's key, which stays: a
condition with a parameter has no estimate either, and a memory store's
`subject = $1` must not become every subject's matches, §8.28), the
conjunct out of the filter —
under row-level security a statement's conjunct above the barrier too,
as it may narrow a key range, staying there (`Served::above`: where the
index cannot tell the rows they are read without it, so it is never
evaluated below the policy);
`exec::method_rows` asks for the primary keys and reads their rows (none
when the statement reads no column and nothing else is checked: the
method is exact; a lossy one says it is not — `exact(ix, function)`
false, the JSON containment index's hashes, §8.31 — and the conjunct
then stays in the filter, checked on each row found, PostgreSQL's
recheck) — in key order, a block at a time (8, then twice the
last up to 256, four times past it, up to 16,384, what is left joining a
block the next would end with: a limit above stops it early), by a merge with the table's scan (`exec::rows_at`,
`TableStorage::rows_at`; the row storage's `exec::entries_at`, PLAN.md
§M14.21 T5b): where the keys lie far apart they are looked up a group
of `GET_MANY` at a time (their descents' cache misses overlapped), where they
lie close the scan reads on through the entries between, passing the
unwanted by their keys — chosen by the share wanted of the entries
passed, measured as it goes (a probe of 16 entries where it is not yet
known and every 1,024th lookup, each chunk read on) and kept across the
statement's blocks, reading on above one in `SEEK_ENTRIES` (16, what a
lookup costs in entries read); past 256 keys a run each on the
statement's workers over the transaction's shared reads — the filter
(the recheck with the rest of the conditions) checked on the workers
too where it may run on any thread (`vector::parallel_safe_in`, no
enclosing row), so they give back only the rows that pass (issue #10).  Where
`rows_where` says `None`
every row is read with `cond` checked.  `EXPLAIN`: `Index Scan using ix on t (col f arg)`.
`selectivity(txn, t, i, function, args)`: the share of the table's rows
such a conjunct holds for, where the index tells it at less cost than
the statistics' kept sample (§8.8), which it is asked before; by default
`None`.  The text index's `@@`: each word's documents over the index's,
the words as independent — all of them the product, any of them one
less the product of their misses, a phrase as all of its words, an
excluded one its miss (`query::share`, PostgreSQL's `tsquery_opr_selec`
over exact counts where PostgreSQL has a sample's most common words); a
prefix or a fuzzy word leaves it to the sample.

Two more let a method compute a function of such a condition and rank
the rows it finds (§M14.21 T5, BM25's).  `function(t, i, name, arg, parts)`:
`name(arg)` with `arg` an operator's call whose left side is a column
the index is on (`Binder::operator_origin`, `Binder::index_function`)
bound as the method says — an expression and its type in place of the
call (`score(body @@ q)`: §8.19); none, and the function is bound as
any other.  `parts`, for a partitioned table under row-level security,
is the partitions the statement may read (a `text[]`, `NULL` where the
policies rule one out), for what the function reads of the index as a
whole (BM25's statistics; §9, "Retrieval under it").

One more ranks a table's rows for `ORDER BY f(col, args…) LIMIT k
[OFFSET o]` — HNSW's nearest rows (§8.18) and the text index's first by
BM25 (§8.19) through one hook, one access path and one optimizer pass
(PLAN.md §M14.21 T5a).  `ranks(ix, function, desc, nulls_first)`: the
orders it ranks by; `rank_cost(ix, RankCost { function, served, rows,
k, share })`: what ranking costs in rows read (HNSW's `ef · (3 + 2m /
10)`; the text index's `k` over the share passing, never more than the
rows its condition finds), `None` where it cannot; `rows(txn, t, i)`:
the rows it holds, for a table not analyzed.  The optimizer's `ranked`
(its last pass) finds `f` the first sort key of a `Limit` over a `Sort`
(through a projection), the column `f`'s first argument (or either of a
distance's two) and the rest fixed; under the sort, a scan — of each
partition under an `Append`, each choosing for itself — under row-level
security perhaps, whose policy and statement filter above its barrier
become the rank's `checks`, in that order.  The index is the scan's own
where its condition is served by one that ranks (the text index), else
one on the column that ranks by `f`, the one with the most of its other
columns held equal by the conditions (a partitioned HNSW's `partition`).
A scan through a B-tree's range of the filter or another method's
condition keeps it as the rank's `within` and always ranks: its rows are
ranked among, or checked where they turn out many.  Otherwise it ranks
where `rank_cost` is at most the rows the scan reads (the table's, the
range's or the condition's estimate), with `share` the filter's and the
checks' selectivity.  The scan becomes `Access::Method` with `rank:
MethodRank { function, args, desc, count, within, share, checks,
partition, value }` (`count` the limit plus the offset); the sort and
the limit stay above.  Where the method gives each row's value of `f`
with it — `values(ix, f)`, the very number `f` computes of the row (the
text index's BM25; by default none) — and a projection under the sort
computes `f` (of one table's scan, not each partition's), `value` is
the call: the scan's rows carry its value one more column past the
table's (`Plan::width`), and the projection's call, wherever it is in
its expressions, reads that column instead (PLAN.md §M14.21 T5c).
Where the index cannot rank after all, the scan computes the call on
each row it reads (`prune` reads the columns it takes).

`exec::method_rows` evaluates them and calls `rank(txn, t, i, RankAsk {
rank, served, share, part, among, values }, wanted, keep)`: `keep` the join's
key filters, then `within`'s condition (unless the row came from
`among`), the filter and the checks — `None` where nothing checks; and
`among` (`exec::among`) a callback the method calls with the most rows
it takes, which reads the B-tree range's primary keys or asks the other
method's `rows_where`, `None` past that many.  The range's entries are
read with their keys left escaped (only the values, the primary keys,
are wanted); the filter's conjuncts that read only an integer primary
key (`exec::early_conditions`: nothing volatile, no subquery) are
checked on each entry's key first, a false one dropping it before its
vector is compared — up to sixteen times the most entries read so.  The method gives at least
`k` rows that pass, in any order — an exact one every row tied with the
`k`-th passing — or `None` where it cannot tell them; the scan then reads
`within`'s rows (or every row) with the filter, the sort and the limit
above taking the first.  `EXPLAIN`: `Index Scan using ix on t (col f
arg) first k by f(col) [DESC] [with values]` for a condition ranked, `(k nearest col
to q [in c = …] [among ix: …])` for HNSW's — `among docs_body: body @@
'fox'` where the text index's matches are what it ranks.

`crates/sql/tests/index_method.rs` registers a method that
mirrors a column and runs writes, rollbacks, a rewrite, the integrity
check (a stray entry found), the refusals and a drop through it;
`06_indexes.slt` the syntax.

### 8.18 HNSW indexes (`hnsw`, §M14.12 V4b, V5, V6)

`CREATE INDEX [name] ON t USING hnsw (col [opclass]) [PARTITION BY (c,
…)] [WITH (m = 16, ef_construction = 64, quantize = 'none', rescore =
n)]` (`PARTITION BY` and `quantize` below) on a `vector(n)` column (one without dimensions
`22023`; another type, or more than one column, `0A000`): the operator
classes are pgvector's — `vector_l2_ops` (the default, `<->`),
`vector_cosine_ops` (`<=>`), `vector_ip_ops` (`<#>`), `vector_l1_ops`
(`<+>`) — and so are the options' bounds (`m` 2–100, `ef_construction`
4–1000 and at least `2 · m`); the record keeps both options.  A `NULL`
vector is not indexed, nor, for `vector_cosine_ops`, one of zero length.
The graph is `hnsw::graph` (`bench/ann`'s core: the paper's search and
inserts with hnswlib's heuristic, ParlayANN's batch inserts with
NN-descent's local join, FreshDiskANN's delete consolidation, a node's
level from a hash of it); its distances keep the SQL operator's order
(squared Euclidean; one minus the dot product over vectors stored
normalized for the cosine).

Storage (`hnsw::store`, PLAN.md §M14.12 V4's model (C)): under the
index's prefix, `r` the root, `o` + id the objects, `d` + primary key +
nonce a delta row (its vector), `x` + primary key + vector hash + nonce a
dead row.  The graph is immutable objects keyed by a hash of their
contents: vector pages and adjacency pages of 64 nodes (decoded into
chunks of 4,096 in memory), patches of the lists a fold changed (in
memory a chain of levels kept short by the logarithmic method, Bentley
and Saxe: a level takes in the one before while that holds no more
patches, so a lookup walks O(log patches) levels), a directory of the
pages in parts of 256, the dead nodes;
decoded, they are shared by every snapshot (`object_cache`, shared with the text index: up to 1 GiB,
the least recently used dropped past it).  A write puts the row's
vector into the delta and, for a delete or an update of the vector, a
dead key, in the statement's transaction (an update of other columns
writes nothing): every key is new, so writers never conflict.  The
upkeep — each step a transaction of its own, run again on a conflict
(with another upkeep only) — *seals*: the delta and dead keys it sees
moved into a sealed object the root lists (an LSM's memtable flush),
then the delta's range vacuumed (`Kv::vacuum_range`: the moved keys'
tombstones, which every search's scan of the delta would otherwise step
over — 2 µs a row growing to 20 as the seals went on, before); *folds*:
every sealed object's rows the table still has as they are inserted into
the graph in batches on the machine's threads, the nodes of the rows
updated or deleted marked dead (passed over by searches), and once the
dead are 2 % of the graph cut out (each list through a dead node
rewritten from its live neighbours', the entry point moved off); and
*compacts* once a fold leaves the patches past a tenth of the graph's
edges — apart from the folds, as an LSM compacts beside its flushes:
the pages the patches touch rewritten from a snapshot on the machine's
threads (`Index::compaction`), put in transactions of about 8 MiB of
new objects each (no conflicts, none on the KV's path for large
transactions), then swapped in between two folds in a short transaction
(`Index::install`: the patches it took dropped, later folds' kept; a
graph rewritten meanwhile by a consolidation refuses it, its pages
deleted), and the new pages read into memory (`Index::warm`, RocksDB's
`prepopulate_block_cache` for a compaction's output) — a fold no longer
rewrites the whole adjacency (2.7 s at 1 M rows, the delta piling up
meanwhile).  It runs after each statement outside a transaction block
and each block's commit, by that session
(`index_method::after_statement(kv, wrote)`; PostgreSQL's GIN
`fastupdate` cleans its pending list so), for each index of that
database with rows waiting (the process notes the delta's keys written
and the rows left sealed): a seal once the delta passes the seal's size,
a fold once the sealed rows pass the fold's — while rows come in (a row
a second or more), only by a session whose statement may have written,
so a search never waits on it.  The sizes are economic order quantities
(Harris) of what the index measures as it runs — writes and searches a
second, a fold's fixed cost (a decayed line fitted to folds' times
against their rows), a seal's, and what a waiting row costs a search,
sealed and in the delta (averaged from the searches' own scans) — at
most 10,000 rows, a fold's nudged a fifth either way in turn; as the
writes stop their rate falls and so do the sizes, so the rows left
waiting are folded by the searches that follow.  `hnsw::upkeep_now`
runs it whatever the sizes (tests).

`hnsw::search(txn, t, i, q, ask, wanted, keep)` (`Ask`: `k`, `ef`,
`ef_most`, the share of the rows expected to pass, the rows to search
among): the graph searched (its dead nodes passed over) and the sealed
rows (from memory) and the delta (from the KV) scanned, the candidates
checked against the table's rows in the snapshot — a row gone passed
over, one found twice once, one `keep` refuses (a filter) left out, each
ranked by its distance as the SQL operator takes it.  `ef` counts the
candidates that *pass* (as a filtered HNSW search's result list holds
only those — hnswlib's, ACORN's): the graph is asked for `ef` over the
share expected to pass, and again — sized by the share that passed among
the rows it read (a filter that goes with the vectors passes fewer near
the query than overall) — where fewer than `k` passed or that share is
under half the expected, up to `ef_most` or until the index has no more
(pgvector 0.8's iterative scans, sized by what was seen; a row looked at
once is not read again); `hnsw::nearest` is it without a filter.  The
candidates are read nearest first by the graph's distance and the
search stops once `k` rows that pass are nearer than the next, so it
reads about `k` over the share passing, not `ef`; a row whose vector is
no longer the one found (its distance in the graph's terms differs, to
the bit) is passed over — its vector now is in the index too, under its
own distance.

**Among given rows** (PLAN.md §M14.12 V5): the search is exact over
their vectors in the index, read from memory — no graph walked
(`Index::candidates_among`).  A row's nodes are found by a hash of its
primary key (`ByRow`, kept in memory per graph and grown as nodes are
added — what a fold marks dead by, too — behind a read-write lock: the
fold takes it only to mark), all the rows' nodes first and then their
vectors in the nodes' order (lookups that do not wait on each other,
vectors read along their chunks), on up to `parallel_workers` threads of
2,048 rows each; the sealed and delta rows among them come from the
scans the search makes anyway.  A node of another row (two hashes met)
or of a vector the row no longer has is checked against the row as every
candidate is.  A snapshot older than the map's graph (rebuilt since) is
searched through the graph instead.

**Partitioned: `PARTITION BY (c, …)`** (PLAN.md §M14.12 V5): `CREATE
INDEX ix ON t USING hnsw (v) PARTITION BY (tenant_id) [WITH (…)]` keeps a
graph per value of the columns — for many tenants each too large for the
exact search above, a graph of its own size each.  The columns (each with
a key encoding and equality, none the vector's) follow the vector among
the index's columns, and the option `partition_by` holds their number —
so `USING hnsw (v, tenant_id) WITH (partition_by = 1)` is the same index,
as `pg_indexes.indexdef` shows it, and a column dropped or retyped takes
the index with it as any other's.  A graph's keys are under the index's
prefix, `p` and the values key-encoded (dropping the index drops them
all); each has its own upkeep, delta, seals, folds and compactions, and
its own map of rows to nodes.  A row with a `NULL` among the values is not
indexed (no `col = value` finds it).  A write puts a row into its values'
graph; a row whose values change gets a dead key in the old graph and a
delta row in the new — the fold of the old graph finds the row no longer
there (`current` reads its values too).  A search goes through one graph:
the optimizer takes an index whose `PARTITION BY` columns the conditions
— the filter's, or under row-level security the policy's (a tenant's
`tenant_id = current_setting('app.tenant')::int`) — each hold equal to a
value fixed for the scan (`MethodRank`'s `partition`; `EXPLAIN` `…
in tenant_id = …`), the one with most such columns where several serve;
its costs on the partition's rows (the table's times the equalities'
selectivity; a table not analyzed is searched, the search finding out).
Without such conditions a partitioned index is not used.  The integrity
check checks each graph against the rows with its values.

**A partitioned table** (§M14.20): `CREATE INDEX … USING hnsw` on it
makes one on each partition, a graph each; `ORDER BY col <op> q LIMIT k`
over it searches each partition's index for `k` rows (each partition its
own choice, as below) and the sort and the limit above take the nearest
— partition pruning leaving the one a condition on the key fixes.

**Quantized: `WITH (quantize = …, rescore = n)`** (PLAN.md §M14.12 V6):
the graph holds codes instead of the vectors — in memory, in its pages
and its delta — and takes its distances between them; the rows, which a
search reads anyway, give the exact distances the answer is ordered by.
`quantize` is `none` (the default), `half` (IEEE halves, the nearest;
magnitudes past 65504 clamped, under 2⁻¹⁴ zero: half the bytes),
`int8` (a byte a component, each `m + s · byte` with the vector's own
least component `m` and step `s = range / 255`, after a header of `m`,
`s`, the bytes' sum and the norm² they stand for — so a distance is one
integer dot product and a few multiplications: `graph::Codec`, the
kernels `dot_u8`, `l1_u8`; a quarter of the bytes and 16) or `binary` (a
bit a component, set where it is above the vector's mean; distances the
bits that differ, the kernel `hamming`; a thirty-second of the bytes).
The codes of the cosine class are of the vectors normalized.  `rescore`
(1–100; only with `quantize`) is the rows a search reads for each it
returns — the graph asked for at least `k · rescore` candidates, the
rows read until that many have passed (`hnsw::search`'s `reads`), their
distances the rows' own; its default is the codec's (`half` 1, `int8` 2,
`binary` 5: Qdrant's and Elasticsearch's oversampling, measured here),
and the record keeps it.  The check compares a node's code with the
row's vector coded.  Binary codes say little of a vector of few
components: they are for embeddings of hundreds and thousands.

**Searches in SQL.**  `ORDER BY col <op> q LIMIT k [OFFSET o]` (the
operator or its function — `l2_distance`, `cosine_distance`,
`negative_inner_product`, `l1_distance` — either way round), over a
table with an HNSW index on `col` whose operator class is that
distance's, `q` the same for every row (a constant, a parameter, an
enclosing row's value — a lateral item's left row's, so `FROM items a,
LATERAL (SELECT … ORDER BY b.v <=> a.v LIMIT k)` searches once per row
—, or a subquery that does not read the row: `(SELECT v FROM items
WHERE id = $1)`, "more like this", run once for the statement as
PostgreSQL's InitPlan; `optimizer::fixed`), becomes a scan through the
index's ranking (`Access::Method`'s `rank`, the optimizer's `ranked`,
§8.17; `EXPLAIN`: `Index Scan using ix on t (k nearest col to q)`) where
it costs less than the scan it had: about
`ef · (3 + 2m / 10)` rows' reads, `ef` the session's `hnsw.ef_search`
(default 40, 1–1000, `SET` / `RESET`) over the share of the rows the
filter is estimated to pass, against the rows the scan reads; and not
where `ef` passes the rows over `2m`, where a search costs what reading
every row does.  A scan through a key range of a B-tree index the filter
chose always becomes one, the range kept (`within`; `EXPLAIN`: `… among
ix: col = …`) — so does a scan through a text index's condition
(`WHERE body @@ q ORDER BY emb <-> v LIMIT k`; `among ix: body @@ …`,
its matches from the index's `rows_where`, `@@` checked on the rows the
graph finds where they are many): its rows are searched among exactly, reading the range's
entries and about `k` rows where the range's scan reads every row in it
— unless they are more than √(rows · (22 · ef + 20 · k))
(`hnsw::among_most`: where reading their entries, ~70 ns each and
~35–115 ns to find each one's vector, costs what the graph's search
does — asked for `ef` over the share passing, ~3.7 µs a candidate, and
reading ~`k` over it, ~3.4 µs a row; 33,000 of a million for `k` 10 at
`ef` 40), or estimated to be twice that (the range not read): the graph
then, as without one.  Under
row-level security the policy and the statement's filter above its
barrier become the search's `checks`, evaluated in that order on each
row it reads — the search goes on until `k` rows the session may see
pass, and no predicate of the statement is evaluated on a row the policy
hides.  A table not analyzed has the rows the index holds
(`hnsw::rows`), and keeps a primary-key range its filter chose.  The
executor (`exec::method_rows`) gives the scan's filter, the checks and
the hash joins' key filters to the search as `keep` and reads only the
columns the plan needs (the method's `rank`); the sort and the limit
above stay.  When fewer than `k + o` rows pass — the index holds fewer
(a `NULL` vector is not in it, and sorts last), or the filter is
narrower than the estimate and `ef` reached the rows over `2m` — the
scan reads the B-tree range's rows instead, or every row without one, so
the answer is the exact one's.  A descending order, the
distance not the first key, an expression of it, a query that reads the
row, or no limit: read and sorted.  `hnsw::status`: the nodes, dead
nodes, patches, sealed rows and delta keys.  The integrity check reads
the root and every object it names, checks the edges' ends, and that
every row with an indexed vector is in the graph (live), a sealed object
or the delta with that vector.  `crates/sql/tests/hnsw.rs`: recall
against the exact search after the build, with a delta, after folds,
marks and consolidations and a table rewrite; a snapshot from before an
upkeep; each operator class; the definitions refused; the upkeep after
commits; `ORDER BY … LIMIT` through the planner — the plans chosen and
not, recall against the exact search, `hnsw.ef_search`, a filter, an
offset, the fallback to every row, an enclosing row's vector, writes;
the rows left waiting folded by searches; searches among a B-tree's
range exactly the exact search's — through rows not yet folded, changed
vectors, deletes, the upkeep, a transaction's own writes — a range with
fewer rows than asked for, and ranges too many to search among (expected
so, or found so) through the graph at the recall unfiltered; a policy's
rows only, a predicate that fails on hidden rows never evaluated on
them; a partitioned index — the definition checked, each value's graph
searched where the conditions or a policy fix it, through inserts, rows
moved between values, changed vectors, deletes, the upkeep and the
column's type changed; a partitioned table searched in each partition
or the one its key fixes; and (unit tests in `store`) a compaction worked out, a fold
meanwhile, swapped in — the later patch kept, the index whole and exact
— and a second one from the same graph refused, its pages gone; a search
among rows in the graph, sealed, in the delta and changed since, on one
thread and on four.  `bench/ann/filtered.py`: filtered searches on
SIFT-1M, nucleus against pgvector (`docs/benchmarks.md`).  `crates/sql/tests/hnsw_crash.rs`:
writes, rollbacks, seals and folds on the simulation, a crash at an I/O
operation (dropped unsynced writes, torn ones), reopen — the rows a
step's, the integrity check clean, a search at a wide `ef` the exact
search's (and each tag's graph of an index `PARTITION BY (tag)`, rows
moving between them), the upkeep going on.  `bench/ann/sql.py`: SIFT-1M through SQL
as `bench/ann/pgvector_ref.py` runs pgvector (`docs/benchmarks.md`).

### 8.19 Text analysis, queries, indexes and BM25 (`text`, §M14.21 T1–T6)

An **analyzer** turns a text into **terms** — what a text index keeps and
a text query looks for (§M14.21's later steps).  `text::Analyzer` has a
`name` and `analyze(text, out)`, which gives `Token { term, position,
start, end }`: the term, its word's position among the text's words (a
dropped stop word leaves a gap, so a phrase does not match across it)
and its bytes in the text.  The same text gives the same terms, always.

Analyzers are **registered** (principle 12) and kept for the process, as
index methods are: `text::add`, a module's through
`Registry::add_analyzer`; `text::named(name)` finds one (`42704`
otherwise); `nc_catalog.text_analyzers` lists them.  A module reaches
them through `ext::text` (`named`, `tokens`, `Analyzer`, `Token`,
`register_builtins`), and the bound expressions `ScalarFunction::rewrite`
and `found` read and give as `ext::Expr` — `nucleus_sql::ext` is all of
the SQL layer a module names (§M14.19).  The built-ins
(`text::register_builtins`, once a process):

| Name | Does |
|------|------|
| `simple` (the default, `text::DEFAULT`) | words, lower case |
| `porter` | Lucene's `EnglishAnalyzer`, which Anserini's BM25 baselines use: words, English possessives (`'s`, `’s`) dropped, lower case, Lucene's 33 stop words, the Porter stemmer of 1980 with its reference implementation's departures (`text/porter.rs`) |
| `danish`, `dutch`, `english`, `finnish`, `french`, `german`, `hungarian`, `italian`, `norwegian`, `portuguese`, `russian`, `spanish`, `swedish` | words, lower case, the language's Snowball stop words, its Snowball stemmer |
| `trigram` | every three characters of the whole text, lower case (SQLite FTS5's `trigram`): words by their parts in any language |

**Words** are UAX #29's (`text/words.rs`): the standard's rules WB1–WB999
over the word-break property and Extended_Pictographic
(`text/word_breaks.rs`, generated from the Unicode 16 database by
`scripts/gen-word-breaks.py`); a segment with a letter or a digit is a
word — `can't`, `3.14`, `e.g`, `a_b` whole, an ideograph alone, a
katakana run together.  ASCII is classified without a table search.

**Stemmers**: Porter's, written here; the others are Snowball's
(`text/snowball/`): the runtime and the algorithms exactly as Snowball
3.0.1's compiler generates them for Rust (only their `use` paths
changed; `#[rustfmt::skip]` keeps them so), BSD licence in the module.
Stop words: Snowball's lists (`text/stop_words.rs`, generated by
`scripts/gen-stop-words.py`), sorted by bytes for a binary search.

`tokenize(text [, analyzer])` returns the terms an analyzer makes of a
text, as an array (`NULL` for `NULL`): what an index on it would keep.

*Tests:* `words.rs` — every case of Unicode's `WordBreakTest.txt`
(`crates/sql/tests/data/word_break_test.txt`, comments removed); `porter.rs`
— Snowball's Porter vocabulary (the paper's algorithm, the departures
off) and the three departures; `snowball/` — each language's vocabulary;
the vocabularies in the repository are every fortieth word, the whole
of each checked where `bench/text/data.py` fetched them into
`target/text-data` (Snowball's data at the commit of 3.0.1); `56_text_analyzers.slt`
— `tokenize` with each kind of analyzer, the catalog view; `tests/text.rs`
— every analyzer over any string (proptest): tokens at character
boundaries, positions in order.

**Text indexes** (§M14.21 T4, `text/index/`): `CREATE INDEX … USING
text (col) WITH (analyzer = 'english')` on one `text` column (another
type `0A000`; an analyzer not registered `42704`; `k1` and `b`, BM25's
parameters (T5: `k1` ≥ 0, `b` from 0 to 1; Lucene's 1.2 and 0.75 by
default), else `22023` — as any other option), `simple` by default; the
options keep `analyzer`, and `k1` and `b` where given.  The index
decides what `col @@ q` means: its analyzer, given by the binder
(`IndexMethod::operand`), on the rows as through the index; a filter's
`col @@ q` with `q` fixed for the scan is found by it (`Access::Method`,
§8.17).  A `NULL` is not indexed.

*Storage* (`text/index/store.rs`), model (C) as HNSW's (§8.18) but exact
in every snapshot.  Keys under the index's prefix: `r` the root (the
segments, oldest first: object id, documents, deleted object, deleted
count); `o` + id + part an object in parts of 1 MiB (ids are nonces,
never reused: an object is written once); `d` + primary key + nonce a
delta row (the text's hash, its terms with positions, its length); `x` +
primary key + text hash + nonce a tombstone (the old text's length and
distinct terms).  A write puts one or both in its statement's
transaction (an update that leaves the text and key alone, none).  A
row is in the index as many times as its (key, hash) was inserted less
the times it was deleted, wherever each is — segment, delta or tombstone
— so a search counts versions: `View::matching` finds the segments'
documents not deleted and the delta's rows that match, and drops those
a tombstone of the same version cancels.  `View::stats(terms)` —
documents, total length, each term's documents — adds the segments'
counts, takes off their deleted objects' (each keeps its documents' bits,
count, total length and per-term counts), adds the delta's inserts and
takes off its tombstones: the snapshot's rows' numbers, which BM25 (T5)
reads.

*Upkeep* (`text/index/mod.rs`): a write notes its index; after a
statement, once `SEAL` (1,024) rows wait, the session seals — in a
transaction of its own (`hnsw::retrying`), one index at a time
(`Pending::busy`) — the delta into a segment: a tombstone of a row in
the delta drops it, one of a row in a segment marks it in a new deleted
object for that segment (`Segment::find_doc` by key and hash); a segment
all deleted goes; the delta's keys are deleted and their range vacuumed.
Then merges: `MERGE` (8) segments of a tier — live documents in powers
of 8 — written as one, the deleted documents left out (Tantivy's
logarithmic policy).  `upkeep_now` (tests, `VACUUM`), `merge_all`,
`shape` and `stats` are public for tests.  `CREATE INDEX` reads the
rows' texts, then analyzes them and makes segments on the statement's
workers (`parallel_workers`) — a batch each, the rows over the workers,
512 to 100,000 a segment (Lucene's and Tantivy's indexing threads, a
segment each; `build_segments`, the sparse and JSON indexes' builds
too) — and runs the merges due a round at a time, a round's
groups at once and each group's terms in runs on its share of the
workers (`segment::merge`: cut at terms of the part with the most,
joined in order; the same bytes as one run).  Where the batches'
segments hold 3 GB or less together they are merged into one at once,
in memory, before any is written (`Store::append_merged`, on the
workers; Lucene's `forceMerge(1)` for an index done with) — a search
looks each term up once a segment, and one merge reads each document
once — else the merges due run.

*Segments* (`text/index/segment.rs`): documents (primary key, text
hash, length), terms sorted, each with its document count and its
postings in blocks of 128 — the documents' deltas and the frequencies
less one, each bit-packed at the block's width (Lucene's and Tantivy's
layout, the bits a block needs, no SIMD yet) — and its positions apart
(varint deltas), read only for phrases.  Version 2: a term in more than
one block has a skip list — per block its last document, its bytes and
its *impacts*, the (frequency, length) pairs of its documents no other
there beats (Lucene's competitive impacts, a Pareto frontier) — so a
search reaches a block without decoding those before and bounds its
scores without decoding it (`Segment::blocks`, `block`); version 1 is
read, its skip lists made as it is decoded.  A segment is decoded once into
memory and shared by every snapshot (`object_cache`, the HNSW index's
cache moved out of it: `Kind::TextSegment`, `TextDeleted`).  A search
decodes each leaf's postings (a prefix's terms by a range of the
dictionary, a fuzzy term's by a pass over it), evaluates the query's
tree over sorted document lists (intersections, unions — of many lists
through a bitmap of the segment's documents —, differences; phrases
checked on their candidates' positions) and the delta's rows by
their stored terms.

*Tests:* `segment.rs` — bit packing at every width, a segment of several
blocks round-tripped, a merge dropping deleted documents, every block of
a skip list reached and bounded by its impacts (version 1's made alike),
a merge in runs the same bytes as one;
`tests/text_index.rs` — through a build, a delta of updates, deletes,
inserts, a rollback and a row changed back and forth, seals, twelve
rounds of writes and merges, a merge of everything, the table emptied:
at every step each of eleven queries through the index against the same
on the rows, and the integrity check (the rows' versions, the documents,
lengths and every term's document count); a snapshot keeps its
statistics through writes and seals; the index decides the analyzer;
a row deleted in a segment stays deleted; `tests/text_index_crash.rs` —
a crash at any I/O point of a workload of writes, seals and merges
(dropped and torn writes), then the rows of some step, the index exact
and its answers the rows', and writes and an upkeep after; and a
transaction's snapshot keeping its answers and statistics while other
sessions write, seal and merge; `58_text_index.slt` — the syntax, the
catalog, `EXPLAIN`, the analyzer with and without the index, writes and
a rollback.

**BM25** (§M14.21 T5, `text/score.rs`): `score(col @@ q)`, on a column
with a text index, is how well each row's text matches `q` — Lucene's
`BM25Similarity` over the index's statistics as the statement's
snapshot sees them: a term's `idf · tf / (tf + k1 · (1 − b + b · dl /
avgdl))`, `idf = ln(1 + (N − n + ½) / (n + ½))`, with the text's exact
length in terms (Lucene keeps a byte); a phrase's, of its frequency
with its terms' IDFs summed; a prefix's or a fuzzy term's 1 where it
matches (Lucene's constant score); a boolean query's, the sum of its
required and matching optional parts' — a word twice in a query counts
twice; 0 where the query does not match, a `NULL` text too.  Without a
text index `score` is refused when bound (`0A000`), as is a query that
varies by row.

Over rows no index holds — a sealed memory store's (§8.40), one user's —
BM25 is asked for by its parts: `bm25_stats(text, q [, analyzer])`, an
aggregate, gives the statistics of the rows it is fed (`float8[]`:
documents, their total length in terms, each of the query's leaves'
documents — a prefix's and a fuzzy term's 0), and `bm25(text, q, stats
[, analyzer])` scores a text by them with Lucene's `k1` 1.2 and `b` 0.75
(0 where it does not match; in `rrf`/`convex` it ranks the rows `text @@
q` holds for alone, as `score` does).  The query must be the same for
every row (`0A000`); statistics of another query are refused (`22023`).

The text index binds it (`IndexMethod::function`, §8.17;
`text::score::bind`) as `text_score(col, q, analyzer, k1, b, (SELECT
text_stats(table, index, q)))`: the statistics — documents, their total
length, each exact term's documents (`View::stats`) — in an
uncorrelated subquery, read once a statement; `text_score` scores a
row's text by them (`Scorer`, the query analyzed with the index's
analyzer).  `ORDER BY score(col @@ q) DESC LIMIT k` over a scan the
index finds the rows of (`WHERE col @@ q`, with other conditions, a
join's key filters or row-level security or not) is ranked by the index
(`IndexMethod::rank`, §8.17): `View::ranked(q, sc, n)` scores from the
postings — their frequencies, positions for phrases, the segment's
lengths — through the same `Scorer`, so the numbers are a row's, the
`n` best matches and every one tied with the `n`-th (all of them where
`Ranked::complete`), and the rows are read greatest first in slices
(`Ranked::next`: a selection over the rest, then a sort of the slice) —
`k` over the share the optimizer expects to pass the other conditions
first, then as many as the share passing so far needs, at least as many
again — until `k` passed and every row tied with the `k`-th passing one
has been read (a lookup each, in that order: it stops at the `k`-th
exactly — a merge with the table's scan, as a served condition's rows
are read, measured slower here; PLAN.md §M14.21 T5b); the sort and the
limit above order them — by the scores the ranking gave with the rows
(`RankAsk::values`, §8.17): `score()` does not analyze a returned row's
text again (PLAN.md §M14.21 T5c); `text_score` scores the rows only
where the index cannot rank them (a query of `score` not the
condition's).
`n` is `k` where no other condition is, else four times the rows the
expected share takes; every match is scored where `n` is a 64th of the
matches or more (about: no more than the documents or the leaves'
documents together), and where the first `n` run out before `k` pass,
a second pass takes four times the rows the share seen so far needs (by
the same rule), a third every match — never more than two passes and a
full scoring.

A bag of words (one term, or optional terms only) is scored by
**block-max MaxScore** (Turtle and Flood's; Lucene's
`MaxScoreBulkScorer`, `View::live_matches` → `max_score`): the threshold
is the `n`-th best score of the versions found so far (`Top`); documents
in windows of 4,096 (the first a leaf the threshold leaves essential
over the segment holds); in each, the leaves sorted by their bounds
there — their blocks' impacts' best score, by the snapshot's statistics,
a unit more — and those whose bounds together stay below the threshold
*non-essential*: a document only they hold cannot reach it, a window
none is essential in is skipped.  The essential leaves' postings are
summed term at a time into the window's buffer; the documents found that
may still reach the threshold are the candidates; each non-essential
leaf, best bound first, is matched against them — its postings read
through where they hold four times the candidates or fewer, else each
candidate looked up (`Cursor::advance`: blocks skipped by their last
documents, undecoded) — and candidates that can no longer reach it
dropped.  A term in one block is decoded into its cursor once, its
bound the score of its greatest frequency in its shortest text; with no
threshold (every match wanted) the leaves' postings are summed term at
a time over the segment, no windows (`every_match`).  Scores are summed
in fixed point, units of 2⁻³²
(`score::fixed`), in the index and on rows alike: integer sums, the same
whatever order the terms are added in, so MaxScore adds them in its own
and the numbers are still a row's (as PISA's and JASS's quantized
scores, far finer: 2.3 × 10⁻¹⁰).  A block's bound is its best impact's
score rounded as a part is, plus a unit, so only documents that cannot
reach the threshold are skipped: the ties of the `n`-th stay.  Any other
query is scored document at a time over cursors into each leaf's
postings.  A version is counted only where a tombstone in the delta
names it: a segment's document not marked deleted is otherwise live and
the only copy of its row (`View::live_matches`) — the copies of a named
row are of one text and score alike, so a threshold another reaches
leaves none of them out; only versions not named raise it.

*Tests:* `score.rs` — the formula against a computation by hand, sums
over the tree, phrases, prefixes; `store.rs` — MaxScore's matches over
segments of many windows (windows skipped, documents skipped to, deleted
documents) against every document scored on its text, at `n` from 1 to
all: the best, their ties, the same scores; `59_text_score.slt` — scores against
a computation outside, the refusals, `EXPLAIN`, the first rows with an
offset, ties; `tests/text_index.rs` — at every step of its writes,
seals and merges, eleven queries' first seven rows by score through the
index against the same scored on the rows (scores to the last bit, ties
broken alike); `pruned_as_scored_in_full` — a Zipf vocabulary, texts of
very different lengths, an index built on four workers, deletes in
segments and the delta: seven queries at five `k` with three filters,
through the index and on the rows, alike.  `bench/text/beir.py` checks the rankings against
Anserini's and ParadeDB's on BEIR (docs/benchmarks.md).

**On every kind of table** (§M14.21 T8c): a text or sparse index is a
table's whatever its storage — it is told each row written and builds
over the rows the storage gives (§8.15), `row`, `column` and
`row,column` alike — and `CREATE INDEX` on a partitioned table makes one
on each partition (§8.16).  A partitioned table's query is its
partitions' scans, each served by its own index: `@@`'s rows, and the
first `k` by BM25 or by `<#>` from each, the sort above keeping the first
`k` of them — their scores read from the indexes (`with values`) where
every partition's gives them, else computed again on the rows kept —;
`rrf` and `convex` likewise (§8.20).  BM25's
statistics are the partitioned table's — documents, their length and
each term's documents summed over its partitions' indexes
(`text::index::stats`: each partition's index of the same definition,
looked for past the table's place where the partition has indexes of its
own) —, so a row scores as in one table, whichever partition holds it;
under row-level security, those of the partitions the policies let the
statement read (`text_stats`'s fourth argument; §9, "Retrieval under
it").
*Tests:* `tests/text_tables.rs` — a `row`, a `column`, a `row,column`
table and one partitioned into partitions of each storage, the same rows
written to each: built over a load, then inserts, updates, deletes, rows
moved between partitions, and sealed; at each step eight queries' rows,
their first seven by score with three filters, highlights and snippets,
the first by `<#>` and `rrf` and `convex` of both alike to the `row`
table's (scores to the bit), served by the indexes (the scores read from
them), and the integrity check.  On BEIR (`bench/text/beir.py --layout`,
docs/benchmarks.md) a `column` table ranks as fast as a `row` one, one
partitioned four ways in about twice the time, the same nDCG@10.

**Text queries** (§M14.21 T2, `text/query.rs`): `text @@ query` is true
when the text matches the query.  The syntax is Lucene's, the subset of
it one column needs, so what people and models already write works:

| Query | Matches |
|-------|---------|
| `word` | the word, analyzed as the text is; a word the analyzer makes several terms of (`e-mail`, `P/E`, any word under `trigram`) is a phrase of them; a stop word is dropped |
| `"some words"` | a phrase: the terms at consecutive positions (a dropped stop word keeps its place) |
| `"some words"~N` | the phrase within `N` moves (Lucene's slop: a word between is one, a transposition two; `N` up to 1,000) |
| `word*` | any term starting so — lower-cased, not stemmed (Lucene's normalization) |
| `word~`, `word~1` | any term within 2 (1) edits — insertion, deletion, substitution, transposition of neighbours; lower-cased, not stemmed |
| `a b` | either (Lucene's, Tantivy's, Elasticsearch's default: ranked search wants any of them) |
| `+a b` | `a` required, `b` then only ranks |
| `-a`, `NOT a` | without `a`; a query of exclusions only matches the texts without them |
| `a AND b`, `a OR b`, `( … )` | `NOT` binds tightest, then `AND`, then `OR`, then words side by side |

`AND`, `OR`, `NOT` are operators in upper case only; `+` and `-` only
before a word (`C++`, `a - b` are words).  Other punctuation breaks words
as the analyzer does, so a question typed or generated as plain text is
a query.  A malformed query — an open quote or parenthesis, `a AND`,
`~3` — is a `42601` error with the character it was found at.

The query is parsed once into its distinct **leaves** (exact, prefix and
fuzzy terms) and a tree of `Leaf`, `Phrase` and Lucene's `Bool { must,
should, not }` over them; a text is analyzed, each term's positions
noted for the leaves it matches, and the tree evaluated.  A phrase's
occurrences come from one function (`query::phrase`) wherever positions
are read — a row's text, a segment's postings, BM25, a highlight:
exactly, each position of its first term the others follow at their
offsets (binary search); within a slop, Lucene's `SloppyPhraseMatcher`
— each term's position less its offset, the least moved on (through the
positions that keep it least, so the tightest occurrence from there
counts), an occurrence where the greatest less the least is at most the
slop, weighing 1 / (1 + that) in BM25's frequency (§M14.21 T6; a term
twice in one phrase may share a position, as Lucene's would without its
repeats' rule).  The analyzer is a third,
optional argument of the operator's function, which the binder gives
from the column's text index — one meaning with or without an index;
without one it is `simple`.  The batch kernel parses a constant
query once a vector; a row at a time, a per-thread cache keeps the last
query parsed.

**Highlights and snippets** (§M14.21 T6, `text/highlight.rs`):
`highlight(col @@ q [, start, stop])` — the text with what the query
found marked, `<b>` and `</b>` by default — and `snippet(col @@ q [,
start, stop, ellipsis, words])` — its best window of `words` terms
(PostgreSQL's `MaxWords`, 35; 1 to 1,000), marked, `...` where the text
goes on.  Functions of the condition, as `score` is: the binder binds
them (`ScalarFunction::of_condition` / `bind_condition`, §8.12) as
`text_highlight(text, q, analyzer, …)` and `text_snippet(…)` of the
`@@` call's operands — its analyzer the column's text index's, `simple`
without one — so a text is analyzed as `@@` analyzes it; of anything
but `@@`, refused (`0A000`).  Marked: each word an exact, prefix or
fuzzy term finds, each occurrence of a phrase (within its slop) from its
first word to its last as one mark (SQLite FTS5's `highlight`), nothing
only an exclusion names; overlapping marks are one; the text between is
kept as it is, not escaped (`ts_headline` neither).  The snippet's
window holds the most distinct leaves, then the most marked terms, the
earliest of equals (FTS5's order), and is moved to put its marks in the
middle where they leave room; a text with nothing found gives its first
`words` terms, an empty one nothing.

*Tests:* `query.rs` — the operators, phrases across stop words, phrases
within a slop and their weights, prefixes
and fuzzy terms under a stemmer, plain text as a query, syntax errors,
the edit distance, and any string as a query (proptest: an error or an
answer, never a panic); `highlight.rs` — marks, phrases as one, slops,
prefixes, stems, overlaps, snippets' windows; `57_text_queries.slt` —
`@@` on rows, `NULL`s, a query that varies row by row, the errors, in
every executor mode; `60_text_highlight.slt` — highlights and snippets
with and without an index, slops ranked by the index against a score
computed by hand; `tests/text_index.rs` — two phrases within a slop
among its queries, the index's rows and scores the rows' at every
step.

### 8.20 Hybrid search (`hybrid`, §M14.21 T7)

Rankings fused in one query: `ORDER BY rrf(r1, r2, …) DESC LIMIT k`
(2 to 8 rankings) and `ORDER BY convex(r1, r2, α) DESC LIMIT k`, over
one table's scan (with its filter and row-level security; a partitioned
table's, its partitions' scans):

```sql
SELECT id, snippet(body @@ $2) FROM docs WHERE tenant = $1
ORDER BY rrf(score(body @@ $2), emb <=> $3) DESC LIMIT 10;
```

A ranking is greatest first, a distance (`<->`, `<=>`, `<#>`, `<+>`,
`…_distance`, `negative_inner_product`) nearest first; a function whose
rows are a condition's (`ScalarFunction::found`: `score(body @@ q)`'s
are `body @@ q`'s) ranks only those.  Each ranking gives its **list**:
its first `window` rows — 100, or the limit and the offset where more —
of the rows the query keeps, ties by the primary key (Elasticsearch's,
OpenSearch's and Weaviate's `rank_window_size`).  `rrf`: Σ 1 / (60 +
rank) over the lists a row is in (`rank()`, ties share one; Cormack,
Clarke and Büttcher's).  `convex`: α·n1 + (1 − α)·n2, each ranking
min-max normalized over its own list — (x − min) / (max − min), a
distance (max − x) / (max − min), 1 where all are equal — and 0 for a
row not in that list or `NULL` there (OpenSearch's `min_max` with an
arithmetic mean, Elasticsearch's linear retriever, Weaviate's
`relativeScoreFusion`).  Elsewhere — no limit, a join, a fusion not the
first sort key — the call is refused (`0A000`).

`hybrid::fused`, an optimizer pass after `narrow`, rewrites `Limit` →
`Sort` (first key the call) → `Project` over a scan, or an `Append` of a
partitioned table's: each list a `Limit` over a `Sort` of a projection of
the scan (the condition of a `found` ranking added to its filter, each
partition's) — which `ranked` (§8.17) then serves from
the index on its column: the text index's first rows by BM25 with their
scores (`with values`), HNSW's nearest — then a window over the list
(`rank()`, or `min` and `max` over all of it) and a projection to the
candidate's columns and the fusion's slots (its rank, or its value and
its list's bounds; the other lists' `NULL`); the lists `UNION ALL`, one
row a candidate by an aggregate grouped by the primary key and the
columns read above (`max` of each slot), and the call replaced by the
fusion of the slots.  No ranking is computed again over the candidates:
a list's values come from its index where it has one.  Without an index
the same plan reads every row.

*Tests:* `tests/hybrid.rs` — `rrf` and `convex(…, 0.3)` against the
fusion computed in Rust from every row's score, match and distance, for
`k` 1, 10 and 50, with a filter and without, with HNSW and without; the
columns read above the fusion; the plans (the text index's first 100
with values, HNSW's 100 nearest on 12,000 rows); the refusals.

### 8.21 Sparse vector index (`text::index::sparse`, §M14.21 T7b)

`CREATE INDEX … USING sparse (sv [sparsevec_ip_ops])` on a `sparsevec`
column ranks `ORDER BY sv <#> q LIMIT k` — the inner product, greatest
first — exactly, from an inverted index: the text index's storage
(§8.19: delta, tombstones, seals, merges, snapshots, the integrity check)
with *weighted* documents.  A dimension is a term (its number in eight
hexadecimal digits, so the dictionary's order is the dimensions'); a
component's weight is the term's frequency in the postings,
`segment::weight_bits` — the `f32`'s bits in the numbers' order (a
negative's flipped, a positive's sign bit set), so a block's impacts give
its greatest weight; no positions (`Doc::weights`; the delta's encoding
marks a weighted term by 0 positions, which a text's never has, so old
deltas read as before; `segment::merge(…, weighted)` copies weights, not
positions).  A query is the bag of its dimensions, each leaf weighing
its component (`Scorer::dot`): block-max MaxScore over the same cursors
as BM25's, a block's bound its greatest weight times the query's.

Exact: the index sums the products in units (2^-32, each rounded once),
`<#>` in `f64` in dimension order — within `MARGIN` (1,025) units a leaf
of each other while each product is under 2^16 (`Scorer::dot` notes one
past it).  `rank` gives every row it scores within that of the `k`-th
passing (filters and row-level security through `keep`, as the text
index's), the projection computes `<#>` of each and the sort keeps the
first `k`: a scan's rows.  It gives up — the rows are read — for a query
weight not positive, fewer than `k` rows sharing a dimension with the
query or a `k`-th product not above the margin (the rest tie at 0), a
product too large, and another condition's rows to rank among.  `NULL`s
are not indexed.  `EXPLAIN`: `Index Scan using ix on t (k nearest sv to
q)`.

*Tests:* `tests/sparse_index.rs` — four queries ranked by the index
against the same order on every row (`(sv <#> q) + 0`), `k` 1, 5 and 20,
with filters passing all, half and a tenth, a tenth of the weights
negative, ties, `NULL`s, built, after inserts, updates and deletes in
the delta, sealed and merged, the integrity check at each step; a
negative query weight and dimensions no row has read the rows; the
refusals.  `segment.rs` — `weight_bits`' order and round trip, a
weighted document's encoding.

### 8.22 PostgreSQL's text search (`modules/pg-compat` `tsearch`, §M14.21 T8)

pg-compat brings PostgreSQL's `tsvector` and `tsquery` — its text forms
both ways (`'cat':2 'mat':6A`, `'cat' & !( 'dog' | 'mice' )`, `<N>`,
`:*`, weights), `regconfig` a name for `text` — the makers
`to_tsvector`, `to_tsquery`, `plainto_tsquery`, `phraseto_tsquery`,
`websearch_to_tsquery` (`[cfg,] text`), and `@@` between a `tsvector` and
a `tsquery` (either way round; `text @@ tsquery` by `simple`).  A
configuration is nucleus's analyzer of the name (`english`, `hungarian`,
…, `pg_catalog.` dropped; none named: `simple`): a `tsvector` is its
terms at their positions plus one.  Queries are built as PostgreSQL
builds them — each operand analyzed, its terms a phrase by their
positions, stop words cleaned out with the phrase distances across them
kept (`cat <-> the <-> mat` is `'cat' <2> 'mat'`; `<N>` up to 16,384,
and the distance after the clean-up added unchecked, as PostgreSQL's:
`cat <16384> the <-> dog` is `<16385>`) — and evaluated as its
`TS_execute`: a phrase's parts' positions merged per operator, `&` under
a phrase where both match, a `NOT` under one where its operand does not,
weights filtering positions, a term without positions a "maybe" (no
phrase matches it); the empty query matches nothing, `!x` the empty
vector.

**The rewrite** (`ScalarFunction::rewrite`, §8.12): `to_tsvector(cfg,
e) @@ maker(cfg, 'literal')` — what a PostgreSQL client writes for a GIN
index on `to_tsvector(cfg, e)` — binds as nucleus's `e @@ q` by the
analyzer `cfg` (§8.19), which a text index on `e` analyzing so serves,
when `q` can say the query exactly: each operand a quoted phrase of its
words, kept only where the analyzer finds the same terms in it; a prefix
as its stem and `*`; `&`, `|`, `!` as `AND`, `OR`, `NOT`; a phrase of
words a step apart as one quoted phrase, kept only where the analyzer
gives them joined the positions PostgreSQL's chain has.  Otherwise —
weights, other distances, a phrase over operators, a query of stop words
only, a parameter, different configurations — `@@` is computed on the
values.  Departures: nucleus's analyzers, not PostgreSQL's parser and
dictionaries; positions not capped at 16,383 nor 256 a term.

**Ranking and headlines** (`tsrank`, `tsheadline`, §M14.21 T8b):
`ts_rank` and `ts_rank_cd` (`[weights,] vector, query
[, normalization]`; weights `{D, C, B, A}`, default `{0.1, 0.2, 0.4,
1.0}`; normalization flags 1, 2, 4, 8, 16, 32) computed as `tsrank.c`
computes them — `ts_rank` in `real` with C's promotions, `ts_rank_cd` in
`double precision` — and the query's operands sorted by PostgreSQL's own
`qsort` (unstable past six items: which of `a` and `a:*` counts follows
it), so the values are PostgreSQL's to the bit.  `ts_headline([cfg,]
document, query [, options])` as the default parser's `prsd_headline`
and `generateHeadline`: the text a list of tokens — `simple`'s words,
the text between two words one token, a number never a headline's end —
each word the operands its terms match (a word matching two repeated);
the query's covers (`hlCover`, by `TS_execute_locations`, each checked
on its words); the best stretched to `MinWords`–`MaxWords` words
(`mark_hl_words`), or the best `MaxFragments` fragments
(`mark_hl_fragments`) joined by `FragmentDelimiter`; the matches between
`StartSel` and `StopSel`; `HighlightAll` the whole text.  Options are
`deserialize_deflist`'s `key = value` list (quoted values; errors as
PostgreSQL's: `MinWords must be less than MaxWords`, `unrecognized
headline parameter`, …).  Departures: a query whose `OR`s combine more
than 4,096 sets of matches (or 2²⁰ positions) — `TS_execute_locations`
makes one of each pair of an `OR`'s sides', so `(a & b) | (c & d) | …`
doubles with each `|` — is `54000`, not the memory and minutes it would
take (a fuzzing find; PostgreSQL has no bound); UAX #29's words (PostgreSQL's
parser splits `don't` and hyphenated words), HTML tags kept as text.

**On the wire** (§M14.21 T8c): PostgreSQL's front end sends them as
PostgreSQL's types — `tsvector` oid 3614, `tsquery` 3615, in `pg_type`
with their arrays (3643, 3645), named by `format_type` and
`to_regtype`, so a column's type is theirs in `pg_attribute` and
`\d` —: in text format their text forms, in binary format as
`tsvectorsend` and `tsquerysend` give them (the term count, each term's
bytes and a zero, its position count, each position with its weight in
the top two bits; the item count, the items in prefix order — an
operator before its right operand, then its left —, an operand's
weights as bits, whether a prefix, its bytes and a zero, an operator's
code and a phrase's distance); and it takes them as parameters either
way, a binary one checked as `tsvectorrecv` and `tsqueryrecv` check
it (`22P03`; a query nested deeper than 10,000 refused too, its tree read
without recursion).  `tsvectorsend(v)` and `tsquerysend(q)` give the
binary forms in SQL, as in PostgreSQL.  Positions past 16,383, or past
256 of a term, which nucleus's values keep, are sent as PostgreSQL would
have kept them (capped, each once with the greater weight, the first
256).  A `tsquery` is what its text form reads back as: PostgreSQL's
prints `a & (b & c)` as `'a' & 'b' & 'c'`, which reads back as
`(a & b) & c`, and a nucleus value — whose text form must read back as
it (§M14.19's laws) — of either is that one: an `&` of `&`s, an `|` of
`|`s, grouped from the left, which matches, ranks and headlines alike;
its binary form is `'a' & 'b' & 'c'`'s, and the two are equal
(PostgreSQL's are not).  nucleus's own protocol, whose sessions do not
have the module, sends a value as any registered type's (`ncp` tag 11,
§10: the name and the binary form, here its text form's UTF-8): the
drivers give a value of a type they do not know (Rust `Value::Other`,
Python and JavaScript `Ext`, Java `Ext`, C `NC_EXT`), and a text
parameter is taken where a column holds one.

*Tests:* the module's `tests/tsearch.rs` — 5,407 cases PostgreSQL 18
answered (`tests/tsearch_pg.tsv`, by `bench/text/tsearch_pg.py`: random
vectors and queries, phrases at distances 0–3 over every operator,
prefixes, weights, terms without positions, and the makers' queries,
text forms included, the longest distances; `ts_rank` and `ts_rank_cd`
six ways a case, to the bit; headlines of random English with 11 sets of
options, to the byte; 305 values' binary forms, to the byte, the edges
among them) alike; 400 random queries of the four makers by the rewrite
and over stored `tsvector`s alike, without the index and through it, on
a `row` table, a `column` one and one partitioned into partitions of
each storage; the plans served and not.  `tests/wire.rs` — the types
through rust-postgres (their oids, PostgreSQL 18's binary forms as
parameters and results, `a & (b & c)` read as `(a & b) & c`, a malformed
one refused) and through nucleus's protocol (the Rust driver's
`Value::Other`, a text parameter).  `tests/slt/03_text_search.slt`
(PostgreSQL 18's results); unit tests of the printer, the clean-up, the
evaluation, the rewrite's text queries, and the binary forms (round
trips, the capped positions, what `tsvectorrecv` and `tsqueryrecv`
refuse, the depth).

### 8.23 Embedding models (`models`, `modules/embeddings`, §M14.22 E2b)

`CREATE MODEL [IF NOT EXISTS] m USING provider [WITH (option = value,
…)]` defines a model (catalog `00 15 <name>`); `DROP MODEL [IF EXISTS]
m`.  The *provider* is registered for the process
(`models::ModelProvider`, `Registry::add_model_provider`; modules reach
it as `ext::models`): it checks its options — refusing any it does not
know, `22023` — and says the model's dimensions (1 to 16,000) and batch;
it never reaches the network then.  Built in: `hashing` (options
`dimensions`, default 256, and `analyzer`, default `simple`): an
analyzer's terms hashed into buckets (feature hashing without signs, so
words never cancel), counted and scaled to length 1 — no model, no
network.  The `embeddings` module (in the `nucleus` tool) adds `openai`
(any OpenAI-compatible endpoint), `cohere` and `voyage` (its README).
Three options are the core's: `secret` (a secret, §9, whose value the
provider gets when it calls; naming one needs `USAGE` on it, and a
secret is not dropped while a model names it, `2BP01`), `query_prefix`
and `document_prefix`.

**Where a model may call.**  A provider names the addresses a model's
options point it at beside its own (`ModelProvider::urls`: the
`embeddings` module's `url`).  A model made by an administrator may call
any; anyone else's only those under the database's `model_urls`
(`ALTER DATABASE nucleus SET model_urls = 'https://api.mistral.ai/v1,
http://localhost:11434/v1'`, an administrator's): the same scheme and
host (with port), and a path under the prefix's at a `/`
(`models::url_under`; `…/v1` does not admit `…/v10`, nor
`api.example.com` `api.example.com.evil.net`).  Checked when the model
is made and at every call by its owner's standing (an owner without a
role record is the unclaimed database's administrator), so a URL taken
off the list is not called again (`42501`, a hint naming the setting).
A provider's own address (OpenAI's, Cohere's, Voyage's) needs no
listing; plain HTTP still only to loopback (`nucleus-http`).  So a role
that may make models cannot point one at the server's network — an
internal service, a cloud's metadata — unless an administrator lists
it.

`embed(text, m [, 'query' | 'document'])` returns the text's `vector`
(dimensions unconstrained; a `vector(n)` column checks them, `22000`);
a document by default.  The model's prefix for the kind is put before
the text, and a provider whose API takes the kind itself (Cohere,
Voyage) is told.  Calling one needs `USAGE` on the model (`GRANT USAGE
ON MODEL m TO r`; its maker owns it; making one needs `CREATE` on the
database).  `embed` is stable: in a ranking (`ORDER BY v <=> embed($1,
m, 'query')`) the query's vector is computed once.  Vectors are kept in
a cache for the process — by SHA-256 of the model's definition, the kind
and the text; 32 MB, the older half dropped when full — so a text is not
sent twice while kept, nor twice in one call; the vectorized executor
sends a batch's texts in calls of the model's batch (`call_batch`).  A
provider's answer is checked: as many vectors as texts, each of the
model's dimensions, finite.  Failures: `58030` where trying again may
help (no connection, 429, 5xx — tried once more first), `55000` where it
will not (a refused key, an unknown model).  A remote call ends within
the time its statement has left (`models::Request::time_left`, from
`statement_timeout`; `ext::time_left` on the statement's own thread),
at most five minutes, the retry's pause included — `nucleus-http`'s
`Request::total` bounds a whole exchange, so a server dripping a byte
within each read's timeout cannot hold a call.

`nc_catalog.models` (`name`, `owner`, `provider`, `dimensions`,
`max_batch`, `secret`, `query_prefix`, `document_prefix`, `options`, `files`, `bytes`,
`created`, and the process's `calls`, `texts`, `cached`, `errors`,
`total_ms`, `tokens`, `throttled_ms`, and the limits of §8.27; the
models the current role may call) and
`nc_catalog.model_providers` (`name`, `remote`).  Tests:
`tests/models.rs` (`hashing` end to end, privileges, prefixes, the
secret given, one call for a ranking, the cache, a column table's 2,000
rows in batches), `modules/embeddings/tests/providers.rs` (servers on
loopback answering as OpenAI, Cohere and Voyage: the requests, the key,
answers out of order, a 429 tried again, a 401 without the key in the
error, a server down, a dripping server cut off at the statement's
`statement_timeout`).

Local models (`modules/local-models`, §M14.22 E3, in the `nucleus`
tool): `CREATE MODEL m USING local WITH (huggingface = 'org/name' [,
revision = 'main'] | path = '/dir' [, pooling = 'cls' | 'mean'] [,
threads = n] [, batch = n])`.  The provider *fetches* the model's files
when it is made (`ModelProvider::fetch`, the only time a provider reads
files or the network outside a call): `tokenizer.json`, `config.json`,
`model.safetensors` and `1_Pooling/config.json` where there is one —
from Hugging Face (`https://huggingface.co/<repo>/resolve/<revision>/…`,
redirects followed to `https://`, a large file checked against the
SHA-256 the hub announces in `X-Linked-Etag`; another `endpoint`, and a
`path` on the server, only for administrators, `42501`).  A file may be
at most a quarter of the machine's memory, and 8 GB (it arrives in
memory, and its weights run there); the download, all its files, ends
within the statement's time, and an hour.  The core keeps
the files with the model by content — `00 16 <SHA-256> <chunk u32>`, 32
KiB chunks; the record lists their names, digests and lengths — so a
backup or a replica has them, two models from the same files store them
once, and `DROP MODEL` removes them with the last model that keeps
them.  `define` loads the model (a model that cannot run is refused when
made, `55000`) and gives its dimensions; a call reads the files through
`models::Files` (their digest checked) only when the process has not
loaded them (four models kept, by `Files::id`), and runs them on
`threads` (the machine's cores by default).  `nc_catalog.models` shows
`files` and `bytes`; `model_providers` shows `local` as not remote.

Its tokenizers read a Hugging Face `tokenizer.json` — WordPiece behind
BERT's normalizer and pre-tokenizer, Unigram behind SentencePiece's
precompiled character map (by grapheme cluster, UAX #29) and Metaspace —
and give the ids `tokenizers` gives: special tokens in a text are those
tokens, a text is cut with its closing token kept, and anything else a
file may hold is refused by name.  BERT's character classes are Unicode
8's, as `tokenizers`' are (`scripts/gen-tokenizer-tables.py`).
Checked by `bench/embed/tokens.py` (corpora, every code point, random
mixtures: all the same) and `modules/local-models/tests/`.

Its encoder reads `config.json` (BERT, RoBERTa, XLM-RoBERTa; GELU,
absolute positions, a RoBERTa's starting after its padding token's) and
the safetensors weights (F32, F16, BF16; the linear layers packed once
for the matrix product), pools by sentence-transformers' `1_Pooling`
(the first token or the mean) and scales to length 1.  A batch's texts
are one matrix of their tokens, end to end (no padding, no mask), cut to
the model's 512 positions; threads take whole texts, about equal work
each, so a text's vector is the same bits alone, in any batch and on any
number of threads.  The kernels (`ext::kernels`, from `nucleus-kernels`):
`matmul` over a `PackedB` (BLIS's structure: 8 × 12 register tiles on
NEON, 6 × 16 on x86; every output one chain of fused multiply-adds in
order, so the same bits at every CPU level, held to the naive chain by
its test), `gelu` (exact, by a rational `erf`), `softmax_rows`,
`layer_norm`, `add_assign`.  The x86 `Avx2` level now needs FMA too.
Checked by `bench/embed/encoder.py` against ONNX Runtime on the
publishers' f32 exports.

### 8.24 Generated columns and embedding columns (`dml`, `embedding`, §M14.22 E4)

`c type GENERATED ALWAYS AS (expr) STORED`: the expression, over the
row's other columns, is computed on every write of the row — `INSERT`,
`COPY`, `UPDATE` (of any column), a foreign key's cascade, `ALTER
COLUMN … TYPE` of a column it reads — by `Writer::complete` before the
row's constraints are checked, and stored like any value (indexed,
searched, checked).  A value is never given: naming the column in an
`INSERT`'s or `COPY`'s list or an `UPDATE`'s `SET` is `428C9`; without a
list, an `INSERT`'s values and a `COPY`'s fields are the columns that
are not generated.  The expression may not read a generated column, call
a volatile function (`42P17`) or hold a subquery (`0A000`), nor be in
the partitioning; `DEFAULT` with it is `42601`; `VIRTUAL` is refused
(`0A000`).  `ALTER TABLE … ADD COLUMN … GENERATED`
computes it for every row.  The table record (version 15 on) keeps a
column's generation after its statistics: `0`, `1 <expr>` or `2 <expr>
<model> <version u32> <next model?>`.  `nc_catalog.columns` shows
`generated` (`stored`, `embedding`), `generation_expr`, `model`,
`model_version` and `next_model`; pg-compat shows
`attgenerated = 's'`, the expression in `pg_attrdef`, and
`information_schema.columns.is_generated` / `generation_expression`.

`v vector GENERATED BY EMBEDDING (expr) USING m`: the vector of the text
`expr` gives, made by model `m` in the background.  When made: the model
exists and the maker has `USAGE` on it; the type is `vector` of the
model's dimensions (`vector` alone takes them, `42804` otherwise); the
column may be NULL, is not in the key, and the table has a primary key
(`42P17`); the expression calls no model (`embed`, `0A000`: the worker
computes the text, not the role that wrote the row, and the column's
model is its `USING`).  A model used by a column or a chunk table is not
dropped (`2BP01`); dropping the table drops its jobs.  `ADD COLUMN` and
`SET MODEL` read the table validated, so a row a writer commits while
they run makes them conflict (`40001`, run again) instead of going
without a job.  `embed(q)` without a model, an operator's
operand beside such a column (`ORDER BY v <=> embed($1)`), is the
binder's `embed(q, 'm', 'query')`: the query embedded by the column's
own model.

The queue (`embedding`): `00 17 <table id u32> <column u16> <primary
key>` → version, enqueued (µs), attempts, not-before (µs), failed, the
last error.  An insert puts a job for each new row; an update puts one
when a column the expression reads changed (compared as values), and
moves a row's job with its key; a delete removes them — all in the
writer's transaction, a job a row and column, so a row written five
times while pending is one job.  A **round** (`embedding::work`) takes up
to 256 due jobs (not-before passed, the model's circuit closed), reads
their texts at one snapshot, calls the models (`embed_unchecked`: the
maker's `USAGE` was checked when the column was made; the models' cache
first; a batch refused as a whole by an error that will not pass is
tried a text at a time), then writes in one transaction a group: for
each job still as read, the row's vector if its text is still the one
embedded (else the job is left for the next round), the job removed; a
NULL text or a row gone just removes it; a text whose expression fails
for a row (a division by zero, say) fails that job, not the round.  A
commit that conflicts leaves the group's jobs for the next round, and a
round that panics is the round's error (the driver freed, the server's
worker alive).  Failures that may pass (`58030`,
`40001`, `57014`, `53300`, `53400`): attempts + 1, not before now + the
provider's `Retry-After` (`models::retry_hint` in the error's hint,
`models::retry_after` reads it) or a full-jitter backoff (a draw in 0 …
min(5 min, 1 s × 2ⁿ⁻¹), from the database's random source).  Others:
failed at once, tried again in an hour or when the row's text changes.
Five failures in a row that may pass open the model's circuit (per
database, in memory): no calls for 30 s, doubling to 5 min while it
reopens.  Rounds run after a session's statements
(`embedding::after_statement`, when a job may be due: a flag set by a
put, or the earliest not-before reached; one round at a time a database)
unless a background worker serves the database (`embedding::serve`,
started by the `nucleus` server: rounds while jobs are due, else asleep
until a job is put or comes due — woken again once the writer that put
it has committed, since a job put is seen only then).  A round that
embedded or cleared jobs vacuums the queue's range after its commit
(`Kv::vacuum_range`, RocksDB's queue pattern as an HNSW index's delta,
§8.18): else every statement that waits for the queue steps over the
done jobs' tombstones until the whole vacuum runs — 12 ms a statement
after 100 000 rows were embedded, 1 ms with it (§M14.24 R4).

Pending rows, by the session's `embedding.pending`: `include` (the
default: each row's vector as it is — NULL before its first, the old one
while a new one is made), `skip` (the binder puts `NOT
embedding_pending(t)(pk…)` over each scan of a table with embedding
columns: rows with a job, failed ones too, left out), `wait` (before a
query takes its snapshot, rounds until only jobs failed for good are
left, sleeping on the database's clock until a retried job is due; past
the statement's time — `statement_timeout`, else a minute — `57014`; in
a transaction whose snapshot is taken, `25001`).  `Kv::sleep` waits on
the platform's clock, so the simulation passes the time.
`nc_catalog.embedding_jobs` (`table_name`, `column_name`, `model`,
`key`, `state` — `pending`, `retrying`, `failed` —, `attempts`,
`enqueued`, `next_attempt`, `error`; the tables the current role may
read).  Tests: `crates/testkit/slt/61_generated_columns.slt`,
`tests/embedding_columns.rs` (kept current, outages, backoff, the
circuit, Retry-After, the three modes, a refused text, a writer racing a
round, a crash at any I/O point of a workload of writes and rounds).

**A column moved to another model** (§M14.22 E5): `ALTER TABLE t ALTER
COLUMN v SET MODEL m2` (the table's owner; `USAGE` on `m2`; not on a
partitioned table) records `m2` as the column's next model and puts a
job a row under the column's slot with bit `0x8000` set.  Rounds take
the columns' own jobs first and fill the rest of their 256 texts with
next-model jobs, whose vectors go beside the table: `00 18 <table id>
<column u16> <pk>` → the components as f32 little endian (empty: a NULL
text).  While the column moves, a write that changes the text puts both
jobs; a key change moves both and the vector beside; a delete removes
them.  Each round, for a moving column whose next-model jobs are all
done (none left, or this round took the last), `swap` runs one
transaction: no next-model job may be left; every row rewritten
(`dml::replace_rows`) with its vector from beside (a row with none —
written while the move began — gets NULL and a job for the new model;
the scan validated, so a row written meanwhile makes it wait); the
column's dimensions the new model's, its index methods defined again and
built; its model the next, its version + 1; the store beside and the old
model's jobs removed.  A conflict leaves it for the next round.  `SET
MODEL` to the column's current model gives a move up (its jobs and store
removed); to another, starts over.  A model that is a column's next one
is not dropped (`2BP01`).  `wait` does not wait for next-model jobs; a
job failed for good holds the move until it is mended or given up.
`nc_catalog.embedding_jobs.kind` is `current` or `next` (`model` then
the next one).

### 8.25 Chunks (`chunks`, `text::sentences`, §M14.22 E6)

`chunks(text, by, size [, overlap [, model]])`, a table function: a row
a chunk — `position` (from 1), `chunk`, `start` and `length` (characters,
as `substr` takes them: `substr(text, start, length) = chunk`),
`headings` (`text[]`), `size`.  A NULL text has no chunks.  A chunk is a
run of whole units packed greedily up to `size`:

- `sentences` — UAX #29 sentences (`text::sentences`: the default rules
  SB1–SB11 over `text::sentence_breaks`, generated by
  `scripts/gen-sentence-breaks.py` from Unicode 16's
  `SentenceBreakProperty.txt`; all 512 cases of its
  `SentenceBreakTest.txt` pass, kept in `tests/data/`);
- `tokens` — UAX #29 word segments (§8.19's), a window of `size`;
- `markdown` — sections by CommonMark headings (ATX `#`…`######` with up
  to three spaces before, a closing `#` run dropped; setext `===` / `---`
  under a paragraph; none inside a fenced code block), with the path of
  headings above each (a heading closes the ones of its level and
  deeper); a chunk never crosses a section; its units are the section's
  blocks — the heading line, paragraphs between blank lines, a fenced
  code block whole.

A unit larger than `size` is cut finer (a block into sentences, a
sentence into word segments) and its pieces are packed only with each
other, so a chunk is whole units of one kind or the pieces of one; a
word segment over `size` is a chunk alone.  `overlap` (< `size`): the
next chunk begins with the last units of the one before that fit in
`overlap`, when that leaves room for a unit it did not have.  Chunks are
trimmed of white space; one that is only white space is left out.
Sizes are words (segments with a letter or a digit) — or, with a model,
its tokens: `models::count_tokens` asks the provider
(`ModelProvider::count_tokens`, `None` by default: `0A000`; the `local`
provider counts by its tokenizer, without the prefix and the special
tokens), checking `USAGE`; a chunk is counted again whole and given
fewer units while it is over.  Tests: `chunks.rs`'s own,
`slt/62_chunks.slt`, local-models `tests/provider.rs`.

### 8.26 Chunk tables (`chunk_tables`, §M14.22 E7)

`CREATE TABLE c CHUNKS OF docs (body) BY sentences | tokens | markdown
SIZE n [OVERLAP n] [USING model]`: a table of the chunks `chunks()`
(§8.25) cuts from `docs.body`, kept current with `docs`.  Its columns:
`docs`' primary key columns (names and types), `position`, `chunk`,
`start`, `length`, `headings`, `size`, all `NOT NULL`; its primary key
the documents' key and `position`; its lineage a foreign key
`c_document_fkey` to `docs` `ON DELETE CASCADE ON UPDATE CASCADE`.  The
table record (version 16) keeps a chunk table's `ChunkSpec` (the foreign
key's name, the text column's position, by, size, overlap, model) after
its columns' generations.  Made by SQL the module writes and
`session::create_table`, then filled from every document.  Needs: a
primary key on `docs`, a `text` column (`42804`), a table neither
partitioned nor a chunk table (`0A000`); `CREATE` on the schema,
`SELECT` on the column and `REFERENCES` on the key.

Kept current in the writer's transaction (chunking is local; no call
leaves the process): `Writer::new` of a table finds its chunk tables
among the foreign keys referencing it (`chunk_tables::of`); after an
insert (`store_batch`) the new documents' chunks are inserted in one
batch; after an update (`update_rows`, past the foreign keys' actions)
each document whose text changed is chunked again (`rechunk`): its
chunks read by the foreign key, matched with the new ones by text (the
same position first); unmatched old ones deleted, matched ones whose
position moved updated through negative positions (so no two meet on the
primary key), their other derived values set, unmatched new ones
inserted.  A matched chunk keeps its row, so an embedding column over
`chunk` keeps its vector and gets no job.  A key change is the foreign
key's cascade; a delete, its cascade.  `INSERT`, `DELETE`, `COPY` into a
chunk table and `UPDATE` of a derived or key column are refused
(`42809`); columns added to it are the user's.  Its foreign key is not
dropped (`2BP01`); the text column's and the derived columns' types are
not changed (`0A000`); `DROP TABLE docs` is `2BP01` while it has chunk
tables, `… CASCADE` drops them with it.  A chunk table `USING m` counts
tokens without its writers' `USAGE` on `m` (its maker's was checked),
keeps `m` from being dropped, and is filled by a validated scan (a
document committed meanwhile makes the `CREATE` conflict); neither it
nor its documents' table can be attached as a partition (`0A000`).  Tests: `tests/chunk_tables.rs`,
and the crash workload of `tests/embedding_columns.rs` keeps one.

### 8.27 What model calls cost (`models`, `budget`, §M14.22 E8)

Four more core options of `CREATE MODEL`, for any provider (positive
integers, `22023` otherwise; kept in the model record, version 3):
`batch_tokens` (the most tokens a call sends), `requests_per_minute`,
`tokens_per_minute`, `parallel` (calls at once).  A call's texts — those
the cache did not answer, each once — are packed in order into batches
of at most the provider's batch and `batch_tokens` (a text over it goes
alone; the provider says whether it takes it).  A text's tokens are
estimated as its UTF-8 bytes / 3, rounded up, or counted by the provider
(`count_tokens`) for a model with files when a token limit is set.

The rate limits are two token buckets per database and model in the
process, each holding up to a minute's limit and refilled steadily (a
redefined model's start full); a batch takes a call and its tokens (at
most a bucket's size).  Time is the database's clock, so the simulation
passes it.  A statement's call waits for the buckets (`Kv::sleep`)
unless the wait would pass its deadline — then `53400`, its hint `try
again in n ms (the model's rate limit)`.  An embedding column's round
(§8.24) never waits: the jobs get the same `53400`, come back after the
hint's wait, and do not count toward the model's circuit (`models::throttled`).
With `parallel` > 1, a model without files (a remote one) sends its
batches on that many threads, answers kept in order; a local model uses
its `threads`.

Tokens used are the provider's where it reports them
(`Request::report_tokens`: OpenAI's and Voyage's `usage.total_tokens`,
Cohere's `meta.billed_units.input_tokens`, the local model's own token
count), else the estimate.  Each statement is charged as it calls
(`budget::ModelCost`: calls, texts sent, cache hits, tokens, errors, µs
in calls and waiting for limits), its parallel workers too (they share
the statement's counter through `parallel::Ambient`): `EXPLAIN ANALYZE`
prints a `Models:` line, `nc_catalog.statements` sums `model_*` columns,
`nc_catalog.models` the process's `tokens` and `throttled_ms`.  Tests:
`tests/models.rs` (`limits_batches_and_costs`), `tests/embedding_columns.rs`
(`a_rate_limit_spaces_the_rounds`), `modules/embeddings/tests/providers.rs`
(usage reported, calls at once).

### 8.28 Memory stores and row expiry (`memory`, `expiry`, §M14.24 R1)

**Memory stores.**  `CREATE MEMORY STORE [IF NOT EXISTS] notes USING m
[WITH (merge = 0.95, analyzer = 'simple')]` makes an ordinary table of
known columns — `id uuid` (primary key, `uuidv7()`), `subject text`
(whose memory: a user, an agent, a project), `kind text` (`'fact'`),
`content text`, `embedding vector GENERATED BY EMBEDDING (content) USING
m` (§8.24), `confidence real` (1), `seen integer` (1), `valid_from
timestamptz` (now), `valid_to timestamptz`, `expires_at timestamptz`,
`source text`, `replaces uuid`, `created` and `last_seen timestamptz` —
with indexes `notes_subject`, `notes_embedding` (HNSW, cosine) and
`notes_content` (text, the analyzer given), its expiry set to
`expires_at` and its subject columns to `subject` (§8.29).  `WITH
(sealed)` (or `sealed = true`; a bare option is `true`, as PostgreSQL's)
makes a sealed store (§8.40, K4c): the table stored `sealed`, the
subject index alone — no HNSW or text index, which would hold the texts
and vectors in the clear — and the analyzer kept in its `MemorySpec`.
The table record (version 17) keeps a store's
`MemorySpec` (model, merge; from version 21 the analyzer of a store
without a text index) and any table's expiry column after the
chunk spec.  `merge` is a cosine similarity from 0 to 1 (`22023`
otherwise, as for an unknown option); `CREATE` on the schema is needed,
and the model must exist (`42704`).  The store is made by SQL the module
writes (`memory::create`), so it is a table like any other: its rows are
queried, granted, policed by row-level security, dumped and dropped as
any.

**`REMEMBER`.**  `REMEMBER text FOR subject IN notes [AS kind]
[CONFIDENCE c] [VALID FROM t] [EXPIRES t] [SOURCE s] [REPLACING id]` (the
clauses in any order, each once — `42601`; every value an expression or
a parameter) returns one row, `id` and `action`:

- With `REPLACING id`, the subject's current memory `id` is closed
  (`valid_to = now()`, kept as history; none: `42704`) and the new one
  added with `replaces = id` — `replaced`.  Whether a fact contradicts
  another is the model's judgement: the caller says which it replaces.
- Else a current memory (`valid_to IS NULL`, not expired) of the subject
  with the same text, or else the nearest by the store's model whose
  cosine similarity is at least `merge` — through the HNSW index, and
  among the subject's memories whose vectors the queue has not made yet,
  their texts embedded here (the model's cache has them: their
  `REMEMBER` embedded them), so a merge does not depend on the queue's
  pace — is merged: `seen + 1`,
  `last_seen = now()`, the greater confidence (none given keeps it) —
  `merged`.
- Else a memory is added — `inserted`.

A NULL text or subject is `23502`; a table that is not a store, `42809`.
Every step is an ordinary statement run in the caller's transaction
(`session::execute_statement`) under its privileges and row-level
security: a merge never reaches a row the caller may not see (it adds a
memory of its own), a replace finds none to close, and `WITH CHECK`
applies to what is added.  The statements are parsed once per store
(`memory::plans`).  Two concurrent `REMEMBER`s of the same new text may
both add it (no constraint says a text is one memory); `seen` then
counts on whichever a later one finds.  Its clauses are bound as one
query of casts (`memory::clauses`), which also gives a prepared
`REMEMBER`'s parameter types.

**`recall`.**  `recall('notes', subject, query [, k])` in `FROM` (the
store a text literal, `42804`; 3–4 arguments, `42883`) is bound as the
query `memory::recall_query` — `$1`… of it replaced by the call's
arguments while it is bound (`Binder::expansions`), an argument itself
bound outside the expansion, so the caller's parameters pass through:

```sql
SELECT id, kind, content, confidence, seen, valid_from, source, created, last_seen,
       rrf(score(content @@ query), embedding <=> embed(query)) AS score,
       snapshot_commit() AS as_of
FROM notes WHERE subject = $subject AND <current> ORDER BY score DESC LIMIT k  -- k: 10
```

— the subject's current, unexpired memories ranked by reciprocal rank
fusion of BM25 and the vectors' nearness (§8.20), each side within the
subject: analyzed, the text and HNSW indexes rank among the subject
index's rows; not analyzed, the subject's rows are read by its index
(§8.17) and the words checked on them.  A store without its text
index (a sealed one) is ranked exactly over the subject's current
memories alone: `score(content @@ query)` becomes `bm25(content, query,
(SELECT bm25_stats(content, query, analyzer) FROM notes WHERE subject =
$subject AND <current>), analyzer)` — BM25 by those rows' statistics,
not the store's — and the vectors' nearness is computed for each row.
It is a query: the
caller's privileges, row-level security and plan apply.  Deleting a
memory is `DELETE`; the drivers' `forget` and the MCP tool are that.

**Citations and read records** (§M14.24 R5).  `recall`'s `as_of` is
the commit its statement read (`snapshot_commit()`): a memory is cited
by its `id` and `as_of`, and `SELECT … FROM notes AS OF COMMIT as_of
WHERE id = …` reads what was cited — however it was replaced, merged
into or deleted since — while the history kept by time reaches it
(§8.7, the server's `--history`); `BEGIN READ ONLY AS OF COMMIT as_of`
then `recall` again gives the whole answer as it was.  `SET request_id
= 'gen-42'` (at most 200 bytes on one line, `22023`) records each query
the session runs while it is set — not other statements — in the audit
log (§9) as a record of kind `read`, apart from the query's
transaction (a rolled-back block keeps it): the request id, the commit
read, the tables its privilege checks looked at, the ids it returned
(its `id` column's values, up to 1 000), its parameters as literals and
its text.  `nc_catalog.reads` shows them (`request_id`, `at`,
`user_name`, `as_of`, `tables`, `ids`, `parameters`, `statement`,
`erasure`): an administrator's all, a role's own.  `FORGET SUBJECT`
reaches both: its purge removes the subject's versions however recent,
so a time within the retention no longer reads them (the past is
rewritten for an erasure, as PLAN's "overriding retention" asks), and a
read record holding the subject's value (a parameter, the statement's
text) is blanked like any audit record's detail, its erasure named.
A read record is a commit of its own: +0.5–0.7 ms to a `recall`
statement, +0.05 ms a question in batches of 16
(`tests/recall_bench.rs` with `REQUEST_ID`).  Tests:
`tests/citations.rs`.

**Batched recall and its latency** (§M14.24 R4).  A model's several
questions are one statement — one parse, one snapshot:

```sql
SELECT n, r.id, r.content, r.score
FROM unnest($2::text[]) WITH ORDINALITY AS b(q, n),
     LATERAL recall('notes', $1, q, 10) r
ORDER BY n, r.score DESC
```

— each question's rows those of its own `recall` (BM25's statistics
subquery reads the enclosing row's question: `text::score::bind` lifts
the query into it and marks it correlated when it reads one).  In the
process (release, real files, the hashing model, 100 000 memories of
1 000 subjects; `tests/recall_bench.rs`, docs/benchmarks.md "Memory
stores"): `recall(…, 10)` 0.81 ms at the median a question, a statement
parsed once and run with parameters; 0.63 ms a question in batches of
16.  `embedding.pending = wait` costs nothing extra once the queue is
empty: a round vacuums the queue's range (§8.24).

**Row expiry.**  `ALTER TABLE t SET EXPIRY (column)` — a `timestamptz`,
`timestamp` or `date` column (`42804`; unknown, `42703`; the owner's;
on a partitioned table, not a partition, `0A000`) — makes rows whose
value has passed be deleted in the background; `DROP EXPIRY` stops it.
`expiry::expire(kv, registry, table, now)` runs `DELETE FROM t WHERE
column <= now` for each table with an expiry, each in a transaction of
its own as the system (row-level security does not hide a row from its
expiry), tried again on a conflict (`40001`), a table dropped meanwhile
skipped: ordinary deletes, so foreign keys' actions, indexes and derived
rows follow.  The server's maintenance thread runs it every minute after
the storage policies (`nucleus_server::maintain_with`, which takes the
edition's registry — so a module's types and models are known;
`maintain_until` uses the built-in one).  A row expired but not yet
deleted is still seen by queries; `recall` leaves it out itself.  Tests:
`tests/memory.rs`, `slt/63_memory.slt`.

### 8.29 Erasure (`forget`, §M14.24 R2)

**Subject columns.**  `ALTER TABLE t SET SUBJECT (column, …)` marks the
columns that say whose a row is — a user, a customer, an agent: any type
— and `DROP SUBJECT` unmarks them (the owner's; an unknown column
`42703`, one named twice `42701`; on a partitioned table, not a
partition, `0A000`).  A memory store's `subject` is marked when it is
made.  The table record (version 18) keeps them as column positions
after the memory spec; a memory store of version 17 reads as marked.

**`FORGET SUBJECT value`** (an expression or a parameter; NULL `23502`;
not in a transaction block, `25001`, as the scrubbing that will follow
its commit is not transactional) deletes, in one transaction, every row
any subject column of any table names: for each table (partitions
through their parent) and each of its subject columns into whose type
the value casts — `'alice'` is none of a `bigint` column's rows, `7` is
both a `bigint`'s and a `text`'s `'7'` — `DELETE FROM t WHERE c1 = $1 OR
c2 = $1 …`, run as the caller: its `DELETE` (and `SELECT`) privileges
and its row-level security policies apply, the foreign keys' actions
and derived rows (chunks, embedding jobs, indexes) follow as for any
delete.  Tables are deleted from referencing ones first (among the
subject tables; a cycle in no particular order), so a `RESTRICT` key
between two of them does not stop it; a key from a table without
subject columns acts as declared (`RESTRICT`: `23503`, the erasure
undone — mark that table, or make its key cascade).  **All or
nothing**: after each delete the rows of the subject left are counted
as the system; any — row security hid them from the caller — refuses
the statement (`42501`) and nothing is deleted.  It returns one row,
`erasure` (the record's number), `rows` (deleted, not counting what
the foreign keys' actions deleted), `scrubbed` and `found` (below).

**The scrub** (§M14.24 R2b; `forget::finish`, after the commit, before
the row is sent).  A delete leaves a row's bytes in many places: MVCC
versions and tombstones (an index key holds the indexed values), free
pages (copy-on-write leaves the old page as it was), log segments, an
HNSW graph's vector pages (a dead node keeps its vector and key until a
consolidation; a consolidated one, until its page is written again), a
text index's segments (a deleted document's terms), column segments
(a delete only marks a row), `ANALYZE` samples, the embedding queue,
and memory: decoded index objects, column segments, a model's cached
vectors.  For every table the delete may have reached — the subject
tables, those referencing them through keys, transitively, and their
partitions — the scrub, as the system:

1. rewrites each index method's structures without the rows gone
   (`IndexMethod::scrub`): an HNSW graph's waiting rows sealed and
   folded, its dead nodes consolidated, then `hnsw::store::Index::scrub`
   zeroes the vector and empties the key of every node cut from the
   graph whose row is not current, rewriting their vector pages; a text
   or sparse index's waiting rows sealed and each segment with deleted
   documents merged alone (`text::index::store::Store::scrub`);
2. rewrites a `column` or `row, column` table's segments: the delta
   taken in, each segment with rows marked deleted written again
   without them (`column_store::scrub`; a dropped segment leaves the
   decoded-column cache whenever it is dropped);
3. takes the statistics' sample again where the table has one;
4. empties the caches keyed by a hash of contents, which cannot be told
   by row: decoded index objects (`object_cache::clear`) and models'
   vectors (`models::clear_cache`); and blanks the statement
   statistics' kept last texts (the index advisor's samples, memory
   only) holding the subject (`statements::erase`, matched as the audit
   log's details are, below);
5. runs the KV store's scrub (`Kv::scrub`, §6.1) over each table's data,
   its sample (`00 04 id`) and its embedding queue (`00 17 id`,
   `00 18 id`), and the audit log's records when it blanked any:
   versions purged past history, free pages and the log's dropped
   segments zeroed — after the snapshots older than the erasure end
   (waited for up to 60 s; else `scrubbed` is false and the bytes stay
   until a later scrub or vacuum);
6. **searches every file** of the database for the deleted rows' values
   (`Kv::find_bytes`, `nucleus_storage::scan`, §4.6): texts and `bytea`
   from 8 bytes (whole up to 64 bytes, else 32-byte windows every 128
   bytes), vectors as stored and normalized, other extension types'
   bytes, arrays' items — less what the table's kept rows hold too (the
   same text or vector found where it rightly is), and bytes of fewer
   than 8 distinct values (zeros, padding, a sparse vector: found by
   chance).  `found` is the number of places still holding one — 0 is
   the proof the erasure asks for; `NULL` when the scrub did not run
   through.

What is not scrubbed: the server's own logs (their texts are masked,
below), files outside the database's directory (exports, replicas —
each is erased where it is kept; `BACKUP`'s backups are made unreadable
for the subject by destroying its key, §8.30), a value encoded past
recognition (bit-packed numbers: a layer's own encoding must drop a
deleted row by construction, which the steps above do), and short
values (under 8 bytes) the search does not look for — they are scrubbed
all the same.

**The audit log.**  Its records of version 2 (§9) hash a detail's
SHA-256, not the detail: the erasure blanks, in its own transaction,
the detail of each record holding the subject as a literal (`'alice'`)
or the head of one of its rows' texts (8 bytes or more, as a literal
writes it), and the chain still holds; `nc_catalog.audit` shows the
detail as NULL and the `erasure` that blanked it.  A record of version 1
(written before) is hashed over its detail and is left as it is.

**The erasure record** (`00 19 <seq>`, the last number at `00 1A`;
`forget::all`): when, who (session and current user), the tables with
the rows deleted from each, the rows in all — never a value of the
subject; written in the erasure's transaction.
`nc_catalog.erasures` (`erasure`, `at`, `session_user_name`,
`user_name`, `tables` text[] — `'notes: 2'` —, `rows`, `scrubbed`,
`found`, `audit_erased`; the record's version 2 adds the last three)
shows an administrator every record and other roles their own.  `FORGET` is
always in the audit log (as a statement that changes what the database
holds, kind `ddl`), and every log keeps its text with its constants
masked — strings as `'***'`, numbers as `***` (`statements::redacted`,
which the audit log, the server's query log and the PostgreSQL front
end use; statement statistics keep normalized texts, constants as
`$n`).  The drivers' `forget_subject` / `forgetSubject` run it.  Tests:
`tests/forget.rs`.

### 8.30 Backups and subjects' keys (`backup`, `subject_keys`, §M14.24 R6)

**`BACKUP [FULL] TO 'repo' [KEEP n]`** (an administrator's; not in a
transaction block, `25001`; an absolute path on the server or a URL of a
module's object store, else `22023`) writes the database as one snapshot sees it, while others go on
writing, into a repository of backups: a new or empty directory, or one
`BACKUP` wrote (anything else in it — a backup of the format before
repositories, a stray file — `22023`).  Each backup is a directory of
the repository, `000001-full`, `000002-incr`, … numbered in order: a
**full** one holds all of the database, an **incremental** one what
changed since the backup before it — the entries written or changed and
the keys deleted.  `BACKUP TO` makes an incremental one when it can (the
repository's last backup finished, of the same branch, its kept branch
still there and unchanged), else a full one; `FULL` always a full one,
starting a new chain.  It returns `commit` (the snapshot: `AS OF
COMMIT` it reads the same), `entries`, `sealed`, `omitted`, `bytes`
(the parts', compressed), `deleted`, `kind` (`full`, `incremental`),
`backup` (its directory) and `removed` (the older backups `KEEP`
removed).

The snapshot is a branch (§8.26, `Kv::create_branch`: a checkpoint, then
a copy in constant time) named `nc-backup-<repository hash>-<number>`,
read and then kept: the next backup of the repository makes its own,
compares the two (`Kv::changed_since`), and drops the old one.  The
comparison walks the new branch's B-tree and skips each subtree whose
root page was born by the old branch's origin (a copy-on-write tree
never points to a younger page), then walks the old tree and skips the
subtrees it reaches at the same page between the same separators; the
leaves left give key ranges, and only there are the two snapshots read
side by side — a value differing written, a key gone written as a
delete (`BTree::diff_ranges`, `Engine::changed_since`; ZFS's `send` and
btrfs's compare two snapshots' trees the same way).  It is exact for
any two trees of the file and costs what changed plus the pages read to
learn their births (a changed leaf's siblings).  Where the two differ in
what decides visibility beyond a key's versions — a spilled
transaction's writes or status, a running transaction's unlogged ranges
(§5.2) — it gives no ranges, and every key is compared (the backup is
still only what changed).  A kept branch holds on to the pages it
shares, as a snapshot does: the data file keeps what was overwritten
since the last backup.  `FORGET SUBJECT` drops every kept branch before
its scrub (what they share is what the erasure removes): the next
backups are full.  Branches named `nc-backup-…` are the backups'; they
are listed with the others, and one kept for a backup of a branch other
than the main one is that branch's child — `DROP BRANCH` of it waits
for `DROP BRANCH nc-backup-…` (its next backup is then a full one).

**Where a repository is** (`backup::Target`, §M14.18 O3b): files named
by paths within it (`000001-full/part-000000`), each written whole and
seen only whole — `list(dir)`, `get`, `put`, `delete`.  Built in: a
directory of the database's file system (each file written as `.tmp`,
synced, renamed, the directory synced).  A module registers a URL
scheme (`register_target`, `ext::backups`): `modules/s3` (`nucleus-s3`)
keeps a repository at `s3://bucket/prefix` — AWS S3, MinIO, R2, B2 —,
each request signed with Signature Version 4 (`sign`, checked against
the examples of AWS's documentation), configured by the AWS SDKs'
variables (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
`AWS_SESSION_TOKEN`, `AWS_REGION`, `AWS_ENDPOINT_URL[_S3]`: another
store, addressed by path), one `PUT` an object (no multipart: a part is
about 16 MiB), retried three times on a network error or HTTP 500/503.
A scheme no module serves: `0A000`.

It is the store's entries less what is derived from them: every
secondary index's (a B-tree's, HNSW's, a text or sparse index's —
`table.indexes`' ids under the table's prefix) and `ANALYZE`'s samples
(`00 04`); the catalog, roles, grants, policies, models and their files,
secrets (sealed already, §8.24), the audit log, the erasure records, the
embedding queue and the column store's segments travel as they are.
Files (through the database's file system, `Kv::files`): parts
`part-000000`, … of about 16 MiB, each a sequence of entries — `0` key,
value; `1` a sealed one: the row's table id (or none), its keys' ids, a
nonce, the sealed key and value; `2` an audit record: key, the record
with its detail blank, keys' ids, nonce, the sealed detail; `3` a key
deleted; `4` a key of a row of subjects deleted, sealed under the keys
of its subjects as the backup before saw them (a subject forgotten
since: left out, its rows' entries are too) — and a `manifest` written
last (`manifest.tmp`, synced, renamed, the directory synced): `nucleus
backup 2`, the kind, the backup an incremental one follows (`base`),
the branch kept, the branch backed up, the commit, the time, the counts,
the tables that had statistics, `compression lz4-block`, and each
part's length and SHA-256 as stored.  No manifest, no backup (a
directory without one is skipped, its number not reused).

**Compression and encryption** (§M14.18 O3c).  A part is stored as its
entries' length (`u32`) and them compressed in LZ4's block format (the
storage's own compressor, `nucleus_kv::lz`, §M14.20 V5): about a third
of the bytes on rows of text, and faster to write and read than the
bytes it saves (docs/benchmarks.md).  With a **backup key** — 32
bytes, `nucleus server --backup-key FILE` (or `NUCLEUS_BACKUP_KEY_FILE`;
`nucleus sql <dir>` and `nucleus restore` read the same), the file
holding 64 hexadecimal digits (`openssl rand -hex 32`),
`backup::set_backup_key` in an application — each part is then sealed
by ChaCha20-Poly1305 under it, its nonce (a random base a backup,
counted up) first and its path in the repository (`000002-incr/
part-000000`) authenticated with it, and the manifest names the key by
its id (`encryption chacha20-poly1305 <id>`: SHA-256 of `nucleus backup
key` and the key, its first 8 bytes) and ends with `mac`, HMAC-SHA-256
under the key of all before it: the parts' hashes are in it, so the
whole backup is authenticated.  Nothing of the database is then in the
repository in the clear, whatever store keeps it.  A restore with no
key refuses an encrypted backup, with another key refuses it by id, and
with a key refuses an unencrypted one — whoever can write to the
repository could otherwise slip one in (`22023`); a manifest altered,
its MAC not matching: `22000`; a part that does not decrypt or
decompress: `22000`.  A backup continues a chain only made with the
same key (or both without): a new key starts a new chain.  The key must
be kept apart from the repository — lost, its backups are; the
subjects' sealing (below) is independent of it.

*Under the key hierarchy* (§M14.30 K1c).  Without `--backup-key`, a
backup is encrypted with the hierarchy's data key `backup` (made at the
first backup) when the owner's `--encrypt-backups` says so — by
default when the root key was given explicitly (`--root-key`, a
variable, a passphrase, a KMS), or once the keyring holds a backup key;
not with the database-managed root alone, which a lost disk takes with
it.  A `--backup-key` given is taken into the keyring as that data key
(the user's file, never removed), so the backups made without it later
go on with the same key and chain.  The manifest then carries the data
keys wrapped by the root — `key backup <root id> <wrapped>` and the
secrets' `key secrets …`, and `key subjects …`, the key the subject
keys' table is sealed with (never the subject keys themselves: `FORGET`
must reach every backup) — under its MAC, so the root alone restores it:
`nucleus restore <repo> <dir> --root-key FILE` (or the other root
options) unwraps the backup's key, refuses another root naming both
ids, and takes the wrapped keys into `<dir>.keyring` before it
restores — so the sealed table `--subject-keys` names opens, and the
restored database its secrets, with that root (`backup::carried_keys`;
the backup's `--backup-key` still opens it as before).  While backups
are encrypted, an unencrypted backup is refused as with a key set
(`--encrypt-backups no` restores it).

**Retention and schedule** (§M14.18 O3c).  `KEEP n` (`backup::prune`)
removes, once the backup is made, the repository's backups older than
its last `n` full ones — whole chains, oldest first, each backup's
manifest before its parts (a removal cut short leaves no half backup:
it is skipped as unfinished), a directory left empty removed
(`FileSystem::remove_dir`).  `nucleus server --backup-to <repository>
--backup-every <duration> [--backup-full-every <n>] [--backup-keep
<n>]` (`nucleus_server::backups::start`) backs up on a thread of its
own: at the start if the repository's last backup is older than the
interval, then each interval after the last; every `n`-th backup a full
one (default 7: with `1d`, a weekly full one and daily incremental
ones), a failed one tried again within five minutes, each logged.  Every
backup — `BACKUP` or scheduled — is counted in the metrics:
`nucleus_backups_total`, `nucleus_backup_failures_total`,
`nucleus_backup_failing` (1 while the last failed),
`nucleus_backup_last_success_timestamp_seconds` (the schedule reads the
repository's last at its start), `nucleus_backup_last_bytes`,
`nucleus_backup_duration_seconds`, and the schedule's
`nucleus_backup_interval_seconds` — the alerts `NucleusBackupOverdue`
and `NucleusBackupFailing` (§8.39) watch them.

**Restore tests** (§M14.18 O4).  A backup is good when it restores:
`backup::restore_test(kv, scratch, registry, repo)` restores the
repository's last backup (its chain) into `scratch`, a new database,
and checks what it made as the crash tests check a recovery —
`check::check` (catalog, rows and indexes agree, every foreign key
holds, no stray keys) and `audit::check` (the audit chain holds); a
restore that fails (a part missing, its SHA-256 differing, a manifest's
MAC, a part that does not decrypt or decompress) is a problem found
too.  The result, `Tested` (`backup`, `restored`, `problems`), is left
in the backup as `restore-test` (when, the commit, `result ok` or
`failed`, the problems), in the database's audit log (kind `restore
test`, `ok`, the backup and the problems as its detail; not when the
database tested is the scratch one, as `nucleus restore --test`'s) and
counted: `nucleus_restore_tests_total`,
`nucleus_restore_test_failures_total`, `nucleus_restore_test_failing`,
`nucleus_restore_test_last_success_timestamp_seconds`,
`nucleus_restore_test_duration_seconds`,
`nucleus_restore_test_interval_seconds`.  `nucleus server
--restore-test-every <duration> [--restore-test-dir <dir>]` (with
`--backup-to`; `nucleus_server::backups::start_restore_tests`) runs one
an interval after the repository's last (`last_restore_test` reads the
last 50 backups' records), in `<dir>.restore-test` by default — a
directory of its own, marked `.nucleus-restore-test` (one holding
anything else is refused: its files are never thrown away), the
database restored in its `db` and removed after; room for a copy of
the database is needed there while it runs.  `nucleus restore
<repository> --test` runs one by hand, in the temporary directory
(exit status 1 and the problems when it fails).  The alerts
`NucleusRestoreTestFailing` and `NucleusRestoreTestOverdue` watch them.

**What is sealed.**  An entry about a subject (§8.29): a row of a table
with subject columns (a partition's are its parent's) whose subject
columns are not all NULL, and — with the subjects of the row it
references — a row of a table referencing one by a key that does not
set itself to NULL or a default when it goes (`CASCADE`, `RESTRICT`,
`NO ACTION`: what `FORGET` deletes with it, or what would stop it),
transitively, referenced tables first (a self-reference is not
followed); for each such row also its values stored out of line
(`LARGE_INDEX`), its embedding jobs (`00 17`) and next model's vectors
(`00 18`).  A row's subjects are its subject columns' values cast to
text, as `FORGET` names them; the entry is sealed by ChaCha20-Poly1305
under SHA-256 of the subjects' keys in id order (forgetting any one of
them makes it unreadable, as it deletes the row), its kind, table and
keys' ids as associated data; nonces are a random base a backup,
counted up.  An audit record of version 2 whose detail holds, as a
literal, a subject's text or the head of a text of a subject's rows (8
bytes or more, `FORGET`'s rule) has its detail sealed and its fields in
the clear.  A table with rows of subjects stored as columns (`column`,
`row, column`: a segment mixes subjects) is refused (`0A000`); a
database with subject columns and no store of keys is refused
(`55000`): its backups could not be forgotten.

**Subjects' keys** (`subject_keys::SubjectKeys`, set for the process by
`set_subject_keys`).  A subject's id is HMAC-SHA256 of its text under a
pepper kept with the keys — a backup shows neither whose rows it holds
nor, by guessing names, whether someone's are there.  Each subject has
a 32-byte random key under a 16-byte random key id, which a backup names
it by; `BACKUP` makes the missing ones before it writes.
`FORGET SUBJECT` destroys, after its commit, the keys of the subject as
text in each subject column's type, and marks each with its commit: a
backup whose snapshot is older (begun before, still running) gets no new
key for it and leaves those entries out (`omitted`), one taken after
gets a new key, under a new id, for the subject's new rows — the old
backups still name the old one.  The server's store is
`nucleus_server::subject_keyfile::SubjectKeyFile`: `nucleus server
--subject-keys FILE`, by default `<dir>.subject-keys` beside the data
directory (`nucleus sql <dir>` and `nucleus mcp <dir>` use it too), made
with mode 0600 when first needed, a table (`nucleus subject keys 1`,
`pepper …`, `k id key-id key`, `d id commit`) rewritten — new file,
synced, renamed, the directory synced — before each change returns.
*Sealed* (§M14.30 K1d): on disk the table is `nucleus subject keys
sealed 1` and, in hex, a random nonce and the table sealed by
ChaCha20-Poly1305 under the key hierarchy's data key `subjects` — a
copy of the file alone opens nothing.  A table in the clear (before
the hierarchy) is sealed at the next start, rewritten in place so no
copy in the clear stays (a kept copy would keep the keys `FORGET`
destroys); with `--old-key-files keep` or `manual` it stays in the
clear, warned of at every start, until `nucleus keys <dir> import`.
It must be kept, and backed up, apart from the data and its backups;
restoring it needs the root that wraps `subjects` too (a backup
carries that key wrapped, so the root and the file suffice).
`subject_keys::MemoryKeys` keeps them in memory (tests, an application
holding its own).  The old file's blocks may remain on the disk until
overwritten; a key management service is a module's to add.

**Restore** (`backup::restore_to(kv, registry, repo, until)`;
`nucleus restore <repository | s3://…> <dir> [--at <commit|backup|time>]
[--subject-keys FILE] [--backup-key FILE]`, keys by default
`<dir>.subject-keys`) makes a
new database (one holding data: `55000`) of the repository's last backup
— or, by `--at`, the last of commit `n` or before, the one in directory
`000003-incr`, or the last made by a time (`'2026-11-15 14:05:00+01'`;
UTC without a zone) —, from a directory or a module's store: that
backup's full one and the incremental ones
after it, each following the one before (one missing or unfinished:
`22000`).  A directory holding a manifest of its own (a backup of the
format before repositories, `nucleus backup 1`) is restored by itself.
Each manifest is checked against the backup key (above); each part
against its length and SHA-256 (`22000`), then decrypted and
decompressed, and the entries each backup's parts hold against its
manifest's count (`entries` and `deleted`; `22000`); the
entries are written in transactions of about 4 MiB, backup after backup
— a sealed one opened with its keys (one that does not open: `22000`,
the backup changed or another database's keys), left out when one of
them is destroyed (`omitted`), an audit detail then blanked with
erasure `u64::MAX` (`KEY_DESTROYED`; the chain still holds, §9), a
delete applied (`deleted`) —; then every index rebuilt from the rows
(`dml::backfill_index`), the keys of tables referencing rows left out
by `SET NULL` / `SET DEFAULT` set so (`nulled`), and the tables the last
backup had statistics of analyzed again.  It returns `Restored`
(`commit`, `backups`, `entries`, `opened`, `deleted`, `omitted`,
`blanked`, `indexes`, `nulled`).  A restore that fails removes the
directory `nucleus restore` made.

The time a restore reaches is a backup's: point-in-time restore is as
fine as the backups are frequent — incremental ones cost what changed,
so they can be taken often.  Not the WAL archived: the log holds every
entry in the clear, and a subject's rows in an archived log could not
be forgotten (§M14.24), while a backup's are sealed.  Tests:
`tests/backup.rs` (a restore is the database as the backup saw it, its
indexes used; a backup holds no subject's value in the clear; a restore
after `FORGET` leaves the subject out, the audit chain intact, a later
backup's new rows of the subject restored; incremental backups — after
the database is opened again too — restored to each point, a subject's
row's delete sealed, `FORGET` dropping the kept branch; an encrypted
backup needing its key, refusing another, an altered manifest and an
unencrypted backup, a new key starting a new chain; `KEEP` removing the
older chains, the metrics counting backups and failures; a restore test
catching a part's byte flipped, a part cut short behind a manifest
made to match and a manifest's count of entries altered, holding again
once mended, each in the audit log), `storage
tests/branch.rs` (the ranges two branches differ in hold every
difference, a base written since too), `kv tests/contract.rs`
(`changed_since` holds every change: deletes of runs, a transaction
running across the branch point, spilled ones), the CLI's
`backups_restored_to_a_point` and `scheduled_encrypted_backups` (a
server backing up each second, a full one every second backup, one
chain kept, nothing of the rows in the clear, the metrics, `nucleus
restore` with and without the key) and
`scheduled_restore_tests_catch_a_corrupted_backup` (a server's restore
tests failing once a part's byte is flipped, the metrics, `nucleus
restore --test`); `modules/s3` (the signature examples;
a stand-in store checking every signature, listing in pages, a full and
an incremental backup restored from it) and `scripts/s3-test.sh`, CI's
**backups in object storage (S3)**, against rclone's real S3 server.

### 8.31 JSON (`json`, §M14.15)

**One type, `json`** (`jsonb` another name for it): JSON values,
checked when written and kept in a binary form read in place.  There is
no second type keeping the text as written — a `text` column does that.

**Input** (`json::parse`) is strict RFC 8259: no comments, trailing
commas, single quotes, `NaN` or leading zeros; whitespace is space, tab,
line feed and return; `\uXXXX` escapes with surrogate pairs joined, lone
surrogates refused (`22P02`) and `\u0000` refused (`22P05`: `text` holds
no NUL, so a value's strings must not); depth at most 1000 (256 in a
browser; `54001`).  Duplicate keys: the last one wins (PostgreSQL's
`jsonb`).  Numbers are exact at any size within `numeric`'s bounds in
PostgreSQL (131 072 digits before the point, 16 383 after; `22003`
beyond), but kept as their value, not as written: `1.50` reads back
`1.5`, `1e2` `100`, `-0` `0` (`jsonb` keeps the scale: `1.50`).

**The binary form** (`json::form`) is canonical — equal documents, equal
bytes, so `=`, hashing, `DISTINCT`, `GROUP BY` and unique keys compare
bytes.  A node is a header byte (its kind in the high four bits) and
its payload: null, false and true the header alone; an integer that
fits 64 bits in the fewest little-endian bytes (0–8); any other number a
sign, the exponent (zig-zag LEB128), the digit count and the digits two
to a byte (`digits × 10^exp`, no leading or trailing zeros); a string
its length (in the header under 15) and UTF-8 bytes; an array its count,
the end of each element (1, 2 or 4 bytes, the fewest that hold them)
and the elements — `a[i]` at once; an object its count, the end of each
key and of each value, the keys sorted by their bytes, then the values
in the keys' order — a key found by binary search, its value read
without the others.  Keys sort shorter first, then by their bytes —
`jsonb`'s order, so a value's text and its place in an order come out as
PostgreSQL's (§M14.15 J2 changed it from bytes alone: a value stored
before reads, but compares as unequal to the same document written
since).  A value inside another is its bytes.  Bytes from
outside (a key, a corrupted page) are checked before they are a value
(`form::check`: read, written again, compared); a reader refuses a
number that could not have been parsed.

**Output** is PostgreSQL's `jsonb` layout — `{"a": 1, "b": [1, 2]}`,
keys in their stored order, strings escaping `"`, `\` and control
characters only, numbers in plain notation (`0.0000001`).

**Order** (`json::key`) is PostgreSQL's: null < string < number <
boolean (false < true) < array < object; arrays by length, then element
by element; objects by key count, then key and value by key in the
keys' order (a key by its length, then its bytes); strings by their
bytes, numbers by value.  An order-preserving key encoding makes
`json` a primary key or an indexed column, range scans included.

**Casts**: from `text` (the input) and to `text` (the output); to
`boolean`, the integers, `numeric`, `real` and `double precision` from
a json value of that kind (`'42'::json::int`; another kind is `22023`,
`cannot cast json string to type integer`; a number past `numeric`'s 38
digits is `22003`).

**Operators** (`json::ops`, `json::funcs`; PostgreSQL's `jsonb` ones,
checked against PostgreSQL 18 by `slt/65_json.slt`):

| | |
|---|---|
| `j -> 'k'`, `j -> 2` | a field, an element (negative: from the end); `NULL` when missing or not of that kind |
| `j ->> 'k'`, `j ->> 2` | the same as `text`: a string's own text, `NULL` for `null` |
| `j #> '{a,0}'`, `j #>> '{a,0}'` | at a path of keys and positions |
| `a @> b`, `b <@ a` | containment: every key of an object with a containing value, each element of an array in some element; a top-level array contains its scalar elements |
| `j ? 'k'`, `?\|`, `?&` | a key, or a string element, exists — any, all of a `text[]` |
| `a \|\| b` | objects merged (the right's keys win), arrays concatenated, a value appended or prepended to an array, two others an array of both |
| `j - 'k'`, `j - '{k,l}'::text[]`, `j - 2` | without the keys (strings, for an array), without the element |
| `j #- '{a,0}'` | without the value at a path |

A chain of `->` by constant keys or positions, ending in `->` or `->>`
(`doc -> 'address' -> 'geo' ->> 'lat'`), is bound as one call,
`->(json,path)` / `->>(json,path)` (`EXPLAIN` shows it): the document's
bytes walked to the value, no value between copied out — each `->`
alone copies its value (PLAN.md §M15 D1).  `#>` / `#>>` by a constant
path none of whose keys reads as an integer (`doc #> '{address,geo}'`)
are bound as the chain they mean (`json::funcs::Path::of_array`), so an
expression index on either spelling serves both (§M15 D4); a key reading
as an integer indexes an array under `#>` but not under `->`, so such a
path is left as it is.  `#>`, `#>>`, `?|`, `?&` and `json_extract_path`
read their keys in place, nothing copied a row.

An untyped right side (`doc -> 'name'`, `doc -> $1`) is `text` where
the operator has a `text` form (as PostgreSQL's `unknown`), else the
type its only form takes (`#> '{a,b}'`: `text[]`) — the binder's rule
for any registered operator (`Registry::operand_for`); `-`, the
grammar's own operator, takes a right side of another type through the
type's arithmetic (`Arithmetic::other_operand`).

**Functions**, each also under its `jsonb_` name: `json_typeof`,
`json_array_length`, `json_pretty` (empty containers on two lines, as
`jsonb_pretty`), `json_strip_nulls(j [, in_arrays])`, `to_json` (numbers
as numbers — a float's non-finite values as strings —, times in ISO
8601, arrays as arrays, anything else its text as a string),
`json_build_object(k, v, …)`, `json_build_array(…)`, `json_object(text[]
[, text[]])`, `json_set(j, path, new [, create])` and `json_insert(j,
path, new [, after])` (a position out of range adds at that end),
`json_extract_path(j, k, …)` and `_text`; in `FROM`, `json_each`,
`json_each_text`, `json_array_elements`, `json_array_elements_text`
(their columns `key`, `value`; with one column, the alias names it too,
as PostgreSQL's whole-row reference to a scalar result is the value:
`FROM json_array_elements(x) e WHERE e ->> 'k' = …`, a hidden copy out
of `*`) and `json_object_keys`; aggregates
`json_agg(x)` (`NULL`s as `null`) and `json_object_agg(k, v)`.  Errors
are PostgreSQL's (`22023 cannot delete from scalar`, `22P02 path
element at position 1 is not an integer: "x"`, `22004` a `NULL` path
step or key, `2202E` uneven arrays).  Not there yet: arrays of `json` (no
`json[]`), `row_to_json` (no row values: `json_build_object`), set-returning functions in the select list (PostgreSQL's
`SELECT json_each(j)`: in `FROM`), and `jsonb`'s raw-scalar quirk
(`'1'::jsonb -> 0` is `1` there, `NULL` here).

**SQL/JSON paths** (`json::path`, §M14.15 J3a): PostgreSQL's
`jsonpath` — a type of its own (`'$.a[*] ? (@ > 1)'::jsonpath`), kept
as its normalized text (keys and variables quoted, `lax` left out,
operators parenthesized by priority: `$."a"[*]?(@ > 1)`; a number or
an operator followed by accessors is parenthesized wherever it stands,
where PostgreSQL's text drops the parentheses inside a filter and reads
back as another path).  The language (`json::path::parse`, one token of
look-ahead): `$`, `@` (in a filter only), `$name` and `$"name"`
variables, `last` (in a subscript only), literals (numbers as
`numeric`, also `0x1F`, `0o17`, `0b101`, `1_000`; strings with `\x41`,
`\u{1F600}` and `\v`); accessors `.key`, `."key"`, `.*`, `[*]`, `[i, j
to k]`, `.**`, `.**{n}`, `.**{n to m}` (`last` as a level), filters
`?( … )`; `+ - * / %` and unary signs (a sign on a number folds into
it); predicates `== != <> < <= > >=`, `&& || !`, `exists( … )`, `( … )
is unknown`, `starts with` a string or a variable, `like_regex "…" flag
"ismq"` (`x` is `0A000`, as PostgreSQL's; compiled once, with the
`regex` crate); methods `.type() .size() .double() .ceiling() .floor()
.abs() .keyvalue() .bigint() .boolean() .integer() .number() .string()
.decimal(p, s) .datetime([template]) .date() .time([p]) .time_tz([p])
.timestamp([p]) .timestamp_tz([p])`; keywords in any case but `true`,
`false` and `null`; `/* comments */`.  Refused as PostgreSQL refuses
(`42601`, `2201B`, `0A000`, `22P05`); a path whose tree nests more
than 128 levels — filters, subscripts, signs, a chain of `&&` or `+`
(which nests to the left) — is `54001`: the printer, the evaluator and
the tree's drop recurse once a level, and the parser, allowed twice as
deep, reads back every normalized text it gives (PostgreSQL's limit is
its stack's).

Evaluation (`json::path::eval`) is PostgreSQL's executor step for step:
*lax* mode (the default) unwraps an array for an accessor, a filter or
a method, wraps a scalar for `[…]`, and ignores structural errors (a
missing key, a subscript out of range); *strict* mode raises them
(`2203A`, `2203C`, `22033`, `22039`).  Items are slices of the document
read in place (or of a variable, or of a value the path made), or
datetimes.  Predicates are three-valued: items of different kinds are
unknown (but `null` is unequal to everything else), containers unknown,
strings by their bytes, numbers by value; an error inside a predicate
is unknown; lax mode answers at the first true, strict at the first
unknown.  Arithmetic wants one number a side (`22038`; `22012` division
by zero), on `numeric` (38 digits: a number past them is `22003`).
`.**` goes depth-first, a value before its children.  `.keyvalue()`'s
`id` is 0 for the outermost object and its byte offset otherwise (an
offset in nucleus's form, not in PostgreSQL's).  Datetimes
(`json::path::datetime`): `.datetime()` tries PostgreSQL's ISO 8601
forms in its order; a template is `to_timestamp`'s (`YYYY YYY YY Y MM
DD Mon Month Dy Day HH24 HH12 HH MI SS MS US FF1–FF6 AM PM A.M. P.M.
TZH TZM TZ "text"`; separators must match, a zone is `Z`, `UTC`,
`GMT`, `UT` or an offset); they compare across kinds where PostgreSQL's
do, a comparison or cast that needs a zone is `0A000` outside the
`_tz` functions (whose zone is the session's, UTC); an item prints as
ISO 8601 (`2020-01-01T10:00:00+03:00`).

Functions, each also under a `jsonb_` name and with a `_tz` form
(`stable`): `json_path_exists(j, path [, vars [, silent]])`,
`json_path_match` (the path's single boolean, `NULL` when unknown;
`22038` otherwise), `json_path_query_array`, `json_path_query_first`,
and in `FROM` `json_path_query` (a row an item).  `vars` is an object
(`22023` otherwise); a missing variable is `42704` even when silent;
`silent` hides the evaluation's errors and returns what was found
before one, as PostgreSQL's.  Operators `j @? path` (exists) and `j @@
path` (match), both silent.  A path value is parsed once per thread
while it is among the last 16 (`json::path::compiled`).  Differences,
recorded in `slt/66_json_path.slt`: numbers keep no scale (`2 * 3.5`
is `7`, PostgreSQL's `7.0`), `.keyvalue()`'s ids below the root, the
parenthesized text above.

**SQL/JSON's functions** (`json::sqljson`, §M14.15 J3b), written with
the standard's keywords, which the parser desugars into calls of
functions (`__json_value`, …) whose options are constant arguments:
`JSON_EXISTS(ctx, path [PASSING v AS name, …] [{TRUE | FALSE | UNKNOWN
| ERROR} ON ERROR])`, `JSON_VALUE(ctx, path [PASSING …] [RETURNING t]
[{NULL | ERROR | DEFAULT x} ON EMPTY] [… ON ERROR])` (one scalar:
`2203F` for a container, `22034` for more than one item, a boolean as
`t`/`f`, JSON `null` as `NULL`), `JSON_QUERY(ctx, path [PASSING …]
[RETURNING t] [WITH [CONDITIONAL | UNCONDITIONAL] [ARRAY] WRAPPER |
WITHOUT WRAPPER] [{KEEP | OMIT} QUOTES [ON SCALAR STRING]] [{NULL |
ERROR | EMPTY [ARRAY] | EMPTY OBJECT | DEFAULT x} ON EMPTY] [… ON
ERROR])` (`json` by default; a conditional wrapper wraps more than one
item); the context is `json` or text read as it (a text that is not
JSON is an error whatever `ON ERROR` says, as PostgreSQL's); `PASSING`
values become the path's variables as `to_json` makes them.  `ON EMPTY`
defaults to `NULL`; `ON ERROR` to `NULL` (`FALSE` for `JSON_EXISTS`);
`ERROR ON EMPTY` is not caught by `ON ERROR`; a missing variable is
`42704` always.  `RETURNING t` is given as a typed `NULL` (the
witness) whose type the call takes; when the call is bound,
`ScalarFunction::rewrite` reads the type and its modifier off the bound
witness and gives the call specialized to it, which converts the result
itself — by `t`'s input from the scalar's text (`1.5` is no `int`:
`22P02`), checking `varchar(n)` and `char(n)` lengths (`22001`, not cut
as a cast cuts) and `numeric(p, s)` (`22003`) — so that a conversion's
error is `ON ERROR`'s.  Specialized, a call is immutable (stable when
it returns `timestamptz`).  `x IS [NOT] JSON [VALUE | ARRAY | OBJECT |
SCALAR] [WITH | WITHOUT UNIQUE [KEYS]]` on text, `bytea` or `json`
(`42804` for another type; a key twice anywhere refused with `UNIQUE`,
compared after escapes are read: `json::parse::parse_checked`).
Constructors: `JSON_OBJECT(k VALUE v | k : v, … [NULL | ABSENT ON NULL]
[WITH | WITHOUT UNIQUE [KEYS]] [RETURNING t])` (`NULL ON NULL` by
default; a `NULL` key `22004`; a key twice `22030` with `UNIQUE`, even
when its value is left out; with neither `VALUE` nor `:` it is
PostgreSQL's older `json_object(text[])`), `JSON_ARRAY(v, … [ABSENT |
NULL ON NULL] [RETURNING t])` (`ABSENT` by default) and
`JSON_ARRAY(query)` (`(SELECT JSON_ARRAYAGG(x) FROM (query) q(x))`, as
PostgreSQL reads it: `NULL` over no rows), `JSON_OBJECTAGG(k VALUE v
…)`, `JSON_ARRAYAGG(v [ORDER BY …] …)` (`NULL` over no rows, `[]` over
rows all left out), `JSON(text [WITH UNIQUE KEYS])`, `JSON_SCALAR(x)`
(`to_json`), `JSON_SERIALIZE(x [RETURNING t])`; `v FORMAT JSON` reads
text as JSON.  Differences, recorded in `slt/67_json_sql.slt` (207
records as PostgreSQL 18 gives them): `json` is one canonical type, so
a constructor's text is `jsonb`'s (`{"a": 1}`, sorted keys, the last
of equal keys, no scale on numbers) where PostgreSQL's `json` keeps its
own layout (`{"a" : 1}`); `JSON_SERIALIZE` of a `json` value gives its
text (PostgreSQL 18 gives `jsonb`'s binary form read as text); a
`PASSING` date is its ISO string (PostgreSQL passes a datetime item).

**`JSON_TABLE`** (§M14.15 J3c), in `FROM`: `JSON_TABLE(ctx, path [AS
name] [PASSING …] COLUMNS (name FOR ORDINALITY | name type [FORMAT
JSON] [PATH 'p'] [wrapper] [quotes] [… ON EMPTY] [… ON ERROR] | name
type EXISTS [PATH 'p'] [… ON ERROR] | NESTED [PATH] 'p' [AS name]
COLUMNS (…), …) [ERROR | EMPTY [ARRAY] ON ERROR]) [AS alias [(names)]]`.
The parser desugars it (`parser.rs`, `json_table`) into a lateral
subquery: the row path's items come from `__json_table_rows(ctx, path,
vars, error)` (`item`, `ord` from 1; a failing row path gives no rows,
or its error with `ERROR ON ERROR`); a column is `JSON_VALUE` of the
item — `JSON_QUERY` when it is `FORMAT JSON`, has a wrapper or quotes,
or is of type `json` —, `JSON_EXISTS` cast to its type, or the item's
position; a column without `PATH` reads `$."name"`.  A column's `ON
ERROR` is its own (`NULL` by default, whatever the table's).  `NESTED
PATH` is PostgreSQL's default plan: a lateral `LEFT JOIN` of the nested
rows (a parent without them keeps a row of `NULL`s), sibling `NESTED`s'
rows `UNION ALL`ed, each with the others' columns `NULL`; the rows come
in the document's order.  Column names are unique (`42712`).  One
difference, recorded in `slt/68_json_table.slt` (67 records as
PostgreSQL 18 gives them): a `DEFAULT` may read the row's columns
(PostgreSQL refuses column references there).

**Indexes on JSON** (§M14.15 J4a): an expression index on a path's
value — `CREATE INDEX ON t ((doc->>'kind'))`, `(((doc->>'age')::int))`,
`((JSON_VALUE(doc, '$.id' RETURNING int)))` — serves equalities and
ranges on that very expression (§8.7's expression indexes).

**The containment index** (§M14.15 J4b, `text::index::json`): `CREATE
INDEX [name] ON t USING json (doc [json_ops])` serves a filter's `doc @>
q`, `doc ? k`, `doc ?| ks` and `doc ?& ks`, the right side fixed for the
scan.  It is the text index's storage (§8.19: delta, tombstones, seals,
merges, snapshots, the integrity check, erasure's scrub) with weighted
documents (each term 1, no positions), whose terms are hashes
(`object_cache::object_id`, kinds 15–17, 16 hex digits): a *leaf's* of
its path — the object keys from the root, an array's elements on their
array's path — and its canonical value bytes (PostgreSQL's
`jsonb_path_ops`), and a *key path's*, of the path through an object's
key.  `doc @> q` looks for `q`'s leaves, and its key paths only above an
empty object or array (a leaf below a key implies the key, and a key
path's postings are long); `doc ? k` for the top-level key `k` or `k` as
a string at the top (an element of a top-level array, or the document);
`?|` any, `?&` all of those.  The index is lossy — two values may hash
alike, and terms tell paths, not which element of an array holds what
(`{"a": [{"b": 1}, {"c": 2}]}` has every term of `{"a": [{"b": 1, "c":
2}]}`) — so it says it is not exact (`IndexMethod::exact`, §8.17) and
the condition stays in the scan's filter, checked on each row found.  A
`q` with nothing to look for (`{}`, `[]`) or a `NULL` is not served
(every row is read; `NULL` matches none).  Unlike `jsonb_path_ops` it
serves `?`, and `@>` of an empty container under a key.  `EXPLAIN`:
`Index Scan using ix on t (doc @> {…}) filter: …`.

**JSON Schema** (§M14.15 J5, `json::schema`): `json_matches_schema(doc,
schema)` (`jsonb_matches_schema` too, pg_jsonschema's name) says whether
a document fits a schema, so `CHECK (json_matches_schema(args, '…'))`
refuses a model's tool call or structured output that does not (`23514`);
`json_schema_errors(doc, schema)` is `text[]`, each problem with its
place — `$.days: 30 is greater than the maximum 14`, `$: the required
property "city" is missing`, `$.hours[1]: expected integer, got string`
—, in the document's key order, every one of them (where
`json_matches_schema` stops at the first).  The vocabulary is JSON
Schema 2020-12's validation and applicators: `type` (a name or names;
`integer` is any number without a fraction, `1.0` too), `enum`, `const`,
`minimum` / `maximum` / `exclusiveMinimum` / `exclusiveMaximum` (exact:
the numbers' order keys, §8.31's order), `multipleOf` (exact in decimals
where both numbers' digits fit 128 bits, else in `f64`),
`minLength` / `maxLength` (characters), `pattern` (the `regex` crate:
ECMA-262's without look-around or back-references), `items`,
`prefixItems`, `contains` / `minContains` / `maxContains`, `minItems` /
`maxItems`, `uniqueItems`, `properties`, `patternProperties`,
`additionalProperties`, `propertyNames`, `required`,
`dependentRequired`, `dependentSchemas`, `minProperties` /
`maxProperties`, `allOf`, `anyOf`, `oneOf`, `not`, `if` / `then` /
`else`, and `$ref` — a JSON Pointer into the schema (`#`,
`#/$defs/node`, recursion too; a check deeper than 256 is `54001`, a
loop's end).  Equality (`enum`, `const`, `uniqueItems`) compares
canonical bytes: equal values have equal bytes.  Annotations are passed
over (`title`, `description`, `default`, `examples`, `format`,
`$schema`, `$id`, `$comment`, `deprecated`, `readOnly`, `writeOnly`,
`content*`, `x-…`, Gemini's `propertyOrdering`), and OpenAPI's
`nullable: true` admits `null`; any other keyword is refused (`0A000`)
rather than ignored, so a misspelt `requried` is an error, not a schema
every document fits — `unevaluatedProperties`, `unevaluatedItems`,
`$dynamicRef`, `items` as an array (draft 4–2019's; `prefixItems`
instead) and a `$ref` to another document among them.  A schema that is
not one (`{"type": "text"}`, a pattern that does not compile, a `$ref`
pointing nowhere) is `22023`.  A schema is compiled once — subschemas
in an arena, a `$ref`'s target shared by its pointer — and kept per
thread by its bytes (64 at most), so a `CHECK`'s constant schema is
compiled once per thread.  Prior art: pg_jsonschema (Supabase's
extension, the function names) and the `jsonschema` crate (a schema
compiled to a tree of validators); PLAN.md §M14.15 J5.

**MCP** (§6.5) sends a `json` column's value as the JSON itself.

**On the wire** (`ncp` tag 11 named `json`) a value travels as its text
(`Type::wire_output` / `wire_input`), in rows and in columnar batches;
the drivers hand out the language's own values (§11).  pg-compat shows
it as `jsonb` (§9).  Tests: `json::tests` (round trips, canonical bytes,
malformed text and bytes, the order, wide containers), `tests/json.rs`
(stored and read back, a key and an index, `DISTINCT` and `GROUP BY`,
casts and errors), `slt/65_json.slt` (the operators and functions, 108
records as PostgreSQL 18 gives them: `scripts/slt-pg.py check`),
`json::path::tests` (texts and errors as PostgreSQL's, evaluation),
`slt/66_json_path.slt` (paths, 221 records as PostgreSQL 18 gives them),
`slt/67_json_sql.slt` (SQL/JSON's functions, 207 records as PostgreSQL
18 gives them), `slt/68_json_table.slt` (`JSON_TABLE`, 67 records),
`slt/69_expression_indexes.slt` (expression indexes, on JSON paths
among others), `slt/70_json_index.slt` (the containment index: its
conditions' results as PostgreSQL 18 gives them, a recheck's false
match, writes, sealed segments), `json::schema::tests` and
`slt/71_json_schema.slt` (JSON Schema: each keyword, the errors' places,
a `CHECK`, what is refused), `text::index::json::tests` (no
contained document missed, paths and values told apart),
the law kit's generator (equal documents written differently), the
`json` fuzz target (§2; the operators' laws too, and paths: normalized
text reads back as itself, items are canonical), pg-compat's
`json_through_a_real_driver`.  Measurements: PLAN.md §M14.15 J1–J3c and
`docs/benchmarks.md`.

### 8.14 Errors and hints (`error`, `hint`)

An `Error` is a SQLSTATE, a message and perhaps a **hint**: what to do
about it, for people and for models.  Sites that know more attach their
own (`Error::with_hint`): an unknown column — the one meant
(`Perhaps you meant column "email".`, by edit distance with swaps, a third
of the letters at most), else the columns in scope when there are 12 or
fewer; an unknown table or `FROM` entry — the one meant, else the tables;
an unknown function — the one meant (aggregates too), a wrong argument
count — the counts it takes; a comparison of two types — the cast.  The
session gives the rest a hint by code (`hint::complete`): `25P02`
ROLLBACK, `40001` run it again, `23502`, `23505`, `42501` GRANT, `22003`
a wider type, `22012` NULLIF, `21000` LIMIT 1, `42P07` IF NOT EXISTS,
`42804` and argument types — a cast.  On the wire: `ncp` 5's `E`
(§10), pg-compat's `H` field (psql's `HINT:`).

### 8.32 Branches (`branches`, §M14.13 B3)

A branch is a copy of the database made in constant time and space,
written on its own (the storage: §4.6; the engines: §5.2).  **`CREATE
BRANCH name [FROM parent] [AS OF TIMESTAMP t | AS OF COMMIT n]`** makes
one of the session's database (or of `parent`) as it is now — or as it
was then, within the history kept (`nucleus server --history`; else
`72000`), at the cost of a pass over its entries (§5.2); **`DROP BRANCH [IF EXISTS] name`**; **`ALTER
BRANCH name RESET`** makes it its parent as it is now.  An
administrator's, not in a transaction block (`25001`); `42501` for
others.  Names: 1–63 ASCII letters, digits, `-`, `_`, `.` (quote one with
`-` or `.`: `"pr-1"`), not `main` or `nucleus` (`42602`); one that exists
`42P04`, none `3D000`; the main branch cannot be dropped (`0A000`), nor
one with branches of its own (`2BP01`), nor the session's own (`55006`).
**`nc_catalog.branches`** (`name`, `parent`, `current` — the session's).
**`nc_catalog.ranges`**: the ranges the database is cut into (§6.6).
A client names a branch as its database: the nucleus protocol's Hello
(`nucleus` — a driver's default —, `main` or nothing: the main one;
another unknown: `3D000`, after the login), PostgreSQL's `database`
parameter (a name that is not a branch: the main one, as a PostgreSQL
client's default is the user's name), `nucleus sql <dir> -d`.  The login
is the main database's (passwords, throttling, the audit of refusals);
the role then must exist in the branch, whose privileges apply — a
branch made before a role is the main one's has no such role.  Each
branch has its own `Kv::instance`, so the state kept in memory per
database (HNSW upkeep) is never mixed.  `nucleus branch <dir> create |
list | drop | reset` does the same on a local directory (not one a server
has open; `--at <time>` needs `--history <duration>`, the server's,
since the retention is not stored with the database — a longer one
could take a time whose versions vacuum removed).  `tests/branches.rs`: tables, rows, indexes and schema
changes on each side invisible to the other, a branch of a branch, drop
and reset, every refusal's code; `crates/client/tests/client.rs`
connects to a branch by name.

### 8.33 The schema as SQL (`definitions`, §M14.16 M1)

**`nc_catalog.definitions`** (`position`, `kind`, `name`, `table_name`,
`definition`) is every schema object as the statement that makes it,
written by the engine from its catalog records (`definitions::all`) —
not text kept from when the object was made: a table altered many times
is one `CREATE TABLE` of what it is now.  In `position` order the
statements replay on an empty database: models (`CREATE MODEL … WITH
(…)`, the provider's options, prefixes and limits), enum types,
orderings, operators and casts taught to types; tables — ordinary and
partitioned ones by name (columns with their types, `NOT NULL`,
defaults, `GENERATED ALWAYS AS … STORED`, `GENERATED BY EMBEDDING …
USING model`; the primary key, unique constraints and checks by name;
`PARTITION BY`, `WITH (storage = …)`), then partitions (`PARTITION OF …
FOR VALUES …`), memory stores (`CREATE MEMORY STORE … WITH (merge, analyzer)`),
chunk tables (`CHUNKS OF`) and collections (`CREATE COLLECTION … WITH
(schema, storage, engine)`), and the columns and constraints added to
those since; indexes (method, expressions, orderings, operator
classes, options — the method's as it filled them in), statistics
objects; foreign keys after every table, so a cycle needs no order;
comments; each table's storage (`SET STORAGE row, column`, a storage
policy), expiry, subjects and row security; policies.  An index on a
partitioned table is its partitions' too, and a partition's columns,
keys and indexes are its parent's: neither is written twice.  Names are
quoted only where they must be (upper case, a reserved word, other
characters); option values bare when they are a number or a word.

Left out: roles, grants and ownership (who may, not what is, as
`pg_dump --no-owner --no-acl`), secrets (their values are never shown —
a model that names one needs it made first), access rules, tokens,
database settings, and data (`BACKUP TO`, §8.30).

`nucleus dump --schema <dir | :memory: | -h host …>` prints them, one
statement a line.  The law, tested on a schema with every kind of
object and on what each of the test kit's scripts leaves: a schema's
definitions, run on an empty database, give the same definitions
(`crates/sql/tests/definitions.rs`).

### 8.34 Migrations (`migrations`, `nucleus migrate`, §M14.16 M2)

A migration is a file `<version>_<name>.sql` in a directory
(`migrations` by default, `--dir`): `<version>` a whole number —
`nucleus migrate new <name>` makes the file with the time as its
version, `YYYYMMDDHHMMSS` UTC, and both directions in it, as dbmate's:

```sql
-- migrate:up
CREATE TABLE notes (id int PRIMARY KEY, body text);
CREATE INDEX notes_body ON notes USING text (body);
-- migrate:down
DROP TABLE notes;
```

`nucleus migrate up` applies the pending ones in version order (`--to v`:
up to and with `v`): each runs as `BEGIN; <up>; RECORD MIGRATION v NAME
'name' CHECKSUM 'sha256'; COMMIT` — DDL is transactional, so a migration
that fails leaves nothing, neither its first statements nor its record.
A direction marked `transaction:false` (`-- migrate:up
transaction:false`) runs its statements one by one, then its record —
for those that cannot be in a block (`CREATE BRANCH`, `ALTER TABLE …
SET STORAGE`, `VACUUM`).  `down` reverts the newest applied one (`--to
v`: each above `v`; `--all`), each as `BEGIN; <down>; FORGET MIGRATION v;
COMMIT`.  `status` lists each one: applied (when), pending, `CHANGED`
since applied, or `MISSING` its file.  Before `up` or `down` the files
are checked against the records: an applied file changed since (its
SHA-256, line ends as `\n`) is refused — a change goes into a new
migration —, as is a pending file older than the newest applied one
(out of order) and a record whose file is gone.  The database is a
directory, `:memory:` or a server (`-h`, `-U`, … as `nucleus sql`).

The records are the catalog's (`00 1B <version>`), so they commit with
the change, travel with the database (backups, branches: a branch's
migrations are its own) and are **`nc_catalog.migrations`** (`version`,
`name`, `checksum`, `applied_at`, `applied_by`).  `RECORD MIGRATION v NAME
'n' CHECKSUM 'c'` (`42710` if recorded) and `FORGET MIGRATION v` (`42704`
if not) are SQL any client may send, with the right to create in the
database — another tool can keep them.  Two migrators at once: both
write the record's key, so one commits and the other's transaction
conflicts (`40001`) or finds the record (`42710`); `nucleus migrate`
then reads the records again and goes on if the same file was applied.

### 8.35 Changing tables (`alter`, §M14.16 M3)

`ALTER TABLE t RENAME TO u`, `RENAME [COLUMN] a TO b`, `RENAME
CONSTRAINT a TO b` (a check, a foreign key, a unique index), `DROP
[COLUMN] [IF EXISTS] c [RESTRICT | CASCADE]`, `ALTER [COLUMN] c SET
DEFAULT expr | DROP DEFAULT | SET NOT NULL | DROP NOT NULL`, and `ALTER
INDEX [IF EXISTS] i RENAME TO j` — DDL as the rest, in the transaction
(a migration's), PostgreSQL's results (`72_alter_table.slt`, checked
against PostgreSQL 18).  On a partitioned table each applies to its
partitions too; a partition's columns are its parent's (`42809`).

**What names a table or a column keeps up.**  The catalog holds columns
by position (indexes, keys, foreign keys, statistics, the column copy,
subject and expiry columns, a chunk table's text column) and tables by
name (the definition's key, foreign keys both ways, partitions, policies,
ACLs, tokens scoped to tables); its expressions — checks, generated and
embedding columns, index expressions, policies — are SQL text.  A rename
rewrites the records keyed by the name and the identifiers in those
texts: a column's name where it is that column (not a function's name,
a type after `::`, an alias, another table's column `u.a`, `extract`'s
field, an interval's unit), a table's where it
qualifies a column or is what `FROM` / `JOIN` reads.  Each text rewritten
is bound again and must read the columns it read (else `0A000`, naming
it); another table's policy that reads the table and may name the
column refuses a column's rename (`2BP01`): its aliases are its own.  A
memory store renamed renames its own indexes (`<store>_subject`, …).

**A dropped column** is taken out of every row — rows are positional,
the rest move one place down, the table's data written again as by `ALTER
COLUMN … TYPE` — and what is about it goes too: indexes that use it,
checks that read it, the table's foreign keys over it, its place in
statistics (dropped below two columns), its privileges, its embedding
jobs (later columns' jobs renumbered).  What else names it needs
`CASCADE` (`2BP01` without: other tables' foreign keys to it, policies
that may name it) or is refused (`2BP01`): the primary key, the
partition key, a generated column made from it, a chunk table of its
text, the subject or expiry column, the column copy's only column, the
table's only column; a memory store's and a chunk table's own columns
cannot be renamed, dropped or changed (`42809`).  `SET NOT NULL` reads
every row (`23502` on a `NULL`); `DROP NOT NULL` of a primary key column
is `42P16`; `SET DEFAULT` binds the expression and computes it once,
for its type (`22P02`); a generated column has no default (`42P17`).

### 8.36 Dry runs and schema diffs (`schema_diff`, §M14.16 M4)

**`nucleus migrate up --dry-run`** (and `down --dry-run`) makes a branch
of the database (`migrate_dry_run_<pid>`, §M14.13), applies the
migrations there — each with its time, a failing one with its error —
prints how the schema would change (the definitions gone, `-`, and new,
`+`) and drops the branch however it went: the database is untouched,
and the run met its real data (a `SET NOT NULL` over rows with `NULL`s,
a unique index over duplicates fail as they would).  Over the network the
branch is reached as a database of its name.

**`nucleus migrate diff`** replays every migration's `up` into a database
in memory, replays the database's definitions into another, and prints
the statements from the first schema to the second
(`nucleus_sql::schema_diff`); every file must be applied first (else
the diff would undo the pending ones).  `--new <name>` writes them as the
next migration, its `down` the diff the other way, and records it as
applied — the database has the change already.  The diff compares the
definitions (§8.33) by kind, name and table, and a table both have by
its catalog structure: what only the old schema has is dropped, what only
the new has is created, what changed is dropped and created again —
except what changes in place: a table's columns (`ADD`, `DROP`, `ALTER
COLUMN … TYPE`, `SET / DROP DEFAULT`, `SET / DROP NOT NULL`, an
identity's `ADD GENERATED`, `SET GENERATED`, `SET` options and `DROP
IDENTITY`) and constraints, an enum's new labels (`ADD VALUE … BEFORE`),
an ordering's mapping, a sequence's options (`ALTER SEQUENCE … AS …`
with every option, its value kept), a table's settings (storage, expiry,
subject, row security).
The order: what depends on tables dropped (foreign keys always
explicitly, so tables that reference each other drop in any order), the
tables' columns and constraints that go, the types and models nothing
uses any more; then models, types and sequences made, tables, new
columns and changes, the sequences no default calls any more dropped,
and last indexes, foreign keys, sequences' owners (`ALTER SEQUENCE …
OWNED BY`), comments, settings and policies.  What a diff cannot see or must not do is a `--` note, not a
statement: a column or table that may have been renamed (a drop and an
add with the same type or columns: the note gives the `RENAME`), a
changed primary key or partitioning, a partition, memory store or chunk
table whose statement changed (dropping it would lose its rows), a
column order `ADD COLUMN` cannot give.  The law, over every script of the
test kit: the diff from an empty database makes the script's schema, and
the diff back leaves an empty one (`crates/sql/tests/schema_diff.rs`).

### 8.37 Code from the schema and from queries (`nucleus codegen`, §M14.16 M5, M6)

`nucleus codegen ts|rust|python|java <db>` writes a type per table (not
partitions; `--tables a,b` for some) for that language's nucleus driver:
each column in the type the driver returns its values as, a nullable one
optional (`| null`, `Optional[…]`, `Option<…>`; Java's boxed types are
`null`), with the table's name, the `SELECT` of its columns in order and
a function making the type from a row of it:

| | TypeScript | Python | Java | Rust |
|---|---|---|---|---|
| a table | `interface T` + `const T` | `@dataclass class T` | `record Schema.T` | `struct T` |
| its query | `T.select` | `T.SELECT` | `T.SELECT` | `T::SELECT` |
| a row | `T.fromRow(row)` | `T.from_row(row)` | `T.fromRow(row)` | `T::from_row(row)?` |
| integer, bigint | `number`, `number \| bigint` | `int` | `Integer`, `Long` | `i32`, `i64` |
| numeric | `nucleus.Decimal` | `decimal.Decimal` | `BigDecimal` | `Value` |
| an enum | `"a" \| "b"` | `Literal["a", "b"]` | `String` | `String` |
| timestamptz | `Date` | `datetime.datetime` | `OffsetDateTime` | `i64` (µs) |
| bytea, uuid | `Uint8Array`, `string` | `bytes`, `uuid.UUID` | `byte[]`, `UUID` | `Vec<u8>`, `[u8; 16]` |
| `T[]` | `(T \| null)[]` | `List[Optional[T]]` | `List<T>` | `Vec<Option<T>>` |

(The rest as each driver's README lists.)  A name that is no identifier
of the language becomes one (`"Two Words"` → `Two_Words`, a reserved word
gets `_`); a type named as one the generated code uses (`Value`, `Date`,
`List`, `String`) gets `Row`.  `--out` writes a file; `--import` names
the driver (TypeScript's module, default `nucleus-db`; Python's,
`nucleus`; Rust's crate, `nucleus_client`); `--package` is the Java
class's package.  The Rust file is a module of its own (`#[rustfmt::skip] mod schema;` —
rustfmt would change what a later run checks against; the file allows
dead code).

```ts
import { connect } from "nucleus-db";
import { Emp } from "./schema.ts";        // nucleus codegen ts ./mydb --out schema.ts
const db = await connect();
const emps: Emp[] = (await db.query(Emp.select + " WHERE pay > $1", [100])).rows.map(Emp.fromRow);
```

**Code from SQL files** (§M14.16 M6, sqlc's way).  `--queries <file |
dir>` (repeatable) reads named queries instead of the tables:

```sql
-- name: user_by_email :one
-- A user, by the address they log in with.
SELECT id, email, display_name FROM users WHERE email = $1;

-- name: add_post :exec
-- params: id, author, title, body?
INSERT INTO posts (id, author, title, body) VALUES ($1, $2, $3, $4);
```

`:one` returns the first row or none, `:many` the rows, `:exec` the
count of rows changed; `--` lines after the name are the function's
documentation.  Each query is parsed (one statement: nothing after a `;`
ever runs) and described by the database (`DESCRIBE`, §8.5): its
parameters' types, its columns' names, types and whether they may be
`NULL` — so a column of a `LEFT JOIN`'s right side is optional where the
same column of an inner join is not.  A query that does not check is an
error at its place (`queries.sql:12:9: syntax error …`, or `queries.sql:12:
user_by_email: column "nope" does not exist`); a parameter whose type
nothing tells asks for a cast (`$1::text`).  A parameter is named after
the column it is compared with, assigned to, inserted into or combined
with (`email = $1`, `SET pay = pay + $1`, `INSERT … (a, b) VALUES ($1,
$2)`), `limit` / `offset`, else `p1`, …; `-- params: a, b?` names them
itself, `?` taking `NULL` too (otherwise a parameter is not optional).
Per query: the SQL as a constant (`userByEmailSql`, `USER_BY_EMAIL_SQL`),
a row type (`UserByEmailRow`) and a function taking what runs a statement
— TypeScript's `Queryable` (a client, a transaction's, a database in the
process), Python's connection, Java's `NucleusClient`, Rust's `&mut
Client` — and the parameters:

```ts
const ann = await userByEmail(db, "ann@example.com");   // UserByEmailRow | null
await db.transaction(async (tx) => { await addPost(tx, 1, ann!.id, "Hello", null); });
```

The sample project, `examples/migrations`: two migrations, `queries.sql`,
the code generated from them in the four languages (committed) and a
program in each that runs it; `examples/migrations/run.sh <nucleus>`
starts a server, applies the migrations, checks that the committed code
is what the schema and queries make now (`--generate` writes it) and runs
the programs.

`scripts/driver-tests.sh … codegen` compiles each language's code from a
schema of every type and from queries over it strictly (`tsc --strict`,
`javac -Werror`, `clippy -D warnings`), reads its rows with it, and runs
the sample project.

**gRPC's services** (§M16.6b P2): `nucleus codegen proto <db> [--tables
a,b] [--out f]` writes `nucleus/tables/v1/tables.proto` — the tables'
services as the `grpc` front end serves them and its server reflection
describes them (see "gRPC" in §9): a message per table, a field per
column numbered as the column (`nc_catalog.columns.number`).  Compiled
with any language's `protoc` plugin, it is a client for the database's
tables; a column added later is a new field, a column dropped leaves its
number unused, so clients compiled before go on working.

### 8.38 Metrics, exporters and health checks (§M14.18)

**One registry, many ways out.**  `nucleus_platform::metrics` holds the
process's instruments: counters, gauges and histograms (fixed
logarithmic buckets — powers of 4 µs, 1 µs to 16.8 s, then `+Inf`), each
a static in the layer that records into it, kept in atomics, so
recording is a relaxed atomic add (no lock, no allocation), and a
`CounterFamily` for a label whose values come at run time (a front
end's name).  What a layer already counts is not counted twice: a
*collector* reads it when a snapshot is taken (the page cache's
counters, the pages in use, the open sessions).  `Registry::snapshot`
reads everything; two databases open in one process add up (a server
has one).  An `Exporter` — a module — is given the registry: a *pull*
one serves snapshots when asked, a *push* one sends them on its own
schedule.

| metric | kind | what |
|---|---|---|
| `nucleus_statements_total{kind}` | counter | statements run: `read` (queries) or `write` |
| `nucleus_statement_errors_total` | counter | statements that failed |
| `nucleus_statement_duration_seconds{kind}` | histogram | their time (waits for a budget left out) |
| `nucleus_rows_read_total`, `nucleus_rows_returned_total` | counter | rows read; returned or changed |
| `nucleus_commits_total`, `nucleus_rollbacks_total` | counter | transactions committed; ended otherwise (rolled back, dropped, a failed commit) |
| `nucleus_conflicts_total` | counter | serialization conflicts (`40001`) |
| `nucleus_transactions_running` | gauge | transactions running |
| `nucleus_oldest_transaction_seconds` | gauge | how long the oldest running transaction has run |
| `nucleus_wal_bytes_total`, `nucleus_wal_syncs_total` | counter | bytes appended to the WAL; syncs that made it durable (a group commit is one) |
| `nucleus_wal_since_checkpoint_bytes` | gauge | the main branch's WAL since its last checkpoint |
| `nucleus_checkpoints_total` | counter | checkpoints finished |
| `nucleus_cache_{hits,misses,evictions,writebacks}_total` | counter | the page cache's |
| `nucleus_cache_pages`, `nucleus_cache_pages_used` | gauge | frames it has; frames holding a page |
| `nucleus_data_file_bytes`, `nucleus_data_file_free_bytes` | gauge | the data file (every branch's pages); its free pages |
| `nucleus_branches` | gauge | branches, main included |
| `nucleus_sessions{front_end}` | gauge | sessions open |
| `nucleus_sessions_opened_total{front_end}` | counter | logins admitted |
| `nucleus_logins_refused_total{front_end}`, `nucleus_logins_locked_total` | counter | logins refused; refused because the role was locked |
| `nucleus_model_{calls,errors,tokens,cached}_total` | counter | embedding models' calls (§8.23) |
| `nucleus_build_info{version}`, `nucleus_ready` | gauge | always 1; 1 once the server is ready |

**`nc_catalog.metrics`** (`name`, `kind`, `labels`, `value`, `help`)
reads the same snapshot — a histogram as Prometheus has it, `_bucket`
by `le`, `_sum`, `_count`; labels as `kind="read"` — so a client, the
console and an AI model see what Prometheus sees.  `nucleus status`
reads it over a connection and sums it up for people: ready or not,
sessions, transactions, statements with p50 and p99 (estimated from the
buckets as `histogram_quantile` does), the page cache's hit ratio, the
files' sizes, refused logins.

**Prometheus** (`modules/prometheus`): `nucleus server --metrics
[addr]` (default `127.0.0.1:20037`) serves `GET /metrics` in the text
exposition format 0.0.4, or OpenMetrics 1.0 when the scraper's `Accept`
asks; `GET /health/live` (200 while the process answers) and `GET
/health/ready` (200 once recovery is done, the store open and the
listeners up; 503 before); and, for a load balancer sending writes
to the primary and reads to replicas (§9 "Managing a cluster"), `GET
/health/primary` and `GET /health/replica[?lag=<commits>][&lag_seconds=
<s>]`.  Its listener starts before the database
opens, so an orchestrator sees a long recovery as alive and not ready.
Over TLS when the server has a certificate; beyond loopback over plain
HTTP only with `--insecure`.

**OpenTelemetry** (`modules/otlp`): `--otlp <endpoint>` or the SDKs'
`OTEL_EXPORTER_OTLP_ENDPOINT` (with `OTEL_EXPORTER_OTLP_HEADERS`,
`OTEL_METRIC_EXPORT_INTERVAL` in ms, 60 s by default) pushes a snapshot
to `<endpoint>/v1/metrics` every interval, OTLP/HTTP in JSON:
cumulative temporality from the process's start, a counter a monotonic
`sum`, a histogram with explicit bounds (each bucket's own count), the
resource `service.name = nucleus`.  A failure is logged once and again
when sending works; TLS to anything but loopback.

**Traces** (§M14.18 O2b): with `--otlp`, a span per statement goes to
`<endpoint>/v1/traces` (batched every 5 s, at most 2048 waiting — more
are dropped and the drop logged): server kind, named by the statement's
first word (`SELECT`, `INSERT`), with the database semantic conventions'
attributes — `db.system.name` (`nucleus`), `db.namespace` (the branch),
`db.operation.name`, `db.query.text` (normalized: constants are `$n`, as
in `nc_catalog.statements`, so no value leaves in a trace), `db.user`,
`db.response.returned_rows`, `nucleus.rows_read`, `nucleus.front_end`,
and on failure the error status with `db.response.status_code` (the
SQLSTATE).  A client puts its statements in its own trace with a W3C
`traceparent` — `SET traceparent = '00-<trace>-<span>-01'` (until
`RESET`), or per statement a sqlcommenter comment, `SELECT …
/*traceparent='00-…-01'*/` — and its sampled flag decides; a statement
outside one starts a trace, kept by `OTEL_TRACES_SAMPLER`
(`parentbased_traceidratio` with `OTEL_TRACES_SAMPLER_ARG=0.1` keeps a
tenth; `always_off` or `OTEL_TRACES_EXPORTER=none`: no spans).  Spans
are made only while the exporter is installed (`nucleus_platform::trace`:
one relaxed load per statement otherwise).

Recording costs nothing measurable: the kv benchmark and `bench/run.py`
against the commit before, within the runs' spread
(`docs/benchmarks.md`, Metrics).

### 8.39 Alerts and their runbook (`monitoring/`, §M14.18 O2)

`monitoring/prometheus/nucleus.rules.yml` holds the recommended alert
rules, for a scrape job named `nucleus`; `monitoring/grafana/nucleus.json`
a dashboard of the same metrics (readiness, sessions, statements and
their p50/p99, transactions, rows, the page cache, the WAL, the data
file, logins, models, backups).  `monitoring/prometheus/nucleus.rules.test.yml`
provokes each alert with series made for it in `promtool test rules`
(quiet before its time, firing after, and none on healthy numbers), and
`monitoring/test.sh` checks the rest against the real tools: every
`nucleus_*` metric the rules and the dashboard read is served, a
Prometheus scrapes a server with the rules loaded and sees its numbers
move, an OpenTelemetry Collector receives them over OTLP — CI's job
**monitoring**.  The disk rules read node_exporter's file-system
metrics: nucleus does not measure the disk.

| alert | fires when | what to do |
|---|---|---|
| `NucleusDown` (critical) | a scrape fails for 1 min | Is the process running (`nucleus status`, the service's log)?  A crash leaves its message on stderr; restart — recovery replays the WAL.  If it runs, check the `--metrics` listener and the network. |
| `NucleusNotReady` | `nucleus_ready` 0 for 5 min | It is recovering (a long WAL replays after a crash) or failed to open: its log says which.  A recovery ends by itself; a store that will not open is a case for `nucleus restore`. |
| `NucleusDiskSpaceLow` (critical) | under 10% free | Free space or grow the volume before writes fail; `nucleus_data_file_free_bytes` is space the file reuses before it grows; `VACUUM` frees versions no one reads, a shorter `--history` keeps fewer. |
| `NucleusDiskFillingUp` | full within a day at the 6-hour rate | As above, before it is urgent; find what writes (`nc_catalog.statements` by rows). |
| `NucleusWalNotCheckpointed` | over 4 GiB of WAL since a checkpoint for 15 min | Checkpoints normally run every 1 GiB: one failing (the log says why, often the disk) or a branch's writes very fast.  A long WAL makes a crash's recovery long. |
| `NucleusLongTransaction` | one transaction over an hour | Find it (`nc_catalog.sessions`); an idle client holding `BEGIN` keeps every version since alive (vacuum waits) and its writes' conflicts open.  End the session if it is abandoned. |
| `NucleusConflictRateHigh` | over 5% of commits meet a serialization conflict (and > 0.1/s) | Clients must retry `40001`; many conflicts mean hot rows written by many — narrow the transactions or the rows they write. |
| `NucleusCacheHitRatioLow` (info) | under 90% of page reads from the cache, at > 100 reads/s, for 30 min | The working set outgrew `--cache`: give it more memory, or find the scans (`nc_catalog.statements` by `rows_read`, `nc_catalog.index_advice`). |
| `NucleusLoginFailures` | over one refused login a second for 5 min | A misconfigured client or someone guessing passwords: the audit log (`nc_catalog.audit`) has who and from where; the throttle locks a role after repeated failures. |
| `NucleusRoleLocked` | a role was locked after failed logins | As above; the lock ends by itself (`login_lock_time`). |
| `NucleusStatementErrors` | over 5% of statements fail (and > 0.1/s) for 10 min | Read the errors' codes in the clients' logs; `nc_catalog.statements` counts `errors` per statement. |
| `NucleusSlowStatements` | p99 over a second for 15 min | `nc_catalog.statements` by `mean_ms`, then `EXPLAIN ANALYZE` and `nc_catalog.index_advice`. |
| `NucleusBackupOverdue` (critical) | a schedule's last backup older than two intervals, for 10 min | The server's log says why each backup failed (`backup to … failed`); `NucleusBackupFailing` usually fired first.  Is the repository reachable and writable (disk full, credentials expired, a bucket's policy)?  A backup by hand (`BACKUP TO`) shows the error at once. |
| `NucleusBackupFailing` | the last backup failed, for 15 min | As above; the schedule tries again within five minutes.  An encrypted repository needs the same key (a new one starts a new chain, never fails); `22023` from a key mismatch is a restore's, not a backup's. |

| `NucleusRestoreTestFailing` (critical) | the last restore test failed | The backups may not restore.  The server's log and the backup's `restore-test` file name the problems: a part damaged (its SHA-256 differs: the storage under the repository), a manifest altered, rows or indexes inconsistent.  Make a full backup at once (`BACKUP FULL TO`), run `nucleus restore <repo> --test`, and find what damaged the repository. |
| `NucleusRestoreTestOverdue` | no restore test held for two intervals, for 30 min | The tests fail (above) or do not run: the log says why (the repository unreachable, no room in `--restore-test-dir` for a copy of the database). |

Replication lag's alert comes with §M17.5.

### 8.40 Sealed rows (`sealed`, §M14.30 K4a)

A table stored **`sealed`** (`CREATE TABLE … WITH (storage = sealed)`,
or `ALTER TABLE t SET STORAGE sealed`) keeps each row as `row` does, its
stored value sealed under the key of the row's subjects (`SET SUBJECT`,
§8.29) — the keys of §8.30, kept outside the data and its backups.  So
`FORGET SUBJECT` does more than delete the subject's rows: destroying
its key leaves *every* copy of them unreadable at once — the versions
history keeps (`AS OF`), a branch made before, the log, pages not yet
scrubbed, backups.  A tenant is a subject like a person (`SET SUBJECT
(tenant)`): its departure is a key destroyed.

*The format.*  The whole row's encoding (every value inline, none out
of line) sealed by AES-256-GCM-SIV (`nucleus_kernels::aes`, the CPU's
instructions) under a key derived from the subjects' data key (the
SHA-256 of their keys in their ids' order, as a backup seals with): a
tag byte (`0xE5`, which no row encoding begins with), a version, the
subjects' key ids, a nonce, the sealed length, then the sealed bytes up
to 32 KiB — the rest in chunks under the table's large-value index,
column `0xFFFF`.  The row key and the header are the associated data: a
sealed value opens only under its own key, as written.  A row needs a
subject (its subject columns all `NULL`: `23502`); a table with no
subject columns cannot be written (`55000`, `SET SUBJECT` first); no
store of subject keys set: `55000`.  A write for a subject forgotten
after the writer's snapshot began fails (`40001`); run again, it finds
the rows gone and makes a new key.

*What stays in the clear* — said so, not hidden: the primary key (make
it a `uuid` or a number that says nothing), the subject columns (they
are indexed, and a sealed table's indexes may cover only them: an index
on another column, an expression, a `UNIQUE` constraint on one, a text
or HNSW index — `0A000`, checked whenever the table's definition is
stored), how many rows and versions each subject has, and when they were
written.  `ANALYZE` counts a sealed table's rows and keeps no values
(its statistics and kept sample would hold them in the clear).

*Reading.*  A row whose key is destroyed reads as absent — as forgetting
it deleted it — in scans, lookups and through the subject index (whose
entries for it stay where the rows stay: on a branch, in history), and
the integrity check counts it as no fault.  A backup copies the sealed
rows (and seals them again: §8.30); a restore after the key is
destroyed leaves them out.

*Converting.*  `SET STORAGE sealed` on a `row` table (with subject
columns, and no index the rule refuses — dropped first) switches the
table at once — state `Sealing`: reads take both forms, writes seal —
then seals the rows a thousand at a time, each part a transaction of
its own; `SET STORAGE row` the other way (state `Unsealing`: writes plain,
the sealed rows opened, a forgotten one removed).  Cut short, running
it again finishes it, as §8.15's conversions.  The plain rows' bytes
stay in the pages and log segments they were in until those are reused —
or zeroed by a scrub (`FORGET SUBJECT` runs one, §8.29) — and in pages
a branch made before still shares.

**Keys their users hold** (K4b).  A subject's key can be given into its
user's keeping: `Session::hold_subject_key(subject, secret)` (an
administrator's, `42501`; over the protocol the `k` message, Rust
`Client::hold_subject_key`), `secret` being 32 bytes only the user has
— a passkey's PRF output (WebAuthn's `prf` extension), a device's key.
The store then keeps the key only wrapped (AES-256-GCM-SIV under
HMAC-SHA256 of the secret and the subject's id, so one secret opens one
subject's key; the key file's line `h id key-id wrapped`), and the
subject's sealed rows open only in a session that presented the secret
(`Session::present_subject_key`; every driver's `present_subject_key`,
§11 — protocol version 8's `k` message) — the operator's sessions included.  Kept in the session's memory only,
zeroed when it ends, never written or logged; a statement never carries
it.  Without it the rows are refused, not hidden (`28000`, naming the
table — a query that would read them fails rather than answer short); a
wrong secret is refused when presented.  A thread keeps no such key
between statements (threads serve several sessions).

Who a row is stays readable without the user: the header holds the
subject columns' values sealed apart, under a key derived from the
store's pepper (outside the data and its backups, like the keys — a
backup alone says nothing of whose its rows are).  So the work no user
is present for reads such a row as its primary key and subject columns,
the others `NULL` (`sealed::Held::Who`): `FORGET SUBJECT` finds and
deletes it as any other, an index on the subject columns is filled
(`CREATE INDEX`, a restore's rebuild) — while expiry passes it over
(its time is sealed) and the embedding queue lets its job go (its text
is sealed: such a table's embedding columns are made only while the user
is present).  A backup copies the rows sealed (`Held::Absent`), and
refuses a database where a subject whose user holds its key has rows in
a table not stored sealed (`55000`: it could neither seal them nor leave
them out).  A key lost is the rows lost: nothing else opens them.

**Sealed memory stores** (K4c).  `CREATE MEMORY STORE notes USING m
WITH (sealed)` (§8.28) is a memory store whose table is stored `sealed`
under the `subject` column: its only index is the subject's, and
`recall` ranks the subject's current memories exactly — BM25 by those
rows' statistics (`bm25_stats`, `bm25`, §8.19), the vectors' nearness
computed for each — so no index holds a text or a vector in the clear.
`REMEMBER` merges as in any store (the same text, or the nearest vector
among the subject's, computed exactly).  A user's memories are few: at
20 a subject `recall` costs 376 µs against the indexed store's 299 µs,
at 100 alike (`docs/benchmarks.md`).

Tests: `crates/sql/tests/sealed.rs` (nothing of a sealed table in any
file, logged or checkpointed, a 100 KB row's chunks included; every way
of indexing a sealed column refused; a subject forgotten — unreadable on
a branch made before, `AS OF` before, in a backup restored, with the
integrity check clean on the branch, the subject's new rows under a new
key; a `row` table sealed and opened again online, its index rules, a
`FORGET` between; opened again on a branch where a subject was
forgotten, its index entries gone with its rows; a key its user holds —
the key file keeping it wrapped, another session refused until it
presents the secret, a wrong secret refused, a backup restored opening
for the user alone, `FORGET` by a session without it deleting the rows
and the key), the CLI's `a_key_its_user_holds_over_the_network` (the
`k` message against a server); a sealed memory store — its indexes,
`REMEMBER`'s merge, `recall` within the subject, its definition, nothing
in the clear, nothing to recall after `FORGET`.  The cost
(`the_cost_of_sealing`, ignored; `docs/benchmarks.md`): ×1.9 to load,
×4 to scan, lookups alike — each thread keeps the derived key of each
set of key ids, dropped whenever a key is destroyed.

### 8.41 Collections (`collection`, §M15 D3)

`CREATE COLLECTION [IF NOT EXISTS] c [WITH (schema = '…', storage = …,
engine = …)]` makes a table of documents: `(_id json PRIMARY KEY, doc
json NOT NULL)`, marked a collection in the catalog (`Table::collection`,
catalog encoding 29).  `_id` is a stored generated column, `doc ->
'_id'`: the document holds its id and round-trips whole, and a read by
id (`WHERE _id = '7'`) is a primary-key read.  A document written
without an `_id` is given one before the generated columns are computed
(`collection::FILL`, bound once with the table's writer and evaluated in
`Writer::complete`): on an `UPDATE` the row's own — a document replaced
whole keeps its id —, on an insert a UUIDv7 as a string (time-ordered
and increasing within the process, so new documents append at the key
range's end).  A new `_id` in an updated document moves the row to it.
A document must be an object (`doc_object`, checked before the id is
filled) and its `_id` anything but an array (`id_not_array`, MongoDB's
rule); `WITH (schema = '…')` adds `doc_schema`, `json_matches_schema(doc,
'…')` (§8.31, §M14.15 J5) — the text must be JSON (`22023`).
`ALTER COLLECTION c SET (schema = '…')` replaces it, checked against the
documents there as `ADD CONSTRAINT` checks (`23514` when one breaks it);
`RESET (schema)` takes it away; `RENAME TO`.  `DROP COLLECTION [IF
EXISTS] a, b [CASCADE]`.  `ALTER` and `DROP` refuse a table that is not
a collection (`42809`); making one needs `CREATE` on the schema, changing
or dropping it its ownership (the table statements they run are checked
as well).

Everything else is the table's: documents are inserted, replaced,
updated by the JSON functions (`json_set`, `#-`, `||`), deleted and
upserted (`INSERT … ON CONFLICT (_id) DO UPDATE SET doc = c.doc ||
excluded.doc`; an arbiter's part named as an index's — `ON CONFLICT
(email)`, `(login.name)` — is a path, as in `CREATE INDEX`) in SQL; indexes on fields are expression indexes
(`CREATE INDEX ON c ((doc ->> 'name'))`), and every storage and engine
holds them.

**Path indexes** (§M15 D4, §M16 Q2): on a collection, `CREATE [UNIQUE]
INDEX [name] ON c (a.b.c, …)` — a key part that names no column
(`a.b.c`, or `name` alone) is a path in the documents (the keys split at
the dots), named `c_a_b_c_idx` when unnamed.  The first such part of an
index that is not `UNIQUE` holds the values lax mode finds there: the
multi-valued part `json_path_query(doc, '$."a"."b"."c"[*]')`
(`collection::index_path_sql`, below) — so a filter document's
conditions on the field are served by it, through arrays along the path
as MongoDB's multikey indexes are.  A `UNIQUE` index's part and a later
part hold the json value there, the expression `doc -> 'a' -> 'b' ->
'c'` (`collection::path_sql`; a document without it: a `NULL` key),
which serves the query's `doc -> 'a' -> 'b' -> 'c' = '…'` or `doc #>
'{a,b,c}' = '…'` — both bound as the same one walk — as any expression
index (equality, ranges in json's order, `UNIQUE`; `ON CONFLICT`'s
arbiter).  Either way the definition is the expression's.  A text comparison (`doc ->> 'name' = 'x'`) wants an index
on that expression (`((doc ->> 'name'))`): a json value's text form is
not its key.  `_id` and `doc` are columns, so a field named `doc` is
indexed by its expression; a key holding a dot or reading as an array
position is too.  On a table a path is no column (`42703`, the hint
naming the expression to index); an index method's index takes columns
only (`0A000`).

**Multi-valued indexes** (§M15 D5, `multikey`): a B-tree key part may
be the elements of an array — `CREATE INDEX ON t
((json_array_elements(doc -> 'tags')))`, `((unnest(tags)))` for an SQL
array, `((json_array_elements(doc -> 'items') ->> 'sku'))` for each
element's field; on a collection `tags[*]` and `items[*].sku` (one `[*]`
a path, `0A000` otherwise); or the items a lax path of keys ending in
`[*]` finds — `((json_path_query(doc, '$.a.b[*]')))`, a collection's path
index (above): a field's value, an array's elements, along the path
arrays unwrapped as lax mode does (any other path `0A000`).  A row has an entry per distinct value
(MySQL's multi-valued index, MongoDB's multikey one): a value that is no
array is its one element; an element's field that holds an array gives
its elements (so a containment through the field finds the row); a row
with none has no entry.  One such part an index, which is not `UNIQUE`
(`0A000`); `unnest` takes an SQL array, the json functions json, a key
only after json elements (`42804`).  Bound, the part is a call of
`multikey::Each` on its array: `dml::IndexKeys` gives an index's entries
as a list (one per value), every writer keeps them — an update matches
its old and new entries by key —, and an index build, an online one and
the integrity check take them as they come.  A scan of such an index
reads each row once (`IndexRows` remembers the row keys it read — their
bytes in one buffer, found by their hash: no allocation a key, gh #22),
its entries lent from the store's chunks past the first few, and a
lookup join reads it through the plan.  The optimizer (`multikey::probe`)
finds a bound on the part in a condition on its array and keeps the
condition as the filter (an entry says a row may match; no condition is
applied exactly): `a @> c` (or `c <@ a`) of an SQL array, `c` a constant
array — its first element that is not `NULL` (an empty `c` holds in
every row: no bound; `a && c` is not served yet); `a @> c` with `c` a constant — `a` the part's array or
a json value it is a path below (`doc @> '{"tags": ["x"]}'`), `c` taken
down that path, to its first element if an array, down the part's keys,
a scalar —; `c = ANY(a)` of an SQL array; `x @? 'strict $.k…[*].f… ?
(@.g… op c)'` (or a conjunct of the filter, `c op @…` too) — an
equality or a range, the path to `[*]` the part's array below `x` and
the keys after it the part's.  A lax path is no bound: lax unwraps
arrays on the way to `[*]`, which the part's array does not, so a row
could match the path with no entry.  Two conditions are never combined
into one range on the part (two elements may meet them).  Not served:
`a ? 'x'` (true of an object with key `x` too, which has no entry `x`),
`JSON_EXISTS` (its `ON ERROR TRUE` would hold where the path fails).
A lax path part (`multikey::lax_bound`) is bound by a lax `x @? '$.k… ?
(C)'` — a filter document's path —, a conjunct of `C` `@.g… op c` (or
`c op @.g…`) whose keys before the filter and `g…` are the part's: an
equality with a scalar, a range with a number (a path compares strings
by code point, which need not be the index's order), an equality
preferred; its entries are exactly what the comparison compares, so a
row it holds for has an entry in the bound.  `$or`, `$in`, `$ne`,
`$exists`, `$regex` and strict paths are not served; and a `->` chain's
equality with a json constant but an array (`doc -> 'a' -> 'b' = '3'`,
`#>` too): the value there is one of the part's.

*Marked entries* (gh #22): a plain json part's (not text, not lax)
entry whose value is *regular* — an element of a json array (not a
value that is no array, taken as its one element), down the part's keys
through objects, a string, an integer or a boolean (not an element of an
array a field held, not a decimal's form: `1.0` and `1` share a key) —
carries a byte `00` after its row's primary key (`multikey::MARK`; no
primary key is all zeros, so the two are told apart by the entry's
value, the primary key, against the key's end).  For an index of that
one part, a condition a marked entry answers exactly
(`multikey::marked_exact`) leaves the scan's filter (`Access::Key`'s
`marked`, `Access::rest`): `x @> c`, `c` down the path to the array
objects of one key, there an array of one element, down the part's keys
objects of one key, a scalar of those three; `x @? 'strict $.k…[*].f… ?
(@.g… op c)'`, its filter that one comparison, `c` a string or an
integer (a range's an integer: its marked entries answer only where
their value is an integer too — a range's keys hold strings before the
numbers and booleans after).  `IndexRows` reads the row of an entry
that does not answer whole and checks the condition on it; a marked
entry's row is not read for it, nor at all where the columns wanted are
the entries' (`count(*)`: an index-only count, as MongoDB's
`countDocuments` by a multikey index).  Entries written before marks are
unmarked — checked, as before; a version without marks reads marked
entries (their value is the primary key still) but its integrity check
would take their keys for strays.

**Filter documents** (§M16 Q1, D22; `json::path::filter`):
`json_filter(f)` compiles a MongoDB-style filter document to a lax
SQL/JSON path, which `@?` applies — `doc @? json_filter('{"age": {"$gt":
30}, "tags": "vip"}')` is `doc @? '$ ? (@.age > 30 && @.tags ==
"vip")'`: the same operator, plan and evaluation; a constant filter is
compiled once, where the statement is bound (`EXPLAIN` shows its path).
The matching rules are MongoDB's, which are lax mode's: a field that is
an array matches when it or an element does; values of other types
never compare (`"40"` is not `> 30`); a missing field compares false.
Where MongoDB goes further the path says so: `null` (in `$eq`, `$in`,
`$gte`, `$lte` too) matches a missing field — a path missing at a step
whose value is missing or a scalar, an array walked into through its
objects only; `$ne`, `$nin`, `$not`, `$nor` hold where what they negate
is false or unknown (`(p) is unknown || !(p)`); equality with an object
or array is exact (keys, elements in order, types), of the field or an
element; `$size`, `$elemMatch`, `$type: "array"` hold of arrays,
`$type` of another type of the field or an element.  The operators:
`$eq $ne $gt $gte $lt $lte $in $nin $exists $type $size $all $regex
$options` (`i`, `m`, `s`) `$elemMatch $not $and $or $nor $comment`;
dotted paths.  Errors: an unknown operator, an object mixing operators
and fields, a filter that is not an object, an empty `$and` / `$or` /
`$nor` (`22023`); `$expr`, `$where`, `$text`, `$jsonSchema`, `$mod`,
bitwise and geospatial operators, a position in a path (`a.0`), an
ordering comparison with an object or array (`0A000`); a bad pattern
(`2201B`).  Differences from MongoDB, recorded: JSON has one number type
(`$type` `"int"`, `"double"`, `"long"`, `"decimal"` all mean a number);
keys are unordered (§M15 item 3), so object equality ignores their order
and an object of operators and fields is an error, not read by its
first key; `$elemMatch` over an element that is itself an array tests
that array's elements (lax mode unwraps it) where MongoDB tests the
array whole.  A collection's path indexes serve it (§M16 Q2, above):
an equality on a field, a range on a number.  Checked against
MongoDB 8: `slt/95_json_filter.slt` (every answer MongoDB's on the same
documents but the `$elemMatch` difference, marked) and a differential fuzzer of random filters over random
irregular documents (outside the repository, as the bug hunt's) —
4,500 filters without nested arrays or without `$elemMatch`, every
answer MongoDB's, and 4,500 again with path indexes on every path one
and two keys deep (`INDEX=1`).

**Reads and writes by filter** (§M16 Q3; `json::document`): what
MongoDB's `find`, `update`, `replace`, `delete` and upserts do, as SQL
over a collection — one statement, one plan:

```sql
SELECT json_project(doc, '{"name": 1, "_id": 0}') FROM people
  WHERE doc @? json_filter('{"age": {"$gte": 18}}')
  ORDER BY json_sort_key(doc, '{"age": -1, "name": 1}') LIMIT 10 OFFSET 20;
UPDATE people SET doc = json_update(doc, '{"$inc": {"visits": 1}, "$push": {"tags": "new"}}')
  WHERE doc @? json_filter('{"name": "ann"}');
UPDATE people SET doc = json_update(doc, '{"name": "ann", "age": 35}')   -- a replacement
  WHERE doc @? json_filter('{"_id": 7}');
DELETE FROM people WHERE doc @? json_filter('{"status": "gone"}');
INSERT INTO people (doc) SELECT json_upsert_document(f, u)
  WHERE NOT EXISTS (SELECT 1 FROM people WHERE doc @? json_filter(f));
```

- `json_update(doc, update)`: an update document's operators — `$set
  $unset $inc $mul $min $max $rename $push` (`$each`, `$position`,
  `$sort`, `$slice`) `$addToSet` (`$each`) `$pop $pull` (a value, a
  condition on the element `{"$gte": 6}` or on its fields `{"qty":
  {"$lt": 2}}`, compiled as a filter) `$pullAll $setOnInsert` (only on
  an insert) — applied in one pass over a tree of the document; or, with
  no operator, a replacement, the `_id` kept.  Dotted paths, a number in
  one an array's position (`$set` pads with `null`); objects made along
  the way.  MongoDB's rules, each checked: paths of one update apart
  ("would create a conflict"), the `_id` unchanged, `$inc` / `$mul` of a
  number, no field made in a scalar or by a name in an array, `$pop`,
  `$pull`, `$rename` not going through a scalar or by a name through an
  array (a missing path: nothing done), `$unset` never an error.
  Arithmetic is exact (`numeric`'s: `0.1 + 0.2` is `0.3`).
- `json_upsert_document(filter, update)`: what an upsert inserts when
  nothing matches — the filter's equalities (a value or `$eq`, through
  `$and`; a path set twice or within another an error), then the update
  with `$setOnInsert`; a replacement takes the filter's `_id`.
- `json_project(doc, projection)`: fields included (`1`, `true`; `_id`
  too unless `0`) or excluded (`0`, `false`), not both; dotted, through
  arrays of objects; `{"_id": 1}` alone the `_id` alone; `$slice` (`n`,
  `-n`, `[skip, n]`) of an array, through arrays of objects too.
- `json_sort_key(doc, sort)`: a `bytea` whose order is MongoDB's sort.
  The sort document is text, read in its order (a json object's keys
  are unordered), or `[["age", -1], ["name", 1]]`.  Values compare in
  MongoDB's order of types (null and missing, numbers, strings, objects
  field by field, arrays element by element, booleans; a field that is
  an empty array before them all); a document's keys are a compound
  multikey index's — one tuple per element of the array the fields go
  through (fields through two different arrays: "parallel arrays",
  `22023`), an object without the field and an element that is no object
  `null` — and its key is the least tuple in the sort's order (an
  ascending array by its least element, a descending one by its
  greatest).  The sort document is read once a thread while it stays
  the same; of the document only what the paths reach is read.  No
  index serves it yet: the rows are sorted (a `LIMIT` keeps the top
  ones).

Not supported (`0A000`): positional paths (`a.$`, `a.$[]`, `a.$[x]`),
`$currentDate`, `$bit`, a `$push` `$sort` by several fields (keys are
unordered), projection operators but `$slice`.  Errors (`22023`): an
unknown operator, operators mixed with fields, an empty update, a sort
value other than `1` / `-1`.  Differences from MongoDB, recorded: one
number type (an `$inc` of an integer by `0.5` is `0.5` more, not a
double); objects compare by their sorted keys where MongoDB's compare in
their stored order.  Checked against MongoDB 8:
`slt/96_json_documents.slt` (written by a generator that ran each case
in both — finds, eleven updates one after another, delete, count, an
upsert — and errors), and differential fuzzers outside the repository:
48,000 random updates of random documents (every result or error
MongoDB's), 2,400 upserts, 6,240 projections and sorts — none
different.

`nc_catalog.collections` lists them (name, owner, schema,
storage, engine); `nc_catalog.definitions` gives `CREATE COLLECTION …
WITH (…)`, and schema diffs set or reset a changed schema in place
(another storage is a note: the documents would go).  ncsql's `\d` says
"Collection".  To PostgreSQL's clients a collection is a table of two
`jsonb` columns.

*Tests*: `slt/88_collections.slt` (nucleus-only; the SQL over the
documents is PostgreSQL's and checked in 65–68 and 87);
`tests/collections.rs` — every storage kept whole (`check`) through
inserts, replacements, upserts, deletes and a field index, ids in the
order the documents came; who may make, change and drop one; the
definition's options;
`tests/schema_diff.rs` (`a_collections_schema_changed_in_place`);
pg-compat's `01_pg_catalog.slt`.  Path indexes: the same slt (names,
expressions, plans for both spellings, `UNIQUE`, missing fields, the
definition, a quoted key, three deep) and `69_expression_indexes.slt`
(`#>` / `#>>` bound as the chain; integer keys left alone — checked
against PostgreSQL 18); `a_path_on_a_table_says_what_a_path_is`.

### 8.42 MongoDB's wire protocol (`modules/mongo-compat`, §M16 Q5)

`nucleus server --mongo-compat [addr]` (the front end `mongo`, default
`127.0.0.1:27017`) speaks MongoDB's wire protocol, so `mongosh` and
MongoDB's drivers work with collections (§8.41) — the same documents,
indexes and transactions SQL and `ncp` (§10 *Documents*) see.  A module
on the public API (`nucleus_sql::ext::documents`, the compiler `O`
uses), so every request is one SQL statement, planned as any.

- **Wire:** `OP_MSG` (opcode 2013; a body and document sequences —
  `insert`'s `documents` —; `checksumPresent` read past, `moreToCome`
  answered with nothing), and `OP_QUERY` on `<db>.$cmd` for the first
  `hello` / `isMaster` a driver sends, answered `OP_REPLY`; other
  opcodes close the connection.  48 MB a message, 16 MiB a document.
  TLS when the server has it (the first byte a handshake's, as `ncp`).
- **Login:** SCRAM-SHA-256 by `saslStart` / `saslContinue` (with or
  without `skipEmptyExchange`) against the server's own verifiers (§9),
  the user named in the client's first message; `hello` with
  `saslSupportedMechs` offers it.  Throttled and audited as the other
  front ends; a user whose password a directory checks is refused here.
  Every command but the handshake's needs a login (`13`).  With
  `--no-auth`, the session is `nucleus`'s.
- **Commands:** `find` (filter, projection, sort, skip, limit,
  `batchSize`, `singleBatch`) / `getMore` / `killCursors` — the result
  read whole and kept per connection, handed out 101 documents (or
  `batchSize`) and at most 16 MiB a batch; `insert` — one statement for
  the batch, and on a failure one by one so an ordered insert keeps the
  documents before the failing one and an unordered every other
  (`writeErrors` with each index); `update` (operators, or a replacement;
  `multi`; `upsert`; `n`, `nModified`, `upserted`), `delete` (`limit`
  0 or 1), `count`; `findAndModify` (in one transaction: the first match
  by `sort`, updated, replaced or removed, the document before or `new`;
  `fields`); `aggregate` of the pipelines drivers send for queries and
  `countDocuments` — `$match` first, then `$sort`, `$skip`, `$limit`,
  `$project`, and a last `$count` or `$group` counting with `{$sum: 1}`
  — compiled to a find or a count (other stages `168`: SQL answers them,
  §M16); `create`, `drop`, `listCollections` (`nameOnly`, a filter by
  name), `listDatabases` (the database names the connection used — every
  name reaches the same collections), `createIndexes` (path indexes,
  `unique`, named `<collection>_<name>`; a key's direction ignored, text,
  geospatial and hashed keys `67`), `dropIndexes`, `listIndexes` (`_id_`),
  and what a shell asks first (`hello`, `buildInfo` — version 7.0.0,
  wire version 21 —, `getParameter`, `getCmdLineOpts`, `getLog`,
  `hostInfo`, `connectionStatus`, `whatsmyuri`, `ping`, `endSessions`).
  An unknown command is `59`.  No sessions are offered (`hello` gives no
  `logicalSessionTimeoutMinutes`), so drivers send no `lsid` and run no
  transactions or retryable writes here; nucleus's own drivers have
  transactions (§11).
- **Collections:** a write makes a collection that is not there
  (`CREATE COLLECTION IF NOT EXISTS`); a read of one is empty.  A
  document without `_id` gets an ObjectId, an upsert's new document too
  (by `$setOnInsert`, or for a replacement after its match was tried).
- **Types:** documents travel as BSON (`mongo_compat::bson`, its
  reader and writer the module's own) and are kept as `json` with
  BSON's other types in Extended JSON (§M15 item 4): ObjectId `{"$oid":
  "<24 hex>"}`, a date `{"$date": "YYYY-MM-DDTHH:MM:SS.mmmZ"}` (years 0
  to 9999; else `{"$date": {"$numberLong": …}}`), decimal128
  `{"$numberDecimal": "…"}` (its digits and exponent kept: `1.50`),
  binary `{"$binary": {"base64": …, "subType": "hh"}}`, a regular
  expression `{"$regularExpression": …}`, a timestamp, min and max keys,
  a double that is not finite `{"$numberDouble": …}`; on the way out the
  same objects are those types again.  A number is an `int32` when it is
  a whole number that fits, an `int64` when it fits that, else a
  `double` — JSON has one number type, so a `double` `1.0` comes back
  `1` (an `int64` past 2^53 keeps its digits).  `_id` comes first in a
  document; the other keys in `json`'s canonical order (§M15 item 3).
- **Filters:** a filter is compiled as `json_filter` compiles it (§8.41),
  after three rewrites: a regular expression value is `{"$regex": …,
  "$options": …}`; a value Extended JSON wraps (an ObjectId, a date) is
  compared exactly (`{"$eq": …}`); and `$gt` / `$gte` / `$lt` / `$lte`
  with a date or an ObjectId compare its text (`{"at": {"$gt": date}}`
  is `{"at.$date": {"$gt": "…Z"}}`) — the ISO text and the hex sort as
  the values do.  For that, a filter's dotted path may hold a part
  beginning with `$` after its first (MongoDB refuses such a path; an
  operator never stands inside one).  Errors map to MongoDB's codes
  drivers act on: `23505` `11000` (DuplicateKey), `42P01` `26`, `42P07`
  `48`, `40001` `112` (WriteConflict), `22023` / `0A000` `2` (BadValue,
  the SQLSTATE in the message).

Tested by the module's `tests/wire.rs` (a client of its own over a
socket: the legacy `hello`, a wrong and a right password, every command
above) and by `scripts/mongo-smoke.sh` in CI — pymongo (CRUD, `bulk_write`,
Decimal128 and dates round-tripping, ObjectId equality, date ranges,
regular expressions, `find` in batches, `find_one_and_update`, a
duplicate key as `DuplicateKeyError`) and `mongosh`'s CRUD and queries;
`mongosh`'s interactive start (`show dbs`, `show collections`) was run
by hand.

### 8.43 Streams (`stream`, §M16.5 S1–S2)

A stream is an append-only table whose key the commit gives (D23):

```sql
CREATE STREAM order_events (order_id INT NOT NULL REFERENCES orders (id), amount NUMERIC(10,2))
  WITH (retention = '7 days', max_entries = 1000000);
BEGIN;
INSERT INTO orders VALUES (42, 9.50);
INSERT INTO order_events (order_id, amount) VALUES (42, 9.50);   -- the outbox, built in
COMMIT;
SELECT seq, time, order_id FROM order_events WHERE seq > 100 ORDER BY seq;
BEGIN;
CONSUME order_id, amount FROM order_events GROUP billing LIMIT 100;  -- moves billing's position
INSERT INTO invoices …;                                               -- the work
COMMIT;                                                               -- both, or neither
```

- **Its columns:** `seq bigint` (the primary key) and `time timestamptz`,
  then those declared — with their defaults, `NOT NULL`, `CHECK` and
  foreign keys; no other key or unique constraint.  An `INSERT` without
  a column list fills the declared ones; `seq` and `time` are the
  commit's (`428C9` for a value given), so `RETURNING` (`0A000`: the seq
  is not known yet) and `ON CONFLICT` (nothing conflicts) are refused.
- **Numbered by the commit:** the engine holds a transaction's appends
  until its commit and numbers them under the commit lock
  (`KvTxn::append`): `seq` is the stream's next number, dense from 1, in
  commit order, and every entry of one commit has its time (the
  engine's clock in nanoseconds, kept in microseconds by `timestamptz`;
  never before the entry before, across restarts too).  A snapshot
  therefore sees a prefix of the stream without a gap: a consumer that
  read to `seq` n never later finds an n − 1 — what an outbox table
  numbered by a sequence cannot promise (a number taken early commits
  late).  Appenders never conflict with each other; an entry rolled
  back, or taken back by `ROLLBACK TO SAVEPOINT`, takes no number.  The
  stored row is written whole at the commit (`fill` puts `seq` and
  `time` into its first two columns, fixed-width), so everything else
  reads a stream as a table: `WHERE seq > $1` is a range of its key,
  joins, row-level security, time travel, branches.
- **Never changed:** `UPDATE`, `DELETE`, `TRUNCATE`, indexes, columns
  added, dropped or retyped, another storage, partitions, an expiry are
  refused (`0A000`); `ALTER TABLE … RENAME`, row security, policies and
  statistics stay.  Its entries are kept inline (no value out of line).
- **Retention:** `retention` (an interval) and `max_entries` trim from
  the head — the server's maintenance thread, as expiry (§8.28),
  `nucleus_sql::stream::trim_all`; trimmed in transactions of up to
  10,000 entries, the range vacuumed after.  The head (the last number
  and its time, under the table's reserved index `u32::MAX − 6`) stays,
  so numbers are never reused, even when every entry is gone.  `ALTER
  STREAM s SET (…)` / `RESET (retention, max_entries)`.
- **Consumer groups:** a group's position is the last `seq` it consumed,
  a key of the stream's (reserved index `u32::MAX − 7`).  `CONSUME
  [columns] FROM s GROUP g [LIMIT n]` (100 by default; a number or a
  parameter) returns the entries after it — as `SELECT` would, under its
  privileges and row policies; `seq` first whatever columns are named —
  and moves it past them in the statement's transaction: the work done
  with them and the position commit together or not at all (exactly
  once).  Two consumers of a group that took the same entries both write
  its position: one commits, the other's commit fails (`40001`) and it
  takes the next ones.  `ALTER STREAM s SEEK GROUP g TO n` sets a
  position (a replay), `ALTER STREAM s DROP GROUP g` forgets one;
  `stream_position(s, g)` reads one.
- **Where it begins:** `stream_start(s)` is the first `seq` the stream
  keeps (the newest's next when it keeps none): entries before it were
  trimmed (§8.46's gaps).
- **Waiting:** `stream_wait(s, after, timeout_ms)` returns the stream's
  newest `seq` once it is past `after` or the time is up (at most an
  hour) — woken by the commit that makes an entry visible, not by
  polling.  A transaction's snapshot does not move, so it is called
  before the transaction that reads (outside one, or as its own
  statement).
- **Catalog:** `nc_catalog.streams` (name, owner, retention,
  `max_entries`, `last_seq`, `last_time`, engine, `changefeed_of`) and
  `nc_catalog.consumers` (stream, `consumer_group`, position, lag);
  `nucleus dump --schema` writes `CREATE STREAM` (its consumer groups and
  entries are data: `BACKUP` keeps them, numbers and all); `\d` says
  *Stream*; `schema_diff` knows the kind.  `DROP STREAM` drops it all.

Tests: `crates/txn/tests/streams.rs` (the engine: numbered by the
commit, savepoints, appenders without conflict or gap, reopening and
trimming, waking, a crash at every I/O point), `slt/97_streams.slt` (the
statements, refusals, groups, catalog; on every storage path the
scripts run), `crates/sql/tests/streams.rs` (four producers writing an
order and its event in each transaction while three consumers of one
group bill every event exactly once; retention by count and by time;
a waiter woken by a commit).

### 8.44 Changefeeds (`changefeed`, §M16.5 S3)

A changefeed is a stream (§8.43) that every write of its table appends
to, in the writing transaction:

```sql
CREATE CHANGEFEED account_changes ON accounts WITH (before, retention = '30 days');
UPDATE accounts SET balance = balance + 10 WHERE id = 2;
SELECT seq, op, key, after, before FROM account_changes;
--  3 | update | {"id": 2} | {"id": 2, "owner": "Bob", "balance": 60} | {"id": 2, "owner": "Bob", "balance": 50}
CONSUME op, key, after FROM account_changes GROUP search_index LIMIT 500;
```

- **Its entries:** `seq`, `time` (the commit's, as any stream's), `op`
  (`insert`, `update`, `delete`), `key` (the row's primary key as a
  `json` object; `{"rowid": n}` for a table without one), `after` (the
  row as a `json` object; `NULL` for a delete) and `before` (the row it
  replaced or deleted — only `WITH (before)`; otherwise `NULL`).  A row
  whose key an `UPDATE` changes is a `delete` under the old key and an
  `insert` under the new.  Upserts give an `insert` or an `update` for
  each row written, none for a row `DO NOTHING` passed over; `TRUNCATE`
  and expiry give a `delete` per row.  The rows there before the feed
  was made are not its changes.
- **Every committed change, in commit order, none rolled back:** the
  table's writers' storage is wrapped (`changefeed::wrap`, in
  `dml::Writer` and `delete_rows`), so a row's write and its entry are
  one transaction's — a statement that fails, a `ROLLBACK`, a `ROLLBACK
  TO SAVEPOINT` take both back — and the entry is numbered at the commit
  (§8.43).  The table keeps its feeds' ids (`Table::changefeeds`); a
  writer reads the table's definition validated at its commit, so a
  write begun before a feed was made fails on it (`40001`) and runs again
  with it.  The transaction making the feed validates the table's whole
  key range (`KvTxn::validate_range`): a write committed after its
  snapshot by a writer that saw no feed fails that commit instead.  So
  what the feed's making transaction reads of the table and what the
  feed holds after it are, between them, every change — a copy made in
  that transaction and the feed replayed onto it give the table.  The
  key-only fast delete is not used for a table with feeds.  Changes made
  by statements that rewrite a table's rows without changing them
  (another storage, a column retyped) are not changes.
- **A stream:** consumer groups, `stream_wait`, retention, `ALTER STREAM`
  and the catalog as any stream's; inserting into it is refused
  (`0A000`).  `nc_catalog.streams.changefeed_of` names its table.
- **Made by its table's owner** (with `CREATE` on the schema): its
  entries show every row written.  Not yet on a partitioned table or a
  partition, a chunk table, a stream, or a table with subject columns
  (their copies in a feed would outlive `FORGET SUBJECT`).
- **Dropped:** `DROP CHANGEFEED f` (or `DROP STREAM`); its table is
  dropped only with its feeds — `DROP TABLE t` is refused (`2BP01`)
  while it has one, `DROP TABLE t CASCADE` drops them first.  `nucleus
  dump --schema` writes `CREATE CHANGEFEED f ON t WITH (…)`.

Tests: `slt/98_changefeeds.slt` (the entries of each kind of write,
rollbacks and savepoints, a key changed, upserts, `TRUNCATE`, a failed
statement, a table without a key, refusals, dropping; every storage path
the scripts run), `crates/sql/tests/changefeeds.rs` (a feed made while
four writers insert, update, delete and upsert, its table copied in the
same transaction, replayed onto the copy in `seq` order gives the table
— row, column and LSM storage, three seeds each; a write between the
feed's snapshot and its commit fails the commit).

### 8.45 Task queues (`queue`, §M16.5 S5)

A queue is a table of tasks that workers take under a lease, finish in
the transaction of their work, and fail into a retry with backoff or,
past their attempts, into a stream of dead letters:

```sql
CREATE QUEUE jobs (kind TEXT NOT NULL, payload JSON, UNIQUE (kind, payload))
  WITH (lease = '2 minutes', max_attempts = 5, backoff = '1 second', max_backoff = '1 hour');
INSERT INTO jobs (kind, payload) VALUES ('resize', '{"image": 42}');
INSERT INTO jobs (kind, priority, available_at) VALUES ('report', 5, now() + interval '1 hour');
TAKE kind, payload FROM jobs LIMIT 10;          -- id, attempt, kind, payload
BEGIN;
INSERT INTO thumbnails VALUES (42, …);          -- the work
FINISH TASK 1 OF jobs ATTEMPT 1;                -- done with it, exactly once
COMMIT;
FAIL TASK 2 OF jobs ATTEMPT 1 ERROR 'timeout';  -- retry | dead, available_at
SELECT task_id, attempts, error, kind FROM jobs_dead;
```

- **Its table:** the queue's own columns first — `id` (its key, an
  identity: `INSERT` leaves it to the queue), `priority` (`integer`,
  lower first, 0 by default), `available_at` (when it may be taken: a
  delay is a later one; `now()` by default), `attempts` (how many times
  it was taken), `taken_at` (while taken), `last_error` — then the
  columns given, with their constraints (a `UNIQUE` one makes an
  idempotency key); an index `<q>_ready` on `(priority, available_at,
  id)`.  It is a table otherwise: `INSERT` adds tasks, `UPDATE`
  reschedules or reprioritizes them, `DELETE` cancels them, `SELECT`
  sees them.  `WITH`: `lease` (30 s), `max_attempts` (5), `backoff` (1
  s), `max_backoff` (1 h), `dead_letter` (the stream's name, `<q>_dead`),
  `engine`; `ALTER QUEUE q SET (…) | RESET (…)` changes the first four.
- **Taking:** `TAKE [columns] FROM q [LIMIT n] [LEASE interval]` (1 task,
  the queue's lease by default) returns `id`, `attempt` and the columns
  (by default the queue's columns after its own) of the next available
  tasks — `available_at <= now()`, lower `priority` first, then earlier
  `available_at`, then `id` — and leases them: `attempts` counted,
  `taken_at` set, `available_at` moved past the lease (SQS's visibility
  timeout).  An expired lease makes the task available again with no
  sweeper; a task whose last attempt's lease ran out is moved to the
  dead letters by the take that finds it.  Alone, a `TAKE` is a short
  transaction of its own, retried on a conflict as every statement; in
  a transaction block, its leases commit with the block.  It reads one
  priority at a time (a skip scan over `<q>_ready`: the next priority,
  then its ready tasks as a range), so tasks delayed or leased at one
  priority cost the others nothing, and takes the head in order; run
  again after a conflict (another taker took the same task) it chooses
  at random among four times as many as it takes, twice as many after
  each further conflict, so competing takers part — under contention
  the order within a priority is roughly first in, first out.
- **Finishing:** `FINISH TASK id OF q ATTEMPT n` deletes the task, in the
  transaction of the work, if attempt `n` holds it; otherwise `55000`
  (finished, cancelled or a dead letter; failed; or taken again by a
  later attempt after its lease ran out).  A worker whose lease ran out
  while it worked, the task taken again by another, finds the task
  changed after its snapshot: its finish or its commit fails (`40001`),
  and the work's effects with it — the work is committed once, by
  whoever finishes.
- **Failing:** `FAIL TASK id OF q ATTEMPT n [ERROR text] [RETRY AFTER
  interval]` returns `outcome` and `available_at`: `retry` — the task
  available again after `RETRY AFTER`, or the backoff, `backoff ·
  2^(n − 1)` at most `max_backoff`, its `last_error` kept — or, on
  attempt `max_attempts`, `dead`: the task moved to its dead letters.
- **Dead letters:** a stream (§8.43) of `task_id`, `attempts`, `error`,
  `priority` and the queue's columns (those it had when it was made),
  appended by the queue itself (no privilege on the stream needed);
  consumed, waited on and retained as any stream.
  `nc_catalog.streams.queue_of` names its queue.
- **Privileges:** `TAKE`, `FINISH` and `FAIL` run statements over the
  queue's table, with their privileges and its row policies: `SELECT`
  and `UPDATE` to take or fail a task, `DELETE` to finish it or move it
  to the dead letters.  The audit log counts them, as `CONSUME`, among
  data statements.
- **Dropped:** `DROP QUEUE q` (or `DROP TABLE q`) drops its dead letters
  too; the dead letters alone are refused (`2BP01`).  `nucleus dump
  --schema` writes `CREATE QUEUE q (…) WITH (…)`; `nc_catalog.queues`
  lists queues and their settings; `ncsql`'s `\d q` says "Queue".

- **In the drivers** (§M16.5 S7): `queue_of(name)` (`queueOf` in
  JavaScript, Java and Swift; the Rust client's `QueueHandle`) — `add`
  (its id), `take(limit, lease)`, `finish(task)`, `fail(task, error,
  retry_after)` and `process(work, limit, lease)`: tasks taken and each
  done exactly once — in a transaction the work on the same connection,
  then `FINISH`, then the commit; a task whose work fails is rolled back
  and failed with the error's text; a conflict (`40001`) runs its work
  again, until its finish says the lease ran out and another took it
  (`55000`): then it is left to that one.  C has `nc_queue_process` (a
  callback returning 0 to finish).  `examples/agents/` puts them to work
  (§M16.5 S7).

The planner reads a secondary B-tree index's range in its entries'
order — its columns, then the primary key's — so an `ORDER BY` they
satisfy needs no sort when the index's columns are never `NULL` (a
`NULL`'s key sorts first, `ORDER BY`'s last) and indexed by their own
value (`optimizer::key_order`); `TAKE`'s reads are such.

Tests: `slt/99_queues.slt` (taking by priority and delay, leases,
finishing in a transaction rolled back and committed, refusals, the
backoff doubling, `RETRY AFTER`, dead letters by failing and by an
expired last lease, a window full of them, a column added since,
settings, dropping, a secondary index's order with `NULL`s, an
expression, ties and no primary key; every storage path), `crates/sql/tests/queues.rs` (four workers competing
for 200 tasks of three priorities, some failing once: every task's
work committed exactly once; a lost lease's work refused at its finish
or commit; a crashed worker's task back after its lease, then a dead
letter, across a reopening; a take past 200 000 delayed and leased
tasks).

### 8.46 Protocol adapters (`adapters`, `modules/ndjson`, §M16.5 S6)

An external protocol reaches streams through a module — a front end
that maps its messages onto two acts of a session, in the public API
(`nucleus_sql::ext::adapters`):

- **Appending:** `append_json(session, stream, json)` appends a JSON
  object, or each object of an array, in one statement: fields by the
  stream's column names, converted to their types as `JSON_TABLE`
  converts (`ERROR ON ERROR`: a value that does not convert refuses the
  whole append), fields without a column passed over, columns without
  a field `NULL`; the user's privileges, the stream's constraints.
  Anything but an object or an array of objects: `22023`.
- **Reading from a number:** `Subscription::new(stream, after)`;
  `next(session, max, timeout)` gives the entries after the last it
  gave, as JSON objects (`seq`, `time` and the stream's columns), in
  `seq` order with no gap — waiting up to `timeout` for one when there
  is none, holding no transaction (in a transaction block: `25001`).
  The position is the caller's (a protocol's own sequence number, a
  resend request, a rewind); `CONSUME`'s groups keep one in the database
  instead.  Entries after the position that the retention trimmed are
  a gap: `22000`, naming them and where the stream now begins
  (`start`), the position unchanged — the caller goes on with
  `skip_to` if it accepts the gap.  Entries row policies hide are no
  gap: the stream's start is `stream_start(stream)` (SQL too: the first
  `seq` it keeps, the newest's next when it keeps none).
- **Requests:** `members(text)` reads a JSON object's members
  (`Member::{Null, Bool, Int, Text, Json}`); `trim_all(kv, now)` is
  the retention's trim, as the server's maintenance runs it.

The sample, `modules/ndjson` (`nucleus server --front-end ndjson
[addr]`, default `127.0.0.1:20038`), speaks newline-delimited JSON over
TCP, one object a line each way:

```text
→ {"login": "app", "password": "…"}
← {"ok": "login"}
→ {"append": "ticks", "entries": [{"symbol": "X", "price": 1.5}]}
← {"ok": "append", "appended": 1}
→ {"subscribe": "ticks", "after": 0}
← {"price": 1.5, "seq": 1, "symbol": "X", "time": "2026-11-28T10:00:00+00:00"}
← {"heartbeat": 1}
```

`login` first (the server's users, its login throttle, refused logins
audited; refused, the connection ends; the password as written, so on
a network the server's TLS — a client starting with a handshake gets
it); `append` with `entries` (an array) or `entry` (an object);
`subscribe` makes the connection the stream's entries after `after`,
with `{"heartbeat": seq}` after ten seconds with none, until the client
goes away; a gap is `{"error": {"code": "22000", "message": …,
"begins": n}}` and ends it.  Errors are `{"error": {"code", "message"}}`;
a refused `append` leaves the connection usable; a line is at most 16
MiB (`54000`).  A protocol such as FIX or ITCH is a module of the same
shape (D21).

Streams, queues and changefeeds under crashes (§M16.5 S7):
`crates/sql/tests/streams_crash.rs` crashes a workload of appends,
consume-write-commit batches, tasks finished, failed and abandoned, and
a changefeed, at its I/O operations on the simulation, and checks after
reopening that a stream's numbers are dense, consumed entries were
written exactly once, every task is in exactly one place and none was
lost, the changefeed is exactly its table's changes — then carries the
work to its end; `editions/nucleus/tests/streams_kill.rs` does the same
over the network against a server killed (`SIGKILL`) three times while
clients reconnect.

Tests: `modules/ndjson/tests/adapter.rs` (over a socket: appends typed
to the columns, a replay from a number and then entries live, gaps by
`max_entries` and by a retention that trimmed all, refusals that keep
the connection), `slt/97_streams.slt` (`stream_start`).

### 8.47 Live queries (`live`, §M16.6)

A session subscribes to a query and asks for what changed since:

```sql
SUBSCRIBE open_tasks AS SELECT id, title FROM tasks WHERE done = false;
CHANGES open_tasks WAIT 30000;   -- what the commits since changed
UNSUBSCRIBE open_tasks;          -- or UNSUBSCRIBE ALL
```

**What they answer.**

- Both statements answer rows of `(nc_ts, nc_diff, columns…)`.
  `nc_ts` is the commit the batch was read at. `nc_diff` is how many
  copies of the row came (+n) or went (−n). An update is a −1 and a +1 at
  the same `nc_ts`. This is Materialize's `SUBSCRIBE` form (`mz_timestamp`,
  `mz_diff`).
- `SUBSCRIBE` answers the first result, every row +1, in the query's
  order. The client keeps the result by applying each batch. Order is the
  client's to keep; `ORDER BY … LIMIT` still picks which rows are in.
- `CHANGES name` answers at once: a batch, or no rows.
- `CHANGES name WAIT ms` (a number or `$n`, at most an hour) waits for a
  commit that changes the result. While it waits it holds no transaction
  and no snapshot.
- Parameters are bound at `SUBSCRIBE`, and so is the identity it runs
  as: the session's role, its settings (`SET`) and its login's claims
  then. A later `SET ROLE` or `SET` does not change it.
- All three are refused in a transaction block (`25001`).

**How it works.**

- The subscription keeps:
  - the query and its parameters;
  - its result, as a multiset of rows;
  - the snapshot it was read at;
  - a watch of writes (§M16.6 S1) on the key ranges it read. These are
    each table its privilege checks looked at, whole, with the table's
    indexes; a partitioned table's partitions; and the catalog's
    definitions, which cover DDL, grants and policies.
- `CHANGES` re-runs the query at a new snapshot once the watch's mark is
  past the last run's snapshot. It answers the difference between the
  two multisets, the rows gone first, each part in the rows' key order.
- A run that changes nothing it answers is no batch: the wait goes on.
- Each run is made as that identity, with its privileges (as they are
  now: a `REVOKE` applies) and its row-level security, and with the
  subjects' keys the session has presented. Each run has a statement
  budget of its own; the wait is not counted.
- When the tables it reads change (a table dropped and made again under
  its name), the new ranges are watched from that run on.
- A run that fails ends the subscription with its error: a privilege
  revoked (`42501`), a table dropped (`42P01`). So does a run whose
  columns differ from the first's (`55000`, as `SELECT *` after
  `ADD COLUMN`).

**What is refused.**

- Functions whose answer changes without a commit (`0A000`): volatile
  ones (`random()`, `clock_timestamp()`, `nextval`) and the time ones
  (`now()`, `current_date`, `current_timestamp`, `localtime`,
  `localtimestamp`, `statement_timestamp`, `transaction_timestamp`),
  subqueries included.

**Limits.**

- 64 subscriptions per session (`54000`).
- 10 000 in the database, every session's together (`53400`).
- 100 000 rows per result (`54000`).

**Less work per commit** (§M16.6 S4).

- **Rows applied, not the query run.** This applies to a query over one
  table's rows, each output row of one table row. It may have filters,
  row-level security and a projection (a sort is dropped: a result is a
  multiset). It has no aggregate, `DISTINCT`, limit, window, join or
  subquery, and its table is a row table with a primary key, not
  partitioned. Such a subscription:
  - keeps its result by the rows' keys;
  - has its watch keep the keys each commit writes in the table's rows
    (`Kv::watch_writes_keyed`), before the commit is visible;
  - after a commit, reads those rows by key and runs the query's
    filters, policies and projection on them alone. Each key's output
    rows replace those it had.
- **When it runs whole instead.** A commit that is not known key by key
  makes the query run whole, as other queries do. Such a commit:
  - wrote the catalog (DDL, a grant, a policy) or another table the
    query reads;
  - wrote more than 4096 keys since the last run;
  - spilled, or loaded a fresh range or a stream.
- **Shared runs.** Subscriptions to a query that runs whole share its
  runs (Hasura's multiplexing). This needs the same query, parameters
  and identity, in the same database. After a commit the first
  subscription to look runs it; the others take its result, and its
  batch where they held the result it started from.
  - A session that presented subjects' keys shares nothing.
  - A query applying rows does not share: applying them costs each
    subscription less than copying a shared result would.
- **Metrics.** `nucleus_live_runs_total` counts whole runs,
  `nucleus_live_applied_total` runs that applied rows, and
  `nucleus_live_shared_total` results taken from another subscription's
  run.

Measured on a table of 10 000 rows (`id`, `g` = `id % 100`, an md5 text),
200 commits each, in the process: `CHANGES` after a commit, against the
same query run after a write.

| query | `CHANGES` after a commit | the query after a write |
|---|---:|---:|
| a point read (applied) | 0.007 ms | 0.008 ms |
| a 1% filter (applied) | 0.007 ms | 0.50 ms |
| all 10 000 rows (applied) | 0.006 ms | 2.1 ms |
| `GROUP BY g` (run whole) | 0.46 ms | 0.44 ms |

On 1 000 000 rows, a 1% filter costs 0.02 ms after a commit, against
12.6 ms to run it (7.2 ms through an index on its column).
Ten subscriptions to a query that runs whole (the same queries with
`LIMIT 100000`) take one run a commit: all ten `CHANGES` cost 0.57 ms,
against 5.0 ms each running its own, for the 1% filter, and 2.9 ms
against 29 ms for all 10 000 rows. Over the network, with 1 to 100
subscribers: `docs/benchmarks.md`, "Live queries".

**In the drivers** (§M16.6 S3). Every driver has `subscribe(sql, params)`.
Its subscription is named by the driver (`nc_live_…`) and keeps the
result on the client's side: the first result in the query's order, rows
that come appended, a row gone taken out by equality.

- `changes(timeout)` sends `CHANGES name WAIT $1`, applies the batch,
  and returns it as (diff, row) pairs.
- `close()` sends `UNSUBSCRIBE`.
- C answers the raw `(nc_ts, nc_diff, …)` results (`nc_subscribe`,
  `nc_changes`, `nc_unsubscribe`) for the caller to apply.

**Across a restart** (§M16.6 S5). A subscription lives in its session:
when the server stops or the connection is lost, it is gone, and the
client subscribes again and gets the whole result. Nothing a commit made
visible is lost to a subscriber that does so: the first result after it
is the query's at that commit, and each batch after it as before.

- `editions/nucleus/tests/live_kill.rs` checks this against `nucleus
  server` killed (`SIGKILL`) three times while three writers commit
  inserts, updates (a primary key's among them), deletes and upserts.
  Four subscribers keep a query each: one applying rows, two alike
  sharing their runs, a join run whole. After every batch the kept
  result is the query's `AS OF COMMIT` the batch's `nc_ts`, and at the
  end the query's now.
- `examples/live/` (Python and TypeScript): a dashboard of orders by
  status, and an agent told of each task given to it.
- The shell: `\live [<batches> [<ms>]] <query>` prints a query's result,
  then its changes as they come (§6.2).
- Latency from a commit to the delivered batch, and the cost of a commit
  with 1, 10 and 100 subscribers: `docs/benchmarks.md`, "Live queries".

### 8.48 Sync between devices and a server (`sync`, §M16.7)

A device's database (§11, *In the process*) keeps a server's rows and
writes them offline. Changes flow both ways when a connection exists
(D24). The device holds *shapes*. A shape is the rows one query selects
from one of the server's tables, read as the device's user, so the
user's privileges and row-level security decide what the device holds.

Sync is three statements, so every driver and transport carries it as
it is:

1. `SYNC REQUEST` on the device gives the request (§M16.7 Y4).
2. The driver runs `SYNC $1` on the server with that request.
3. `SYNC APPLY $1` on the device takes the answer.

**On the server** (§M16.7 Y1): `SYNC <request>` takes a `json` request
as a string or a parameter, and answers one row with one `json` value.
It runs as a statement of its own, outside a transaction block (`25001`
inside one).

```sql
SYNC '{"shapes": [{"name": "mine", "query": "SELECT id, title, done FROM todos WHERE list = 1",
                   "position": 1042}], "wait": 30000}';
-- {"position": 1077, "clock": 1764672000123456,
--  "shapes": [{"name": "mine", "table": "todos", "reset": false, "key": ["id"],
--              "columns": [{"name": "id", "type": "integer", "not_null": true}, …],
--              "changes": [[-1, {"id": 2, …}], [1, {"id": 1, "done": true, …}]]}]}
```

- **A shape** is `SELECT columns FROM t [WHERE …]`. It reads one table
  that has a primary key, and selects its columns unrenamed (or `*`),
  the key's among them. It has no `DISTINCT`, grouping, windows,
  ordering, limit or `WITH`, and calls no function whose answer changes
  without a commit. Anything else is `0A000`. The `WHERE` may hold any
  condition, subqueries included.
  - A request names each table in one shape at most.
  - It is not a stream, and has no subject columns: copies on devices
    would outlive `FORGET SUBJECT`.
  - Privileges are checked as a query's (`42501`).
- **Its changes.** All the request's shapes are read at one snapshot,
  the answer's `position` (a commit).
  - With a shape's `position` (the one the device holds), the shape is
    read again `AS OF COMMIT` that position (§M14.14) and the two are
    compared by primary key.
    - A row gone, or one the device must no longer hold, is `[-1,
      row]`.
    - A row there now that differs, or is new, is `[1, row]`.
    - So a row that leaves the shape by any cause leaves the device:
      a policy, a grant, the row's own write, or another table's that
      the `WHERE` reads.
  - The changes come gone first, then come, each in key order. Rows
    are `json` objects of the columns (`to_json`'s forms).
  - Without a position, or where the history no longer reaches it
    (§5.2: the server's `--history`), or where the table was made again
    or altered since, the shape comes whole: `reset` is true and every
    row is `[1, row]`.
  - `columns` gives each column's type as the catalog writes it, and
    whether it is `NOT NULL`. `key` gives the primary key's columns.
  - A position past the server's newest commit is `22023`.
- **Waiting.** With `wait` (ms, at most an hour) and nothing to send,
  the server waits for a commit that writes a shape's table, as
  `CHANGES … WAIT` does (§8.47), and answers once a shape changed or
  the time is up. No transaction is held while it waits.
- **The clock** is the server's hybrid logical clock, in microseconds
  since 1970 (Kulkarni et al.). It is never below the last given or a
  device's `clock` seen. Devices order their writes by it (§M16.7 Y3).
  A clock seen counts only up to 5 minutes past the server's wall clock
  (the skew Kerberos allows; Kulkarni et al.'s bound ε, CockroachDB's
  maximum offset), so one device's wrong clock cannot carry every later
  clock with it.
- The server keeps nothing per shape. Each request carries its
  positions, so the cost of a request is that of reading its shapes
  twice.
- **A device's writes** (§M16.7 Y2). A request with `device` (its id,
  1 to 200 bytes) carries `writes` in the order of their `seq`. Each
  write is `{"seq", "table", "op", "key", "after", "before", "clock"}`:
  an insert has `after`, an update both, a delete `before`, and the key
  is an object of the primary key's columns. Values are read by the
  column's type, as `CAST` reads their text. A write to a table that no
  shape of the request reads, writes out of order, or writes without a
  device are `22023`, and the whole request is refused.
  - The writes are applied as the session's user, in one transaction,
    each under a savepoint, with the table's constraints, privileges
    and policies. A refused write is taken back and the next goes on.
  - The rule for now is that the server wins. An insert goes in as it
    is, so an existing row refuses it (`23505`). An update or a delete
    applies only to the row as the device saw it: its key and every
    column of `before` equal (`IS NOT DISTINCT FROM`). Otherwise it is
    refused with `23N01`. A delete of a row already gone is applied.
  - **Exactly once.** The server keeps, per user and device, the last
    `seq` applied and the refusals since the device's `acked`, written
    in the writes' own transaction (keys `00 20`). A write sent again is
    not applied again, and its answer is the same. A serialization
    failure runs the request's writes again, up to 20 times.
  - **The answer's `results`**, one per write, in the same snapshot as
    the shapes' changes: `seq`, `table`, `key`, `outcome` (`applied`, or
    `refused` with `code` and `message`), and `row`. `row` is the row as
    the write's shape reads it now, or `null` when the device no longer
    holds it. With it the device sets the row to the server's, whatever
    came of its write, as Realm's compensating writes do.
  - With writes, the server does not wait.
- **The rules** (§M16.7 Y3): `ALTER TABLE t SET (sync_conflict = …)`
  chooses how a device's write that conflicts is resolved. `nucleus
  dump --schema` writes it back.
  - `server_wins` is the default, as above.
  - `last_writer_wins` decides by clock.
    - Each row keeps the clock of its last write, and the device that
      made it (`""` for the server), under the table's reserved index
      `u32::MAX − 8`, by the row's key.
    - Every write of the table sets it. A device's write sets its own
      `clock`. Any other write, a statement on the server, sets the
      server's clock, so a statement is later than whatever a device
      wrote before it reached the server.
    - A delete keeps its clock as a tombstone, so an older write does
      not bring the row back.
    - A device's write is applied when its `(clock, device)` is past the
      row's, in that order. A write whose clock is more than 5 minutes
      past the server's wall clock is refused (`22023`): it would win the
      row for as long. An insert or an update is applied as an
      upsert of `after`, a delete as a delete. Otherwise it is refused
      with `23N01`.
    - So the same writes reach the same row whatever order the devices
      reconnect in. A row written before the rule was set has no clock,
      and any device's write is later.
  - `merge:f` calls a function on a conflict. A write whose row is not
    as `before` holds it is a conflict, and the function `f(before,
    server, device)` decides.
    - `f` is a module's function (§8.12), taking three `json` values and
      answering `json`. An absent row is json's `null`, not SQL's `NULL`,
      so a strict function is still called.
    - An object is the row to write (an upsert), `null` deletes the row,
      and an error refuses the write with its SQLSTATE.
    - A write that does not conflict is applied as under `server_wins`.
  - The rule is checked when it is set: `22023` for another word, and
    `42883` for a function that is not there.

**On the device** (§M16.7 Y4). The device's statements, each run as a
statement of its own, outside a transaction block:

```sql
SYNC SHAPE mine AS SELECT id, title, done FROM todos WHERE list = 1;
SYNC REQUEST WAIT 30000;     -- one json value: the request for the server
SYNC APPLY $1;               -- the server's answer
SELECT * FROM todos;          -- local reads and writes, offline or not
SELECT * FROM nc_sync_refused; -- the writes the server refused
```

- **`SYNC SHAPE name AS query`** keeps a shape (keys `00 21`). Its form
  is checked as on the server, and each table is one shape's.
  - It marks the table of the same name, if it is here, as a shape's
    (`Table::synced`, record version 34). The first answer makes the
    table otherwise, from the server's columns, types and key.
  - Its first use gives the device an id: 16 random bytes, in hex.
  - It makes `nc_sync_refused`.
  - The same name with another query starts the shape again: it is sent
    whole and the rows it no longer selects leave.
- **`SYNC DROP SHAPE name`** forgets the shape and the writes of its
  table not yet sent. The table stays, and its writes are no longer
  captured.
- **The outbox.** Every write of a shape's table, by any statement, is
  captured in its own transaction through the changefeed's wrap (§8.44):
  - the table, `op`, key, `after` and `before` as `json`;
  - the device's clock: its wall clock, never below the last given or
    the server's last seen, plus one;
  - a number the commit gives (a stream's append, §8.43, under keys
    `00 23`, head `00 24`), so the writes go in commit order, with no
    gap and no conflict between writers.

  A rolled-back write is not there. `nc_catalog.sync_outbox` shows it:
  `seq`, `table_name`, `op`, `key`, `after`, `before`, `clock`.
- **`SYNC REQUEST [WAIT ms]`** answers one row with one `json` value:
  the device's id, its last acknowledged `seq`, its clock, its shapes
  with their positions, and the outbox's first 1,000 writes. `wait`
  goes only when there are none. Before any `SYNC SHAPE` it is `55000`.
- **`SYNC APPLY <answer>`** applies the server's answer in one
  serializable transaction, run again on a serialization failure. The
  answer's own writes are not captured.
  1. Each answered write leaves the outbox. A refused one goes into
     `nc_sync_refused` (`seq`, `table_name`, `op`, `key`, `after`,
     `code`, `message`), and the application reads and deletes it there.
  2. Each shape's changes are applied by key. A reset first deletes the
     rows the answer does not hold. A table whose columns changed on the
     server is made again, unless writes to it wait to be sent (`55000`).
  3. Each answered write's row is set to the server's (`null`: deleted).
  4. The shapes' positions and the device's state are stored.

  A row that a write still in the outbox changed is left as the device
  wrote it, both by the shapes' changes and by the rows. Its own
  answer brings the server's row later. So the application always reads
  its own writes, and every row ends as the server's (Firestore's
  latency compensation, Replicache's rebase of pending writes).
- `nc_catalog.sync_shapes` shows the shapes (`name`, `query`,
  `table_name`, `position`).
- A device may also be a server's table: these are statements of any
  database. They are not limited to the embedded editions.

**The server's history** decides how long a device may be away and still
get only the changes. A shape is compared with itself `AS OF` the
device's position, which the server keeps only as far as its `--history`
reaches (`history=` for a database in the process, §11). Past it, or with
none (the default), every round sends the shapes whole, and a round with
nothing to send cannot wait, since a whole shape is never quiet. A
server that devices sync with runs with a history that covers how long
they are usually offline, as a Postgres replication slot needs its
WAL kept. A device away for longer gets its shapes whole, and loses
nothing.

**The drivers** carry a round as the three statements. The device is a
connection like any other, usually to a database in the application's
process:

```python
device = nucleus.connect("file:app.db")               # a database in the process
server = nucleus.connect("nucleus://user:pw@host/db")
device.execute("SYNC SHAPE mine AS SELECT * FROM todos WHERE list = 1")
device.sync(server)                 # one round; device.sync(server, wait_ms=30000)
device.sync_settle(server)          # rounds until nothing is left to send
device.sync_pending()               # writes not yet answered
```

| Driver | One round | Until settled | Writes waiting |
|---|---|---|---|
| Rust (`nucleus_client::sync`) | `round(&mut device, &mut server, wait)` | `settle(…, rounds)` | `pending(&mut device)` |
| Python | `device.sync(server, wait_ms=None)` | `device.sync_settle(server)` | `device.sync_pending()` |
| JavaScript (Node, the browser) | `await device.sync(server, waitMs?)` | `device.syncSettle(server)` | `device.syncPending()` |
| Swift | `try device.sync(with: server, waitMs:)` | `device.syncSettle(with:)` | `device.syncPending()` |
| Java, Kotlin (Android) | `device.sync(server[, waitMs])` | `device.syncSettle(server, rounds)` | `device.syncPending()` |

The request and the answer pass between the connections as text, so no
value goes through a JavaScript number. A round that fails on the way
loses nothing: the device keeps its writes until an answer it applied
says what became of them, and the server applies a write sent twice only
once. So an application simply runs the round again: on a timer, when
the network comes back, or in a loop with `wait`.

Tests: `crates/sql/tests/sync.rs`:

- a shape sent whole, then its changes: rows changed, moved out and in,
  deleted, inserted;
- a position the history lost, a table altered, and a position from the
  future;
- the forms refused;
- a wait woken by a commit to its table and not by others;
- row-level security: rows given away and a policy changed.
- a device's writes: applied, refused by the rule, by a constraint and
  by a key, and the answers' rows; sent again with nothing applied
  twice; acknowledged; a second device of the same user;
- writes under privileges and a policy's `WITH CHECK`;
- four devices writing at once, each request sent twice: every insert
  applied once, and the shared row's value the number of its updates
  applied.
- the last writer by clock, arriving in either order: tombstones, a
  row never there, equal clocks, the server's own write, and the rule
  set back;
- a merge function (a test module adding to a counter): no conflict, a
  conflict merged, a delete that loses, and the function's refusal.

`crates/sql/tests/sync_device.rs`, the device against a server:

- a table made from the shape's columns, writes both ways, a row moved
  out on the server;
- a refused write undone and kept in `nc_sync_refused`;
- a lost answer asked again and a doubled answer, with nothing applied
  twice;
- a write made while an exchange is on its way, kept until its answer;
- a table the server altered, made again;
- shapes kept, started again, dropped and refused.

`crates/sql/tests/sync_converge.rs`, a model test on the simulation
(§M16.7 Y5): three devices write offline and exchange in any order, as
requests and answers are lost or doubled and the devices and the server
crash (now, or within their next operations). Each write also logs a
row of its device. When the network heals, every device holds its shapes
of the server's state, and the server holds every committed write once:
none lost, none made up, none applied twice. It runs under
`server_wins` and `last_writer_wins`, and with a history of three
commits, so that most rounds send their shapes whole. A device behind
the history gets its shape whole, keeping its own write. A device of a
user under row-level security holds only that user's rows. With
`NUCLEUS_SIM_CASES=500`, 1,500 runs pass.

The drivers' tests run a device in the process against a server:
`editions/embedded/tests/sync.rs` (Rust, a directory closed and opened
again with writes waiting, and a round that waits), and the Python,
JavaScript (Node and WebAssembly), Swift and Android suites.

### 8.49 Time series (`timeseries`, §M17)

Time series are tables — a time column, the series' keys, the values —
stored as §8.15 and §8.16 store any table (`column` storage for scans,
partitions by range of the time, old partitions moved to columns by a
storage policy, rows expired by §8.28); what this section adds are the
functions and forms that make their queries short.  The names are
TimescaleDB's, which developers — and the models writing their SQL —
know best.

**Buckets.**

- `time_bucket(width, ts [, origin | offset])` is the start of the
  bucket of `width` that `ts` falls in — the floor, before the origin
  too.
  - `width` is an interval: of days and time (counted in microseconds),
    or of months and years (calendar months); the two mixed are refused
    (`0A000`), a width not above zero too (`22023`).
  - Buckets are laid from `origin`: by default Monday 2000-01-03 (so
    weeks start on Mondays), 2000-01-01 for widths of months.  An
    interval as the third argument is an `offset` instead: the default
    origin moved by it.
  - For `timestamp`, `timestamptz` (in UTC) and `date` (a date's bucket
    is a date); `time_bucket(10, n [, offset])` buckets integers.
- `date_bin(stride, source, origin)` is PostgreSQL's: the same, without
  months (`0A000`), its origin given.

**The time aggregates.**  `first(value, time)` and `last(value, time)`
are the value of the row of the least and the greatest `time` in the
group — rows whose time is `NULL` left out, a `NULL` value a value.  They
combine across workers (the row with the earlier / later time wins), so
`SELECT host, last(usage, t) FROM cpu GROUP BY host` runs in parallel.

**Gap filling** (`gapfill`).  A query grouped by
`time_bucket_gapfill(width, ts [, start, finish])` gets a row for every
bucket of the range in which no row fell, in each group of its other
grouping columns:

```sql
SELECT host, time_bucket_gapfill('10 minutes', t) AS b,
       avg(v), locf(avg(v)), interpolate(avg(v))
FROM metrics
WHERE t >= now() - interval '1 hour' AND t < now()
GROUP BY host, b ORDER BY host, b;
```

- The range is `start` to `finish` when both are given; else the
  `WHERE`'s conditions on `ts` (top-level `AND`s, `>=` / `>` for the
  start, `<` / `<=` for the end, against a value that reads no column —
  a literal, a parameter, `now()`); without one, `22023`.  `finish` is
  excluded (with `<=`, its bucket is in).  A group's buckets outside the
  range are kept as they are.
- A filled row has the group's columns and its bucket; every aggregate
  is `NULL` in it (`count(*)` too — `coalesce` for a zero).
- `locf(x)` is `x`, and in a filled row the value of the group's
  previous row (filled or not; a `NULL` an own row has stays).
- `interpolate(x)` is `x`, and in a filled row the value on the line
  between the group's nearest rows before and after it with a value (by
  their buckets' times), `NULL` without both; integers rounded.  Of
  numbers only (`42883`).
- `x` may be any expression over the groups' columns and aggregates
  (`locf(max(v) * 2)`); not a call of `locf` or `interpolate`
  (`0A000`).  Outside such a query both are refused (`0A000`), and so is
  `time_bucket_gapfill` with grouping sets.

The binder puts a `GapFill` node above the grouping and `HAVING`, below
the windows (which see the filled rows) and the projection; its input is
sorted by the other grouping keys, then the bucket.  The grid of buckets
is made once (at most ten million a group, `54000`), each group's rows
merged with it; each `locf` / `interpolate` call is a column the node
appends.  `EXPLAIN` shows `GapFill: #bucket by width from start to
finish per #keys, locf(…)`.

**`ASOF JOIN`** (`asof`).  Each left row joined to the one right row
nearest in time among those its condition allows — DuckDB's form, kdb+'s
`aj`:

```sql
SELECT t.id, t.qty, q.price
FROM trades t ASOF [LEFT] JOIN quotes q
  ON t.sym = q.sym AND t.at >= q.at;     -- the latest quote at or before
```

- The condition is equalities between the sides (any number, none
  too) and one comparison of a left value with a right one, either way
  round: `l >= r` takes the right row of the greatest `r` at or before
  `l`, `l > r` strictly before, `l <= r` the least at or after, `l < r`
  strictly after.  Anything else is `0A000`.  `USING (k…, t)` is
  equalities on all but the last column and `>=` on it.
- An inner join drops a left row without a match; `ASOF LEFT [OUTER]
  JOIN` keeps it, padded with `NULL`s.  `NULL` keys and times match
  nothing.  Of several right rows at the same nearest time, one.
- The plan's `AsOf Join` node reads the right side once — its rows
  grouped by their keys (encoded as index keys are) and sorted by time —
  and streams the left: a left row costs a hash lookup and a binary
  search.  The optimizer moves a `WHERE` condition on the left's columns
  below the join and keeps one reading the right's above (it would
  change which right row is nearest); join reordering leaves the node
  as it is.

**Null treatment.**  `lag`, `lead`, `first_value`, `last_value` and
`nth_value` take `IGNORE NULLS` (or `RESPECT NULLS`, the default) between
the call and `OVER`: they then count only the rows whose value is not
`NULL`.  `last_value(x) IGNORE NULLS OVER (ORDER BY t)` is the last value
seen (a reading carried forward); `lag(x, k) IGNORE NULLS` the `k`-th
value before this row; `nth_value` the frame's `n`-th value.  The
indexes of the rows with a value are found once per partition, so a row
costs a binary search, not a walk of its frame.  On another window
function it is a syntax error (`42601`), and so is a null treatment
without `OVER`.

**`DISTINCT ON`** (PostgreSQL's).  `SELECT DISTINCT ON (k, …) … ORDER BY
k, …, t DESC` keeps each value of the keys' first row in the query's
order — a series' last reading:

```sql
SELECT DISTINCT ON (hostname) hostname, time, usage_user
FROM cpu ORDER BY hostname, time DESC;
```

The keys are bound as `ORDER BY`'s items are (output names, positions,
expressions over the input); `ORDER BY` must begin with all of them, in
any order (else `42P10`), and the keys it leaves out are sorted by after
it; without `ORDER BY`, by the keys, one row of each kind.  The plan is
the sort, a `row_number()` window over the keys and a filter keeping 1
(`EXPLAIN` shows them); `NULL` keys are one key, as for `DISTINCT`.

Partitions made as rows arrive and retention are §8.16's (`EVERY`,
`SET RETENTION`).

Tests: `crates/testkit/slt/100_time_series.slt` (both executors); the
module's unit tests check the buckets against a walk from the origin.

### 8.50 Materialized views and continuous aggregates (`matview`, §M17 TS5)

A materialized view is a table holding its query's rows, computed when
it is made and again at `REFRESH`; a continuous one is a `time_bucket`
aggregate of one table that its table's writes keep current.

```sql
CREATE MATERIALIZED VIEW hourly WITH (continuous) AS
  SELECT time_bucket(interval '1 hour', at) AS hour, device, avg(temp), count(*)
  FROM readings GROUP BY hour, device;
SELECT * FROM hourly WHERE hour >= now() - interval '1 day';  -- current
REFRESH MATERIALIZED VIEW hourly;                              -- the changed hours
```

- **Made:** `CREATE MATERIALIZED VIEW [IF NOT EXISTS] v [(columns)]
  [WITH (…)] AS query [WITH [NO] DATA]`, as `CREATE TABLE … AS` makes a
  table (`Table::materialized` keeps the query as written), owned by its
  maker; `WITH NO DATA` leaves it empty until refreshed.  Its rows are
  its query's: `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE` and `COPY` into
  it are refused (`42809`).  An index on it is a table's.  `DROP
  MATERIALIZED VIEW v [CASCADE]` (`DROP TABLE` drops one too);
  `nc_catalog.definitions` gives it after the tables it reads, and a
  replay computes it.
- **Refreshed:** `REFRESH MATERIALIZED VIEW [CONCURRENTLY] v` (its
  owner's) deletes its rows and writes the query's, in one transaction:
  readers see the old rows or the new, never none, so `CONCURRENTLY`
  changes nothing.
- **Continuous:** `WITH (continuous)` (also TimescaleDB's
  `timescaledb.continuous`) takes a query of one table or partitioned
  table — no join, `WITH`, `DISTINCT`, window, grouping sets, `ORDER BY`
  or `LIMIT` — whose select list has `time_bucket(width, column [,
  origin | offset])`, the width constant, that its `GROUP BY` has
  (written again, by name or by position); other `0A000`.  Its maker
  owns the table: the table's writes do the view's work.
  - The table and each of its partitions list the view
    (`Table::aggregates`: its id, the time column, the width).  Every
    write of a row — insert, update (the old row's bucket and the
    new's), delete, `TRUNCATE`, a `COPY` — notes the row's bucket in the
    view's log once a statement (`matview::wrap`, around the storage the
    writer uses, beside changefeeds' wrapping): an append under the
    view's prefix (`CHANGED_INDEX`), which conflicts with nothing, so
    writers of the same hour do not wait on one another.  A partition
    made later, attached or made as time goes on (§8.16) lists the views
    too.  Dropping partitions (retention) changes no bucket: the view
    keeps the hours whose rows are gone, as TimescaleDB's do.
  - `REFRESH` reads the log, deletes the view's rows of those buckets,
    writes the query's rows of them — the table read from the earliest
    on (`at >= first bucket`: its partitions pruned, its index used),
    the query's buckets filtered to those — and deletes the entries it
    read.  An entry a writer appends meanwhile is another key: the next
    refresh has it.  The whole bucket is computed again, so any
    aggregate is right (no partial states to combine).
  - The server's maintenance thread refreshes every continuous view
    with entries each round.
  - **Real time** (the default; `realtime = false` or
    `timescaledb.materialized_only = true` turns it off): a read of the
    view binds to its rows of the buckets not in the log `UNION ALL` the
    query's rows of those in it, in the reader's snapshot — the query's
    answer, however long since a refresh.  The log is read as the
    statement binds, so a plan that read a real-time view is not kept
    for the next run (`Planned::once`).  The reader needs `SELECT` on
    the view; the table is read as the view's owner reads it.
  - Dropping the table is refused while a view reads it (`2BP01`); with
    `CASCADE` the views go first.

Tests: `slt/100_time_series.slt` (refresh, refusals, real-time reads
after inserts, deletes and updates moving rows between buckets,
materialized only, the query forms refused, drops),
`crates/sql/tests/matview.rs` (four writers inserting, updating, moving
and deleting rows of a table partitioned by day while a reader checks,
in one snapshot, that the real-time view is its query and refreshes
both views — row, column and LSM storage, three seeds each; refreshed,
the materialized-only view is its query), `tests/definitions.rs`
(replayed).


### 8.51 Graph algorithms (`graph_algo`, `leiden`, §M17 GR1–GR4)

Algorithms over a property graph (§8 `CREATE PROPERTY GRAPH`), as `FROM`
items:

```sql
SELECT * FROM graph_pagerank(g [, damping => 0.85] [, iterations => 100]
                               [, tolerance => 1e-6] [, vertices => 'label']
                               [, edges => 'label']);
SELECT * FROM graph_components(g [, vertices => …] [, edges => …]);
SELECT * FROM graph_degrees(g [, vertices => …] [, edges => …]);
SELECT * FROM graph_shortest_paths(g, source => key [, target => key]
                                     [, weight => 'property'] …);
SELECT * FROM graph_communities(g [, resolution => 1.0] [, seed => 1] …);
SELECT * FROM graph_triangles(g …);
SELECT * FROM graph_betweenness(g [, samples => 0] [, seed => 1] …);
SELECT * FROM graph_similarity(g [, top => 10] …);
```

The graph is named bare or as a string; options are `name => value`
(`=>` is a token, as in PostgreSQL), the numbers fixed for the call
(parameters allowed).  `vertices` / `edges` keep the vertex and edge
tables of that label (read as a name: folded to lower case unless in
double quotes; none such is `42704`); an edge table counts only when its
both ends' vertex tables are kept.  Each row is a vertex: `element` (its
table's name in the graph), `id` (its key — typed when every vertex table
kept has one key column of one type, else text, the key's values joined
by `, `), then the algorithm's columns:

- `graph_pagerank` → `rank`: PageRank by power iteration, as NetworkX's
  `pagerank` defines it (a vertex without out-edges gives its rank to
  all; stopped when the ranks moved by less than `n · tolerance` in all,
  or after `iterations`); the ranks sum to 1.  A damping outside [0, 1] is
  `22023`.
- `graph_components` → `component`: weakly connected components
  (direction ignored) by Afforest, numbered from 0 in the order of each
  one's first vertex.
- `graph_degrees` → `in_degree`, `out_degree`.
- `graph_shortest_paths` → `distance`, `previous_element`, `previous`:
  the vertices reachable from `source` along out-edges (each a row; with
  `target`, that one), the distance and the vertex before it on a
  shortest path (`NULL` at the source; follow `previous` back for the
  path).  `source` / `target` are a key's value, converted to the key's
  type, found in the vertex tables of one key column; none such, no rows;
  `source` is required (`22023`).  Without `weight`, hops, by a
  direction-optimizing breadth-first search (a large frontier looks the
  other way: each unreached vertex asks its in-neighbours); with `weight
  => 'p'`, the least sum of the edges' property `p` (every edge table
  kept must have it, `42703`; an edge whose weight is `NULL` is left out;
  a negative one is `22023`) by Dijkstra's algorithm — or, on 65,536
  edges or more with every weight positive and several workers, by
  delta-stepping on the cores (§M17 GR6): the same distances and the same
  `previous` (of the in-neighbours a distance comes from, the nearest,
  then the least numbered — whom Dijkstra's settles first).  Both stop
  once the target is reached.
- `graph_communities` → `community`: Leiden (modularity with `resolution`
  γ, the graph read as undirected with parallel edges adding weight; each
  community found is connected), numbered from 0 in the order of each
  one's first vertex.  Seeded: the same graph and `seed` give the same
  communities.  A larger γ gives smaller communities.
- `graph_triangles` → `triangles`: the triangles each vertex is in, the
  graph read as undirected and simple (NetworkX's `triangles`).
- `graph_betweenness` → `betweenness`: Brandes' algorithm over the
  directed simple graph, unweighted, normalized by `1 / ((n − 1)(n − 2))`
  as NetworkX's `betweenness_centrality`; `samples => k` estimates it from
  `k` sources chosen at random (seeded), scaled by `n / k`.
- `graph_similarity` → `other_element`, `other`, `similarity`: for each
  vertex the `top` others sharing a neighbour with it, by the Jaccard
  similarity of their neighbourhoods (undirected, simple), most similar
  first — one row a pair.

How it runs: the binder reads each vertex table's key (and the columns
edges reference) and each edge table's ends as ordinary queries — the
reader's privileges (`42501`) and row security apply, a vertex the reader
cannot see is not in the graph — under a `Graph` plan node (`EXPLAIN`
shows it and its inputs).  The node numbers the vertices as they are
read, joins each edge's ends to them by their values — one integer
column hashed as itself, other keys encoded (an end matching no vertex,
or `NULL`, leaves the edge out; parallel edges each count) —, builds a CSR both ways — about 8 bytes an edge and 24 a vertex,
in memory for the call — and runs the algorithm, its rounds on the
statement's threads (`parallel_workers`) and under its deadline.  Nothing
is stored: each call reads the graph as of its snapshot.  Measured
(`bench/graphs.py`, docs/benchmarks.md "Graphs"): on an R-MAT graph of
955,025 edges a call's floor — reading the edges and building the CSR —
is about 59 ms; PageRank 68 ms, components 69, BFS 63, weighted shortest
paths 84, triangles 156, Leiden 310, every answer the definition's.

Tests: `crates/testkit/slt/101_graph_algorithms.slt` (values against the
definitions computed independently); the modules' unit tests — Afforest
against a union–find, paths against Floyd–Warshall, triangles,
similarity and betweenness against brute force on random graphs, Leiden
on cliques, planted groups (found exactly) and random graphs (each
community connected, the same for the same seed).

### 8.52 Wide-column as tables (§M17)

Bigtable's and Cassandra's row — a partition key, clustering columns
ordering the rows inside a partition, sparse columns, a write-heavy path
and a time to live — is a table here, not a model of its own (D32):

```sql
CREATE TABLE readings (
  sensor  text,         -- the partition key
  day     date,         -- with it: a partition a sensor's day
  at      timestamptz,  -- the clustering column
  attrs   json,         -- the sparse columns
  expires timestamptz,
  PRIMARY KEY (sensor, day, at)
) WITH (engine = lsm);  -- the LSM tree's write path (§4.6)
ALTER TABLE readings SET EXPIRY (expires);  -- the TTL (§8.28)

-- A partition's newest rows: one range of the key.
SELECT at, attrs->>'temp' AS temp
FROM readings
WHERE sensor = 's1' AND day = DATE '2026-12-11'
ORDER BY at DESC
LIMIT 10;
```

The primary key is the row's place in the ordered store, so a
partition's rows are adjacent and a range of it is a scan of the key.
The clustering order is taken from that scan: an `ORDER BY` of the key's
next columns after equalities on its prefix sorts nothing, and `DESC`
under a small `LIMIT` reads the partition backward (gh #44, §8 sorts).  A sparse column is a `JSON` member or a
nullable column (a `NULL` costs a bit, in rows and in columns); the LSM
engine takes writes as Cassandra's memtable and SSTables do; the expiry
deletes rows whose time has passed.  What wide-column stores do not
have comes with it: secondary indexes, joins, transactions across
partitions.  A CQL wire module would be compatibility (principle 11),
not taken unless asked.  Tests: `slt/102_wide_column.slt` (the example:
its answers, its plan a range of the key read backward).

## 9. Server (`nucleus-server`)

```
nucleus server <dir> [--listen <addr:port>] [--socket <path>] [--pg-compat [<addr:port>]]
                     [--mongo-compat [<addr:port>]] [--console [<addr:port>]] [--web [<addr:port>]]
                     [--front-end <name> [<addr:port>]]
                     [--metrics [<addr:port>]] [--otlp <endpoint>]
                     [--user <name>] [--password <pw>] [--no-auth] [--log-queries]
                     [--sync ordered|full] [--wal minimal|full] [--cache <size>]
                     [--index-cache <size>] [--secrets-key <file>]
                     [--subject-keys <file>] [--history <duration>]
                     [--root-key <file> | --root-key-env <var> |
                      --root-passphrase-env <var>] [--old-key-files remove|keep|manual]
                     [--encrypt-backups yes|no]
                     [--backup-key <file>] [--backup-to <repository>
                      --backup-every <duration> [--backup-full-every <n>]
                      [--backup-keep <n>] [--restore-test-every <duration>
                      [--restore-test-dir <dir>]]]
```

`--subject-keys` names the file of subjects' keys (§8.30; default
`<dir>.subject-keys`).  `--backup-key` the file of the key backups are
encrypted with (or `NUCLEUS_BACKUP_KEY_FILE`); `--backup-to` and
`--backup-every` back up on a schedule, every `--backup-full-every`-th
backup (default 7) a full one, the last `--backup-keep` full ones kept;
`--restore-test-every` restores the last backup and checks it, in
`--restore-test-dir` (default `<dir>.restore-test`) (§8.30).

`--metrics` serves Prometheus's `GET /metrics` and the health checks
`/health/live`, `/health/ready` (default `127.0.0.1:20037`), `--otlp`
pushes the metrics to an OpenTelemetry collector (§8.38).

**Stopping** (issue #17; `modules/signals`).  `SIGTERM` — what `docker
stop`, systemd, launchd and Kubernetes send —, `SIGINT` (Ctrl-C) and
`SIGHUP` stop the server as PostgreSQL's fast shutdown does: not ready
any more (`/health/ready` 503); every statement refused and the running
ones stopped where they look at their deadline (`57P01`,
`nucleus_sql::budget::stop_all`), so a transaction left open never
commits; the commits under way waited for (2 s at most); a checkpoint;
exit code 0 (`nucleus: stopped: checkpoint taken in … ms`).  The next
start replays nothing.  A second request ends the process at once (exit
code 130).  Without a checkpoint — `kill -9`, a crash, a failed one —
nothing committed is lost either (every acknowledged commit is in the
WAL); the next start replays it and says so (`nucleus: recovered: N
batch(es) of the WAL replayed in … s`, `Database::replayed`).  In the
container image `nucleus` is PID 1, which the kernel sends no signal
without a handler: before, `docker stop` waited its 10 s and killed it.
Measured: six sessions committing, one in a long join and one with an
open transaction — stopped in 0.15 s (the checkpoint 0.14 s), the
restart replaying nothing; after `kill -9` the same load replayed 39,726
batches.

`--history` keeps every snapshot of that long ago readable — `7d`,
`12h`, `90min`, `'30 minutes'` (the units of `statement_timeout`) — for
`AS OF TIMESTAMP` (§8.7): each commit records its time, and the vacuum
keeps old versions that long (`nucleus_kv::Options::history_time`).
None by default; `nc_catalog.history` shows how far back it reaches
(times since the server ran with it).

`--cache` sizes the page cache (default `128MB`; units as `work_mem`'s:
`kB`, `MB`, `GB`) — PostgreSQL's `shared_buffers`.  `--index-cache`
sizes the decoded index objects kept across transactions
(`object_cache`: HNSW graphs' parts, text segments) — an index past it
is decoded again each time it is read.  By default it is a quarter of
the memory the process may use (`real::physical_memory`; 1 GB where the
OS does not say) — PostgreSQL's advice for `shared_buffers`, DuckDB's
`memory_limit` sized by the machine too; a bound, not memory taken.  The
server's first line names it (`index cache 8192 MB`).  `--sync` sets how far commits and checkpoints sync (§3.2, D17):
`ordered` (the default) or `full`, which also flushes the drive's cache
(on macOS).  `--wal` (D16): `minimal` (the default) writes a new index's
entries without the WAL and checkpoints at its commit; `full` logs every
write.  Both front ends read and write through 64 KiB buffers.

The server speaks **the nucleus protocol** (§10, `nucleus_server::serve`)
on `--listen` (default `127.0.0.1:20035`), and with `--socket <path>` on
a Unix socket too (`nucleus_server::serve_local`, PLAN.md §M14.33 R2): a
client on the same machine skips loopback TCP — a round trip 4.4 µs
against 16.0 on macOS.  No TLS there and no client address; the login as
on TCP.  A socket file a stopped server left is replaced; one a server
answers on is refused.  A client reaches it by its path as the host —
`nucleus sql -h /tmp/nucleus.sock`, `nucleus_client::Config { host:
"/tmp/nucleus.sock".into(), .. }` — as `libpq` takes a directory.  **Who logs in is the
database's roles** (`roles.rs`, §M14.25): `CREATE ROLE` / `CREATE USER`
(a role with `LOGIN`) `[WITH] SUPERUSER | LOGIN | INHERIT | CREATEROLE |
CONNECTION LIMIT n | PASSWORD 'p' | VALID UNTIL 't' | IN ROLE r, …` (and
their `NO…` forms), `ALTER ROLE … options | RENAME TO`, `DROP ROLE [IF
EXISTS]` (refused while it owns a table, `2BP01`, or is the session's,
`55006`), `GRANT role TO role [WITH ADMIN OPTION]` (a cycle is
`0LP01`), `REVOKE [ADMIN OPTION FOR] role FROM role`, `SET ROLE r` /
`RESET ROLE`.  Passwords are kept as SCRAM-SHA-256 verifiers
(`nucleus-crypto`: SHA-256, HMAC, PBKDF2, 4096 iterations), never in
clear.  A password sent in clear (HTTP's `Basic`, `PLAIN`, PostgreSQL's
cleartext method) that matched a verifier is known again without the
key derivation — `ScramVerifier::matches` keeps the verifier's StoredKey
and `HMAC(ServerKey, password)`, never the password, for the last 256
matches; a changed password is another verifier, and the role's
`LOGIN` and `VALID UNTIL` are asked each time.  Over HTTP, where each
request logs in, the derivation was nearly all of a request's cost (5.3
ms of it).  An administrator (`SUPERUSER`) may do everything; `CREATEROLE`
manages roles other than administrators, and a role it makes is
administered by its maker; a role may change its own password; anyone
else gets `42501`.  `current_user` is the role a statement runs as,
`session_user` the one that logged in (`access::with_who`, as `now()`'s
time); a table's owner is its maker (`nc_catalog.tables.owner`, table
record version 7).

**Privileges** (`privileges.rs`): `GRANT privilege [(columns)], … | ALL
ON [TABLE] t, … | ALL TABLES IN SCHEMA public | SCHEMA s | FUNCTION f
[(args)] | TYPE t | DATABASE nucleus TO role | PUBLIC, … [WITH GRANT
OPTION]`, `REVOKE [GRANT OPTION FOR] … FROM …` (on a table also from its
columns), `ALTER DEFAULT PRIVILEGES [FOR ROLE r] [IN SCHEMA public] GRANT
| REVOKE … ON TABLES …`.  Each object has an ACL — written out on its
first `GRANT` or `REVOKE`, until then its kind's default: the owner has
everything; `PUBLIC` may `EXECUTE` functions, use types and schema
`public`, and `CONNECT` to the database; nothing else (so making a table
or a type needs `CREATE` on schema `public`, as in PostgreSQL 15).
Administrators and owners are never refused; privileges come through
inherited roles and `PUBLIC`.  A user's statement is bound with checks
(`Binder::checked`): reading a table needs `SELECT` on it or on some
column, and every column read — in the select list, `*`, `WHERE`, joins,
`RETURNING`, an `UPDATE`'s expressions — `SELECT` on it; `INSERT` on the
columns written, `UPDATE` on those set, `DELETE` on the table;
`EXECUTE` on each function and aggregate called (internal binding —
constraints, defaults, mappings — checks nothing).  DDL is checked before
it runs (`authorize_ddl`): changing, dropping or indexing a table, or
altering or dropping a type, is its owner's; a foreign key needs
`REFERENCES` on the columns it references; a column's registered or enum
type needs `USAGE`.  A login needs `CONNECT`.  Granting needs the
owner's rights or the grant option (else `42501` — where PostgreSQL
warns that nothing was granted).  A refusal is `42501` naming the
privilege and the object (`permission denied: SELECT on column salary of
table pay`), never a value; `EXPLAIN` is checked as the statement is.
Dropping a role is refused while it holds privileges.
`crates/testkit/slt/31_privileges.slt` was checked against PostgreSQL 18
in one session (as another role too).

**Row-level security** (`policies.rs`): `ALTER TABLE t ENABLE | DISABLE
ROW LEVEL SECURITY`, `… [NO] FORCE ROW LEVEL SECURITY`, `CREATE POLICY p
ON t [AS PERMISSIVE | RESTRICTIVE] [FOR ALL | SELECT | INSERT | UPDATE |
DELETE] [TO roles | PUBLIC] [USING (cond)] [WITH CHECK (cond)]`, `DROP
POLICY [IF EXISTS] p ON t` (the table owner's).  On a table with it, for
a role that is neither an administrator nor — unless forced — the owner,
a command touches only rows passing `(its permissive USING conditions,
OR-ed) AND (its restrictive ones)` — no permissive policy, no row — and
new rows (`INSERT`, `UPDATE`'s result) must pass the `WITH CHECK` ones (or
`USING` where none is given), else `42501` "new row violates row-level
security policy".  Conditions see the row and the session:
`current_user`, `current_setting('nucleus.tenant')` (`SET name = value`,
dotted names allowed, `RESET name | ALL`; `current_setting(name,
missing_ok)` is the core's).  The binder applies the policies wherever a
user's statement reads a table, as a barrier, `Plan::Secure` ("Row
Security" in `EXPLAIN`): the optimizer may narrow the scan by key ranges
from the policy and from the statement's bounds on a column by a value
free of the row (evaluated once, on no row), but no other predicate of the
statement is evaluated on a row before the policies have passed it —
`UPDATE` and `DELETE` likewise filter by the policy first — so an error,
a count, a join, a subquery or a side effect reveals nothing of a hidden
row (`crates/testkit/slt/32_row_security.slt`, the leak cases among
them, agrees with PostgreSQL 18 run in one session).

*Retrieval under it* (§M14.24 R3, `tests/permissioned_retrieval.rs`):
nearest vectors through HNSW, BM25 ranked by the text index, `@@`
counted, `rrf` and `convex` — on a table and on one partitioned by
tenant — give a role, for random queries, exactly the rows and order an
administrator gets with the policy written out as a filter; `recall()`
returns a subject's memories alone, and `REMEMBER` never merges into
another subject's or a hidden one.  BM25's statistics are a statistical
side channel: counted over rows a policy hides, a term's document
frequency and the average length move visible rows' scores.  On a table
partitioned by the tenant they are the readable partitions' alone: the
binder (`Binder::readable_parts`) gives the text index's `score()` a
`text[]` of the partitions, each behind its `partition::guard` under the
policies' condition (evaluated when the statement runs, so
`current_setting('app.tenant')` picks one), and `text_stats` sums those
— a tenant's scores are those of its rows in a table of their own,
whatever the other tenants hold.  On a table not partitioned by it, the
statistics still count hidden rows: partition by the tenant where
scores must not depend on other tenants' rows.

**Tokens** (`tokens.rs`): API keys for programs and AI agents.  `CREATE
TOKEN name [FOR role] [READ ONLY] [ON [TABLE] t, …] [VALID UNTIL 't']`
returns one row — `name`, `login` (`nct_` and 16 hex digits) and
`secret` (64 hex digits), shown this once; only the secret's
SCRAM-SHA-256 verifier is stored.  A client logs in with `login` as its
user and `secret` as its password, so every driver, `psql` and any
PostgreSQL client take a token as they are (and prove it by SCRAM like
any password).  The session acts as the token's role (`current_user`,
`session_user`) under the token's *ceiling* (`access::Ceiling`), which
narrows the role's privileges and holds through `SET ROLE`: `READ ONLY`
runs every transaction read only (a write is `25006`); `ON TABLE …`
admits no other table and no new one (`42501`).  Tokens may be made for
a role that cannot log in.  A role makes and drops its own tokens; a
member with the admin option, those of its role; an administrator, any
— an administrator's tokens only an administrator.  A token session
cannot make tokens or set passwords (`42501`), so no credential outlives
a revoked token.  `DROP TOKEN [IF EXISTS] name` revokes one; dropping
its role drops it, renaming follows; a dropped table leaves the tokens
scoped to it; after `VALID UNTIL` it does not log in (`28P01`, as any
refusal).  Role names starting `nct_` are reserved.  Row, time and cost
budgets come with §M14.25's protection step (T6); schema and branch
scopes when there are schemas and branches.

**Secrets** (`secrets.rs`, §M14.22 E2a; catalog `00 14 <name>`):
credentials the database uses on its own behalf (an embedding
provider's API key).  `CREATE SECRET [IF NOT EXISTS] name VALUE '…'`
seals the value with ChaCha20-Poly1305 (`nucleus_crypto::aead`, RFC
8439; ChaCha20 four blocks side by side, Poly1305 in 64-bit limbs)
under the *keyring's* key — a random nonce, the secret's name
authenticated beside it, the key's id (8 bytes of a hash of it) kept so
another key is refused by name, not by garbage; `… FROM ENV 'VAR'`
names an environment variable of the server's process, read when the
secret is used — only an administrator makes one.  `ALTER SECRET name
VALUE '…' | FROM ENV '…'` replaces it; `DROP SECRET [IF EXISTS] name`
drops it with its grants.  Making one needs `CREATE` on the database;
its maker owns it (changes and drops it; a role that owns one is not
dropped, a renamed one keeps it); `GRANT USAGE ON SECRET name TO role`
lets a role use it — name it in a model (E2b) — and see it in
`nc_catalog.secrets` (`name`, `owner`, `source` `value` or `env`, `env`,
`created`, `changed`; never a value).  The keyring (`secrets::Keyring`,
set for the process by `secrets::set_keyring`) is the key hierarchy's
data key `secrets` (below), so a copy of the directory or a backup holds
no secret in the clear.  Without a keyring a secret with a
value is refused (`55000`); a damaged record does not open (`22000`).
Values are `secrets::Revealed`, which prints as `***`; a statement that
names a secret or a password is kept in the audit log and the server's
query log with its strings as `'***'` (`statements::redacted`), and a
mistyped `CREATE SECRET k 'v'` is a syntax error that does not echo the
string.

**The key hierarchy** (§M14.30 K1; `nucleus_crypto::keys`,
`nucleus_sql::keys`, `nucleus_server::keyring`).  One root key wraps
the data keys — `secrets`, the backups' `backup` (§8.30, *Under the key
hierarchy*), and `subjects`, which seals the subject keys' table
(§8.30) — which are kept only wrapped, in the keyring
`<dir>.keyring` beside the data directory (text: `nucleus keyring 1`,
`root <id> <custody>`, a passphrase root's `salt <hex> <iterations>`,
`dek <purpose> <id> <wrapped> <made>`, and `prev …` for a data key
being replaced; mode 0600, each change a new file synced and renamed
over the old one).  A wrapped key is
deterministic authenticated encryption (RFC 3394's key wrap and SIV's
synthetic IV): the nonce an HMAC of the purpose and the key under a
key derived from the root, ChaCha20-Poly1305 under another, the
purpose as associated data — 61 bytes, opened only by its root and for
its purpose.  The root's custody is the owner's (`nucleus server`,
`nucleus sql <dir>`, `nucleus keys`): *database-managed* by default,
`<dir>.root-key` made at first use (mode 0600: it guards a copied
directory or a stolen backup, not a compromised host); *user-managed*
with `--root-key FILE` (64 hex digits; or `NUCLEUS_ROOT_KEY_FILE`),
`--root-key-env VAR`, or `--root-passphrase-env VAR` (PBKDF2-HMAC-SHA-256,
600,000 rounds, its salt in the keyring); or a KMS's key that never
leaves it, `--root-kms <scheme>:<key>` — a module's `KeyProvider`
registered for its scheme (`keyring::register_kms`, K3).  AWS KMS is
`modules/aws-kms` (`aws-kms:<key id, ARN or alias/…>`, configured by
the AWS SDKs' variables): at opening `DescribeKey` turns the name into
the key's ARN — the root's id, so an alias and its ARN are one root and
an alias moved to another key is refused — and refuses a key not
`Enabled`, not `ENCRYPT_DECRYPT` or not symmetric; each data key is
wrapped by `Encrypt` and unwrapped by `Decrypt` once at opening, under
the encryption context `{"nucleus-purpose": <purpose>}`, so KMS itself
refuses a wrapped key offered for another purpose.  A key disabled or
deleted in KMS leaves the database unopenable.  Vault's (or OpenBao's)
Transit engine is `modules/vault-transit`
(`vault-transit:[<mount>/]<key>`, `VAULT_ADDR`, `VAULT_TOKEN` or
`~/.vault-token`, `VAULT_NAMESPACE`, `VAULT_CACERT`): opening reads the
key and refuses one that is not an AEAD key or cannot both encrypt and
decrypt; a data key is encrypted with its purpose as associated data;
the root's id is `vault-transit:<mount>/<key>`.  A token whose policy
loses the key leaves the database unopenable.  (`nucleus-http` trusts
a private authority beside Mozilla's roots through `trust_pem`.)
Google Cloud KMS is `modules/gcp-kms`
(`gcp-kms:projects/<p>/locations/<l>/keyRings/<r>/cryptoKeys/<k>`):
opening reads the key and refuses one not for `ENCRYPT_DECRYPT` or
whose primary version is not enabled; a data key is encrypted with its
purpose as additional authenticated data; tokens come as Google's
client libraries find them (`GOOGLE_OAUTH_ACCESS_TOKEN`, a service
account's key — a JWT it signs RS256 with `ring` —, gcloud's refresh
token, the metadata server, which `nucleus-http` reaches over plain
HTTP as a link-local address).  Azure Key Vault is `modules/azure-kv`
(`azure-kv:<vault>/<key>` or the key's URL): an RSA key's `encrypt` and
`decrypt` (RSA-OAEP-256); having no associated data, the purpose is
encrypted with the data key and checked when it comes back (OAEP is
non-malleable), and the key's version is kept beside the ciphertext so
a rotated key still opens the keyring; tokens from a service
principal's secret, workload identity's federated token, a managed
identity's endpoint, or the instance metadata service.  A hardware
security module, or any PKCS#11 token, is `modules/pkcs11` (an RFC 7512
URI: `pkcs11:token=<label>;object=<label>?module-path=<library>&pin-source=<file>`,
or `NUCLEUS_PKCS11_MODULE` and `NUCLEUS_PKCS11_PIN`): opening finds the
one secret key so named and refuses one not AES-256 or not able to
both encrypt and decrypt; a data key is encrypted in the token with
AES-GCM, an IV from the token's generator and the purpose as
additional authenticated data; the root's id is
`pkcs11:token=<label>;object=<label>[;id=<id>]`, read from the token;
the library is loaded once a process (through `cryptoki`, so the
module has no `unsafe` of its own) and one session is kept, opened
again once when it goes stale.  A root that did not wrap the keyring is refused,
naming both ids.  An old key file (`<dir>.secrets-key`, or
`--secrets-key`'s) is taken in at start — its bytes become the data
key, so what it sealed still opens — and, by `--old-key-files`,
removed once the keyring holding it is on disk and read back (the
default), kept with a warning at every start (`keep`), or used as
before until `nucleus keys <dir> import` (`manual`).
`--encrypt-backups yes|no` encrypts backups unasked (default: yes with
a root given or a backup key in the keyring, no with the
database-managed root alone, which a lost disk takes with it).
`nc_catalog.keys` (an administrator's: `name`, `role` root, data or
previous, `id`, `custody`, `location`, `created`) and `nucleus keys
<dir> list` show the hierarchy — never a key.  A root the keyring names
and that is not there is an error, never replaced by a new one.

*Rotation* (K1e; the server stopped — `nucleus keys` takes the
database's lock).  `nucleus keys <dir> rotate-root` with the new root
(`--to-root-key FILE`, `--to-root-key-env VAR`,
`--to-root-passphrase-env VAR` — a new salt —, or `--to-managed-root`,
a new `<dir>.root-key`) and the present one's options wraps every data
key again under it: seconds whatever the data, nothing sealed is
touched.  A new database-managed root is written to `<dir>.root-key.next`
and renamed over the old file once the keyring names it; a crash
between is finished at the next start (a next file the keyring does not
name, from a crash before, is dropped).  The old database-managed
root's file is removed — or, when the keyring holds a backup key (the
backups made before carry it wrapped by the old root), kept as
`<dir>.root-key.retired-<old id>`; a user's old root is the user's,
needed as long as those backups.  `nucleus keys <dir> rotate secrets |
subjects` makes a new data key, keeps the old one as `prev` — what it
sealed opens with either meanwhile —, seals everything again (the
secrets' records in one transaction, `secrets::reseal`; the subject
keys' table rewritten) and then drops the old key; a rotation cut short
is finished at the next start (or by the command again).  `rotate
backup` makes a new backup key: the next backup is a full one, the
backups before carrying their own key wrapped by the root.

*The pages' AEAD* (K2a; `nucleus_crypto::siv`, for encryption at rest).
A page is written again under the same id and birth before its commit
(the buffer pool evicts it twice), and after a crash a commit's number
comes round again, so a nonce from (id, birth) would repeat — and with
ChaCha20-Poly1305 a repeated nonce gives away the XOR of two pages.  So
pages are sealed with a deterministic, misuse-resistant AEAD: RFC
8452's (AES-GCM-SIV's) structure with ChaCha20 — keys for the nonce
from ChaCha20's block function, Poly1305's polynomial under a secret
point over the associated data and the plaintext, that hash through a
ChaCha20 block as the 16-byte synthetic IV, which is both the tag and
the key stream's nonce.  The same inputs give the same bytes; different
ones never share a key stream but by a 128-bit collision.  Checked by
an implementation written apart (`crates/crypto/tests/siv_reference.py`)
and every bit of tag, data and associated data flipped; 11.9 µs an
8 KiB page (`docs/benchmarks.md`, *Sealing a page*).  `Key` overwrites its bytes with
zeros when dropped (a best effort without `unsafe`) and never prints.

*The CPU's AES* (§M14.30, the speed after K2; `nucleus_kernels::aes`).
Where the CPU has AES instructions — ARMv8's AES and PMULL, x86-64's
AES-NI and PCLMULQDQ, detected at run time — pages, log records and
scratch blocks are sealed by AES-256-GCM-SIV proper (RFC 8452): 1.7 µs
an 8 KiB page against ChaCha20-SIV's 12.  The instructions' copy keeps
blocks in vector registers, hashes POLYVAL eight blocks at a time (the
products with H^8 … H^1 summed unreduced and reduced once — the
reduction is linear — the powers computed three products deep) and
encrypts the counter blocks eight at a time, round by round; a
portable, constant-time copy (the S-box as the inverse in GF(2^8) by
multiplies, a masked carry-less multiply) is the reference it is
tested against and opens such a file on a CPU without the instructions
— correctly, at about 1 MB/s.  Checked against OpenSSL's AES-GCM-SIV
(`crates/kernels/tests/aes_gcm_siv_reference.py`), FIPS-197 and RFC
8452's vectors, both copies against each other at every length to a
page and past, the counter's wrap, and every bit flipped; the x86-64
copy runs under Rosetta on an Apple CPU, which emulates AES-NI and
PCLMULQDQ.  The kernels crate's one `unsafe` per architecture is the
call into the detected instructions, as for CRC-32C.  The cipher is
the file's: a new data file takes the one this CPU runs fast (code 2,
AES-256-GCM-SIV, or 1, ChaCha20-SIV, in its header), and a file opened
keeps its own — the pager adopts the header's cipher (`PageCipher::
for_code`) and the store seals its logs with it.  AES seals under a key
derived from the database key by HKDF-Expand (RFC 5869; the key is
already uniform, so it is the pseudorandom key), so no key serves two
algorithms: the key check value and the header tags stay ChaCha20-
SIV's under the database key, whichever cipher seals the pages.

*Encrypted data files* (K2b; `nucleus_storage::cipher`).  A store opened
with a page key (`StoreOptions::page_key`, `nucleus_kv::Options::
encryption_key`) is created encrypted, and an existing one opens only
under the key it was made with.  Every data page, free-list pages
included, is sealed on its way to the file and opened on its way back —
never while cached, so nothing above the pager changes.  On disk: the
16-byte SIV tag, then `parity << 63 | birth << 8 | page type` (8 bytes, in the clear,
authenticated), then the 8,168-byte payload encrypted; the page id is
the nonce's first 8 bytes and associated data, not stored — a page read
anywhere else does not open, as a plain page's stored id catches a
misdirected write.  The tag replaces the CRC.  The two header pages
stay readable without the key and say what is needed: format version 3
(older builds refuse the file), the cipher at payload offset 176, the
key's check value (the tag of a fixed empty message: the wrong key is
refused as such, `Error::Key`, not as damage) and a tag over the
header's bytes, so a header changed with its CRC made right again is
passed over like a torn copy.  A file in the clear opened with a key is
refused (encrypting one comes with `nucleus keys <dir> encrypt`, K2e).
The WAL's records (K2c), the main branch's and every other's, are
sealed the same way under the same key: a 28-byte header — the length,
the SIV tag in place of the CRC, the LSN — and the payload encrypted,
the LSN as nonce and, with the length, associated data; a torn tail
written again at the same LSNs is what the SIV allows.  A log in the
clear opened as encrypted is refused (`Error::Key`), not cut off as a
torn tail.  Everything else of a database — column segments, text,
sparse and HNSW indexes, the embedding queue, a transaction's spilled
writes — lives in its key-value store, so in those pages and records.
A table of the LSM engine lives in its runs, files of their own: the
engines' files go through a file system that seals them
(`nucleus_storage::sealed`, §M14.28 L4e) — a 32-byte header (magic,
the key's generation, the cipher, a random file nonce, the chunk size),
then 1 KiB chunks each sealed under the database key by the pages'
cipher, its tag first: one nonce for the file's chunks (its random nonce
and `0xFFFF_FFFF`, the message keys derived from it once a file —
`aes::Derived`, `siv::Derived`), the header, the chunk's index and
whether it is the last chunk the associated data (the STREAM
construction), so a file cut short at a chunk's end, a chunk moved or a
header changed does not open.  A first-version file (`ncseal\0\x01`,
4 KiB chunks, the file's nonce and the chunk's index each chunk's
nonce) is read as it was written.  A file
is written once, in order (its last chunk sealed again as it grows),
and read anywhere — a read opens the chunks it spans, read at once.
Not caught: a whole file put in place of another of the same database.
`nucleus keys <dir> encrypt` seals the engines' files beside themselves
(`.sealing`) before the data file, and puts them in place after it; an
open finishes either way.
What is not is scratch space (K2d): a sort's runs and a hash join's
partitions past `work_mem`, in `<dir>/scratch`.  An encrypted database
seals its scratch files too (`nucleus_kv`'s `SealedScratch`), each under
a key of its own made at random with the file (the OS's generator) and
never written anywhere — after a crash such a file is unreadable, and
opening removes it.  Its bytes are kept in 4 KiB blocks, each sealed by
the cipher this CPU runs fast (`nucleus_storage::cipher::Aead`) — the
tag, then the block encrypted, its number as nonce and associated data
— so a block moved or changed does not open.  The last block, while
not full, stays in memory in the clear and goes to the file sealed
once it is: appending, what sorts and partitions do, seals each block
once and never reads one back; a write over blocks in the file opens,
changes and seals them again; a read opens the blocks it covers, read
in one read of the file, into the caller's buffer.  Larger blocks were
measured and not taken: a run is read in 64 KiB pieces from record
boundaries, so a larger block opens more bytes than it serves (16 and
64 KiB: the spilled sort no faster within the noise).

*The edition* (K2e).  A database is encrypted under the keyring's data
key `data`: every command that opens a local directory (`server`, `sql`,
`kv`, `branch`, `init`, `restore`, `keys`) goes through
`keys::open_database`, which reads the key from the keyring before the
database opens (`Keyring::before_open`: new keys' bytes and the time
from the platform, not the database) and opens with it when the keyring
has one.  A new database is made encrypted — a new data key `data`
first — when `--encrypt-data yes`, or by default when the root is given
explicitly (`--root-key …`, as backups); with the database-managed root
the default is in the clear (a key beside the data guards against a
copied directory without its key file, not a stolen disk).  `nucleus
keys <dir> encrypt`, the server stopped, encrypts a database in the
clear in place: the data key made and in the keyring first, then
`Store::encrypt` — the store opened in the clear and recovered,
scrubbed (every tree checkpointed, the logs moved on and what they
dropped zeroed, free pages zeroed), each branch's log checked to hold
nothing past its checkpoint, then under its lock every page sealed into
`data.encrypting`, renamed over `data`, and the logs' segments and
spares removed (each starts again, sealed, at its checkpoint).  A crash
leaves it in the clear or encrypted; a keyring with `data` and a file in
the clear is an encryption cut short, finished at the next open.  The
file in the clear is replaced, not overwritten: its old blocks are the
file system's — encrypt a database when it is made for none to exist.
The search for erased bytes (§8.30, `scan::find_with`) opens what it
reads in an encrypted database: every data page that opens, free ones
too, decoded as in the clear, and every WAL record from each segment's
and spare's first on; scratch files, under keys gone with their
queries, are left out.  Measured: `docs/benchmarks.md`, *Sealing a
page*.

*A new data key* (K3f).  `ROTATE KEY data` (the server running) or
`nucleus keys <dir> rotate data` (stopped) replaces the key the files
are sealed under.  The keyring makes the new key and keeps the old as
`prev data`; the store takes the new one at once (`Store::rekey`): the
file's key gets the next *generation* (header offset 180, 0 for a file
never given a new key), every page and log record written from then on
is sealed under it, and a page says which of the two keys sealed it by
the top bit of its clear `packed` field — the generation's parity,
authenticated with the rest — so a read needs no trial.  The header
names the previous key's check value and the range still to look at
(offsets 216–247, inside the header's tag past generation 0; a file
never rotated is tagged exactly as before).  Then the pages the old key
sealed are sealed again *in place* (`Pager::reseal_step`) — the one
exception to the pager's rule that a durable page is never written,
safe because the contents stay the same: no state changes, only the
key.  What a torn write could do is undone by a journal, InnoDB's
doublewrite buffer for this one use: each batch's old bytes go to
`data.reseal` (its entry synced when made) and are synced before the
pages are overwritten; opening puts back from it every page that opens
under neither key.  A batch takes only pages durable and in use (not
free, not freed since the last commit, not a commit in flight's), and
a commit making pages free waits for a batch, so no page is reused
under it; a read meeting a page mid-write (opening under neither key)
waits for the batch and reads again.  Batches start once the new key's
first commit is durable — every page written under the old key until
then is in it — and cover the pages the file had when the key was
made; the header keeps how far they got from one commit to the next.
Done, the engines' files the old key sealed are sealed again (a copy
renamed over each; no compaction or checkpoint meanwhile, a run open
keeping the key it opened with), every branch's log moves to a new
segment (its directory entry synced) and a checkpoint writes a header
naming no previous key, so
the log starts where no record is under the old key; the pager lets the
old key go, and only then does the keyring drop `prev data`
(`nucleus_server::reseal`, after a rotation it saw running — never
between a `ROTATE KEY`'s keyring and its store).  Midway the database
opens only with both keys (`Options::previous_encryption_key`, the
edition's `open_database` from the keyring); a file still under the old
key opened with both is given the new one as it opens (a crash between
the keyring and the store); one done before the keyring dropped the old
key has it dropped then.  The maintenance thread seals again at full
speed while the database is idle, else paced as a forced vacuum.
Pages shared by branches are sealed once — the file's, not each
tree's — which is why it is done in place rather than by copying every
tree.  The erased-bytes search reads pages under either key.  Tests: a
crash at every I/O point of it, dropped or torn
(`crates/storage/tests/rekey.rs`), the server's step with writes
between batches (`crates/server/tests/rotate_data_key.rs`), the CLI's
`the_data_key_rotated`.  Measured: `docs/benchmarks.md`, *Sealing a
page*.

**Access rules** (`rules.rs`): `CREATE ACCESS RULE name [FOR role, … |
FOR ALL] [FROM 'cidr', …] [VIA ncp | pg, …] [AUTH password | token |
certificate | oidc | ldap | trust, …] [WITH TLS | WITHOUT TLS] {ALLOW
[READ ONLY] [AS ROLE r] | REJECT} [BEFORE rule | AFTER rule]`, `DROP
ACCESS RULE [IF EXISTS] name` (an administrator's).  After a client
authenticates, the rules are tried in order and the first whose
conditions all hold decides — its role (the user or a role it is a member
of), the client's address, the front end, the method it authenticated by,
TLS: `REJECT`, or no rule matching, refuses the login (`28000`, naming the
rule or saying none admits it); `ALLOW` admits it under the rule's
ceiling, `READ ONLY` (every transaction read only, `25006`) and `AS ROLE
r` (every privilege must be `r`'s too — a ceiling, never more).  With no
rules every login is admitted; a local session (`ncsql <dir>`, an
embedded database) is under none, the way back in after a lockout.
Dropping a role takes it out of the rules (a rule left for no role, or
whose ceiling role went, is dropped).  **Conditional memberships:**
`GRANT role TO member [WITH ADMIN OPTION] WHEN (condition)` — a boolean
over the connection, `source` (`inet`, the client's address), `auth`,
`front_end`, `tls` (`source <<= '10.2.0.0/16' AND auth = 'certificate'`),
checked when made (`42703`, `42804`) — holds only in a session whose
connection meets it, decided at login: inherited privileges, `SET ROLE`
and access rules' `FOR` see it only then; granted again without `WHEN`, it
holds always.  **The connection** is the session's, read only (`55P02` on
`SET`): `current_setting('nucleus.client_addr')`, `nucleus.front_end` (`ncp`,
`graphql`, …),
`nucleus.auth_method`, `nucleus.tls` (`on` / `off`),
`nucleus.access_rule` — so a row-level security policy can use it too —
and `nc_catalog.sessions` lists the sessions; `ncsql`'s `\conninfo` shows
them.  Behind a load balancer, `--trusted-proxy <cidr>` (repeatable,
`Config::trusted_proxies`) takes the client's address from the PROXY
protocol header (HAProxy's, version 1 or 2) of a proxy in it — which must
send one; nobody else's is read (`transport::client_address`).  An
address alone is weak identity (shared networks, NAT, a spoofing
neighbour): for more than read access a rule should require TLS or a
certificate too.

**Protection.**  *The database's settings*: `ALTER DATABASE nucleus SET
name = value | RESET name` (an administrator's; `dbsettings.rs`, catalog
`00 11`, `nc_catalog.database_settings`) — `password_min_length`
(default 1), `password_lifetime` (an interval, default `infinity`),
`statement_timeout` (default `0`, none), `login_lock_failures` (10),
`login_lock_time` (`15 minutes`), `work_mem` (`64MB`, §8.5), `batch_size`
(`1024`, 0 – 65536, §8.5), `parallel_workers` (`0`, automatic; up to 256,
§8.5), `model_urls` (empty; URL prefixes a model not an
administrator's may call, §8.23); a duration
is milliseconds, `5s`, `100ms`, `2min`, `1h`, `1d` or an interval; a
memory size kB, or with `B`, `kB`, `MB`, `GB`, `TB` (at least 64 kB).  *Passwords*: at least
`password_min_length` characters and not the role's name (`22023`; a
verifier given as such, from a dump, is not checked); one set without
`VALID UNTIL` expires after `password_lifetime`.  *Failed logins*
(`nucleus_server::throttle`): from the third in a row, by user name or by
client address, an answer waits a quarter second, doubling up to four;
after `login_lock_failures` the role is locked for `login_lock_time` —
even its password is refused (`28000`); a success clears the count;
unknown names count alike; the counts are the server's memory.  A
login the server cannot check — the roles unread, a cluster's ranges out
of reach — fails with that error (`58030` on a cluster), on every front
end: not a wrong password, not counted, not audited as refused.
*Connection limits*: a role's `CONNECTION LIMIT` (administrators aside)
and the server's `--max-connections` (`Config::max_connections`) — past
either, `53300`.  *Statement budgets* (`budget.rs`): `SET
statement_timeout = …` (or the database's) ends a statement that runs
longer (`57014`), checked as rows are read or made — scans, table
functions, recursive rounds, an index build's rows (on its workers too;
a cancelled `CREATE INDEX` leaves no index), a JSON path's items (every 4,096 — a
path's items can grow exponentially with its length) — and as work is
done that reads no rows (`budget::charge_work`, every 4,096 steps): a
nested loop's pairs (counted per left row, or per right row of a block),
a sliding window's frames (a 3,000 × 200,000 nested loop over a column
table ran 100 s under a 100 ms timeout before, its left side read in
three batches; now any statement tried stops within 0.1–0.2 s); a token's `ROWS n` (the most rows a
statement returns), `SCAN n` (the most it reads) — `54000` — `TIMEOUT
'…'` and `RATE n PER MINUTE` (statements, `53400`): `CREATE TOKEN … ROWS
1000 SCAN 100000 TIMEOUT '5s' RATE 60 PER MINUTE`.  *An insecure start*:
`nucleus server` refuses to listen beyond loopback without
authentication, or with the default password while the database is
unclaimed, unless `--insecure`.

**The audit log** (`audit.rs`; catalog `00 12 <seq>`, its head `00
13`): every login — admitted, with the rule, or refused, with why (a
wrong password, a token not accepted, a rule, a limit; over HTTP a
connection's requests with the same proof are one login, §9) — and every
statement that changes the catalog (`ddl`: tables, types, indexes, roles,
grants, policies, tokens, rules, settings), always; statements as the
database's settings ask (`audit_statements = all`, `audit_roles = 'a,b'`
— those roles' and their members', `audit_tables = 't,u'` — those that
touch these tables, by the privilege checks' lookups).  A record holds
when, who (session and current user), the connection (address, front end,
method, TLS, rule), what (the statement's text) and whether it went
through (the SQLSTATE if not); a statement naming a secret or a
password with its strings as `'***'`.  It is written in the transaction of what
it records — a statement rolled back leaves none, a committed one always
has one — and a refusal, a read or a login in one of its own.  Each
record's hash is SHA-256 over its fields and the previous record's hash;
a record of version 2 (eight `ff` bytes, then its fields' length) hashes
its detail's SHA-256 in the detail's place and keeps the detail apart,
so an erasure can blank it (§8.29: the detail NULL, `erasure` its
number — or −1, blanked by a restore whose subject's key was
destroyed, §8.30) and the chain still holds; version 1 records (the fields, then
the hash) read as written.
`nc_catalog.audit_chain` walks the chain: a changed record, a gap, or
records cut off the end (the head names more) show, with where — and a
version 2 detail that is neither its digest's nor blanked.  A local
session's DDL is recorded too.  Records are not pruned yet; a stream of
them comes with §M16.5.

**Bootstrap.**  A database whose catalog has no administrator that can
log in with a password is *unclaimed*: the server's `--user` /
`--password` (default `nucleus` / `nucleus`) log in as an administrator,
so a fresh server and client work together unconfigured;
`NUCLEUS_PASSWORD` in the server's environment is `--password`'s
default (a container's settings).  When listening, the server says how
to connect (`connect: nucleus sql -h … or psql -h … -p … -U …`).  `nucleus init
<dir> [--user <name>]` claims it — creates the first administrator, the
password from `NUCLEUS_PASSWORD` or standard input (none given: 20
letters and digits from the system's randomness, shown once), then says
how to start the server and connect — or one is made with
`CREATE USER … SUPERUSER PASSWORD …`; from then on only the catalog's
roles log in (a wrong user or password, a role without `LOGIN` or an
expired password: `28P01`, not told apart).  `--no-auth` accepts any
user that is a role (any name while unclaimed).
Passwords are proved by SCRAM-SHA-256 and never sent (`ncp` version 4,
and the PostgreSQL front end; older `ncp` clients still send theirs in
clear).  **TLS** (the `tls` module, `modules/tls`, over rustls):
`--tls-cert <pem> --tls-key <pem>` offers it on every front end to
clients that ask — `ncp` clients by starting a TLS handshake (§10),
PostgreSQL clients by `SSLRequest` (`sslmode=require`, `verify-full`);
clients that do not ask still connect in plain text until access rules
can require it (§M14.25 T5).  TLS 1.2 and 1.3.  **Client certificates**
(mutual TLS): `--tls-client-ca <pem>` asks clients for a certificate of
that CA — not required, but one that is sent must verify, or the
handshake fails; a verified certificate whose subject common name is the
user logging in stands in for the password, for a role with `LOGIN`
(while unclaimed, the configured user) and never for a token
(`Authenticator::accepts_certificate`, `certificate_login`); a
certificate naming someone else changes nothing — the password is asked
as before.  **OpenID Connect** (the `oidc` module, `modules/oidc`):
`--oidc-issuer <url> --oidc-audience <name> [--oidc-jwks <file>]
[--oidc-user-claim <claim>] [--oidc-role-claim <claim>]` takes identity
tokens (JWTs) of that issuer through OAUTHBEARER (§10) as well as
passwords: the signature is checked against the issuer's keys (the file's,
or found by OpenID Connect Discovery over HTTPS and fetched again for an
unknown key, at most once a minute) — RS256/384/512, PS256/384/512,
ES256, ES384, EdDSA, never `none` — with `iss`, `aud`, `exp` and `nbf` (a
minute of leeway).  The user claim (`sub` by default) must name a role
that exists and may log in, whether the database is claimed or not
(`28000` otherwise, as for any refused token); the role claim's roles are
granted for the session (`access::Who::session_roles`: those that exist
and are not administrators, while the session acts as itself, and `SET
ROLE` to them); every claim is `current_setting('nucleus.claims.<name>')`
(names in lower case; an array's items joined by commas), which `SET`
cannot change (`55P02`) — so a policy can use a tenant claim
(`Session::login_as`, `access::Identity`, `nucleus_server::Bearer`).
**LDAP** (the `ldap` module, `modules/ldap`): `--ldap-url <url>
(--ldap-bind-dn <template with {user}> | --ldap-search-base <dn>
[--ldap-search-attribute <attr>] [--ldap-search-dn <dn>
--ldap-search-password <pw>]) [--ldap-starttls] [--ldap-ca <pem>]` — a
role that may log in and has no password of its own has it checked by the
directory (a simple bind as the template's DN, the name escaped, or as the
one entry a search finds; an empty password is never sent).  The server
must then receive the password, so it asks for it only over TLS: `PLAIN`
on `ncp` (§10), the cleartext method on pg-compat; without TLS such a login
is refused (`28000`) before a password is sent, and an `ncp` client before
version 4, which sends it in Hello, is refused too.  Roles with a password
keep SCRAM (`nucleus_server::Directory`, `directory_user`).  One thread per connection.  `--log-queries`
(`Config::log_queries`) prints every statement a client sends, and every
error, to stderr — to see what a tool asks for.

**Front ends and authentication are registered** (principle 12): a
front end is a `FrontEnd` (`name`, `default_addr`, `handle(stream, kv,
config, id)`) — the built-in `Ncp` in `FrontEnds::builtin()`, `Pg` from
the pg-compat module, `Mongo` from the mongo-compat module and `Ndjson`
from the ndjson module (§8.46), which the `nucleus` edition adds;
`serve_front_end(front, listener, kv, config)` runs any.  The server
starts `ncp` and each `--front-end <name>` (`--pg-compat` is `--front-end
pg`, `--mongo-compat` `--front-end mongo`).  `Config { auth, registry, log_queries, tls }` (`tls`: a
`transport::Tls`, `Config::with_tls`; the front end negotiates it and
reads and writes through the stream it returns; `TlsInfo` says what was
agreed, and `client_name` who a verified client certificate names): `auth` is an `Authenticator`
(`describe`, `wants_password`, `accepts(kv, user, password)`) —
`Password` (the catalog's roles, or while unclaimed one user;
`Config::password`, the default `nucleus` / `nucleus`) or `Trust`
(`Config::trust`, `--no-auth`); after it accepts, a front end logs the
session in (`Session::login`).  For SCRAM it gives a user's verifier
(`verifier(kv, user)`: the catalog role's, with `LOGIN` and `VALID UNTIL`
checked, or while unclaimed one derived from the configured password),
and `fake_salt` / `scram_nonce` for the exchange; `ncp` version 4 uses it
(§10).  Further methods (tokens, certificates, OIDC, LDAP) are §M14.25's
later steps.  `Config::registry` is what sessions have (the
built-ins by default; a custom build adds its modules —
`Config::with_registry`); pg-compat's front end adds its module on top.

**The nucleus protocol over WebSocket** (`modules/web`, §M16.6b W1):
`--web` (`--front-end web`, default `127.0.0.1:20039`) answers `GET
/ncp` with `Upgrade: websocket` (RFC 6455; the subprotocol `ncp` named
when offered) and carries `ncp`'s bytes in binary messages both ways,
into the server TCP clients reach (`handle_native_carried`, with the
client's address and the TLS it came over): the same Hello, SCRAM login
(without channel binding — a page cannot see the certificate), tokens,
roles, budgets and live queries.  For browsers and the serverless and
edge runtimes without TCP; the JavaScript driver connects to
`ws://user:pw@host:20039/ncp` and `wss://` (§11).  No origin is checked:
the login is inside the protocol, never a cookie.  `/ncp` without the
upgrade is `426`, other paths `404`.  The HTTP request reader and the
WebSocket frames are `nucleus-http-serve`'s (`modules/http-serve`),
shared with the console.  Measured beside TCP on one machine: a point
query 29 µs either way, 100,000 rows 18.6 ms against 18.2 ms.

**The nucleus protocol over HTTP, a request at a time** (`modules/web`,
§M16.6b W2), for where even a WebSocket cannot stay open (a serverless
function, an edge worker): `POST /ncp?version=<v>&database=<db>`, its
body (`Content-Type: application/vnd.nucleus.ncp`) the messages a client
sends after logging in, the reply (`200`, the same type, `Nucleus-Protocol:
<v>` the version spoken) the server's answers — no Welcome first.  The
request runs in a session of its own that ends with it
(`Exchange::logged_in`, sans-IO as the WebAssembly edition's): COPY data
goes with its COPY, results come whole, a transaction left open is rolled
back.  `Authorization` names the caller in each request: `Basic` (a
password — taken only over TLS or from this machine, since it crosses the
wire; a directory's only over TLS, as `PLAIN`), `Bearer` (a token, when
the server has an issuer; `?user=` names whom the throttle counts) or
none (a server that trusts, or a client certificate's login).  A refused
login is `401` with `WWW-Authenticate` and `<SQLSTATE>: <message>` as
text — throttled and audited as over TCP; a connection's requests with
the same proof are one login in the audit log (admitted, it is recorded
once per connection; refused, every time), as a TCP connection's.
`OPTIONS /ncp` answers a page's preflight: any origin may call
(`Access-Control-Allow-Origin: *`, never with credentials — the caller
is named in the request, not by a cookie), and since a `POST` must say
`ncp`'s media type, a form of another site cannot post to it with a
password the browser remembers (`415`).  Connections are kept alive
between requests (idle for 30 s at most).  Measured on one machine: a
request's cost in the server 44 µs from a raw client (a TCP query's
about 30 µs) — 183 µs before a connection's repeated logins stopped being
recorded each time, 78% of it the audit record's commit; 65 µs with a
password checked (5.3 ms before a password's check was known again); from Node's
`fetch` a point query 113 µs against 38 µs over TCP or a WebSocket,
100,000 rows 60 ms against 37 ms, a connection 1–6 ms (no SCRAM round
trips) against 10–25 ms.

**Services beside `/ncp`** (`nucleus_web::Service`): a module answers
requests at a path of its own (and below it) on the same listener —
`Web::new().with(Arc::new(…))` — each in a session logged in as its
caller (`Call::session`, `nucleus_server::session_for`): the same
`Authorization` as `POST /ncp`, the throttle, the access rules, the
audit (a connection's same proof recorded once), and the service's name
as `nucleus.front_end`.  A request done with its session gives it back
(`Call::done`, `Logins::done`; gh #28): the connection's next request of
the same login (user, database, front end, `Authorization`) logs in on
it again (`nucleus_server::session_for_reusing`), every check made again
— a password changed or a login revoked meanwhile is refused — and
keeps what it parsed and read of the catalog.  Only a session as a login
leaves it is taken again (`Session::reuse`: no open transaction, no
setting, no `SET ROLE`, no subscription, no subject key presented; its
`currval`s and statement rate cleared); any other is replaced by a fresh
one.  GraphQL, REST's reads and writes, gRPC's calls (a deadline's
`statement_timeout` reset first) and MCP (`RESET ALL` first) give theirs
back; streams keep their own.  The preflight is answered with its methods; a
path no one serves is `404`, naming the services.  A service may take a
WebSocket at its path too (§M16.6b G3: `Service::subprotocol`,
`Service::socket`): an upgrade there must offer its subprotocol (`400`
otherwise), and the service gets a `Socket` — its messages read by one
thread and sent by any, a reader waiting holding nothing (it waits for
bytes, then reads what came without blocking, the WebSocket's reads
resumable where one stopped) — and `Logins`, the sessions of a caller
who names itself in a message rather than in the upgrade, each a login
with `session_for`'s checks, the first recorded in the audit log.

**GraphQL** (`modules/graphql`, §M16.6b G1–G3, D19): `/graphql` on the
`web` front end (`nucleus server --web`).  GraphQL over HTTP: `POST`
with `application/json` (`query`, `variables`, `operationName`) or
`application/graphql`, `GET` with `?query=`; the answer `200` and
`{"data": …}` or `{"errors": [{"message", "locations", "extensions":
{"code"}}], "data": null}` — `code` a SQLSTATE for the database's
refusals (`42501`, `57014`), `GRAPHQL_PARSE_FAILED` or
`GRAPHQL_VALIDATION_FAILED` for the request's.  Another media type is
`415` before any login (a form of another site cannot post); a refused
login is `401` as at `/ncp`.
- *The schema* is the catalog as the caller sees it (`nc_catalog.tables`,
  `columns`, `foreign_keys`; a partition is not a type of its own): a
  type per table named as it (a name GraphQL cannot take is left out),
  its columns — `Int` (`smallint`, `integer`), `Float` (`real`, `double
  precision`), `String` (`text`, `varchar`, `char`), `Boolean`, a list
  for an array, and a scalar named after any other type (`bigint`,
  `numeric`, `uuid`, `timestamp_with_time_zone`, …, as SQL's JSON
  renders it) — `NOT NULL` as non-null, comments as descriptions, and
  each foreign key a relation both ways: one row (`author` for
  `author_id`, else the table's name) and many (the referencing table's
  name; `<table>_by_<columns>` when that is taken).  Introspection
  (`__schema`, `__type`, `__typename`) is answered from it in Rust.  It
  is read once and kept in the session's catalog cache while no commit
  writes the catalog (`Session::catalog_memo`, any front end's for what
  it derives from the catalog; gh #27): a DDL statement or a grant reads
  it again, another identity has its own.  REST's is the same.
- *Queries* take Hasura's forms: `posts(where:, order_by:, limit:,
  offset:)`, `posts_by_pk(id:)`; `where:` a `posts_bool_exp` — per column
  `_eq`, `_neq`, `_gt`, `_gte`, `_lt`, `_lte`, `_in`, `_nin`,
  `_is_null`, and `_like`, `_ilike` for text; `_and`, `_or`, `_not`; a
  relation's own expression (`EXISTS`); `order_by:` per column `asc`,
  `desc`, `asc_nulls_first`, …, and through a one-row relation.
  Variables (with defaults), fragments, inline fragments, aliases,
  `@skip` and `@include`.
- *Mutations* (§M16.6b G2) take Hasura's forms: `insert_<t>(objects:,
  on_conflict:)` and `insert_<t>_one(object:, on_conflict:)` — a column
  left out takes its default; `on_conflict: {constraint, update_columns,
  where}` updates those columns from the row inserted (where `where`
  holds) or, with none, leaves the row out; `update_<t>(where:, _set:,
  _inc:)` and `update_<t>_by_pk(pk_columns:, …)`; `delete_<t>(where:)`
  and `delete_<t>_by_pk(<key>)`.  The many-row forms answer a
  `<t>_mutation_response` (`affected_rows`, `returning`), the one-row
  forms the row or `null`.  Each root field is one statement — `WITH m
  AS (INSERT … | UPDATE … | DELETE … RETURNING *) SELECT <its JSON>` —
  and a request's run in order in one transaction: each sees the ones
  before it, and an error rolls all back (`data: null`).  What
  `returning` reaches through a relation is read as its statement
  began (a data-modifying `WITH`'s rule).  Privileges and row-level
  security are the database's: `INSERT`, `UPDATE`, `DELETE` granted, a
  policy picking the rows changed and checking the new ones.  A mutation
  by `GET` is `405` (a link or an image of another site must not write).
- *Subscriptions* (§M16.6b G3) go over a WebSocket at `/graphql` with
  the subprotocol `graphql-transport-ws` (the graphql-ws library's
  protocol, which Apollo's and Hasura's clients speak).  The client sends
  `connection_init` within 10 s (`Graphql::connection_init`; else the
  close `4408`), its login in the payload — `{"headers":
  {"Authorization": "Basic …"}}` as Hasura and Apollo send it, or
  `{"Authorization": …}` — or in the upgrade's own header; it is checked
  then (refused: `4403`, with the SQLSTATE and message) and answered with
  `connection_ack`.  Each `subscribe` runs in a thread and a session of
  its own, logged in again with the same proof (at most 64 at once; one
  more is an `error`).  A subscription selects one root field of the
  `Subscription` type — the query's fields — and is a live query
  (§8.47): its statement `SUBSCRIBE`d, its result sent whole as `next`
  at once and again after each commit that changes it (a commit that
  leaves it as it was sends nothing), with the caller's privileges and
  row-level security on every run.  A query or a mutation sent the same
  way is answered once, `next` then `complete`.  A document that does
  not validate is `error`; a refusal of the database's — a privilege
  revoked, a table dropped, the role's login stopped — is a `next` with
  its errors, then `complete`.  `complete` from the client stops one
  (nothing more is sent for its id, checked as each message is sent);
  `ping` is answered with `pong`.  What breaks the protocol closes the
  connection with graphql-ws's codes: `4400` a message not understood,
  `4401` a `subscribe` before `connection_ack`, `4409` an id already
  running, `4429` a second `connection_init`.  A subscription sent over
  HTTP is an error.  Measured (10,000 rows, a commit changing one of the
  100 a subscription selects, to its last subscriber): 1.8 ms for 1
  subscriber, 2.1 ms for 10, 4.5 ms for 100 — what its statement costs
  over `ncp` too (its JSON is one row, run whole after each commit,
  where the plain query is applied by key: 0.9, 1.0, 3.0 ms).
- *One statement per request*: each root field a column of one row; a
  list `string_agg` over its rows in order, a relation a subquery
  correlated to its row — no N+1.  The JSON is written as text in the
  statement, so an object's keys keep the order asked (the database's
  `json` sorts them).  Values are parameters (`CAST($n AS type)`) and
  names quoted: nothing of the request reaches the SQL as text.  The
  statement runs in a session logged in as the caller, with the
  database's privileges, row-level security and statement budget;
  `Limits` bounds a request's depth (12) and fields (2,000).
- Measured on one machine (a raw keep-alive client, a password checked):
  a point query 165 µs against 65 µs for its SQL over `POST /ncp` (the
  schema's three catalog reads are about 60 µs of it — a catalog version
  to cache it by is issue #27), 1,000 rows as JSON 1.12 ms against 0.34 ms
  for the rows over `/ncp` (the JSON built in SQL, about 0.7 µs a row:
  the same statement over `/ncp` takes 1.0 ms), ten authors with ten
  posts each 1.1 ms; `insert_posts_one` 339 µs against 190 µs for its
  `INSERT` over `/ncp`, `update_posts_by_pk` 335 µs against 188 µs.

**REST** (`modules/rest`, §M16.6b R1, D19): `/rest` on the `web` front
end, the tables as resources in PostgREST's forms.
- *Reads* — `GET /rest/<table>`: `select` (columns, `*`,
  `alias:column`; embeddings by foreign keys both ways, named by the
  relation, as GraphQL names it, or by the table it leads to when one
  relation does; nested); filters `col=<op>.<value>` with `eq`, `neq`,
  `gt`, `gte`, `lt`, `lte`, `like` and `ilike` (`*` for `%`),
  `in.(a,"b,c")`, `is.null|not_null|true|false`, `not.` before any;
  `or=(…)` and `and=(…)`, nested (`or=(a.eq.1,and(b.gt.2,c.is.null))`),
  and `not.or`; `order=col.desc.nullslast,…`, also by a to-one
  embedding's column (`author(name).asc`); `limit`, `offset`, or
  `Range: first-last`.  Each of these but `select` also applies to a
  to-many embedding by its name (`posts.order=id.desc`,
  `posts.limit=3`, `posts.title=like.a*`); a filter on a to-one
  embedding is refused.  The answer is a JSON array, `Content-Range:
  first-last/*` (`*/*` for none); `Accept:
  application/vnd.pgrst.object+json` asks for one object, `406`
  (`PGRST116`) when not exactly one row.
- *Writes* — `POST` an object or a list (a column left out takes its
  default); `Prefer: resolution=merge-duplicates` sets every column
  given on a conflict (the key too), `ignore-duplicates` leaves the row
  out, on the primary key or the unique constraint `on_conflict=<cols>`
  names (`42P10` when none matches).  `PATCH` (an object of the columns
  set) and `DELETE` act on the rows the filters pick; order and limits
  are refused there.  `Prefer: return=representation` answers the rows
  as `select` asks (`201` for `POST`, `200`); else nothing (`201`,
  `204`).  A body is `application/json` (`415`).
- *One statement per request*: the request is read into
  `nucleus-graphql`'s tree (a `Document` of one root field: `posts`,
  `insert_posts`, `update_posts`, `delete_posts`) and compiled by its
  compiler — embeddings subqueries correlated to their row, the JSON
  built in the statement, values `CAST($n AS type)` parameters (so
  PostgREST's text values are read by the column's type: `id=eq.x` is
  `22P02`), names checked against the schema first (`42703`, `PGRST200`
  for an embedding no foreign key makes).  The session is logged in as
  at `/ncp`, its name `rest` as `nucleus.front_end`: the database's
  privileges, row-level security and statement budget.
- *Errors* are PostgREST's — `{"code", "details", "hint", "message"}`,
  the SQLSTATE as `code` — with its statuses: `42501` `403`, `23505`
  and `23503` `409`, `42P01` `404`, `53…` `503`, `54…` `413`, the
  class errors `500`, the rest `400`; `PGRST100` for a query string not
  understood, `PGRST205` for a table not there.
- *`GET /rest/`*: an OpenAPI 3.0 document of the tables the caller
  sees — a path per table with `get`, `post`, `patch`, `delete` and
  their parameters (`select`, `order`, `limit`, `offset`, `or`, `and`,
  a filter per column, `Prefer`, `Range`), a schema per table (types
  and formats from the columns' SQL types, `nullable`, `required` for
  `NOT NULL`, comments as descriptions, `x-sql-type`).
- The front end's preflight lets a page send `Accept`, `Prefer` and
  `Range`, and read `Content-Range`.
- *Changes* (§M16.6b R2) — `GET` with `Accept: text/event-stream`
  answers server-sent events: `event: snapshot` (`data:` the rows, as
  the `GET` answers them), then an `event: change` per commit that
  changes them (`data: {"deleted": […], "inserted": […]}`, an update one
  of each; `id:` the commit's timestamp), a `: keep-alive` comment every
  `Rest::heartbeat` (15 s) while nothing changes.  The query is the
  `GET`'s, compiled to a row of JSON text per row (`compile_rows`) and
  subscribed to as a live query (§M16.6) in the caller's session: a
  query of one table's rows, flat — no derived table — is kept by its
  keys (S4); one with embeddings, or a policy reading another table,
  runs whole after each commit.  A refusal before the stream (a bad
  query, a privilege) is an ordinary error answer; one later (a
  privilege revoked, the table dropped) is `event: error` with
  PostgREST's body, and the end.  No `offset` or `Range` (`400`); no
  length — the connection closes at the end, and a client not reading
  for 30 s is dropped.
- Not taken: casts and JSON paths in `select`, embedding hints
  (`!inner`, `!fk`), many-to-many embedding through a join table,
  `Prefer: count=exact`, CSV, RPC.
- Measured on one machine (a raw keep-alive client, a password
  checked): a row by key 181 µs (GraphQL 166 µs, its SQL over `POST
  /ncp` 66 µs; the schema's catalog reads are most of the difference,
  issue #27); ten authors with ten posts each 4.7 ms (GraphQL 4.7 ms);
  1,000 rows 1.14 ms (GraphQL 1.10 ms, the rows over `/ncp` 0.34 ms).
  A commit to its stream's last reader (a table of 10,000 rows, one of
  the 100 rows selected updated; 1, 10, 100 readers): 0.88–1.08, 1.16–1.28, 1.94–2.01 ms; the
  same statement subscribed over `ncp` 1.21, 1.33, 2.79 ms; GraphQL's
  subscription, run whole, 2.06–2.67, 2.09–2.28, 4.33–4.54 ms.

**gRPC** (`modules/grpc`, §M16.6b P1, D20): the front end `grpc`
(`--grpc`, `127.0.0.1:20040`) serves the service `nucleus.v1.Nucleus`,
defined in `modules/grpc/proto/nucleus/v1/nucleus.proto`.
- `Query` — one statement and its parameters (`Value`: null, `bool`,
  `int64`, `double`, `string`, `bytes`): a server stream of
  `QueryReply`s — the columns (name, SQL type) in the first, rows in
  batches of about 64 KiB as the executor produces them, the command tag
  in the last.  Types protobuf lacks (dates, decimals, vectors, JSON) are
  their text.
- `Subscribe` — a live query (§M16.6) or a changefeed's query: a
  `Change` with the rows as they are (`snapshot`), then one per commit
  that changes them (`deleted`, `inserted`, `ts` the commit), until the
  client cancels; a batch past 64 KiB comes in parts (`more`).  It runs
  `SUBSCRIBE` and waits on `CHANGES … WAIT` in slices of 250 ms, so a
  cancel or a deadline is seen within one.
- The caller: the metadata `authorization` (`Basic` over TLS or from
  this machine, `Bearer`), `nucleus-database`, `nucleus-user` — logged
  in, throttled and audited as at `/ncp` (`nucleus-web`'s `Logins`),
  each call in a session of its own.  `grpc-timeout` becomes the
  statement's `statement_timeout`.
- Errors: a gRPC status by SQLSTATE (`42501` `PERMISSION_DENIED`, `42P01`
  / `3D000` `NOT_FOUND`, `23505` `ALREADY_EXISTS`, `40001` `ABORTED`,
  `57014` `DEADLINE_EXCEEDED`, `0A000` `UNIMPLEMENTED`, `28…`
  `UNAUTHENTICATED`, `22…` / `42…` `INVALID_ARGUMENT`, …), the SQLSTATE in
  the trailer `nucleus-sqlstate`, `grpc-message` percent-encoded; before
  the first message, a trailers-only answer.  Compression other than
  `identity` is `UNIMPLEMENTED`; a body that does not decode
  `INVALID_ARGUMENT`; not `POST` `405`, not `application/grpc` `415`.
- HTTP/2 is nucleus's own (`nucleus-http-serve`'s `h2` and `hpack`, RFC
  9113 and 7541), synchronous: a connection's reader thread, its
  requests run on its threads (an idle one takes the next; eight wait at
  most, ten seconds each), 100 streams at once (`REFUSED_STREAM` past
  them), bodies up to 16 MiB, header lists up to 64 KiB.  Flow control
  both ways: our windows (1 MiB a stream, 16 MiB the connection) given
  back a megabyte at a time to the connection, half a window to a
  stream; an answer waits for the peer's windows, 30 s at most.  An
  answer's frames are held and written together (`Response::hold`) — a
  call by a key is one write — and a `Subscribe`'s change goes at once.
  Cleartext with prior knowledge, or TLS offering `h2` by ALPN
  (`Tls::accept_offering`).  A protocol error ends the connection with
  `GOAWAY`.
- *A service per table* (§M16.6b P2): `nucleus.tables.v1.<Table>Service`
  for each table the caller's database shows it (not partitions), as
  `nucleus codegen proto` writes them (§8.37).  Its row is the message
  `<Table>` (a name made of the table's words: `order lines` →
  `OrderLines`), a field per column numbered as the column
  (`nc_catalog.columns.number`), each `optional`: absent is `NULL` read,
  the column's default inserted, the column left as it is updated.
  Types: `smallint`/`integer` `int32`, `bigint` `int64`, `real` `float`,
  `double precision` `double`, `boolean` `bool`, `bytea` `bytes`, the
  rest `string` (their text, cast to the column's type on the way in).
  Methods — `Get(<T>Key)`, `List(<T>List)` (a stream in the key's order:
  `limit`, `after` a key), `Insert(<T>)`, `Update(<T>Update)` (`row`'s
  key picks it; `fields` names those set, absent ones to `NULL` — empty:
  the fields present), `Delete(<T>Key)` (each answering the row, as
  stored or as it was; `NOT_FOUND` without one), `Watch(<T>List)` (its
  live query: `<T>Change`s as `Subscribe`'s).  A table without a primary
  key has `List`, `Insert`, `Watch`.  Each call is one statement in the
  caller's session: its privileges, row-level security, constraints and
  their statuses as `Query`'s.  The tables are read from `nc_catalog` at
  each call.
- *Server reflection* (`grpc.reflection.v1.ServerReflection`, and
  `v1alpha`'s): one bidirectional stream, each request answered as it
  comes — `list_services`, `file_containing_symbol`, `file_by_filename`
  (`nucleus/v1/nucleus.proto`, `nucleus/tables/v1/tables.proto`), as
  `FileDescriptorProto`s byte for byte as `protoc` writes them; no
  extensions.  The caller logs in as for any call and is described the
  tables of its database, so `grpcurl -H 'authorization: …'
  127.0.0.1:20040 list` and `describe` work without a `.proto`.
- HTTP/2's requests reach their handler at their headers, the body read
  as it comes (a bidirectional stream), the stream's window given back
  as it is read.
- Not taken: compression, client streaming (but reflection's),
  gRPC-Web.
- Measured on one machine (Rust clients that decode every row, `tonic`
  and `nucleus-client`): a row by key 91.6 µs (`ncp` 27.2 µs); 1,000
  rows 498 µs (315); 100,000 rows 22.3 ms (18.1).  Of a call by a key,
  51 µs is the `tonic` client's round trip (to any server); the
  connection's session kept between calls took it from 106.5 µs
  (gh #28).  A table's `Get` 105.7 µs (`Query` 89.2 µs; 177 µs while
  each call's schema read ran in a fresh session), its `List` of 1,000
  rows 722 µs (606).

**The web console** (`modules/console`, §M14.17 E3): `--console`
(`--front-end console`, default `127.0.0.1:20036`) serves a page to
browse the tables, run SQL, see `EXPLAIN` / `EXPLAIN ANALYZE` drawn as a
tree — each node's own time as a bar, an estimate ten times off what
happened marked — and `ANALYZE QUERY`'s findings with their fixes.  The
page is the module's (`src/web/`: HTML, CSS and a script with no
dependencies, compiled in); HTTP/1.1 over the standard library, TLS with
the server's certificate when it has one.  It logs in with a user and
password checked as the other front ends check them (the
authenticator, a directory's users only over TLS or from loopback, the
throttle, refusals audited, `CONNECT`, `--max-connections`); the session
is a database session kept under a random 256-bit token in an
`HttpOnly`, `SameSite=Strict` cookie (`Secure` over TLS), dropped after
30 minutes unused, at most 64.  `POST /api/query` runs a script's
statements in order through `Session::run_into`, each reply's rows
(as text) up to `limit` (≤ 10,000; the statement stops there,
`truncated`); the first error ends it, with its code and hint.  A
`POST` needs `X-Nucleus-Console: 1` (no form can send it, no other
origin may without CORS, which it never allows) and, when the browser
names one, the page's own `Origin`; replies carry a CSP of `'self'`,
`nosniff`, no referrer.  Beyond loopback without TLS the server refuses
to start (the page sends the password) unless `--insecure`.  When
listening the server names its URL (`connect: … or http://…/ (the
console)`).  `modules/console/test/browser.mjs` goes through the page in
headless Chrome against a server — login refused and accepted, tables,
rows, NULLs, two statements, a plan, the linter, an error and its hint,
a transaction's state, a new table listed, the logout — in CI on Linux.

**Read replicas** (`replication.rs`, PLAN.md §M17.5 R2, D25).

- **Serving replicas.** `nucleus server <dir> --replication` opens the
  database for replication: `wal_minimal` is off, and spilling
  transactions hold the log. The server answers `L` (§10) from a
  superuser's login.
- **Slots.** Each replica names a slot (`--replica-slot`, default
  `replica`). A slot holds the primary's log from where its replica
  reads again, moved by the replica's answers to heartbeats. The slots
  are kept in `<dir>/replication-slots`: a line each, with the name, the
  restart LSN and the last commit applied, rewritten (a new file renamed
  over the old) when one is made and at most once a second as answers
  come. A restarted primary holds its log for each slot again, and
  stops holding it as a whole. A database with slots is served as with
  `--replication` even without the flag. One replica at a time uses a
  slot (`55006` otherwise).
- **Gone positions.** A replica whose position the log no longer holds
  (its slot was dropped, `Primary::drop_slot`, and the log moved on) is
  told so (`55000`, "seed the replica again").
- **The slots' cap** (§M17.5 R6). `--max-slot-log <MiB>` (PostgreSQL's
  `max_slot_wal_keep_size`; no cap by default, as there) bounds the log
  a slot may hold: looked at every second, a slot holding more is
  dropped, its hold let go and the server's log told. A replica
  connected is cut off at its stream's next round; one away is told
  when it comes back (`55000`, "slot … was dropped: it held … bytes of
  the log, past the cap"). Either must be seeded again (a new
  directory); seeded under the same name, the slot is made anew.
  `nc_drop_slot(name)` drops a slot by hand (a superuser's; not while
  its replica is connected; PostgreSQL's `pg_drop_replication_slot`).
- **Being a replica.** `nucleus server <dir> --replica-of <host:port>
  [--replica-slot <name>] [--replica-user <name>] [--replica-password
  <pw>]` (or `NUCLEUS_REPLICA_PASSWORD`; the user and password default to
  `nucleus`) makes the server a replica. A new, empty directory is
  seeded first, before the server listens: the primary's snapshot,
  written as one commit at the snapshot's timestamp. Then it follows the
  primary on a thread of its own, reconnecting after a failure (waiting
  longer each time, up to 5 s).
- **A silent peer** (§M17.5 R6c). A stream silent for
  `--replication-timeout <s>` (default 60, PostgreSQL's
  `wal_sender_timeout` and `wal_receiver_timeout`) is cut on either
  side: the replica's reads wait that long at most (heartbeats come each
  second), and the primary's reads of its answers and writes to it too,
  so a peer cut off without a reset (a cable pulled, packets dropped) is
  let go; the replica reconnects and resumes. A cluster member's request
  to another waits a lease at most, so one that falls silent holds up
  no later request (`nucleus_client::Config::read_timeout`).
- **Members over TLS** (§M17.5 R6c). `--peer-tls-ca <file>`: a replica
  reaches its primary, and a member the others, over TLS, checking their
  certificates against that CA (each server's own `--tls-cert`, which
  must name the host the others reach it by); a server with `--tls-cert`
  and `--tls-key` shows its certificate as the client's, so servers
  started with `--tls-client-ca` log their members in by certificate —
  a certificate whose common name is the replica's user needs no
  password.
- **Applying.** Each commit is applied at the primary's timestamp and
  time (§5.4), with the replica's position in the primary's log in the
  same commit (`00 25 00`: the restart LSN, the commit, the slot). A
  replica that stops or crashes starts again exactly after its last
  durable commit; one started on a directory that is not a replica, or
  follows another slot, is refused. A commit applied is visible at once
  and made durable with the rest of its batch, by one sync, before the
  heartbeat ending the batch is answered (§M17.5 R7;
  `Transaction::commit_replicated_lazy`, `Engine::sync_log`): what a
  replica says it applied is durable, and a commit lost by its crash
  before that is one its primary sends again (only the primary's durable
  log is streamed). A replica's history begins at its seed (the
  engine's `00 06` record, `Transaction::begin_history`): `AS OF` a
  commit or time before it is `72000`, snapshot too old — it read an
  empty database before (§M17.5 R7). Waiting for a sync each, a replica applying one
  commit at a time fell behind a primary whose concurrent commits share
  theirs (`bench/replication.py`: a synchronous commit 2.28 → 0.32 ms,
  the lag under eight writers 26,000 commits → 6).
- **Its engines** (§M17.5 R7). A table of the LSM engine (§M14.28) is
  one on a replica too: the primary's routes — ranges given an engine,
  made out of the log — come in the stream (`r`, protocol 13) before the
  seed's keys and before the first commit after one is made, and the
  replica makes those it lacks. A range that holds keys there already (a
  replica that followed before protocol 13) stays in its B+tree, said so
  in its log.
- **Its branches** (§M17.5). A replica follows every branch of its
  primary, each on a stream of its own — logged in to that branch,
  under the same slot name — its commits at the primary's timestamps.
  Each branch's stream names that branch's own branches (`n`, protocol
  15: name, id, the clock it was made at), each told of before the
  first commit after it was made, so the replica's copy of the parent
  is then where the primary's was when the branch was made of it: the
  replica makes the branch of its copy the same way (constant time, no
  data sent) and follows it from the start of the branch's log, which a
  slot of its name, made by the primary as it tells of the branch,
  holds. A branch told of later — made before the replica was seeded,
  or before the primary restarted — is made empty, its clock its own,
  and seeded. A seed, or a branch's first commit, records the primary's
  branch id (`00 25 03`): a branch dropped on the primary is dropped
  here (its own branches first), and one dropped and made again under
  its name meanwhile — another id — is dropped and made anew; one made
  of its parent here and never written yet, the replica restarted, is
  made anew too (it carries its parent's place in the log). `CREATE`, `DROP` and `RESET BRANCH` fail
  there with `25006`. Promoted, each branch's history forks after its
  own last commit, its position gone, and its replica stops; the role is
  the server's, so every branch takes writes at once. Each branch's link
  is a row of `nc_catalog.replication` (its `branch` column); the
  metrics and `nucleus cluster status` are the main branch's.
- **What a replica does not do.** Its transactions only read, and a
  write fails with `25006` as on a PostgreSQL standby. It does not run
  what writes on its own: expiry, storage policies, stream trimming,
  resumed DDL and the embedding jobs. Its primary's commits bring their
  results. Its own audit records (logins, refused statements) go to the
  server's log, `nucleus: audit (replica): …`, since only its primary
  writes the chain. Its secrets read only with the primary's key files
  (`--secrets-key`, the keyring) copied to it.
- **`nc_catalog.replication`.** A row per slot on a primary (`role`
  `primary`) and one for a replica itself (`role` `replica`). Its
  columns are the slot, the peer, whether it is connected, the commit
  applied, the last commit, the lag in commits and in seconds, the restart LSN, when it was
  last heard from, the error that stopped it (a slot dropped for the
  cap, too), the epoch, and the bytes of the log a slot holds
  (`retained_bytes`), and the branch (`branch`: `main`, or another's).
- **The lag in seconds** (§M17.5 R7). On a primary, per slot: since
  the oldest commit its replica lacks was here — the primary notes its
  last commit at each heartbeat it sends, and when (PostgreSQL's
  `LagTracker`). On a replica: since its primary had the oldest commit
  it lacks, by the primary's clock in the heartbeats (as PostgreSQL's
  `now() - pg_last_xact_replay_timestamp()`, the clocks' difference in
  it). Zero when it lacks nothing; `NULL` before a heartbeat told.
- **Metrics** (§M17.5 R6), with the server's others (§M14.18:
  `--metrics`, `nc_catalog.metrics`):
  - every server that replicates: `nucleus_replication_role{role}` (1
    for its role: `primary`, `replica`, `stepped down`, and in a
    cluster `candidate` or `witness`), `nucleus_replication_writable`
    (1 while it takes writes), `nucleus_replication_epoch`;
  - a primary, per slot: `nucleus_replication_slot_connected`,
    `…_slot_lag_commits`, `…_slot_lag_seconds`,
    `…_slot_retained_bytes`; and `nucleus_replication_slot_cap_bytes`
    (0: no cap), `nucleus_replication_slots_lost_total` (dropped for the
    cap), `nucleus_replication_sync_replicas`,
    `…_sync_waiting_commits` and `…_sync_wait_seconds` (how long the
    oldest commit waiting for replicas has waited: a commit with too
    few replicas waits without a time limit, as on PostgreSQL, and this
    is where that shows);
  - a replica: `nucleus_replica_connected`, `…_lag_commits`,
    `…_lag_seconds`, `…_heard_seconds` (since its primary was last
    heard);
  - a cluster member: see "Managing a cluster".
- **Synchronous replication** (§M17.5 R3). `--sync-replicas <k>` (it
  implies `--replication`) makes a commit wait until `k` replicas —
  any `k` of the slots, PostgreSQL's `ANY k` — have applied it
  durably. Until then its client gets no answer *and no other session
  sees it*: the commit is durable here but not yet visible (the engine's
  visible snapshot waits, `Engine::require_replicas` /
  `set_replicated`; MySQL's semi-synchronous `AFTER_SYNC`). So nothing
  any client read can be missing from a replica promoted later. With
  fewer than `k` replicas, commits wait, as on PostgreSQL. A replica
  seeded meanwhile gets the waiting commits in its snapshot (it reads
  past the visible one, `Engine::begin_seed`), and lets them go once it
  says it has installed it: its slot's place stays where it was while
  the seed is sent (gh #48: taken for the seed's own as it began, a
  waiting commit was answered with the only replica holding nothing
  yet). A promoted replica is synchronous before it takes a write, and
  stays so while its member stops its writes until its lease comes (a
  primary's writes stopped as a replica's; `--sync-replicas` asked again
  then once turned it off, and the new primary's first commit was
  answered with no replica holding it). The primary reads a
  replica's answers at once when its log goes quiet, so a commit waits
  about one round trip and the replica's sync. The server's own records
  — a login's audit record — do not wait (`Engine::begin_local`, as
  `synchronous_commit = local`; a replica's login writes one): they are
  visible once replicated, and a failover before that can lose them.
  Such a transaction reads from the last commit, visible or not, so the
  next audit record does not conflict with the one before it that still
  waits; what it reads is visible before it is. A transaction that lost
  a conflict to a waiting commit waits for it at most 100 ms before it
  tries again (`Engine::settle`).
- **Failover** (§M17.5 R4). `nucleus promote [connection options]`
  (`SELECT nc_promote()` as a superuser, on the replica) makes a replica
  the primary of a new **epoch**. It stops following, takes writes, and
  writes in one commit the database's epochs (`00 25 01`: each epoch
  after the first, 0, with the last commit before it — where its history
  forks from the one before) and the deletion of its position. The
  epochs are in the database, so its replicas have them. A replica names
  its epoch when it asks to follow (`L`):
  - A primary of an older epoch was replaced. It **steps down** — its
    transactions only read from then on, as a replica's — and serves
    that replica nothing. `nc_catalog.replication` shows its slots as
    `stepped down`.
  - A replica whose last commit is past the fork of the epoch after its
    own has commits the new primary never had (its old primary's, after
    the promotion): it is told to be seeded again.
  - **The other replicas of the old primary** follow the promoted one
    from where they are, without a seed (§M17.5 R4b, PostgreSQL's
    failover slots). Each heartbeat names the primary's other slots and
    what each applied. A replica keeps them in its own slots file, each
    with where its own log was before the commit that replica applied
    (it applies one commit after another, so every later commit's
    records come after), and holds its log from there. Promoted, it
    resumes such a replica from that point of its own log rather than
    the old primary's position the replica sends. A replica in no such
    slot — unknown here, or new to the old primary after the last
    heartbeat — is told to be seeded again: its position is in another
    server's log.
  - The old primary itself comes back as a replica by a seed: emptied,
    started with `--replica-of` the new primary.
  - **A replica of another database** is refused: a primary gives its
    database an identity when it first serves replicas (`00 25 02`, 8
    random bytes; PostgreSQL's system identifier), a seed copies it, and
    `L` names it.
  - A replica serves no replicas: `--replica-of` opens its database with
    the whole log and its replication side ready, and it serves them once
    promoted.
  The old primary must not take writes after a promotion: stop it first.
  In asynchronous replication what it committed that the promoted replica
  did not have is lost, as on PostgreSQL and MySQL; in synchronous
  replication it could not have answered such a commit.
- **Automatic failover** (§M17.5 R4c; `cluster.rs`). `--cluster
  <name>@<host:port>,…` names a server's fellow members, `--member` its
  own name (a replica's default: its slot), `--lease <ms>` the lease
  (default 5000). `nucleus witness <dir> --cluster … --member <name>` is
  a member without data, which only votes and grants leases (a third
  member for a primary and one replica). Members ask each other over
  `ncp` as a superuser (`--replica-user`, `--replica-password`; over TLS
with `--peer-tls-ca`, see "Members over TLS"):
  - **The lease.** The primary asks every member for its lease each
    quarter-lease (`U`). It takes writes only while a majority —
    itself one — said yes within the last lease. Without, its
    transactions read only. It starts without one: a restarted primary
    writes nothing until a majority grants it. A member says no to an
    epoch older than the newest it voted for or granted, and learns a
    newer one from a lease it grants. So once a newer epoch is elected
    — or promoted by hand and leased — the old primary never gets its
    lease again.  The old primary still takes writes until the lease it
    holds runs out, and a replica granting the newer epoch's lease takes
    none of them (gh #33; Raft's follower, which takes no entries from a
    leader of an older term once it knows a newer): every stream starts
    with a heartbeat naming its primary's epoch, a commit that writes the
    epochs names the newer one, and from the grant on, a commit from a
    primary of an older epoch than one granted ends the stream — the
    replica follows another member (the grant waits for a commit being
    applied).  Its history so stops where the new primary's forks, and
    it follows the new one without a seed; before, a commit there (a
    login's audit record) left it past the fork.
  - **The election.** A replica that has not heard from its primary for
    two leases and a random part of one first asks whether a majority
    would vote for it (`V` with `pre`, Raft's pre-vote: nothing is kept,
    so a replica cut off alone does not raise the epoch). Then it asks
    for the votes of the epoch after every epoch it knows. A member
    votes once per epoch (kept in `<dir>/cluster-vote`), never within a
    lease of hearing from a primary (a lease it granted, a vote it gave,
    its own standing, or a replica's stream), never while it is a leased
    primary, and only for a candidate at least as far as itself: whose
    last commit is of a later epoch than its own last commit, or of the
    same epoch and not before it (Raft's last log term, then index — the
    epochs are written in the commit that starts one, so a database's
    newest epoch is its last commit's). A timestamp alone says nothing
    across epochs: a former primary's commits after the fork may stand
    past a newer epoch's, and it refused that epoch's replicas its vote;
    a replica that went on following it past the fork would have had the
    vote of a member holding the newer epoch's commits. With a majority — itself one — it promotes itself to that epoch
    and asks for its lease at once. A vote is a promise not to vote for
    another candidate within a lease (Raft's leader lease), so no other
    is elected meanwhile. Promoted, it takes writes only after its
    database shows the new epoch: a replica of the old primary asking to
    follow in between would be served as one of the same epoch. A primary cut off
    therefore stops writing within a lease, and a replica is elected
    only after the members it needs stopped hearing from it for a lease:
    the two never take writes at once (on clocks that run at the same
    rate, as every lease assumes).
  - **The lease's end is the engine's** (§M17.5 R7). Granted, the
    lease's end is given to the database (`Engine::set_writes_until`):
    past it the database is a replica — transactions begin read only, a
    commit is refused with `25006` and writes nothing — though the
    thread that keeps the lease has not run since. A process paused (a
    stopped VM, a thread not scheduled) whose sessions run first when it
    goes on so writes nothing after a replica may have been elected; a
    chaos test found two members taking writes at once before. The
    engine reads the clock for it only under a lease.
  - Lossless when every majority includes a synchronous replica
    (`--sync-replicas k`, with `k` at least the members a majority can
    lack); otherwise what the old primary committed that the elected
    replica lacked is lost, as in asynchronous replication.
  - **Following whichever member serves** (R4d). A replica in a cluster
    follows its `--replica-of` and, when that one fails or refuses it (a
    replica, a primary that stepped down or holds no lease), the other
    members in turn, waiting longer only after a whole round of them.
    After a failover it so reaches the new primary, which serves it from
    the slot it kept (R4b). In a cluster a new replica is seeded only
    once following, from the member that serves: the primary takes
    writes, and serves seeds, only under a majority's lease, which may
    need this member's answer — so a member whose database has no
    identity yet answers any primary, and never stands.
  - A primary that takes no writes now (its lease lost, or stepped
    down) sends what it has, then ends its replicas' streams: they look
    for the member that does — following it, a replica would go on
    hearing a primary and never vote. Its commits waiting for
    synchronous replicas are let go: each fails with `40003` ("whether
    it survives is unknown": the next primary may lack it) and stays
    unseen there (`Engine::set_replica` lets them go) — they had waited
    for good. Read back on the primary what such a commit wrote.
  - `--sync-replicas` holds on a replica only once it is promoted: until
    then its commits are its primary's, and wait for nobody.  It holds
    before the promoted replica takes its first write (turned on after,
    a commit in between was answered with no replica holding it).
  - A failover under load (`crates/server/tests/cluster.rs`): four
    writers on a synchronous primary with two replicas, the primary cut
    off; one replica elected within about two and a half leases, every
    commit a writer was answered there, the other replica following it.
  - **A replaced primary rejoins** (§M17.5 R7, `--rejoin`). A primary
    that a newer epoch replaced (it knows the epoch from a lease or a
    vote it granted, and hears from it) takes no writes again, and what
    it committed after the fork is in no other member's history: it can
    come back only as a replica seeded anew. Without `--rejoin` it says
    so in the log. With it, it marks its directory (`cluster-rejoin`)
    and exits with 75 (`EX_TEMPFAIL`: a supervisor's
    `Restart=on-failure` starts it again); started, it renames the
    directory `<dir>.forked-<epoch>` — kept whole, to read what only it
    had (`nucleus sql <dir>.forked-<epoch>`, with `--root-key` naming
    `<dir>.root-key` if the database was encrypted) — makes `<dir>` anew
    with only its vote (`cluster-vote`: a member votes once per epoch
    whatever its database), and follows the cluster's primary as a
    replica in the slot of its member's name (`--member` is needed),
    seeded from it. It stays a replica across restarts until it is
    promoted (Patroni's `pg_rewind` or reinitialization; nucleus has no
    rewind yet, so even a primary with nothing after the fork is seeded
    anew).
  - **Chaos tests** (§M17.5 R7, `crates/server/tests/cluster.rs`,
    `chaos_*`): a primary and two replicas, or a primary, a replica and
    a witness, three writers on whichever takes writes, each commit
    waiting for one replica; meanwhile, chosen by a seed (more with
    `NUCLEUS_SIM_CASES`, one with `NUCLEUS_SEED`), members cut off,
    ways cut one way only, made late, connections reset, a member's
    rounds held back (a process paused). Then healed: one member takes
    writes, every commit answered is on it, the replicas following it
    have its rows, never did two take writes at once, and every snapshot
    a replica showed during the run (read there `AS OF COMMIT`, at the
    commit it had applied) is the last primary's at that commit when the
    commit is in its history. The threads are the OS's, so a seed's run
    is not exactly repeated; the simulator's network is §M19's.
  - **A primary without its lease waits before asking again** (§M17.5
    R7): two leases and a random part of one after a round without a
    majority. A member that grants a lease hears a primary and votes for
    nobody within a lease; asking on, a primary cut off from all but a
    few members (four members or more) kept those few from voting, and
    nobody was elected until the partition healed (Raft's CheckQuorum
    steps such a leader down). So a lease lost to a short break comes
    back after the wait, or a replica is elected meanwhile. A primary
    that has not held its lease yet — just promoted by hand, elected, or
    started — asks for a lease's time before it waits: one round
    answered late, on a loaded machine, is not a primary cut off, and a
    new primary that went quiet after it lost to a replica elected
    meanwhile (gh #33). Waiting, it
    may vote — and, as every member, only for a candidate whose last
    commit is at least its own: a chaos seed elected a replica lacking
    commits the other replica had answered for, by the vote of a
    primary that compared nothing.
- **Reading one's writes on a replica.** `nc_last_commit()` is the
  session's newest commit (a `bigint`, 0 before any). A commit has the
  same timestamp on the primary and its replicas, so that is a token:
  `SELECT nc_wait_commit(token, ms)` on a replica waits until its
  snapshot has that commit, at most `ms` milliseconds (an hour at most),
  and says whether it does. A transaction begun after it reads at least
  what the token's session wrote (CockroachDB's causality tokens,
  PostgreSQL 19's `WAIT FOR LSN`, MySQL's
  `WAIT_FOR_EXECUTED_GTID_SET`). On the primary it returns at once.
- **Managing a cluster** (§M17.5 R6; `nucleus cluster status`,
  `modules/prometheus`, `docs/alerts/replication.yml`).
  - **`nc_catalog.cluster`**: the members as the server asked knows
    them — its own row (`self`, with its `role`, `epoch` and, a
    primary's, `leased`) and one per other member (`host`, `port`, the
    epoch it last answered with and when, `answered_at`). Empty outside
    a cluster.
  - **`nucleus cluster status [connection options]`** reads it from the
    server it connects to, then asks every member over a connection of
    its own (the same options, the member's address): its role, epoch,
    lease, its lag (a replica: in commits and seconds, and whom it
    follows) or its replicas (a primary: each slot's lag, or why it is
    away). A member that does not answer is shown `unreachable`, with
    why. The last line names the member taking writes ("taking writes:
    a"), or says none or more than one does. A server not in a cluster
    is shown alone with its replicas. As Patroni's `patronictl list`.
  - **Health checks for load balancers**, on the metrics listener
    (`--metrics`): `/health/primary` answers 200 on a ready server
    taking writes — a primary, leased in a cluster, or a server that
    does not replicate — and 503 with its role otherwise;
    `/health/replica` answers 200 on a ready replica connected to its
    primary, `?lag=<commits>` and `&lag_seconds=<s>` bounding how far
    behind (Patroni's `/primary`, `/replica?lag=`). They are read from
    the metrics below.
  - **Metrics of a member**: `nucleus_cluster_epoch`,
    `nucleus_cluster_leased`, and per other member
    `nucleus_cluster_member_answered_seconds{member}` (+Inf before its
    first answer). A witness serves its role and these.
  - **Alert rules**: `docs/alerts/replication.yml` (Prometheus): no
    primary, more than one, a replica not following or lagging, a slot
    away, near its cap, holding much log or dropped, commits waiting for
    replicas, a member silent. A test checks that every metric they name
    is served.
- **Clients of a cluster** (§M17.5 R5). A connection names several
  servers — in the Rust client `Config::hosts`, in the shell `nucleus
  sql -h a:1,b:2,c:3`, in the drivers' URLs `nucleus://u:p@a:1,b:2/db`
  (libpq's form) — and a `target`: `primary` (the default), `any`,
  `replica`, `prefer-replica` (libpq's `target_session_attrs`).
  `load_balance` shuffles them first (`load_balance_hosts=random`). The
  Welcome says each server's role (protocol version 12), so one that is
  not wanted is left without a query. With several servers, outside a
  transaction block, a statement refused because the server takes no
  writes (`25006`: a former primary) or whose connection failed before
  it was sent runs again on the server found anew, for up to
  `failover_timeout` (30 s); one whose connection failed while it ran
  gives that error — its outcome is unknown, as nucleus does not
  deduplicate a retried write (MongoDB's retryable writes do) — and the
  next statement connects anew. Inside a transaction block, a failed
  connection took the transaction with it: the next statement connects
  anew but is refused with `08007` ("the connection was lost inside a
  transaction block: its work is gone") — run alone on the new primary,
  it would autocommit what was meant as part of the block — but a
  `ROLLBACK`, which has nothing left to undo, passes; the statement after
  runs. A connection lost is `08006` in every driver, one that cannot be
  made `08001`. What the session
  set (prepared statements, `SET`, temporary tables) does not come
  along; the commit token does: each Ready brings it
  (`Client::last_commit`), and `Client::wait_commit(token, ms)` on a
  replica's connection reads one's writes there. A witness's sessions
  read only (it holds no data). The drivers do the same: C
  (`nc_config.hosts`, `target`, `load_balance`, `failover_timeout_ms`;
  `nc_role`, `nc_last_commit`, `nc_wait_commit`, `nc_reconnect`) and C++
  and Swift over it; Java (`Config.hosts(...)`, `target`, `loadBalance`,
  `failoverTimeoutMillis`; Android with it); Python (`hosts=`,
  `target=`, the URL's servers and `?target=`, `load_balance`,
  `failover_timeout`); JavaScript over TCP (`hosts`, `target`,
  `loadBalance`, `failoverTimeoutMs`; the WebSocket and HTTP transports
  reach one server). `scripts/cluster-tests.sh` runs each against a
  primary and two replicas: the target settled on whatever the order,
  one's writes read on a replica by the token, the primary killed
  (`SIGKILL`) and the new one found, a transaction block cut off refused
  as above; then the last replica killed, the new primary loses its
  lease and refuses writes, and the statement it refused, run again on
  the primary looked for anew, ends with there being none (not with the
  refusal). The C driver sends with `MSG_NOSIGNAL` (`SO_NOSIGPIPE` on
  Apple's systems, `SIGPIPE` blocked around a TLS write elsewhere, as
  libpq does): a write to a server that died ends no program.

`crates/server/tests/replication.rs` runs a primary server and a
replica under SQL work: a large transaction whose commit crosses in
parts, one rolled back, DDL. At every commit the replica applied, its
snapshot and commit time are the primary's. The test then stops the
replica, lets the primary go on, and starts the replica again from
where it was. The primary lets go of its log behind the replica. A slot
dropped while its replica was away, with the log moved on, gets the
replica told to be seeded again. Each mechanism was mutation-checked:
the position in the replica's commits, the commit parts, the primary's
time, and the hold moved by the answers.

A second test checks synchronous replication. With no replica, a commit
waits and no session sees it. A replica seeded meanwhile lets it go,
and from then on each commit returns with the replica already having
it. With two replicas required and one there, a commit waits while its
replica has it; that replica, restarted ahead of what its primary shows,
picks up. Asynchronous again, each token is waited for on the replica
before reading the row. `crates/txn/tests/replication.rs` checks the
engine's gate, the seed past it, the commits that do not wait (one
after another on the same key) and `wait_visible`.

A third test checks failover. A replica promoted is the primary of epoch
1, forked at its last commit, its position gone, and it takes writes;
before that it served no replica. A new replica seeded from it has epoch
1 and the promoted history, without what the old primary wrote after the
fork. Another replica of the old primary is told to be seeded again,
first as new to the promoted primary, then — having taken the old
primary's write after the fork — as past the fork. A replica of epoch 1
sent to the old primary makes it step down: its writes then fail with
`25006`. A fourth checks failover slots: a replica stopped while its
sibling's log moves on past it (checkpoints) follows the sibling, once
promoted, from where it was, its every snapshot the promoted one's; a
primary of another database refuses it.

`crates/server/tests/cluster.rs` runs a primary, a replica and a
witness, each one's way to each other through a proxy the test cuts
and heals (lease 400 ms). Cut off from both, the primary stops writing
(within two leases), and only then is the replica elected; a watcher
sampling both every 0.2 ms never sees two writing; healed, the old
primary gets no lease again. The replica cut off alone starts no
election, does not raise the epoch, and follows again once healed.
Unit tests check the vote's rules and a witness's memory of its votes.

**MongoDB compatibility** (optional, §M16 Q5): `--mongo-compat` also
listens for MongoDB's wire protocol (`nucleus_mongo_compat::Mongo`, default
`127.0.0.1:27017`), with the same credentials (SCRAM-SHA-256), so
`mongosh` and MongoDB's drivers run CRUD and queries on collections
(§8.42).

**PostgreSQL compatibility** (optional, D14): `--pg-compat` also listens
for the PostgreSQL protocol (`nucleus_pg_compat::Pg`, default
`127.0.0.1:5432`), with the same credentials, so `psql` and PostgreSQL
drivers and tools can connect.  Its sessions have the `pg-compat` module
(§8.11); `ncp` sessions do not.  It is frozen: kept working, not extended
for the catalog queries particular tools send (some, like Valentina
Studio, ask for PostgreSQL internals nucleus does not have).  PostgreSQL
protocol 3.0:
SSL requests accepted (`S`, then TLS) when the server has TLS, else
declined (`N`), as are GSS requests; the request is read unbuffered, so
nothing sent before the handshake counts as sent inside it; trust or
SCRAM-SHA-256 authentication — over TLS SCRAM-SHA-256-PLUS too, offered
first, which libpq takes by default: the proof is bound to the TLS
session (`tls-server-end-point`, RFC 5929: the server certificate hashed
by its signature's hash; certificates whose signature names no hash, as
Ed25519, get no binding), so a man in the middle cannot relay it, and a
client claiming it cannot bind (`y,,`) is refused where the server can
(`channel_binding=require` works)
(SASL, without channel binding; never a cleartext password; `28P01` on
failure), parameter status (`server_version`
16.0 (nucleus), UTF8, ISO dates), backend key data, `ReadyForQuery` with
the transaction status.  Simple query protocol (statements one by one, the
first error stops the rest) and extended protocol: Parse (parameter types
inferred, or given; the description kept by the statement's text in the
session's cache, §8.2), Bind (text or binary parameters; the statement
described again against the catalog as it is — from the cache while the
catalog holds — and refused with `0A000` "cached plan must not change
result type" when its result columns changed since Parse, as PostgreSQL
refuses it), Describe (statement
and portal), Execute (streamed as produced; with a row limit the result
is kept and sent a part at a time, `PortalSuspended`), Sync, Close,
Flush; after an error, messages are skipped until Sync.  Types on the wire:
`bool` 16, `int8` 20 (`int2`/`int4` accepted), `float8` 701 (`float4`
accepted), `text` 25 (`varchar`, `bpchar`, `name` accepted), `numeric`
1700, `date` 1082, `timestamp` 1114, `timestamptz` 1184, `interval` 1186,
and their arrays, `uuid` 2950 (binary: its 16 bytes), `jsonb` 3802 —
nucleus's `json` (text: its text; binary: `jsonb`'s, a version byte 1 and
the text; a parameter typed `json`, 114, read as json too) —, `vector` 13201
(`pg_type` lists it — pgvector's oid is per database, its clients look it
up with `to_regtype('vector')` — text `[1,2,3]`, binary pgvector's: the
dimension count and an unused `int16`, then big-endian `float4`s; psycopg
with pgvector's `register_vector` works both ways), `sparsevec` 13203
(listed likewise; text `{1:0.5}/10` as pgvector's, binary pgvector's:
the dimensions, the non-zero count and an unused `int32`, then the
0-based positions and the `float4` values, big-endian — positions out of
order are put in order); other registered types as `text`; `record`
2249 (text `(1,"a b",)` as `record_out`, binary `record_send`'s: the
field count, then each field's type oid, length and binary form); text
and binary formats for all of them (binary numeric and dates checked
against PostgreSQL's `*_send`).  `COPY … FROM STDIN` takes `CopyData`
after `CopyInResponse`; `COPY … TO STDOUT` sends `CopyOutResponse`,
`CopyData` per line, `CopyDone` (§8.7).

Not supported: cancellation.  `psql`'s `\d` family works through
the compatibility catalog (§8.11).

Tests: `crates/client/tests/client.rs` runs every slt script over the
nucleus protocol and checks typed values both ways, parameters, errors,
transactions and passwords; `modules/pg-compat/tests/wire.rs` runs every
slt script (the kit's and the module's) over the PostgreSQL protocol with
a minimal client, checks password authentication and the SSL refusal,
and drives the extended protocol with the `postgres` crate (prepared
statements, typed and NULL parameters, binary results, SQLSTATE codes,
transactions, portals, `RETURNING`).  `scripts/psql-smoke.sh` (run by CI on
Linux) uses the real `psql`, including `\d`, `\d+`, `\dt`, `\di`, `\dn`,
`\l` and a foreign key's `Referenced by`.

## 10. The nucleus protocol (`ncp`)

nucleus's own client protocol (D14): what `nucleus server` speaks by
default and what nucleus's drivers (§11) implement.  This section is the
whole specification; `nucleus-wire` (`crates/wire`) is its one Rust
definition — versions, message kinds, value tags, frames, a value's
encoding and decoding, the columnar layout — which the server and the
Rust driver each map their own values onto.  The protocol's encoding is
its own: the server no longer writes values in the storage's row
encoding (whose tags 0–10 it once shared), so either can change
without the other.

**Transport.** TCP, default port **20035** (`NC` in ASCII).  Every integer
is **little-endian**.  A *string* is a `u32` byte length and that many
bytes of UTF-8.  From version 4 the password never travels: the client
proves it with SCRAM-SHA-256 (RFC 5802 / 7677); before 4 it is sent in
Hello in clear text.  A client refuses a server's first message asking
for more than 1 000 000 PBKDF2 iterations (`SCRAM_MAX_ITERATIONS`, about
a second's work; the server's verifiers use 4 096) — else a server
could hold it in the key derivation for minutes.  **TLS:** a client that wants it starts a TLS
handshake as soon as it is connected, before Hello; the server sees the
handshake's first byte (`0x16`, never a frame kind) and, if it has TLS,
answers it — every frame then travels inside TLS; a server without TLS
closes the connection.  No round trip is spent on asking, and the version
of the protocol does not change.

**Frames.** Each message is a `u8` kind, a `u32` body length (the 5
header bytes not included; at most 1 GiB), then the body.

| Kind | Direction | Body |
|------|-----------|------|
| `H` Hello | client → server, first | `u16` version (10; 1–9 still accepted), string user, string database (a branch's name, §8.32; `nucleus` the main one), string password (version 4: empty — it is proved, not sent; before 4: the password, empty for none), string client name |
| `A` Authentication | server → client | string: the mechanisms, space-separated (`SCRAM-SHA-256`; over TLS with a channel binding `SCRAM-SHA-256-PLUS SCRAM-SHA-256`), then SCRAM's server-first and server-final messages |
| `a` Authentication response | client → server | string: SCRAM's client-first, then client-final message — or OAUTHBEARER's initial response, or PLAIN's |
| `W` Welcome | server → client | `u16` version (the lower of the client's and the server's), string server (`nucleus 0.1.0`), `u32` session id; from version 12 `u8` role: 0 a primary taking writes, 1 a replica, 2 a primary taking none (no lease, stepped down; a witness) |
| `Q` Query | client → server | string SQL, `u8` result format (0 typed, 1 text, 2 columnar — version 7), version 6: `u32` fetch size (rows per batch; 0: the whole result at once), `u16` parameter count, the parameters as values |
| `C` Columns | server → client | `u16` count, then per column: string name, type |
| `D` Row | server → client | one value per column |
| `B` Batch | server → client | version 7, result format 2: rows as a buffer per column (below); client → server during `COPY`: typed rows in the same layout |
| `I` Copy in | server → client | version 7: a `COPY … FROM STDIN` takes data — `u16` count, then per column: string name, type (as in `C`) |
| `d` Copy data | client → server | bytes of the `COPY`'s text or CSV, any split |
| `e` Copy end | client → server | empty: the data is complete |
| `f` Copy fail | client → server | string: why the client gives up (the statement fails, `57014`) |
| `K` Done | server → client | string command (`SELECT`, `INSERT`, `CREATE TABLE`, `BEGIN`, …), `u64` rows returned or affected (0 when it does not apply) |
| `E` Error | server → client | string SQLSTATE (5 characters), string message; version 5: string hint (what to do about it; empty: none) |
| `R` Ready | server → client | `u8` transaction status: 0 idle, 1 in a transaction block, 2 in a failed block; from version 12 `u64` the session's last commit (its commit token, `nc_last_commit()`) |
| `S` Suspended | server → client | empty (version 6): a batch is sent; the server waits for `F` or `c` |
| `F` Fetch | client → server | `u32` the next batch's size (0: the rest at once), after `S` |
| `c` Close | client → server | empty, after `S`: no more rows — the statement ends there |
| `X` Bye | client → server | empty; the server closes |
| `k` Subject key | client → server | version 8: `u8` action (0 present, 1 give into the user's keeping), string subject, bytes (`u32` 32, then the user's 32-byte secret) — a message of its own so no log or audit record holds the secret (§8.40); answered `E` on failure, then `R` |
| `O` Document request | client → server | version 9: `u8` operation (1 find, 2 count, 3 insert, 4 update, 5 replace, 6 delete), `u8` flags (1 every match, 2 upsert), strings collection, filter, body (insert: a document or an array of them; update: the update document; replace: the replacement; find: the projection), sort (a sort document, read in its text's order) — JSON texts, empty where not given —, `u64` skip, `u64` limit (0: none).  Compiled to one statement (`nucleus_sql::documents`, below) and answered as a typed `Q` with it, fetched whole: find `C D* K` of one `json` column `doc`; count one row (`n`, `bigint`); insert a row per document (`_id`); update and replace one row (`matched`, `modified` — the documents the update changed —, `upserted`: the inserted document's `_id` or NULL); delete `K` (`DELETE n`) |
| `w` Stream wait | client → server | version 10: string stream, `i64` the `seq` waited past, `u32` the longest wait in milliseconds.  The server reads the stream's newest `seq` as a statement would (`SELECT` on it), then waits on the engine outside any transaction, woken by the commit that makes an entry visible (§8.43); answered as a typed `Q`: `C D K` of one `bigint` column `seq` — the newest, past the one given unless the time ran out — then `R` |

**Session.** The client sends Hello.  If the server wants a password and
the client speaks version 4, they run SCRAM-SHA-256: the server sends `A`
with the mechanisms — `SCRAM-SHA-256`, and over TLS, when the server's
certificate defines a `tls-server-end-point` value (RFC 5929: the
certificate hashed by its signature's hash, SHA-256 for MD5 and SHA-1),
`SCRAM-SHA-256-PLUS SCRAM-SHA-256` — or, for a role whose password a
directory checks (LDAP), over TLS only, `PLAIN` instead of SCRAM — and with
an OpenID Connect issuer `OAUTHBEARER` after them.  PLAIN (RFC 4616): one
`a` with `<NUL><user><NUL><password>`; a client sends it only over TLS.  A client with an identity token takes
OAUTHBEARER: one `a` with RFC 7628's initial response
(`n,,\x01auth=Bearer <token>\x01\x01`); the token names the user (Hello's is
not used), and the server answers Welcome or Error (`28000`, with why).
Otherwise the client `a` client-first
(`<gs2>n=,r=<nonce>`, the user being Hello's), whose GS2 header picks:
`p=tls-server-end-point,,` binds the proof to this TLS session (so a man in
the middle, who has a session of its own with each side, cannot relay
it), `y,,` says the client could bind but was not offered it (refused by
a server that can — the offer was stripped on the way), `n,,` no binding;
the server `A` server-first (`r=<nonce>,s=<salt>,i=<iterations>`); the
client `a` client-final (`c=<base64 of the GS2 header, and the binding
data after it when bound>,r=<nonce>,p=<proof>`); the server `A` server-final
(`v=<signature>`), which the client checks — a server that cannot sign
does not know the password's verifier, and the client hangs up.  An
unknown user gets a salt of its own (derived from a server secret), so
the exchange does not tell which users exist.  The server then answers
Welcome and Ready, or Error and closes (`28P01` wrong user or password —
an unclaimed database takes the server's credentials, by default user
`nucleus`, password `nucleus`; `08P01` unsupported version or a malformed
message, an `a` out of turn included).  Then any number of Query messages, each answered
by, per statement, `[C D*] K` (Columns and Rows only for statements that
return rows), and finally Ready.  A failing statement sends Error instead
of Done, the remaining statements of that Query are skipped, and Ready
follows.  A Query with parameters must hold one statement; `$1`, `$2`, …
refer to them.

**Documents** (version 9, PLAN.md §M16 Q4).  `O` is MongoDB's requests
on a collection — find (filter, projection, sort, skip, limit), count,
insert, update and replace (one or every match; upsert), delete (one or
every match) — so that every driver sends the same request and the
server compiles it once: `nucleus_sql::documents::statement` makes the
one statement each is, over §8.41's functions (`doc @? json_filter(…)`,
`json_project`, `json_sort_key`, `json_update`, `json_upsert_document`),
the JSON texts as literals (a constant filter compiled where it is
bound, and served by a path index) and the collection's name quoted as
an identifier.  An update or a replacement is `WITH m AS (the matches, or
the first), u AS (UPDATE … the matches the update changes RETURNING
_id) [, i AS (INSERT … json_upsert_document(…) WHERE NOT EXISTS m)]
SELECT counts`; `…_one`'s match, a delete's one, is the first the plan
finds.  Each part is checked before any document, as MongoDB refuses a
bad request whether or not anything matches: the filter compiled, the
sort document read, an update applied to an empty document, a
projection too (`22023`, `0A000`).  An update document needs operators
and a replacement has none (`22023`).  It runs in the session's
transaction, beside its SQL.

**Streams** (version 10, PLAN.md §M16.5 S4).  `w` waits for a stream's
next entry without the transaction `SELECT stream_wait(…)` holds for as
long as it waits (a snapshot kept open an hour holds back what MVCC
may clean up): the session runs `stream_wait(s, after, 0)` — its
privileges, the stream's newest `seq` now — and, when nothing is past
`after`, waits on `Kv::wait_appended` holding nothing (`Session::
wait_stream`); a connection's thread waits, the others go on.  Appending
and consuming are statements (`INSERT`, `CONSUME`), so they need no
message of their own.

**Replication** (version 11, PLAN.md §M17.5 R2, D25;
`nucleus_wire::replication`).  After a login as a superuser, `L` turns
the connection into a replica's stream. Its body is the slot's name,
then `0` (seed me) or `1` with the restart LSN, the last commit the
replica has, the newest epoch it knows and its database's identity
(`u64` each, §M17.5 R4). From
then on only these messages cross it:

- **The seed:** `Y` the snapshot's commit (`u64` timestamp, its time,
  the restart LSN the commits after it are read from, the primary's
  epoch), `y` the
  snapshot's keys and values in key order (`u32` count, then each key
  and value as bytes, about 1 MiB a message), then `Z`.
- **A commit:** `G` with its timestamp, its time, where it ends in the
  primary's log, where to read again from after it (`u64` each), and its
  writes (`u32` count, then each key, `u8` 1 and the value or 0 for a
  delete). A large commit's writes come first in `g` parts of about
  4 MiB (the count and writes alone), so no frame holds it whole.
- **Routes** (version 13, §M17.5 R7): `r` the primary's ranges of store
  keys given an engine of their own (§M14.28; `u32` count, then each
  start and end as bytes and the engine's `u8`: 1 map, 2 LSM), after
  `Y` and at the stream's start, then before the first commit after
  they changed. The replica makes those it lacks.
- **Branches** (version 15, §M17.5): `n`, on every branch's stream,
  that branch's own branches (`u32` count, then each name, its id
  there, `u32`, never reused, and — when its log is whole from where it
  was made and a slot of the stream's name holds it — its clock then:
  `u8` 1 and a `u64`, else `u8` 0): at the stream's start, then before
  the first commit after one was made, and when one was dropped. The
  replica follows each on a stream of its own, logged in to it.
  Version 14's `b` (the database's branches, on the main branch's
  stream only) is still sent to a version-14 replica.
- **Heartbeats:** `h` comes after each batch of commits, and once a
  second when there are none. It carries the primary's last commit, its
  clock (µs since the Unix epoch), its epoch, and its other slots (`u32`
  count, then each name and the last commit it applied), which the
  replica keeps for a failover. The replica answers each with
  `p`: the restart LSN and timestamp of its last commit applied and
  durable. The primary holds its log from that LSN, and reads the
  answers once more than 4 are outstanding: a replica that applies
  slowly slows its stream. One thread serves the stream, since the
  connection may be TLS.

A time is a `u8` (1: there is one) and a `u64` (µs since the Unix
epoch). An `E` ends the stream; so does closing the connection.

**A cluster's members** (version 11, PLAN.md §M17.5 R4c;
`nucleus_wire::cluster`). After a superuser's login a member asks
another, on a connection it keeps: `V` a vote (the database's identity,
the epoch, the candidate's name, its last commit, `u8` 1 for a pre-vote,
then the epoch of its last commit — absent from a member before
2026-12-04, whose last commit alone is then weighed; such a member
refuses the longer `V`, so a cluster is upgraded between elections)
or `U` a lease (the identity, the primary's epoch, its name). The answer
is `v`: `u8` yes or no, and the newest epoch the member knows. A server
that is no cluster's member answers `55000`.

**Pipelining.**  A client may send Queries without waiting for the
replies to those before: the server reads and answers them in order,
each as if sent alone (one that fails does not skip the next; inside a
transaction block the next ones fail as the block has).  The server
writes its replies when it has read every whole message the client sent
— Ready is flushed only when no next message is waiting in its read
buffer — so a pipeline's replies go out together.  A client keeps what
it has sent and not had answered below what the sockets' buffers hold
(the Rust driver: 32 KiB, `PIPELINE_WINDOW`), reading the replies before
sending more: else both sides can wait on writes the other is not
reading.  A pipelined statement is not a `COPY FROM STDIN` (the next
Query would be read as its data, `08P01`) nor fetched in batches.

**Streaming** (version 6).  A query's rows are sent as the executor
produces them, so a result never has to fit in the server's memory, and
an error can come after some rows (Error then ends the statement, as
above).  With a fetch size *n* > 0 (one statement only, else `42601`), the
server sends *n* rows, then `S`, and waits: `F` asks for the next batch
(of its size; 0 for the rest), `c` ends the statement there — Done counts
the rows sent — and `X` closes the connection; anything else is `08P01`
and the connection closes.  A result of exactly *n* rows ends without
`S`.  The statement holds its snapshot while it waits, and the time spent
waiting does not count toward its `statement_timeout`.  While the client
handles a batch the server makes the next: the rows after an `S` are
produced and held — up to a batch of the size last asked for — and sent
when `F` comes, or dropped on `c` (Done counts the rows sent, never those
dropped).  So an error in a row read ahead ends the statement with its
Error even when the client then sends `c`, as a sort's would have before
any row was sent.  Rows of other
statements (`RETURNING`, `SHOW`, `EXPLAIN`) are sent once the statement has
committed, so one retried after a conflict sends them once.

**Columnar results** (version 7, result format 2).  Instead of a `D` per
row, `B` batches of rows, a buffer per column, so a driver can hand a
column over without building a value per cell (as a numpy or Arrow
array).  A batch holds the fetch size's rows (the server's choice, 16384,
for 0), and with a fetch size `S` follows each batch as above; a result
without rows has none.  Its body: `u32` rows *n*, then per column a `u8`
(1: a validity bitmap follows; 0: no NULLs), the bitmap (*n* bits, least
significant first, set for a value), and the data; every bitmap, data
and offsets buffer starts at a multiple of 8 bytes from the start of the
body (zero padding before it).  The data by column type:

| Types | Data |
|-------|------|
| boolean | a `u8` (0, 1) each |
| smallint · integer, date · real | `i16` · `i32` · `f32` each (date: days since 2000-01-01) |
| bigint · timestamp, timestamptz, time · double | `i64` · `i64` (µs) · `f64` each |
| interval | 16 bytes each: `i32` months, `i32` days, `i64` µs |
| uuid | its 16 bytes each |
| vector | variable width: its components, little-endian `f32`s (4-byte aligned, read in place as floats) |
| numeric | 17 bytes each: `i128` mantissa, `u8` scale |
| anything else | variable width: *n* + 1 `u32` offsets, then the bytes value *i* takes from offset *i* to *i* + 1 — UTF-8 for text, `char(n)`, enums and unknown types; the bytes of a `bytea` and a registered type's binary form; family, mask length and address for `inet` and `cidr`; an array as a value (tag 10, as in rows) |

A NULL's slot is zeros, or empty.

A query the vectorized executor runs (a scan with filters and
projections, §8.5) hands its batches to the result as columns — the
`Sink::takes_batches` / `Sink::batch` hook, `nucleus_sql::vector::batches`
— and the server copies their typed vectors into the buffers without a
value per cell (`columnar::Builder`; the same bytes as from rows, which
other queries still give).  A million rows of three numeric columns
reach numpy in 92 ms from a row table and 51 ms from a column table (262
and 241 ms through rows).  The test kit's scripts run once with their
results taken this way.

**COPY FROM STDIN** (version 7).  The statement answers `I` with the
columns it takes; the client sends `d` (text or CSV bytes, split
anyhow) or `B` (batches of rows in the columnar layout above, of the
columns `I` named: each value of its column's type) messages, then `e` —
or `f` to give up — and the statement ends as any (`K COPY n`, or `E`).
If it fails before `e`, the server reads and drops the client's data up
to `e` or `f` before Error.  A query without data to send (a plain
Query) answers `I` with `f`.  Transactions are SQL (`BEGIN`, `COMMIT`, `ROLLBACK`), as in
§8.7; outside a block every statement commits on its own.

**Versions.**  2 adds registered types (`uuid`, a module's type): tag 11
below.  3 adds tags 12–20, §M14.26's types.  4 proves the password by
SCRAM-SHA-256 instead of sending it (§M14.25).  5 adds the hint to `E`
(§8.14).  6 streams results and fetches them in batches (`Q`'s fetch
size, `S`, `F`, `c`; §M14.11).  7 adds the columnar result format (`B`)
and `COPY FROM STDIN` (`I`, `d`, `e`, `f`).  8 subject keys (`k`), 9
requests on documents (`O`), 10 waits on streams (`w`), 11 replication
(`L`).  An older client gets what
its version knows — registered types as text before 2; before 3,
`smallint` and `integer` as `bigint` (tag 2), `real` as a double (tag 3),
`bytea`, `time`, `char(n)`, `inet`, `cidr` and enums as text — so older
drivers keep working.  A `record` (a row value, `ROW(…)`) is text in
every version, as PostgreSQL writes it: `(1,"a b",)`.

**Types** (in Columns): a `u8` tag — 0 unknown (sent as text), 1 boolean,
2 bigint, 3 double precision, 4 text, 5 numeric, 6 date, 7 timestamp, 8
timestamptz, 9 interval, 10 array followed by the element's tag, 11 a
registered type followed by its name (a string: `uuid`); version 3: 12
smallint, 13 integer, 14 real, 15 bytea, 16 time, 17 `char(n)`, 18 inet,
19 cidr, 20 an enum followed by its name.

**Values** (in Rows and parameters): a `u8` tag, then:

| Tag | Value | Payload |
|-----|-------|---------|
| 0 | NULL | — |
| 1 | boolean | `u8` 0 or 1 |
| 2 | bigint | `i64` |
| 3 | double precision (and, for now, real) | `f64` (IEEE 754 bits) |
| 4 | text | string |
| 5 | numeric | `i128` mantissa (16 bytes, two's complement), `u8` scale: value = mantissa × 10^-scale |
| 6 | date | `i32` days since 2000-01-01 |
| 7 | timestamp | `i64` µs since 2000-01-01 00:00 |
| 8 | timestamptz | `i64` µs since 2000-01-01 00:00 UTC |
| 9 | interval | `i32` months, `i32` days, `i64` µs |
| 10 | array | `u32` count, then each element as a value |
| 11 | a registered type (version 2) | string type name, `u32` length, the value's binary (canonical) form — or the form the type sends instead (`Type::wire_output`): `json`'s text, which every language parses — for `uuid` its 16 bytes, for `vector` its components as little-endian `f32`s, for `sparsevec` its dimensions and non-zero count, positions and values (§8.1) |
| 12 | smallint (version 3) | `i16` |
| 13 | integer (version 3) | `i32` |
| 14 | real (version 3) | `f32` (IEEE 754 bits) |
| 15 | bytea (version 3) | `u32` length, the bytes |
| 16 | time (version 3) | `i64` µs since midnight (`0` – `86 400 000 000`) |
| 18, 19 | inet, cidr (version 3) | `u8` family (4 or 6), `u8` mask length, the address (4 or 16 bytes, network order) |

A `char(n)` value and an enum's are text (tag 4): their column types say
what they are.  An integer goes as the column's width (a `bigint`, or an
expression's integer of no column, as tag 2); a parameter may use any
integer tag.

Tags 0–10 are the tags of the storage's row encoding version 1 (§8.1), but
the protocol's encoding is its own (`native::wire_value`, `parameter`):
the storage may store a value differently without the protocol
changing.  A cidr parameter with host bits set is refused (`22P02`).  A registered type's carries its name instead
of its id, so drivers need no table of ids.  A tag-11 parameter of a type
the server does not know is refused (`42704`); one the type's check refuses is refused with
the check's SQLSTATE (`22000` for a sparse vector's position past its dimensions), and one
the check accepts is kept as it reads back — a sparse vector's positions in order, its zeros
dropped — so equal values have equal bytes.  With result format 1 (text) every non-NULL value is
sent as text (tag 4), rendered as `ncsql` prints it.  Parameters are
converted to the type their place needs (a text parameter is parsed, as an
untyped literal would be).

## 11. Drivers (`drivers/`)

**Rust:** `nucleus-client` (`crates/client`, no dependencies).
It speaks protocol version 15: `Client::replicate(slot, start)` turns a
connection into a replica's `ReplicationStream` (`receive`, `applied`),
which the server's replicas use (§9 "Read replicas"; 13 adds the routes
`r` to the stream, 14 the branches `b`, 15 each branch's own `n`); the
other drivers need nothing of 11, 13, 14 or 15.
`Client::connect(Config)` (defaults: `127.0.0.1:20035`, user, password and
database `nucleus`), `execute(sql, params) -> Reply` (columns, rows,
command, count), `rows(sql, params)`, `query(sql, params, Format)` for
several statements or text results, `cursor(sql, params, fetch)` — an
iterator over a result as it arrives, `fetch` rows at a time (0: 1000);
`columns()`, `command()`, `close()`, and dropped early it stops the
statement — `batches(sql, params, rows)`, the same in columnar batches
(`Batch`: `rows()`, `column(i)` — a `ColumnBatch` with its validity
bitmap and `ColumnData`, typed vectors `I32`, `I64`, `F64`, …, or offsets
and bytes; `i32s()`, `i64s()`, `f64s()`, `str(row)`, `is_null(row)` —
and `value(row, col)`), `copy_in(sql, reader)` (`COPY … FROM STDIN`
with text or CSV from any `Read`) and `copy_rows(sql, rows)` (rows sent
as columnar batches, each value fitted to its column's type; a value
that does not fit is `Error::Value`), `pipeline(&[(sql, params)])` —
statements sent without waiting for each reply (§10, *Pipelining*), each
one's result or error in its place —, `status()`, `close()`.  `Value` covers
every nucleus type (`SmallInt(i16)`, `Integer(i32)`, `Int(i64)`,
`Real(f32)`, `Float(f64)`, numeric as mantissa and scale, `Bytes`,
dates and timestamps as days and µs since 2000-01-01, `Time` as µs since
midnight, intervals, `Inet` / `Cidr { addr: IpAddr, bits }`, arrays,
`Uuid([u8; 16])`, `Vector(Vec<f32>)` (also from `Vec<f32>` and
`&[f32]`), `SparseVector { dims, indices, values }` (positions from 0,
ascending; every driver has a type of its own for it), `Json(String)`
(its text; columns `Type::Json`), `Other {
type_name, bytes }` for another registered type; `char(n)` and enum values as text, their columns typed `Char` and
`Enum(name)`) with `From` conversions for parameters.
`collection(name)` (version 9, §10 *Documents*): a collection's
documents by MongoDB's requests, in the session's transaction —
`find(filter, &FindOptions { projection, sort, skip, limit })` and
`find_one(filter)` (documents as JSON texts), `count(filter)`,
`insert_one(doc)` / `insert_many(&[doc])` (their `_id`s),
`update_one` / `update_many(filter, update, upsert)` and
`replace_one(filter, doc, upsert)` (`UpdateResult { matched, modified,
upserted_id }`), `delete_one` / `delete_many(filter)` (the count); JSON
texts in, `""` an empty filter.  Every driver has it, a thin layer
over `O` with the same names in its language's case (Python
`Collection`, dicts in and out, a sort as `(field, 1 | -1)` pairs too;
JavaScript `Collection`, objects; Java and Swift `DocumentCollection` —
`Collection` is the standard library's —, C++ `nucleus::Collection`,
JSON texts; C `nc_document` with an `nc_document_request`), and the
same conformance case (`documents`: every request, the `22023`s, a
transaction with a table rolled back and committed).
`stream_of(name)` (version 10, §8.43): a stream's entries — `append`
(an `INSERT` of the columns given), `consume(group, limit)` (`CONSUME`,
in the session's transaction), `position(group)`, `wait(after,
timeout_ms)` (the `w` message; `Client::wait_stream` for a stream by
name), and `process(group, limit, timeout_ms, work)`: one batch exactly
once — `BEGIN`, the group's next entries (waiting for one when there is
none), `work` doing its writes on the same connection, `COMMIT` with
the position; a `40001` (another consumer of the group took the same
entries) runs it again, `work`'s error rolls all back and is returned;
the entries processed (0: none in time).  Every driver has it with the
same names in its language's case (Python and JavaScript `stream_of` /
`streamOf` — `stream` is their streamed results' —, entries as dicts and
objects; Java `streamOf`, its wait `await`; C `nc_wait_stream` and
`nc_stream_process`, the work a callback returning 0 to commit; C++
and Swift `stream_of` / `streamOf`), and the same conformance case
(`streams`: appends, three batches, a wait run out, the work failing,
another group, a stream not there).  Every driver
speaks protocol version 7 — results read as they arrive, a batch at a
time (Rust `Client::cursor`, Python `Connection.stream` and a lazy DB-API
cursor, JavaScript `Client.stream` with `for await`, Java
`NucleusClient.cursor`, C `nc_cursor_open` / `nc_cursor_next`, C++
`Connection::cursor`; closing one early, or the next query, stops the
statement), and columnar, a buffer per column read in place (`batches`
in each: Rust typed vectors; Python numpy arrays — `to_numpy()`, fixed
widths without a copy, NULLs masked, a `vector` column an `(n, d)`
`float32` array when its vectors share a dimension — Arrow arrays
(`vector` as `fixed_size_list<float32>`), and whole results
as `numpy`, `arrow`, `pandas`, `polars`; JavaScript typed arrays; Java
`IntBuffer`, `LongBuffer`, `DoubleBuffer` views; C and C++ pointers into
the batch), and bulk load through `COPY … FROM STDIN` (§8.7): text or
CSV in each (Rust `copy_in`, Python `Connection.copy`, JavaScript
`Client.copy`, Java `copy`, C `nc_copy` / `nc_copy_start` /
`nc_copy_write` / `nc_copy_end`, C++ `Connection::copy`) and rows or
columns as columnar batches (Rust `copy_rows`; Python
`Connection.load` — a pandas DataFrame, a pyarrow Table, a dict of
columns or rows, numpy columns without a Python object per value;
JavaScript `Client.load` — typed arrays sent as they are; Java `load` —
primitive arrays likewise), pipelines (§10, *Pipelining*: Rust
`Client::pipeline`, Python `Connection.pipeline`, JavaScript
`Client.pipeline`, Java `pipeline`, C `nc_pipeline`, C++
`Connection::pipeline` — each statement's result or error in its place)
and a statement for many rows of parameters (`execute_many`; JavaScript
and Java `executeMany`; Python's DB-API `executemany`): pipelined, all or
none — outside a transaction block in one of their own, so one commit
for all — errors with their hint (`ServerError::hint`,
Python's `.hint`, JavaScript's `hint`, Java's `hint()`, C's
`nc_error.hint`, C++'s `hint()`) — and logs in by SCRAM-SHA-256 (the C driver with
its own SHA-256, HMAC, PBKDF2 and base64; the others with their
platform's).  **TLS** in each: the server's certificate checked against
the platform's CA certificates (Rust: Mozilla's, through the `tls`
module) or a CA file of one's own, and the host name; or unverified
(encrypted, not authenticated).  Rust: `Config::tls` with
`nucleus_tls::ClientTls::{new, with_ca_file, without_verification}`
(the client crate names only the `nucleus_client::Tls` interface); C:
`cfg.tls`, `cfg.tls_ca`, `cfg.tls_no_verify` in a build with
`NC_WITH_OPENSSL` (`make TLS=openssl`; `nc_tls_supported()`), C++ the
same fields on `nucleus::Config`; Python `connect(tls=True, tls_ca=…,
tls_verify=False)` (`ssl`); JavaScript `{ tls, tlsCa, tlsVerify }`
(`node:tls`); Java `Config.tls(true)`, `tlsCa(path)`, `tlsVerify(false)`
(JSSE).  A client certificate (mutual TLS): Rust
`ClientTls::with_client_certificate_files`, C / C++ `tls_cert`,
`tls_key`, Python `tls_cert=`, `tls_key=`, JavaScript `tlsCert`,
`tlsKey`, Java `tlsCertificate(cert, key)` (a PKCS #8 key); `ncsql
--tls-cert <pem> --tls-key <pem>`.  An identity token (OAUTHBEARER) instead
of the password: Rust `Config::token`, C / C++ `token`, Python `token=`,
JavaScript `token`, Java `Config.token(…)`, `ncsql --token` or `NCTOKEN`.
Every driver answers PLAIN (a directory's password) and only over TLS.

**C:** `drivers/c` (`nucleus.h`, `nucleus.c`; C99, POSIX sockets or
Winsock).  `nc_connect(&cfg, &err)`, `nc_query(conn, sql, params, n, &err)`
(the last statement's result, or NULL with the SQLSTATE in `err`),
accessors (`nc_rows`, `nc_value_at`, `nc_column_type`, `nc_command`,
`nc_count`), `nc_format` (text as `ncsql` prints it), value constructors
(`nc_int`, `nc_text`, `nc_numeric`, `nc_date`, `nc_array`, `nc_uuid_value`,
`nc_vector`, `nc_sparsevec`, `nc_ext`, `nc_smallint`, `nc_integer`, `nc_real`, `nc_bytea`, `nc_time`,
`nc_inet`, `nc_cidr`, …), `nc_uuid_parse`, `nc_inet_parse`,
`nc_result_free`, `nc_close`; `nc_connect_io(&cfg, &io, &err)` logs in
over a transport of the caller's (`nc_io`: `send`, `recv`, `close` and
their context) — the embedded edition's session on iOS.  `uuid` is `NC_UUID` (an `nc_uuid` of 16
bytes), `vector` `NC_VECTOR` (`as.vector`: a `float` pointer and the
dimensions; in a batch the column's bytes are the floats), `sparsevec`
`NC_SPARSEVEC` (`as.sparse`: the dimensions, the positions from 0 and
the values, their count), `json` `NC_JSON` (its text in `as.text`;
`nc_json(text)` sends one), another registered type `NC_EXT` (name and bytes;
`nc_column_type_name`); `NC_SMALLINT` / `NC_INTEGER` in `as.integer`,
`NC_REAL` in `as.real4`, `NC_BYTEA` a pointer and length, `NC_TIME` µs
since midnight, `NC_INET` / `NC_CIDR` a family, mask length and address;
`NC_CHAR` and `NC_ENUM` columns (an enum's name by
`nc_column_type_name`) hold `NC_TEXT` values.  Results own their values.

**C++:** `drivers/cpp/nucleus.hpp`, header-only C++17 over the C driver:
`nucleus::Connection` (RAII, movable), `query(sql, {params})` → `Result`,
`transaction(fn)`, `nucleus::Error` with `code()`; `nucleus::Value` is a
`std::variant` (NULL, bool, int64, double, string, `Numeric`, `Date`,
`Timestamp`, `TimestampTz`, `Interval`, `Array`, `Uuid`, `Ext`,
`SmallInt`, `Integer`, `Real`, `Bytes`, `Time`, `Inet`, `Cidr` — the last
seven wrappers, so an `int` literal stays a bigint parameter —, and
`Vector`, a `std::vector<float>`, `SparseVector` — dimensions,
positions from 0, values — and `Json`, its text).

**Python:** `drivers/python`, package `nucleus` (pure Python 3.8+).
`nucleus.connect()`, `conn.execute(sql, params)` → `Result` (`rows`,
`records()`, `columns`, `command`, `count`), `conn.query` for several
statements, `with conn.transaction():`, DB-API cursors; values as `bool`,
`int`, `float` (a real by its shortest digits), `Decimal`, `str`, `bytes`,
`date`, `time` (24:00:00 as `time.max`), `datetime` (naive / UTC),
`Interval`, `ipaddress` interfaces (inet) and networks (cidr),
`uuid.UUID`, `list`, a vector as an `array('f')` (sent from one or from
a one-dimensional float32 numpy array), `nucleus.SparseVector` (`dims`,
`indices` from 0, `values`; `SparseVector.of(dict, dims)`), json as
what `json.loads` makes (a `dict` parameter is json; `nucleus.Json(x)`
sends a list or a string as json; Arrow: `string`), `nucleus.Ext`
(another registered type); errors are `nucleus.Error` subclasses by SQLSTATE class
(`IntegrityError` for 23, `ProgrammingError` for 42, …).

**JavaScript / TypeScript:** `drivers/js`, package `nucleus-db` (Node;
TypeScript source that Node 22.6+ runs directly, `npm run build` for
`dist/`).  `await connect()`, `query(sql, params)` → `Result`, `queryAll`,
`transaction(fn)`; queries on one connection are queued.  Values: integers
and reals as `number` (`bigint` beyond 2^53; a real by its shortest
digits), `Decimal` (exact, with `parse` / `toString`), `Buffer` (bytea),
`Date` for dates and timestamps (UTC; millisecond precision when read),
`Time`, `Interval`, `Inet` / `Cidr`, uuid as its canonical string, a
vector as a `Float32Array`, `SparseVector` (`dims`, `indices` from 0,
`values`; `SparseVector.of(map, dims)`), json as what `JSON.parse`
makes (a plain object parameter is json; `new Json(x)` sends an array or
a string as json), `Ext` (another registered type), arrays, `null`; errors are `NucleusError` with `code`.

**Java:** `drivers/java`, package `io.github.davidsarosi92.nucleus` (Java
17+, `javac` or Maven).  `NucleusClient.connect(new Config())`,
`query(sql, params...)` → `Result` (`rows()`, `records()`), `queryAll`,
`transaction(fn)`, `NucleusException` with `code()`; values as `Boolean`,
`Short`, `Integer`, `Long`, `Float`, `Double`, `BigDecimal`, `String`,
`byte[]`, `LocalDate`, `LocalTime`, `LocalDateTime`, `OffsetDateTime`
(UTC), `Interval`, `Inet` / `Cidr` (over `InetAddress`), `UUID`,
`float[]` (a vector; a column of them in `load` as `float[][]`),
`SparseVector` (dimensions, positions from 0, values;
`SparseVector.of(map, dims)`), `Json` (its text: the driver brings no
JSON library), `Ext` (another registered type), `List`.
`NucleusClient.connect(in, out, transport, config)` logs in over a pair
of streams of the caller's (the embedded edition's session on Android).
The driver uses no API newer than Android 8 (API 26) has.

**Swift:** `drivers/swift`, a Swift package (iOS 15+, macOS 12+; Linux)
over the C driver, compiled as it is (`CNucleus`).  Product `Nucleus`:
`Connection.connect(host:port:user:password:database:clientName:token:)`,
`query(sql, params)` → `QueryResult` (`columns`, `rows` — a `Row` by
position or by name —, `command`, `count`), `execute`, `executeMany`,
`pipeline([Statement])` (each a `Result<QueryResult, NucleusError>`),
`cursor(sql, params, fetch:)` (`next()`, `all()`, `close()`),
`copy(sql, data:)` / `copy(sql, text:)`, `transaction { … }`, `status`,
`serverVersion`, `close()`; `NucleusError` with `code`, `message`,
`hint`.  `Value` is an enum (with literals): `null`, `bool`, `int`
(Int64), `int32`, `int16`, `double`, `float`, `text`, `numeric`
(`Numeric`, its exact text), `bytes` (`Data`), `date(year:month:day:)`,
`time` (µs), `timestamp` / `timestamptz` (`Date`), `interval(months:days:micros:)`,
`uuid` (`UUID`), `inet`, `cidr`, `array`, `vector` (`[Float]`),
`sparsevec(dimensions:indices:values:)`, `json` (its text, for
`JSONDecoder`), `ext(type:data:)`.  No TLS in
this build of the C driver.  Product `NucleusEmbedded` (when
`NucleusEmbedded.xcframework` is there): see *On phones* below.

**Dart and Flutter:** `drivers/dart`, the package `nucleus_db` (Dart
3.10+, no dependencies; §M14.36 DF1) — the protocol written in Dart, not
over another driver, so it runs wherever Dart does (the Dart VM, Flutter
on Android, iOS, macOS, Windows, Linux).  `connect(ConnectOptions(…))`
over TCP, TLS (`tls`, `tlsCa`, `tlsVerify`, a client certificate
`tlsCert`/`tlsKey`), a Unix socket (a host starting with `/`) or a
WebSocket (`webSocket: 'wss://…/ncp'`, the login in the URL if given);
SCRAM-SHA-256, bound to the TLS session over TLS, or a bearer `token`.
`query`, `queryAll`, `queryText` (values as text, with the error that
stopped the script), `cursor` (`next`, `all`, `stream`, `close`; a call
made while one is open skips its rows), `pipeline([Statement])` (each a
`Result` or a `NucleusError`), `executeMany`, `copy` (a `String`, bytes
or a `Stream` of chunks), `transaction`, `collection`, `streamOf`,
`queueOf`, `subscribe`, `waitStream`, `waitCommit`, subject keys,
memories, `sync`; `status`, `role`, `lastCommit`.  Values: `int` (on
the web a `BigInt` past 2^53), `double` (a real as its shortest
digits), `Decimal`, `String`, `Uint8List`, `DateTime` (UTC; a parameter
is a timestamptz), `Time`, `Interval`, `Inet`, `Cidr`, `Uuid`,
`Float32List` (vector), `SparseVector`, json as `jsonDecode` makes it (a
`Map` parameter is json; `Json(x)`, `Json.text(s)`), `List`, `Ext`.
SHA-256/384/512, HMAC, PBKDF2 and XChaCha20-Poly1305 are written in the
package from their RFCs (Dart's SDK has none); 64-bit integers are read
as two 32-bit halves, so the code also compiles to JavaScript (the web,
DF5).  The embedded engine through FFI, the web, and Hive-like boxes
are DF2–DF7.

**In the process (the embedded edition, §M14.23).**  `editions/embedded`
(`nucleus-embedded`) is the engine as a library: `Database::open(path,
options)` opens a database in directory `path` (made if missing) or, for
`":memory:"`, a new one on `MemoryPlatform` (§3.6); `options` is
`"cache=64MB; sync=full; wal=minimal"` (`cache`, `sync` `ordered` /
`full`, `wal` `minimal` / `full`, `history` — how long every snapshot
stays readable for `AS OF` and branches of the past, `1h`, none by
default, as the server's `--history`; `upgrade`, `upgrade-backup`,
`upgrade-backup-keep` as the server's flags, §6.3; in memory the page cache keeps the
file's default, 128 MiB, and checkpoints come after 16 MiB of WAL).  It
runs what `nucleus server` runs beside the sessions — the maintenance
thread (`nucleus_server::maintain_until`) and the embedding columns'
worker — and `connect()` starts a session: the nucleus protocol's own
server (`handle_native_stream`, with `Trust`: no login, the session is
the user its Hello names; the directory's permissions guard the data)
on a thread of its own, its bytes through two pipes in the process
(each holds 4 MiB before its writer waits; a reader spins 50 µs before
it sleeps).  So every driver's protocol code runs unchanged over it:
one API for a server and for a database in the process.  A directory
this process has open already is shared (`open` again returns it; the
last `close` closes it); another process's is refused by its lock.
`close` ends the sessions (each after its statement), stops the
background threads (`Stop`, `embedding::stop`), checkpoints and frees
the directory.  The registry is the engine's plus the `embeddings` and
`local-models` modules (features of the same names, on by default).
The C API (`include/nucleus_embedded.h`): `nce_open(path, options,
&error)`, `nce_connect(db, &error)`, `nce_send(c, buf, len)`,
`nce_recv(c, buf, cap, timeout_ms)` (bytes; 0 at the end; -1 when the
time ran out), `nce_end(c)` (ends the session without freeing it — the
one call another thread may make on a connection while one reads),
`nce_disconnect(c)`, `nce_close(db, &error)`, `nce_free_error`,
`nce_version`.  Rust programs use `Database` directly, or
`nucleus_client::Client::over(Box::new(db.connect()?), config)`.

Python: `nucleus.connect("file:app.db")` (options as parameters,
`file:app.db?cache=64MB`, or `options=`), `nucleus.connect(":memory:")`
or `nucleus.open(path, options)` — a `Connection` that closes its
database with it — and `nucleus.Database(path, options)` with
`connect(user=…)` for several sessions on one (a `:memory:` database is
one per `Database`).  The library is loaded with `ctypes` (each call
releases the GIL) from `NUCLEUS_EMBEDDED_LIB` or beside the package;
`drivers/python/build_wheel.py <library>` makes the wheel for this
platform, `py3-none-<platform>`, one for every Python 3.  JavaScript:
`await connect("file:app.db")`, `connect(":memory:")`, or
`Database.open(path, options)` with `connect({ user })` and `close()`;
the session is a `Duplex` over the Node-API addon `native/addon.c`
(linked with the engine into one `nucleus.node` by `native/build.sh`),
which reads each session on a thread of its own and hands its bytes to
the event loop through a thread-safe function (16 chunks queued at
most: then the session waits, a socket's backpressure).  The addon is
looked for in `NUCLEUS_EMBEDDED_ADDON`, the package
`nucleus-db-<platform>-<arch>`, then `native/<platform>-<arch>/`.  Bun
and Deno load Node-API addons too (CI runs the example under both).  Both drivers also take
`"nucleus://user:password@host:port/database?tls=true&tls_ca=…"` for a
server, so a program moves between the two by its connection string
alone (`examples/python/anywhere.py`, `examples/js/anywhere.ts`).
JavaScript also takes `"ws://user:password@host:20039/ncp?database=…"`
(or `wss://`): a server's `web` front end over the platform's WebSocket
(§9; `openWebSocket`, `ConnectOptions.webSocket`) — in Node 22+, Deno,
Bun, and through the browser's entry, where it is the only way to a
server — and `"http://user:password@host:20039/ncp"` (or `https://`), a
request at a time with `fetch` (`openHttp`, `ConnectOptions.http`): what
the client sends in one turn of the event loop is one request (a
pipeline, `executeMany`, `BEGIN; …; COMMIT` in one query each one), and
`connect` makes an empty one to check the login.  Each request is a
session of its own, so a transaction cannot span two: after a request
that left one open (rolled back with it), the next is refused (`25000`)
rather than run outside it; `subscribe` is refused (`0A000`: a live query
needs a connection that stays open).

**In the browser (the edition in WebAssembly, §M14.23).**  The embedded
edition builds for `wasm32-wasip1` without the model modules
(`drivers/js/wasm/build.sh` → `drivers/js/wasm/nucleus.wasm`).  There are
no threads there: a statement's workers are 1 (`budget::workers`), the
engine starts no background thread, and sessions are *stepped* —
`nucleus_server::Exchange`, the nucleus protocol's server driven by the
bytes given to it (`Database::exchange`; C `nce_exchange`, `nce_feed`,
`nce_exchange_ended`, `nce_exchange_free`): each `feed` runs the whole
messages it has and returns the reply.  Nothing can wait mid-statement,
so in a stepped session a `COPY`'s data comes with the `COPY` (one
without fails, `57014`; data after it is dropped), a fetch's batches
follow one another without an `S` to answer, and one statement's reply
holds at most 256 MB (`54000`).  A directory is kept in a pool of slots
(§3.7) that the host provides as imports (`nucleus_slots`), one pool per
instance; besides those the module imports fifteen WASI functions
(clocks, randomness, the console; no files).  The JavaScript driver's
browser entry, `drivers/js/src/browser.ts` (the package's `browser`
export), has the same `connect` and `Client`: `connect("file:app.db")`
keeps the database in OPFS (directory `.nucleus` of the origin's,
`OpfsSlots`), `connect(":memory:")` in memory; `nucleus://` is refused.
In a page the engine runs in a module worker (`worker.js`), reached by
messages; in a worker, and in Node, Bun and Deno, on the calling thread
(`LocalBackend`; in Node the pool is a directory of files, `NUCLEUS_POOL`
or `.nucleus`).  Its socket (`Session`) sends what the client wrote in
one turn of the event loop as one `feed`, and the client is *eager*
there: `copy` and `load` send the data with the `COPY` (`load` learns
the columns' types from a `LIMIT 0` query first), and no `F` answers a
batch.  The driver's protocol code has no Node imports (`core.ts`;
`bytes.ts` is Node's `Buffer` or, without one, a `Uint8Array` with the
part of its interface the driver uses; SCRAM is WebCrypto's), so
`index.ts` (Node's sockets, the addon) and `browser.ts` share it.
`queryText(sql)` (every edition) runs a script of statements with the
values as the server writes them (`query`'s text format) — every
statement's `Result` and the first error beside them, not thrown — for
tools that show what a database says, as the console does.

**The playground** (`playground/`, §M14.17 E4): the web console's page
(its HTML, style and script from `modules/console/src/web/`, not a copy)
on the browser edition — `start.js` opens `connect(":memory:", {options:
"history=1h"})` (`?keep`: `file:playground`, kept in OPFS) and gives the
page a backend answering as the server's console API would, through
`queryText`.  Its tour is the tutorial (§M14.17 E5, below).  Served from
the repository's root it works as is (`node playground/test.mjs
--serve`); `playground/build.sh <out>` copies what it loads, in the same
layout, for any static host (8 MB, nearly all the engine).
`playground/test.mjs` runs it in headless Chrome — the engine started, a
query, every step of the tour through its button — in
`driver-tests.sh js-wasm`.

**The tutorial** (`docs/tutorial.sql`, §M14.17 E5): a guided tour of 15
steps — a table and its constraints, rows from `generate_series`, joins
and aggregates, `EXPLAIN ANALYZE`, `ANALYZE QUERY`'s findings, the index
they ask for and the plan again, JSON, vectors and hnsw, text search, a
property graph (GraphRAG: the nearest note by its vector, the notes
linked to it by `MATCH`; PageRank, §M17 GR4),
a transaction, time travel, a branch, the catalog.  A step is a line
`-- ## Title`, its text in the comment lines after it (`--` alone between
paragraphs) and then its SQL; the file also runs whole (`nucleus sql
:memory: < docs/tutorial.sql`, the time-travel step aside: it needs a
history).  `the_tutorial_runs` (`editions/embedded/tests`) runs every
step on a database in memory with an hour of history; the playground
test runs them in the page.

**On phones (iOS and Android, §M14.23).**  The embedded edition without
the model modules, linked into the app (whole-program optimization, one
codegen unit), its sessions over the C API's `nce_send` / `nce_recv` on a
thread each, as in Python and Node.  *iOS:*
`drivers/swift/build-xcframework.sh` (`ARCHS`, default `arm64 x86_64`)
builds the static library for `aarch64-apple-ios`, the simulator and
macOS into `NucleusEmbedded.xcframework` (headers as module
`NucleusEmbeddedC`, which links `iconv`), and the Swift package then has
product `NucleusEmbedded`: `Database.open(path, options:)` (a directory,
or `":memory:"`), `Database.open(named:)` (directory
`Application Support/nucleus/<name>` — kept and backed up, unlike
`Caches`), `connect(user:database:clientName:)` → the same `Connection`
(the C driver's `nc_connect_io` over the session), `close()`,
`Database.engineVersion`.  Syncs flush the drive's cache
(`F_FULLFSYNC`, §3).  *Android:* `drivers/android/build-native.sh`
(`ABIS`, default `arm64-v8a x86_64`; the NDK's clang, API 26) links the
static library with the JNI glue (`nucleus/src/main/cpp/nucleus_android.c`,
which throws `IOException` on a failure) into
`libnucleus_android.so`, exporting only the `Java_*` functions (the
linker drops what they do not reach) and aligned for 16 KB pages; the
Gradle project `drivers/android` builds the library `:nucleus` (an AAR:
the Java driver's sources and Kotlin's `Database`) from them.
`Database.open(path, options)`, `Database.open(context, name)`
(directory `files/nucleus/<name>` of the app's), `connect(user,
database)` → the Java driver's `NucleusClient` over the session's
streams, `close()` (`AutoCloseable`), `Database.engineVersion`.  Each
build checks the size budget (arm64: 13 MiB on Android, 12 MiB on iOS; what the engine adds to
an app: on iOS a program using the C API linked as an app is and
stripped; on Android the `.so`).

**Client-side encrypted columns** (§M14.30 K5, `columns.rs`).  A
column the driver encrypts before sending and decrypts after reading:
the server stores `bytea` ciphertext and never holds the key.  One
format, every driver's (format 1; `drivers/encrypted-columns.txt` holds
its test vectors, which each driver's tests check):
- *keys* — from a 32-byte master key the application keeps (a KMS's, a
  keychain's: never the database's) and a name it gives the column
  (`users.email`): `HMAC-SHA-256(master, "nucleus column 1 encrypt\0" ‖
  name)` encrypts, `HMAC-SHA-256(master, "nucleus column 1 index\0" ‖
  name)` makes blind indexes;
- *a value* — a type byte (0 bytes, 1 text in UTF-8, 2 an integer: 8
  bytes little-endian) and its bytes;
- *ciphertext* — the byte 1, a random 24-byte nonce, XChaCha20-Poly1305
  (draft-irtf-cfrg-xchacha: HChaCha20 then RFC 8439's AEAD) of the value
  with the byte 1 authenticated beside it: 41 bytes more than the value;
- *blind index* — the first 16 bytes of HMAC-SHA-256 of the value under
  the index key: stored in a column of its own (`email_index bytea`,
  indexed), so `WHERE email_index = $1` with the value's index finds its
  rows.  Equality is all that can be asked; nothing else is, by design.

XChaCha20-Poly1305 because every driver carries it without a library,
constant-time in plain code, and its nonce is long enough to draw at
random for every value under one key.  What stays visible: a value's
length, and through the blind index which rows hold equal values and how
often — a column of few distinct values (a flag, a country) is given
away by its frequencies, so such a column gets no index.  A vector the
server computes from a text (`embed`, §8.26) gives much of the text away
(inversion attacks): such a column is not zero-knowledge.  Each driver
carries it, written in its own language (`drivers/README.md` lists the
calls): Rust `ColumnKey::new(&master, "users.email")`, then `encrypt(v)`
(a `Value::Bytes` to send), `blind_index(v)`, `decrypt_value(&row[i])`
(a `Plain`: `Bytes`, `Text`, `Int`); C `nc_column_key_init`,
`nc_encrypt`, `nc_blind_index`, `nc_decrypt` (C++ and Swift over them);
Python `nucleus.columns.ColumnKey`; JavaScript `await
ColumnKey.create(…)` (`blindIndex` async: WebCrypto's HMAC); Java
`ColumnKey`.  Each one's tests check the vectors, send a column through
the server and find it by its blind index; the Rust test also searches
the server's files for the planted plaintext.  Every driver speaks
protocol version 8: `present_subject_key` / `hold_subject_key` (§8.40)
in each, tested with a sealed table on the test server.

**Tests and examples.**  Every driver has the same conformance cases
(each type both ways, NULL and arrays, text parameters, errors and their
SQLSTATE, transactions, a wrong password, TLS verified, unverified and
refused for an unknown CA, a login by client certificate, and one by a
test issuer's token — `scripts/fixtures/oidc`, whose key was thrown away
once the token was made — and by a directory's password,
`scripts/fake-ldap.py`, over TLS and refused without), and `examples/<language>/` has the same
quickstart in each.  `scripts/driver-tests.sh <nucleus binary>
[languages]` starts a server on a free port — with TLS, from a CA and a
certificate it makes with `openssl`, when that is installed — and runs
them all; the CI job `drivers` does so on Linux.  `python-embedded`
and `js-embedded` run the Python and JavaScript suites again on a
database in their own process (`NUCLEUS_URL=file:…`; the login tests
skipped) and the `anywhere` examples in a directory, in memory and
against the server; `editions/embedded/tests` runs the slt suite there
(each script on a new `:memory:` database through `Client::over`).
`swift` runs the Swift package's suite and its quickstart.  CI's `ios`
job builds the XCFramework, runs the Swift suite on macOS and on the iOS
simulator (the conformance cases on a database in the process, in
memory and in a directory) and `examples/ios/run.sh` (the Notes app
launched twice: the second finds the first one's notes); its `android`
job builds the native libraries and on an emulator runs the library's
tests (the Java driver's conformance cases on a database in the app) and
`examples/android/run.sh` likewise.  The engine's own suites run on the
phones' targets too, with a runner: `xcrun simctl spawn <device>` for
`aarch64-apple-ios-sim`, `scripts/adb-run.sh` for Android.  `scripts/psql-smoke.sh`
checks `psql` with and without TLS.

## 12. Change log

- **2026-12-04 — merges in place (§M19 R6b, §6.7):** a merge names the
  frozen right-hand range, its keys taken over where they lie once every
  member applied the freeze; snapshots made only when sent; members a
  snapshot replaces removed when it is installed.
- **2026-12-04 — Raft ranges on the storage engine (§M19 R6a, §6.7):** a
  node's ranges share its store (`nucleus_kv::Database`), their state
  beside their keys under `00 27 <id>`; an entry applied in one
  transaction; snapshots read from and installed into the store; the
  log and the store reconciled at start; the store checked after every
  restart; 5,000 seeds with crashes between the two.
- **2026-12-04 — §M19 R5c (§6.7):** a new range's leader at once
  (eager election, no promise for members that gave none), clients told
  when a member is removed, snapshots checked on both sides' futures;
  splits 7 ms, merges 27 ms, the slowest operation 38 ms under four
  changes a second.
- **2026-12-04 — ranges as groups (§M19 R5b, §6.7):** splits and merges
  as commands of a range's log (freeze, then merge carrying the frozen
  state), refused commands moved, tombstones, snapshots checked against
  what a node's lagging ranges will hold; a node's ranges never overlap
  (checked); 5,000 seeds with splits and merges under faults.
- **2026-12-04 — multi-raft (§M19 R5a, §6.7):** `MultiNode`, a node's
  groups in one log with one sync a round, their messages one packet a
  destination, idle groups quiesced; 1,000 quiesced groups cost what
  one does.
- **2026-12-04 — Raft reads and a linearizable KV (§M19 R4, §6.7):**
  ReadIndex by rounds of heartbeats, lease reads on a promise that
  survives restarts and raised terms, a key-value store with client
  sessions, and a linearizability checker (WGL, key by key) run over
  every simulated history.

- **2026-12-04 — Raft membership (§M19 R3, §6.7):** joint consensus
  and learners; a voter replaced (learner, caught up, swapped in) under
  the simulator's faults.
- **2026-12-04 — Raft durability (§M19 R2, §6.7):** `LogStore`, every
  group of a node in one checksummed append-only log, one write and one
  sync a round; segments rewritten whole; snapshots and log compaction,
  a snapshot sent to a member behind; the simulator's nodes on their own
  simulated disks, crashing at any operation.
- **2026-12-04 — Raft (§M19 R1, §6.7):** `nucleus-raft`, the protocol as
  a pure state machine (pre-vote, CheckQuorum, a `Ready` persisted before
  its messages go), and a deterministic simulator of nodes — delays,
  loss, duplication, partitions, pauses, crashes from one seed — checking
  Raft's safety properties after every event and convergence once
  healed.
- **2026-12-04 — ranges (§M18, §6.6):** the keyspace cut into
  logical ranges, descriptors as keys, a ranged `Kv` with its router;
  where a range may end (`KeyLayout`: units, forced boundaries),
  `ALTER TABLE … SPLIT AT` / `UNSPLIT`, `nc_catalog.ranges`; sizes
  estimated from the store's indexes (`approx_bytes`) and splits (tables
  first) and merges by size in the background; load splits — requests
  counted by each range's server, sampled while hot, cut into `k` parts
  at once by chains-on-chains partitioning; `nucleus server --ranges`
  (`--range-split`, `--range-load`, `--range-check`); the router's cost
  measured and cut to the noise on one range (a thread's view of the
  ranges checked by the store's epoch, a branch-free search over the
  ends, nothing shared written per request but a striped counter).
- **2026-12-02 — failover fixes (issue #29):** a vote given, and
  standing oneself, count as hearing a primary for a lease, so a member
  just elected is not replaced at once; a promoted replica takes writes
  only once its database shows the new epoch (a sibling asking to follow
  in between was served from a place in the wrong log); a primary that
  stops taking writes lets go of its commits waiting for replicas
  (`40003`, outcome unknown) instead of keeping them waiting for good.
- **2026-12-02 — drivers of a cluster (§M17.5 R5b–R5e):** C, C++, Swift,
  Java, Android, Python and JavaScript settle on the target among several
  servers and fail over as the Rust client does; a transaction block cut
  off by the failover has its next statement refused (`08007`); `08006`
  for a lost connection and `08001` for one not made in every driver;
  `scripts/cluster-tests.sh`.
- **2026-12-02 — clients of a cluster (§M17.5 R5a):** protocol version
  12 (the server's role in Welcome, the commit token in Ready); the Rust
  client and `nucleus sql` take several hosts and a target, find the new
  primary after a failover and keep the token (§9, §10).
- **2026-12-02 — a replica follows whichever member serves (§M17.5
  R4d):** a cluster's replica turns to the other members when its
  primary fails or refuses it; a cluster of a primary and two replicas
  starts without a witness; `--sync-replicas` waits on a replica only
  once promoted (§9).
- **2026-12-02 — automatic failover (§M17.5 R4c):** `--cluster`,
  `--lease`, `nucleus witness`: a primary writes only under a majority's
  lease, a silent primary's replica is elected (pre-vote, one vote per
  epoch) and promoted (§9, §10).
- **2026-12-02 — failover slots (§M17.5 R4b):** a replica keeps its
  primary's other slots with its own log held for them, so a promotion
  needs no seed for them; a replica of another database is refused (§9).
- **2026-12-02 — failover: epochs, `nucleus promote` (§M17.5 R4a):** a
  promoted replica is the primary of a new epoch; an older epoch's
  primary steps down, a replica past the fork is seeded again (§9, §10).
- **2026-12-02 — synchronous replication, commit tokens (§M17.5 R3):**
  `--sync-replicas k` makes a commit visible and answered once `k`
  replicas have it; `nc_last_commit()` and `nc_wait_commit(token, ms)`
  read one's own writes on a replica (§9).
- **2026-12-02 — read replicas (§M17.5 R2):** `nucleus server
  --replication` serves replicas over protocol version 11, each in a slot
  that holds its log. `--replica-of` makes a read-only replica, seeded
  from a snapshot and then following the commits at the primary's
  timestamps. It resumes where it was, and `nc_catalog.replication`
  shows both sides (§9, §10).
- **2026-12-02 — the log decoded into commits (§M17.5 R1, D25):** a
  reader of the WAL beside the writer, a hold kept through checkpoints
  and restarts, the decoder of commits (spilled transactions' intents
  gathered until their commits), where a replica starts and starts
  again (§5.4).
- **2026-11-25 — reads by key (the perf phase, steps 1–2):** the store's
  lock striped, the page table read without a lock, the root read from
  the thread's own copy (ten threads' reads by key 1.95 → 7 M a
  second); a lookup join's right side read by its whole primary key with
  a `get`, a secondary index's range without its plan (`exec::KeyLookup`),
  a get's first version found without a
  range (`BTree::seek_one`), and a pipeline with a lookup step cut into
  morsels of two leaves (`KvRead::split_points_fine`): 20,000 keys
  joined to 2,000,000 rows by primary key 46 → 24 ms on one worker, 27.5
  → 7 ms on ten, by a secondary index 52 → 38 ms on one, 28 → 13 on ten.
- **2026-11-20 — found rows looked up a group at a time (the sweep):**
  where the rows an index method finds lie far apart, `entries_at`
  looks them up `GET_MANY` at a time, their descents' cache misses
  overlapped.  json-index containment (2,000 rows of 200,000): 2,140 →
  1,930 µs (PostgreSQL 1,000, issue #10).

- **2026-11-20 — text, sparse and JSON index builds on the workers (the
  sweep):** the three builds share `build_segments` — batches of 512 to
  100,000 rows on the statement's workers, their segments merged into
  one in memory before any is written.  `USING json` over 200,000
  documents 801 → 207 ms (PostgreSQL's GIN 266); BM25 `CREATE INDEX`
  scifact 361 → 107 ms (ParadeDB 297), nfcorpus 323 → 90 (210), arguana
  273 → 137 (340).

- **2026-11-20 — counts over an index's range (the sweep):** the
  filter's conditions a secondary index's key range applies exactly are
  not checked again, and an index scan wanting no column reads no row.
  json-index, `(doc->>'score')::int BETWEEN 10 AND 12` (600 rows):
  762 → 165 µs a count (PostgreSQL's index-only scan 111).

- **2026-11-20 — filtered vector searches (the sweep):** a B-tree range
  searched among is read with its keys left escaped, and the filter's
  conditions on an integer primary key are checked on its entries
  before a distance.  SIFT-1M, `ef_search` 40: `a = 7 AND id % 10 = 3`
  462 → 266 µs a search (pgvector 215), `a = 7` 298 → 263 (353),
  `a < 10` 1410 → 990.

- **2026-11-20 — vectors loaded from their bytes (the sweep):** a
  driver's `vector` and `sparsevec` values are checked from their bytes
  (`Type::wire_input`), not formatted and parsed again; the Python
  driver's `load` sends a vector column of float32 numpy arrays as one
  block a batch.  SIFT's 900,000 vectors 15.9 → 1.46 s (pgvector's
  `COPY` of a prepared binary file 1.80).

- **2026-11-20 — exact sums' window check inlined (the sweep):** an
  addition's check that the chunks hold it is inlined, the growing
  apart: `corr` 181 → 152 ms, skewness and kurtosis 222 → 189 (issue #8
  for the rest).

- **2026-11-20 — window functions over ten million rows (the sweep):**
  frames computed where wanted, not kept (560 MB); the input's rows
  made with room for the calls' values; exact sums finished from an
  `i128`; an aggregate of one argument fed without a vector a row.
  Running sum 3302 → 1967 ms (PostgreSQL 2308), `lag` 2559 → 1961
  (2150), moving average 4896 → 4526 (8581).

- **2026-11-20 — `DISTINCT` over a primary key left out (the sweep):**
  `count(DISTINCT id)` where `id` is a scanned table's primary key of
  one column aggregates as `count(id)`: 806 → 90 ms on ten million rows
  (PostgreSQL 401), by 1000 groups 1527 → 107.

- **2026-11-20 — a load's committed intents read a leaf at a time (the
  sweep before F1's whole run):** a row table's scan over intents not
  yet vacuumed ranks them in place, a leaf's entries at a time with
  their keys left escaped (`Scan::refill_escaped_merged`), instead of
  decoding each version's key.  The statistics suite's ten million rows
  as loaded: `sum` 209 → 100 ms, `variance` 203 → 120, `corr` 248 → 163.

- **2026-11-20 — the column cache sized by the machine (the sweep before
  F1's whole run):** decoded columns are cached up to an eighth of the
  memory the process may use (at least 256 MiB) instead of a fixed 256
  MiB, less than a TPC-H SF 1 query's `lineitem` columns: a scan through
  more than the cache, run again, found none of them.  TPC-H on column
  tables, ten workers, geometric mean 0.713× (Q20 69.7 → 31.1 ms, Q6 36.4
  → 16.2, Q8 87.3 → 29.7); ClickBench on column tables 0.985×.

- **2026-11-20 — late materialization for column scans (the sweep before
  F1's whole run):** a column table's scan whose first step is a filter
  decodes the filter's columns of a segment run (a dictionary's codes
  where the filter tests its entries), tests them, and reads the other
  columns for the rows kept only — a few a value at a time
  (`segment::values_at`), more from the decoded column by their places
  — when what it spares is a column of variable length or four fixed.
  ClickBench Q23 on column tables, ten workers, 108 → 7 ms; TPC-H Q14
  and Q15 on column tables 43 → 23 and 46 → 33 ms.

- **2026-11-19 — user keys escaped a byte at a time (the sweep before
  F1's whole run):** `mvcc::escape_onto` writes a key's bytes, each zero
  followed by `FF`, into room for the worst case instead of copying the
  runs between zeros a call each (a six-integer index key 117 → 54 ns);
  the TPC-H SF 1 load 31–33 → 29 s.  Left: the vacuum after a bulk load
  (issue #4).

- **2026-11-19 — a projection moves the columns it passes on; `any_value`
  (the sweep before F1's whole run):** the row executor's projection
  moves a column it passes on as it is out of its input row at its last
  use instead of cloning it (no text copied a projection: TPC-H Q10 on
  ten workers 139.5 → 128.1 ms); the aggregate `any_value(x)`
  (SQL:2023, PostgreSQL 16).

- **2026-11-19 — distinct aggregates over joins grouped twice; columns
  pruned past an uncorrelated subquery (the sweep before F1's whole
  run):** `count(DISTINCT x)` over a pipeline's hash joins runs as two
  vectorized, parallel groupings (`vector::distinct_aggregate`) instead
  of a set a group a row at a time; a filter with an uncorrelated
  subquery no longer makes its scan decode every column.  TPC-H Q16 on
  row tables: ten workers 100.7 → 77.5 ms, one 170.7 → 143.3.

- **2026-11-19 — a buffer frame made with the page read into it (issue
  #2):** a frame used the first time was made with an empty page,
  allocated and zeroed, which the page read then replaced (and freed);
  after a start every frame a cold scan fills is a first use.  Now the
  frame is made with the page read.  TPC-H Q6 cold (the server just
  started) 226.6 → 187.3 ms.

- **2026-11-19 — a row's values passed over by their tags' lengths,
  decimal comparisons with a constant on 64 bits (issue #2):** a scan
  skipping the columns it does not read passes a fixed-length value or
  a short text by the length its tag gives (a table), the row's end
  checked once; a decimal column held as 64-bit mantissas compared with
  a constant that fits them goes through the integers' comparison
  kernel; the row decoder's small reads are inlined.  TPC-H Q6 on row
  tables: one worker 573 → 485 ms, ten 101.6 → 89.5.

- **2026-11-19 — a filter's conjunction narrowed a term at a time
  (issue #2):** each term of a filter's `AND` is evaluated over the rows
  no term before it held FALSE for, a row a term held `NULL` for dropped
  at the end, instead of the three-valued `AND` built over all the rows.
  TPC-H Q6 on row tables, ten workers, 112.0 → 100.4 ms.

- **2026-11-19 — decimals stored in 6 or 10 bytes (issue #2, row
  encoding version 4):** a decimal whose mantissa fits 32 or 64 bits is
  stored as its scale and those bytes (tags 26, 27) instead of a 128-bit
  mantissa (18 bytes); older rows still read, rewritten when next
  written.  TPC-H Q6 on row tables, ten workers, 126.6 → 111.8 ms; Q1
  198.8 → 175.7.

- **2026-11-19 — a scan's leaves read whole first (issue #1):** a B+tree
  cursor moving on to a leaf in a scan reads a byte of each of its cache
  lines before its entries (`View::touch`), the misses overlapped.
  Format version 4's key prefix beside the header had slowed row scans
  (Q6 1.13×): the hardware prefetcher covered a leaf read entry by entry
  less well with it there.  TPC-H Q6 on one worker 806 → ~711 ms.

- **2026-11-18 — §M14.28 L3b, a table's engine changed online:**
  `ALTER TABLE … SET (engine = …)` — the keys copied under a new id
  while the transaction layer mirrors writes there, then switched at a
  commit; a column copy's directory keyed relative to its table (table
  record version 23).  A million rows and their index move in 2.4 s;
  `SET STORAGE column`'s drop of a row copy reads on from its last key
  (a million rows 16.9 → 1.3 s).
- **2026-11-18 — §M14.33 done:** the suite, TPC-H and ClickBench run
  again against the native, tuned PostgreSQL (`docs/benchmarks.md`):
  row tables' geometric means 0.65× (TPC-H) and 0.57× (ClickBench),
  column tables' 0.46× and 0.16×, reads by key even (1.02×, the
  intervals overlapping), every answer the same.
- **2026-11-18 — §M14.33 R4, the load's vacuum:** a checkpoint writes
  its pages sorted, a run of neighbours (up to 1 MiB) a call, not a page
  a call in the cache's order; a vacuum's sweep copies no entry (keys
  compared escaped, a value read only for an intent or a tombstone's
  byte).  TPC-H SF 1's row load with its `VACUUM ANALYZE` 47.5 → 29.0 s,
  its column load 27.5 → 22.7 s.
- **2026-11-17 — §M14.33 R4, rows decoded in their pages:**
  `Scan::visit` / `KvChunks::visit` hand a row table's batch each live
  entry where it lies, its columns decoded there, not copied first (a
  row with a value stored out of line read by chunk; TPC-H Q1, Q9, Q12,
  Q18 7–8 % faster).
- **2026-11-17 — §M14.33 R4, the joins:** an index nested loop a
  pipeline's step, so what is above it runs on the workers too
  (`vector::Lookup`); a lookup's own key scan a row at a time; a lookup
  costed as 55 scan rows (was 40); an uncorrelated subquery run without
  the enclosing row, on the workers (TPC-H Q11 103 → 37 ms, Q10 382 →
  152, Q5 515 → 172, Q7 274 → 158).
- **2026-11-17 — §M14.33 R4, a row table's scan again:** a `numeric`
  column decoded straight into a vector of mantissas; a row scan's keys
  left escaped as the store keeps them (`KvChunks::escaped_keys`,
  decoded only for a value stored out of line) and read a B+tree leaf at
  a time (TPC-H Q6 200 → 156 ms; ClickBench's row queries 0.87× of
  before).
- **2026-11-17 — §M14.33 R3, ClickBench's worst row queries:** an
  integer vector cast to an integer type kept as it is when every row
  fits (Q29 235 → 82 ms); a row table's filter run on its own columns
  before the others are decoded, late materialization (Q23 145 →
  55 ms); `count(*)` a B+tree leaf at a time, a version's older ones
  told by the entry before, no key copied (Q0 38 → 24 ms).
- **2026-11-17 — §M14.33 R3a, a row table's scan:** `VACUUM ANALYZE`
  analyzes (PostgreSQL's forms, the tables named); a scan that reads no
  column (`count(*)`) neither decodes keys nor reads values
  (`KvChunks::count_only`); the benchmarks give nucleus PostgreSQL's
  `shared_buffers` as its page cache and both `VACUUM ANALYZE` after a
  load.
- **2026-11-17 — §M14.33 R2c, the session's floor:** the catalog
  cache looked up by the borrowed name, a transaction that wrote nothing
  not asked under the engine's lock, a statement normalized once (and a
  repeated text not again); a literal read by key 9.2 → about 8.5 µs.
- **2026-11-17 — §M14.33 R2b, a Unix socket:** `nucleus server
  --socket <path>`, every driver's host a path (Rust and `nucleus sql`,
  Python, JavaScript, Java, C, C++, Swift);
  the benchmarks' nucleus reached by it, as `psql` reaches PostgreSQL.
- **2026-11-17 — §M14.33 R2a, a read by key's plan kept by its shape:**
  its key's literals as parameters, one plan for every key
  (`shape::by_key`); in the process 23.6 → 9.2 µs.
- **2026-11-17 — §M14.33 R1, measuring it fairly:** `nucleus sql`'s
  `\timing` stops when the results are in, before they are printed, as
  `psql`'s does; its output is buffered when it is not a terminal.
  `bench/tpch.py` and `bench/clickbench.py` keep each system's plan of
  each query (`EXPLAIN`, estimates stripped, hashed) in the results, and
  `method.py reproduce` says where a time moved with its plan.
- **2026-11-17 — §M14.31 P1c–P1d, every number by the method:** every
  section of `docs/benchmarks.md` from `bench/all.sh`'s results files;
  method 2 — a difference within 10 % not claimed, rounds started when
  the machine's other work is under 2.5 cores; a second run reproduces.
- **2026-11-18 — §M14.28 L5, the verdict:** YCSB A, B and E
  (`crates/sql/tests/ycsb.rs`), `wamp.py` phases 6 and 7 (updates,
  deletes), space amplification and the restart's time, `--engine=lsm`
  and `--values=random`, `bench/run.py --engines`; `bench/all.sh` steps
  `wamp-lsm` and `ycsb`.  An LSM table recommended for random-key writes
  into tables larger than the cache; the B+tree stays the default.
- **2026-11-18 — §M14.28 L5, LSM tables' scans in parallel:**
  `Engine::split_keys`; the merge's buffers reused; one source read a
  batch at a time (`Entries::leaf_entries`).  `count(*)` of a million
  rows 98 → 7.1 ms (the B+tree's 6.3).
- **2026-11-18 — `left()` and `right()`:** the functions, as in
  PostgreSQL (the words reserved for joins taken as function names
  before a parenthesis; until now a syntax error).
- **2026-11-18 — §M14.28 L5, versions dropped by commits from the LSM
  memtable:** `Engine::apply_filtered`; YCSB A on an LSM table 5 726 →
  10 530 operations a second, a read's p99 531 → 25 µs.
- **2026-11-18 — §M14.15, lateral table functions on the workers:**
  `TableFunction::parallel_safe`; `JSON_TABLE` over 50,000 performances
  (1.79 million rows) 0.824 → 0.298 s (PostgreSQL 18's 0.321).
- **2026-11-18 — §M14.15, JSON Schema checks faster:** the path kept
  only for problems told, a value decoded only for keywords that read
  it, the check split by kind of value; `json_matches_schema` 378 → 275
  ns a tool call (`jsonschema` 0.61: 148).
- **2026-11-18 — a lookup's rows fetched a group at a time (issue #1):**
  a secondary index's entries fetch their rows by primary key up to
  eight together (the first alone: an existence check wants one) (`KvTxn::get_many` → `Transaction::get_many` →
  `BTree::seek_group`: the descents a level at a time, each level's
  pages read for the whole group before any is searched, their cache
  misses overlapped); TPC-H Q20 on one worker 218 → 180 ms, on ten 58.0
  → 53.9 (PostgreSQL 59.7).
- **2026-11-18 — B+tree nodes with key heads (issue #1, format version
  4):** each slot holds its key's first four bytes past the node's
  prefix, internal nodes store their keys' shared prefix once, beside
  the header; a search compares integers and reads a cell only on a tie.
  A point lookup in a 2-million-row tree in memory 1045 → ~800 ns; TPC-H
  Q20 ~1–2 % (its cold leaves' misses stay).  Older files are read, and
  marked version 4 (5 encrypted) by their next commit.
- **2026-11-18 — a key's versions looked up without allocating (issue
  #1):** where no intent is in sight, `engine::versions_at` builds a
  look's bounds in buffers its thread keeps and reads a version's
  timestamp from its key's end (nine allocations a fetch were three
  escapes and copies); TPC-H Q20 on one worker 234.5 → 220 ms.
- **2026-11-18 — scalar aggregate subqueries unnested (issue #1):** a
  comparison with an aggregate of one table's rows matching the row's
  own key becomes a join and a grouping (`unnest::grouped`); TPC-H Q20
  86.5 → 64.3 ms (PostgreSQL 59.7, ≈ by the method).
- **2026-11-18 — a row table's scan, cheaper rows (issue #2):** a date
  compared with a timestamp in a kernel, decimals of 64-bit mantissas
  read from a row without a check each, a decimal counted as two
  columns for late materialization, a scan's keys compared from the
  end; TPC-H Q6 on row tables 159 → 138 ms (PostgreSQL 93.0; one
  worker 921 → ~712).
- **2026-11-18 — semi joins on a unique side look the outer table up
  (issue #1):** `optimizer::lookups`; TPC-H Q20 on row tables ~10 %
  faster (one worker 285 → 258 ms).
- **2026-11-18 — sealed engine files, keys derived once (issue #3):**
  one nonce a file, its message keys derived once, 1 KiB chunks
  (format version 2; version 1 read); a lookup on an encrypted LSM
  table 5.3 → 4.0 µs (in the clear 2.4).  Test fixes for CI: the
  `lsm_wamp` runs in directories of their own, `encrypted.rs`'s path
  check with Windows' separators.
- **2026-11-18 — short range scans:** `Access::serves` (a filter the
  key range applies keeps a `LIMIT`ed scan on one thread) and KV chunks
  growing from 64 entries (`nucleus_kv::FIRST_CHUNK`); YCSB E's scans on
  a B+tree 2.5 ms → ~25 µs.
- **2026-11-18 — §M14.28 L4e, the engines' files sealed:** an encrypted
  database's runs, manifests, map files and routes sealed in 4 KiB
  chunks (`nucleus_storage::sealed`); `engine = lsm` no longer refused
  there; a new key and `encrypt` seal them too.
- **2026-11-18 — §M14.28 L4d, versions dropped by LSM merges:** the
  transaction layer's commit filter (`Collect`) applied to compactions
  (`Store::set_compaction_filter`, `LeafFilter::drops_above` above the
  last level).
- **2026-11-18 — §M14.28 L4c, the LSM tree's block cache:** blocks
  decoded once and searched in place, kept in a CLOCK cache for the
  process (`StoreOptions::lsm_cache_bytes`); a lookup 3.3 → 2.5 µs.
- **2026-11-18 — §M14.28 L4b, bulk loads into the LSM tree:** the
  memtable's ascending tail, spilled as a run past 64 MiB by the loader
  (`Engine::spill`); a run's writes gathered to 1 MiB; LZ4's speed-ups
  in `lz::compress`; a flush's run name free when two checkpoints share
  an LSN.  A three-million-row index build 1174 → 527 MB at peak.
- **2026-11-18 — §M14.28 L4a, the LSM tree's work off the writers:** a
  checkpoint's engine saves run in `Checkpoint::finish`, not under every
  writer's lock (`Engine::saver`); compaction is a background job
  (`Engine::job` / `install`, `Store::compact`, the `nucleus-compact`
  thread) within `StoreOptions::compaction_bytes_per_sec`.  The slowest
  commit under steady random writes 1379 → 65 ms.
- **2026-11-17 — §M14.28 L2–L3a, the LSM engine:** memtables, runs with
  Bloom filters, range tombstones, lazy leveling; `CREATE TABLE … WITH
  (engine = lsm)` and `default_table_engine`.
- **2026-11-17 — §M14.15, a table's bound writer kept** across
  statements in the catalog cache (a `CHECK`ed insert +6.0 → +1.3–1.6 µs).
- **2026-11-16 — §M14.31 P1a–P1b, the measuring method:**
  `bench/method.py` (medians, bootstrap intervals, spread, runs again,
  interleaving, the environment, results files, `show`, `reproduce`,
  `run`), `bench/pg.py` (PostgreSQL native and tuned); `bench/run.py`,
  `bench/tpch.py` and `bench/clickbench.py` on it — sessions kept open,
  cold and warm, answers checked.  `nucleus sql`: `\echo TEXT`, `\timing
  on|off`; `nucleus server --help` (and `init`, `kv`, `restore`, `keys`,
  `branch`) prints the usage instead of opening a database named
  `--help`.
- **2026-11-16 — §M14.30 K5b, encrypted columns and subject keys in
  every driver:** Python (`nucleus.columns`), JavaScript (`columns.ts`),
  Java (`ColumnKey`), C (`nc_column_key_init`, `nc_encrypt`,
  `nc_decrypt`, `nc_blind_index`), C++ and Swift (over C), each with
  XChaCha20-Poly1305 of its own and the shared vectors
  (`NUCLEUS_VECTORS` in `scripts/driver-tests.sh`); protocol version 8 and
  `present_subject_key` / `hold_subject_key` in each.
- **2026-11-16 — §M14.30 K5a, client-side encrypted columns (Rust):**
  `nucleus_crypto::aead::{hchacha20, xseal, xopen}` (XChaCha20-Poly1305);
  `nucleus_client::columns` (`ColumnKey`, `Plain`), format 1 and its test
  vectors (`drivers/encrypted-columns.txt`).
- **2026-11-16 — fix, a JSON path's time:** evaluating a path looks at
  the statement's deadline every 4,096 items (`budget::check_deadline`,
  `57014`) — `$[0,0,…][0,0,…]…` makes exponentially many (the fuzz
  job's `json` timeout); the fuzz target runs paths under a second's
  deadline, and the job's annotation carries the failing input
  (base64).  The PKCS#11 module's tests build where `CK_ULONG` is 32 bits.
- **2026-11-16 — §M14.30 K4c, sealed memory stores:** `CREATE MEMORY
  STORE … WITH (sealed)`; `MemorySpec::analyzer` (table record version
  21); `bm25_stats` (aggregate), `bm25`; `recall` exact over a store
  without its text index; a bare `WITH` option is `true`, and `true` /
  `false` are option values.
- **2026-11-16 — fix, B+tree merge:** two leaves merged after removals
  and too large together are cut as a batch cuts leaves (`pack_cells`, by
  size as stored), not in two even halves — a half of leaves whose keys
  had shared long prefixes could overflow its page (CI, `retype.rs`
  under concurrent writes).  The PKCS#11 module builds where `CK_ULONG` is
  32 bits (Windows, i686); the fuzz job's annotation keeps a timeout's
  stack.
- **2026-11-16 — §M14.30 K4b, keys users hold:** `SubjectKeys::hold`,
  `held`, `held_of` (the key file's `h` line), `subject_keys::user_key`,
  `wrap`, `unwrap`; `Session::hold_subject_key`, `present_subject_key`;
  `sealed::Held` (`Refused`, `Absent`, `Who`), the subject columns sealed
  in a sealed row's header; protocol version 8's `k` message, Rust
  `Client::hold_subject_key`, `present_subject_key`.
- **2026-11-16 — §M14.30 K4a, sealed rows:** the table storage `sealed`
  (`crates/sql/src/sealed.rs`, §8.40): rows sealed under their subjects'
  keys, `SET STORAGE sealed | row` online (copy states `Sealing`,
  `Unsealing`), the index rule (`sealed::check_table`), `Sample::count`,
  `subject_keys::changed`/`epoch`; index lookups pass over rows whose key
  is destroyed; the integrity check counts them as no fault.
- **2026-11-16 — §M14.30 K3f, a new data key online:** `ROTATE KEY
  data`, `nucleus keys <dir> rotate data`; the page cipher's key
  generation, parity bit and previous key (`PageCipher::with_previous`);
  the header's new-key fields; `Pager::rekey`, `reseal_step`,
  `recover_reseal` (the `data.reseal` journal); `Store::rekey`,
  `reseal`; `Wal::set_cipher`, `sync_dir`; `Kv::rekey`, `rekey_state`,
  `reseal_background`, `Options::previous_encryption_key`; the key
  custody's `rotate`, `rotating`, `retire`; `nucleus_server::reseal` in
  the maintenance thread.  Fixed on the way: the erased-bytes search
  used the key the database was opened with, not the file's as it is.
- **2026-11-16 — §M14.30 K3b–K3e, the root key in Vault Transit,
  Google Cloud KMS, Azure Key Vault and a PKCS#11 token:**
  `modules/vault-transit`, `modules/gcp-kms`, `modules/azure-kv`,
  `modules/pkcs11` (`--root-kms vault-transit:…`, `gcp-kms:…`,
  `azure-kv:…`, `pkcs11:…`); `nucleus-http`'s `trust_pem` and plain
  HTTP to link-local addresses; `scripts/kms-test.sh` against Vault in
  dev mode and SoftHSM2 as well, CI's kms job running the PKCS#11
  module's tests against SoftHSM2.
- **2026-11-16 — §M14.30 K3a, the root key in AWS KMS:**
  `modules/aws` (Signature Version 4, credentials, region and endpoints
  shared by the AWS modules; `modules/s3` uses it), `modules/aws-kms`
  (`--root-kms aws-kms:<key>`, `rotate-root --to-root-kms`; `Encrypt` and
  `Decrypt` under the purpose's encryption context), the edition's
  `a_root_key_in_kms`, `scripts/kms-test.sh` against moto in CI.
  Fixed: a retry after a conflict began before the commit it lost to
  while that commit waited for its log, and lost again until the ten
  attempts ran out (`40001` from a `REMEMBER` racing the embedding
  worker on a slow disk) — `back_off` now waits for the commits past
  their conflict check (`Engine::settle`); `/health/ready` answered
  503 for a moment after the server said it was listening;
  `scripts/detach-test.sh` took `nucleus-aws-kms` for `nucleus-aws`.
- **2026-11-15 — §M14.18 O4, restore tests:** `backup::restore_test`
  (the last backup restored into a scratch database, `check::check`
  and the audit chain), its record in the backup, `nucleus server
  --restore-test-every`, `nucleus restore --test`, the
  `nucleus_restore_test*` metrics, the alerts
  `NucleusRestoreTestFailing` and `NucleusRestoreTestOverdue` (§8.30,
  §8.39).

- **2026-11-15 — §M14.18 O3c, backups compressed, encrypted, kept and
  scheduled:** parts in LZ4's block format; with a backup key
  (`--backup-key`, `NUCLEUS_BACKUP_KEY_FILE`) sealed by
  ChaCha20-Poly1305 and the manifest authenticated by HMAC; `BACKUP …
  KEEP n` (`backup::prune`), `nucleus server --backup-to …
  --backup-every …` (`nucleus_server::backups`); the `nucleus_backup_*`
  metrics, the alerts `NucleusBackupOverdue` and `NucleusBackupFailing`,
  a dashboard panel; `FileSystem::remove_dir` (§8.30, §8.39).

- **2026-11-15 — §M14.18 O3b, backups in object storage:**
  `backup::Target` (a repository's files; a directory built in,
  `register_target` for a module's URL scheme), `modules/s3`
  (`s3://bucket/prefix`, Signature Version 4, the AWS SDKs'
  variables); `scripts/s3-test.sh` against rclone's S3 server in CI
  (§8.30).
- **2026-11-15 — §M14.18 O3a, incremental backups:** `BACKUP [FULL] TO
  'repo'` into a repository (`000001-full`, `000002-incr`, …), what
  changed found by comparing the kept branch's tree with a new one's
  (`BTree::diff_ranges`, `Kv::changed_since`), deletes in the backup
  (sealed for subjects' rows), manifest `nucleus backup 2`; `nucleus
  restore --at <commit|backup|time>` restores a chain; `FORGET`
  drops the kept branches (§8.30).
- **2026-11-15 — §M14.18 O2b, traces:** a span per statement over OTLP
  (`nucleus_platform::trace`, the `otlp` module's `/v1/traces`), the
  client's trace by `SET traceparent` or a sqlcommenter comment, the
  SDKs' samplers (§8.38).
- **2026-11-15 — §M14.18 O2, alerts:** `monitoring/` — alert rules
  and their promtool tests, a Grafana dashboard, `test.sh` with a real
  Prometheus and OpenTelemetry Collector (CI's **monitoring**);
  `nucleus_oldest_transaction_seconds`; the runbook (§8.39).
- **2026-11-15 — §M14.18 O1, metrics:** the registry and the
  `Exporter` interface (`nucleus_platform::metrics`), the layers'
  instruments, `nc_catalog.metrics`, `nucleus status`, the modules
  `prometheus` (`--metrics`: `/metrics`, `/health/live`,
  `/health/ready`) and `otlp` (`--otlp`) (§8.38).
- **2026-11-15 — §M14.16 M6, code from SQL files:** `DESCRIBE
  <statement>` (§8.5), the binder's knowledge of what is never `NULL`;
  `nucleus codegen … --queries` (§8.37); the sample project
  `examples/migrations`, run in CI.
- **2026-11-15 — licence:** the database under AGPL-3.0-only, the
  drivers, the Rust client (`crates/client`, `wire`, `crypto`) and the
  examples under MIT; COPYRIGHT (what is under which, third-party
  notices, the original-author term), AUTHORS, CONTRIBUTING.md (the terms
  of contributions); `nucleus --version` shows the notice.
- **2026-11-14 — §M14.16 M5, code from the schema:** `nucleus codegen
  ts|rust|python|java` (§8.37).
- **2026-11-14 — §M14.16 M4, dry runs and diffs:** `nucleus migrate up
  | down --dry-run` on a branch dropped after; `nucleus migrate diff
  [--new name]`, `nucleus_sql::schema_diff` (§8.36).
- **2026-11-14 — §M14.16 M1–M3, the schema as SQL, migrations, the
  `ALTER` they need:** `nc_catalog.definitions` and `nucleus dump
  --schema` (§8.33); `nucleus migrate`, `RECORD` / `FORGET MIGRATION`,
  `nc_catalog.migrations` (§8.34); `ALTER TABLE … RENAME TO`, `RENAME
  COLUMN`, `RENAME CONSTRAINT`, `DROP COLUMN [CASCADE]`, `ALTER COLUMN …
  SET / DROP DEFAULT`, `SET / DROP NOT NULL`, `ALTER INDEX … RENAME TO`
  (§8.35), each keeping what names the table or column.
- **2026-11-14 — Fix: a server whose stderr went away stopped.**  Its
  log lines were `eprintln!`, which panics on a closed pipe: a server
  started by a program that read its first line and closed the rest
  died at the next line (`connect: …`, since E2 — CI's
  `ncsql_local_and_over_the_network` on Linux and Windows).  The server
  process's lines now go through `nucleus_platform::log!` (re-exported
  as `nucleus_server::log!` for front-end modules), which drops a line it
  cannot write.  The storage's branch test on the real file system used
  `std::env::temp_dir` and `std::process::id`, which panic on WASI: now
  the platform's.
- **2026-11-14 — §M14.17, easy start:** `.deb`, `.rpm`, a container
  image (distroless static), `scripts/install.sh` / `install.ps1`
  (checking `SHA256SUMS`), `manifests.sh` (Homebrew, winget), each
  installed in CI; `nucleus sql :memory:` / `kv :memory:`
  (`Database::open_in_memory`, `Options::in_memory`); `nucleus init`
  making a password; `NUCLEUS_PASSWORD`; the web console
  (`modules/console`, `--console`); the playground (`playground/`) and
  the tutorial (`docs/tutorial.sql`); the JavaScript driver's
  `queryText`; the embedded editions' `history` option.
- **2026-11-14 — §M14.13, branches:** `Store::create_branch`,
  `drop_branch`, `reset_branch`, branches of a past snapshot
  (`Kv::create_branch_at`); `CREATE / DROP BRANCH`, `ALTER BRANCH …
  RESET`, `… AS OF`, `nc_catalog.branches`; a client names a branch as
  its database (every protocol, `nucleus branch`); `Database::pages`;
  measured in `crates/kv/examples/branches.rs`.
- **2026-11-14 — §M14.15 J4b, the containment index:** `CREATE INDEX …
  USING json (doc)` for `@>`, `?`, `?|`, `?&` — the text index's
  storage, terms a leaf's path and value hashed and a key path's;
  lossy, so `IndexMethod::exact` keeps the condition in the filter.
  `slt/70_json_index.slt`, `bench/json/index.py`.
- **2026-11-14 — §M14.15 J4a, expression indexes:** `CREATE [UNIQUE]
  INDEX … ((expr), lower(c), …)` for every type — immutable, kept on
  every write, matched structurally by the optimizer (`Stats::key_parts`,
  `optimizer::choose_access`), bound again on `ALTER COLUMN … TYPE`;
  `catalog::IndexExpr`, table record version 19.
  `slt/69_expression_indexes.slt`.
- **2026-11-14 — §M14.15 J3c, `JSON_TABLE`:** in `FROM`, desugared into
  a lateral subquery over `__json_table_rows` (a table function of the
  row path's items and positions) whose columns are `JSON_VALUE`,
  `JSON_QUERY` and `JSON_EXISTS` calls; `NESTED PATH` a lateral left
  join, siblings unioned.  `slt/68_json_table.slt`, 67 records as
  PostgreSQL 18 gives them.
- **2026-11-14 — §M14.15 J3b, SQL/JSON's functions:** `JSON_EXISTS`,
  `JSON_VALUE`, `JSON_QUERY` (PASSING, RETURNING, wrappers, quotes, ON
  EMPTY / ON ERROR), `IS JSON`, `JSON_OBJECT`, `JSON_ARRAY` (of values
  or a query), `JSON_OBJECTAGG`, `JSON_ARRAYAGG`, `JSON`,
  `JSON_SCALAR`, `JSON_SERIALIZE`: the parser desugars them into calls
  of `json::sqljson`'s functions; a `RETURNING` type travels as a typed
  `NULL` and the call is specialized to it when bound
  (`ScalarFunction::rewrite`), converting with errors `ON ERROR`
  handles.  `slt/67_json_sql.slt`, 207 records as PostgreSQL 18 gives
  them.  Error code `22030`.  Fixes: J3a's registration leaked its
  function names (`String::leak`), which the fuzzers' leak check
  caught; a path of 900 signs overflowed the parser's stack (the `json`
  fuzz target) — a path's tree nests at most 128 levels now (`54001`),
  chains of operators counted.
- **2026-11-14 — §M14.15 J3a, SQL/JSON paths:** PostgreSQL's
  `jsonpath` (a type of its own, kept as its normalized text; oid 4072
  in pg-compat), the language with lax and strict modes, filters,
  predicates, arithmetic, item methods and datetimes, evaluated as
  PostgreSQL's executor evaluates it; `json_path_exists`, `_match`,
  `_query_array`, `_query_first` and `json_path_query` in `FROM` (with
  `jsonb_` names and `_tz` forms), `@?` and `@@`; 221 records checked
  against PostgreSQL 18 (`slt/66_json_path.slt`).  New SQLSTATEs: the
  SQL/JSON family (`22031`–`2203G`).  The `json` fuzz target reads
  paths; the law kit generates `jsonpath` values.
- **2026-11-14 — §M14.15 J2, JSON's operators and functions:**
  PostgreSQL's `jsonb` operators (`->`, `->>`, `#>`, `#>>`, `@>`, `<@`,
  `?`, `?|`, `?&`, `||`, `-`, `#-`), functions under `json_` and
  `jsonb_` names, `json_each` / `json_array_elements` / `json_object_keys`
  in `FROM`, `json_agg` and `json_object_agg`; 108 records checked
  against PostgreSQL 18 (`slt/65_json.slt`, `scripts/slt-pg.py`).  Keys
  now sort shorter first, as `jsonb`'s; `json_pretty` prints empty
  containers as `jsonb_pretty`.  The binder types an untyped right
  operand by the operator's forms (`Registry::operand_for`), and a
  type's arithmetic may take a right side of another type
  (`Arithmetic::other_operand`); a table function may name its single
  column.
- **2026-11-14 — Fix: a deleted key back over a large commit's intent.**
  A commit's leaf filter dropped a key's newest tombstone at or below the
  watermark as hiding nothing, though a large transaction's committed
  intent of the key, not yet a version, sorted before it: the intent
  showed again.  Seen as a table dropped after a bulk `CREATE TABLE AS`
  back (empty) once later commits rewrote its catalog leaf; now such a
  tombstone stays while intents are pending (`txn` tests
  `a_delete_over_an_unmade_intent_stays`,
  `collect_keeps_a_tombstone_over_an_unmade_intent`).
- **2026-11-14 — §M14.15 J1, the `json` type:** one type (`jsonb` another
  name), strict RFC 8259 input, a canonical binary form read in place
  (keys sorted and found by binary search, `a[i]` at once, numbers exact
  as their value), PostgreSQL's output and order, a key encoding (a
  primary key, an index, range scans), casts to the scalar types (§8.31);
  `Type::wire_output` / `wire_input`, so it travels as its text; every
  driver's own values (Rust `Value::Json`, Python `dict` / `nucleus.Json`,
  JavaScript objects / `Json`, Java `Json`, C `NC_JSON` / `nc_json`, C++
  `Json`, Swift `.json`); pg-compat's `jsonb` (3802) and `json` (114),
  text and binary; error code `22P05`; the `json` fuzz target and the law
  kit's generator; `bench/json`.
- **2026-11-14 — §M14.24 R7, examples and the guide:** `docs/memory.md`
  (a knowledge base with citations, a memory per user, read records,
  erasure, backups — SQL, Python, JavaScript, MCP);
  `examples/python/memory.py` and `examples/js/memory.ts`, run by
  `scripts/driver-tests.sh` against the server (now `--history 1h`) and
  in the process; the MCP tools `cite` and `forget_subject`
  (`--allow-erasure`).  Fixed on the way: a statement reading a table
  `AS OF` failed when prepared (the extended protocol's Describe binds
  it without a clock: `Session::describe` now runs under one).

- **2026-11-14 — §M14.24 R6, backups and subjects' keys:** `BACKUP TO
  'dir'` (online, one snapshot, without index pages or samples) and
  `nucleus restore` (`backup::restore`: indexes and statistics rebuilt);
  each entry about a subject sealed under its subjects' keys
  (`subject_keys`, the server's `--subject-keys` file), which `FORGET
  SUBJECT` destroys — a restore of an older backup leaves the subject
  out and blanks the audit details naming it; `Kv::files`.  Fixed on the
  way: `FORGET` of an analyzed table failed after its commit ("now()
  outside a statement": its scrub analyzes again, now under a clock).

- **2026-11-14 — §M14.24 R5, citations and read records:** `recall`
  returns `as_of` (`snapshot_commit()`); `SET request_id` records each
  query's read — commit, tables, ids returned, parameters — as an audit
  record of kind `read`, shown in `nc_catalog.reads`; `FORGET SUBJECT`
  blanks them and its purge reaches the history kept by time; the MCP
  `recall` tool and the Python and JavaScript helpers carry `as_of`.

- **2026-11-13 — §M14.14 TT5, time travel checked and free:** a logged
  workload read back at random times through every index kind
  (`tests/time_travel.rs`); commit times as deferred puts
  (`Store::write_deferring`, `Store::deferred`, `DEFERRED_MAX`, WAL batch
  version 3) — 8 threads' one-row commits were 28% slower with a time
  record rewriting a leaf each, now within the spread; `snapshot_at`
  searches up to the visible commit (20 → 5.5 µs);
  `crates/kv/examples/bench.rs` takes `NUCLEUS_HISTORY`.
- **2026-11-13 — §M14.14 TT1–TT4, time travel:** with a retention by
  time (`EngineOptions::history_time`, `nucleus_kv::Options::
  history_time`) each commit records its time (`00 05 | ts → µs`,
  monotonic); `Kv::snapshot_at`, `commit_time`, `reach`.  `BEGIN … AS OF
  TIMESTAMP | SYSTEM TIME | COMMIT expr`, `SET TRANSACTION AS OF …`, the
  session's `read_as_of`; `FROM t AS OF … | FOR SYSTEM_TIME AS OF …`
  (`Plan::Past`); `CREATE TABLE … AS query [WITH [NO] DATA]`; `WITH`
  reserved; `nucleus server --history <duration>`, `nc_catalog.history`
  (`Kv::history_time`, `Kv::newest`).

- **2026-11-13 — §M14.29 S2, a fuzzing find:** a SCRAM client (the
  Rust crate, the Python, JavaScript, Java and C drivers) refuses a
  server's iteration count above 1 000 000 (`SCRAM_MAX_ITERATIONS`).
- **2026-11-13 — §M14.24 R4, fast retrieval:** `recall` batched through
  `LATERAL` (BM25's statistics subquery correlated when its query reads
  an enclosing row); a projection evaluates calls that read no row once
  (`exec::row_free_evaluated`); an embedding round vacuums the queue's
  range; `tests/recall_bench.rs`.  A vacuum's sweep logs the ranges its
  deletes cover (`Store::write_covering`, WAL batch version 2) and
  replay deletes what is left in them — a commit's leaf filter had
  dropped, unlogged, a value under a tombstone the sweep then removed,
  and a crash brought the deleted row back.
- **2026-11-13 — §M14.24 R3, permissioned retrieval checked:**
  `tests/permissioned_retrieval.rs` — HNSW, BM25, `@@`, `rrf`, `convex`
  under a tenant policy on a table and a partitioned one equal to the
  policy written out; `recall()` and `REMEMBER` within a subject.  BM25's
  statistics on a partitioned table under row-level security are the
  readable partitions' (`Binder::readable_parts`, `IndexMethod::function`'s
  `parts`, `text_stats`'s fourth argument, `text::index::stats`'s `only`).
- **2026-11-13 — §M14.24 R2b, the scrub:** after a `FORGET`'s commit
  the reached tables' structures are rewritten without the rows (an HNSW
  graph's cut nodes zeroed — `IndexMethod::scrub` —, text and sparse
  segments with deleted documents merged, column segments with deleted
  rows rewritten — `column_store::scrub` —, samples taken again), the
  in-memory caches by content emptied, then the KV store's scrub
  (`Kv::scrub`: `Engine::purge_range`, `Store::scrub` — WAL rolled and
  its dropped segments and spares zeroed, free pages zeroed by
  `Pager::zero_free`) and a search of every file for the rows' values
  (`Kv::find_bytes`, `nucleus_storage::scan`); `FORGET` returns
  `scrubbed` and `found`, the erasure record (version 2) keeps them and
  the audit records blanked; audit records of version 2 hash their
  detail's digest so an erasure blanks the details holding the subject
  with the chain intact (`nc_catalog.audit.erasure`); the drivers'
  helpers return all four.  R2c: the search anchored by rarity and
  filtered by a hashed bitmap (a `FORGET` on 96 MiB 1.05 → 0.41 s);
  `tests/erasure_bench.rs`, the planted-corpus measurement.
- **2026-11-13 — §M14.24 R2a, `FORGET SUBJECT`:** subject columns
  (`ALTER TABLE … SET / DROP SUBJECT`; a memory store's `subject`
  marked), table record version 18; `FORGET SUBJECT value` deletes the
  subject's rows from every table with subject columns as the caller,
  referencing tables first, all or nothing under row-level security; the
  erasure record and `nc_catalog.erasures`; `statements::redacted` masks
  a `FORGET`'s constants; the Python and JavaScript drivers'
  `forget_subject` / `forgetSubject`.
- **2026-11-13 — §M14.24 R1, memory stores:** `CREATE MEMORY STORE`,
  `REMEMBER` (merge, `REPLACING`), `recall()` in `FROM` (bound as a hybrid
  query; `Binder::expansions`), `ALTER TABLE … SET / DROP EXPIRY` and
  `expiry::expire` in the maintenance thread
  (`nucleus_server::maintain_with`, with the edition's registry); table
  record version 17 (`expiry`, `MemorySpec`); `nucleus mcp --memory`
  (`remember`, `recall`, `forget`; the MCP module's `Options::memory`);
  the Python and JavaScript drivers' `remember`, `recall`, `forget`.
  Without statistics, a key range that is an equality on its index's
  whole key is no longer replaced by an index method's condition (§8.17).
  `REMEMBER`'s merge also finds memories whose vectors the queue has not
  made yet (it embeds their texts; the model's cache has them).
  `ts_headline` bounds its `OR`s' combinations of matches (`54000`; a
  fuzzing find, §8.22).

- **2026-11-13 — §M14.23 step 3, iOS and Android:** the Swift driver
  (`drivers/swift`: `Nucleus`, and `NucleusEmbedded` over
  `NucleusEmbedded.xcframework`, `build-xcframework.sh`); the Android
  library (`drivers/android`: `build-native.sh`, the JNI glue, Kotlin's
  `Database`, the Java driver inside); the C driver's `nc_connect_io`
  (`nc_io`), the Java driver's `NucleusClient.connect(in, out, transport,
  config)` and its use of APIs Android 8 has; `examples/swift-cli`,
  `examples/ios/Notes.swiftpm` and `run.sh`, `examples/android/notes` and
  `run.sh`; `scripts/adb-run.sh`; CI's `ios` and `android` jobs and
  `swift` in `driver-tests.sh`.  Opening a directory syncs only the
  parents of the levels it made (it synced every ancestor, and Android
  lets an app open none above its own).

- **2026-11-13 — two bugs CI's fuzzing found:** a statement nested a
  thousand levels deep (or twenty thousand `OR`s) overflowed its
  session's stack, which aborts the process — any client could stop the
  server.  Now a statement's nesting is bounded (§8.3: `MAX_NESTING`,
  `54001`) and sessions' threads have 16 MB of stack.  A time zone split
  inside a two-byte character panicked (`'2007-1ɚ0'::time`); now `22007`.
- **2026-11-13 — §M14.23 step 2, the browser (WASM):** the engine on
  `wasm32-wasip1` (CI's `wasm` job: platform conformance, storage,
  transactions, SQL and slt under Node's WASI, `scripts/wasi-run.mjs`);
  `nucleus_platform::{temp_dir, process_id}`; `nucleus_platform::slots`
  (`Slots`, `SlotFs`, `SlotPlatform`, `MemorySlots`);
  `nucleus_server::Exchange`; `Database::exchange` and the C API's
  `nce_exchange`, `nce_feed`, `nce_exchange_ended`, `nce_exchange_free`,
  `nce_alloc`, `nce_dealloc`, `nce_pool_free`; JavaScript split into
  `core.ts`, `index.ts` (Node) and `browser.ts` (with `wasm.ts`,
  `worker.ts`, `opfs.ts`, `node-slots.ts`, `bytes.ts`), SCRAM on
  WebCrypto; `examples/browser/`; `driver-tests.sh js-wasm` with
  `drivers/js/test/browser.mjs` (headless Chrome).  `COPY`'s text format
  checks each field as UTF-8 (a fuzz finding).

- **2026-11-13 — §M14.23 step 1, the embedded edition in Python and
  JavaScript:** `editions/embedded` (`nucleus-embedded`: `Database`,
  `Connection`, the C API `nucleus_embedded.h`); `nucleus_platform::
  memory` (`MemoryFs`, `MemoryPlatform`); `nucleus_server::Stop` and
  `maintain_until`; `nucleus_sql::embedding::stop`;
  `nucleus_client::Client::over`; Python `nucleus.open`, `Database`,
  connection strings in `connect`, `build_wheel.py`; JavaScript
  `Database`, `connect(string, options)`, `native/addon.c` and
  `build.sh`; `driver-tests.sh` `python-embedded` and `js-embedded`;
  `examples/*/anywhere`.  D15 (versioning) decided.

- **2026-11-13 — §M14.29 S2, fuzzing:** `fuzz/` — ten `cargo fuzz`
  targets (§2), seeds (`fuzz/seeds.py`), CI's `fuzz` job and the fuzz
  crate in the lint job.  The front ends serve any byte stream
  (`nucleus_server::handle_native_stream`,
  `nucleus_pg_compat::handle_stream`).  Fixed: `websearch_to_tsquery`
  on a multi-byte character after a word (a panic); Bind's negative
  counts (a panic, now `08P01`); a columnar load's row count past its
  batch (an allocation, now `08P01`); the buffer pool's flush made every
  frame (the first checkpoint allocated the whole cache;
  `BufferPool::frames_made`); a B-tree node with keys out of order
  (`Node::decode` and sibling merges refuse it, `Corrupt`, instead of a
  panic).  `nucleus-http`'s `Request::total` bounds a whole exchange;
  `models::Request::time_left` and `ext::time_left` give a call the
  statement's remaining time (embedding providers stop by it); a local
  model's file is at most a quarter of the machine's memory.

- **2026-11-13 — model URLs on a list:** database setting `model_urls`,
  `ModelProvider::urls`, `models::split_url` / `url_under`; checked at
  `CREATE MODEL` (not for administrators) and at every call by the
  owner's standing.

- **2026-11-13 — §M14.22, a review's fixes:** an embedding column's
  expression may not call `embed` (`0A000`); a row whose text fails
  fails its job only; a round's panic is an error; the server's worker
  woken after the writer commits; `ADD COLUMN … GENERATED BY EMBEDDING`,
  `SET MODEL`, `swap` and `CREATE TABLE … CHUNKS OF` read validated, and
  `swap` gives a row without a next vector a job; `DROP MODEL` refused
  under a chunk table, whose writers need no `USAGE` on its model
  (`models::count_tokens_unchecked`); `ATTACH PARTITION` refuses chunked
  tables; batches answered beside a failed one kept; local models'
  `config.json` numbers bounded, tensor sizes checked, Unigram pieces at
  most 1 KiB, redirects only to `https://`; `nucleus-http` refuses URLs
  with spaces or control characters and chunk sizes that would wrap.

- **2026-11-13 — §M14.22 E8b, the end-to-end check:**
  `bench/embed/beir.py` (BEIR documents to ranked chunks by a local
  model in a server killed twice; the results in
  `docs/benchmarks.md`).  §M14.22 is done.

- **2026-11-13 — §M14.22 E8, what model calls cost:** model options
  `batch_tokens`, `requests_per_minute`, `tokens_per_minute`, `parallel`
  (model record version 3); token buckets per database and model;
  `Request::report_tokens`; `budget::ModelCost` charged per statement
  and its workers; `EXPLAIN ANALYZE`'s `Models:` line;
  `nc_catalog.statements` `model_*` columns; `nc_catalog.models`
  `tokens`, `throttled_ms` and the limits; `embed_unchecked` takes
  whether to wait.

- **2026-11-12 — §M14.22 E7, chunk tables:** `CREATE TABLE … CHUNKS OF
  t (c) BY … SIZE … [OVERLAP …] [USING m]` (`chunk_tables`), table
  record version 16 (`ChunkSpec`), `nc_catalog.chunk_tables`; writes to a
  table rechunk its chunk tables in the same transaction; `DROP TABLE …
  CASCADE` drops a table's chunk tables.

- **2026-11-12 — §M14.22 E6, chunks:** `chunks(text, by, size [,
  overlap [, model]])` (`chunks`), UAX #29 sentences (`text::sentences`,
  `scripts/gen-sentence-breaks.py`), `ModelProvider::count_tokens`
  (`local` counts by its tokenizer), `models::count_tokens`; table
  functions may return several columns.

- **2026-11-12 — §M14.22 E5, a column moved to another model:** `ALTER
  TABLE … ALTER COLUMN … SET MODEL`; next-model jobs (column bit
  `0x8000`), their vectors at `00 18`, the swap transaction; table record
  keeps the model's version and next model; `nc_catalog.columns`
  `model_version`, `next_model`; `nc_catalog.embedding_jobs.kind`.
- **2026-11-12 — §M14.22 E4b, embedding columns:** `GENERATED BY
  EMBEDDING (expr) USING m`; the queue at `00 17`, `embedding::work`,
  `after_statement`, `serve` (started by the server), `drain`,
  `rounds_by_caller`; backoff with full jitter, `Retry-After`
  (`models::retry_hint`, `retry_after`), a circuit a model;
  `embedding.pending`; `embed(q)` by a column's model;
  `nc_catalog.embedding_jobs`; `Kv::sleep`.
- **2026-11-12 — §M14.22 E4a, stored generated columns:** `GENERATED
  ALWAYS AS (expr) STORED`, `428C9`; table record version 15; pg-compat's
  `attgenerated`, `pg_attrdef`, `information_schema` generation columns.
- **2026-11-12 — §M14.22 E3c, local models in the database:** the
  `local` provider (`huggingface`, `path`, `endpoint`, `pooling`,
  `threads`, `batch`); model files kept by content at `00 16`;
  `bench/embed/speed.py` against fastembed.

- **2026-11-12 — §M14.22 E3b, the encoder:** `nucleus-kernels` gains an
  f32 matrix product (`PackedB`, `matmul`), `gelu`, `softmax_rows`,
  `layer_norm`, `add_assign`, `erf`, `exp`, reached by modules as
  `ext::kernels`; its `Avx2` level requires FMA.  `nucleus-local-models`
  runs BERT and XLM-RoBERTa encoders from safetensors (`LocalModel`,
  `Encoder`), packed batches without padding, the same vector on any
  threads; `bench/embed/encoder.py` compares with ONNX Runtime.
- **2026-11-12 — §M14.22 E3a, the tokenizers:** new module
  `nucleus-local-models` with WordPiece and Unigram tokenizers read from
  `tokenizer.json`, the same ids as Hugging Face's `tokenizers` on
  2.5 million texts; `scripts/gen-tokenizer-tables.py` (Unicode 8
  classes for BERT, Unicode 16 grapheme clusters);
  `bench/embed/models.py`, `bench/embed/tokens.py`.
- **2026-11-12 — §M14.22 E2b, models and `embed()`:** `CREATE | DROP
  MODEL … USING provider WITH (…)`, providers registered
  (`Registry::add_model_provider`), `hashing` built in; `embed(text, m [,
  'query' | 'document'])` with the model's prefixes, `USAGE` on models,
  a content-addressed cache, batches through `call_batch`;
  `nc_catalog.models`, `nc_catalog.model_providers`.  New modules:
  `nucleus-http` (the oidc module's client, now shared: any method,
  headers, status, `Retry-After`) and `nucleus-embeddings` (`openai`,
  `cohere`, `voyage`), in the `nucleus` tool; `nucleus sql <dir>` seals
  secrets with the server's key file too.
- **2026-11-12 — §M14.22 E2a, secrets:** `CREATE | ALTER | DROP SECRET`,
  sealed by ChaCha20-Poly1305 (`nucleus_crypto::aead`, RFC 8439's
  vectors) under the key hierarchy's data key `secrets`, wrapped by a
  root outside the data directory (§M14.30 K1), or `FROM ENV`; `GRANT USAGE ON
  SECRET`; `nc_catalog.secrets`; `tests/secrets.rs`.  The audit log and
  the query log mask the strings of a statement naming a secret or a
  password (`statements::redacted`) — a password was kept as written
  before.  `SECURITY.md`.
- **2026-11-11 — §M14.21 T8c, every kind of table and the wire:** the
  text and sparse indexes on `column`, `row,column` and partitioned
  tables — BM25's statistics a partitioned table's partitions' together
  (`text::index::stats`), a ranking's values read from each partition's
  index (`optimizer::ranked`), `rrf` and `convex` over a partitioned
  table's `Append` (`hybrid::fused`); `tests/text_tables.rs`.  pg-compat's
  `tsvector` and `tsquery` as PostgreSQL's types on its wire (oids 3614,
  3615, `pg_type`, `format_type`), their binary forms both ways
  (`tsearch::vector_send` / `vector_recv` / `query_send` /
  `query_recv`), `tsvectorsend` and `tsquerysend`; `<N>` up to 16,384
  and the clean-up's distance unchecked, as PostgreSQL's;
  `tests/wire.rs`'s `text_search_types_through_a_real_driver` and
  `…_through_nucleus_protocol`; `bench/text/beir.py --layout`.
- **2026-11-11 — CI fixes:** `ext::text` and `ext::Expr` (pg-compat's
  text search named `nucleus_sql::text` and `::expr`, past the module
  boundary); `tests/vector.rs`'s few-groups spill runs until two workers
  take morsels (a single worker's groups fit: on a runner of few cores
  one may take them all).
- **2026-11-11 — §M14.21 T8b, PostgreSQL's ranking and headlines in
  pg-compat:** `ts_rank`, `ts_rank_cd` (`tsrank.rs`, with a port of
  PostgreSQL's `qsort`) and `ts_headline` (`tsheadline.rs`) as
  PostgreSQL computes them; the optimizer pass `postponed` (output
  expressions computed above `LIMIT`); `tests/tsearch.rs` with 2,700 more
  of PostgreSQL 18's answers, `tests/sort.rs`'s
  `the_output_is_computed_on_the_rows_kept`; `bench/text/tsearch.py
  --rank`.
- **2026-11-11 — §M14.21 T8a, PostgreSQL's text search in pg-compat:**
  `tsvector`, `tsquery`, the makers and `@@` (`modules/pg-compat`
  `tsearch.rs`), evaluated as PostgreSQL's `TS_execute`;
  `ScalarFunction::rewrite` (the binder binds the call it gives), by
  which `to_tsvector(cfg, col) @@ maker(cfg, 'q')` becomes the text
  index's `col @@ q'`; `tests/tsearch.rs` with PostgreSQL 18's answers
  (`bench/text/tsearch_pg.py`), `tests/slt/03_text_search.slt`;
  `bench/text/tsearch.py` (against PostgreSQL's GIN).
- **2026-11-10 — §M14.21 T7b, the sparse vector index:** `USING sparse`
  (`text/index/sparse.rs`) on the text index's storage with weighted
  documents (`Doc::weights`, `segment::weight_bits`,
  `Postings::push_weighted`, `Store::weighted`, `segment::merge`'s
  `weighted`), `Scorer::dot`; `<#>` ranked exactly within a margin;
  `bench/text/hybrid.py --sparse` (SPLADE, pgvector's sparse HNSW).
- **2026-11-10 — §M14.21 T7a, hybrid search:** `rrf(r1, r2, …)` and
  `convex(r1, r2, α)` (`hybrid.rs`; the optimizer pass `hybrid::fused`:
  each ranking's first 100 rows by its index, `UNION ALL`, grouped by the
  primary key, ranked or normalized over each list);
  `ScalarFunction::found` (`text_score`'s rows are `@@`'s);
  `bench/text/embed.py` (fastembed: bge-small-en-v1.5, SPLADE++) and
  `bench/text/hybrid.py` (BEIR: text, vector, `rrf`, `convex`).
- **2026-11-10 — §M14.21 T6, slop, highlights and snippets:**
  `"a b"~N` (`Node::Phrase`'s slop, `query::phrase` — Lucene's sloppy
  matcher and weight — for rows, segments, BM25 and highlights);
  `highlight(col @@ q [, start, stop])` and `snippet(col @@ q [, start,
  stop, ellipsis, words])` (`text/highlight.rs`, `text_highlight`,
  `text_snippet`) through `ScalarFunction::of_condition` /
  `bind_condition`; `bench/text/beir.py --snippets`.
- **2026-11-10 — §M14.21, `@@` estimated by the text index:**
  `IndexMethod::selectivity` and `index_method::selectivity`, asked by
  `Stats::sampled` before the kept sample; the text index's from its
  words' document counts (`query::share`).  An analyzed table's text
  query no longer analyzes the sample's texts at each planning (SciFact
  46 → 0.27 ms a query).  `59_text_score.slt` checks the estimates.
- **2026-11-10 — §M14.21 T5c, scores read from the ranking:**
  `IndexMethod::values` (the text index's BM25) and `RankAsk::values`;
  `MethodRank::value` — the ranked call, its value one more column past
  the table's (`Plan::width`, `Access::valued`); `optimizer::ranked`
  rewrites the projection's call to read it (one table's scan, not an
  `Append`); `exec` appends the call's value where the index did not
  rank (`method_rows` says whose rows they are); `prune` reads the call's
  columns for it; the text index pushes each row's score; `EXPLAIN`
  `… with values`; `tests/text_index.rs`, `59_text_score.slt` (§8.17,
  §8.19).
- **2026-11-10 — the index cache sized by the machine:**
  `nucleus_platform::real::physical_memory` (macOS `hw.memsize`; Linux
  `MemTotal` and the cgroup v2 / v1 limit; `None` elsewhere);
  `object_cache::budget` a quarter of it unless `--index-cache` sets it
  (1 GB where unknown), `nucleus_sql::index_cache`; the server's first
  line names it (§3.2, §9).
- **2026-11-10 — §M14.21 T5b, block-max MaxScore and a parallel
  build:** segments version 2 (`segment.rs`: a skip list per term in
  more than one block — last document, bytes, the (frequency, length)
  impacts no other pair beats; `Segment::blocks`, `Segment::block`;
  version 1 read); scores in fixed point (`score::fixed`, units of
  2⁻³², the same sum in any order); windowed MaxScore over the impacts
  (`store.rs`: `max_score`, `Cursor`, `Top`), `View::ranked(q, sc, n)`
  and `Ranked::complete`, `n` sized by the expected share and every
  match scored where it is a 64th of them, a second pass sized by the
  share seen, `every_match` term at a time; `CREATE INDEX … USING text`
  on the statement's workers (`TextIndex::build`, `Store::append_segments`,
  `Store::merge_all` / `merge_due`, `segment::merge` in runs: one segment
  up to 3 GB); the server's
  `--index-cache` (`object_cache`'s budget; by default a quarter of
  the memory the process may use, `nucleus_platform::real::physical_memory`);
  `bench/text/beir.py` loads MS MARCO in parts (`--split`, `--queries`,
  `--index-cache`); `tests/text_index.rs` `pruned_as_scored_in_full`
  (§8.19, §9).
- **2026-11-10 — §M14.21 T5b, found rows by a merge with the table's
  scan:** `KvChunks::seek` and `next_chunk_where` (keys a predicate
  takes, the rest passed by their keys, their values not read), the
  engine's `Scan::seek`, the B+tree's `Range::next_key_into` /
  `value_into`; `TableStorage::rows_at` (rows to a callback, the share
  measured kept by the caller), `exec::entries_at` (a lookup each or
  reading on, by the share wanted, measured as it goes; the scan opened
  only where it reads), `exec::rows_at` (runs on the workers);
  `exec::method_rows` reads the found rows a block at a time through it;
  the text index's rank still a lookup each (measured);
  `tests/text_index.rs` ties at every limit (§6, §8.17, §8.19).
- **2026-11-10 — §M14.21 T5a, one ranking for every method:**
  `IndexMethod::ranks` (with `nulls_first`), `rank_cost`, `rows`,
  `rank` (`RankAsk`, `RankCost`, `Keep`, `Among`; `Pks` moved to
  `index_method`), `rows_where` without its rank; `Access::Nearest`
  gone, `Access::Method { index, served, rank }` with `plan::Served`
  (`above`: a statement's condition over a row-level security barrier)
  and `MethodRank`'s `within`, `share`, `checks`, `partition`;
  `optimizer::ranked` in place of `nearest` and `method_ranks`,
  `method_filters` under a barrier; `exec::method_rows`, `ranked_rows`,
  `among`, `unserved`; HNSW's cost, `among_most` and partitions behind
  its `rank`; the text index ranks with filters, key filters and
  policies (`View::ranked`, `Ranked`), and its matches are what HNSW
  ranks among (`among ix: body @@ …`); `tests/text_index.rs` (filters
  and row-level security against the unranked order),
  `59_text_score.slt`, `bench/text/beir.py --filters` (§8.17–§8.19).
- **2026-11-09 — §M14.21 T5, BM25:** `score(col @@ q)` — Lucene's BM25
  over the index's statistics read once a statement (`text_stats` in an
  uncorrelated subquery, `text_score` a row), `k1` and `b` options;
  `ORDER BY score(...) DESC LIMIT k` ranked by the index from its
  postings (a bag of words term at a time), the same numbers as a row's;
  `IndexMethod::function`, `ranks`, `rows_where`'s `Rank`,
  `Access::Method`'s `rank`, `optimizer::method_ranks`; versions counted
  only where a tombstone names them, unions of many lists by a bitmap
  (`count(*)` of a FiQA query 3.2 → 1.4 ms); `59_text_score.slt`,
  rankings in `tests/text_index.rs`, `bench/text/beir.py` (§8.17,
  §8.19).
- **2026-11-09 — §M14.21 T3–T4, the text index:** `USING text (col)
  WITH (analyzer = …)` — deltas and tombstones, segments of bit-packed
  128-blocks, deleted objects, seals and logarithmic merges, exact
  matches and BM25 statistics in every snapshot (`text/index/`);
  `IndexMethod::operand`, `serves`, `rows_where`, `Access::Method`,
  `optimizer::method_filters`, `exec::method_rows`, the binder's
  `index_operand`; `object_cache` (shared with HNSW, with `object_id`);
  `tests/text_index.rs`, `tests/text_index_crash.rs`,
  `58_text_index.slt`; indexed queries in `bench/text/analyzers.py`
  (§8.17, §8.19).
- **2026-11-09 — §M14.21 T2, text queries:** `text @@ query` on rows —
  Lucene's syntax (words, phrases, `*` prefixes, `~` fuzzy terms, `+`,
  `-`, `AND`, `OR`, `NOT`, parentheses), parsed once into leaves and a
  boolean tree, a batch kernel; `Analyzer::normalize`; queries in
  `bench/text/analyzers.py` (§8.19).
- **2026-11-09 — §M14.21 T1, text analyzers:** `text::Analyzer`,
  registered by name (`Registry::add_analyzer`, `nc_catalog.text_analyzers`);
  UAX #29 words from generated Unicode 16 tables, Porter's stemmer
  (Lucene's), Snowball 3.0.1's stemmers for thirteen languages
  (generated Rust, vendored) with Snowball's stop words, a trigram
  analyzer; `tokenize(text [, analyzer])`; `bench/text/data.py` (§8.19).
- **2026-11-09 — §M14.12 V7, closing vectors:** vectors and sparse
  vectors stay in their row however long (`Type::stored_with_row`,
  `large::out_of_line_value`; `crates/sql/tests/large.rs`
  `vectors_stay_in_their_row`); exact searches held to the workers
  (`crates/sql/tests/vector.rs` `exact_vector_searches_run_on_the_workers`);
  `sparsevec` in every driver (Rust `Value::SparseVector`, C
  `NC_SPARSEVEC` / `nc_sparsevec`, C++ / Python / JavaScript / Java
  `SparseVector`) and on pg-compat (oid 13203, pgvector's binary form);
  a registered type's `ncp` parameter kept as its check reads it back
  (canonical), refused with the check's SQLSTATE; `ext::sparse`
  (§8.1, §8.12, §9, §10, §11).

- **2026-11-09 — §M14.12 V7 step 1, query vectors from rows:** a
  subquery that does not read the scanned row is a fixed query vector
  (`optimizer::fixed`, `expr::row_free`); `LATERAL` (`TableRef::Lateral`,
  `binder::item_after`, `binder::lateral_join`; functions in `FROM` read
  the items before them), run as an index nested loop's right side,
  also on worker threads (`exec::parallel_lookups` takes a sort and a
  limit above a scan and an index method's search;
  `parallel::SharedTxn` gives its transaction's shared reads and
  instance; `budget::workers` is 1 on a worker); `EXPLAIN` `Nested Loop
  (per row)`; `crates/testkit/slt/55_lateral.slt`;
  `bench/ann/related.py`; `bench/common.py` and `bench/ann/related.py`
  reach the server over `::1` with `NUCLEUS_BENCH_HOST` / `--host`, and
  `ncsql -h [addr]:port` takes an IPv6 address; the bench scripts remove
  their containers' volumes (§8.3, §8.4, §8.5, §8.18).

- **2026-11-07 — §M14.12, vectors against pgvector; V7 planned:**
  `bench/ann/pgvector_ref.py --quantize half|binary --rescore
  --no-inserts` (cosine data too; pgvector's `halfvec` and
  `binary_quantize` indexes) and `--server-efs` there and in
  `bench/ann/sql.py` (the server's own time by `EXPLAIN ANALYZE`);
  `docs/benchmarks.md`'s vectors summary; the types table, the HNSW
  syntax, `sparsevec` on pg-compat and in the drivers (§8.1, §8.18, §9,
  §10).  PLAN.md §M14.12 V7 recorded as the next step.

- **2026-11-07 — §M14.12 V6b, sparse vectors:** `sparsevec` /
  `sparsevec(n)` (`sparse.rs`: `Sparse`, `View`, `sparse::distance`);
  the vector distance functions take either type
  (`vectors::distance_function`); the law kit's generator;
  `crates/testkit/slt/54_sparsevec.slt`; `bench/ann/sparse.py` (§8.1).

- **2026-11-07 — §M14.12 V6a, quantized HNSW graphs:** `WITH (quantize
  = 'half' | 'int8' | 'binary', rescore = n)` (`graph::Codec`,
  `graph::Space` — `Params::metric` is now `space`; `hnsw::serves`
  gives the `rescore` too); the kernels `to_half`, `from_half`,
  `l2_squared_half`, `dot_half`, `l1_half`, `dot_u8`, `l1_u8`, `hamming`;
  `bench/ann/sql.py --quantize --rescore --no-inserts` (cosine datasets
  too), `bench/ann/data.py dbpedia-openai3-1536-100k` (§8.18).

- **2026-11-07 — §M14.12 V5, filtered vector search:** `ef_search`
  counts the rows that pass (`hnsw::Ask`, its `share`; the graph asked
  again as the share passing near the query needs); searches among a
  filter's B-tree range, exactly, from the vectors in memory
  (`Access::Nearest`'s `within`, `exec::among`, `hnsw::among_most`,
  `Index::candidates_among`, `ByRow` a hash map behind a read-write lock,
  `Pks` public); row-level security as the search's `checks`
  (`Access::Nearest`'s `checks`; `Access::for_each_expr`,
  `for_each_expr_mut`); `PARTITION BY (c, …)` on an HNSW index, a graph
  per value (`CreateIndex::partition_by`, the method's `partition_by`
  option, `hnsw::Id`'s `part`, `Access::Nearest`'s `partition`); a
  partitioned table's partitions searched each under the `Append`;
  `bench/ann/filtered.py` (§8.18).

- **2026-11-07 — §M14.12 V4b, HNSW searches while rows come in:**
  `Kv::vacuum_range` (`Engine::vacuum_range`, the vacuum's sweep in
  chunks, `sweep_chunk`) after each seal; a compaction apart from the
  folds (`Index::compaction`, `put_compaction`, `install`, `warm`;
  `Compaction`); the patches' levels merged by the logarithmic method;
  the upkeep only by writing sessions while rows come in
  (`IndexMethod::after_statement(kv, wrote)`); seal and fold sizes from
  the row costs the searches measure; the buffer pool's flushes a page
  at a time under the shard's read lock (§4.3, §6.1, §8.18).

- **2026-11-07 — §M14.12 V4b step 4, HNSW settled:** the upkeep after
  every statement outside a block (`IndexMethod::after_statement`,
  `index_method::after_statement`, renamed from `after_commit`), the rows
  left sealed noted until folded; a search reads about `k` rows, nearest
  first, passing over stale ones; `crates/sql/tests/hnsw_crash.rs`;
  `bench/ann/sql.py` (§8.18).
- **2026-11-07 — §M14.12 V4b step 3, nearest-neighbour searches in the
  planner:** `Access::Nearest` (`Access::secondary`), the optimizer's
  `nearest` pass, `exec::nearest`; `hnsw::search`, `nearest_rows`,
  `rows`, `serves`, the session setting `hnsw.ef_search`;
  `vectors::Metric::of_function` (§8.18).
- **2026-11-07 — §M14.12 V4b step 2, HNSW as an index method:** `hnsw`
  (`graph`, `store`, `cache`; `nearest`, `status`, `upkeep_now`),
  registered by the built-in module; `IndexMethod::after_commit` and
  `index_method::after_commit`, called by the session after each commit;
  `Kv::instance` / `KvTxn::instance` (§6.1, §8.18).
- **2026-11-07 — §M14.12 V4b step 1, index access methods:**
  `index_method` (`IndexMethod`: `define`, `write`, `build`, `check`;
  `Registry::add_index_method`); `CREATE INDEX … USING method (col
  opclass) WITH (…)`; the index record's method, operator classes and
  options (table record version 14); `nc_catalog.indexes.method`,
  `opclasses`, `options`; pg-compat's `indexdef` with them (§8.17).
- **2026-11-06 — §M14.27 S8b, `SUMMARIZE`:** the statement
  (`Statement::Summarize`, `summarize`), read-only and described; the
  MCP tool `summarize_table` (§8.5, *`SUMMARIZE`*; MCP in §6).
- **2026-11-06 — §M14.27 S8a, drift and tests:** `ks_test`, `auc`,
  `psi`, `js_divergence`, `chisq_test` (§8.5, *Drift and tests*);
  `quantile::Doubles` (the ordered sets' store for walks in order);
  `quantile::sort_keys`, an LSD radix sort for 8-byte keys (`mode` and
  the walks).
- **2026-11-06 — §M14.27 S7, sampling and splits:** `TABLESAMPLE
  BERNOULLI | SYSTEM (p) [REPEATABLE (seed)]` (a filter by the primary
  key's stable hash with `REPEATABLE`), `hash_unit`, `reservoir_sample`,
  `random()`; `ScalarFunction::parallel_safe`; `ANALYZE`'s Algorithm L reservoir moved to `sample::Reservoir` and
  shared (§8.5, *Sampling*).
- **2026-11-06 — §M14.27 S6, sketches:** `stablehash` (xxHash64 of
  the key encoding); `approx_count_distinct`, `hll_agg`, `hll_merge`,
  `hll_count` and the type `hll` (HyperLogLog++, Ertl's estimator);
  `approx_percentile` / `approx_quantile`, `ddsketch_agg`,
  `ddsketch_merge`, `ddsketch_quantile`, `ddsketch_count` and the type
  `ddsketch`; `approx_top_k`, `approx_top_k_counts` (§8.5, *Sketches*).
- **2026-11-06 — §M14.27 S5, ordered sets:** `percentile_cont`,
  `percentile_disc`, `mode` `WITHIN GROUP (ORDER BY …)`, `median`,
  `width_bucket`, `histogram` (§8.5, *Ordered sets*);
  `Aggregate::ordered_set` and `check_direct`; the grammar's `WITHIN
  GROUP`; exact selection over order-preserving 8-byte keys, combinable
  partial states, a radix-partitioned spill past `work_mem`; constant
  expressions evaluated once per batch in the vectorized executor (§8.5,
  *Batches*).
- **2026-11-06 — §M14.27 S4·sort, the sort and provided orders:**
  `sorter` — normalized-key records with an abbreviated prefix, chunks
  sorted stably in memory or in scratch runs with a sparse index, a
  merge split into key ranges on the workers — for every full sort
  (§8.5, *Memory*); a `Sort` a primary key's scan already gives left
  out, identity projections dropped; unfiltered chains on the workers
  and a `LIMIT`'s bound through projections and filters to the scan.
- **2026-11-06 — §M14.27 S4, window functions:** `OVER`, `WINDOW`,
  `ROWS` / `RANGE` / `GROUPS` frames with `EXCLUDE`, every aggregate as a
  window aggregate (a running state, small frames fed directly, a
  segment tree of partial states), the ranking and value functions
  (§8.5, *Window functions*); a `Sort` per window, a final `ORDER BY` the
  last window gives left out; `GroupAccumulator::finish_keeps_state`;
  `avg` of doubles rounded once (`ExactSum::mean`).
- **2026-11-06 — §M14.27 S3, two variables:** `corr`, `covar_pop`,
  `covar_samp` and the `regr_*` family (§8.5, *Parallelism*);
  `ExactSum::add_product` one exact step; `BigInt::div_big` Knuth's long
  division.
- **2026-11-06 — §M14.27 S2, moments:** `variance`, `var_pop`,
  `stddev`, `stddev_pop` (and the `_samp` names), `skewness`, `kurtosis`
  (§8.5, *Parallelism*), `bigint::BigInt` and `Wide`; `ExactSum`'s
  state smaller and merged without copies (`avg` by a million groups
  3.2 → 2.0 s).
- **2026-11-06 — §M14.27 S1, the exact accumulator:** `fsum::ExactSum`
  is Neal's superaccumulator (§8.5, *Parallelism*): additions, exact
  subtraction and products, rounding from the integer; the split law
  tested at 1–32 workers.
- **2026-11-06 — §M14.12 V2b, components by position:** `x[i]`,
  `x[lo:hi]`, `UPDATE … SET x[i] = v` for arrays and vectors (§8.1),
  through the type capability `Elements` (§8.12); Python vectors as
  `(n, d)` numpy and Arrow `fixed_size_list<float32>` (§10); pg-compat's
  `vector` oid, `to_regtype` and pgvector's binary format (§9).
- **2026-11-06 — §M14.12 V2, the exact search bound by bandwidth:**
  `large::Chunks` (values out of line read beside a batch scan's rows,
  §8.1), type lookups kept a thread (§8.12), the server's `--cache`
  (§9).  100k × 768 nearest neighbours 233 → 48 ms, numpy's 55.
- **2026-11-06 — §M14.28 L0, the commit's bytes:** the real platform's
  sync is `fdatasync` on Linux (§3.2); `FileSystem::writes_in_place`
  (false on Apple's systems); where true, WAL segments grown ahead by
  zeros and recycled as spares (§4.5); `truncate_before` syncs the
  directory before dropping segments (a window the simulation found).
  On ext4 a one-row commit 16.6 → 4.4 KiB written, ~4× faster.
- **2026-11-06 — §M14.12 V1, vectors:** `vector` / `vector(n)` (§8.1),
  the `Type` capabilities it needed (`arithmetic`, `modifier` / `fit`,
  `cast_from` / `cast_to`, `aggregate`), distance kernels in
  `nucleus-kernels`, `ncp` tag 11 named `vector`, and every driver's
  native float array (§11); `45_vector.slt`.

- **2026-11-05 — §M14.20 W8, the next batch made ahead:** with a fetch
  size, the server makes the next batch while the client reads one, and
  sends it when asked (drops it on `c`): a cursor of a million rows, 1000
  a batch, 600 → 461 ms; a Python stream 2.8 → 2.4 s.  W8 closed.

- **2026-11-05 — §M14.20 W8, one wire format crate:** `nucleus-wire`
  holds the protocol's versions, kinds, tags, frames, values and columnar
  layout; the server and the Rust driver use it instead of their four
  encoders and decoders, the server no longer through the storage's row
  encoding.  The same bytes on the wire, every type checked.

- **2026-11-05 — §M14.20 W8, every driver pipelines:** `pipeline` and
  `execute_many` (`executeMany`) in Python, JavaScript, Java, C and C++
  as in Rust; a statement for many rows runs all or none, one commit for
  all — an insert 185 → 11.5 µs a row, 100 a call.  The C driver sends a
  frame in one write and reads through a buffer: a point read 27.5 → 25
  µs.

- **2026-11-05 — §M14.20 W8, pipelining:** the server flushes its
  replies only when no next message waits in its read buffer; the Rust
  driver's `Client::pipeline` sends statements 32 KiB at a time and reads
  their replies.  A point read 100 at a time costs 5.8 µs each, one at a
  time 25.7.

- **2026-11-05 — §M14.20 W8, a session's texts parsed and normalized
  once:** a session keeps a text's statements as parsed
  (`Session::parse`) and its key in the statement statistics, with the
  plans' admission (`by_text::ByText`, one type for every entry by a
  text).  A parameterized point read on one connection 29.3 → 25.8 µs.

- **2026-11-05 — §M14.20 W8, pg-compat's prepared statements on the
  session's cache:** Parse describes by the statement's text, and Bind
  describes again (from the cache while the catalog holds), refusing a
  statement whose result changed since Parse with `0A000`, as PostgreSQL
  does — before, it kept Parse's description and ran the new plan.  A
  prepared point read through `postgres` unchanged, 40.7 µs.

- **2026-11-05 — §M14.20 W8, a session's plans by their text:** a
  query's plan and a statement's description kept by its text while the
  catalog holds, once the text came again (at most 512); a parameterized
  point read on one connection 39.2 → 29.0 µs.

- **2026-11-05 — §M14.20 W8, a point read set up as one:** a scan of
  one key of a unique index is not cut into morsels; `split_keys` finds
  each node's children in the range by binary search; the real platform
  asks the OS for its CPUs once.  A point read on one connection 38.8 →
  35.8 µs (literal), 42.7 → 39.9 (parameter).

- **2026-11-05 — §M14.20 W8, a session's catalog cache:** the KV store
  watches key ranges (`Kv::watch`, `KvTxn::watched_as_at`); a session
  keeps tables, database settings, ACLs, owners and effective roles
  across statements while no commit writes the catalog — never for a
  snapshot that reads it otherwise.  A parameterized point read on one
  connection 52 → 42 µs, `SELECT 1` 28 → 25.

- **2026-11-05 — §M14.20 W7, LZ by wild copies:** the decoder copies
  literals and matches in fixed 16-byte pieces into room left past the
  output (LZ4's way), 2–2.5× the one before; ClickBench's `SELECT *` on a
  column table 133 → 116 ms.

- **2026-11-05 — §M14.20 W7, the file grown ahead:** the pager writes
  zeros ahead of the pages it allocates, an eighth of the file at a time
  (1–64 MiB), so a page written past the old end lands in blocks the
  file already has.  The TPC-H load on row tables 56 → 27 s; a logged
  `COPY` of `lineitem` 22 → 9 s.

- **2026-11-05 — §M14.20 W7, page reads without zeroing:** the file is
  read into a buffer each thread keeps, each page copied out once (a
  read had allocated and zeroed both its run and every page); a batch
  scan reading no column (`count(*)`) does not look into its rows.
  ClickBench on a row table 6.5 → 6.1 s, its `count(*)` 93 → 78 ms.

- **2026-11-05 — §M14.20 W7, row format version 3:** an offset every
  16 columns, so a scan reading a few of a wide row's columns skips at
  most 15 values to each (`RowHeader::seek`, both decoders); text,
  `char(n)`, bytea and enums under 256 bytes with a one-byte length
  (tags 22–25, rows only — the wire unchanged); one row writer
  (`encoding::RowWriter`).  Versions 1 and 2 still read.  ClickBench on a
  row table 7.2 → 6.25 s, its file 984 → 902 MB.

- **2026-11-04 — §M14.20 W6, a column table's point reads:** a segment's
  directory entry decoded once and cached by its id (it decoded every
  column's least and greatest values a lookup); its row keys searched
  through marks — every 32nd key's first 8 bytes — first.  TPC-H Q19
  40 → 37 ms, Q20 167 → 156.

- **2026-11-04 — §M14.20 W6, a small frame for `Expr::eval`:** its
  less common nodes evaluated in `eval_other`, so each node of a row's
  expression takes 480 bytes of stack, not 1.7 kB (TPC-H Q18 305 → 262
  ms on column tables).

- **2026-11-03 — §M14.20 W6, correlated subqueries on the workers:** a
  correlated subquery runs on worker threads for each row, as on the
  statement's thread, in a query whose subquery reads only the row it
  runs for and nothing that differs by thread (`expr::ready_subqueries`);
  a filter or projection with one over rows that are not a pipeline's
  runs in blocks on the workers (`exec::OnWorkers`, shared with an index
  nested loop's lookups); the buffer pool's frames and shards take a
  cache line each, its hits counted by shard.  TPC-H Q20 577 → 173 ms on
  column tables.

- **2026-11-03 — §M14.20 W6, shared reads without a queue:** the
  engine's intent statuses and running ranges under a reader-writer
  lock; `KvRead::first` (a worker's lookup of a column table's segment
  without read-ahead); no lock for unlogged writes in a transaction
  without a fresh range; `EXPLAIN ANALYZE` reads only the columns the
  query needs (TPC-H Q19's took 18.6 s, every column of `lineitem` a
  row).

- **2026-11-03 — §M14.20 W6, `DISTINCT` inside aggregates as groupings:**
  `count(DISTINCT x)` and the aggregates beside it become a grouping by
  the group and `x` (the others' partial states) and one by the group
  (the `DISTINCT` call fed `x`, the others combining) — both the
  vectorized, parallel grouping; `Aggregate::order_free` says which
  aggregates may be fed so (§8.6, §8.12).

- **2026-11-03 — §M14.20 W6, typed aggregate states:** a grouping's
  `min`, `max`, `bool_and` and `bool_or` keep a value a group, its `sum`
  and `avg` of integers or of decimals at one scale an exact sum and a
  row count (a general state a group for the rest, and for a sum that
  meets another scale or kind); an `avg`'s partial state is its rows and
  sum; a grouping counts its states' bytes as the accumulators tell
  (`GroupAccumulator::group_bytes`), so fewer groups spill (§8.5, §8.12).

- **2026-11-03 — §M14.20 W6, a decimal division in one step:** `/` on
  numerics divides once when the dividend scaled up by the digits asked
  for (and one to round on) fits 128 bits, else by long division as
  before; a tiny dividend over a huge divisor gives its zero, not an
  overflow.

- **2026-11-03 — §M14.20 W6, top-N:** a sort right below a `LIMIT`
  keeps only the rows the limit takes and skips — a heap of that many
  (`spill::Top`; ties in the input's order, so the rows of the full
  sort), its rows built only when their keys enter, on each morsel of a
  parallel sort; past `work_mem` the full sort, as before (§8.5).

- **2026-11-03 — §M14.20 W6, groupings past `work_mem` on the workers:**
  one bound for a parallel aggregate's groups — past `work_mem` a running
  morsel writes its partial states to scratch by merge part and goes on
  empty, a morsel done keeps its groups while they fit in half; the merge
  parts read them back on the workers (they no longer give up and leave
  it to one thread partitioning rows); merged rows past half of
  `work_mem` a part at a time.  Scratch runs are shared between threads
  and read by byte ranges (`Run::at`, `Sealed::range`).  ClickBench Q32
  2.5 → 0.62 s (§8.5).

- **2026-11-03 — §M14.20 W3b, batches into storage:** one batch insert
  path (`dml::insert_batch`, `TableStorage::insert_batch`) for `INSERT`,
  `COPY` and partition moves — rows owned, row ids per batch, foreign-key
  keys deduplicated, the first error in row order; a column table's
  ascending batch gathered at once; segments built from typed vectors on
  threads (the same bytes as before); `COPY`'s parse overlapped with its
  stores (`nucleus_kv::Locked`); `TableStorage::sample`, so `ANALYZE`
  builds only the rows it takes.  Fixed: enum values read from a column
  segment lost their labels.  TPC-H SF 1: row load ~34 → ~30 s, column
  load ~34 → ~26 s (§8.7, §8.8, §8.15).
- **2026-11-02 — §M14.20 W2, one sorted bulk path:** `CREATE INDEX`,
  `ALTER … TYPE` and key rewrites build their indexes through
  `IndexBuild`: only the index's columns read, in parallel; entries in one
  buffer with abbreviated keys, sorted in parallel, past `work_mem` one
  run of byte records per spill merged by a heap; uniqueness by
  neighbours; written in key order into the fresh range; internal nodes
  packed to 7/8 as leaves are.  `exec::index_entry` (unused) removed.
  Fixed: a column-table statement that failed part way left its gathered
  rows for the next statement on the thread, which stored them past the
  unique checks.  TPC-H SF 1 row load 69.8 → 45.6 s (its indexes 40.3 s
  when profiled, now 15.8 s).
- **2026-11-02 — §M14.20 W1, quick gains:** `ANALYZE` by Algorithm L
  (11.5 → 5.5 s on `lineitem`), row decoding stops after the last wanted
  column, checkpoints after 1 GiB, `--sync ordered|full` (D17), 64 KiB
  wire buffers, the JS driver's frames joined once.  Load 79.4 → 69.8 s.
- **2026-11-02 — §M14.20 W0, column tables' concurrent writes:**
  overlapping writers conflict (`40001`) as on a row table; the second's
  rows were lost.

- **2026-11-01 — §M14.20 V13, decimal vectors:** `Vector::Dec` —
  decimals of one scale as their mantissas, decoded so from a column
  store's decimal segments and a row table's numeric columns —, kernels
  for their `+`, `-`, `*` and comparisons (`vector::dec_kernel`), and
  `sum` / `avg` adding them at their scale.  TPC-H SF 1 on column tables
  Q1 467 → 185 ms, Q6 143 → 82, Q14 120 → 97, Q15 101 → 74, Q3 162 →
  133; on row tables Q1 784 → 493.
- **2026-11-01 — §M14.20 V13, key filters, eager aggregation, parallel
  merges:** `keyfilter` — an inner or semi hash join whose right side was
  narrowed hands its integer keys (range, a list of up to 64, else a
  Bloom filter) to the scans below its probe side (`Step::Keys`, the
  range a column store's segment bound; every executor alike, `EXPLAIN
  ANALYZE` marks the scan); `eager` — a grouping by a join's left key
  over infallible aggregates of the right side computed below the join
  (`Aggregate::infallible`); parallel aggregates of many groups merged on
  the workers a hash part each (`MERGE_PARTS`), those in key order
  finished on the workers but for each morsel's edges; compact partial
  states (`count`, `min`/`max`/`bool_*`, `sum` of no doubles), the
  accumulators grown by half again, one probe for an integer key;
  groups by a direct index over a narrow integer range, else a salted
  table hashing and comparing a batch's vectors in place (`keytable`);
  join tables on two integer keys hashed as a pair, a batch's lookups
  before its output, and a build side that is no pipeline gathered in
  columns (`JoinTable::gather`; spilled past work_mem as before);
  dictionary segments decoded and cached as codes and entries
  (`Vector::Dict`), a filter's leading tests of such a column tried on
  the entries once a segment (`vector::DictFilter`, `Scan::dicts`).
  TPC-H SF 1 on column tables Q1 535 → 471 ms, Q5 528 → 354, Q9 2437 →
  946, Q13 367 → 99, Q18 885 → 373; on row tables Q5 1010 → 793, Q9 2950
  → 1423, Q13 424 → 173, Q18 1334 → 747.  ClickBench on column tables
  0.31× → 0.26× PostgreSQL's time.
- **2026-11-01 — §M14.20, TPC-H Q13 and Q16:** `columns::Columns` —
  rows a column at a time — for the hash join tables the workers make
  (the keys too); `kernels::like_parts` (`LIKE` with `%` inside the
  pattern), substrings found by their first and last bytes 32 places at
  a time, the row-at-a-time `LIKE` over bytes for ASCII; `NOT LIKE`'s
  selectivity 0.9; uncorrelated `IN (subquery)` through the `IN`-list
  kernel (`in_consts`, a hash set past eight items);
  `expr::prime_subqueries` / `vector::parallel_safe_in`: uncorrelated
  subqueries run once before workers use them, the cache shared with
  the workers (`Arc` rows).  TPC-H SF 1 0.67× / 1.27× PostgreSQL's time
  (column / row tables), ClickBench 0.31× / 2.31×
  (`docs/benchmarks.md`).
- **2026-11-01 — §M14.20, TPC-H Q19 and Q22:** `Vector::Char`
  (`char(n)` from row and column storage, compared without trailing
  blanks), an `IN`-list kernel, `ScalarFunction::call_batch` (`substr`'s
  kernel), uncorrelated subqueries evaluated once per batch evaluation;
  index nested loops on worker threads (`vector::on_workers`, shared
  with the morsels); the buffer pool's hits under its shard's read lock,
  page ids hashed by one multiplication; the column store's cache of
  decoded columns in 16 read-locked shards under one bound.  TPC-H SF 1
  0.75× / 1.40× PostgreSQL's time (column / row tables), ClickBench
  0.32× / 2.32× (`docs/benchmarks.md`).
- **2026-11-01 — §M14.20, TPC-H and ClickBench again** (at `e2d1afa`,
  `docs/benchmarks.md`): TPC-H SF 1 1.03× PostgreSQL's time on column
  tables and 2.34× on row tables in the geometric mean (1.10× and 2.24×
  on 10-30); ClickBench 0.34× and 2.47× (0.34× and 2.51×); the loads
  faster (TPC-H 98 s / 111 s from 118 s / 125 s, ClickBench 18.7 s /
  20.9 s from 21.7 s / 21.4 s).  Row tables' times vary between runs by
  whole queries (Q3 3.2 s in one run, 1.2 s in the next); not yet
  explained.

- **2026-11-01 — §M14.20, the self-join:** a hash join whose right side
  is a pipeline has it collected (its keys evaluated a batch at a time)
  on worker threads, morsels in key order; the table groups each key's
  row numbers in one array (it allocated a vector per key, to make and
  to free).  `SELECT count(*) FROM b x JOIN b y ON x.id = y.v` over 1M
  rows ~490 → ~190 ms: 1.7× PostgreSQL's (4.2× before).

- **2026-11-01 — §M14.20, the load:** `put_new` notes the run of keys
  without an entry up to the tree's next one, and a bulk insert of new
  keys in order looks at the tree once, not once a row; a spill checks
  its keys as a commit does (the recent commits' keys first), not by a
  look at the tree per key; a spilled transaction's commit deletes the
  intents only of the keys inside its spilled span (it deleted one for
  every key written after the spill) and builds its ops in key order,
  without a sort.  Per row of the load, fewer allocations: the primary
  key's suffix borrowed, `||` appending to its left text, the casts to a
  column's own type first.  The 1M-row `INSERT … SELECT` ~2,000 →
  ~1,250 ms through the server (~1,080 embedded): 1.2–1.4× PostgreSQL's.

- **2026-11-01 — §M14.20, a commit's leaves prepared while others are
  installed:** a sorted batch's workers run for the whole batch, a
  window ahead of the walk that installs their leaves (it waited for each
  window, and they for its installs); prepared pages are swapped into
  the pool's frames, not copied.  The 14,768 leaves of the 10% delete:
  installed in ~24 ms (the walk was ~37, waiting for windows ~20 of
  them).  A 10% delete ~144 → ~136 ms, a 25% update ~773 → ~750 ms.

- **2026-11-01 — §M14.20, a delete's rows stashed once:** `DELETE` from a
  table that is not partitioned writes the rows as the scan stashed them
  (key first), without stashing each again behind its partition's
  number.  A 10% delete ~160 → ~141 ms (1.96× PostgreSQL's time in the
  same run).

- **2026-11-01 — §M14.20, the write set and the recent keys without a
  tree per key:** a transaction's writes are a sorted vector while they
  come in order (a B-tree map once they do not), and a large commit's
  keys join the recent commits' as one sorted run; the commits before a
  snapshot are skipped as a whole.  Per written row: a push and one
  comparison, where it was two tree lookups and two inserts.  A 10%
  delete ~225 → ~160 ms, a 25% update ~935 → ~785 ms, the load
  ~2 300 → ~2 000 ms; 20 updates of 100 000 rows 5.5 → 4.6 s.

- **2026-11-01 — §M14.20, garbage collected as leaves are rewritten:** a
  commit no longer walks its keys' versions to delete the old ones; its
  batch drops them from the leaves it rewrites anyway (a compaction
  filter, `BTree::apply_sorted_filtered` / `Store::write_filtered`, not
  logged), for every key there, and its conflict check is answered by the
  recent commits' keys, the tree read only for the rest.  A 10% delete
  ~260 → ~225 ms, a 25% update ~975 → ~935 ms; 20 updates of 100 000 rows
  6.6 → 5.5 s, the table 32 → 28 MB.

- **2026-11-01 — §M14.20, a commit's leaves on workers:** a sorted batch
  reaching 64 leaves or more merges and encodes them on the CPUs
  (`BTree::set_workers`), installed in order, so the tree is the one a
  thread makes, page for page; entries go to a node's children by a
  search per child.  A 10% delete ~310 → ~260 ms, a 25% update
  ~1 050 → ~975 ms.
- **2026-11-01 — §M14.20, less per written row:** `UPDATE` and `DELETE`
  consume their stashed rows (copied only for `RETURNING`), a delete
  computes index keys only for a table with indexes, a row's key is
  encoded in one buffer, and a commit's batch is sorted by the engine and
  applied as it is (the store copied and sorted it).  A 10% delete
  341 → ~310 ms, a 25% update ~1 150 → ~1 050 ms, the load
  ~2 800 → ~2 500 ms.
- **2026-11-01 — §M14.20, the write path:** `UPDATE` and `DELETE` find
  their rows by the vectorized, parallel scan; a write's early conflict
  check answered by the recent commits' keys; a B+tree range descends
  once (it descended twice), a commit's checks walk one cursor
  (`Cursor::seek_near`), and a sorted batch's leaves are merged by
  reference and encoded in place (`node::encode_leaf`), nothing decoded.
  Fixed: the recent keys were pruned past the visible snapshot, which a
  transaction could still begin at — its serializable reads could miss a
  conflict.  `bench/run.py`: a 10% delete 826 → 341 ms, a 25% update
  1 896 → 1 150 ms.
- **2026-10-30 — §M14.20 V11, vacuum when idle:** the server's vacuum
  runs when no transaction began for 10 s and none runs, in batches of
  2 048 entries,
  stopping when one begins and going on from there later
  (`Kv::vacuum_background`, `Kv::activity`); paced after 10 minutes
  without a pause.  At full speed after each large commit it slowed the
  index builds, `ANALYZE` and queries after a load: TPC-H SF 1 row load
  182 → 129 s.
- **2026-10-30 — §M14.20 V10, more from the V12 measurements:** scan
  filters compare with constant expressions' values (computed when the
  plan is made); a column's two range bounds are estimated together; a
  semi or anti join hashes its left side when that is the smaller.  TPC-H
  SF 1 on column tables: Q4 1.26 → 0.11 s, Q22 0.87 → 0.24 s, Q6 0.49 →
  0.17 s, Q14 0.57 → 0.18 s, Q3 0.36 → 0.19 s.
- **2026-10-30 — §M14.20 V10, from the V12 measurements:** `char(n)`
  columns are segment dictionaries and offsets of their own (they were
  stored value by value), and a dictionary's row is read where it lies —
  a column table's index lookup no longer decodes `l_shipmode`'s segment:
  TPC-H Q19 on column tables 42 s → 0.19 s; a query's correlated
  subqueries keep their results by the outer values they read: Q17 1.5 →
  0.12 s, Q2 0.20 → 0.06 s.
- **2026-10-30 — §M14.20 V12, statistics across columns:** `ANALYZE`
  counts the columns of every multi-column key, index and `CREATE
  STATISTICS` together — distinct combinations and functional
  dependencies — and equalities on several columns, joins on several
  columns and `GROUP BY` / `DISTINCT` are estimated from them; `CREATE` /
  `DROP STATISTICS`; `nc_catalog.statistics_objects`, `.column_groups`,
  `.dependencies`; table record version 13, statistics version 2.
- **2026-10-30 — §M14.20 V11, write intents:** a large transaction's
  spilled writes are versions stamped with its id (intents), resolved by
  its status; the commit is a status record and nothing moves after it —
  every write of a load or an index build written once; `VACUUM` (SQL,
  `Kv::vacuum`) makes committed intents versions, and the server's
  maintenance thread runs it when there are some; store readers let
  waiting writers first; index builds read their rows in chunks.  SF 1:
  `lineitem`'s `COPY` 52 → 38 s, an index on it 30 → 18 s.
- **2026-10-30 — §M14.20 V10, OR implications and existence lookups:**
  an OR across two tables pushes each its implied filter (TPC-H Q19
  770 → 128 ms); uncorrelated subqueries go below semi and anti joins and
  existence lookups stop at the first match (Q22 1034 → 386 ms).
- **2026-10-30 — §M14.20 V10, column tables' point reads:** a B+tree
  range checks its end on the key before reading the value; decimals of
  one scale packed as integers in segments; one row's value read from a
  column's cached encoding (`segment::value_at`); subqueries' scans decode
  only their columns; index nested loops on column tables, costed as
  such; `KvTxn::first`; a commit's conflict checks and old versions in one
  walk per key.  Fixed: an index nested loop's right side reads its left
  row one level down — the plan walkers that move references now count it
  (`XX000 outer column out of range` on TPC-H Q2 over column tables).  SF 1
  in columns: the load 675 → 136 s; Q17 timed out → 1.4 s, Q20 → 0.6 s,
  Q21 4.7 → 1.2 s.
- **2026-10-30 — §M14.20 V10, scans that want one entry:** a
  transaction's scan reads ahead 8 entries at first, doubling to 128 —
  a column table's segment lookup read its whole directory per row (an
  SF 1 `lineitem` loads into columns in 84 s, from most of 729);
  `DELETE` of short rows without reading them again.
- **2026-10-30 — §M14.20 V10, vectorized joins and more:** hash joins
  probed a batch at a time and in parallel; narrow rows through joins;
  the executor's tables on a fast hash; parallel sorts; decimal sums
  without dispatch; `CREATE INDEX` writes declared fresh (`KvTxn::fresh`:
  no conflict checks or old-version collection for a new index's keys);
  `COPY` and `INSERT` tell a duplicate and a conflict from one look at the
  key (`KvTxn::put_new`), encode rows without a buffer per value and parse
  decimals without building strings.  SF 1 on rows, all 22 queries 35 →
  26 s (Q9 6.7 → 2.9 s, Q13 2.5 → 1.3 s).

- **2026-10-30 — §M14.20 V10, index nested loops:** `JoinAlgo::Lookup`
  chosen by cost; semi and anti joins placed among the ordered joins by
  estimate; parallel aggregates in key order merged a morsel edge at a
  time; key-aware join estimates in every estimate.  SF 1 on rows, all 22
  queries 125 → 35 s (Q2 14 → 0.16 s, Q18 25 → 1.7 s, Q21 11 → 3.0 s).
- **2026-10-30 — §M14.20 V10, from the TPC-H profile:** joins on a key of
  two columns estimated by the key (Q9 26 → 6.7 s at SF 1); semi and anti
  joins placed below the inner joins (Q18 25 → 9.6 s); the buffer pool in
  shards, each its own lock; CRC-32C by the CPU's instructions; LZ matches
  copied a period at a time, and only values of 1 KiB or more compressed;
  decoded column segments cached by size, those used longest ago evicted
  (column tables' point reads no longer decode a segment each).

- **2026-10-30 — §M14.20 TPC-H (V10, second part):** `bench/tpch.py`
  (generated TPC-H data, the 22 queries, results checked against
  PostgreSQL's); `EXISTS` / `NOT EXISTS` / `IN` unnested into semi and
  anti joins; common conjuncts taken out of `OR`; `INTERVAL '90' DAY`
  literals.  Fixed: a correlated subquery in a join's `WHERE` reading
  both sides was pushed into one (`XX000 outer column out of range`), and
  references inside correlated subqueries now follow their rows when the
  optimizer moves conditions; `COPY` into a `column` table lost its rows
  (its statement's writes were never finished), and into a partitioned
  table wrote the parent.

- **2026-10-30 — §M14.20 results columnar end to end (V10, first part):**
  a vectorized query's batches go into `ncp` columnar results as columns
  (`Sink::batch`, `vector::batches`, the server's `columnar::Builder`); a
  million numeric rows into numpy 262 → 92 ms (row table), 241 → 51 ms
  (column table); the Python driver cuts text columns from one decoded
  buffer.

- **2026-10-30 — §M14.20 partitioning (V9, second part):** `ATTACH
  PARTITION`, `DETACH PARTITION`, `DROP PARTITION`; storage policies by
  age (`SET STORAGE POLICY (storage AFTER interval) | NONE`), applied when
  set and by the server's maintenance thread.

- **2026-10-30 — §M14.20 partitioning (V9, first part):** `PARTITION
  BY RANGE | LIST | HASH`, `PARTITION OF … FOR VALUES … | DEFAULT`;
  partitions pruned when the plan is made and when it runs; inserts
  routed, updates moving rows; indexes and columns on every partition;
  `nc_catalog.partitions`; `partition_hash`.
- **2026-10-30 — §M14.20 storage per table and per column (V8):** `row,
  column` (both copies; the column copy of every column or some), `ALTER
  TABLE … SET STORAGE` converting online in parts with small switches;
  deletion markers by row; a `column` table's delta store under its own
  index.
- **2026-10-29 — §M14.20 columnar storage (V7):** `WITH (storage =
  column)`: column segments (bit packing, runs, dictionaries), a delta
  store, deletion markers, merges; scans of only the wanted columns,
  segments skipped by their least and greatest values;
  `nc_catalog.segments`.  A million-row `sum` 22 → 2 ms.
- **2026-10-29 — §M14.20 table storage as a module (V6):** the
  `TableStorage` trait and registry (`Registry::add_storage`), `row`
  behind it; `CREATE TABLE … WITH (storage = name)`,
  `nc_catalog.tables.storage`, `nc_catalog.storages`.
- **2026-10-29 — §M14.20 compression (V5):** leaves store their keys'
  shared prefix once; values of 64 bytes or more are stored LZ-compressed
  when that pays; format version 2 (version 1 read).  A million-row
  table's file 93 → 61 MB.
- **2026-10-29 — §M14.20 parallel execution (V4):** the KV contract's
  `shared`, `split_points` and `parallelism`; aggregates and filtering
  pipelines run on worker threads by morsels, combined in key order;
  `parallel_workers`; exact sums of doubles.  A million-row `sum` 77 → 27
  ms, the 1000-group `GROUP BY` 100 → 37 ms.
- **2026-10-29 — §M14.20 batch kernels (V3):** `nucleus-kernels` —
  comparisons, arithmetic, sums, minima and maxima, selection, string
  equality and `LIKE`, hashing — per CPU level (AVX2, AVX-512, NEON),
  each tested against its scalar reference; text and date / time
  vectors.  A million-row `sum` 90 → 77 ms.
- **2026-10-29 — §M14.20 the vectorized executor (V2):** pipelines of
  scans, filters and projections a batch at a time, vectorized
  aggregates (`Aggregate::grouped`), `batch_size`; the test kit's scripts
  run three ways.  A million-row `sum` 265 → 90 ms, the filtered count and
  the 1000-group `GROUP BY` likewise.
- **2026-10-29 — §M14.20 batch reads (V1):** the KV contract's
  `scan_chunks`; the B+tree, the engine and table scans read through
  reused buffers instead of allocating per entry.  A million-row
  `count(*)` 360 → 200 ms, `sum` 430 → 265 ms.
- **2026-10-27 — §M14.11 shipped:** streaming and columnar results, bulk
  load, large transactions, a memory-bounded executor, faster B+tree
  paths, the benchmark suite in CI.
- **2026-10-27 — §M14.11 benchmarks (L8):** `bench/run.py`, one workload
  on nucleus and PostgreSQL; a CI job against `postgres:18`;
  `docs/benchmarks.md`.
- **2026-10-27 — §M14.11 scans decode only the columns used (L7):**
  `prune` marks each scan's needed columns; the rest are skipped
  undecoded (out-of-line values unfetched).
- **2026-10-27 — §M14.11 faster checksums, a larger cache (L7):**
  CRC-32C by slicing-by-8; buffer frames made when first used; the
  default page cache 128 MiB.
- **2026-10-27 — §M14.11 the B+tree's read and write paths (L7):** pages
  read in place (`node::View`) by `get` and cursors; batches applied in
  one sorted pass; leaves packed fuller on sequential inserts.  A
  2-million-row load: 197 s → 13 s.
- **2026-10-27 — §M14.11 joins past work_mem (L6c):** grace hash joins,
  block nested loops, full joins that no longer collect their output.
- **2026-10-27 — §M14.11 aggregation, DISTINCT and set operations past
  work_mem (L6b):** groups, rows seen and counts kept in memory up to the
  limit; the rest partitioned by key and taken in turn.
- **2026-10-27 — §M14.11 a memory-bounded executor, first part (L6a):**
  `work_mem`; external merge sorts; materialised CTEs, recursion and the
  rows writes collect spill to scratch space (the KV contract's
  `scratch()`); `generate_series` streams; ANALYZE samples tables past
  30 000 rows.
- **2026-10-27 — §M14.11 large transactions (L5b):** writes past
  `txn_memory` spill into the store's side area; the commit stays one
  atomic batch (a status record), the side area is then moved into
  versions while readers merge it; rollbacks, drops and crashes leave
  nothing.
- **2026-10-27 — §M14.11 bulk load in the drivers (L5):** `copy` with
  text or CSV in every driver; `load` of rows, columns, DataFrames and
  Arrow tables as columnar batches in Python, JavaScript and Java.
- **2026-10-27 — §M14.11 bulk load (L5):** `COPY t [(columns)] FROM
  STDIN` in text and CSV, parsed as the data arrives, each row checked as
  an INSERT's; `ncp`'s `I`, `d`, `B`, `e`, `f`; the Rust driver's
  `copy_in` and `copy_rows`; pg-compat's COPY sub-protocol (psql's
  `\copy`, drivers' `copy_in`); `ncsql \copy`.
- **2026-10-27 — §M14.11 columnar results in the drivers (L4):**
  Python (numpy, Arrow, pandas, polars), JavaScript (typed arrays), Java
  (buffers), C and C++ (pointers) read batches in place.
- **2026-10-27 — §M14.11 columnar results (L3):** `ncp` version 7's
  result format 2 sends batches `B`, a buffer per column (fixed widths
  back to back, variable widths as offsets and bytes, a validity bitmap,
  8-byte aligned); the Rust driver's `Client::batches`.
- **2026-10-27 — §M14.11 streaming results and cursors (L1, L2):** a
  query's rows go to the client as the executor produces them; `ncp`
  version 6 fetches them in batches (`Q`'s fetch size, `S`, `F`, `c`);
  a cursor in every driver; pg-compat streams simple queries and Execute
  without a row limit.

- **2026-10-23 — §M14.10 `docs/llm.md` (B4) — §M14.10 shipped:** a
  compact, model-oriented reference of the dialect, its gaps with what to
  use instead, the catalog, hints and the analyzer.
- **2026-10-23 — §M14.10 `nucleus mcp` (B3):** the `mcp` module, a Model
  Context Protocol server over stdio — tables (with comments), their
  descriptions, samples, read-only queries with row and time limits,
  plans, lint, writes when allowed; `nucleus mcp` for a directory or a
  server.
- **2026-10-23 — §M14.10 comments and hints (B1, B2):** `COMMENT ON
  TABLE / COLUMN` (table record version 9; nc_catalog, `\d`, pg-compat's
  descriptions); errors with a hint — the name meant, the names there
  are, the cast — on `ncp` version 5 and pg's `H`, in every driver and
  ncsql.
- **2026-10-23 — §M14.9 the index advisor (A4) — §M14.9 shipped:**
  `nc_catalog.index_advice`, the recorded statements planned again with
  hypothetical indexes; the analyzer in §8.13.
- **2026-10-23 — §M14.9 the linter (A3):** `ANALYZE QUERY <statement>`
  and `ncsql \lint` — full scans under a selective filter, comparisons
  that defeat an index, foreign keys without an index, cartesian
  products, `NOT IN` over a nullable subquery; `ncsql \statements`.
- **2026-10-23 — §M14.9 `EXPLAIN ANALYZE` and statement statistics (A1,
  A2):** every plan node measured (rows, starts, time) beside the
  estimates; `nc_catalog.statements` per role and normalized statement,
  `nc_statements_reset()`; `Kv::elapsed`, the monotonic clock.
- **2026-10-23 — §M14.25 audit (T7) — §M14.25 shipped:** a hash-chained
  audit log in the catalog: logins, DDL and every change of access,
  statements by role or table as the database's settings ask; written with
  what it records; `nc_catalog.audit` and `audit_chain`, which find an
  edit, a gap or a cut end.
- **2026-10-23 — §M14.25 protection (T6):** database settings (`ALTER
  DATABASE … SET`), password length / name / lifetime rules, failed
  logins slowed and locked, connection limits, statement timeouts and
  token budgets (rows, scan, rate), the insecure start refused.
- **2026-10-23 — §M14.25 access rules (T5):** `CREATE / DROP ACCESS
  RULE` (role, address, front end, method, TLS; `ALLOW [READ ONLY] [AS
  ROLE r]` or `REJECT`; first match), `GRANT … WHEN (…)` memberships held
  only under their condition, the connection as read-only settings,
  `nc_catalog.sessions` and `access_rules`, the PROXY protocol from
  trusted proxies; tested over real sockets from several addresses.
- **2026-10-23 — §M14.25 LDAP (T4):** the `ldap` module — passwords of
  roles without their own checked by a directory (bind, or search and
  bind; LDAPS, StartTLS), asked for only over TLS (`PLAIN` on `ncp`, the
  cleartext method on pg-compat); every driver answers PLAIN, over TLS.
- **2026-10-23 — §M14.25 OpenID Connect (T4):** the `oidc` module —
  identity tokens through OAUTHBEARER on `ncp`, their claims as read-only
  settings (`nucleus.claims.*`, `55P02`), a role claim's roles for the
  session; `--oidc-*`, `ncsql --token`; a token option in every driver.
  A bearer login needs an existing role that may log in even while the
  database is unclaimed.
- **2026-10-23 — §M14.25 SCRAM-SHA-256-PLUS on `ncp` (T4):** over TLS the
  server offers `SCRAM-SHA-256-PLUS SCRAM-SHA-256`; every driver binds its
  proof to the session (`tls-server-end-point`), or sends `y` when the
  offer is missing.
- **2026-10-23 — §M14.25 SCRAM-SHA-256-PLUS (T4):** pg-compat binds SCRAM
  to the TLS session (`tls-server-end-point`; `TlsInfo::channel_binding`),
  checked with `psql channel_binding=require` on RSA SHA-256, RSA SHA-384
  and ECDSA SHA-384 certificates.
- **2026-10-23 — §M14.25 client certificates (T4):** `--tls-client-ca`;
  a verified certificate naming the user logs it in without a password,
  on both front ends; client certificates in every driver and `ncsql`.
- **2026-10-23 — §M14.25 TLS (T4):** the `tls` module (rustls): `ncp`
  clients start a handshake before Hello, PostgreSQL clients send
  `SSLRequest`; `--tls-cert` / `--tls-key`, `ncsql --tls | --tls-ca |
  --tls-no-verify`; TLS in all six drivers (C with OpenSSL behind
  `NC_WITH_OPENSSL`); the core gains only `transport` (`Stream`, `Tls`).
  The Rust client tries every address a host name has.
- **2026-10-23 — §M14.25 tokens (T4):** `CREATE TOKEN … [READ ONLY] [ON
  TABLE …] [VALID UNTIL …]`, `DROP TOKEN`; a login name and a secret,
  proved by SCRAM in every driver and `psql`; the session runs as the
  token's role under its ceiling (`access::Ceiling`, kept through `SET
  ROLE`); `nc_catalog.tokens`.
- **2026-10-23 — §M14.25 SCRAM on the wire (T4):** `ncp` version 4 —
  the password is proved by SCRAM-SHA-256 (`A` / `a` messages), never
  sent; the server signs back; unknown users get a stable fake salt.
  Every driver speaks it; older clients still log in with a cleartext
  password.  pg-compat logs in by SCRAM-SHA-256 too (PostgreSQL's SASL;
  checked with `psql`'s `require_auth=scram-sha-256`).
- **2026-10-23 — §M14.25 row-level security (T3):** policies (permissive
  and restrictive, per command and role, `USING` / `WITH CHECK`),
  `ENABLE` / `FORCE ROW LEVEL SECURITY`, a barrier node the optimizer
  respects, `current_setting` and `RESET` in the core;
  `nc_catalog.policies`.
- **2026-10-23 — §M14.25 privileges (T2):** `GRANT` / `REVOKE` on
  tables and columns, schemas, functions, types and the database, `WITH
  GRANT OPTION`, `PUBLIC`, default privileges; checked when a user's
  statement is bound and before DDL; enum owners; `nc_catalog.grants`.
- **2026-10-23 — §M14.25 users and roles (T1):** roles in the catalog
  (`CREATE / ALTER / DROP ROLE`, `CREATE USER`, membership with
  inheritance and admin option, `SET ROLE`), SCRAM-SHA-256 password
  verifiers (`nucleus-crypto`), table owners, logins checked against the
  catalog once a database is claimed (`nucleus init`), `current_user` /
  `session_user`; `nc_catalog.roles`, `role_members`; pg-compat's
  `pg_roles`, `pg_auth_members`, `relowner`.
- **2026-10-22 — §M14.26 shipped.**  Core types: integers by width,
  `real`, `bytea` and large values out of line, `time`, `char(n)`,
  `inet` / `cidr`, enums; `ncp` version 3 in every driver.
- **2026-10-22 — §M14.26 `ncp` version 3:** native tags for the new
  types; every driver speaks it (Rust, C, C++, Python, JavaScript, Java),
  each with the types both ways in its conformance tests; older clients
  get what their version knows.
- **2026-10-22 — §M14.26 enums:** `CREATE TYPE … AS ENUM`, `ADD VALUE
  … BEFORE / AFTER` and `RENAME VALUE` without rewriting a row (sort keys
  with room between them), `DROP TYPE`, `nc_catalog.enums`.
- **2026-10-22 — §M14.26 `inet` / `cidr`:** addresses and networks,
  containment operators as index range scans (`ScalarFunction::
  implied_range`), the network functions; pg-compat's inet and cidr.
- **2026-10-22 — §M14.26 `char(n)`:** blank-padded text with the
  standard's rules; pg-compat's bpchar.
- **2026-10-22 — §M14.26 `time`:** a time of day (input forms, `24:00`,
  arithmetic with dates, intervals and times, `extract`, `make_time`,
  `localtime`); pg-compat's time.
- **2026-10-22 — §M14.26 large values out of line:** values over 2 000
  bytes, of any type, stored in chunks keyed by their row; kept by
  updates that leave them; in the consistency check and the crash test;
  `repeat()`.
- **2026-10-22 — §M14.26 `bytea`:** binary strings (hex and escape
  forms, `encode` / `decode`, `sha256`, `md5`, the byte functions),
  `position(… IN …)` and `substring(… FROM … FOR …)` in the grammar;
  pg-compat's bytea.
- **2026-10-18 — §M14.26 `real`:** a 32-bit float beside `double
  precision`, PostgreSQL's float output and range errors for both, float
  overflow and underflow checked, `round` half to even; `INSERT … VALUES`
  bound against the target columns; pg-compat's float4.
- **2026-10-18 — §M14.26 integers by width:** `smallint`, `integer`,
  `bigint` as types of their own (ranges, overflow per width, promotion,
  `integer` literals, PostgreSQL 16's integer input); row encoding
  version 2; `ncp`'s own value encoder; pg-compat's int2 / int4.

- **2026-10-18 — §M14.19 shipped: the sample extension (T7).**
  `examples/extension` (the `geo` module, `geo-demo`, the guide for
  writing a module), held to the module rules by the boundary check;
  `nucleus_server::Config::registry`; every driver and edition folder with
  its own changelog, licence and version.
- **2026-10-18 — §M14.19 encoding versions and `ALTER COLUMN … TYPE`
  (T6):** values upgraded as read, `ALTER TYPE … UPGRADE` (crash-tested),
  key-changing upgrades before the keys are used, newer versions refused;
  `ALTER TABLE … ALTER COLUMN … TYPE … [USING]`.
- **2026-10-17 — §M14.19 operators and casts (T5b):** PostgreSQL's
  operator lexing; operators outside the grammar's own at one precedence,
  resolved by symbol and types — a type's distance (`<->`), a module's
  (`Registry::add_operator`), or taught (`ALTER TYPE … ADD / DROP
  OPERATOR`); casts taught (`… ADD / DROP CAST TO`);
  `nc_catalog.operators`, `nc_catalog.casts`.
- **2026-10-17 — §M14.19 teaching orderings (T5, orderings):** `ALTER
  TYPE … ADD / ALTER / DROP ORDERING … BY mapping`, `ORDER BY … USING`,
  `COLLATE` as a text ordering, indexes in an ordering (rebuilt when it is
  redefined, guarding its drop), `nc_catalog.orderings`; function
  volatility.
- **2026-10-17 — §M14.19 the law kit (T4):** `nucleus_sql::laws` and
  `nucleus_testkit::laws`; registration checks a type's examples.  It
  caught arrays' key encoding putting a `NULL` element first (comparisons
  put it last): key encoding version 2, and version-1 databases are
  upgraded on their first write.
- **2026-10-17 — §M14.19 `uuid` everywhere (T3):** `ncp` version 2 (tag
  11: registered types by name and binary form; version 1 still served,
  with them as text); all six drivers on version 2 with native uuids
  (Rust `Value::Uuid`, C `nc_uuid`, C++ `Uuid`, Python `uuid.UUID`, JS
  string, Java `UUID`) and a generic form for other registered types;
  pg-compat's `uuid` (oid 2950, text and binary).
- **2026-10-17 — §M14.19 `uuid` (T3, first part):** the type and
  `gen_random_uuid` / `uuidv4`, `uuidv7`, `uuid_extract_version`,
  `uuid_extract_timestamp`; `Rng::fill_unpredictable`,
  `Kv::random_bytes`; `20_uuid.slt`, checked against PostgreSQL 18.
- **2026-10-17 — §M14.19 types as modules (T1, T2):** `ext::Type` with
  its abilities as separate interfaces; the built-in types registered
  through it; registered types (`Value::Ext`, `DataType::Ext`) stored in
  rows, keys and the catalog, compared, grouped and listed
  (`nc_catalog.types`), and refused where an ability is missing; named
  types in the grammar; PostgreSQL's type names and `::regclass` moved
  out of the parser into pg-compat.
- **2026-10-17 — §M14.19 modules built to leave the repository:** the
  layout `crates/` (core), `modules/`, `editions/`; PostgreSQL
  compatibility is `modules/pg-compat` (from `nucleus-sql`'s `pgcatalog`
  and `nucleus-server`'s `pg`), on `nucleus_sql::ext` alone; the test kit
  `nucleus-testkit` (runner and scripts); the CLI is `editions/nucleus`;
  `scripts/check-boundaries.py` and `scripts/detach-test.sh`, and the CI
  job `modules`.
- **2026-10-17 — §M14.19 front ends and authentication registered:**
  `nucleus_server::{FrontEnd, FrontEnds, Authenticator}`; the CLI starts
  the front ends it is given (`--front-end`).
- **2026-10-17 — §M14.19 aggregates and table functions registered:**
  `ext::Aggregate` / `Accumulator`, `ext::TableFunction`; the built-ins
  (`count` … `bool_or`, `generate_series`, `unnest`) register through
  them; `tests/extension.rs`.
- **2026-10-17 — §M14.19 registries, first part:** the extension API
  (`ext`: `Module`, `ScalarFunction`, `CatalogView`, `Registry`); the
  built-in functions and `nc_catalog` register through it; PostgreSQL
  compatibility is the `pg-compat` module, in the PostgreSQL front end's
  sessions only (`nc_catalog` no longer goes through it); its scripts
  in `tests/slt-pg`.
- **2026-10-17 — §M14.19 principle audit, first fixes:** `now()` and
  retry back-off go through the platform (`Kv::wall_clock`,
  `Kv::back_off`, `Clock::sleep`); `Timestamp` is opaque; the SQL layer's
  format record (`00 00`); the SQL consistency check and crash test.

- **2026-10-17 — the data directory lock:** one process at a time per
  database (§4.6); tested on the OS and the simulation, in the KV contract
  and with a running server.
- **2026-10-17 — §M14.8 drivers:** C, C++, Python, JS/TS and Java beside
  the Rust one, each with conformance tests; `examples/` in every language;
  the CI job `drivers`.
- **2026-10-17 — §M14.7 the nucleus protocol (`ncp`):** the server's
  default protocol (port 20035, user / password `nucleus`); the Rust
  driver and `ncsql` use it; PostgreSQL's protocol is optional
  (`--pg-compat`).
- **2026-10-17 — §M14.6 `ncsql`:** the nucleus SQL shell, local or over the
  network, with `nc_catalog` commands; `nucleus-client`; the server's
  `--log-queries`.
- **2026-10-17 — §M14.5 SQL completeness:** EXCEPT / INTERSECT, FULL
  JOIN, CTEs (recursive too), NUMERIC and date/time types, arrays, regular
  expressions, functions in FROM, foreign keys (with validated reads in
  the KV contract), the `nc_catalog` system catalog and the PostgreSQL
  compatibility catalog for `psql`'s `\d`.

- **2026-10-17 — §F1 shipped:** SQL layer (§M7–§M11), server (§M12),
  statistics and costs (§M13), serializable (§M14); `nucleus sql` and
  `nucleus server`.
- **2026-10-17 — §M6.5, nucleus side:** the settings service, packaged for
  d-os.
- **2026-10-17 — §M6 shipped** (d-os run pending): KV contract, `Database`,
  CLI, packaging for every platform and d-os, release workflow, benchmark
  baseline.  Version 0.1.0.
- **2026-10-17 — §M2–§M5 shipped; §M1 revised.**  Pager: the durable state
  is immutable, free list in dedicated pages, no leaks (the first version's
  linked list and reserve are gone).  Buffer pool, copy-on-write B+tree,
  WAL + store with checkpoints and recovery, MVCC with snapshot isolation.
  CI reports test failures as annotations; long tests run on one target.
- **2026-10-17 — §M1 shipped** (CI green on all nine jobs): page format, CRC-32C, A/B
  header, crash-safe free list with reserve, atomic create, poisoning; crash
  sweep; `[profile.test] opt-level = 1` (crash sweep 36 s → 5 s).
- **2026-10-17 — §M0 shipped** (CI green: lint + all eight build targets).  Workspace, platform layer (real POSIX +
  Windows, simulation with faults and crashes), seed harness, conformance and
  simulation tests, CI for every build target.
