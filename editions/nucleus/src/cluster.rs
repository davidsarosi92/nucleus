//! `nucleus cluster status` (PLAN.md §M17.5 R6): the members of a cluster,
//! each as it sees itself — its role, epoch and lease, and its
//! replication (a replica's lag, a primary's replicas) — in a table, as
//! Patroni's `patronictl list` shows one.  The members are the ones the
//! server connected to names (`nc_catalog.cluster`); each is asked over a
//! connection of its own, with the same options.  A server not in a
//! cluster is shown alone, with its replicas.

use crate::sql::{Backend, Res, Target};

type Result<T> = std::result::Result<T, String>;

const USAGE: &str = "\
usage: nucleus cluster status [connection options of nucleus sql]
  every member of the cluster the server belongs to (as a superuser):
  its role, epoch, lease, and lag or replicas, each asked in turn; a
  member that cannot be reached is said so. A server not in a cluster:
  itself and its replicas.

usage: nucleus cluster init <dir> --address host:port [--locality k=v,...]
                            [--replicas n]
  makes <dir> a new cluster's first node of ranges (PLAN.md §M20): the
  cluster's system range and one range of every key, n voters wanted
  for each (3 by default; given as nodes join). Then start it with
  `nucleus server --dir <dir> --listen host:port`; other servers join
  with --join host:port.

usage: nucleus cluster kv get|put|delete|cas <key> [<value>...]
                          [connection options of nucleus sql]
  a call on the cluster's replicated key-value store, through any of its
  servers (a superuser). Keys and values take \\xNN escapes; keys start
  at \\x01. cas <key> <from|-> <to|->: '-' is no value.
";

pub fn run(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("status") => status(&args[1..]),
        Some("init") => init(&args[1..]),
        Some("kv") => kv(&args[1..]),
        Some("--help" | "-h" | "help") => {
            print!("{USAGE}");
            Ok(())
        }
        _ => Err(format!("nucleus cluster: status, init or kv\n{USAGE}")),
    }
}

/// `nucleus cluster init`.
fn init(args: &[String]) -> Result<()> {
    let mut dir = None;
    let mut address = None;
    let mut locality = String::new();
    let mut replicas = 3u8;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| it.next().cloned().ok_or(format!("{a} needs {what}"));
        match a.as_str() {
            "--address" => address = Some(value("host:port")?),
            "--locality" => locality = value("k=v,...")?,
            "--replicas" => {
                let n = value("a number")?;
                replicas = n
                    .parse()
                    .ok()
                    .filter(|&n: &u8| (1..=7).contains(&n))
                    .ok_or(format!("--replicas {n}: 1 to 7"))?;
            }
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n{USAGE}")),
            s => dir = Some(s.to_string()),
        }
    }
    let dir = dir.ok_or(format!("cluster init: a directory\n{USAGE}"))?;
    let address = address.ok_or("cluster init: --address host:port (where others reach it)")?;
    let at = std::path::Path::new(&dir).join(crate::server::NODE_DIR);
    let id = nucleus_server::kvnode::init(&at, &address, &locality, replicas)
        .map_err(|e| format!("cluster init: {e}"))?;
    println!("node {id:x}: a new cluster's first, at {address}");
    Ok(())
}

