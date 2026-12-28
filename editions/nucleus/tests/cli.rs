// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The `nucleus` binary end to end.

mod ports;
use ports::spare_ports;

use std::io::Write;
use std::process::{Command, Stdio};

fn nucleus(args: &[&str], stdin: &str) -> (bool, String) {
    nucleus_with(args, stdin, &[])
}

/// [`nucleus`] with environment variables `env` set.
fn nucleus_with(args: &[&str], stdin: &str, env: &[(String, String)]) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    // Read as it comes (a full pipe would stop the child), and waited for
    // a bounded time: a command that never ends fails the test, not
    // hangs it (CI waited 2.5 h on a `cluster decommission --wait`).
    let drain = |mut r: Box<dyn std::io::Read + Send>| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = r.read_to_end(&mut v);
            v
        })
    };
    let stdout = drain(Box::new(child.stdout.take().unwrap()));
    let stderr = drain(Box::new(child.stderr.take().unwrap()));
    let deadline = std::time::Instant::now() + COMMAND_LIMIT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let mut text = String::from_utf8_lossy(&stdout.join().unwrap()).into_owned()
        + &String::from_utf8_lossy(&stderr.join().unwrap());
    if status.is_none() {
        text += &format!("\n(killed: not done in {COMMAND_LIMIT:?}: nucleus {args:?})");
    }
    (status.is_some_and(|s| s.success()), text)
}

/// The longest a `nucleus` command of these tests may run.
const COMMAND_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);

/// The server's line saying where it listens (`… listening on …`): the
/// lines before it (a key made at first use, §M14.30 K1) passed over.
fn listening_line(stderr: std::process::ChildStderr) -> String {
    use std::io::BufRead;
    let mut r = std::io::BufReader::new(stderr);
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap() == 0 || line.contains(" listening on ") {
            return line;
        }
    }
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nucleus-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn version() {
    let (ok, out) = nucleus(&["--version"], "");
    assert!(
        ok && out.starts_with("nucleus ")
            && out.contains("Original author: Dávid Sárosi.")
            // The versions docs/compatibility.md matches against (§M28 D1).
            && out.contains(&format!("protocol 1–{}", nucleus_wire::VERSION))
            && out.contains("extension API ")
            && out.contains(&format!("level {}", nucleus_storage::compat::LEVEL)),
        "{out}"
    );
}

#[test]
fn help_is_not_a_directory() {
    for cmd in [
        "server", "init", "kv", "restore", "keys", "branch", "upgrade",
    ] {
        let (ok, out) = nucleus(&[cmd, "--help"], "");
        assert!(ok && out.contains("nucleus server"), "{cmd}: {out}");
        assert!(!std::path::Path::new("--help").exists(), "{cmd}");
    }
}

