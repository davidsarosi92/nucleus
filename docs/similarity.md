<!--
SPDX-FileCopyrightText: 2026 Dávid Sárosi
SPDX-License-Identifier: AGPL-3.0-only
-->

# Similarity scan

How much of nucleus's code matches other projects' — the check
[`PROVENANCE.md`](../PROVENANCE.md) promises at each phase's end.  This
is the scan of **2026-12-08**, nucleus at `3aa73ec`, by
`scripts/similarity.py` (`fetch`, `selftest`, `scan`); with it, ScanCode
Toolkit 33.0.0's scan of the whole tree for licences and copyright
notices.

## Result

- **Comments: no match.**  No run of 16 words or more in nucleus's
  comments is in any of the 28 projects' comments — PostgreSQL, SQLite,
  DuckDB, RocksDB, Lucene and the others included, where a translation
  from C, C++, Java or Go would most likely show.
- **Code: 54 matches, none of them taken code.**  Each was
  looked at.  Six share a run of 40 tokens or more as written; they are
  below, each with what it is.  The other 48 share at most 23 tokens
  as written: code shaped alike (tables of constants, runs of `assert!`,
  `match` arms) whose names, values and meaning differ — what the scan
  finds when identifiers are made one, as they must be to find a renamed
  copy.
- **Licences and notices (ScanCode, 1,772 files): nothing unlisted.**
  Another holder's notice or licence was found only in the files
  `THIRD_PARTY.md` lists (Snowball, Unicode, the Gradle wrapper, the
  three marked snippets) and in the documents that name licences
  (`COPYRIGHT`, `LICENSES/`, the `LICENSE` files, README and changelog
  lines saying which licence covers what).

## The six closest matches

| nucleus | other project | as written | what it is |
|---|---|---:|---|
| `modules/mongo-compat/src/bson.rs` 408–421, `string` | turso `core/translate/eqp.rs` 625–638 | 114 tokens | A JSON string's escaping: the same 14 lines.  The rules are RFC 8259's (`"`, `\\`, control characters as `\u00XX`), and this is their plain form in Rust: the same lines are in turso twice and in tokenizers, and nucleus has written them four times (`bson.rs`, `ndjson`, `graphql`'s introspection, `codegen`).  Not distinctive enough to say where any of them came from — so, on the owner's word, all four were replaced after the scan: `bson.rs`, `ndjson` and `graphql` now call the engine's own JSON writer (`nucleus_sql::ext::json_string`, the writer `jsonb`'s text is made by, eight bytes at a time), and `codegen`'s literal, which other languages read and so keeps its own escapes, is written another way; each checked by a test. |
| `crates/sql/src/text/index/store.rs` 758–768 | qdrant `lib/segment/src/index/query_optimization/point_set.rs` 394–404 | 67 | Two sorted lists intersected by walking both: the textbook merge, in its usual Rust form. |
| `modules/aws/src/lib.rs` 56–62 | turso `core/build.rs` 98–105 | 51 | Howard Hinnant's `civil_from_days`, whose published form names its variables `era`, `doe`, `yoe`, `doy`, `mp`: every implementation shares them.  Credited (`ACKNOWLEDGEMENTS.md`; this scan found that only one of its five uses was named there, now all are). |
| `crates/sql/src/text/query.rs` 359–370 | surrealdb `surrealdb/core/src/exec/ir/phys/print.rs` 690–700 | 49 | A hand-written parser's `skip_space` and `peek`: four lines each, the obvious form. |
| the same | surrealdb `surrealdb/core/src/exec/ir/logical/print.rs` 603–613 | 49 | The same. |
| `modules/mongo-compat/src/bson.rs` 471–477 | arrow-rs `parquet/src/record/api.rs` 965–971 | 45 | Hinnant's algorithm again (above). |

## How the scan works

Fingerprints by winnowing — Schleimer, Wilkerson and Aiken, "Winnowing:
local algorithms for document fingerprinting" (SIGMOD 2003), the method
of MOSS: the hashes of every 25 tokens in a row and, of each window of
20, the smallest, so that any match of 44 tokens or more is found
whatever surrounds it.  Two passes:

