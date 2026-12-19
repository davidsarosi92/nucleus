// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Avro object container files (PLAN.md §M24.5 Y6): a file's header —
//! its magic, its metadata (the writer's schema, its codec), its sync
//! marker — then blocks of records, each block compressed by the codec
//! (`null`, `deflate`, `snappy`, `zstandard`) and ended by the marker.
//! Records are decoded by the writer's schema into [`Datum`]s: what
//! Iceberg's manifests and manifest lists need, and what a reader of
//! Avro files would.
//!
//! Written from the Apache Avro specification (1.11: "Object Container
//! Files", "Binary Encoding", "Schema Declaration"); no implementation's
//! code read.  Every length is checked against the bytes there are, a
//! schema's nesting and a block's count bounded.

use crate::codec::{deflate, snappy};
use crate::{Result, corrupt, unsupported};

/// The magic an object container file starts with.
const MAGIC: &[u8; 4] = b"Obj\x01";
/// A schema nested deeper is refused.
const MAX_DEPTH: usize = 64;
/// A block of more records, or of more bytes once decompressed, is refused.
const MAX_BLOCK: u64 = 1 << 30;

/// A decoded value.
#[derive(Clone, Debug, PartialEq)]
pub enum Datum {
    /// `null`.
    Null,
    /// `boolean`.
    Bool(bool),
    /// `int` and `long`.
    Long(i64),
    /// `float`.
    Float(f32),
    /// `double`.
    Double(f64),
    /// `bytes` and `fixed`.
    Bytes(Vec<u8>),
    /// `string`.
    Str(String),
    /// A record's fields, by name, in the schema's order.
    Record(Vec<(String, Datum)>),
    /// An enum's symbol.
    Enum(String),
    /// An array's items.
    Array(Vec<Datum>),
    /// A map's entries, in the file's order.
    Map(Vec<(String, Datum)>),
}

impl Datum {
    /// A record's field (`None` when absent or not a record).
    pub fn get(&self, name: &str) -> Option<&Datum> {
        match self {
            Datum::Record(f) => f.iter().find(|(n, _)| n == name).map(|(_, v)| v),
            _ => None,
        }
    }

    /// An `int`'s or a `long`'s value.
    pub fn long(&self) -> Option<i64> {
        match self {
            Datum::Long(v) => Some(*v),
            _ => None,
        }
    }

    /// A string's text.
    pub fn str(&self) -> Option<&str> {
        match self {
            Datum::Str(s) => Some(s),
            _ => None,
        }
    }

    /// A `bytes`' or a `fixed`'s bytes.
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Datum::Bytes(b) => Some(b),
            _ => None,
        }
    }
}

/// A schema, its named types resolved (an arena: nodes refer by index).
#[derive(Clone, Debug)]
pub struct Schema {
    nodes: Vec<Node>,
    root: usize,
}

#[derive(Clone, Debug)]
enum Node {
    Null,
    Bool,
    Int,
    Long,
    Float,
    Double,
    Bytes,
    Str,
    Fixed(usize),
    Enum(Vec<String>),
    Array(usize),
    Map(usize),
    Union(Vec<usize>),
    Record(Vec<(String, usize)>),
    /// A named type referred to before its definition ends (a recursive
    /// record): resolved to the node it names.
    Ref(usize),
}

/// The bits of JSON a schema is written in.
use crate::connect::Json;

impl Schema {
    /// The schema of its JSON text.
    pub fn parse(text: &str) -> Result<Schema> {
        let doc = Json::parse(text).map_err(|e| corrupt(format!("an Avro schema: {e}")))?;
        let mut b = Builder {
            nodes: Vec::new(),
            names: Vec::new(),
        };
        let root = b.node(&doc, "", 0)?;
        Ok(Schema {
            nodes: b.nodes,
            root,
        })
    }

    /// One value of the root type decoded from `r`.
    fn read(&self, r: &mut Bytes<'_>) -> Result<Datum> {
        self.read_node(self.root, r, 0)
    }

