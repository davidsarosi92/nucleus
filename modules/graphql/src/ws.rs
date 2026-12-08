// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! GraphQL over a WebSocket (PLAN.md §M16.6b G3): `graphql-transport-ws`,
//! the protocol of the graphql-ws library, which Apollo's and Hasura's
//! clients speak.
//!
//! - The client opens with `connection_init` (within
//!   [`crate::Graphql::connection_init`], else the close `4408`), its
//!   login in its payload — `{"headers": {"Authorization": "Basic …"}}`,
//!   as Hasura and Apollo send it, or `{"Authorization": …}` — or in the
//!   upgrade request's own header.  The login is checked then (refused:
//!   `4403`), and `connection_ack` answers it.
//! - `subscribe` starts an operation under its `id`, in a thread and a
//!   session of its own, logged in again with the same proof (its checks
//!   each time, as an HTTP request's).  A query or a mutation is answered
//!   once: `next`, then `complete`.  A subscription is a live query
//!   (§M16.6): its one statement `SUBSCRIBE`d, its result sent whole as
//!   `next` at once and again after each commit that changes it.  A
//!   document that does not validate is `error`; a failure of the
//!   database's (a privilege revoked, a table dropped) is a `next` with
//!   its errors, then `complete`.
//! - `complete` from the client stops one: nothing more is sent for its
//!   id.  `ping` is answered with `pong`.
//! - What breaks the protocol closes the connection, with graphql-ws's
//!   codes: `4400` a message not understood, `4401` a `subscribe` before
//!   the `connection_ack`, `4409` an id already running, `4429` a second
//!   `connection_init`.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use nucleus_http_serve::websocket::Message;
use nucleus_sql::ext::Value;
use nucleus_web::{Logins, Received, Socket};
use serde_json::Value as Json;

use crate::compile::{GraphqlError, Limits};
use crate::parse::OpKind;
use crate::{Body, Errors, Over};

/// The WebSocket subprotocol.
pub const SUBPROTOCOL: &str = "graphql-transport-ws";

/// Operations one connection may run at once.
pub const OPERATIONS: usize = 64;

/// How long a subscription waits for a change before it looks again
/// whether it was stopped (ms).
const SLICE_MS: u64 = 1000;

const PONG: &str = r#"{"type":"pong"}"#;

/// The operations running, by id: each one's stop.
type Running = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

/// A client's message.
enum In {
    Init(Json),
    Ping,
    Pong,
    Subscribe(String, Body),
    Complete(String),
}

/// A message read, or why it breaks the protocol.
fn message(m: &Message) -> Result<In, String> {
    if !m.text {
        return Err("a graphql-transport-ws message is text".into());
    }
    let Ok(Json::Object(mut o)) = serde_json::from_slice::<Json>(&m.data) else {
        return Err("a message is a JSON object".into());
    };
    let kind = match o.get("type") {
        Some(Json::String(t)) => t.clone(),
        _ => return Err("a message has a \"type\"".into()),
    };
    let mut id = || match o.remove("id") {
        Some(Json::String(id)) if !id.is_empty() => Ok(id),
        _ => Err(format!("\"{kind}\" has an \"id\" string")),
    };
    Ok(match kind.as_str() {
        "connection_init" => In::Init(o.remove("payload").unwrap_or(Json::Null)),
        "ping" => In::Ping,
        "pong" => In::Pong,
        "complete" => In::Complete(id()?),
        "subscribe" => {
            let id = id()?;
            let body =
                crate::body(o.remove("payload").unwrap_or(Json::Null)).map_err(|(_, why)| why)?;
            In::Subscribe(id, body)
        }
        other => return Err(format!("a client does not send \"{other}\"")),
    })
}

/// The login `connection_init`'s payload names: `headers.Authorization`
/// (Hasura's and Apollo's form) or `Authorization`, in any case.
fn authorization(payload: &Json) -> Option<String> {
    let find = |o: &Json| {
        o.as_object()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .and_then(|(_, v)| v.as_str())
            .map(str::to_string)
    };
    payload
        .get("headers")
        .and_then(find)
        .or_else(|| find(payload))
}

