// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `nucleus service install | uninstall | check | status`: nucleus as the
//! machine's service (PLAN.md §M14.35) — systemd on Linux, launchd on
//! macOS, the Service Control Manager on Windows — started by default, at
//! install and at boot.  The packages' scripts call it; so can an
//! administrator.
//!
//! Install claims the database with the password given or a random one,
//! written to a file only administrators read; handles what is there
//! already — a port taken (the default one: the next free one; one given:
//! an error naming it), nucleus installed before (an upgrade in place, its
//! settings and data kept), a service of the same name that is not
//! nucleus's, the directory held by another server — and makes instances
//! (`--instance <name>`: the service `nucleus-<name>`).

use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nucleus_service::Start;

const USAGE: &str = "\
usage:
  nucleus service install [--instance <name>] [--listen <addr:port>]
                          [--address <addr>] [--port <port>] [--dir <dir>]
                          [--start auto|manual|disabled] [--no-start]
                          [--user <name>] [--password-file <file>]
                          [--password <text>] [--superuser-from <where>]
                                    nucleus as this machine's service (systemd,
                                    launchd, Windows's Service Control Manager),
                                    run as its own account, started now and at
                                    boot (--start auto, the default); the
                                    database claimed by --user (default admin)
                                    with --password (installers: it shows in
                                    the process list), NUCLEUS_PASSWORD, the
                                    file's first line, or a random password
                                    written where only administrators read
                                    it, who logs in from this machine only
                                    unless --superuser-from says any or
                                    networks (local, 10.0.5.0/24);
                                    --address and --port change one half
                                    of the address; the default port taken:
                                    the next free one; installed
                                    already: an upgrade in place, its settings
                                    and data kept (the options given change
                                    them)
  nucleus service uninstall [--instance <name>] [--remove-data]
                                    stopped and removed; its settings and data
                                    kept unless --remove-data
  nucleus service check [the options of install]
                                    what install would find in its way, changing
                                    nothing (exit 78 if something blocks it)
  nucleus service status [--instance <name>]
                                    installed or not, running or not, where its
                                    settings, data and logs are (exit 0 running,
                                    3 not running, 4 not installed)
";

/// The default address: the nucleus protocol on loopback.
const DEFAULT_LISTEN: &str = "127.0.0.1:20035";

/// How long a start or a stop is waited for: a recovery may replay a log.
const WAIT: Duration = Duration::from_secs(180);

/// What the files written mark themselves with: a service with them is
/// nucleus's (an upgrade), one without is someone else's (left alone).
const MARK: &str = "written by nucleus service install";

pub fn run(args: &[String]) -> Result<(), String> {
    let Some(command) = args.first().map(String::as_str) else {
        print!("{USAGE}");
        return Err("service: a command is needed".into());
    };
    if matches!(command, "--help" | "-h" | "help") {
        print!("{USAGE}");
        return Ok(());
    }
    let opts = Options::parse(&args[1..])?;
    let l = Layout::new(opts.instance.as_deref(), opts.dir.clone())?;
    match command {
        "install" => install(&opts, &l),
        "uninstall" => uninstall(&opts, &l),
        "check" => {
            let plan = plan(&opts, &l)?;
            for n in &plan.notes {
                println!("note: {n}");
            }
            for b in &plan.blocks {
                println!("blocked: {b}");
            }
            if plan.blocks.is_empty() {
                println!(
                    "nothing in the way: {} the service {} on {}",
                    if plan.upgrade {
                        "an upgrade of"
                    } else {
                        "a new install of"
                    },
                    l.service,
                    plan.listen
                );
                Ok(())
            } else {
                crate::supervise::config_error();
                Err(format!("{} thing(s) in the way", plan.blocks.len()))
            }
        }
        "status" => status(&l),
        other => Err(format!(
            "service: no command {other} (install, uninstall, check, status)"
        )),
    }
}

/// The command line's options.
#[derive(Default)]
struct Options {
    instance: Option<String>,
    listen: Option<String>,
    address: Option<IpAddr>,
    port: Option<u16>,
    dir: Option<PathBuf>,
    start: Option<Start>,
    no_start: bool,
    user: Option<String>,
    password_file: Option<String>,
    password: Option<String>,
    superuser_from: Option<String>,
    remove_data: bool,
}

impl Options {
    fn parse(args: &[String]) -> Result<Options, String> {
        let mut o = Options::default();
        let mut rest = args.iter();
        while let Some(a) = rest.next() {
            let mut value = || rest.next().cloned().ok_or(format!("{a} needs a value"));
            match a.as_str() {
                "--instance" => {
                    let name = value()?;
                    let ok = !name.is_empty()
                        && name.len() <= 32
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
                    if !ok {
                        return Err(format!(
                            "--instance {name}: up to 32 lowercase letters, digits and -"
                        ));
                    }
                    o.instance = Some(name);
                }
                "--listen" => {
                    let l = value()?;
                    l.parse::<SocketAddr>().map_err(|_| {
                        format!("--listen {l}: an address and a port (127.0.0.1:20035)")
                    })?;
                    o.listen = Some(l);
                }
                "--address" => {
                    let a = value()?;
                    o.address = Some(
                        a.parse()
                            .map_err(|_| format!("--address {a}: an IP address (0.0.0.0)"))?,
                    );
                }
                "--port" => {
                    let p = value()?;
                    o.port = Some(
                        p.parse()
                            .ok()
                            .filter(|&n: &u16| n > 0)
                            .ok_or(format!("--port {p}: a port, 1 to 65535"))?,
                    );
                }
                "--dir" => {
                    // A trailing backslash before the closing quote (an
                    // installer's `"C:\data\"`) escapes the quote: the
                    // quote, never in a Windows path, dropped.
                    let d = value()?;
                    let d = if cfg!(windows) {
                        d.trim_end_matches('"')
                    } else {
                        &d
                    };
                    o.dir = Some(PathBuf::from(d));
                }
                "--start" => {
                    let s = value()?;
                    o.start = Some(
                        Start::parse(&s).ok_or(format!("--start {s}: auto, manual or disabled"))?,
                    );
                }
                "--no-start" => o.no_start = true,
                "--user" => o.user = Some(value()?),
                "--password-file" => o.password_file = Some(value()?),
                "--password" => o.password = Some(value()?),
                "--superuser-from" => o.superuser_from = Some(value()?),
                "--remove-data" => o.remove_data = true,
                other => return Err(format!("service: unknown option {other}")),
            }
        }
        Ok(o)
    }
}

