// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What an administrator writes for the bridge: where it listens, and the
//! sources it opens — no other, whoever asks for what.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;

/// The configuration.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Where it listens.
    pub listen: SocketAddr,
    /// Its certificate (PEM) and the key of it.
    pub tls: Option<(PathBuf, PathBuf)>,
    /// Connections at a time.
    pub connections: usize,
    /// The driver manager's library, where it is not the system's.
    pub manager: Option<String>,
    /// The sources, by name.
    pub sources: BTreeMap<String, Source>,
}

/// A source.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Source {
    /// Its connection string.
    pub connection: String,
    /// Whether its driver reads a value in braces as ODBC says (`;` within
    /// is a character of it).  Not all do.
    pub braces: bool,
}

impl Config {
    /// Reads `text`: lines `name = value`, first the bridge's own, then
    /// each source's under `[its name]`; `#` begins a comment line.
    pub fn read(text: &str) -> Result<Config, String> {
        let mut c = Config {
            listen: ([127, 0, 0, 1], nucleus_odbc_fdw::wire::PORT).into(),
            tls: None,
            connections: 100,
            manager: None,
            sources: BTreeMap::new(),
        };
        let (mut cert, mut key) = (None, None);
        let mut source: Option<String> = None;
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            let wrong = |what: &str| format!("line {}: {what}", i + 1);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                let name = name.trim().to_string();
                if name.is_empty() || c.sources.insert(name.clone(), Source::default()).is_some() {
                    return Err(wrong("a source without a name, or a second of one name"));
                }
                source = Some(name);
                continue;
            }
            // (A value may have `=` in it.)
            let (k, v) = line
                .split_once('=')
                .map(|(k, v)| (k.trim(), v.trim()))
                .ok_or_else(|| wrong("neither `name = value` nor `[source]`"))?;
            let of = source.as_ref().and_then(|s| c.sources.get_mut(s));
            match (of, k) {
                (Some(s), "braces") => {
                    s.braces = match v {
                        "yes" => true,
                        "no" => false,
                        _ => return Err(wrong("braces: yes or no")),
                    }
                }
                (Some(s), "connection") => {
                    // (The driver manager reads a string as a list; who logs
                    // in is said by who connects.)
                    let of = format!(";{}", v.to_ascii_lowercase().replace(' ', ""));
                    if [";pwd=", ";password="].iter().any(|p| of.contains(p)) {
                        return Err(wrong(
                            "a password here would let in whoever reaches the bridge: it \
                             belongs in a secret of the user mapping",
                        ));
                    }
                    s.connection = v.to_string();
                }
                (None, "listen") => {
                    c.listen = v.parse().map_err(|_| wrong("listen: not address:port"))?;
                }
                (None, "tls-cert") => cert = Some(PathBuf::from(v)),
                (None, "tls-key") => key = Some(PathBuf::from(v)),
                (None, "connections") => {
                    c.connections = (v.parse().ok())
                        .filter(|n| (1..=10_000).contains(n))
                        .ok_or_else(|| wrong("connections: 1 to 10000"))?;
                }
                (None, "driver-manager") => c.manager = Some(v.to_string()),
                _ => return Err(wrong(&format!("\"{k}\" is not known here"))),
            }
        }
        c.tls = match (cert, key) {
            (Some(c), Some(k)) => Some((c, k)),
            (None, None) => None,
            _ => return Err("tls-cert and tls-key go together".into()),
        };
        if c.tls.is_none() && !c.listen.ip().is_loopback() {
            return Err(format!(
                "listen = {}: beyond this machine the bridge needs a certificate (tls-cert, \
                 tls-key): passwords go through it",
                c.listen
            ));
        }
        if let Some((n, _)) = c.sources.iter().find(|(_, s)| s.connection.is_empty()) {
            return Err(format!("source [{n}] has no `connection = …`"));
        }
        if c.sources.is_empty() {
            return Err("no source: [name], and `connection = DRIVER={…};…` under it".into());
        }
        Ok(c)
    }
}

/// The source's connection string, for `user` with `password`; an error
/// says why not.
///
/// The two are of who connects, and go into a list of options: a `;` in
/// them would begin another, for a driver that does not know braces (it
/// could name a file to write, a library to load).
pub fn login(source: &Source, user: &str, password: &str) -> Result<String, &'static str> {
    let value = |s: &str| {
        if s.contains('\0') {
            return Err("a user or password with a NUL");
        }
        if !s.contains([';', '{', '}']) && s.trim() == s {
            return Ok(s.to_string());
        }
        if !source.braces {
            return Err(
                "the user or password has a `;`, a brace, or a blank at an end: \
                        where the source's driver reads values in braces, the bridge's \
                        configuration says `braces = yes`",
            );
        }
        // (In braces a value ends at a `}` that is not doubled.)
        Ok(format!("{{{}}}", s.replace('}', "}}")))
    };
    Ok(format!(
        "{};UID={};PWD={}",
        source.connection.trim_end_matches(';'),
        value(user)?,
        value(password)?
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_an_administrator_writes() {
        let c = Config::read(
            "# the bridge\nlisten = [::1]:7000\nconnections = 5\n\n[erp]\n\
             connection = DRIVER={Oracle 23};DBQ=//db:1521/ERP\n[ old ]\nconnection=DSN=old",
        )
        .unwrap();
        assert_eq!(c.listen, "[::1]:7000".parse().unwrap());
        assert_eq!(c.connections, 5);
        assert_eq!(
            c.sources["erp"].connection,
            "DRIVER={Oracle 23};DBQ=//db:1521/ERP"
        );
        assert_eq!(c.sources["old"].connection, "DSN=old");
        for (wrong, why) in [
            ("", "no source"),
            ("[a]", "no `connection"),
            ("[a]\nconnection = DSN=a\n[a]", "second"),
            ("[a]\nconnection = DSN=a; PWD = x", "secret"),
            ("[a]\nlisten = 127.0.0.1:1\nconnection = DSN=a", "not known"),
            ("listen = 0.0.0.0:1\n[a]\nconnection = DSN=a", "certificate"),
            ("tls-cert = x\n[a]\nconnection = DSN=a", "together"),
            ("connections = 0", "10000"),
            ("nonsense", "neither"),
        ] {
            let e = Config::read(wrong).unwrap_err();
            assert!(e.contains(why), "{wrong}: {e}");
        }
    }

    #[test]
    fn a_login_adds_nothing_else() {
        let mut s = Source {
            connection: "DSN=a;".into(),
            braces: false,
        };
        assert_eq!(login(&s, "me", "a=b").unwrap(), "DSN=a;UID=me;PWD=a=b");
        for evil in ["x;SERVER=evil", "{x", "x}", " x", "a\0b"] {
            assert!(login(&s, "me", evil).is_err(), "{evil:?}");
            assert!(login(&s, evil, "x").is_err(), "{evil:?}");
        }
        s.braces = true;
        assert_eq!(
            login(&s, "me", "x};SERVER=evil;{").unwrap(),
            "DSN=a;UID=me;PWD={x}};SERVER=evil;{}"
        );
        assert!(login(&s, "me", "a\0b").is_err());
    }
}
