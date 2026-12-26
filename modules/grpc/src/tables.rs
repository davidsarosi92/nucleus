// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A service per table (PLAN.md §M16.6b P2): `nucleus.tables.v1`, read
//! from `nc_catalog` with the caller's eyes — a message of its row, each
//! column a field numbered as the column ([`nucleus_sql`]'s
//! `Column::number`: given once, never again), and its methods: `Get`,
//! `List`, `Insert`, `Update`, `Delete` (a table with a primary key) and
//! `Watch`.

use std::collections::BTreeSet;

use nucleus_sql::ext::{Output, Session, Value};

use crate::describe::{Field, File, Message, Method, Service, Type};
use crate::proto::{self, Writer};

/// The package of the tables' services.
pub const PACKAGE: &str = "nucleus.tables.v1";

/// The file that describes them.
pub const FILE: &str = "nucleus/tables/v1/tables.proto";

/// How a column's values travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `smallint`, `integer`: `int32`.
    Int32,
    /// `bigint`: `int64`.
    Int64,
    /// `real`: `float`.
    Float,
    /// `double precision`: `double`.
    Double,
    /// `boolean`: `bool`.
    Bool,
    /// `bytea`: `bytes`.
    Bytes,
    /// Text types, and every other as its text: `string`.
    Text,
}

impl Kind {
    /// A column's, by its SQL type as `nc_catalog.columns` names it.
    pub fn of(sql_type: &str) -> Self {
        match sql_type {
            "smallint" | "integer" => Kind::Int32,
            "bigint" => Kind::Int64,
            "real" => Kind::Float,
            "double precision" => Kind::Double,
            "boolean" => Kind::Bool,
            "bytea" => Kind::Bytes,
            _ => Kind::Text,
        }
    }

    fn ty(self) -> Type {
        match self {
            Kind::Int32 => Type::Int32,
            Kind::Int64 => Type::Int64,
            Kind::Float => Type::Float,
            Kind::Double => Type::Double,
            Kind::Bool => Type::Bool,
            Kind::Bytes => Type::Bytes,
            Kind::Text => Type::String,
        }
    }
}

/// A column, as its field.
#[derive(Debug, Clone, PartialEq)]
pub struct Col {
    /// The column's name.
    pub name: String,
    /// The field's (the name as an identifier protobuf takes).
    pub field: String,
    /// Its number.
    pub number: u32,
    /// Its SQL type.
    pub sql_type: String,
    /// How its values travel.
    pub kind: Kind,
}

/// A table, as its service.
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    /// Its name.
    pub name: String,
    /// Its row's message (`Posts`); its others are named from it
    /// (`PostsKey`, `PostsList`, `PostsUpdate`, `PostsChange`) and its
    /// service (`PostsService`).
    pub message: String,
    /// Its columns.
    pub columns: Vec<Col>,
    /// Its primary key's columns, by place (none: no `Get`, `Update`,
    /// `Delete`, nor `after`).
    pub key: Vec<usize>,
}

/// A name as protobuf's identifiers go: letters, digits and `_`, not a
/// digit first.
fn identifier(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if !out.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        out.insert(0, '_');
    }
    out
}

/// A table's name as a message's: each word's first letter upper case.
fn pascal(name: &str) -> String {
    let mut out = String::new();
    for word in name.split(|c: char| !c.is_ascii_alphanumeric()) {
        let mut chars = word.chars();
        if let Some(c) = chars.next() {
            out.push(c.to_ascii_uppercase());
            out.extend(chars);
        }
    }
    if !out.starts_with(|c: char| c.is_ascii_alphabetic()) {
        out.insert(0, 'T');
    }
    out
}

impl Table {
    /// Its service's name.
    pub fn service(&self) -> String {
        format!("{}Service", self.message)
    }

    fn named(&self, suffix: &str) -> String {
        format!("{}{suffix}", self.message)
    }

    /// The column of field `number`.
    pub fn column(&self, number: u32) -> Option<usize> {
        self.columns.iter().position(|c| c.number == number)
    }

    /// The columns' list, quoted, for a statement.
    pub fn select_list(&self) -> String {
        let cols: Vec<String> = self.columns.iter().map(|c| quote(&c.name)).collect();
        cols.join(", ")
    }

