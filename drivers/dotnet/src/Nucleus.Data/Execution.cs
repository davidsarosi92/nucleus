// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Data.Common;

namespace Nucleus.Data;

/// <summary>A value to send and the type to send it as.</summary>
internal readonly record struct Bound(object? Value, NucleusDbType Type = NucleusDbType.Unknown);

/// <summary>One request to the server.</summary>
/// <param name="Sql">A <c>Q</c>'s statement.</param>
/// <param name="Parameters">Its parameters.</param>
internal sealed record Request(string Sql, IReadOnlyList<Bound> Parameters)
{
    /// <summary>Another message than <c>Q</c>, and its body.</summary>
    internal char Kind { get; init; } = 'Q';
    internal Action<WireWriter>? Body { get; init; }

    /// <summary>The batch's command it is.</summary>
    internal DbBatchCommand? Command { get; init; }

    /// <summary>Told the statement's name and count as it ends.</summary>
    internal Action<string, long>? Ended { get; init; }

    internal static readonly IReadOnlyList<Bound> None = [];

    internal static Request Of(string sql, params object?[] parameters) => new(sql, Array.ConvertAll(parameters, p => new Bound(p)));
}

/// <summary>How an execution's requests are sent.</summary>
internal enum Sending
{
    /// <summary>One at a time, the next once the one before went through; its rows in batches.</summary>
    InTurn,
    /// <summary>Without waiting for the replies: a round trip for many.</summary>
    Pipelined,
    /// <summary>Pipelined between <c>BEGIN</c> and <c>COMMIT</c>: all or none.</summary>
    Atomic,
}

/// <summary>
/// Requests sent on a session and their replies read as they come: rows, the next result, the end —
/// the reader over it (<see cref="NucleusDataReader"/>), and what reads no rows. It holds the
/// session from <see cref="Start"/> until its last reply is read.
/// </summary>
internal sealed class Execution
{
    /// <summary>Bytes a pipeline sends before it reads the replies: less than the sockets' buffers hold.</summary>
    private const int Window = 32 << 10;

    private enum Event { Columns, Row, ResultEnd, Done }

    private readonly Session _session;
    private readonly Operation _operation;
    private readonly IEnumerator<Request> _requests;
    private readonly Sending _sending;
    private readonly int _fetch;
    private readonly bool _began;
    private readonly Queue<Request> _sent = new();
    private WireWriter? _held;
    private Request? _heldRequest;
    private bool _commits, _noMore, _entered, _skipping, _stoppedRows, _ahead, _flushed, _beginning;
    private NucleusException? _error;
    private Exception? _failure;

    /// <param name="session">The session, free.</param>
    /// <param name="requests">What to send.</param>
    /// <param name="sending">How.</param>
    /// <param name="fetch">Rows at a time (one statement in a request; 0: all at once).</param>
    /// <param name="timeout">The longest wait for the server, milliseconds (0: no limit).</param>
    /// <param name="config">The connection's settings.</param>
    internal Execution(Session session, IEnumerable<Request> requests, Sending sending, int fetch, int timeout, NucleusConnectionStringBuilder config)
    {
        _session = session;
        _operation = new Operation(session, timeout, config.CancellationTimeout * 1000);
        _requests = requests.GetEnumerator();
        // Inside the caller's block its statements are already all or none.
        _began = sending == Sending.Atomic && session.Status == Session.Idle;
        _sending = sending == Sending.Atomic ? Sending.Pipelined : sending;
        _fetch = _sending == Sending.InTurn ? fetch : 0;
    }

    internal Session Session => _session;
    internal Operation Operation => _operation;

    /// <summary>The current result's columns; empty outside one.</summary>
    internal NucleusColumn[] Columns { get; private set; } = [];

    /// <summary>The rows written so far, -1 when nothing wrote.</summary>
    internal long Affected { get; private set; } = -1;

