// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A nucleus server found on the local network (PLAN.md §M30 A12), when
//! its administrator asks for it: DNS-SD (RFC 6763) over multicast DNS
//! (RFC 6762), written from the two RFCs.
//!
//! ```no_run
//! # fn f(listening: Vec<std::net::SocketAddr>) -> std::io::Result<()> {
//! let heard = nucleus_announce::announce(
//!     &listening,
//!     Box::new(|| nucleus_announce::Said { oldest: 1, newest: 18, tls: true, release: None }),
//! )?;
//! // …
//! heard.stop();
//! # Ok(()) }
//! ```
//!
//! **What is told** is what the protocol tells anybody who asks (`i`,
//! DOCS.md §10): nucleus, the versions of its protocol, whether it speaks
//! TLS, its release where the server lets it — and where: address and
//! port.  Not the machine's name: a host is named here by the random name
//! the server goes by, 64 bits of it, another at each start.  Nobody else
//! can have such a name, so it is not asked for first (RFC 6762 §8.1).
//!
//! **To whom.**  IPv4 multicast stays on the link.  A question from a
//! public address is passed over: an answer to it alone could be sent at
//! somebody whose address the asker wrote as its own.
//!
//! **The address** is the one the asker would reach, by the system's own
//! routes; or the one listened on, where the server listens on one.

pub mod dns;

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use dns::{Name, Query, Record};

/// Where multicast DNS is spoken.
pub const GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353);
/// The service's name.
pub const SERVICE: &str = "_nucleus._tcp.local";
/// The name that has every service's (RFC 6763 §9).
const SERVICES: &str = "_services._dns-sd._udp.local";
/// How long what is told is good for: RFC 6762's for what names a host.
const TTL: u32 = 120;
/// The same to a plain DNS client, which hears no goodbye.
const PLAIN_TTL: u32 = 10;
/// The group is told the same no more often.
const EVERY: Duration = Duration::from_secs(1);

/// What a server says of itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Said {
    /// The oldest protocol version it speaks.
    pub oldest: u16,
    /// The newest.
    pub newest: u16,
    /// Whether it speaks TLS.
    pub tls: bool,
    /// Its release, where it is told.
    pub release: Option<String>,
}

/// Asked at each answer, as a setting may have changed.
pub type Saying = Box<dyn Fn() -> Said + Send>;

/// A server being announced, until [`stop`](Announced::stop) or the drop.
#[derive(Debug)]
pub struct Announced {
    name: String,
    stopped: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Announced {
    /// The name it goes by (`nucleus-6f0c…`).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Says goodbye, and nothing after.
    pub fn stop(mut self) {
        self.end();
    }

    fn end(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Announced {
    fn drop(&mut self) {
        self.end();
    }
}

/// Announces a server listening at `listening`, saying what `said` gives.
/// An error: nothing of it is beyond this machine (`InvalidInput`), or the
/// port cannot be shared.
pub fn announce(listening: &[SocketAddr], said: Saying) -> io::Result<Announced> {
    let port = listening
        .iter()
        .find(|a| !a.ip().is_loopback())
        .map(SocketAddr::port)
        .ok_or_else(|| nothing("it listens on this machine alone"))?;
    let fixed: Vec<Ipv4Addr> = listening
        .iter()
        .filter(|a| a.port() == port)
        .filter_map(|a| v4(a.ip()))
        .filter(|a| !a.is_loopback() && !a.is_unspecified())
        .collect();
    let everywhere = listening
        .iter()
        .any(|a| a.port() == port && a.ip().is_unspecified());
    if fixed.is_empty() && !everywhere {
        return Err(nothing(
            "it listens on IPv6 addresses alone, and is announced over IPv4",
        ));
    }
    start(port, fixed, said, GROUP)
}

/// Nothing to announce.
fn nothing(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why)
}

/// [`announce`]'s, on `group` (the tests' another port than the system's).
#[doc(hidden)]
pub fn start(
    port: u16,
    fixed: Vec<Ipv4Addr>,
    said: Saying,
    group: SocketAddrV4,
) -> io::Result<Announced> {
    let socket = shared(group, &fixed)?;
    let mut id = [0; 8];
    getrandom::fill(&mut id).map_err(|e| io::Error::other(e.to_string()))?;
    let id: String = id.iter().map(|b| format!("{b:02x}")).collect();
    let name = format!("nucleus-{id}");
    let responder = Responder {
        service: dns::name(SERVICE),
        services: dns::name(SERVICES),
        one: dns::name(&format!("{name}.{SERVICE}")),
        host: dns::name(&format!("{name}.local")),
        port,
        fixed,
        said,
        socket,
        group,
    };
    let stopped = Arc::new(AtomicBool::new(false));
    let thread = {
        let stopped = Arc::clone(&stopped);
        std::thread::Builder::new()
            .name("announce".into())
            .spawn(move || responder.run(&stopped))?
    };
    Ok(Announced {
        name,
        stopped,
        thread: Some(thread),
    })
}

/// An address as IPv4, if it is one.
fn v4(ip: IpAddr) -> Option<Ipv4Addr> {
    match ip.to_canonical() {
        IpAddr::V4(a) => Some(a),
        IpAddr::V6(_) => None,
    }
}

/// The group's port, shared with the system's own responder.
fn shared(group: SocketAddrV4, on: &[Ipv4Addr]) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, group.port()).into())?;
    match on {
        [] => s.join_multicast_v4(group.ip(), &Ipv4Addr::UNSPECIFIED)?,
        on => {
            for a in on {
                s.join_multicast_v4(group.ip(), a)?;
            }
            s.set_multicast_if_v4(&on[0])?;
        }
    }
    s.set_multicast_ttl_v4(255)?;
    s.set_multicast_loop_v4(true)?;
    s.set_read_timeout(Some(Duration::from_millis(200)))?;
    Ok(s.into())
}

