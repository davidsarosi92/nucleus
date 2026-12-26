// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Buffers.Binary;
using System.Collections;
using System.Globalization;
using System.Net;
using System.Net.Sockets;
using System.Numerics;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace Nucleus.Data;

/// <summary>Values between .NET's types and the protocol's (nucleus DOCS.md section 10, Values).</summary>
internal static class Values
{
    private const int EpochDay = 730119; // 2000-01-01
    private const long EpochTicks = EpochDay * TimeSpan.TicksPerDay;
    private const long DayMicros = 86_400_000_000;

    // ------------------------------------------------------------- types

    internal static Type ClrType(byte tag, byte element, string typeName) => tag switch
    {
        Tag.Boolean => typeof(bool),
        Tag.SmallInt => typeof(short),
        Tag.Integer => typeof(int),
        Tag.BigInt => typeof(long),
        Tag.Real => typeof(float),
        Tag.Double => typeof(double),
        Tag.Numeric => typeof(decimal),
        Tag.Bytea => typeof(byte[]),
        Tag.Date => typeof(DateOnly),
        Tag.Time => typeof(TimeOnly),
        Tag.Timestamp => typeof(DateTime),
        Tag.TimestampTz => typeof(DateTimeOffset),
        Tag.Interval => typeof(NucleusInterval),
        Tag.Inet => typeof(NucleusInet),
        Tag.Cidr => typeof(IPNetwork),
        Tag.Array => ElementType(element).MakeArrayType(),
        Tag.Ext => typeName switch
        {
            "uuid" => typeof(Guid),
            "vector" => typeof(float[]),
            "sparsevec" => typeof(NucleusSparseVector),
            "json" => typeof(string),
            _ => typeof(NucleusExt),
        },
        _ => typeof(string),
    };

    /// <summary>An array's element: one that may be null, as SQL's may.</summary>
    private static Type ElementType(byte tag)
    {
        if (tag is Tag.Unknown or Tag.Ext) return typeof(object);
        Type t = ClrType(tag, 0, "");
        return t.IsValueType ? typeof(Nullable<>).MakeGenericType(t) : t;
    }

    // ------------------------------------------------------------- reading

    internal static DateOnly ToDate(int days)
    {
        long day = (long)EpochDay + days;
        return day >= 0 && day <= DateOnly.MaxValue.DayNumber
            ? DateOnly.FromDayNumber((int)day)
            : throw new NucleusException("a date outside the years 1 to 9999, which .NET's types do not hold", "22008",
                "Read it as text: column::text.");
    }

    internal static DateTime ToDateTime(long micros, DateTimeKind kind)
    {
        Int128 ticks = (Int128)micros * TimeSpan.TicksPerMicrosecond + EpochTicks;
        return ticks >= 0 && ticks <= DateTime.MaxValue.Ticks
            ? new DateTime((long)ticks, kind)
            : throw new NucleusException("a timestamp outside the years 1 to 9999, which .NET's types do not hold", "22008",
                "Read it as text: column::text.");
    }

    /// <summary>24:00:00, which a TimeOnly does not hold, as the last one it does.</summary>
    internal static TimeOnly ToTime(long micros) =>
        micros >= DayMicros ? TimeOnly.MaxValue : new TimeOnly(micros * TimeSpan.TicksPerMicrosecond);

