//! GraphQL for nucleus (PLAN.md §M16.6b G1, D19): a service of the `web`
//! front end at `/graphql` whose schema is the database's catalog — a
//! type per table, its columns, its foreign keys as relations both ways —
//! and whose every request is **one** SQL statement, run in a session
//! logged in as its caller: the database's privileges, row-level
//! security and statement budget, nothing of its own.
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
//! relation's own), `order_by`, `limit`, `offset`.
//!
//! - [`parse`]: GraphQL's executable documents, written here.
//! - [`schema`]: the schema from the catalog.
//! - [`compile`]: a request to one statement.
//! - [`introspect`]: `__schema` and `__type`.

pub mod compile;
pub mod introspect;
pub mod parse;
pub mod schema;

use std::collections::BTreeMap;

use nucleus_sql::ext::{Output, Session, Value};
use nucleus_web::{Call, Reply, Service};
use serde_json::Value as Json;

use crate::compile::{GraphqlError, Limits, Param, Part, Plan};
use crate::schema::{ColumnInfo, ForeignKeyInfo, Schema, TableInfo};

/// The service: `POST /graphql` (and `GET` with `?query=`).
#[derive(Debug, Default)]
pub struct Graphql {
    /// How large a request may be.
    pub limits: Limits,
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
        let answer = run(&mut session, &body, self.limits);
        Reply::json(200, answer.into_bytes())
    }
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
/// `{"errors": […], "data": null}`.
fn run(session: &mut Session, body: &Body, limits: Limits) -> String {
    match answer(session, body, limits) {
        Ok(data) => format!("{{\"data\":{data}}}"),
        Err(errors) => {
            let mut s = String::from("{\"errors\":[");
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
            s.push_str("],\"data\":null}");
            s
        }
    }
}

type Errors = Vec<(GraphqlError, Option<String>)>;

fn answer(session: &mut Session, body: &Body, limits: Limits) -> Result<String, Errors> {
    let doc = parse::parse(&body.query).map_err(|e| {
        vec![(
            GraphqlError {
                message: e.to_string(),
                at: Some((e.line, e.column)),
            },
            Some("GRAPHQL_PARSE_FAILED".into()),
        )]
    })?;
    let op = compile::operation(&doc, body.operation.as_deref()).map_err(|e| vec![(e, None)])?;
    let schema = schema_of(session).map_err(|e| vec![sql_error(&e)])?;
    let plan = compile::compile(&schema, &doc, op, &body.variables, limits)
        .map_err(|e| vec![(e, Some("GRAPHQL_VALIDATION_FAILED".into()))])?;
    let columns = execute(session, &plan).map_err(|e| vec![sql_error(&e)])?;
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
    Ok(data)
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

/// The plan's statement run: each root field's JSON text.
fn execute(session: &mut Session, plan: &Plan) -> Result<Vec<String>, nucleus_sql::ext::Error> {
    let Some(sql) = &plan.sql else {
        return Ok(Vec::new());
    };
    let params: Vec<Value> = plan
        .params
        .iter()
        .map(|p| match p {
            Param::Null => Value::Null,
            Param::Bool(b) => Value::Bool(*b),
            Param::Int(i) => Value::Int(*i),
            Param::Float(x) => Value::Float(*x),
            Param::Text(s) => Value::Text(s.clone()),
        })
        .collect();
    let parsed = session.parse(sql)?;
    let Some((stmt, _)) = parsed.iter().next() else {
        return Ok(Vec::new());
    };
    match session.run(stmt, &params)? {
        Output::Rows { mut rows, .. } if !rows.is_empty() => Ok(rows
            .swap_remove(0)
            .into_iter()
            .map(|v| match v {
                Value::Text(t) => t,
                _ => "null".to_string(),
            })
            .collect()),
        _ => Ok(Vec::new()),
    }
}

/// The schema of the session's database, read from `nc_catalog` with the
/// session's eyes.
fn schema_of(session: &mut Session) -> Result<Schema, nucleus_sql::ext::Error> {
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
         WHERE name NOT IN (SELECT partition FROM nc_catalog.partitions) ORDER BY table_id",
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
    for r in rows(
        session,
        "SELECT table_name, name, type, nullable, comment FROM nc_catalog.columns \
         ORDER BY table_id, position",
    )? {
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
        "SELECT table_name, columns, referenced_table, referenced_columns \
         FROM nc_catalog.foreign_keys ORDER BY table_id, name",
    )? {
        let (Some(table), Some(to)) = (text(&r[0]), text(&r[2])) else {
            continue;
        };
        if let Some(&i) = at.get(&table) {
            tables[i].foreign_keys.push(ForeignKeyInfo {
                columns: texts(&r[1]),
                table: to,
                referenced: texts(&r[3]),
            });
        }
    }
    Ok(Schema::new(&tables))
}