struct Responder {
    service: Name,
    services: Name,
    /// This server's instance of the service.
    one: Name,
    host: Name,
    port: u16,
    /// The addresses listened on; none: every one.
    fixed: Vec<Ipv4Addr>,
    said: Saying,
    socket: UdpSocket,
    group: SocketAddrV4,
}

impl Responder {
    fn run(self, stopped: &AtomicBool) {
        // Told twice, a second apart (RFC 6762 §8.3).
        let started = Instant::now();
        let mut told = 0;
        let mut last: Option<Instant> = None;
        let mut buf = [0; 9000];
        while !stopped.load(Ordering::Acquire) {
            if told < 2 && started.elapsed() >= EVERY * told {
                self.tell(TTL);
                last = Some(Instant::now());
                told += 1;
            }
            // (A timeout, or an error of the network's: looked at again.)
            let Ok((n, SocketAddr::V4(from))) = self.socket.recv_from(&mut buf) else {
                continue;
            };
            if !near(*from.ip()) {
                continue;
            }
            if let Some(q) = dns::query(&buf[..n]) {
                self.answer(&q, from, &mut last);
            }
        }
        self.tell(0);
    }

    /// The address a client at `to` would reach.
    fn address(&self, to: SocketAddrV4) -> Vec<Ipv4Addr> {
        if !self.fixed.is_empty() {
            return self.fixed.clone();
        }
        // (Nothing is sent: a UDP socket's own address is the route's.)
        UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .and_then(|s| {
                s.connect(to)?;
                s.local_addr()
            })
            .ok()
            .and_then(|a| v4(a.ip()))
            .filter(|a| !a.is_unspecified())
            .into_iter()
            .collect()
    }

    fn records(&self, to: SocketAddrV4) -> Records {
        let said = (self.said)();
        let mut txt = Vec::new();
        for s in [
            Some(format!("protocol={}-{}", said.oldest, said.newest)),
            Some(format!("tls={}", u8::from(said.tls))),
            said.release.map(|r| format!("release={r}")),
        ]
        .into_iter()
        .flatten()
        {
            let s = &s.as_bytes()[..s.len().min(255)];
            txt.push(s.len() as u8);
            txt.extend_from_slice(s);
        }
        // Priority and weight 0, the port, the host.
        let mut srv = vec![0; 4];
        srv.extend_from_slice(&self.port.to_be_bytes());
        srv.extend_from_slice(&dns::encoded(&self.host));
        // Which types the host has: A alone (RFC 6762 §6.1).
        let mut nsec = dns::encoded(&self.host);
        nsec.extend_from_slice(&[0, 1, 0x40]);
        let own = |owner: &Name, ty, data| Record {
            owner: owner.clone(),
            ty,
            own: true,
            data,
        };
        Records {
            service: Record {
                owner: self.service.clone(),
                ty: dns::PTR,
                own: false,
                data: dns::encoded(&self.one),
            },
            kind: Record {
                owner: self.services.clone(),
                ty: dns::PTR,
                own: false,
                data: dns::encoded(&self.service),
            },
            srv: own(&self.one, dns::SRV, srv),
            txt: own(&self.one, dns::TXT, txt),
            a: self
                .address(to)
                .iter()
                .map(|a| own(&self.host, dns::A, a.octets().to_vec()))
                .collect(),
            only_a: own(&self.host, dns::NSEC, nsec),
        }
    }

