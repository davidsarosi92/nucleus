// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Buffers.Binary;
using System.Globalization;
using System.Numerics;
using System.Security.Cryptography;
using System.Text;

namespace Nucleus.Data;

/// <summary>
/// The key of a column encrypted on this side: the server stores <c>bytea</c> ciphertext and never
/// has the key. Equal values are found through a blind index stored beside it, and nothing else of
/// them is. Values go in as <c>byte[]</c>, <c>string</c> or an integer. The format is every driver's:
/// what one encrypts another opens.
/// </summary>
/// <remarks>
/// Format 1. Keys: HMAC-SHA-256 under the master key of <c>nucleus column 1 encrypt\0</c> (or
/// <c>index\0</c>) and the column's name. A value: a type byte (0 bytes, 1 text, 2 an integer of 8
/// bytes) and its bytes. Ciphertext: the byte 1, 24 random bytes, XChaCha20-Poly1305 of the value.
/// Blind index: the first 16 bytes of the value's HMAC-SHA-256.
/// </remarks>
public sealed class NucleusColumnKey
{
    private const byte Format = 1;
    private const int NonceSize = 24, TagSize = 16;

    private readonly byte[] _encrypt, _index;

    /// <summary>
    /// The keys of column <paramref name="name"/> under <paramref name="master"/>: 32 bytes that the
    /// application keeps (a key service's, a keychain's), never in the database.
    /// </summary>
    public NucleusColumnKey(ReadOnlySpan<byte> master, string name)
    {
        if (master.Length != 32) throw new ArgumentException("a master key is 32 bytes", nameof(master));
        _encrypt = HMACSHA256.HashData(master, Encoding.UTF8.GetBytes("nucleus column 1 encrypt\0" + name));
        _index = HMACSHA256.HashData(master, Encoding.UTF8.GetBytes("nucleus column 1 index\0" + name));
    }

    /// <summary><paramref name="value"/> encrypted, a new random nonce each time: the bytes to store. Null stays null.</summary>
    public byte[]? Encrypt(object? value) => value is null or DBNull ? null : Encrypt(value, RandomNumberGenerator.GetBytes(NonceSize));

    /// <summary>With a nonce of one's own, for the test vectors: one used twice gives both values away.</summary>
    internal byte[] Encrypt(object value, ReadOnlySpan<byte> nonce)
    {
        byte[] plain = Encode(value);
        byte[] made = new byte[1 + NonceSize + plain.Length + TagSize];
        made[0] = Format;
        nonce.CopyTo(made.AsSpan(1));
        var text = made.AsSpan(1 + NonceSize, plain.Length);
        var cipher = new Cipher(_encrypt, nonce);
        cipher.Xor(plain, text);
        cipher.Tag(made.AsSpan(0, 1), text, made.AsSpan(1 + NonceSize + plain.Length));
        return made;
    }

    /// <summary>
    /// The value: a <c>byte[]</c>, a <c>string</c> or a <c>long</c>; null stays null. A
    /// <see cref="CryptographicException"/> when this key did not make it, or it was changed.
    /// </summary>
    public object? Decrypt(byte[]? value)
    {
        if (value is null) return null;
        if (value.Length < 1 + NonceSize + TagSize || value[0] != Format) throw NotOpened();
        var text = value.AsSpan((1 + NonceSize)..^TagSize);
        var cipher = new Cipher(_encrypt, value.AsSpan(1, NonceSize));
        Span<byte> tag = stackalloc byte[TagSize];
        cipher.Tag(value.AsSpan(0, 1), text, tag);
        if (!CryptographicOperations.FixedTimeEquals(tag, value.AsSpan(value.Length - TagSize))) throw NotOpened();
        byte[] plain = new byte[text.Length];
        cipher.Xor(text, plain);
        if (plain.Length > 0 && plain[0] == 0) return plain[1..];
        if (plain.Length > 0 && plain[0] == 1) return new UTF8Encoding(false, true).GetString(plain, 1, plain.Length - 1);
        if (plain.Length == 9 && plain[0] == 2) return BinaryPrimitives.ReadInt64LittleEndian(plain.AsSpan(1));
        throw new CryptographicException("an encrypted value of no type known");
    }

    private static CryptographicException NotOpened() => new("an encrypted value this column's key does not open");

    /// <summary>
    /// <paramref name="value"/>'s blind index, 16 bytes: equal values have equal ones, so
    /// <c>WHERE email_index = $1</c> with it finds them. Null stays null.
    /// </summary>
    public byte[]? BlindIndex(object? value) => value is null or DBNull ? null : HMACSHA256.HashData(_index, Encode(value))[..16];

    private static byte[] Encode(object value)
    {
        switch (value)
        {
            case byte[] b: return [0, .. b];
            case string s: return [1, .. Encoding.UTF8.GetBytes(s)];
            case sbyte or byte or short or ushort or int or uint or long:
                byte[] n = new byte[9];
                n[0] = 2;
                BinaryPrimitives.WriteInt64LittleEndian(n.AsSpan(1), Convert.ToInt64(value, CultureInfo.InvariantCulture));
                return n;
            default: throw new ArgumentException($"an encrypted column holds bytes, a text or an integer, not a {value.GetType().Name}", nameof(value));
        }
    }

