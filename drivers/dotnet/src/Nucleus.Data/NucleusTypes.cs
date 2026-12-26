// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Globalization;
using System.Net;
using System.Net.Sockets;
using System.Text;

namespace Nucleus.Data;

/// <summary>A nucleus type, for <see cref="NucleusParameter.NucleusDbType"/>.</summary>
public enum NucleusDbType
{
    /// <summary>By the value's .NET type.</summary>
    Unknown,
    /// <summary><c>boolean</c></summary>
    Boolean,
    /// <summary><c>smallint</c></summary>
    SmallInt,
    /// <summary><c>integer</c></summary>
    Integer,
    /// <summary><c>bigint</c></summary>
    BigInt,
    /// <summary><c>real</c></summary>
    Real,
    /// <summary><c>double precision</c></summary>
    Double,
    /// <summary><c>numeric</c></summary>
    Numeric,
    /// <summary><c>text</c>, <c>varchar</c>, <c>char(n)</c>, an enum's value</summary>
    Text,
    /// <summary><c>bytea</c></summary>
    Bytea,
    /// <summary><c>date</c></summary>
    Date,
    /// <summary><c>time</c></summary>
    Time,
    /// <summary><c>timestamp</c></summary>
    Timestamp,
    /// <summary><c>timestamptz</c></summary>
    TimestampTz,
    /// <summary><c>interval</c></summary>
    Interval,
    /// <summary><c>uuid</c></summary>
    Uuid,
    /// <summary><c>inet</c></summary>
    Inet,
    /// <summary><c>cidr</c></summary>
    Cidr,
    /// <summary><c>json</c></summary>
    Json,
    /// <summary><c>vector</c></summary>
    Vector,
    /// <summary><c>sparsevec</c></summary>
    SparseVector,
}

/// <summary>An <c>interval</c>: months, days and microseconds, each kept apart as the server does.</summary>
public readonly record struct NucleusInterval(int Months, int Days, long Microseconds)
{
    /// <summary><paramref name="span"/> as days and microseconds.</summary>
    public static NucleusInterval FromTimeSpan(TimeSpan span)
    {
        long days = span.Ticks / TimeSpan.TicksPerDay;
        return new(0, (int)days, (span.Ticks - days * TimeSpan.TicksPerDay) / TimeSpan.TicksPerMicrosecond);
    }

    /// <summary>
    /// The length of time, a day being 24 hours; an <see cref="InvalidCastException"/> when it has
    /// months, whose length differs.
    /// </summary>
    public TimeSpan ToTimeSpan() => Months != 0
        ? throw new InvalidCastException("an interval with months is no TimeSpan: read a NucleusInterval")
        : new TimeSpan(checked(Days * TimeSpan.TicksPerDay + Microseconds * TimeSpan.TicksPerMicrosecond));
}

/// <summary>
/// An <c>inet</c>: an address and its mask length — 32 or 128: a host. (A <c>cidr</c>, which has no
/// host bits, is an <see cref="IPNetwork"/>.)
/// </summary>
public readonly record struct NucleusInet
{
    /// <summary><paramref name="address"/> with <paramref name="bits"/> of network.</summary>
    public NucleusInet(IPAddress address, int bits)
    {
        ArgumentNullException.ThrowIfNull(address);
        ArgumentOutOfRangeException.ThrowIfNegative(bits);
        ArgumentOutOfRangeException.ThrowIfGreaterThan(bits, Full(address));
        Address = address;
        Bits = bits;
    }

    /// <summary>A host.</summary>
    public NucleusInet(IPAddress address) : this(address, address is null ? 0 : Full(address)) { }

    /// <summary>The address.</summary>
    public IPAddress Address { get; }

    /// <summary>The mask's length.</summary>
    public int Bits { get; }

    /// <summary>Whether the mask covers the whole address.</summary>
    public bool IsHost => Bits == Full(Address);

    private static int Full(IPAddress a) => a.AddressFamily == AddressFamily.InterNetwork ? 32 : 128;

    /// <summary>Reads <c>10.1.2.3/8</c> or <c>::1</c>.</summary>
    public static NucleusInet Parse(string text)
    {
        ArgumentNullException.ThrowIfNull(text);
        int slash = text.IndexOf('/');
        return slash < 0
            ? new(IPAddress.Parse(text))
            : new(IPAddress.Parse(text[..slash]), int.Parse(text.AsSpan(slash + 1), NumberStyles.None, CultureInfo.InvariantCulture));
    }

    /// <summary>The address, with its mask's length unless it is a host.</summary>
    public override string ToString() => IsHost ? Address.ToString() : $"{Address}/{Bits}";
}

