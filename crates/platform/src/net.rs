// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What `std` cannot ask of a socket: whether its peer is gone, without
//! reading from it or changing how it blocks — another thread may be
//! reading or writing it, and a non-blocking peek would switch the whole
//! socket for both — TCP's keepalive, and the end of another thread's
//! wait on it.

use std::io;
use std::net::TcpStream;

/// TCP keepalive while it is on: the first probe after this long without
/// a byte, then one every [`KEEPALIVE_EVERY`] seconds; the connection is
/// broken when [`KEEPALIVE_PROBES`] stay unanswered — 90 s in all.
pub const KEEPALIVE_IDLE: i32 = 30;
/// Seconds between two unanswered probes.
pub const KEEPALIVE_EVERY: i32 = 10;
/// Unanswered probes that break the connection.
pub const KEEPALIVE_PROBES: i32 = 6;

/// Whether the peer has closed its side of the connection (or only its
/// writing half), or the connection is broken.  Bytes of the peer's still
/// unread do not hide it.  `false` where it cannot tell.
pub fn hung_up(s: &TcpStream) -> bool {
    sys::hung_up(sys::raw(s))
}

/// [`hung_up`] for a Unix socket.
#[cfg(unix)]
pub fn hung_up_local(s: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    sys::hung_up(s.as_raw_fd())
}

/// Waits at most `most` until a read of the socket would not wait: whether
/// there are bytes (they stay unread), or the end, or a broken connection.
/// `false` at once where it cannot tell.
pub fn readable(s: &TcpStream, most: std::time::Duration) -> bool {
    sys::readable(sys::raw(s), millis(most))
}

/// [`readable`] for a Unix socket.
#[cfg(unix)]
pub fn readable_local(s: &std::os::unix::net::UnixStream, most: std::time::Duration) -> bool {
    use std::os::fd::AsRawFd;
    sys::readable(s.as_raw_fd(), millis(most))
}

fn millis(d: std::time::Duration) -> i32 {
    i32::try_from(d.as_millis()).unwrap_or(i32::MAX)
}

/// Turns TCP keepalive on ([`KEEPALIVE_IDLE`]) or off: a peer that went
/// without a word (its network gone, its machine asleep) is found out.
pub fn keep_alive(s: &TcpStream, on: bool) -> io::Result<()> {
    sys::keep_alive(sys::raw(s), on)
}

