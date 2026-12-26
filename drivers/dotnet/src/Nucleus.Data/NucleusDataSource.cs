// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Data.Common;

namespace Nucleus.Data;

/// <summary>
/// A database and a pool of connections to it, shared by threads: one for the application's life.
/// Disposed, it closes its idle connections, and the lent ones as they are given back.
/// </summary>
public sealed class NucleusDataSource : DbDataSource
{
    private readonly NucleusConnectionStringBuilder _config;
    private readonly Pool? _pool;
    private volatile bool _disposed;

    /// <summary>The database of <paramref name="connectionString"/>: <c>Host=…;Username=…</c> or <c>nucleus://…</c>.</summary>
    public NucleusDataSource(string connectionString) : this(new NucleusConnectionStringBuilder(connectionString)) { }

    /// <summary>The database of <paramref name="settings"/>, as they are now.</summary>
    public NucleusDataSource(NucleusConnectionStringBuilder settings)
    {
        ArgumentNullException.ThrowIfNull(settings);
        _config = new NucleusConnectionStringBuilder(settings.ConnectionString);
        _pool = _config.Pooling ? new Pool(_config) : null;
    }

    internal void ThrowIfDisposed() => ObjectDisposedException.ThrowIf(_disposed, this);

    /// <summary>The settings, without the password unless <c>Persist Security Info</c> is on.</summary>
    public override string ConnectionString => _config.PersistSecurityInfo ? _config.ConnectionString : _config.WithoutSecrets();

    /// <summary>The pool's connections: those idle and those lent.</summary>
    public (int Idle, int Lent) Statistics => _pool?.Counts ?? (0, 0);

    /// <summary>A connection to be opened.</summary>
    public new NucleusConnection CreateConnection()
    {
        ThrowIfDisposed();
        return new NucleusConnection(this, _config, _pool);
    }

    /// <inheritdoc/>
    protected override DbConnection CreateDbConnection() => CreateConnection();

    /// <summary>An open connection.</summary>
    public new NucleusConnection OpenConnection()
    {
        var c = CreateConnection();
        try
        {
            c.Open();
            return c;
        }
        catch
        {
            c.Dispose();
            throw;
        }
    }

    /// <inheritdoc/>
    protected override DbConnection OpenDbConnection() => OpenConnection();

    /// <inheritdoc cref="OpenConnection"/>
    public new async ValueTask<NucleusConnection> OpenConnectionAsync(CancellationToken cancellationToken = default)
    {
        var c = CreateConnection();
        try
        {
            await c.OpenAsync(cancellationToken).ConfigureAwait(false);
            return c;
        }
        catch
        {
            await c.DisposeAsync().ConfigureAwait(false);
            throw;
        }
    }

    /// <inheritdoc/>
    protected override async ValueTask<DbConnection> OpenDbConnectionAsync(CancellationToken cancellationToken = default) =>
        await OpenConnectionAsync(cancellationToken).ConfigureAwait(false);

    /// <summary>
    /// A command with a connection of the pool for each time it runs, given back as the call ends (a
    /// reader's as it is closed). Its parameters are <c>$1</c>, <c>$2</c>, … in their order.
    /// </summary>
    public NucleusCommand CreateCommand(string? commandText = null, params object?[] parameters)
    {
        var c = new NucleusCommand(commandText, CreateConnection()) { OwnsConnection = true };
        foreach (object? p in parameters ?? [null]) c.Parameters.AddWithValue(p);
        return c;
    }

    /// <inheritdoc/>
    protected override DbCommand CreateDbCommand(string? commandText = null) => CreateCommand(commandText);

    /// <summary>A batch with a connection of the pool for each time it runs.</summary>
    public new NucleusBatch CreateBatch() => new(CreateConnection()) { OwnsConnection = true };

    /// <inheritdoc/>
    protected override DbBatch CreateDbBatch() => CreateBatch();

    /// <summary>Closes the idle connections now, and the lent ones as they are given back.</summary>
    public void Clear() => _pool?.Clear();

    /// <inheritdoc/>
    protected override void Dispose(bool disposing)
    {
        if (disposing)
        {
            _disposed = true;
            _pool?.Dispose();
        }
        base.Dispose(disposing);
    }

    /// <inheritdoc/>
    protected override ValueTask DisposeAsyncCore()
    {
        Dispose(true);
        return default;
    }
}

/// <summary>The driver's classes, for code that knows ADO.NET's alone.</summary>
public sealed class NucleusFactory : DbProviderFactory
{
    /// <summary>The one instance.</summary>
    public static readonly NucleusFactory Instance = new();

    private NucleusFactory() { }

    /// <inheritdoc/>
    public override bool CanCreateBatch => true;

    /// <inheritdoc/>
    public override DbConnection CreateConnection() => new NucleusConnection();

    /// <inheritdoc/>
    public override DbCommand CreateCommand() => new NucleusCommand();

    /// <inheritdoc/>
    public override DbParameter CreateParameter() => new NucleusParameter();

    /// <inheritdoc/>
    public override DbBatch CreateBatch() => new NucleusBatch();

    /// <inheritdoc/>
    public override DbBatchCommand CreateBatchCommand() => new NucleusBatchCommand();

    /// <inheritdoc/>
    public override DbConnectionStringBuilder CreateConnectionStringBuilder() => new NucleusConnectionStringBuilder();

    /// <inheritdoc/>
    public override DbDataSource CreateDataSource(string connectionString) => new NucleusDataSource(connectionString);
}
