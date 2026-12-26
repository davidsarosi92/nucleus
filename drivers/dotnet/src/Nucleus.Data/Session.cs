// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Buffers.Binary;
using System.Net;
using System.Net.Security;
using System.Net.Sockets;

namespace Nucleus.Data;

/// <summary>The server's role, as it says at the login.</summary>
public enum NucleusServerRole
{
    /// <summary>A primary taking writes.</summary>
    Primary = 0,
    /// <summary>A replica.</summary>
    Replica = 1,
    /// <summary>A primary taking none (no lease, stepped down; a witness).</summary>
    ReadOnly = 2,
}

/// <summary>A message in the session's buffer, there until the next is read.</summary>
internal readonly record struct Frame(char Kind, int Start, int Length);

/// <summary>
/// One session with a server: its socket, its login, frames in and out, and the statement that runs
/// (<see cref="Operation"/>). Methods taking <c>async</c> block when it is false and have ended when
/// they return; one body serves both.
/// </summary>
internal sealed class Session : IDisposable
{
    /// <summary>The protocol's version spoken (nucleus DOCS.md section 10, Versions).</summary>
    internal const int ProtocolVersion = 17;
    /// <summary>The oldest taken: the first with a role in its Welcome.</summary>
    private const int OldestVersion = 12;

    private const int BufferSize = 32 << 10;

    internal const byte Idle = 0, InBlock = 1, FailedBlock = 2;

    private readonly NucleusConnectionStringBuilder _config;
    private readonly Socket _socket;
    private readonly Stream _stream;
    private readonly EndPoint _reached;
    private readonly bool _tls;
    private byte[] _buffer = new byte[BufferSize];
    private int _start, _end;
    private byte[] _secret = [];
    private int _version;
    private int _dead;
    private Operation? _operation;
    private Timer? _timer;
    private readonly object _gate = new();

    private Session(NucleusConnectionStringBuilder config, Socket socket, Stream stream, EndPoint reached, bool tls, string host, int port)
    {
        (_config, _socket, _stream, _reached, _tls, Host, Port) = (config, socket, stream, reached, tls, host, port);
        Born = Environment.TickCount64;
    }

    internal string Host { get; }
    internal int Port { get; }
    internal uint Id { get; private set; }
    internal string ServerVersion { get; private set; } = "";
    internal NucleusServerRole Role { get; private set; }

    /// <summary>The transaction status the last Ready brought.</summary>
    internal byte Status { get; private set; }

    /// <summary>The newest commit token a Ready brought.</summary>
    internal ulong LastCommit { get; set; }

    /// <summary>The requests sent, numbered as the server does (nucleus DOCS.md section 10, Cancellation).</summary>
    internal long Requests { get; private set; }

    /// <summary>The number of requests at which the session was as its login left it.</summary>
    internal long CleanAt { get; set; }

    /// <summary>When it was made and when it became idle (<see cref="Environment.TickCount64"/>).</summary>
    internal long Born { get; }
    internal long IdleSince { get; set; }

    /// <summary>What is to be sent next.</summary>
    internal WireWriter Out { get; } = new();

    /// <summary>The socket is closed: nothing more can be asked.</summary>
    internal bool IsDead => Volatile.Read(ref _dead) != 0;

    /// <summary>It died in a transaction block.</summary>
    internal bool LostBlock { get; set; }

    internal bool CanCancel => _version >= 17;

    // --------------------------------------------------------- connecting

