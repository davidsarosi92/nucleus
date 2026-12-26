// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! REST for nucleus (PLAN.md §M16.6b R1, D19): a service of the `web`
//! front end at `/rest` whose resources are the database's tables, asked
//! in PostgREST's forms, which front-end developers know:
//!
//! ```sh
//! nucleus server ./mydb --web
//! curl -u nucleus:nucleus \
//!   'localhost:20039/rest/posts?select=title,author(name)&title=like.a*&order=id.desc&limit=5'
//! ```
//!
//! - `GET /rest/<table>`: `select` (columns, `*`, `alias:column`,
//!   embeddings by foreign keys, nested), filters (`col=eq.v`, `neq`,
//!   `gt`, `gte`, `lt`, `lte`, `like`, `ilike`, `in`, `is`, `not.`,
//!   `or=(…)`, `and=(…)`), `order`, `limit`, `offset`, `Range` — each of
//!   them also on a to-many embedding (`posts.order=id.desc`).
//! - `POST` (an object or a list, `Prefer: return=…, resolution=…`,
//!   `on_conflict=`), `PATCH` and `DELETE` by the filters.
//! - `GET` with `Accept: text/event-stream`: the rows, then their changes
//!   as server-sent events ([`changes`], R2).
//! - `GET /rest/`: an OpenAPI document of the tables.
//!
//! Each request is read into the GraphQL module's tree and compiled by
//! its compiler: **one** statement, the JSON built in it, values as
//! parameters, run in a session logged in as the caller — the database's
//! privileges, row-level security and statement budget.

pub mod changes;
pub mod openapi;
pub mod query;

use std::time::Duration;

use nucleus_graphql::compile::{self, GraphqlError, Limits, Part};
use nucleus_graphql::parse::{Document, Field, OpKind, Operation, Selection, Value};
use nucleus_graphql::schema::{Schema, Table};
use nucleus_http_serve::Request;
use nucleus_sql::ext::{Output, Session};
use nucleus_web::{Call, Reply, Service};
use serde_json::{Map, Value as Json, json};

use crate::query::{Item, Query};

/// The media type that asks for one object, not a list (PostgREST's).
pub const OBJECT: &str = "application/vnd.pgrst.object+json";

/// The service: `/rest/<table>`, and `/rest/` its OpenAPI document.
#[derive(Debug, Clone, Copy)]
pub struct Rest {
    /// How large a request's tree may be (`select`'s depth and fields).
    pub limits: Limits,
    /// How often a stream of changes with none to send says it is there
    /// ([`changes`]): a comment, which also finds a client gone.
    pub heartbeat: Duration,
}

impl Default for Rest {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            heartbeat: Duration::from_secs(15),
        }
    }
}

impl Service for Rest {
    fn path(&self) -> &str {
        "/rest"
    }

    fn name(&self) -> &str {
        "rest"
    }

    fn methods(&self) -> &str {
        "GET, POST, PATCH, DELETE"
    }

    fn serve(&self, req: &Request, call: &mut Call<'_>) -> Reply {
        match self.answer(req, call) {
            Ok(reply) | Err(reply) => reply,
        }
    }
}

/// A refusal, as PostgREST writes it: its status, and `code`, `message`,
/// `details`, `hint`.
fn fail(
    status: u16,
    code: &str,
    message: &str,
    details: Option<&str>,
    hint: Option<&str>,
) -> Reply {
    let body = json!({ "code": code, "details": details, "hint": hint, "message": message });
    Reply::json(status, body.to_string().into_bytes())
}

/// A request that cannot be read (PostgREST's `PGRST100`).
fn bad(message: &str) -> Reply {
    fail(400, "PGRST100", message, None, None)
}

/// A column that is not there (the database's `42703`).
fn no_column(table: &Table, column: &str) -> Reply {
    fail(
        400,
        "42703",
        &format!("column {}.{column} does not exist", table.sql),
        None,
        None,
    )
}

/// The database's refusal, with PostgREST's status for its SQLSTATE.
fn refused(e: &nucleus_sql::ext::Error) -> Reply {
    fail(
        status_of(e.code),
        e.code,
        &e.message,
        None,
        e.hint.as_deref(),
    )
}

