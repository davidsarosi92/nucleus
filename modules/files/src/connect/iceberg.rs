// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Apache Iceberg tables (PLAN.md §M24.5 Y6): `read_iceberg('s3://b/t')`
//! (a table's directory, or its metadata file), or through a REST
//! catalog (`catalog_uri`, the table `ns.name`).  A table is its metadata
//! (JSON: schemas, partition specs, snapshots); a snapshot names its
//! manifest list (Avro), which names manifests (Avro), which name the
//! data files — Parquet — and the delete files, each with its partition
//! and its columns' bounds and counts.  Reading a snapshot (`snapshot_id`,
//! `as_of`, else the current one): manifests their partitions' summaries
//! rule out are not read, data files their partition values or bounds
//! rule out not opened; each file's columns found by their field ids (a
//! renamed column read from files written before), its rows less those
//! its position deletes and equality deletes take away.
//!
//! Written from the Iceberg table specification (format versions 1 and
//! 2: "Manifests", "Scan Planning", "Delete Formats", "Appendix B: Binary
//! single-value serialization") and the REST catalog's OpenAPI document;
//! checked against PyIceberg (0.12) reading the same tables.  No
//! reader's code read.  Version 3 tables are refused (`0A000`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use nucleus_sql::ext::foreign::{
    Conjunct, Connector, Context, Location, Options, Part, Request, Rows, SourceColumn, Support,
    matches, may_match,
};
use nucleus_sql::ext::{DataType, Error, Result, Value};

use super::{Access, Json, Parquet, io, location_of};
use crate::avro::{self, Datum};

/// The `iceberg` connector.
pub struct Iceberg;

/// Days from 1970-01-01 (Iceberg's epoch) to 2000-01-01 (nucleus's).
const EPOCH_DAYS: i64 = 10_957;
/// The same in microseconds.
const EPOCH_MICROS: i64 = EPOCH_DAYS * 86_400_000_000;
/// A metadata file, a manifest list or a manifest larger is refused.
const MAX_METADATA: u64 = 512 << 20;

// ---------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------

fn get<'a>(j: &'a Json, k: &str) -> Option<&'a Json> {
    match j {
        Json::Object(f) => f.iter().find(|(n, _)| n == k).map(|(_, v)| v),
        _ => None,
    }
}

fn text(j: &Json) -> Option<&str> {
    match j {
        Json::Str(s) => Some(s),
        _ => None,
    }
}

fn number(j: &Json) -> Option<i64> {
    match j {
        Json::Number(n) => n.parse().ok(),
        _ => None,
    }
}

fn bad(what: impl std::fmt::Display) -> Error {
    Error::invalid_text(format!("an Iceberg table's {what}"))
}

// ---------------------------------------------------------------------
// The metadata
// ---------------------------------------------------------------------

/// An Iceberg type, as far as reading needs it.
#[derive(Clone, Debug, PartialEq)]
enum Ty {
    Bool,
    Int,
    Long,
    Float,
    Double,
    Decimal(u32),
    Date,
    Time,
    Timestamp,
    TimestampTz,
    String,
    Uuid,
    Binary,
    /// A struct, a list or a map (read as JSON text, a list of
    /// primitives as an array).
    Nested,
}

/// A top-level column.
#[derive(Clone, Debug, PartialEq)]
struct Field {
    id: i64,
    name: String,
    ty: Ty,
    data_type: DataType,
    required: bool,
}

fn ty(t: &Json) -> (Ty, DataType) {
    if let Some(s) = text(t) {
        return match s {
            "boolean" => (Ty::Bool, DataType::Bool),
            "int" => (Ty::Int, DataType::Integer),
            "long" => (Ty::Long, DataType::BigInt),
            "float" => (Ty::Float, DataType::Real),
            "double" => (Ty::Double, DataType::Float),
            "date" => (Ty::Date, DataType::Date),
            "time" => (Ty::Time, DataType::Time),
            "timestamp" => (Ty::Timestamp, DataType::Timestamp),
            "timestamptz" => (Ty::TimestampTz, DataType::TimestampTz),
            "string" => (Ty::String, DataType::Text),
            "uuid" => (Ty::Uuid, DataType::Text),
            "binary" => (Ty::Binary, DataType::Bytea),
            d if d.starts_with("decimal(") => {
                let scale = d
                    .trim_end_matches(')')
                    .rsplit(',')
                    .next()
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0);
                (Ty::Decimal(scale), DataType::Numeric)
            }
            f if f.starts_with("fixed[") => (Ty::Binary, DataType::Bytea),
            // timestamp_ns and others: their text.
            _ => (Ty::Nested, DataType::Text),
        };
    }
    if get(t, "type").and_then(text) == Some("list")
        && let Some(e) = get(t, "element")
        && text(e).is_some()
        && let Some(a) = ty(e).1.array_of()
    {
        return (Ty::Nested, a);
    }
    (Ty::Nested, DataType::Text)
}

fn schema_fields(s: &Json) -> Result<Vec<Field>> {
    let Some(Json::Array(fs)) = get(s, "fields") else {
        return Err(bad("schema without fields"));
    };
    fs.iter()
        .map(|f| {
            let (t, d) = get(f, "type").map_or((Ty::Nested, DataType::Text), ty);
            Ok(Field {
                id: get(f, "id")
                    .and_then(number)
                    .ok_or_else(|| bad("field without its id"))?,
                name: get(f, "name")
                    .and_then(text)
                    .ok_or_else(|| bad("field without its name"))?
                    .to_string(),
                ty: t,
                data_type: d,
                required: matches!(get(f, "required"), Some(Json::Bool(true))),
            })
        })
        .collect()
}

