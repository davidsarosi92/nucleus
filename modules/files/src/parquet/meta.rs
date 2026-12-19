// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Parquet's metadata structures (`parquet.thrift`), read from the compact
//! protocol: only the fields this reader uses; the rest skipped.

use super::thrift::{Reader, T_STRUCT};
use crate::Result;

/// A list of `T`s, each read by `f`.
fn list<'a, T>(
    r: &mut Reader<'a>,
    ty: u8,
    mut f: impl FnMut(&mut Reader<'a>, u8) -> Result<T>,
) -> Result<Vec<T>> {
    let (n, elem) = r.list(ty)?;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        v.push(f(r, elem)?);
    }
    Ok(v)
}

/// A struct's fields, each handed to `f` (which skips those it does not
/// know).  A known field of another type than this reader expects (some
/// writers used field ids of their own) is skipped too: `f` fails on it
/// before taking any byte.
fn fields<'a>(
    r: &mut Reader<'a>,
    ty: u8,
    mut f: impl FnMut(&mut Reader<'a>, i16, u8) -> Result<()>,
) -> Result<()> {
    if ty != T_STRUCT {
        return Err(crate::corrupt("Thrift metadata: expected a struct"));
    }
    r.begin()?;
    while let Some((id, t)) = r.field()? {
        let at = r.pos;
        if let Err(e) = f(r, id, t) {
            if r.pos != at {
                return Err(e);
            }
            r.skip(t)?;
        }
    }
    Ok(())
}

/// A union's member: its field id (the member's own struct skipped
/// unless `f` reads it).
fn union<'a, T>(
    r: &mut Reader<'a>,
    ty: u8,
    mut f: impl FnMut(&mut Reader<'a>, i16, u8) -> Result<Option<T>>,
) -> Result<Option<T>> {
    let mut out = None;
    fields(r, ty, |r, id, t| {
        if let Some(v) = f(r, id, t)? {
            out = Some(v);
        }
        Ok(())
    })?;
    Ok(out)
}

/// A time unit of `TIME` and `TIMESTAMP`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unit {
    Millis,
    Micros,
    Nanos,
}

/// `LogicalType`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Logical {
    String,
    Map,
    List,
    Enum,
    Decimal {
        scale: i32,
        precision: i32,
    },
    Date,
    Time {
        utc: bool,
        unit: Option<Unit>,
    },
    Timestamp {
        utc: bool,
        unit: Option<Unit>,
    },
    Integer {
        bits: i8,
        signed: bool,
    },
    Unknown,
    Json,
    Bson,
    Uuid,
    Float16,
    /// A logical type this reader does not know (VARIANT, GEOMETRY,
    /// GEOGRAPHY, FILE, FINITE_VECTOR, newer ones): the physical type is
    /// read as it is.
    Other,
}

fn unit<'a>(r: &mut Reader<'a>, ty: u8) -> Result<Option<Unit>> {
    union(r, ty, |r, id, t| {
        r.skip(t)?;
        Ok(match id {
            1 => Some(Unit::Millis),
            2 => Some(Unit::Micros),
            3 => Some(Unit::Nanos),
            _ => None,
        })
    })
}

