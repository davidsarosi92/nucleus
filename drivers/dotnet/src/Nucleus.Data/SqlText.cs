// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Data.Common;
using System.Globalization;
using System.Text;

namespace Nucleus.Data;

/// <summary>
/// A command's text as the server takes it: <c>@name</c> written as <c>$n</c>, and — where it has
/// parameters, which the server takes with one statement only — each of its statements a request.
/// Strings, quoted names, dollar-quoted bodies and comments are left as they are.
/// </summary>
internal static class SqlText
{
    /// <summary>The requests <paramref name="sql"/> is; <paramref name="single"/>: it holds one statement (or none).</summary>
    internal static List<Request> Parse(string sql, NucleusParameterCollection parameters, DbBatchCommand? owner, out bool single)
    {
        var given = parameters.Items;
        bool named = given.Exists(p => p.Name.Length > 0);
        if (named && given.Exists(p => p.Name.Length == 0))
            throw new InvalidOperationException("some of the command's parameters have a name and some have none");

        var pieces = new List<Request>();
        var text = new StringBuilder();
        var used = new List<int>(); // The piece's $1, $2, … as indexes of `given`.
        bool content = false;
        int copied = 0;

        void Number(int index)
        {
            int n = used.IndexOf(index);
            if (n < 0)
            {
                n = used.Count;
                used.Add(index);
            }
            text.Append('$').Append((n + 1).ToString(CultureInfo.InvariantCulture));
        }
        void EndPiece(int at)
        {
            text.Append(sql, copied, at - copied);
            if (content) pieces.Add(new Request(text.ToString(), used.ConvertAll(i => given[i].Bound)) { Command = owner });
            text.Clear();
            used = [];
            content = false;
        }

        int i = 0;
        while (i < sql.Length)
        {
            char c = sql[i];
            if (c == ';')
            {
                EndPiece(i);
                copied = ++i;
                continue;
            }
            if (char.IsWhiteSpace(c))
            {
                i++;
                continue;
            }
            if (c == '-' && Next(sql, i) == '-')
            {
                int end = sql.IndexOf('\n', i);
                i = end < 0 ? sql.Length : end + 1;
                continue;
            }
            if (c == '/' && Next(sql, i) == '*')
            {
                // (They do not nest in nucleus.)
                int end = sql.IndexOf("*/", i + 2, StringComparison.Ordinal);
                i = end < 0 ? sql.Length : end + 2;
                continue;
            }
            content = true;
            if (c is '\'' or '"')
            {
                i = Quoted(sql, i, false);
            }
            else if (c == '$' && char.IsAsciiDigit(Next(sql, i)))
            {
                int end = i + 1;
                while (end < sql.Length && char.IsAsciiDigit(sql[end])) end++;
                if (named) throw new InvalidOperationException("the statement has $n parameters and the command named ones");
                if (given.Count > 0)
                {
                    if (!int.TryParse(sql.AsSpan(i + 1, end - i - 1), NumberStyles.None, CultureInfo.InvariantCulture, out int n) || n < 1 || n > given.Count)
                        throw new InvalidOperationException($"the statement has a parameter {sql[i..end]}, and the command {given.Count}");
                    text.Append(sql, copied, i - copied);
                    Number(n - 1);
                    copied = end;
                }
                i = end;
            }
            else if (c == '$')
            {
                i = DollarQuoted(sql, i);
            }
            else if (c == '@' && named && IsStart(Next(sql, i)) && (i == 0 || sql[i - 1] != '@'))
            {
                int end = i + 1;
                while (end < sql.Length && IsPart(sql[end])) end++;
                int index = parameters.IndexOf(sql[(i + 1)..end]);
                if (index >= 0)
                {
                    text.Append(sql, copied, i - copied);
                    Number(index);
                    copied = end;
                }
                else if (i == 0 || !"+-*/<>=~!#%^&|`?".Contains(sql[i - 1], StringComparison.Ordinal))
                {
                    throw new InvalidOperationException($"the statement has a parameter {sql[i..end]}, and the command none of that name");
                }
                i = end;
            }
            else if (IsStart(c))
            {
                int end = i + 1;
                while (end < sql.Length && (IsPart(sql[end]) || sql[end] == '$')) end++;
                // E'…' takes backslash escapes.
                bool escapes = end == i + 1 && c is 'e' or 'E' && end < sql.Length && sql[end] == '\'';
                i = escapes ? Quoted(sql, end, true) : end;
            }
            else
            {
                i++;
            }
        }
        EndPiece(sql.Length);

        single = pieces.Count <= 1;
        // One statement takes every positional parameter as given; several without any go as they are.
        if (single && !named || given.Count == 0)
            return [new Request(sql, given.ConvertAll(p => p.Bound)) { Command = owner }];
        return pieces.Count > 0 ? pieces : [new Request(sql, Request.None) { Command = owner }];
    }

    private static char Next(string s, int i) => i + 1 < s.Length ? s[i + 1] : '\0';
    private static bool IsStart(char c) => char.IsLetter(c) || c == '_';
    private static bool IsPart(char c) => char.IsLetterOrDigit(c) || c == '_';

    /// <summary>The place after the quoted text that begins at <paramref name="i"/> (its quote doubled is one of it).</summary>
    private static int Quoted(string s, int i, bool escapes)
    {
        char quote = s[i];
        for (i++; i < s.Length; i++)
        {
            if (escapes && s[i] == '\\') i++;
            else if (s[i] == quote && Next(s, i) != quote) return i + 1;
            else if (s[i] == quote) i++;
        }
        return s.Length;
    }

    /// <summary>The place after the <c>$tag$…$tag$</c> at <paramref name="i"/>, or after its <c>$</c> when it is none.</summary>
    private static int DollarQuoted(string s, int i)
    {
        int end = i + 1;
        while (end < s.Length && IsPart(s[end])) end++;
        if (end >= s.Length || s[end] != '$') return i + 1;
        string tag = s[i..(end + 1)];
        int close = s.IndexOf(tag, end + 1, StringComparison.Ordinal);
        return close < 0 ? s.Length : close + tag.Length;
    }

    /// <summary>A name as SQL takes it, quoted.</summary>
    internal static string Quote(string name) => $"\"{name.Replace("\"", "\"\"", StringComparison.Ordinal)}\"";

    /// <summary>A table's name: <c>schema.table</c> each part quoted; one with a quote in it is as given.</summary>
    internal static string QuoteTable(string name) =>
        name.Contains('"', StringComparison.Ordinal) ? name : string.Join('.', name.Split('.').Select(Quote));

    /// <summary>Whether <paramref name="sql"/> is a ROLLBACK (or ABORT): what may follow a transaction block lost with its connection.</summary>
    internal static bool IsRollback(string sql)
    {
        var s = sql.AsSpan().TrimStart();
        int n = 0;
        while (n < s.Length && char.IsAsciiLetter(s[n])) n++;
        return s[..n].Equals("rollback", StringComparison.OrdinalIgnoreCase) || s[..n].Equals("abort", StringComparison.OrdinalIgnoreCase);
    }
}