/// A refusal's text (`SQLSTATE: message`) as GraphQL errors.
fn refused(body: &[u8]) -> Errors {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    let (code, message) = text.split_once(": ").unwrap_or(("", text));
    vec![(
        GraphqlError {
            message: message.into(),
            at: None,
        },
        Some(code.into()).filter(|c: &String| !c.is_empty()),
    )]
}

/// Serves a WebSocket until it ends.
pub(crate) fn serve(
    socket: Socket,
    logins: Logins,
    limits: Limits,
    init_wait: Duration,
) -> io::Result<()> {
    // connection_init, within its time.
    let deadline = Instant::now() + init_wait;
    let authorization = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let m = match socket.read(Some(left))? {
            Received::Message(m) => m,
            Received::TimedOut => return socket.close(4408, "Connection initialisation timeout"),
            Received::Closed => return Ok(()),
        };
        match message(&m) {
            Ok(In::Init(payload)) => break authorization(&payload),
            Ok(In::Ping) => socket.send(PONG)?,
            Ok(In::Pong | In::Complete(_)) => {}
            Ok(In::Subscribe(..)) => return socket.close(4401, "Unauthorized"),
            Err(why) => return socket.close(4400, &why),
        }
    };
    if let Err(no) = logins.session(authorization.as_deref()) {
        let why = String::from_utf8_lossy(&no.body);
        return socket.close(4403, &format!("Forbidden: {}", why.trim()));
    }
    socket.send(r#"{"type":"connection_ack"}"#)?;
    let logins = Arc::new(logins);
    let running: Running = Arc::default();
    let served = operations(&socket, &logins, &authorization, limits, &running);
    // The connection ended: every operation stops (and its session, its
    // subscription, with it).
    socket.hold(|| {
        for stop in running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
        {
            stop.store(true, Ordering::SeqCst);
        }
    });
    served
}

/// The messages after `connection_ack`, until the connection ends.
fn operations(
    socket: &Socket,
    logins: &Arc<Logins>,
    authorization: &Option<String>,
    limits: Limits,
    running: &Running,
) -> io::Result<()> {
    loop {
        let m = match socket.read(None)? {
            Received::Message(m) => m,
            Received::Closed | Received::TimedOut => return Ok(()),
        };
        match message(&m) {
            Err(why) => return socket.close(4400, &why),
            Ok(In::Init(_)) => return socket.close(4429, "Too many initialisation requests"),
            Ok(In::Ping) => socket.send(PONG)?,
            Ok(In::Pong) => {}
            Ok(In::Complete(id)) => {
                let stop = running
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                if let Some(stop) = stop {
                    // Between two messages sent: none for it after this.
                    socket.hold(|| stop.store(true, Ordering::SeqCst));
                }
            }
            Ok(In::Subscribe(id, body)) => {
                let mut r = running.lock().unwrap_or_else(PoisonError::into_inner);
                if r.contains_key(&id) {
                    drop(r);
                    return socket.close(4409, &format!("Subscriber for {id} already exists"));
                }
                if r.len() >= OPERATIONS {
                    drop(r);
                    let errors = vec![(
                        GraphqlError {
                            message: format!(
                                "A connection runs at most {OPERATIONS} operations at once."
                            ),
                            at: None,
                        },
                        None,
                    )];
                    socket.send(&error_message(&id, &errors))?;
                    continue;
                }
                let stop = Arc::new(AtomicBool::new(false));
                r.insert(id.clone(), Arc::clone(&stop));
                drop(r);
                let op = Operation {
                    socket: socket.clone(),
                    logins: Arc::clone(logins),
                    authorization: authorization.clone(),
                    limits,
                    id,
                    body,
                    stop,
                    running: Arc::clone(running),
                };
                std::thread::Builder::new()
                    .name("graphql-ws".into())
                    .spawn(move || {
                        // The connection gone: nothing to tell.
                        let _ = op.run();
                    })?;
            }
        }
    }
}