    /// <summary>
    /// XChaCha20-Poly1305 (RFC 8439 and draft-irtf-cfrg-xchacha), written here: .NET has ChaCha20
    /// with its short nonce only, and not on every system.
    /// </summary>
    private readonly struct Cipher
    {
        private static readonly BigInteger P = (BigInteger.One << 130) - 5, Low128 = (BigInteger.One << 128) - 1;
        private static readonly BigInteger Clamp = BigInteger.Parse("0ffffffc0ffffffc0ffffffc0fffffff", NumberStyles.HexNumber, CultureInfo.InvariantCulture);

        private readonly uint[] _state;

        internal Cipher(ReadOnlySpan<byte> key, ReadOnlySpan<byte> nonce)
        {
            // The nonce's first 16 bytes make a key of their own; its last 8 are that key's nonce.
            uint[] first = State(key);
            for (int i = 0; i < 4; i++) first[12 + i] = BinaryPrimitives.ReadUInt32LittleEndian(nonce[(4 * i)..]);
            Rounds(first);
            Span<byte> own = stackalloc byte[32];
            for (int i = 0; i < 4; i++)
            {
                BinaryPrimitives.WriteUInt32LittleEndian(own[(4 * i)..], first[i]);
                BinaryPrimitives.WriteUInt32LittleEndian(own[(16 + 4 * i)..], first[12 + i]);
            }
            _state = State(own);
            _state[14] = BinaryPrimitives.ReadUInt32LittleEndian(nonce[16..]);
            _state[15] = BinaryPrimitives.ReadUInt32LittleEndian(nonce[20..]);
        }

        private static uint[] State(ReadOnlySpan<byte> key)
        {
            uint[] s = new uint[16];
            (s[0], s[1], s[2], s[3]) = (0x61707865, 0x3320646e, 0x79622d32, 0x6b206574); // "expand 32-byte k"
            for (int i = 0; i < 8; i++) s[4 + i] = BinaryPrimitives.ReadUInt32LittleEndian(key[(4 * i)..]);
            return s;
        }

        private static void Rounds(Span<uint> s)
        {
            for (int i = 0; i < 10; i++)
            {
                for (int c = 0; c < 4; c++) Quarter(ref s[c], ref s[4 + c], ref s[8 + c], ref s[12 + c]);
                for (int d = 0; d < 4; d++) Quarter(ref s[d], ref s[4 + (d + 1) % 4], ref s[8 + (d + 2) % 4], ref s[12 + (d + 3) % 4]);
            }
        }

        private static void Quarter(ref uint a, ref uint b, ref uint c, ref uint d)
        {
            a += b;
            d = BitOperations.RotateLeft(d ^ a, 16);
            c += d;
            b = BitOperations.RotateLeft(b ^ c, 12);
            a += b;
            d = BitOperations.RotateLeft(d ^ a, 8);
            c += d;
            b = BitOperations.RotateLeft(b ^ c, 7);
        }

        /// <summary>The key stream's block <paramref name="counter"/>.</summary>
        private void Block(uint counter, Span<byte> block)
        {
            Span<uint> s = stackalloc uint[16];
            _state.CopyTo(s);
            s[12] = counter;
            Rounds(s);
            for (int i = 0; i < 16; i++)
                BinaryPrimitives.WriteUInt32LittleEndian(block[(4 * i)..], s[i] + (i == 12 ? counter : _state[i]));
        }

        /// <summary>Encrypts or decrypts.</summary>
        internal void Xor(ReadOnlySpan<byte> from, Span<byte> to)
        {
            Span<byte> block = stackalloc byte[64];
            for (int at = 0; at < from.Length; at += 64)
            {
                Block((uint)(1 + at / 64), block);
                int n = Math.Min(64, from.Length - at);
                for (int i = 0; i < n; i++) to[at + i] = (byte)(from[at + i] ^ block[i]);
            }
        }

        /// <summary>Poly1305, under block 0's key, of the text and of what is authenticated beside it.</summary>
        internal void Tag(ReadOnlySpan<byte> beside, ReadOnlySpan<byte> text, Span<byte> tag)
        {
            Span<byte> key = stackalloc byte[64];
            Block(0, key);
            var r = new BigInteger(key[..16], isUnsigned: true) & Clamp;
            Span<byte> lengths = stackalloc byte[16];
            BinaryPrimitives.WriteInt64LittleEndian(lengths, beside.Length);
            BinaryPrimitives.WriteInt64LittleEndian(lengths[8..], text.Length);
            var sum = Add(Add(Add(BigInteger.Zero, r, beside), r, text), r, lengths);
            sum = (sum + new BigInteger(key.Slice(16, 16), isUnsigned: true)) & Low128;
            tag.Clear();
            sum.TryWriteBytes(tag, out _, isUnsigned: true);
        }

        /// <summary>One part, padded with zeros to a multiple of 16 bytes, each block with a 1 above it.</summary>
        private static BigInteger Add(BigInteger sum, BigInteger r, ReadOnlySpan<byte> data)
        {
            Span<byte> block = stackalloc byte[17];
            for (int at = 0; at < data.Length; at += 16)
            {
                block.Clear();
                data.Slice(at, Math.Min(16, data.Length - at)).CopyTo(block);
                block[16] = 1;
                sum = (sum + new BigInteger(block, isUnsigned: true)) * r % P;
            }
            return sum;
        }
    }
}
