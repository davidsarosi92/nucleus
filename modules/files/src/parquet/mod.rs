// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! An Apache Parquet reader, written from the format's specification
//! (<https://github.com/apache/parquet-format>: `README.md`,
//! `Encodings.md`, `Compression.md`, `LogicalTypes.md`, `PageIndex.md`,
//! `BloomFilter.md`, `parquet.thrift`).
//!
//! [`ParquetFile::open`] reads the footer — one read of the file's last
//! 64 KiB, a second only when the metadata is larger — and gives the
//! top-level columns with their SQL types, the row groups with their
//! statistics, and reads a row group's columns as [`Value`]s.
//!
//! Types: BOOLEAN → `boolean`; INT32 → `integer` (INT(8), INT(16) →
//! `smallint`; unsigned 8 → `smallint`, 16 → `integer`, 32 → `bigint`);
//! INT64 → `bigint` (unsigned → `numeric`); FLOAT → `real`; DOUBLE →
//! `double precision`; FLOAT16 → `real`; STRING, ENUM, JSON → `text`;
//! UUID → `text` (its canonical form); other byte arrays → `bytea`;
//! DECIMAL → `numeric` (`text` over 38 digits); DATE → `date`; TIME →
//! `time`; TIMESTAMP → `timestamptz` when adjusted to UTC, else
//! `timestamp` (INT96 → `timestamp`); INTERVAL → `interval`.  A list of
//! primitives → an array of the element's type; structs, maps and deeper
//! nesting → `text` holding JSON.
//!
//! Epochs: Parquet counts from 1970-01-01, nucleus from 2000-01-01
//! (dates in days, timestamps in microseconds); the conversion shifts
//! them.  Nanosecond timestamps and times are floored to microseconds.

pub(crate) mod assemble;
mod bloom;
mod encoding;
mod meta;
mod page;
mod schema;
mod thrift;

use std::ops::Range;
use std::sync::Arc;

use nucleus_sql::ext::Decimal;
use nucleus_sql::ext::{DataType, Mantissas, TimeKind, Value, Vector};

pub use bloom::BloomFilter;

use self::assemble::{Assembler, Shape, Stream};
use self::meta::{ChunkMeta, ColumnOrder, FileMeta, PageLocation, Unit};
use self::page::{ChunkReader, Decoded, LeafData, stat_value};
use self::schema::{
    Conv, Leaf, Physical, Schema, SortOrder, Typed, UNIX_TO_2000_DAYS, UNIX_TO_2000_MICROS,
};
use crate::codec::Codec;
use crate::{ByteSource, Error, Result, corrupt, unsupported};

/// The footer is read with one read of this many bytes from the end.
const FOOTER_READ: u64 = 64 * 1024;
/// Metadata larger than this is refused.
const MAX_METADATA: u64 = 256 * 1024 * 1024;

/// A top-level column.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    /// Its name.
    pub name: String,
    /// Its SQL type.
    pub data_type: DataType,
    /// Whether it may be NULL.
    pub nullable: bool,
    /// Its field id (Iceberg's, as a writer sets it).
    pub field_id: Option<i32>,
}

/// A column's statistics in a row group.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColumnStats {
    /// A lower bound of the non-NULL values (of the non-NaN values for
    /// floating-point columns), when the file has one this reader can
    /// trust for nucleus's order.  Only for columns of primitives.
    pub min: Option<Value>,
    /// An upper bound likewise.
    pub max: Option<Value>,
    /// NULLs in the column chunk, when the file says (for nested columns,
    /// `None`: the file counts its leaves' NULLs, not the rows').
    pub null_count: Option<u64>,
    /// Distinct values, when the file says.
    pub distinct_count: Option<u64>,
    /// For floating-point columns: whether NaNs may be present (the file
    /// does not say there are none).  `min` and `max` never count NaNs.
    pub may_contain_nan: bool,
    /// The compressed bytes of the column's chunks in the row group.
    pub compressed_size: u64,
    /// Whether the chunk has a Bloom filter ([`ParquetFile::might_contain`]).
    pub has_bloom_filter: bool,
    /// Whether the chunk has a page index ([`ParquetFile::page_index`]).
    pub has_page_index: bool,
}

/// A row group.
#[derive(Clone, Debug, PartialEq)]
pub struct RowGroupInfo {
    /// Its rows.
    pub num_rows: u64,
    /// Its columns' statistics, by top-level column.
    pub columns: Vec<ColumnStats>,
}

/// A data page of a column, from the page index (`PageIndex.md`).
#[derive(Clone, Debug, PartialEq)]
pub struct PageStats {
    /// The row group's row the page starts at.
    pub first_row: u64,
    /// The page's rows.
    pub num_rows: u64,
    /// A lower bound of the page's non-NULL (non-NaN) values, when known
    /// and trusted.
    pub min: Option<Value>,
    /// An upper bound likewise.
    pub max: Option<Value>,
    /// The page's NULLs, when known.
    pub null_count: Option<u64>,
    /// Whether every value of the page is NULL.
    pub all_null: bool,
    /// For floating-point columns: whether NaNs may be present.
    pub may_contain_nan: bool,
}