    /// <summary>A session with the server the settings ask for.</summary>
    /// <param name="config">The settings.</param>
    /// <param name="spoil">A test's change to the TLS session's channel binding.</param>
    /// <param name="async">Whether to wait without a thread.</param>
    /// <param name="ct">Gives up.</param>
    internal static async ValueTask<Session> Open(NucleusConnectionStringBuilder config, Func<byte[], byte[]>? spoil, bool async, CancellationToken ct)
    {
        var servers = config.Servers();
        if (config.LoadBalance) Random.Shared.Shuffle(System.Runtime.InteropServices.CollectionsMarshal.AsSpan(servers));
        if (!config.IsCluster) return await OpenOne(config, servers[0].Host, servers[0].Port, spoil, async, ct).ConfigureAwait(false);

        Session? primary = null;
        NucleusException? last = null;
        try
        {
            foreach (var (host, port) in servers)
            {
                Session s;
                try
                {
                    s = await OpenOne(config, host, port, spoil, async, ct).ConfigureAwait(false);
                }
                catch (NucleusException e)
                {
                    last = e;
                    continue;
                }
                bool fits = config.Target switch
                {
                    NucleusTarget.Any => true,
                    NucleusTarget.Primary => s.Role == NucleusServerRole.Primary,
                    _ => s.Role == NucleusServerRole.Replica,
                };
                if (fits) return s;
                if (config.Target == NucleusTarget.PreferReplica && s.Role == NucleusServerRole.Primary && primary is null)
                {
                    primary = s;
                    continue;
                }
                string role = s.Role switch
                {
                    NucleusServerRole.Replica => "a replica",
                    NucleusServerRole.Primary => "a primary",
                    _ => "a primary taking no writes",
                };
                last = new NucleusException($"{host}:{port} is {role}", "08006");
                s.Dispose();
            }
            if (primary is null) throw last!;
            (var found, primary) = (primary, null);
            return found;
        }
        finally
        {
            primary?.Dispose();
        }
    }

    /// <summary><see cref="Open"/>, tried again for the failover timeout: a new primary being elected.</summary>
    internal static async ValueTask<Session> OpenAgain(NucleusConnectionStringBuilder config, bool async, CancellationToken ct)
    {
        long until = Environment.TickCount64 + config.FailoverTimeout * 1000L;
        for (int wait = 50; ; wait = Math.Min(wait * 2, 1000))
        {
            try
            {
                return await Open(config, null, async, ct).ConfigureAwait(false);
            }
            catch (NucleusException) when (Environment.TickCount64 + wait < until)
            {
                if (async) await Task.Delay(wait, ct).ConfigureAwait(false);
                else Thread.Sleep(wait);
            }
        }
    }

    private static async ValueTask<Session> OpenOne(NucleusConnectionStringBuilder config, string host, int port, Func<byte[], byte[]>? spoil, bool async, CancellationToken ct)
    {
        string where = host[0] == '/' ? host : $"{host}:{port}";
        ct.ThrowIfCancellationRequested();
        using var limit = CancellationTokenSource.CreateLinkedTokenSource(ct);
        if (config.ConnectTimeout > 0) limit.CancelAfter(TimeSpan.FromSeconds(config.ConnectTimeout));
        Session? s = null;
        try
        {
            if (host[0] == '/')
            {
                if (config.Tls) throw new NucleusException("TLS is not offered on a Unix socket", "22023");
                s = await Dial(config, new UnixDomainSocketEndPoint(host), host, port, async, limit.Token).ConfigureAwait(false);
            }
            else
            {
                Exception? last = null;
                foreach (var address in await Resolve(host, async, limit.Token).ConfigureAwait(false))
                {
                    try
                    {
                        s = await Dial(config, new IPEndPoint(address, port), host, port, async, limit.Token).ConfigureAwait(false);
                        break;
                    }
                    catch (SocketException e) when (!limit.IsCancellationRequested)
                    {
                        last = e;
                    }
                }
                if (s is null) throw last ?? new SocketException((int)SocketError.HostNotFound);
            }
            using (limit.Token.UnsafeRegister(static x => ((Session)x!).Abort(), s))
            {
                await s.Login(spoil, async).ConfigureAwait(false);
            }
            if (s.IsDead) throw new IOException("closed");
            return s;
        }
        catch (Exception e)
        {
            s?.Abort();
            if (ct.IsCancellationRequested) throw new OperationCanceledException("connecting was cancelled", e, ct);
            if (limit.IsCancellationRequested)
                throw NucleusException.Unreachable(where, new TimeoutException($"no answer within {config.ConnectTimeout} s", e));
            if (e is NucleusException or OperationCanceledException or ArgumentException) throw;
            throw NucleusException.Unreachable(where, e);
        }
    }

    private static async ValueTask<IPAddress[]> Resolve(string host, bool async, CancellationToken ct)
    {
        if (IPAddress.TryParse(host, out var literal)) return [literal];
        var found = Dns.GetHostAddressesAsync(host, ct);
        if (async) return await found.ConfigureAwait(false);
        // (The synchronous call has no time limit.)
        Task.WaitAny([found], ct);
        return found.GetAwaiter().GetResult();
    }