/// A partition field.
#[derive(Clone, Debug)]
struct PartitionField {
    source: i64,
    name: String,
    identity: bool,
}

/// A table at a snapshot.
struct Table {
    /// Where the files are (the metadata's `location`) and where they
    /// were found, when they moved.
    moved: Option<(String, String)>,
    fields: Vec<Field>,
    specs: HashMap<i64, Vec<PartitionField>>,
    /// The manifest list (version 2), or the manifests (version 1); none
    /// for a table without a snapshot.
    manifest_list: Option<String>,
    manifests: Vec<String>,
}

impl Table {
    /// A file's location, moved with the table when it was.
    fn path(&self, p: &str) -> String {
        match &self.moved {
            Some((from, to)) if p.starts_with(from.as_str()) => format!("{to}{}", &p[from.len()..]),
            _ => p.to_string(),
        }
    }
}

/// The whole of a file (bounded).
fn read_all(access: &Access, location: &str) -> Result<Vec<u8>> {
    let src = access.open(location)?;
    let len = src.len().map_err(|e| io(location, e))?;
    if len > MAX_METADATA {
        return Err(Error::invalid_text(format!(
            "{location}: over {} MiB, not read as an Iceberg table's metadata",
            MAX_METADATA >> 20
        )));
    }
    src.read_at(0, len as usize).map_err(|e| io(location, e))
}

/// A `file:` URI as the path it names (local files are opened by path).
fn local(p: &str) -> String {
    match p.strip_prefix("file://") {
        Some(rest) => super::percent_decoded(rest),
        None => match p.strip_prefix("file:") {
            Some(rest) => super::percent_decoded(rest),
            None => p.to_string(),
        },
    }
}

/// The metadata file of a table's directory: `version-hint.text`'s, else
/// the highest numbered `*.metadata.json`.
fn newest_metadata(access: &Access, root: &str) -> Result<String> {
    let dir = format!("{root}/metadata");
    if let Ok(hint) = read_all(access, &format!("{dir}/version-hint.text")) {
        let v = String::from_utf8_lossy(&hint).trim().to_string();
        if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(format!("{dir}/v{v}.metadata.json"));
        }
    }
    let number = |f: &str| -> Option<u64> {
        let name = f.rsplit('/').next()?;
        let head = name.strip_prefix('v').unwrap_or(name);
        head.split(['-', '.']).next()?.parse().ok()
    };
    access
        .list(&format!("{dir}/*.metadata.json"))?
        .into_iter()
        .filter_map(|f| number(&f).map(|n| (n, f)))
        .max()
        .map(|(_, f)| f)
        .ok_or_else(|| {
            Error::undefined_object(format!("{root} is no Iceberg table: {dir} has no metadata"))
        })
}

/// The snapshot `o` asks for: `snapshot_id`, `as_of` (the newest one
/// committed then or before), else the current one.
fn chosen<'a>(meta: &'a Json, o: &Options) -> Result<Option<&'a Json>> {
    let snaps: &[Json] = match get(meta, "snapshots") {
        Some(Json::Array(s)) => s,
        _ => &[],
    };
    let id = |s: &Json| get(s, "snapshot-id").and_then(number);
    if let Some(want) = o.get("snapshot_id") {
        let want: i64 = want.parse().map_err(|_| {
            Error::invalid_parameter(format!("snapshot_id is a snapshot's id, not \"{want}\""))
        })?;
        return snaps
            .iter()
            .find(|s| id(s) == Some(want))
            .map(Some)
            .ok_or_else(|| Error::undefined_object(format!("the table has no snapshot {want}")));
    }
    if let Some(at) = o.get("as_of") {
        let ms = match Value::Text(at.to_string()).cast(DataType::TimestampTz) {
            Ok(Value::TimestampTz(us)) => (us + EPOCH_MICROS).div_euclid(1000),
            _ => {
                return Err(Error::invalid_parameter(format!(
                    "as_of is a timestamp, not \"{at}\""
                )));
            }
        };
        return snaps
            .iter()
            .filter(|s| {
                get(s, "timestamp-ms")
                    .and_then(number)
                    .is_some_and(|t| t <= ms)
            })
            .max_by_key(|s| get(s, "timestamp-ms").and_then(number))
            .map(Some)
            .ok_or_else(|| {
                Error::undefined_object(format!("the table has no snapshot as of {at}"))
            });
    }
    match get(meta, "current-snapshot-id").and_then(number) {
        None | Some(-1) => Ok(None),
        Some(cur) => snaps
            .iter()
            .find(|s| id(s) == Some(cur))
            .map(Some)
            .ok_or_else(|| bad(format!("current snapshot {cur}, not among its snapshots"))),
    }
}

