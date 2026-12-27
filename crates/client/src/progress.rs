// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

//! How far a connection being made came: what tells a name that is not
//! known from a server that is down, a certificate refused and a wrong
//! password, whatever the error says.

use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

/// What a connection being made is at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Step {
    /// Looking the host's name up.
    Name,
    /// The TCP connection.
    Network,
    /// The TLS handshake.
    Tls,
    /// The first words of the protocol, before an answer to them.
    Protocol,
    /// The login: the server answered.
    Login,
}

/// The step a connection is at, or failed at ([`crate::Config::progress`]).
#[derive(Debug, Default)]
pub struct Progress(AtomicU8);

impl Progress {
    /// Now at `step`.
    pub fn at(&self, step: Step) {
        self.0.store(step as u8, Relaxed);
    }

    /// The last step begun.
    pub fn step(&self) -> Step {
        match self.0.load(Relaxed) {
            0 => Step::Name,
            1 => Step::Network,
            2 => Step::Tls,
            3 => Step::Protocol,
            _ => Step::Login,
        }
    }
}

/// `step` noted where somebody asked for it.
pub(crate) fn note(p: Option<&std::sync::Arc<Progress>>, step: Step) {
    if let Some(p) = p {
        p.at(step);
    }
}