    /// <summary>A connection to <paramref name="to"/>, over TLS when the settings ask for it.</summary>
    private static async ValueTask<Session> Dial(NucleusConnectionStringBuilder config, EndPoint to, string host, int port, bool async, CancellationToken ct)
    {
        bool unix = to is UnixDomainSocketEndPoint;
        var socket = unix ? new Socket(AddressFamily.Unix, SocketType.Stream, ProtocolType.Unspecified)
            : new Socket(to.AddressFamily, SocketType.Stream, ProtocolType.Tcp);
        try
        {
            // Closing the socket ends a wait on it, whichever way it waits.
            using var stop = ct.UnsafeRegister(static x => ((Socket)x!).Dispose(), socket);
            if (!unix)
            {
                socket.NoDelay = true;
                socket.SetSocketOption(SocketOptionLevel.Socket, SocketOptionName.KeepAlive, true);
            }
            if (async) await socket.ConnectAsync(to, ct).ConfigureAwait(false);
            else socket.Connect(to);
            Stream stream = config.Tls && !unix
                ? await Nucleus.Data.Tls.Handshake(socket, host, config, async, ct).ConfigureAwait(false)
                : new NetworkStream(socket, ownsSocket: true);
            return new Session(config, socket, stream, to, config.Tls && !unix, host, port);
        }
        catch
        {
            socket.Dispose();
            throw;
        }
    }

    private async ValueTask Login(Func<byte[], byte[]>? spoil, bool async)
    {
        string user = _config.Username, password = _config.Password ?? "";
        string? token = string.IsNullOrEmpty(_config.Token) ? null : _config.Token;
        Out.Begin('H');
        Out.U16(ProtocolVersion);
        Out.Str(user);
        Out.Str(_config.Database);
        Out.Str("");
        Out.Str(_config.ApplicationName);
        Out.End();
        await Flush(async).ConfigureAwait(false);

        Scram? scram = null;
        bool asked = false;
        for (; ; )
        {
            var frame = await Read(async).ConfigureAwait(false);
            switch (frame.Kind)
            {
                case 'A':
                    string message = Body(frame).Str();
                    string? answer;
                    if (scram is not null)
                    {
                        answer = scram.Respond(message);
                    }
                    else
                    {
                        if (asked) throw NucleusException.Protocol("authentication asked for twice");
                        string[] offered = message.Split(' ');
                        if (token is not null)
                        {
                            // OAUTHBEARER's initial response (RFC 7628).
                            if (!offered.Contains("OAUTHBEARER")) throw new NucleusException("the server does not take identity tokens", "28000");
                            answer = $"n,,\u0001auth=Bearer {token}\u0001\u0001";
                        }
                        else if (offered.Contains("SCRAM-SHA-256"))
                        {
                            byte[]? binding = _tls ? Nucleus.Data.Tls.ServerEndPoint(((SslStream)_stream).RemoteCertificate) : null;
                            if (binding is not null && spoil is not null) binding = spoil(binding);
                            scram = new Scram(password, binding, offered.Contains("SCRAM-SHA-256-PLUS"));
                            answer = scram.First();
                        }
                        else if (offered.Contains("PLAIN"))
                        {
                            // A directory checks this role's password: the password itself (RFC 4616), never without TLS.
                            if (!_tls) throw new NucleusException("the server asks for the password itself, which is sent over TLS only", "28000");
                            answer = $"\0{user}\0{password}";
                        }
                        else
                        {
                            throw new NucleusException($"no way to log in that the driver knows: {message}", "28000");
                        }
                        asked = true;
                    }
                    if (answer is not null)
                    {
                        Out.Begin('a');
                        Out.Str(answer);
                        Out.End();
                        await Flush(async).ConfigureAwait(false);
                    }
                    break;
                case 'W':
                    if (scram is { Verified: false }) throw new NucleusException("the server did not prove that it knows the password", "28000");
                    ReadWelcome(frame);
                    break;
                case 'R':
                    if (_version == 0) throw NucleusException.Protocol("Ready before Welcome");
                    SetReady(frame);
                    return;
                case 'E':
                    throw ReadError(frame);
                default:
                    throw NucleusException.Protocol($"'{frame.Kind}' in the login");
            }
        }
    }