    /// `"k1" = $n::t AND …` for its key, parameters from `$first`.
    pub fn key_condition(&self, first: usize) -> String {
        let parts: Vec<String> = self
            .key
            .iter()
            .enumerate()
            .map(|(i, &k)| {
                let c = &self.columns[k];
                format!("{} = {}", quote(&c.name), param(first + i, c))
            })
            .collect();
        parts.join(" AND ")
    }

    /// `ORDER BY` its key.
    pub fn key_order(&self) -> String {
        let cols: Vec<String> = self
            .key
            .iter()
            .map(|&k| quote(&self.columns[k].name))
            .collect();
        cols.join(", ")
    }
}

/// An identifier quoted for SQL.
pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Parameter `$n` as column `c`'s type.
pub fn param(n: usize, c: &Col) -> String {
    format!("${n}::{}", c.sql_type)
}

/// The tables of the session's database in `public` (not partitions), then its views, each with its
/// columns in order — the name, the SQL type, the number, the place in
/// the primary key — one row a column: one statement, since a call
/// reads it.  (A view's columns keep their places: `CREATE OR REPLACE`
/// adds after them, so a place is a number that stays.)
pub const SCHEMA_SQL: &str = "SELECT a.t, a.c, a.type, a.number, a.ord FROM (\
     SELECT t.table_id AS id, t.name AS t, c.name AS c, c.type, c.number, c.position, \
     (SELECT k.ord FROM unnest(t.primary_key) WITH ORDINALITY AS k(col, ord) \
     WHERE k.col = c.name) AS ord \
     FROM nc_catalog.tables t LEFT JOIN nc_catalog.columns c ON c.table_id = t.table_id \
     WHERE t.schema_name = 'public' AND t.name NOT IN \
     (SELECT partition FROM nc_catalog.partitions WHERE schema_name = 'public') \
     UNION ALL \
     SELECT NULL, view_name, name, type, position, position, NULL \
     FROM nc_catalog.view_columns WHERE schema_name = 'public') a \
     ORDER BY a.id NULLS LAST, a.t, a.position";

/// [`SCHEMA_SQL`] for a server from before 0.5.0, without schemas or views.
pub const OLD_SCHEMA_SQL: &str = "SELECT t.name, c.name, c.type, c.number, \
     (SELECT k.ord FROM unnest(t.primary_key) WITH ORDINALITY AS k(col, ord) \
     WHERE k.col = c.name) \
     FROM nc_catalog.tables t LEFT JOIN nc_catalog.columns c ON c.table_id = t.table_id \
     WHERE t.name NOT IN (SELECT partition FROM nc_catalog.partitions) \
     ORDER BY t.table_id, c.position";

/// The tables of the session's database, read from `nc_catalog` with the
/// session's eyes ([`SCHEMA_SQL`], [`schema`]).
pub fn read(session: &mut Session) -> Result<Vec<Table>, nucleus_sql::ext::Error> {
    let rows = match session.execute(SCHEMA_SQL)?.pop() {
        Some(Output::Rows { rows, .. }) => rows,
        _ => Vec::new(),
    };
    let text = |v: &Value| match v {
        Value::Null => None,
        Value::Text(t) => Some(t.clone()),
        other => Some(other.render()),
    };
    let rows = rows
        .iter()
        .map(|r| std::array::from_fn(|i| r.get(i).and_then(text)))
        .collect();
    schema(rows).map_err(nucleus_sql::ext::Error::internal)
}

/// The tables [`SCHEMA_SQL`]'s rows (as text) describe ([`build`]).
pub fn schema(rows: Vec<[Option<String>; 5]>) -> Result<Vec<Table>, String> {
    let mut names: Vec<String> = Vec::new();
    let mut keys = Vec::new();
    let mut columns = Vec::new();
    for [table, column, sql_type, number, place] in rows {
        let table = table.unwrap_or_default();
        if names.last() != Some(&table) {
            names.push(table.clone());
        }
        // A table of no columns.
        let Some(column) = column else { continue };
        let number = number
            .as_deref()
            .and_then(|n| n.parse::<u32>().ok())
            .ok_or_else(|| format!("column {column}: no number"))?;
        if let Some(place) = place {
            let place = place
                .parse::<u32>()
                .map_err(|_| format!("column {column}: its place in the key {place:?}"))?;
            keys.push((place, table.clone(), column.clone()));
        }
        columns.push((table, column, sql_type.unwrap_or_default(), number));
    }
    // Each table's key in its order (a stable sort: tables keep theirs).
    keys.sort_by_key(|(place, _, _)| *place);
    let keys: Vec<(String, String)> = keys.into_iter().map(|(_, t, c)| (t, c)).collect();
    Ok(build(names, &keys, columns))
}