fn id_json(id: &str) -> String {
    let mut s = String::new();
    crate::introspect::string(&mut s, id);
    s
}

fn error_message(id: &str, errors: &Errors) -> String {
    format!(
        "{{\"id\":{},\"type\":\"error\",\"payload\":{}}}",
        id_json(id),
        crate::errors_json(errors)
    )
}

/// An operation running under its id.
struct Operation {
    socket: Socket,
    logins: Arc<Logins>,
    authorization: Option<String>,
    limits: Limits,
    id: String,
    body: Body,
    stop: Arc<AtomicBool>,
    running: Running,
}

impl Operation {
    /// Sends `text` unless the operation was stopped: whether it went.
    fn send(&self, text: &str) -> io::Result<bool> {
        self.socket
            .send_if(text, || !self.stop.load(Ordering::SeqCst))
    }

    /// A result (`{"data": …}` or `{"errors": …}`).
    fn next(&self, result: &str) -> io::Result<bool> {
        self.send(&format!(
            "{{\"id\":{},\"type\":\"next\",\"payload\":{result}}}",
            id_json(&self.id)
        ))
    }

    /// Its id free again — it is no longer running — then `last` sent.
    fn end(&self, last: &str) -> io::Result<()> {
        {
            let mut r = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            if r.get(&self.id).is_some_and(|s| Arc::ptr_eq(s, &self.stop)) {
                r.remove(&self.id);
            }
        }
        self.send(last).map(drop)
    }

    fn complete(&self) -> io::Result<()> {
        self.end(&format!(
            "{{\"id\":{},\"type\":\"complete\"}}",
            id_json(&self.id)
        ))
    }

    /// A failure of the database's: a result of errors, and the end.
    fn failed(&self, errors: Errors) -> io::Result<()> {
        self.next(&crate::response(Err(errors)))?;
        self.complete()
    }

    fn run(&self) -> io::Result<()> {
        let mut session = match self.logins.session(self.authorization.as_deref()) {
            Ok(s) => s,
            Err(no) => return self.failed(refused(&no.body)),
        };
        let plan = match crate::plan(&mut session, &self.body, self.limits, Over::Socket) {
            Ok(Ok(plan)) => plan,
            Ok(Err(errors)) => return self.end(&error_message(&self.id, &errors)),
            Err(no) => return self.failed(refused(&no.body)),
        };
        if plan.kind != OpKind::Subscription || plan.statements.is_empty() {
            let result = crate::execute(&mut session, &plan)
                .map(|columns| crate::render(&plan, &columns))
                .map_err(|e| vec![crate::sql_error(&e)]);
            self.next(&crate::response(result))?;
            return self.complete();
        }
        // A live query: its result now, then after each change.
        let s = &plan.statements[0];
        let subscribe = format!("SUBSCRIBE graphql AS {}", s.sql);
        let changes = format!("CHANGES graphql WAIT {SLICE_MS}");
        let mut batch = match crate::rows(&mut session, &subscribe, &crate::values(&s.params)) {
            Ok(rows) => rows,
            Err(e) => return self.failed(vec![crate::sql_error(&e)]),
        };
        loop {
            // The row added is the result now (the one gone, the last).
            if let Some(row) = batch
                .iter()
                .rev()
                .find(|r| matches!(r.get(1), Some(Value::Int(d)) if *d > 0))
            {
                let columns: Vec<String> = row[2..].iter().map(text).collect();
                let data = crate::render(&plan, &columns);
                if !self.next(&crate::response(Ok(data)))? {
                    return Ok(());
                }
            }
            if self.stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            batch = match crate::rows(&mut session, &changes, &[]) {
                Ok(rows) => rows,
                Err(e) => return self.failed(vec![crate::sql_error(&e)]),
            };
        }
    }
}

/// A column of JSON text.
fn text(v: &Value) -> String {
    match v {
        Value::Text(t) => t.clone(),
        _ => "null".into(),
    }
}
