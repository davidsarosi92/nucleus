// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! GraphQL for nucleus (PLAN.md §M16.6b G1–G3, D19): a service of the
//! `web` front end at `/graphql` whose schema is the database's catalog —
//! a type per table, its columns, its foreign keys as relations both ways
//! — and whose every query is **one** SQL statement (a mutation's root
//! field one each, in one transaction), run in a session logged in as its
//! caller: the database's privileges, row-level security and statement
//! budget, nothing of its own.  Over a WebSocket at the same path
//! (`graphql-transport-ws`, [`ws`]) a subscription is a live query whose
//! result is sent again after each change.
//!
//! ```sh
//! nucleus server ./mydb --web
//! curl -u nucleus:nucleus localhost:20039/graphql \
//!   -H 'Content-Type: application/json' \
//!   -d '{"query": "{ posts(where: {title: {_like: \"a%\"}}, limit: 5) { title author { name } } }"}'
//! ```
//!
//! Names follow Hasura's: `posts`, `posts_by_pk(id:)`, `where:
//! posts_bool_exp` (`_eq`, `_neq`, `_gt`, `_gte`, `_lt`, `_lte`, `_in`,
//! `_nin`, `_is_null`, `_like`, `_ilike`, `_and`, `_or`, `_not`, a
//! relation's own), `order_by`, `limit`, `offset`; mutations
//! `insert_posts(objects:, on_conflict:)`, `insert_posts_one`,
//! `update_posts(where:, _set:, _inc:)`, `update_posts_by_pk`,
//! `delete_posts(where:)`, `delete_posts_by_pk`.
//!
//! - [`parse`]: GraphQL's executable documents, written here.
//! - [`schema`]: the schema from the catalog.
//! - [`compile`]: a request to one statement.
//! - [`introspect`]: `__schema` and `__type`.
//! - [`ws`]: subscriptions over a WebSocket.

pub mod compile;
pub mod introspect;
pub mod parse;
pub mod schema;
pub mod ws;

use std::collections::BTreeMap;
use std::time::Duration;

use nucleus_sql::ext::{Output, Session, Value};
use nucleus_web::{Call, Logins, Reply, Service, Socket};
use serde_json::Value as Json;

use crate::compile::{GraphqlError, Limits, Param, Part, Plan};
use crate::parse::OpKind;
use crate::schema::{ColumnInfo, ForeignKeyInfo, Schema, TableInfo};

/// The service: `POST /graphql` (and `GET` with `?query=`), and a
/// WebSocket there (`graphql-transport-ws`).
#[derive(Debug, Clone, Copy)]
pub struct Graphql {
    /// How large a request may be.
    pub limits: Limits,
    /// How long a WebSocket may take to send its `connection_init`.
    pub connection_init: Duration,
}

impl Default for Graphql {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            connection_init: Duration::from_secs(10),
        }
    }
}

impl Service for Graphql {
    fn path(&self) -> &str {
        "/graphql"
    }

    fn name(&self) -> &str {
        "graphql"
    }

    fn serve(&self, req: &nucleus_http_serve::Request, call: &mut Call<'_>) -> Reply {
        let body = match request(req) {
            Ok(b) => b,
            Err((status, why)) => return Reply::text(status, &why),
        };
        let mut session = match call.session() {
            Ok(s) => s,
            Err(refused) => return refused,
        };
        let over = if req.method == "GET" {
            Over::Get
        } else {
            Over::Post
        };
        let ran = run(&mut session, &body, self.limits, over);
        // Given back for the connection's next request (issue #28).
        call.done(session);
        match ran {
            Ok(answer) => Reply::json(200, answer.into_bytes()),
            Err(reply) => reply,
        }
    }

    fn subprotocol(&self) -> Option<&str> {
        Some(ws::SUBPROTOCOL)
    }

    fn socket(&self, socket: Socket, logins: Logins) -> std::io::Result<()> {
        ws::serve(socket, logins, self.limits, self.connection_init)
    }
}

/// How a request came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Over {
    Get,
    Post,
    Socket,
}

/// A request's parts: GraphQL over HTTP's `query`, `variables`,
/// `operationName`.
struct Body {
    query: String,
    variables: serde_json::Map<String, Json>,
    operation: Option<String>,
}