    /// <summary>One value; null for NULL. <paramref name="element"/>: an array's elements' type.</summary>
    internal static object? Read(ref WireReader r, byte element = 0)
    {
        byte tag = r.U8();
        switch (tag)
        {
            case Tag.Null: return null;
            case Tag.Boolean: return r.U8() != 0;
            case Tag.SmallInt: return r.I16();
            case Tag.Integer: return r.I32();
            case Tag.BigInt: return r.I64();
            case Tag.Real: return r.F32();
            case Tag.Double: return r.F64();
            case Tag.Numeric:
                var n = ReadNumeric(ref r);
                return n.TryToDecimal(out decimal d) ? (object)d : n;
            case Tag.Text: return r.Str();
            case Tag.Bytea: return r.Bytes().ToArray();
            case Tag.Date: return ToDate(r.I32());
            case Tag.Time: return ToTime(r.I64());
            case Tag.Timestamp: return ToDateTime(r.I64(), DateTimeKind.Unspecified);
            case Tag.TimestampTz: return new DateTimeOffset(ToDateTime(r.I64(), DateTimeKind.Utc));
            case Tag.Interval: return new NucleusInterval(r.I32(), r.I32(), r.I64());
            case Tag.Inet: return ReadInet(ref r);
            case Tag.Cidr:
                var net = ReadInet(ref r);
                return new IPNetwork(net.Address, net.Bits);
            case Tag.Array: return ReadArray(ref r, element);
            case Tag.Ext: return ReadExt(r.Str(), r.Bytes());
            default: throw NucleusException.Protocol($"unknown value tag {tag}");
        }
    }

    internal static NucleusNumeric ReadNumeric(ref WireReader r)
    {
        Int128 mantissa = r.I128();
        int scale = r.U8();
        return scale <= NucleusNumeric.MaxScale ? new(mantissa, scale) : throw NucleusException.Protocol($"a numeric of scale {scale}");
    }

    private static NucleusInet ReadInet(ref WireReader r)
    {
        int size = r.U8() == 4 ? 4 : 16;
        int bits = r.U8();
        var address = new IPAddress(r.Take(size));
        return bits <= size * 8 ? new(address, bits) : throw NucleusException.Protocol("an address's mask");
    }

    private static object ReadExt(string name, ReadOnlySpan<byte> data)
    {
        switch (name)
        {
            case "uuid" when data.Length == 16: return new Guid(data, bigEndian: true);
            case "vector" when data.Length % 4 == 0: return Floats(data);
            case "json": return Encoding.UTF8.GetString(data);
            case "sparsevec" when data.Length >= 8:
                int dims = BinaryPrimitives.ReadInt32LittleEndian(data);
                int n = BinaryPrimitives.ReadInt32LittleEndian(data[4..]);
                if (n < 0 || data.Length != 8 + 8L * n) break;
                var at = new int[n];
                for (int i = 0; i < n; i++) at[i] = BinaryPrimitives.ReadInt32LittleEndian(data[(8 + 4 * i)..]);
                return new NucleusSparseVector(dims, at, Floats(data[(8 + 4 * n)..]));
        }
        return new NucleusExt(name, data.ToArray());
    }

    private static float[] Floats(ReadOnlySpan<byte> data)
    {
        var f = new float[data.Length / 4];
        if (BitConverter.IsLittleEndian) data.CopyTo(MemoryMarshal.AsBytes(f.AsSpan()));
        else for (int i = 0; i < f.Length; i++) f[i] = BinaryPrimitives.ReadSingleLittleEndian(data[(4 * i)..]);
        return f;
    }

    private static Array ReadArray(ref WireReader r, byte element)
    {
        int n = r.I32();
        if (n < 0 || n > r.Remaining) throw NucleusException.Protocol("an array's length");
        var items = new object?[n];
        bool numerics = false;
        for (int i = 0; i < n; i++)
        {
            if (r.Remaining > 0 && r.Peek() == Tag.Array) throw NucleusException.Protocol("an array in an array");
            items[i] = Read(ref r);
            numerics |= items[i] is NucleusNumeric;
        }
        // Numerics as decimals, unless one does not fit.
        Type type = numerics ? typeof(NucleusNumeric?) : ElementType(element);
        // An array of a registered type is said to be of text (the protocol
        // has no name for it): its values tell which.
        if (type == typeof(string) && Array.Find(items, x => x is not null) is { } first and not string)
        {
            Type t = first.GetType();
            type = !Array.TrueForAll(items, x => x is null || x.GetType() == t) ? typeof(object)
                : t.IsValueType ? typeof(Nullable<>).MakeGenericType(t) : t;
        }
        if (type == typeof(object)) return items;
        var a = Array.CreateInstance(type, n);
        for (int i = 0; i < n; i++)
        {
            object? v = items[i];
            if (numerics && v is decimal d) v = new NucleusNumeric(d);
            if (v is not null) a.SetValue(v, i);
        }
        return a;
    }

