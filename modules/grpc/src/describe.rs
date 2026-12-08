// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Protobuf files described — messages, their fields and oneofs,
//! services and their methods — and written two ways: as `.proto` text
//! (`nucleus codegen proto`) and as `FileDescriptorProto`
//! (`google/protobuf/descriptor.proto`), what server reflection answers.
//! One package a file, no imports: a message's type is named in its
//! file's package.

use crate::proto::Writer;

/// A `.proto` file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct File {
    /// Its name, as reflection and imports know it
    /// (`nucleus/v1/nucleus.proto`).
    pub name: String,
    /// Its package (`nucleus.v1`).
    pub package: String,
    /// The comment at its head, a line each.
    pub doc: Vec<String>,
    /// Its services.
    pub services: Vec<Service>,
    /// Its messages.
    pub messages: Vec<Message>,
}

/// A service.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Service {
    /// Its name.
    pub name: String,
    /// Its comment, a line each.
    pub doc: Vec<String>,
    /// Its methods.
    pub methods: Vec<Method>,
}

/// A method of a service.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Method {
    /// Its name.
    pub name: String,
    /// Its comment, a line each.
    pub doc: Vec<String>,
    /// Its request's message, in the file's package.
    pub input: String,
    /// Its answer's message, in the file's package.
    pub output: String,
    /// The client sends a stream.
    pub client_streaming: bool,
    /// The server answers a stream.
    pub server_streaming: bool,
}

/// A message.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Message {
    /// Its name.
    pub name: String,
    /// Its comment, a line each.
    pub doc: Vec<String>,
    /// Its fields, in order.
    pub fields: Vec<Field>,
    /// Its oneofs' names ([`Field::oneof`] is a place here).
    pub oneofs: Vec<String>,
}

/// A field of a message.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    /// Its name.
    pub name: String,
    /// Its number.
    pub number: u32,
    /// Its type.
    pub ty: Type,
    /// One value, one that may be absent, or many.
    pub label: Label,
    /// The oneof it is in, by its place in [`Message::oneofs`].
    pub oneof: Option<usize>,
    /// Its comment, a line each.
    pub doc: Vec<String>,
}

/// A field's type.
#[derive(Debug, Clone, PartialEq)]
pub enum Type {
    /// `double`.
    Double,
    /// `float`.
    Float,
    /// `int64`.
    Int64,
    /// `int32`.
    Int32,
    /// `bool`.
    Bool,
    /// `string`.
    String,
    /// `bytes`.
    Bytes,
    /// A message of the file's package, by name.
    Message(String),
}

/// A field's label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Label {
    /// One value (proto3's default: absent reads as zero).
    Plain,
    /// One value that may be absent (proto3's `optional`).
    Optional,
    /// Many (`repeated`).
    Repeated,
}

impl Field {
    /// A field of one value.
    pub fn new(name: &str, number: u32, ty: Type) -> Self {
        Self {
            name: name.into(),
            number,
            ty,
            label: Label::Plain,
            oneof: None,
            doc: Vec::new(),
        }
    }

    /// … `optional`.
    pub fn optional(mut self) -> Self {
        self.label = Label::Optional;
        self
    }

    /// … `repeated`.
    pub fn repeated(mut self) -> Self {
        self.label = Label::Repeated;
        self
    }

    /// … in the message's oneof `n`.
    pub fn in_oneof(mut self, n: usize) -> Self {
        self.oneof = Some(n);
        self
    }

    /// … with a comment.
    pub fn doc(mut self, lines: &[&str]) -> Self {
        self.doc = lines.iter().map(|l| l.to_string()).collect();
        self
    }
}

impl Type {
    fn text(&self) -> &str {
        match self {
            Type::Double => "double",
            Type::Float => "float",
            Type::Int64 => "int64",
            Type::Int32 => "int32",
            Type::Bool => "bool",
            Type::String => "string",
            Type::Bytes => "bytes",
            Type::Message(m) => m,
        }
    }

    /// `FieldDescriptorProto.Type`.
    fn code(&self) -> i64 {
        match self {
            Type::Double => 1,
            Type::Float => 2,
            Type::Int64 => 3,
            Type::Int32 => 5,
            Type::Bool => 8,
            Type::String => 9,
            Type::Message(_) => 11,
            Type::Bytes => 12,
        }
    }
}