/// A request's body, or why it is none (its status).
fn request(req: &nucleus_http_serve::Request) -> Result<Body, (u16, String)> {
    let bad = |why: String| (400, why);
    let fields: Json = match req.method.as_str() {
        "POST" => {
            let media = req.header("content-type").unwrap_or_default();
            let media = media.split(';').next().unwrap_or_default().trim();
            if media.eq_ignore_ascii_case("application/graphql") {
                serde_json::json!({ "query": String::from_utf8_lossy(&req.body) })
            } else if media.eq_ignore_ascii_case("application/json") {
                serde_json::from_slice(&req.body)
                    .map_err(|e| bad(format!("the body is not JSON: {e}")))?
            } else {
                // Another (a form's, which a page of another site may send
                // without a preflight): refused before any login.
                return Err((
                    415,
                    "a GraphQL request is application/json (or application/graphql)".into(),
                ));
            }
        }
        "GET" => {
            let mut m = serde_json::Map::new();
            for k in ["query", "operationName"] {
                if let Some(v) = req.param(k) {
                    m.insert(k.into(), Json::String(v));
                }
            }
            if let Some(v) = req.param("variables") {
                m.insert(
                    "variables".into(),
                    serde_json::from_str(&v)
                        .map_err(|e| bad(format!("variables are not JSON: {e}")))?,
                );
            }
            Json::Object(m)
        }
        other => return Err((405, format!("GraphQL takes POST and GET, not {other}"))),
    };
    body(fields)
}

/// A request's parts from its JSON (an HTTP body's, a `subscribe`'s
/// payload), or why it is none.
fn body(fields: Json) -> Result<Body, (u16, String)> {
    let bad = |why: String| (400, why);
    let Json::Object(mut m) = fields else {
        return Err(bad("a GraphQL request is a JSON object".into()));
    };
    let Some(Json::String(query)) = m.remove("query") else {
        return Err(bad("a GraphQL request has a \"query\" string".into()));
    };
    let variables = match m.remove("variables") {
        None | Some(Json::Null) => serde_json::Map::new(),
        Some(Json::Object(v)) => v,
        Some(_) => return Err(bad("\"variables\" is an object".into())),
    };
    let operation = match m.remove("operationName") {
        None | Some(Json::Null) => None,
        Some(Json::String(s)) => Some(s),
        Some(_) => return Err(bad("\"operationName\" is a string".into())),
    };
    Ok(Body {
        query,
        variables,
        operation,
    })
}

/// The answer to a request, as JSON text: `{"data": …}` or
/// `{"errors": […], "data": null}` — or, for a mutation by `GET`, `405`.
fn run(session: &mut Session, body: &Body, limits: Limits, over: Over) -> Result<String, Reply> {
    let plan = match plan(session, body, limits, over)? {
        Ok(plan) => plan,
        Err(errors) => return Ok(response(Err(errors))),
    };
    let result = execute(session, &plan)
        .map(|columns| render(&plan, &columns))
        .map_err(|e| vec![sql_error(&e)]);
    Ok(response(result))
}

/// A result as JSON text: `{"data": …}`, or `{"errors": […], "data":
/// null}`.
fn response(result: Result<String, Errors>) -> String {
    match result {
        Ok(data) => format!("{{\"data\":{data}}}"),
        Err(errors) => format!("{{\"errors\":{},\"data\":null}}", errors_json(&errors)),
    }
}

/// Errors as GraphQL's JSON list: each a message, its location, its
/// code.
fn errors_json(errors: &Errors) -> String {
    let mut s = String::from("[");
    for (i, (e, code)) in errors.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str("{\"message\":");
        introspect::string(&mut s, &e.message);
        if let Some((line, column)) = e.at {
            s.push_str(&format!(
                ",\"locations\":[{{\"line\":{line},\"column\":{column}}}]"
            ));
        }
        if let Some(code) = code {
            s.push_str(",\"extensions\":{\"code\":");
            introspect::string(&mut s, code);
            s.push('}');
        }
        s.push('}');
    }
    s.push(']');
    s
}

type Errors = Vec<(GraphqlError, Option<String>)>;