    private void ReadWelcome(Frame frame)
    {
        var r = Body(frame);
        _version = r.U16();
        ServerVersion = r.Str();
        Id = r.U32();
        if (_version is < OldestVersion or > ProtocolVersion)
            throw new NucleusException($"{ServerVersion} speaks version {_version} of the protocol; the driver needs {OldestVersion} to {ProtocolVersion}", "08P01");
        Role = (NucleusServerRole)r.U8();
        if (_version >= 17) _secret = r.Take(16).ToArray();
    }

    // ------------------------------------------------------------ frames

    /// <summary>The body of <paramref name="frame"/>, the last one read.</summary>
    internal WireReader Body(Frame frame) => new(_buffer.AsSpan(frame.Start, frame.Length));

    /// <summary>The buffer frames are read into; a frame's place in it is <see cref="Frame.Start"/>.</summary>
    internal byte[] Buffer => _buffer;

    /// <summary>The next frame if it is here whole.</summary>
    internal bool TryRead(out Frame frame)
    {
        frame = default;
        int have = _end - _start;
        if (have < 5) return false;
        uint length = BinaryPrimitives.ReadUInt32LittleEndian(_buffer.AsSpan(_start + 1));
        if (length > WireWriter.MaxBody) throw NucleusException.Protocol("a message of more than 1 GiB");
        if (have < 5 + (int)length) return false;
        frame = new Frame((char)_buffer[_start], _start + 5, (int)length);
        _start += 5 + (int)length;
        return true;
    }

    /// <summary>Whether the next frame is here whole, and of <paramref name="kind"/>.</summary>
    internal bool TryPeek(char kind)
    {
        int have = _end - _start;
        return have >= 5 && _buffer[_start] == kind
            && BinaryPrimitives.ReadUInt32LittleEndian(_buffer.AsSpan(_start + 1)) <= (uint)(have - 5);
    }

    /// <summary>The next frame, waited for.</summary>
    internal async ValueTask<Frame> Read(bool async)
    {
        Frame frame;
        while (!TryRead(out frame))
        {
            int have = _end - _start;
            int need = have < 5 ? 5 : 5 + BinaryPrimitives.ReadInt32LittleEndian(_buffer.AsSpan(_start + 1));
            if (have == 0)
            {
                // A huge frame's buffer is not kept.
                if (_buffer.Length > 1 << 20) _buffer = new byte[BufferSize];
                _start = _end = 0;
            }
            if (_start + need > _buffer.Length || _end == _buffer.Length)
            {
                var to = need > _buffer.Length ? new byte[need] : _buffer;
                _buffer.AsSpan(_start, have).CopyTo(to);
                (_buffer, _start, _end) = (to, 0, have);
            }
            int n = async ? await _stream.ReadAsync(_buffer.AsMemory(_end)).ConfigureAwait(false) : _stream.Read(_buffer, _end, _buffer.Length - _end);
            if (n == 0) throw new EndOfStreamException("the server closed it");
            _end += n;
        }
        return frame;
    }

    /// <summary>Sends <see cref="Out"/>.</summary>
    internal async ValueTask Flush(bool async)
    {
        if (async) await _stream.WriteAsync(Out.Written).ConfigureAwait(false);
        else _stream.Write(Out.Written.Span);
        Out.Clear();
    }

    /// <summary>The number of the request (<c>Q</c>, <c>O</c>, <c>w</c>, <c>k</c>) put into <see cref="Out"/> now.</summary>
    internal long CountRequest() => ++Requests;

    /// <summary>A <c>K</c>'s command and count.</summary>
    internal (string Command, long Count) ReadDone(Frame frame)
    {
        var r = Body(frame);
        return (r.Str(), r.I64());
    }

    internal void SetReady(Frame frame)
    {
        var r = Body(frame);
        Status = r.U8();
        if (r.Remaining >= 8) LastCommit = Math.Max(LastCommit, (ulong)r.I64());
    }

    internal NucleusException ReadError(Frame frame)
    {
        var r = Body(frame);
        string code = r.Str(), message = r.Str();
        string hint = r.Remaining > 0 ? r.Str() : "";
        return new NucleusException(message, code, hint.Length > 0 ? hint : null);
    }

