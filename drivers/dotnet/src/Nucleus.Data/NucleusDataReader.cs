// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Collections;
using System.Collections.ObjectModel;
using System.Data;
using System.Data.Common;

namespace Nucleus.Data;

/// <summary>
/// A command's results, read as they arrive: the server sends a batch of rows and waits until it is
/// read, so a result of any size takes a batch of memory. <see cref="Read"/> returns false after a
/// result's last row only; when the result was cut short — an error, a cancellation, a lost
/// connection — it throws. Closed early, the server makes no more rows; the statements after it still
/// run, and their error is thrown by <see cref="Close"/>.
/// </summary>
public sealed class NucleusDataReader : DbDataReader, IDbColumnSchemaGenerator
{
    private static readonly Task<bool> Yes = Task.FromResult(true), No = Task.FromResult(false);

    private readonly NucleusConnection _connection;
    private readonly Execution _x;
    private readonly CommandBehavior _behavior;
    private NucleusColumn[] _columns;
    private int[] _offsets;
    private byte[] _buffer = [];
    private int _rowEnd;
    private bool _onRow, _closed;

    internal NucleusDataReader(NucleusConnection connection, Execution x, bool more, CommandBehavior behavior)
    {
        (_connection, _x, _behavior) = (connection, x, behavior);
        _columns = more ? x.Columns : [];
        _offsets = new int[_columns.Length];
        connection.ReaderOpened(this);
    }

    // --------------------------------------------------------- moving on

    private void Open()
    {
        if (_closed) throw new InvalidOperationException("the reader is closed");
    }

    /// <summary>Notes where the row's values begin in the session's buffer.</summary>
    private void OnRow()
    {
        var frame = _x.Row;
        _buffer = _x.Session.Buffer;
        _rowEnd = frame.Start + frame.Length;
        var r = _x.Session.Body(frame);
        for (int i = 0; i < _offsets.Length; i++)
        {
            _offsets[i] = frame.Start + r.Position;
            r.Skip();
        }
        _onRow = true;
    }

    private async ValueTask<bool> NextRow(bool async, CancellationToken ct)
    {
        _onRow = false;
        if (!await _x.NextRow(async, ct).ConfigureAwait(false)) return false;
        OnRow();
        return true;
    }

