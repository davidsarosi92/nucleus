// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Data;
using System.Data.Common;

namespace Nucleus.Data;

/// <summary>
/// A transaction: what the connection runs from its beginning is in it, until <see cref="Commit"/>
/// or <see cref="Rollback()"/>; disposed before either, it is rolled back.
/// </summary>
public sealed class NucleusTransaction : DbTransaction
{
    private NucleusConnection? _connection;

    internal NucleusTransaction(NucleusConnection connection, IsolationLevel level) => (_connection, IsolationLevel) = (connection, level);

    /// <summary>The connection, null once the transaction is over.</summary>
    public new NucleusConnection? Connection => _connection;

    /// <inheritdoc/>
    protected override DbConnection? DbConnection => _connection;

    /// <summary>
    /// <see cref="IsolationLevel.Serializable"/>, <see cref="IsolationLevel.Snapshot"/>, or
    /// <see cref="IsolationLevel.Unspecified"/>: the session's own.
    /// </summary>
    public override IsolationLevel IsolationLevel { get; }

    /// <inheritdoc/>
    public override bool SupportsSavepoints => true;

    /// <summary>Its connection was closed, the block with it.</summary>
    internal void Over() => _connection = null;

    private NucleusConnection Need() => _connection ?? throw new InvalidOperationException("the transaction is over");

    private async ValueTask End(bool commit, bool async, CancellationToken ct)
    {
        var c = Need();
        if (c.Session is { IsDead: true, LostBlock: true } lost)
        {
            // Its block went with the connection: nothing to undo, and nothing that was committed.
            Release(c);
            lost.LostBlock = false;
            if (commit) throw NucleusException.LostBlock();
            return;
        }
        if (c.Need().Status == Session.Idle)
        {
            Release(c);
            if (commit) throw new InvalidOperationException("the transaction is over: a statement has ended it");
            return;
        }
        Result r;
        try
        {
            r = await c.Run(Request.Of(commit ? "COMMIT" : "ROLLBACK"), async, ct).ConfigureAwait(false);
        }
        finally
        {
            // (Still in the block when the call itself was refused: a reader is open.)
            if (c.Session is null or { IsDead: true } or { Status: Session.Idle })
            {
                if (c.Session is { } s) s.LostBlock = false;
                Release(c);
            }
        }
        // The server ends a failed block's COMMIT by rolling it back.
        if (commit && r.Command != "COMMIT")
            throw new NucleusException("the transaction had failed: it was rolled back, not committed", "25P02");
    }

    private void Release(NucleusConnection c)
    {
        if (c.Transaction == this) c.Transaction = null;
        _connection = null;
    }

    /// <summary>
    /// Commits. An error means that nothing was committed — a conflict is 40001: the whole
    /// transaction again —, save 08006, a connection lost meanwhile: then it is not known.
    /// </summary>
    public override void Commit()
    {
        var t = End(true, false, default);
        t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="Commit"/>
    public override Task CommitAsync(CancellationToken cancellationToken = default) => End(true, true, cancellationToken).AsTask();

    /// <inheritdoc/>
    public override void Rollback()
    {
        var t = End(false, false, default);
        t.GetAwaiter().GetResult();
    }

    /// <inheritdoc/>
    public override Task RollbackAsync(CancellationToken cancellationToken = default) => End(false, true, cancellationToken).AsTask();

    private async ValueTask Run(string what, string name, bool async, CancellationToken ct)
    {
        ArgumentException.ThrowIfNullOrEmpty(name);
        await Need().Run(Request.Of(what + SqlText.Quote(name)), async, ct).ConfigureAwait(false);
    }

    /// <summary>Sets a savepoint.</summary>
    public override void Save(string savepointName)
    {
        var t = Run("SAVEPOINT ", savepointName, false, default);
        t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="Save"/>
    public override Task SaveAsync(string savepointName, CancellationToken cancellationToken = default) =>
        Run("SAVEPOINT ", savepointName, true, cancellationToken).AsTask();

    /// <summary>Takes back what was written after the savepoint; a transaction that failed after it goes on.</summary>
    public override void Rollback(string savepointName)
    {
        var t = Run("ROLLBACK TO SAVEPOINT ", savepointName, false, default);
        t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="Rollback(string)"/>
    public override Task RollbackAsync(string savepointName, CancellationToken cancellationToken = default) =>
        Run("ROLLBACK TO SAVEPOINT ", savepointName, true, cancellationToken).AsTask();

    /// <summary>Forgets the savepoint; what was written after it stays.</summary>
    public override void Release(string savepointName)
    {
        var t = Run("RELEASE SAVEPOINT ", savepointName, false, default);
        t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="Release(string)"/>
    public override Task ReleaseAsync(string savepointName, CancellationToken cancellationToken = default) =>
        Run("RELEASE SAVEPOINT ", savepointName, true, cancellationToken).AsTask();

    /// <summary>What a dispose does: undoes the block, whatever state it is in.</summary>
    private async ValueTask Undo(bool async)
    {
        if (_connection is not { } c) return;
        await c.AbandonReader(async).ConfigureAwait(false);
        try
        {
            await End(false, async, default).ConfigureAwait(false);
        }
        catch (NucleusException) when (c.Session is null or { IsDead: true })
        {
            // Lost, and the block with it.
        }
    }

    /// <inheritdoc/>
    protected override void Dispose(bool disposing)
    {
        if (disposing)
        {
            var t = Undo(false);
            t.GetAwaiter().GetResult();
        }
        base.Dispose(disposing);
    }

    /// <inheritdoc/>
    public override async ValueTask DisposeAsync()
    {
        await Undo(true).ConfigureAwait(false);
        await base.DisposeAsync().ConfigureAwait(false);
    }
}