- **code, Rust against Rust** — identifiers, numbers and strings each
  made one token (a renamed copy matches), comments dropped; a match is
  reported from 80 tokens on (about ten lines), and then measured as
  written (the longest run of identical tokens, names and values kept):
  a copy keeps much of that, code merely shaped alike little;
- **comments, against every language** — words, lowercase; reported
  from 16 words on.  Code itself cannot be compared across languages,
  but a translation keeps its original's comments more often than not.

A hash in more than 8 of the corpus's files is boilerplate and not
counted.  The code nucleus generates for its users, and the third-party
files `THIRD_PARTY.md` lists, are not scanned.

**How much it finds.**  `selftest`: 100 random pieces of 30 lines from
the corpus's Rust, every identifier renamed, comments dropped, the
layout changed — **95 found**; the other 5 are code repeated across many
of the corpus's files (generated tables, test boilerplate), counted as
boilerplate.

**What it cannot find.**  A translation from another language whose
comments were rewritten too; a copy of fewer than about ten lines; code
from a project not in the corpus.  The scan is a check on the rule and
the record in `PROVENANCE.md`, not a substitute for them.

## The corpus

| project | compared | commit | paths |
|---|---|---|---|
| datafusion | rust | `3563d5ea2ae2` | `datafusion` |
| sqlparser-rs | rust | `648830e9f10b` | `src` |
| arrow-rs | rust | `c58884c68fe9` | all |
| polars | rust | `811c4bcf02aa` | `crates` |
| turso | rust | `480814af0ae1` | `core` |
| tantivy | rust | `f2bc2d5037ed` | all |
| paradedb | rust | `47d2007041a1` | all |
| qdrant | rust | `9195906acdca` | `lib` |
| hnswlib-rs | rust | `3669dc6ecee5` | all |
| instant-distance | rust | `13ea89ac1ca0` | all |
| raft-rs | rust | `b7a2521ac2fb` | all |
| openraft | rust | `c9b691149445` | `openraft` |
| sled | rust | `e449d17111f4` | all |
| lsm-tree | rust | `fd142c543c3c` | all |
| agatedb | rust | `49dc9b5d6038` | all |
| surrealdb | rust | `1b73f91bc12f` | `surrealdb`, `src` |
| rust-postgres | rust | `fba8a4ba40e3` | all |
| tokenizers | rust | `6c4acce9e049` | `tokenizers` |
| candle | rust | `27c71477232e` | `candle-core`, `candle-nn`, `candle-transformers` |
| postgres | c | `a2d14299f69a` | `src/backend`, `src/include`, `src/common` |
| sqlite | c | `f95832f6c2d1` | `src` |
| duckdb | c | `86cfb39f8b2f` | `src` |
| rocksdb | c | `d9a20b029407` | `db`, `table`, `util`, `memtable`, `cache`, `options`, `utilities`, `include` |
| pgvector | c | `5ffa949c3f28` | `src` |
| hnswlib | c | `ca426729609b` | `hnswlib` |
| lucene | java | `553f419e79ba` | `lucene/core/src/java`, `lucene/analysis/common/src/java` |
| etcd-raft | go | `ae830f4a15a0` | all |
| cockroach | go | `11147ab57483` | `pkg/kv/kvserver`, `pkg/raft`, `pkg/sql/opt` |

(rust: code and comments; any other: comments only.)

## Every match