/// A Parquet file opened: its footer read.
pub struct ParquetFile {
    source: Arc<dyn ByteSource>,
    footer: Arc<Footer>,
}

/// A file's footer, read and checked: what [`ParquetFile`] reads by,
/// shared by the opens of a file that has not changed ([`footers`]).
pub struct Footer {
    len: u64,
    meta: FileMeta,
    schema: Schema,
    columns: Vec<Column>,
    shapes: Vec<Shape>,
    row_groups: Vec<RowGroupInfo>,
}

impl std::ops::Deref for ParquetFile {
    type Target = Footer;

    fn deref(&self) -> &Footer {
        &self.footer
    }
}

/// The footers kept: a clock of uses, and by key the last use and the
/// footer.
type Footers = (u64, std::collections::HashMap<String, (u64, Arc<Footer>)>);

/// The most footers kept.
const FOOTERS_KEPT: usize = 256;

/// Footers read, by a file's location and version (§M24.5 Y2): a
/// statement over the same files reads and parses each footer once, not
/// once a statement — the read a round trip for a file over HTTP or S3.
/// The least recently used goes when full.
fn footers() -> &'static std::sync::Mutex<Footers> {
    static F: std::sync::OnceLock<std::sync::Mutex<Footers>> = std::sync::OnceLock::new();
    F.get_or_init(Default::default)
}

impl std::fmt::Debug for ParquetFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParquetFile")
            .field("len", &self.len)
            .field("columns", &self.columns)
            .field("row_groups", &self.row_groups.len())
            .finish()
    }
}

fn invalid(m: impl Into<String>) -> Error {
    Error::Invalid(m.into())
}

/// A length to read, as this platform's size.
fn mem(n: u64) -> Result<usize> {
    usize::try_from(n).map_err(|_| unsupported(format!("a read of {n} bytes on this platform")))
}

fn to_u64(v: i64, what: &str) -> Result<u64> {
    u64::try_from(v).map_err(|_| corrupt(format!("negative {what}")))
}

/// What a Bloom filter is asked about a value.
enum Probe {
    /// The value's PLAIN bytes.
    Bytes(Vec<u8>),
    /// The value cannot be in the column (out of its type's range).
    Absent,
    /// The filter cannot be asked.
    Unknown,
}

impl ParquetFile {
    /// Opens a Parquet file: reads and checks its footer.
    pub fn open(source: Arc<dyn ByteSource>) -> Result<ParquetFile> {
        let footer = Arc::new(Footer::parse(&*source)?);
        Ok(ParquetFile { source, footer })
    }

    /// Opens the Parquet file at `location`: its footer kept from an
    /// earlier open while the source's version ([`ByteSource::version`])
    /// is the same, else read (and kept).  A source without a version is
    /// read each time.
    pub fn open_at(source: Arc<dyn ByteSource>, location: &str) -> Result<ParquetFile> {
        let Some(version) = source.version() else {
            return ParquetFile::open(source);
        };
        let key = format!("{location}\0{version}");
        let lock = || footers().lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut g = lock();
            g.0 += 1;
            let tick = g.0;
            if let Some((used, f)) = g.1.get_mut(&key) {
                *used = tick;
                let footer = f.clone();
                return Ok(ParquetFile { source, footer });
            }
        }
        let footer = Arc::new(Footer::parse(&*source)?);
        let mut g = lock();
        if g.1.len() >= FOOTERS_KEPT {
            // The file's older versions, then the least recently used.
            let stale: Vec<String> =
                g.1.keys()
                    .filter(|k| k.split('\0').next() == Some(location))
                    .cloned()
                    .collect();
            for k in stale {
                g.1.remove(&k);
            }
            if g.1.len() >= FOOTERS_KEPT
                && let Some(oldest) =
                    g.1.iter()
                        .min_by_key(|(_, (u, _))| *u)
                        .map(|(k, _)| k.clone())
            {
                g.1.remove(&oldest);
            }
        }
        let tick = g.0;
        g.1.insert(key, (tick, footer.clone()));
        Ok(ParquetFile { source, footer })
    }
}

