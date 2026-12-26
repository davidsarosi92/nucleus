// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Data;
using System.Data.Common;
using System.Diagnostics.CodeAnalysis;

namespace Nucleus.Data;

/// <summary>
/// A statement — or several, <c>;</c> between them — and its parameters: <c>$1</c>, <c>$2</c>, … by
/// their order, or <c>@name</c> by their names. Several statements run in turn, each committed by
/// itself outside a transaction, those after a failure not at all.
/// </summary>
public sealed class NucleusCommand : DbCommand
{
    private string _text = "";
    private int? _timeout;
    private NucleusConnection? _connection;
    private volatile Operation? _running;

    /// <summary>A command without text.</summary>
    public NucleusCommand() { }

    /// <summary>The command <paramref name="commandText"/>, on <paramref name="connection"/>.</summary>
    public NucleusCommand(string? commandText, NucleusConnection? connection = null, NucleusTransaction? transaction = null)
    {
        CommandText = commandText;
        Connection = connection;
        Transaction = transaction;
    }

    /// <summary>The connection of its own, of a data source's command.</summary>
    internal bool OwnsConnection { get; init; }

    /// <inheritdoc/>
    [AllowNull]
    public override string CommandText { get => _text; set => _text = value ?? ""; }

    /// <summary>
    /// Seconds a call waits for the server before the statement is cancelled, as by
    /// <see cref="Cancel"/> (57014, a <see cref="TimeoutException"/> inside); 0: no limit; the
    /// connection string's <c>Command Timeout</c> when not set.
    /// </summary>
    public override int CommandTimeout
    {
        get => _timeout ?? _connection?.Config.CommandTimeout ?? 30;
        set
        {
            ArgumentOutOfRangeException.ThrowIfNegative(value);
            _timeout = value;
        }
    }

    /// <summary><see cref="CommandType.Text"/>, the only one.</summary>
    public override CommandType CommandType
    {
        get => CommandType.Text;
        set
        {
            if (value != CommandType.Text) throw new NotSupportedException("a nucleus command is CommandType.Text");
        }
    }

    /// <inheritdoc/>
    public override bool DesignTimeVisible { get; set; }

    /// <inheritdoc/>
    public override UpdateRowSource UpdatedRowSource { get; set; } = UpdateRowSource.Both;

    /// <summary>The rows a reader asks for at a time, the connection string's <c>Fetch Size</c> when null (0: all at once).</summary>
    public int? FetchSize { get; set; }

    /// <inheritdoc cref="DbCommand.Connection"/>
    public new NucleusConnection? Connection { get => _connection; set => _connection = value; }

    /// <inheritdoc/>
    protected override DbConnection? DbConnection
    {
        get => _connection;
        set => _connection = value is null or NucleusConnection ? (NucleusConnection?)value : throw new InvalidCastException("a NucleusConnection is needed");
    }

    /// <summary>Not needed: a command runs in the transaction its connection has open.</summary>
    public new NucleusTransaction? Transaction { get; set; }

    /// <inheritdoc/>
    protected override DbTransaction? DbTransaction { get => Transaction; set => Transaction = (NucleusTransaction?)value; }

    /// <inheritdoc cref="DbCommand.Parameters"/>
    public new NucleusParameterCollection Parameters { get; } = new();

    /// <inheritdoc/>
    protected override DbParameterCollection DbParameterCollection => Parameters;

    /// <inheritdoc/>
    protected override DbParameter CreateDbParameter() => new NucleusParameter();

    /// <summary>Nothing to do: the server keeps the plans of what it runs.</summary>
    public override void Prepare() { }

    /// <summary>
    /// Cancels the statement while it runs, from another thread: it ends with 57014, and the
    /// connection goes on. Late, it stops nothing — never the statement after it.
    /// </summary>
    public override void Cancel() => _running?.Cancel();

    // ------------------------------------------------------------ running

    private async ValueTask<(Execution Execution, bool More)> Begin(int? fetch, bool async, CancellationToken ct)
    {
        var c = _connection ?? throw new InvalidOperationException("the command has no connection");
        ct.ThrowIfCancellationRequested();
        if (OwnsConnection && c.State == ConnectionState.Closed)
        {
            if (async) await c.OpenAsync(ct).ConfigureAwait(false);
            else c.Open();
        }
        c.Need();
        if (string.IsNullOrWhiteSpace(_text)) throw new InvalidOperationException("the command has no text");
        var requests = SqlText.Parse(_text, Parameters, null, out bool single);
        // Rows come in batches of one statement's result only.
        int size = single || requests.Count > 1 ? fetch ?? FetchSize ?? c.Config.FetchSize : 0;
        return await c.Execute(requests, Sending.InTurn, size, NucleusConnection.Milliseconds(CommandTimeout), o => _running = o, async, ct).ConfigureAwait(false);
    }