/// Where a service's things are.
struct Layout {
    /// `nucleus`, or `nucleus-<instance>`.
    service: String,
    /// The account's directory: the database in `data`, its key files
    /// beside it.
    home: PathBuf,
    data: PathBuf,
    config: PathBuf,
    password: PathBuf,
    /// A log file, where the system keeps none (journald does on Linux).
    log: Option<PathBuf>,
    account: String,
}

impl Layout {
    fn new(instance: Option<&str>, dir: Option<PathBuf>) -> Result<Layout, String> {
        let service = match instance {
            Some(i) => format!("nucleus-{i}"),
            None => "nucleus".to_string(),
        };
        let (base_home, conf_dir, account, file_log) = if cfg!(windows) {
            let pd = std::env::var_os("ProgramData")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
                .join("nucleus");
            (pd.clone(), pd, format!("NT SERVICE\\{service}"), true)
        } else if cfg!(target_os = "macos") {
            (
                PathBuf::from("/usr/local/var"),
                PathBuf::from("/etc/nucleus"),
                "_nucleus".to_string(),
                true,
            )
        } else {
            (
                PathBuf::from("/var/lib"),
                PathBuf::from("/etc/nucleus"),
                "nucleus".to_string(),
                false,
            )
        };
        let home = match dir {
            Some(d) if d.is_absolute() => d,
            Some(d) => return Err(format!("--dir {}: an absolute path", d.display())),
            None => base_home.join(&service),
        };
        Ok(Layout {
            data: home.join("data"),
            log: file_log.then(|| home.join("nucleus.log")),
            config: conf_dir.join(format!("{service}.conf")),
            password: conf_dir.join(format!("{service}.initial-password")),
            home,
            service,
            account,
        })
    }
}

/// What install would do and what is in its way.
struct Plan {
    upgrade: bool,
    running: bool,
    listen: String,
    /// The settings file's, before this install.
    old_listen: Option<String>,
    notes: Vec<String>,
    blocks: Vec<String>,
}

fn plan(o: &Options, l: &Layout) -> Result<Plan, String> {
    let mut notes = Vec::new();
    let mut blocks = Vec::new();
    let reg = sys::registered(l)?;
    let (upgrade, running) = match &reg {
        Some(r) if !r.ours => {
            blocks.push(format!(
                "a service named {} is installed and is not nucleus's: give another \
                 --instance name",
                l.service
            ));
            (false, false)
        }
        Some(r) => (true, r.running),
        None => (false, false),
    };
    let settings = std::fs::read_to_string(&l.config).ok();
    let old_listen = settings.as_deref().and_then(|t| setting(t, "listen"));
    if settings.is_some() && !upgrade && reg.is_none() {
        notes.push(format!(
            "{} is there from before: kept, the options given change it",
            l.config.display()
        ));
    }
    let mut listen = o
        .listen
        .clone()
        .or(old_listen.clone())
        .unwrap_or_else(|| DEFAULT_LISTEN.to_string());
    // --address, --port: one half of it changed.
    if o.listen.is_none() && (o.address.is_some() || o.port.is_some()) {
        let base: SocketAddr = listen
            .parse()
            .unwrap_or_else(|_| DEFAULT_LISTEN.parse().expect("an address"));
        listen = SocketAddr::new(
            o.address.unwrap_or(base.ip()),
            o.port.unwrap_or(base.port()),
        )
        .to_string();
    }
    // The port chosen by no one (the default): the next free one if taken.
    let chosen = o.listen.is_some() || o.port.is_some() || old_listen.is_some();
    // The running service holds its own port: not a conflict — nor when
    // only its address changes (`--address 0.0.0.0`: the port it holds is
    // its own, freed as it restarts; found on AlmaLinux 9, gh #52).
    let port_of = |a: &str| a.parse::<SocketAddr>().ok().map(|a| a.port());
    let ours = running
        && old_listen.as_deref().is_some_and(|o| {
            o == listen || (port_of(o).is_some() && port_of(o) == port_of(&listen))
        });
    if !ours {
        let addr: SocketAddr = listen.parse().map_err(|_| {
            format!(
                "listen = {listen} in {}: not an address",
                l.config.display()
            )
        })?;
        if TcpListener::bind(addr).is_err() {
            let by = crate::supervise::port_owner(addr.port())
                .map_or(String::new(), |o| format!(" (by {o})"));
            let next = crate::supervise::next_free_port(addr.ip(), addr.port());
            match next {
                Some(p) if !chosen => {
                    let a = SocketAddr::new(addr.ip(), p).to_string();
                    notes.push(format!(
                        "port {} is taken{by}: the service listens on {a} (--listen to choose)",
                        addr.port()
                    ));
                    listen = a;
                }
                Some(p) => blocks.push(format!(
                    "{addr} is taken{by}: the next free port is {p} (--listen {})",
                    SocketAddr::new(addr.ip(), p)
                )),
                None => blocks.push(format!("{addr} is taken{by}, and no port near it is free")),
            }
        }
    }
    // The directory another server holds (its lock).
    let lock = l.data.join("LOCK");
    let held = !running
        && std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
            .is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
    if held {
        blocks.push(format!(
            "{} is held by a running server: stop it, or give another --dir",
            l.data.display()
        ));
    }
    if l.data.join("LOCK").exists() && !upgrade {
        notes.push(format!(
            "{} has a database: it is served as it is (its users kept)",
            l.data.display()
        ));
    }
    Ok(Plan {
        upgrade,
        running,
        listen,
        old_listen,
        notes,
        blocks,
    })
}