    fn read_node(&self, n: usize, r: &mut Bytes<'_>, depth: usize) -> Result<Datum> {
        if depth > MAX_DEPTH {
            return Err(corrupt("an Avro value nested too deeply"));
        }
        Ok(match &self.nodes[n] {
            Node::Null => Datum::Null,
            Node::Bool => Datum::Bool(r.byte()? != 0),
            Node::Int | Node::Long => Datum::Long(r.long()?),
            Node::Float => Datum::Float(f32::from_le_bytes(r.take(4)?.try_into().expect("4"))),
            Node::Double => Datum::Double(f64::from_le_bytes(r.take(8)?.try_into().expect("8"))),
            Node::Bytes => {
                let n = r.len()?;
                Datum::Bytes(r.take(n)?.to_vec())
            }
            Node::Str => {
                let n = r.len()?;
                Datum::Str(
                    String::from_utf8(r.take(n)?.to_vec())
                        .map_err(|_| corrupt("an Avro string that is not UTF-8"))?,
                )
            }
            Node::Fixed(size) => Datum::Bytes(r.take(*size)?.to_vec()),
            Node::Enum(symbols) => {
                let i = r.long()?;
                Datum::Enum(
                    usize::try_from(i)
                        .ok()
                        .and_then(|i| symbols.get(i))
                        .ok_or_else(|| corrupt("an Avro enum's index out of range"))?
                        .clone(),
                )
            }
            Node::Array(item) => {
                let mut out = Vec::new();
                r.blocks(|r| {
                    out.push(self.read_node(*item, r, depth + 1)?);
                    Ok(())
                })?;
                Datum::Array(out)
            }
            Node::Map(value) => {
                let mut out = Vec::new();
                r.blocks(|r| {
                    let n = r.len()?;
                    let k = String::from_utf8(r.take(n)?.to_vec())
                        .map_err(|_| corrupt("an Avro map key that is not UTF-8"))?;
                    out.push((k, self.read_node(*value, r, depth + 1)?));
                    Ok(())
                })?;
                Datum::Map(out)
            }
            Node::Union(branches) => {
                let i = r.long()?;
                let b = usize::try_from(i)
                    .ok()
                    .and_then(|i| branches.get(i))
                    .ok_or_else(|| corrupt("an Avro union's branch out of range"))?;
                self.read_node(*b, r, depth + 1)?
            }
            Node::Record(fields) => {
                let mut out = Vec::with_capacity(fields.len());
                for (name, t) in fields {
                    out.push((name.clone(), self.read_node(*t, r, depth + 1)?));
                }
                Datum::Record(out)
            }
            Node::Ref(to) => self.read_node(*to, r, depth + 1)?,
        })
    }
}

struct Builder {
    nodes: Vec<Node>,
    /// Named types' full names and their nodes.
    names: Vec<(String, usize)>,
}

impl Builder {
    fn push(&mut self, n: Node) -> usize {
        self.nodes.push(n);
        self.nodes.len() - 1
    }

    /// A name's full name in `space`.
    fn full(name: &str, space: &str) -> String {
        if name.contains('.') || space.is_empty() {
            name.to_string()
        } else {
            format!("{space}.{name}")
        }
    }

