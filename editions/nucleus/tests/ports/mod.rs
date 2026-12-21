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
/// before either's server binds it collided (gh #55).
pub fn spare_ports(n: usize) -> Vec<u16> {
    use std::hash::{BuildHasher, Hasher};
    static HANDED: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    let mut handed = HANDED.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<u16> = Vec::new();
    for attempt in 0..10_000u64 {
        if out.len() == n {
            break;
        }
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(attempt);
        h.write_u32(std::process::id());
        let port = 20_000 + (h.finish() % 12_000) as u16;
        if !out.contains(&port)
            && !handed.contains(&port)
            && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
        {
            out.push(port);
        }
    }
    assert_eq!(out.len(), n, "no {n} spare ports in 20000–31999");
    handed.extend(&out);
    out
}
