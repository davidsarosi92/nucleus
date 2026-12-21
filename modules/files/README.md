# nucleus-files

Files under [nucleus](https://github.com/davidsarosi92/nucleus)'s query
layer (PLAN.md §M24, federation): readers of file formats that give a
file's rows as nucleus's values.  The first is Apache Parquet, written
from the format's specification — no Arrow, no Parquet library.

```rust
use std::sync::Arc;
use nucleus_files::{FileSource, parquet::ParquetFile};

let file = ParquetFile::open(Arc::new(FileSource::open("data.parquet")?))?;
for c in file.columns() {
    println!("{} {:?} {}", c.name, c.data_type, if c.nullable { "NULL" } else { "NOT NULL" });
}
for (g, rg) in file.row_groups().iter().enumerate() {
    // Skip a row group by its statistics or Bloom filter, else read it.
    let cols = file.read(g, &[0, 2])?; // column-major: cols[i][row]
    // Or as the vectorized executor's vectors, decoded straight into
    // typed buffers where the column's type has one.
    let vectors = file.read_columns(g, &[0, 2])?;
}
```

- **Bytes by offset** (`ByteSource`): a local file (`FileSource`),
  memory (`MemSource`), or an HTTP / S3 object read by ranged GETs.  The
  footer takes one read of the last 64 KiB (a second only for larger
  metadata), a column chunk one read; with a page index, `read_rows`
  reads only the pages holding the rows asked for.
- **The format**: Thrift compact metadata; data pages v1 and v2;
  dictionary pages; PLAIN, PLAIN_DICTIONARY / RLE_DICTIONARY, RLE and
  bit-packed levels and booleans, DELTA_BINARY_PACKED,
  DELTA_LENGTH_BYTE_ARRAY, DELTA_BYTE_ARRAY, BYTE_STREAM_SPLIT.  Not yet:
  ALP, encrypted files, column chunks in other files.
- **Codecs**: UNCOMPRESSED, SNAPPY, GZIP (several members), LZ4_RAW, the
  deprecated LZ4 (Hadoop's framing, or a bare block) and ZSTD —
  decompressors of this crate's own, from their formats' descriptions
  (a whole `.zst` file read as a stream goes through the `ruzstd`
  crate).  BROTLI and LZO are refused with an "unsupported codec" error.
- **Types**: Parquet's logical types (and the legacy converted types)
  mapped to SQL ones — integers, `real` / `double precision` (FLOAT16
  too), `numeric` (DECIMAL; `text` beyond 38 digits; unsigned 64-bit
  integers), `text` (STRING, ENUM, JSON, UUID in its canonical form),
  `bytea`, `date`, `time`, `timestamp` / `timestamptz` (INT96 too),
  `interval`.  Parquet's 1970 epoch becomes nucleus's 2000-01-01;
  nanoseconds are floored to microseconds.
- **Nesting**: definition and repetition levels assembled into rows
  (Dremel); a list of primitives — 3-level, legacy 2-level, or a bare
  repeated field — is an SQL array; structs, maps and deeper lists are
  `text` holding JSON.
- **Skipping**: row-group statistics (`min_value` / `max_value` by the
  file's column order; the deprecated `min` / `max` only where their
  signed order is the type's; float bounds never count NaN, and say
  whether NaN may be present); the page index (`page_index`,
  `pages_to_read`); split-block Bloom filters (`might_contain`, XXH64 of
  the value's PLAIN encoding).

Tested on Apache's parquet-testing files (every value against what
pyarrow reads; the documented values of the files that document them)
and on files pyarrow wrote for every type, encoding and codec
(`tests/gen_fixtures.py`, `tests/gen_expected.py`).

Licence: AGPL-3.0-only (see `LICENSE` and the repository's `COPYRIGHT`).
The test files in `tests/data/parquet-testing/` are Apache-2.0 (their
`README.md`).
