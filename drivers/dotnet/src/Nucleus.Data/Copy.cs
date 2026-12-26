// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Net.Sockets;
using System.Text;

namespace Nucleus.Data;

/// <summary>A <c>COPY … FROM STDIN</c>: the statement, its data, its end.</summary>
internal static class Copy
{
    /// <summary>Text or CSV bytes sent in one message.</summary>
    private const int Piece = 64 << 10;

    /// <summary>Rows in one columnar message.</summary>
    private const int BatchRows = 8192;

    /// <summary>Sends the data, given the columns the statement takes; <c>flush</c> sends what is in the session's buffer.</summary>
    private delegate ValueTask Sender(Session session, NucleusColumn[] columns, Func<ValueTask> flush);

    internal static ValueTask<long> FromStream(NucleusConnection c, string sql, Stream data, bool async, CancellationToken ct) =>
        Run(c, sql, async (s, _, flush) =>
        {
            byte[] piece = new byte[Piece];
            while (true)
            {
                int n;
                try
                {
                    n = async ? await data.ReadAsync(piece, ct).ConfigureAwait(false) : data.Read(piece);
                }
                catch (Exception e) when (e is IOException or SocketException or ObjectDisposedException)
                {
                    // The caller's stream, not the connection.
                    throw new NucleusException("the COPY's data failed: " + e.Message, "57014", null, e);
                }
                if (n == 0) return;
                s.Out.Clear();
                s.Out.Begin('d');
                s.Out.Raw(piece.AsSpan(0, n));
                s.Out.End();
                await flush().ConfigureAwait(false);
            }
        }, async, ct);

    internal static ValueTask<long> FromRows(NucleusConnection c, string table, string[]? columns, IAsyncEnumerable<object?[]>? later,
        IEnumerable<object?[]>? rows, bool async, CancellationToken ct)
    {
        string target = columns is null ? "" : $" ({string.Join(", ", columns.Select(SqlText.Quote))})";
        return Run(c, $"COPY {SqlText.QuoteTable(table)}{target} FROM STDIN", async (s, takes, flush) =>
        {
            var batch = new List<object?[]>();
            long at = 0;
            if (rows is not null)
            {
                foreach (var row in rows)
                {
                    if (Add(row)) await Send().ConfigureAwait(false);
                }
            }
            else
            {
                await foreach (var row in later!.WithCancellation(ct).ConfigureAwait(false))
                {
                    if (Add(row)) await Send().ConfigureAwait(false);
                }
            }
            if (batch.Count > 0) await Send().ConfigureAwait(false);

            bool Add(object?[] row)
            {
                at++;
                if (row.Length != takes.Length)
                    throw new NucleusException($"row {at} has {row.Length} values and the table takes {takes.Length}", "22P04");
                batch.Add(row);
                return batch.Count == BatchRows;
            }

            async ValueTask Send()
            {
                s.Out.Clear();
                s.Out.Begin('B');
                Values.WriteBatch(s.Out, takes, batch);
                s.Out.End();
                batch.Clear();
                await flush().ConfigureAwait(false);
            }
        }, async, ct);
    }

