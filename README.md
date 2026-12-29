# nucleus

**One database for the application and its AI.**  SQL, documents,
vectors, full-text search, streams and live queries in one transactional
engine, written in Rust from scratch, with a core that has no
dependencies.

Website: [nucleusdb.org](https://nucleusdb.org/) (in Hungarian:
[nucleusdb.hu](https://nucleusdb.hu/)).

nucleus is one system with many services rather than a stack of
databases glued together.  A row, its embedding, its text index and the
change feed that follows it all commit in the same transaction and obey
the same roles and row-level security.  It speaks its own protocol, with
drivers for Rust, Python, JavaScript/TypeScript, Java (JDBC too), C, C++,
Go, .NET, Swift and Dart/Flutter, and Hibernate (Spring Boot, JPA) and Django
on top.
PostgreSQL's and MongoDB's wire protocols are optional modules, so `psql`,
pgvector's clients and `mongosh` work too.  The same engine also runs
inside a program, a browser page or a phone app.

## Highlights

- **SQL with a cost-based optimizer**: a PostgreSQL-like dialect with
  joins, CTEs and recursive queries, window functions, upserts and
  `MERGE`, views, schemas, foreign keys, ranges, composite types and
  SQL/PGQ property graphs.  Row or column storage per table, and
  a B+tree or an LSM tree per table.
- **Analytics**: vectorized kernels compiled per CPU (AVX2, AVX-512, NEON)
  running on every core.  Exact statistics, quantiles and sketches give
  the same answer on every run.
- **Vectors**: `vector(n)` and `sparsevec` with pgvector's operators, and
  HNSW indexes that keep their recall under filters and row-level
  security.  Embeddings are made by the database, from an API or by a
  model running inside nucleus.
- **Search**: text analyzers for 13 languages, Lucene's query syntax, and
  BM25 ranking from a text index.  Hybrid search fuses text and vectors
  in one query (`rrf(…)`).
- **Documents**: one binary JSON type with SQL/JSON, collections, and
  MongoDB-style filters from SQL, every driver and `mongosh`.
- **Live data**: streams with exactly-once consumer groups, changefeeds,
  task queues, and live queries (`SUBSCRIBE`) that send only what each
  commit changed.
- **Memory for AI models**: memory stores with `REMEMBER`, `recall()` and
  citations, provable erasure (`FORGET SUBJECT`, backups included), and an
  MCP server (`nucleus mcp`, or remote at the server's `/mcp`).  See [`docs/memory.md`](docs/memory.md).
- **Functions, procedures and triggers** in SQL and PL/pgSQL, as in
  PostgreSQL, and **schedules** that run them at their times.  See
  [`docs/procedures.md`](docs/procedures.md).
- **Several databases in one server**, each closed until its owner lets
  a role in, and read together in one query (`shop.public.orders`).  See
  [`docs/databases.md`](docs/databases.md).
- **Other systems' tables**, queried as one's own: another nucleus,
  PostgreSQL, MySQL, MariaDB, SQL Server, ClickHouse, Trino, whatever has
  an ODBC driver (through a bridge), and Parquet, CSV and JSON files or
  addresses.  PostgreSQL's, MySQL's, MariaDB's and SQL Server's are
  written too, in the local transaction.
- **Time and branches**: reading the whole database as of a past time,
  and copy-on-write branches made in constant time.
- **Operations**: online schema changes, migrations, incremental and
  encrypted backups with point-in-time restore, and encryption at rest
  with KMS or HSM keys.  Upgrades in place, backed up first and node by
  node for replicas and clusters ([`docs/upgrading.md`](docs/upgrading.md)).
  Also Prometheus metrics, SCRAM, OIDC and LDAP logins, and a
  hash-chained audit log.
- **Encrypted links**: TLS 1.3 between servers, or nothing is sent, and
  keys safe from a quantum computer too with every client that has them.
- **Replicas and failover**: read replicas, synchronous or not, that
  follow every branch; automatic failover by election (a witness may
  vote) without losing a confirmed commit; drivers that find the new
  primary on their own; `nucleus cluster status`, health checks and
  alert rules.
- **Everywhere**: a server, an embedded library (Python, JavaScript,
  Rust), WebAssembly in the browser (OPFS), and iOS and Android, each
  able to hold a server's rows offline and sync them back.  Over
  the web it serves `ncp` over WebSocket and HTTP, plus GraphQL, REST and
  gRPC.
- **Modular**: types, operators, protocols and front ends are modules
  that the engine asks before relying on them
  ([`examples/extension`](examples/extension)).

## How fast

Measured on one machine (Apple M2 Pro) against a native PostgreSQL 18
tuned for it, and against pgvector and ParadeDB, with the answers checked
against theirs.  The method and every number are in
[`docs/benchmarks.md`](docs/benchmarks.md).

| | nucleus |
|---|---|
| TPC-H SF 1, geometric mean | **0.29×** PostgreSQL's time (column tables), 0.56× (row tables) |
| ClickBench, 43 queries | **0.14×** PostgreSQL's time (column tables), 0.54× (row tables) |
| Reads by key | even with PostgreSQL |
| Vector search, SIFT-1M (HNSW) | **0.57×** pgvector's time per search at a recall as high (0.93), 1.9× its inserts |
| BM25 ranking, BEIR and MS MARCO | ParadeDB's ranking quality or better, **3–6×** faster |
| Synchronous replication | a commit in **0.31 ms** with one replica on the same machine |

## Quick start

Releases are previews for now (not for production use); from a
checkout, `cargo build --release -p nucleus-cli` gives you
`target/release/nucleus`.  A release:

```sh
curl -fsSL https://download.nucleusdb.org/install.sh | sh   # Linux, macOS
irm https://download.nucleusdb.org/install.ps1 | iex        # Windows
docker run --rm -it ghcr.io/davidsarosi92/nucleus sql :memory:   # a container
```

On Windows the release's `.msi`, on macOS its `.pkg`, on Linux its `.deb`
or `.rpm` installs nucleus for the machine as a service started at boot
(on Windows the address, port, data directory and first password set in
its dialog).  Debian and Ubuntu, Fedora and RHEL can take it from
nucleus's apt and dnf repositories instead, updates coming with the
system's: [davidsarosi92.github.io/nucleus-packages](https://davidsarosi92.github.io/nucleus-packages/).

```sh
nucleus sql :memory: -c "SELECT 'hello, nucleus'"   # a database in memory
nucleus server ./mydb                               # the server, 127.0.0.1:20035 (user and password: nucleus)
ncsql                                               # the SQL shell, connected
nucleus server ./mydb --pg-compat --console         # + PostgreSQL's protocol and a web console
nucleus mcp ./mydb                                  # an MCP server for AI assistants
sudo nucleus service install                        # this machine's service, started at boot
```

In a program, no server needed.  The same code talks to a server when
the connection string names one:

```python
import nucleus                                   # the nucleus-db wheel
db = nucleus.connect("file:app.db")              # or "nucleus://user:pw@host:20035/nucleus"
db.execute("CREATE TABLE notes (id INT PRIMARY KEY, body TEXT, v vector(3))")
```

Nothing to install: the [playground](playground) runs nucleus compiled to
WebAssembly in the page, with a guided tour.

## Learn more

- [DOCS.md](DOCS.md): the design and every feature as built, including
  the server's options, the protocol and the drivers.
- [docs/llm.md](docs/llm.md): the SQL dialect in brief, for people and
  models.
- [examples/](examples): every language, plus
  [agents](examples/agents), [live queries](examples/live) and
  [sync](examples/sync).
- [PLAN.md](PLAN.md): the roadmap and its principles.

**Status:** a preview, not yet meant for production: its formats
and protocol can still change.  The single-node database is
built and tested, its transaction histories checked by Jepsen's Elle; it
builds for Linux, macOS, Windows, WASI, iOS and Android, keeps devices in
sync with a server, and runs as a primary with read replicas and
automatic failover, or as a cluster of Raft-replicated ranges with
distributed transactions and queries.

## Building

```sh
cargo test --workspace
```

It needs Rust and a C compiler (for the TLS library's cryptography).

The toolchain is pinned in `rust-toolchain.toml`.  `crates/` is the
core, `modules/` the optional modules, `editions/` the builds that choose
them, and `drivers/` the language drivers (DOCS.md §1–2).

## Security

Report vulnerabilities privately — see [SECURITY.md](SECURITY.md).

## License

The database is free software under the GNU Affero General Public
License, version 3 only — see [LICENSE](LICENSE) and [COPYRIGHT](COPYRIGHT), which
also says what is under MIT: the drivers, the Rust client, the
examples and the monitoring rules, so that any program — open or closed — can use nucleus.
**The embedded engine may be built into closed programs too**, as long as it is
unmodified (COPYRIGHT's additional permission).  Who
offers a modified nucleus as a network service shares its changes.  A
commercial licence for the database is available from the copyright
holder.  Original author: Dávid Sárosi ([AUTHORS](AUTHORS)); contributing:
[CONTRIBUTING.md](CONTRIBUTING.md), under the [CLA](CLA.md).  The few files that came from
elsewhere, with their licences: [THIRD_PARTY.md](THIRD_PARTY.md); the
systems, papers and libraries whose ideas nucleus builds on:
[ACKNOWLEDGEMENTS.md](ACKNOWLEDGEMENTS.md); how nucleus keeps — and
checks — that its code is its own: [PROVENANCE.md](PROVENANCE.md).
