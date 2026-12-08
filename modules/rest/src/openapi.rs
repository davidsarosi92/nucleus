// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The OpenAPI 3.0 document of the tables a caller sees (`GET /rest/`):
//! a path per table with its methods and the query string's parameters,
//! a schema per table from its columns — for clients generated from it
//! and for tools that read it.

use nucleus_graphql::schema::{Column, Scalar, Schema, Table};
use serde_json::{Map, Value as Json, json};

/// A column's JSON schema: its type and format as SQL's JSON renders it.
fn column(c: &Column) -> Json {
    let base = c
        .sql_type
        .split('(')
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches("[]");
    let mut t = match (&c.scalar, base) {
        (Scalar::Int, _) => json!({ "type": "integer", "format": "int32" }),
        (Scalar::Float, _) => json!({ "type": "number", "format": "double" }),
        (Scalar::Boolean, _) => json!({ "type": "boolean" }),
        (Scalar::String, _) => json!({ "type": "string" }),
        (_, "bigint") => json!({ "type": "integer", "format": "int64" }),
        (_, "numeric" | "decimal") => json!({ "type": "number" }),
        (_, "uuid") => json!({ "type": "string", "format": "uuid" }),
        (_, "date") => json!({ "type": "string", "format": "date" }),
        (_, b) if b.starts_with("timestamp") => json!({ "type": "string", "format": "date-time" }),
        (_, "json" | "jsonb") => json!({}),
        (_, "bytea") => json!({ "type": "string", "format": "byte" }),
        _ => json!({ "type": "string" }),
    };
    if c.list {
        t = json!({ "type": "array", "items": t });
    }
    if let Json::Object(m) = &mut t {
        if c.nullable {
            m.insert("nullable".into(), Json::Bool(true));
        }
        if let Some(d) = &c.description {
            m.insert("description".into(), Json::String(d.clone()));
        }
        m.insert("x-sql-type".into(), Json::String(c.sql_type.clone()));
    }
    t
}

fn table_schema(t: &Table) -> Json {
    let mut props = Map::new();
    let mut required = Vec::new();
    for c in &t.columns {
        props.insert(c.name.clone(), column(c));
        if !c.nullable {
            required.push(Json::String(c.name.clone()));
        }
    }
    let mut s = json!({ "type": "object", "properties": props });
    if !required.is_empty() {
        s["required"] = Json::Array(required);
    }
    if let Some(d) = &t.description {
        s["description"] = Json::String(d.clone());
    }
    s
}

fn param(name: &str, description: &str) -> Json {
    json!({ "name": name, "in": "query", "required": false, "schema": { "type": "string" }, "description": description })
}

fn header(name: &str, description: &str) -> Json {
    json!({ "name": name, "in": "header", "required": false, "schema": { "type": "string" }, "description": description })
}

fn path(t: &Table) -> Json {
    let rows =
        json!({ "type": "array", "items": { "$ref": format!("#/components/schemas/{}", t.name) } });
    let filters: Vec<Json> = t
        .columns
        .iter()
        .map(|c| param(&c.name, "A filter: <operator>.<value> (eq, neq, gt, gte, lt, lte, like, ilike, in, is; not. before)"))
        .collect();
    let select = param(
        "select",
        "The columns and embeddings answered: a,b,relation(c)",
    );
    let prefer = header(
        "Prefer",
        "return=representation | minimal; resolution=merge-duplicates | ignore-duplicates",
    );
    let mut get_params = vec![
        select.clone(),
        param("order", "column.asc|desc[.nullsfirst|nullslast], …"),
        param("limit", "At most this many rows"),
        param("offset", "Rows skipped first"),
        param("or", "(condition,…): any of them"),
        param("and", "(condition,…): all of them"),
        header("Range", "first-last: the rows answered"),
    ];
    get_params.extend(filters.iter().cloned());
    let mut write_params = vec![select.clone(), prefer.clone()];
    write_params.extend(filters.iter().cloned());
    let body = |many: bool| {
        let one = json!({ "$ref": format!("#/components/schemas/{}", t.name) });
        let schema = if many {
            json!({ "oneOf": [one, { "type": "array", "items": one }] })
        } else {
            one
        };
        json!({ "required": true, "content": { "application/json": { "schema": schema } } })
    };
    let answered = |status: &str, what: &str| json!({ status: { "description": what, "content": { "application/json": { "schema": rows } } } });
    let mut post_params = vec![
        select,
        prefer,
        param(
            "on_conflict",
            "The unique columns an upsert's conflict is on",
        ),
    ];
    post_params.truncate(3);
    let mut out = json!({
        "get": {
            "summary": format!("Rows of {}", t.sql),
            "parameters": get_params,
            "responses": answered("200", "The rows"),
        },
        "post": {
            "summary": format!("Rows inserted into {}", t.sql),
            "parameters": post_params,
            "requestBody": body(true),
            "responses": answered("201", "Inserted (the rows, with Prefer: return=representation)"),
        },
        "patch": {
            "summary": format!("Rows of {} updated, those the filters pick", t.sql),
            "parameters": write_params.clone(),
            "requestBody": body(false),
            "responses": answered("200", "The rows (with Prefer: return=representation); else 204"),
        },
        "delete": {
            "summary": format!("Rows of {} deleted, those the filters pick", t.sql),
            "parameters": write_params,
            "responses": answered("200", "The rows (with Prefer: return=representation); else 204"),
        },
    });
    if let Some(d) = &t.description {
        out["get"]["description"] = Json::String(d.clone());
    }
    out
}

/// The document.
pub fn document(schema: &Schema) -> Json {
    let mut paths = Map::new();
    let mut schemas = Map::new();
    for t in &schema.tables {
        paths.insert(format!("/{}", t.name), path(t));
        schemas.insert(t.name.clone(), table_schema(t));
    }
    json!({
        "openapi": "3.0.3",
        "info": {
            "title": "nucleus",
            "description": "The tables as the caller sees them, in PostgREST's forms.",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "servers": [{ "url": "/rest" }],
        "paths": paths,
        "components": { "schemas": schemas },
    })
}
