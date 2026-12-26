// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! SQL tokens.

use crate::error::{Error, Result};

/// A token.
#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    /// An unquoted identifier or keyword, lowercased.
    Word(String),
    /// A `"quoted"` identifier, case kept.
    Quoted(String),
    /// A `'string'` literal.
    Str(String),
    /// A number literal, as written.
    Number(String),
    /// `$n`.
    Param(usize),
    /// Punctuation or an operator: `( ) [ ] , ; . * + - / % = <> != < <= >
    /// >= || :: : ~ ~* !~ !~*`.
    Op(&'static str),
    /// Any other operator (`<->`, `@>`): one a module or `ALTER TYPE …
    /// ADD OPERATOR` brings; the grammar has one place for them.
    UserOp(String),
}

impl Token {
    /// Whether this is the keyword `kw` (lowercase).
    pub fn is(&self, kw: &str) -> bool {
        matches!(self, Token::Word(w) if w == kw)
    }
}

/// The characters operators are made of (PostgreSQL's).
const OP_CHARS: &[u8] = b"+-*/<>=~!@#%^&|`?";

/// Longest first, so `<=` is not read as `<` `=`.
const OPS: &[&str] = &[
    "!~*", "<>", "!~", "!=", "~*", "<=", ">=", "||", "::", ":=", ":", "(", ")", "[", "]", ",", ";",
    "..", ".", "*", "+", "-", "/", "%", "=", "<", ">", "~", "{", "}", "=>",
];

/// The body of an `E'…'` string from just after its opening quote: C-style
/// backslash escapes.  Returns the string and the index after the closing
/// quote.
fn escape_string(sql: &str, mut i: usize) -> Result<(String, usize)> {
    let b = sql.as_bytes();
    let mut s = String::new();
    loop {
        let Some(c) = sql[i..].chars().next() else {
            return Err(Error::syntax("unterminated string literal"));
        };
        match c {
            '\'' if b.get(i + 1) == Some(&b'\'') => {
                s.push('\'');
                i += 2;
            }
            '\'' => return Ok((s, i + 1)),
            '\\' => {
                let e = sql[i + 1..]
                    .chars()
                    .next()
                    .ok_or_else(|| Error::syntax("unterminated string literal"))?;
                i += 1 + e.len_utf8();
                s.push(match e {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    other => other,
                });
            }
            c => {
                s.push(c);
                i += c.len_utf8();
            }
        }
    }
}

/// The end of the delimiter (`$$`, `$tag$`) that begins at `i`, a `$`, if
/// one does: a tag is a name without a `$`.
fn dollar_delimiter(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while let Some(&c) = b.get(j) {
        match c {
            b'$' => return Some(j + 1),
            b'0'..=b'9' if j > i + 1 => {}
            c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {}
            _ => return None,
        }
        j += 1;
    }
    None
}

/// Whether what `text` holds so far ends its last statement: a `;` is its
/// last token — not one inside a string, a quoted name, a `$$ … $$` or a
/// comment (a script's reader asks, line by line).  Text no statement
/// could begin with is complete at a `;` that ends it: running it says
/// what is wrong.
pub fn ends_statement(text: &str) -> bool {
    match tokenize(text) {
        Ok(toks) => match toks.last() {
            Some((t, _)) => *t == Token::Op(";"),
            None => false,
        },
        Err(e) => !e.message.starts_with("unterminated") && text.trim_end().ends_with(';'),
    }
}

/// Splits `sql` into tokens, each with its byte offset.
pub fn tokenize(sql: &str) -> Result<Vec<(Token, usize)>> {
    Ok(tokenize_spans(sql)?
        .into_iter()
        .map(|(t, span)| (t, span.start))
        .collect())
}