/// PostgREST's status for a SQLSTATE (its documentation's table).
pub fn status_of(code: &str) -> u16 {
    match code {
        "23503" | "23505" => 409,
        "25006" => 405,
        "42883" | "42P01" => 404,
        "42501" => 403,
        "42P17" => 500,
        "P0001" => 400,
        c if c.starts_with("08") || c.starts_with("53") => 503,
        c if c.starts_with("0L") || c.starts_with("0P") || c.starts_with("28") => 403,
        c if c.starts_with("54") => 413,
        c if [
            "09", "25", "2D", "38", "39", "3B", "40", "55", "57", "58", "F0", "HV", "XX",
        ]
        .iter()
        .any(|p| c.starts_with(p)) =>
        {
            500
        }
        _ => 400,
    }
}

/// What `Prefer` asks (RFC 7240; PostgREST's preferences).
#[derive(Debug, Default)]
struct Prefer {
    representation: bool,
    resolution: Option<String>,
}

fn prefer(req: &Request) -> Prefer {
    let mut p = Prefer::default();
    for (k, v) in &req.headers {
        if !k.eq_ignore_ascii_case("prefer") {
            continue;
        }
        for token in v.split(',') {
            match token.trim().split_once('=') {
                Some(("return", r)) => p.representation = r.trim() == "representation",
                Some(("resolution", r)) => p.resolution = Some(r.trim().to_string()),
                _ => {}
            }
        }
    }
    p
}

/// The query string's pairs, decoded, in order.
fn pairs(req: &Request) -> Result<Vec<(String, String)>, Reply> {
    req.query()
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            match (nucleus_http_serve::decode(k), nucleus_http_serve::decode(v)) {
                (Some(k), Some(v)) => Ok((k, v)),
                _ => Err(bad("a query string's part is not decodable UTF-8")),
            }
        })
        .collect()
}

/// A JSON value as a GraphQL one (an argument's).
fn value(j: &Json) -> Value {
    match j {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Boolean(*b),
        Json::Number(n) => match n.as_i64() {
            Some(i) => Value::Int(i),
            None => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
        },
        Json::String(s) => Value::String(s.clone()),
        Json::Array(items) => Value::List(items.iter().map(value).collect()),
        Json::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), value(v))).collect()),
    }
}

/// A document of one operation of one root field.
fn document(kind: OpKind, root: Field) -> Document {
    Document {
        operations: vec![Operation {
            kind,
            name: None,
            variables: Vec::new(),
            directives: Vec::new(),
            selection: vec![Selection::Field(root)],
        }],
        fragments: Vec::new(),
    }
}

fn field(
    alias: Option<String>,
    name: &str,
    arguments: Vec<(String, Value)>,
    selection: Vec<Selection>,
) -> Field {
    Field {
        at: (1, 1),
        alias,
        name: name.into(),
        arguments,
        directives: Vec::new(),
        selection,
    }
}

/// Builds the tree of a request: its fields, each embedding's arguments,
/// every name checked against the schema.
struct Builder<'a> {
    schema: &'a Schema,
    q: &'a Query,
    /// The embeddings met (their paths), so that a filter or an order
    /// naming another is refused.
    met: Vec<Vec<String>>,
}

