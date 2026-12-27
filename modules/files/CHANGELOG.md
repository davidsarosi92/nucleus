# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.3 — 2026-12-21 (preview)

- Zstandard is decompressed by a decoder of the module's own, written
  from RFC 8878: 2.8 times as fast as `ruzstd` on PyIceberg's pages
  (285 → 795 MB/s), reading 32 ZSTD Parquet files on one thread in 71 ms
  instead of 162 (gh #56).  A `.zst` file read as a stream still goes
  through `ruzstd`.

## 0.1.2 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-19 (preview)

- Files by a pattern at any depth (`*`, `?`, `**`), local and on S3;
  Hive-style partitioned files read with their keys as columns, a
  condition on a key leaving files unread; `filename_column`.  Fixed: a
  pattern under an S3 prefix listed the bucket's top (PLAN.md §M24.5 Y1).
- `hf://`: the Hugging Face Hub's files; a CSV's delimiter and header
  guessed; Parquet footers kept while a file is unchanged (Y2).
- The audit log names the places read; `audit_sources`,
  `foreign_secrets` (Y3).
- Delta Lake (`read_delta`, the `delta` wrapper) and Apache Iceberg
  (`read_iceberg`, the `iceberg` wrapper, REST catalogs) tables, at any
  version or snapshot, deletes applied (Y5, Y6).
- `http_json` retries, POST bodies, an answer cache; MCP servers' tools
  as tables (`read_mcp`, the `mcp` wrapper) (Y7).
- A join's many keys tested as a Bloom filter while reading; reads timed
  by source (`nc_catalog.foreign_costs`) (Y9).

## 0.1.0 — 2026-12-17 (preview)

- A Parquet reader of nucleus's own, from the format's specification
  (PLAN.md §M24): the footer's Thrift metadata read with one ranged read
  from any `ByteSource` (a local file, memory, an HTTP or S3 object);
  data pages v1 and v2, dictionary pages, every encoding but ALP; SNAPPY,
  GZIP, LZ4_RAW and Hadoop's LZ4 by decompressors of the crate's own,
  ZSTD by `ruzstd` (BROTLI and LZO refused as unsupported); logical and
  legacy types mapped to SQL types (epochs moved to 2000-01-01); nested
  columns assembled from their levels — lists of primitives as arrays,
  the rest as JSON text; row-group statistics, the page index
  (`read_rows` of only the pages needed) and split-block Bloom filters
  (XXH64) for skipping.
- Files as foreign tables (`connect`): the `csv`, `ndjson`, `json` and
  `parquet` connectors over local files, HTTP(S) (ranged reads, the
  file's ETag held, redirects checked) and S3 (ranges, a prefix listed
  for a pattern); `*` and `?` patterns; `.gz` and `.zst` files; CSV's
  dialect and types by a sample; a JSON document's rows at a `path`;
  every condition filtered at the source (so a `LIMIT` reaches it),
  Parquet's row groups skipped by statistics and Bloom filters.
- `http_json` (`connect::HttpJson`, PLAN.md §M24 X10): a paged HTTP JSON
  API's items as rows — `read_http_json(url, …)` and foreign tables;
  items at a `path`; pages by RFC 8288 `Link` headers, a cursor, offsets
  or page numbers, fetched as rows are asked for (a `LIMIT` stops
  fetching), at most `max_pages`; key columns (`params 'owner, state?'`)
  bound from `=` and `IN` into the URL's path or query, a required one
  missing an error naming it (`42P10`); the secret as a bearer token or
  in `header_name`, never sent to another origin; every page and
  redirect checked against `external_urls`.
- Columns for the vectorized executor (gh #54): `ParquetFile::read_columns`
  decodes a row group's columns of primitives straight into typed
  vectors (plain and dictionary pages, delta-packed integers,
  byte-stream-split values; the rest as values); the `parquet` and `csv`
  connectors give their rows as parts of column batches
  (`Connector::scan_columns`) — a part a row group, a part a file or,
  for a large local CSV file without quotes, a part every 4 MiB — read
  on several threads.  Snappy's copies and the bit-unpacking of levels
  and dictionary indices are faster.