fn comment(out: &mut String, indent: &str, doc: &[String]) {
    for line in doc {
        if line.is_empty() {
            out.push_str(&format!("{indent}//\n"));
        } else {
            out.push_str(&format!("{indent}// {line}\n"));
        }
    }
}

impl File {
    /// The file as `.proto` text.
    pub fn text(&self) -> String {
        let mut out = String::new();
        comment(&mut out, "", &self.doc);
        out.push_str("syntax = \"proto3\";\n\n");
        out.push_str(&format!("package {};\n", self.package));
        for s in &self.services {
            out.push('\n');
            comment(&mut out, "", &s.doc);
            out.push_str(&format!("service {} {{\n", s.name));
            for (i, m) in s.methods.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                comment(&mut out, "  ", &m.doc);
                let stream = |b: bool| if b { "stream " } else { "" };
                out.push_str(&format!(
                    "  rpc {}({}{}) returns ({}{});\n",
                    m.name,
                    stream(m.client_streaming),
                    m.input,
                    stream(m.server_streaming),
                    m.output
                ));
            }
            out.push_str("}\n");
        }
        for m in &self.messages {
            out.push('\n');
            comment(&mut out, "", &m.doc);
            out.push_str(&format!("message {} {{\n", m.name));
            let mut done = vec![false; m.oneofs.len()];
            for f in &m.fields {
                match f.oneof {
                    None => field_text(&mut out, "  ", f),
                    Some(o) if !done[o] => {
                        done[o] = true;
                        out.push_str(&format!("  oneof {} {{\n", m.oneofs[o]));
                        for g in m.fields.iter().filter(|g| g.oneof == Some(o)) {
                            field_text(&mut out, "    ", g);
                        }
                        out.push_str("  }\n");
                    }
                    Some(_) => {}
                }
            }
            out.push_str("}\n");
        }
        out
    }

    /// The file as a `FileDescriptorProto`'s bytes, its fields in their
    /// numbers' order (as `protoc` writes them).
    pub fn descriptor(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.bytes(1, self.name.as_bytes());
        w.bytes(2, self.package.as_bytes());
        for m in &self.messages {
            w.bytes(4, &self.message(m));
        }
        for s in &self.services {
            let mut sw = Writer::default();
            sw.bytes(1, s.name.as_bytes());
            for m in &s.methods {
                let mut mw = Writer::default();
                mw.bytes(1, m.name.as_bytes());
                mw.bytes(2, self.qualified(&m.input).as_bytes());
                mw.bytes(3, self.qualified(&m.output).as_bytes());
                if m.client_streaming {
                    mw.int(5, 1);
                }
                if m.server_streaming {
                    mw.int(6, 1);
                }
                sw.bytes(2, &mw.0);
            }
            w.bytes(6, &sw.0);
        }
        w.bytes(12, b"proto3");
        w.0
    }

    fn qualified(&self, message: &str) -> String {
        format!(".{}.{message}", self.package)
    }

    fn message(&self, m: &Message) -> Vec<u8> {
        let mut w = Writer::default();
        w.bytes(1, m.name.as_bytes());
        // proto3's `optional` fields each have a oneof of their own,
        // after the message's: `_<field>`.
        let mut synthetic = Vec::new();
        for f in &m.fields {
            let mut fw = Writer::default();
            fw.bytes(1, f.name.as_bytes());
            fw.int(3, i64::from(f.number));
            fw.int(4, if f.label == Label::Repeated { 3 } else { 1 });
            fw.int(5, f.ty.code());
            if let Type::Message(name) = &f.ty {
                fw.bytes(6, self.qualified(name).as_bytes());
            }
            let mut optional = false;
            let oneof = match (f.oneof, f.label) {
                (Some(o), _) => Some(o),
                (None, Label::Optional) => {
                    optional = true;
                    synthetic.push(format!("_{}", f.name));
                    Some(m.oneofs.len() + synthetic.len() - 1)
                }
                _ => None,
            };
            if let Some(o) = oneof {
                fw.int(9, o as i64);
            }
            fw.bytes(10, json_name(&f.name).as_bytes());
            if optional {
                fw.int(17, 1);
            }
            w.bytes(2, &fw.0);
        }
        for name in m.oneofs.iter().chain(&synthetic) {
            let mut ow = Writer::default();
            ow.bytes(1, name.as_bytes());
            w.bytes(8, &ow.0);
        }
        w.0
    }

    /// Whether the file names `symbol` — itself as its package, a
    /// service, a method (`Service.Method`) or a message, fully
    /// qualified.
    pub fn defines(&self, symbol: &str) -> bool {
        let Some(name) = symbol
            .strip_prefix(&self.package)
            .and_then(|s| s.strip_prefix('.'))
        else {
            return symbol == self.package;
        };
        self.messages.iter().any(|m| m.name == name)
            || self.services.iter().any(|s| {
                s.name == name
                    || name
                        .strip_prefix(&s.name)
                        .and_then(|m| m.strip_prefix('.'))
                        .is_some_and(|m| s.methods.iter().any(|x| x.name == m))
            })
    }
}