    /// <inheritdoc/>
    public override bool Read()
    {
        Open();
        if (_x.TryRow())
        {
            OnRow();
            return true;
        }
        var t = NextRow(false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <inheritdoc/>
    public override Task<bool> ReadAsync(CancellationToken cancellationToken)
    {
        if (_closed) return Task.FromException<bool>(new InvalidOperationException("the reader is closed"));
        if (cancellationToken.IsCancellationRequested) return Task.FromCanceled<bool>(cancellationToken);
        if (_x.TryRow())
        {
            OnRow();
            return Yes;
        }
        var t = NextRow(true, cancellationToken);
        return t.IsCompletedSuccessfully ? (t.Result ? Yes : No) : t.AsTask();
    }

    private async ValueTask<bool> Next(bool async, CancellationToken ct)
    {
        Open();
        _onRow = false;
        bool more = (_x.Failed || !_x.Ended) && await _x.NextResult(async, ct).ConfigureAwait(false);
        _columns = more ? _x.Columns : [];
        _offsets = new int[_columns.Length];
        return more;
    }

    /// <summary>On to the next statement's rows; a statement without any is passed over.</summary>
    public override bool NextResult()
    {
        var t = Next(false, default);
        return t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="NextResult"/>
    public override Task<bool> NextResultAsync(CancellationToken cancellationToken) => Next(true, cancellationToken).AsTask();

    private async ValueTask CloseCore(bool async, bool abandon)
    {
        if (_closed) return;
        _closed = true;
        _onRow = false;
        _buffer = [];
        try
        {
            await _x.Finish(async, abandon).ConfigureAwait(false);
        }
        finally
        {
            _connection.ReaderClosed(this);
            if (_behavior.HasFlag(CommandBehavior.CloseConnection))
            {
                if (async) await _connection.CloseAsync().ConfigureAwait(false);
                else _connection.Close();
            }
        }
    }

    /// <summary>Closes it for the connection's or the transaction's end: what was not sent is dropped, errors are no one's.</summary>
    internal async ValueTask Abandon(bool async)
    {
        try
        {
            await CloseCore(async, true).ConfigureAwait(false);
        }
        catch (Exception e) when (e is NucleusException or OperationCanceledException)
        {
            // What asked for it goes on to roll back, or to close.
        }
    }

    /// <summary>Ends it; the statements that follow run, and an error of theirs is thrown.</summary>
    public override void Close()
    {
        var t = CloseCore(false, false);
        t.GetAwaiter().GetResult();
    }

    /// <inheritdoc cref="Close"/>
    public override Task CloseAsync() => CloseCore(true, false).AsTask();

    /// <inheritdoc/>
    protected override void Dispose(bool disposing)
    {
        if (disposing) Close();
        base.Dispose(disposing);
    }

    /// <inheritdoc/>
    public override async ValueTask DisposeAsync()
    {
        await CloseCore(true, false).ConfigureAwait(false);
        await base.DisposeAsync().ConfigureAwait(false);
    }

    // -------------------------------------------------------- the result

    /// <inheritdoc/>
    public override bool IsClosed => _closed;

    /// <inheritdoc/>
    public override int Depth => 0;

    /// <inheritdoc/>
    public override int FieldCount => _columns.Length;

    /// <inheritdoc/>
    public override bool HasRows => _x.HasRows;

    /// <summary>The rows that the statements ended so far wrote; -1 when none wrote.</summary>
    public override int RecordsAffected => (int)Math.Min(_x.Affected, int.MaxValue);

    /// <summary>The result's columns.</summary>
    public IReadOnlyList<NucleusColumn> Columns => _columns;

    /// <inheritdoc/>
    public override string GetName(int ordinal) => Column(ordinal).Name;

    /// <inheritdoc/>
    public override string GetDataTypeName(int ordinal) => Column(ordinal).TypeName;

    /// <inheritdoc/>
    public override Type GetFieldType(int ordinal) => Column(ordinal).ClrType;

    private NucleusColumn Column(int ordinal) => (uint)ordinal < (uint)_columns.Length ? _columns[ordinal]
        : throw new IndexOutOfRangeException($"no column {ordinal}: the result has {_columns.Length}");

    /// <summary>The column of that name, whatever the case when none has it so.</summary>
    public override int GetOrdinal(string name)
    {
        int at = Array.FindIndex(_columns, c => c.Name == name);
        if (at < 0) at = Array.FindIndex(_columns, c => c.Name.Equals(name, StringComparison.OrdinalIgnoreCase));
        return at >= 0 ? at : throw new IndexOutOfRangeException($"no column \"{name}\"");
    }

    /// <inheritdoc/>
    public override IEnumerator GetEnumerator() => new DbEnumerator(this, _behavior.HasFlag(CommandBehavior.CloseConnection));

    /// <summary>The columns as ADO.NET describes them.</summary>
    public ReadOnlyCollection<DbColumn> GetColumnSchema() =>
        Array.AsReadOnly(_columns.Select((c, i) => (DbColumn)new Described(c, i)).ToArray());

    /// <inheritdoc/>
    public override Task<ReadOnlyCollection<DbColumn>> GetColumnSchemaAsync(CancellationToken cancellationToken = default) => Task.FromResult(GetColumnSchema());

    private sealed class Described : DbColumn
    {
        internal Described(NucleusColumn c, int ordinal)
        {
            (ColumnName, ColumnOrdinal, DataType, DataTypeName) = (c.Name, ordinal, c.ClrType, c.TypeName);
            AllowDBNull = true;
        }
    }

    /// <inheritdoc/>
    public override DataTable? GetSchemaTable()
    {
        if (_columns.Length == 0) return null;
        var t = new DataTable("SchemaTable") { Locale = System.Globalization.CultureInfo.InvariantCulture };
        t.Columns.Add(SchemaTableColumn.ColumnName, typeof(string));
        t.Columns.Add(SchemaTableColumn.ColumnOrdinal, typeof(int));
        t.Columns.Add(SchemaTableColumn.ColumnSize, typeof(int));
        t.Columns.Add(SchemaTableColumn.DataType, typeof(Type));
        t.Columns.Add(SchemaTableColumn.ProviderType, typeof(int));
        t.Columns.Add(SchemaTableColumn.AllowDBNull, typeof(bool));
        t.Columns.Add(SchemaTableColumn.IsLong, typeof(bool));
        t.Columns.Add("DataTypeName", typeof(string));
        for (int i = 0; i < _columns.Length; i++)
        {
            var c = _columns[i];
            t.Rows.Add(c.Name, i, -1, c.ClrType, (int)c.Tag, true, false, c.TypeName);
        }
        return t;
    }

    // -------------------------------------------------------- the values

    /// <summary>The value's bytes, its tag first; throws outside a row.</summary>
    private ReadOnlySpan<byte> At(int ordinal)
    {
        Column(ordinal);
        if (!_onRow) throw new InvalidOperationException("the reader is on no row: call Read first");
        int start = _offsets[ordinal];
        int end = ordinal + 1 < _offsets.Length ? _offsets[ordinal + 1] : _rowEnd;
        return _buffer.AsSpan(start, end - start);
    }

    private ReadOnlySpan<byte> NotNull(int ordinal)
    {
        var v = At(ordinal);
        return v[0] != Tag.Null ? v : throw new InvalidCastException($"column \"{_columns[ordinal].Name}\" is NULL here: ask IsDBNull first");
    }

    /// <inheritdoc/>
    public override bool IsDBNull(int ordinal) => At(ordinal)[0] == Tag.Null;

    /// <summary>
    /// The value as its column's type (<see cref="GetFieldType"/>), <see cref="DBNull"/> for NULL; a
    /// <c>numeric</c> that no decimal holds exactly as a <see cref="NucleusNumeric"/>.
    /// </summary>
    public override object GetValue(int ordinal)
    {
        var r = new WireReader(At(ordinal));
        return Values.Read(ref r, _columns[ordinal].ElementTag) ?? DBNull.Value;
    }

    /// <inheritdoc/>
    public override int GetValues(object[] values)
    {
        ArgumentNullException.ThrowIfNull(values);
        int n = Math.Min(values.Length, _columns.Length);
        for (int i = 0; i < n; i++) values[i] = GetValue(i);
        return n;
    }

    /// <inheritdoc/>
    public override object this[int ordinal] => GetValue(ordinal);

    /// <inheritdoc/>
    public override object this[string name] => GetValue(GetOrdinal(name));

    /// <summary>
    /// The value as a <typeparamref name="T"/> that holds it without a loss: an
    /// <see cref="InvalidCastException"/> or an <see cref="OverflowException"/> otherwise. NULL is a
    /// nullable value type's null; to other types it is an <see cref="InvalidCastException"/>.
    /// </summary>
    public override T GetFieldValue<T>(int ordinal)
    {
        var bytes = At(ordinal);
        if (bytes[0] == Tag.Null)
        {
            if (default(T) is null && typeof(T).IsValueType) return default!;
            if (typeof(T) == typeof(object)) return (T)(object)DBNull.Value;
            NotNull(ordinal);
        }
        var r = new WireReader(bytes[1..]);
        // The common ones without a box; (T)(object) is free where T is a value type.
        switch (bytes[0])
        {
            case Tag.Integer when typeof(T) == typeof(int): return (T)(object)r.I32();
            case Tag.BigInt when typeof(T) == typeof(long): return (T)(object)r.I64();
            case Tag.Double when typeof(T) == typeof(double): return (T)(object)r.F64();
            case Tag.Boolean when typeof(T) == typeof(bool): return (T)(object)(r.U8() != 0);
            case Tag.Time when typeof(T) == typeof(TimeSpan): return (T)(object)TimeSpan.FromTicks(r.I64() * TimeSpan.TicksPerMicrosecond);
        }
        r = new WireReader(bytes);
        return (T)Values.ConvertTo(Values.Read(ref r, _columns[ordinal].ElementTag)!, typeof(T));
    }

    /// <inheritdoc/>
    public override bool GetBoolean(int ordinal) => GetFieldValue<bool>(ordinal);

    /// <inheritdoc/>
    public override byte GetByte(int ordinal) => GetFieldValue<byte>(ordinal);

    /// <inheritdoc/>
    public override short GetInt16(int ordinal) => GetFieldValue<short>(ordinal);

    /// <inheritdoc/>
    public override int GetInt32(int ordinal) => GetFieldValue<int>(ordinal);

    /// <inheritdoc/>
    public override long GetInt64(int ordinal) => GetFieldValue<long>(ordinal);

    /// <inheritdoc/>
    public override float GetFloat(int ordinal) => GetFieldValue<float>(ordinal);

    /// <inheritdoc/>
    public override double GetDouble(int ordinal) => GetFieldValue<double>(ordinal);

    /// <summary>A <c>numeric</c> or an integer; an <see cref="OverflowException"/> when no decimal holds it exactly.</summary>
    public override decimal GetDecimal(int ordinal) => GetFieldValue<decimal>(ordinal);

    /// <inheritdoc/>
    public override string GetString(int ordinal) => GetFieldValue<string>(ordinal);

    /// <inheritdoc/>
    public override char GetChar(int ordinal) => GetFieldValue<char>(ordinal);

    /// <inheritdoc/>
    public override Guid GetGuid(int ordinal) => GetFieldValue<Guid>(ordinal);

    /// <summary>A <c>timestamp</c> (of no kind), a <c>timestamptz</c> (in UTC) or a <c>date</c> (its midnight).</summary>
    public override DateTime GetDateTime(int ordinal) => GetFieldValue<DateTime>(ordinal);

    /// <summary>A <c>timestamptz</c>, in UTC.</summary>
    public DateTimeOffset GetDateTimeOffset(int ordinal) => GetFieldValue<DateTimeOffset>(ordinal);

    /// <summary>A <c>time</c> (24:00 as it is) or an <c>interval</c> without months.</summary>
    public TimeSpan GetTimeSpan(int ordinal) => GetFieldValue<TimeSpan>(ordinal);

    /// <inheritdoc/>
    public override Stream GetStream(int ordinal) => GetFieldValue<Stream>(ordinal);

    /// <inheritdoc/>
    public override TextReader GetTextReader(int ordinal) => new StringReader(GetString(ordinal));

    /// <inheritdoc/>
    public override long GetBytes(int ordinal, long dataOffset, byte[]? buffer, int bufferOffset, int length) =>
        Part(GetFieldValue<byte[]>(ordinal), dataOffset, buffer, bufferOffset, length);

    /// <inheritdoc/>
    public override long GetChars(int ordinal, long dataOffset, char[]? buffer, int bufferOffset, int length) =>
        Part(GetString(ordinal).ToCharArray(), dataOffset, buffer, bufferOffset, length);

    private static long Part<T>(T[] all, long from, T[]? to, int at, int length)
    {
        if (to is null) return all.Length;
        ArgumentOutOfRangeException.ThrowIfNegative(from);
        int n = (int)Math.Min(length, Math.Max(0, all.Length - from));
        if (n > 0) Array.Copy(all, from, to, at, n);
        return n;
    }
}