/// The table's metadata: from its file (`location` a `.metadata.json`,
/// or a directory's newest), or from a REST catalog.
fn metadata(access: &Access, o: &Options) -> Result<(Json, Option<String>)> {
    if o.get("catalog_uri").is_some() {
        let (meta, at) = rest::load(access, o)?;
        // Moved files are looked for beside the metadata file named.
        let root = at.and_then(|l| l.rsplit_once("/metadata/").map(|(r, _)| r.to_string()));
        return Ok((meta, root));
    }
    let l = super::location(o)?.trim_end_matches('/').to_string();
    let (file, root) = if l.ends_with(".metadata.json") {
        let root = l
            .rsplit_once("/metadata/")
            .map(|(r, _)| r.to_string())
            .unwrap_or_else(|| l.rsplit_once('/').map_or(l.clone(), |(r, _)| r.to_string()));
        (l.clone(), root)
    } else {
        (newest_metadata(access, &l)?, l)
    };
    let bytes = read_all(access, &file)?;
    let doc = Json::parse(&String::from_utf8_lossy(&bytes))
        .map_err(|e| Error::invalid_text(format!("{file}: {e}")))?;
    Ok((doc, Some(root)))
}

fn table(access: &Access, o: &Options) -> Result<Table> {
    let (meta, found) = metadata(access, o)?;
    let version = get(&meta, "format-version").and_then(number).unwrap_or(1);
    if version > 2 {
        return Err(Error::feature(format!(
            "an Iceberg table of format version {version} (1 and 2 are read)"
        )));
    }
    let snap = chosen(&meta, o)?;
    // The snapshot's schema, else the current one.
    let schema_id = snap
        .and_then(|s| get(s, "schema-id"))
        .or_else(|| get(&meta, "current-schema-id"))
        .and_then(number);
    let schema = match (get(&meta, "schemas"), schema_id) {
        (Some(Json::Array(ss)), Some(id)) => ss
            .iter()
            .find(|s| get(s, "schema-id").and_then(number) == Some(id))
            .ok_or_else(|| bad(format!("schema {id}, not among its schemas")))?,
        _ => get(&meta, "schema").ok_or_else(|| bad("metadata without a schema"))?,
    };
    let fields = schema_fields(schema)?;
    let mut specs = HashMap::new();
    let spec_fields = |s: &Json| -> Vec<PartitionField> {
        match get(s, "fields") {
            Some(Json::Array(fs)) => fs
                .iter()
                .filter_map(|f| {
                    Some(PartitionField {
                        source: get(f, "source-id").and_then(number)?,
                        name: get(f, "name").and_then(text)?.to_string(),
                        identity: get(f, "transform").and_then(text) == Some("identity"),
                    })
                })
                .collect(),
            _ => Vec::new(),
        }
    };
    if let Some(Json::Array(ss)) = get(&meta, "partition-specs") {
        for s in ss {
            specs.insert(
                get(s, "spec-id").and_then(number).unwrap_or(0),
                spec_fields(s),
            );
        }
    } else if let Some(Json::Array(fs)) = get(&meta, "partition-spec") {
        specs.insert(
            0,
            spec_fields(&Json::Object(vec![(
                "fields".into(),
                Json::Array(fs.clone()),
            )])),
        );
    }
    let moved = match (found, get(&meta, "location").and_then(text)) {
        (Some(root), Some(loc)) if super::truthy(o, "moved_paths")? => {
            let loc = loc.trim_end_matches('/').to_string();
            (loc != root).then_some((loc, root))
        }
        _ => None,
    };
    let mut t = Table {
        moved,
        fields,
        specs,
        manifest_list: None,
        manifests: Vec::new(),
    };
    if let Some(s) = snap {
        t.manifest_list = get(s, "manifest-list").and_then(text).map(|p| t.path(p));
        if let Some(Json::Array(ms)) = get(s, "manifests") {
            t.manifests = ms.iter().filter_map(text).map(|p| t.path(p)).collect();
        }
    }
    Ok(t)
}

// ---------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------

/// A bound's bytes (Appendix B) as a value of the column's type.
fn single(b: &[u8], f: &Field) -> Option<Value> {
    let le4 = || {
        b.get(..4)
            .map(|x| i32::from_le_bytes(x.try_into().expect("4")))
    };
    let le8 = || {
        b.get(..8)
            .map(|x| i64::from_le_bytes(x.try_into().expect("8")))
    };
    Some(match f.ty {
        Ty::Bool => Value::Bool(*b.first()? != 0),
        Ty::Int => Value::Int(i64::from(le4()?)),
        Ty::Long => Value::Int(le8()?),
        Ty::Float => Value::Real(f32::from_le_bytes(b.get(..4)?.try_into().ok()?)),
        Ty::Double => Value::Float(f64::from_le_bytes(b.get(..8)?.try_into().ok()?)),
        Ty::Date => Value::Date((i64::from(le4()?) - EPOCH_DAYS).try_into().ok()?),
        Ty::Time => Value::Time(le8()?),
        Ty::Timestamp => Value::Timestamp(le8()?.checked_sub(EPOCH_MICROS)?),
        Ty::TimestampTz => Value::TimestampTz(le8()?.checked_sub(EPOCH_MICROS)?),
        Ty::String => Value::Text(String::from_utf8(b.to_vec()).ok()?),
        Ty::Decimal(scale) => {
            // Big-endian two's complement, the unscaled value.
            if b.is_empty() || b.len() > 16 {
                return None;
            }
            let mut v: i128 = if b[0] & 0x80 != 0 { -1 } else { 0 };
            for &x in b {
                v = (v << 8) | i128::from(x);
            }
            let s = v.unsigned_abs().to_string();
            let scale = scale as usize;
            let digits = if s.len() <= scale {
                format!("0.{}{s}", "0".repeat(scale - s.len()))
            } else if scale == 0 {
                s
            } else {
                format!("{}.{}", &s[..s.len() - scale], &s[s.len() - scale..])
            };
            let t = if v < 0 { format!("-{digits}") } else { digits };
            Value::Text(t).cast(DataType::Numeric).ok()?
        }
        Ty::Uuid | Ty::Binary | Ty::Nested => return None,
    })
}

