// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Placement told by SQL (PLAN.md §M25 G1, G2): three `nucleus server`
//! processes on 127.0.0.1 in zones a, b and c, nodes of the cluster's
//! ranges, serving SQL on them (`--cluster-sql`).  `nc_place()` puts
//! every range's leader in zone b — then one table's in zone c, its
//! ranges split off at its edges.  A read in the past (`AS OF SYSTEM
//! TIME`) is then answered by zone a's own member, which leads nothing
//! (§M25 G3, G4).

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nucleus_client::Value;

struct Server {
    child: Option<Child>,
    args: Vec<String>,
    log: PathBuf,
}

impl Server {
    fn start(&mut self) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        self.child = Some(
            Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(&self.args)
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
    }

    fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

/// On a failure, the servers' logs' ends.
struct LogsOnFailure(PathBuf);

impl Drop for LogsOnFailure {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for i in 0..3 {
            let log = std::fs::read_to_string(self.0.join(format!("n{i}.log"))).unwrap_or_default();
            let tail: Vec<&str> = log.lines().rev().take(30).collect();
            eprintln!("---- n{i}.log, its last {} lines", tail.len());
            for line in tail.iter().rev() {
                eprintln!("{line}");
            }
        }
    }
}

fn connect(port: u16) -> Option<nucleus_client::Client> {
    nucleus_client::Client::connect(nucleus_client::Config {
        host: "127.0.0.1".into(),
        port,
        password: Some("nucleus".into()),
        connect_timeout: Duration::from_secs(1),
        read_timeout: Some(Duration::from_secs(30)),
        ..Default::default()
    })
    .ok()
}