    private async ValueTask<NucleusDataReader> Read(CommandBehavior behavior, bool async, CancellationToken ct)
    {
        if (behavior.HasFlag(CommandBehavior.SchemaOnly)) throw new NotSupportedException("CommandBehavior.SchemaOnly: run the query with LIMIT 0");
        var (x, more) = await Begin(null, async, ct).ConfigureAwait(false);
        if (OwnsConnection) behavior |= CommandBehavior.CloseConnection;
        return new NucleusDataReader(_connection!, x, more, behavior);
    }

    /// <summary>Runs it: a reader over its results.</summary>
    public new NucleusDataReader ExecuteReader() => ExecuteReader(CommandBehavior.Default);

    /// <inheritdoc cref="ExecuteReader()"/>
    public new NucleusDataReader ExecuteReader(CommandBehavior behavior)
    {
        var t = Read(behavior, false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="ExecuteReader()"/>
    public new Task<NucleusDataReader> ExecuteReaderAsync(CancellationToken cancellationToken = default) =>
        Read(CommandBehavior.Default, true, cancellationToken).AsTask();

    /// <inheritdoc cref="ExecuteReader()"/>
    public new Task<NucleusDataReader> ExecuteReaderAsync(CommandBehavior behavior, CancellationToken cancellationToken = default) =>
        Read(behavior, true, cancellationToken).AsTask();

    /// <inheritdoc/>
    protected override DbDataReader ExecuteDbDataReader(CommandBehavior behavior) => ExecuteReader(behavior);

    /// <inheritdoc/>
    protected override async Task<DbDataReader> ExecuteDbDataReaderAsync(CommandBehavior behavior, CancellationToken cancellationToken) =>
        await Read(behavior, true, cancellationToken).ConfigureAwait(false);

    private async ValueTask<int> NonQuery(bool async, CancellationToken ct)
    {
        try
        {
            var (x, more) = await Begin(0, async, ct).ConfigureAwait(false);
            while (more) more = await x.NextResult(async, ct).ConfigureAwait(false);
            return (int)Math.Min(x.Affected, int.MaxValue);
        }
        finally
        {
            await CloseOwned(async).ConfigureAwait(false);
        }
    }

    /// <summary>Runs it: the rows it wrote, or -1 when it wrote none by its kind (a <c>SELECT</c>, a <c>CREATE</c>).</summary>
    public override int ExecuteNonQuery()
    {
        var t = NonQuery(false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="ExecuteNonQuery"/>
    public override Task<int> ExecuteNonQueryAsync(CancellationToken cancellationToken) => NonQuery(true, cancellationToken).AsTask();

    private async ValueTask<object?> Scalar(bool async, CancellationToken ct)
    {
        try
        {
            // One row asked for: the server makes no more of them.
            var (x, more) = await Begin(1, async, ct).ConfigureAwait(false);
            var reader = new NucleusDataReader(_connection!, x, more, CommandBehavior.Default);
            object? value = null;
            try
            {
                if (async ? await reader.ReadAsync(ct).ConfigureAwait(false) : reader.Read()) value = reader.GetValue(0);
            }
            catch
            {
                await reader.Abandon(async).ConfigureAwait(false);
                throw;
            }
            if (async) await reader.CloseAsync().ConfigureAwait(false);
            else reader.Close();
            return value;
        }
        finally
        {
            await CloseOwned(async).ConfigureAwait(false);
        }
    }

    /// <summary>Runs it: the first column of its first row — null without a row, <see cref="DBNull"/> for NULL.</summary>
    public override object? ExecuteScalar()
    {
        var t = Scalar(false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="ExecuteScalar"/>
    public override Task<object?> ExecuteScalarAsync(CancellationToken cancellationToken) => Scalar(true, cancellationToken).AsTask();

    /// <summary>A data source's command gives its connection back after each call but a reader's.</summary>
    private async ValueTask CloseOwned(bool async)
    {
        if (!OwnsConnection || _connection is not { } c) return;
        if (async) await c.CloseAsync().ConfigureAwait(false);
        else c.Close();
    }

    /// <inheritdoc/>
    protected override void Dispose(bool disposing)
    {
        if (disposing && OwnsConnection) _connection?.Dispose();
        base.Dispose(disposing);
    }

    /// <inheritdoc/>
    public override async ValueTask DisposeAsync()
    {
        if (OwnsConnection && _connection is { } c) await c.DisposeAsync().ConfigureAwait(false);
        await base.DisposeAsync().ConfigureAwait(false);
    }
}
