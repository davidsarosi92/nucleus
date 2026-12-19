// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Delta Lake tables (PLAN.md §M24.5 Y5): `read_delta('s3://b/t')`, or a
//! foreign table of the `delta` wrapper.  A table is a directory of
//! Parquet files and its log, `_delta_log/`: JSON commits numbered from
//! 0, each a list of actions (`add` a file, `remove` one, `metaData` the
//! schema and partition columns, `protocol` what a reader must know), and
//! from time to time a checkpoint — the actions up to a version folded
//! into Parquet (`_last_checkpoint` names the newest).  Reading a version
//! (`version 'n'`, else the newest) replays the newest checkpoint at or
//! below it and the commits after: the files live then, each with its
//! partition values and its statistics, which decide whether it is opened
//! at all; each is read by the Parquet connector, its partition values as
//! columns, the rows its deletion vector names (a roaring bitmap, inline
//! or in a file of its own) left out.
//!
//! Written from the Delta protocol's specification (`PROTOCOL.md`, the
//! delta-io/delta repository) and the roaring bitmaps' portable format
//! (RoaringFormatSpec); checked against delta-rs (`deltalake` 1.7)
//! reading the same tables.  Not read: tables whose readers need column
//! types widened, variants, or V2 checkpoints (refused, `0A000`).

use std::collections::HashMap;
use std::sync::Arc;

use nucleus_sql::ext::foreign::{
    Columns, Conjunct, Connector, Context, Location, Options, Part, Request, Rows, SourceColumn,
    Support, matches, may_match,
};
use nucleus_sql::ext::{DataType, Error, Result, Value, Vector};

use super::{Access, Json, Parquet, io, location, locations};

/// The `delta` connector.
pub struct Delta;

/// The reader features this reader knows.
const FEATURES: [&str; 5] = [
    "deletionVectors",
    "timestampNtz",
    "columnMapping",
    "vacuumProtocolCheck",
    "domainMetadata",
];

/// Commits replayed at most without a checkpoint (a bound on the work a
/// read may cause).
const MAX_COMMITS: usize = 1_000_000;

/// A column of the table.
#[derive(Clone, Debug, PartialEq)]
struct Field {
    name: String,
    /// Its name in the data files (column mapping's), else the same.
    physical: String,
    ty: DataType,
    nullable: bool,
}

/// A deletion vector: where its bitmap is.
#[derive(Clone, Debug, PartialEq)]
struct Dv {
    storage: String,
    path_or_inline: String,
    offset: Option<u64>,
    size: u64,
}

impl Dv {
    fn of(j: &Json) -> Option<Dv> {
        Some(Dv {
            storage: text(get(j, "storageType")?)?.to_string(),
            path_or_inline: text(get(j, "pathOrInlineDv")?)?.to_string(),
            offset: get(j, "offset").and_then(number).map(|n| n as u64),
            size: get(j, "sizeInBytes").and_then(number)? as u64,
        })
    }

    /// The part of a file's key it makes (`path` with it is another file).
    fn id(&self) -> String {
        format!(
            "{}{}{}",
            self.storage,
            self.path_or_inline,
            self.offset.map(|o| format!("@{o}")).unwrap_or_default()
        )
    }
}

/// A live data file.
#[derive(Clone, Debug, PartialEq)]
struct DataFile {
    /// Its location (the table's root joined).
    location: String,
    partition: Vec<(String, Option<String>)>,
    /// Its `stats` (a JSON document), if written.
    stats: Option<String>,
    dv: Option<Dv>,
}

/// A version of a table.
#[derive(Clone, Debug, PartialEq)]
struct Snapshot {
    fields: Vec<Field>,
    partition_columns: Vec<String>,
    files: Vec<DataFile>,
}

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
        Json::Str(s) => s.parse().ok(),
        _ => None,
    }
}

/// `%xx` escapes undone (a path's in the log is a URI's).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// A Delta type (its JSON form in the schema) as nucleus's: nested ones
/// as JSON text, arrays of primitives as arrays.
fn data_type(t: &Json) -> DataType {
    if let Some(name) = text(t) {
        return match name {
            "string" => DataType::Text,
            "long" => DataType::BigInt,
            "integer" => DataType::Integer,
            "short" | "byte" => DataType::SmallInt,
            "float" => DataType::Real,
            "double" => DataType::Float,
            "boolean" => DataType::Bool,
            "binary" => DataType::Bytea,
            "date" => DataType::Date,
            "timestamp" => DataType::TimestampTz,
            "timestamp_ntz" => DataType::Timestamp,
            d if d.starts_with("decimal") => DataType::Numeric,
            _ => DataType::Text,
        };
    }
    if get(t, "type").and_then(text) == Some("array")
        && let Some(e) = get(t, "elementType")
        && text(e).is_some()
        && let Some(a) = data_type(e).array_of()
    {
        return a;
    }
    DataType::Text
}