impl Footer {
    fn parse(source: &dyn ByteSource) -> Result<Footer> {
        let len = source.len()?;
        if len < 12 {
            return Err(corrupt("too short for a Parquet file"));
        }
        let suffix_len = len.min(FOOTER_READ);
        let suffix = source.read_at(len - suffix_len, suffix_len as usize)?;
        let n = suffix.len();
        match &suffix[n - 4..] {
            b"PAR1" => {}
            b"PARE" => return Err(unsupported("encrypted Parquet files")),
            _ => return Err(corrupt("no Parquet magic at the end of the file")),
        }
        if suffix_len == len && &suffix[..4] != b"PAR1" {
            return Err(corrupt("no Parquet magic at the start of the file"));
        }
        let meta_len = u64::from(u32::from_le_bytes(
            suffix[n - 8..n - 4].try_into().expect("4 bytes"),
        ));
        if meta_len + 12 > len {
            return Err(corrupt("metadata longer than the file"));
        }
        if meta_len > MAX_METADATA {
            return Err(unsupported(format!("{meta_len} bytes of metadata")));
        }
        let meta = if meta_len + 8 <= suffix_len {
            let end = n - 8;
            meta::file_meta(&suffix[end - meta_len as usize..end])?
        } else {
            meta::file_meta(&source.read_at(len - 8 - meta_len, meta_len as usize)?)?
        };
        if meta.encrypted {
            return Err(unsupported("encrypted Parquet files"));
        }
        let schema = Schema::new(&meta.schema)?;
        for (i, g) in meta.row_groups.iter().enumerate() {
            if g.columns.len() != schema.leaves.len() {
                return Err(corrupt(format!(
                    "row group {i} has {} column chunks for {} columns",
                    g.columns.len(),
                    schema.leaves.len()
                )));
            }
        }
        let mut columns = Vec::new();
        let mut shapes = Vec::new();
        for &t in &schema.top {
            let (shape, data_type) = assemble::shape(&schema, t);
            let n = &schema.nodes[t];
            columns.push(Column {
                name: n.name.clone(),
                data_type,
                nullable: n.repetition == schema::Repetition::Optional,
                field_id: n.field_id,
            });
            shapes.push(shape);
        }
        let mut f = Footer {
            len,
            meta,
            schema,
            columns,
            shapes,
            row_groups: Vec::new(),
        };
        f.row_groups = (0..f.meta.row_groups.len())
            .map(|g| f.row_group_info(g))
            .collect::<Result<_>>()?;
        Ok(f)
    }

    fn row_group_info(&self, rg: usize) -> Result<RowGroupInfo> {
        let g = &self.meta.row_groups[rg];
        let mut columns = Vec::with_capacity(self.columns.len());
        for c in 0..self.columns.len() {
            let node = &self.schema.nodes[self.schema.top[c]];
            let mut st = ColumnStats::default();
            for l in node.first_leaf..node.end_leaf {
                let ch = &g.columns[l];
                if let Some(m) = &ch.meta {
                    st.compressed_size += u64::try_from(m.total_compressed_size).unwrap_or(0);
                    st.has_bloom_filter |= m.bloom_filter_offset.is_some();
                }
                st.has_page_index |= ch.offset_index_offset.is_some();
            }
            if let Some(l) = self.scalar_leaf(c) {
                let leaf = &self.schema.leaves[l];
                if let Some(s) = g.columns[l]
                    .meta
                    .as_ref()
                    .and_then(|m| m.statistics.as_ref())
                {
                    st.null_count = s.null_count.and_then(|v| u64::try_from(v).ok());
                    st.distinct_count = s.distinct_count.and_then(|v| u64::try_from(v).ok());
                    let (min, max) = self.bounds(
                        l,
                        s.min_value.as_deref(),
                        s.max_value.as_deref(),
                        s.min.as_deref(),
                        s.max.as_deref(),
                    );
                    st.min = min;
                    st.max = max;
                    st.may_contain_nan = is_float(leaf) && s.nan_count != Some(0);
                } else {
                    st.may_contain_nan = is_float(leaf);
                }
            }
            columns.push(st);
        }
        Ok(RowGroupInfo {
            num_rows: to_u64(g.num_rows, "row count")?,
            columns,
        })
    }

    /// The top-level columns.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// The rows in all, as the footer says.
    pub fn num_rows(&self) -> u64 {
        u64::try_from(self.meta.num_rows).unwrap_or(0)
    }

    /// The row groups.
    pub fn row_groups(&self) -> &[RowGroupInfo] {
        &self.row_groups
    }

    /// The writer, as the file names it.
    pub fn created_by(&self) -> Option<&str> {
        self.meta.created_by.as_deref()
    }

    /// The file's key-value metadata.
    pub fn key_value_metadata(&self) -> &[(String, Option<String>)] {
        &self.meta.key_value
    }

    fn chunk(&self, rg: usize, leaf: usize) -> &ChunkMeta {
        &self.meta.row_groups[rg].columns[leaf]
    }

    fn check(&self, rg: usize, column: usize) -> Result<()> {
        if rg >= self.meta.row_groups.len() {
            return Err(invalid(format!(
                "no row group {rg} (the file has {})",
                self.meta.row_groups.len()
            )));
        }
        if column >= self.columns.len() {
            return Err(invalid(format!(
                "no column {column} (the file has {})",
                self.columns.len()
            )));
        }
        Ok(())
    }

    /// The leaf of a column of primitives (scalar, not repeated).
    fn scalar_leaf(&self, column: usize) -> Option<usize> {
        if self.shapes[column] != Shape::Scalar {
            return None;
        }
        self.schema.nodes[self.schema.top[column]].leaf
    }

    /// The sort order `min_value` / `max_value` (and the page index)
    /// follow for a leaf, if it is one nucleus's order agrees with.
    fn ordered_bounds(&self, l: usize) -> bool {
        let leaf = &self.schema.leaves[l];
        let Some(orders) = &self.meta.column_orders else {
            // Without column orders, min_value and max_value mean nothing.
            return false;
        };
        match (orders.get(l), leaf.order) {
            (Some(ColumnOrder::TypeDefined), SortOrder::Signed | SortOrder::Unsigned) => {
                leaf.physical != Physical::Int96
            }
            (Some(ColumnOrder::Ieee754Total), _) => is_float(leaf),
            (Some(ColumnOrder::Int96Timestamp), _) => {
                leaf.physical == Physical::Int96 && leaf.conv == Conv::Int96
            }
            _ => false,
        }
    }