impl Builder<'_> {
    /// `items` of `table` as its selection.
    fn fields(
        &mut self,
        table: &Table,
        items: &[Item],
        path: &[String],
    ) -> Result<Vec<Selection>, Reply> {
        let mut out = Vec::new();
        for item in items {
            match item {
                Item::Star => {
                    for c in &table.columns {
                        out.push(Selection::Field(field(
                            None,
                            &c.name,
                            Vec::new(),
                            Vec::new(),
                        )));
                    }
                }
                Item::Column { alias, name } => {
                    if table.column(name).is_none() {
                        return Err(no_column(table, name));
                    }
                    out.push(Selection::Field(field(
                        alias.clone(),
                        name,
                        Vec::new(),
                        Vec::new(),
                    )));
                }
                Item::Embed { alias, name, items } => {
                    let relation = table.relation(name).or_else(|| {
                        // By the table it leads to, when one relation does.
                        let mut to = table
                            .relations
                            .iter()
                            .filter(|r| self.schema.tables[r.table].name == *name);
                        match (to.next(), to.next()) {
                            (Some(r), None) => Some(r),
                            _ => None,
                        }
                    });
                    let Some(r) = relation else {
                        return Err(fail(
                            400,
                            "PGRST200",
                            &format!(
                                "Could not find a relationship between '{}' and '{name}' in the schema",
                                table.sql
                            ),
                            None,
                            None,
                        ));
                    };
                    let key = alias.clone().unwrap_or_else(|| name.clone());
                    let mut sub = path.to_vec();
                    sub.push(key.clone());
                    let target = &self.schema.tables[r.table];
                    let arguments = self.arguments(target, &sub, r.many)?;
                    let selection = self.fields(target, items, &sub)?;
                    self.met.push(sub);
                    let alias = (key != r.name).then_some(key);
                    out.push(Selection::Field(field(
                        alias, &r.name, arguments, selection,
                    )));
                }
            }
        }
        Ok(out)
    }

    /// The condition on the rows at `path`: its filters together.
    fn condition(&self, table: &Table, path: &[String]) -> Result<Option<Json>, Reply> {
        let mut all: Vec<Json> = Vec::new();
        for (p, f) in &self.q.filters {
            if p == path {
                check(table, f)?;
                all.push(f.clone());
            }
        }
        Ok(match all.len() {
            0 => None,
            1 => all.pop(),
            _ => Some(json!({ "_and": all })),
        })
    }

    /// The arguments of the rows at `path`: `where`, `order_by`, `limit`,
    /// `offset` — for a to-many embedding or the rows themselves.
    fn arguments(
        &self,
        table: &Table,
        path: &[String],
        many: bool,
    ) -> Result<Vec<(String, Value)>, Reply> {
        let mut args = Vec::new();
        if let Some(w) = self.condition(table, path)? {
            args.push(("where".to_string(), value(&w)));
        }
        let mut order = Vec::new();
        for (p, terms) in &self.q.order {
            if p != path {
                continue;
            }
            for t in terms {
                let o = match &t.via {
                    None => {
                        if table.column(&t.column).is_none() {
                            return Err(no_column(table, &t.column));
                        }
                        json!({ &t.column: t.direction })
                    }
                    Some(via) => {
                        let r = table.relation(via).filter(|r| !r.many).ok_or_else(|| {
                            bad(&format!(
                                "order: \"{via}\" is not a to-one embedding of {}",
                                table.sql
                            ))
                        })?;
                        let target = &self.schema.tables[r.table];
                        if target.column(&t.column).is_none() {
                            return Err(no_column(target, &t.column));
                        }
                        json!({ &r.name: { &t.column: t.direction } })
                    }
                };
                order.push(o);
            }
        }
        if !order.is_empty() {
            args.push(("order_by".to_string(), value(&Json::Array(order))));
        }
        for (name, list) in [("limit", &self.q.limit), ("offset", &self.q.offset)] {
            if let Some((_, n)) = list.iter().rev().find(|(p, _)| p == path) {
                args.push((name.to_string(), Value::Int(*n)));
            }
        }
        if !many && !args.is_empty() {
            return Err(bad(&format!(
                "filters, order, limit and offset apply to a to-many embedding, not to \"{}\"",
                path.join(".")
            )));
        }
        Ok(args)
    }

    /// Every filter, order and limit named an embedding met.
    fn all_met(&self) -> Result<(), Reply> {
        let paths = self
            .q
            .filters
            .iter()
            .map(|(p, _)| p)
            .chain(self.q.order.iter().map(|(p, _)| p))
            .chain(self.q.limit.iter().map(|(p, _)| p))
            .chain(self.q.offset.iter().map(|(p, _)| p));
        for p in paths {
            if !p.is_empty() && !self.met.contains(p) {
                return Err(bad(&format!(
                    "\"{}\" is not an embedding of the select",
                    p.join(".")
                )));
            }
        }
        Ok(())
    }
}

/// A condition's columns are the table's.
fn check(table: &Table, f: &Json) -> Result<(), Reply> {
    let Json::Object(m) = f else { return Ok(()) };
    for (k, v) in m {
        match k.as_str() {
            "_and" | "_or" => {
                for x in v.as_array().into_iter().flatten() {
                    check(table, x)?;
                }
            }
            "_not" => check(table, v)?,
            column if table.column(column).is_none() => return Err(no_column(table, column)),
            _ => {}
        }
    }
    Ok(())
}

/// How many items a JSON array's text has (at its top level).
fn length(array: &str) -> usize {
    let (mut depth, mut n, mut quoted, mut escaped, mut any) =
        (0usize, 0usize, false, false, false);
    for b in array.bytes() {
        if quoted {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => quoted = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => {
                quoted = true;
                any |= depth == 1;
            }
            b'[' | b'{' => {
                any |= depth == 1;
                depth += 1;
            }
            b']' | b'}' => depth -= 1,
            b',' if depth == 1 => n += 1,
            b' ' | b'\n' | b'\t' | b'\r' => {}
            _ => any |= depth == 1,
        }
    }
    if any { n + 1 } else { 0 }
}