    fn node(&mut self, j: &Json, space: &str, depth: usize) -> Result<usize> {
        if depth > MAX_DEPTH {
            return Err(corrupt("an Avro schema nested too deeply"));
        }
        match j {
            Json::Str(name) => self.named(name, space),
            Json::Array(branches) => {
                let mut bs = Vec::with_capacity(branches.len());
                for b in branches {
                    bs.push(self.node(b, space, depth + 1)?);
                }
                Ok(self.push(Node::Union(bs)))
            }
            Json::Object(_) => {
                let ty =
                    field(j, "type").ok_or_else(|| corrupt("an Avro schema without a type"))?;
                let kind = match ty {
                    Json::Str(s) => s.as_str(),
                    // `{"type": {...}}`: the inner schema.
                    other => return self.node(other, space, depth + 1),
                };
                let name = field(j, "name").and_then(text);
                let space = field(j, "namespace")
                    .and_then(text)
                    .map_or(space.to_string(), str::to_string);
                match kind {
                    "record" | "error" => {
                        let full = Self::full(name.unwrap_or(""), &space);
                        // Reserved before its fields: they may refer to it.
                        let at = self.push(Node::Record(Vec::new()));
                        self.names.push((full.clone(), at));
                        let space = full
                            .rsplit_once('.')
                            .map_or(String::new(), |(s, _)| s.into());
                        let Some(Json::Array(fs)) = field(j, "fields") else {
                            return Err(corrupt("an Avro record without fields"));
                        };
                        let mut fields = Vec::with_capacity(fs.len());
                        for f in fs {
                            let n = field(f, "name")
                                .and_then(text)
                                .ok_or_else(|| corrupt("an Avro field without a name"))?;
                            let t = field(f, "type")
                                .ok_or_else(|| corrupt("an Avro field without a type"))?;
                            fields.push((n.to_string(), self.node(t, &space, depth + 1)?));
                        }
                        self.nodes[at] = Node::Record(fields);
                        Ok(at)
                    }
                    "enum" => {
                        let Some(Json::Array(ss)) = field(j, "symbols") else {
                            return Err(corrupt("an Avro enum without symbols"));
                        };
                        let at = self.push(Node::Enum(
                            ss.iter().filter_map(text).map(Into::into).collect(),
                        ));
                        self.names
                            .push((Self::full(name.unwrap_or(""), &space), at));
                        Ok(at)
                    }
                    "fixed" => {
                        let size = match field(j, "size") {
                            Some(Json::Number(n)) => n.parse::<usize>().ok(),
                            _ => None,
                        }
                        .filter(|&s| s <= 1 << 20)
                        .ok_or_else(|| corrupt("an Avro fixed without its size"))?;
                        let at = self.push(Node::Fixed(size));
                        self.names
                            .push((Self::full(name.unwrap_or(""), &space), at));
                        Ok(at)
                    }
                    "array" => {
                        let items = field(j, "items")
                            .ok_or_else(|| corrupt("an Avro array without items"))?;
                        let i = self.node(items, &space, depth + 1)?;
                        Ok(self.push(Node::Array(i)))
                    }
                    "map" => {
                        let values = field(j, "values")
                            .ok_or_else(|| corrupt("an Avro map without values"))?;
                        let v = self.node(values, &space, depth + 1)?;
                        Ok(self.push(Node::Map(v)))
                    }
                    // A primitive, maybe with a logical type: its
                    // representation is the primitive's.
                    other => self.named(other, &space),
                }
            }
            _ => Err(corrupt("an Avro schema of an unknown form")),
        }
    }

    fn named(&mut self, name: &str, space: &str) -> Result<usize> {
        let prim = match name {
            "null" => Some(Node::Null),
            "boolean" => Some(Node::Bool),
            "int" => Some(Node::Int),
            "long" => Some(Node::Long),
            "float" => Some(Node::Float),
            "double" => Some(Node::Double),
            "bytes" => Some(Node::Bytes),
            "string" => Some(Node::Str),
            _ => None,
        };
        if let Some(p) = prim {
            return Ok(self.push(p));
        }
        let full = Self::full(name, space);
        let at = self
            .names
            .iter()
            .rev()
            .find(|(n, _)| *n == full || *n == name)
            .map(|(_, at)| *at)
            .ok_or_else(|| corrupt(format!("an Avro schema naming {name}, not defined")))?;
        Ok(self.push(Node::Ref(at)))
    }
}

fn field<'a>(j: &'a Json, k: &str) -> Option<&'a Json> {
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

/// A cursor over bytes, Avro's primitives read from it.
struct Bytes<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Bytes<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&e| e <= self.b.len())
            .ok_or_else(|| corrupt("an Avro value cut short"))?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// A zig-zag varint.
    fn long(&mut self) -> Result<i64> {
        let mut v: u64 = 0;
        for i in 0..10 {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Ok((v >> 1) as i64 ^ -((v & 1) as i64));
            }
        }
        Err(corrupt("an Avro varint over 10 bytes"))
    }

    /// A length: not negative, not past the bytes left.
    fn len(&mut self) -> Result<usize> {
        let n = self.long()?;
        usize::try_from(n)
            .ok()
            .filter(|&n| n <= self.b.len() - self.at)
            .ok_or_else(|| corrupt("an Avro length past its bytes"))
    }

    /// An array's or a map's blocks: `item` once an item.
    fn blocks(&mut self, mut item: impl FnMut(&mut Self) -> Result<()>) -> Result<()> {
        loop {
            let mut n = self.long()?;
            if n == 0 {
                return Ok(());
            }
            if n < 0 {
                // A negative count: its size in bytes follows.
                n = n
                    .checked_neg()
                    .ok_or_else(|| corrupt("an Avro block count"))?;
                self.long()?;
            }
            // Each item takes a byte at least, but a null takes none:
            // bounded by the block's limit instead.
            if n as u64 > MAX_BLOCK {
                return Err(corrupt("an Avro block of too many items"));
            }
            for _ in 0..n {
                item(self)?;
            }
        }
    }
}