/// The schema's top-level fields (`schemaString`, a JSON struct type).
fn fields(schema: &str, mapping: bool) -> Result<Vec<Field>> {
    let doc = Json::parse(schema)
        .map_err(|e| Error::invalid_text(format!("a Delta table's schema: {e}")))?;
    let Some(Json::Array(fs)) = get(&doc, "fields") else {
        return Err(Error::invalid_text("a Delta table's schema has no fields"));
    };
    fs.iter()
        .map(|f| {
            let name = get(f, "name")
                .and_then(text)
                .ok_or_else(|| Error::invalid_text("a Delta schema field without a name"))?;
            let physical = mapping
                .then(|| {
                    get(f, "metadata")
                        .and_then(|m| get(m, "delta.columnMapping.physicalName"))
                        .and_then(text)
                })
                .flatten()
                .unwrap_or(name);
            Ok(Field {
                name: name.to_string(),
                physical: physical.to_string(),
                ty: get(f, "type").map_or(DataType::Text, data_type),
                nullable: !matches!(get(f, "nullable"), Some(Json::Bool(false))),
            })
        })
        .collect()
}

/// The table's root, without a trailing `/`.
fn root(o: &Options) -> Result<String> {
    Ok(location(o)?.trim_end_matches('/').to_string())
}

/// A data file's location: a relative path under the root, else as given.
fn joined(root: &str, path: &str) -> String {
    if path.contains("://") {
        path.to_string()
    } else {
        format!("{root}/{}", unescape(path))
    }
}

/// The whole of a (small) file.
fn read_all(access: &Access, location: &str) -> Result<Vec<u8>> {
    let src = access.open(location)?;
    let len = src.len().map_err(|e| io(location, e))?;
    if len > 1 << 30 {
        return Err(Error::invalid_text(format!(
            "{location}: over 1 GiB, not read as a Delta log's file"
        )));
    }
    src.read_at(0, len as usize).map_err(|e| io(location, e))
}

/// The log's state as actions are replayed.
#[derive(Default)]
struct Replay {
    schema: Option<String>,
    mapping: bool,
    partition_columns: Vec<String>,
    /// Live files by their key (path, deletion vector).
    files: HashMap<String, (usize, Json)>,
    order: usize,
}

impl Replay {
    fn key(add: &Json) -> Option<String> {
        let path = text(get(add, "path")?)?;
        let dv = get(add, "deletionVector").and_then(Dv::of);
        Some(format!(
            "{path}\u{0}{}",
            dv.map(|d| d.id()).unwrap_or_default()
        ))
    }

    /// One action (an object of one field).
    fn apply(&mut self, action: &Json) -> Result<()> {
        if let Some(p) = get(action, "protocol") {
            let reader = get(p, "minReaderVersion").and_then(number).unwrap_or(1);
            if reader > 3 {
                return Err(Error::feature(format!(
                    "a Delta table needing reader version {reader}"
                )));
            }
            if let Some(Json::Array(fs)) = get(p, "readerFeatures") {
                let unknown: Vec<&str> = fs
                    .iter()
                    .filter_map(text)
                    .filter(|f| !FEATURES.contains(f))
                    .collect();
                if !unknown.is_empty() {
                    return Err(Error::feature(format!(
                        "a Delta table needing reader features {}",
                        unknown.join(", ")
                    )));
                }
            }
        }
        if let Some(m) = get(action, "metaData") {
            self.schema = get(m, "schemaString").and_then(text).map(str::to_string);
            self.partition_columns = match get(m, "partitionColumns") {
                Some(Json::Array(cs)) => cs.iter().filter_map(text).map(str::to_string).collect(),
                _ => Vec::new(),
            };
            self.mapping = get(m, "configuration")
                .and_then(|c| get(c, "delta.columnMapping.mode"))
                .and_then(text)
                .is_some_and(|m| m != "none");
        }
        if let Some(a) = get(action, "add")
            && !matches!(a, Json::Null)
        {
            let k =
                Self::key(a).ok_or_else(|| Error::invalid_text("a Delta add without a path"))?;
            self.order += 1;
            self.files.insert(k, (self.order, a.clone()));
        }
        if let Some(r) = get(action, "remove")
            && !matches!(r, Json::Null)
            && let Some(k) = Self::key(r)
        {
            self.files.remove(&k);
        }
        Ok(())
    }
}