/// A partition value (Avro) of an identity field as a value of the
/// column's type.
fn partition_value(d: &Datum, f: &Field) -> Option<Value> {
    Some(match (d, &f.ty) {
        (Datum::Null, _) => Value::Null,
        (Datum::Bool(b), Ty::Bool) => Value::Bool(*b),
        (Datum::Long(v), Ty::Int | Ty::Long) => Value::Int(*v),
        (Datum::Long(v), Ty::Date) => Value::Date((v - EPOCH_DAYS).try_into().ok()?),
        (Datum::Long(v), Ty::Time) => Value::Time(*v),
        (Datum::Long(v), Ty::Timestamp) => Value::Timestamp(v.checked_sub(EPOCH_MICROS)?),
        (Datum::Long(v), Ty::TimestampTz) => Value::TimestampTz(v.checked_sub(EPOCH_MICROS)?),
        (Datum::Float(v), Ty::Float) => Value::Real(*v),
        (Datum::Double(v), Ty::Double) => Value::Float(*v),
        (Datum::Str(s), Ty::String) => Value::Text(s.clone()),
        (Datum::Bytes(b), Ty::Decimal(_)) => single(b, f)?,
        _ => return None,
    })
}

/// An Iceberg map (an array of `key`/`value` records) by its keys.
fn by_id(d: Option<&Datum>) -> HashMap<i64, &Datum> {
    let mut out = HashMap::new();
    if let Some(Datum::Array(items)) = d {
        for it in items {
            if let (Some(Datum::Long(k)), Some(v)) = (it.get("key"), it.get("value")) {
                out.insert(*k, v);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------
// Scan planning
// ---------------------------------------------------------------------

/// A data file or a delete file of the snapshot.
#[derive(Clone, Debug)]
struct Entry {
    /// 0 data, 1 position deletes, 2 equality deletes.
    content: i64,
    path: String,
    spec: i64,
    partition: Datum,
    seq: i64,
    records: i64,
    lower: HashMap<i64, Vec<u8>>,
    upper: HashMap<i64, Vec<u8>>,
    nulls: HashMap<i64, i64>,
    equality: Vec<i64>,
}

/// Whether a file's bounds and counts let a row of it match `c`.
fn may(e: &Entry, f: &Field, c: &Conjunct) -> bool {
    let rows = e.records.max(0) as u64;
    let lo = e
        .lower
        .get(&f.id)
        .and_then(|b| single(b, f))
        .unwrap_or(Value::Null);
    let hi = e
        .upper
        .get(&f.id)
        .and_then(|b| single(b, f))
        .unwrap_or(Value::Null);
    let nulls = e.nulls.get(&f.id).map(|&n| n.max(0) as u64);
    may_match(c, &lo, &hi, nulls, rows)
}

/// Whether a manifest's partition summaries let a file of it match the
/// conjuncts (identity fields only).
fn manifest_may(
    summaries: Option<&Datum>,
    spec: &[PartitionField],
    t: &Table,
    cols: &[SourceColumn],
    conjuncts: &[Conjunct],
) -> bool {
    let Some(Datum::Array(sums)) = summaries else {
        return true;
    };
    conjuncts.iter().all(|c| {
        let Some(f) = t.fields.iter().find(|f| f.name == cols[c.column()].name) else {
            return true;
        };
        spec.iter().zip(sums).all(|(p, s)| {
            if !p.identity || p.source != f.id {
                return true;
            }
            let b = |k: &str| s.get(k).and_then(Datum::bytes).and_then(|b| single(b, f));
            let nulls = match s.get("contains_null") {
                Some(Datum::Bool(false)) => Some(0),
                _ => None,
            };
            may_match(
                c,
                &b("lower_bound").unwrap_or(Value::Null),
                &b("upper_bound").unwrap_or(Value::Null),
                nulls,
                0,
            )
        })
    })
}

/// An Avro file's records.
fn avro_records(access: &Access, location: &str) -> Result<(avro::File, Vec<Datum>)> {
    let f = avro_file(access, location)?;
    let rs = f
        .records()
        .map_err(|e| Error::invalid_text(format!("{location}: {}", super::bad(e).message)))?;
    Ok((f, rs))
}

fn avro_file(access: &Access, location: &str) -> Result<avro::File> {
    avro::File::parse(read_all(access, location)?)
        .map_err(|e| Error::invalid_text(format!("{location}: {}", super::bad(e).message)))
}

/// The live files of the table's snapshot that the conjuncts do not rule
/// out (deletes all kept: which apply is decided per data file).
fn entries(
    access: &Access,
    t: &Table,
    cols: &[SourceColumn],
    conjuncts: &[Conjunct],
) -> Result<Vec<Entry>> {
    // The manifests: path, spec, content, sequence number.
    let mut manifests: Vec<(String, i64, i64, i64)> = Vec::new();
    if let Some(list) = &t.manifest_list {
        for m in avro_records(access, list)?.1 {
            let path = m
                .get("manifest_path")
                .and_then(Datum::str)
                .ok_or_else(|| bad("manifest list entry without its path"))?;
            let spec = m
                .get("partition_spec_id")
                .and_then(Datum::long)
                .unwrap_or(0);
            let content = m.get("content").and_then(Datum::long).unwrap_or(0);
            let seq = m.get("sequence_number").and_then(Datum::long).unwrap_or(0);
            let spec_fields = t.specs.get(&spec).map_or(&[][..], Vec::as_slice);
            // A delete applies within its partition: a manifest of
            // deletes is ruled out as one of data is.
            if !manifest_may(m.get("partitions"), spec_fields, t, cols, conjuncts) {
                continue;
            }
            manifests.push((t.path(path), spec, content, seq));
        }
    } else {
        manifests = t.manifests.iter().map(|m| (m.clone(), 0, 0, 0)).collect();
    }
    let mut out = Vec::new();
    for (path, spec, _, list_seq) in manifests {
        let (file, records) = avro_records(access, &path)?;
        let spec = file
            .meta("partition-spec-id")
            .and_then(|s| s.parse().ok())
            .unwrap_or(spec);
        for e in records {
            // 2: deleted.
            if e.get("status").and_then(Datum::long) == Some(2) {
                continue;
            }
            let Some(d) = e.get("data_file") else {
                return Err(bad("manifest entry without its file"));
            };
            let format = d
                .get("file_format")
                .and_then(Datum::str)
                .unwrap_or("PARQUET");
            if !format.eq_ignore_ascii_case("parquet") {
                return Err(Error::feature(format!(
                    "an Iceberg data file of format {format} (Parquet is read)"
                )));
            }
            // A sequence number not written is the manifest's (inherited).
            let seq = e
                .get("sequence_number")
                .and_then(Datum::long)
                .unwrap_or(list_seq);
            let bytes = |k: &str| -> HashMap<i64, Vec<u8>> {
                by_id(d.get(k))
                    .into_iter()
                    .filter_map(|(k, v)| v.bytes().map(|b| (k, b.to_vec())))
                    .collect()
            };
            let entry = Entry {
                content: d.get("content").and_then(Datum::long).unwrap_or(0),
                path: t.path(
                    d.get("file_path")
                        .and_then(Datum::str)
                        .ok_or_else(|| bad("data file without its path"))?,
                ),
                spec,
                partition: d.get("partition").cloned().unwrap_or(Datum::Null),
                seq,
                records: d.get("record_count").and_then(Datum::long).unwrap_or(-1),
                lower: bytes("lower_bounds"),
                upper: bytes("upper_bounds"),
                nulls: by_id(d.get("null_value_counts"))
                    .into_iter()
                    .filter_map(|(k, v)| v.long().map(|n| (k, n)))
                    .collect(),
                equality: match d.get("equality_ids") {
                    Some(Datum::Array(ids)) => ids.iter().filter_map(Datum::long).collect(),
                    _ => Vec::new(),
                },
            };
            let kept = conjuncts.iter().all(|c| {
                let Some(f) = t.fields.iter().find(|f| f.name == cols[c.column()].name) else {
                    return true;
                };
                // An identity partition's value (a delete file's too: it
                // applies within its partition), then a data file's
                // bounds (a delete file's are its own columns').
                let by_partition = t.specs.get(&spec).is_none_or(|ps| {
                    ps.iter()
                        .filter(|p| p.identity && p.source == f.id)
                        .all(|p| {
                            entry
                                .partition
                                .get(&p.name)
                                .and_then(|v| partition_value(v, f))
                                .is_none_or(|v| {
                                    let mut row = vec![Value::Null; cols.len()];
                                    row[c.column()] = v;
                                    matches(c, &row)
                                })
                        })
                });
                by_partition && (entry.content != 0 || may(&entry, f, c))
            });
            if !kept {
                continue;
            }
            out.push(entry);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------

/// A data file's read: its columns' names there (by field id), the rows
/// to leave out.
struct FileRead {
    path: String,
    /// The table's columns as the file names them (`None`: not in it).
    inner: Vec<SourceColumn>,
    deleted: Option<Positions>,
    /// Equality deletes: the columns compared (indices into the read's
    /// columns) and the keys deleted.
    equality: Vec<Equality>,
}

/// The positions deleted from a file.
type Positions = Arc<HashSet<u64>>;

/// The keys an equality delete deletes.
type Keys = Arc<HashSet<Vec<Key>>>;

/// An equality delete that applies to a file: the columns it compares
/// (positions among the read's) and its keys.
type Equality = (Vec<usize>, Keys);

/// A value as a key of an equality delete (NULL equal to NULL).
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum Key {
    Null,
    Some(String),
}

fn key(v: &Value) -> Key {
    match v {
        Value::Null => Key::Null,
        v => Key::Some(v.render()),
    }
}

/// The file's column names by field id (from its Parquet schema's field
/// ids), else by the table's names.
fn names_in(access: &Access, path: &str, t: &Table) -> Result<HashMap<i64, String>> {
    let f = crate::parquet::ParquetFile::open_at(access.open(path)?, path)
        .map_err(|e| Error::io(format!("{path}: {}", super::bad(e).message)))?;
    let ids: HashMap<i64, String> = f
        .columns()
        .iter()
        .filter_map(|c| c.field_id.map(|id| (i64::from(id), c.name.clone())))
        .collect();
    if !ids.is_empty() {
        return Ok(ids);
    }
    Ok(t.fields
        .iter()
        .filter(|fl| f.columns().iter().any(|c| c.name == fl.name))
        .map(|fl| (fl.id, fl.name.clone()))
        .collect())
}

/// A file's columns for the table's: each named as the file names it
/// (absent: a name no column has, read as NULL).
fn inner_columns(
    cols: &[SourceColumn],
    t: &Table,
    names: &HashMap<i64, String>,
) -> Vec<SourceColumn> {
    cols.iter()
        .map(|c| {
            let name = t
                .fields
                .iter()
                .find(|f| f.name == c.name)
                .and_then(|f| names.get(&f.id))
                .cloned()
                .unwrap_or_else(|| format!("\u{0}absent {}", c.name));
            SourceColumn {
                name,
                ty: c.ty,
                nullable: true,
            }
        })
        .collect()
}

/// The positions a snapshot's position deletes take from each file.
fn positions(
    cx: &Context,
    o: &Options,
    t: &Table,
    deletes: &[&Entry],
) -> Result<HashMap<String, Vec<(i64, u64)>>> {
    let mut out: HashMap<String, Vec<(i64, u64)>> = HashMap::new();
    let cols = [
        SourceColumn {
            name: "file_path".into(),
            ty: DataType::Text,
            nullable: false,
        },
        SourceColumn {
            name: "pos".into(),
            ty: DataType::BigInt,
            nullable: false,
        },
    ];
    for d in deletes {
        let rows = Parquet.scan(cx, &one_file(o, &d.path), &cols, &Request::default())?;
        for r in rows {
            let r = r?;
            if let (Value::Text(p), Value::Int(pos)) = (&r[0], &r[1]) {
                out.entry(t.path(p)).or_default().push((d.seq, *pos as u64));
            }
        }
    }
    Ok(out)
}

/// `o` reading one Parquet file.
fn one_file(o: &Options, file: &str) -> Options {
    let mut v: Vec<(String, String)> =
        o.0.iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "location" | "filename" | "url" | "snapshot_id" | "as_of" | "table"
                )
            })
            .cloned()
            .collect();
    v.push(("location".into(), local(file)));
    Options(v)
}

struct Plan {
    files: Vec<FileRead>,
    /// What each file without deletes is asked.
    request: Request,
}

impl Iceberg {
    fn plan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Plan> {
        let access = Access::new(cx, o);
        let t = table(&access, o)?;
        let all = entries(&access, &t, cols, &req.conjuncts)?;
        let (data, deletes): (Vec<&Entry>, Vec<&Entry>) = all.iter().partition(|e| e.content == 0);
        let pos_deletes: Vec<&Entry> = deletes.iter().copied().filter(|e| e.content == 1).collect();
        let eq_deletes: Vec<&Entry> = deletes.iter().copied().filter(|e| e.content == 2).collect();
        let positions = if pos_deletes.is_empty() {
            HashMap::new()
        } else {
            positions(cx, o, &t, &pos_deletes)?
        };
        // Equality deletes' keys, read once each: by file.
        let mut eq_keys: Vec<(Vec<i64>, HashSet<Vec<Key>>)> = Vec::with_capacity(eq_deletes.len());
        for d in &eq_deletes {
            let names = names_in(&access, &local(&d.path), &t)?;
            let ecols: Vec<SourceColumn> = d
                .equality
                .iter()
                .map(|id| {
                    let f = t.fields.iter().find(|f| f.id == *id);
                    SourceColumn {
                        name: names
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| format!("\u{0}absent {id}")),
                        ty: f.map_or(DataType::Text, |f| f.data_type),
                        nullable: true,
                    }
                })
                .collect();
            let mut keys = HashSet::new();
            for r in Parquet.scan(cx, &one_file(o, &d.path), &ecols, &Request::default())? {
                keys.insert(r?.iter().map(key).collect::<Vec<_>>());
            }
            eq_keys.push((d.equality.clone(), keys));
        }
        let eq_keys: Vec<(Vec<i64>, Keys)> =
            eq_keys.into_iter().map(|(i, k)| (i, Arc::new(k))).collect();
        let mut files = Vec::with_capacity(data.len());
        for e in data {
            let names = names_in(&access, &local(&e.path), &t)?;
            let inner = inner_columns(cols, &t, &names);
            let deleted: HashSet<u64> = positions
                .get(&e.path)
                .map(|ps| {
                    ps.iter()
                        .filter(|(s, _)| *s >= e.seq)
                        .map(|(_, p)| *p)
                        .collect()
                })
                .unwrap_or_default();
            let mut equality = Vec::new();
            for (d, (ids, keys)) in eq_deletes.iter().zip(&eq_keys) {
                // Applies to older data of its partition (or of all, from
                // an unpartitioned spec).
                let global = t.specs.get(&d.spec).is_none_or(Vec::is_empty);
                if d.seq > e.seq && (global || (d.spec == e.spec && d.partition == e.partition)) {
                    let at: Vec<usize> = ids
                        .iter()
                        .filter_map(|id| {
                            let f = t.fields.iter().find(|f| f.id == *id)?;
                            cols.iter().position(|c| c.name == f.name)
                        })
                        .collect();
                    if at.len() != ids.len() {
                        return Err(Error::feature(
                            "an Iceberg equality delete on a column the schema read lacks",
                        ));
                    }
                    equality.push((at, keys.clone()));
                }
            }
            files.push(FileRead {
                path: e.path.clone(),
                inner,
                deleted: (!deleted.is_empty()).then(|| Arc::new(deleted)),
                equality,
            });
        }
        Ok(Plan {
            files,
            request: req.clone(),
        })
    }
}

/// The columns an equality delete compares, among `cols` (they must be
/// read).
fn with_equality_columns(req: &Request, need: &[usize]) -> Request {
    let mut r = Request {
        conjuncts: Vec::new(),
        limit: None,
        ..Request::default()
    };
    r.columns = req.columns.as_ref().map(|cs| {
        let mut cs: Vec<usize> = cs
            .iter()
            .copied()
            .chain(req.conjuncts.iter().map(|c| c.column()))
            .chain(need.iter().copied())
            .collect();
        cs.sort_unstable();
        cs.dedup();
        cs
    });
    r
}

impl Connector for Iceberg {
    fn name(&self) -> &str {
        "iceberg"
    }

    fn check(&self, o: &Options) -> Result<()> {
        if let Some(s) = o.get("snapshot_id")
            && s.parse::<i64>().is_err()
        {
            return Err(Error::invalid_parameter(format!(
                "snapshot_id is a snapshot's id, not \"{s}\""
            )));
        }
        super::truthy(o, "moved_paths")?;
        Ok(())
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        let mut out = super::locations(o);
        if let Some(u) = o.get("catalog_uri") {
            out.push(location_of(u));
        }
        out
    }

    /// Exact: each file's rows are checked by the Parquet connector, or
    /// here on a file with deleted rows.
    fn bid(&self, _: &Options, _: &[SourceColumn], _: &Conjunct) -> Support {
        Support::Exact
    }

    /// The snapshot's schema's columns.
    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let t = table(&Access::new(cx, o), o)?;
        Ok(t.fields
            .into_iter()
            .map(|f| SourceColumn {
                name: f.name,
                ty: f.data_type,
                nullable: !f.required,
            })
            .collect())
    }

    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        let plan = self.plan(cx, o, cols, req)?;
        let mut parts: Vec<(Rows, Option<Positions>, Vec<Equality>)> =
            Vec::with_capacity(plan.files.len());
        for f in plan.files {
            let opts = one_file(o, &f.path);
            if f.deleted.is_none() && f.equality.is_empty() {
                parts.push((
                    Parquet.scan(cx, &opts, &f.inner, &plan.request)?,
                    None,
                    Vec::new(),
                ));
            } else {
                let need: Vec<usize> = f
                    .equality
                    .iter()
                    .flat_map(|(at, _)| at.iter().copied())
                    .collect();
                let whole = with_equality_columns(&plan.request, &need);
                parts.push((
                    Parquet.scan(cx, &opts, &f.inner, &whole)?,
                    f.deleted,
                    f.equality,
                ));
            }
        }
        let conjuncts = req.conjuncts.clone();
        let columns = req.columns.clone();
        let mut left = req.limit;
        let mut parts = parts.into_iter();
        let mut current: Option<Open> = None;
        Ok(Box::new(std::iter::from_fn(move || {
            loop {
                if left == Some(0) {
                    return None;
                }
                if current.is_none() {
                    let (rows, deleted, equality) = parts.next()?;
                    current = Some(Open {
                        rows,
                        deleted,
                        equality,
                        pos: 0,
                    });
                }
                let o = current.as_mut().expect("opened");
                let mut row = match o.rows.next() {
                    None => {
                        current = None;
                        continue;
                    }
                    Some(Err(e)) => return Some(Err(e)),
                    Some(Ok(r)) => r,
                };
                let filtered = o.deleted.is_some() || !o.equality.is_empty();
                if filtered {
                    let p = o.pos;
                    o.pos += 1;
                    if o.deleted.as_ref().is_some_and(|d| d.contains(&p)) {
                        continue;
                    }
                    if o.equality.iter().any(|(at, keys)| {
                        keys.contains(&at.iter().map(|&i| key(&row[i])).collect::<Vec<_>>())
                    }) {
                        continue;
                    }
                    if !conjuncts.iter().all(|c| matches(c, &row)) {
                        continue;
                    }
                    // Columns read only for the deletes: not returned.
                    if let Some(cs) = &columns {
                        for (i, v) in row.iter_mut().enumerate() {
                            if !cs.contains(&i) {
                                *v = Value::Null;
                            }
                        }
                    }
                }
                if let Some(l) = &mut left {
                    *l -= 1;
                }
                return Some(Ok(row));
            }
        })))
    }

    fn batches(&self, _: &Options) -> bool {
        true
    }

    /// Each data file's row groups as parts — unless a file has deletes
    /// (read as rows then).
    fn scan_columns(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Option<Vec<Part>>> {
        let plan = self.plan(cx, o, cols, req)?;
        if plan
            .files
            .iter()
            .any(|f| f.deleted.is_some() || !f.equality.is_empty())
        {
            return Ok(None);
        }
        let mut out: Vec<Part> = Vec::new();
        for f in plan.files {
            let Some(parts) =
                Parquet.scan_columns(cx, &one_file(o, &f.path), &f.inner, &plan.request)?
            else {
                return Ok(None);
            };
            out.extend(parts);
        }
        Ok(Some(out))
    }
}

/// A file being read as rows.
struct Open {
    rows: Rows,
    deleted: Option<Positions>,
    equality: Vec<Equality>,
    /// The next row's position in the file.
    pos: u64,
}

// ---------------------------------------------------------------------
// The REST catalog
// ---------------------------------------------------------------------

mod rest {
    use super::*;

    /// A table's identifier: its namespace's parts and its name.
    fn identifier(o: &Options) -> Result<(Vec<String>, String)> {
        let id = o
            .get("table")
            .or_else(|| o.get("location"))
            .ok_or_else(|| {
                Error::invalid_parameter(
                    "a REST catalog's table is named: OPTIONS (table 'ns.name')",
                )
            })?;
        let mut parts: Vec<String> = id.split('.').map(str::to_string).collect();
        let name = parts.pop().unwrap_or_default();
        if parts.is_empty() || name.is_empty() || parts.iter().any(String::is_empty) {
            return Err(Error::invalid_parameter(format!(
                "a REST catalog's table is namespace.name, not \"{id}\""
            )));
        }
        Ok((parts, name))
    }

    fn escape(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    /// The table's metadata, as the catalog loads it.
    pub(super) fn load(access: &Access, o: &Options) -> Result<(Json, Option<String>)> {
        let uri = o
            .get("catalog_uri")
            .expect("asked")
            .trim_end_matches('/')
            .to_string();
        let (ns, name) = identifier(o)?;
        let token = token(access, o, &uri)?;
        let mut config = format!("{uri}/v1/config");
        if let Some(w) = o.get("warehouse") {
            config.push_str(&format!("?warehouse={}", escape(w)));
        }
        let c = super::super::http_json::get_json(access, &config, token.as_deref(), None)?;
        let prefix = get(&c, "overrides")
            .and_then(|v| get(v, "prefix"))
            .or_else(|| get(&c, "defaults").and_then(|v| get(v, "prefix")))
            .and_then(text)
            .map(|p| format!("/{}", p.trim_matches('/')))
            .unwrap_or_default();
        let ns: Vec<String> = ns.iter().map(|p| escape(p)).collect();
        let url = format!(
            "{uri}/v1{prefix}/namespaces/{}/tables/{}",
            ns.join("%1F"),
            escape(&name)
        );
        let answer = super::super::http_json::get_json(access, &url, token.as_deref(), None)?;
        let at = get(&answer, "metadata-location")
            .and_then(text)
            .map(str::to_string);
        let meta = get(&answer, "metadata")
            .cloned()
            .ok_or_else(|| Error::invalid_text(format!("{url}: no metadata in the answer")))?;
        Ok((meta, at))
    }

    /// The bearer token: the secret itself, or (`oauth2 'true'`) the one
    /// the catalog's token endpoint gives for the secret's
    /// `client_id:client_secret`.
    fn token(access: &Access, o: &Options, uri: &str) -> Result<Option<String>> {
        let Some(secret) = access.secret.clone() else {
            return Ok(None);
        };
        if !super::super::truthy(o, "oauth2")? {
            return Ok(Some(secret));
        }
        let (id, key) = secret.split_once(':').ok_or_else(|| {
            Error::invalid_parameter("oauth2: the secret is client_id:client_secret")
        })?;
        let scope = o.get("scope").unwrap_or("catalog");
        let body = format!(
            "grant_type=client_credentials&client_id={}&client_secret={}&scope={}",
            escape(id),
            escape(key),
            escape(scope)
        );
        let url = o
            .get("oauth2_uri")
            .map_or(format!("{uri}/v1/oauth/tokens"), str::to_string);
        let answer = super::super::http_json::get_json(access, &url, None, Some(body.as_bytes()))?;
        get(&answer, "access_token")
            .and_then(text)
            .map(|t| Some(t.to_string()))
            .ok_or_else(|| Error::invalid_text(format!("{url}: no access_token in the answer")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(ty: Ty) -> Field {
        Field {
            id: 1,
            name: "c".into(),
            data_type: DataType::Text,
            ty,
            required: false,
        }
    }

    #[test]
    fn single_values_of_each_type() {
        assert_eq!(single(&[1], &field(Ty::Bool)), Some(Value::Bool(true)));
        assert_eq!(
            single(&(-7i32).to_le_bytes(), &field(Ty::Int)),
            Some(Value::Int(-7))
        );
        assert_eq!(
            single(&10_957i32.to_le_bytes(), &field(Ty::Date)),
            Some(Value::Date(0))
        );
        assert_eq!(
            single(&EPOCH_MICROS.to_le_bytes(), &field(Ty::TimestampTz)),
            Some(Value::TimestampTz(0))
        );
        assert_eq!(
            single(b"ab", &field(Ty::String)),
            Some(Value::Text("ab".into()))
        );
        // -1.25 at scale 2: -125, two's complement.
        assert_eq!(
            single(&[0xFF, 0x83], &field(Ty::Decimal(2))),
            Value::Text("-1.25".into()).cast(DataType::Numeric).ok()
        );
        assert_eq!(
            single(&[0x01, 0x00], &field(Ty::Decimal(3))),
            Value::Text("0.256".into()).cast(DataType::Numeric).ok()
        );
    }

    #[test]
    fn types_of_the_schema() {
        let s = Json::parse(
            r#"{"fields":[{"id":1,"name":"id","required":true,"type":"long"},
            {"id":2,"name":"d","required":false,"type":"decimal(9, 2)"},
            {"id":3,"name":"tags","required":false,"type":{"type":"list","element-id":4,"element":"string","element-required":false}},
            {"id":5,"name":"s","required":false,"type":{"type":"struct","fields":[]}}]}"#,
        )
        .unwrap();
        let f = schema_fields(&s).unwrap();
        assert_eq!((f[0].data_type, f[0].required), (DataType::BigInt, true));
        assert_eq!(f[1].ty, Ty::Decimal(2));
        assert_eq!(f[2].data_type, DataType::Text.array_of().unwrap());
        assert_eq!(f[3].data_type, DataType::Text);
    }
}
