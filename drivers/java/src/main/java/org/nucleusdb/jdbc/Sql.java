// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.sql.SQLException;
import java.util.Locale;

/**
 * A JDBC statement's text as nucleus takes it: its {@code ?} parameters numbered ({@code $1},
 * {@code $2}, …; {@code ??} is a literal {@code ?}, the JSON operator), and JDBC's escapes
 * ({@code {d '…'}}, {@code {ts '…'}}, {@code {fn …}}, {@code {oj …}}, {@code {escape '…'}})
 * written out. Strings, quoted names, dollar-quoted bodies and comments are left as they are.
 */
final class Sql {
    /** The text nucleus runs. */
    final String text;
    /** How many parameters it takes. */
    final int params;

    private Sql(String text, int params) {
        this.text = text;
        this.params = params;
    }

    static Sql parse(String sql, boolean escapes) throws SQLException {
        StringBuilder out = new StringBuilder(sql.length() + 16);
        int n = 0;
        int i = 0;
        int len = sql.length();
        while (i < len) {
            char c = sql.charAt(i);
            int end;
            if (c == '\'' ) {
                // E'…' takes backslash escapes.
                boolean backslash = i > 0 && (sql.charAt(i - 1) == 'E' || sql.charAt(i - 1) == 'e')
                        && (i < 2 || !Character.isLetterOrDigit(sql.charAt(i - 2)));
                end = quoted(sql, i, '\'', backslash);
            } else if (c == '"') {
                end = quoted(sql, i, '"', false);
            } else if (c == '-' && i + 1 < len && sql.charAt(i + 1) == '-') {
                int nl = sql.indexOf('\n', i);
                end = nl < 0 ? len : nl + 1;
            } else if (c == '/' && i + 1 < len && sql.charAt(i + 1) == '*') {
                end = blockComment(sql, i);
            } else if (c == '$' && (end = dollarQuoted(sql, i)) > i) {
                // a $tag$…$tag$ body
            } else if (c == '?') {
                if (i + 1 < len && sql.charAt(i + 1) == '?') {
                    out.append('?');
                    i += 2;
                } else {
                    out.append('$').append(++n);
                    i++;
                }
                continue;
            } else if (c == '{' && escapes) {
                int close = escapeEnd(sql, i);
                if (close > 0) {
                    Sql inner = parse(sql.substring(i + 1, close), true);
                    // Parameters inside an escape keep counting.
                    String body = renumber(inner.text, n);
                    n += inner.params;
                    out.append(escape(body.trim()));
                    i = close + 1;
                    continue;
                }
                end = i + 1;
            } else {
                end = i + 1;
            }
            out.append(sql, i, end);
            i = end;
        }
        return new Sql(out.toString(), n);
    }

    /** The end (after the closing quote) of the quoted text at {@code i}. */
    private static int quoted(String s, int i, char q, boolean backslash) throws SQLException {
        int j = i + 1;
        while (j < s.length()) {
            char c = s.charAt(j);
            if (backslash && c == '\\') {
                j += 2;
                continue;
            }
            if (c == q) {
                if (j + 1 < s.length() && s.charAt(j + 1) == q) {
                    j += 2;
                    continue;
                }
                return j + 1;
            }
            j++;
        }
        throw new SQLException("unterminated quoted text in the statement", "42601");
    }

    private static int blockComment(String s, int i) throws SQLException {
        int depth = 0;
        int j = i;
        while (j + 1 < s.length()) {
            if (s.charAt(j) == '/' && s.charAt(j + 1) == '*') {
                depth++;
                j += 2;
            } else if (s.charAt(j) == '*' && s.charAt(j + 1) == '/') {
                depth--;
                j += 2;
                if (depth == 0) return j;
            } else {
                j++;
            }
        }
        throw new SQLException("unterminated comment in the statement", "42601");
    }

    /** The end of a {@code $tag$…$tag$} body at {@code i}, or {@code i} when there is none. */
    private static int dollarQuoted(String s, int i) {
        // Not a parameter ($1) nor part of a name (a$b).
        if (i > 0 && (Character.isLetterOrDigit(s.charAt(i - 1)) || s.charAt(i - 1) == '_')) return i;
        int j = i + 1;
        while (j < s.length() && (Character.isLetterOrDigit(s.charAt(j)) || s.charAt(j) == '_')) {
            if (j == i + 1 && Character.isDigit(s.charAt(j))) return i;
            j++;
        }
        if (j >= s.length() || s.charAt(j) != '$') return i;
        String tag = s.substring(i, j + 1);
        int close = s.indexOf(tag, j + 1);
        return close < 0 ? i : close + tag.length();
    }

    /** The closing brace of a JDBC escape at {@code i}, or -1 when it is not one. */
    private static int escapeEnd(String s, int i) throws SQLException {
        String head = s.substring(i + 1, Math.min(s.length(), i + 12)).stripLeading().toLowerCase(Locale.ROOT);
        if (!(head.startsWith("d ") || head.startsWith("t ") || head.startsWith("ts ") || head.startsWith("fn ")
                || head.startsWith("oj ") || head.startsWith("escape ") || head.startsWith("d'")
                || head.startsWith("t'") || head.startsWith("ts'") || head.startsWith("limit "))) {
            return -1;
        }
        int depth = 0;
        int j = i;
        while (j < s.length()) {
            char c = s.charAt(j);
            if (c == '\'') {
                j = quoted(s, j, '\'', false);
                continue;
            }
            if (c == '"') {
                j = quoted(s, j, '"', false);
                continue;
            }
            if (c == '{') depth++;
            if (c == '}' && --depth == 0) return j;
            j++;
        }
        return -1;
    }

    private static String escape(String body) {
        String lower = body.toLowerCase(Locale.ROOT);
        if (lower.startsWith("ts")) return "TIMESTAMP " + body.substring(2).trim();
        if (lower.startsWith("d")) return "DATE " + body.substring(1).trim();
        if (lower.startsWith("t")) return "TIME " + body.substring(1).trim();
        if (lower.startsWith("fn")) return body.substring(2).trim();
        if (lower.startsWith("oj")) return body.substring(2).trim();
        if (lower.startsWith("escape")) return "ESCAPE " + body.substring(6).trim();
        if (lower.startsWith("limit")) return "LIMIT " + body.substring(5).trim();
        return body;
    }

    /** {@code text}'s {@code $k} as {@code $(k + by)} (an escape's parameters, numbered inside it). */
    private static String renumber(String text, int by) {
        if (by == 0) return text;
        StringBuilder out = new StringBuilder();
        int i = 0;
        while (i < text.length()) {
            char c = text.charAt(i);
            if (c == '$' && i + 1 < text.length() && Character.isDigit(text.charAt(i + 1))
                    && (i == 0 || !Character.isLetterOrDigit(text.charAt(i - 1)))) {
                int j = i + 1;
                while (j < text.length() && Character.isDigit(text.charAt(j))) j++;
                out.append('$').append(Integer.parseInt(text.substring(i + 1, j)) + by);
                i = j;
            } else {
                out.append(c);
                i++;
            }
        }
        return out.toString();
    }
}