    internal NucleusColumn[] ReadColumns(Frame frame)
    {
        var r = Body(frame);
        var columns = new NucleusColumn[r.U16()];
        for (int i = 0; i < columns.Length; i++)
        {
            string name = r.Str();
            byte tag = r.U8(), element = 0;
            string type;
            if (tag == Tag.Array)
            {
                element = r.U8();
                type = Tag.Name(element) + "[]";
            }
            else
            {
                type = tag is Tag.Ext or Tag.Enum ? r.Str() : Tag.Name(tag);
            }
            columns[i] = new NucleusColumn(name, tag, element, type);
        }
        return columns;
    }

    // ------------------------------------------------------ the statement

    /// <summary>Takes the session for a statement: one at a time.</summary>
    internal void Enter(Operation operation)
    {
        lock (_gate)
        {
            if (_operation is not null)
                throw new InvalidOperationException("the connection is busy: a reader on it is open, or another call has not ended (a statement at a time)");
            _operation = operation;
        }
    }

    /// <summary>The statement has ended: a cancellation of it does nothing from now on.</summary>
    internal void Leave(Operation operation)
    {
        lock (_gate)
        {
            if (_operation == operation) _operation = null;
            operation.Finished = true;
        }
    }

    /// <summary>Closes the socket if <paramref name="operation"/> still runs, never under the one after it.</summary>
    internal void AbortIf(Operation operation)
    {
        lock (_gate)
        {
            if (_operation == operation) Abort();
        }
    }

    /// <summary>Has <see cref="Operation.OnTimer"/> called for the statement that runs at its deadline.</summary>
    internal void SetTimer(int milliseconds)
    {
        _timer ??= new Timer(static x => ((Session)x!).OnTimer(), this, Timeout.Infinite, Timeout.Infinite);
        _timer.Change(milliseconds, Timeout.Infinite);
    }

    private void OnTimer()
    {
        // (Late, it may find the next statement here: that one's own deadline is looked at.)
        Operation? now;
        lock (_gate) now = _operation;
        now?.OnTimer();
    }

    /// <summary>
    /// Asks the server to stop request <paramref name="request"/> of this session, on a connection
    /// of its own: whether it was still to be answered. Answered already, nothing is stopped — the
    /// message names that request and no other.
    /// </summary>
    internal async Task<bool> Cancel(long request, CancellationToken ct)
    {
        var s = await Dial(_config, _reached, Host, Port, true, ct).ConfigureAwait(false);
        using var stop = ct.UnsafeRegister(static x => ((Session)x!).Abort(), s);
        try
        {
            s.Out.Begin('q');
            s.Out.U16(ProtocolVersion);
            s.Out.I32((int)Id);
            s.Out.Raw(_secret);
            s.Out.I64(request);
            s.Out.End();
            await s.Flush(true).ConfigureAwait(false);
            var frame = await s.Read(true).ConfigureAwait(false);
            return frame.Kind == 'K' && s.ReadDone(frame).Count != 0;
        }
        finally
        {
            s.Abort();
        }
    }

    // ------------------------------------------------------------ ending

    /// <summary>
    /// Whether an idle session's server has ended it, with no round trip: its socket at its end, or
    /// holding bytes nobody asked for.
    /// </summary>
    internal bool HungUp()
    {
        if (IsDead || _end != _start) return true;
        try
        {
            return _socket.Poll(0, SelectMode.SelectRead);
        }
        catch (Exception e) when (e is SocketException or ObjectDisposedException)
        {
            return true;
        }
    }

    /// <summary>Closes the socket now: whatever waits on it fails.</summary>
    internal void Abort()
    {
        if (Interlocked.Exchange(ref _dead, 1) != 0) return;
        LostBlock = Status != Idle;
        _timer?.Dispose();
        _socket.Dispose();
    }

    /// <summary>Says Bye and closes.</summary>
    public void Dispose()
    {
        if (!IsDead)
        {
            try
            {
                // Five bytes: the socket's buffer has room, or the server is gone.
                _socket.SendTimeout = 1000;
                Out.Clear();
                Out.Begin('X');
                Out.End();
                _stream.Write(Out.Written.Span);
            }
            catch (Exception e) when (e is IOException or SocketException or ObjectDisposedException or InvalidOperationException or NotSupportedException)
            {
                // Closing anyway.
            }
        }
        Abort();
    }
}
