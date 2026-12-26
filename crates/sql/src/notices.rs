// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Notices: what a statement says beside its result (`RAISE NOTICE` of
//! PL/pgSQL).  They are kept while it runs and handed to the front end with
//! its result ([`crate::session::Session::take_notices`]), those the
//! session's `client_min_messages` asks for.

use std::cell::RefCell;

use crate::error::Error;

/// How much it matters, the least first — in `client_min_messages`' order,
/// `INFO` apart: it is always said.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// `DEBUG`.
    Debug,
    /// `LOG`: for the server's log.
    Log,
    /// `NOTICE`.
    Notice,
    /// `WARNING`.
    Warning,
    /// `INFO`: asked for.
    Info,
}

impl Level {
    /// Its name.
    pub fn name(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Log => "LOG",
            Level::Notice => "NOTICE",
            Level::Warning => "WARNING",
            Level::Info => "INFO",
        }
    }

    /// The least level `client_min_messages = value` says (`None`: it is no
    /// value of it; `Some(None)`: none but `INFO`).
    #[allow(clippy::option_option)]
    pub fn least(value: &str) -> Option<Option<Level>> {
        Some(match value.to_ascii_lowercase().as_str() {
            "debug" | "debug1" | "debug2" | "debug3" | "debug4" | "debug5" => Some(Level::Debug),
            "log" => Some(Level::Log),
            "notice" | "info" => Some(Level::Notice),
            "warning" => Some(Level::Warning),
            "error" | "fatal" | "panic" => None,
            _ => return None,
        })
    }
}

/// A notice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// How much it matters.
    pub level: Level,
    /// What it says: as an error does, its SQLSTATE `00000` or `01000`
    /// unless given.
    pub says: Error,
}

/// The setting that says which a session is told.
pub const CLIENT_MIN_MESSAGES: &str = "client_min_messages";

/// The most kept of one statement, …
const MAX: usize = 10_000;
/// … and the most bytes of them: past either the rest is only counted.
const MAX_BYTES: usize = 4 << 20;

#[derive(Default)]
struct Kept {
    all: Vec<Notice>,
    bytes: usize,
    dropped: usize,
}

thread_local! {
    static KEPT: RefCell<Kept> = RefCell::new(Kept::default());
}

/// Says `says`, if the session asks for `level`.
pub fn send(level: Level, says: Error) {
    let asked = crate::access::current()
        .settings
        .get(CLIENT_MIN_MESSAGES)
        .and_then(|v| Level::least(v))
        .unwrap_or(Some(Level::Notice));
    if level != Level::Info && asked.is_none_or(|l| level < l) {
        return;
    }
    KEPT.with(|k| {
        let mut k = k.borrow_mut();
        let more = says.more.as_deref();
        let size = says.message.len()
            + says.hint.as_ref().map_or(0, String::len)
            + more.and_then(|m| m.detail.as_ref()).map_or(0, String::len);
        if k.all.len() >= MAX || k.bytes + size > MAX_BYTES {
            k.dropped += 1;
            return;
        }
        k.bytes += size;
        k.all.push(Notice { level, says });
    });
}

/// What was said on this thread since this was last called.
pub fn take() -> Vec<Notice> {
    KEPT.with(|k| {
        let k = std::mem::take(&mut *k.borrow_mut());
        let mut all = k.all;
        if k.dropped > 0 {
            all.push(Notice {
                level: Level::Warning,
                says: Error::with_state(
                    "01000",
                    format!("{} more notices of the statement are not shown", k.dropped),
                ),
            });
        }
        all
    })
}