/// <summary>A JSON text sent as <c>json</c>. (A <c>json</c> value is read as a string, its text.)</summary>
public readonly record struct NucleusJson(string Text)
{
    /// <summary>The text.</summary>
    public override string ToString() => Text;
}

/// <summary>A value of another registered type: the type's name and the value's binary form.</summary>
public sealed class NucleusExt(string typeName, byte[] data) : IEquatable<NucleusExt>
{
    /// <summary>The type's name.</summary>
    public string TypeName { get; } = typeName;

    /// <summary>The value's bytes, in the type's own form.</summary>
    public byte[] Data { get; } = data;

    /// <inheritdoc/>
    public bool Equals(NucleusExt? other) => other is not null && TypeName == other.TypeName && Data.AsSpan().SequenceEqual(other.Data);

    /// <inheritdoc/>
    public override bool Equals(object? obj) => Equals(obj as NucleusExt);

    /// <inheritdoc/>
    public override int GetHashCode()
    {
        var h = new HashCode();
        h.Add(TypeName);
        h.AddBytes(Data);
        return h.ToHashCode();
    }
}

/// <summary>
/// A <c>sparsevec</c>: its dimensions and its components that are not zero — positions from 0,
/// ascending, each with its value. (The text form counts from 1: <c>{1:0.5,4:2}/10</c>.)
/// </summary>
public sealed class NucleusSparseVector : IEquatable<NucleusSparseVector>
{
    /// <summary>The components <paramref name="values"/> at <paramref name="indices"/>.</summary>
    public NucleusSparseVector(int dimensions, int[] indices, float[] values)
    {
        ArgumentNullException.ThrowIfNull(indices);
        ArgumentNullException.ThrowIfNull(values);
        if (indices.Length != values.Length) throw new ArgumentException("a sparse vector's indices and values differ in number");
        Dimensions = dimensions;
        Indices = indices;
        Values = values;
    }

    /// <summary>From position (from 0) to value; zeros left out.</summary>
    public static NucleusSparseVector Of(IEnumerable<KeyValuePair<int, float>> components, int dimensions)
    {
        var kept = components.Where(c => c.Value != 0).OrderBy(c => c.Key).ToArray();
        return new(dimensions, Array.ConvertAll(kept, c => c.Key), Array.ConvertAll(kept, c => c.Value));
    }

    /// <summary>How many components it has, zeros counted.</summary>
    public int Dimensions { get; }

    /// <summary>The positions, from 0.</summary>
    public int[] Indices { get; }

    /// <summary>The value at each of the positions.</summary>
    public float[] Values { get; }

    /// <summary>Every component.</summary>
    public float[] ToArray()
    {
        var all = new float[Dimensions];
        for (int i = 0; i < Indices.Length; i++) all[Indices[i]] = Values[i];
        return all;
    }

    /// <inheritdoc/>
    public bool Equals(NucleusSparseVector? other) => other is not null && Dimensions == other.Dimensions
        && Indices.AsSpan().SequenceEqual(other.Indices) && Values.AsSpan().SequenceEqual(other.Values);

    /// <inheritdoc/>
    public override bool Equals(object? obj) => Equals(obj as NucleusSparseVector);

    /// <inheritdoc/>
    public override int GetHashCode()
    {
        var h = new HashCode();
        h.Add(Dimensions);
        foreach (int i in Indices) h.Add(i);
        foreach (float v in Values) h.Add(v);
        return h.ToHashCode();
    }

    /// <summary>The server's text form.</summary>
    public override string ToString()
    {
        var b = new StringBuilder("{");
        for (int i = 0; i < Indices.Length; i++)
        {
            if (i > 0) b.Append(',');
            b.Append(CultureInfo.InvariantCulture, $"{(long)(uint)Indices[i] + 1}:{Values[i]}");
        }
        return b.Append(CultureInfo.InvariantCulture, $"}}/{(uint)Dimensions}").ToString();
    }
}

/// <summary>A result's column: its name and its type as the server names it.</summary>
public sealed class NucleusColumn
{
    internal NucleusColumn(string name, byte tag, byte element, string typeName)
    {
        (Name, Tag, ElementTag, TypeName) = (name, tag, element, typeName);
        ClrType = Nucleus.Data.Values.ClrType(tag, element, typeName);
    }

    internal byte Tag { get; }
    internal byte ElementTag { get; }

    /// <summary>The column's name.</summary>
    public string Name { get; }

    /// <summary>The type: <c>integer</c>, <c>text[]</c>, an enum's or a registered type's name.</summary>
    public string TypeName { get; }

    /// <summary>The .NET type its values come as.</summary>
    public Type ClrType { get; }
}
