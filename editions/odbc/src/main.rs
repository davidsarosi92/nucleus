// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus-odbc`: the bridge from nucleus to whatever has an ODBC driver
//! (nucleus PLAN.md §M30 A15).
//!
//! A program of its own, beside the server or on another machine, because
//! a vendor's driver is code nobody here has seen: it is loaded by a
//! process that has one connection and nothing else, never by the
//! database.  It opens the sources its configuration names, for who logs
//! in to them; it keeps no password and opens nothing else.

mod config;
mod odbc;
mod worker;

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use nucleus_odbc_fdw::wire::{self, Ask, Tell};
use nucleus_server::Tls as _;

use config::Config;

const USAGE: &str = "nucleus-odbc — nucleus's bridge to ODBC drivers

usage: nucleus-odbc CONFIGURATION    listens, and opens the sources named there
       nucleus-odbc --check CONFIGURATION    reads it, and says what is wrong
       nucleus-odbc --version

    listen = 127.0.0.1:20050
    # tls-cert = bridge.pem, tls-key = bridge.key   (needed beyond this machine)
    [erp]
    connection = DRIVER={Oracle 23 ODBC driver};DBQ=//db.internal:1521/ERP

  In nucleus: CREATE SERVER erp FOREIGN DATA WRAPPER odbc OPTIONS (host '127.0.0.1', dbname 'erp')";

/// How long someone who has not logged in may take over anything.
const STRANGER: Duration = Duration::from_secs(10);

/// How often it is looked whether who asked still waits.
const LOOK: Duration = Duration::from_millis(500);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let r = match args[..] {
        ["--worker"] => worker::run().map_err(|e| e.to_string()),
        ["--version"] => {
            println!("nucleus-odbc {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["--check", path] => read(path).map(|c| {
            for s in c.sources.keys() {
                println!("source {s}");
            }
        }),
        [path] if !path.starts_with('-') => read(path).and_then(serve),
        _ => Err(USAGE.to_string()),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nucleus-odbc: {e}");
            ExitCode::FAILURE
        }
    }
}

fn read(path: &str) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    Config::read(&text).map_err(|e| format!("{path}: {e}"))
}

