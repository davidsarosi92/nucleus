// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Globalization;

namespace Nucleus.Data;

/// <summary>
/// A stream's entries (<see cref="NucleusConnection.StreamOf"/>, nucleus DOCS.md section 8.43):
/// append a row, consume a group's next entries in the connection's transaction, wait for one, and
/// <see cref="ProcessAsync"/>: a group's next batch handled exactly once. An entry is a dictionary:
/// <c>seq</c>, then the stream's other columns.
/// </summary>
public sealed class NucleusStream
{
    private readonly NucleusConnection _connection;

    internal NucleusStream(NucleusConnection connection, string name) => (_connection, Name) = (connection, name);

    /// <summary>The stream's name.</summary>
    public string Name { get; }

    /// <summary>Appends an entry: its columns' values. In the connection's transaction; its <c>seq</c> is the commit's.</summary>
    public async Task AppendAsync(IReadOnlyDictionary<string, object?> values, CancellationToken cancellationToken = default) =>
        await _connection.Run(Insert(Name, values, ""), true, cancellationToken).ConfigureAwait(false);

    internal static Request Insert(string table, IReadOnlyDictionary<string, object?> values, string returning)
    {
        ArgumentNullException.ThrowIfNull(values);
        string into = "INSERT INTO " + SqlText.Quote(table);
        if (values.Count == 0) return Request.Of($"{into} DEFAULT VALUES{returning}");
        var pairs = values.ToArray();
        string names = string.Join(", ", pairs.Select(p => SqlText.Quote(p.Key)));
        string marks = string.Join(", ", pairs.Select((_, i) => "$" + (i + 1).ToString(CultureInfo.InvariantCulture)));
        return Request.Of($"{into} ({names}) VALUES ({marks}){returning}", Array.ConvertAll(pairs, p => p.Value));
    }

    /// <summary>
    /// Group <paramref name="group"/>'s next entries, at most <paramref name="limit"/>. Its position
    /// moves past them in the connection's transaction: with the work done on them, or not at all.
    /// </summary>
    public async Task<List<IReadOnlyDictionary<string, object?>>> ConsumeAsync(string group, int limit = 100, CancellationToken cancellationToken = default)
    {
        string sql = $"CONSUME FROM {SqlText.Quote(Name)} GROUP {SqlText.Quote(group)} LIMIT $1";
        return (await _connection.Run(Request.Of(sql, (long)limit), true, cancellationToken).ConfigureAwait(false)).Records();
    }

    /// <summary>Group <paramref name="group"/>'s position: the last <c>seq</c> it consumed.</summary>
    public async Task<long> PositionAsync(string group, CancellationToken cancellationToken = default)
    {
        var r = await _connection.Run(Request.Of("SELECT stream_position($1, $2)", Name, group), true, cancellationToken).ConfigureAwait(false);
        return Convert.ToInt64(r.Rows[0][0], CultureInfo.InvariantCulture);
    }

    /// <summary>
    /// Waits, at most <paramref name="timeout"/>, until the stream has an entry past
    /// <paramref name="after"/>: its newest <c>seq</c> (not past it: the time ran out). The server
    /// holds no transaction meanwhile.
    /// </summary>
    public async Task<long> WaitAsync(long after, TimeSpan timeout, CancellationToken cancellationToken = default)
    {
        long wait = Math.Clamp((long)timeout.TotalMilliseconds, 0, int.MaxValue);
        var r = await _connection.Run(new Request("", Request.None)
        {
            Kind = 'w',
            Body = w =>
            {
                w.Str(Name);
                w.I64(after);
                w.I32((int)wait);
            },
        }, true, cancellationToken, _connection.Longer(wait)).ConfigureAwait(false);
        return (long)r.Rows[0][0]!;
    }

    /// <summary>
    /// One batch for <paramref name="group"/>, exactly once: in a transaction, its next entries (at
    /// most <paramref name="limit"/>; none there, one is waited for up to <paramref name="wait"/>)
    /// given to <paramref name="work"/>, which does its work on this connection; then the commit, the
    /// group's position with it. A conflict — another consumer of the group took them — runs it
    /// again; an exception of <paramref name="work"/> rolls it all back and is thrown. How many
    /// entries were processed. Not inside a transaction.
    /// </summary>
    public async Task<int> ProcessAsync(string group, Func<List<IReadOnlyDictionary<string, object?>>, Task> work, int limit = 100,
        TimeSpan wait = default, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(work);
        bool waited = false;
        while (true)
        {
            long at;
            try
            {
                var t = await _connection.BeginTransactionAsync(cancellationToken).ConfigureAwait(false);
                await using var _ = t.ConfigureAwait(false);
                var entries = await ConsumeAsync(group, limit, cancellationToken).ConfigureAwait(false);
                if (entries.Count > 0)
                {
                    await work(entries).ConfigureAwait(false);
                    await t.CommitAsync(cancellationToken).ConfigureAwait(false);
                    return entries.Count;
                }
                if (waited || wait <= TimeSpan.Zero) return 0;
                at = await PositionAsync(group, cancellationToken).ConfigureAwait(false);
            }
            catch (NucleusException e) when (e.SqlState == "40001")
            {
                continue;
            }
            await WaitAsync(at, wait, cancellationToken).ConfigureAwait(false);
            waited = true;
        }
    }
}
