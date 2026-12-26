// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Collections.Concurrent;

namespace Nucleus.Data;

/// <summary>
/// Sessions lent and given back: at most <c>Maximum Pool Size</c>, <c>Minimum Pool Size</c> of them
/// kept open. One given back is left as its login left it — its transaction rolled back, then
/// <c>DISCARD ALL</c> — before it is lent again; one that broke, cannot be left clean, or has lived
/// its <c>Connection Lifetime</c> is closed. An idle one that its server ended is seen before it is
/// lent, with no round trip.
/// </summary>
internal sealed class Pool : IDisposable
{
    private static readonly ConcurrentDictionary<string, Pool> Shared = new();
    /// <summary>The longest a session given back is waited for to be clean, milliseconds.</summary>
    private const int CleanTimeout = 10_000;

    private readonly NucleusConnectionStringBuilder _config;
    private readonly SemaphoreSlim _places;
    private readonly LinkedList<Session> _idle = new(); // The most recently used last.
    private readonly Timer? _sweep;
    private int _lent, _filling;
    private long _cleared = -1;
    private bool _discardAll = true, _closed;

    internal Pool(NucleusConnectionStringBuilder config)
    {
        _config = config;
        if (config.MaxPoolSize < 1 || config.MinPoolSize > config.MaxPoolSize)
            throw new ArgumentException("a pool needs a Maximum Pool Size of 1 or more, and no more than it as Minimum Pool Size");
        _places = new SemaphoreSlim(config.MaxPoolSize);
        if (config.ConnectionIdleLifetime > 0)
        {
            int every = (int)Math.Clamp(config.ConnectionIdleLifetime * 500L, 500, 60_000);
            // (Weakly: a data source forgotten is not kept by its timer.)
            var self = new WeakReference<Pool>(this);
            _sweep = new Timer(static x =>
            {
                if (((WeakReference<Pool>)x!).TryGetTarget(out var pool)) pool.Sweep();
            }, self, every, every);
        }
    }

    /// <summary>The pool of these settings, one for all the connections that have them.</summary>
    internal static Pool Of(NucleusConnectionStringBuilder config) =>
        Find(config) ?? Shared.GetOrAdd(config.ConnectionString, _ => new Pool(new NucleusConnectionStringBuilder(config.ConnectionString)));

    internal static Pool? Find(NucleusConnectionStringBuilder config) => Shared.GetValueOrDefault(config.ConnectionString);

    internal static void ClearAll()
    {
        foreach (var pool in Shared.Values) pool.Clear();
    }

    internal (int Idle, int Lent) Counts
    {
        get
        {
            lock (_idle) return (_idle.Count, _lent);
        }
    }

    // ------------------------------------------------------------ lending

    internal async ValueTask<Session> Rent(bool async, CancellationToken ct)
    {
        int wait = _config.ConnectTimeout == 0 ? Timeout.Infinite : NucleusConnection.Milliseconds(_config.ConnectTimeout);
        ObjectDisposedException.ThrowIf(_closed, this);
        if (!(async ? await _places.WaitAsync(wait, ct).ConfigureAwait(false) : _places.Wait(wait, ct)))
        {
            throw new NucleusException($"no connection came free within {_config.ConnectTimeout} s ({_config.MaxPoolSize} lent)", "53300",
                "Dispose connections sooner, or raise Maximum Pool Size.");
        }
        try
        {
            var s = TakeIdle() ?? await Session.Open(_config, null, async, ct).ConfigureAwait(false);
            lock (_idle) _lent++;
            Fill();
            return s;
        }
        catch
        {
            _places.Release();
            throw;
        }
    }

    private Session? TakeIdle()
    {
        while (true)
        {
            Session s;
            lock (_idle)
            {
                if (_idle.Last is not { } last) return null;
                s = last.Value;
                _idle.RemoveLast();
            }
            if (!Expired(s) && !s.HungUp()) return s;
            s.Dispose();
        }
    }

    private bool Expired(Session s) => s.Born <= Interlocked.Read(ref _cleared)
        || (_config.ConnectionLifetime > 0 && Environment.TickCount64 - s.Born >= _config.ConnectionLifetime * 1000L);

