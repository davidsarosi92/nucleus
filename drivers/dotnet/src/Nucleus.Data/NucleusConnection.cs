// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Data;
using System.Data.Common;
using System.Diagnostics.CodeAnalysis;

namespace Nucleus.Data;

/// <summary>
/// A connection to nucleus, over its own protocol. Closed, its session goes back to the pool of its
/// connection string (or of its <see cref="NucleusDataSource"/>). One statement at a time: while a
/// reader is open the connection is busy. Not for several threads at once —
/// <see cref="NucleusCommand.Cancel"/> aside.
/// </summary>
public sealed partial class NucleusConnection : DbConnection
{
    private readonly NucleusDataSource? _source;
    private NucleusConnectionStringBuilder _config;
    private string _connectionString;
    private Pool? _pool;
    private Session? _session;
    private NucleusDataReader? _reader;
    private bool _connecting;

    /// <summary>A connection by the defaults, or by a <see cref="ConnectionString"/> to be set.</summary>
    public NucleusConnection() : this((string?)null) { }

    /// <summary>A connection by <paramref name="connectionString"/>: <c>Host=…;Username=…</c> or <c>nucleus://…</c>.</summary>
    public NucleusConnection(string? connectionString)
    {
        _connectionString = connectionString ?? "";
        _config = new NucleusConnectionStringBuilder(connectionString);
    }

    internal NucleusConnection(NucleusDataSource source, NucleusConnectionStringBuilder config, Pool? pool)
    {
        _source = source;
        _config = config;
        _connectionString = config.ConnectionString;
        _pool = pool;
    }

    /// <summary>A test's change to the TLS session's channel binding.</summary>
    internal Func<byte[], byte[]>? SpoilBinding { get; set; }

    internal NucleusConnectionStringBuilder Config => _config;
    internal Session? Session => _session;
    internal NucleusTransaction? Transaction { get; set; }

    // --------------------------------------------------------- properties

    /// <summary>The settings; once opened without the password, unless <c>Persist Security Info</c> is on.</summary>
    [AllowNull]
    public override string ConnectionString
    {
        get => _connectionString;
        set
        {
            if (_session is not null || _connecting) throw new InvalidOperationException("the connection is open");
            if (_source is not null) throw new InvalidOperationException("the connection is its data source's");
            _config = new NucleusConnectionStringBuilder(value);
            _connectionString = value ?? "";
            _pool = null;
        }
    }

    /// <summary>The database named, or the branch.</summary>
    public override string Database => _config.Database;

    /// <summary>The server settled on, or those named.</summary>
    public override string DataSource => _session is { } s ? (s.Host[0] == '/' ? s.Host : $"{s.Host}:{s.Port}") : _config.Host;

    /// <summary>The server's version, <c>0.4.8</c>.</summary>
    public override string ServerVersion
    {
        get
        {
            string v = Need().ServerVersion;
            return v.StartsWith("nucleus ", StringComparison.Ordinal) ? v[8..] : v;
        }
    }

    /// <inheritdoc/>
    public override int ConnectionTimeout => _config.ConnectTimeout;

    /// <inheritdoc/>
    public override bool CanCreateBatch => true;

    /// <inheritdoc/>
    protected override DbProviderFactory DbProviderFactory => NucleusFactory.Instance;

    /// <summary>
    /// <see cref="ConnectionState.Broken"/> when the server is gone: close it and open it again. (A
    /// cluster's connects anew by itself at its next statement.)
    /// </summary>
    public override ConnectionState State =>
        _connecting ? ConnectionState.Connecting
        : _session is null ? ConnectionState.Closed
        : _session.IsDead && !_config.IsCluster ? ConnectionState.Broken
        : _reader is { IsClosed: false } ? ConnectionState.Open | ConnectionState.Fetching
        : ConnectionState.Open;

    /// <summary>The session's id, as <c>nc_catalog.sessions</c> has it.</summary>
    public long SessionId => Need().Id;

    /// <summary>The server's role, as it said at the login.</summary>
    public NucleusServerRole ServerRole => Need().Role;

