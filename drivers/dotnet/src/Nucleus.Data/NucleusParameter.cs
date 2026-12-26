// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Collections;
using System.Data;
using System.Data.Common;
using System.Diagnostics.CodeAnalysis;

namespace Nucleus.Data;

/// <summary>
/// A command's parameter: without a name the statement's <c>$1</c>, <c>$2</c>, … in their order,
/// with one its <c>@name</c>. Its type is its value's, unless <see cref="NucleusDbType"/> or
/// <see cref="DbType"/> says another; the server fits it to the place it is used in.
/// </summary>
public sealed class NucleusParameter : DbParameter
{
    private string _name = "";
    private string _source = "";
    private DbType? _dbType;
    private NucleusDbType _type;

    /// <summary>A parameter without a name or a value.</summary>
    public NucleusParameter() { }

    /// <summary>The next positional parameter.</summary>
    public NucleusParameter(object? value) => Value = value;

    /// <summary>The parameter <paramref name="name"/>, with or without its <c>@</c>.</summary>
    public NucleusParameter(string? name, object? value)
    {
        ParameterName = name;
        Value = value;
    }

    /// <summary>The parameter <paramref name="name"/>, sent as <paramref name="type"/>.</summary>
    public NucleusParameter(string? name, NucleusDbType type, object? value) : this(name, value) => NucleusDbType = type;

    /// <summary>The name without its <c>@</c>.</summary>
    internal string Name { get; private set; } = "";

    internal Bound Bound => new(Value, _type);

    /// <inheritdoc/>
    [AllowNull]
    public override string ParameterName
    {
        get => _name;
        set
        {
            _name = value ?? "";
            Name = _name.TrimStart('@');
        }
    }

    /// <inheritdoc/>
    public override object? Value { get; set; }

    /// <summary>The type the value is sent as (<see cref="NucleusDbType.Unknown"/>: its own).</summary>
    public NucleusDbType NucleusDbType
    {
        get => _type;
        set
        {
            _type = value;
            _dbType = null;
        }
    }

    /// <inheritdoc/>
    public override DbType DbType
    {
        get => _dbType ?? _type switch
        {
            NucleusDbType.Boolean => DbType.Boolean,
            NucleusDbType.SmallInt => DbType.Int16,
            NucleusDbType.Integer => DbType.Int32,
            NucleusDbType.BigInt => DbType.Int64,
            NucleusDbType.Real => DbType.Single,
            NucleusDbType.Double => DbType.Double,
            NucleusDbType.Numeric => DbType.Decimal,
            NucleusDbType.Text => DbType.String,
            NucleusDbType.Bytea => DbType.Binary,
            NucleusDbType.Date => DbType.Date,
            NucleusDbType.Time => DbType.Time,
            NucleusDbType.Timestamp => DbType.DateTime2,
            NucleusDbType.TimestampTz => DbType.DateTimeOffset,
            NucleusDbType.Uuid => DbType.Guid,
            _ => DbType.Object,
        };
        set
        {
            _dbType = value;
            _type = value switch
            {
                DbType.Boolean => NucleusDbType.Boolean,
                DbType.Byte or DbType.SByte or DbType.Int16 => NucleusDbType.SmallInt,
                DbType.UInt16 or DbType.Int32 => NucleusDbType.Integer,
                DbType.UInt32 or DbType.Int64 => NucleusDbType.BigInt,
                DbType.UInt64 or DbType.Decimal or DbType.VarNumeric or DbType.Currency => NucleusDbType.Numeric,
                DbType.Single => NucleusDbType.Real,
                DbType.Double => NucleusDbType.Double,
                DbType.String or DbType.StringFixedLength or DbType.AnsiString or DbType.AnsiStringFixedLength or DbType.Xml => NucleusDbType.Text,
                DbType.Binary => NucleusDbType.Bytea,
                DbType.Date => NucleusDbType.Date,
                DbType.Time => NucleusDbType.Time,
                DbType.DateTime2 => NucleusDbType.Timestamp,
                DbType.DateTimeOffset => NucleusDbType.TimestampTz,
                DbType.Guid => NucleusDbType.Uuid,
                // DateTime: a timestamp or a timestamptz, as the value's Kind says.
                _ => NucleusDbType.Unknown,
            };
        }
    }

    /// <inheritdoc/>
    public override void ResetDbType() => NucleusDbType = NucleusDbType.Unknown;

    /// <summary><see cref="ParameterDirection.Input"/>: the only one the server has.</summary>
    public override ParameterDirection Direction
    {
        get => ParameterDirection.Input;
        set
        {
            if (value != ParameterDirection.Input) throw new NotSupportedException("nucleus has input parameters only: read a result (RETURNING) instead");
        }
    }