/// The request's plan, or the errors that keep it from one (a document
/// that does not parse or validate); `Err`: an HTTP answer instead (a
/// mutation by `GET`: GraphQL over HTTP's `405`).
fn plan(
    session: &mut Session,
    body: &Body,
    limits: Limits,
    over: Over,
) -> Result<Result<Plan, Errors>, Reply> {
    let doc = match parse::parse(&body.query) {
        Ok(d) => d,
        Err(e) => {
            return Ok(Err(vec![(
                GraphqlError {
                    message: e.to_string(),
                    at: Some((e.line, e.column)),
                },
                Some("GRAPHQL_PARSE_FAILED".into()),
            )]));
        }
    };
    let op = match compile::operation(&doc, body.operation.as_deref()) {
        Ok(op) => op,
        Err(e) => return Ok(Err(vec![(e, None)])),
    };
    if op.kind == OpKind::Subscription && over != Over::Socket {
        return Ok(Err(vec![(
            GraphqlError {
                message: "A subscription is sent over a WebSocket at this path \
                          (graphql-transport-ws)."
                    .into(),
                at: None,
            },
            None,
        )]));
    }
    if over == Over::Get && op.kind != OpKind::Query {
        // A link or an image of another site must not write.
        return Err(Reply::text(405, "a mutation is sent by POST").header("Allow", "POST"));
    }
    // A query needs no constraints (an insert's `on_conflict` does, and
    // the schema shown): one catalog read fewer, a sixth of its time.
    let constraints = op.kind == OpKind::Mutation || body.query.contains("__");
    let schema = match read_schema(session, constraints) {
        Ok(s) => s,
        Err(e) => return Ok(Err(vec![sql_error(&e)])),
    };
    Ok(compile::compile(&schema, &doc, op, &body.variables, limits)
        .map_err(|e| vec![(e, Some("GRAPHQL_VALIDATION_FAILED".into()))]))
}

/// The data of a plan whose statements answered `columns`.
fn render(plan: &Plan, columns: &[String]) -> String {
    let mut data = String::from("{");
    for (i, (key, part)) in plan.parts.iter().enumerate() {
        if i > 0 {
            data.push(',');
        }
        introspect::string(&mut data, key);
        data.push(':');
        match part {
            Part::Json(j) => data.push_str(j),
            Part::Column(c) => data.push_str(columns.get(*c).map_or("null", String::as_str)),
        }
    }
    data.push('}');
    data
}

fn sql_error(e: &nucleus_sql::ext::Error) -> (GraphqlError, Option<String>) {
    (
        GraphqlError {
            message: e.message.clone(),
            at: None,
        },
        Some(e.code.to_string()),
    )
}

/// The plan's statements run — a mutation's in one transaction, rolled
/// back whole on an error (one statement is one already): the columns of
/// their first rows, in turn.
pub fn execute(session: &mut Session, plan: &Plan) -> Result<Vec<String>, nucleus_sql::ext::Error> {
    let atomic = plan.kind == OpKind::Mutation && plan.statements.len() > 1;
    if atomic {
        session.execute("BEGIN")?;
    }
    let mut columns = Vec::new();
    for s in &plan.statements {
        match statement(session, s) {
            Ok(c) => columns.extend(c),
            Err(e) => {
                if atomic {
                    let _ = session.execute("ROLLBACK");
                }
                return Err(e);
            }
        }
    }
    if atomic {
        session.execute("COMMIT")?;
    }
    Ok(columns)
}

/// A statement run: its first row's columns, JSON text each.
fn statement(
    session: &mut Session,
    s: &compile::Statement,
) -> Result<Vec<String>, nucleus_sql::ext::Error> {
    let mut rows = rows(session, &s.sql, &values(&s.params))?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    Ok(rows
        .swap_remove(0)
        .into_iter()
        .map(|v| match v {
            Value::Text(t) => t,
            _ => "null".to_string(),
        })
        .collect())
}

/// A plan's parameters as the database's values.
pub fn values(params: &[Param]) -> Vec<Value> {
    params
        .iter()
        .map(|p| match p {
            Param::Null => Value::Null,
            Param::Bool(b) => Value::Bool(*b),
            Param::Int(i) => Value::Int(*i),
            Param::Float(x) => Value::Float(*x),
            Param::Text(s) => Value::Text(s.clone()),
        })
        .collect()
}

/// One statement run with its parameters: its rows.
pub fn rows(
    session: &mut Session,
    sql: &str,
    params: &[Value],
) -> Result<Vec<Vec<Value>>, nucleus_sql::ext::Error> {
    let parsed = session.parse(sql)?;
    let Some((stmt, _)) = parsed.iter().next() else {
        return Ok(Vec::new());
    };
    match session.run(stmt, params)? {
        Output::Rows { rows, .. } => Ok(rows),
        _ => Ok(Vec::new()),
    }
}

