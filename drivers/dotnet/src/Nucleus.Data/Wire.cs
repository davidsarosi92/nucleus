// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Buffers.Binary;
using System.Text;

namespace Nucleus.Data;

/// <summary>The type and value tags of the nucleus protocol (nucleus DOCS.md section 10).</summary>
internal static class Tag
{
    internal const byte Null = 0, Unknown = 0, Boolean = 1, BigInt = 2, Double = 3, Text = 4, Numeric = 5,
        Date = 6, Timestamp = 7, TimestampTz = 8, Interval = 9, Array = 10, Ext = 11, SmallInt = 12,
        Integer = 13, Real = 14, Bytea = 15, Time = 16, Char = 17, Inet = 18, Cidr = 19, Enum = 20;

    private static readonly string[] Names =
    [
        "unknown", "boolean", "bigint", "double precision", "text", "numeric", "date", "timestamp",
        "timestamptz", "interval", "array", "", "smallint", "integer", "real", "bytea", "time",
        "character", "inet", "cidr",
    ];

    internal static string Name(byte tag) => tag < Names.Length ? Names[tag] : "unknown";
}

/// <summary>Frames being built: every integer little-endian, a string its length and its UTF-8.</summary>
internal sealed class WireWriter
{
    /// <summary>The largest body a frame may have.</summary>
    internal const int MaxBody = 1 << 30;

    private byte[] _buffer = new byte[1024];
    private int _length;
    private int _frame = -1;

    internal int Length => _length;
    internal ReadOnlyMemory<byte> Written => _buffer.AsMemory(0, _length);

    internal void Clear()
    {
        _length = 0;
        _frame = -1;
        // One large statement does not keep its buffer for the connection's life.
        if (_buffer.Length > 1 << 20) _buffer = new byte[1024];
    }

    /// <summary>Drops what was written after <paramref name="length"/>.</summary>
    internal void Truncate(int length)
    {
        _length = length;
        _frame = -1;
    }

    internal void Begin(char kind)
    {
        _frame = _length;
        U8((byte)kind);
        I32(0);
    }

    internal void End()
    {
        int body = _length - _frame - 5;
        if (body > MaxBody) throw new NucleusException("a message of more than 1 GiB", "54000");
        BinaryPrimitives.WriteInt32LittleEndian(_buffer.AsSpan(_frame + 1), body);
        _frame = -1;
    }

    /// <summary>The next <paramref name="count"/> bytes, to fill in.</summary>
    internal Span<byte> Take(int count)
    {
        if (count > _buffer.Length - _length)
        {
            long need = (long)_length + count;
            if (need > Array.MaxLength) throw new NucleusException("a message of more than 1 GiB", "54000");
            Array.Resize(ref _buffer, (int)Math.Min(Array.MaxLength, Math.Max(need, _buffer.Length * 2L)));
        }
        var span = _buffer.AsSpan(_length, count);
        _length += count;
        return span;
    }

    internal void U8(int v) => Take(1)[0] = (byte)v;
    internal void I16(short v) => BinaryPrimitives.WriteInt16LittleEndian(Take(2), v);
    internal void U16(int v) => BinaryPrimitives.WriteUInt16LittleEndian(Take(2), (ushort)v);
    internal void I32(int v) => BinaryPrimitives.WriteInt32LittleEndian(Take(4), v);
    internal void I64(long v) => BinaryPrimitives.WriteInt64LittleEndian(Take(8), v);
    internal void F32(float v) => BinaryPrimitives.WriteSingleLittleEndian(Take(4), v);
    internal void F64(double v) => BinaryPrimitives.WriteDoubleLittleEndian(Take(8), v);
    internal void I128(Int128 v) => BinaryPrimitives.WriteInt128LittleEndian(Take(16), v);
    internal void Raw(ReadOnlySpan<byte> v) => v.CopyTo(Take(v.Length));

    internal void Bytes(ReadOnlySpan<byte> v)
    {
        I32(v.Length);
        Raw(v);
    }

    internal void Str(string v)
    {
        int n = Encoding.UTF8.GetByteCount(v);
        I32(n);
        Encoding.UTF8.GetBytes(v, Take(n));
    }

    /// <summary>A string's UTF-8 without its length.</summary>
    internal void Utf8(string v) => Encoding.UTF8.GetBytes(v, Take(Encoding.UTF8.GetByteCount(v)));

    /// <summary>Zeros up to a multiple of 8 bytes from <paramref name="start"/>.</summary>
    internal void Pad(int start)
    {
        int over = (_length - start) & 7;
        if (over != 0) Take(8 - over).Clear();
    }

    /// <summary>An integer written earlier, filled in now.</summary>
    internal void Patch(int at, int v) => BinaryPrimitives.WriteInt32LittleEndian(_buffer.AsSpan(at), v);
}

/// <summary>Reads a frame's body; a body shorter than it says is a protocol error (08P01).</summary>
internal ref struct WireReader(ReadOnlySpan<byte> body)
{
    private readonly ReadOnlySpan<byte> _body = body;

    internal int Position { get; private set; }
    internal readonly int Remaining => _body.Length - Position;

    internal ReadOnlySpan<byte> Take(int count)
    {
        if (count < 0 || count > Remaining) throw NucleusException.Protocol("a message ends early");
        var span = _body.Slice(Position, count);
        Position += count;
        return span;
    }

    internal readonly byte Peek() => _body[Position];
    internal byte U8() => Take(1)[0];
    internal short I16() => BinaryPrimitives.ReadInt16LittleEndian(Take(2));
    internal int U16() => BinaryPrimitives.ReadUInt16LittleEndian(Take(2));
    internal int I32() => BinaryPrimitives.ReadInt32LittleEndian(Take(4));
    internal uint U32() => BinaryPrimitives.ReadUInt32LittleEndian(Take(4));
    internal long I64() => BinaryPrimitives.ReadInt64LittleEndian(Take(8));
    internal float F32() => BinaryPrimitives.ReadSingleLittleEndian(Take(4));
    internal double F64() => BinaryPrimitives.ReadDoubleLittleEndian(Take(8));
    internal Int128 I128() => BinaryPrimitives.ReadInt128LittleEndian(Take(16));

    /// <summary>Bytes after their length.</summary>
    internal ReadOnlySpan<byte> Bytes() => Take(I32());

    internal string Str() => Encoding.UTF8.GetString(Bytes());

    /// <summary>Passes over one value.</summary>
    internal void Skip()
    {
        byte tag = U8();
        switch (tag)
        {
            case Tag.Null: break;
            case Tag.Boolean: Take(1); break;
            case Tag.SmallInt: Take(2); break;
            case Tag.Integer or Tag.Real or Tag.Date: Take(4); break;
            case Tag.BigInt or Tag.Double or Tag.Timestamp or Tag.TimestampTz or Tag.Time: Take(8); break;
            case Tag.Interval: Take(16); break;
            case Tag.Numeric: Take(17); break;
            case Tag.Text or Tag.Bytea: Bytes(); break;
            case Tag.Ext: Bytes(); Bytes(); break;
            case Tag.Inet or Tag.Cidr:
                byte family = U8();
                Take(1 + (family == 4 ? 4 : 16));
                break;
            case Tag.Array:
                for (uint n = U32(); n > 0; n--)
                {
                    if (Remaining > 0 && Peek() == Tag.Array) throw NucleusException.Protocol("an array in an array");
                    Skip();
                }
                break;
            default: throw NucleusException.Protocol($"unknown value tag {tag}");
        }
    }
}