    /// <summary>
    /// The newest commit this connection knows of, its own statements' among them: given to
    /// <see cref="WaitForCommitAsync"/> on a replica's connection, one's writes are read there.
    /// </summary>
    public ulong LastCommit => Need().LastCommit;

    /// <summary>Whether a transaction block is open, begun either way.</summary>
    public bool InTransaction => Need().Status != Session.Idle;

    // ------------------------------------------------- opening and closing

    /// <inheritdoc/>
    public override void Open()
    {
        var t = OpenCore(false, default);
        t.GetAwaiter().GetResult();
    }

    /// <inheritdoc/>
    public override Task OpenAsync(CancellationToken cancellationToken) => OpenCore(true, cancellationToken).AsTask();

    private async ValueTask OpenCore(bool async, CancellationToken ct)
    {
        if (State == ConnectionState.Broken) await CloseCore(async).ConfigureAwait(false);
        if (_session is not null || _connecting) throw new InvalidOperationException("the connection is open already");
        if (_config.Enlist && System.Transactions.Transaction.Current is not null)
            throw new NotSupportedException("the driver takes no part in a TransactionScope: use BeginTransaction, or Enlist=false to run outside the scope");
        _connecting = true;
        try
        {
            if (_source is not null) _source.ThrowIfDisposed();
            else if (_config.Pooling && SpoilBinding is null) _pool ??= Pool.Of(_config);
            _session = _pool is not null
                ? await _pool.Rent(async, ct).ConfigureAwait(false)
                : await Session.Open(_config, SpoilBinding, async, ct).ConfigureAwait(false);
            if (!_config.PersistSecurityInfo) _connectionString = _config.WithoutSecrets();
        }
        finally
        {
            _connecting = false;
        }
        OnStateChange(new StateChangeEventArgs(ConnectionState.Closed, ConnectionState.Open));
    }