/// The tables named, with their keys' columns (table, column, in each
/// key's order) and their columns (table, name, type, number, in order);
/// their messages' names made unique among them, and their fields' in
/// each.
pub fn build(
    names: Vec<String>,
    keys: &[(String, String)],
    columns: Vec<(String, String, String, u32)>,
) -> Vec<Table> {
    let mut tables: Vec<Table> = names
        .into_iter()
        .map(|name| Table {
            message: pascal(&name),
            name,
            columns: Vec::new(),
            key: Vec::new(),
        })
        .collect();
    for (table, name, sql_type, number) in columns {
        if let Some(t) = tables.iter_mut().find(|t| t.name == table) {
            t.columns.push(Col {
                field: identifier(&name),
                name,
                number,
                kind: Kind::of(&sql_type),
                sql_type,
            });
        }
    }
    for (table, column) in keys {
        if let Some(t) = tables.iter_mut().find(|t| &t.name == table)
            && let Some(i) = t.columns.iter().position(|c| &c.name == column)
        {
            t.key.push(i);
        }
    }
    let mut taken: BTreeSet<String> = BTreeSet::new();
    for t in &mut tables {
        // Fields named alike (`a b`, `a_b`): the later's number added.
        let mut fields: BTreeSet<String> = BTreeSet::new();
        for c in &mut t.columns {
            if !fields.insert(c.field.clone()) {
                c.field = format!("{}_{}", c.field, c.number);
                fields.insert(c.field.clone());
            }
        }
        // Messages named alike: the later's gets `_` until it is free.
        let names =
            |m: &str| ["", "Key", "List", "Update", "Change", "Service"].map(|s| format!("{m}{s}"));
        while names(&t.message).iter().any(|n| taken.contains(n)) {
            t.message.push('_');
        }
        taken.extend(names(&t.message));
    }
    tables
}

/// The services of `tables`, as a file.
pub fn file(tables: &[Table]) -> File {
    let mut file = File {
        name: FILE.into(),
        package: PACKAGE.into(),
        doc: [
            "nucleus's tables over gRPC (PLAN.md §M16.6b P2), as `nucleus codegen",
            "proto` writes them: a service per table, its row a message whose",
            "fields are numbered as its columns (a number is never given again: a",
            "column dropped leaves its number unused).  Each field is `optional`:",
            "absent is NULL in a row read, the column's default in `Insert`, the",
            "column left as it is in `Update` unless named in `fields`.  Types",
            "protobuf lacks (dates, decimals, uuids, JSON, arrays, vectors) are",
            "their text.  The caller is named by the call's metadata, as for",
            "`nucleus.v1.Nucleus`.",
        ]
        .map(String::from)
        .to_vec(),
        ..File::default()
    };
    for t in tables {
        file.services.push(service(t));
        file.messages.extend(messages(t));
    }
    file
}

fn method(name: &str, input: String, output: String, stream: bool, doc: &str) -> Method {
    Method {
        name: name.into(),
        doc: vec![doc.into()],
        input,
        output,
        client_streaming: false,
        server_streaming: stream,
    }
}

fn service(t: &Table) -> Service {
    let row = || t.message.clone();
    let mut methods = Vec::new();
    let keyed = !t.key.is_empty();
    if keyed {
        methods.push(method(
            "Get",
            t.named("Key"),
            row(),
            false,
            "The row of a key (NOT_FOUND: none).",
        ));
    }
    methods.push(method(
        "List",
        t.named("List"),
        row(),
        true,
        if keyed {
            "Its rows in its key's order, from after a key, so many at most."
        } else {
            "Its rows, so many at most."
        },
    ));
    methods.push(method(
        "Insert",
        row(),
        row(),
        false,
        "A row added (absent fields: the columns' defaults), as stored.",
    ));
    if keyed {
        methods.push(method(
            "Update",
            t.named("Update"),
            row(),
            false,
            "The row of a key changed, as stored (NOT_FOUND: none).",
        ));
        methods.push(method(
            "Delete",
            t.named("Key"),
            row(),
            false,
            "The row of a key deleted, as it was (NOT_FOUND: none).",
        ));
    }
    methods.push(method(
        "Watch",
        t.named("List"),
        t.named("Change"),
        true,
        "The rows `List` answers, then each commit's changes to them.",
    ));
    Service {
        name: t.service(),
        doc: vec![format!("The table `{}`.", t.name)],
        methods,
    }
}