/// An object container file, read whole: its schema and its records.
pub struct File {
    /// The writer's schema.
    pub schema: Schema,
    /// The header's metadata (`avro.schema`, `avro.codec`, a writer's own
    /// keys — Iceberg's `partition-spec`, `format-version`, …).
    pub metadata: Vec<(String, Vec<u8>)>,
    data: Vec<u8>,
    sync: [u8; 16],
    start: usize,
    codec: String,
}

impl File {
    /// The file of `bytes`: its header read and checked.
    pub fn parse(bytes: Vec<u8>) -> Result<File> {
        let mut r = Bytes { b: &bytes, at: 0 };
        if r.take(4)? != MAGIC {
            return Err(corrupt("not an Avro object container file"));
        }
        let mut metadata = Vec::new();
        r.blocks(|r| {
            let n = r.len()?;
            let k = String::from_utf8(r.take(n)?.to_vec())
                .map_err(|_| corrupt("an Avro metadata key that is not UTF-8"))?;
            let n = r.len()?;
            metadata.push((k, r.take(n)?.to_vec()));
            Ok(())
        })?;
        let sync: [u8; 16] = r.take(16)?.try_into().expect("16");
        let start = r.at;
        let meta = |k: &str| {
            metadata
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        let schema_text =
            meta("avro.schema").ok_or_else(|| corrupt("an Avro file without its schema"))?;
        let schema = Schema::parse(
            std::str::from_utf8(&schema_text).map_err(|_| corrupt("an Avro schema not UTF-8"))?,
        )?;
        let codec = meta("avro.codec")
            .map(|c| String::from_utf8_lossy(&c).into_owned())
            .unwrap_or_else(|| "null".into());
        if !matches!(codec.as_str(), "null" | "deflate" | "snappy" | "zstandard") {
            return Err(unsupported(format!(
                "the Avro codec {codec} (null, deflate, snappy and zstandard are)"
            )));
        }
        Ok(File {
            schema,
            metadata,
            data: bytes,
            sync,
            start,
            codec,
        })
    }

    /// A metadata value as text.
    pub fn meta(&self, k: &str) -> Option<String> {
        self.metadata
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| String::from_utf8_lossy(v).into_owned())
    }

    /// Every record, block by block.
    pub fn records(&self) -> Result<Vec<Datum>> {
        let mut r = Bytes {
            b: &self.data,
            at: self.start,
        };
        let mut out = Vec::new();
        while r.at < self.data.len() {
            let count = r.long()?;
            let size = r.long()?;
            let (Ok(count), Ok(size)) = (u64::try_from(count), usize::try_from(size)) else {
                return Err(corrupt("an Avro block of a negative size"));
            };
            if count > MAX_BLOCK {
                return Err(corrupt("an Avro block of too many records"));
            }
            let raw = r.take(size)?;
            if r.take(16)? != self.sync {
                return Err(corrupt("an Avro block not ended by the file's sync marker"));
            }
            let block = self.decompress(raw)?;
            let mut b = Bytes { b: &block, at: 0 };
            for _ in 0..count {
                out.push(self.schema.read(&mut b)?);
            }
            if b.at != block.len() {
                return Err(corrupt("an Avro block with bytes after its records"));
            }
        }
        Ok(out)
    }

