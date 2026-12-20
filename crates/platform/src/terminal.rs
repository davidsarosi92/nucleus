// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! The terminal: a password asked for, read without its echo — as psql
//! asks for one when the server refuses to log in without it.

use std::io::{self, BufRead, IsTerminal, Write};

/// Asks for a password: `prompt` on standard error, then a line read from
/// standard input with the terminal's echo off.  `None` where standard
/// input is no terminal (a pipe or a file: no one there to ask).
pub fn read_password(prompt: &str) -> io::Result<Option<String>> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Ok(None);
    }
    let mut err = io::stderr();
    write!(err, "{prompt}")?;
    err.flush()?;
    let mut line = String::new();
    let read = {
        let _quiet = EchoOff::new();
        stdin.lock().read_line(&mut line)
    };
    // The Enter typed was not echoed either.
    writeln!(err)?;
    read?;
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
}

/// The terminal's echo off while it lives; as it was again when dropped.
/// Nothing where the terminal's modes cannot be read.
struct EchoOff {
    saved: Option<sys::Modes>,
}

impl EchoOff {
    fn new() -> Self {
        let saved = sys::get().filter(|m| sys::set(&sys::without_echo(m)));
        Self { saved }
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        if let Some(m) = &self.saved {
            sys::set(m);
        }
    }
}

/// POSIX termios: `ECHO` cleared in `c_lflag`, the fourth field.
/// `struct termios` is read whole into a buffer larger than it (Linux's
/// is 60 bytes, Apple's 72), so no field but that one is spelled out:
/// `tcflag_t` is `unsigned long` on Apple's systems and `unsigned int`
/// elsewhere (Linux's libcs, the BSDs), so `c_lflag` is word 3 of either.
/// `ECHO` is 0o10 on all of them; `TCSANOW` 0.
#[cfg(unix)]
#[allow(unsafe_code)]
mod sys {
    use std::os::fd::AsRawFd;

    #[cfg(target_vendor = "apple")]
    type Word = u64;
    #[cfg(not(target_vendor = "apple"))]
    type Word = u32;

    pub type Modes = [Word; 256 / std::mem::size_of::<Word>()];

    const ECHO: Word = 0o10;
    const TCSANOW: i32 = 0;

    unsafe extern "C" {
        fn tcgetattr(fd: i32, termios: *mut Word) -> i32;
        fn tcsetattr(fd: i32, action: i32, termios: *const Word) -> i32;
    }

    pub fn get() -> Option<Modes> {
        let mut m: Modes = [0; 256 / std::mem::size_of::<Word>()];
        // SAFETY: standard input's descriptor, open for the process's
        // life; `m` is larger than `struct termios` and aligned for it.
        (unsafe { tcgetattr(std::io::stdin().as_raw_fd(), m.as_mut_ptr()) } == 0).then_some(m)
    }

    pub fn set(m: &Modes) -> bool {
        // SAFETY: as in `get`; `m` holds a `struct termios` that
        // `tcgetattr` filled.
        unsafe { tcsetattr(std::io::stdin().as_raw_fd(), TCSANOW, m.as_ptr()) == 0 }
    }

    pub fn without_echo(m: &Modes) -> Modes {
        let mut quiet = *m;
        quiet[3] &= !ECHO;
        quiet
    }
}

/// Windows: `ENABLE_ECHO_INPUT` cleared in the console's input mode.
#[cfg(windows)]
#[allow(unsafe_code)]
mod sys {
    use std::os::windows::io::AsRawHandle;

    pub type Modes = u32;

    const ENABLE_ECHO_INPUT: u32 = 0x0004;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleMode(console: *mut std::ffi::c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(console: *mut std::ffi::c_void, mode: u32) -> i32;
    }

    pub fn get() -> Option<Modes> {
        let mut mode = 0u32;
        // SAFETY: standard input's handle, open for the process's life,
        // and a u32 that lives through the call.
        (unsafe { GetConsoleMode(std::io::stdin().as_raw_handle(), &raw mut mode) } != 0)
            .then_some(mode)
    }

    pub fn set(m: &Modes) -> bool {
        // SAFETY: as in `get`.
        unsafe { SetConsoleMode(std::io::stdin().as_raw_handle(), *m) != 0 }
    }

    pub fn without_echo(m: &Modes) -> Modes {
        m & !ENABLE_ECHO_INPUT
    }
}

/// Elsewhere (WASI): no terminal modes to change; the line is echoed.
#[cfg(not(any(unix, windows)))]
mod sys {
    pub type Modes = ();

    pub fn get() -> Option<Modes> {
        None
    }

    pub fn set(_: &Modes) -> bool {
        false
    }

    pub fn without_echo(_: &Modes) -> Modes {}
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The terminal's echo as stty(1) reports it — read apart from the
    /// layout `sys` assumes, so a wrong field would show; `None` without
    /// stty.
    fn stty_echo() -> Option<bool> {
        // Its standard input this one's: the terminal (output() would give
        // it none).
        let out = std::process::Command::new("stty")
            .arg("-a")
            .stdin(std::process::Stdio::inherit())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let words: Vec<&str> = text.split_whitespace().collect();
        if words.contains(&"-echo") {
            Some(false)
        } else if words.contains(&"echo") {
            Some(true)
        } else {
            None
        }
    }

    /// On a pseudo-terminal: the echo off while the guard lives and back
    /// after it, the rest of the modes untouched.  Skipped where the
    /// tests' standard input is no terminal (CI, a pipe).
    #[test]
    fn echo_off_and_back() {
        let Some(before) = sys::get() else { return };
        let echo_before = stty_echo();
        {
            let guard = EchoOff::new();
            assert!(guard.saved.is_some());
            let during = sys::get().unwrap();
            assert_eq!(sys::without_echo(&before), during);
            if echo_before == Some(true) {
                assert_eq!(stty_echo(), Some(false), "stty sees the echo still on");
            }
        }
        assert_eq!(sys::get().unwrap(), before);
        assert_eq!(stty_echo(), echo_before);
    }

    #[test]
    fn no_terminal_no_question() {
        if !io::stdin().is_terminal() {
            assert_eq!(read_password("password: ").unwrap(), None);
        }
    }
}
