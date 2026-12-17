// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `COPY`'s text format, read ("File Formats" in PostgreSQL's `COPY`
//! documentation, <https://www.postgresql.org/docs/current/sql-copy.html>):
//! a row a line, its columns separated by a tab, `\N` for NULL, and
//! backslash escapes for the bytes that would be read otherwise.

use super::{Error, Row};

/// One line of `COPY … TO STDOUT` in text format (its `\n` stripped or
/// not) as a row: each column's text, `None` for NULL.
pub fn parse_copy_text_line(line: &[u8]) -> Result<Row, Error> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut row = Vec::new();
    let mut field = Vec::new();
    // A field that is exactly `\N` is NULL; `\\N` is the text `\N`.
    let mut null = false;
    let mut raw_len = 0usize;
    let mut i = 0;
    let finish = |field: &mut Vec<u8>, null: bool, row: &mut Row| -> Result<(), Error> {
        let f = std::mem::take(field);
        row.push(if null {
            None
        } else {
            Some(
                String::from_utf8(f)
                    .map_err(|_| Error::Protocol("a COPY field that is not UTF-8".into()))?,
            )
        });
        Ok(())
    };
    while i < line.len() {
        let c = line[i];
        i += 1;
        match c {
            b'\t' => {
                finish(&mut field, null, &mut row)?;
                null = false;
                raw_len = 0;
                continue;
            }
            b'\\' => {
                let Some(&e) = line.get(i) else {
                    return Err(Error::Protocol("a COPY line ends in a backslash".into()));
                };
                i += 1;
                match e {
                    b'N' if raw_len == 0 && line.get(i).is_none_or(|&n| n == b'\t') => {
                        null = true;
                    }
                    b'b' => field.push(8),
                    b'f' => field.push(12),
                    b'n' => field.push(b'\n'),
                    b'r' => field.push(b'\r'),
                    b't' => field.push(b'\t'),
                    b'v' => field.push(11),
                    b'0'..=b'7' => {
                        let mut v = u32::from(e - b'0');
                        for _ in 0..2 {
                            match line.get(i) {
                                Some(&d @ b'0'..=b'7') => {
                                    v = v * 8 + u32::from(d - b'0');
                                    i += 1;
                                }
                                _ => break,
                            }
                        }
                        field.push(v as u8);
                    }
                    b'x' if line.get(i).is_some_and(u8::is_ascii_hexdigit) => {
                        let mut v = 0u32;
                        for _ in 0..2 {
                            match line.get(i).and_then(|&d| (d as char).to_digit(16)) {
                                Some(d) => {
                                    v = v * 16 + d;
                                    i += 1;
                                }
                                None => break,
                            }
                        }
                        field.push(v as u8);
                    }
                    other => field.push(other),
                }
                raw_len += 2;
                continue;
            }
            c => field.push(c),
        }
        raw_len += 1;
    }
    finish(&mut field, null, &mut row)?;
    Ok(row)
}

/// Splits `COPY`'s stream into lines, whatever the chunks it arrives in.
#[derive(Default)]
pub(crate) struct Lines {
    pending: Vec<u8>,
}

impl Lines {
    /// Feeds `chunk`, calling `line` for each line it completes.
    pub(crate) fn feed(
        &mut self,
        chunk: &[u8],
        mut line: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut rest = chunk;
        if !self.pending.is_empty() {
            match rest.iter().position(|&c| c == b'\n') {
                None => {
                    self.pending.extend_from_slice(rest);
                    return Ok(());
                }
                Some(n) => {
                    self.pending.extend_from_slice(&rest[..=n]);
                    let p = std::mem::take(&mut self.pending);
                    line(&p)?;
                    rest = &rest[n + 1..];
                }
            }
        }
        while let Some(n) = rest.iter().position(|&c| c == b'\n') {
            line(&rest[..=n])?;
            rest = &rest[n + 1..];
        }
        self.pending.extend_from_slice(rest);
        Ok(())
    }

    /// What is left: a last line without its `\n`, if any.
    pub(crate) fn finish(
        &mut self,
        mut line: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let p = std::mem::take(&mut self.pending);
        line(&p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn fields_nulls_and_escapes() {
        assert_eq!(
            parse_copy_text_line(b"1\tabc\t\\N\n").unwrap(),
            vec![s("1"), s("abc"), None]
        );
        assert_eq!(
            parse_copy_text_line(b"a\\tb\\nc\\\\d\t\\\\N\t\t").unwrap(),
            vec![s("a\tb\nc\\d"), s("\\N"), s(""), s("")]
        );
        assert_eq!(
            parse_copy_text_line(b"\\101\\x42\\7\\xg").unwrap(),
            vec![s("AB\u{7}xg")]
        );
        assert_eq!(parse_copy_text_line(b"").unwrap(), vec![s("")]);
        assert_eq!(parse_copy_text_line(b"\\N").unwrap(), vec![None]);
        // `\N` inside a field is the letter, not NULL.
        assert_eq!(parse_copy_text_line(b"x\\N").unwrap(), vec![s("xN")]);
        assert_eq!(
            parse_copy_text_line("é\tő\n".as_bytes()).unwrap(),
            vec![s("é"), s("ő")]
        );
        assert!(parse_copy_text_line(b"a\\").is_err());
    }

    #[test]
    fn lines_across_chunks() {
        let mut l = Lines::default();
        let mut got = Vec::new();
        for chunk in [&b"1\ta\n2\t"[..], b"b", b"\n3\tc\n", b"4\td"] {
            l.feed(chunk, |x| {
                got.push(x.to_vec());
                Ok(())
            })
            .unwrap();
        }
        l.finish(|x| {
            got.push(x.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            got,
            vec![
                b"1\ta\n".to_vec(),
                b"2\tb\n".to_vec(),
                b"3\tc\n".to_vec(),
                b"4\td".to_vec()
            ]
        );
    }
}