    /// Trusted bounds from a chunk's or page's statistics.
    fn bounds(
        &self,
        l: usize,
        min_value: Option<&[u8]>,
        max_value: Option<&[u8]>,
        legacy_min: Option<&[u8]>,
        legacy_max: Option<&[u8]>,
    ) -> (Option<Value>, Option<Value>) {
        let leaf = &self.schema.leaves[l];
        if matches!(leaf.conv, Conv::Decimal { precision, .. } if precision > 38) {
            // Read as text, whose order is not the numbers'.
            return (None, None);
        }
        let (min, max) = if (min_value.is_some() || max_value.is_some()) && self.ordered_bounds(l) {
            (min_value, max_value)
        } else if leaf.order == SortOrder::Signed
            && !matches!(
                leaf.physical,
                Physical::ByteArray | Physical::FixedLenByteArray(_) | Physical::Int96
            )
        {
            // The deprecated fields: signed order always, so usable only
            // where that is the type's order (and not for byte arrays,
            // whose signed byte order is not their value order).
            (legacy_min, legacy_max)
        } else {
            (None, None)
        };
        let conv = |b: Option<&[u8]>| -> Option<Value> {
            let v = stat_value(b?, leaf)?;
            match v {
                Value::Real(f) if f.is_nan() => None,
                Value::Float(f) if f.is_nan() => None,
                v => Some(v),
            }
        };
        (conv(min), conv(max))
    }
}

impl ParquetFile {
    /// The bytes of a column chunk's pages (`range`: only these, with
    /// the dictionary before them).
    fn read_chunk(
        &self,
        rg: usize,
        l: usize,
        pages: Option<(&[PageLocation], u64)>,
    ) -> Result<LeafData> {
        self.read_chunk_as(rg, l, pages, false)
    }

    /// [`read_chunk`](Self::read_chunk), its values into a column when
    /// `typed` and the leaf's type has one ([`LeafData::typed`]).
    fn read_chunk_as(
        &self,
        rg: usize,
        l: usize,
        pages: Option<(&[PageLocation], u64)>,
        typed: bool,
    ) -> Result<LeafData> {
        let leaf = &self.schema.leaves[l];
        let ch = self.chunk(rg, l);
        if ch.encrypted {
            return Err(unsupported("encrypted columns"));
        }
        if ch.file_path.is_some() {
            return Err(unsupported("column chunks in other files"));
        }
        let m = ch
            .meta
            .as_ref()
            .ok_or_else(|| corrupt("column chunk without metadata"))?;
        let codec = Codec::from_parquet(m.codec)?;
        if matches!(codec, Codec::Lzo | Codec::Brotli) {
            return Err(unsupported(format!(
                "compression codec {} (UNCOMPRESSED, SNAPPY, GZIP, LZ4, LZ4_RAW and ZSTD are)",
                codec.name()
            )));
        }
        let data_off = to_u64(m.data_page_offset, "page offset")?;
        let start = match m.dictionary_page_offset {
            // Some writers write 0 for "none".
            Some(d) if d > 0 && (d as u64) < data_off => d as u64,
            _ => data_off,
        };
        let size = to_u64(m.total_compressed_size, "chunk size")?;
        let end = start
            .checked_add(size)
            .ok_or_else(|| corrupt("chunk past the end of the file"))?;
        if end > self.len {
            return Err(corrupt("column chunk past the end of the file"));
        }
        let mut r = if typed {
            ChunkReader::typed(leaf, codec)
        } else {
            ChunkReader::new(leaf, codec)
        };
        match pages {
            None => {
                let buf = self.source.read_at(start, mem(size)?)?;
                let limit = usize::try_from(m.num_values).ok();
                r.pages(&buf, limit)?;
            }
            Some((pages, first_data)) => {
                let first = to_u64(pages[0].offset, "page offset")?;
                if first_data > start {
                    // The dictionary page before the first data page.
                    let dict_end = first_data.min(end);
                    let buf = self.source.read_at(start, mem(dict_end - start)?)?;
                    r.pages(&buf, None)?;
                }
                let last = pages[pages.len() - 1];
                let from = first;
                let to = to_u64(last.offset, "page offset")?
                    + to_u64(i64::from(last.compressed_size), "page size")?;
                if to > end || from >= to {
                    return Err(corrupt("page index points outside its column chunk"));
                }
                let buf = self.source.read_at(from, mem(to - from)?)?;
                r.pages(&buf, None)?;
            }
        }
        Ok(r.data)
    }

    fn offset_index(&self, rg: usize, l: usize) -> Result<Option<Vec<PageLocation>>> {
        let ch = self.chunk(rg, l);
        let (Some(off), Some(len)) = (ch.offset_index_offset, ch.offset_index_length) else {
            return Ok(None);
        };
        let (off, len) = (
            to_u64(off, "index offset")?,
            to_u64(i64::from(len), "index length")?,
        );
        if off.checked_add(len).is_none_or(|e| e > self.len) {
            return Err(corrupt("offset index past the end of the file"));
        }
        let pages = meta::offset_index(&self.source.read_at(off, len as usize)?)?;
        if pages.is_empty()
            || pages
                .windows(2)
                .any(|w| w[1].first_row < w[0].first_row || w[1].offset <= w[0].offset)
        {
            return Err(corrupt("offset index out of order"));
        }
        Ok(Some(pages))
    }