    // ------------------------------------------------------------- converting what was read

    /// <summary>
    /// <paramref name="v"/> (as <see cref="Read"/> gives it, not null) as a <paramref name="to"/>:
    /// only where nothing is lost — an <see cref="OverflowException"/> or an
    /// <see cref="InvalidCastException"/> otherwise.
    /// </summary>
    internal static object ConvertTo(object v, Type to)
    {
        if (to.IsInstanceOfType(v)) return v;
        to = Nullable.GetUnderlyingType(to) ?? to;
        if (to.IsInstanceOfType(v)) return v;
        if (to.IsEnum)
        {
            if (v is string name) return ParseEnum(to, name);
            if (v is short or int or long) return Enum.ToObject(to, ConvertTo(v, Enum.GetUnderlyingType(to)));
            throw Cannot(v, to);
        }
        switch (v)
        {
            case short or int or long:
                long whole = Convert.ToInt64(v, CultureInfo.InvariantCulture);
                if (to == typeof(long)) return whole;
                if (to == typeof(int)) return checked((int)whole);
                if (to == typeof(short)) return checked((short)whole);
                if (to == typeof(byte)) return checked((byte)whole);
                if (to == typeof(sbyte)) return checked((sbyte)whole);
                if (to == typeof(ushort)) return checked((ushort)whole);
                if (to == typeof(uint)) return checked((uint)whole);
                if (to == typeof(ulong)) return checked((ulong)whole);
                if (to == typeof(decimal)) return (decimal)whole;
                if (to == typeof(NucleusNumeric)) return new NucleusNumeric(whole);
                if (to == typeof(BigInteger)) return (BigInteger)whole;
                if (to == typeof(double) && v is not long) return (double)whole;
                break;
            case float f when to == typeof(double): return (double)f;
            case decimal or NucleusNumeric:
                var n = v is decimal dec ? new NucleusNumeric(dec) : (NucleusNumeric)v;
                if (to == typeof(NucleusNumeric)) return n;
                if (to == typeof(decimal)) return (decimal)n;
                break;
            case DateOnly date when to == typeof(DateTime): return date.ToDateTime(TimeOnly.MinValue);
            case DateTime ts when to == typeof(DateOnly) && ts.TimeOfDay == TimeSpan.Zero: return DateOnly.FromDateTime(ts);
            case DateTimeOffset tz when to == typeof(DateTime): return tz.UtcDateTime;
            case TimeOnly time when to == typeof(TimeSpan): return time.ToTimeSpan();
            case NucleusInterval iv when to == typeof(TimeSpan): return iv.ToTimeSpan();
            case NucleusInet inet when to == typeof(IPAddress) && inet.IsHost: return inet.Address;
            case IPNetwork net when to == typeof(NucleusInet): return new NucleusInet(net.BaseAddress, net.PrefixLength);
            case byte[] bytes:
                if (to == typeof(ReadOnlyMemory<byte>)) return new ReadOnlyMemory<byte>(bytes);
                if (to == typeof(Memory<byte>)) return new Memory<byte>(bytes);
                if (to == typeof(Stream)) return new MemoryStream(bytes, false);
                break;
            case float[] floats:
                if (to == typeof(ReadOnlyMemory<float>)) return new ReadOnlyMemory<float>(floats);
                if (to == typeof(Memory<float>)) return new Memory<float>(floats);
                break;
            case string s:
                if (to == typeof(char) && s.Length == 1) return s[0];
                if (to == typeof(char[])) return s.ToCharArray();
                if (to == typeof(NucleusJson)) return new NucleusJson(s);
                if (to == typeof(JsonDocument)) return JsonDocument.Parse(s);
                if (to == typeof(JsonElement))
                {
                    using var doc = JsonDocument.Parse(s);
                    return doc.RootElement.Clone();
                }
                if (typeof(JsonNode).IsAssignableFrom(to) && JsonNode.Parse(s) is { } node && to.IsInstanceOfType(node)) return node;
                break;
        }
        if (v is Array from and not byte[])
        {
            Type? item = to.IsArray && to.GetArrayRank() == 1 ? to.GetElementType()
                : to.IsGenericType && to.GetGenericTypeDefinition() == typeof(List<>) ? to.GetGenericArguments()[0] : null;
            if (item is not null)
            {
                var a = Array.CreateInstance(item, from.Length);
                for (int i = 0; i < from.Length; i++)
                {
                    object? x = from.GetValue(i);
                    if (x is not null) a.SetValue(ConvertTo(x, item), i);
                    else if (item.IsValueType && Nullable.GetUnderlyingType(item) is null)
                        throw new InvalidCastException($"the array has a NULL, which a {item.Name} does not hold: read a {item.Name}?[]");
                }
                return to.IsArray ? a : Activator.CreateInstance(to, a)!;
            }
        }
        throw Cannot(v, to);
    }