/// `sql` through the SQL port `port` until it succeeds, within `limit`.
fn until_ok(port: u16, sql: &str, limit: Duration) -> Vec<Vec<Value>> {
    let start = Instant::now();
    loop {
        let last = match connect(port) {
            Some(mut c) => match c.rows(sql, &[]) {
                Ok(r) => return r,
                Err(e) => e.to_string(),
            },
            None => "no connection".into(),
        };
        assert!(start.elapsed() < limit, "{sql}: not in {limit:?}: {last}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn text(v: &Value) -> String {
    match v {
        Value::Text(s) => s.clone(),
        Value::Null => String::new(),
        other => format!("{other:?}"),
    }
}

/// Until `f` holds, within `limit`.
fn until(what: &str, limit: Duration, f: &dyn Fn() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < limit, "{what}: not in {limit:?}");
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `nc_place(...)` asked of each server in turn until the driver's takes
/// it.
fn place(ports: &[u16], args: &str, limit: Duration) {
    let start = Instant::now();
    loop {
        let mut last = String::new();
        for &p in ports {
            if let Some(mut c) = connect(p) {
                match c.rows(&format!("SELECT nc_place({args})"), &[]) {
                    Ok(r) if text(&r[0][0]) == "placed" => return,
                    Ok(r) => last = format!("{r:?}"),
                    Err(e) => last = e.to_string(),
                }
            }
        }
        assert!(
            start.elapsed() < limit,
            "nc_place({args}): not in {limit:?}: {last}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
fn leaders_go_where_placement_says() {
    let root = std::env::temp_dir().join(format!("nucleus-place-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let ports: Vec<u16> = {
        let ls: Vec<_> = (0..6)
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .collect();
        ls.iter().map(|l| l.local_addr().unwrap().port()).collect()
    };
    let (node_ports, sql_ports) = (ports[..3].to_vec(), ports[3..].to_vec());
    let at = |i: usize| format!("127.0.0.1:{}", node_ports[i]);
    let dir = |i: usize| root.join(format!("n{i}"));
    let init = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args([
            "cluster",
            "init",
            dir(0).to_str().unwrap(),
            "--address",
            &at(0),
            "--locality",
            "zone=a",
            "--timestamps",
            "hlc",
        ])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    let _logs = LogsOnFailure(root.clone());
    let _servers: Vec<Server> = (0..3)
        .map(|i| {
            let mut args = vec![
                "server".to_string(),
                dir(i).to_str().unwrap().to_string(),
                "--listen".into(),
                at(i),
                "--locality".into(),
                format!("zone={}", ["a", "b", "c"][i]),
                "--cluster-sql".into(),
                format!("127.0.0.1:{}", sql_ports[i]),
            ];
            if i > 0 {
                args.extend(["--join".into(), at(0)]);
            }
            let mut s = Server {
                child: None,
                args,
                log: root.join(format!("n{i}.log")),
            };
            s.start();
            s
        })
        .collect();
    let limit = Duration::from_secs(90);
    // Each range's (but the system range's) leader's zone, and its start.
    let leaders = || -> Vec<(String, Vec<u8>)> {
        until_ok(
            node_ports[1],
            "SELECT n.locality, r.start_key FROM nc_catalog.cluster_ranges r \
             JOIN nc_catalog.nodes n ON n.node_id = r.leader WHERE r.range_id <> 1 \
             ORDER BY r.start_key",
            limit,
        )
        .iter()
        .map(|r| {
            let start = match &r[1] {
                Value::Bytes(b) => b.clone(),
                other => panic!("not bytes: {other:?}"),
            };
            (text(&r[0]), start)
        })
        .collect()
    };
    until("the nodes joined, every range on all three", limit, &|| {
        let r = until_ok(
            node_ports[1],
            "SELECT count(*) FILTER (WHERE voters LIKE '%,%,%'), count(*) \
             FROM nc_catalog.cluster_ranges",
            limit,
        );
        r[0][0] == r[0][1]
            && until_ok(
                node_ports[1],
                "SELECT count(*) FROM nc_catalog.nodes",
                limit,
            )[0][0]
                == Value::Int(3)
    });
    // Refused: a tier not key=value, a table not there, replicas past 7.
    let mut c = connect(node_ports[0]).expect("a connection");
    for (args, code) in [("NULL, 3, 'eu', ''", "22023"), ("NULL, 9, '', ''", "22023")] {
        let e = c
            .rows(&format!("SELECT nc_place({args})"), &[])
            .unwrap_err();
        assert!(e.to_string().contains(code), "nc_place({args}): {e}");
    }
    // Every range led in zone b.
    place(&node_ports, "NULL, 3, '', 'zone=b'", limit);
    until("every leader in zone b", limit, &|| {
        leaders().iter().all(|(z, _)| z == "zone=b")
    });
    // A table's ranges, cut at its edges, led in zone c; the rest stay.
    until_ok(
        sql_ports[0],
        "CREATE TABLE placed (id INT PRIMARY KEY)",
        limit,
    );
    until_ok(
        sql_ports[0],
        "INSERT INTO placed VALUES (1), (2), (3)",
        limit,
    );
    let e = c
        .rows("SELECT nc_place('missing', 3, '', 'zone=c')", &[])
        .unwrap_err();
    assert!(e.to_string().contains("42P01"), "{e}");
    let before = leaders().len();
    place(&node_ports, "'placed', 3, '', 'zone=c'", limit);
    until("the table's range led in zone c", limit, &|| {
        let l = leaders();
        l.len() > before
            && l.iter().filter(|(z, _)| z == "zone=c").count() == 1
            && l.iter().filter(|(z, _)| z == "zone=b").count() == l.len() - 1
    });
    // Its rows read as before, through every server.
    for &p in &sql_ports {
        assert_eq!(
            until_ok(p, "SELECT count(*) FROM placed", limit)[0][0],
            Value::Int(3)
        );
    }
    // A time in the past read through zone a's server, which leads
    // nothing of the table: its own member answers once the range is
    // closed past it (the first read sent to the leader starts that).
    until_ok(sql_ports[0], "INSERT INTO placed VALUES (4)", limit);
    let t0 = text(&until_ok(sql_ports[0], "SELECT now()::text", limit)[0][0]);
    until_ok(sql_ports[0], "INSERT INTO placed VALUES (5)", limit);
    std::thread::sleep(Duration::from_millis(3500));
    let served = || match &until_ok(
        node_ports[0],
        "SELECT follower_reads FROM nc_catalog.nodes WHERE self",
        limit,
    )[0][0]
    {
        Value::Int(n) => *n,
        other => panic!("not a count: {other:?}"),
    };
    let before = served();
    let past = format!("SELECT count(*) FROM placed AS OF SYSTEM TIME '{t0}'");
    until(
        "a read in the past answered by zone a's own member",
        limit,
        &|| {
            let r = until_ok(sql_ports[0], &past, limit);
            assert_eq!(r[0][0], Value::Int(4), "as of {t0}");
            served() > before
        },
    );
    // The same through every server.
    for &p in &sql_ports {
        assert_eq!(until_ok(p, &past, limit)[0][0], Value::Int(4));
    }
    // follower_read_timestamp(): 3 s ago, past both rows.
    let r = until_ok(
        sql_ports[0],
        "SELECT count(*) FROM placed AS OF SYSTEM TIME follower_read_timestamp()",
        limit,
    );
    assert_eq!(r[0][0], Value::Int(5));
    let _ = std::fs::remove_dir_all(&root);
}
