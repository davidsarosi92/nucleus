// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A server run by the system's service manager (PLAN.md §M14.35): its
//! configuration file (`nucleus server --config <file>`), what the manager
//! is told — ready, stopping, stopped (systemd's `sd_notify`, Windows's
//! Service Control Manager) — and the exit code of a configuration error
//! (78, `EX_CONFIG`: a port taken, a directory held), which a manager does
//! not restart.

use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::{Arc, OnceLock};

/// The exit code of a configuration error (BSD's `sysexits.h`):
/// `RestartPreventExitStatus=78` in the systemd unit.
pub const EX_CONFIG: u8 = 78;

static CONFIG_ERROR: AtomicBool = AtomicBool::new(false);

/// The error being returned is the configuration's: the server exits 78.
pub fn config_error() {
    CONFIG_ERROR.store(true, Ordering::Relaxed);
}

/// Whether [`config_error`] was said.
pub fn is_config_error() -> bool {
    CONFIG_ERROR.load(Ordering::Relaxed)
}

#[cfg(windows)]
static SCM: OnceLock<nucleus_service::Status> = OnceLock::new();

/// The server serves: systemd's `READY=1`, the SCM's running.
pub fn ready(status: &str) {
    notify(&format!("READY=1\nSTATUS={status}"));
    #[cfg(windows)]
    if let Some(s) = SCM.get() {
        s.running();
    }
}

/// The server stops (its checkpoint next).
pub fn stopping() {
    notify("STOPPING=1");
    #[cfg(windows)]
    if let Some(s) = SCM.get() {
        s.stopping();
    }
}

/// Ends the process with `code`, the SCM told first (a service that ends
/// without saying so is taken for crashed, and restarted).
pub fn exit(code: i32) -> ! {
    #[cfg(windows)]
    if let Some(s) = SCM.get() {
        s.stopped(u32::try_from(code).unwrap_or(1));
    }
    std::process::exit(code)
}

type Stopper = Box<dyn FnOnce() + Send>;

/// The server's stop, once it serves: what the SCM's stop calls.
static STOPPER: Mutex<Option<Stopper>> = Mutex::new(None);

/// What [`request_stop`] calls (once).
pub fn on_stop(f: impl FnOnce() + Send + 'static) {
    *STOPPER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
}

/// The server asked to stop (by the SCM), on a thread of its own.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn request_stop() {
    let f = STOPPER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(f) = f {
        std::thread::spawn(f);
    }
}

/// systemd's notification (`sd_notify(3)`): a datagram to the socket
/// `NOTIFY_SOCKET` names — a path, or with `@` one in Linux's abstract
/// namespace.  Without it (not under systemd, or not `Type=notify`),
/// nothing.
fn notify(message: &str) {
    #[cfg(target_os = "linux")]
    {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};
        let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
            return;
        };
        let path = path.to_string_lossy().into_owned();
        let addr = match path.strip_prefix('@') {
            Some(name) => SocketAddr::from_abstract_name(name.as_bytes()),
            None => SocketAddr::from_pathname(&path),
        };
        if let (Ok(addr), Ok(s)) = (addr, UnixDatagram::unbound()) {
            let _ = s.send_to_addr(message.as_bytes(), &addr);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = message;
}

/// `nucleus server`'s command, its configuration file read in, run —
/// under the Service Control Manager on Windows with `--service`.
pub fn serve(args: &[String]) -> ExitCode {
    let args = match server_args(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("nucleus: {e}");
            return ExitCode::from(EX_CONFIG);
        }
    };
    let service = args.iter().any(|a| a == "--service");
    #[cfg(windows)]
    if service {
        let stop: Arc<dyn Fn() + Send + Sync> = Arc::new(request_stop);
        let body = Box::new(move |status| {
            let _ = SCM.set(status);
            match crate::server::run(&args) {
                Ok(()) => 0,
                Err(e) => {
                    nucleus_platform::log!("nucleus: {e}");
                    if CONFIG_ERROR.load(Ordering::Relaxed) {
                        u32::from(EX_CONFIG)
                    } else {
                        1
                    }
                }
            }
        });
        return match nucleus_service::run("nucleus", stop, body) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("nucleus: {e}");
                ExitCode::from(EX_CONFIG)
            }
        };
    }
    match crate::server::run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            nucleus_platform::log!("nucleus: {e}");
            if !CONFIG_ERROR.load(Ordering::Relaxed) {
                ExitCode::FAILURE
            } else if service && cfg!(target_os = "macos") {
                // launchd restarts whatever did not exit 0 (it has no
                // "not this code"): the error is logged, and not looped on.
                nucleus_platform::log!(
                    "nucleus: not restarted until this is fixed (exit 0 for launchd)"
                );
                ExitCode::SUCCESS
            } else {
                ExitCode::from(EX_CONFIG)
            }
        }
    }
}