    /// The values of `columns` (top-level column indices) in row group
    /// `rg`, column by column.
    pub fn read(&self, rg: usize, columns: &[usize]) -> Result<Vec<Vec<Value>>> {
        let rows = self.row_groups.get(rg).map_or(0, |g| g.num_rows);
        self.read_rows(rg, columns, 0..rows)
    }

    /// `columns` (top-level column indices) of row group `rg` as the
    /// vectorized executor's vectors: a column of primitives of a type it
    /// has vectors for decoded straight into one (no [`Value`] a cell),
    /// any other as values.
    pub fn read_columns(&self, rg: usize, columns: &[usize]) -> Result<Vec<Vector>> {
        for &c in columns {
            self.check(rg, c)?;
        }
        let rows =
            usize::try_from(self.row_groups[rg].num_rows).map_err(|_| invalid("too many rows"))?;
        let mut out = Vec::with_capacity(columns.len());
        for &c in columns {
            let typed = self.scalar_leaf(c).filter(|&l| {
                let leaf = &self.schema.leaves[l];
                leaf.conv.typed(leaf.physical) != Typed::Values
            });
            match typed {
                Some(l) => {
                    let data = self.read_chunk_as(rg, l, None, true)?;
                    out.push(column_vector(&self.schema.leaves[l], data, rows)?);
                }
                None => {
                    let values = self.read(rg, &[c])?.pop().unwrap_or_default();
                    out.push(Vector::typed(values));
                }
            }
        }
        Ok(out)
    }

    /// The values of `columns` in rows `rows` of row group `rg`.  With a
    /// page index, only the pages holding those rows are read.
    pub fn read_rows(
        &self,
        rg: usize,
        columns: &[usize],
        rows: Range<u64>,
    ) -> Result<Vec<Vec<Value>>> {
        for &c in columns {
            self.check(rg, c)?;
        }
        let total = self.row_groups[rg].num_rows;
        if rows.start > rows.end || rows.end > total {
            return Err(invalid(format!("rows {rows:?} of a row group of {total}")));
        }
        if rows.start == rows.end {
            return Ok(vec![Vec::new(); columns.len()]);
        }
        let whole = rows.start == 0 && rows.end == total;
        let mut out = Vec::with_capacity(columns.len());
        for &c in columns {
            let node = self.schema.top[c];
            let n = &self.schema.nodes[node];
            let mut datas = Vec::new();
            let mut firsts = Vec::new();
            for l in n.first_leaf..n.end_leaf {
                let (data, first) = match (whole, self.offset_index(rg, l)?) {
                    (false, Some(pages)) => {
                        // The pages overlapping the rows.
                        let ends: Vec<u64> = pages
                            .iter()
                            .skip(1)
                            .map(|p| p.first_row as u64)
                            .chain(std::iter::once(total))
                            .collect();
                        let sel: Vec<PageLocation> = pages
                            .iter()
                            .zip(&ends)
                            .filter(|(p, e)| (p.first_row as u64) < rows.end && **e > rows.start)
                            .map(|(p, _)| *p)
                            .collect();
                        match sel.first() {
                            Some(p) => {
                                let first = p.first_row as u64;
                                let first_data = to_u64(pages[0].offset, "page offset")?;
                                (self.read_chunk(rg, l, Some((&sel, first_data)))?, first)
                            }
                            None => (LeafData::default(), rows.start),
                        }
                    }
                    _ => (self.read_chunk(rg, l, None)?, 0),
                };
                datas.push(data);
                firsts.push(first);
            }
            let want =
                usize::try_from(rows.end - rows.start).map_err(|_| invalid("too many rows"))?;
            out.push(self.assemble(c, &datas, &firsts, rows.start, want)?);
        }
        Ok(out)
    }

    fn assemble(
        &self,
        c: usize,
        datas: &[LeafData],
        firsts: &[u64],
        start: u64,
        rows: usize,
    ) -> Result<Vec<Value>> {
        let node = self.schema.top[c];
        let n = &self.schema.nodes[node];
        let shape = self.shapes[c];
        // A primitive at the top: its values straight from the levels.
        if let (Shape::Scalar, Some(l)) = (shape, n.leaf) {
            let d = &datas[0];
            let leaf = &self.schema.leaves[l];
            let skip = usize::try_from(start - firsts[0]).map_err(|_| invalid("too many rows"))?;
            if d.len < skip + rows {
                return Err(corrupt(
                    "a column has fewer values than its row group's rows",
                ));
            }
            if d.defs.is_empty() {
                return Ok(d.values[skip..skip + rows].to_vec());
            }
            let mut vi = d.defs[..skip]
                .iter()
                .filter(|&&x| x == leaf.max_def)
                .count();
            let mut out = Vec::with_capacity(rows);
            for &def in &d.defs[skip..skip + rows] {
                if def == leaf.max_def {
                    out.push(
                        d.values
                            .get(vi)
                            .cloned()
                            .ok_or_else(|| corrupt("fewer values than levels"))?,
                    );
                    vi += 1;
                } else {
                    out.push(Value::Null);
                }
            }
            return Ok(out);
        }
        let mut streams = Vec::with_capacity(datas.len());
        for (i, d) in datas.iter().enumerate() {
            let mut s = Stream::new(d, self.schema.leaves[n.first_leaf + i].max_def);
            s.skip_rows(usize::try_from(start - firsts[i]).map_err(|_| invalid("too many rows"))?)?;
            streams.push(s);
        }
        let mut a = Assembler::new(&self.schema, n.first_leaf, streams);
        let mut out = Vec::with_capacity(rows);
        for _ in 0..rows {
            let t = a.field(node)?;
            out.push(assemble::to_value(&self.schema, node, shape, t)?);
        }
        Ok(out)
    }

