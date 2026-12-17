// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The MCP server against a database of its own: what it sends the
//! database, and what it answers the client.

use nucleus_mcp::{Answer, Database, Failure, Options, Server};
use serde_json::{Value, json};

/// Records what it is asked; answers each statement with one row of its
/// text (or a failure for `fail`).
#[derive(Default)]
struct Fake {
    log: Vec<(String, bool)>,
}

impl Database for Fake {
    fn run(&mut self, sql: &str, read_only: bool) -> Vec<Result<Answer, Failure>> {
        self.log.push((sql.to_string(), read_only));
        if sql.contains("fail") {
            return vec![Err(Failure {
                code: "42703".into(),
                message: "column \"fail\" does not exist".into(),
                hint: Some("Perhaps you meant column \"fall\".".into()),
            })];
        }
        if sql.starts_with("SELECT") || sql.starts_with("EXPLAIN") {
            let rows = (0..5).map(|i| vec![Some(format!("{i}")), None]).collect();
            return vec![Ok(Answer::Rows {
                columns: vec!["n".into(), "nothing".into()],
                types: vec!["integer".into(), "text".into()],
                rows,
            })];
        }
        vec![Ok(Answer::Command(
            sql.split(' ').next().unwrap_or("").to_string(),
        ))]
    }
}

fn call(s: &mut Server, id: u64, method: &str, params: Value) -> Value {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    let reply = s.handle(&msg.to_string()).expect("a reply");
    assert_eq!(reply["id"], id);
    reply
}

#[test]
fn initialize_and_list_tools() {
    let mut db = Fake::default();
    let mut s = Server::new(&mut db, Options::default());
    let r = call(
        &mut s,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-03-26" }),
    );
    assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(r["result"]["serverInfo"]["name"], "nucleus");
    // A version it does not know: its newest.
    let r = call(
        &mut s,
        2,
        "initialize",
        json!({ "protocolVersion": "1999-01-01" }),
    );
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
    // A notification has no answer.
    assert!(
        s.handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none()
    );
    let tools = call(&mut s, 3, "tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "list_tables",
            "describe_table",
            "sample_rows",
            "summarize_table",
            "query",
            "explain",
            "lint"
        ]
    );
    assert_eq!(call(&mut s, 4, "ping", json!({}))["result"], json!({}));
    assert_eq!(call(&mut s, 5, "nope", json!({}))["error"]["code"], -32601);
    assert_eq!(s.handle("{not json").unwrap()["error"]["code"], -32700);
}

#[test]
fn reads_are_read_only_and_limited() {
    let mut db = Fake::default();
    let options = Options {
        max_rows: 3,
        timeout_ms: 250,
        ..Options::default()
    };
    {
        let mut s = Server::new(&mut db, options);
        let r = call(
            &mut s,
            1,
            "tools/call",
            json!({ "name": "query", "arguments": { "sql": "SELECT n FROM t WHERE a = $1", "params": ["it's"] } }),
        );
        let out = &r["result"]["structuredContent"];
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(out["row_count"], 5);
        assert_eq!(out["truncated"], true);
        assert_eq!(out["rows"], json!([[0, null], [1, null], [2, null]]));
        // An error, with its hint, is the tool's — not the protocol's.
        let r = call(
            &mut s,
            2,
            "tools/call",
            json!({ "name": "query", "arguments": { "sql": "SELECT fail" } }),
        );
        assert_eq!(r["result"]["isError"], true);
        assert_eq!(
            r["result"]["content"][0]["text"],
            "ERROR: column \"fail\" does not exist (42703)\nHINT: Perhaps you meant column \"fall\"."
        );
        // No write tool unless allowed.
        let r = call(
            &mut s,
            3,
            "tools/call",
            json!({ "name": "execute", "arguments": { "sql": "DELETE FROM t" } }),
        );
        assert_eq!(r["error"]["code"], -32602);
        let r = call(
            &mut s,
            4,
            "tools/call",
            json!({ "name": "query", "arguments": {} }),
        );
        assert_eq!(r["result"]["isError"], true);
    }
    let log: Vec<(&str, bool)> = db.log.iter().map(|(s, r)| (s.as_str(), *r)).collect();
    assert_eq!(
        log,
        [
            ("SET statement_timeout = '250ms'", false),
            ("BEGIN READ ONLY", false),
            ("SELECT n FROM t WHERE a = 'it''s'", true),
            ("ROLLBACK", false),
            ("BEGIN READ ONLY", false),
            ("SELECT fail", true),
            ("ROLLBACK", false),
        ]
    );
}