fn time_like<'a>(r: &mut Reader<'a>, ty: u8) -> Result<(bool, Option<Unit>)> {
    let (mut utc, mut u) = (false, None);
    fields(r, ty, |r, id, t| {
        match id {
            1 => utc = r.bool(t)?,
            2 => u = unit(r, t)?,
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok((utc, u))
}

fn logical<'a>(r: &mut Reader<'a>, ty: u8) -> Result<Option<Logical>> {
    union(r, ty, |r, id, t| {
        Ok(Some(match id {
            5 => {
                let (mut scale, mut precision) = (0, 0);
                fields(r, t, |r, id, t| {
                    match id {
                        1 => scale = r.i32(t)?,
                        2 => precision = r.i32(t)?,
                        _ => r.skip(t)?,
                    }
                    Ok(())
                })?;
                Logical::Decimal { scale, precision }
            }
            7 => {
                let (utc, unit) = time_like(r, t)?;
                Logical::Time { utc, unit }
            }
            8 => {
                let (utc, unit) = time_like(r, t)?;
                Logical::Timestamp { utc, unit }
            }
            10 => {
                let (mut bits, mut signed) = (0i8, true);
                fields(r, t, |r, id, t| {
                    match id {
                        1 => bits = r.i32(t)? as i8,
                        2 => signed = r.bool(t)?,
                        _ => r.skip(t)?,
                    }
                    Ok(())
                })?;
                Logical::Integer { bits, signed }
            }
            _ => {
                r.skip(t)?;
                match id {
                    1 => Logical::String,
                    2 => Logical::Map,
                    3 => Logical::List,
                    4 => Logical::Enum,
                    6 => Logical::Date,
                    11 => Logical::Unknown,
                    12 => Logical::Json,
                    13 => Logical::Bson,
                    14 => Logical::Uuid,
                    15 => Logical::Float16,
                    _ => Logical::Other,
                }
            }
        }))
    })
}

/// `SchemaElement`.
#[derive(Clone, Debug, Default)]
pub(crate) struct SchemaElement {
    pub(crate) ty: Option<i32>,
    pub(crate) type_length: Option<i32>,
    pub(crate) repetition: Option<i32>,
    pub(crate) name: String,
    pub(crate) num_children: Option<i32>,
    pub(crate) converted: Option<i32>,
    pub(crate) scale: Option<i32>,
    pub(crate) precision: Option<i32>,
    pub(crate) logical: Option<Logical>,
    pub(crate) field_id: Option<i32>,
}

fn schema_element<'a>(r: &mut Reader<'a>, ty: u8) -> Result<SchemaElement> {
    let mut e = SchemaElement::default();
    fields(r, ty, |r, id, t| {
        match id {
            1 => e.ty = Some(r.i32(t)?),
            2 => e.type_length = Some(r.i32(t)?),
            3 => e.repetition = Some(r.i32(t)?),
            4 => e.name = r.string(t)?,
            5 => e.num_children = Some(r.i32(t)?),
            6 => e.converted = Some(r.i32(t)?),
            7 => e.scale = Some(r.i32(t)?),
            8 => e.precision = Some(r.i32(t)?),
            9 => e.field_id = Some(r.i32(t)?),
            10 => e.logical = logical(r, t)?,
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok(e)
}

/// `Statistics`.
#[derive(Clone, Debug, Default)]
pub(crate) struct Statistics {
    pub(crate) max: Option<Vec<u8>>,
    pub(crate) min: Option<Vec<u8>>,
    pub(crate) null_count: Option<i64>,
    pub(crate) distinct_count: Option<i64>,
    pub(crate) max_value: Option<Vec<u8>>,
    pub(crate) min_value: Option<Vec<u8>>,
    pub(crate) nan_count: Option<i64>,
}

fn statistics<'a>(r: &mut Reader<'a>, ty: u8) -> Result<Statistics> {
    let mut s = Statistics::default();
    fields(r, ty, |r, id, t| {
        match id {
            1 => s.max = Some(r.binary(t)?.to_vec()),
            2 => s.min = Some(r.binary(t)?.to_vec()),
            3 => s.null_count = Some(r.i64(t)?),
            4 => s.distinct_count = Some(r.i64(t)?),
            5 => s.max_value = Some(r.binary(t)?.to_vec()),
            6 => s.min_value = Some(r.binary(t)?.to_vec()),
            9 => s.nan_count = Some(r.i64(t)?),
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok(s)
}

/// `ColumnMetaData`.
#[derive(Clone, Debug, Default)]
pub(crate) struct ColumnMeta {
    pub(crate) ty: i32,
    pub(crate) path: Vec<String>,
    pub(crate) codec: i32,
    pub(crate) num_values: i64,
    pub(crate) total_compressed_size: i64,
    pub(crate) data_page_offset: i64,
    pub(crate) dictionary_page_offset: Option<i64>,
    pub(crate) statistics: Option<Statistics>,
    pub(crate) bloom_filter_offset: Option<i64>,
    pub(crate) bloom_filter_length: Option<i32>,
}

fn column_meta<'a>(r: &mut Reader<'a>, ty: u8) -> Result<ColumnMeta> {
    let mut m = ColumnMeta::default();
    fields(r, ty, |r, id, t| {
        match id {
            1 => m.ty = r.i32(t)?,
            3 => m.path = list(r, t, |r, e| r.string(e))?,
            4 => m.codec = r.i32(t)?,
            5 => m.num_values = r.i64(t)?,
            7 => m.total_compressed_size = r.i64(t)?,
            9 => m.data_page_offset = r.i64(t)?,
            11 => m.dictionary_page_offset = Some(r.i64(t)?),
            12 => m.statistics = Some(statistics(r, t)?),
            14 => m.bloom_filter_offset = Some(r.i64(t)?),
            15 => m.bloom_filter_length = Some(r.i32(t)?),
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok(m)
}

/// `ColumnChunk`.
#[derive(Clone, Debug, Default)]
pub(crate) struct ChunkMeta {
    pub(crate) file_path: Option<String>,
    pub(crate) meta: Option<ColumnMeta>,
    pub(crate) offset_index_offset: Option<i64>,
    pub(crate) offset_index_length: Option<i32>,
    pub(crate) column_index_offset: Option<i64>,
    pub(crate) column_index_length: Option<i32>,
    pub(crate) encrypted: bool,
}

fn chunk<'a>(r: &mut Reader<'a>, ty: u8) -> Result<ChunkMeta> {
    let mut c = ChunkMeta::default();
    fields(r, ty, |r, id, t| {
        match id {
            1 => c.file_path = Some(r.string(t)?),
            3 => c.meta = Some(column_meta(r, t)?),
            4 => c.offset_index_offset = Some(r.i64(t)?),
            5 => c.offset_index_length = Some(r.i32(t)?),
            6 => c.column_index_offset = Some(r.i64(t)?),
            7 => c.column_index_length = Some(r.i32(t)?),
            8 | 9 => {
                c.encrypted = true;
                r.skip(t)?;
            }
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok(c)
}

/// `RowGroup`.
#[derive(Clone, Debug, Default)]
pub(crate) struct RowGroupMeta {
    pub(crate) columns: Vec<ChunkMeta>,
    pub(crate) num_rows: i64,
}

fn row_group<'a>(r: &mut Reader<'a>, ty: u8) -> Result<RowGroupMeta> {
    let mut g = RowGroupMeta::default();
    fields(r, ty, |r, id, t| {
        match id {
            1 => g.columns = list(r, t, chunk)?,
            3 => g.num_rows = r.i64(t)?,
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok(g)
}

/// `ColumnOrder`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColumnOrder {
    TypeDefined,
    Ieee754Total,
    Int96Timestamp,
    Unknown,
}

/// `FileMetaData`.
#[derive(Clone, Debug, Default)]
pub(crate) struct FileMeta {
    pub(crate) schema: Vec<SchemaElement>,
    pub(crate) num_rows: i64,
    pub(crate) row_groups: Vec<RowGroupMeta>,
    pub(crate) key_value: Vec<(String, Option<String>)>,
    pub(crate) created_by: Option<String>,
    pub(crate) column_orders: Option<Vec<ColumnOrder>>,
    pub(crate) encrypted: bool,
}

pub(crate) fn file_meta(buf: &[u8]) -> Result<FileMeta> {
    let mut r = Reader::new(buf);
    let mut m = FileMeta::default();
    fields(&mut r, T_STRUCT, |r, id, t| {
        match id {
            2 => m.schema = list(r, t, schema_element)?,
            3 => m.num_rows = r.i64(t)?,
            4 => m.row_groups = list(r, t, row_group)?,
            5 => {
                m.key_value = list(r, t, |r, e| {
                    let (mut k, mut v) = (String::new(), None);
                    fields(r, e, |r, id, t| {
                        match id {
                            1 => k = r.string(t)?,
                            2 => v = Some(r.string(t)?),
                            _ => r.skip(t)?,
                        }
                        Ok(())
                    })?;
                    Ok((k, v))
                })?
            }
            6 => m.created_by = Some(r.string(t)?),
            7 => {
                m.column_orders = Some(list(r, t, |r, e| {
                    Ok(union(r, e, |r, id, t| {
                        r.skip(t)?;
                        Ok(Some(match id {
                            1 => ColumnOrder::TypeDefined,
                            2 => ColumnOrder::Ieee754Total,
                            3 => ColumnOrder::Int96Timestamp,
                            _ => ColumnOrder::Unknown,
                        }))
                    })?
                    .unwrap_or(ColumnOrder::Unknown))
                })?)
            }
            8 | 9 => {
                m.encrypted = true;
                r.skip(t)?;
            }
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok(m)
}

/// `DataPageHeader`.
#[derive(Clone, Debug, Default)]
pub(crate) struct DataPageV1 {
    pub(crate) num_values: i32,
    pub(crate) encoding: i32,
    pub(crate) def_encoding: i32,
    pub(crate) rep_encoding: i32,
}

/// `DataPageHeaderV2`.
#[derive(Clone, Debug)]
pub(crate) struct DataPageV2 {
    pub(crate) num_values: i32,
    pub(crate) num_nulls: i32,
    pub(crate) encoding: i32,
    pub(crate) def_len: i32,
    pub(crate) rep_len: i32,
    pub(crate) is_compressed: bool,
}

/// `PageHeader`.
#[derive(Clone, Debug, Default)]
pub(crate) struct PageHeader {
    pub(crate) ty: i32,
    pub(crate) uncompressed_size: i32,
    pub(crate) compressed_size: i32,
    pub(crate) v1: Option<DataPageV1>,
    /// `DictionaryPageHeader`'s value count and encoding.
    pub(crate) dict: Option<(i32, i32)>,
    pub(crate) v2: Option<DataPageV2>,
}

/// A page header at the start of `buf`, and its length.
pub(crate) fn page_header(buf: &[u8]) -> Result<(PageHeader, usize)> {
    let mut r = Reader::new(buf);
    let mut h = PageHeader::default();
    fields(&mut r, T_STRUCT, |r, id, t| {
        match id {
            1 => h.ty = r.i32(t)?,
            2 => h.uncompressed_size = r.i32(t)?,
            3 => h.compressed_size = r.i32(t)?,
            5 => {
                let mut p = DataPageV1::default();
                fields(r, t, |r, id, t| {
                    match id {
                        1 => p.num_values = r.i32(t)?,
                        2 => p.encoding = r.i32(t)?,
                        3 => p.def_encoding = r.i32(t)?,
                        4 => p.rep_encoding = r.i32(t)?,
                        _ => r.skip(t)?,
                    }
                    Ok(())
                })?;
                h.v1 = Some(p);
            }
            7 => {
                let (mut n, mut enc) = (0, 0);
                fields(r, t, |r, id, t| {
                    match id {
                        1 => n = r.i32(t)?,
                        2 => enc = r.i32(t)?,
                        _ => r.skip(t)?,
                    }
                    Ok(())
                })?;
                h.dict = Some((n, enc));
            }
            8 => {
                let mut p = DataPageV2 {
                    num_values: 0,
                    num_nulls: 0,
                    encoding: 0,
                    def_len: 0,
                    rep_len: 0,
                    is_compressed: true,
                };
                fields(r, t, |r, id, t| {
                    match id {
                        1 => p.num_values = r.i32(t)?,
                        2 => p.num_nulls = r.i32(t)?,
                        4 => p.encoding = r.i32(t)?,
                        5 => p.def_len = r.i32(t)?,
                        6 => p.rep_len = r.i32(t)?,
                        7 => p.is_compressed = r.bool(t)?,
                        _ => r.skip(t)?,
                    }
                    Ok(())
                })?;
                h.v2 = Some(p);
            }
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok((h, r.pos))
}

/// `ColumnIndex`.
#[derive(Clone, Debug, Default)]
pub(crate) struct ColumnIndex {
    pub(crate) null_pages: Vec<bool>,
    pub(crate) min_values: Vec<Vec<u8>>,
    pub(crate) max_values: Vec<Vec<u8>>,
    pub(crate) boundary_order: i32,
    pub(crate) null_counts: Option<Vec<i64>>,
    pub(crate) nan_counts: Option<Vec<i64>>,
}

pub(crate) fn column_index(buf: &[u8]) -> Result<ColumnIndex> {
    let mut r = Reader::new(buf);
    let mut c = ColumnIndex::default();
    fields(&mut r, T_STRUCT, |r, id, t| {
        match id {
            1 => c.null_pages = list(r, t, |r, _| r.elem_bool())?,
            2 => c.min_values = list(r, t, |r, e| Ok(r.binary(e)?.to_vec()))?,
            3 => c.max_values = list(r, t, |r, e| Ok(r.binary(e)?.to_vec()))?,
            4 => c.boundary_order = r.i32(t)?,
            5 => c.null_counts = Some(list(r, t, |r, e| r.i64(e))?),
            8 => c.nan_counts = Some(list(r, t, |r, e| r.i64(e))?),
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok(c)
}

/// `PageLocation`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PageLocation {
    pub(crate) offset: i64,
    pub(crate) compressed_size: i32,
    pub(crate) first_row: i64,
}

pub(crate) fn offset_index(buf: &[u8]) -> Result<Vec<PageLocation>> {
    let mut r = Reader::new(buf);
    let mut pages = Vec::new();
    fields(&mut r, T_STRUCT, |r, id, t| {
        match id {
            1 => {
                pages = list(r, t, |r, e| {
                    let mut p = PageLocation::default();
                    fields(r, e, |r, id, t| {
                        match id {
                            1 => p.offset = r.i64(t)?,
                            2 => p.compressed_size = r.i32(t)?,
                            3 => p.first_row = r.i64(t)?,
                            _ => r.skip(t)?,
                        }
                        Ok(())
                    })?;
                    Ok(p)
                })?
            }
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok(pages)
}

/// `BloomFilterHeader`: the bitset's size, and whether the filter is the
/// one kind there is (split blocks, XXH64, uncompressed).
pub(crate) fn bloom_header(buf: &[u8]) -> Result<(i32, bool, usize)> {
    let mut r = Reader::new(buf);
    let (mut n, mut block, mut xx, mut plain) = (0, false, false, false);
    fields(&mut r, T_STRUCT, |r, id, t| {
        let member = |r: &mut Reader<'_>, t| union(r, t, |r, id, t| r.skip(t).map(|()| Some(id)));
        match id {
            1 => n = r.i32(t)?,
            2 => block = member(r, t)? == Some(1),
            3 => xx = member(r, t)? == Some(1),
            4 => plain = member(r, t)? == Some(1),
            _ => r.skip(t)?,
        }
        Ok(())
    })?;
    Ok((n, block && xx && plain, r.pos))
}
