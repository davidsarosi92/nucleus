// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Collections;
using System.Data;
using System.Data.Common;
using System.Diagnostics.CodeAnalysis;

namespace Nucleus.Data;

/// <summary>
/// Commands sent together, without waiting for each one's reply, all or none: outside a transaction
/// they run in one of their own. The first that fails is <see cref="DbException.BatchCommand"/> of
/// the error.
/// </summary>
public sealed class NucleusBatch : DbBatch
{
    private int? _timeout;
    private volatile Operation? _running;

    /// <summary>A batch on <paramref name="connection"/>.</summary>
    public NucleusBatch(NucleusConnection? connection = null) => Connection = connection;

    internal bool OwnsConnection { get; init; }

    /// <inheritdoc cref="DbBatch.BatchCommands"/>
    public new NucleusBatchCommandCollection BatchCommands { get; } = new();

    /// <inheritdoc/>
    protected override DbBatchCommandCollection DbBatchCommands => BatchCommands;

    /// <inheritdoc cref="NucleusCommand.CommandTimeout"/>
    public override int Timeout
    {
        get => _timeout ?? Connection?.Config.CommandTimeout ?? 30;
        set
        {
            ArgumentOutOfRangeException.ThrowIfNegative(value);
            _timeout = value;
        }
    }

    /// <inheritdoc cref="DbBatch.Connection"/>
    public new NucleusConnection? Connection { get; set; }

    /// <inheritdoc/>
    protected override DbConnection? DbConnection { get => Connection; set => Connection = (NucleusConnection?)value; }

    /// <inheritdoc cref="NucleusCommand.Transaction"/>
    public new NucleusTransaction? Transaction { get; set; }

    /// <inheritdoc/>
    protected override DbTransaction? DbTransaction { get => Transaction; set => Transaction = (NucleusTransaction?)value; }

    /// <summary>Adds a command, its parameters <c>$1</c>, <c>$2</c>, … in their order.</summary>
    public NucleusBatchCommand Add(string commandText, params object?[] parameters)
    {
        var c = new NucleusBatchCommand(commandText);
        foreach (object? p in parameters ?? [null]) c.Parameters.AddWithValue(p);
        BatchCommands.Add(c);
        return c;
    }

    /// <inheritdoc/>
    protected override DbBatchCommand CreateDbBatchCommand() => new NucleusBatchCommand();

    /// <summary>Nothing to do.</summary>
    public override void Prepare() { }

    /// <inheritdoc/>
    public override Task PrepareAsync(CancellationToken cancellationToken = default) => Task.CompletedTask;

    /// <summary>Cancels the batch while it runs: nothing of it stays.</summary>
    public override void Cancel() => _running?.Cancel();

    private async ValueTask<(Execution Execution, bool More)> Begin(bool async, CancellationToken ct)
    {
        var c = Connection ?? throw new InvalidOperationException("the batch has no connection");
        ct.ThrowIfCancellationRequested();
        if (OwnsConnection && c.State == ConnectionState.Closed)
        {
            if (async) await c.OpenAsync(ct).ConfigureAwait(false);
            else c.Open();
        }
        c.Need();
        var requests = new List<Request>();
        foreach (var command in BatchCommands.Items)
        {
            command.Affected = -1;
            foreach (var r in SqlText.Parse(command.CommandText, command.Parameters, command, out _))
            {
                requests.Add(r with
                {
                    Ended = (name, count) =>
                    {
                        if (name is "INSERT" or "UPDATE" or "DELETE" or "MERGE" or "COPY") command.Affected = Math.Max(command.Affected, 0) + count;
                    },
                });
            }
        }
        if (requests.Count == 0) throw new InvalidOperationException("the batch has no commands");
        // One alone needs no block around it.
        return await c.Execute(requests, requests.Count == 1 ? Sending.InTurn : Sending.Atomic, 0, NucleusConnection.Milliseconds(Timeout),
            o => _running = o, async, ct).ConfigureAwait(false);
    }

    private async ValueTask<NucleusDataReader> Read(CommandBehavior behavior, bool async, CancellationToken ct)
    {
        var (x, more) = await Begin(async, ct).ConfigureAwait(false);
        if (OwnsConnection) behavior |= CommandBehavior.CloseConnection;
        return new NucleusDataReader(Connection!, x, more, behavior);
    }

