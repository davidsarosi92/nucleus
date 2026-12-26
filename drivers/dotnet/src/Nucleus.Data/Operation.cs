// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

namespace Nucleus.Data;

/// <summary>
/// What runs on a session, from the first request to the last answer: how it is stopped — by a
/// token, by <see cref="NucleusCommand.Cancel"/>, by its time running out — and what the error is
/// then. Stopping asks the server for these requests alone, by their numbers, so one that comes
/// late never touches the statement after them.
/// </summary>
internal sealed class Operation(Session session, int timeout, int grace)
{
    private const int Running = 0, ByCancel = 1, ByToken = 2, ByTimeout = 3;

    private int _why;
    private long _first, _last, _deadline;
    private CancellationToken _token;
    private volatile bool _finished;

    internal bool Finished { get => _finished; set => _finished = value; }

    /// <summary>It was asked to stop.</summary>
    internal bool Stopping => Volatile.Read(ref _why) != Running;

    /// <summary>Request <paramref name="number"/> goes out.</summary>
    internal void Sent(long number)
    {
        if (Volatile.Read(ref _last) == 0) Volatile.Write(ref _first, number);
        Volatile.Write(ref _last, number);
    }

    /// <summary>The first of the requests sent and not answered has been.</summary>
    internal void Answered() => Volatile.Write(ref _first, _first + 1);

    /// <summary>A wait on the server, bounded by the time limit and by <paramref name="ct"/>; disposed when it is over.</summary>
    internal Waiting Wait(CancellationToken ct)
    {
        if (timeout > 0 && !Stopping)
        {
            Volatile.Write(ref _deadline, Environment.TickCount64 + timeout);
            session.SetTimer(timeout);
        }
        return new Waiting(this, ct.CanBeCanceled ? ct.UnsafeRegister(static (x, t) => ((Operation)x!).StopBy(t), this) : default);
    }

    internal readonly struct Waiting(Operation operation, CancellationTokenRegistration registration) : IDisposable
    {
        public void Dispose()
        {
            Volatile.Write(ref operation._deadline, 0);
            registration.Dispose();
        }
    }

    internal void OnTimer()
    {
        long deadline = Volatile.Read(ref _deadline);
        if (deadline == 0) return;
        long left = deadline - Environment.TickCount64;
        if (left > 0) session.SetTimer((int)left + 1);
        else Stop(ByTimeout);
    }

    private void StopBy(CancellationToken token)
    {
        if (Interlocked.CompareExchange(ref _why, ByToken, Running) != Running) return;
        _token = token;
        _ = Task.Run(StopAsync);
    }

    private void Stop(int why)
    {
        if (Interlocked.CompareExchange(ref _why, why, Running) == Running) _ = Task.Run(StopAsync);
    }

    /// <summary>Asks for the statement to stop, from any thread; returns once the server has the request.</summary>
    internal void Cancel()
    {
        if (Interlocked.CompareExchange(ref _why, ByCancel, Running) != Running) return;
        var asked = Task.Run(AskAsync);
        _ = asked.ContinueWith(_ => AbortLater(), TaskScheduler.Default);
        try
        {
            asked.Wait(grace);
        }
        catch (AggregateException)
        {
            // Not cancelled: DbCommand.Cancel does not say.
        }
    }

    private async Task StopAsync()
    {
        try
        {
            await AskAsync().ConfigureAwait(false);
        }
        catch (Exception)
        {
            // The server is not reached: the socket is closed below.
        }
        await AbortLater().ConfigureAwait(false);
    }

    /// <summary>Asks the server until one of the requests is stopped or all of them have ended.</summary>
    private async Task AskAsync()
    {
        if (!session.CanCancel) return;
        using var limit = new CancellationTokenSource(grace);
        while (!_finished)
        {
            // What is sent and not known to be answered: the server may be further than what was read here.
            for (long n = Volatile.Read(ref _first), last = Volatile.Read(ref _last); n <= last && !_finished; n++)
            {
                if (n > 0 && await session.Cancel(n, limit.Token).ConfigureAwait(false)) return;
            }
            // Nothing sent yet, or all answered: it ends by itself, or sends no more (Stopping).
            await Task.Delay(10, limit.Token).ConfigureAwait(false);
        }
    }

    /// <summary>A statement that has not ended in its grace: the server does not answer, so the connection is given up.</summary>
    private async Task AbortLater()
    {
        if (_finished) return;
        if (session.CanCancel) await Task.Delay(grace).ConfigureAwait(false);
        session.AbortIf(this);
    }

    /// <summary>The error the caller gets for <paramref name="e"/>.</summary>
    internal Exception Explain(NucleusException e)
    {
        // Its own 57014, or the connection given up after the grace.
        if (e.SqlState != "57014" && !(e.SqlState == "08006" && session.IsDead)) return e;
        return Volatile.Read(ref _why) switch
        {
            ByToken => new OperationCanceledException("the statement was cancelled", e, _token),
            ByTimeout => new NucleusException($"the statement did not end within its {timeout / 1000.0:0.###} s and was stopped",
                e.SqlState, "Command Timeout (or the command's CommandTimeout) sets the limit.", new TimeoutException(e.Message, e)),
            _ => e,
        };
    }
}