    /// The page index of a column of primitives in a row group: its data
    /// pages' rows and bounds.  `None` without an offset index (or for a
    /// nested column).
    pub fn page_index(&self, rg: usize, column: usize) -> Result<Option<Vec<PageStats>>> {
        self.check(rg, column)?;
        let Some(l) = self.scalar_leaf(column) else {
            return Ok(None);
        };
        let Some(pages) = self.offset_index(rg, l)? else {
            return Ok(None);
        };
        let total = self.row_groups[rg].num_rows;
        let ch = self.chunk(rg, l);
        let ci = match (ch.column_index_offset, ch.column_index_length) {
            (Some(off), Some(len)) => {
                let (off, len) = (
                    to_u64(off, "index offset")?,
                    to_u64(i64::from(len), "index length")?,
                );
                if off.checked_add(len).is_none_or(|e| e > self.len) {
                    return Err(corrupt("column index past the end of the file"));
                }
                let ci = meta::column_index(&self.source.read_at(off, len as usize)?)?;
                (ci.null_pages.len() == pages.len()).then_some(ci)
            }
            _ => None,
        };
        let leaf = &self.schema.leaves[l];
        let mut out = Vec::with_capacity(pages.len());
        for (i, p) in pages.iter().enumerate() {
            let first = to_u64(p.first_row, "row index")?;
            let next = pages
                .get(i + 1)
                .map_or(Ok(total), |q| to_u64(q.first_row, "row index"))?;
            let mut s = PageStats {
                first_row: first,
                num_rows: next.saturating_sub(first),
                min: None,
                max: None,
                null_count: None,
                all_null: false,
                may_contain_nan: is_float(leaf),
            };
            if let Some(ci) = &ci {
                s.all_null = ci.null_pages[i];
                s.null_count = ci
                    .null_counts
                    .as_ref()
                    .and_then(|c| c.get(i))
                    .and_then(|&v| u64::try_from(v).ok());
                if !s.all_null && self.ordered_bounds(l) {
                    let (min, max) = self.bounds(
                        l,
                        ci.min_values.get(i).map(Vec::as_slice),
                        ci.max_values.get(i).map(Vec::as_slice),
                        None,
                        None,
                    );
                    s.min = min;
                    s.max = max;
                }
                if let Some(n) = ci.nan_counts.as_ref().and_then(|c| c.get(i)) {
                    s.may_contain_nan = is_float(leaf) && *n != 0;
                }
            }
            out.push(s);
        }
        Ok(Some(out))
    }

    /// The row ranges of a row group whose pages may hold values for
    /// which `keep(min, max)` holds (pages whose values are all NULL
    /// skipped; pages without bounds kept), merged; the whole row group
    /// without a page index.
    pub fn pages_to_read(
        &self,
        rg: usize,
        column: usize,
        keep: impl Fn(&PageStats) -> bool,
    ) -> Result<Vec<Range<u64>>> {
        let total = self.row_groups.get(rg).map_or(0, |g| g.num_rows);
        let Some(pages) = self.page_index(rg, column)? else {
            return Ok(std::iter::once(0..total).collect());
        };
        let mut out: Vec<Range<u64>> = Vec::new();
        for p in pages.iter().filter(|p| keep(p)) {
            let r = p.first_row..p.first_row + p.num_rows;
            match out.last_mut() {
                Some(last) if last.end == r.start => last.end = r.end,
                _ => out.push(r),
            }
        }
        Ok(out)
    }

    /// Whether `value` may be in a column of primitives in a row group,
    /// by the chunk's split-block Bloom filter: `Some(false)` when it is
    /// certainly not, `Some(true)` when it may be, `None` when the chunk
    /// has no filter or the value cannot be asked about.
    pub fn might_contain(&self, rg: usize, column: usize, value: &Value) -> Result<Option<bool>> {
        self.check(rg, column)?;
        let Some(l) = self.scalar_leaf(column) else {
            return Ok(None);
        };
        let Some(m) = self.chunk(rg, l).meta.as_ref() else {
            return Ok(None);
        };
        let Some(off) = m.bloom_filter_offset else {
            return Ok(None);
        };
        let bytes = match probe(&self.schema.leaves[l], value) {
            Probe::Bytes(b) => b,
            Probe::Absent => return Ok(Some(false)),
            Probe::Unknown => return Ok(None),
        };
        let Some(filter) = self.bloom_filter(off, m.bloom_filter_length)? else {
            return Ok(None);
        };
        Ok(Some(filter.check(&bytes)))
    }