/// A listener on `addr`; a port taken (or not ours to take) is a
/// configuration error, named with whoever holds it where that can be
/// found.
pub fn bind(addr: &str, what: &str) -> Result<TcpListener, String> {
    TcpListener::bind(addr).map_err(|e| {
        use std::io::ErrorKind;
        let taken = e.kind() == ErrorKind::AddrInUse;
        if taken
            || matches!(
                e.kind(),
                ErrorKind::PermissionDenied | ErrorKind::AddrNotAvailable
            )
        {
            config_error();
        }
        let port = addr.rsplit(':').next().and_then(|p| p.parse::<u16>().ok());
        let by = match port.filter(|_| taken).and_then(port_owner) {
            Some(o) => format!(" (by {o})"),
            None => String::new(),
        };
        format!("cannot listen on {addr}{what}: {e}{by}")
    })
}

/// The command line with `--config <file>`'s settings read in: the
/// directory (given, or the file's `data`), the file's flags, then the
/// command line's (later flags win).
pub fn server_args(args: &[String]) -> Result<Vec<String>, String> {
    let Some(at) = args.iter().position(|a| a == "--config") else {
        return Ok(args.to_vec());
    };
    let file = args.get(at + 1).ok_or("--config needs a file")?.clone();
    let text = std::fs::read_to_string(&file).map_err(|e| format!("--config {file}: {e}"))?;
    let settings = parse_config(&text).map_err(|e| format!("--config {file}: {e}"))?;
    let mut rest: Vec<String> = args
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != at && *i != at + 1)
        .map(|(_, a)| a.clone())
        .collect();
    let given = rest.first().filter(|a| !a.starts_with("--")).cloned();
    if given.is_some() {
        rest.remove(0);
    }
    let mut dir = given;
    let mut out = Vec::new();
    for (key, value) in settings {
        match (key.as_str(), value) {
            ("data", Some(v)) => {
                if dir.is_none() {
                    dir = Some(v);
                }
            }
            ("data", None) => return Err(format!("--config {file}: data needs a directory")),
            (_, Some(v)) if v == "false" => {}
            (_, Some(v)) if v == "true" => out.push(format!("--{key}")),
            (_, Some(v)) => {
                out.push(format!("--{key}"));
                out.push(v);
            }
            (_, None) => out.push(format!("--{key}")),
        }
    }
    let dir = dir.ok_or_else(|| format!("no database directory: give one, or data = in {file}"))?;
    Ok(std::iter::once(dir).chain(out).chain(rest).collect())
}

/// A configuration file's settings, in order: `key = value` lines (a
/// server flag's name without `--`; a value may be in double quotes),
/// `key` alone for a flag, `#` lines and blank ones skipped.
pub fn parse_config(text: &str) -> Result<Vec<(String, Option<String>)>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((k, v)) => {
                let v = v.trim();
                let v = v
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .unwrap_or(v);
                (k.trim(), Some(v.to_string()))
            }
            None => (line, None),
        };
        let ok = key.starts_with(|c: char| c.is_ascii_lowercase())
            && key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !ok || key == "config" {
            return Err(format!("line {}: not a setting: {key}", n + 1));
        }
        out.push((key.to_string(), value));
    }
    Ok(out)
}

/// Who listens on TCP `port` on this machine, where the system says:
/// `pid 1234 (name)`.  Best effort: another user's process may not be
/// seen without the rights.
pub fn port_owner(port: u16) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        linux_port_owner(port)
    }
    #[cfg(target_os = "macos")]
    {
        let out = run_bounded(
            "lsof",
            &["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpc"],
        )?;
        let pid = out.lines().find_map(|l| l.strip_prefix('p'))?;
        let name = out.lines().find_map(|l| l.strip_prefix('c')).unwrap_or("?");
        Some(format!("pid {pid} ({name})"))
    }
    #[cfg(windows)]
    {
        let out = run_bounded("netstat", &["-ano"])?;
        let pid = out.lines().find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() == 5
                && f[0] == "TCP"
                && f[3] == "LISTENING"
                && f[1].rsplit(':').next() == Some(&port.to_string()))
            .then(|| f[4].to_string())
        })?;
        let list = run_bounded(
            "tasklist",
            &["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"],
        )
        .unwrap_or_default();
        let name = list
            .split(',')
            .next()
            .map(|n| n.trim().trim_matches('"').to_string())
            .filter(|n| !n.is_empty() && !n.starts_with("INFO"))
            .unwrap_or_else(|| "?".into());
        Some(format!("pid {pid} ({name})"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = port;
        None
    }
}