fn install(o: &Options, l: &Layout) -> Result<(), String> {
    sys::can_install(l)?;
    let plan = plan(o, l)?;
    for n in &plan.notes {
        println!("note: {n}");
    }
    if !plan.blocks.is_empty() {
        for b in &plan.blocks {
            eprintln!("blocked: {b}");
        }
        crate::supervise::config_error();
        return Err("service: nothing changed".into());
    }
    let start = o.start.unwrap_or(Start::Auto);
    if plan.running {
        println!("{}: stopping it for the upgrade", l.service);
        sys::stop(l)?;
    }
    let bin = sys::program(l)?;
    // The service's account (on Windows a virtual one, made with it).
    #[allow(clippy::let_unit_value)]
    let owner = sys::account(l)?;
    std::fs::create_dir_all(&l.home).map_err(|e| format!("{}: {e}", l.home.display()))?;
    if let Some(parent) = l.config.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    write_settings(l, &plan.listen, plan.old_listen.as_deref(), o.dir.is_some())?;
    // The first administrator, unless the database has one.
    let password = match (&o.password_file, std::env::var("NUCLEUS_PASSWORD")) {
        _ if o.password.as_deref().is_some_and(|p| !p.is_empty()) => o.password.clone(),
        (Some(f), _) => Some(
            std::fs::read_to_string(f)
                .map_err(|e| format!("--password-file {f}: {e}"))?
                .lines()
                .next()
                .unwrap_or("")
                .to_string(),
        )
        .filter(|p| !p.is_empty()),
        (None, Ok(p)) if !p.is_empty() => Some(p),
        _ => None,
    };
    let user = o.user.clone().unwrap_or_else(|| "admin".to_string());
    let data = l.data.to_string_lossy().into_owned();
    let from = o.superuser_from.as_deref().unwrap_or(crate::init::LOCAL);
    let claimed = crate::init::claim(&data, &user, password, from)?;
    sys::register(l, &bin, start)?;
    if let Some((pw, true)) = &claimed {
        let text = format!(
            "# The first administrator of the nucleus service {s}, made when it was\n\
             # installed; only administrators can read this file.  Change the\n\
             # password, then delete this file:\n\
             #   nucleus sql -h {listen} -U {user} -c \"ALTER ROLE {user} PASSWORD '…'\"\n\
             user = {user}\n\
             password = {pw}\n",
            s = l.service,
            listen = plan.listen,
        );
        std::fs::write(&l.password, text).map_err(|e| format!("{}: {e}", l.password.display()))?;
    }
    sys::secure(l, owner)?;
    let started = start == Start::Auto && !o.no_start && sys::manager_running();
    if started {
        sys::start(l)?;
        wait_listening(&plan.listen, l)?;
    }
    println!(
        "{} the service {}: {}",
        if plan.upgrade {
            "upgraded"
        } else {
            "installed"
        },
        l.service,
        match (start, started) {
            (Start::Auto, true) => "running, started at boot",
            (Start::Auto, false) => "started at boot (not started now)",
            (Start::Manual, _) => "started when asked (not at boot)",
            (Start::Disabled, _) => "disabled",
        }
    );
    println!("  listening on {}", plan.listen);
    println!("  database     {}", l.data.display());
    match &claimed {
        Some((_, true)) => println!(
            "  first login  {user}, its password in {} (administrators only)",
            l.password.display()
        ),
        Some((_, false)) => println!("  first login  {user}, with the password given"),
        None => println!("  logins       the database's own (it was claimed before)"),
    }
    if claimed.is_some() {
        println!(
            "  administrators log in from: {from} (superuser_from){}",
            if from == crate::init::LOCAL {
                " — this machine"
            } else {
                ""
            }
        );
    }
    println!("  settings     {}", l.config.display());
    println!("  logs         {}", sys::logs(l));
    if !started && start != Start::Disabled {
        println!("  start it     {}", sys::start_hint(l));
    }
    Ok(())
}

fn uninstall(o: &Options, l: &Layout) -> Result<(), String> {
    sys::can_install(l)?;
    match sys::registered(l)? {
        Some(r) if !r.ours => {
            return Err(format!(
                "the service {} is not nucleus's: left alone",
                l.service
            ));
        }
        Some(_) => {
            sys::stop(l)?;
            sys::unregister(l)?;
            println!("removed the service {}", l.service);
        }
        None => println!("no service {} was installed", l.service),
    }
    if o.remove_data {
        for f in [&l.config, &l.password] {
            match std::fs::remove_file(f) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", f.display())),
            }
        }
        if l.home.exists() {
            std::fs::remove_dir_all(&l.home).map_err(|e| format!("{}: {e}", l.home.display()))?;
        }
        println!("removed its settings and data ({})", l.home.display());
    } else if l.home.exists() {
        println!(
            "kept its settings ({}) and data ({}): installed again it serves them; \
             --remove-data removes them",
            l.config.display(),
            l.home.display()
        );
    }
    Ok(())
}

fn status(l: &Layout) -> Result<(), String> {
    let Some(r) = sys::registered(l)? else {
        println!("{}: not installed", l.service);
        std::process::exit(4);
    };
    if !r.ours {
        println!("{}: a service of that name, not nucleus's", l.service);
        std::process::exit(4);
    }
    let listen = std::fs::read_to_string(&l.config)
        .ok()
        .and_then(|t| setting(&t, "listen"))
        .unwrap_or_else(|| DEFAULT_LISTEN.to_string());
    println!(
        "{}: {}",
        l.service,
        if r.running { "running" } else { "not running" }
    );
    println!("  listening on {listen}");
    println!("  database     {}", l.data.display());
    println!("  settings     {}", l.config.display());
    println!("  logs         {}", sys::logs(l));
    if !r.running {
        std::process::exit(3);
    }
    Ok(())
}

/// A setting's value in a settings file's text.
fn setting(text: &str, key: &str) -> Option<String> {
    crate::supervise::parse_config(text)
        .ok()?
        .into_iter()
        .rev()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| v)
}

/// The settings file: written new, or `listen` changed in the one there.
/// The settings file: written new, or the one there kept with its
/// `listen` changed — and, with `--dir` given, its `data` and `log-file`
/// (a settings file left from before naming another directory would
/// otherwise serve that one, not the database just claimed).
fn write_settings(
    l: &Layout,
    listen: &str,
    old: Option<&str>,
    dir_given: bool,
) -> Result<(), String> {
    let text = match std::fs::read_to_string(&l.config) {
        Ok(t) if old == Some(listen) && !dir_given => t,
        Ok(t) => {
            let mut out: Vec<String> = t
                .lines()
                .map(|line| match line.trim_start().split_once('=') {
                    Some((k, _)) if k.trim() == "listen" => format!("listen = {listen}"),
                    Some((k, _)) if dir_given && k.trim() == "data" => {
                        format!("data = {}", l.data.display())
                    }
                    Some((k, _)) if dir_given && k.trim() == "log-file" => match &l.log {
                        Some(log) => format!("log-file = {}", log.display()),
                        None => line.to_string(),
                    },
                    _ => line.to_string(),
                })
                .collect();
            if old.is_none() {
                out.push(format!("listen = {listen}"));
            }
            out.join("\n") + "\n"
        }
        Err(_) => {
            let mut t = format!(
                "# The settings of the nucleus service {s} ({MARK}).\n\
                 # A `nucleus server` flag's name without `--` and its value, one a\n\
                 # line (`nucleus server --help`); read when the service starts:\n\
                 #   {restart}\n\
                 data = {data}\n\
                 listen = {listen}\n",
                s = l.service,
                restart = sys::restart_hint(l),
                data = l.data.display(),
            );
            if let Some(log) = &l.log {
                t.push_str(&format!("log-file = {}\n", log.display()));
            }
            // A newer release opening the database backs it up, then
            // upgrades it (PLAN.md §M29): the settings to change that.
            t.push_str(
                "# A newer nucleus backs the database up, then upgrades it as it\n\
                 # opens (`nucleus upgrade --help`); to hold it at its level, or\n\
                 # to put the backup elsewhere or go without:\n\
                 # upgrade = hold\n\
                 # upgrade-backup = off\n",
            );
            t
        }
    };
    std::fs::write(&l.config, text).map_err(|e| format!("{}: {e}", l.config.display()))
}