/// The versions of the commits under `log`, ascending.
fn commits(access: &Access, log: &str) -> Result<Vec<(u64, String)>> {
    let mut out: Vec<(u64, String)> = access
        .list(&format!("{log}/*.json"))?
        .into_iter()
        .filter_map(|f| {
            let name = f.rsplit('/').next()?;
            let v = name.strip_suffix(".json")?;
            (v.len() == 20 && v.bytes().all(|b| b.is_ascii_digit()))
                .then(|| v.parse().ok().map(|n| (n, f.clone())))
                .flatten()
        })
        .collect();
    out.sort();
    Ok(out)
}

/// The checkpoints under `log`: version and its files (one, or its
/// parts), complete ones only.
fn checkpoints(access: &Access, log: &str) -> Result<Vec<(u64, Vec<String>)>> {
    let mut by: HashMap<(u64, u64), Vec<String>> = HashMap::new();
    for f in access.list(&format!("{log}/*.checkpoint*.parquet"))? {
        let Some(name) = f.rsplit('/').next() else {
            continue;
        };
        let parts: Vec<&str> = name.split('.').collect();
        let Ok(v) = parts[0].parse::<u64>() else {
            continue;
        };
        match parts.as_slice() {
            // `n.checkpoint.parquet`
            [_, "checkpoint", "parquet"] => by.entry((v, 1)).or_default().push(f.clone()),
            // `n.checkpoint.i.k.parquet`
            [_, "checkpoint", _, k, "parquet"] => {
                if let Ok(k) = k.parse::<u64>() {
                    by.entry((v, k)).or_default().push(f.clone());
                }
            }
            _ => {}
        }
    }
    let mut out: Vec<(u64, Vec<String>)> = by
        .into_iter()
        .filter(|((_, k), fs)| fs.len() as u64 == *k)
        .map(|((v, _), mut fs)| {
            fs.sort();
            (v, fs)
        })
        .collect();
    out.sort();
    Ok(out)
}

/// The table at `version` (the newest when `None`).
fn snapshot(access: &Access, o: &Options) -> Result<Snapshot> {
    let root = root(o)?;
    let log = format!("{root}/_delta_log");
    let wanted = o.number("version", 0..=u64::MAX)?;
    let commits = commits(access, &log)?;
    let newest = commits.last().map(|c| c.0);
    let checkpoints = checkpoints(access, &log)?;
    let target = match (wanted, newest, checkpoints.last()) {
        (Some(v), _, _) => v,
        (None, Some(n), Some((c, _))) => n.max(*c),
        (None, Some(n), None) => n,
        (None, None, Some((c, _))) => *c,
        (None, None, None) => {
            return Err(Error::undefined_object(format!(
                "{root} is no Delta table: {log} has no commits"
            )));
        }
    };
    let mut replay = Replay::default();
    let start = match checkpoints.iter().rev().find(|(v, _)| *v <= target) {
        Some((v, files)) => {
            for f in files {
                read_checkpoint(access, f, &mut replay)?;
            }
            *v + 1
        }
        None => 0,
    };
    let mut next = start;
    for (v, f) in commits.iter().filter(|(v, _)| *v >= start && *v <= target) {
        if *v != next {
            return Err(Error::invalid_text(format!(
                "{log}: commit {next} is missing (the log has {v} after it)"
            )));
        }
        let bytes = read_all(access, f)?;
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let action = Json::parse(line).map_err(|e| Error::invalid_text(format!("{f}: {e}")))?;
            replay.apply(&action)?;
        }
        next = v + 1;
        if (next - start) as usize > MAX_COMMITS {
            return Err(Error::feature(format!(
                "{log}: over {MAX_COMMITS} commits since a checkpoint"
            )));
        }
    }
    if next <= target {
        return Err(Error::undefined_object(format!(
            "{root} has no version {target} (its newest is {})",
            next.saturating_sub(1)
        )));
    }
    let schema = replay
        .schema
        .as_deref()
        .ok_or_else(|| Error::invalid_text(format!("{log}: no metaData action")))?;
    let fields = fields(schema, replay.mapping)?;
    let mut files: Vec<(usize, Json)> = replay.files.into_values().collect();
    files.sort_by_key(|f| f.0);
    let files = files
        .into_iter()
        .map(|(_, a)| {
            let path = get(&a, "path").and_then(text).unwrap_or_default();
            let partition = match get(&a, "partitionValues") {
                Some(Json::Object(kv)) => kv
                    .iter()
                    .map(|(k, v)| (k.clone(), text(v).map(str::to_string)))
                    .collect(),
                _ => Vec::new(),
            };
            DataFile {
                location: joined(&root, path),
                partition,
                stats: get(&a, "stats").and_then(text).map(str::to_string),
                dv: get(&a, "deletionVector").and_then(Dv::of),
            }
        })
        .collect();
    Ok(Snapshot {
        fields,
        partition_columns: replay.partition_columns,
        files,
    })
}