fn messages(t: &Table) -> Vec<Message> {
    let field = |c: &Col| Field::new(&c.field, c.number, c.kind.ty());
    let mut out = vec![Message {
        name: t.message.clone(),
        doc: vec![format!("A row of `{}`.", t.name)],
        fields: t.columns.iter().map(|c| field(c).optional()).collect(),
        oneofs: Vec::new(),
    }];
    let mut list = vec![
        Field::new("limit", 1, Type::Int64)
            .optional()
            .doc(&["Rows at most (absent: all)."]),
    ];
    if !t.key.is_empty() {
        out.push(Message {
            name: t.named("Key"),
            doc: vec![format!("A key of `{}`.", t.name)],
            fields: t.key.iter().map(|&k| field(&t.columns[k])).collect(),
            oneofs: Vec::new(),
        });
        list.push(
            Field::new("after", 2, Type::Message(t.named("Key")))
                .doc(&["The rows after this key (absent: from the first)."]),
        );
        out.push(Message {
            name: t.named("Update"),
            doc: Vec::new(),
            fields: vec![
                Field::new("row", 1, Type::Message(t.message.clone()))
                    .doc(&["Its key, and the values set."]),
                Field::new("fields", 2, Type::String)
                    .repeated()
                    .doc(&["The fields set — absent ones to NULL (empty: the fields present)."]),
            ],
            oneofs: Vec::new(),
        });
    }
    out.push(Message {
        name: t.named("List"),
        doc: Vec::new(),
        fields: list,
        oneofs: Vec::new(),
    });
    out.push(Message {
        name: t.named("Change"),
        doc: vec!["A commit's changes (the first: the rows as they are).".into()],
        fields: vec![
            Field::new("ts", 1, Type::Int64).doc(&["The commit's timestamp."]),
            Field::new("deleted", 3, Type::Message(t.message.clone()))
                .repeated()
                .doc(&["The rows gone and come (an update: one of each)."]),
            Field::new("inserted", 4, Type::Message(t.message.clone())).repeated(),
            Field::new("snapshot", 5, Type::Bool)
                .doc(&["The first: the rows as they are, in `inserted`."]),
            Field::new("more", 6, Type::Bool)
                .doc(&["More of this commit's in the next (a large one in parts)."]),
        ],
        oneofs: Vec::new(),
    });
    out
}

/// A row as `t`'s message (NULLs absent).
pub fn message(t: &Table, row: &[Value]) -> Vec<u8> {
    let mut m = Writer::default();
    for (c, v) in t.columns.iter().zip(row) {
        put_value(&mut m, c, v);
    }
    m.0
}

/// A row written as `t`'s message, field `field` of `w`.
pub fn put_row(t: &Table, w: &mut Writer, field: u32, row: &[Value]) {
    w.bytes(field, &message(t, row));
}

fn put_value(w: &mut Writer, c: &Col, v: &Value) {
    let n = c.number;
    match (c.kind, v) {
        (_, Value::Null) => {}
        (Kind::Int32 | Kind::Int64, Value::Int(i)) => w.int(n, *i),
        (Kind::Bool, Value::Bool(b)) => w.int(n, i64::from(*b)),
        (Kind::Float, Value::Real(x)) => w.float(n, *x),
        (Kind::Float, Value::Float(x)) => w.float(n, *x as f32),
        (Kind::Double, Value::Float(x)) => w.double(n, *x),
        (Kind::Double, Value::Real(x)) => w.double(n, f64::from(*x)),
        (Kind::Bytes, Value::Bytea(b)) => w.bytes(n, b),
        (_, Value::Text(s) | Value::Char(s)) => w.bytes(n, s.as_bytes()),
        (_, other) => w.bytes(n, other.render().as_bytes()),
    }
}