    /// <summary>Takes back a session, clean or closed; its place is free once it is either.</summary>
    internal async ValueTask Return(Session s, bool async)
    {
        bool keep = false;
        try
        {
            keep = !_closed && !Expired(s) && await Clean(s, async).ConfigureAwait(false);
        }
        finally
        {
            lock (_idle)
            {
                _lent--;
                keep = keep && !_closed;
                if (keep)
                {
                    s.IdleSince = Environment.TickCount64;
                    _idle.AddLast(s);
                }
            }
            if (!keep) s.Dispose();
            _places.Release();
        }
    }

    /// <summary>Whether <paramref name="s"/> was left as its login left it.</summary>
    private async ValueTask<bool> Clean(Session s, bool async)
    {
        if (s.IsDead) return false;
        if (s.Requests == s.CleanAt && s.Status == Session.Idle) return true;
        try
        {
            if (s.Status != Session.Idle) await Run("ROLLBACK").ConfigureAwait(false);
            if (_discardAll)
            {
                try
                {
                    await Run("DISCARD ALL").ConfigureAwait(false);
                }
                catch (NucleusException e) when (e.SqlState is "42601" or "0A000")
                {
                    // A server before 0.4.6 has none.
                    _discardAll = false;
                }
            }
            if (!_discardAll)
            {
                await Run("RESET ALL").ConfigureAwait(false);
                await Run("RESET ROLE").ConfigureAwait(false);
                await Run("UNSUBSCRIBE ALL").ConfigureAwait(false);
            }
            s.CleanAt = s.Requests;
            return s.Status == Session.Idle && !s.IsDead;
        }
        catch (Exception e) when (e is NucleusException or InvalidOperationException)
        {
            return false;
        }

        ValueTask<Result> Run(string sql) => Execution.Run(s, Request.Of(sql), CleanTimeout, _config, async, default);
    }

    // ------------------------------------------------------------ keeping

    /// <summary>Opens connections beside the caller while there are fewer than <c>Minimum Pool Size</c>.</summary>
    private void Fill()
    {
        if (_config.MinPoolSize == 0 || !Short() || Interlocked.Exchange(ref _filling, 1) != 0) return;
        _ = Task.Run(async () =>
        {
            try
            {
                while (Short() && _places.Wait(0))
                {
                    try
                    {
                        var s = await Session.Open(_config, null, true, default).ConfigureAwait(false);
                        bool keep;
                        lock (_idle)
                        {
                            keep = !_closed;
                            s.IdleSince = Environment.TickCount64;
                            if (keep) _idle.AddFirst(s);
                        }
                        if (!keep) s.Dispose();
                    }
                    finally
                    {
                        _places.Release();
                    }
                }
            }
            catch (NucleusException)
            {
                // The next that is lent one tries again.
            }
            finally
            {
                Volatile.Write(ref _filling, 0);
            }
        });

        bool Short()
        {
            lock (_idle) return !_closed && _idle.Count + _lent < _config.MinPoolSize;
        }
    }

    /// <summary>Closes the connections idle for too long.</summary>
    private void Sweep()
    {
        var old = new List<Session>();
        lock (_idle)
        {
            long now = Environment.TickCount64;
            while (_idle.First is { } first && _idle.Count + _lent > _config.MinPoolSize
                && now - first.Value.IdleSince >= _config.ConnectionIdleLifetime * 1000L)
            {
                old.Add(first.Value);
                _idle.RemoveFirst();
            }
        }
        foreach (var s in old) s.Dispose();
    }

    /// <summary>Closes the idle sessions now, the lent ones as they are given back.</summary>
    internal void Clear()
    {
        Interlocked.Exchange(ref _cleared, Environment.TickCount64);
        List<Session> all;
        lock (_idle)
        {
            all = [.. _idle];
            _idle.Clear();
        }
        foreach (var s in all) s.Dispose();
    }

    public void Dispose()
    {
        lock (_idle) _closed = true;
        _sweep?.Dispose();
        Clear();
    }
}