    /// <summary>The last statement's name (<c>INSERT</c>, <c>ROLLBACK</c>, …) and count.</summary>
    internal string Command { get; private set; } = "";
    internal long Count { get; private set; }

    /// <summary>The rows' message last read.</summary>
    internal Frame Row { get; private set; }

    /// <summary>In a result whose rows are not all read.</summary>
    internal bool InRows { get; private set; }

    /// <summary>The current result has a row at least.</summary>
    internal bool HasRows { get; private set; }

    /// <summary>The connection failed before its one request was sent whole: nothing ran.</summary>
    internal bool NothingSent { get; private set; }

    /// <summary>It failed: every step from now on throws.</summary>
    internal bool Failed => _failure is not null;

    /// <summary>Every reply is read, or it failed: the session is free.</summary>
    internal bool Ended { get; private set; }

    /// <summary>How many requests went through.</summary>
    internal int Completed { get; private set; }

    /// <summary>The server's error that ended it.</summary>
    internal NucleusException? ServerError { get; private set; }

    // ---------------------------------------------------------- the caller's steps

    /// <summary>Sends the first requests.</summary>
    internal async ValueTask Start(bool async, CancellationToken ct)
    {
        _session.Enter(_operation);
        _entered = true;
        if (!_began)
        {
            await Guard(async, ct, static async (x, async, ct) => { await x.SendMore(async, ct).ConfigureAwait(false); return true; }).ConfigureAwait(false);
            return;
        }
        // BEGIN alone, its answer awaited: were it to fail (or be cancelled) in a pipeline, the
        // statements after it would run, and commit, each on its own.
        _commits = true;
        await Guard(async, ct, static async (x, async, ct) =>
        {
            x._beginning = true;
            x._session.Out.Clear();
            x.Encode(x._session.Out, new Request("BEGIN", Request.None));
            await x.Send(async, ct).ConfigureAwait(false);
            await x.Step(async, ct).ConfigureAwait(false);
            x._beginning = false;
            await x.SendMore(async, ct).ConfigureAwait(false);
            return true;
        }).ConfigureAwait(false);
    }

    /// <summary>On to the next result with columns, passing over what is left of this one: whether there is one.</summary>
    internal ValueTask<bool> NextResult(bool async, CancellationToken ct) => Guard(async, ct, static async (x, async, ct) =>
    {
        x._skipping = x.InRows;
        x._ahead = false;
        for (; ; )
        {
            switch (await x.Step(async, ct).ConfigureAwait(false))
            {
                case Event.Columns:
                    // The first row too: an error before it is met here, and HasRows is known.
                    x._skipping = false;
                    x.HasRows = x._ahead = await x.Step(async, ct).ConfigureAwait(false) == Event.Row;
                    return true;
                case Event.ResultEnd: x._skipping = false; break;
                case Event.Done:
                    x.Columns = [];
                    x.HasRows = false;
                    return false;
            }
        }
    });

    /// <summary>The next row into <see cref="Row"/>, when it is in the buffer: no wait, no allocation.</summary>
    internal bool TryRow()
    {
        if (_ahead)
        {
            _ahead = false;
            return true;
        }
        if (!InRows || _failure is not null || !_session.TryPeek('D')) return false;
        _session.TryRead(out Frame f);
        Row = f;
        return true;
    }

    /// <summary>The next row into <see cref="Row"/>: false after the result's last.</summary>
    internal ValueTask<bool> NextRow(bool async, CancellationToken ct)
    {
        if (TryRow()) return new(true);
        if (_failure is null && !InRows) return new(false);
        return Guard(async, ct, static async (x, async, ct) => await x.Step(async, ct).ConfigureAwait(false) == Event.Row);
    }

    /// <summary>
    /// Ends it: the rows not read are passed over (the server told to send no more), the statements
    /// after run — or, <paramref name="abandon"/>, those not sent are dropped.
    /// </summary>
    internal async ValueTask Finish(bool async, bool abandon, CancellationToken ct = default)
    {
        if (Ended || _failure is not null) return;
        if (abandon) DropUnsent();
        await Guard(async, ct, static async (x, async, ct) =>
        {
            x._skipping = true;
            x._ahead = false;
            while (await x.Step(async, ct).ConfigureAwait(false) != Event.Done)
            {
            }
            return true;
        }).ConfigureAwait(false);
    }