fn serve(c: Config) -> Result<(), String> {
    let tls = match &c.tls {
        Some((cert, key)) => Some(
            nucleus_tls::ServerTls::from_pem_files(cert, key)
                .map_err(|e| format!("tls-cert, tls-key: {e}"))?,
        ),
        None => None,
    };
    let l = TcpListener::bind(c.listen).map_err(|e| format!("listen = {}: {e}", c.listen))?;
    // (Port 0: the one it was given.)
    let at = l.local_addr().map_err(|e| e.to_string())?;
    println!("listening on {at}, {} source(s)", c.sources.len());
    let _ = io::stdout().flush();
    let (c, tls, n) = (Arc::new(c), Arc::new(tls), Arc::new(AtomicUsize::new(0)));
    loop {
        let tcp = match l.accept() {
            Ok((tcp, _)) => tcp,
            Err(_) => {
                // (No more files to open, say: not a loop at full speed.)
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if n.fetch_add(1, Relaxed) >= c.connections {
            n.fetch_sub(1, Relaxed);
            continue;
        }
        let (c, tls, there) = (Arc::clone(&c), Arc::clone(&tls), Arc::clone(&n));
        let started = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(move || {
                // (Who hangs up, or sends what is no message, is no fault.)
                let _ = connection(&c, tls.as_ref().as_ref(), tcp);
                there.fetch_sub(1, Relaxed);
            });
        if started.is_err() {
            n.fetch_sub(1, Relaxed);
        }
    }
}

trait Both: Read + Write {}
impl<T: Read + Write> Both for T {}

/// A child that does not outlive its connection.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn connection(c: &Config, tls: Option<&nucleus_tls::ServerTls>, tcp: TcpStream) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(STRANGER))?;
    tcp.set_write_timeout(Some(Duration::from_secs(60)))?;
    let waits = tcp.try_clone()?;
    let here = tcp.local_addr()?.ip().is_loopback();
    // A TLS handshake begins with 22; a message with its length.
    let mut b = [0];
    if tcp.peek(&mut b)? == 0 {
        return Ok(());
    }
    let mut s: Box<dyn Both> = match (b[0] == 22, tls) {
        (true, Some(tls)) => Box::new(tls.accept(tcp)?.stream),
        (false, _) if here => Box::new(tcp),
        _ => return Ok(()),
    };
    let refuse = |s: &mut dyn Both, state: &str, message: String| {
        let t = Tell::Failed {
            state: state.into(),
            number: 0,
            message,
            gone: true,
        };
        wire::send(s, &t.encode())
    };
    let b = wire::receive(&mut *s, wire::LONGEST_LOGIN)?;
    let Ask::Login {
        version,
        source,
        user,
        password,
        wait,
    } = Ask::decode(&b)?
    else {
        return Ok(());
    };
    if version != wire::VERSION {
        let m = format!("the bridge speaks version {}, not {version}", wire::VERSION);
        return refuse(&mut *s, "08P01", m);
    }
    let Some(string) = c.sources.get(&source) else {
        // (Which there are is not told to who only asks.)
        return refuse(
            &mut *s,
            "3D000",
            format!("the bridge has no source \"{source}\""),
        );
    };
    let string = match config::login(string, &user, &password) {
        Ok(string) => string,
        Err(why) => return refuse(&mut *s, "28000", why.into()),
    };
    let wait = Duration::from_millis(u64::from(wait)).clamp(STRANGER, Duration::from_secs(3600));

    let mut p = Process(
        Command::new(std::env::current_exe()?)
            .arg("--worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?,
    );
    let (Some(mut to), Some(mut from)) = (p.0.stdin.take(), p.0.stdout.take()) else {
        return Ok(());
    };
    // Its answers, by a thread: one that does not come is not waited for
    // longer than the server would.
    let (send, answers) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .stack_size(128 << 10)
        .spawn(move || {
            while let Ok(b) = wire::receive(&mut from, wire::LONGEST) {
                if send.send(b).is_err() {
                    return;
                }
            }
        })?;
    wire::send(
        &mut to,
        &worker::first(c.manager.as_deref(), &string, wait.as_secs().min(60) as u32),
    )?;
    waits.set_read_timeout(None)?;
    loop {
        let asked = Instant::now();
        let answer = loop {
            match answers.recv_timeout(LOOK) {
                Err(mpsc::RecvTimeoutError::Timeout) if asked.elapsed() < wait => {
                    if hung_up(&waits)? {
                        return Ok(());
                    }
                }
                other => break other,
            }
        };
        let b = match answer {
            Ok(b) => b,
            Err(e) => {
                let (state, m) = match e {
                    mpsc::RecvTimeoutError::Timeout => ("HYT00", "no answer in time"),
                    mpsc::RecvTimeoutError::Disconnected => (
                        "08S01",
                        "the driver ended its process (its log may say why)",
                    ),
                };
                return refuse(&mut *s, state, m.into());
            }
        };
        framed(&mut *s, &b)?;
        let gone = matches!(b.first(), Some(4)) && b.last() == Some(&1);
        if gone {
            return Ok(());
        }
        framed(&mut to, &wire::receive(&mut *s, wire::LONGEST)?)?;
    }
}

/// Whether who asked is gone.  (While an answer is worked out, nothing is
/// said: whatever comes is the link's end.)
fn hung_up(s: &TcpStream) -> io::Result<bool> {
    s.set_nonblocking(true)?;
    let there = matches!(s.peek(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock);
    s.set_nonblocking(false)?;
    Ok(!there)
}

/// Passes on a message received.
fn framed(w: &mut (impl Write + ?Sized), b: &[u8]) -> io::Result<()> {
    w.write_all(&(b.len() as u32).to_le_bytes())?;
    wire::send(w, b)
}
