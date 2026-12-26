// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Data.Common;

namespace Nucleus.Data;

/// <summary>
/// An error of the server or of the driver: <see cref="SqlState"/> its code (none for a few of the
/// driver's own), <see cref="Hint"/> what to do about it.
/// </summary>
public sealed class NucleusException : DbException
{
    private DbBatchCommand? _batchCommand;

    internal NucleusException(string message, string? sqlState = null, string? hint = null, Exception? inner = null)
        : base(sqlState is null ? message : $"{message} ({sqlState})", inner)
    {
        SqlState = sqlState;
        Hint = hint;
        Reason = message;
    }

    /// <summary>The message without the code.</summary>
    internal string Reason { get; }

    /// <summary>The SQLSTATE: five characters, or null.</summary>
    public override string? SqlState { get; }

    /// <summary>What to do about it (the name meant, the cast that would work), or null.</summary>
    public string? Hint { get; }

    /// <summary>
    /// Whether trying again may do: a serialization failure (40001: the whole transaction again), a
    /// connection that failed (08…), no connection free (53300).
    /// </summary>
    public override bool IsTransient =>
        SqlState is "40001" or "53300" || (SqlState?.StartsWith("08", StringComparison.Ordinal) == true && SqlState != "08P01");

    /// <inheritdoc/>
    protected override DbBatchCommand? DbBatchCommand => _batchCommand;

    internal NucleusException Of(DbBatchCommand? command)
    {
        _batchCommand = command;
        return this;
    }

    internal static NucleusException Protocol(string what) => new("the server's message is not understood: " + what, "08P01");

    /// <summary>The connection failed under a statement: whether it took effect is not known.</summary>
    internal static NucleusException Lost(Exception cause) => new("connection lost: " + cause.Message, "08006", null, cause);

    internal static NucleusException LostBlock() =>
        new("the connection was lost inside a transaction block: its work is gone", "08007");

    internal static NucleusException Unreachable(string where, Exception cause) =>
        new($"cannot connect to {where}: {cause.Message}", "08001", null, cause);
}
