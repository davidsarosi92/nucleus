// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A resource's changes as server-sent events (PLAN.md §M16.6b R2):
//! `GET /rest/<table>?…` with `Accept: text/event-stream` answers the
//! rows now, then each commit's changes to them, as they come.
//!
//! ```text
//! event: snapshot
//! id: 1764500000000000123
//! data: [{"id":1,"title":"a"},{"id":2,"title":"b"}]
//!
//! event: change
//! id: 1764500000000000456
//! data: {"deleted":[{"id":1,"title":"a"}],"inserted":[{"id":1,"title":"A"}]}
//!
//! : keep-alive
//! ```
//!
//! The query is the one a `GET` would run, compiled to a row of JSON text
//! per row ([`nucleus_graphql::compile::compile_rows`]) and subscribed to
//! as a live query (§M16.6): `snapshot` is its first result, in the
//! query's order; each `change` is a batch — the rows gone and the rows
//! come at one commit (an update is one of each), `id` the commit's
//! timestamp.  The client keeps the rows by applying each batch.  Rows
//! are told apart by their content: a row selected twice the same comes
//! twice.  Every run is the caller's, with the database's privileges and
//! row-level security as they are then; a run that fails — a privilege
//! revoked, the table dropped — is an `error` event, and the end.
//! Nothing comes while nothing changes but a comment every
//! [`crate::Rest::heartbeat`], which also finds a client gone.

use std::io::{self, Write};

use nucleus_graphql::compile::{self, GraphqlError};
use nucleus_graphql::parse::OpKind;
use nucleus_graphql::schema::{Schema, Table};
use nucleus_http_serve::Request;
use nucleus_sql::ext::{Session, Value as SqlValue};
use nucleus_web::Reply;
use serde_json::{Map, json};

use crate::query::{Item, Query};
use crate::{Builder, Rest, bad, document, field, refused};

/// The media type of server-sent events.
pub const EVENT_STREAM: &str = "text/event-stream";

/// The subscription's name in its session.
const NAME: &str = "rest";

/// A batch's rows: their commit, and each row's JSON with its count.
fn batch(rows: Vec<Vec<SqlValue>>) -> (Option<i64>, Vec<(i64, String)>) {
    let mut ts = None;
    let mut out = Vec::new();
    for r in rows {
        if let (Some(SqlValue::Int(t)), Some(SqlValue::Int(d)), Some(SqlValue::Text(j))) =
            (r.first(), r.get(1), r.get(2))
        {
            ts.get_or_insert(*t);
            out.push((*d, j.clone()));
        }
    }
    (ts, out)
}

/// A JSON array of `rows` (each as often as it counts).
fn array<'a>(rows: impl Iterator<Item = (usize, &'a str)>) -> String {
    let mut s = String::from("[");
    for (n, j) in rows {
        for _ in 0..n {
            if s.len() > 1 {
                s.push(',');
            }
            s.push_str(j);
        }
    }
    s.push(']');
    s
}

/// A batch's `change`: the rows gone and the rows come.
fn change(rows: &[(i64, String)]) -> String {
    let gone = array(
        rows.iter()
            .filter(|(d, _)| *d < 0)
            .map(|(d, j)| (d.unsigned_abs() as usize, j.as_str())),
    );
    let come = array(
        rows.iter()
            .filter(|(d, _)| *d > 0)
            .map(|(d, j)| (*d as usize, j.as_str())),
    );
    format!("{{\"deleted\":{gone},\"inserted\":{come}}}")
}

/// An event written (`data` is one line: JSON has no raw newline).
fn event(w: &mut dyn Write, name: &str, id: Option<i64>, data: &str) -> io::Result<()> {
    let mut e = format!("event: {name}\n");
    if let Some(id) = id {
        e.push_str(&format!("id: {id}\n"));
    }
    e.push_str("data: ");
    e.push_str(data);
    e.push_str("\n\n");
    w.write_all(e.as_bytes())?;
    w.flush()
}

impl Rest {
    /// The stream of a `GET`'s rows and their changes; refused as a `GET`
    /// would be, before anything is sent.
    pub(crate) fn changes(
        &self,
        req: &Request,
        mut session: Session,
        schema: &Schema,
        table: &Table,
        q: &Query,
    ) -> Result<Reply, Reply> {
        if q.offset.iter().any(|(p, _)| p.is_empty()) || req.header("range").is_some() {
            return Err(bad(
                "a stream of changes takes no offset or Range (limit and order pick its rows)",
            ));
        }
        let mut b = Builder {
            schema,
            q,
            met: Vec::new(),
        };
        let items = q.select.clone().unwrap_or_else(|| vec![Item::Star]);
        let selection = b.fields(table, &items, &[])?;
        let args = b.arguments(table, &[], true)?;
        b.all_met()?;
        let doc = document(OpKind::Query, field(None, &table.name, args, selection));
        let statement =
            compile::compile_rows(schema, &doc, &doc.operations[0], &Map::new(), self.limits)
                .map_err(|e: GraphqlError| bad(&e.message))?;
        let params = nucleus_graphql::values(&statement.params);
        let sql = format!("SUBSCRIBE {NAME} AS {}", statement.sql);
        let first = nucleus_graphql::rows(&mut session, &sql, &params).map_err(|e| refused(&e))?;
        let wait = format!(
            "CHANGES {NAME} WAIT {}",
            self.heartbeat.as_millis().clamp(1, 3_600_000)
        );
        let writer = move |w: &mut dyn Write| -> io::Result<()> {
            let (ts, rows) = batch(first);
            let snapshot = array(rows.iter().map(|(d, j)| (*d.max(&0) as usize, j.as_str())));
            event(w, "snapshot", ts, &snapshot)?;
            loop {
                let rows = match nucleus_graphql::rows(&mut session, &wait, &[]) {
                    Ok(rows) => rows,
                    Err(e) => {
                        let body = json!({ "code": e.code, "details": null, "hint": e.hint, "message": e.message });
                        return event(w, "error", None, &body.to_string());
                    }
                };
                if rows.is_empty() {
                    w.write_all(b": keep-alive\n\n")?;
                    w.flush()?;
                    continue;
                }
                let (ts, rows) = batch(rows);
                event(w, "change", ts, &change(&rows))?;
            }
        };
        Ok(Reply::streamed(200, EVENT_STREAM, Box::new(writer)).header("X-Accel-Buffering", "no"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_split_into_rows_gone_and_come() {
        let rows = vec![
            vec![
                SqlValue::Int(7),
                SqlValue::Int(-2),
                SqlValue::Text("{\"a\":1}".into()),
            ],
            vec![
                SqlValue::Int(7),
                SqlValue::Int(2),
                SqlValue::Text("{\"a\":2}".into()),
            ],
        ];
        let (ts, rows) = batch(rows);
        assert_eq!(ts, Some(7));
        assert_eq!(
            change(&rows),
            "{\"deleted\":[{\"a\":1},{\"a\":1}],\"inserted\":[{\"a\":2},{\"a\":2}]}"
        );
        let mut out = Vec::new();
        event(&mut out, "change", ts, "{}").unwrap();
        assert_eq!(out, b"event: change\nid: 7\ndata: {}\n\n");
    }
}