/// `Range: <first>-[<last>]` (items): the offset and limit it asks.
fn range(req: &Request) -> Option<(i64, Option<i64>)> {
    let r = req.header("range")?.trim();
    let r = r.strip_prefix("items=").unwrap_or(r);
    let (a, b) = r.split_once('-')?;
    let first: i64 = a.trim().parse().ok()?;
    let last = match b.trim() {
        "" => None,
        b => Some(b.parse::<i64>().ok().filter(|l| *l >= first)? - first + 1),
    };
    Some((first, last))
}

impl Rest {
    fn answer(&self, req: &Request, call: &mut Call<'_>) -> Result<Reply, Reply> {
        let rest = req.path().strip_prefix("/rest").unwrap_or_default();
        let resource = rest.trim_start_matches('/');
        let mut session = call.session()?;
        if resource.is_empty() {
            if req.method != "GET" {
                return Err(fail(405, "PGRST117", "/rest/ is read by GET", None, None)
                    .header("Allow", "GET"));
            }
            let schema =
                nucleus_graphql::read_schema(&mut session, false).map_err(|e| refused(&e))?;
            let doc = openapi::document(&schema).to_string();
            call.done(session);
            return Ok(Reply::new(
                200,
                "application/openapi+json",
                doc.into_bytes(),
            ));
        }
        if resource.contains('/') {
            return Err(fail(
                404,
                "PGRST125",
                &format!("no resource at {}", req.path()),
                None,
                None,
            ));
        }
        let name = nucleus_http_serve::decode(resource)
            .ok_or_else(|| bad("a resource's name is not UTF-8"))?;
        let q = query::read(&pairs(req)?).map_err(|why| bad(&why))?;
        let pref = prefer(req);
        let constraints = req.method == "POST" && pref.resolution.is_some();
        let schema =
            nucleus_graphql::read_schema(&mut session, constraints).map_err(|e| refused(&e))?;
        let Some(table) = schema.table(&name) else {
            return Err(fail(
                404,
                "PGRST205",
                &format!("Could not find the table '{name}' in the schema"),
                None,
                None,
            ));
        };
        match req.method.as_str() {
            "GET"
                if req
                    .header("accept")
                    .is_some_and(|a| a.contains(changes::EVENT_STREAM)) =>
            {
                self.changes(req, session, &schema, table, &q)
            }
            // The session given back for the connection's next request
            // (issue #28); a stream of changes keeps its own.
            "GET" => {
                let r = self.read(req, &mut session, &schema, table, &q);
                call.done(session);
                r
            }
            "POST" | "PATCH" | "DELETE" => {
                let r = self.write(req, &mut session, &schema, table, &q, &pref);
                call.done(session);
                r
            }
            other => Err(fail(
                405,
                "PGRST117",
                &format!("{other} is not a method of /rest (GET, POST, PATCH, DELETE)"),
                None,
                None,
            )
            .header("Allow", "GET, POST, PATCH, DELETE")),
        }
    }

    /// One root field run: its JSON.
    fn run(
        &self,
        session: &mut Session,
        schema: &Schema,
        kind: OpKind,
        root: Field,
    ) -> Result<String, Reply> {
        let doc = document(kind, root);
        let plan = compile::compile(schema, &doc, &doc.operations[0], &Map::new(), self.limits)
            .map_err(|e: GraphqlError| bad(&e.message))?;
        let columns = nucleus_graphql::execute(session, &plan).map_err(|e| refused(&e))?;
        Ok(match plan.parts.first() {
            Some((_, Part::Column(i))) => columns.get(*i).cloned().unwrap_or_else(|| "null".into()),
            _ => "null".into(),
        })
    }