/// `nucleus cluster kv`.
fn kv(args: &[String]) -> Result<()> {
    use nucleus_wire::kv::{Op, Reply};
    let mut words = Vec::new();
    let mut target = Target::new("nucleus cluster kv");
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a.starts_with('-') {
            let mut value = |what: &str| it.next().cloned().ok_or(format!("{a} needs {what}"));
            if !target.option(a, &mut value)? {
                return Err(format!("unknown option {a}\n{USAGE}"));
            }
        } else {
            words.push(a.as_str());
        }
    }
    let bytes = |s: &str| crate::kv::unescape(s);
    let opt = |s: &str| {
        if s == "-" {
            Ok(None)
        } else {
            bytes(s).map(Some)
        }
    };
    let op = match words[..] {
        ["get", k] => Op::Get { key: bytes(k)? },
        ["put", k, v] => Op::Put {
            key: bytes(k)?,
            value: bytes(v)?,
        },
        ["delete", k] => Op::Delete { key: bytes(k)? },
        ["cas", k, from, to] => Op::Cas {
            key: bytes(k)?,
            from: opt(from)?,
            to: opt(to)?,
        },
        _ => return Err(format!("cluster kv: get, put, delete or cas\n{USAGE}")),
    };
    let Backend::Remote(mut client) = target.open()? else {
        return Err("cluster kv: a server (--host), not a directory".into());
    };
    match client.kv(&op, 0).map_err(|e| e.to_string())? {
        Reply::Done(Some(v)) => println!("{}", crate::kv::escape(&v)),
        Reply::Done(None) => {
            if matches!(op, Op::Get { .. }) {
                println!("(none)");
            }
        }
        Reply::Unknown => {
            return Err("cluster kv: no answer in time: it may have taken effect".into());
        }
        Reply::Unavailable => {
            return Err("cluster kv: unavailable (no leader reached): not taken effect".into());
        }
    }
    Ok(())
}

/// The connection options given, and a target to `host` with them.
fn target(options: &[String], host: Option<&str>) -> Result<Target> {
    let mut target = Target::new("nucleus cluster");
    let mut it = options.iter();
    while let Some(a) = it.next() {
        let mut value = |what: &str| it.next().cloned().ok_or(format!("{a} needs {what}"));
        if !target.option(a, &mut value)? {
            return Err(format!("unknown option {a}\n{USAGE}"));
        }
    }
    if let Some(h) = host {
        let mut once = Some(h.to_string());
        target.option("-h", &mut |_| Ok(once.take().unwrap_or_default()))?;
    }
    Ok(target)
}

/// The first server of `-h`/`--host`, as given.
fn given_host(options: &[String]) -> Option<String> {
    let at = options.iter().position(|a| a == "-h" || a == "--host")?;
    let hosts = options.get(at + 1)?;
    hosts.split(',').next().map(str::to_string)
}