/// `nucleus upgrade` (PLAN.md §M29 U2) on a database at this build's
/// level: its status, nothing to do, nothing kept; a database a newer
/// release made refused by the check, naming that release.
#[test]
fn upgrade_status_and_check() {
    let dir = temp_dir("upgrade");
    let d = dir.to_str().unwrap();
    assert!(nucleus(&["kv", d, "put", "k", "v"], "").0);
    let (ok, out) = nucleus(&["upgrade", d, "status"], "");
    assert!(
        ok && out.contains("level            1") && out.contains("last upgrade     none"),
        "{out}"
    );
    let (ok, out) = nucleus(&["upgrade", d, "check"], "");
    assert!(ok && out.contains("nothing to upgrade"), "{out}");
    let (ok, out) = nucleus(&["upgrade", d, "finalize"], "");
    assert!(ok && out.contains("nothing to finalize"), "{out}");
    let (ok, out) = nucleus(&["upgrade", d, "forget-backup"], "");
    assert!(ok && out.contains("no backup kept"), "{out}");
    // As a release with a higher level would leave it.
    {
        let fs = nucleus_platform::real::RealPlatform::new().unwrap();
        let p =
            nucleus_storage::Pager::open(nucleus_platform::Platform::fs(&fs), &dir.join("data"))
                .unwrap();
        p.set_meta(
            nucleus_storage::compat::META_LEVEL,
            u64::from(nucleus_storage::compat::READS) + 1,
        )
        .unwrap();
        p.set_meta(
            nucleus_storage::compat::META_RAISED_BY,
            nucleus_storage::compat::pack(9, 1, 0),
        )
        .unwrap();
        p.sync().unwrap();
        p.close().unwrap();
    }
    let (ok, out) = nucleus(&["upgrade", d, "check"], "");
    assert!(!ok && out.contains("9.1.0"), "{out}");
    let (ok, out) = nucleus(&["kv", d, "get", "k"], "");
    assert!(!ok && out.contains("9.1.0"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn one_shot_commands_persist() {
    let dir = temp_dir("oneshot");
    let d = dir.to_str().unwrap();
    assert!(nucleus(&["kv", d, "put", "greeting", "hello world"], "").0);
    assert!(nucleus(&["kv", d, "put", "bin", "\\x00\\xff"], "").0);
    assert_eq!(
        nucleus(&["kv", d, "get", "greeting"], "").1,
        "hello world\n"
    );
    assert_eq!(nucleus(&["kv", d, "get", "bin"], "").1, "\\x00\\xff\n");
    assert!(nucleus(&["kv", d, "delete", "bin"], "").0);
    assert_eq!(
        nucleus(&["kv", d, "scan"], "").1,
        "greeting = hello world\n(1 rows)\n"
    );
    assert_eq!(nucleus(&["kv", d, "get", "bin"], "").1, "(not found)\n");
    let (ok, out) = nucleus(&["kv", d, "frobnicate"], "");
    assert!(!ok && out.contains("unknown command"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn shell_with_transactions() {
    let dir = temp_dir("shell");
    let d = dir.to_str().unwrap();
    let script = "put a 1\nbegin\nput b 2\nput c 3\nrollback\nbegin\nput d 4\ncommit\nscan\nget nope\nbogus\nquit\n";
    let (ok, out) = nucleus(&["kv", d], script);
    assert!(ok, "{out}");
    assert!(out.contains("a = 1\nd = 4\n(2 rows)\n"), "{out}");
    assert!(
        out.contains("(not found)") && out.contains("unknown command"),
        "{out}"
    );
    // An open transaction at end of input is rolled back.
    let (_, out) = nucleus(&["kv", d], "begin\nput z 9\n");
    assert!(out.contains("rolled back"), "{out}");
    assert_eq!(nucleus(&["kv", d, "get", "z"], "").1, "(not found)\n");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sql_shell_and_command() {
    let dir = temp_dir("sql");
    let d = dir.to_str().unwrap();
    let script = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);\nINSERT INTO t VALUES (1, 'one'),\n  (2, NULL);\nSELECT * FROM t ORDER BY id;\n";
    let (ok, out) = nucleus(&["sql", d], script);
    assert!(ok, "{out}");
    assert!(out.contains("CREATE TABLE\nINSERT 0 2\n id | name \n----+------\n 1  | one  \n 2  |      \n(2 rows)\n"), "{out}");
    let (ok, out) = nucleus(&["sql", d, "-c", "SELECT count(*) AS n FROM t"], "");
    assert!(ok && out.contains(" n \n---\n 2 \n(1 row)"), "{out}");
    let (ok, out) = nucleus(&["sql", d, "-c", "SELECT * FROM nope"], "");
    assert!(
        !ok && out.contains("ERROR:  relation \"nope\" does not exist (42P01)"),
        "{out}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// PLAN.md §M14.18 O3: a repository of backups — a full one, then what
/// changed — and `nucleus restore --at` to any of them.
#[test]
fn backups_restored_to_a_point() {
    let dir = temp_dir("backups");
    let (db, repo) = (dir.join("db"), dir.join("repo"));
    let (d, r) = (db.to_str().unwrap(), repo.to_str().unwrap());
    let sql = |q: &str| {
        let (ok, out) = nucleus(&["sql", d, "-c", q], "");
        assert!(ok, "{q}: {out}");
        out
    };
    sql("CREATE TABLE t (id INT PRIMARY KEY, v TEXT); \
         INSERT INTO t SELECT g, 'v' || g FROM generate_series(1, 2000) g");
    let first = sql(&format!("BACKUP TO '{r}'"));
    assert!(
        first.contains("| full ") && first.contains("000001-full"),
        "{first}"
    );
    sql("UPDATE t SET v = 'changed' WHERE id <= 10; DELETE FROM t WHERE id > 1990");
    let second = sql(&format!("BACKUP TO '{r}'"));
    assert!(
        second.contains("| incremental ") && second.contains("000002-incr"),
        "{second}"
    );
    let count = |at: &str| {
        // (A time's colons are no file name on Windows.)
        let name: String = at
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let out = dir.join(format!("restored-{name}"));
        let o = out.to_str().unwrap();
        let mut args = vec!["restore", r, o];
        if !at.is_empty() {
            args.extend(["--at", at]);
        }
        let (ok, text) = nucleus(&args, "");
        assert!(ok, "{text}");
        let (ok, text) = nucleus(
            &[
                "sql",
                o,
                "-c",
                "SELECT count(*) || ' ' || sum(CASE WHEN v = 'changed' THEN 1 ELSE 0 END) AS n FROM t",
            ],
            "",
        );
        assert!(ok, "{text}");
        (text.lines().nth(2).unwrap_or("").trim().to_string(), text)
    };
    let (latest, text) = count("");
    assert_eq!(latest, "1990 10", "{text}");
    assert_eq!(count("000001-full").0, "2000 0");
    // By time: the last made by then — none before the first.
    assert_eq!(count("2999-01-01 00:00:00+00").0, "1990 10");
    let x = dir.join("x");
    let x = x.to_str().unwrap();
    let (ok, out) = nucleus(&["restore", r, x, "--at", "2000-01-01 00:00:00+00"], "");
    assert!(!ok && out.contains("no backup made by then"), "{out}");
    // Not restored: not made either.
    assert!(!dir.join("x").exists());
    let (ok, out) = nucleus(&["restore", r, x, "--at", "yesterday-ish"], "");
    assert!(
        !ok && out.contains("not a commit, a backup or a time"),
        "{out}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `:memory:` (PLAN.md §M14.17 E2): a database in the process, no
/// directory made; gone when it ends.
#[test]
fn a_database_in_memory() {
    let cwd = temp_dir("memory");
    std::fs::create_dir_all(&cwd).unwrap();
    let run = |args: &[&str], stdin: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                c.stdin.take().unwrap().write_all(stdin.as_bytes())?;
                c.wait_with_output()
            })
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
    };
    let out = run(
        &["sql", ":memory:"],
        "CREATE TABLE t (x INT);\nINSERT INTO t VALUES (1), (2);\nSELECT sum(x) AS s FROM t;\n",
    );
    assert!(out.contains(" s \n---\n 3 \n(1 row)"), "{out}");
    // Gone: a new process starts empty.
    let out = run(&["sql", ":memory:", "-c", "SELECT * FROM t"], "");
    assert!(out.contains("42P01"), "{out}");
    let out = run(&["kv", ":memory:"], "put a 1\nget a\n");
    assert!(out.contains('1'), "{out}");
    assert_eq!(
        std::fs::read_dir(&cwd).unwrap().count(),
        0,
        "a file was made"
    );
    std::fs::remove_dir_all(&cwd).unwrap();
}

/// `db.<collection>.<method>(…)` lines: MongoDB's shell's requests on a
/// collection's documents, in its relaxed syntax (PLAN.md §M16 Q4).
#[test]
fn the_shells_document_requests() {
    let (ok, out) = nucleus(
        &["sql", ":memory:"],
        "CREATE COLLECTION people;\n\
         db.people.insertMany([{_id: 1, name: 'ann', age: 34}, {_id: 2, name: \"bob\", age: 25, tags: ['x',]}])\n\
         db.people.updateOne({name: 'cy'}, {$set: {age: 40}}, {upsert: true});\n\
         db.people.updateMany({\n  age: {$lt: 30}\n}, {$inc: {age: 1}})\n\
         db.people.find({age: {$gte: 20}}, {name: 1, _id: 0}).sort({age: -1, name: 1}).skip(1).limit(1)\n\
         db.people.countDocuments({tags: 'x'})\n",
    );
    assert!(ok, "{out}");
    assert!(out.contains(" 0       | 0        | \""), "{out}"); // the upsert
    assert!(out.contains(" 1       | 1        |"), "{out}");
    assert!(
        out.contains(" doc             \n-----------------\n {\"name\": \"ann\"} \n(1 row)"),
        "{out}"
    );
    assert!(out.ends_with(" n \n---\n 1 \n(1 row)\n"), "{out}");
    // Not a request it knows; a chained call on its own line; a bad filter.
    let (ok, out) = nucleus(
        &["sql", ":memory:"],
        "CREATE COLLECTION c;\ndb.c.drop()\ndb.c.find()\n  .limit(1)\ndb.c.find({a: {$where: 1}})\n",
    );
    assert!(!ok);
    assert!(
        out.contains("db.c.drop: not a request ncsql knows"),
        "{out}"
    );
    assert!(out.contains(".limit(1) belongs on the line"), "{out}");
    // Checked before any document: the collection is empty.
    assert!(
        out.contains("unknown operator in a filter: $where (22023)"),
        "{out}"
    );
    let (ok, out) = nucleus(&["sql", ":memory:", "-c", "db.nope.countDocuments({})"], "");
    assert!(!ok && out.contains("42P01"), "{out}");
}

/// `nucleus init` with no password given makes one, shown once, which
/// then logs in (§M14.17 E2).
#[test]
fn init_makes_a_password() {
    let dir = temp_dir("init");
    let d = dir.to_str().unwrap();
    let (ok, out) = nucleus(&["init", d], "\n");
    assert!(ok, "{out}");
    let password = out
        .lines()
        .find_map(|l| l.strip_prefix("its password, shown this once: "))
        .unwrap_or_else(|| panic!("{out}"))
        .to_string();
    assert_eq!(password.len(), 20);
    assert!(password.chars().all(|c| c.is_ascii_alphanumeric()));
    assert!(out.contains(&format!("nucleus server {d}")), "{out}");
    let (ok, out) = nucleus(&["init", d], "\n");
    assert!(!ok && out.contains("already has an administrator"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A script's statements end at a `;` of their own: not one inside a
/// `$$ … $$`, a string over several lines or a comment (§M30 A9).
#[test]
fn a_scripts_statements_end_at_their_own_semicolons() {
    let (ok, out) = nucleus(
        &["sql", ":memory:"],
        "CREATE TABLE t (id int PRIMARY KEY, s text); -- made;\n\
         INSERT INTO t VALUES (1, $body$\nBEGIN;\n  it's;\nEND;\n$body$);\n\
         INSERT INTO t VALUES (2, 'one;\ntwo');\n\
         /* not;\n this; */ SELECT count(*) AS n, min(length(s)) AS a, max(length(s)) AS b FROM t;\n",
    );
    assert!(ok, "{out}");
    let row: Vec<&str> = out.lines().filter(|l| l.contains('|')).collect();
    assert_eq!(
        row.last().map(|l| l.replace(' ', "")),
        Some("2|8|21".into()),
        "{out}"
    );
}

/// `nucleus migrate` (PLAN.md §M14.16 M2): files applied in order, each
/// with its record in one transaction; reverted; checked.
#[test]
fn migrations_up_and_down() {
    let root = temp_dir("migrate");
    let (db, m) = (root.join("db"), root.join("migrations"));
    std::fs::create_dir_all(&m).unwrap();
    let (d, md) = (db.to_str().unwrap(), m.to_str().unwrap());
    let migrate = |args: &[&str]| {
        let mut all = vec!["migrate"];
        all.extend_from_slice(args);
        all.extend_from_slice(&[d, "--dir", md]);
        nucleus(&all, "")
    };
    let write = |name: &str, text: &str| std::fs::write(m.join(name), text).unwrap();
    write(
        "1_dept.sql",
        "-- migrate:up\nCREATE TABLE dept (id int PRIMARY KEY, name text);\n-- migrate:down\nDROP TABLE dept;\n",
    );
    write(
        "2_emp.sql",
        "-- migrate:up\nCREATE TABLE emp (id int PRIMARY KEY, dept_id int REFERENCES dept (id));\nCREATE INDEX emp_dept ON emp (dept_id)\n-- migrate:down\nDROP TABLE emp;\n",
    );
    let (ok, out) = migrate(&["status"]);
    assert!(
        ok && out.contains("1  dept") && out.matches("pending").count() == 2,
        "{out}"
    );
    let (ok, out) = migrate(&["up", "--to", "1"]);
    assert!(
        ok && out.contains("applied 1_dept") && !out.contains("2_emp"),
        "{out}"
    );
    let (ok, out) = migrate(&["up"]);
    assert!(ok && out.contains("applied 2_emp"), "{out}");
    let (ok, out) = migrate(&["up"]);
    assert!(ok && out.contains("up to date"), "{out}");
    let (ok, out) = nucleus(
        &[
            "sql",
            d,
            "-c",
            "SELECT version, name FROM nc_catalog.migrations",
        ],
        "",
    );
    assert!(
        ok && out.contains(" 1       | dept") && out.contains(" 2       | emp"),
        "{out}"
    );

    // A failing migration leaves nothing: not its first table, not its record.
    write(
        "3_bad.sql",
        "-- migrate:up\nCREATE TABLE half (id int PRIMARY KEY);\nCREATE TABLE emp (id int);\n-- migrate:down\nDROP TABLE half;\n",
    );
    let (ok, out) = migrate(&["up"]);
    assert!(
        !ok && out.contains("3_bad") && out.contains("42P07"),
        "{out}"
    );
    let (ok, out) = nucleus(
        &[
            "sql",
            d,
            "-c",
            "SELECT count(*) FROM nc_catalog.tables WHERE name = 'half'",
        ],
        "",
    );
    assert!(ok && out.contains(" 0"), "{out}");
    std::fs::remove_file(m.join("3_bad.sql")).unwrap();

    // An applied file changed is refused; so is a new one older than the newest.
    let two = std::fs::read_to_string(m.join("2_emp.sql")).unwrap();
    write("2_emp.sql", &two.replace("CREATE INDEX", "CREATE  INDEX"));
    let (ok, out) = migrate(&["up"]);
    assert!(!ok && out.contains("changed since it was applied"), "{out}");
    let (_, out) = migrate(&["status"]);
    assert!(out.contains("CHANGED"), "{out}");
    write("2_emp.sql", &two);
    write("0_early.sql", "-- migrate:up\nSELECT 1;\n");
    let (ok, out) = migrate(&["up"]);
    assert!(
        !ok && out.contains("older than the newest applied"),
        "{out}"
    );
    std::fs::remove_file(m.join("0_early.sql")).unwrap();

    // Down: the newest, then all.
    let (ok, out) = migrate(&["down"]);
    assert!(ok && out.contains("reverted 2_emp"), "{out}");
    let (ok, out) = nucleus(&["sql", d, "-c", "SELECT * FROM emp"], "");
    assert!(!ok && out.contains("42P01"), "{out}");
    let (ok, out) = migrate(&["up"]);
    assert!(ok && out.contains("applied 2_emp"), "{out}");
    let (ok, out) = migrate(&["down", "--all"]);
    assert!(
        ok && out.contains("reverted 2_emp") && out.contains("reverted 1_dept"),
        "{out}"
    );
    let (ok, out) = migrate(&["status"]);
    assert!(ok && out.matches("pending").count() == 2, "{out}");

    // Outside a block when it says so: a branch made by a migration.
    write(
        "3_branch.sql",
        "-- migrate:up transaction:false\nCREATE BRANCH trial;\n-- migrate:down transaction:false\nDROP BRANCH trial;\n",
    );
    let (ok, out) = migrate(&["up"]);
    assert!(ok && out.contains("applied 3_branch"), "{out}");
    let (ok, out) = migrate(&["down"]);
    assert!(ok && out.contains("reverted 3_branch"), "{out}");

    // `new`: a file named by the time, both directions in it.
    let (ok, out) = nucleus(&["migrate", "new", "Add Notes!", "--dir", md], "");
    assert!(ok && out.trim_end().ends_with("_add_notes.sql"), "{out}");
    let made = std::fs::read_to_string(out.trim_end()).unwrap();
    assert_eq!(made, "-- migrate:up\n\n\n-- migrate:down\n\n");
    std::fs::remove_dir_all(&root).unwrap();
}

/// `nucleus migrate up --dry-run` and `diff` (PLAN.md §M14.16 M4): on a
/// branch dropped after; the statements from the files' schema to the
/// database's, as a new migration — locally and against a server.
#[test]
fn migrations_dry_run_and_diff() {
    let root = temp_dir("migrate-diff");
    let (db, m) = (root.join("db"), root.join("migrations"));
    std::fs::create_dir_all(&m).unwrap();
    let (d, md) = (db.to_str().unwrap(), m.to_str().unwrap());
    std::fs::write(
        m.join("1_notes.sql"),
        "-- migrate:up\nCREATE TABLE notes (id int PRIMARY KEY, body text);\n-- migrate:down\nDROP TABLE notes;\n",
    )
    .unwrap();
    let migrate = |at: &[&str], args: &[&str]| {
        let mut all = vec!["migrate"];
        all.extend_from_slice(args);
        all.extend_from_slice(at);
        all.extend_from_slice(&["--dir", md]);
        nucleus(&all, "")
    };
    let local = [d];
    let (ok, out) = migrate(&local, &["up", "--dry-run"]);
    assert!(
        ok && out.contains("applied 1_notes")
            && out.contains("+ CREATE TABLE notes")
            && out.contains("nothing was changed"),
        "{out}"
    );
    let (ok, out) = migrate(&local, &["status"]);
    assert!(ok && out.contains("pending"), "{out}");
    let (ok, out) = nucleus(
        &["sql", d, "-c", "SELECT name FROM nc_catalog.branches"],
        "",
    );
    assert!(ok && !out.contains("dry_run"), "{out}");
    // A diff needs every file applied.
    let (ok, out) = migrate(&local, &["diff"]);
    assert!(!ok && out.contains("pending"), "{out}");
    let (ok, out) = migrate(&local, &["up"]);
    assert!(ok, "{out}");
    let (ok, out) = migrate(&local, &["diff"]);
    assert!(ok && out.contains("no difference"), "{out}");
    let (ok, out) = nucleus(
        &[
            "sql",
            d,
            "-c",
            "ALTER TABLE notes ADD COLUMN tag text DEFAULT 'misc'; CREATE INDEX notes_tag ON notes (tag)",
        ],
        "",
    );
    assert!(ok, "{out}");

    // Against a server: the same, over the network.
    let mut server = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["server", d, "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let first = listening_line(server.stderr.take().unwrap());
    let addr = first
        .split_whitespace()
        .find(|w| w.starts_with("127.0.0.1:"))
        .unwrap_or_else(|| panic!("no address in {first:?}"))
        .to_string();
    let remote = ["-h", addr.as_str()];
    let (ok, out) = migrate(&remote, &["diff"]);
    assert!(
        ok && out.contains("ALTER TABLE notes ADD COLUMN tag text DEFAULT 'misc';")
            && out.contains("CREATE INDEX notes_tag ON notes (tag);"),
        "{out}"
    );
    let (ok, out) = migrate(&remote, &["diff", "--new", "tags"]);
    assert!(ok && out.contains("recorded as applied"), "{out}");
    let made = std::fs::read_dir(&m)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with("_tags.sql"))
        .unwrap();
    let text = std::fs::read_to_string(&made).unwrap();
    assert!(
        text.contains("-- migrate:down\nDROP INDEX notes_tag;\nALTER TABLE notes DROP COLUMN tag;"),
        "{text}"
    );
    let (ok, out) = migrate(&remote, &["diff"]);
    assert!(ok && out.contains("no difference"), "{out}");
    // A dry run of the way down, on a branch over the network.
    let (ok, out) = migrate(&remote, &["down", "--dry-run"]);
    assert!(
        ok && out.contains("reverted ")
            && out.contains("- CREATE INDEX notes_tag")
            && out.contains("nothing was changed"),
        "{out}"
    );
    let (ok, out) = migrate(&remote, &["status"]);
    assert!(ok && out.matches("applied").count() == 2, "{out}");
    server.kill().unwrap();
    server.wait().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// `nucleus dump --schema` (PLAN.md §M14.16 M1): the schema as SQL,
/// which makes the same schema in another database.
#[test]
fn the_schema_dumped_replays() {
    let (a, b) = (temp_dir("dump-a"), temp_dir("dump-b"));
    let (da, db) = (a.to_str().unwrap(), b.to_str().unwrap());
    let (ok, out) = nucleus(
        &["sql", da],
        "CREATE TABLE dept (id int PRIMARY KEY, name text NOT NULL UNIQUE);\n\
         CREATE TABLE emp (id int PRIMARY KEY, dept_id int REFERENCES dept (id), pay numeric(10,2) CHECK (pay > 0));\n\
         CREATE INDEX emp_dept ON emp (dept_id);\n\
         COMMENT ON TABLE emp IS 'people';\n\
         INSERT INTO dept VALUES (1, 'eng');\n",
    );
    assert!(ok, "{out}");
    let (ok, schema) = nucleus(&["dump", "--schema", da], "");
    assert!(ok, "{schema}");
    assert!(
        schema.contains("CREATE INDEX emp_dept ON emp (dept_id);\n")
            && schema.contains("COMMENT ON TABLE emp IS 'people';\n")
            && !schema.contains("eng"),
        "{schema}"
    );
    let (ok, out) = nucleus(&["sql", db], &schema);
    assert!(ok, "{out}");
    let (ok, again) = nucleus(&["dump", "--schema", db], "");
    assert!(ok && again == schema, "{again}");
    let (ok, out) = nucleus(&["dump", da], "");
    assert!(!ok && out.contains("--schema"), "{out}");
    std::fs::remove_dir_all(&a).unwrap();
    std::fs::remove_dir_all(&b).unwrap();
}

#[test]
fn code_from_the_schema() {
    // The generated code compiled and run is scripts/driver-tests.sh's
    // codegen step; here, what the command takes and refuses.
    let a = temp_dir("codegen");
    let da = a.to_str().unwrap();
    let (ok, out) = nucleus(
        &["sql", da],
        "CREATE TYPE mood AS ENUM ('sad', 'ok');\n\
         CREATE TABLE emp (id int PRIMARY KEY, name text NOT NULL, mood mood, pay numeric(10,2));\n\
         CREATE TABLE dept (id int PRIMARY KEY);\n",
    );
    assert!(ok, "{out}");
    let (ok, ts) = nucleus(&["codegen", "ts", da, "--tables", "emp"], "");
    assert!(ok, "{ts}");
    assert!(
        ts.contains("export interface Emp {\n  id: number;\n  name: string;\n  mood: \"sad\" | \"ok\" | null;\n  pay: nucleus.Decimal | null;\n}")
            && ts.contains("select: \"SELECT id, name, mood, pay FROM emp\"")
            && !ts.contains("Dept"),
        "{ts}"
    );
    let file = a.join("schema.py");
    let (ok, out) = nucleus(
        &["codegen", "python", da, "--out", file.to_str().unwrap()],
        "",
    );
    assert!(ok && out.is_empty(), "{out}");
    let py = std::fs::read_to_string(&file).unwrap();
    assert!(
        py.contains("class Dept:") && py.contains("    mood: Optional[Literal[\"sad\", \"ok\"]]\n"),
        "{py}"
    );
    let (ok, java) = nucleus(&["codegen", "java", da, "--package", "com.example"], "");
    assert!(
        ok && java.contains("package com.example;\n")
            && java.contains(
                "public record Emp(Integer id, String name, String mood, java.math.BigDecimal pay)"
            ),
        "{java}"
    );
    let (ok, rust) = nucleus(&["codegen", "rust", da, "--tables", "dept"], "");
    assert!(
        ok && rust.contains("pub struct Dept {\n    pub id: i32,\n}"),
        "{rust}"
    );
    // gRPC's services (§M16.6b P2): a field per column, numbered as the
    // column — a dropped one's number left unused.
    let (ok, out) = nucleus(
        &["sql", da],
        "ALTER TABLE emp ADD COLUMN gone text;
         ALTER TABLE emp DROP COLUMN gone;
         ALTER TABLE emp ADD COLUMN at timestamptz;
",
    );
    assert!(ok, "{out}");
    let (ok, proto) = nucleus(&["codegen", "proto", da, "--tables", "emp"], "");
    assert!(
        ok && proto.contains(
            "package nucleus.tables.v1;
"
        ) && proto.contains(
            "service EmpService {
"
        ) && proto.contains(
            "message Emp {
  optional int32 id = 1;
  optional string name = 2;
  \
                 optional string mood = 3;
  optional string pay = 4;
  optional string at = 6;
}"
        ) && !proto.contains("Dept"),
        "{proto}"
    );
    let (ok, out) = nucleus(&["codegen", "proto", da, "--queries", da], "");
    assert!(!ok && out.contains("not for proto"), "{out}");
    let (ok, out) = nucleus(&["codegen", "ts", da, "--tables", "nope"], "");
    assert!(!ok && out.contains("no table nope"), "{out}");
    let (ok, out) = nucleus(&["codegen", "cobol", da], "");
    assert!(!ok && out.contains("unknown language cobol"), "{out}");
    // Named queries (§M14.16 M6): a function each; one that does not
    // check is an error at its place.
    let q = a.join("queries.sql");
    let qs = q.to_str().unwrap();
    std::fs::write(
        &q,
        "-- name: emp_by_name :one\nSELECT id, pay FROM emp WHERE name = $1;\n\n\
         -- name: raise :exec\nUPDATE emp SET pay = pay + $1 WHERE mood = $2;\n",
    )
    .unwrap();
    let (ok, py) = nucleus(&["codegen", "python", da, "--queries", qs], "");
    assert!(
        ok && py.contains("def emp_by_name(conn: Any, name: str) -> Optional[EmpByNameRow]:")
            && py.contains("    id: int\n    pay: Optional[decimal.Decimal]\n")
            && py.contains("def raise_(conn: Any, pay: decimal.Decimal, mood: Literal[\"sad\", \"ok\"]) -> int:"),
        "{py}"
    );
    std::fs::write(
        &q,
        "-- name: broken :many\nSELECT id\n  FROM emp WHERE nope = $1;\n",
    )
    .unwrap();
    let (ok, out) = nucleus(&["codegen", "ts", da, "--queries", qs], "");
    assert!(
        !ok && out.contains("queries.sql:2: broken: column \"nope\" does not exist"),
        "{out}"
    );
    std::fs::write(&q, "-- name: broken :many\nSELECT id,\n  FROM emp;\n").unwrap();
    let (ok, out) = nucleus(&["codegen", "ts", da, "--queries", qs], "");
    assert!(
        !ok && out.contains("queries.sql:3:3: syntax error"),
        "{out}"
    );
    std::fs::write(&q, "-- name: gone :one\nDELETE FROM emp;\n").unwrap();
    let (ok, out) = nucleus(&["codegen", "ts", da, "--queries", qs], "");
    assert!(
        !ok && out.contains("gone returns no rows: make it :exec"),
        "{out}"
    );
    std::fs::remove_dir_all(&a).unwrap();
}

fn ncsql(args: &[&str], stdin: &str) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ncsql"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text)
}

#[test]
fn ncsql_local_and_over_the_network() {
    let dir = temp_dir("ncsql");
    let d = dir.to_str().unwrap();
    let schema = "CREATE TABLE dept (id INT PRIMARY KEY, name TEXT UNIQUE);\n\
                  CREATE TABLE emp (id INT PRIMARY KEY, dept_id INT REFERENCES dept ON DELETE CASCADE, salary NUMERIC(10, 2) CHECK (salary > 0));\n\
                  INSERT INTO dept VALUES (1, 'eng');\nINSERT INTO emp VALUES (10, 1, 100.5);\n";
    let (ok, out) = ncsql(&[d], schema);
    assert!(ok, "{out}");
    // Local: the commands read nc_catalog.
    let (ok, out) = ncsql(&[d, "-c", "\\d emp"], "");
    assert!(ok, "{out}");
    for want in [
        "Table \"emp\" (id 2, key prefix 0100000002, not analyzed)",
        " salary  | numeric(10,2) |          | ",
        "emp_pkey  PRIMARY KEY (id), index 0",
        "emp_dept_id_fkey  (dept_id) -> dept (id) on delete cascade",
        "emp_salary_check  CHECK (salary > 0)",
    ] {
        assert!(out.contains(want), "missing {want:?} in\n{out}");
    }
    // A view: its columns, what it reads, its definition; dumped, it is
    // made again.
    let (ok, out) = ncsql(
        &[d],
        "CREATE VIEW rich WITH (security_barrier) AS SELECT id, salary FROM emp WHERE salary > 50;\n\
         COMMENT ON VIEW rich IS 'who earns';\nSELECT * FROM rich;\n\\dv\n\\d rich\n",
    );
    assert!(ok, "{out}");
    for want in [
        "| emp ",
        "View \"rich\" (owner nucleus)",
        " salary | numeric",
        "Comment: who earns",
        "Options: security_barrier",
        "SELECT id, salary FROM emp WHERE salary > 50",
    ] {
        assert!(out.contains(want), "missing {want:?} in\n{out}");
    }
    let (ok, out) = ncsql(&[d, "-c", "DROP VIEW rich"], "");
    assert!(ok, "{out}");
    let (ok, out) = ncsql(&[d, "-c", "\\nope"], "");
    assert!(!ok && out.contains("invalid command"), "{out}");
    // \copy loads a file (COPY … FROM STDIN), locally …
    let csv = dir.join("depts.csv");
    std::fs::write(&csv, "id,name\n2,ops\n3,\"r, d\"\n").unwrap();
    let f = csv.to_str().unwrap();
    let (ok, out) = ncsql(
        &[
            d,
            "-c",
            &format!("\\copy dept FROM '{f}' WITH (FORMAT csv, HEADER)"),
        ],
        "",
    );
    assert!(ok && out.contains("COPY 2"), "{out}");
    let (ok, out) = ncsql(&[d, "-c", "\\copy dept FROM '/no/such/file'"], "");
    assert!(!ok && out.contains("/no/such/file"), "{out}");

    // Over the network, against `nucleus server` on a free port.
    let mut server = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["server", d, "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Its first line only: the pipe is closed after it, and the server
    // goes on (its log lines never fail on a stderr gone).
    let first = listening_line(server.stderr.take().unwrap());
    let addr = first
        .split_whitespace()
        .find(|w| w.starts_with("127.0.0.1:"))
        .unwrap_or_else(|| panic!("no address in {first:?}"))
        .to_string();
    // While the server has the directory, nothing else may open it.
    let (ok, out) = nucleus(&["sql", d, "-c", "SELECT 1"], "");
    assert!(!ok && out.contains("in use by another process"), "{out}");
    let (ok, out) = ncsql(&["-h", &addr, "-c", "SELECT name FROM dept"], "");
    assert!(ok && out.contains(" eng ") && out.contains("r, d"), "{out}");
    // … and over the network (a duplicate key: nothing stored).
    std::fs::write(&csv, "4\tqa\n1\tdup\n").unwrap();
    let (ok, out) = ncsql(&["-h", &addr, "-c", &format!("\\copy dept FROM {f}")], "");
    assert!(
        !ok && out.contains("23505") && out.contains("line 2"),
        "{out}"
    );
    std::fs::write(&csv, "4\tqa\n").unwrap();
    let (ok, out) = ncsql(
        &[
            "-h",
            &addr,
            "-c",
            &format!("\\copy dept (id, name) FROM {f}"),
        ],
        "",
    );
    assert!(ok && out.contains("COPY 1"), "{out}");
    let (ok, out) = ncsql(&["-h", &addr, "-c", "\\fks dept"], "");
    assert!(
        ok && out.contains("emp_dept_id_fkey") && out.contains("cascade"),
        "{out}"
    );
    let (ok, out) = ncsql(
        &["-h", &addr],
        "CREATE FUNCTION twice(n integer) RETURNS integer LANGUAGE sql AS 'SELECT n * 2';\n\\df\n\\df twice\n",
    );
    assert!(
        ok && out.contains("twice(integer)") && out.contains("$$SELECT n * 2$$"),
        "{out}"
    );
    let (ok, out) = ncsql(
        &["-h", &addr],
        "BEGIN;\nDELETE FROM dept;\nCOMMIT;\nSELECT count(*) FROM emp;\n\\conninfo\n",
    );
    assert!(
        // (eng, and the three \copy loaded.)
        ok && out.contains("DELETE 4") && out.contains(" 0 "),
        "{out}"
    );
    assert!(out.contains("on 127.0.0.1:"), "{out}");
    // A script's markers, and timing set rather than toggled (psql's).
    let (ok, out) = ncsql(
        &["-h", &addr],
        "\\timing on\n\\timing on\nSELECT 1;\n\\echo @@ done 1\n\\timing off\nSELECT 2;\n",
    );
    assert!(ok && out.contains("\n@@ done 1\n"), "{out}");
    assert_eq!(out.matches("Time: ").count(), 1, "{out}");
    // \live: the result, then each commit's change as it comes (another
    // client's two commits, after the subscription is made).
    let writer = {
        let addr = addr.clone();
        std::thread::spawn(move || {
            for sql in [
                "INSERT INTO dept VALUES (5, 'live')",
                "UPDATE dept SET name = 'live2' WHERE id = 5",
            ] {
                std::thread::sleep(std::time::Duration::from_millis(700));
                let (ok, out) = ncsql(&["-h", &addr, "-c", sql], "");
                assert!(ok, "{out}");
            }
        })
    };
    let started = std::time::Instant::now();
    let (ok, out) = ncsql(
        &[
            "-h",
            &addr,
            "-c",
            "\\live 2 SELECT id, name FROM dept WHERE id > 4;",
        ],
        "",
    );
    assert!(ok, "{out}");
    // Ended by its second batch, not by a wait running out.
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    // With nothing written, it ends when a wait runs out.
    let started = std::time::Instant::now();
    let (quiet_ok, quiet) = ncsql(
        &[
            "-h",
            &addr,
            "-c",
            "\\live 5 300 SELECT id FROM dept WHERE id > 100",
        ],
        "",
    );
    assert!(quiet_ok && quiet.contains("(0 rows)"), "{quiet}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    writer.join().unwrap();
    let at = |s: &str| out.find(s).unwrap_or_else(|| panic!("no {s:?} in\n{out}"));
    // The result (none), the insert (+1), the update (-1, +1).
    assert!(
        at("(0 rows)") < at("(1 row)") && at("(1 row)") < at("(2 rows)"),
        "{out}"
    );
    assert!(
        out.contains("nc_diff") && out.contains(" -1 ") && out.contains(" live2"),
        "{out}"
    );
    server.kill().unwrap();
    server.wait().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// One HTTP GET to `addr`, `None` if it fails anywhere: the status line
/// and the body.
fn try_http_get(addr: &str, path: &str) -> Option<(String, String)> {
    use std::io::Read;
    let mut s = std::net::TcpStream::connect(addr).ok()?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .ok()?;
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    let (head, body) = out.split_once("\r\n\r\n")?;
    Some((head.lines().next()?.to_string(), body.to_string()))
}

/// One HTTP GET to `addr`: the status line and the body.
fn http_get(addr: &str, path: &str, accept: Option<&str>) -> (String, String) {
    use std::io::Read;
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    let accept = accept.map_or(String::new(), |a| format!("Accept: {a}\r\n"));
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n{accept}\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    (head.lines().next().unwrap().to_string(), body.to_string())
}

/// A sample's value in Prometheus's text format.
fn sample(text: &str, series: &str) -> f64 {
    text.lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("no {series} in\n{text}"))
        .parse()
        .unwrap()
}

/// `nucleus server --backup-to … --backup-every …` (PLAN.md §M14.18
/// O3c): backups on a schedule — every second one full, the last full
/// one kept with those after it, encrypted with `--backup-key` — counted
/// in the metrics; `nucleus restore` needs the key.
#[test]
fn scheduled_encrypted_backups() {
    let dir = temp_dir("scheduled");
    std::fs::create_dir_all(&dir).unwrap();
    let (db, repo, key) = (dir.join("db"), dir.join("repo"), dir.join("backup.key"));
    std::fs::write(&key, format!("{}\n", "ab".repeat(32))).unwrap();
    let (d, r, k) = (
        db.to_str().unwrap(),
        repo.to_str().unwrap(),
        key.to_str().unwrap(),
    );
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Kill(
        Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args([
                "server",
                d,
                "--listen",
                "127.0.0.1:0",
                "--metrics",
                "127.0.0.1:0",
                "--backup-to",
                r,
                "--backup-every",
                "1s",
                "--backup-full-every",
                "2",
                "--backup-keep",
                "1",
                "--backup-key",
                k,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let first = listening_line(server.0.stderr.take().unwrap());
    let addrs: Vec<&str> = first
        .split_whitespace()
        .filter(|w| w.starts_with("127.0.0.1:"))
        .collect();
    let (addr, metrics) = (addrs[0].to_string(), addrs[1].to_string());
    let (ok, out) = ncsql(
        &["-h", &addr],
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);\nINSERT INTO t SELECT g, 'a secret value' FROM generate_series(1, 100) g;\n",
    );
    assert!(ok, "{out}");
    let made = || {
        sample(
            &http_get(&metrics, "/metrics", None).1,
            "nucleus_backups_total",
        )
    };
    let after_insert = made();
    let mut waited = 0;
    while made() < (after_insert + 2.0).max(4.0) {
        assert!(waited < 600, "{}", http_get(&metrics, "/metrics", None).1);
        std::thread::sleep(std::time::Duration::from_millis(100));
        waited += 1;
    }
    let (_, m) = http_get(&metrics, "/metrics", None);
    assert_eq!(sample(&m, "nucleus_backup_interval_seconds"), 1.0, "{m}");
    assert_eq!(sample(&m, "nucleus_backup_failing"), 0.0, "{m}");
    assert_eq!(sample(&m, "nucleus_backup_failures_total"), 0.0, "{m}");
    assert!(
        sample(&m, "nucleus_backup_last_success_timestamp_seconds") > 1.7e9,
        "{m}"
    );
    drop(server);
    // The older chains removed: the first full backup is gone.
    let left: Vec<String> = std::fs::read_dir(&repo)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!left.iter().any(|n| n == "000001-full"), "{left:?}");
    assert!(left.len() <= 3, "{left:?}");
    // Nothing of the rows in the clear.
    for b in &left {
        for f in std::fs::read_dir(repo.join(b)).unwrap() {
            let bytes = std::fs::read(f.unwrap().path()).unwrap();
            assert!(!bytes.windows(14).any(|w| w == b"a secret value"));
        }
    }
    let out = dir.join("restored");
    let o = out.to_str().unwrap();
    let (ok, text) = nucleus(&["restore", r, o], "");
    assert!(!ok && text.contains("encrypted"), "{text}");
    let (ok, text) = nucleus(&["restore", r, o, "--backup-key", k], "");
    assert!(ok, "{text}");
    let (ok, text) = nucleus(&["sql", o, "-c", "SELECT count(*) FROM t"], "");
    assert!(ok && text.contains("100"), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `nucleus server --restore-test-every …` (PLAN.md §M14.18 O4): the
/// last backup restored and checked on a schedule, as `nucleus restore
/// --test` does by hand — both catch a deliberately corrupted backup.
#[test]
fn scheduled_restore_tests_catch_a_corrupted_backup() {
    let dir = temp_dir("restoretests");
    std::fs::create_dir_all(&dir).unwrap();
    let (db, repo) = (dir.join("db"), dir.join("repo"));
    let (d, r) = (db.to_str().unwrap(), repo.to_str().unwrap());
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Kill(
        Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args([
                "server",
                d,
                "--listen",
                "127.0.0.1:0",
                "--metrics",
                "127.0.0.1:0",
                "--backup-to",
                r,
                "--backup-every",
                "1s",
                "--backup-full-every",
                "1000",
                "--restore-test-every",
                "1s",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let first = listening_line(server.0.stderr.take().unwrap());
    let addrs: Vec<&str> = first
        .split_whitespace()
        .filter(|w| w.starts_with("127.0.0.1:"))
        .collect();
    let (addr, metrics) = (addrs[0].to_string(), addrs[1].to_string());
    let (ok, out) = ncsql(
        &["-h", &addr],
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);\nCREATE INDEX t_v ON t (v);\nINSERT INTO t SELECT g, 'v' || g FROM generate_series(1, 1000) g;\n",
    );
    assert!(ok, "{out}");
    let value = |series: &str| sample(&http_get(&metrics, "/metrics", None).1, series);
    let wait_for = |what: &str, cond: &dyn Fn() -> bool| {
        for _ in 0..600 {
            if cond() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("{what}: {}", http_get(&metrics, "/metrics", None).1);
    };
    wait_for("a restore test", &|| {
        value("nucleus_restore_tests_total") >= 2.0
            && value("nucleus_restore_test_last_success_timestamp_seconds") > 0.0
    });
    assert_eq!(value("nucleus_restore_test_failing"), 0.0);
    assert_eq!(value("nucleus_restore_test_interval_seconds"), 1.0);
    let (ok, text) = nucleus(&["restore", r, "--test"], "");
    assert!(ok && text.contains("it holds"), "{text}");
    // A byte of the chain's first part flipped (the first backup, of an
    // empty database, may have none, and the one after the rows may still
    // be being written — waited for, a finished one's): the next test
    // fails.
    let first_part = || {
        let mut backups: Vec<_> = std::fs::read_dir(&repo)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        backups.sort();
        backups
            .iter()
            .filter(|b| b.join("manifest").exists())
            .map(|b| b.join("part-000000"))
            .find(|p| p.exists())
    };
    wait_for("a finished backup with a part", &|| first_part().is_some());
    let part = first_part().unwrap();
    let mut b = std::fs::read(&part).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 0x40;
    std::fs::write(&part, &b).unwrap();
    wait_for("the restore test failing", &|| {
        value("nucleus_restore_test_failing") == 1.0
    });
    assert!(value("nucleus_restore_test_failures_total") >= 1.0);
    let (ok, text) = nucleus(&["restore", r, "--test"], "");
    assert!(
        !ok && text.contains("FAILED") && text.contains("SHA-256"),
        "{text}"
    );
    drop(server);
    // The scratch directory: marked, the database in it removed.
    let scratch = dir.join("db.restore-test");
    assert!(scratch.join(".nucleus-restore-test").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `nucleus server --metrics` (PLAN.md §M14.18): Prometheus's `GET
/// /metrics` moving with a workload, the same numbers in
/// `nc_catalog.metrics`, and the health checks.
#[test]
fn metrics_and_health_checks() {
    let dir = temp_dir("metrics");
    let d = dir.to_str().unwrap();
    /// The server killed even when an assertion fails.
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Kill(
        Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args([
                "server",
                d,
                "--listen",
                "127.0.0.1:0",
                "--metrics",
                "127.0.0.1:0",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let first = listening_line(server.0.stderr.take().unwrap());
    let addrs: Vec<&str> = first
        .split_whitespace()
        .filter(|w| w.starts_with("127.0.0.1:"))
        .collect();
    let (addr, metrics) = (addrs[0].to_string(), addrs[1].to_string());
    assert!(
        first.contains(&format!("{metrics} (metrics and health checks)")),
        "{first}"
    );
    assert_eq!(
        http_get(&metrics, "/health/live", None).0,
        "HTTP/1.1 200 OK"
    );
    assert_eq!(
        http_get(&metrics, "/health/ready", None),
        ("HTTP/1.1 200 OK".to_string(), "ready\n".to_string())
    );
    let (status, before) = http_get(&metrics, "/metrics", None);
    assert_eq!(status, "HTTP/1.1 200 OK");
    assert_eq!(sample(&before, "nucleus_ready"), 1.0);
    let writes = sample(&before, "nucleus_statements_total{kind=\"write\"}");
    let commits = sample(&before, "nucleus_commits_total");
    // A workload: the numbers move.
    let (ok, out) = ncsql(
        &["-h", &addr],
        "CREATE TABLE t (id INT PRIMARY KEY);\nINSERT INTO t SELECT * FROM generate_series(1, 100);\nSELECT count(*) FROM t;\n",
    );
    assert!(ok, "{out}");
    let (_, after) = http_get(&metrics, "/metrics", None);
    assert!(
        sample(&after, "nucleus_statements_total{kind=\"write\"}") >= writes + 2.0,
        "{after}"
    );
    assert!(
        sample(&after, "nucleus_commits_total") >= commits + 2.0,
        "{after}"
    );
    assert!(
        sample(&after, "nucleus_rows_returned_total") >= 101.0,
        "{after}"
    );
    assert!(sample(&after, "nucleus_wal_bytes_total") > 0.0, "{after}");
    assert!(
        sample(&after, "nucleus_sessions_opened_total{front_end=\"ncp\"}") >= 1.0,
        "{after}"
    );
    assert!(
        sample(
            &after,
            "nucleus_statement_duration_seconds_bucket{kind=\"read\",le=\"+Inf\"}"
        ) >= 1.0
    );
    assert!(
        after.contains("# TYPE nucleus_statement_duration_seconds histogram"),
        "{after}"
    );
    // No session open while scraped: the family is there all the same.
    assert!(after.contains("# TYPE nucleus_sessions gauge"), "{after}");
    assert!(
        sample(&after, "nucleus_oldest_transaction_seconds") < 60.0,
        "{after}"
    );
    // OpenMetrics when asked.
    let (_, om) = http_get(
        &metrics,
        "/metrics",
        Some("application/openmetrics-text; version=1.0.0"),
    );
    assert!(
        om.contains("# TYPE nucleus_commits counter") && om.ends_with("# EOF\n"),
        "{om}"
    );
    // nc_catalog.metrics reads the same registry.
    let (ok, out) = ncsql(
        &[
            "-h",
            &addr,
            "-c",
            "SELECT value FROM nc_catalog.metrics WHERE name = 'nucleus_commits_total'",
        ],
        "",
    );
    let in_sql: f64 = out
        .lines()
        .nth(2)
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or_else(|| panic!("{out}"));
    assert!(
        ok && in_sql >= sample(&after, "nucleus_commits_total"),
        "{out}"
    );
    assert_eq!(
        http_get(&metrics, "/nope", None).0,
        "HTTP/1.1 404 Not Found"
    );
    // `nucleus status`: the same numbers, for people.
    let (ok, out) = nucleus(&["status", "-h", &addr], "");
    assert!(
        ok && out.contains(": ready\n") && out.contains("statements "),
        "{out}"
    );
    assert!(
        out.contains("page cache") && out.contains("% hits"),
        "{out}"
    );
    drop(server);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `nucleus server --otlp` (PLAN.md §M14.18 O2b): a span per statement
/// reaches a collector — a listener here standing in for one — in the
/// client's trace when it names one (`SET traceparent`, a sqlcommenter
/// comment), its text without constants.
#[test]
fn statements_traced_over_otlp() {
    use std::io::{BufRead, Read};
    use std::sync::mpsc;

    let collector = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", collector.local_addr().unwrap());
    let (tx, rx) = mpsc::channel::<(String, serde_json::Value)>();
    std::thread::spawn(move || {
        for s in collector.incoming() {
            let Ok(s) = s else { return };
            let mut r = std::io::BufReader::new(s);
            let mut line = String::new();
            if r.read_line(&mut line).is_err() {
                continue;
            }
            let mut len = 0;
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let _ = r
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            let path = line.split(' ').nth(1).unwrap_or("").to_string();
            let _ = tx.send((path, serde_json::from_slice(&body).unwrap()));
        }
    });
    let dir = temp_dir("otlp");
    let d = dir.to_str().unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Kill(
        Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["server", d, "--listen", "127.0.0.1:0", "--otlp", &endpoint])
            .env("OTEL_METRIC_EXPORT_INTERVAL", "200")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let first = listening_line(server.0.stderr.take().unwrap());
    let addr = first
        .split_whitespace()
        .find(|w| w.starts_with("127.0.0.1:"))
        .unwrap()
        .to_string();
    let parent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let (ok, out) = ncsql(
        &["-h", &addr],
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, name TEXT);\n\
             SET traceparent = '{parent}';\n\
             INSERT INTO t VALUES (1, 'secret');\n\
             RESET traceparent;\n\
             SELECT name FROM t WHERE id = 1 /*traceparent='00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01'*/;\n\
             SELECT nope FROM t;\n"
        ),
    );
    assert!(out.contains("secret"), "{ok} {out}");
    // The spans, until all three looked for came.
    let mut spans: Vec<serde_json::Value> = Vec::new();
    let mut metrics = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let has = |spans: &[serde_json::Value], name: &str| spans.iter().any(|s| s["name"] == name);
    while !(metrics
        && has(&spans, "INSERT")
        && has(&spans, "SELECT")
        && spans.iter().any(|s| s["status"]["code"] == 2))
    {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let (path, body) = rx
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("spans so far: {spans:#?}"));
        match path.as_str() {
            "/v1/traces" => spans.extend(
                body["resourceSpans"][0]["scopeSpans"][0]["spans"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .cloned(),
            ),
            "/v1/metrics" => metrics = true,
            other => panic!("{other}"),
        }
    }
    let attr = |s: &serde_json::Value, k: &str| {
        s["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == k)
            .map(|a| a["value"].clone())
            .unwrap_or_else(|| panic!("no {k} in {s}"))
    };
    let insert = spans.iter().find(|s| s["name"] == "INSERT").unwrap();
    assert_eq!(
        insert["traceId"], "4bf92f3577b34da6a3ce929d0e0e4736",
        "{insert}"
    );
    assert_eq!(insert["parentSpanId"], "00f067aa0ba902b7", "{insert}");
    assert_eq!(insert["kind"], 2);
    assert_eq!(attr(insert, "db.system.name")["stringValue"], "nucleus");
    // No constant in the text a trace keeps.
    let text = attr(insert, "db.query.text")["stringValue"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!text.contains("secret") && text.contains("$"), "{text}");
    let select = spans
        .iter()
        .find(|s| s["name"] == "SELECT" && s["traceId"] == "0af7651916cd43dd8448eb211c80319c")
        .unwrap_or_else(|| panic!("{spans:#?}"));
    assert_eq!(select["parentSpanId"], "b7ad6b7169203331");
    assert_eq!(attr(select, "db.response.returned_rows")["intValue"], "1");
    let failed = spans.iter().find(|s| s["status"]["code"] == 2).unwrap();
    assert_eq!(
        attr(failed, "db.response.status_code")["stringValue"],
        "42703"
    );
    // A statement outside a client's trace starts one of its own.
    let create = spans.iter().find(|s| s["name"] == "CREATE").unwrap();
    assert!(
        create.get("parentSpanId").is_none() && create["traceId"].as_str().unwrap().len() == 32
    );
    drop(server);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `nucleus mcp` end to end (PLAN.md §M14.10): an MCP client lists,
/// describes and queries a database over standard input and output.
#[test]
fn an_mcp_client_lists_describes_and_queries() {
    use serde_json::{Value, json};
    let dir = temp_dir("mcp");
    let d = dir.to_str().unwrap();
    let (ok, out) = nucleus(
        &["sql", d],
        "CREATE TABLE customers (id INT PRIMARY KEY, email TEXT NOT NULL, region TEXT);\n\
         COMMENT ON TABLE customers IS 'People who buy';\n\
         COMMENT ON COLUMN customers.email IS 'Login e-mail';\n\
         INSERT INTO customers VALUES (1, 'a@x', 'north'), (2, 'b@x', 'south'), (3, 'c@x', 'north');\n",
    );
    assert!(ok, "{out}");
    let requests = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" } } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
            "name": "list_tables", "arguments": {} } }),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
            "name": "describe_table", "arguments": { "table": "customers" } } }),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
            "name": "query", "arguments": {
                "sql": "SELECT region, count(*) AS n FROM customers WHERE id <= $1 GROUP BY region ORDER BY region",
                "params": [3] } } }),
        json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {
            "name": "query", "arguments": { "sql": "COMMIT; DELETE FROM customers" } } }),
        json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
            "name": "query", "arguments": { "sql": "SELECT emial FROM customers" } } }),
        json!({ "jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {
            "name": "sample_rows", "arguments": { "table": "customers", "limit": 2 } } }),
        json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {
            "name": "explain", "arguments": { "sql": "SELECT * FROM customers WHERE id = 2" } } }),
        json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {
            "name": "summarize_table", "arguments": { "table": "customers" } } }),
    ];
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let (ok, out) = nucleus(&["mcp", d], &input);
    assert!(ok, "{out}");
    let replies: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect();
    assert_eq!(replies.len(), 10, "{out}");
    let by_id = |id: u64| replies.iter().find(|r| r["id"] == id).unwrap();
    let content = |id: u64| &by_id(id)["result"]["structuredContent"];
    assert_eq!(by_id(1)["result"]["serverInfo"]["name"], "nucleus");
    assert_eq!(by_id(2)["result"]["tools"].as_array().unwrap().len(), 7);
    assert_eq!(
        content(3)["tables"],
        json!([{ "name": "customers", "comment": "People who buy", "rows": null }])
    );
    let table = content(4);
    assert_eq!(table["comment"], "People who buy");
    let email = &table["columns"][1];
    assert_eq!(
        (&email["name"], &email["comment"]),
        (&json!("email"), &json!("Login e-mail"))
    );
    assert_eq!(
        (&email["nullable"], &table["indexes"][0]["primary"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(content(5)["rows"], json!([["north", 2], ["south", 1]]));
    // Nothing slips out of the read-only tool; errors carry their hint.
    assert_eq!(by_id(6)["result"]["isError"], true);
    let text = by_id(7)["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("HINT: Perhaps you meant column \"email\"."),
        "{text}"
    );
    assert_eq!(content(8)["row_count"], 2);
    let plan = content(9)["plan"].to_string();
    assert!(
        plan.contains("Index Scan using primary key on customers"),
        "{plan}"
    );
    // One row a column, from SUMMARIZE.
    let columns = &content(10)["columns"];
    assert_eq!(columns[0]["column_name"], "id");
    assert_eq!(
        (&columns[0]["min"], &columns[0]["max"]),
        (&json!("1"), &json!("3"))
    );
    assert_eq!(columns[2]["approx_unique"], 2);
    assert_eq!(columns[2]["null_percentage"], 0.0);
    // The rows are all still there.
    let (_, out) = nucleus(&["sql", d, "-c", "SELECT count(*) FROM customers"], "");
    assert!(out.contains(" 3 "), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The key hierarchy (PLAN.md §M14.30 K1): an old secrets key file taken
/// into the keyring, wrapped by a root made at first use, and removed —
/// or kept, as the owner sets; `nc_catalog.keys` and `nucleus keys list`
/// show ids, never a key; a root that did not wrap the keyring is refused.
#[test]
fn key_hierarchy() {
    let dir = temp_dir("keys");
    std::fs::create_dir_all(&dir).unwrap();
    let side = |db: &str, what: &str| dir.join(format!("{db}.{what}"));
    let old = "ab".repeat(32);
    for (db, flags, kept) in [
        ("a", vec![], false),
        ("b", vec!["--old-key-files", "keep"], true),
    ] {
        let d = dir.join(db);
        let d = d.to_str().unwrap();
        std::fs::write(side(db, "secrets-key"), format!("{old}\n")).unwrap();
        let mut args = vec!["sql", d, "-c", "CREATE SECRET s VALUE 'x'"];
        args.extend(&flags);
        let (ok, out) = nucleus(&args, "");
        assert!(ok, "{out}");
        assert_eq!(side(db, "secrets-key").exists(), kept, "{db}: {out}");
        let ring = std::fs::read_to_string(side(db, "keyring")).unwrap();
        assert!(ring.starts_with("nucleus keyring 1\n") && ring.contains("\ndek secrets "));
        assert!(!ring.contains(&old), "the old key in the clear");
        assert!(side(db, "root-key").exists());
        let (ok, out) = nucleus(
            &[
                "sql",
                d,
                "-c",
                "SELECT name, role FROM nc_catalog.keys ORDER BY name",
            ],
            "",
        );
        assert!(
            ok && out.contains("root") && out.contains("secrets"),
            "{out}"
        );
        let (ok, out) = nucleus(&["keys", d, "list"], "");
        assert!(
            ok && out.contains("secrets  data") && !out.contains(&old),
            "{out}"
        );
    }
    // Another root: refused, naming both.
    let other = dir.join("other.key");
    std::fs::write(&other, format!("{}\n", "11".repeat(32))).unwrap();
    let d = dir.join("a");
    let (ok, out) = nucleus(
        &[
            "sql",
            d.to_str().unwrap(),
            "--root-key",
            other.to_str().unwrap(),
            "-c",
            "SELECT 1",
        ],
        "",
    );
    assert!(!ok && out.contains("wrapped by the root key"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// PLAN.md §M14.30 K1c: with a root key given, backups are encrypted
/// unasked, and the root alone restores one — the backup's keys going
/// into the new database's keyring, so its secrets open with that root.
#[test]
fn the_root_key_restores_an_encrypted_backup() {
    let dir = temp_dir("root-backup");
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("root.key");
    std::fs::write(&root, format!("{}\n", "5a".repeat(32))).unwrap();
    let (db, repo, new) = (dir.join("db"), dir.join("repo"), dir.join("new"));
    let (db, repo, new, root) = (
        db.to_str().unwrap(),
        repo.to_str().unwrap(),
        new.to_str().unwrap(),
        root.to_str().unwrap(),
    );
    let (ok, out) = nucleus(
        &["sql", db, "--root-key", root],
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);\n\
             INSERT INTO t SELECT g, 'Tihany ' || g FROM generate_series(1, 50) g;\n\
             CREATE SECRET s VALUE 'x';\nBACKUP TO '{repo}';\n"
        ),
    );
    assert!(ok, "{out}");
    let m = std::fs::read_to_string(dir.join("repo/000001-full/manifest")).unwrap();
    assert!(
        m.contains("\nencryption chacha20-poly1305 ")
            && m.contains("\nkey backup ")
            && m.contains("\nkey secrets "),
        "{m}"
    );
    // Without the root: refused, saying what opens it.
    let (ok, out) = nucleus(&["restore", repo, new], "");
    assert!(!ok && out.contains("--root-key"), "{out}");
    // With it: restored, the keys taken in.
    let (ok, out) = nucleus(&["restore", repo, new, "--root-key", root], "");
    assert!(ok && out.contains("keys: backup, secrets in"), "{out}");
    let (ok, out) = nucleus(
        &[
            "sql",
            new,
            "--root-key",
            root,
            "-c",
            "SELECT count(*) FROM t UNION ALL SELECT count(*) FROM nc_catalog.keys",
        ],
        "",
    );
    // The root, the backup and secrets keys taken in, and the data key
    // the database restored into is encrypted under (made with the root
    // given: §M14.30 K2e).
    assert!(ok && out.contains("50") && out.contains(" 4"), "{out}");
    assert_eq!(
        std::fs::read_dir(new)
            .unwrap()
            .filter_map(|e| std::fs::read(e.unwrap().path()).ok())
            .filter(|b| b.windows(7).any(|w| w == b"Tihany "))
            .count(),
        0,
        "a value of the restored database in the clear"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// PLAN.md §M14.30 K1d: the subjects' keys sealed under the keyring —
/// never in the clear on disk — and a backup's rows of subjects opened
/// again by the root alone and that sealed table.
#[test]
fn the_subject_keys_are_sealed_under_the_keyring() {
    let dir = temp_dir("sealed-subjects");
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("root.key");
    std::fs::write(&root, format!("{}\n", "c3".repeat(32))).unwrap();
    let (db, repo, new) = (dir.join("db"), dir.join("repo"), dir.join("new"));
    let table = dir.join("db.subject-keys");
    let (db, repo, new, root, table_s) = (
        db.to_str().unwrap(),
        repo.to_str().unwrap(),
        new.to_str().unwrap(),
        root.to_str().unwrap(),
        table.to_str().unwrap(),
    );
    let (ok, out) = nucleus(
        &["sql", db, "--root-key", root],
        &format!(
            "CREATE TABLE m (id INT PRIMARY KEY, who TEXT, body TEXT);\n\
             ALTER TABLE m SET SUBJECT (who);\n\
             INSERT INTO m VALUES (1, 'ann', 'Balaton'), (2, 'bob', 'Tisza');\n\
             BACKUP TO '{repo}';\n"
        ),
    );
    assert!(ok, "{out}");
    let sealed = std::fs::read_to_string(&table).unwrap();
    assert!(
        sealed.starts_with("nucleus subject keys sealed 1\n") && !sealed.contains("ann"),
        "{sealed}"
    );
    let m = std::fs::read_to_string(dir.join("repo/000001-full/manifest")).unwrap();
    assert!(m.contains("\nkey subjects "), "{m}");
    // The root and the sealed table: the rows of subjects opened.
    let (ok, out) = nucleus(
        &[
            "restore",
            repo,
            new,
            "--root-key",
            root,
            "--subject-keys",
            table_s,
        ],
        "",
    );
    assert!(
        ok && out.contains("subjects") && out.contains("(2 opened)"),
        "{out}"
    );
    let (ok, out) = nucleus(
        &[
            "sql",
            new,
            "--root-key",
            root,
            "-c",
            "SELECT body FROM m ORDER BY id",
        ],
        "",
    );
    assert!(
        ok && out.contains("Balaton") && out.contains("Tisza"),
        "{out}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// PLAN.md §M14.30 K1e: `nucleus keys rotate-root` wraps the data keys
/// again under a new root (the database-managed file removed), and
/// `nucleus keys rotate` gives a data key a new one, what the old sealed
/// sealed again — the database reads on with the new root.
#[test]
fn keys_rotate() {
    let dir = temp_dir("rotate");
    std::fs::create_dir_all(&dir).unwrap();
    let (db, repo, user) = (dir.join("db"), dir.join("repo"), dir.join("user.key"));
    std::fs::write(&user, format!("{}\n", "e1".repeat(32))).unwrap();
    let (db, repo, user) = (
        db.to_str().unwrap(),
        repo.to_str().unwrap(),
        user.to_str().unwrap(),
    );
    let (ok, out) = nucleus(
        &["sql", db],
        &format!(
            "CREATE TABLE m (id INT PRIMARY KEY, who TEXT);\n\
             ALTER TABLE m SET SUBJECT (who);\n\
             INSERT INTO m VALUES (1, 'ann');\n\
             CREATE SECRET s VALUE 'x';\nBACKUP TO '{repo}/a';\n"
        ),
    );
    assert!(ok, "{out}");
    let keyring = || std::fs::read_to_string(dir.join("db.keyring")).unwrap();
    // No new root named: the usage.
    let (ok, out) = nucleus(&["keys", db, "rotate-root"], "");
    assert!(!ok && out.contains("--to-root-key"), "{out}");
    let (ok, out) = nucleus(&["keys", db, "rotate-root", "--to-root-key", user], "");
    assert!(
        ok && out.contains("the data keys wrapped again") && out.contains("is removed"),
        "{out}"
    );
    assert!(!dir.join("db.root-key").exists());
    // The old root is gone: without the new one no key opens, and no
    // other root is made in its place.
    let (ok, out) = nucleus(&["sql", db, "-c", "CREATE SECRET t VALUE 'y'"], "");
    assert!(!ok && out.contains("is not there"), "{out}");
    assert!(!dir.join("db.root-key").exists());
    for purpose in ["secrets", "subjects"] {
        let id = |ring: &str| {
            ring.lines()
                .find(|l| l.starts_with(&format!("dek {purpose} ")))
                .unwrap()
                .split(' ')
                .nth(2)
                .unwrap()
                .to_string()
        };
        let before = id(&keyring());
        let (ok, out) = nucleus(&["keys", db, "rotate", purpose, "--root-key", user], "");
        assert!(ok && out.contains("sealed again"), "{out}");
        let ring = keyring();
        assert!(id(&ring) != before && !ring.contains("\nprev "), "{ring}");
    }
    // The subject keys open under the new key: a backup reads them.
    let (ok, out) = nucleus(
        &[
            "sql",
            db,
            "--root-key",
            user,
            "-c",
            &format!("BACKUP TO '{repo}/b'"),
        ],
        "",
    );
    assert!(ok, "{out}");
    let (ok, out) = nucleus(&["keys", db, "list", "--root-key", user], "");
    assert!(ok && out.contains("root") && out.contains("user"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The files under `dir` holding `needle`.
fn files_holding(dir: &std::path::Path, needle: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(files_holding(&p, needle));
        } else if std::fs::read(&p)
            .unwrap()
            .windows(needle.len())
            .any(|w| w == needle)
        {
            out.push(p.display().to_string());
        }
    }
    out
}

/// `nucleus keys <dir> encrypt` (PLAN.md §M14.30 K2e): a database in the
/// clear encrypted in place under a new data key `data`; afterwards no
/// file of it holds a value written, it opens through the keyring, not
/// without it, and is not encrypted twice.  `--encrypt-data yes` makes a
/// new database encrypted from the start.
#[test]
fn keys_encrypt() {
    let dir = temp_dir("encrypt");
    std::fs::create_dir_all(&dir).unwrap();
    let planted = "planted-cli-3e9a7c51";
    let db = dir.join("db");
    let dbs = db.to_str().unwrap();
    let (ok, out) = nucleus(
        &["sql", dbs],
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);\n\
             INSERT INTO t SELECT i, '{planted} ' || i FROM generate_series(1, 500) i;\n"
        ),
    );
    assert!(ok, "{out}");
    assert!(!files_holding(&db, planted.as_bytes()).is_empty());

    let (ok, out) = nucleus(&["keys", dbs, "encrypt"], "");
    assert!(ok && out.contains("encrypted"), "{out}");
    assert_eq!(files_holding(&db, planted.as_bytes()), Vec::<String>::new());
    let ring = std::fs::read_to_string(dir.join("db.keyring")).unwrap();
    assert!(ring.contains("\ndek data "), "{ring}");
    let (ok, out) = nucleus(&["sql", dbs, "-c", "SELECT count(*) FROM t"], "");
    assert!(ok && out.contains("500"), "{out}");
    let (ok, out) = nucleus(&["keys", dbs, "encrypt"], "");
    assert!(!ok && out.contains("encrypted already"), "{out}");
    // Without the keyring the pages do not open.
    let aside = dir.join("aside.keyring");
    std::fs::rename(dir.join("db.keyring"), &aside).unwrap();
    let (ok, out) = nucleus(&["sql", dbs, "-c", "SELECT count(*) FROM t"], "");
    assert!(!ok && out.contains("key"), "{out}");
    std::fs::rename(&aside, dir.join("db.keyring")).unwrap();
    let (ok, out) = nucleus(&["sql", dbs, "-c", "SELECT v FROM t WHERE id = 7"], "");
    assert!(ok && out.contains(&format!("{planted} 7")), "{out}");

    let db2 = dir.join("db2");
    let dbs2 = db2.to_str().unwrap();
    let (ok, out) = nucleus(
        &["sql", dbs2, "--encrypt-data", "yes"],
        &format!("CREATE TABLE t (v TEXT);\nINSERT INTO t VALUES ('{planted}');\n"),
    );
    assert!(ok, "{out}");
    assert_eq!(
        files_holding(&db2, planted.as_bytes()),
        Vec::<String>::new()
    );
    let (ok, out) = nucleus(&["sql", dbs2, "-c", "SELECT v FROM t"], "");
    assert!(ok && out.contains(planted), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `nucleus server --confidential` (PLAN.md §M26 A2e) refuses to start
/// without TLS, with --insecure or --no-auth, without a root, and with a
/// root a KMS holds that is not released by attestation.
#[test]
fn a_confidential_server_wants_an_attested_root() {
    use nucleus_aws_kms::mock::Mock;
    let kms = Mock::start();
    kms.add_key("alias/plain");
    let env = kms.env_vars();
    let dir = temp_dir("confidential");
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("db");
    let dbs = db.to_str().unwrap();
    let tls = ["--tls-cert", "cert.pem", "--tls-key", "key.pem"];
    let server = |more: &[&str]| {
        nucleus_with(
            &[
                &["server", dbs, "--listen", "127.0.0.1:0", "--confidential"][..],
                more,
            ]
            .concat(),
            "",
            &env,
        )
    };
    let (ok, out) = server(&[]);
    assert!(
        !ok && out.contains("--confidential needs --tls-cert"),
        "{out}"
    );
    let (ok, out) = server(&[&tls[..], &["--insecure"]].concat());
    assert!(
        !ok && out.contains("--insecure do not go together"),
        "{out}"
    );
    let (ok, out) = server(&[&tls[..], &["--no-auth"]].concat());
    assert!(!ok && out.contains("--no-auth do not go together"), "{out}");
    let (ok, out) = server(&tls);
    assert!(!ok && out.contains("released by attestation"), "{out}");
    let (ok, out) = server(&[&tls[..], &["--root-kms", "aws-kms:alias/plain"]].concat());
    assert!(!ok && out.contains("not released by attestation"), "{out}");
    let (ok, out) = server(
        &[
            &tls[..],
            &["--root-kms", "attested-kbs:https://kbs.example/a/b"],
        ]
        .concat(),
    );
    assert!(!ok && out.contains("<repository>/<type>/<tag>"), "{out}");
    assert!(!db.exists(), "a refused server made its database");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_root_key_in_kms() {
    use nucleus_aws_kms::mock::Mock;
    let kms = Mock::start();
    let arn = kms.add_key("alias/nucleus-cli");
    let env = kms.env_vars();
    let dir = temp_dir("kms");
    std::fs::create_dir_all(&dir).unwrap();
    let planted = "planted-kms-5b1d93e0";
    let db = dir.join("db");
    let dbs = db.to_str().unwrap();
    let root = ["--root-kms", "aws-kms:alias/nucleus-cli"];
    let (ok, out) = nucleus_with(
        &[&["sql", dbs, "--encrypt-data", "yes"][..], &root].concat(),
        &format!("CREATE TABLE t (v TEXT);\nINSERT INTO t VALUES ('{planted}');\n"),
        &env,
    );
    assert!(ok, "{out}");
    assert_eq!(files_holding(&db, planted.as_bytes()), Vec::<String>::new());
    let ring = std::fs::read_to_string(dir.join("db.keyring")).unwrap();
    assert!(ring.contains(&format!("root aws-kms:{arn} ")), "{ring}");
    assert!(!dir.join("db.root-key").exists());
    let select = [&["sql", dbs, "-c", "SELECT v FROM t"][..], &root].concat();
    let (ok, out) = nucleus_with(&select, "", &env);
    assert!(ok && out.contains(planted), "{out}");
    // The key's ARN names the same root as its alias.
    let by_arn = format!("aws-kms:{arn}");
    let (ok, out) = nucleus_with(
        &["sql", dbs, "-c", "SELECT v FROM t", "--root-kms", &by_arn],
        "",
        &env,
    );
    assert!(ok && out.contains(planted), "{out}");

    // The key disabled in KMS: the database does not open.
    kms.set_enabled(&arn, false);
    let (ok, out) = nucleus_with(&select, "", &env);
    assert!(!ok && out.contains("not Enabled"), "{out}");
    kms.set_enabled(&arn, true);
    let (ok, out) = nucleus_with(&select, "", &env);
    assert!(ok && out.contains(planted), "{out}");
    // Another key is another root.
    kms.add_key("alias/other");
    let (ok, out) = nucleus_with(
        &[
            "sql",
            dbs,
            "-c",
            "SELECT v FROM t",
            "--root-kms",
            "aws-kms:alias/other",
        ],
        "",
        &env,
    );
    assert!(!ok && out.contains("was wrapped by the root key"), "{out}");

    // A database under a file's root moved under the KMS key.
    let db2 = dir.join("db2");
    let dbs2 = db2.to_str().unwrap();
    let (ok, out) = nucleus(
        &["sql", dbs2, "--encrypt-data", "yes"],
        &format!("CREATE TABLE t (v TEXT);\nINSERT INTO t VALUES ('{planted}');\n"),
    );
    assert!(ok, "{out}");
    let (ok, out) = nucleus_with(
        &[
            "keys",
            dbs2,
            "rotate-root",
            "--to-root-kms",
            "aws-kms:alias/nucleus-cli",
        ],
        "",
        &env,
    );
    assert!(ok, "{out}");
    let ring = std::fs::read_to_string(dir.join("db2.keyring")).unwrap();
    assert!(ring.contains(&format!("root aws-kms:{arn} ")), "{ring}");
    let (ok, out) = nucleus_with(
        &[&["sql", dbs2, "-c", "SELECT v FROM t"][..], &root].concat(),
        "",
        &env,
    );
    assert!(ok && out.contains(planted), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The data key rotated (PLAN.md §M14.30 K3f): `ROTATE KEY data` with
/// the database in use — the keyring holds both keys, the database opens
/// and takes writes midway, a second rotation waits for the first —,
/// `nucleus keys <dir> rotate data` finishing it (every page sealed again,
/// the old key dropped), then a rotation done by it alone; the rows the
/// same, none in the clear.
#[test]
fn the_data_key_rotated() {
    let dir = temp_dir("rotate-data");
    std::fs::create_dir_all(&dir).unwrap();
    let planted = "planted-rotate-data-3c9e71a2";
    let db = dir.join("db");
    let dbs = db.to_str().unwrap();
    let (ok, out) = nucleus(
        &["sql", dbs, "--encrypt-data", "yes"],
        &format!(
            "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);\n\
             INSERT INTO t SELECT g, '{planted} ' || g FROM generate_series(1, 3000) g;\n"
        ),
    );
    assert!(ok, "{out}");
    let keyring = || std::fs::read_to_string(dir.join("db.keyring")).unwrap();
    let data_id = || {
        keyring()
            .lines()
            .find(|l| l.starts_with("dek data "))
            .unwrap()
            .split(' ')
            .nth(2)
            .unwrap()
            .to_string()
    };
    let first = data_id();

    let (ok, out) = nucleus(&["sql", dbs, "-c", "ROTATE KEY data"], "");
    assert!(ok, "{out}");
    assert!(keyring().contains("prev data "), "{}", keyring());
    assert_ne!(data_id(), first);
    let (ok, out) = nucleus(
        &["sql", dbs],
        "INSERT INTO t VALUES (5000, 'midway');\nSELECT count(*) FROM t;\n",
    );
    assert!(ok && out.contains("3001"), "{out}");
    let (ok, out) = nucleus(&["sql", dbs, "-c", "ROTATE KEY data"], "");
    assert!(!ok && out.contains("still running"), "{out}");
    let (ok, out) = nucleus(&["sql", dbs, "-c", "ROTATE KEY secrets"], "");
    assert!(
        !ok && out.contains("nucleus keys <dir> rotate secrets"),
        "{out}"
    );

    let (ok, out) = nucleus(&["keys", dbs, "rotate", "data"], "");
    assert!(ok && out.contains("sealed again under it"), "{out}");
    assert!(!keyring().contains("prev data "), "{}", keyring());
    let second = data_id();
    let (ok, out) = nucleus(&["keys", dbs, "rotate", "data"], "");
    assert!(ok, "{out}");
    assert!(!keyring().contains("prev data "), "{}", keyring());
    assert_ne!(data_id(), second);

    let (ok, out) = nucleus(
        &[
            "sql",
            dbs,
            "-c",
            "SELECT count(*), max(v) FROM t WHERE id < 5000",
        ],
        "",
    );
    assert!(ok && out.contains("3000") && out.contains(planted), "{out}");
    assert_eq!(files_holding(&db, planted.as_bytes()), Vec::<String>::new());
    let _ = std::fs::remove_dir_all(&dir);
}

/// PLAN.md §M14.30 K4b over the network: a sealed table on a server; the
/// subject's key given into its user's keeping (`k`, never a statement);
/// another connection refused its rows until it presents the user's
/// secret (a wrong one refused, `28000`).
#[test]
fn a_key_its_user_holds_over_the_network() {
    let dir = temp_dir("held-key");
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("db");
    let d = db.to_str().unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Kill(
        Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["server", d, "--listen", "127.0.0.1:0"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let first = listening_line(server.0.stderr.take().unwrap());
    let addr = first
        .split_whitespace()
        .find(|w| w.starts_with("127.0.0.1:"))
        .unwrap_or_else(|| panic!("no address in {first:?}"))
        .to_string();
    let port: u16 = addr.rsplit(':').next().unwrap().parse().unwrap();
    let connect = || {
        nucleus_client::Client::connect(nucleus_client::Config {
            host: "127.0.0.1".into(),
            port,
            ..nucleus_client::Config::default()
        })
        .unwrap()
    };
    let mut admin = connect();
    for sql in [
        "CREATE TABLE notes (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)",
        "ALTER TABLE notes SET SUBJECT (owner)",
        "INSERT INTO notes VALUES (1, 'ann', 'held-planted-91c2'), (2, 'bob', 'Tisza')",
    ] {
        admin.execute(sql, &[]).unwrap();
    }
    let secret = [0x42u8; 32];
    admin.hold_subject_key("ann", &secret).unwrap();

    let mut other = connect();
    let e = other
        .execute("SELECT body FROM notes ORDER BY id", &[])
        .unwrap_err();
    assert!(e.to_string().contains("28000"), "{e}");
    let e = other.present_subject_key("ann", &[1; 32]).unwrap_err();
    assert!(e.to_string().contains("28000"), "{e}");
    other.present_subject_key("ann", &secret).unwrap();
    let r = other
        .execute("SELECT body FROM notes ORDER BY id", &[])
        .unwrap();
    let text = format!("{r:?}");
    assert!(
        text.contains("held-planted-91c2") && text.contains("Tisza"),
        "{text}"
    );
    drop(server);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The nucleus protocol on a Unix socket (PLAN.md §M14.33 R2): `nucleus
/// sql -h <path>` reaches the server by it; a socket a server answers on
/// is refused to a second one, a file left by a stopped one replaced.
#[cfg(unix)]
#[test]
fn a_unix_socket() {
    let dir = temp_dir("socket");
    let d = dir.to_str().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    // A short path: a socket's is bounded (104 bytes on macOS).
    let sock = format!("/tmp/nucleus-test-{}.sock", std::process::id());
    let _ = std::fs::remove_file(&sock);
    let db = dir.join("db");
    let start = |sock: &str| {
        let mut server = Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args([
                "server",
                db.to_str().unwrap(),
                "--listen",
                "127.0.0.1:0",
                "--socket",
                sock,
            ])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let first = listening_line(server.stderr.take().unwrap());
        (server, first)
    };
    let (mut server, first) = start(&sock);
    assert!(
        first.contains(&format!("{sock} (nucleus protocol, Unix socket)")),
        "{first}"
    );
    let (ok, out) = nucleus(
        &[
            "sql",
            "-h",
            &sock,
            "-c",
            "CREATE TABLE t (id INT PRIMARY KEY, s TEXT)",
        ],
        "",
    );
    assert!(ok, "{out}");
    let (ok, out) = nucleus(
        &["sql", "-h", &sock],
        "INSERT INTO t VALUES (1, 'one'), (2, 'two');\nSELECT s FROM t WHERE id = 2;\n",
    );
    assert!(ok && out.contains("two") && !out.contains("one\n"), "{out}");
    // A second server on the same socket: refused.
    let other = dir.join("other");
    let (ok, out) = nucleus(
        &[
            "server",
            other.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
            "--socket",
            &sock,
        ],
        "",
    );
    assert!(
        !ok && out.contains("a server listens there already"),
        "{out}"
    );
    server.kill().unwrap();
    server.wait().unwrap();
    // The file left behind: replaced by the next server.
    assert!(std::path::Path::new(&sock).exists());
    let (mut server, _) = start(&sock);
    let (ok, out) = nucleus(&["sql", "-h", &sock, "-c", "SELECT count(*) FROM t"], "");
    assert!(ok && out.contains(" 2"), "{out}");
    server.kill().unwrap();
    server.wait().unwrap();
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = d;
}

/// A stop request (issue #17): `SIGTERM` — what `docker stop`, systemd
/// and Kubernetes send — ends the sessions and takes a checkpoint, so the
/// next start replays nothing; `kill -9` leaves the WAL to replay, as a
/// crash does (and says so).  Nothing committed is lost either way.
#[cfg(unix)]
#[test]
fn a_stop_request_checkpoints() {
    use std::io::BufRead;
    let dir = temp_dir("stop");
    let d = dir.to_str().unwrap();
    // The server, its stderr's lines up to the one saying where it
    // listens, and the reader for the rest.
    /// The server killed even when an assertion fails.
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let start = || {
        let mut server = Kill(
            Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(["server", d, "--listen", "127.0.0.1:0"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut r = std::io::BufReader::new(server.0.stderr.take().unwrap());
        let mut before = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(r.read_line(&mut line).unwrap(), 0, "{before}");
            before += &line;
            if line.contains(" listening on ") {
                let addr = line
                    .split_whitespace()
                    .find(|w| w.starts_with("127.0.0.1:"))
                    .unwrap()
                    .to_string();
                return (server, r, before, addr);
            }
        }
    };
    let signal = |server: &Kill, sig: &str| {
        let ok = Command::new("kill")
            .args([sig, &server.0.id().to_string()])
            .status()
            .unwrap();
        assert!(ok.success());
    };
    let write = |addr: &str, from: u32| {
        let (ok, out) = ncsql(
            &["-h", addr],
            &format!(
                "CREATE TABLE IF NOT EXISTS t (id INT PRIMARY KEY, v TEXT);\n\
                 INSERT INTO t SELECT i, 'v' || i FROM generate_series({from}, {}) i;\n\
                 UPDATE t SET v = v || '!' WHERE id % 3 = 0;\n",
                from + 19_999
            ),
        );
        assert!(ok, "{out}");
    };
    let count = |addr: &str| {
        let (ok, out) = ncsql(&["-h", addr, "-c", "SELECT count(*) FROM t"], "");
        assert!(ok, "{out}");
        out
    };
    // SIGTERM: exit 0 after a checkpoint; the next start replays nothing.
    let (mut server, mut r, _, addr) = start();
    write(&addr, 1);
    signal(&server, "-TERM");
    let status = server.0.wait().unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut r, &mut rest).unwrap();
    assert!(status.success(), "{status:?}: {rest}");
    assert!(rest.contains("stopped: checkpoint taken"), "{rest}");
    let (mut server, _r, before, addr) = start();
    assert!(!before.contains("recovered:"), "{before}");
    assert!(count(&addr).contains(" 20000"));
    // kill -9: the WAL replayed at the next start, every commit there.
    write(&addr, 20_001);
    signal(&server, "-KILL");
    server.0.wait().unwrap();
    let (server, _r, before, addr) = start();
    assert!(before.contains("recovered:"), "{before}");
    assert!(count(&addr).contains(" 40000"));
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A server cut into ranges (`--ranges`, PLAN.md §M18 S2): `SPLIT AT`
/// and `nc_catalog.ranges` over the network, the ranges kept across a
/// restart; without `--ranges`, `SPLIT AT` refused.
#[test]
fn a_server_cut_into_ranges() {
    use std::io::BufRead;
    let dir = temp_dir("ranges");
    let d = dir.to_str().unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let start = |ranges: bool| {
        let mut args = vec!["server", d, "--listen", "127.0.0.1:0"];
        if ranges {
            // Split past 64 kB, checked often (S3's size check).
            args.extend(["--ranges", "--range-split", "64kB", "--range-check", "50ms"]);
        }
        let mut server = Kill(
            Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(&args)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut r = std::io::BufReader::new(server.0.stderr.take().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(r.read_line(&mut line).unwrap(), 0);
            if line.contains(" listening on ") {
                let addr = line
                    .split_whitespace()
                    .find(|w| w.starts_with("127.0.0.1:"))
                    .unwrap()
                    .to_string();
                return (server, addr);
            }
        }
    };
    let sql = |addr: &str, q: &str| {
        let (ok, out) = ncsql(&["-h", addr, "-c", q], "");
        (ok, out)
    };
    let (server, addr) = start(true);
    let (ok, out) = ncsql(
        &["-h", &addr],
        "CREATE TABLE t (id INT PRIMARY KEY, v TEXT);\n\
         INSERT INTO t SELECT i, 'v' || i FROM generate_series(1, 1000) i;\n\
         ALTER TABLE t SPLIT AT VALUES (250), (500), (750);\n",
    );
    assert!(ok, "{out}");
    let sticky = "SELECT count(*) FROM nc_catalog.ranges WHERE table_name = 't' AND sticky";
    let (ok, out) = sql(&addr, sticky);
    assert!(ok && out.contains(" 3"), "{out}");
    let (ok, out) = sql(
        &addr,
        "SELECT count(*), sum(id) FROM t WHERE id BETWEEN 200 AND 800",
    );
    assert!(ok && out.contains("601") && out.contains("300500"), "{out}");
    drop(server);
    // Restarted: the ranges are its records'.
    let (server, addr) = start(true);
    let (ok, out) = sql(&addr, sticky);
    assert!(ok && out.contains(" 3"), "{out}");
    // Grown past the split size: split in the background.
    let (ok, out) = sql(
        &addr,
        "INSERT INTO t SELECT i, md5(i::text) || md5((i * 7)::text) FROM generate_series(1001, 20000) i",
    );
    assert!(ok, "{out}");
    let by_size = "SELECT count(*) FROM nc_catalog.ranges WHERE table_name = 't' AND NOT sticky";
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let (ok, out) = sql(&addr, by_size);
        let n: i64 = out
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .next()
            .unwrap_or(0);
        if ok && n >= 10 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "not split by size: {out}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let (ok, out) = sql(&addr, "SELECT count(*), sum(id) FROM t");
    assert!(
        ok && out.contains("20000") && out.contains("200010000"),
        "{out}"
    );
    drop(server);
    // Not cut into ranges: refused, the view empty.
    let (server, addr) = start(false);
    let (ok, out) = sql(&addr, "ALTER TABLE t SPLIT AT VALUES (100)");
    assert!(!ok && out.contains("not cut into ranges"), "{out}");
    let (ok, out) = sql(&addr, "SELECT count(*) FROM nc_catalog.ranges");
    assert!(ok && out.contains(" 0"), "{out}");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A cluster managed (PLAN.md §M17.5 R6): a primary, a replica and a
/// witness as processes; the checks a load balancer polls, the
/// replication's metrics, `nucleus cluster status` from any member,
/// `nc_drop_slot`; the primary killed, the same checks show the replica
/// elected.
/// The milestone's *Done when* with real processes (§M17.5): a primary
/// and two replicas, each commit waiting for one of them; four writers
/// on the primary, killed (`SIGKILL`) under their load.  A replica is
/// elected, every commit the writers were answered is on it, and the
/// other replica follows it to its last commit.
#[test]
fn a_primary_killed_under_synchronous_load_loses_no_answered_commit() {
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = temp_dir("cluster-kill");
    std::fs::create_dir_all(&dir).unwrap();
    let free = spare_ports(6);
    let at = |i: usize| format!("127.0.0.1:{}", free[i]);
    let names = ["a", "b", "c"];
    let start = |i: usize| {
        let others: Vec<String> = (0..3)
            .filter(|&j| j != i)
            .map(|j| format!("{}@{}", names[j], at(j)))
            .collect();
        let mut args: Vec<String> = [
            "server",
            dir.join(names[i]).to_str().unwrap(),
            "--listen",
            &at(i),
            "--metrics",
            &at(3 + i),
            "--cluster",
            &others.join(","),
            "--member",
            names[i],
            "--lease",
            "500",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if i == 0 {
            args.extend(["--replication", "--sync-replicas", "1"].map(String::from));
        } else {
            args.extend(["--replica-of", &at(0), "--replica-slot", names[i]].map(String::from));
            // Synchronous too once elected.
            args.extend(["--sync-replicas", "1"].map(String::from));
        }
        Kill(
            Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(&args)
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(dir.join(format!("{}.log", names[i]))).unwrap())
                .spawn()
                .unwrap(),
        )
    };
    let mut members: Vec<Option<Kill>> = (0..3).map(|i| Some(start(i))).collect();
    let health = |i: usize, path: &str| {
        let addr = at(3 + i);
        // (A member killed or starting may reset the connection.)
        try_http_get(&addr, path).is_some_and(|(status, _)| status == "HTTP/1.1 200 OK")
    };
    let until = |what: &str, f: &dyn Fn() -> bool| {
        let started = std::time::Instant::now();
        while !f() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "waiting for {what}: {}",
                names
                    .map(|n| std::fs::read_to_string(dir.join(format!("{n}.log")))
                        .unwrap_or_default())
                    .join("\n---\n")
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    until("the primary leased", &|| health(0, "/health/primary"));
    until("the replicas following", &|| {
        health(1, "/health/replica") && health(2, "/health/replica")
    });
    let connect = |i: usize| {
        nucleus_client::Client::connect(nucleus_client::Config {
            host: "127.0.0.1".into(),
            port: free[i],
            ..nucleus_client::Config::default()
        })
    };
    connect(0)
        .unwrap()
        .execute("CREATE TABLE t (id bigint PRIMARY KEY, w int)", &[])
        .unwrap();
    let answered: std::sync::Arc<std::sync::Mutex<Vec<i64>>> = Default::default();
    // What ended each writer: said if the commits never come.
    let ends: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    let writers: Vec<_> = (0..4i64)
        .map(|w| {
            let answered = std::sync::Arc::clone(&answered);
            let ends = std::sync::Arc::clone(&ends);
            let port = free[0];
            std::thread::spawn(move || {
                let mut c = match nucleus_client::Client::connect(nucleus_client::Config {
                    host: "127.0.0.1".into(),
                    port,
                    ..nucleus_client::Config::default()
                }) {
                    Ok(c) => c,
                    Err(e) => return ends.lock().unwrap().push(format!("connecting: {e}")),
                };
                let mut id = 1_000_000 * (w + 1);
                loop {
                    id += 1;
                    let sql = format!("INSERT INTO t VALUES ({id}, {w})");
                    if let Err(e) = c.execute(&sql, &[]) {
                        return ends.lock().unwrap().push(format!("{sql}: {e}"));
                    }
                    answered.lock().unwrap().push(id);
                }
            })
        })
        .collect();
    until("commits under load", &|| {
        let (n, ends) = (answered.lock().unwrap().len(), ends.lock().unwrap());
        assert!(ends.len() < 4 || n >= 400, "{n} commits, then {ends:?}");
        n >= 400
    });
    let mut primary = members[0].take().unwrap();
    primary.0.kill().unwrap();
    let _ = primary.0.wait();
    for w in writers {
        w.join().unwrap();
    }
    let answered = answered.lock().unwrap().clone();
    until("a replica elected", &|| {
        health(1, "/health/primary") || health(2, "/health/primary")
    });
    let (new, other) = if health(1, "/health/primary") {
        (1, 2)
    } else {
        (2, 1)
    };
    let mut c = connect(new).unwrap();
    let ids = |c: &mut nucleus_client::Client| -> std::collections::BTreeSet<i64> {
        c.rows("SELECT id FROM t", &[])
            .unwrap()
            .into_iter()
            .map(|r| match &r[0] {
                nucleus_client::Value::Int(v) => *v,
                v => panic!("{v:?}"),
            })
            .collect()
    };
    let there = ids(&mut c);
    let lost: Vec<_> = answered.iter().filter(|id| !there.contains(id)).collect();
    assert!(
        lost.is_empty(),
        "{} of {} answered commits lost: {:?}",
        lost.len(),
        answered.len(),
        &lost[..lost.len().min(10)]
    );
    // Writes there (each waiting for the other replica, which follows it).
    c.execute("INSERT INTO t VALUES (1, 0)", &[]).unwrap();
    until("the other replica following the new primary", &|| {
        connect(other)
            .ok()
            .and_then(|mut o| o.rows("SELECT count(*) FROM t WHERE id = 1", &[]).ok())
            .is_some_and(|r| matches!(r[0][0], nucleus_client::Value::Int(1)))
    });
    drop(members);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cluster_seen_whole_and_by_its_checks() {
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = temp_dir("cluster");
    std::fs::create_dir_all(&dir).unwrap();
    let free = spare_ports(5);
    let at = |i: usize| format!("127.0.0.1:{}", free[i]);
    let (a, b, w, ma, mb) = (at(0), at(1), at(2), at(3), at(4));
    let start = |args: Vec<String>, log: &str| {
        Kill(
            Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(&args)
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(dir.join(log)).unwrap())
                .spawn()
                .unwrap(),
        )
    };
    let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let d = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let a_args = s(&[
        "server",
        &d("a"),
        "--listen",
        &a,
        "--metrics",
        &ma,
        "--replication",
        "--cluster",
        &format!("b@{b},w@{w}"),
        "--member",
        "a",
        "--lease",
        "500",
        "--rejoin",
    ]);
    let mut primary = start(a_args.clone(), "a.log");
    let _replica = start(
        s(&[
            "server",
            &d("b"),
            "--listen",
            &b,
            "--metrics",
            &mb,
            "--replica-of",
            &a,
            "--replica-slot",
            "b",
            "--cluster",
            &format!("a@{a},w@{w}"),
            "--member",
            "b",
            "--lease",
            "500",
        ]),
        "b.log",
    );
    let _witness = start(
        s(&[
            "witness",
            &d("w"),
            "--listen",
            &w,
            "--cluster",
            &format!("a@{a},b@{b}"),
            "--member",
            "w",
            "--lease",
            "500",
        ]),
        "w.log",
    );
    // `None` when the server does not answer (not up yet, or gone: a
    // wait then fails with the servers' logs, which say why).
    let get = |addr: &str, path: &str| try_http_get(addr, path);
    let until = |what: &str, f: &dyn Fn() -> bool| {
        let started = std::time::Instant::now();
        while !f() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "waiting for {what}: {}",
                ["a.log", "b.log", "w.log"]
                    .map(|l| std::fs::read_to_string(dir.join(l)).unwrap_or_default())
                    .join("\n---\n")
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    };
    let ok = |addr: &str, path: &str| {
        get(addr, path).is_some_and(|(status, _)| status == "HTTP/1.1 200 OK")
    };
    until("the primary leased", &|| ok(&ma, "/health/primary"));
    until("the replica following", &|| ok(&mb, "/health/replica"));
    // Each check passes on its own role only.
    assert_eq!(
        get(&mb, "/health/primary").unwrap(),
        (
            "HTTP/1.1 503 Service Unavailable".to_string(),
            "not the primary: replica\n".to_string()
        )
    );
    assert_eq!(
        get(&ma, "/health/replica").unwrap().1,
        "not a replica: primary\n"
    );
    until("the replica caught up", &|| {
        ok(&mb, "/health/replica?lag=0")
    });
    let (_, m) = get(&ma, "/metrics").unwrap();
    assert_eq!(
        sample(&m, "nucleus_replication_role{role=\"primary\"}"),
        1.0
    );
    assert_eq!(sample(&m, "nucleus_replication_writable"), 1.0);
    assert_eq!(sample(&m, "nucleus_cluster_leased"), 1.0);
    // Each member has answered the primary lately: once — a member started
    // after the primary answers its next round, not at once (the lease
    // needed one of the two).
    for member in ["b", "w"] {
        until(&format!("{member} answering the primary"), &|| {
            let (_, m) = get(&ma, "/metrics").unwrap();
            sample(
                &m,
                &format!("nucleus_cluster_member_answered_seconds{{member=\"{member}\"}}"),
            ) < 5.0
        });
    }
    assert_eq!(
        sample(&m, "nucleus_replication_slot_connected{slot=\"b\"}"),
        1.0
    );
    let (_, mr) = get(&mb, "/metrics").unwrap();
    assert_eq!(
        sample(&mr, "nucleus_replication_role{role=\"replica\"}"),
        1.0
    );
    assert_eq!(sample(&mr, "nucleus_replica_connected"), 1.0);
    // Every metric the alert rules name is served by a primary or a replica.
    let rules = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/alerts/replication.yml"),
    )
    .unwrap();
    let names: std::collections::BTreeSet<&str> = rules
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| w.starts_with("nucleus_"))
        .collect();
    assert!(names.len() >= 9, "{names:?}");
    for name in names {
        let typed = format!("# TYPE {name} ");
        assert!(
            m.contains(&typed) || mr.contains(&typed),
            "{name}, in docs/alerts/replication.yml, is not served"
        );
    }
    // The whole, from any member.
    for from in [&a, &b, &w] {
        let (ok, out) = nucleus(&["cluster", "status", "-h", from], "");
        assert!(ok, "{out}");
        let line = |name: &str| {
            out.lines()
                .find(|l| l.starts_with(&format!("{name} ")))
                .unwrap_or_else(|| panic!("no {name} in\n{out}"))
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        // (Each login writes an audit record: the lag moves.)
        assert!(
            line("a").contains(&format!("{a} primary 0 held replicas: b ")),
            "{out}"
        );
        assert!(line("b").contains(&format!("{b} replica 0")), "{out}");
        assert!(line("b").ends_with(&format!("following {a}")), "{out}");
        assert!(line("w").contains(&format!("{w} witness 0")), "{out}");
        assert!(out.ends_with("taking writes: a\n"), "{out}");
    }
    // A slot in use is not dropped; one unknown is not there.
    let (_, out) = nucleus(&["sql", "-h", &a, "-c", "SELECT nc_drop_slot('b')"], "");
    assert!(out.contains("in use by a connected replica"), "{out}");
    let (_, out) = nucleus(&["sql", "-h", &a, "-c", "SELECT nc_drop_slot('nope')"], "");
    assert!(out.contains('f'), "{out}");
    // The primary killed: the replica elected, its checks say so.
    let _ = primary.0.kill();
    let _ = primary.0.wait();
    until("the replica elected", &|| ok(&mb, "/health/primary"));
    assert!(!ok(&mb, "/health/replica"));
    // (Its lease lapses for a moment where the machine is busy.)
    until("it takes writes", &|| {
        nucleus(&["cluster", "status", "-h", &b], "")
            .1
            .ends_with("taking writes: b\n")
    });
    let (ok, out) = nucleus(&["cluster", "status", "-h", &b], "");
    assert!(ok, "{out}");
    assert!(out.contains("unreachable"), "{out}");
    assert!(out.ends_with("taking writes: b\n"), "{out}");
    // The old primary started again (§M17.5 R7, --rejoin): replaced, it
    // exits so (75); started once more, it sets its directory aside and
    // follows the new primary, seeded anew.
    let mut again = start(a_args.clone(), "a2.log");
    let started = std::time::Instant::now();
    let code = loop {
        if let Some(st) = again.0.try_wait().unwrap() {
            break st.code();
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "the old primary still running: {}",
            std::fs::read_to_string(dir.join("a2.log")).unwrap_or_default()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let log = std::fs::read_to_string(dir.join("a2.log")).unwrap_or_default();
    assert_eq!(code, Some(75), "{log}");
    assert!(log.contains("replaced by epoch 1: exiting (75)"), "{log}");
    let (ok_b, _) = nucleus(&["sql", "-h", &b, "-c", "CREATE TABLE after (id int)"], "");
    assert!(ok_b);
    let _rejoined = start(a_args.clone(), "a3.log");
    until("the old primary following", &|| {
        let (_, out) = nucleus(&["cluster", "status", "-h", &b], "");
        out.lines()
            .any(|l| l.starts_with("a ") && l.trim_end().ends_with(&format!("following {b}")))
    });
    assert!(dir.join("a.forked-1").join("data").exists());
    let log = std::fs::read_to_string(dir.join("a3.log")).unwrap_or_default();
    assert!(log.contains("set aside in"), "{log}");
    // Seeded from the new primary: what it made after the old one left —
    // once the seed is in (following, it may still be taking it: a
    // replica lags, and a slow machine showed it before the table).
    until("the new primary's table on the rejoined", &|| {
        let (_, out) = nucleus(&["sql", "-h", &a, "-c", "SELECT count(*) FROM after"], "");
        out.lines().any(|l| l.trim() == "0")
    });
    let (_, out) = nucleus(&["cluster", "status", "-h", &a], "");
    assert!(out.ends_with("taking writes: b\n"), "{out}");
    drop(_replica);
    drop(_witness);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Servers as nodes of the cluster's ranges (PLAN.md §M20 C4): `nucleus
/// cluster init`, three servers joining the first; `nucleus cluster kv`
/// through any; `nucleus cluster nodes`, `nc_catalog.cluster_ranges`;
/// the first node — the driver's — decommissioned with `nucleus cluster
/// decommission --wait` through another, its keys still served.
#[test]
fn nodes_of_ranges_joined_seen_and_decommissioned() {
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = temp_dir("ranges-nodes");
    std::fs::create_dir_all(&dir).unwrap();
    let free = spare_ports(4);
    let at = |i: usize| format!("127.0.0.1:{}", free[i]);
    let d = |i: usize| dir.join(format!("n{i}")).to_str().unwrap().to_string();
    let (ok, out) = nucleus(
        &[
            "cluster",
            "init",
            &d(0),
            "--address",
            &at(0),
            "--locality",
            "zone=a",
        ],
        "",
    );
    assert!(ok && out.contains("a new cluster's first"), "{out}");
    let mut servers = Vec::new();
    for i in 0..4 {
        let zone = format!("zone={}", ["a", "b", "c", "d"][i]);
        let mut args = vec!["server".to_string(), d(i), "--listen".into(), at(i)];
        if i > 0 {
            args.extend(["--join".into(), at(0)]);
        }
        args.extend(["--locality".into(), zone]);
        servers.push(Kill(
            Command::new(env!("CARGO_BIN_EXE_nucleus"))
                .args(&args)
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(dir.join(format!("n{i}.log"))).unwrap())
                .spawn()
                .unwrap(),
        ));
    }
    let until = |what: &str, f: &dyn Fn() -> bool| {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !f() {
            assert!(std::time::Instant::now() < end, "{what}: not in 60 s");
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    };
    let sql = |i: usize, q: &str| nucleus(&["sql", "-h", &at(i), "-c", q], "");
    // A one-row, one-column answer's value.
    let one = |i: usize, q: &str| {
        let (_, out) = sql(i, q);
        out.lines().nth(2).unwrap_or_default().trim().to_string()
    };
    until("every range on three nodes of four", &|| {
        one(
            1,
            "SELECT count(*) FROM nc_catalog.cluster_ranges WHERE voters LIKE '%,%,%'",
        ) == "2"
            && one(1, "SELECT count(*) FROM nc_catalog.nodes") == "4"
    });
    // Each node's release and the level its build reads, and the
    // cluster's level, as every node says (§M29 U5).
    until("the cluster's level told", &|| {
        one(
            1,
            &format!(
                "SELECT count(*) FROM nc_catalog.nodes WHERE release = '{}' \
                 AND reads_level >= cluster_level AND cluster_level >= 1",
                env!("CARGO_PKG_VERSION")
            ),
        ) == "4"
    });
    for i in 0..4 {
        let key = format!("\\x01k{i}");
        let (ok, out) = nucleus(
            &["cluster", "kv", "put", &key, &format!("v{i}"), "-h", &at(i)],
            "",
        );
        assert!(ok, "{out}");
    }
    let (ok, out) = nucleus(&["cluster", "kv", "get", "\\x01k0", "-h", &at(3)], "");
    assert!(ok && out == "v0\n", "{out}");
    let (ok, out) = nucleus(&["cluster", "kv", "put", "\\x00x", "v", "-h", &at(1)], "");
    assert!(!ok, "the cluster's own keys: {out}");
    // The driver as this node knows it: a moment unknown while its
    // range's leadership moves (§M23 B2 evens them out).
    until("the driver known at the third node", &|| {
        let (ok, nodes) = nucleus(&["cluster", "nodes", "-h", &at(2)], "");
        ok && nodes.contains("(driver)")
            && nodes.contains(" release ")
            && nodes.matches(env!("CARGO_PKG_VERSION")).count() >= 4
    });
    let (ok, nodes) = nucleus(&["cluster", "nodes", "-h", &at(2)], "");
    assert!(ok && nodes.lines().count() == 5, "{nodes}");
    assert!(nodes.contains("(this)"), "{nodes}");
    let first = nodes
        .lines()
        .find(|l| l.contains(&at(0)))
        .and_then(|l| l.split_whitespace().next())
        .unwrap()
        .to_string();
    // Not on the driver's server: refused, naming it — unless the
    // driver moved there since the listing (it did, once, on Windows CI:
    // the call then begins the decommission, which the one below waits
    // out).
    let (_, out) = sql(2, &format!("SELECT nc_decommission({first})"));
    if !nodes
        .lines()
        .any(|l| l.contains(&at(2)) && l.contains("(driver)"))
    {
        assert!(
            out.contains("does not run the driver") || out.contains("decommissioning"),
            "{out}"
        );
    }
    let (_, out) = sql(2, "SELECT nc_decommission(12345)");
    assert!(out.contains("not in the cluster"), "{out}");
    let (ok, out) = nucleus(
        &["cluster", "decommission", &first, "--wait", "-h", &at(2)],
        "",
    );
    assert!(
        ok && out.ends_with(&format!("node {first}: gone\n")),
        "{out}"
    );
    for i in 1..4 {
        for k in 0..4 {
            let (ok, out) = nucleus(
                &["cluster", "kv", "get", &format!("\\x01k{k}"), "-h", &at(i)],
                "",
            );
            assert!(ok && out == format!("v{k}\n"), "{out}");
        }
    }
    // The node gone holds nothing, and says so.
    until("the first node let go", &|| {
        one(0, "SELECT count(role) FROM nc_catalog.cluster_ranges") == "0"
            && one(0, "SELECT state FROM nc_catalog.nodes WHERE self") == "gone"
    });
    let (ok, out) = nucleus(&["cluster", "decommission", &first, "-h", &at(1)], "");
    assert!(!ok && out.contains("gone already"), "{out}");
    drop(servers);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A command's exit code and output, given a minute at most.
fn nucleus_code(args: &[&str]) -> (Option<i32>, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "nucleus {args:?} did not end"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let out = child.wait_with_output().unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (status.code(), text)
}

/// A service's server (PLAN.md §M14.35): its settings from a file, its
/// log to a file with each line's time; a port taken and a directory held
/// are configuration errors (exit 78, which systemd does not restart),
/// the port's holder named.
#[test]
#[cfg_attr(target_os = "wasi", ignore = "no processes")]
fn a_server_from_its_settings_file_and_its_conflicts() {
    let dir = temp_dir("settings");
    std::fs::create_dir_all(&dir).unwrap();
    let (data, log, conf) = (dir.join("data"), dir.join("n.log"), dir.join("n.conf"));
    std::fs::write(
        &conf,
        format!(
            "# a service's settings\ndata = {}\nlisten = 127.0.0.1:0\nlog-file = \"{}\"\n",
            data.display(),
            log.display()
        ),
    )
    .unwrap();
    /// The server stopped however the test ends.
    struct Stopped(std::process::Child);
    impl Drop for Stopped {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let server = Stopped(
        Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["server", "--config", conf.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let line = loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if let Some(l) = text.lines().find(|l| l.contains(" listening on ")) {
            break l.to_string();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no listening line: {text}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // `2026-12-13T09:00:00.000Z nucleus … listening on 127.0.0.1:…`
    assert!(
        line.as_bytes()[10] == b'T' && line.contains("Z nucleus "),
        "{line}"
    );
    let addr = line
        .split_whitespace()
        .find(|w| w.starts_with("127.0.0.1:"))
        .unwrap()
        .to_string();
    let (ok, out) = ncsql(&["-h", &addr, "-c", "SELECT 'from the file' AS x"], "");
    assert!(ok && out.contains("from the file"), "{out}");

    let other = dir.join("other");
    let (code, out) = nucleus_code(&["server", other.to_str().unwrap(), "--listen", &addr]);
    assert_eq!(code, Some(78), "{out}");
    assert!(out.contains("cannot listen on"), "{out}");
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    assert!(
        out.contains(&format!("pid {}", server.0.id())),
        "the holder named: {out}"
    );
    let (code, out) = nucleus_code(&[
        "server",
        "--config",
        conf.to_str().unwrap(),
        "--listen",
        "127.0.0.1:0",
        "--log-file",
        dir.join("second.log").to_str().unwrap(),
    ]);
    let second = std::fs::read_to_string(dir.join("second.log")).unwrap_or_default();
    assert_eq!(code, Some(78), "{out}{second}");
    assert!(second.contains("in use by another process"), "{second}");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A server as it comes: its databases are in the clear as its main one is,
/// and a query reads two of them at once, a table of one name in each.
#[test]
fn two_databases_joined_in_a_server_as_it_comes() {
    let root = temp_dir("databases-joined");
    std::fs::create_dir_all(&root).unwrap();
    let dir = root.join("db");
    let d = dir.to_str().unwrap();
    let init = [("NUCLEUS_PASSWORD".to_string(), "pw".to_string())];
    let (ok, out) = nucleus_with(&["init", d, "--user", "root"], "", &init);
    assert!(ok, "{out}");
    let mut server = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["server", d, "--listen", "127.0.0.1:0"])
        .args(["--metrics", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let line = listening_line(server.stderr.take().unwrap());
    let addrs: Vec<String> = line
        .split_whitespace()
        .filter(|w| w.starts_with("127.0.0.1:"))
        .map(str::to_string)
        .collect();
    let (addr, metrics) = (addrs[0].clone(), &addrs[1]);
    let sql = |database: &str, text: &str| {
        let host = ["sql", "-h", &addr, "-U", "root", "--password", "pw"];
        nucleus(&[&host[..], &["-d", database, "-c", text]].concat(), "")
    };
    for (database, text) in [
        ("nucleus", "CREATE DATABASE shop"),
        (
            "nucleus",
            "CREATE TABLE t (id int, x text); INSERT INTO t VALUES (1, 'here')",
        ),
        (
            "shop",
            "CREATE TABLE t (id int, x text); INSERT INTO t VALUES (1, 'Tihanyi')",
        ),
    ] {
        let (ok, out) = sql(database, text);
        assert!(ok, "{out}");
    }
    let (ok, out) = sql(
        "nucleus",
        "SELECT nucleus.public.t.x || '+' || shop.public.t.x AS both \
         FROM t JOIN shop.public.t USING (id)",
    );
    assert!(ok && out.contains("here+Tihanyi"), "{out}");
    // An attached server of the database's name: its tables have two parts,
    // the database's three.
    let port = addr.rsplit_once(':').unwrap().1;
    let (ok, out) = sql(
        "nucleus",
        &format!(
            "CREATE SECRET pw VALUE 'pw'; \
             CREATE SERVER far FOREIGN DATA WRAPPER nucleus \
                 OPTIONS (host '127.0.0.1', port '{port}', dbname 'nucleus', tls 'off'); \
             CREATE USER MAPPING FOR CURRENT_USER SERVER far OPTIONS (user 'root', secret 'pw'); \
             ATTACH SERVER far AS shop; \
             SELECT a.x || '+' || b.x FROM shop.t a, shop.public.t b"
        ),
    );
    assert!(ok && out.contains("here+Tihanyi"), "{out}");
    let (ok, out) = sql("nucleus", "SELECT t.x FROM t, shop.public.t");
    assert!(!ok && out.contains("42P09"), "{out}");
    // From one to the other in the shell; a script stops where it cannot.
    let shell = |text: &str| {
        let host = ["sql", "-h", &addr, "-U", "root", "--password", "pw"];
        nucleus(&host, text)
    };
    let (ok, out) = shell(
        "\\l
\\c shop
SELECT x FROM t;
\\c
SELECT x FROM t;
",
    );
    assert!(ok, "{out}");
    let at = |what: &str| out.find(what).unwrap_or_else(|| panic!("no {what}: {out}"));
    assert!(
        at("Databases") < at("Connected to database \"shop\""),
        "{out}"
    );
    assert!(
        at("Tihanyi") < at("Connected to database \"nucleus\""),
        "{out}"
    );
    assert!(
        at("Connected to database \"nucleus\"") < at(" here"),
        "{out}"
    );
    let (ok, out) = shell(
        "\\c nowhere
DELETE FROM t;
",
    );
    assert!(
        !ok && out.contains("3D000") && !out.contains("DELETE"),
        "{out}"
    );
    // A branch of either, by both names.
    for (database, text) in [
        (
            "shop",
            "CREATE BRANCH dev; CREATE ROLE bob LOGIN PASSWORD 'pw'",
        ),
        ("shop@dev", "UPDATE t SET x = 'Szigliget'"),
        ("nucleus", "CREATE BRANCH trial"),
    ] {
        let (ok, out) = sql(database, text);
        assert!(ok, "{out}");
    }
    let place = "SELECT x || ' in ' || current_database() FROM t";
    for (database, want) in [
        ("shop", "Tihanyi in shop"),
        ("shop@main", "Tihanyi in shop"),
        ("shop@dev", "Szigliget in shop"),
        ("nucleus@trial", "here in nucleus"),
        ("trial", "here in nucleus"),
    ] {
        let (ok, out) = sql(database, place);
        assert!(ok && out.contains(want), "{database}: {out}");
    }
    // (Not by its own name alone, and none in place of one missing.)
    for database in [
        "dev",
        "shop@trial",
        "nucleus@dev",
        "nope@dev",
        "shop@dev@x",
        "@",
        "shop@",
    ] {
        let (ok, out) = sql(database, "SELECT 1");
        assert!(!ok && out.contains("3D000"), "{database}: {out}");
    }
    let (ok, out) = shell("\\c shop@dev\nSELECT x FROM t;\n\\c shop\nDROP BRANCH dev;\n");
    assert!(ok && out.contains("Szigliget"), "{out}");
    let (ok, out) = sql("shop", "CREATE BRANCH dev");
    assert!(ok, "{out}");
    // One who may not enter the database is told the same of a branch that
    // is there and of one that is not.
    let bob = |database: &str| {
        let host = ["sql", "-h", &addr, "-U", "bob", "--password", "pw"];
        let (ok, out) = nucleus(
            &[&host[..], &["-d", database, "-c", "SELECT 1"]].concat(),
            "",
        );
        assert!(!ok && out.contains("3D000"), "{out}");
        out.replace(database, "…")
    };
    assert_eq!(bob("shop@dev"), bob("shop@nope"));
    // Each told apart in the metrics.
    let (_, m) = http_get(metrics, "/metrics", None);
    for d in ["nucleus", "shop"] {
        let sessions = format!("nucleus_database_sessions{{database=\"{d}\"}} 0");
        let writes =
            format!("nucleus_database_statements_total{{database=\"{d}\",kind=\"write\"}}");
        assert!(m.contains(&sessions) && m.contains(&writes), "{m}");
    }
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(!files_holding(&root, b"Tihanyi").is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

/// Several databases in one server (PLAN.md §M30 A11): each with its files
/// and its keys, there after a hard stop and after the root key was
/// changed, encrypted as the main one is, and gone with all it had.
#[test]
fn several_databases_in_a_server() {
    let root = temp_dir("databases");
    std::fs::create_dir_all(&root).unwrap();
    let dir = root.join("db");
    let d = dir.to_str().unwrap();
    let init = [("NUCLEUS_PASSWORD".to_string(), "pw".to_string())];
    let (ok, out) = nucleus_with(&["init", d, "--user", "root"], "", &init);
    assert!(ok, "{out}");
    let (ok, out) = nucleus(&["keys", d, "encrypt"], "");
    assert!(ok, "{out}");
    let start = || {
        let mut server = Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["server", d, "--listen", "127.0.0.1:0"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let line = listening_line(server.stderr.take().unwrap());
        let addr = line
            .split_whitespace()
            .find(|w| w.starts_with("127.0.0.1:"))
            .unwrap_or_else(|| panic!("no address in {line:?}"))
            .to_string();
        (server, addr)
    };
    let sql = |addr: &str, user: &str, database: &str, text: &str| {
        nucleus(
            &[
                "sql",
                "-h",
                addr,
                "-U",
                user,
                "--password",
                "pw",
                "-d",
                database,
                "-c",
                text,
            ],
            "",
        )
    };
    let beside = || -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("db.db-"))
            .collect();
        names.sort();
        names
    };
    let stop = |mut server: std::process::Child| {
        server.kill().unwrap();
        server.wait().unwrap();
    };

    let (server, addr) = start();
    let (ok, out) = sql(
        &addr,
        "root",
        "nucleus",
        "CREATE ROLE ann LOGIN PASSWORD 'pw'; CREATE ROLE bob LOGIN PASSWORD 'pw'",
    );
    assert!(ok, "{out}");
    for name in ["shop", "other"] {
        let (ok, out) = sql(
            &addr,
            "root",
            "nucleus",
            &format!("CREATE DATABASE {name} OWNER ann"),
        );
        assert!(ok, "{out}");
    }
    let (ok, out) = sql(
        &addr,
        "ann",
        "shop",
        "CREATE TABLE t (x text); INSERT INTO t VALUES ('Tihanyi'); \
         CREATE SECRET k VALUE 'v'",
    );
    assert!(ok, "{out}");
    // Closed by default: as one that is not there.
    let (ok, closed) = sql(&addr, "bob", "shop", "SELECT 1");
    let (_, missing) = sql(&addr, "bob", "nope", "SELECT 1");
    assert!(!ok && closed.contains("3D000"), "{closed}");
    let shape = |s: &str, addr: &str, name: &str| s.replace(addr, "").replace(name, "");
    assert_eq!(
        shape(&closed, &addr, "\"shop\""),
        shape(&missing, &addr, "\"nope\"")
    );
    let (ok, out) = sql(&addr, "ann", "other", "SELECT * FROM t");
    assert!(!ok && out.contains("42P01"), "{out}");
    stop(server);
    assert!(files_holding(&root, b"Tihanyi").is_empty());

    let (ok, out) = nucleus(&["upgrade", d, "check"], "");
    assert!(ok && out.contains("nothing to upgrade"), "{out}");

    // Another root key: the databases' keyrings still open.
    let (ok, out) = nucleus(&["keys", d, "rotate-root", "--to-managed-root"], "");
    assert!(ok, "{out}");
    let (server, addr) = start();
    let (ok, out) = sql(
        &addr,
        "ann",
        "shop",
        "SELECT x, current_database() FROM t; CREATE SECRET k2 VALUE 'w'",
    );
    assert!(
        ok && out.contains("Tihanyi") && out.contains("shop"),
        "{out}"
    );
    let keyrings = beside();
    assert_eq!(keyrings.len(), 2, "{keyrings:?}");
    let (ok, out) = sql(&addr, "root", "nucleus", "DROP DATABASE shop");
    assert!(ok, "{out}");
    assert_eq!(beside().len(), 1);
    assert_eq!(std::fs::read_dir(dir.join("databases")).unwrap().count(), 1);
    let (ok, out) = sql(&addr, "ann", "shop", "SELECT 1");
    assert!(!ok && out.contains("3D000"), "{out}");
    stop(server);

    // One whose files are gone does not keep the server from starting.
    std::fs::remove_dir_all(dir.join("databases")).unwrap();
    let (server, addr) = start();
    let (ok, out) = sql(&addr, "root", "nucleus", "SELECT 1");
    assert!(ok, "{out}");
    let (ok, out) = sql(&addr, "ann", "other", "SELECT 1");
    assert!(!ok, "{out}");
    stop(server);
    std::fs::remove_dir_all(&root).unwrap();
}

/// A directory with nothing beside it to write in, a container's volume:
/// its keys, and its other databases', are within it, and found again.
#[cfg(unix)]
#[test]
fn keys_within_where_nothing_goes_beside() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp_dir("within");
    let dir = root.join("data");
    std::fs::create_dir_all(&dir).unwrap();
    let mode = |m| std::fs::set_permissions(&root, PermissionsExt::from_mode(m)).unwrap();
    mode(0o555);
    if std::fs::write(root.join("x"), "").is_ok() {
        std::fs::remove_dir_all(&root).unwrap();
        return;
    }
    let d = dir.to_str().unwrap();
    let (ok, out) = nucleus(&["sql", d, "-c", "CREATE SECRET s VALUE 'v'"], "");
    assert!(ok && out.contains("beside/data.root-key"), "{out}");
    assert!(dir.join("beside/data.keyring").exists());
    // As someone who may write beside it, the same keys: none are made.
    mode(0o755);
    let (ok, out) = nucleus(&["sql", d, "-c", "CREATE SECRET t VALUE 'v'"], "");
    assert!(ok && !out.contains("made"), "{out}");
    let (ok, out) = nucleus(&["keys", d, "rotate-root", "--to-managed-root"], "");
    assert!(ok, "{out}");
    let (ok, out) = nucleus(&["keys", d, "encrypt"], "");
    assert!(ok, "{out}");
    let (ok, out) = nucleus(
        &["sql", d, "-c", "SELECT count(*) FROM nc_catalog.secrets"],
        "",
    );
    assert!(ok && out.contains('2'), "{out}");
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    std::fs::remove_dir_all(&root).unwrap();
}

/// A password meant for the server and empty is not the default one.
#[test]
fn an_empty_password_is_none() {
    let dir = temp_dir("empty-password");
    let d = dir.to_str().unwrap();
    let args = ["server", d, "--listen", "0.0.0.0:0", "--insecure"];
    let env = [("NUCLEUS_PASSWORD".to_string(), String::new())];
    let (ok, out) = nucleus_with(&args, "", &env);
    assert!(!ok && out.contains("NUCLEUS_PASSWORD is empty"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `nucleus admin`: another administrator, another password, on the
/// directory of a stopped server alone; recorded.
#[test]
fn access_lost_and_regained() {
    let dir = temp_dir("admin");
    let d = dir.to_str().unwrap();
    let pw = |p: &str| [("NUCLEUS_PASSWORD".to_string(), p.to_string())];
    let (ok, out) = nucleus_with(&["init", d, "--user", "root"], "", &pw("lost"));
    assert!(ok && out.contains("superuser_from"), "{out}");
    let (ok, out) = nucleus(
        &[
            "sql",
            d,
            "-c",
            "SELECT value FROM nc_catalog.database_settings WHERE name = 'superuser_from'; \
             CREATE ROLE bob LOGIN PASSWORD 'pw'",
        ],
        "",
    );
    assert!(ok && out.contains("local"), "{out}");
    for (args, why) in [
        (["add", d, "root"], "already"),
        (["password", d, "nobody"], "no role"),
        (["password", d, "bob"], "not an administrator"),
        (["add", "/nowhere/at/all", "x"], "no database"),
    ] {
        let (ok, out) = nucleus_with(&["admin", args[0], args[1], args[2]], "", &pw("new"));
        assert!(!ok && out.contains(why), "{out}");
    }
    let (ok, out) = nucleus_with(&["admin", "password", d, "root"], "", &pw("found"));
    assert!(ok, "{out}");
    let (ok, out) = nucleus(&["admin", "add", d, "second"], "\n");
    assert!(ok && out.contains("shown this once"), "{out}");

    let mut server = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["server", d, "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let line = listening_line(server.stderr.take().unwrap());
    let addr = line
        .split_whitespace()
        .find(|w| w.starts_with("127.0.0.1:"))
        .unwrap()
        .to_string();
    let login = |password: &str| {
        nucleus(
            &[
                "sql",
                "-h",
                &addr,
                "-U",
                "root",
                "--password",
                password,
                "-c",
                "SELECT count(*) AS changed FROM nc_catalog.audit WHERE detail LIKE '%ROLE%root%'",
            ],
            "",
        )
    };
    assert!(!login("lost").0);
    let (ok, out) = login("found");
    assert!(ok, "{out}");
    // Not while a server runs on it.
    let (ok, out) = nucleus_with(&["admin", "password", d, "root"], "", &pw("x"));
    assert!(!ok && out.contains("stopped"), "{out}");
    server.kill().unwrap();
    server.wait().unwrap();
    let (ok, out) = nucleus(
        &[
            "sql",
            d,
            "-c",
            "SELECT kind, detail FROM nc_catalog.audit ORDER BY seq",
        ],
        "",
    );
    assert!(ok && out.contains("ALTER ROLE"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `BACKUP TO` in the main database takes every database of the server,
/// encrypted under the owner's root key; `nucleus restore` makes the whole
/// server of it, as it was when the main one's was made, and one of them
/// by itself.
#[test]
fn every_database_backed_up_and_restored() {
    let root = temp_dir("databases-backup");
    std::fs::create_dir_all(&root).unwrap();
    let dir = root.join("db");
    let (repo, key) = (root.join("repo"), root.join("root.key"));
    std::fs::write(&key, format!("{}\n", "5c".repeat(32))).unwrap();
    let (d, repo, key) = (
        dir.to_str().unwrap(),
        repo.to_str().unwrap(),
        key.to_str().unwrap(),
    );
    let start = |d: &str| {
        let mut server = Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["server", d, "--listen", "127.0.0.1:0", "--root-key", key])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let line = listening_line(server.stderr.take().unwrap());
        let addr = line
            .split_whitespace()
            .find(|w| w.starts_with("127.0.0.1:"))
            .unwrap_or_else(|| panic!("no address in {line:?}"))
            .to_string();
        (server, addr)
    };
    let sql = |addr: &str, user: &str, password: &str, database: &str, text: &str| {
        let (ok, out) = nucleus(
            &[
                "sql",
                "-h",
                addr,
                "-U",
                user,
                "--password",
                password,
                "-d",
                database,
                "-c",
                text,
            ],
            "",
        );
        assert!(ok, "{text}: {out}");
        out
    };
    let (server, addr) = start(d);
    let main = |text: &str| sql(&addr, "nucleus", "nucleus", "nucleus", text);
    main("CREATE ROLE root SUPERUSER LOGIN PASSWORD 'pw'");
    let main = |text: &str| sql(&addr, "root", "pw", "nucleus", text);
    main("CREATE TABLE home (x int); INSERT INTO home VALUES (41)");
    main("CREATE DATABASE shop");
    let shop = |text: &str| sql(&addr, "root", "pw", "shop", text);
    shop("CREATE TABLE t (x text); INSERT INTO t VALUES ('first'); CREATE SECRET k VALUE 'v'");
    let out = main(&format!("BACKUP TO '{repo}'"));
    assert!(out.contains("shop") && out.contains("nucleus"), "{out}");
    shop("INSERT INTO t VALUES ('second')");
    let out = main(&format!("BACKUP TO '{repo}'"));
    assert_eq!(out.matches("incremental").count(), 2, "{out}");
    let at = main("SELECT 'at ' || now()::text AS t");
    let at = at.split("at ").nth(1).unwrap().lines().next().unwrap();
    let at = at.trim().to_string();
    shop("INSERT INTO t VALUES ('third')");
    main("CREATE DATABASE late");
    main(&format!("BACKUP TO '{repo}'"));
    let directory = main("SELECT directory FROM nc_catalog.databases WHERE name = 'shop'");
    let directory = directory
        .split_whitespace()
        .find(|w| w.starts_with("databases/"))
        .unwrap()
        .to_string();
    let mut server = server;
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(files_holding(repo.as_ref(), b"second").is_empty());

    // All of it, at the last backup.
    let whole = root.join("whole");
    let w = whole.to_str().unwrap();
    let (ok, out) = nucleus(&["restore", repo, w, "--root-key", key], "");
    assert!(ok && out.contains("database shop: restored"), "{out}");
    let (mut server, addr) = start(w);
    let out = sql(
        &addr,
        "root",
        "pw",
        "shop",
        "SELECT count(*) AS rows, max(x) FROM t; SELECT name FROM nc_catalog.secrets",
    );
    assert!(out.contains("third") && out.contains(" k "), "{out}");
    let out = sql(&addr, "root", "pw", "late", "SELECT current_database()");
    assert!(out.contains("late"), "{out}");
    let out = sql(&addr, "root", "pw", "nucleus", "SELECT x FROM home");
    assert!(out.contains("41"), "{out}");
    server.kill().unwrap();
    server.wait().unwrap();

    // As it was before: with the database of then alone.
    let then = root.join("then");
    let t = then.to_str().unwrap();
    let (ok, out) = nucleus(&["restore", repo, t, "--at", &at, "--root-key", key], "");
    assert!(ok, "{at}: {out}");
    let (mut server, addr) = start(t);
    let out = sql(&addr, "root", "pw", "shop", "SELECT x FROM t");
    assert!(out.contains("second") && !out.contains("third"), "{out}");
    let out = sql(
        &addr,
        "root",
        "pw",
        "nucleus",
        "SELECT name FROM nc_catalog.databases",
    );
    assert!(out.contains("shop") && !out.contains("late"), "{out}");
    server.kill().unwrap();
    server.wait().unwrap();

    // One by itself, a server's main database.
    let one = root.join("one");
    let o = one.to_str().unwrap();
    let from = format!("{repo}/{directory}");
    let (ok, out) = nucleus(&["restore", &from, o, "--root-key", key], "");
    assert!(ok, "{out}");
    let (ok, out) = nucleus(
        &["sql", o, "--root-key", key, "-c", "SELECT max(x) FROM t"],
        "",
    );
    assert!(ok && out.contains("third"), "{out}");
    std::fs::remove_dir_all(&root).unwrap();
}

/// Another nucleus is reached over TLS 1.3, its certificate checked or
/// held to by its hash, and in the clear on this machine alone; and a
/// server does not start where it would speak to others in the clear
/// (PLAN.md §M30 A13).
#[test]
fn servers_speak_to_each_other_encrypted() {
    let root = temp_dir("links");
    std::fs::create_dir_all(&root).unwrap();
    let made = |name: &str| {
        let c = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let (cert, key) = (
            root.join(format!("{name}.crt")),
            root.join(format!("{name}.key")),
        );
        std::fs::write(&cert, c.cert.pem()).unwrap();
        std::fs::write(&key, c.key_pair.serialize_pem()).unwrap();
        let hash = nucleus_crypto::sha256(c.cert.der());
        let hash: String = hash.iter().map(|b| format!("{b:02X}")).collect();
        (
            cert.to_str().unwrap().to_string(),
            key.to_str().unwrap().to_string(),
            c.cert.pem(),
            hash,
        )
    };
    let (cert, key, pem, pin) = made("there");
    let (.., other) = made("other");
    let start = |name: &str, more: &[&str]| {
        let mut server = Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["server", root.join(name).to_str().unwrap()])
            .args(["--listen", "127.0.0.1:0"])
            .args(more)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let line = listening_line(server.stderr.take().unwrap());
        let addr = line
            .split_whitespace()
            .find(|w| w.starts_with("127.0.0.1:"))
            .unwrap()
            .to_string();
        (server, addr)
    };
    let (mut there, far) = start("there", &["--tls-cert", &cert, "--tls-key", &key]);
    let (mut here, near) = start("here", &[]);
    let sql = |addr: &str, text: &str| nucleus(&["sql", "-h", addr, "-c", text], "");
    let ok = |addr: &str, text: &str| {
        let (ok, out) = sql(addr, text);
        assert!(ok, "{text}: {out}");
        out
    };
    ok(
        &far,
        "CREATE TABLE t (x text); INSERT INTO t VALUES ('from-there')",
    );
    ok(&near, "CREATE SECRET pw VALUE 'nucleus'");
    let port = far.rsplit(':').next().unwrap();
    let server = |name: &str, host: &str, more: &str| {
        sql(
            &near,
            &format!(
                "CREATE SERVER {name} FOREIGN DATA WRAPPER nucleus \
                 OPTIONS (host '{host}', port '{port}'{more}); \
                 CREATE USER MAPPING FOR PUBLIC SERVER {name} \
                 OPTIONS (user 'nucleus', secret 'pw'); \
                 CREATE FOREIGN TABLE {name}_t (x text) SERVER {name} OPTIONS (table_name 't')"
            ),
        )
    };
    for (name, more, reaches) in [
        ("pinned", format!(", tls_pin '{pin}'"), true),
        ("authority", format!(", tls_ca '{pem}'"), true),
        ("public", String::new(), false),
        ("wrong", format!(", tls_pin '{other}'"), false),
    ] {
        let (made, out) = server(name, "localhost", &more);
        assert!(made, "{name}: {out}");
        let (read, out) = sql(&near, &format!("SELECT x FROM {name}_t"));
        assert_eq!(read, reaches, "{name}: {out}");
        assert_eq!(out.contains("from-there"), reaches, "{name}: {out}");
        let tried = ok(
            &near,
            &format!(
                "SELECT 'at ' || coalesce(failed_at, 'none') || ', ' || tls \
                 FROM nc_try_server('{name}')"
            ),
        );
        let at = if reaches { "at none, t" } else { "at tls, t" };
        assert!(tried.contains(at), "{name}: {tried}");
    }
    for (host, more, why) in [
        ("192.0.2.1", ", tls 'off'", "this machine's loopback"),
        ("localhost", ", tls 'no-verify'", "without knowing for whom"),
        ("localhost", ", tls_pin 'ab'", "64 hexadecimal digits"),
    ] {
        let (made, out) = server("refused", host, more);
        assert!(!made && out.contains(why), "{host} {more}: {out}");
    }
    let shown = ok(
        &near,
        "SELECT name, secured FROM nc_catalog.foreign_servers ORDER BY name",
    );
    for (name, how) in [("pinned", "pinned"), ("authority", "verified")] {
        assert!(
            (shown.lines()).any(|l| l.contains(name) && l.matches(how).count() >= 1),
            "{shown}"
        );
    }
    for s in [&mut there, &mut here] {
        s.kill().unwrap();
        s.wait().unwrap();
    }
    // A primary and its replica, each showing the other its certificate;
    // one that shows none does not follow, whatever its login.
    let own = [
        "--tls-cert",
        &cert,
        "--tls-key",
        &key,
        "--peer-tls-ca",
        &cert,
    ];
    let with = |more: &[&'static str]| [&own[..], more].concat();
    let (mut primary, at) = start("primary", &with(&["--replication"]));
    ok(
        &at,
        "CREATE TABLE t (x text); INSERT INTO t VALUES ('kept')",
    );
    let of = format!("localhost:{}", at.rsplit(':').next().unwrap());
    let follow = ["--replica-of", &of, "--replica-slot", "r"];
    let (mut replica, there) = start("replica", &[&own[..], &follow].concat());
    let dir = root.join("stranger");
    let (follows, out) = nucleus(
        &[
            "server",
            dir.to_str().unwrap(),
            "--listen",
            "127.0.0.1:0",
            "--peer-tls-ca",
            &cert,
            "--replica-of",
            &of,
            "--replica-slot",
            "s",
        ],
        "",
    );
    assert!(!follows && out.contains("shows a certificate"), "{out}");
    let started = std::time::Instant::now();
    loop {
        let (read, out) = sql(&there, "SELECT x FROM t");
        if read && out.contains("kept") {
            break;
        }
        assert!(started.elapsed().as_secs() < 30, "not followed: {out}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for s in [&mut primary, &mut replica] {
        s.kill().unwrap();
        s.wait().unwrap();
    }
    // Neither towards another machine, nor open to one.
    for args in [
        &["--replica-of", "192.0.2.1:20035"][..],
        &["--replication", "--cluster", "b@192.0.2.1:20035"],
        &["--replication", "--listen", "0.0.0.0:0", "--password", "x"],
    ] {
        let dir = root.join("never");
        let mut all = vec!["server", dir.to_str().unwrap()];
        all.extend(args);
        let (ok, out) = nucleus(&all, "");
        assert!(!ok && out.contains("encrypted"), "{args:?}: {out}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// `--announce` where there is nobody to announce to: said, not passed over.
#[test]
fn nothing_to_announce_on_loopback() {
    let dir = std::env::temp_dir().join(format!("nucleus-announce-{}", std::process::id()));
    let d = dir.to_str().unwrap();
    let (ok, out) = nucleus(&["server", d, "--listen", "127.0.0.1:0", "--announce"], "");
    assert!(!ok && out.contains("this machine alone"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}
