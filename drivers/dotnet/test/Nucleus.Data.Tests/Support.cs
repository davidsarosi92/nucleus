// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Collections;
using System.Net;
using System.Net.Sockets;
using System.Runtime.CompilerServices;

namespace Nucleus.Data.Tests;

internal static partial class Tests
{
    private const string LongQuery = "SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b WHERE a.a + b.b = -1";

    private static string? Env(string name) => Environment.GetEnvironmentVariable(name) is { Length: > 0 } v ? v : null;
    private static string Need(string name) => Env(name) ?? throw new SkipException($"no {name}");
    private static void NeedCancel()
    {
        if (Older) throw new SkipException("a server from before protocol 17");
    }

    private static NucleusConnectionStringBuilder Settings(Action<NucleusConnectionStringBuilder>? with = null)
    {
        var b = new NucleusConnectionStringBuilder
        {
            Host = Env("NUCLEUS_HOST") ?? "127.0.0.1",
            Port = int.Parse(Env("NUCLEUS_PORT") ?? "20035"),
            Pooling = false,
        };
        with?.Invoke(b);
        return b;
    }

    /// <summary>A server from before 0.4.8: it cancels nothing, and has no <c>SHOW timezone</c>.</summary>
    private static bool Older => Env("NUCLEUS_NO_CANCEL") is not null;

    private static NucleusConnection Connect(Action<NucleusConnectionStringBuilder>? with = null)
    {
        var c = new NucleusConnection(Settings(with).ConnectionString);
        c.Open();
        return c;
    }

    private static NucleusConnection ConnectTls(Action<NucleusConnectionStringBuilder>? with = null)
    {
        string ca = Need("NUCLEUS_TLS_CA");
        return Connect(b =>
        {
            b.TlsCa = ca;
            with?.Invoke(b);
        });
    }

    private static string Table() => "net_" + Guid.NewGuid().ToString("N")[..8];

    private static int Run(NucleusConnection c, string sql, params object?[] parameters)
    {
        using var command = c.CreateCommand(sql, parameters);
        return command.ExecuteNonQuery();
    }

    private static object? Scalar(NucleusConnection c, string sql, params object?[] parameters)
    {
        using var command = c.CreateCommand(sql, parameters);
        return command.ExecuteScalar();
    }

    /// <summary>The rows of the last result; NULL as null.</summary>
    private static List<object?[]> Rows(NucleusConnection c, string sql, params object?[] parameters)
    {
        using var command = c.CreateCommand(sql, parameters);
        using var r = command.ExecuteReader();
        var rows = new List<object?[]>();
        while (r.Read())
        {
            object[] row = new object[r.FieldCount];
            r.GetValues(row);
            rows.Add(Array.ConvertAll(row, v => v is DBNull ? null : (object?)v));
        }
        return rows;
    }

    // ------------------------------------------------------------- checks

    private static string Show(object? v) => v switch
    {
        null => "null",
        string s => $"\"{s}\"",
        IEnumerable e => "[" + string.Join(", ", e.Cast<object?>().Select(Show)) + "]",
        _ => $"{v} ({v.GetType().Name})",
    };

    private static bool Same(object? a, object? b) => a is IList x && b is IList y
        ? x.Count == y.Count && x.Cast<object?>().Zip(y.Cast<object?>()).All(p => Same(p.First, p.Second))
        : Equals(a, b);

    private static void Equal(object? expected, object? got, [CallerArgumentExpression(nameof(got))] string what = "", [CallerLineNumber] int line = 0)
    {
        if (!Same(expected, got)) throw new FailedException($"line {line}: {what} is {Show(got)}, not {Show(expected)}");
    }

    private static void True(bool holds, [CallerArgumentExpression(nameof(holds))] string what = "", [CallerLineNumber] int line = 0)
    {
        if (!holds) throw new FailedException($"line {line}: not so: {what}");
    }

    private static T Throws<T>(Action call, string? state = null, [CallerLineNumber] int line = 0) where T : Exception
    {
        try
        {
            call();
        }
        catch (T e)
        {
            if (state is not null) Equal(state, (e as NucleusException)?.SqlState, $"the state of \"{e.Message}\"", line);
            return e;
        }
        throw new FailedException($"line {line}: no {typeof(T).Name}");
    }

    private static NucleusException Fails(string state, Action call, [CallerLineNumber] int line = 0) => Throws<NucleusException>(call, state, line);

    private static async Task<T> ThrowsAsync<T>(Func<Task> call, string? state = null, [CallerLineNumber] int line = 0) where T : Exception
    {
        try
        {
            await call();
        }
        catch (T e)
        {
            if (state is not null) Equal(state, (e as NucleusException)?.SqlState, $"the state of \"{e.Message}\"", line);
            return e;
        }
        throw new FailedException($"line {line}: no {typeof(T).Name}");
    }

    /// <summary>A way to the server that can be cut, or go silent, at a chosen byte.</summary>
    private sealed class Proxy : IDisposable
    {
        private readonly TcpListener _listener = new(IPAddress.Loopback, 0);
        private readonly List<Socket> _sockets = [];

        internal Proxy()
        {
            _listener.Start();
            _ = Task.Run(async () =>
            {
                while (true)
                {
                    var client = await _listener.AcceptSocketAsync();
                    var server = new Socket(SocketType.Stream, ProtocolType.Tcp);
                    await server.ConnectAsync(Env("NUCLEUS_HOST") ?? "127.0.0.1", int.Parse(Env("NUCLEUS_PORT") ?? "20035"));
                    client.NoDelay = server.NoDelay = true;
                    lock (_sockets) _sockets.AddRange([client, server]);
                    _ = Pump(client, server, false);
                    _ = Pump(server, client, true);
                }
            });
        }

        internal int Port => ((IPEndPoint)_listener.LocalEndpoint).Port;

        /// <summary>Bytes of the server's still let through; then the connection is cut.</summary>
        internal long Left = long.MaxValue;

        private async Task Pump(Socket from, Socket to, bool counted)
        {
            byte[] buffer = new byte[16384];
            try
            {
                int n;
                while ((n = await from.ReceiveAsync(buffer)) > 0)
                {
                    int pass = counted ? (int)Math.Min(n, Math.Max(0, Interlocked.Read(ref Left))) : n;
                    if (counted && Left != long.MaxValue) Interlocked.Add(ref Left, -n);
                    if (pass > 0) await to.SendAsync(buffer.AsMemory(0, pass));
                    if (pass < n) break;
                }
            }
            catch (Exception e) when (e is SocketException or ObjectDisposedException)
            {
                // Cut.
            }
            End(from);
            End(to);
        }

        /// <summary>Closes with a FIN: a reset alone is lost now and then on macOS, its peer then waiting on.</summary>
        private static void End(Socket s)
        {
            try
            {
                s.Shutdown(SocketShutdown.Both);
            }
            catch (Exception e) when (e is SocketException or ObjectDisposedException)
            {
                // Closed already.
            }
            s.Dispose();
        }

        internal void Cut()
        {
            lock (_sockets)
            {
                foreach (var s in _sockets) End(s);
                _sockets.Clear();
            }
        }

        public void Dispose()
        {
            _listener.Stop();
            Cut();
        }
    }
}