/// Waits until the service answers on `listen`, or says why not.
fn wait_listening(listen: &str, l: &Layout) -> Result<(), String> {
    let mut addr: SocketAddr = listen
        .parse()
        .map_err(|_| format!("{listen}: not an address"))?;
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr.ip() {
            IpAddr::V4(_) => [127, 0, 0, 1].into(),
            IpAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        });
    }
    let started = Instant::now();
    while started.elapsed() < WAIT {
        if TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok() {
            return Ok(());
        }
        if !sys::registered(l)?.is_some_and(|r| r.running)
            && started.elapsed() > Duration::from_secs(5)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!(
        "the service {} did not start listening on {listen}: see {}",
        l.service,
        sys::logs(l)
    ))
}

/// A system tool run, its output (its error with what it said), given
/// `wait` at most.
fn tool(program: &str, args: &[&str], wait: Duration) -> Result<String, String> {
    use std::io::Read;
    let shown = format!("{program} {}", args.join(" "));
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{shown}: {e}"))?;
    let (mut out, mut err) = (child.stdout.take(), child.stderr.take());
    let out = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = out.as_mut() {
            let _ = o.read_to_string(&mut s);
        }
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = err.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| format!("{shown}: {e}"))? {
            break s;
        }
        if started.elapsed() > wait {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{shown}: no answer in {} s", wait.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (out, err) = (
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    );
    if status.success() {
        Ok(out)
    } else {
        Err(format!("{shown}: {status}: {}", err.trim()))
    }
}

/// What the system's service manager has of a service.
struct Registered {
    ours: bool,
    running: bool,
}

/// The program the service runs: this one, unless it is somewhere only
/// its user reaches (a home directory, a temporary one) — then a copy in
/// the system's place for programs.
fn copy_program(bin: &Path, place: &Path) -> Result<PathBuf, String> {
    if let Some(parent) = place.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    println!(
        "note: {} is in a user's directory: the service runs a copy, {}",
        bin.display(),
        place.display()
    );
    // The same program there already (another instance's): left as it is
    // (Windows does not let a running program be written over).
    let same = |a: &Path, b: &Path| -> bool {
        let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
            return false;
        };
        x.len() == y.len()
            && matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
    };
    if same(bin, place) {
        return Ok(place.to_path_buf());
    }
    // Beside it, then over it: a program running from it is not cut short.
    let new = place.with_extension("new");
    std::fs::copy(bin, &new).map_err(|e| format!("{} to {}: {e}", bin.display(), new.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("{}: {e}", new.display()))?;
    }
    // Windows: a program running is not replaced, but it may be renamed —
    // moved aside (removed at a later install, once nothing runs it).
    #[cfg(windows)]
    if place.exists() {
        if let Some(dir) = place.parent() {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy().contains(".old-") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let aside = place.with_extension(format!("exe.old-{stamp}"));
        std::fs::rename(place, &aside).map_err(|e| format!("{}: {e}", place.display()))?;
    }
    std::fs::rename(&new, place).map_err(|e| format!("{}: {e}", place.display()))?;
    Ok(place.to_path_buf())
}