    fn bloom_filter(&self, off: i64, len: Option<i32>) -> Result<Option<BloomFilter>> {
        let off = to_u64(off, "Bloom filter offset")?;
        if off >= self.len {
            return Err(corrupt("Bloom filter past the end of the file"));
        }
        let first = match len {
            Some(n) if n > 0 => u64::try_from(n).unwrap_or(0),
            _ => 256,
        }
        .min(self.len - off);
        let buf = self.source.read_at(off, first as usize)?;
        let (n, supported, hl) = meta::bloom_header(&buf)?;
        if !supported {
            return Ok(None);
        }
        let n = usize::try_from(n).map_err(|_| corrupt("negative Bloom filter size"))?;
        if (off + hl as u64)
            .checked_add(n as u64)
            .is_none_or(|e| e > self.len)
            || n > 128 << 20
        {
            return Err(corrupt("Bloom filter past the end of the file"));
        }
        let bits = if hl + n <= buf.len() {
            buf[hl..hl + n].to_vec()
        } else {
            self.source.read_at(off + hl as u64, n)?
        };
        Ok(BloomFilter::new(&bits))
    }
}

/// A column of primitives' first `rows` levels and their values read
/// typed, as a vector: `NULL`s where a level is under the maximum.
fn column_vector(leaf: &Leaf, d: LeafData, rows: usize) -> Result<Vector> {
    let typed = d
        .typed
        .ok_or_else(|| corrupt("a typed column read as values"))?;
    if d.len < rows {
        return Err(corrupt(
            "a column has fewer values than its row group's rows",
        ));
    }
    // Which rows hold a value (`None`: all).
    let present: Option<Vec<bool>> = if d.defs.is_empty() {
        None
    } else {
        Some(d.defs[..rows].iter().map(|&x| x == leaf.max_def).collect())
    };
    let values = present
        .as_ref()
        .map_or(rows, |p| p.iter().filter(|&&x| x).count());
    if typed.len() < values {
        return Err(corrupt("fewer values than levels"));
    }
    let nulls: Option<Vec<bool>> = present
        .as_ref()
        .filter(|p| p.contains(&false))
        .map(|p| p.iter().map(|x| !x).collect());
    fn spread<T: Copy>(mut v: Vec<T>, present: &Option<Vec<bool>>, rows: usize, zero: T) -> Vec<T> {
        match present {
            None => {
                v.truncate(rows);
                v
            }
            Some(p) if !p.contains(&false) => {
                v.truncate(rows);
                v
            }
            Some(p) => {
                let mut out = Vec::with_capacity(rows);
                let mut k = 0;
                for &here in p {
                    if here {
                        out.push(v[k]);
                        k += 1;
                    } else {
                        out.push(zero);
                    }
                }
                out
            }
        }
    }
    Ok(match typed {
        Decoded::Bool(v) => Vector::Bool(spread(v, &present, rows, false), nulls),
        Decoded::Float(v) => Vector::Float(spread(v, &present, rows, 0.0), nulls),
        Decoded::Int(v) => {
            let v = spread(v, &present, rows, 0);
            match leaf.conv.typed(leaf.physical) {
                Typed::Time => {
                    let kind = match leaf.conv.data_type() {
                        DataType::Date => TimeKind::Date,
                        DataType::Time => TimeKind::Time,
                        DataType::TimestampTz => TimeKind::TimestampTz,
                        _ => TimeKind::Timestamp,
                    };
                    Vector::Time(kind, v, nulls)
                }
                Typed::Dec => Vector::Dec(leaf.conv.scale(), Mantissas::Narrow(v), nulls),
                _ => Vector::Int(v, nulls),
            }
        }
        Decoded::Text(mut o, b) => {
            let offsets = match &present {
                Some(p) if p.contains(&false) => {
                    // A NULL's text is empty: the offset before it again.
                    let mut out = Vec::with_capacity(rows + 1);
                    out.push(0);
                    let mut k = 0;
                    for &here in p {
                        if here {
                            k += 1;
                        }
                        out.push(o[k]);
                    }
                    out
                }
                _ => {
                    o.truncate(rows + 1);
                    o
                }
            };
            Vector::Text(offsets, b, nulls)
        }
    })
}

fn is_float(leaf: &Leaf) -> bool {
    matches!(leaf.conv, Conv::Real | Conv::Float | Conv::Float16)
}