/// Closes the connection under a thread that may be waiting to read from
/// it (through this socket or a clone of it): its read ends now, and so
/// does every later one.  `shutdown` alone does that on Unix; on Windows
/// it leaves a read that already waits waiting until the peer's next word.
pub fn shutdown_waking(s: &TcpStream) -> io::Result<()> {
    // (In this order: a read that begins after the first finds the end.)
    let r = s.shutdown(std::net::Shutdown::Both);
    sys::end_waits(sys::raw(s));
    r
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod sys {
    use std::io;
    use std::net::TcpStream;
    use std::os::fd::AsRawFd;

    /// `struct pollfd` (`<poll.h>`), the same everywhere.
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    #[cfg(target_os = "linux")]
    type Count = std::ffi::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type Count = std::ffi::c_uint;

    unsafe extern "C" {
        fn poll(fds: *mut PollFd, n: Count, timeout: i32) -> i32;
        fn setsockopt(
            fd: i32,
            level: i32,
            name: i32,
            value: *const std::ffi::c_void,
            len: u32,
        ) -> i32;
    }

    const POLLERR: i16 = 0x8;
    const POLLHUP: i16 = 0x10;
    /// The peer's half closed: Linux says it apart (`POLLHUP` is both
    /// halves there), and only when asked; Apple's systems say `POLLHUP`,
    /// when asked for anything.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const HALF: i16 = 0x2000;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const HALF: i16 = POLLHUP;

    pub fn raw(s: &TcpStream) -> i32 {
        s.as_raw_fd()
    }

    /// (`shutdown` ended them.)
    pub fn end_waits(_fd: i32) {}

    pub fn readable(fd: i32, most: i32) -> bool {
        const POLLIN: i16 = 0x1;
        let mut p = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: one `pollfd`, that lives through the call; it returns
        // after `most` ms at the latest.  The caller's socket keeps `fd`
        // open.
        unsafe { poll(&raw mut p, 1, most) > 0 }
    }

    pub fn hung_up(fd: i32) -> bool {
        let mut p = PollFd {
            fd,
            events: HALF,
            revents: 0,
        };
        // SAFETY: one `pollfd`, that lives through the call; it returns at
        // once (timeout 0).  The caller's socket keeps `fd` open.
        let n = unsafe { poll(&raw mut p, 1, 0) };
        n > 0 && p.revents & (HALF | POLLHUP | POLLERR) != 0
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod names {
        pub const SOL_SOCKET: i32 = 1;
        pub const SO_KEEPALIVE: i32 = 9;
        pub const TCP: [i32; 3] = [4, 5, 6];
    }
    #[cfg(target_vendor = "apple")]
    mod names {
        pub const SOL_SOCKET: i32 = 0xffff;
        pub const SO_KEEPALIVE: i32 = 8;
        pub const TCP: [i32; 3] = [0x10, 0x101, 0x102];
    }

    /// `TCP_KEEPIDLE` (Apple's `TCP_KEEPALIVE`), `TCP_KEEPINTVL`,
    /// `TCP_KEEPCNT`, then `SO_KEEPALIVE`.
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    pub fn keep_alive(fd: i32, on: bool) -> io::Result<()> {
        const IPPROTO_TCP: i32 = 6;
        let set = |level, name, value: i32| {
            // SAFETY: an int that lives through the call, and its size.
            // The caller's socket keeps `fd` open.
            let r = unsafe { setsockopt(fd, level, name, (&raw const value).cast(), 4) };
            if r == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        if on {
            for (name, value) in names::TCP.into_iter().zip(super::TIMES) {
                set(IPPROTO_TCP, name, value)?;
            }
        }
        set(names::SOL_SOCKET, names::SO_KEEPALIVE, on.into())
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    pub fn keep_alive(_fd: i32, _on: bool) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod sys {
    use std::io;
    use std::net::TcpStream;
    use std::os::windows::io::AsRawSocket;

    /// `WSAPOLLFD` (`<winsock2.h>`).
    #[repr(C)]
    struct PollFd {
        fd: usize,
        events: i16,
        revents: i16,
    }

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(fds: *mut PollFd, n: u32, timeout: i32) -> i32;
        fn setsockopt(fd: usize, level: i32, name: i32, value: *const u8, len: i32) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CancelIoEx(file: usize, overlapped: *mut std::ffi::c_void) -> i32;
    }

    const POLLERR: i16 = 0x1;
    const POLLHUP: i16 = 0x2;
    const POLLRDNORM: i16 = 0x100;

    pub fn raw(s: &TcpStream) -> usize {
        // (A socket is a pointer's size.)
        s.as_raw_socket() as usize
    }

    /// Every read and write that waits on the socket, in any thread.
    pub fn end_waits(fd: usize) {
        // SAFETY: a socket is a file handle, kept open by the caller's
        // socket; no `OVERLAPPED` is named, so none is read.  (It fails
        // when nothing waits: nothing to end.)
        unsafe { CancelIoEx(fd, std::ptr::null_mut()) };
    }

    pub fn readable(fd: usize, most: i32) -> bool {
        let mut p = PollFd {
            fd,
            events: POLLRDNORM,
            revents: 0,
        };
        // SAFETY: one `WSAPOLLFD`, that lives through the call; it returns
        // after `most` ms at the latest.  The caller's socket keeps `fd`
        // open.
        unsafe { WSAPoll(&raw mut p, 1, most) > 0 }
    }

    pub fn hung_up(fd: usize) -> bool {
        let mut p = PollFd {
            fd,
            events: POLLRDNORM,
            revents: 0,
        };
        // SAFETY: one `WSAPOLLFD`, that lives through the call; it returns
        // at once (timeout 0).  The caller's socket keeps `fd` open.
        let n = unsafe { WSAPoll(&raw mut p, 1, 0) };
        n > 0 && p.revents & (POLLHUP | POLLERR) != 0
    }

    pub fn keep_alive(fd: usize, on: bool) -> io::Result<()> {
        const IPPROTO_TCP: i32 = 6;
        const SOL_SOCKET: i32 = 0xffff;
        const SO_KEEPALIVE: i32 = 8;
        /// `TCP_KEEPIDLE`, `TCP_KEEPINTVL`, `TCP_KEEPCNT` (Windows 10 1709).
        const TCP: [i32; 3] = [3, 17, 16];
        let set = |level, name, value: i32| {
            // SAFETY: an int that lives through the call, and its size.
            // The caller's socket keeps `fd` open.
            let r = unsafe { setsockopt(fd, level, name, (&raw const value).cast(), 4) };
            if r == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        if on {
            for (name, value) in TCP.into_iter().zip(super::TIMES) {
                set(IPPROTO_TCP, name, value)?;
            }
        }
        set(SOL_SOCKET, SO_KEEPALIVE, on.into())
    }
}

#[cfg(not(any(unix, windows)))]
mod sys {
    use std::io;
    use std::net::TcpStream;

    pub fn raw(_: &TcpStream) {}

    pub fn end_waits((): ()) {}

    pub fn readable((): (), _most: i32) -> bool {
        false
    }

    pub fn hung_up((): ()) -> bool {
        false
    }

    pub fn keep_alive((): (), _on: bool) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple"
))]
const TIMES: [i32; 3] = [KEEPALIVE_IDLE, KEEPALIVE_EVERY, KEEPALIVE_PROBES];

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (a, l.accept().unwrap().0)
    }

    fn soon(what: &str, f: impl Fn() -> bool) {
        let t0 = Instant::now();
        while !f() {
            assert!(t0.elapsed() < Duration::from_secs(10), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_closed_peer_is_seen() {
        let (client, server) = pair();
        assert!(!hung_up(&server));
        drop(client);
        soon("a close", || hung_up(&server));
    }

    #[test]
    fn a_closed_peer_is_seen_behind_its_unread_bytes() {
        let (mut client, mut server) = pair();
        client.write_all(b"more").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!hung_up(&server), "bytes waiting are no close");
        drop(client);
        soon("a close behind bytes", || hung_up(&server));
        let mut got = Vec::new();
        server.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"more", "nothing was taken from the socket");
    }

    #[test]
    fn keepalive_goes_on_and_off() {
        let (_client, server) = pair();
        keep_alive(&server, true).unwrap();
        keep_alive(&server, false).unwrap();
        assert!(!hung_up(&server));
    }

    /// Another thread's read ends, whether it waits already or is about
    /// to (no pause: either), on the socket itself or on a clone.
    #[test]
    #[cfg_attr(target_os = "wasi", ignore)]
    fn a_waiting_read_is_ended() {
        for round in 0..60 {
            let (_client, server) = pair();
            let mut reader = server.try_clone().unwrap();
            let closer = if round % 2 == 0 {
                reader.try_clone().unwrap()
            } else {
                server
            };
            let (tell, told) = std::sync::mpsc::channel();
            let t = std::thread::spawn(move || {
                tell.send(None).unwrap();
                let first = reader.read(&mut [0; 8]);
                tell.send(Some((first, reader.read(&mut [0; 8])))).unwrap();
            });
            assert!(told.recv().unwrap().is_none());
            if round % 3 != 0 {
                std::thread::sleep(Duration::from_millis(round % 20));
            }
            shutdown_waking(&closer).unwrap();
            let (first, then) = told
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("round {round}: the read still waits"))
                .unwrap();
            assert!(!matches!(first, Ok(1..)), "{first:?}");
            assert!(matches!(then, Ok(0)), "after {first:?}: {then:?}");
            t.join().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_unix_sockets_closed_peer_is_seen() {
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!hung_up_local(&server));
        drop(client);
        soon("a close", || hung_up_local(&server));
    }
}