    // ------------------------------------------------------------ inside

    private void DropUnsent()
    {
        _noMore = true;
        _held = null;
        _commits = false;
    }

    /// <summary>
    /// Runs a step: a failure frees the session, and is what every later step throws too — a result
    /// cut short never looks like one read to its end.
    /// </summary>
    private async ValueTask<bool> Guard(bool async, CancellationToken ct, Func<Execution, bool, CancellationToken, ValueTask<bool>> step)
    {
        if (_failure is not null) throw Again(_failure);
        try
        {
            return await step(this, async, ct).ConfigureAwait(false);
        }
        catch (Exception e)
        {
            if (e is IOException or System.Net.Sockets.SocketException or ObjectDisposedException)
            {
                _session.Abort();
                e = _operation.Explain(NucleusException.Lost(e));
            }
            else if (e is NucleusException { SqlState: "08P01" })
            {
                // The replies are no longer understood: the session's place in them is lost.
                _session.Abort();
            }
            else if (!Ended)
            {
                // The driver's own error between two requests (a value that cannot be sent): the
                // replies due are read, the block undone.
                await Drain(async).ConfigureAwait(false);
            }
            InRows = false;
            Columns = [];
            _failure = e;
            End();
            if (e is NucleusException or OperationCanceledException) throw e;
            throw;
        }
    }

    /// <summary>The failure for another call: a new exception over it, as each throw needs.</summary>
    private static Exception Again(Exception e) => e is NucleusException n
        ? new NucleusException("the statement has failed: " + n.Reason, n.SqlState, n.Hint, n)
        : new InvalidOperationException("the statement has failed: " + e.Message, e);

    private void End()
    {
        if (Ended) return;
        Ended = true;
        if (_entered) _session.Leave(_operation);
        _requests.Dispose();
    }

    /// <summary>What is due is read and, in a block of its own, rolled back.</summary>
    private async ValueTask Drain(bool async)
    {
        if (!_entered || _session.IsDead) return;
        try
        {
            DropUnsent();
            _beginning = false;
            _skipping = true;
            while (_sent.Count > 0) await Next(async, default).ConfigureAwait(false);
            if (_began && _session.Status != Session.Idle)
            {
                _session.Out.Clear();
                Encode(_session.Out, new Request("ROLLBACK", Request.None));
                // (Not one of the operation's requests: a cancellation still on its way is not for it.)
                _session.CountRequest();
                using (_operation.Wait(default)) await _session.Flush(async).ConfigureAwait(false);
                while (_sent.Count > 0) await Next(async, default).ConfigureAwait(false);
            }
        }
        catch (Exception e) when (e is IOException or System.Net.Sockets.SocketException or ObjectDisposedException or NucleusException)
        {
            _session.Abort();
        }
    }

    /// <summary>The next event; the server's error thrown once its request is over and the rest undone.</summary>
    private async ValueTask<Event> Step(bool async, CancellationToken ct)
    {
        var e = await Next(async, ct).ConfigureAwait(false);
        if (_error is { } error)
        {
            bool more = _held is not null || (!_noMore && _requests.MoveNext());
            await Drain(async).ConfigureAwait(false);
            ServerError = error;
            End();
            // The rows nobody asked for any more: their error is no one's, unless it failed a block.
            if (_stoppedRows && !more && _session.Status != Session.FailedBlock && !_operation.Stopping && !_began && !_session.IsDead)
            {
                _error = null;
                return Event.Done;
            }
            throw _operation.Explain(error);
        }
        if (e == Event.Done && !_beginning) End();
        return e;
    }