    /// <summary>Runs it: a reader over the commands' results, in their order.</summary>
    public new NucleusDataReader ExecuteReader(CommandBehavior behavior = CommandBehavior.Default)
    {
        var t = Read(behavior, false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="ExecuteReader"/>
    public new Task<NucleusDataReader> ExecuteReaderAsync(CancellationToken cancellationToken = default) =>
        Read(CommandBehavior.Default, true, cancellationToken).AsTask();

    /// <inheritdoc/>
    protected override DbDataReader ExecuteDbDataReader(CommandBehavior behavior) => ExecuteReader(behavior);

    /// <inheritdoc/>
    protected override async Task<DbDataReader> ExecuteDbDataReaderAsync(CommandBehavior behavior, CancellationToken cancellationToken) =>
        await Read(behavior, true, cancellationToken).ConfigureAwait(false);

    private async ValueTask<(int Affected, object? First)> Run(bool scalar, bool async, CancellationToken ct)
    {
        try
        {
            var (x, more) = await Begin(async, ct).ConfigureAwait(false);
            object? first = null;
            if (scalar && more && await x.NextRow(async, ct).ConfigureAwait(false))
            {
                try
                {
                    first = x.ReadRow()[0] ?? DBNull.Value;
                }
                catch
                {
                    await x.Finish(async, true, default).ConfigureAwait(false);
                    throw;
                }
            }
            await x.Finish(async, false, ct).ConfigureAwait(false);
            return ((int)Math.Min(x.Affected, int.MaxValue), first);
        }
        finally
        {
            if (OwnsConnection && Connection is { } c)
            {
                if (async) await c.CloseAsync().ConfigureAwait(false);
                else c.Close();
            }
        }
    }

    /// <summary>Runs it: the rows it wrote, all told, or -1.</summary>
    public override int ExecuteNonQuery()
    {
        var t = Run(false, false, default);
        return t.GetAwaiter().GetResult().Affected;
    }

    /// <inheritdoc cref="ExecuteNonQuery"/>
    public override async Task<int> ExecuteNonQueryAsync(CancellationToken cancellationToken = default) =>
        (await Run(false, true, cancellationToken).ConfigureAwait(false)).Affected;

    /// <summary>Runs it: the first column of the first result's first row.</summary>
    public override object? ExecuteScalar()
    {
        var t = Run(true, false, default);
        return t.GetAwaiter().GetResult().First;
    }

    /// <inheritdoc cref="ExecuteScalar"/>
    public override async Task<object?> ExecuteScalarAsync(CancellationToken cancellationToken = default) =>
        (await Run(true, true, cancellationToken).ConfigureAwait(false)).First;

    /// <inheritdoc/>
    public override void Dispose()
    {
        if (OwnsConnection) Connection?.Dispose();
        base.Dispose();
    }

    /// <inheritdoc/>
    public override async ValueTask DisposeAsync()
    {
        if (OwnsConnection && Connection is { } c) await c.DisposeAsync().ConfigureAwait(false);
        await base.DisposeAsync().ConfigureAwait(false);
    }
}

/// <summary>A command of a <see cref="NucleusBatch"/>.</summary>
public sealed class NucleusBatchCommand : DbBatchCommand
{
    private string _text = "";

    /// <summary>A command without text.</summary>
    public NucleusBatchCommand() { }

    /// <summary>The command <paramref name="commandText"/>.</summary>
    public NucleusBatchCommand(string? commandText) => CommandText = commandText;

    internal long Affected { get; set; } = -1;

    /// <inheritdoc/>
    [AllowNull]
    public override string CommandText { get => _text; set => _text = value ?? ""; }

    /// <inheritdoc cref="NucleusCommand.CommandType"/>
    public override CommandType CommandType
    {
        get => CommandType.Text;
        set
        {
            if (value != CommandType.Text) throw new NotSupportedException("a nucleus command is CommandType.Text");
        }
    }

    /// <inheritdoc/>
    public override int RecordsAffected => (int)Math.Min(Affected, int.MaxValue);

    /// <inheritdoc cref="DbBatchCommand.Parameters"/>
    public new NucleusParameterCollection Parameters { get; } = new();

    /// <inheritdoc/>
    protected override DbParameterCollection DbParameterCollection => Parameters;

    /// <inheritdoc/>
    public override bool CanCreateParameter => true;

    /// <inheritdoc/>
    public override DbParameter CreateParameter() => new NucleusParameter();
}

/// <summary>A batch's commands.</summary>
public sealed class NucleusBatchCommandCollection : DbBatchCommandCollection
{
    internal List<NucleusBatchCommand> Items { get; } = [];

    private static NucleusBatchCommand Ours(DbBatchCommand c) => c as NucleusBatchCommand ?? throw new InvalidCastException("a NucleusBatchCommand is needed");

    /// <inheritdoc/>
    public override int Count => Items.Count;

    /// <inheritdoc/>
    public override bool IsReadOnly => false;

    /// <inheritdoc/>
    public override void Add(DbBatchCommand item) => Items.Add(Ours(item));

    /// <inheritdoc/>
    public override void Clear() => Items.Clear();

    /// <inheritdoc/>
    public override bool Contains(DbBatchCommand item) => Items.Contains(item);

    /// <inheritdoc/>
    public override void CopyTo(DbBatchCommand[] array, int arrayIndex) => ((ICollection)Items).CopyTo(array, arrayIndex);

    /// <inheritdoc/>
    public override IEnumerator<DbBatchCommand> GetEnumerator() => Items.GetEnumerator();

    /// <inheritdoc/>
    public override int IndexOf(DbBatchCommand item) => Items.IndexOf(Ours(item));

    /// <inheritdoc/>
    public override void Insert(int index, DbBatchCommand item) => Items.Insert(index, Ours(item));

    /// <inheritdoc/>
    public override bool Remove(DbBatchCommand item) => Items.Remove(Ours(item));

    /// <inheritdoc/>
    public override void RemoveAt(int index) => Items.RemoveAt(index);

    /// <inheritdoc/>
    protected override DbBatchCommand GetBatchCommand(int index) => Items[index];

    /// <inheritdoc/>
    protected override void SetBatchCommand(int index, DbBatchCommand batchCommand) => Items[index] = Ours(batchCommand);

    /// <summary>The command at <paramref name="index"/>.</summary>
    public new NucleusBatchCommand this[int index] { get => Items[index]; set => Items[index] = value; }
}