    private static object ParseEnum(Type type, string name)
    {
        // Its declared name, whatever the case, or its [EnumMember(Value = …)].
        foreach (object value in Enum.GetValues(type))
        {
            if (EnumName((Enum)value) == name) return value;
        }
        return Enum.TryParse(type, name, true, out object? found) && Enum.IsDefined(type, found!)
            ? found!
            : throw new InvalidCastException($"\"{name}\" is no value of {type.Name}");
    }

    private static string EnumName(Enum value)
    {
        string name = value.ToString();
        var field = value.GetType().GetField(name);
        return field is not null && Attribute.GetCustomAttribute(field, typeof(System.Runtime.Serialization.EnumMemberAttribute))
            is System.Runtime.Serialization.EnumMemberAttribute { Value: { } given } ? given : name;
    }

    private static InvalidCastException Cannot(object v, Type to) =>
        new($"a value read as {v.GetType().Name} is not a {to.Name}, or not without a loss");

    // ------------------------------------------------------------- writing

    private static long Micros(DateTime v) => (v.Ticks - EpochTicks) / TimeSpan.TicksPerMicrosecond
        - ((v.Ticks - EpochTicks) % TimeSpan.TicksPerMicrosecond < 0 ? 1 : 0);

    private static void Ext(WireWriter w, string name, ReadOnlySpan<byte> data)
    {
        w.U8(Tag.Ext);
        w.Str(name);
        w.Bytes(data);
    }

    private static void Inet(WireWriter w, byte tag, IPAddress address, int bits)
    {
        w.U8(tag);
        w.U8(address.AddressFamily == AddressFamily.InterNetwork ? 4 : 6);
        w.U8(bits);
        w.Raw(address.GetAddressBytes());
    }

    private static void Numeric(WireWriter w, NucleusNumeric n)
    {
        w.U8(Tag.Numeric);
        w.I128(n.Mantissa);
        w.U8(n.Scale);
    }

    private static byte[] SparseBytes(NucleusSparseVector v)
    {
        var w = new WireWriter();
        w.I32(v.Dimensions);
        w.I32(v.Indices.Length);
        foreach (int i in v.Indices) w.I32(i);
        foreach (float f in v.Values) w.F32(f);
        return w.Written.ToArray();
    }