/// `/proc/net/tcp{,6}`'s listening socket on `port`, and the process with
/// it among its open files.
#[cfg(target_os = "linux")]
fn linux_port_owner(port: u16) -> Option<String> {
    let hex = format!(":{port:04X}");
    let inode = ["/proc/net/tcp", "/proc/net/tcp6"].iter().find_map(|f| {
        let text = std::fs::read_to_string(f).ok()?;
        text.lines().skip(1).find_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            // local address, state 0A (listening), inode.
            (f.len() > 9 && f[1].ends_with(&hex) && f[3] == "0A").then(|| f[9].to_string())
        })
    })?;
    let socket = format!("socket:[{inode}]");
    for p in std::fs::read_dir("/proc").ok()?.flatten() {
        let pid = p.file_name().to_string_lossy().into_owned();
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(p.path().join("fd")) else {
            continue;
        };
        if fds
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|l| l.as_os_str() == socket.as_str()))
        {
            let name = std::fs::read_to_string(p.path().join("comm")).unwrap_or_default();
            return Some(format!("pid {pid} ({})", name.trim()));
        }
    }
    Some("a process this user cannot see".into())
}

/// A system tool's output, given 5 s at most.
#[cfg(any(target_os = "macos", windows))]
pub fn run_bounded(program: &str, args: &[&str]) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let started = Instant::now();
    loop {
        if child.try_wait().ok()?.is_some() {
            break;
        }
        if started.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    reader.join().ok()
}

/// The first port after `from` free on `ip` — not another front end's
/// default (20036–20040), so a front end turned on later finds its own.
pub fn next_free_port(ip: std::net::IpAddr, from: u16) -> Option<u16> {
    (from.saturating_add(1)..from.saturating_add(200))
        .filter(|p| !(20036..=20040).contains(p))
        .find(|&p| TcpListener::bind((ip, p)).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_file_becomes_flags() {
        let text = "# the service's\n\
                    data = /var/lib/nucleus/data\n\
                    listen = 127.0.0.1:20036\n\
                    log-file = \"C:\\ProgramData\\nucleus\\a b.log\"\n\
                    pg-compat\n\
                    insecure = false\n\
                    log-queries = true\n";
        let dir = std::env::temp_dir().join(format!("nucleus-conf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("n.conf");
        std::fs::write(&file, text).unwrap();
        let f = file.to_string_lossy().into_owned();
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            server_args(&args(&["--config", &f, "--listen", "127.0.0.1:1"])).unwrap(),
            args(&[
                "/var/lib/nucleus/data",
                "--listen",
                "127.0.0.1:20036",
                "--log-file",
                "C:\\ProgramData\\nucleus\\a b.log",
                "--pg-compat",
                "--log-queries",
                "--listen",
                "127.0.0.1:1",
            ])
        );
        // A directory given wins over the file's.
        assert_eq!(
            server_args(&args(&["/elsewhere", "--config", &f])).unwrap()[0],
            "/elsewhere"
        );
        // Without --config: as given.
        assert_eq!(
            server_args(&args(&["d", "--x"])).unwrap(),
            args(&["d", "--x"])
        );
        std::fs::write(&file, "listen = 1\n").unwrap();
        assert!(
            server_args(&args(&["--config", &f]))
                .unwrap_err()
                .contains("no database directory")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_is_not_a_setting_is_refused() {
        assert!(parse_config("Listen = x").is_err());
        assert!(parse_config("config = other.conf").is_err());
        assert!(parse_config("--listen = x").is_err());
        assert_eq!(
            parse_config("  # c\n\n a = \"b\" \n").unwrap(),
            vec![("a".to_string(), Some("b".to_string()))]
        );
    }

    #[test]
    #[cfg_attr(target_os = "wasi", ignore = "no listening sockets")]
    fn a_port_taken_is_a_configuration_error_naming_its_holder() {
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let e = bind(&format!("127.0.0.1:{port}"), "").unwrap_err();
        assert!(CONFIG_ERROR.load(Ordering::Relaxed), "{e}");
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        assert!(
            e.contains(&format!("pid {}", std::process::id())),
            "the holder named: {e}"
        );
        let next = next_free_port("127.0.0.1".parse().unwrap(), port).unwrap();
        assert!(next > port && !(20036..=20040).contains(&next));
    }
}