fn field_text(out: &mut String, indent: &str, f: &Field) {
    comment(out, indent, &f.doc);
    let label = match (f.label, f.oneof) {
        (_, Some(_)) | (Label::Plain, _) => "",
        (Label::Optional, _) => "optional ",
        (Label::Repeated, _) => "repeated ",
    };
    out.push_str(&format!(
        "{indent}{label}{} {} = {};\n",
        f.ty.text(),
        f.name,
        f.number
    ));
}

/// A field's JSON name, as `protoc` makes it: each `_` dropped, the
/// letter after it upper case.
pub fn json_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = false;
    for c in name.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

/// `nucleus.v1`: the service of statements and live queries (P1), as
/// `proto/nucleus/v1/nucleus.proto` ships it.
pub fn nucleus_v1() -> File {
    use Type::*;
    let value = |name: &str| Message(name.into());
    let message = |name: &str, doc: &str, fields: Vec<Field>| crate::describe::Message {
        name: name.into(),
        doc: lines(doc),
        fields,
        oneofs: Vec::new(),
    };
    File {
        name: "nucleus/v1/nucleus.proto".into(),
        package: "nucleus.v1".into(),
        doc: lines(
            "nucleus over gRPC (PLAN.md §M16.6b P1): statements and live queries in
a session logged in as the caller, with the database's privileges,
row-level security and statement budget.

The caller is named by the call's metadata:
  authorization     `Basic <user:password>` (over TLS or from this
                    machine) or `Bearer <token>`
  nucleus-database  the database (`nucleus` by default)
  nucleus-user      the user a `Bearer` token is for (the audit's name)
Errors are gRPC statuses by SQLSTATE; the SQLSTATE itself is the
trailer `nucleus-sqlstate`.",
        ),
        services: vec![Service {
            name: "Nucleus".into(),
            doc: Vec::new(),
            methods: vec![
                Method {
                    name: "Query".into(),
                    doc: lines(
                        "One statement and its parameters: its columns, its rows in batches as
they come, its command tag in the last reply.",
                    ),
                    input: "QueryRequest".into(),
                    output: "QueryReply".into(),
                    client_streaming: false,
                    server_streaming: true,
                },
                Method {
                    name: "Subscribe".into(),
                    doc: lines(
                        "A live query (a query over tables, or over a changefeed): its rows,
then each commit's changes to them, until the call is cancelled.",
                    ),
                    input: "QueryRequest".into(),
                    output: "Change".into(),
                    client_streaming: false,
                    server_streaming: true,
                },
            ],
        }],
        messages: vec![
            message(
                "QueryRequest",
                "",
                vec![
                    Field::new("sql", 1, String)
                        .doc(&["One statement; `$1`, `$2`, … its parameters."]),
                    Field::new("params", 2, value("Value")).repeated(),
                ],
            ),
            crate::describe::Message {
                oneofs: vec!["kind".into()],
                ..message(
                    "Value",
                    "A value: none set is NULL.  A value of another SQL type (a date, a
decimal, a vector, …) comes as its text, the column's type naming it.",
                    vec![
                        Field::new("null_value", 1, Bool).in_oneof(0),
                        Field::new("bool_value", 2, Bool).in_oneof(0),
                        Field::new("int_value", 3, Int64).in_oneof(0),
                        Field::new("float_value", 4, Double).in_oneof(0),
                        Field::new("text_value", 5, String).in_oneof(0),
                        Field::new("bytes_value", 6, Bytes).in_oneof(0),
                    ],
                )
            },
            message(
                "Column",
                "",
                vec![
                    Field::new("name", 1, String),
                    Field::new("type", 2, String)
                        .doc(&["Its SQL type: `bigint`, `text`, `timestamp with time zone`, …"]),
                ],
            ),
            message(
                "Row",
                "",
                vec![Field::new("values", 1, value("Value")).repeated()],
            ),
            message(
                "QueryReply",
                "",
                vec![
                    Field::new("columns", 1, value("Column"))
                        .repeated()
                        .doc(&["In the first reply only."]),
                    Field::new("rows", 2, value("Row")).repeated(),
                    Field::new("tag", 3, String)
                        .doc(&["In the last reply only: `SELECT 3`, `INSERT 0 1`, …"]),
                ],
            ),
            message(
                "Change",
                "",
                vec![
                    Field::new("ts", 1, Int64).doc(&["The commit's timestamp."]),
                    Field::new("columns", 2, value("Column"))
                        .repeated()
                        .doc(&["In the first change only."]),
                    Field::new("deleted", 3, value("Row")).repeated().doc(&[
                        "The rows gone and the rows come (an update: one of each); a row",
                        "twice the same comes twice.",
                    ]),
                    Field::new("inserted", 4, value("Row")).repeated(),
                    Field::new("snapshot", 5, Bool)
                        .doc(&["The first batch: the rows as they are, in `inserted`."]),
                    Field::new("more", 6, Bool).doc(&[
                        "More of this batch follows in the next change (a large batch is",
                        "sent in parts).",
                    ]),
                ],
            ),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_proto_is_the_model_s() {
        assert_eq!(nucleus_v1().text(), crate::PROTO);
    }

    #[test]
    fn names_and_symbols() {
        assert_eq!(json_name("null_value"), "nullValue");
        assert_eq!(json_name("a__b_c"), "aBC");
        let f = nucleus_v1();
        for s in [
            "nucleus.v1",
            "nucleus.v1.Nucleus",
            "nucleus.v1.Nucleus.Query",
            "nucleus.v1.Value",
        ] {
            assert!(f.defines(s), "{s}");
        }
        for s in [
            "nucleus.v1.Nope",
            "nucleus.v1.Nucleus.Nope",
            "nucleus.v2.Value",
            "nucleus.v1x.Value",
            "nucleus.v1.Valu",
            "nucleus.v1.Nucleus.Quer",
            "nucleus",
        ] {
            assert!(!f.defines(s), "{s}");
        }
    }

    #[test]
    fn optional_fields_have_oneofs_of_their_own() {
        let file = File {
            name: "t.proto".into(),
            package: "p".into(),
            messages: vec![Message {
                name: "M".into(),
                fields: vec![
                    Field::new("a_b", 1, Type::Int32).optional(),
                    Field::new("c", 3, Type::String).repeated(),
                    Field::new("d", 4, Type::Bool).in_oneof(0),
                ],
                oneofs: vec!["k".into()],
                ..Message::default()
            }],
            ..File::default()
        };
        assert_eq!(
            file.text(),
            "syntax = \"proto3\";\n\npackage p;\n\nmessage M {\n  optional int32 a_b = 1;\n  repeated string c = 3;\n  oneof k {\n    bool d = 4;\n  }\n}\n"
        );
        let d = file.descriptor();
        let fields = crate::proto::fields(&d).unwrap();
        let crate::proto::Field::Bytes(m) = fields[2].1 else {
            panic!("{fields:?}")
        };
        let m = crate::proto::fields(m).unwrap();
        let crate::proto::Field::Bytes(a) = m[1].1 else {
            panic!()
        };
        let a = crate::proto::fields(a).unwrap();
        use crate::proto::Field::{Bytes, Varint};
        assert_eq!(
            a,
            [
                (1, Bytes(b"a_b")),
                (3, Varint(1)),
                (4, Varint(1)),
                (5, Varint(5)),
                (9, Varint(1)),
                (10, Bytes(b"aB")),
                (17, Varint(1)),
            ]
        );
        // A oneof's own field: its oneof, no synthetic one.
        let crate::proto::Field::Bytes(d) = m[3].1 else {
            panic!()
        };
        let d = crate::proto::fields(d).unwrap();
        assert_eq!(d[4..], [(9, Varint(0)), (10, Bytes(b"d"))]);
        // The message's oneofs first, then the synthetic.
        assert_eq!(
            m[4..],
            [(8, Bytes(b"\x0a\x01k")), (8, Bytes(b"\x0a\x04_a_b"))]
        );
    }
}
