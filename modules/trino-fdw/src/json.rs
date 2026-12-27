// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Trino's answers: JSON, read where it stands.  A number keeps its
//! digits (a `double` through another's hands may lose the last), and an
//! array or an object its text.

use nucleus_sql::ext::{Error, Result};

/// The most arrays and objects within one another.
const DEEPEST: usize = 128;

/// A piece of JSON: its text, checked, no blanks around it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Json<'a>(pub &'a str);

fn malformed() -> Error {
    Error::with_state("08P01", "Trino: an answer that is not of its protocol")
}

struct Reader<'a> {
    all: &'a str,
    at: usize,
}

impl<'a> Reader<'a> {
    fn peek(&self) -> Option<u8> {
        self.all.as_bytes().get(self.at).copied()
    }

    fn blanks(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn take(&mut self, b: u8) -> bool {
        self.blanks();
        let is = self.peek() == Some(b);
        self.at += usize::from(is);
        is
    }

    fn expect(&mut self, b: u8) -> Result<()> {
        self.take(b).then_some(()).ok_or_else(malformed)
    }

    /// Past one value: its text.
    fn value(&mut self, deep: usize) -> Result<Json<'a>> {
        self.blanks();
        let from = self.at;
        match self.peek().ok_or_else(malformed)? {
            b'"' => self.string()?,
            open @ (b'[' | b'{') => {
                if deep == DEEPEST {
                    return Err(malformed());
                }
                self.at += 1;
                let close = if open == b'[' { b']' } else { b'}' };
                if !self.take(close) {
                    loop {
                        if open == b'{' {
                            self.blanks();
                            self.string()?;
                            self.expect(b':')?;
                        }
                        self.value(deep + 1)?;
                        if self.take(close) {
                            break;
                        }
                        self.expect(b',')?;
                    }
                }
            }
            _ => {
                while matches!(
                    self.peek(),
                    Some(b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'+' | b'.')
                ) {
                    self.at += 1;
                }
                let word = &self.all[from..self.at];
                let number = word.starts_with(|c: char| c == '-' || c.is_ascii_digit());
                if !number && !matches!(word, "null" | "true" | "false") {
                    return Err(malformed());
                }
            }
        }
        Ok(Json(&self.all[from..self.at]))
    }

    fn string(&mut self) -> Result<()> {
        self.expect(b'"')?;
        loop {
            match self.peek().ok_or_else(malformed)? {
                b'"' => break,
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        Ok(())
    }
}

impl<'a> Json<'a> {
    /// The whole of `b`.
    pub fn of(b: &'a [u8]) -> Result<Json<'a>> {
        let all = std::str::from_utf8(b).map_err(|_| malformed())?;
        let mut r = Reader { all, at: 0 };
        let j = r.value(0)?;
        r.blanks();
        (r.at == all.len()).then_some(j).ok_or_else(malformed)
    }

    /// An object's member; `None`: it has none, or `null`.
    pub fn get(&self, name: &str) -> Result<Option<Json<'a>>> {
        let mut r = Reader { all: self.0, at: 0 };
        r.expect(b'{')?;
        if r.take(b'}') {
            return Ok(None);
        }
        loop {
            let key = r.value(0)?;
            r.expect(b':')?;
            let v = r.value(0)?;
            if key.text()?.as_deref() == Some(name) {
                return Ok((v.0 != "null").then_some(v));
            }
            if r.take(b'}') {
                return Ok(None);
            }
            r.expect(b',')?;
        }
    }

    /// An array's elements.
    pub fn elements(&self) -> Result<Vec<Json<'a>>> {
        let mut r = Reader { all: self.0, at: 0 };
        let mut out = Vec::new();
        r.expect(b'[')?;
        if r.take(b']') {
            return Ok(out);
        }
        loop {
            out.push(r.value(0)?);
            if r.take(b']') {
                return Ok(out);
            }
            r.expect(b',')?;
        }
    }

    /// A string's characters, another value's text; `None`: `null`.
    pub fn text(&self) -> Result<Option<String>> {
        let Some(s) = self.0.strip_prefix('"') else {
            return Ok((self.0 != "null").then(|| self.0.to_string()));
        };
        let s = s.strip_suffix('"').ok_or_else(malformed)?;
        if !s.contains('\\') {
            return Ok(Some(s.to_string()));
        }
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some((before, after)) = rest.split_once('\\') {
            out.push_str(before);
            let c = after.chars().next().ok_or_else(malformed)?;
            rest = &after[c.len_utf8()..];
            out.push(match c {
                '"' | '\\' | '/' => c,
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => {
                    let hex = |s: &str| u32::from_str_radix(s.get(..4)?, 16).ok();
                    let mut n = hex(rest).ok_or_else(malformed)?;
                    rest = &rest[4..];
                    if (0xd800..0xdc00).contains(&n) {
                        let low = (rest.strip_prefix("\\u").and_then(hex))
                            .filter(|l| (0xdc00..0xe000).contains(l))
                            .ok_or_else(malformed)?;
                        rest = &rest[6..];
                        n = 0x10000 + ((n - 0xd800) << 10) + (low - 0xdc00);
                    }
                    char::from_u32(n).ok_or_else(malformed)?
                }
                _ => return Err(malformed()),
            });
        }
        out.push_str(rest);
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_where_it_stands() {
        let j = Json::of(
            br#" {"a" : [1.50, "x\"]\u00e1\ud83e\udd80\n", null, {"b":[[]]}], "c":null, "d":{} } "#,
        )
        .unwrap();
        let a = j.get("a").unwrap().unwrap().elements().unwrap();
        assert_eq!(a[0].text().unwrap().unwrap(), "1.50");
        assert_eq!(a[1].text().unwrap().unwrap(), "x\"]á🦀\n");
        assert_eq!(a[2].text().unwrap(), None);
        assert_eq!(a[3].0, r#"{"b":[[]]}"#);
        assert_eq!(j.get("c").unwrap(), None);
        assert_eq!(j.get("d").unwrap().unwrap().get("e").unwrap(), None);
    }

    #[test]
    fn anything_else_is_an_error() {
        for bad in [
            "", "[", "[1", "[1,]", "{\"a\"}", "{\"a\":1", "\"", "\"\\", "[1] 2", "nul", "{1:2}",
            "[1 2]",
        ] {
            assert!(Json::of(bad.as_bytes()).is_err(), "{bad}");
        }
        for bad in [
            "\"\\u12\"",
            "\"\\ud800\"",
            "\"\\ud800\\u0041\"",
            "\"\\x\"",
            "\"\\udc00\"",
        ] {
            assert!(Json::of(bad.as_bytes()).unwrap().text().is_err(), "{bad}");
        }
        let deep = "[".repeat(100_000);
        assert!(Json::of(deep.as_bytes()).is_err());
    }
}
