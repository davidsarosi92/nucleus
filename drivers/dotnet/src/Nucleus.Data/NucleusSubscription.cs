// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Collections;
using System.Globalization;

namespace Nucleus.Data;

/// <summary>One row's change: <paramref name="Diff"/> copies of it came (above 0) or went (below 0).</summary>
/// <param name="Diff">How many copies, by its sign.</param>
/// <param name="Row">The row's values, in <see cref="NucleusSubscription.Columns"/>'s order.</param>
public sealed record NucleusChange(long Diff, IReadOnlyList<object?> Row);

/// <summary>
/// A live query (<see cref="NucleusConnection.SubscribeAsync"/>): <see cref="Rows"/> is its result as
/// of the last batch read, kept on this side; enumerated, it waits for the batches of changes, each
/// applied to <see cref="Rows"/> as it is given. Between batches the connection is free for other
/// statements; disposed, it ends on the server.
/// </summary>
public sealed class NucleusSubscription : IAsyncEnumerable<IReadOnlyList<NucleusChange>>, IAsyncDisposable
{
    /// <summary>
    /// The longest one request waits when its caller may cancel, milliseconds: servers up to 0.4.9
    /// do not stop a <c>CHANGES … WAIT</c> that is cancelled.
    /// </summary>
    private const long OneWait = 1000;

    private static long s_next;

    private readonly NucleusConnection _connection;
    private readonly Session _session;
    private readonly List<object?[]> _rows = [];
    private bool _over;

    private NucleusSubscription(NucleusConnection connection, string name, Result first)
    {
        (_connection, _session, Name) = (connection, connection.Need(), name);
        Columns = first.Columns[2..];
        Apply(first.Rows);
    }

    internal static async Task<NucleusSubscription> Open(NucleusConnection c, string sql, object?[] parameters, CancellationToken ct)
    {
        string name = "nc_live_net_" + Interlocked.Increment(ref s_next).ToString(CultureInfo.InvariantCulture);
        return new NucleusSubscription(c, name, await c.Run(Request.Of($"SUBSCRIBE {name} AS {sql}", parameters), true, ct).ConfigureAwait(false));
    }

    /// <summary>Its name in the session.</summary>
    public string Name { get; }

    /// <summary>The query's columns.</summary>
    public IReadOnlyList<NucleusColumn> Columns { get; }

    /// <summary>The result as of the last batch: rows that came are appended, those gone taken out.</summary>
    public IReadOnlyList<IReadOnlyList<object?>> Rows => _rows;

    /// <summary>The commit the last batch was read at.</summary>
    public long At { get; private set; }

    /// <summary>
    /// The next batch, applied to <see cref="Rows"/>: waited for up to <paramref name="timeout"/>;
    /// empty when none came in time. An error ends the subscription (its table dropped, a privilege
    /// taken back).
    /// </summary>
    public async Task<IReadOnlyList<NucleusChange>> ChangesAsync(TimeSpan timeout = default, CancellationToken cancellationToken = default)
    {
        ObjectDisposedException.ThrowIf(_over, this);
        // It lives in its session: gone with it, and never asked for on another.
        if (_connection.Session != _session || _session.IsDead)
            throw new NucleusException("the subscription went with its connection: subscribe again", "08006");
        long left = Math.Clamp((long)timeout.TotalMilliseconds, 0, int.MaxValue);
        while (true)
        {
            long wait = cancellationToken.CanBeCanceled ? Math.Min(left, OneWait) : left;
            var r = await _connection.Run(Request.Of($"CHANGES {Name} WAIT $1", wait), true, cancellationToken, _connection.Longer(wait)).ConfigureAwait(false);
            left -= wait;
            if (r.Rows.Count > 0 || left <= 0) return Apply(r.Rows);
        }
    }

    /// <summary>The batches of changes as they come, until it is cancelled (an <see cref="OperationCanceledException"/>) or fails.</summary>
    public async IAsyncEnumerator<IReadOnlyList<NucleusChange>> GetAsyncEnumerator(CancellationToken cancellationToken = default)
    {
        while (true)
        {
            var changes = await ChangesAsync(TimeSpan.FromMinutes(1), cancellationToken).ConfigureAwait(false);
            if (changes.Count > 0) yield return changes;
        }
    }

    /// <summary>Ends it on the server.</summary>
    public async ValueTask DisposeAsync()
    {
        if (_over) return;
        _over = true;
        if (_connection.Session != _session || _session.IsDead) return;
        try
        {
            await _connection.Run(Request.Of("UNSUBSCRIBE " + Name), true, default).ConfigureAwait(false);
        }
        catch (NucleusException)
        {
            // An error had ended it already, or the block it is in has failed: the session's end ends it.
        }
    }

    private List<NucleusChange> Apply(List<object?[]> batch)
    {
        var changes = new List<NucleusChange>(batch.Count);
        foreach (var r in batch)
        {
            At = Convert.ToInt64(r[0], CultureInfo.InvariantCulture);
            long diff = Convert.ToInt64(r[1], CultureInfo.InvariantCulture);
            object?[] row = r[2..];
            for (long i = 0; i < diff; i++) _rows.Add(row);
            for (long i = 0; i > diff; i--)
            {
                int at = _rows.FindIndex(x => ByValue.Instance.Equals(x, row));
                if (at < 0) throw NucleusException.Protocol("a live query's batch took out a row it did not hold");
                _rows.RemoveAt(at);
            }
            changes.Add(new NucleusChange(diff, row));
        }
        return changes;
    }

    /// <summary>Values equal by what they hold, arrays by their elements.</summary>
    private sealed class ByValue : IEqualityComparer
    {
        internal static readonly ByValue Instance = new();

        public new bool Equals(object? x, object? y) => x is Array a && y is Array b ? ((IStructuralEquatable)a).Equals(b, this) : object.Equals(x, y);

        public int GetHashCode(object o) => 0;
    }
}