/// A checkpoint's actions: its `protocol`, `metaData`, `add` and `remove`
/// columns (structs, read as JSON), a row an action.
fn read_checkpoint(access: &Access, location: &str, replay: &mut Replay) -> Result<()> {
    let f = crate::parquet::ParquetFile::open_at(access.open(location)?, location)
        .map_err(super::bad)?;
    let names = ["protocol", "metaData", "add", "remove"];
    let cols: Vec<(usize, &str)> = names
        .iter()
        .filter_map(|n| {
            f.columns()
                .iter()
                .position(|c| c.name == *n)
                .map(|i| (i, *n))
        })
        .collect();
    let idx: Vec<usize> = cols.iter().map(|c| c.0).collect();
    for rg in 0..f.row_groups().len() {
        let read = f
            .read(rg, &idx)
            .map_err(|e| Error::io(format!("{location}: {}", super::bad(e).message)))?;
        let n = read.first().map_or(0, Vec::len);
        let mut columns: Vec<_> = read.into_iter().map(Vec::into_iter).collect();
        for _ in 0..n {
            for (values, (_, name)) in columns.iter_mut().zip(&cols) {
                let Some(Value::Text(t)) = values.next() else {
                    continue;
                };
                let j =
                    Json::parse(&t).map_err(|e| Error::invalid_text(format!("{location}: {e}")))?;
                replay.apply(&Json::Object(vec![(name.to_string(), j)]))?;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Deletion vectors
// ---------------------------------------------------------------------

const Z85: &[u8; 85] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#";

/// Z85 (ZeroMQ's base 85) decoded: five characters, four bytes.
fn z85(s: &str) -> Result<Vec<u8>> {
    let mut value = [0u8; 256];
    for (i, &c) in Z85.iter().enumerate() {
        value[c as usize] = i as u8 + 1;
    }
    let b = s.as_bytes();
    if !b.len().is_multiple_of(5) {
        return Err(Error::invalid_text(
            "a Z85 text whose length is no multiple of 5",
        ));
    }
    let mut out = Vec::with_capacity(b.len() / 5 * 4);
    for chunk in b.chunks(5) {
        let mut n: u64 = 0;
        for &c in chunk {
            let v = value[c as usize];
            if v == 0 {
                return Err(Error::invalid_text("a character not of Z85"));
            }
            n = n * 85 + u64::from(v - 1);
        }
        if n > u64::from(u32::MAX) {
            return Err(Error::invalid_text("a Z85 group past 32 bits"));
        }
        out.extend_from_slice(&(n as u32).to_be_bytes());
    }
    Ok(out)
}

/// A 32-bit roaring bitmap in the portable format, its values (`hi` the
/// high 32 bits each gets) added to `out`; the bytes it took.
fn roaring32(b: &[u8], hi: u64, out: &mut Vec<u64>) -> Result<usize> {
    let bad = || Error::invalid_text("a deletion vector's bitmap is cut short");
    let u16_at = |i: usize| -> Result<u16> {
        Ok(u16::from_le_bytes(
            b.get(i..i + 2).ok_or_else(bad)?.try_into().expect("2"),
        ))
    };
    let u32_at = |i: usize| -> Result<u32> {
        Ok(u32::from_le_bytes(
            b.get(i..i + 4).ok_or_else(bad)?.try_into().expect("4"),
        ))
    };
    let cookie = u32_at(0)?;
    let (n, mut at, runs): (usize, usize, Option<Vec<u8>>) = if cookie & 0xFFFF == 12347 {
        let n = (cookie >> 16) as usize + 1;
        let bytes = n.div_ceil(8);
        let runs = b.get(4..4 + bytes).ok_or_else(bad)?.to_vec();
        (n, 4 + bytes, Some(runs))
    } else if cookie == 12346 {
        (u32_at(4)? as usize, 8, None)
    } else {
        return Err(Error::invalid_text(
            "a deletion vector's bitmap of an unknown format",
        ));
    };
    if n > 65_536 {
        return Err(Error::invalid_text(
            "a roaring bitmap of too many containers",
        ));
    }
    let mut keys = Vec::with_capacity(n);
    for i in 0..n {
        keys.push((u16_at(at + 4 * i)?, u32::from(u16_at(at + 4 * i + 2)?) + 1));
    }
    at += 4 * n;
    // The offsets: there without runs, or with runs from 4 containers.
    if runs.is_none() || n >= 4 {
        at += 4 * n;
    }
    for (i, (key, card)) in keys.into_iter().enumerate() {
        let base = hi | (u64::from(key) << 16);
        let is_run = runs
            .as_ref()
            .is_some_and(|r| r[i / 8] & (1 << (i % 8)) != 0);
        if is_run {
            let k = u16_at(at)? as usize;
            at += 2;
            for j in 0..k {
                let start = u16_at(at + 4 * j)?;
                let len = u16_at(at + 4 * j + 2)?;
                for v in u32::from(start)..=u32::from(start) + u32::from(len) {
                    out.push(base | u64::from(v));
                }
            }
            at += 4 * k;
        } else if card <= 4096 {
            for j in 0..card as usize {
                out.push(base | u64::from(u16_at(at + 2 * j)?));
            }
            at += 2 * card as usize;
        } else {
            let words = b.get(at..at + 8192).ok_or_else(bad)?;
            for (w, chunk) in words.chunks(8).enumerate() {
                let mut word = u64::from_le_bytes(chunk.try_into().expect("8"));
                while word != 0 {
                    let t = word.trailing_zeros() as u64;
                    out.push(base | (w as u64 * 64 + t));
                    word &= word - 1;
                }
            }
            at += 8192;
        }
    }
    Ok(at)
}

/// The magic number a deletion vector's bitmap starts with.
const DV_MAGIC: u32 = 1_681_511_377;

/// A deletion vector's serialized bitmap (its magic, then the 64-bit
/// portable form: a count of 32-bit bitmaps, each its high half and
/// itself): the row positions, ascending.
fn positions(b: &[u8]) -> Result<Vec<u64>> {
    let bad = || Error::invalid_text("a deletion vector cut short");
    if b.len() < 12 || u32::from_le_bytes(b[0..4].try_into().expect("4")) != DV_MAGIC {
        return Err(Error::invalid_text(
            "a deletion vector without its magic number",
        ));
    }
    let n = u64::from_le_bytes(b[4..12].try_into().expect("8"));
    let mut at = 12;
    let mut out = Vec::new();
    for _ in 0..n {
        let hi = u32::from_le_bytes(b.get(at..at + 4).ok_or_else(bad)?.try_into().expect("4"));
        at += 4;
        at += roaring32(&b[at..], u64::from(hi) << 32, &mut out)?;
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// A UUID's text from its 16 bytes.
fn uuid_text(b: &[u8]) -> String {
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// The rows a file's deletion vector deletes.
fn deleted(access: &Access, root: &str, dv: &Dv) -> Result<Vec<u64>> {
    let data = match dv.storage.as_str() {
        "i" => {
            let mut d = z85(&dv.path_or_inline)?;
            d.truncate(dv.size as usize);
            d
        }
        "u" | "p" => {
            let file = if dv.storage == "p" {
                dv.path_or_inline.clone()
            } else {
                // A prefix (directories), then the UUID's 20 characters.
                let s = &dv.path_or_inline;
                if s.len() < 20 {
                    return Err(Error::invalid_text(
                        "a deletion vector's file id is too short",
                    ));
                }
                let (prefix, id) = s.split_at(s.len() - 20);
                let uuid = uuid_text(&z85(id)?);
                if prefix.is_empty() {
                    format!("{root}/deletion_vector_{uuid}.bin")
                } else {
                    format!("{root}/{prefix}/deletion_vector_{uuid}.bin")
                }
            };
            let src = access.open(&file)?;
            let offset = dv.offset.unwrap_or(1);
            // Its size (4 bytes, big-endian), the bitmap, its CRC-32.
            let b = src
                .read_at(offset, dv.size as usize + 8)
                .map_err(|e| io(&file, e))?;
            if b.len() < dv.size as usize + 8 {
                return Err(Error::invalid_text(format!(
                    "{file}: a deletion vector cut short"
                )));
            }
            let size = u32::from_be_bytes(b[0..4].try_into().expect("4")) as usize;
            if size != dv.size as usize {
                return Err(Error::invalid_text(format!(
                    "{file}: a deletion vector of {size} bytes, the log says {}",
                    dv.size
                )));
            }
            let data = b[4..4 + size].to_vec();
            let crc = u32::from_be_bytes(b[4 + size..8 + size].try_into().expect("4"));
            if crate::codec::deflate::crc32(&data) != crc {
                return Err(Error::invalid_text(format!(
                    "{file}: a deletion vector whose checksum does not match"
                )));
            }
            data
        }
        s => {
            return Err(Error::invalid_text(format!(
                "a deletion vector stored as \"{s}\""
            )));
        }
    };
    positions(&data)
}

// ---------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------

/// Where a column of the read comes from.
#[derive(Clone, Debug, PartialEq)]
enum From {
    /// The data file's (its position among the inner columns).
    File(usize),
    /// The file's partition value.
    Partition,
}

/// A read planned: the files to open, with their partition values.
struct Plan {
    files: Vec<(DataFile, Vec<Value>)>,
    from: Vec<From>,
    /// The data files' columns (physical names).
    inner: Vec<SourceColumn>,
    /// What each file is asked (without a deletion vector).
    request: Request,
    /// The conjuncts on file columns, over the inner columns (checked here
    /// on a file with a deletion vector, read whole).
    inner_conjuncts: Vec<Conjunct>,
    root: String,
}

/// A statistic's JSON value as one of `ty` (`None`: not usable).
fn stat(j: Option<&Json>, ty: DataType) -> Option<Value> {
    // A timestamp's statistics are cut to milliseconds (its maximum then
    // below the values): not used.
    if matches!(ty, DataType::Timestamp | DataType::TimestampTz) {
        return None;
    }
    let t = match j? {
        Json::Str(s) => {
            // A string's statistics may be cut short (its maximum then
            // below the values): not used.
            if ty == DataType::Text && s.chars().count() >= 32 {
                return None;
            }
            s.clone()
        }
        Json::Number(n) => n.clone(),
        Json::Bool(b) => b.to_string(),
        _ => return None,
    };
    Value::Text(t).cast(ty).ok()
}

/// Whether a file's statistics allow a row of it to match `c` (over the
/// table's columns).
fn may(stats: &Json, fields: &[Field], cols: &[SourceColumn], c: &Conjunct) -> bool {
    let col = &cols[c.column()];
    let Some(f) = fields.iter().find(|f| f.name == col.name) else {
        return true;
    };
    let rows = get(stats, "numRecords").and_then(number);
    let min = stat(
        get(stats, "minValues").and_then(|m| get(m, &f.physical)),
        col.ty,
    );
    let max = stat(
        get(stats, "maxValues").and_then(|m| get(m, &f.physical)),
        col.ty,
    );
    let nulls = get(stats, "nullCount")
        .and_then(|m| get(m, &f.physical))
        .and_then(number)
        .map(|n| n as u64);
    let Some(rows) = rows else { return true };
    may_match(
        c,
        &min.unwrap_or(Value::Null),
        &max.unwrap_or(Value::Null),
        nulls,
        rows as u64,
    )
}

/// `o` reading the data file `file` alone.
fn one_file(o: &Options, file: &str) -> Options {
    let mut v: Vec<(String, String)> =
        o.0.iter()
            .filter(|(k, _)| !matches!(k.as_str(), "location" | "filename" | "url" | "version"))
            .cloned()
            .collect();
    v.push(("location".into(), file.into()));
    Options(v)
}

impl Delta {
    fn plan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Plan> {
        let access = Access::new(cx, o);
        let snap = snapshot(&access, o)?;
        let mut from = Vec::with_capacity(cols.len());
        let mut inner = Vec::new();
        for c in cols {
            if snap.partition_columns.contains(&c.name) {
                from.push(From::Partition);
            } else {
                let physical = snap
                    .fields
                    .iter()
                    .find(|f| f.name == c.name)
                    .map_or(c.name.clone(), |f| f.physical.clone());
                from.push(From::File(inner.len()));
                inner.push(SourceColumn {
                    name: physical,
                    ty: c.ty,
                    nullable: c.nullable,
                });
            }
        }
        let file_col = |i: usize| match from[i] {
            From::File(j) => Some(j),
            From::Partition => None,
        };
        let inner_conjuncts: Vec<Conjunct> = req
            .conjuncts
            .iter()
            .filter_map(|c| file_col(c.column()).map(|j| moved(c, j)))
            .collect();
        let mut files = Vec::with_capacity(snap.files.len());
        for f in snap.files {
            let mut vals = Vec::with_capacity(cols.len());
            for (c, src) in cols.iter().zip(&from) {
                let v = match src {
                    From::File(_) => Value::Null,
                    From::Partition => {
                        // Spark's and Delta's partition values are kept
                        // as text; an empty one is NULL.
                        // Keyed by the physical name (column mapping's).
                        let key = snap
                            .fields
                            .iter()
                            .find(|x| x.name == c.name)
                            .map_or(c.name.as_str(), |x| x.physical.as_str());
                        match f.partition.iter().find(|(k, _)| k == key) {
                            Some((_, Some(t))) if !t.is_empty() => {
                                Value::Text(t.clone()).cast(c.ty).map_err(|e| {
                                    Error::invalid_text(format!(
                                        "{}: the partition value {}={t}: {}",
                                        f.location, c.name, e.message
                                    ))
                                })?
                            }
                            _ => Value::Null,
                        }
                    }
                };
                vals.push(v);
            }
            let by_partition = req
                .conjuncts
                .iter()
                .filter(|c| from[c.column()] == From::Partition)
                .all(|c| matches(c, &vals));
            let stats = f.stats.as_deref().and_then(|s| Json::parse(s).ok());
            let by_stats = stats.as_ref().is_none_or(|s| {
                req.conjuncts
                    .iter()
                    .filter(|c| matches!(from[c.column()], From::File(_)))
                    .all(|c| may(s, &snap.fields, cols, c))
            });
            if by_partition && by_stats {
                files.push((f, vals));
            }
        }
        let request = Request {
            columns: req
                .columns
                .as_ref()
                .map(|cs| cs.iter().filter_map(|&i| file_col(i)).collect()),
            conjuncts: inner_conjuncts.clone(),
            limit: req.limit,
            ..Request::default()
        };
        Ok(Plan {
            files,
            from,
            inner,
            request,
            inner_conjuncts,
            root: root(o)?,
        })
    }
}

/// A conjunct on another column.
fn moved(c: &Conjunct, to: usize) -> Conjunct {
    let mut c = c.clone();
    match &mut c {
        Conjunct::Compare { column, .. }
        | Conjunct::IsNull { column, .. }
        | Conjunct::In { column, .. }
        | Conjunct::Like { column, .. }
        | Conjunct::Bloom { column, .. } => *column = to,
    }
    c
}

/// A file being read as rows: its rows, its partition values, the
/// positions its deletion vector deletes, the next row's position and
/// the next deleted position's index.
type Open = (Rows, Vec<Value>, Option<Vec<u64>>, u64, usize);

impl Connector for Delta {
    fn name(&self) -> &str {
        "delta"
    }

    fn check(&self, o: &Options) -> Result<()> {
        o.number("version", 0..=u64::MAX)?;
        Ok(())
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        locations(o)
    }

    /// Exact: a partition's condition decides each file here, any other
    /// the Parquet connector's (or this one's on a file with deleted rows).
    fn bid(&self, _: &Options, _: &[SourceColumn], _: &Conjunct) -> Support {
        Support::Exact
    }

    /// The table's columns at the version read, in the schema's order.
    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let snap = snapshot(&Access::new(cx, o), o)?;
        Ok(snap
            .fields
            .into_iter()
            .map(|f| SourceColumn {
                name: f.name,
                ty: f.ty,
                nullable: f.nullable,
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
        let access = Access::new(cx, o);
        // A file with deleted rows: read whole, in order (its positions),
        // its conjuncts checked here.
        let whole = Request {
            columns: plan.request.columns.as_ref().map(|cs| {
                let mut cs: Vec<usize> = cs
                    .iter()
                    .copied()
                    .chain(plan.inner_conjuncts.iter().map(|c| c.column()))
                    .collect();
                cs.sort_unstable();
                cs.dedup();
                cs
            }),
            ..Request::default()
        };
        let mut parts: Vec<(Rows, Vec<Value>, Option<Vec<u64>>)> = Vec::new();
        for (f, vals) in plan.files {
            let opts = one_file(o, &f.location);
            match &f.dv {
                None => parts.push((
                    Parquet.scan(cx, &opts, &plan.inner, &plan.request)?,
                    vals,
                    None,
                )),
                Some(dv) => {
                    let gone = deleted(&access, &plan.root, dv)?;
                    parts.push((
                        Parquet.scan(cx, &opts, &plan.inner, &whole)?,
                        vals,
                        Some(gone),
                    ));
                }
            }
        }
        let from: Arc<[From]> = plan.from.into();
        let conjuncts = plan.inner_conjuncts;
        let mut left = req.limit;
        let mut parts = parts.into_iter();
        let mut current: Option<Open> = None;
        Ok(Box::new(std::iter::from_fn(move || {
            loop {
                if left == Some(0) {
                    return None;
                }
                if current.is_none() {
                    let (rows, vals, gone) = parts.next()?;
                    current = Some((rows, vals, gone, 0, 0));
                }
                let (rows, vals, gone, pos, at) = current.as_mut().expect("opened");
                let mut inner = match rows.next() {
                    None => {
                        current = None;
                        continue;
                    }
                    Some(Err(e)) => return Some(Err(e)),
                    Some(Ok(r)) => r,
                };
                if let Some(gone) = gone {
                    let p = *pos;
                    *pos += 1;
                    while *at < gone.len() && gone[*at] < p {
                        *at += 1;
                    }
                    if *at < gone.len() && gone[*at] == p {
                        continue;
                    }
                    if !conjuncts.iter().all(|c| matches(c, &inner)) {
                        continue;
                    }
                }
                let row = from
                    .iter()
                    .zip(vals.iter())
                    .map(|(src, v)| match src {
                        From::File(j) => std::mem::replace(&mut inner[*j], Value::Null),
                        From::Partition => v.clone(),
                    })
                    .collect();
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

    /// Each file's row groups (Parquet's parts), its partition values as
    /// constants — unless a file has deleted rows (read as rows then).
    fn scan_columns(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Option<Vec<Part>>> {
        let plan = self.plan(cx, o, cols, req)?;
        if plan.files.iter().any(|(f, _)| f.dv.is_some()) {
            return Ok(None);
        }
        let from: Arc<[From]> = plan.from.into();
        let mut out: Vec<Part> = Vec::new();
        for (f, vals) in plan.files {
            let Some(parts) =
                Parquet.scan_columns(cx, &one_file(o, &f.location), &plan.inner, &plan.request)?
            else {
                return Ok(None);
            };
            let vals: Arc<[Value]> = vals.into();
            for p in parts {
                let from = from.clone();
                let vals = vals.clone();
                out.push(Box::new(p.map(move |c| {
                    c.map(|mut c: Columns| {
                        let vectors = from
                            .iter()
                            .zip(vals.iter())
                            .map(|(src, v)| match src {
                                From::File(j) => std::mem::replace(
                                    &mut c.vectors[*j],
                                    Vector::Const(Value::Null),
                                ),
                                From::Partition => Vector::Const(v.clone()),
                            })
                            .collect();
                        Columns {
                            len: c.len,
                            vectors,
                            sel: c.sel,
                        }
                    })
                })));
            }
        }
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn z85_decodes_its_known_answer() {
        // ZeroMQ's RFC 32 example: "HelloWorld" for these 8 bytes.
        assert_eq!(
            z85("HelloWorld").unwrap(),
            vec![0x86, 0x4F, 0xD2, 0x6F, 0xB5, 0x59, 0xF7, 0x5B]
        );
        assert!(z85("Hell").is_err());
        assert!(z85("Hell~").is_err());
    }

    #[test]
    fn roaring_containers_of_each_kind() {
        // No runs: two array containers, keys 0 and 1.
        let mut b = Vec::new();
        b.extend_from_slice(&12346u32.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes());
        for (k, card) in [(0u16, 2u16), (1, 1)] {
            b.extend_from_slice(&k.to_le_bytes());
            b.extend_from_slice(&(card - 1).to_le_bytes());
        }
        b.extend_from_slice(&[0; 8]); // offsets
        for v in [3u16, 9, 4] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        let mut out = Vec::new();
        let used = roaring32(&b, 0, &mut out).unwrap();
        assert_eq!(used, b.len());
        assert_eq!(out, vec![3, 9, 65_536 + 4]);
        // Runs: one container, a run 10..=12 (no offsets under 4).
        let mut r = Vec::new();
        r.extend_from_slice(&(12347u32).to_le_bytes());
        r.push(1);
        r.extend_from_slice(&0u16.to_le_bytes());
        r.extend_from_slice(&2u16.to_le_bytes());
        r.extend_from_slice(&1u16.to_le_bytes());
        r.extend_from_slice(&10u16.to_le_bytes());
        r.extend_from_slice(&2u16.to_le_bytes());
        let mut out = Vec::new();
        roaring32(&r, 5 << 32, &mut out).unwrap();
        assert_eq!(out, vec![(5 << 32) + 10, (5 << 32) + 11, (5 << 32) + 12]);
        // A bitmap container (over 4096 values).
        let mut m = Vec::new();
        m.extend_from_slice(&12346u32.to_le_bytes());
        m.extend_from_slice(&1u32.to_le_bytes());
        m.extend_from_slice(&0u16.to_le_bytes());
        m.extend_from_slice(&(5000u16 - 1).to_le_bytes());
        m.extend_from_slice(&[0; 4]);
        let mut words = vec![0u8; 8192];
        for v in 0..5000usize {
            words[v / 8] |= 1 << (v % 8);
        }
        m.extend_from_slice(&words);
        let mut out = Vec::new();
        roaring32(&m, 0, &mut out).unwrap();
        assert_eq!(out.len(), 5000);
        assert_eq!(out[4999], 4999);
    }

    #[test]
    fn types_of_the_schema() {
        let f = fields(
            r#"{"type":"struct","fields":[
                {"name":"id","type":"long","nullable":false,"metadata":{}},
                {"name":"d","type":"decimal(10,2)","nullable":true,"metadata":{}},
                {"name":"tags","type":{"type":"array","elementType":"string","containsNull":true},"nullable":true,"metadata":{}},
                {"name":"s","type":{"type":"struct","fields":[]},"nullable":true,
                 "metadata":{"delta.columnMapping.physicalName":"col-1"}}]}"#,
            true,
        )
        .unwrap();
        assert_eq!(f[0].ty, DataType::BigInt);
        assert!(!f[0].nullable);
        assert_eq!(f[1].ty, DataType::Numeric);
        assert_eq!(f[2].ty, DataType::Text.array_of().unwrap());
        assert_eq!((f[3].ty, f[3].physical.as_str()), (DataType::Text, "col-1"));
    }
}
