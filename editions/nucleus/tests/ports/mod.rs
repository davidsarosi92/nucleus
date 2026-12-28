// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Ports for the servers the tests start.

/// `n` distinct ports free now, outside every system's range of ephemeral
/// ports (Linux 32768–60999, macOS and Windows 49152–65535).  Ports the
/// system hands out (bound to port 0, then released) raced the servers'
/// own outgoing connections, which may take the same port from that range
/// before the server meant to listen on it starts (seen on macOS CI:
/// "cannot listen on …: Address already in use … by pid … (nucleus)").
/// Each port handed out once in the process: a port free now is free for
/// every test running beside this one too, and two of them picking it
/// before either's server binds it collided (gh #55).  Test programs
/// running beside one another take theirs from blocks of their own.
pub fn spare_ports(n: usize) -> Vec<u16> {
    use std::hash::{BuildHasher, Hasher};
    static HANDED: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    let mut handed = HANDED.lock().unwrap_or_else(|e| e.into_inner());
    let first = 20_000 + block() * BLOCK;
    let mut out: Vec<u16> = Vec::new();
    for attempt in 0..10_000u64 {
        if out.len() == n {
            break;
        }
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(attempt);
        h.write_u32(std::process::id());
        let port = first + (h.finish() % u64::from(BLOCK)) as u16;
        if !out.contains(&port) && !handed.contains(&port) && free(port) {
            out.push(port);
        }
    }
    assert_eq!(out.len(), n, "no {n} spare ports from {first} on");
    handed.extend(&out);
    out
}

/// Whether nothing listens on `port`.  On macOS asked by connecting: a
/// socket is not closed-on-exec from its first moment there, so a server
/// another test starts just then may inherit the one bound to ask, and
/// hold the port while it lives (seen: "Address already in use … by pid …
/// (nucleus)", the port of a server not yet started).
fn free(port: u16) -> bool {
    match cfg!(target_os = "macos") {
        true => std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
        false => std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(),
    }
}

/// The ports of a block, and how many blocks there are.
const BLOCK: u16 = 500;
const BLOCKS: u16 = 24;

/// This process's block: the first whose own port (19000 on) it could
/// bind, which it keeps to its end.
fn block() -> u16 {
    static MINE: std::sync::OnceLock<(u16, Option<std::net::TcpListener>)> =
        std::sync::OnceLock::new();
    MINE.get_or_init(|| {
        (0..BLOCKS)
            .find_map(|b| {
                let held = std::net::TcpListener::bind(("127.0.0.1", 19_000 + b)).ok()?;
                Some((b, Some(held)))
            })
            // (All taken: one by chance.)
            .unwrap_or(((std::process::id() % u32::from(BLOCKS)) as u16, None))
    })
    .0
}