    private async ValueTask<Event> Next(bool async, CancellationToken ct)
    {
        for (; ; )
        {
            if (_sent.Count == 0 && (_beginning || !await SendMore(async, ct).ConfigureAwait(false))) return Event.Done;
            if (!_session.TryRead(out var frame))
            {
                using (_operation.Wait(ct)) frame = await _session.Read(async).ConfigureAwait(false);
            }
            switch (frame.Kind)
            {
                case 'D':
                    if (_skipping) break;
                    if (!InRows) throw NucleusException.Protocol("a row outside a result");
                    Row = frame;
                    return Event.Row;
                case 'C':
                    Columns = _session.ReadColumns(frame);
                    InRows = true;
                    return Event.Columns;
                case 'S':
                    _session.Out.Clear();
                    _session.Out.Begin(_skipping ? 'c' : 'F');
                    if (!_skipping) _session.Out.I32(_fetch);
                    _session.Out.End();
                    _stoppedRows |= _skipping;
                    using (_operation.Wait(ct)) await _session.Flush(async).ConfigureAwait(false);
                    break;
                case 'K':
                    ReadDone(frame);
                    if (!InRows) break;
                    InRows = false;
                    return Event.ResultEnd;
                case 'E':
                    _error ??= _session.ReadError(frame).Of(_sent.Peek().Command);
                    InRows = false;
                    break;
                case 'I':
                    _session.Out.Clear();
                    _session.Out.Begin('f');
                    _session.Out.Str("this call sends no data: use CopyIn or Load for COPY FROM STDIN");
                    _session.Out.End();
                    using (_operation.Wait(ct)) await _session.Flush(async).ConfigureAwait(false);
                    break;
                case 'R':
                    _session.SetReady(frame);
                    _sent.Dequeue();
                    _operation.Answered();
                    _stoppedRows &= _error is not null;
                    if (_error is not null) return Event.Done;
                    Completed++;
                    break;
                default:
                    throw NucleusException.Protocol($"'{frame.Kind}' in a statement's reply");
            }
        }
    }

    private void ReadDone(Frame frame)
    {
        var (command, count) = _session.ReadDone(frame);
        var request = _sent.Peek();
        request.Ended?.Invoke(command, count);
        (Command, Count) = (command, count);
        if (command is "INSERT" or "UPDATE" or "DELETE" or "MERGE" or "COPY") Affected = Math.Max(Affected, 0) + count;
    }

    // ----------------------------------------------------------- sending

    /// <summary>Puts <paramref name="request"/> into <paramref name="to"/>, whole or not at all.</summary>
    private void Encode(WireWriter to, Request request)
    {
        int at = to.Length;
        try
        {
            to.Begin(request.Kind);
            if (request.Body is not null)
            {
                request.Body(to);
            }
            else
            {
                if (request.Parameters.Count > ushort.MaxValue) throw new NucleusException("more than 65535 parameters", "54000");
                to.Str(request.Sql);
                to.U8(0);
                to.I32(_fetch);
                to.U16(request.Parameters.Count);
                foreach (var p in request.Parameters) Values.Write(to, p.Value, p.Type);
            }
            to.End();
        }
        catch
        {
            to.Truncate(at);
            throw;
        }
        if (to == _session.Out) _sent.Enqueue(request);
    }

    /// <summary>The next requests, as many as the way of sending has go at once: false when there are none.</summary>
    private async ValueTask<bool> SendMore(bool async, CancellationToken ct)
    {
        var output = _session.Out;
        output.Clear();
        if (_operation.Stopping) DropForStop();
        try
        {
            Fill(output);
        }
        catch
        {
            // None of these has been sent.
            _sent.Clear();
            output.Clear();
            throw;
        }
        if (_sent.Count == 0) return false;
        await Send(async, ct).ConfigureAwait(false);
        return true;
    }