/// The schema of the session's database (its tables in `public`), read from `nc_catalog` with the
/// session's eyes; `constraints`: with the names of its primary key and
/// unique constraints (an insert's `on_conflict`; a catalog read more).
/// Kept in the session's catalog cache while no commit writes the
/// catalog ([`Session::catalog_memo`], gh #27): read once, not on every
/// request.
pub fn read_schema(
    session: &mut Session,
    constraints: bool,
) -> Result<std::sync::Arc<Schema>, nucleus_sql::ext::Error> {
    let name = if constraints {
        "graphql schema with constraints"
    } else {
        "graphql schema"
    };
    session.catalog_memo(name, |s| {
        read_schema_now(s, constraints).map(std::sync::Arc::new)
    })
}

/// [`read_schema`], from the catalog now.
fn read_schema_now(
    session: &mut Session,
    constraints: bool,
) -> Result<Schema, nucleus_sql::ext::Error> {
    let rows =
        |session: &mut Session, sql: &str| -> Result<Vec<Vec<Value>>, nucleus_sql::ext::Error> {
            Ok(match session.execute(sql)?.pop() {
                Some(Output::Rows { rows, .. }) => rows,
                _ => Vec::new(),
            })
        };
    let text = |v: &Value| match v {
        Value::Text(t) => Some(t.clone()),
        _ => None,
    };
    let texts = |v: &Value| match v {
        Value::Array(items) => items.iter().filter_map(text).collect(),
        _ => Vec::new(),
    };
    let mut tables: Vec<TableInfo> = Vec::new();
    let mut at: BTreeMap<String, usize> = BTreeMap::new();
    for r in rows(
        session,
        "SELECT name, primary_key, comment FROM nc_catalog.tables \
         WHERE schema_name = 'public' AND name NOT IN (SELECT partition FROM nc_catalog.partitions \
         WHERE schema_name = 'public') ORDER BY table_id",
    )? {
        let Some(name) = text(&r[0]) else { continue };
        at.insert(name.clone(), tables.len());
        tables.push(TableInfo {
            name,
            comment: text(&r[2]),
            primary_key: texts(&r[1]),
            ..TableInfo::default()
        });
    }
    // The views, after them: read as a table without a key is.
    for r in rows(
        session,
        "SELECT name, comment FROM nc_catalog.views WHERE schema_name = 'public' ORDER BY name",
    )? {
        let Some(name) = text(&r[0]) else { continue };
        at.insert(name.clone(), tables.len());
        tables.push(TableInfo {
            name,
            comment: text(&r[1]),
            ..TableInfo::default()
        });
    }
    let mut columns = rows(
        session,
        "SELECT table_name, name, type, nullable, comment FROM nc_catalog.columns \
         WHERE schema_name = 'public' ORDER BY table_id, position",
    )?;
    columns.extend(rows(
        session,
        "SELECT view_name, name, type, true, NULL::text FROM nc_catalog.view_columns \
         WHERE schema_name = 'public' ORDER BY view_name, position",
    )?);
    for r in columns {
        let (Some(table), Some(name), Some(ty)) = (text(&r[0]), text(&r[1]), text(&r[2])) else {
            continue;
        };
        if let Some(&i) = at.get(&table) {
            tables[i].columns.push(ColumnInfo {
                name,
                sql_type: ty,
                nullable: !matches!(r[3], Value::Bool(false)),
                comment: text(&r[4]),
            });
        }
    }
    for r in rows(
        session,
        "SELECT table_name, columns, referenced_table, referenced_columns, is_validated \
         FROM nc_catalog.foreign_keys \
         WHERE schema_name = 'public' AND referenced_schema = 'public' ORDER BY table_id, name",
    )? {
        let (Some(table), Some(to)) = (text(&r[0]), text(&r[2])) else {
            continue;
        };
        if let Some(&i) = at.get(&table) {
            tables[i].foreign_keys.push(ForeignKeyInfo {
                columns: texts(&r[1]),
                table: to,
                referenced: texts(&r[3]),
                unvalidated: matches!(r[4], Value::Bool(false)),
            });
        }
    }
    let wanted = if constraints {
        rows(
            session,
            "SELECT table_name, name FROM nc_catalog.constraints \
         WHERE schema_name = 'public' AND kind IN ('primary key', 'unique') ORDER BY table_id, name",
        )?
    } else {
        Vec::new()
    };
    for r in wanted {
        let (Some(table), Some(name)) = (text(&r[0]), text(&r[1])) else {
            continue;
        };
        if let Some(&i) = at.get(&table) {
            tables[i].constraints.push(name);
        }
    }
    Ok(Schema::new(&tables))
}