    /// Everything, to the group (`ttl` 0: goodbye).
    fn tell(&self, ttl: u32) {
        let r = self.records(self.group);
        let mut all = vec![r.service, r.srv, r.txt];
        all.extend(r.a);
        let _ = self
            .socket
            .send_to(&dns::answer(&all, &[], ttl, None), self.group);
    }

    fn answer(&self, q: &Query, from: SocketAddrV4, last: &mut Option<Instant>) {
        let mine = [&self.service, &self.services, &self.one, &self.host];
        if !q.questions.iter().any(|q| mine.contains(&&q.name)) {
            return;
        }
        let r = self.records(from);
        let (answers, more) = r.to(q, self);
        if answers.is_empty() {
            return;
        }
        if from.port() != self.group.port() {
            // A plain DNS client, asking from a port of its own.
            let m = dns::answer(&answers, &more, PLAIN_TTL, Some(q));
            let _ = self.socket.send_to(&m, from);
            return;
        }
        if q.questions.iter().all(|q| q.unicast) {
            let _ = self
                .socket
                .send_to(&dns::answer(&answers, &more, TTL, None), from);
            return;
        }
        if last.is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        // Several servers asked at once do not answer at once.
        if answers.iter().any(|r| !r.own) {
            let mut b = [0];
            let _ = getrandom::fill(&mut b);
            std::thread::sleep(Duration::from_millis(20 + u64::from(b[0]) * 100 / 255));
        }
        *last = Some(Instant::now());
        let _ = self
            .socket
            .send_to(&dns::answer(&answers, &more, TTL, None), self.group);
    }
}

/// What this server has to tell.
struct Records {
    service: Record,
    kind: Record,
    srv: Record,
    txt: Record,
    a: Vec<Record>,
    only_a: Record,
}

impl Records {
    /// What answers `q`, and what the asker would ask next.
    fn to(self, q: &Query, me: &Responder) -> (Vec<Record>, Vec<Record>) {
        let (mut answers, mut more) = (Vec::new(), Vec::new());
        let known = q.known.iter().any(|(owner, target, ttl)| {
            *owner == me.service && *target == me.one && *ttl >= TTL / 2
        });
        for asked in &q.questions {
            let is = |ty| asked.ty == ty || asked.ty == dns::ANY;
            if asked.name == me.service && is(dns::PTR) && !known {
                answers.push(self.service.clone());
                more.extend([self.srv.clone(), self.txt.clone()]);
                more.extend(self.a.clone());
            } else if asked.name == me.services && is(dns::PTR) {
                answers.push(self.kind.clone());
            } else if asked.name == me.one {
                if is(dns::SRV) {
                    answers.push(self.srv.clone());
                    more.extend(self.a.clone());
                }
                if is(dns::TXT) {
                    answers.push(self.txt.clone());
                }
            } else if asked.name == me.host {
                if is(dns::A) {
                    answers.extend(self.a.clone());
                } else {
                    answers.push(self.only_a.clone());
                }
            }
        }
        let mut seen: Vec<Record> = Vec::new();
        for list in [&mut answers, &mut more] {
            list.retain(|r| {
                let new = !seen.contains(r);
                if new {
                    seen.push(r.clone());
                }
                new
            });
        }
        (answers, more)
    }
}

/// Whether an address may be on this link: none of the public ones.
fn near(a: Ipv4Addr) -> bool {
    a.is_private() || a.is_link_local() || a.is_loopback() || {
        // (Carriers', and overlay networks': RFC 6598.)
        let [x, y, ..] = a.octets();
        x == 100 && (64..128).contains(&y)
    }
}