    /// <summary>
    /// Gives the session back to the pool, or ends it: a reader left open is closed, a transaction
    /// not committed rolled back.
    /// </summary>
    public override void Close()
    {
        var t = CloseCore(false);
        t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="Close"/>
    public override Task CloseAsync() => CloseCore(true).AsTask();

    private async ValueTask CloseCore(bool async)
    {
        if (_session is null) return;
        await AbandonReader(async).ConfigureAwait(false);
        Transaction?.Over();
        Transaction = null;
        var session = _session;
        _session = null;
        if (_pool is not null) await _pool.Return(session, async).ConfigureAwait(false);
        else session.Dispose();
        OnStateChange(new StateChangeEventArgs(ConnectionState.Open, ConnectionState.Closed));
    }

    /// <inheritdoc/>
    protected override void Dispose(bool disposing)
    {
        if (disposing) Close();
        base.Dispose(disposing);
    }

    /// <inheritdoc/>
    public override async ValueTask DisposeAsync()
    {
        await CloseCore(true).ConfigureAwait(false);
        await base.DisposeAsync().ConfigureAwait(false);
    }

    /// <summary>Not offered: a session is one database's. Open another connection.</summary>
    public override void ChangeDatabase(string databaseName) =>
        throw new NotSupportedException("a session is one database's: open a connection with Database=" + databaseName);

    /// <summary>Closes the idle connections of <paramref name="connection"/>'s pool now, and the lent ones as they are given back.</summary>
    public static void ClearPool(NucleusConnection connection)
    {
        ArgumentNullException.ThrowIfNull(connection);
        (connection._pool ?? Pool.Find(connection._config))?.Clear();
    }

    /// <summary><see cref="ClearPool"/> of every connection string's.</summary>
    public static void ClearAllPools() => Pool.ClearAll();

    // ----------------------------------------------------------- commands

    /// <summary>A command on this connection.</summary>
    public new NucleusCommand CreateCommand() => new() { Connection = this };

    /// <summary>A command on this connection, its parameters <c>$1</c>, <c>$2</c>, … in their order.</summary>
    public NucleusCommand CreateCommand(string commandText, params object?[] parameters)
    {
        var c = new NucleusCommand(commandText, this);
        foreach (object? p in parameters ?? [null]) c.Parameters.AddWithValue(p);
        return c;
    }

    /// <inheritdoc/>
    protected override DbCommand CreateDbCommand() => CreateCommand();

    /// <summary>A batch on this connection: its commands in one round trip, all or none.</summary>
    public new NucleusBatch CreateBatch() => new(this);

    /// <inheritdoc/>
    protected override DbBatch CreateDbBatch() => CreateBatch();

    // ------------------------------------------------------- transactions

    /// <summary>Begins a transaction at the session's isolation.</summary>
    public new NucleusTransaction BeginTransaction() => BeginTransaction(IsolationLevel.Unspecified);

    /// <summary>
    /// Begins a transaction: <see cref="IsolationLevel.Serializable"/>, or for any lower level the
    /// snapshot isolation that they all run as.
    /// </summary>
    public new NucleusTransaction BeginTransaction(IsolationLevel isolationLevel) => BeginTransaction(isolationLevel, false);

    /// <summary>Begins a transaction, <paramref name="readOnly"/> or not.</summary>
    public NucleusTransaction BeginTransaction(IsolationLevel isolationLevel, bool readOnly)
    {
        var t = BeginCore(isolationLevel, readOnly, false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="BeginTransaction()"/>
    public new ValueTask<NucleusTransaction> BeginTransactionAsync(CancellationToken cancellationToken = default) =>
        BeginCore(IsolationLevel.Unspecified, false, true, cancellationToken);

    /// <inheritdoc cref="BeginTransaction(IsolationLevel)"/>
    public new ValueTask<NucleusTransaction> BeginTransactionAsync(IsolationLevel isolationLevel, CancellationToken cancellationToken = default) =>
        BeginCore(isolationLevel, false, true, cancellationToken);

    /// <inheritdoc cref="BeginTransaction(IsolationLevel, bool)"/>
    public ValueTask<NucleusTransaction> BeginTransactionAsync(IsolationLevel isolationLevel, bool readOnly, CancellationToken cancellationToken = default) =>
        BeginCore(isolationLevel, readOnly, true, cancellationToken);

    /// <inheritdoc/>
    protected override DbTransaction BeginDbTransaction(IsolationLevel isolationLevel) => BeginTransaction(isolationLevel);

    /// <inheritdoc/>
    protected override async ValueTask<DbTransaction> BeginDbTransactionAsync(IsolationLevel isolationLevel, CancellationToken cancellationToken) =>
        await BeginCore(isolationLevel, false, true, cancellationToken).ConfigureAwait(false);

    private async ValueTask<NucleusTransaction> BeginCore(IsolationLevel level, bool readOnly, bool async, CancellationToken ct)
    {
        string sql = level switch
        {
            IsolationLevel.Unspecified => "BEGIN",
            IsolationLevel.Serializable => "BEGIN ISOLATION LEVEL SERIALIZABLE",
            IsolationLevel.ReadUncommitted or IsolationLevel.ReadCommitted or IsolationLevel.RepeatableRead or IsolationLevel.Snapshot
                => "BEGIN ISOLATION LEVEL REPEATABLE READ",
            _ => throw new NotSupportedException($"no isolation level {level}"),
        };
        if (Transaction is not null || Need() is { IsDead: false, Status: not Session.Idle })
            throw new InvalidOperationException("a transaction is open already (a savepoint nests in it)");
        await Run(Request.Of(readOnly ? sql + " READ ONLY" : sql), async, ct).ConfigureAwait(false);
        return Transaction = new NucleusTransaction(this, level is IsolationLevel.Unspecified or IsolationLevel.Serializable ? level : IsolationLevel.Snapshot);
    }

    // ------------------------------------------------------------ running

    internal Session Need() => _session ?? throw new InvalidOperationException("the connection is not open");

    /// <summary>The time limit of a call that is no command's, milliseconds.</summary>
    internal int Timeout => Milliseconds(_config.CommandTimeout);

    internal static int Milliseconds(int seconds) => (int)Math.Min(seconds * 1000L, int.MaxValue - 1);

    /// <summary>
    /// The session to run <paramref name="rollback"/> or another statement on: a cluster's found anew
    /// when the one before was lost — the statement refused if a transaction block went with it.
    /// </summary>
    internal async ValueTask<Session> Ready(bool rollback, bool async, CancellationToken ct)
    {
        var s = Need();
        if (!s.IsDead) return s;
        if (s.LostBlock && !rollback)
        {
            // Said until the transaction is known to be over: never run alone on the new server.
            if (Transaction is null) s.LostBlock = false;
            throw NucleusException.LostBlock();
        }
        if (!_config.IsCluster) throw new NucleusException("the connection was lost: close it and open it again", "08006");
        return await Reconnect(async, ct).ConfigureAwait(false);
    }

    private async ValueTask<Session> Reconnect(bool async, CancellationToken ct)
    {
        var old = Need();
        old.Dispose();
        old.LostBlock = false;
        var s = await Session.OpenAgain(_config, async, ct).ConfigureAwait(false);
        s.LastCommit = Math.Max(s.LastCommit, old.LastCommit);
        return _session = s;
    }

    /// <summary>
    /// Sends <paramref name="requests"/> and reads up to the first result: the execution, and whether
    /// it has one. On a cluster a statement that did not run — its connection gone before it was sent,
    /// or refused by a former primary — runs on the server found anew, outside a transaction block.
    /// </summary>
    internal async ValueTask<(Execution Execution, bool More)> Execute(IReadOnlyList<Request> requests, Sending sending, int fetch, int timeout,
        Action<Operation>? started, bool async, CancellationToken ct)
    {
        ct.ThrowIfCancellationRequested();
        bool rollback = requests.Count > 0 && requests[0].Kind == 'Q' && SqlText.IsRollback(requests[0].Sql);
        for (bool again = false; ; again = true)
        {
            var s = await Ready(rollback, async, ct).ConfigureAwait(false);
            bool idle = s.Status == Session.Idle;
            var x = new Execution(s, requests, sending, fetch, timeout, _config);
            started?.Invoke(x.Operation);
            try
            {
                await x.Start(async, ct).ConfigureAwait(false);
                return (x, await x.NextResult(async, ct).ConfigureAwait(false));
            }
            catch (NucleusException) when (!again && idle && _config.IsCluster && x.Completed == 0
                && (x.NothingSent || (x.ServerError?.SqlState == "25006" && _config.Target == NucleusTarget.Primary)))
            {
                s.Dispose();
                s.LostBlock = false;
            }
        }
    }

    /// <summary>Runs one request: its result, read whole.</summary>
    internal async ValueTask<Result> Run(Request request, bool async, CancellationToken ct, int? timeout = null)
    {
        var (x, more) = await Execute([request], Sending.InTurn, 0, timeout ?? Timeout, null, async, ct).ConfigureAwait(false);
        return await x.ReadAll(more, async, ct).ConfigureAwait(false);
    }

    /// <summary>Closes the reader left open, its statements not sent yet dropped.</summary>
    internal async ValueTask AbandonReader(bool async)
    {
        if (_reader is not { } reader) return;
        _reader = null;
        await reader.Abandon(async).ConfigureAwait(false);
    }

    internal void ReaderOpened(NucleusDataReader reader) => _reader = reader;

    internal void ReaderClosed(NucleusDataReader reader)
    {
        if (_reader == reader) _reader = null;
    }

    // -------------------------------------------------------------- extras

    /// <summary>
    /// Runs <paramref name="sql"/> once for each of <paramref name="rows"/> (its <c>$1</c>, <c>$2</c>,
    /// …), pipelined, all or none: in a transaction of its own unless one is open — the first failure
    /// is thrown, and that one has then failed.
    /// </summary>
    /// <returns>The rows affected, all told.</returns>
    public Task<long> ExecuteManyAsync(string sql, IEnumerable<object?[]> rows, CancellationToken cancellationToken = default) =>
        Many(sql, rows, true, cancellationToken).AsTask();

    /// <inheritdoc cref="ExecuteManyAsync"/>
    public long ExecuteMany(string sql, IEnumerable<object?[]> rows)
    {
        var t = Many(sql, rows, false, default);
        return t.GetAwaiter().GetResult();
    }

    private async ValueTask<long> Many(string sql, IEnumerable<object?[]> rows, bool async, CancellationToken ct)
    {
        ArgumentNullException.ThrowIfNull(sql);
        ArgumentNullException.ThrowIfNull(rows);
        ct.ThrowIfCancellationRequested();
        long count = 0;
        var s = await Ready(false, async, ct).ConfigureAwait(false);
        var x = new Execution(s, rows.Select(r => Request.Of(sql, r) with { Ended = (_, n) => count += n }), Sending.Atomic, 0, Timeout, _config);
        await x.Start(async, ct).ConfigureAwait(false);
        await x.Finish(async, false, ct).ConfigureAwait(false);
        return count;
    }

    /// <summary>
    /// Waits until this server has commit <paramref name="commit"/> (another connection's
    /// <see cref="LastCommit"/>), at most <paramref name="timeout"/>: whether it has.
    /// </summary>
    public async Task<bool> WaitForCommitAsync(ulong commit, TimeSpan timeout, CancellationToken cancellationToken = default)
    {
        long wait = (long)timeout.TotalMilliseconds;
        var r = await Run(Request.Of("SELECT nc_wait_commit($1, $2)", (long)commit, wait), true, cancellationToken, Longer(wait)).ConfigureAwait(false);
        return r.Rows[0][0] is true;
    }

    /// <summary>The time limit of a call that itself waits <paramref name="wait"/> milliseconds.</summary>
    internal int Longer(long wait) => Timeout == 0 ? 0 : (int)Math.Min(wait + Timeout, int.MaxValue - 1);

    /// <summary>
    /// Presents <paramref name="secret"/> — 32 bytes only the user has — for
    /// <paramref name="subject"/>: the session then reads and writes the subject's sealed rows whose
    /// key its user holds. A message of its own, never a statement's text. One that does not open the
    /// key: 28000.
    /// </summary>
    public Task PresentSubjectKeyAsync(string subject, ReadOnlyMemory<byte> secret, CancellationToken cancellationToken = default) =>
        SubjectKey(0, subject, secret, cancellationToken);

    /// <summary>
    /// Gives <paramref name="subject"/>'s key into its user's keeping, wrapped under
    /// <paramref name="secret"/> (32 bytes; an administrator's call): from then on only a session that
    /// presents it opens the subject's sealed rows.
    /// </summary>
    public Task HoldSubjectKeyAsync(string subject, ReadOnlyMemory<byte> secret, CancellationToken cancellationToken = default) =>
        SubjectKey(1, subject, secret, cancellationToken);

    private async Task SubjectKey(int action, string subject, ReadOnlyMemory<byte> secret, CancellationToken ct)
    {
        ArgumentNullException.ThrowIfNull(subject);
        if (secret.Length != 32) throw new ArgumentException("a subject's secret is 32 bytes", nameof(secret));
        await Run(new Request("", Request.None)
        {
            Kind = 'k',
            Body = w =>
            {
                w.U8(action);
                w.Str(subject);
                w.Bytes(secret.Span);
            },
        }, true, ct).ConfigureAwait(false);
    }

    /// <summary>The documents of collection <paramref name="name"/>.</summary>
    public NucleusCollection Collection(string name) => new(this, name);

    /// <summary>The entries of stream <paramref name="name"/>.</summary>
    public NucleusStream StreamOf(string name) => new(this, name);

    /// <summary>The tasks of queue <paramref name="name"/>.</summary>
    public NucleusQueue QueueOf(string name) => new(this, name);

    /// <summary>
    /// Subscribes to a query (nucleus DOCS.md section 8.47): its result now, and the changes that
    /// commits make to it. Its parameters are bound now. Not inside a transaction.
    /// </summary>
    public Task<NucleusSubscription> SubscribeAsync(string sql, object?[]? parameters = null, CancellationToken cancellationToken = default) =>
        NucleusSubscription.Open(this, sql, parameters ?? [], cancellationToken);

    // -------------------------------------------------------------- schema

    /// <inheritdoc/>
    public override DataTable GetSchema() => GetSchema("MetaDataCollections", []);

    /// <inheritdoc/>
    public override DataTable GetSchema(string collectionName) => GetSchema(collectionName, []);

    /// <summary>
    /// <c>Databases</c> (those this user may enter, from nucleus 0.5.0), <c>Tables</c>,
    /// <c>Columns</c>, <c>Views</c>, <c>ViewColumns</c>, <c>Indexes</c> (restricted by a name) or
    /// <c>MetaDataCollections</c>, from the server's catalog.
    /// </summary>
    public override DataTable GetSchema(string collectionName, string?[] restrictionValues)
    {
        var t = Schema(collectionName, restrictionValues, false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <inheritdoc/>
    public override Task<DataTable> GetSchemaAsync(CancellationToken cancellationToken = default) => GetSchemaAsync("MetaDataCollections", [], cancellationToken);

    /// <inheritdoc/>
    public override Task<DataTable> GetSchemaAsync(string collectionName, CancellationToken cancellationToken = default) =>
        GetSchemaAsync(collectionName, [], cancellationToken);

    /// <inheritdoc cref="GetSchema(string, string[])"/>
    public override Task<DataTable> GetSchemaAsync(string collectionName, string?[] restrictionValues, CancellationToken cancellationToken = default) =>
        Schema(collectionName, restrictionValues, true, cancellationToken).AsTask();

    private async ValueTask<DataTable> Schema(string collection, string?[] restrictions, bool async, CancellationToken ct)
    {
        ArgumentNullException.ThrowIfNull(collection);
        string? of = restrictions?.LastOrDefault(r => r is not null);
        (string name, string sql, string column) = collection.ToUpperInvariant() switch
        {
            "METADATACOLLECTIONS" => ("MetaDataCollections", "", ""),
            "DATABASES" => ("Databases", "SELECT name AS database_name, owner, created AS create_date, comment FROM nc_catalog.databases", "name"),
            "TABLES" => ("Tables", "SELECT name AS table_name, comment FROM nc_catalog.tables", "name"),
            "COLUMNS" => ("Columns", "SELECT table_name, name AS column_name, position AS ordinal_position, type AS data_type, nullable AS is_nullable, "
                + "default_expr AS column_default, comment FROM nc_catalog.columns", "table_name"),
            "VIEWS" => ("Views", "SELECT name AS table_name, definition, comment FROM nc_catalog.views", "name"),
            "VIEWCOLUMNS" => ("ViewColumns", "SELECT view_name AS table_name, name AS column_name, position AS ordinal_position, type AS data_type "
                + "FROM nc_catalog.view_columns", "view_name"),
            "INDEXES" => ("Indexes", "SELECT table_name, name AS index_name, columns, is_unique, is_primary FROM nc_catalog.indexes", "table_name"),
            _ => throw new ArgumentException($"no schema collection \"{collection}\": MetaDataCollections, Databases, Tables, Columns, Views, ViewColumns, Indexes"),
        };
        var table = new DataTable(name) { Locale = System.Globalization.CultureInfo.InvariantCulture };
        if (sql.Length == 0)
        {
            table.Columns.Add("CollectionName", typeof(string));
            table.Columns.Add("NumberOfRestrictions", typeof(int));
            table.Columns.Add("NumberOfIdentifierParts", typeof(int));
            foreach (string c in (string[])["MetaDataCollections", "Databases", "Tables", "Columns", "Views", "ViewColumns", "Indexes"]) table.Rows.Add(c, c[0] == 'M' ? 0 : 1, 1);
            return table;
        }
        string order = name switch
        {
            "Columns" => " ORDER BY table_name, position",
            "ViewColumns" => " ORDER BY view_name, position",
            "Databases" or "Tables" or "Views" => " ORDER BY name",
            _ => " ORDER BY table_name, name",
        };
        var r = await Run(of is null ? Request.Of(sql + order) : Request.Of($"{sql} WHERE {column} = $1{order}", of), async, ct).ConfigureAwait(false);
        foreach (var c in r.Columns) table.Columns.Add(c.Name, c.ClrType);
        foreach (var row in r.Rows) table.Rows.Add(Array.ConvertAll(row, v => v ?? DBNull.Value));
        return table;
    }
}
