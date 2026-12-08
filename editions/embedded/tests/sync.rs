// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Sync from a database in the process to a server (PLAN.md §M16.7 Y6):
//! `nucleus_client::sync` over the in-process pipe, the device's outbox
//! kept across a close.

use nucleus_client::{Client, Config, Value, sync};
use nucleus_embedded::{Database, MEMORY};

fn client(db: &Database) -> Client {
    Client::over(Box::new(db.connect().unwrap()), Config::default()).unwrap()
}

fn texts(c: &mut Client, sql: &str) -> Vec<String> {
    c.rows(sql, &[])
        .unwrap()
        .iter()
        .map(|r| r.iter().map(Value::to_string).collect::<Vec<_>>().join(" "))
        .collect()
}

#[test]
fn an_embedded_device_syncs_with_a_server_and_keeps_its_writes_across_a_close() {
    let dir = nucleus_platform::temp_dir().join(format!(
        "nucleus-embedded-sync-{}",
        nucleus_platform::process_id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.to_str().unwrap().to_string();
    // The server: here another database in the process.  Its history is
    // how long a device may be away and still get only the changes; with
    // none, every round sends the shapes whole (and none waits).
    let server_db = Database::open(MEMORY, "history=1h").unwrap();
    let mut server = client(&server_db);
    server
        .execute(
            "CREATE TABLE todos (id int PRIMARY KEY, title text, done bool); \
             INSERT INTO todos VALUES (1, 'milk', false), (2, 'eggs', false)",
            &[],
        )
        .unwrap();
    {
        let db = Database::open(&path, "").unwrap();
        let mut device = client(&db);
        device
            .execute("SYNC SHAPE todos AS SELECT * FROM todos", &[])
            .unwrap();
        sync::round(&mut device, &mut server, None).unwrap();
        assert_eq!(
            texts(&mut device, "SELECT * FROM todos ORDER BY id"),
            ["1 milk f", "2 eggs f"]
        );
        // Offline: written, then closed.
        device
            .execute("UPDATE todos SET done = true WHERE id = 1; INSERT INTO todos VALUES (3, 'tea', false)", &[])
            .unwrap();
        assert_eq!(sync::pending(&mut device).unwrap(), 2);
        drop(device);
        db.close().unwrap();
    }
    let db = Database::open(&path, "").unwrap();
    let mut device = client(&db);
    assert_eq!(sync::pending(&mut device).unwrap(), 2);
    server
        .execute("UPDATE todos SET title = 'brown eggs' WHERE id = 2", &[])
        .unwrap();
    assert!(sync::settle(&mut device, &mut server, 5).unwrap());
    let want = ["1 milk t", "2 brown eggs f", "3 tea f"];
    assert_eq!(texts(&mut server, "SELECT * FROM todos ORDER BY id"), want);
    assert_eq!(texts(&mut device, "SELECT * FROM todos ORDER BY id"), want);
    // A round that waits: the server's write ends it early.
    let started = std::time::Instant::now();
    std::thread::scope(|sc| {
        sc.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            client(&server_db)
                .execute("DELETE FROM todos WHERE id = 3", &[])
                .unwrap();
        });
        sync::round(&mut device, &mut server, Some(10_000)).unwrap();
    });
    let took = started.elapsed();
    assert!(
        took >= std::time::Duration::from_millis(100) && took < std::time::Duration::from_secs(5),
        "{took:?}"
    );
    assert_eq!(
        texts(&mut device, "SELECT id FROM todos ORDER BY id"),
        ["1", "2"]
    );
    drop(device);
    db.close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