/// The same, each token with the bytes it spans.
pub fn tokenize_spans(sql: &str) -> Result<Vec<(Token, std::ops::Range<usize>)>> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut ends = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let before = out.len();
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if sql[i..].starts_with("--") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if sql[i..].starts_with("/*") {
            let end = sql[i + 2..]
                .find("*/")
                .ok_or_else(|| Error::syntax("unterminated /* comment"))?;
            i += end + 4;
        } else if (c == b'e' || c == b'E') && b.get(i + 1) == Some(&b'\'') {
            let (s, end) = escape_string(sql, i + 2)?;
            out.push((Token::Str(s), i));
            i = end;
        } else if c == b'\'' {
            let start = i;
            let mut s = String::new();
            i += 1;
            loop {
                match sql[i..].find('\'') {
                    None => return Err(Error::syntax("unterminated string literal")),
                    Some(j) => {
                        s.push_str(&sql[i..i + j]);
                        i += j + 1;
                        if b.get(i) == Some(&b'\'') {
                            s.push('\'');
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            out.push((Token::Str(s), start));
        } else if c == b'"' {
            let start = i;
            let mut s = String::new();
            i += 1;
            loop {
                match sql[i..].find('"') {
                    None => return Err(Error::syntax("unterminated quoted identifier")),
                    Some(j) => {
                        s.push_str(&sql[i..i + j]);
                        i += j + 1;
                        if b.get(i) == Some(&b'"') {
                            s.push('"');
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            // (What sets a schema off from a name inside the engine.)
            if s.contains(crate::schemas::SEPARATOR) {
                return Err(Error::invalid_name(
                    "an identifier cannot contain the character U+001F",
                ));
            }
            out.push((Token::Quoted(s), start));
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            // (`1..10`, PL/pgSQL's range, is two numbers.)
            if i < b.len() && b[i] == b'.' && b.get(i + 1) != Some(&b'.') {
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                let mut j = i + 1;
                if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
                    j += 1;
                }
                if j < b.len() && b[j].is_ascii_digit() {
                    i = j;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            out.push((Token::Number(sql[start..i].to_string()), start));
        } else if c == b'$' && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
            let start = i;
            i += 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            let n = sql[start + 1..i]
                .parse()
                .map_err(|_| Error::syntax("bad parameter number"))?;
            out.push((Token::Param(n), start));
        } else if c == b'$'
            && let Some(body) = dollar_delimiter(b, i)
        {
            // `$$ … $$`, `$tag$ … $tag$`: the text between, as it is.
            let start = i;
            let end = sql[body..].find(&sql[i..body]).ok_or_else(|| {
                Error::syntax(format!(
                    "unterminated dollar-quoted string at or near \"{}\"",
                    &sql[i..body]
                ))
            })?;
            out.push((Token::Str(sql[body..body + end].to_string()), start));
            i = body + end + (body - start);
        } else if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let start = i;
            while i < b.len()
                && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80)
            {
                i += 1;
            }
            out.push((Token::Word(sql[start..i].to_lowercase()), start));
        } else if OP_CHARS.contains(&c) {
            // PostgreSQL's rule: the longest run of operator characters —
            // not into a comment — and a run of more than one does not end
            // in + or - unless it holds one of ~ ! @ # % ^ & | ` ?.
            let mut end = i;
            while end < b.len() && OP_CHARS.contains(&b[end]) {
                if end > i && (sql[end..].starts_with("--") || sql[end..].starts_with("/*")) {
                    break;
                }
                end += 1;
            }
            let special = |s: &str| s.bytes().any(|x| b"~!@#%^&|`?".contains(&x));
            while end - i > 1 && matches!(b[end - 1], b'+' | b'-') && !special(&sql[i..end]) {
                end -= 1;
            }
            let run = &sql[i..end];
            match OPS.iter().find(|op| **op == run) {
                Some(op) => out.push((Token::Op(if *op == "!=" { "<>" } else { op }), i)),
                None => out.push((Token::UserOp(run.to_string()), i)),
            }
            i = end;
        } else if let Some(op) = OPS.iter().find(|op| sql[i..].starts_with(**op)) {
            out.push((Token::Op(op), i));
            i += op.len();
        } else {
            let ch = sql[i..].chars().next().unwrap_or('?');
            return Err(Error::syntax(format!(
                "unexpected character {ch:?} at position {}",
                i + 1
            )));
        }
        if out.len() > before {
            ends.push(i);
        }
    }
    Ok(out
        .into_iter()
        .zip(ends)
        .map(|((t, start), end)| (t, start..end))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<Token> {
        tokenize(s).unwrap().into_iter().map(|(t, _)| t).collect()
    }

    #[test]
    fn basics() {
        assert_eq!(
            toks("SELECT a, \"B c\" FROM t WHERE x <= 1.5e3 AND y != 'it''s' -- comment\n;"),
            vec![
                Token::Word("select".into()),
                Token::Word("a".into()),
                Token::Op(","),
                Token::Quoted("B c".into()),
                Token::Word("from".into()),
                Token::Word("t".into()),
                Token::Word("where".into()),
                Token::Word("x".into()),
                Token::Op("<="),
                Token::Number("1.5e3".into()),
                Token::Word("and".into()),
                Token::Word("y".into()),
                Token::Op("<>"),
                Token::Str("it's".into()),
                Token::Op(";"),
            ]
        );
        assert_eq!(
            toks("$1::text || .5 /* c */ >"),
            vec![
                Token::Param(1),
                Token::Op("::"),
                Token::Word("text".into()),
                Token::Op("||"),
                Token::Number(".5".into()),
                Token::Op(">"),
            ]
        );
        let n = |t: &str| Token::Number(t.into());
        assert_eq!(toks("1..10"), [n("1"), Token::Op(".."), n("10")]);
        assert_eq!(toks("1. .5"), [n("1."), n(".5")]);
        assert!(tokenize("'open").is_err());
        // Dollar-quoted strings: nothing inside is read; a tag's text may
        // hold another's; `$1` is a parameter, `a$$` a name.
        let s = |t: &str| Token::Str(t.into());
        assert_eq!(toks("$$it's; -- $1 /*$$"), [s("it's; -- $1 /*")]);
        assert_eq!(toks("$$$$"), [s("")]);
        assert_eq!(toks("$f$ $$a$$ $F$ $g $f$"), [s(" $$a$$ $F$ $g ")]);
        assert_eq!(toks("$é_1$x\ny$é_1$"), [s("x\ny")]);
        assert_eq!(toks("$1$$a$$"), [Token::Param(1), s("a")]);
        assert_eq!(toks("a$$"), [Token::Word("a$$".into())]);
        assert!(tokenize("$$open$").is_err());
        assert!(tokenize("$f$open$$").is_err());
        assert!(tokenize("$ 1").is_err());
        assert!(ends_statement("SELECT 1; -- done;"));
        assert!(ends_statement("SELECT $$;$$;"));
        assert!(ends_statement("SELECT \\;"));
        for open in [
            "SELECT 1 -- ;",
            "SELECT $$a;",
            "SELECT 'a;",
            "SELECT /* a;",
            "SELECT \"a;",
            "",
        ] {
            assert!(!ends_statement(open), "{open}");
        }
        assert!(tokenize("a \\ b").is_err());
        // A graph pattern's quantifier.
        assert_eq!(tokenize("{1,3}").unwrap()[0].0, Token::Op("{"));
    }
}

#[cfg(test)]
mod operator_tests {
    use super::*;

    fn ops(sql: &str) -> Vec<String> {
        tokenize(sql)
            .unwrap()
            .into_iter()
            .filter_map(|(t, _)| match t {
                Token::Op(o) => Some(o.to_string()),
                Token::UserOp(o) => Some(format!("user {o}")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn operators_as_postgresql_reads_them() {
        assert_eq!(ops("a=-1"), ["=", "-"]);
        assert_eq!(ops("a<>-1"), ["<>", "-"]);
        assert_eq!(ops("a*-1"), ["*", "-"]);
        assert_eq!(ops("a<-1"), ["<", "-"]);
        assert_eq!(ops("a!=b"), ["<>"]);
        assert_eq!(ops("a<->b"), ["user <->"]);
        assert_eq!(ops("a@>b"), ["user @>"]);
        assert_eq!(ops("a@-b"), ["user @-"]);
        assert_eq!(ops("a<=>b"), ["user <=>"]);
        assert_eq!(ops("a !~* b"), ["!~*"]);
        assert_eq!(ops("a--comment"), Vec::<String>::new());
        assert_eq!(ops("a+/*c*/b"), ["+"]);
    }
}
