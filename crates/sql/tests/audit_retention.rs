// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The audit log's retention (`audit_retention`, default 30 days): the
//! records older are removed, the removal itself recorded, and the chain
//! still holds from the last removed record on — while records removed
//! otherwise, or a start moved, show.

use std::path::Path;
use std::sync::Arc;

use nucleus_kv::{Database, Kv, Options, TxnOptions};
use nucleus_platform::sim::SimPlatform;
use nucleus_sql::{Output, Session, Value};

fn db() -> Arc<dyn Kv> {
    Arc::new(
        Database::open_on(
            Arc::new(SimPlatform::new(3)),
            Path::new("/db"),
            Options::default(),
        )
        .unwrap(),
    )
}

fn texts(s: &mut Session, sql: &str) -> Vec<String> {
    match s.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows
            .into_iter()
            .map(|r| r.iter().map(Value::render).collect::<Vec<_>>().join(" "))
            .collect(),
        other => panic!("{other:?}"),
    }
}

const DAY: i64 = 86_400_000_000;

/// The newest record's time.
fn newest(s: &mut Session) -> i64 {
    let at = texts(
        s,
        "SELECT CAST(extract(epoch FROM max(at)) * 1000000 AS bigint) FROM nc_catalog.audit",
    );
    // µs since 2000-01-01, as the log keeps them.
    at[0].parse::<i64>().unwrap() - 946_684_800_000_000
}

fn chain(s: &mut Session) -> String {
    texts(
        s,
        "SELECT records, removed, intact, broken_at, problem FROM nc_catalog.audit_chain",
    )
    .remove(0)
}

#[test]
fn records_past_the_retention_are_removed_and_the_chain_holds() {
    let kv = db();
    let mut s = Session::new(kv.clone());
    s.execute("CREATE TABLE a (x int); CREATE TABLE b (x int); CREATE TABLE c (x int)")
        .unwrap();
    assert_eq!(
        texts(
            &mut s,
            "SELECT value FROM nc_catalog.database_settings WHERE name = 'audit_retention'"
        ),
        ["30 days"]
    );
    let before: u64 = texts(&mut s, "SELECT count(*) FROM nc_catalog.audit")[0]
        .parse()
        .unwrap();
    assert!(before >= 3);
    let now = newest(&mut s);
    // Within the 30 days: none removed.
    assert_eq!(
        nucleus_sql::audit::apply_retention(&kv, now + DAY).unwrap(),
        0
    );
    assert_eq!(chain(&mut s), format!("{before} 0 t NULL NULL"));
    // Past them: all but the newest, which the next chains from.
    let removed = nucleus_sql::audit::apply_retention(&kv, now + 31 * DAY).unwrap();
    assert_eq!(removed, before - 1);
    // What is left: the newest, and the retention's own record.
    assert_eq!(chain(&mut s), format!("2 {removed} t NULL NULL"));
    assert_eq!(
        texts(
            &mut s,
            "SELECT seq, kind, detail FROM nc_catalog.audit WHERE kind = 'retention'"
        ),
        [format!(
            "{} retention records 1 to {removed} removed: older than 30 days (audit_retention)",
            before + 1
        )]
    );
    // The log goes on, the chain with it; a second removal names its
    // own start.
    s.execute("CREATE TABLE d (x int)").unwrap();
    assert_eq!(chain(&mut s), format!("3 {removed} t NULL NULL"));
    let again = nucleus_sql::audit::apply_retention(&kv, now + 400 * DAY).unwrap();
    assert_eq!(again, 2);
    assert_eq!(chain(&mut s), format!("2 {} t NULL NULL", removed + again));
    // For ever: nothing removed.
    s.execute("ALTER DATABASE nucleus SET audit_retention = 'infinity'")
        .unwrap();
    assert_eq!(
        nucleus_sql::audit::apply_retention(&kv, now + 4000 * DAY).unwrap(),
        0
    );
    s.execute("ALTER DATABASE nucleus SET audit_retention = '1 year'")
        .unwrap();
    assert!(
        s.execute("ALTER DATABASE nucleus SET audit_retention = 'soon'")
            .is_err()
    );
}

fn record_key(seq: u64) -> Vec<u8> {
    let mut k = vec![0x00, 0x12];
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

#[test]
fn records_removed_otherwise_show() {
    let kv = db();
    let mut s = Session::new(kv.clone());
    s.execute("CREATE TABLE a (x int); CREATE TABLE b (x int); CREATE TABLE c (x int)")
        .unwrap();
    let hash = texts(&mut s, "SELECT hash FROM nc_catalog.audit WHERE seq = 2").remove(0);
    // The first one removed by hand: a gap.
    let mut t = kv.begin(TxnOptions::default()).unwrap();
    t.delete(&record_key(1)).unwrap();
    t.commit().unwrap();
    assert!(
        chain(&mut s).ends_with("f 1 a record is missing"),
        "{}",
        chain(&mut s)
    );
    // And the second, the start moved to fit (record 2's number and
    // hash): the chain from 3 on follows, but no retention says so.
    let mut anchor = 2u64.to_be_bytes().to_vec();
    anchor.extend((0..32).map(|i| u8::from_str_radix(&hash[2 * i..2 * i + 2], 16).unwrap()));
    let mut t = kv.begin(TxnOptions::default()).unwrap();
    t.delete(&record_key(2)).unwrap();
    t.put(&[0x00, 0x13, 0x01], &anchor).unwrap();
    t.commit().unwrap();
    let c = chain(&mut s);
    assert!(
        c.ends_with("2 f 3 records were removed without a retention record"),
        "{c}"
    );
}