    private static void Vector(WireWriter w, ReadOnlySpan<float> v)
    {
        w.U8(Tag.Ext);
        w.Str("vector");
        w.I32(4 * v.Length);
        foreach (float f in v) w.F32(f);
    }

    /// <summary>A parameter, as <paramref name="type"/> (or by its .NET type).</summary>
    internal static void Write(WireWriter w, object? value, NucleusDbType type = NucleusDbType.Unknown)
    {
        if (value is not (null or DBNull) && type != NucleusDbType.Unknown) value = Fit(value, type);
        switch (value)
        {
            case null or DBNull: w.U8(Tag.Null); break;
            case bool v: w.U8(Tag.Boolean); w.U8(v ? 1 : 0); break;
            case byte v: w.U8(Tag.SmallInt); w.I16(v); break;
            case sbyte v: w.U8(Tag.SmallInt); w.I16(v); break;
            case short v: w.U8(Tag.SmallInt); w.I16(v); break;
            case ushort v: w.U8(Tag.Integer); w.I32(v); break;
            case int v: w.U8(Tag.Integer); w.I32(v); break;
            case uint v: w.U8(Tag.BigInt); w.I64(v); break;
            case long v: w.U8(Tag.BigInt); w.I64(v); break;
            case ulong v when v <= long.MaxValue: w.U8(Tag.BigInt); w.I64((long)v); break;
            case ulong v: Numeric(w, new NucleusNumeric(v)); break;
            case float v: w.U8(Tag.Real); w.F32(v); break;
            case double v: w.U8(Tag.Double); w.F64(v); break;
            case decimal v: Numeric(w, new NucleusNumeric(v)); break;
            case NucleusNumeric v: Numeric(w, v); break;
            case BigInteger or Int128 or UInt128: Numeric(w, (NucleusNumeric)Fit(value, NucleusDbType.Numeric)); break;
            case string v: w.U8(Tag.Text); w.Str(v); break;
            case char v: w.U8(Tag.Text); w.Str(v.ToString()); break;
            case char[] v: w.U8(Tag.Text); w.Str(new string(v)); break;
            case Enum v: w.U8(Tag.Text); w.Str(EnumName(v)); break;
            case byte[] v: w.U8(Tag.Bytea); w.Bytes(v); break;
            case ReadOnlyMemory<byte> v: w.U8(Tag.Bytea); w.Bytes(v.Span); break;
            case Memory<byte> v: w.U8(Tag.Bytea); w.Bytes(v.Span); break;
            case ArraySegment<byte> v: w.U8(Tag.Bytea); w.Bytes(v); break;
            case DateOnly v: w.U8(Tag.Date); w.I32(v.DayNumber - EpochDay); break;
            case TimeOnly v: w.U8(Tag.Time); w.I64(v.Ticks / TimeSpan.TicksPerMicrosecond); break;
            case EndOfDay: w.U8(Tag.Time); w.I64(DayMicros); break;
            case DateTime { Kind: DateTimeKind.Unspecified } v: w.U8(Tag.Timestamp); w.I64(Micros(v)); break;
            case DateTime v: w.U8(Tag.TimestampTz); w.I64(Micros(v.ToUniversalTime())); break;
            case DateTimeOffset v: w.U8(Tag.TimestampTz); w.I64(Micros(v.UtcDateTime)); break;
            case TimeSpan v: Write(w, NucleusInterval.FromTimeSpan(v)); break;
            case NucleusInterval v: w.U8(Tag.Interval); w.I32(v.Months); w.I32(v.Days); w.I64(v.Microseconds); break;
            case Guid v:
                Span<byte> guid = stackalloc byte[16];
                v.TryWriteBytes(guid, bigEndian: true, out _);
                Ext(w, "uuid", guid);
                break;
            case IPAddress v: Inet(w, Tag.Inet, v, v.AddressFamily == AddressFamily.InterNetwork ? 32 : 128); break;
            case NucleusInet v: Inet(w, Tag.Inet, v.Address, v.Bits); break;
            case IPNetwork v: Inet(w, Tag.Cidr, v.BaseAddress, v.PrefixLength); break;
            case NucleusJson v: Ext(w, "json", Encoding.UTF8.GetBytes(v.Text)); break;
            case JsonDocument v: Ext(w, "json", JsonSerializer.SerializeToUtf8Bytes(v)); break;
            case JsonElement v: Ext(w, "json", JsonSerializer.SerializeToUtf8Bytes(v)); break;
            case JsonNode v: Ext(w, "json", Encoding.UTF8.GetBytes(v.ToJsonString())); break;
            case float[] v: Vector(w, v); break;
            case ReadOnlyMemory<float> v: Vector(w, v.Span); break;
            case Memory<float> v: Vector(w, v.Span); break;
            case NucleusSparseVector v: Ext(w, "sparsevec", SparseBytes(v)); break;
            case NucleusExt v: Ext(w, v.TypeName, v.Data); break;
            case IEnumerable v:
                w.U8(Tag.Array);
                int at = w.Length, n = 0;
                w.I32(0);
                foreach (object? item in v)
                {
                    Write(w, item);
                    n++;
                }
                w.Patch(at, n);
                break;
            default:
                throw new NucleusException($"a {value.GetType()} cannot be sent as a nucleus value", "22023");
        }
    }