    private void Fill(WireWriter output)
    {
        while (true)
        {
            if (_held is not null)
            {
                output.Raw(_held.Written.Span);
                _sent.Enqueue(_heldRequest!);
                _held = null;
            }
            else if (!_noMore && _requests.MoveNext())
            {
                if (_sent.Count == 0)
                {
                    Encode(output, _requests.Current);
                }
                else
                {
                    var next = new WireWriter();
                    Encode(next, _requests.Current);
                    (_held, _heldRequest) = (next, _requests.Current);
                    if (output.Length + next.Length > Window) break;
                    continue;
                }
            }
            else
            {
                _noMore = true;
                if (_commits)
                {
                    _commits = false;
                    Encode(output, new Request("COMMIT", Request.None) { Ended = Committed });
                }
                break;
            }
            if (_sending == Sending.InTurn) break;
        }
    }

    /// <summary>Asked to stop between two requests: no more are sent.</summary>
    private void DropForStop()
    {
        bool more = _held is not null || _commits || (!_noMore && _requests.MoveNext());
        DropUnsent();
        if (more) throw _operation.Explain(new NucleusException("canceling statement due to user request", "57014"));
    }

    /// <summary>The server commits a failed block by rolling it back: not to be taken for a commit.</summary>
    private void Committed(string command, long count)
    {
        if (command != "COMMIT") _error ??= new NucleusException("the transaction was rolled back, not committed", "25P02");
    }

    /// <summary>Sends what <see cref="Encode"/> put into the session's buffer.</summary>
    private async ValueTask Send(bool async, CancellationToken ct)
    {
        foreach (var _ in _sent) _operation.Sent(_session.CountRequest());
        try
        {
            using (_operation.Wait(ct)) await _session.Flush(async).ConfigureAwait(false);
            _flushed = true;
        }
        catch
        {
            NothingSent = !_flushed && _sent.Count == 1 && !_operation.Stopping;
            throw;
        }
    }

    // ---------------------------------------------------- results read whole

    /// <summary>The current row's values; NULL as null.</summary>
    internal object?[] ReadRow()
    {
        var r = _session.Body(Row);
        var row = new object?[Columns.Length];
        for (int i = 0; i < row.Length; i++) row[i] = Values.Read(ref r, Columns[i].ElementTag);
        return row;
    }

    /// <summary>Reads what a started execution gives: its last result.</summary>
    internal async ValueTask<Result> ReadAll(bool more, bool async, CancellationToken ct)
    {
        NucleusColumn[] columns = [];
        List<object?[]> rows = [];
        try
        {
            for (; more; more = await NextResult(async, ct).ConfigureAwait(false))
            {
                (columns, rows) = (Columns, []);
                while (await NextRow(async, ct).ConfigureAwait(false)) rows.Add(ReadRow());
            }
        }
        catch when (!Ended)
        {
            // A value .NET cannot hold: the rest is passed over, the connection keeps its place.
            await Finish(async, true, default).ConfigureAwait(false);
            throw;
        }
        return new Result(columns, rows, Command, Count);
    }

    /// <summary>Runs one request on a session: its result.</summary>
    internal static async ValueTask<Result> Run(Session session, Request request, int timeout, NucleusConnectionStringBuilder config, bool async, CancellationToken ct)
    {
        var x = new Execution(session, [request], Sending.InTurn, 0, timeout, config);
        await x.Start(async, ct).ConfigureAwait(false);
        return await x.ReadAll(await x.NextResult(async, ct).ConfigureAwait(false), async, ct).ConfigureAwait(false);
    }
}

/// <summary>A result read whole.</summary>
internal sealed record Result(NucleusColumn[] Columns, List<object?[]> Rows, string Command, long Count)
{
    /// <summary>The rows by column name.</summary>
    internal List<IReadOnlyDictionary<string, object?>> Records() => Rows.ConvertAll(row =>
    {
        var record = new Dictionary<string, object?>(row.Length);
        for (int i = 0; i < row.Length; i++) record[Columns[i].Name] = row[i];
        return (IReadOnlyDictionary<string, object?>)record;
    });
}