fn current_program() -> Result<PathBuf, String> {
    let bin = std::env::current_exe().map_err(|e| format!("this program's path: {e}"))?;
    Ok(std::fs::canonicalize(&bin).unwrap_or(bin))
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The account's ids.
    pub fn ids(account: &str) -> Result<(u32, u32), String> {
        let id = |flag| -> Result<u32, String> {
            tool("id", &[flag, account], Duration::from_secs(10))?
                .trim()
                .parse()
                .map_err(|e| format!("id {flag} {account}: {e}"))
        };
        Ok((id("-u")?, id("-g")?))
    }

    /// Only root may install: asked before anything is changed.
    pub fn can_install(l: &Layout) -> Result<(), String> {
        let dir = l.config.parent().unwrap_or(Path::new("/etc"));
        let probe = dir.join(format!(".nucleus-probe-{}", std::process::id()));
        let ok = std::fs::create_dir_all(dir).is_ok() && std::fs::write(&probe, b"").is_ok();
        let _ = std::fs::remove_file(&probe);
        if ok {
            Ok(())
        } else {
            Err("service: only root may install a service (sudo nucleus service …)".into())
        }
    }

    /// The home owned by the account (the database's files made by root
    /// at install among them), read by it alone; the settings readable by
    /// its group; the first password by root alone.
    pub fn secure(l: &Layout, (uid, gid): (u32, u32)) -> Result<(), String> {
        fn walk(p: &Path, uid: u32, gid: u32) -> Result<(), String> {
            std::os::unix::fs::lchown(p, Some(uid), Some(gid))
                .map_err(|e| format!("{}: {e}", p.display()))?;
            let m = std::fs::symlink_metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
            if m.is_dir() {
                for e in std::fs::read_dir(p).map_err(|e| format!("{}: {e}", p.display()))? {
                    walk(&e.map_err(|e| e.to_string())?.path(), uid, gid)?;
                }
            }
            Ok(())
        }
        walk(&l.home, uid, gid)?;
        let mode = |p: &Path, m| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m))
                .map_err(|e| format!("{}: {e}", p.display()))
        };
        mode(&l.home, 0o750)?;
        std::os::unix::fs::chown(&l.config, Some(0), Some(gid))
            .map_err(|e| format!("{}: {e}", l.config.display()))?;
        mode(&l.config, 0o640)?;
        if l.password.exists() {
            std::os::unix::fs::chown(&l.password, Some(0), Some(0))
                .map_err(|e| format!("{}: {e}", l.password.display()))?;
            mode(&l.password, 0o600)?;
        }
        Ok(())
    }

    /// This program, or a copy where a service account may run it.
    pub fn program(place: &Path) -> Result<PathBuf, String> {
        let bin = current_program()?;
        let private = [
            "/home/",
            "/Users/",
            "/root/",
            "/tmp/",
            "/private/",
            "/var/folders/",
        ]
        .iter()
        .any(|p| bin.starts_with(p));
        if private {
            copy_program(&bin, place)
        } else {
            Ok(bin)
        }
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use super::*;

    fn unit(l: &Layout) -> PathBuf {
        PathBuf::from(format!("/etc/systemd/system/{}.service", l.service))
    }

    fn systemd() -> bool {
        Path::new("/run/systemd/system").exists()
    }

    fn systemctl(args: &[&str]) -> Result<String, String> {
        tool("systemctl", args, WAIT)
    }

    pub fn can_install(l: &Layout) -> Result<(), String> {
        unix::can_install(l)
    }

    pub fn registered(l: &Layout) -> Result<Option<Registered>, String> {
        let name = format!("{}.service", l.service);
        let ours = match std::fs::read_to_string(unit(l)) {
            Ok(t) => t.contains(MARK),
            Err(_) => {
                // Another unit of that name elsewhere (a package's).
                if systemd() && systemctl(&["cat", &name]).is_ok() {
                    return Ok(Some(Registered {
                        ours: false,
                        running: false,
                    }));
                }
                return Ok(None);
            }
        };
        let running = systemd() && systemctl(&["is-active", "--quiet", &name]).is_ok();
        Ok(Some(Registered { ours, running }))
    }

    pub fn account(l: &Layout) -> Result<(u32, u32), String> {
        if unix::ids(&l.account).is_err() {
            let home = l.home.to_string_lossy();
            let nologin = ["/usr/sbin/nologin", "/sbin/nologin"]
                .into_iter()
                .find(|p| Path::new(p).exists())
                .unwrap_or("/bin/false");
            tool(
                "useradd",
                &[
                    "--system",
                    "--user-group",
                    "--no-create-home",
                    "--home-dir",
                    &home,
                    "--shell",
                    nologin,
                    "--comment",
                    "nucleus database server",
                    &l.account,
                ],
                Duration::from_secs(30),
            )?;
        }
        unix::ids(&l.account)
    }

    pub fn program(_: &Layout) -> Result<PathBuf, String> {
        unix::program(Path::new("/usr/local/lib/nucleus/nucleus"))
    }

    pub fn register(l: &Layout, bin: &Path, start: Start) -> Result<(), String> {
        let text = format!(
            "# The nucleus service {s} ({MARK};\n\
             # `nucleus service uninstall` removes it).  Its settings: {conf}\n\
             [Unit]\n\
             Description=nucleus database server ({s})\n\
             Documentation=https://github.com/davidsarosi92/nucleus/blob/main/DOCS.md\n\
             After=network-online.target\n\
             Wants=network-online.target\n\
             \n\
             [Service]\n\
             Type=notify\n\
             User={a}\n\
             Group={a}\n\
             ExecStart={bin} server --config {conf} --service\n\
             Restart=on-failure\n\
             RestartSec=5\n\
             # A configuration error (a port taken, a directory held): not\n\
             # restarted until it is fixed.\n\
             RestartPreventExitStatus=78\n\
             # A recovery may replay a log; a stop takes a checkpoint.\n\
             TimeoutStartSec=300\n\
             TimeoutStopSec=120\n\
             LimitNOFILE=65536\n\
             UMask=0027\n\
             NoNewPrivileges=yes\n\
             ProtectSystem=strict\n\
             ProtectHome=read-only\n\
             PrivateTmp=yes\n\
             ReadWritePaths={home}\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n",
            s = l.service,
            a = l.account,
            bin = bin.display(),
            conf = l.config.display(),
            home = l.home.display(),
        );
        // (A container without systemd may not have its directory.)
        if let Some(d) = unit(l).parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        std::fs::write(unit(l), text).map_err(|e| format!("{}: {e}", unit(l).display()))?;
        if !systemd() {
            println!(
                "note: systemd is not running here: the service starts with it; until then, \
                 run {} server --config {}",
                bin.display(),
                l.config.display()
            );
            return Ok(());
        }
        let name = format!("{}.service", l.service);
        systemctl(&["daemon-reload"])?;
        match start {
            Start::Auto => systemctl(&["enable", "--quiet", &name])?,
            Start::Manual | Start::Disabled => systemctl(&["disable", "--quiet", &name])?,
        };
        Ok(())
    }

    pub fn secure(l: &Layout, owner: (u32, u32)) -> Result<(), String> {
        unix::secure(l, owner)?;
        selinux(l);
        Ok(())
    }

    /// nucleus-selinux's module (packaging/selinux), where it is installed.
    const POLICY: &str = "/usr/share/selinux/packages/targeted/nucleus.pp.bz2";

    /// SELinux's labels on what install made (PLAN.md §M28 D5, gh #52):
    /// made by root, the files took their directory's label, not the one
    /// the policy's file contexts give (nucleus-selinux's
    /// `nucleus_var_lib_t` for an instance's /var/lib/nucleus-<name>), so
    /// they are restored.  With nucleus-selinux installed, a directory or
    /// a port its policy does not name is said, and how to name it.
    /// Without SELinux, nothing.
    fn selinux(l: &Layout) {
        if !Path::new("/sys/fs/selinux/enforce").exists() {
            return;
        }
        let Some(restorecon) = ["/usr/sbin/restorecon", "/sbin/restorecon"]
            .into_iter()
            .find(|p| Path::new(p).exists())
        else {
            return;
        };
        let paths: Vec<String> = [
            l.home.as_path(),
            l.config.as_path(),
            l.password.as_path(),
            Path::new("/usr/local/lib/nucleus"),
        ]
        .iter()
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
        let mut args = vec!["-R"];
        args.extend(paths.iter().map(String::as_str));
        if let Err(e) = tool(restorecon, &args, Duration::from_secs(120)) {
            println!("note: SELinux: the files' labels were not restored ({e})");
        }
        if !Path::new(POLICY).exists() {
            return;
        }
        let policy_dir = l.home.parent() == Some(Path::new("/var/lib"))
            && l.home
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("nucleus"));
        if !policy_dir {
            println!(
                "note: SELinux: {d} is not among nucleus's directories in its policy; for the \
                 service to use it: semanage fcontext -a -t nucleus_var_lib_t '{d}(/.*)?' && \
                 restorecon -R {d}",
                d = l.home.display()
            );
        }
        let port = std::fs::read_to_string(&l.config)
            .ok()
            .and_then(|t| setting(&t, "listen"))
            .and_then(|a| a.parse::<SocketAddr>().ok())
            .map(|a| a.port());
        if let Some(p) = port.filter(|p| !(20035..=20040).contains(p)) {
            println!(
                "note: SELinux: port {p} is not nucleus_port_t's (20035-20040); for the service \
                 to listen on it: semanage port -a -t nucleus_port_t -p tcp {p}"
            );
        }
    }

    pub fn manager_running() -> bool {
        systemd()
    }

    pub fn start(l: &Layout) -> Result<(), String> {
        // Asked for by an administrator: not refused by systemd's limit on
        // starts (5 in 10 s), which counts their restarts too — an
        // install, then a change of address, then a start (gh #52, CI).
        let _ = systemctl(&["reset-failed", &format!("{}.service", l.service)]);
        // Type=notify: it returns once the server says it is ready, or
        // with the error that stopped it.
        systemctl(&["restart", &format!("{}.service", l.service)])
            .map(|_| ())
            .map_err(|e| format!("{e} (journalctl -u {} -n 30)", l.service))
    }

    pub fn stop(l: &Layout) -> Result<(), String> {
        if systemd() {
            systemctl(&["stop", &format!("{}.service", l.service)])?;
        }
        Ok(())
    }

    pub fn unregister(l: &Layout) -> Result<(), String> {
        if systemd() {
            let _ = systemctl(&["disable", "--quiet", &format!("{}.service", l.service)]);
        }
        std::fs::remove_file(unit(l)).map_err(|e| format!("{}: {e}", unit(l).display()))?;
        if systemd() {
            systemctl(&["daemon-reload"])?;
        }
        Ok(())
    }

    pub fn logs(l: &Layout) -> String {
        format!("journalctl -u {}", l.service)
    }

    pub fn start_hint(l: &Layout) -> String {
        format!("systemctl start {}", l.service)
    }

    pub fn restart_hint(l: &Layout) -> String {
        format!("systemctl restart {}", l.service)
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::*;

    fn label(l: &Layout) -> String {
        format!("org.nucleus.{}", l.service)
    }

    fn plist(l: &Layout) -> PathBuf {
        PathBuf::from(format!("/Library/LaunchDaemons/{}.plist", label(l)))
    }

    fn launchctl(args: &[&str]) -> Result<String, String> {
        tool("launchctl", args, Duration::from_secs(60))
    }

    pub fn can_install(l: &Layout) -> Result<(), String> {
        unix::can_install(l)
    }

    pub fn registered(l: &Layout) -> Result<Option<Registered>, String> {
        let target = format!("system/{}", label(l));
        let loaded = launchctl(&["print", &target]).ok();
        let ours = match std::fs::read_to_string(plist(l)) {
            Ok(t) => t.contains(MARK),
            Err(_) if loaded.is_some() => false,
            Err(_) => return Ok(None),
        };
        let running = loaded.is_some_and(|t| t.lines().any(|l| l.trim().starts_with("pid = ")));
        Ok(Some(Registered { ours, running }))
    }

    pub fn account(l: &Layout) -> Result<(u32, u32), String> {
        if unix::ids(&l.account).is_err() {
            // A hidden system account and its group, with an id free
            // below 500 (where macOS keeps its daemons' accounts).
            let dscl = |args: &[&str]| tool("dscl", args, Duration::from_secs(30));
            let used: Vec<u32> = [
                dscl(&[".", "-list", "/Users", "UniqueID"])?,
                dscl(&[".", "-list", "/Groups", "PrimaryGroupID"])?,
            ]
            .iter()
            .flat_map(|t| {
                t.lines()
                    .filter_map(|l| l.split_whitespace().last()?.parse().ok())
            })
            .collect();
            let id = (250..500)
                .rev()
                .find(|i| !used.contains(i))
                .ok_or("no free account id below 500")?
                .to_string();
            let user = format!("/Users/{}", l.account);
            let group = format!("/Groups/{}", l.account);
            let home = l.home.to_string_lossy();
            dscl(&[".", "-create", &group])?;
            dscl(&[".", "-create", &group, "PrimaryGroupID", &id])?;
            dscl(&[
                ".",
                "-create",
                &group,
                "RealName",
                "nucleus database server",
            ])?;
            dscl(&[".", "-create", &user])?;
            for (k, v) in [
                ("UniqueID", id.as_str()),
                ("PrimaryGroupID", id.as_str()),
                ("UserShell", "/usr/bin/false"),
                ("NFSHomeDirectory", &home),
                ("RealName", "nucleus database server"),
                ("Password", "*"),
                ("IsHidden", "1"),
            ] {
                dscl(&[".", "-create", &user, k, v])?;
            }
        }
        unix::ids(&l.account)
    }

    pub fn program(_: &Layout) -> Result<PathBuf, String> {
        unix::program(Path::new("/usr/local/lib/nucleus/nucleus"))
    }

    pub fn register(l: &Layout, bin: &Path, start: Start) -> Result<(), String> {
        let esc = |s: &str| {
            s.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
        };
        let auto = start == Start::Auto;
        let keep_alive = if auto {
            // Restarted when it fails, not when it ends cleanly; this key
            // makes it run at load too.
            "  <key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>\n"
        } else {
            ""
        };
        let text = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <!-- The nucleus service {s} ({MARK}; `nucleus service uninstall` removes it). -->\n\
             <plist version=\"1.0\">\n<dict>\n\
             \x20 <key>Label</key>\n  <string>{label}</string>\n\
             \x20 <key>ProgramArguments</key>\n  <array>\n\
             \x20   <string>{bin}</string>\n    <string>server</string>\n\
             \x20   <string>--config</string>\n    <string>{conf}</string>\n\
             \x20   <string>--service</string>\n  </array>\n\
             \x20 <key>UserName</key>\n  <string>{a}</string>\n\
             \x20 <key>GroupName</key>\n  <string>{a}</string>\n\
             \x20 <key>RunAtLoad</key>\n  <{auto}/>\n\
             {keep_alive}\
             \x20 <key>ThrottleInterval</key>\n  <integer>5</integer>\n\
             \x20 <key>ExitTimeOut</key>\n  <integer>120</integer>\n\
             \x20 <key>WorkingDirectory</key>\n  <string>{home}</string>\n\
             \x20 <key>StandardErrorPath</key>\n  <string>{home}/nucleus.stderr</string>\n\
             \x20 <key>Umask</key>\n  <integer>23</integer>\n\
             \x20 <key>SoftResourceLimits</key>\n  <dict>\n    <key>NumberOfFiles</key>\n    <integer>65536</integer>\n  </dict>\n\
             </dict>\n</plist>\n",
            s = l.service,
            label = label(l),
            bin = esc(&bin.to_string_lossy()),
            conf = esc(&l.config.to_string_lossy()),
            a = l.account,
            auto = if auto { "true" } else { "false" },
            home = esc(&l.home.to_string_lossy()),
        );
        // Out first (an upgrade's old definition), in again below.
        let target = format!("system/{}", label(l));
        let _ = launchctl(&["bootout", &target]);
        std::fs::write(plist(l), text).map_err(|e| format!("{}: {e}", plist(l).display()))?;
        match start {
            Start::Disabled => {
                launchctl(&["disable", &target])?;
            }
            Start::Auto | Start::Manual => {
                launchctl(&["enable", &target])?;
            }
        }
        Ok(())
    }

    pub fn secure(l: &Layout, owner: (u32, u32)) -> Result<(), String> {
        unix::secure(l, owner)
    }

    pub fn start(l: &Layout) -> Result<(), String> {
        let target = format!("system/{}", label(l));
        if launchctl(&["print", &target]).is_err() {
            let p = plist(l).to_string_lossy().into_owned();
            launchctl(&["bootstrap", "system", &p])?;
        }
        launchctl(&["kickstart", &target]).map(|_| ())
    }

    pub fn manager_running() -> bool {
        true
    }

    pub fn stop(l: &Layout) -> Result<(), String> {
        // Unloaded (launchd sends SIGTERM, waits ExitTimeOut): started
        // again by `start`, or at boot.  Waited for until it is gone, its
        // directory and port given back.
        let target = format!("system/{}", label(l));
        let _ = launchctl(&["bootout", &target]);
        let started = Instant::now();
        while launchctl(&["print", &target]).is_ok() {
            if started.elapsed() > WAIT {
                return Err(format!(
                    "{}: not stopped in {} s",
                    l.service,
                    WAIT.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    pub fn unregister(l: &Layout) -> Result<(), String> {
        std::fs::remove_file(plist(l)).map_err(|e| format!("{}: {e}", plist(l).display()))
    }

    pub fn logs(l: &Layout) -> String {
        l.log
            .as_ref()
            .map_or_else(String::new, |p| p.display().to_string())
    }

    pub fn start_hint(l: &Layout) -> String {
        format!("sudo launchctl bootstrap system {}", plist(l).display())
    }

    pub fn restart_hint(l: &Layout) -> String {
        format!("sudo launchctl kickstart -k system/{}", label(l))
    }
}

#[cfg(windows)]
mod sys {
    use super::*;

    pub fn can_install(_: &Layout) -> Result<(), String> {
        // Opening the SCM to create a service is an administrator's.
        nucleus_service::can_install().map_err(|e| format!("service: {e}"))
    }

    pub fn registered(l: &Layout) -> Result<Option<Registered>, String> {
        Ok(nucleus_service::query(&l.service)?.map(|i| {
            let c = i.command_line.to_ascii_lowercase();
            Registered {
                ours: c.contains("nucleus") && c.contains(" server ") && c.contains("--service"),
                running: matches!(
                    i.state,
                    nucleus_service::State::Running | nucleus_service::State::Starting
                ),
            }
        }))
    }

    pub fn account(_: &Layout) -> Result<(), String> {
        // A virtual account: made with the service.
        Ok(())
    }

    /// The program under Program Files: a service account cannot read a
    /// user's profile, where a per-user install puts it.
    pub fn program(_: &Layout) -> Result<PathBuf, String> {
        let bin = current_program()?;
        let pf = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        let place = pf.join("nucleus").join("bin").join("nucleus.exe");
        if bin.starts_with(&pf) {
            Ok(bin)
        } else {
            copy_program(&bin, &place)
        }
    }

    pub fn register(l: &Layout, bin: &Path, start: Start) -> Result<(), String> {
        nucleus_service::install(&nucleus_service::Definition {
            name: l.service.clone(),
            // Windows takes a display name equal to the service's name,
            // in any case, as none and shows the name: "Nucleus" for
            // the service nucleus shows as "nucleus".  So the
            // Services list says what it is; a second instance by its
            // name.
            display_name: if l.service == "nucleus" {
                "Nucleus database server".to_string()
            } else {
                format!("Nucleus database server ({})", l.service)
            },
            description: format!(
                "The Nucleus database server; its settings in {}",
                l.config.display()
            ),
            executable: bin.to_path_buf(),
            arguments: vec![
                "server".into(),
                "--config".into(),
                l.config.clone().into_os_string(),
                "--service".into(),
            ],
            account: None,
            start,
        })
    }

    /// The ACLs (by `icacls`): the base for the system and administrators;
    /// the home changed by the service's account too, and what is in it
    /// (the database the install made among it) reset to inherit that;
    /// the settings read by the account; the first password for
    /// administrators alone.
    pub fn secure(l: &Layout, _: ()) -> Result<(), String> {
        // icacls answers 0 even when it failed on some files: its count
        // of them is read.
        let icacls = |args: &[&str]| {
            let out = tool("icacls", args, Duration::from_secs(120))?;
            let failed = out
                .split("Failed processing ")
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0);
            if failed > 0 {
                return Err(format!("icacls {}: {}", args.join(" "), out.trim()));
            }
            Ok(())
        };
        let (system, admins) = ("*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F");
        if let Some(base) = l.config.parent() {
            let b = base.to_string_lossy();
            icacls(&[&b, "/inheritance:r", "/grant:r", system, admins])?;
        }
        let home = l.home.to_string_lossy();
        let account = format!("{}:(OI)(CI)M", l.account);
        icacls(&[
            &home,
            "/inheritance:r",
            "/grant:r",
            system,
            admins,
            &account,
        ])?;
        let inside =
            std::fs::read_dir(&l.home).map_err(|e| format!("{}: {e}", l.home.display()))?;
        for e in inside {
            let p = e.map_err(|e| e.to_string())?.path();
            icacls(&[&p.to_string_lossy(), "/reset", "/T"])?;
        }
        let (system, admins) = ("*S-1-5-18:F", "*S-1-5-32-544:F");
        let conf = l.config.to_string_lossy();
        let read = format!("{}:R", l.account);
        icacls(&[&conf, "/inheritance:r", "/grant:r", system, admins, &read])?;
        if l.password.exists() {
            let pw = l.password.to_string_lossy();
            icacls(&[&pw, "/inheritance:r", "/grant:r", system, admins])?;
        }
        Ok(())
    }

    pub fn start(l: &Layout) -> Result<(), String> {
        nucleus_service::start(&l.service)?;
        // Running, or stopped with its error.
        let started = Instant::now();
        while started.elapsed() < WAIT {
            match nucleus_service::query(&l.service)? {
                Some(i) if i.state == nucleus_service::State::Running => return Ok(()),
                Some(i) if i.state == nucleus_service::State::Stopped => {
                    return Err(format!(
                        "the service {} stopped{}: see {}",
                        l.service,
                        i.exit_code
                            .map_or(String::new(), |c| format!(" (exit {c})")),
                        logs(l)
                    ));
                }
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
        Err(format!(
            "the service {} did not start in {} s",
            l.service,
            WAIT.as_secs()
        ))
    }

    pub fn manager_running() -> bool {
        true
    }

    pub fn stop(l: &Layout) -> Result<(), String> {
        nucleus_service::stop(&l.service, WAIT)
    }

    pub fn unregister(l: &Layout) -> Result<(), String> {
        nucleus_service::uninstall(&l.service, WAIT)
    }

    pub fn logs(l: &Layout) -> String {
        l.log
            .as_ref()
            .map_or_else(String::new, |p| p.display().to_string())
    }

    pub fn start_hint(l: &Layout) -> String {
        format!("Start-Service {}", l.service)
    }

    pub fn restart_hint(l: &Layout) -> String {
        format!("Restart-Service {}", l.service)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod sys {
    use super::*;

    const NONE: &str = "service: no service manager nucleus knows here (Linux, macOS, Windows)";

    pub fn can_install(_: &Layout) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn registered(_: &Layout) -> Result<Option<Registered>, String> {
        Err(NONE.into())
    }
    pub fn account(_: &Layout) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn program(_: &Layout) -> Result<PathBuf, String> {
        Err(NONE.into())
    }
    pub fn register(_: &Layout, _: &Path, _: Start) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn secure(_: &Layout, _: ()) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn manager_running() -> bool {
        false
    }
    pub fn start(_: &Layout) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn stop(_: &Layout) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn unregister(_: &Layout) -> Result<(), String> {
        Err(NONE.into())
    }
    pub fn logs(_: &Layout) -> String {
        String::new()
    }
    pub fn start_hint(_: &Layout) -> String {
        String::new()
    }
    pub fn restart_hint(_: &Layout) -> String {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instances_have_their_own_names_and_places() {
        let a = Layout::new(None, None).unwrap();
        let b = Layout::new(Some("two"), None).unwrap();
        assert_eq!(a.service, "nucleus");
        assert_eq!(b.service, "nucleus-two");
        assert_ne!(a.home, b.home);
        assert_ne!(a.config, b.config);
        assert!(b.data.starts_with(&b.home) && b.data.ends_with("data"));
        assert!(Layout::new(None, Some(PathBuf::from("relative"))).is_err());
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(Options::parse(&args(&["--instance", "Two"])).is_err());
        assert!(Options::parse(&args(&["--listen", "nowhere"])).is_err());
        assert!(Options::parse(&args(&["--start", "boot"])).is_err());
        let o = Options::parse(&args(&["--start", "manual", "--no-start"])).unwrap();
        assert_eq!(o.start, Some(Start::Manual));
        assert!(o.no_start);
    }

    #[test]
    fn the_settings_written_are_read_by_the_server() {
        let dir = std::env::temp_dir().join(format!("nucleus-svc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut l = Layout::new(None, Some(dir.join("home"))).unwrap();
        l.config = dir.join("nucleus.conf");
        write_settings(&l, "127.0.0.1:20041", None, false).unwrap();
        let text = std::fs::read_to_string(&l.config).unwrap();
        assert!(text.contains(MARK));
        assert_eq!(setting(&text, "listen").as_deref(), Some("127.0.0.1:20041"));
        let f = l.config.to_string_lossy().into_owned();
        let args =
            crate::supervise::server_args(&["--config".into(), f, "--service".into()]).unwrap();
        assert_eq!(args[0], l.data.to_string_lossy());
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--listen" && w[1] == "127.0.0.1:20041")
        );
        assert_eq!(args.last().map(String::as_str), Some("--service"));
        // An upgrade with another port: that line changed, the rest kept.
        std::fs::write(&l.config, format!("{text}pg-compat\n")).unwrap();
        write_settings(&l, "127.0.0.1:20042", Some("127.0.0.1:20041"), false).unwrap();
        let text = std::fs::read_to_string(&l.config).unwrap();
        assert_eq!(setting(&text, "listen").as_deref(), Some("127.0.0.1:20042"));
        assert!(text.contains("\npg-compat\n"));
        // Installed again with another directory: the file left from before
        // names the new one (its port kept), the rest kept.
        let mut other = Layout::new(None, Some(dir.join("other"))).unwrap();
        other.config = l.config.clone();
        write_settings(&other, "127.0.0.1:20042", Some("127.0.0.1:20042"), true).unwrap();
        let text = std::fs::read_to_string(&l.config).unwrap();
        let data = other.data.to_string_lossy().into_owned();
        assert_eq!(setting(&text, "data").as_deref(), Some(data.as_str()));
        if let Some(log) = &other.log {
            let log = log.to_string_lossy().into_owned();
            assert_eq!(setting(&text, "log-file").as_deref(), Some(log.as_str()));
        }
        assert_eq!(setting(&text, "listen").as_deref(), Some("127.0.0.1:20042"));
        assert!(text.contains("\npg-compat\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(target_os = "wasi", ignore = "no listening sockets")]
    fn the_default_port_taken_means_the_next_free_one_and_a_given_one_an_error() {
        let dir = std::env::temp_dir().join(format!("nucleus-plan-{}", std::process::id()));
        let mut l = Layout::new(Some("plan-test"), Some(dir.join("home"))).unwrap();
        l.config = dir.join("absent.conf");
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = held.local_addr().unwrap().to_string();
        let o = Options {
            listen: Some(taken.clone()),
            ..Options::default()
        };
        // (The service manager is asked whether the instance exists: on a
        // machine without one, skip.)
        let Ok(p) = plan(&o, &l) else { return };
        assert_eq!(p.blocks.len(), 1, "{:?}", p.blocks);
        assert!(p.blocks[0].contains("the next free port"), "{:?}", p.blocks);
        assert_eq!(p.listen, taken);
    }

    #[test]
    #[cfg_attr(target_os = "wasi", ignore = "no listening sockets")]
    fn address_and_port_change_one_half_each() {
        let dir = std::env::temp_dir().join(format!("nucleus-half-{}", std::process::id()));
        let mut l = Layout::new(Some("half-test"), Some(dir.join("home"))).unwrap();
        l.config = dir.join("absent.conf");
        // A free port, given: kept as given (no next-free search).
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let o = Options {
            port: Some(free),
            ..Options::default()
        };
        let Ok(p) = plan(&o, &l) else { return };
        assert_eq!(p.listen, format!("127.0.0.1:{free}"));
        let o = Options {
            address: Some("::1".parse().unwrap()),
            port: Some(free),
            ..Options::default()
        };
        let p = plan(&o, &l).unwrap();
        assert_eq!(p.listen, format!("[::1]:{free}"));
        // A port given and taken: an error, as --listen's.
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let o = Options {
            port: Some(held.local_addr().unwrap().port()),
            ..Options::default()
        };
        let p = plan(&o, &l).unwrap();
        assert_eq!(p.blocks.len(), 1, "{:?}", p.blocks);
    }
}