    fn read(
        &self,
        req: &Request,
        session: &mut Session,
        schema: &Schema,
        table: &Table,
        q: &Query,
    ) -> Result<Reply, Reply> {
        let mut b = Builder {
            schema,
            q,
            met: Vec::new(),
        };
        let items = q.select.clone().unwrap_or_else(|| vec![Item::Star]);
        let selection = b.fields(table, &items, &[])?;
        let mut args = b.arguments(table, &[], true)?;
        b.all_met()?;
        let mut offset = q
            .offset
            .iter()
            .rev()
            .find(|(p, _)| p.is_empty())
            .map_or(0, |(_, n)| *n);
        if !q.limit.iter().any(|(p, _)| p.is_empty())
            && let Some((first, limit)) = range(req)
        {
            args.retain(|(n, _)| n != "offset");
            args.push(("offset".into(), Value::Int(first)));
            offset = first;
            if let Some(l) = limit {
                args.push(("limit".into(), Value::Int(l)));
            }
        }
        let rows = self.run(
            session,
            schema,
            OpKind::Query,
            field(None, &table.name, args, selection),
        )?;
        let n = length(&rows);
        let accept = req.header("accept").unwrap_or_default();
        if accept.contains(OBJECT) {
            if n != 1 {
                return Err(fail(
                    406,
                    "PGRST116",
                    "JSON object requested, multiple (or no) rows returned",
                    Some(&format!("The result contains {n} rows")),
                    None,
                ));
            }
            let one = rows.trim()[1..rows.trim().len() - 1].to_string();
            return Ok(Reply::new(200, OBJECT, one.into_bytes()));
        }
        let span = if n == 0 {
            "*/*".to_string()
        } else {
            format!("{offset}-{}/*", offset + n as i64 - 1)
        };
        Ok(
            Reply::new(200, "application/json; charset=utf-8", rows.into_bytes())
                .header("Content-Range", &span),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        req: &Request,
        session: &mut Session,
        schema: &Schema,
        table: &Table,
        q: &Query,
        pref: &Prefer,
    ) -> Result<Reply, Reply> {
        if q.order.iter().any(|(p, _)| p.is_empty())
            || q.limit
                .iter()
                .chain(q.offset.iter())
                .any(|(p, _)| p.is_empty())
        {
            return Err(bad("order, limit and offset are not taken by a write here"));
        }
        let mut b = Builder {
            schema,
            q,
            met: Vec::new(),
        };
        let items = q.select.clone().unwrap_or_else(|| vec![Item::Star]);
        let returning = b.fields(table, &items, &[])?;
        let wanted = if pref.representation {
            vec![Selection::Field(field(
                None,
                "returning",
                Vec::new(),
                returning,
            ))]
        } else {
            vec![Selection::Field(field(
                None,
                "affected_rows",
                Vec::new(),
                Vec::new(),
            ))]
        };
        let body = || -> Result<Json, Reply> {
            if req.method == "DELETE" {
                return Ok(Json::Null);
            }
            let media = req.header("content-type").unwrap_or_default();
            if !media
                .split(';')
                .next()
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
            {
                return Err(fail(
                    415,
                    "PGRST107",
                    "a body is application/json",
                    None,
                    None,
                ));
            }
            serde_json::from_slice(&req.body)
                .map_err(|e| bad(&format!("the body is not JSON: {e}")))
        };
        let body = body()?;
        let (name, args) = match req.method.as_str() {
            "POST" => {
                if !q.filters.is_empty() {
                    return Err(bad("an insert takes no filters"));
                }
                let objects = match body {
                    Json::Array(a) => a,
                    o @ Json::Object(_) => vec![o],
                    _ => return Err(bad("an insert's body is an object or a list of them")),
                };
                let mut args = vec![("objects".to_string(), value(&Json::Array(objects.clone())))];
                if let Some(resolution) = &pref.resolution {
                    let constraint = constraint(session, table, q.on_conflict.as_deref())?;
                    let update: Vec<Json> = match resolution.as_str() {
                        "merge-duplicates" => {
                            let mut cols: Vec<String> = Vec::new();
                            for o in &objects {
                                for k in o.as_object().into_iter().flat_map(|m| m.keys()) {
                                    if !cols.contains(k) {
                                        cols.push(k.clone());
                                    }
                                }
                            }
                            cols.into_iter().map(Json::String).collect()
                        }
                        "ignore-duplicates" => Vec::new(),
                        other => {
                            return Err(bad(&format!(
                                "resolution={other}: merge-duplicates or ignore-duplicates"
                            )));
                        }
                    };
                    args.push((
                        "on_conflict".into(),
                        value(&json!({ "constraint": constraint, "update_columns": update })),
                    ));
                }
                (format!("insert_{}", table.name), args)
            }
            "PATCH" => {
                if !body.is_object() {
                    return Err(bad("an update's body is an object of the columns set"));
                }
                let w = b.condition(table, &[])?.unwrap_or_else(|| json!({}));
                (
                    format!("update_{}", table.name),
                    vec![("where".into(), value(&w)), ("_set".into(), value(&body))],
                )
            }
            _ => {
                let w = b.condition(table, &[])?.unwrap_or_else(|| json!({}));
                (
                    format!("delete_{}", table.name),
                    vec![("where".into(), value(&w))],
                )
            }
        };
        b.all_met()?;
        let out = self.run(
            session,
            schema,
            OpKind::Mutation,
            field(None, &name, args, wanted),
        )?;
        let status = match (req.method.as_str(), pref.representation) {
            ("POST", _) => 201,
            (_, true) => 200,
            _ => 204,
        };
        if !pref.representation {
            return Ok(Reply::new(
                status,
                "application/json; charset=utf-8",
                Vec::new(),
            ));
        }
        let rows = out
            .strip_prefix("{\"returning\":")
            .and_then(|r| r.strip_suffix('}'))
            .unwrap_or("[]")
            .to_string();
        Ok(Reply::new(
            status,
            "application/json; charset=utf-8",
            rows.into_bytes(),
        ))
    }
}

/// The primary key or unique constraint an insert's conflict is on: the
/// one on `columns` (`on_conflict=`), else the primary key.
fn constraint(
    session: &mut Session,
    table: &Table,
    columns: Option<&[String]>,
) -> Result<String, Reply> {
    let wanted: Vec<String> = match columns {
        Some(cols) => cols
            .iter()
            .map(|c| {
                table
                    .column(c)
                    .map(|c| c.sql.clone())
                    .ok_or_else(|| no_column(table, c))
            })
            .collect::<Result<_, _>>()?,
        None => table
            .primary_key
            .iter()
            .map(|&i| table.columns[i].sql.clone())
            .collect(),
    };
    let parsed = session
        .parse("SELECT name, definition FROM nc_catalog.constraints WHERE schema_name = 'public' AND table_name = $1 AND kind IN ('primary key', 'unique')")
        .map_err(|e| refused(&e))?;
    let Some((stmt, _)) = parsed.iter().next() else {
        return Err(bad("no constraint read"));
    };
    let rows = match session
        .run(stmt, &[nucleus_sql::ext::Value::Text(table.sql.clone())])
        .map_err(|e| refused(&e))?
    {
        Output::Rows { rows, .. } => rows,
        _ => Vec::new(),
    };
    let mut sorted = wanted.clone();
    sorted.sort();
    for r in rows {
        let (nucleus_sql::ext::Value::Text(name), nucleus_sql::ext::Value::Text(def)) =
            (&r[0], &r[1])
        else {
            continue;
        };
        let Some(inner) = def
            .split_once('(')
            .and_then(|(_, rest)| rest.rsplit_once(')'))
            .map(|(i, _)| i)
        else {
            continue;
        };
        let mut cols: Vec<String> = inner
            .split(',')
            .map(|c| {
                let c = c.trim();
                c.strip_prefix('"')
                    .and_then(|c| c.strip_suffix('"'))
                    .map_or_else(|| c.to_string(), |c| c.replace("\"\"", "\""))
            })
            .collect();
        cols.sort();
        if cols == sorted && table.constraints.contains(name) {
            return Ok(name.clone());
        }
    }
    Err(fail(
        400,
        "42P10",
        &format!(
            "there is no unique or exclusion constraint matching the ON CONFLICT specification ({})",
            wanted.join(", ")
        ),
        None,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_arrays_length_is_counted_at_its_top() {
        assert_eq!(length("[]"), 0);
        assert_eq!(length("[ ]"), 0);
        assert_eq!(length("[1]"), 1);
        assert_eq!(length(r#"[{"a":[1,2],"b":"x,]"},{"c":"\"]"},null]"#), 3);
        assert_eq!(length(r#"["",""]"#), 2);
    }

    #[test]
    fn statuses_follow_postgrest() {
        for (code, status) in [
            ("42501", 403),
            ("23505", 409),
            ("23503", 409),
            ("42P01", 404),
            ("22P02", 400),
            ("57014", 500),
            ("53400", 503),
            ("28P01", 403),
            ("54000", 413),
            ("42703", 400),
        ] {
            assert_eq!(status_of(code), status, "{code}");
        }
    }
}