/// A statement's rows, every cell text (`None`: NULL).
fn rows(b: &mut Backend, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
    let mut out = Vec::new();
    for r in b.execute(sql)? {
        match r {
            Ok(Res::Rows(t)) => out.extend(t.rows),
            Ok(Res::Command(_)) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(out)
}

fn truthy(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("t" | "true"))
}

/// What one member says of itself.
#[derive(Debug, Default)]
struct Seen {
    role: String,
    epoch: String,
    lease: String,
    lag: String,
    state: String,
}

/// Asks the member `b` is connected to.
fn ask(b: &mut Backend) -> Result<Seen> {
    let me = rows(
        b,
        "SELECT role, epoch, leased FROM nc_catalog.cluster WHERE self",
    )?;
    let links = rows(
        b,
        "SELECT role, slot, peer, connected, lag_commits, lag_seconds, error \
         FROM nc_catalog.replication WHERE branch = 'main' ORDER BY slot",
    )?;
    let cell = |r: &Vec<Option<String>>, i: usize| r.get(i).cloned().flatten();
    let mut seen = Seen::default();
    if let Some(r) = me.first() {
        seen.role = cell(r, 0).unwrap_or_default();
        seen.epoch = cell(r, 1).unwrap_or_default();
        if seen.role == "primary" {
            seen.lease = if truthy(&cell(r, 2)) { "held" } else { "none" }.into();
        }
    }
    let lag = |r: &Vec<Option<String>>| {
        let commits = cell(r, 4).unwrap_or_else(|| "?".into());
        match cell(r, 5) {
            Some(s) => format!("{commits} ({s} s)"),
            None => commits,
        }
    };
    let mut replicas = Vec::new();
    for r in &links {
        let role = cell(r, 0).unwrap_or_default();
        if role == "replica" {
            if seen.role.is_empty() {
                seen.role = "replica".into();
            }
            seen.lag = lag(r);
            let peer = cell(r, 2).unwrap_or_default();
            seen.state = match (truthy(&cell(r, 3)), cell(r, 6)) {
                (true, _) => format!("following {peer}"),
                (false, Some(e)) => format!("not following {peer}: {e}"),
                (false, None) => format!("not following {peer}"),
            };
        } else {
            if seen.role.is_empty() {
                seen.role = role;
            }
            let slot = cell(r, 1).unwrap_or_default();
            replicas.push(if truthy(&cell(r, 3)) {
                format!("{slot} {} behind", lag(r))
            } else {
                match cell(r, 6) {
                    Some(e) => format!("{slot} away: {e}"),
                    None => format!("{slot} away"),
                }
            });
        }
    }
    if seen.role.is_empty() {
        seen.role = "primary".into();
    }
    if !replicas.is_empty() {
        seen.state = format!("replicas: {}", replicas.join(", "));
    }
    Ok(seen)
}

fn status(args: &[String]) -> Result<()> {
    if args.iter().any(|a| a == "--help") {
        print!("{USAGE}");
        return Ok(());
    }
    let mut b = target(args, None)?.open()?;
    let members = rows(
        &mut b,
        "SELECT name, host, port, self FROM nc_catalog.cluster ORDER BY name",
    );
    let mut table: Vec<[String; 7]> = Vec::new();
    let line = |name: String, at: String, s: Result<Seen>| match s {
        Ok(s) => [name, at, s.role, s.epoch, s.lease, s.lag, s.state],
        Err(e) => [
            name,
            at,
            "?".into(),
            String::new(),
            String::new(),
            String::new(),
            format!("unreachable: {e}"),
        ],
    };
    let members = members?;
    if members.is_empty() {
        // Not in a cluster: this server alone.
        let s = ask(&mut b);
        b.close()?;
        table.push(line("(this server)".into(), String::new(), s));
    } else {
        let mut b = Some(b);
        for m in &members {
            let cell = |i: usize| m.get(i).cloned().flatten().unwrap_or_default();
            let (name, host, port) = (cell(0), cell(1), cell(2));
            let at = if host.is_empty() {
                // Itself: as it was reached.
                given_host(args).unwrap_or_default()
            } else if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            };
            let s = if truthy(&m.get(3).cloned().flatten()) {
                match b.take() {
                    Some(mut own) => {
                        let s = ask(&mut own);
                        own.close()?;
                        s
                    }
                    None => Err("asked already".into()),
                }
            } else {
                target(args, Some(&at)).and_then(|t| {
                    let mut other = t.open()?;
                    let s = ask(&mut other);
                    other.close()?;
                    s
                })
            };
            table.push(line(name, at, s));
        }
        if let Some(own) = b {
            own.close()?;
        }
    }
    print!("{}", render(&table));
    let writing: Vec<&str> = table
        .iter()
        .filter(|r| r[2] == "primary" && r[4] != "none")
        .map(|r| r[0].as_str())
        .collect();
    match writing.as_slice() {
        [] => println!("no member takes writes"),
        [one] => println!("taking writes: {one}"),
        more => println!("more than one member takes writes: {}", more.join(", ")),
    }
    Ok(())
}

/// The rows under their headings, each column as wide as its widest.
fn render(rows: &[[String; 7]]) -> String {
    let head = [
        "member", "address", "role", "epoch", "lease", "lag", "state",
    ];
    let mut width: Vec<usize> = head.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (w, c) in width.iter_mut().zip(r) {
            *w = (*w).max(c.chars().count());
        }
    }
    let mut out = String::new();
    let mut put = |cells: &[&str]| {
        let mut l = String::new();
        for (i, (c, w)) in cells.iter().zip(&width).enumerate() {
            if i + 1 == cells.len() {
                l.push_str(c);
            } else {
                l.push_str(&format!("{c:<w$}  "));
            }
        }
        out.push_str(l.trim_end());
        out.push('\n');
    };
    put(&head);
    for r in rows {
        put(&r.iter().map(String::as_str).collect::<Vec<_>>());
    }
    out
}