| nucleus | other project | matched (tokens, normalised) | as written (tokens) |
|---|---|---:|---:|
| `modules/mongo-compat/src/bson.rs` 408–421 | turso `core/translate/eqp.rs` 625–638 | 102 | 114 |
| `crates/sql/src/text/index/store.rs` 758–768 | qdrant `lib/segment/src/index/query_optimization/point_set.rs` 394–404 | 87 | 67 |
| `modules/aws/src/lib.rs` 56–62 | turso `core/build.rs` 98–105 | 91 | 51 |
| `crates/sql/src/text/query.rs` 359–370 | surrealdb `surrealdb/core/src/exec/ir/phys/print.rs` 690–700 | 81 | 49 |
| `crates/sql/src/text/query.rs` 359–370 | surrealdb `surrealdb/core/src/exec/ir/logical/print.rs` 603–613 | 81 | 49 |
| `modules/mongo-compat/src/bson.rs` 471–477 | arrow-rs `parquet/src/record/api.rs` 965–971 | 102 | 45 |
| `crates/sql/src/decimal.rs` 627–634 | surrealdb `surrealdb/types/src/value/bigdecimal.rs` 1405–1411 | 167 | 23 |
| `crates/sql/src/hnsw/store.rs` 2191–2207 | turso `core/index_method/toy_vector_sparse_ivf.rs` 83–97 | 89 | 20 |
| `modules/pg-compat/src/protocol.rs` 862–872 | surrealdb `surrealdb/pgwire/src/encode.rs` 1089–1100 | 82 | 18 |
| `crates/sql/src/decimal.rs` 108–113 | polars `crates/polars-iceberg/src/iceberg/values.rs` 402–407 | 83 | 17 |
| `modules/graphql/src/introspect.rs` 68–77 | turso `core/translate/eqp.rs` 625–634 | 81 | 16 |
| `crates/sql/src/fasthash.rs` 43–59 | surrealdb `surrealdb/core/src/exec/ir/core/fxhash.rs` 55–71 | 101 | 15 |
| `crates/sql/src/dbsettings.rs` 147–204 | surrealdb `surrealdb/core/src/kvs/tests/layout_oracle_test.rs` 143–200 | 198 | 12 |
| `modules/graphql/src/parse.rs` 403–411 | turso `core/json/jsonb.rs` 4651–4659 | 96 | 11 |
| `modules/graphql/src/parse.rs` 403–410 | polars `crates/polars-database/src/database/backend/adbc/manifest.rs` 611–618 | 84 | 11 |
| `crates/sql/src/expr.rs` 1936–1951 | surrealdb `surrealdb/mywire/tests/like_patterns.rs` 308–325 | 112 | 10 |
| `modules/aws/src/lib.rs` 56–62 | datafusion `datafusion/functions/src/datetime/date_trunc.rs` 1124–1138 | 91 | 9 |
| `modules/aws/src/lib.rs` 56–62 | polars `crates/polars-time/src/chunkedarray/kernels.rs` 163–174 | 91 | 9 |
| `modules/mongo-compat/src/bson.rs` 473–478 | datafusion `datafusion/functions/src/datetime/date_trunc.rs` 1125–1138 | 87 | 9 |
| `modules/mongo-compat/src/bson.rs` 473–478 | polars `crates/polars-time/src/chunkedarray/kernels.rs` 165–174 | 82 | 9 |
| `crates/sql/src/encoding.rs` 886–902 | tokenizers `tokenizers/bitcannon/src/models/deepseek.rs` 13–29 | 116 | 8 |
| `crates/sql/src/encoding.rs` 886–902 | tokenizers `tokenizers/bitcannon/src/models/family_gpt.rs` 14–30 | 116 | 8 |
| `crates/range/src/desc.rs` 217–222 | surrealdb `surrealdb/expr/src/expr/statements/define/sql_types/number_shaped.rs` 313–318 | 81 | 8 |
| `crates/wire/src/lib.rs` 50–90 | rust-postgres `postgres-protocol/src/message/backend.rs` 15–34 | 153 | 7 |
| `crates/wire/src/lib.rs` 98–142 | rust-postgres `postgres-protocol/src/message/backend.rs` 15–33 | 145 | 7 |
| `crates/client/tests/client.rs` 875–896 | qdrant `lib/segment/src/index/field_index/map_index/tests.rs` 263–280 | 115 | 7 |
| `modules/grpc/src/lib.rs` 784–789 | surrealdb `surrealdb/sqon/tests/parse.rs` 144–149 | 101 | 7 |
| `modules/graphql/src/parse.rs` 958–970 | arrow-rs `arrow-cast/src/parse.rs` 3156–3168 | 97 | 7 |
| `modules/graphql/src/compile/mutate.rs` 533–553 | surrealdb `surrealdb/gql/src/parser/test/mod.rs` 507–535 | 123 | 6 |
| `crates/sql/src/sequences.rs` 1360–1366 | surrealdb `surrealdb/types/src/utils/escape.rs` 206–215 | 85 | 6 |
| `crates/sql/src/sequences.rs` 1360–1366 | datafusion `datafusion/pruning/src/pruning_predicate.rs` 6404–6417 | 85 | 6 |
| `crates/sql/src/sequences.rs` 1360–1366 | surrealdb `surrealdb/types/src/value/bigdecimal.rs` 1178–1185 | 85 | 6 |
| `crates/sql/src/sequences.rs` 1360–1366 | surrealdb `surrealdb/expr/src/expr/logical/lower.rs` 1710–1723 | 85 | 6 |
| `crates/sql/src/sequences.rs` 1360–1366 | surrealdb `surrealdb/expr/src/parser/lit.rs` 943–952 | 85 | 6 |
| `crates/raft/src/driver.rs` 324–335 | surrealdb `surrealdb/core/src/exec/vm/morsel/wire.rs` 1631–1644 | 81 | 6 |
| `crates/sql/src/json/path/filter.rs` 660–666 | surrealdb `surrealdb/gql/src/parser/test/mod.rs` 510–531 | 81 | 6 |
| `crates/sql/tests/enums.rs` 54–67 | arrow-rs `arrow-select/src/take.rs` 3162–3169 | 81 | 6 |
| `crates/sql/src/inet.rs` 617–636 | surrealdb `surrealdb/expr/src/expr/kind.rs` 2556–2578 | 113 | 5 |
| `crates/sql/src/expr.rs` 1936–1951 | arrow-rs `arrow-string/src/like.rs` 2432–2443 | 112 | 5 |
| `crates/sql/tests/hints.rs` 41–98 | datafusion `datafusion/functions/src/datetime/date_trunc.rs` 1960–2013 | 109 | 4 |
| `crates/sql/src/encoding.rs` 888–902 | turso `core/json/jsonb.rs` 277–295 | 102 | 4 |
| `crates/sql/src/json/path/datetime.rs` 384–393 | openraft `openraft/src/config/duration.rs` 241–250 | 99 | 4 |
| `crates/sql/tests/hints.rs` 49–98 | surrealdb `surrealdb/core/src/exec/vm/tests_plain.rs` 175–224 | 96 | 4 |
| `crates/sql/tests/hints.rs` 41–88 | surrealdb `surrealdb/catalog/src/packed/tests/fixtures.rs` 302–503 | 91 | 4 |
| `crates/sql/src/budget.rs` 155–162 | sled `src/heap.rs` 132–151 | 90 | 4 |
| `crates/sql/src/budget.rs` 155–162 | sled `src/object_cache.rs` 69–86 | 90 | 4 |
| `modules/rest/tests/rest.rs` 282–297 | tantivy `jitexpr/src/ast/serde.rs` 748–763 | 90 | 4 |
| `crates/sql/src/json/path/tests.rs` 184–204 | datafusion `datafusion/sql/tests/cases/plan_to_sql.rs` 1761–1782 | 88 | 4 |
| `crates/sql/src/lexer.rs` 257–266 | arrow-rs `parquet/src/record/triplet.rs` 422–429 | 87 | 4 |
| `crates/raft/src/driver.rs` 236–262 | surrealdb `surrealdb/ext/src/install/mod.rs` 142–168 | 110 | 3 |
| `crates/raft/src/driver.rs` 236–262 | surrealdb `surrealdb/idx/src/trees/pending.rs` 558–580 | 110 | 3 |
| `crates/sql/src/types.rs` 70–80 | rust-postgres `postgres-types/src/type_gen.rs` 707–717 | 88 | 2 |
| `modules/mongo-compat/src/server.rs` 456–528 | datafusion `datafusion/sqllogictest/src/test_context.rs` 715–876 | 87 | 1 |
| `modules/mongo-compat/src/server.rs` 444–536 | surrealdb `surrealdb/sqlplan/src/catalog/system.rs` 1397–1457 | 117 | 0 |