    /// <summary>A time of 24:00:00, which no TimeOnly holds.</summary>
    private sealed class EndOfDay
    {
        internal static readonly EndOfDay Value = new();
    }

    /// <summary><paramref name="v"/> as the .NET type that <paramref name="type"/> is sent from.</summary>
    internal static object Fit(object v, NucleusDbType type)
    {
        try
        {
            return type switch
            {
                NucleusDbType.Boolean => (bool)v,
                NucleusDbType.SmallInt => checked((short)Whole(v)),
                NucleusDbType.Integer => checked((int)Whole(v)),
                NucleusDbType.BigInt => checked((long)Whole(v)),
                NucleusDbType.Real => v is float ? v : (float)Floating(v),
                NucleusDbType.Double => Floating(v),
                NucleusDbType.Numeric => v switch
                {
                    NucleusNumeric => v,
                    decimal d => new NucleusNumeric(d),
                    double or float => NucleusNumeric.Parse(((IFormattable)v).ToString("R", CultureInfo.InvariantCulture)),
                    string s => NucleusNumeric.Parse(s),
                    _ => new NucleusNumeric(Whole(v)),
                },
                NucleusDbType.Text => v switch
                {
                    string or char or char[] or Enum => v,
                    IFormattable f => f.ToString(null, CultureInfo.InvariantCulture),
                    _ => v.ToString() ?? "",
                },
                NucleusDbType.Bytea => v is byte[] or ReadOnlyMemory<byte> or Memory<byte> or ArraySegment<byte> ? v : throw new InvalidCastException(),
                NucleusDbType.Date => v switch
                {
                    DateTime t => DateOnly.FromDateTime(t),
                    DateTimeOffset t => DateOnly.FromDateTime(t.DateTime),
                    string => v,
                    _ => (DateOnly)v,
                },
                NucleusDbType.Time => v switch
                {
                    TimeSpan { Ticks: TimeSpan.TicksPerDay } => EndOfDay.Value,
                    TimeSpan t => TimeOnly.FromTimeSpan(t),
                    DateTime t => TimeOnly.FromDateTime(t),
                    string => v,
                    _ => (TimeOnly)v,
                },
                NucleusDbType.Timestamp => v switch
                {
                    DateTime t => DateTime.SpecifyKind(t, DateTimeKind.Unspecified),
                    DateTimeOffset t => DateTime.SpecifyKind(t.UtcDateTime, DateTimeKind.Unspecified),
                    DateOnly t => t.ToDateTime(TimeOnly.MinValue),
                    _ => (string)v,
                },
                NucleusDbType.TimestampTz => v switch
                {
                    DateTime { Kind: DateTimeKind.Unspecified } t => DateTime.SpecifyKind(t, DateTimeKind.Utc),
                    DateTime or DateTimeOffset => v,
                    _ => (string)v,
                },
                NucleusDbType.Interval => v is TimeSpan or string ? v : (NucleusInterval)v,
                NucleusDbType.Uuid => v is string s ? Guid.Parse(s) : (Guid)v,
                NucleusDbType.Inet => v switch
                {
                    IPAddress or NucleusInet => v,
                    IPNetwork n => new NucleusInet(n.BaseAddress, n.PrefixLength),
                    _ => NucleusInet.Parse((string)v),
                },
                NucleusDbType.Cidr => v is string s ? IPNetwork.Parse(s) : (IPNetwork)v,
                NucleusDbType.Json => v switch
                {
                    string s => new NucleusJson(s),
                    NucleusJson or JsonDocument or JsonElement or JsonNode => v,
                    _ => throw new InvalidCastException(),
                },
                NucleusDbType.Vector => v is IEnumerable<float> f ? f as float[] ?? f.ToArray()
                    : v is ReadOnlyMemory<float> or Memory<float> or string ? v : throw new InvalidCastException(),
                NucleusDbType.SparseVector => v is string ? v : (NucleusSparseVector)v,
                _ => v,
            };
        }
        catch (Exception e) when (e is InvalidCastException or FormatException)
        {
            throw new NucleusException($"a {v.GetType().Name} cannot be sent as {type}", "22P02", null, e);
        }
        catch (Exception e) when (e is OverflowException or ArgumentOutOfRangeException)
        {
            throw new NucleusException($"{v} is out of range for {type}", "22003", null, e);
        }
    }

