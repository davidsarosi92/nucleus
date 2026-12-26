// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Globalization;
using System.Numerics;

namespace Nucleus.Data;

/// <summary>
/// A <c>numeric</c> as the server holds it, exact: <see cref="Mantissa"/> × 10^-<see cref="Scale"/>.
/// A value that fits a <see cref="decimal"/> comes as one; this is for those that do not (more than
/// 28 digits), and to send them.
/// </summary>
public readonly struct NucleusNumeric : IEquatable<NucleusNumeric>, IComparable<NucleusNumeric>, IFormattable
{
    /// <summary>The most digits after the point.</summary>
    public const int MaxScale = 38;

    /// <summary>The value <paramref name="mantissa"/> × 10^-<paramref name="scale"/>.</summary>
    public NucleusNumeric(Int128 mantissa, int scale = 0)
    {
        ArgumentOutOfRangeException.ThrowIfNegative(scale);
        ArgumentOutOfRangeException.ThrowIfGreaterThan(scale, MaxScale);
        Mantissa = mantissa;
        Scale = scale;
    }

    /// <summary>The same value as <paramref name="value"/>, its scale kept.</summary>
    public NucleusNumeric(decimal value)
    {
        Span<int> bits = stackalloc int[4];
        decimal.GetBits(value, bits);
        var magnitude = new UInt128((uint)bits[2], ((ulong)(uint)bits[1] << 32) | (uint)bits[0]);
        Mantissa = bits[3] < 0 ? -(Int128)magnitude : (Int128)magnitude;
        Scale = (bits[3] >> 16) & 0xff;
    }

    /// <summary>The value's digits, without the point.</summary>
    public Int128 Mantissa { get; }

    /// <summary>How many of the digits are after the point.</summary>
    public int Scale { get; }

    /// <summary>
    /// The value as a <see cref="decimal"/> if one holds it exactly (zeros at the end of the
    /// fraction may go); never rounded.
    /// </summary>
    public bool TryToDecimal(out decimal value)
    {
        Int128 m = Mantissa;
        int scale = Scale;
        UInt128 limit = UInt128.One << 96;
        while (scale > 28 || Magnitude(m) >= limit)
        {
            if (scale == 0 || m % 10 != 0)
            {
                value = 0;
                return false;
            }
            m /= 10;
            scale--;
        }
        UInt128 u = Magnitude(m);
        value = new decimal((int)(uint)u, (int)(uint)(u >> 32), (int)(uint)(u >> 64), m < 0, (byte)scale);
        return true;
    }

    private static UInt128 Magnitude(Int128 m) => m < 0 ? unchecked((UInt128)(-m)) : (UInt128)m;

    /// <summary>The value as a <see cref="decimal"/>; an <see cref="OverflowException"/> when none holds it exactly.</summary>
    public static explicit operator decimal(NucleusNumeric value) =>
        value.TryToDecimal(out decimal d) ? d : throw new OverflowException($"the numeric {value} does not fit a decimal exactly");

    /// <summary>The same value.</summary>
    public static implicit operator NucleusNumeric(decimal value) => new(value);

    /// <summary>The integer <paramref name="value"/>; an <see cref="OverflowException"/> past 128 bits.</summary>
    public static explicit operator NucleusNumeric(BigInteger value) => new(checked((Int128)value));

    /// <summary>Reads digits with an optional sign, point and exponent, exactly.</summary>
    /// <exception cref="FormatException">It is not a number.</exception>
    /// <exception cref="OverflowException">It does not fit a <c>numeric</c>.</exception>
    public static NucleusNumeric Parse(string text)
    {
        ArgumentNullException.ThrowIfNull(text);
        ReadOnlySpan<char> s = text.AsSpan().Trim();
        int exponent = 0;
        int e = s.IndexOfAny('e', 'E');
        if (e >= 0)
        {
            exponent = int.Parse(s[(e + 1)..], NumberStyles.AllowLeadingSign, CultureInfo.InvariantCulture);
            s = s[..e];
        }
        bool negative = s.Length > 0 && s[0] == '-';
        if (s.Length > 0 && s[0] is '-' or '+') s = s[1..];
        int point = s.IndexOf('.');
        string digits = point < 0 ? s.ToString() : string.Concat(s[..point], s[(point + 1)..]);
        if (digits.Length == 0 || digits.AsSpan().ContainsAnyExceptInRange('0', '9'))
            throw new FormatException($"\"{text}\" is not a number");
        var m = BigInteger.Parse(digits, NumberStyles.None, CultureInfo.InvariantCulture);
        long scale = (point < 0 ? 0 : s.Length - point - 1) - (long)exponent;
        if (m.IsZero) scale = Math.Clamp(scale, 0, MaxScale);
        if (scale < -MaxScale) throw new OverflowException($"{text} does not fit a numeric");
        if (scale < 0)
        {
            m *= BigInteger.Pow(10, (int)-scale);
            scale = 0;
        }
        for (; scale > MaxScale; scale--)
        {
            m = BigInteger.DivRem(m, 10, out var rest);
            if (!rest.IsZero) throw new OverflowException($"{text} does not fit a numeric");
        }
        return new NucleusNumeric(checked((Int128)(negative ? -m : m)), (int)scale);
    }

    /// <summary>The digits and the point, exact: <c>-12.50</c>.</summary>
    public override string ToString()
    {
        string digits = Magnitude(Mantissa).ToString(CultureInfo.InvariantCulture).PadLeft(Scale + 1, '0');
        string sign = Mantissa < 0 ? "-" : "";
        return Scale == 0 ? sign + digits : $"{sign}{digits[..^Scale]}.{digits[^Scale..]}";
    }

    /// <summary><see cref="ToString()"/>: the format and the culture change nothing.</summary>
    public string ToString(string? format, IFormatProvider? formatProvider) => ToString();

    /// <summary>By value: 1.5 and 1.50 compare equal.</summary>
    public int CompareTo(NucleusNumeric other)
    {
        BigInteger a = Mantissa, b = other.Mantissa;
        if (Scale < other.Scale) a *= BigInteger.Pow(10, other.Scale - Scale);
        else b *= BigInteger.Pow(10, Scale - other.Scale);
        return a.CompareTo(b);
    }

    /// <summary>By value: 1.5 and 1.50 are equal.</summary>
    public bool Equals(NucleusNumeric other) => CompareTo(other) == 0;

    /// <inheritdoc/>
    public override bool Equals(object? obj) => obj is NucleusNumeric n && Equals(n);

    /// <inheritdoc/>
    public override int GetHashCode()
    {
        Int128 m = Mantissa;
        int scale = Scale;
        while (scale > 0 && m % 10 == 0)
        {
            m /= 10;
            scale--;
        }
        return HashCode.Combine(m, scale);
    }

    /// <summary>Equal by value.</summary>
    public static bool operator ==(NucleusNumeric left, NucleusNumeric right) => left.Equals(right);

    /// <summary>Not equal by value.</summary>
    public static bool operator !=(NucleusNumeric left, NucleusNumeric right) => !left.Equals(right);
}
