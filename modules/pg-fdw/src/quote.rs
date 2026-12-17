// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Quoting for the SQL sent to PostgreSQL: identifiers and literals, safe
//! with `standard_conforming_strings` on — which every session is pinned
//! to ([`crate::client::PINNED`]), so a backslash in a literal is itself.

/// `name` as a quoted identifier: `"…"`, each `"` doubled.  Always
/// quoted, so the name is taken exactly as given (case and all) and no
/// keyword or character can change the statement.  A NUL cannot be in a
/// statement at all ([`crate::client::Error::Argument`] when sent).
pub fn quote_ident(name: &str) -> String {
    let mut s = String::with_capacity(name.len() + 2);
    s.push('"');
    for c in name.chars() {
        if c == '"' {
            s.push('"');
        }
        s.push(c);
    }
    s.push('"');
    s
}

/// `schema.name`, both quoted.
pub fn quote_qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// `value` as a string literal: `'…'`, each `'` doubled.  With
/// `standard_conforming_strings` on, nothing else in it is special.
pub fn quote_literal(value: &str) -> String {
    let mut s = String::with_capacity(value.len() + 2);
    s.push('\'');
    for c in value.chars() {
        if c == '\'' {
            s.push('\'');
        }
        s.push(c);
    }
    s.push('\'');
    s
}

/// [`quote_literal`], or `NULL` for `None`.
pub fn quote_nullable(value: Option<&str>) -> String {
    value.map_or_else(|| "NULL".to_string(), quote_literal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers() {
        assert_eq!(quote_ident("orders"), "\"orders\"");
        assert_eq!(quote_ident("Mixed Case"), "\"Mixed Case\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_ident("select"), "\"select\"");
        assert_eq!(quote_ident(""), "\"\"");
        assert_eq!(quote_qualified("public", "t"), "\"public\".\"t\"");
    }

    #[test]
    fn literals() {
        assert_eq!(quote_literal("x"), "'x'");
        assert_eq!(quote_literal("it's"), "'it''s'");
        assert_eq!(quote_literal("a\\b"), "'a\\b'");
        assert_eq!(
            quote_literal("'; DROP TABLE t; --"),
            "'''; DROP TABLE t; --'"
        );
        assert_eq!(quote_nullable(None), "NULL");
        assert_eq!(quote_nullable(Some("ő")), "'ő'");
    }
}
