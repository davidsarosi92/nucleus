// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A database's close hooks (`nucleus_kv::on_close`, PLAN.md bug hunt 5):
//! called with each of its instances — its main one's and its branches' —
//! once its last handle is dropped, not before.

use std::path::Path;
use std::sync::{Arc, Mutex};

use nucleus_kv::{Database, Kv, Options};
use nucleus_platform::sim::SimPlatform;

static CLOSED: Mutex<Vec<u64>> = Mutex::new(Vec::new());

fn record(instance: u64) {
    CLOSED.lock().unwrap().push(instance);
}

fn closed(instance: u64) -> bool {
    CLOSED.lock().unwrap().contains(&instance)
}

#[test]
fn a_database_closes_with_its_last_handle() {
    nucleus_kv::on_close(record);
    // Registered once however often.
    nucleus_kv::on_close(record);
    let kv = Database::open_on(
        Arc::new(SimPlatform::new(1)),
        Path::new("/db"),
        Options::default(),
    )
    .unwrap();
    let main = kv.instance();
    let clone = kv.clone();
    let branch = kv.create_branch("b").unwrap();
    let b = branch.instance();
    assert_ne!(main, b);
    drop(kv);
    drop(clone);
    assert!(!closed(main), "the branch's handle holds the database");
    drop(branch);
    assert!(closed(main) && closed(b));
    let calls = CLOSED
        .lock()
        .unwrap()
        .iter()
        .filter(|&&i| i == main)
        .count();
    assert_eq!(calls, 1);
}