/// The PLAIN bytes a Bloom filter hashed for `v` in `leaf`'s column.
fn probe(leaf: &Leaf, v: &Value) -> Probe {
    use Probe::*;
    let int = |i: i64, bits: u8, signed: bool| -> Probe {
        let (lo, hi) = match (bits, signed) {
            (64, true) => (i64::MIN, i64::MAX),
            (b, true) => (-(1i64 << (b - 1)), (1i64 << (b - 1)) - 1),
            (64, false) => (0, i64::MAX),
            (b, false) => (0, (1i64 << b) - 1),
        };
        if i < lo || i > hi {
            return Absent;
        }
        match leaf.physical {
            Physical::Int32 => Bytes((i as i32).to_le_bytes().to_vec()),
            Physical::Int64 => Bytes(i.to_le_bytes().to_vec()),
            _ => Unknown,
        }
    };
    match (leaf.conv, v) {
        (Conv::Int(b), Value::Int(i)) => int(*i, b, true),
        (Conv::UInt(b), Value::Int(i)) => int(*i, b, false),
        (Conv::UInt(64), Value::Numeric(d)) => match d.to_i64() {
            Ok(i) => int(i, 64, false),
            Err(_) => match u64::try_from(d.trim().mantissa()) {
                Ok(u) if d.trim().scale() == 0 => Bytes(u.to_le_bytes().to_vec()),
                _ => Unknown,
            },
        },
        (Conv::Real, Value::Real(f)) => Bytes(f.to_le_bytes().to_vec()),
        (Conv::Real, Value::Float(f)) => {
            if f64::from(*f as f32) == *f {
                Bytes((*f as f32).to_le_bytes().to_vec())
            } else {
                Absent
            }
        }
        (Conv::Float, Value::Float(f)) => Bytes(f.to_le_bytes().to_vec()),
        (Conv::Float, Value::Real(f)) => Bytes(f64::from(*f).to_le_bytes().to_vec()),
        (Conv::Text, Value::Text(s)) => Bytes(s.as_bytes().to_vec()),
        (Conv::Bytes, Value::Bytea(b)) => match leaf.physical {
            Physical::ByteArray => Bytes(b.to_vec()),
            Physical::FixedLenByteArray(n) if n == b.len() => Bytes(b.to_vec()),
            Physical::FixedLenByteArray(_) => Absent,
            _ => Unknown,
        },
        (Conv::Uuid, Value::Text(s)) => {
            let hex: Vec<u8> = s.bytes().filter(|&c| c != b'-').collect();
            if hex.len() != 32 {
                return Unknown;
            }
            let mut b = Vec::with_capacity(16);
            for p in hex.chunks(2) {
                match std::str::from_utf8(p)
                    .ok()
                    .and_then(|p| u8::from_str_radix(p, 16).ok())
                {
                    Some(x) => b.push(x),
                    None => return Unknown,
                }
            }
            Bytes(b)
        }
        (Conv::Date, Value::Date(d)) => Bytes(
            ((i64::from(*d) + UNIX_TO_2000_DAYS) as i32)
                .to_le_bytes()
                .to_vec(),
        ),
        (Conv::Time(u), Value::Time(t)) => match (u, leaf.physical) {
            (Unit::Millis, Physical::Int32) if t % 1000 == 0 => {
                Bytes(((t / 1000) as i32).to_le_bytes().to_vec())
            }
            (Unit::Millis, _) => Absent,
            (Unit::Micros, Physical::Int64) => Bytes(t.to_le_bytes().to_vec()),
            // Nanoseconds were floored to microseconds: a value stands
            // for a thousand stored ones.
            _ => Unknown,
        },
        (Conv::Timestamp { unit, utc }, Value::Timestamp(t) | Value::TimestampTz(t))
            if utc == matches!(v, Value::TimestampTz(_)) && leaf.physical == Physical::Int64 =>
        {
            let Some(micros) = t.checked_add(UNIX_TO_2000_MICROS) else {
                return Absent;
            };
            let units = match unit {
                Unit::Millis if micros % 1000 == 0 => Some(micros / 1000),
                Unit::Millis => None,
                Unit::Micros => Some(micros),
                Unit::Nanos => return Unknown,
            };
            match units {
                Some(u) => Bytes(u.to_le_bytes().to_vec()),
                None => Absent,
            }
        }
        (Conv::Decimal { scale, precision }, Value::Numeric(_) | Value::Int(_))
            if precision <= 38 =>
        {
            let d = match v {
                Value::Numeric(d) => *d,
                Value::Int(i) => Decimal::from_i64(*i),
                _ => return Unknown,
            };
            let (m, ds) = (d.mantissa(), d.scale());
            let s = u32::from(scale);
            let m = if ds > s {
                let f = 10i128.pow(ds - s);
                if m % f != 0 {
                    return Absent;
                }
                m / f
            } else {
                match 10i128.checked_pow(s - ds).and_then(|f| m.checked_mul(f)) {
                    Some(m) => m,
                    None => return Absent,
                }
            };
            match leaf.physical {
                Physical::Int32 => {
                    i32::try_from(m).map_or(Absent, |m| Bytes(m.to_le_bytes().to_vec()))
                }
                Physical::Int64 => {
                    i64::try_from(m).map_or(Absent, |m| Bytes(m.to_le_bytes().to_vec()))
                }
                Physical::FixedLenByteArray(n) => {
                    let full = m.to_be_bytes();
                    if n >= 16 {
                        let mut b = vec![if m < 0 { 0xff } else { 0 }; n - 16];
                        b.extend_from_slice(&full);
                        Bytes(b)
                    } else {
                        let b = full[16 - n..].to_vec();
                        if schema::be_i128(&b) == Some(m) {
                            Bytes(b)
                        } else {
                            Absent
                        }
                    }
                }
                // Byte-array decimals should use the fewest bytes, but
                // need not: the filter cannot be asked safely.
                _ => Unknown,
            }
        }
        _ => Unknown,
    }
}

#[cfg(test)]
mod tests;