/// A row message read: each column's value, if its field is there.
pub fn row(t: &Table, b: &[u8]) -> Result<Vec<Option<Value>>, String> {
    let mut out = vec![None; t.columns.len()];
    for (n, f) in proto::fields(b).map_err(String::from)? {
        let Some(i) = t.column(n) else {
            continue;
        };
        let c = &t.columns[i];
        out[i] = Some(match (c.kind, f) {
            (Kind::Int32, proto::Field::Varint(x)) => Value::Int(i64::from(x as i32)),
            (Kind::Int64, proto::Field::Varint(x)) => Value::Int(x as i64),
            (Kind::Bool, proto::Field::Varint(x)) => Value::Bool(x != 0),
            (Kind::Float, proto::Field::Fixed32(x)) => Value::Float(f64::from(f32::from_bits(x))),
            (Kind::Double, proto::Field::Fixed64(x)) => Value::Float(f64::from_bits(x)),
            (Kind::Bytes, proto::Field::Bytes(s)) => Value::Bytea(s.into()),
            (Kind::Text, proto::Field::Bytes(s)) => Value::Text(
                std::str::from_utf8(s)
                    .map_err(|_| format!("field {} is not UTF-8", c.field))?
                    .into(),
            ),
            _ => return Err(format!("field {} of another wire type", c.field)),
        });
    }
    Ok(out)
}

/// What a call asks, read from its message.
#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    /// `Get`: a key's values.
    Get(Vec<Value>),
    /// `Delete`: a key's values.
    Delete(Vec<Value>),
    /// `List`, `Watch`: at most, after a key.
    List {
        /// Rows at most.
        limit: Option<i64>,
        /// The key after which.
        after: Option<Vec<Value>>,
    },
    /// `Insert`: the columns given.
    Insert(Vec<Option<Value>>),
    /// `Update`: the row given, the fields named.
    Update(Vec<Option<Value>>, Vec<String>),
}

/// A key message's values, each of its columns there (a key field
/// absent is its zero, as proto3 reads it).
fn key(t: &Table, b: &[u8]) -> Result<Vec<Value>, String> {
    let given = row(t, b)?;
    Ok(t.key
        .iter()
        .map(|&k| {
            given[k].clone().unwrap_or(match t.columns[k].kind {
                Kind::Int32 | Kind::Int64 => Value::Int(0),
                Kind::Float | Kind::Double => Value::Float(0.0),
                Kind::Bool => Value::Bool(false),
                Kind::Bytes => Value::Bytea(Vec::new().into()),
                Kind::Text => Value::Text(String::new()),
            })
        })
        .collect())
}

/// Method `method`'s message read.
pub fn ask(t: &Table, method: &str, b: &[u8]) -> Result<Ask, String> {
    Ok(match method {
        "Get" => Ask::Get(key(t, b)?),
        "Delete" => Ask::Delete(key(t, b)?),
        "List" | "Watch" => {
            let mut limit = None;
            let mut after = None;
            for (n, f) in proto::fields(b).map_err(String::from)? {
                match (n, f) {
                    (1, proto::Field::Varint(x)) => limit = Some(x as i64),
                    (2, proto::Field::Bytes(k)) if !t.key.is_empty() => after = Some(key(t, k)?),
                    (1 | 2, _) => return Err("a field of another wire type".into()),
                    _ => {}
                }
            }
            Ask::List { limit, after }
        }
        "Insert" => Ask::Insert(row(t, b)?),
        "Update" => {
            let mut given = vec![None; t.columns.len()];
            let mut fields = Vec::new();
            for (n, f) in proto::fields(b).map_err(String::from)? {
                match (n, f) {
                    (1, proto::Field::Bytes(r)) => given = row(t, r)?,
                    (2, proto::Field::Bytes(s)) => fields.push(
                        std::str::from_utf8(s)
                            .map_err(|_| "a field's name is not UTF-8")?
                            .to_string(),
                    ),
                    (1 | 2, _) => return Err("a field of another wire type".into()),
                    _ => {}
                }
            }
            Ask::Update(given, fields)
        }
        _ => return Err(format!("no method {method}")),
    })
}