    private static Int128 Whole(object v) => v switch
    {
        int i => i,
        long i => i,
        short i => i,
        byte i => i,
        sbyte i => i,
        ushort i => i,
        uint i => i,
        ulong i => i,
        Int128 i => i,
        UInt128 i => checked((Int128)i),
        BigInteger i => checked((Int128)i),
        bool b => b ? 1 : 0,
        Enum e => Whole(Convert.ChangeType(e, Enum.GetUnderlyingType(e.GetType()), CultureInfo.InvariantCulture)),
        decimal d when decimal.Truncate(d) == d => (Int128)d,
        double d when Math.Floor(d) == d && Math.Abs(d) < 1e18 => (Int128)d,
        float d when MathF.Floor(d) == d && MathF.Abs(d) < 1e18f => (Int128)d,
        string s => Int128.Parse(s, NumberStyles.AllowLeadingSign, CultureInfo.InvariantCulture),
        _ => throw new InvalidCastException(),
    };

    private static double Floating(object v) => v switch
    {
        double d => d,
        float f => f,
        decimal d => (double)d,
        string s => double.Parse(s, CultureInfo.InvariantCulture),
        _ => (double)Whole(v),
    };

    // ------------------------------------------------------------- columnar

    private static NucleusDbType TypeOf(NucleusColumn c) => c.Tag switch
    {
        Tag.Boolean => NucleusDbType.Boolean,
        Tag.SmallInt => NucleusDbType.SmallInt,
        Tag.Integer => NucleusDbType.Integer,
        Tag.BigInt => NucleusDbType.BigInt,
        Tag.Real => NucleusDbType.Real,
        Tag.Double => NucleusDbType.Double,
        Tag.Numeric => NucleusDbType.Numeric,
        Tag.Bytea => NucleusDbType.Bytea,
        Tag.Date => NucleusDbType.Date,
        Tag.Time => NucleusDbType.Time,
        Tag.Timestamp => NucleusDbType.Timestamp,
        Tag.TimestampTz => NucleusDbType.TimestampTz,
        Tag.Interval => NucleusDbType.Interval,
        Tag.Inet => NucleusDbType.Inet,
        Tag.Cidr => NucleusDbType.Cidr,
        Tag.Array => NucleusDbType.Unknown,
        Tag.Ext => c.TypeName switch
        {
            "uuid" => NucleusDbType.Uuid,
            "json" => NucleusDbType.Json,
            "vector" => NucleusDbType.Vector,
            "sparsevec" => NucleusDbType.SparseVector,
            _ => NucleusDbType.Unknown,
        },
        _ => NucleusDbType.Text,
    };