#[test]
fn writes_when_allowed() {
    let mut db = Fake::default();
    let options = Options {
        allow_writes: true,
        timeout_ms: 0,
        ..Options::default()
    };
    {
        let mut s = Server::new(&mut db, options);
        let names = call(&mut s, 1, "tools/list", json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(names, 8);
        let r = call(
            &mut s,
            2,
            "tools/call",
            json!({ "name": "execute", "arguments": { "sql": "INSERT INTO t VALUES (1)" } }),
        );
        assert_eq!(
            r["result"]["structuredContent"],
            json!({ "command": "INSERT" })
        );
    }
    assert_eq!(db.log, [("INSERT INTO t VALUES (1)".to_string(), false)]);
}

#[test]
fn memory_tools_when_asked() {
    let mut db = Fake::default();
    let options = Options {
        memory: true,
        timeout_ms: 0,
        max_rows: 20,
        ..Options::default()
    };
    {
        let mut s = Server::new(&mut db, options);
        let tools = call(&mut s, 1, "tools/list", json!({}));
        let names: Vec<&str> = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(
            names.ends_with(&["remember", "recall", "forget", "cite"]),
            "{names:?}"
        );
        // Erasure is asked for on its own.
        assert!(!names.contains(&"forget_subject"));
        // No general write with it.
        assert!(!names.contains(&"execute"));
        let r = call(
            &mut s,
            2,
            "tools/call",
            json!({ "name": "execute", "arguments": { "sql": "DELETE FROM t" } }),
        );
        assert!(
            r.get("error").is_some() || r["result"]["isError"] == true,
            "{r}"
        );
        call(
            &mut s,
            3,
            "tools/call",
            json!({ "name": "remember", "arguments": {
                "store": "notes", "subject": "u'1", "content": "likes tea",
                "kind": "preference", "confidence": 0.5, "expires_in": "7 days",
                "source": "chat", "replaces": "0190" } }),
        );
        let r = call(
            &mut s,
            4,
            "tools/call",
            json!({ "name": "recall", "arguments": {
                "store": "notes", "subject": "u1", "query": "tea?", "k": 500 } }),
        );
        assert_eq!(
            r["result"]["structuredContent"]["memories"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        let r = call(
            &mut s,
            5,
            "tools/call",
            json!({ "name": "forget", "arguments": { "store": "notes", "id": "0190" } }),
        );
        assert_eq!(r["result"]["structuredContent"], json!({ "forgotten": 0 }));
        call(
            &mut s,
            6,
            "tools/call",
            json!({ "name": "cite", "arguments": {
                "store": "notes", "ids": ["0190", "x'y"], "as_of": 42 } }),
        );
        let r = call(
            &mut s,
            7,
            "tools/call",
            json!({ "name": "cite", "arguments": { "store": "notes", "ids": [], "as_of": 42 } }),
        );
        assert!(
            r.get("error").is_some() || r["result"]["isError"] == true,
            "{r}"
        );
    }
    let sent: Vec<&str> = db
        .log
        .iter()
        .map(|(s, _)| s.as_str())
        .filter(|s| !s.starts_with("BEGIN") && !s.starts_with("ROLLBACK") && !s.starts_with("SET"))
        .collect();
    assert_eq!(
        sent,
        [
            "REMEMBER 'likes tea' FOR 'u''1' IN \"notes\" AS 'preference' CONFIDENCE 0.5 \
             EXPIRES now() + CAST('7 days' AS interval) SOURCE 'chat' REPLACING '0190'",
            "SELECT id, kind, content, confidence, seen, valid_from, source, score, as_of \
             FROM recall('notes', 'u1', 'tea?', 20)",
            "DELETE FROM \"notes\" WHERE id = '0190'",
            "SELECT id, kind, content, confidence, valid_from, valid_to, source \
             FROM \"notes\" AS OF COMMIT 42 WHERE CAST(id AS text) IN ('0190', 'x''y') ORDER BY id",
        ]
    );
}

#[test]
fn erasure_when_asked() {
    let mut db = Fake::default();
    let options = Options {
        erasure: true,
        timeout_ms: 0,
        ..Options::default()
    };
    {
        let mut s = Server::new(&mut db, options);
        let tools = call(&mut s, 1, "tools/list", json!({}));
        let names: Vec<&str> = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"forget_subject"), "{names:?}");
        assert!(!names.contains(&"remember") && !names.contains(&"execute"));
        call(
            &mut s,
            2,
            "tools/call",
            json!({ "name": "forget_subject", "arguments": { "subject": "o'brien" } }),
        );
    }
    assert!(
        db.log
            .iter()
            .any(|(s, read_only)| s == "FORGET SUBJECT 'o''brien'" && !read_only),
        "{:?}",
        db.log
    );
}

/// Answers the catalog's questions about one table, one foreign table
/// and its server.
struct Catalog;

impl Database for Catalog {
    fn run(&mut self, sql: &str, _read_only: bool) -> Vec<Result<Answer, Failure>> {
        let rows = |columns: &[&str], rows: Vec<Vec<&str>>| Answer::Rows {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            types: columns.iter().map(|_| "text".to_string()).collect(),
            rows: rows
                .into_iter()
                .map(|r| r.into_iter().map(|v| Some(v.to_string())).collect())
                .collect(),
        };
        let a = if sql.contains("FROM nc_catalog.tables WHERE name = 'orders'") {
            rows(&["name"], vec![])
        } else if sql.contains("FROM nc_catalog.tables") {
            rows(&["name", "comment"], vec![vec!["notes", "what was said"]])
        } else if sql.contains("FROM nc_catalog.foreign_tables WHERE name = 'orders'") {
            rows(
                &["name", "server", "wrapper", "owner"],
                vec![vec!["orders", "shop db", "postgres", "admin"]],
            )
        } else if sql.contains("FROM nc_catalog.foreign_tables WHERE server") {
            rows(&["name", "columns"], vec![vec!["orders", "2"]])
        } else if sql.contains("FROM nc_catalog.foreign_tables") {
            rows(
                &["name", "server", "wrapper", "columns"],
                vec![vec!["orders", "shop db", "postgres", "2"]],
            )
        } else if sql.contains("FROM nc_catalog.foreign_columns") {
            rows(
                &["name", "type", "nullable"],
                vec![
                    vec!["id", "bigint", "false"],
                    vec!["total", "numeric", "true"],
                ],
            )
        } else if sql.contains("FROM nc_catalog.foreign_servers") {
            rows(
                &["name", "wrapper", "owner"],
                vec![vec!["shop db", "postgres", "admin"]],
            )
        } else {
            rows(&["x"], vec![])
        };
        vec![Ok(a)]
    }
}

#[test]
fn sources_as_resources() {
    let mut db = Catalog;
    let mut s = Server::new(&mut db, Options::default());
    let r = call(&mut s, 1, "initialize", json!({}));
    assert!(r["result"]["capabilities"]["resources"].is_object());
    let list = call(&mut s, 2, "resources/list", json!({}));
    let uris: Vec<&str> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        uris,
        [
            "nucleus://table/notes",
            "nucleus://table/orders",
            "nucleus://server/shop%20db"
        ]
    );
    let read = call(
        &mut s,
        3,
        "resources/read",
        json!({ "uri": "nucleus://table/orders" }),
    );
    let text = read["result"]["contents"][0]["text"].as_str().unwrap();
    let d: Value = serde_json::from_str(text).unwrap();
    assert_eq!(d["server"], "shop db");
    assert_eq!(d["foreign"], true);
    assert_eq!(d["columns"][1]["name"], "total");
    let read = call(
        &mut s,
        4,
        "resources/read",
        json!({ "uri": "nucleus://server/shop%20db" }),
    );
    let text = read["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains("\"tables\""), "{text}");
    let bad = call(&mut s, 5, "resources/read", json!({ "uri": "file:///etc" }));
    assert_eq!(bad["error"]["code"], -32002);
    // list_tables names the foreign tables too.
    let t = call(
        &mut s,
        6,
        "tools/call",
        json!({ "name": "list_tables", "arguments": {} }),
    );
    assert_eq!(
        t["result"]["structuredContent"]["foreign_tables"][0]["wrapper"],
        "postgres"
    );
}
