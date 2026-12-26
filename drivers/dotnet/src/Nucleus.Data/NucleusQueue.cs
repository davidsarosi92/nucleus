// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Globalization;

namespace Nucleus.Data;

/// <summary>
/// A task queue's tasks (<see cref="NucleusConnection.QueueOf"/>, nucleus DOCS.md section 8.45): add
/// one, take the next ones under a lease, finish one in its work's transaction, fail one, and
/// <see cref="ProcessAsync"/>: tasks taken and each done exactly once. A task is a dictionary:
/// <c>id</c>, <c>attempt</c>, then the queue's columns.
/// </summary>
public sealed class NucleusQueue
{
    /// <summary>How often a task's work is run again after a conflict.</summary>
    private const int Tries = 10;

    private readonly NucleusConnection _connection;

    internal NucleusQueue(NucleusConnection connection, string name) => (_connection, Name) = (connection, name);

    /// <summary>The queue's name.</summary>
    public string Name { get; }

    private static string Interval(TimeSpan t) => $"interval '{((long)t.TotalMilliseconds).ToString(CultureInfo.InvariantCulture)} milliseconds'";

    /// <summary>
    /// Adds a task: its columns' values, the queue's own <c>priority</c> (lower first) and
    /// <c>available_at</c> (a delay) among them if given. In the connection's transaction. Its id.
    /// </summary>
    public async Task<long> AddAsync(IReadOnlyDictionary<string, object?>? values = null, CancellationToken cancellationToken = default)
    {
        var insert = NucleusStream.Insert(Name, values ?? new Dictionary<string, object?>(), " RETURNING id");
        return Convert.ToInt64((await _connection.Run(insert, true, cancellationToken).ConfigureAwait(false)).Rows[0][0], CultureInfo.InvariantCulture);
    }

    /// <summary>
    /// The next available tasks, at most <paramref name="limit"/>, leased for
    /// <paramref name="lease"/> (null: the queue's own).
    /// </summary>
    public async Task<List<IReadOnlyDictionary<string, object?>>> TakeAsync(int limit = 1, TimeSpan? lease = null, CancellationToken cancellationToken = default)
    {
        string sql = $"TAKE FROM {SqlText.Quote(Name)} LIMIT {Math.Max(limit, 1).ToString(CultureInfo.InvariantCulture)}";
        if (lease is { } time) sql += " LEASE " + Interval(time);
        return (await _connection.Run(Request.Of(sql), true, cancellationToken).ConfigureAwait(false)).Records();
    }

    /// <summary>
    /// Finishes <paramref name="task"/>: deleted, in the connection's transaction — the one its work
    /// is in. 55000 when its attempt no longer holds it.
    /// </summary>
    public async Task FinishAsync(IReadOnlyDictionary<string, object?> task, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(task);
        string sql = $"FINISH TASK $1 OF {SqlText.Quote(Name)} ATTEMPT $2";
        await _connection.Run(Request.Of(sql, task["id"], task["attempt"]), true, cancellationToken).ConfigureAwait(false);
    }

    /// <summary>
    /// Fails <paramref name="task"/>: available again after <paramref name="retryAfter"/> (null: the
    /// queue's backoff) or, its attempts used up, a dead letter: <c>retry</c> or <c>dead</c>.
    /// </summary>
    public async Task<string> FailAsync(IReadOnlyDictionary<string, object?> task, string? error = null, TimeSpan? retryAfter = null,
        CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(task);
        string sql = $"FAIL TASK $1 OF {SqlText.Quote(Name)} ATTEMPT $2";
        object?[] parameters = [task["id"], task["attempt"]];
        if (error is not null)
        {
            sql += " ERROR $3";
            parameters = [.. parameters, error];
        }
        if (retryAfter is { } after) sql += " RETRY AFTER " + Interval(after);
        return (string)(await _connection.Run(Request.Of(sql, parameters), true, cancellationToken).ConfigureAwait(false)).Rows[0][0]!;
    }

    /// <summary>
    /// Takes up to <paramref name="limit"/> tasks and does each exactly once: in a transaction,
    /// <paramref name="work"/> on this connection, then <see cref="FinishAsync"/>, then the commit. A
    /// task whose work throws is rolled back and failed with the exception's message (tried again
    /// after the backoff, or a dead letter); a conflict (40001) runs its work again; one whose lease
    /// ran out and that another took (55000) is left to that one. How many were finished. Not inside
    /// a transaction.
    /// </summary>
    public async Task<int> ProcessAsync(Func<IReadOnlyDictionary<string, object?>, Task> work, int limit = 1, TimeSpan? lease = null,
        CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(work);
        int finished = 0;
        foreach (var task in await TakeAsync(limit, lease, cancellationToken).ConfigureAwait(false))
        {
            if (await Do(task, work, cancellationToken).ConfigureAwait(false)) finished++;
        }
        return finished;
    }

    private async Task<bool> Do(IReadOnlyDictionary<string, object?> task, Func<IReadOnlyDictionary<string, object?>, Task> work, CancellationToken ct)
    {
        for (int tries = 0; tries < Tries; tries++)
        {
            Exception failure;
            try
            {
                var t = await _connection.BeginTransactionAsync(ct).ConfigureAwait(false);
                await using var _ = t.ConfigureAwait(false);
                await work(task).ConfigureAwait(false);
                await FinishAsync(task, ct).ConfigureAwait(false);
                await t.CommitAsync(ct).ConfigureAwait(false);
                return true;
            }
            catch (NucleusException e) when (e.SqlState == "40001")
            {
                continue;
            }
            catch (NucleusException e) when (e.SqlState == "55000")
            {
                return false;
            }
            catch (Exception e) when (!ct.IsCancellationRequested && _connection.Session is { IsDead: false })
            {
                failure = e;
            }
            try
            {
                await FailAsync(task, failure is NucleusException n ? n.Reason : failure.Message, null, ct).ConfigureAwait(false);
            }
            catch (NucleusException e) when (e.SqlState is "40001" or "55000")
            {
                // Another has it.
            }
            return false;
        }
        return false;
    }
}