    fn decompress(&self, raw: &[u8]) -> Result<Vec<u8>> {
        Ok(match self.codec.as_str() {
            "null" => raw.to_vec(),
            "deflate" => {
                let mut out = Vec::new();
                deflate::inflate_into(raw, &mut out, MAX_BLOCK as usize)?;
                out
            }
            "snappy" => {
                // The block, then the CRC-32 of what it decompresses to.
                let (body, crc) = raw
                    .split_last_chunk::<4>()
                    .ok_or_else(|| corrupt("an Avro snappy block without its checksum"))?;
                let len = snappy::uncompressed_len(body)?;
                if len > MAX_BLOCK as usize {
                    return Err(corrupt("an Avro block too large"));
                }
                let out = snappy::decompress(body, len)?;
                if deflate::crc32(&out) != u32::from_be_bytes(*crc) {
                    return Err(corrupt(
                        "an Avro snappy block whose checksum does not match",
                    ));
                }
                out
            }
            _ => crate::codec::zstd_up_to(raw, MAX_BLOCK as usize)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zz(v: i64, out: &mut Vec<u8>) {
        let mut u = ((v << 1) ^ (v >> 63)) as u64;
        loop {
            let b = (u & 0x7f) as u8;
            u >>= 7;
            if u == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }

    fn s(t: &str, out: &mut Vec<u8>) {
        zz(t.len() as i64, out);
        out.extend_from_slice(t.as_bytes());
    }

    #[test]
    fn a_file_of_records() {
        let schema = r#"{"type":"record","name":"e","namespace":"x","fields":[
            {"name":"id","type":"long"},
            {"name":"name","type":["null","string"]},
            {"name":"tags","type":{"type":"array","items":"int"}},
            {"name":"kv","type":{"type":"map","values":"bytes"}},
            {"name":"k","type":{"type":"enum","name":"kind","symbols":["A","B"]}},
            {"name":"next","type":["null","e"]},
            {"name":"d","type":{"type":"int","logicalType":"date"}}]}"#;
        let mut f = Vec::new();
        f.extend_from_slice(MAGIC);
        zz(1, &mut f);
        s("avro.schema", &mut f);
        s(schema, &mut f);
        zz(0, &mut f);
        let sync = [7u8; 16];
        f.extend_from_slice(&sync);
        let mut block = Vec::new();
        // id 5, name "a", tags [1, -2] in a block with its size, kv {"k": [9]},
        // B, next {id 6, null, [], {}, A, null, 0}, d 3.
        zz(5, &mut block);
        zz(1, &mut block);
        s("a", &mut block);
        zz(-2, &mut block);
        zz(2, &mut block);
        zz(1, &mut block);
        zz(-2, &mut block);
        zz(0, &mut block);
        zz(1, &mut block);
        s("k", &mut block);
        zz(1, &mut block);
        block.push(9);
        zz(0, &mut block);
        zz(1, &mut block);
        zz(1, &mut block);
        zz(6, &mut block);
        zz(0, &mut block);
        zz(0, &mut block);
        zz(0, &mut block);
        zz(0, &mut block);
        zz(0, &mut block);
        zz(0, &mut block);
        zz(3, &mut block);
        zz(1, &mut f);
        zz(block.len() as i64, &mut f);
        f.extend_from_slice(&block);
        f.extend_from_slice(&sync);
        let file = File::parse(f.clone()).unwrap();
        let rs = file.records().unwrap();
        assert_eq!(rs.len(), 1);
        let r = &rs[0];
        assert_eq!(r.get("id"), Some(&Datum::Long(5)));
        assert_eq!(r.get("name").and_then(Datum::str), Some("a"));
        assert_eq!(
            r.get("tags"),
            Some(&Datum::Array(vec![Datum::Long(1), Datum::Long(-2)]))
        );
        assert_eq!(
            r.get("kv"),
            Some(&Datum::Map(vec![("k".into(), Datum::Bytes(vec![9]))]))
        );
        assert_eq!(r.get("k"), Some(&Datum::Enum("B".into())));
        assert_eq!(
            r.get("next").and_then(|n| n.get("id")),
            Some(&Datum::Long(6))
        );
        assert_eq!(r.get("d"), Some(&Datum::Long(3)));
        // A wrong sync marker; a block cut short.
        let mut bad = f.clone();
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert!(File::parse(bad).unwrap().records().is_err());
        let cut = f[..f.len() - 20].to_vec();
        assert!(File::parse(cut).unwrap().records().is_err());
    }
}