    /// <summary>A fixed width's bytes per value; 0: a variable width.</summary>
    private static int Width(NucleusColumn c) => c.Tag switch
    {
        Tag.Boolean => 1,
        Tag.SmallInt => 2,
        Tag.Integer or Tag.Real or Tag.Date => 4,
        Tag.BigInt or Tag.Double or Tag.Timestamp or Tag.TimestampTz or Tag.Time => 8,
        Tag.Interval => 16,
        Tag.Numeric => 17,
        Tag.Ext when c.TypeName == "uuid" => 16,
        _ => 0,
    };

    /// <summary>
    /// Rows as a <c>B</c> message's body: a buffer per column (nucleus DOCS.md section 10,
    /// Columnar results), each value fitted to its column's type.
    /// </summary>
    internal static void WriteBatch(WireWriter w, NucleusColumn[] columns, List<object?[]> rows)
    {
        int start = w.Length;
        var scratch = new WireWriter();
        w.I32(rows.Count);
        for (int c = 0; c < columns.Length; c++)
        {
            var column = columns[c];
            bool nulls = rows.Exists(r => r[c] is null or DBNull);
            w.U8(nulls ? 1 : 0);
            if (nulls)
            {
                w.Pad(start);
                var bits = w.Take((rows.Count + 7) / 8);
                bits.Clear();
                for (int i = 0; i < rows.Count; i++)
                {
                    if (rows[i][c] is not (null or DBNull)) bits[i / 8] |= (byte)(1 << (i % 8));
                }
            }
            w.Pad(start);
            int width = Width(column);
            var type = TypeOf(column);
            int offsets = w.Length;
            if (width == 0)
            {
                w.Take(4 * (rows.Count + 1)).Clear();
                w.Pad(start);
            }
            int data = w.Length;
            for (int i = 0; i < rows.Count; i++)
            {
                object? v = rows[i][c];
                if (v is null or DBNull)
                {
                    if (width > 0) w.Take(width).Clear();
                }
                else
                {
                    scratch.Truncate(0);
                    try
                    {
                        Write(scratch, v, type);
                    }
                    catch (NucleusException e)
                    {
                        throw new NucleusException($"column \"{column.Name}\": {e.Reason}", e.SqlState, e.Hint, e);
                    }
                    w.Raw(Slot(scratch.Written.Span, column, width));
                }
                if (width == 0) w.Patch(offsets + 4 * (i + 1), w.Length - data);
            }
            w.Pad(start);
        }
    }

    /// <summary>A tagged value's bytes as its column's buffer has them.</summary>
    private static ReadOnlySpan<byte> Slot(ReadOnlySpan<byte> tagged, NucleusColumn column, int width)
    {
        byte tag = tagged[0];
        bool text = column.Tag is Tag.Text or Tag.Char or Tag.Enum or Tag.Unknown;
        if (tag != (text ? Tag.Text : column.Tag))
            throw new NucleusException($"column \"{column.Name}\" ({column.TypeName}) does not take such a value", "22P02");
        if (width > 0) return tagged[^width..];
        if (tag == Tag.Array) return tagged;
        if (tag is Tag.Inet or Tag.Cidr) return tagged[1..];
        var r = new WireReader(tagged[1..]);
        if (tag == Tag.Ext) r.Bytes();
        return r.Bytes();
    }
}