    private static async ValueTask<long> Run(NucleusConnection c, string sql, Sender sender, bool async, CancellationToken ct)
    {
        ct.ThrowIfCancellationRequested();
        var s = await c.Ready(false, async, ct).ConfigureAwait(false);
        var o = new Operation(s, c.Timeout, c.Config.CancellationTimeout * 1000);
        s.Enter(o);
        try
        {
            s.Out.Clear();
            s.Out.Begin('Q');
            s.Out.Str(sql);
            s.Out.U8(0);
            s.Out.I32(0);
            s.Out.U16(0);
            s.Out.End();
            o.Sent(s.CountRequest());
            await Flush().ConfigureAwait(false);
            NucleusException? error = null;
            Exception? own = null;
            long count = 0;
            bool took = false;
            while (true)
            {
                if (!s.TryRead(out var f))
                {
                    using (o.Wait(ct)) f = await s.Read(async).ConfigureAwait(false);
                }
                switch (f.Kind)
                {
                    case 'I':
                        took = true;
                        try
                        {
                            await sender(s, s.ReadColumns(f), Next).ConfigureAwait(false);
                        }
                        catch (Exception e) when (!s.IsDead)
                        {
                            // The data failed on this side, or was cancelled: nothing is stored.
                            own = e;
                        }
                        s.Out.Clear();
                        s.Out.Begin(own is null ? 'e' : 'f');
                        if (own is not null) s.Out.Str(own.Message);
                        s.Out.End();
                        await Flush().ConfigureAwait(false);
                        break;
                    case 'E':
                        error = s.ReadError(f);
                        break;
                    case 'K':
                        (_, count) = s.ReadDone(f);
                        break;
                    case 'C' or 'D':
                        break;
                    case 'R':
                        s.SetReady(f);
                        o.Answered();
                        if (own is not null) System.Runtime.ExceptionServices.ExceptionDispatchInfo.Throw(own);
                        if (error is not null) throw o.Explain(error);
                        if (!took) throw new InvalidOperationException("the statement is no COPY FROM STDIN: it has run, and took no data");
                        return count;
                    default:
                        throw NucleusException.Protocol($"'{f.Kind}' in a COPY's reply");
                }
            }
        }
        catch (Exception e) when (s.IsDead || Broken(e))
        {
            s.Abort();
            throw o.Explain(e as NucleusException ?? NucleusException.Lost(e));
        }
        catch (NucleusException e) when (e.SqlState == "08P01")
        {
            s.Abort();
            throw;
        }
        finally
        {
            s.Leave(o);
        }

        // (Stopped, the server reads on and drops the data: it is for this side to end it.)
        async ValueTask Next()
        {
            await Flush().ConfigureAwait(false);
            if (o.Stopping) throw o.Explain(new NucleusException("canceling statement due to user request", "57014"));
        }
        async ValueTask Flush()
        {
            try
            {
                using (o.Wait(ct)) await s.Flush(async).ConfigureAwait(false);
            }
            catch (Exception e) when (Broken(e))
            {
                s.Abort();
                throw;
            }
        }
        static bool Broken(Exception e) => e is IOException or SocketException or ObjectDisposedException;
    }
}

public sealed partial class NucleusConnection
{
    /// <summary>
    /// Runs <paramref name="sql"/>, a <c>COPY … FROM STDIN</c> in the text or CSV form, with what
    /// <paramref name="data"/> gives: the rows stored. All of them or, on an error, none.
    /// </summary>
    public long CopyIn(string sql, Stream data)
    {
        ArgumentNullException.ThrowIfNull(data);
        var t = Copy.FromStream(this, sql, data, false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <summary><see cref="CopyIn(string, Stream)"/> with a text.</summary>
    public long CopyIn(string sql, string data) => CopyIn(sql, new MemoryStream(Encoding.UTF8.GetBytes(data)));

    /// <inheritdoc cref="CopyIn(string, Stream)"/>
    public Task<long> CopyInAsync(string sql, Stream data, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(data);
        return Copy.FromStream(this, sql, data, true, cancellationToken).AsTask();
    }

    /// <summary><see cref="CopyIn(string, Stream)"/> with a text.</summary>
    public Task<long> CopyInAsync(string sql, string data, CancellationToken cancellationToken = default) =>
        CopyInAsync(sql, new MemoryStream(Encoding.UTF8.GetBytes(data)), cancellationToken);

    /// <summary>
    /// Loads <paramref name="rows"/> into <paramref name="table"/> — its <paramref name="columns"/>,
    /// or all of them — in one statement, sent as columns: the fastest way in. All of them or, on an
    /// error, none. How many.
    /// </summary>
    public long Load(string table, IEnumerable<object?[]> rows, string[]? columns = null)
    {
        ArgumentNullException.ThrowIfNull(rows);
        var t = Copy.FromRows(this, table, columns, null, rows, false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="Load"/>
    public Task<long> LoadAsync(string table, IEnumerable<object?[]> rows, string[]? columns = null, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(rows);
        return Copy.FromRows(this, table, columns, null, rows, true, cancellationToken).AsTask();
    }

    /// <inheritdoc cref="Load"/>
    public Task<long> LoadAsync(string table, IAsyncEnumerable<object?[]> rows, string[]? columns = null, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(rows);
        return Copy.FromRows(this, table, columns, rows, null, true, cancellationToken).AsTask();
    }
}