/// A statement and its parameters for `ask` of `t`.
pub fn statement(t: &Table, ask: &Ask) -> Result<(String, Vec<Value>), String> {
    let cols = t.select_list();
    let table = quote(&t.name);
    Ok(match ask {
        Ask::Get(key) => (
            format!("SELECT {cols} FROM {table} WHERE {}", t.key_condition(1)),
            key.clone(),
        ),
        Ask::Delete(key) => (
            format!(
                "DELETE FROM {table} WHERE {} RETURNING {cols}",
                t.key_condition(1)
            ),
            key.clone(),
        ),
        Ask::List { limit, after } => {
            let mut sql = format!("SELECT {cols} FROM {table}");
            let mut params = Vec::new();
            if let Some(after) = after {
                let left: Vec<String> = t.key.iter().map(|&k| quote(&t.columns[k].name)).collect();
                let right: Vec<String> = t
                    .key
                    .iter()
                    .enumerate()
                    .map(|(i, &k)| param(i + 1, &t.columns[k]))
                    .collect();
                sql.push_str(&format!(
                    " WHERE ({}) > ({})",
                    left.join(", "),
                    right.join(", ")
                ));
                params.extend(after.iter().cloned());
            }
            if !t.key.is_empty() {
                sql.push_str(&format!(" ORDER BY {}", t.key_order()));
            }
            if let Some(n) = limit {
                if *n < 0 {
                    return Err("a limit below 0".into());
                }
                sql.push_str(&format!(" LIMIT {n}"));
            }
            (sql, params)
        }
        Ask::Insert(given) => {
            let mut names = Vec::new();
            let mut values = Vec::new();
            let mut params = Vec::new();
            for (c, v) in t.columns.iter().zip(given) {
                if let Some(v) = v {
                    params.push(v.clone());
                    names.push(quote(&c.name));
                    values.push(param(params.len(), c));
                }
            }
            let sql = if names.is_empty() {
                format!("INSERT INTO {table} DEFAULT VALUES RETURNING {cols}")
            } else {
                format!(
                    "INSERT INTO {table} ({}) VALUES ({}) RETURNING {cols}",
                    names.join(", "),
                    values.join(", ")
                )
            };
            (sql, params)
        }
        Ask::Update(given, fields) => {
            for f in fields {
                if !t.columns.iter().any(|c| &c.field == f) {
                    return Err(format!("no field {f} in {}", t.message));
                }
            }
            let mut sets = Vec::new();
            let mut params = Vec::new();
            for (i, (c, v)) in t.columns.iter().zip(given).enumerate() {
                let named = fields.contains(&c.field);
                let set = if fields.is_empty() {
                    v.is_some() && !t.key.contains(&i)
                } else {
                    named
                };
                if set {
                    params.push(v.clone().unwrap_or(Value::Null));
                    sets.push(format!("{} = {}", quote(&c.name), param(params.len(), c)));
                }
            }
            if sets.is_empty() {
                return Err("nothing to set: no field given or named".into());
            }
            let mut keys = Vec::new();
            for &k in &t.key {
                match &given[k] {
                    Some(v) => keys.push(v.clone()),
                    None => {
                        return Err(format!("the key's field {} is absent", t.columns[k].field));
                    }
                }
            }
            let first = params.len() + 1;
            params.extend(keys);
            (
                format!(
                    "UPDATE {table} SET {} WHERE {} RETURNING {cols}",
                    sets.join(", "),
                    t.key_condition(first)
                ),
                params,
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::describe::Label;

    fn posts() -> Table {
        let col = |name: &str, number: u32, sql_type: &str| Col {
            name: name.into(),
            field: identifier(name),
            number,
            sql_type: sql_type.into(),
            kind: Kind::of(sql_type),
        };
        Table {
            name: "blog posts".into(),
            message: pascal("blog posts"),
            columns: vec![
                col("id", 1, "integer"),
                col("title", 2, "text"),
                col("score", 4, "double precision"),
                col("at", 5, "timestamp with time zone"),
            ],
            key: vec![0],
        }
    }

    #[test]
    fn built_unique() {
        let t = build(
            vec!["a b".into(), "a_b".into(), "nokey".into()],
            &[("a b".into(), "k2".into()), ("a b".into(), "k1".into())],
            vec![
                ("a b".into(), "k1".into(), "integer".into(), 1),
                ("a b".into(), "k2".into(), "text".into(), 2),
                ("a b".into(), "x y".into(), "text".into(), 3),
                ("a b".into(), "x_y".into(), "text".into(), 5),
                ("a_b".into(), "v".into(), "bigint".into(), 1),
                ("elsewhere".into(), "v".into(), "bigint".into(), 1),
            ],
        );
        assert_eq!(
            t.iter().map(|t| t.message.as_str()).collect::<Vec<_>>(),
            ["AB", "AB_", "Nokey"]
        );
        assert_eq!(t[0].key, [1, 0]);
        let fields: Vec<&str> = t[0].columns.iter().map(|c| c.field.as_str()).collect();
        assert_eq!(fields, ["k1", "k2", "x_y", "x_y_5"]);
        assert!(t[2].columns.is_empty() && t[2].key.is_empty());
    }

    #[test]
    fn names() {
        assert_eq!(pascal("blog posts"), "BlogPosts");
        assert_eq!(pascal("user_accounts"), "UserAccounts");
        assert_eq!(pascal("2fa"), "T2fa");
        assert_eq!(identifier("a b"), "a_b");
        assert_eq!(identifier("1st"), "_1st");
        assert_eq!(identifier("ok_1"), "ok_1");
    }

    #[test]
    fn rows_both_ways() {
        let t = posts();
        let mut w = Writer::default();
        put_row(
            &t,
            &mut w,
            1,
            &[
                Value::Int(-7),
                Value::Null,
                Value::Float(2.5),
                Value::Text("2024-01-02 03:04:05+00".into()),
            ],
        );
        let crate::proto::Field::Bytes(m) = proto::fields(&w.0).unwrap()[0].1 else {
            panic!()
        };
        assert_eq!(
            row(&t, m).unwrap(),
            [
                Some(Value::Int(-7)),
                None,
                Some(Value::Float(2.5)),
                Some(Value::Text("2024-01-02 03:04:05+00".into())),
            ]
        );
        // Another wire type, or text not UTF-8: refused; a field not
        // known: passed over.
        assert!(row(&t, &[0x0a, 0x01, b'x']).is_err());
        assert!(row(&t, &[0x12, 0x01, 0xff]).is_err());
        assert_eq!(row(&t, &[0x18, 0x01]).unwrap(), [None, None, None, None]);
        // An int32 sent wider (2^32 + 5): its low 32 bits, as protobuf
        // reads it.
        assert_eq!(
            row(&t, &[0x08, 0x85, 0x80, 0x80, 0x80, 0x10]).unwrap()[0],
            Some(Value::Int(5))
        );
        // A real column: a float (fixed32) both ways.
        let mut t = posts();
        t.columns[2].sql_type = "real".into();
        t.columns[2].kind = Kind::of("real");
        let mut w = Writer::default();
        put_row(
            &t,
            &mut w,
            1,
            &[Value::Null, Value::Null, Value::Real(1.5), Value::Null],
        );
        let crate::proto::Field::Bytes(m) = proto::fields(&w.0).unwrap()[0].1 else {
            panic!()
        };
        assert_eq!(
            proto::fields(m).unwrap(),
            [(4, proto::Field::Fixed32(1.5f32.to_bits()))]
        );
        assert_eq!(row(&t, m).unwrap()[2], Some(Value::Float(1.5)));
    }

    #[test]
    fn statements() {
        let t = posts();
        let cols = r#""id", "title", "score", "at""#;
        let (sql, params) = statement(
            &t,
            &Ask::List {
                limit: Some(10),
                after: Some(vec![Value::Int(3)]),
            },
        )
        .unwrap();
        assert_eq!(
            sql,
            format!(
                r#"SELECT {cols} FROM "blog posts" WHERE ("id") > ($1::integer) ORDER BY "id" LIMIT 10"#
            )
        );
        assert_eq!(params, [Value::Int(3)]);
        assert!(
            statement(
                &t,
                &Ask::List {
                    limit: Some(-1),
                    after: None
                }
            )
            .is_err()
        );
        let (sql, params) = statement(
            &t,
            &Ask::Insert(vec![None, Some(Value::Text("hi".into())), None, None]),
        )
        .unwrap();
        assert_eq!(
            sql,
            format!(r#"INSERT INTO "blog posts" ("title") VALUES ($1::text) RETURNING {cols}"#)
        );
        assert_eq!(params, [Value::Text("hi".into())]);
        let (sql, _) = statement(&t, &Ask::Insert(vec![None; 4])).unwrap();
        assert_eq!(
            sql,
            format!(r#"INSERT INTO "blog posts" DEFAULT VALUES RETURNING {cols}"#)
        );
        // Update: the fields present but the key; or those named, absent
        // ones to NULL.
        let given = vec![
            Some(Value::Int(1)),
            Some(Value::Text("new".into())),
            None,
            None,
        ];
        let (sql, params) = statement(&t, &Ask::Update(given.clone(), Vec::new())).unwrap();
        assert_eq!(
            sql,
            format!(
                r#"UPDATE "blog posts" SET "title" = $1::text WHERE "id" = $2::integer RETURNING {cols}"#
            )
        );
        assert_eq!(params, [Value::Text("new".into()), Value::Int(1)]);
        let (sql, params) =
            statement(&t, &Ask::Update(given.clone(), vec!["score".into()])).unwrap();
        assert_eq!(
            sql,
            format!(
                r#"UPDATE "blog posts" SET "score" = $1::double precision WHERE "id" = $2::integer RETURNING {cols}"#
            )
        );
        assert_eq!(params, [Value::Null, Value::Int(1)]);
        for bad in [
            Ask::Update(given.clone(), vec!["nope".into()]),
            Ask::Update(vec![Some(Value::Int(1)), None, None, None], Vec::new()),
            Ask::Update(
                vec![None, Some(Value::Text("x".into())), None, None],
                Vec::new(),
            ),
        ] {
            assert!(statement(&t, &bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn asks_read() {
        let t = posts();
        // A key's absent field is its zero.
        assert_eq!(ask(&t, "Get", &[]).unwrap(), Ask::Get(vec![Value::Int(0)]));
        let (sql, params) = statement(&t, &ask(&t, "Delete", &[0x08, 0x02]).unwrap()).unwrap();
        assert_eq!(
            sql,
            r#"DELETE FROM "blog posts" WHERE "id" = $1::integer RETURNING "id", "title", "score", "at""#
        );
        assert_eq!(params, [Value::Int(2)]);
        assert_eq!(
            ask(&t, "List", &[0x08, 0x05, 0x12, 0x02, 0x08, 0x09]).unwrap(),
            Ask::List {
                limit: Some(5),
                after: Some(vec![Value::Int(9)])
            }
        );
        assert_eq!(
            ask(
                &t,
                "Update",
                &[
                    0x0a, 0x02, 0x08, 0x01, 0x12, 0x05, b's', b'c', b'o', b'r', b'e'
                ]
            )
            .unwrap(),
            Ask::Update(
                vec![Some(Value::Int(1)), None, None, None],
                vec!["score".into()]
            )
        );
        assert!(ask(&t, "List", &[0x0a, 0x00]).is_err());
        assert!(ask(&t, "Nope", &[]).is_err());
    }

    #[test]
    fn services_by_key() {
        let mut t = posts();
        let f = file(std::slice::from_ref(&t));
        let names: Vec<&str> = f.services[0]
            .methods
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["Get", "List", "Insert", "Update", "Delete", "Watch"]
        );
        t.key.clear();
        let f = file(&[t]);
        let names: Vec<&str> = f.services[0]
            .methods
            .iter()
            .map(|m| m.name.as_str())
            .collect();
        assert_eq!(names, ["List", "Insert", "Watch"]);
        assert_eq!(
            f.messages
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            ["BlogPosts", "BlogPostsList", "BlogPostsChange"]
        );
        assert!(
            f.messages[1]
                .fields
                .iter()
                .all(|f| f.label != Label::Repeated)
        );
        // A change's fields numbered as nucleus.v1's `Change` (which the
        // server writes), its columns (2) left out.
        let fields = |m: &crate::describe::Message| -> Vec<(String, u32)> {
            m.fields
                .iter()
                .map(|f| (f.name.clone(), f.number))
                .collect()
        };
        let v1 = crate::describe::nucleus_v1();
        let mut theirs = fields(v1.messages.iter().find(|m| m.name == "Change").unwrap());
        theirs.retain(|(name, _)| name != "columns");
        assert_eq!(fields(&f.messages[2]), theirs);
    }
}