    /// <inheritdoc/>
    public override bool IsNullable { get; set; } = true;

    /// <summary>Not used: a value is sent whole.</summary>
    public override int Size { get; set; }

    /// <inheritdoc/>
    [AllowNull]
    public override string SourceColumn { get => _source; set => _source = value ?? ""; }

    /// <inheritdoc/>
    public override bool SourceColumnNullMapping { get; set; }

    /// <inheritdoc/>
    public override string ToString() => ParameterName;
}

/// <summary>A command's parameters.</summary>
public sealed class NucleusParameterCollection : DbParameterCollection
{
    internal List<NucleusParameter> Items { get; } = [];

    /// <summary>Adds the next positional parameter.</summary>
    public NucleusParameter AddWithValue(object? value) => Add(new NucleusParameter(value));

    /// <summary>Adds the parameter <paramref name="parameterName"/>.</summary>
    public NucleusParameter AddWithValue(string parameterName, object? value) => Add(new NucleusParameter(parameterName, value));

    /// <summary>Adds the parameter <paramref name="parameterName"/>, sent as <paramref name="type"/>.</summary>
    public NucleusParameter AddWithValue(string parameterName, NucleusDbType type, object? value) => Add(new NucleusParameter(parameterName, type, value));

    /// <summary>Adds <paramref name="parameter"/>.</summary>
    public NucleusParameter Add(NucleusParameter parameter)
    {
        ArgumentNullException.ThrowIfNull(parameter);
        Items.Add(parameter);
        return parameter;
    }

    private static NucleusParameter Ours(object value) => value as NucleusParameter
        ?? throw new InvalidCastException($"a NucleusParameter is needed, not a {value?.GetType().Name ?? "null"} (AddWithValue takes a value)");

    /// <inheritdoc/>
    public override int Add(object value)
    {
        Items.Add(Ours(value));
        return Items.Count - 1;
    }

    /// <inheritdoc/>
    public override void AddRange(Array values)
    {
        ArgumentNullException.ThrowIfNull(values);
        foreach (object v in values) Add(v);
    }

    /// <inheritdoc/>
    public override int Count => Items.Count;

    /// <inheritdoc/>
    public override object SyncRoot => ((ICollection)Items).SyncRoot;

    /// <inheritdoc/>
    public override void Clear() => Items.Clear();

    /// <inheritdoc/>
    public override bool Contains(object value) => value is NucleusParameter p && Items.Contains(p);

    /// <inheritdoc/>
    public override bool Contains(string value) => IndexOf(value) >= 0;

    /// <inheritdoc/>
    public override void CopyTo(Array array, int index) => ((ICollection)Items).CopyTo(array, index);

    /// <inheritdoc/>
    public override IEnumerator GetEnumerator() => Items.GetEnumerator();

    /// <inheritdoc/>
    public override int IndexOf(object value) => value is NucleusParameter p ? Items.IndexOf(p) : -1;

    /// <summary>The place of the parameter of that name, with or without its <c>@</c>; whatever the case when none has it so.</summary>
    public override int IndexOf(string parameterName)
    {
        string name = (parameterName ?? "").TrimStart('@');
        int at = Items.FindIndex(p => p.Name == name);
        return at >= 0 ? at : Items.FindIndex(p => p.Name.Equals(name, StringComparison.OrdinalIgnoreCase));
    }

    private int Need(string name) => IndexOf(name) is >= 0 and var i ? i : throw new ArgumentException($"no parameter {name}");

    /// <inheritdoc/>
    public override void Insert(int index, object value) => Items.Insert(index, Ours(value));

    /// <inheritdoc/>
    public override void Remove(object value) => Items.Remove(Ours(value));

    /// <inheritdoc/>
    public override void RemoveAt(int index) => Items.RemoveAt(index);

    /// <inheritdoc/>
    public override void RemoveAt(string parameterName) => Items.RemoveAt(Need(parameterName));

    /// <inheritdoc/>
    protected override DbParameter GetParameter(int index) => Items[index];

    /// <inheritdoc/>
    protected override DbParameter GetParameter(string parameterName) => Items[Need(parameterName)];

    /// <inheritdoc/>
    protected override void SetParameter(int index, DbParameter value) => Items[index] = Ours(value);

    /// <inheritdoc/>
    protected override void SetParameter(string parameterName, DbParameter value) => Items[Need(parameterName)] = Ours(value);

    /// <summary>The parameter at <paramref name="index"/>.</summary>
    public new NucleusParameter this[int index] { get => Items[index]; set => Items[index] = Ours(value); }

    /// <summary>The parameter <paramref name="parameterName"/>.</summary>
    public new NucleusParameter this[string parameterName] { get => Items[Need(parameterName)]; set => Items[Need(parameterName)] = Ours(value); }
}
