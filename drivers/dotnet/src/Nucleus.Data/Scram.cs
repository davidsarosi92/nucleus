// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Globalization;
using System.Security.Cryptography;
using System.Text;

namespace Nucleus.Data;

/// <summary>
/// The client's side of a SCRAM-SHA-256 exchange (RFC 5802, 7677): the password is proved, never
/// sent. Over TLS bound to the session (SCRAM-SHA-256-PLUS) when the server offers it — else saying
/// it could have been, so that an offer stripped on the way is caught.
/// </summary>
internal sealed class Scram
{
    /// <summary>More iterations than a second's work: a server holding the client in the key derivation.</summary>
    private const int MaxIterations = 1_000_000;

    private readonly byte[] _password;
    private readonly string _gs2;
    private readonly string _nonce;
    private readonly byte[] _binding;
    private byte[]? _serverSignature;

    /// <param name="password">The password.</param>
    /// <param name="binding">The TLS session's tls-server-end-point value, or null.</param>
    /// <param name="offered">Whether the server offers SCRAM-SHA-256-PLUS.</param>
    internal Scram(string password, byte[]? binding, bool offered)
    {
        _password = Encoding.UTF8.GetBytes(password);
        _nonce = Convert.ToBase64String(RandomNumberGenerator.GetBytes(18));
        _gs2 = binding is null ? "n,," : offered ? "p=tls-server-end-point,," : "y,,";
        _binding = binding is not null && offered ? binding : [];
    }

    /// <summary>The server has proved that it knows the password's verifier.</summary>
    internal bool Verified { get; private set; }

    internal string First() => $"{_gs2}n=,r={_nonce}";

    /// <summary>The answer to a server's message; null after its last one.</summary>
    internal string? Respond(string message)
    {
        if (message.StartsWith("v=", StringComparison.Ordinal))
        {
            var said = FromBase64(message[2..]);
            if (_serverSignature is null || !CryptographicOperations.FixedTimeEquals(said, _serverSignature))
                throw new NucleusException("the server could not prove that it knows the password", "28000");
            Verified = true;
            return null;
        }

        string nonce = "", salt = "", count = "";
        foreach (string part in message.Split(','))
        {
            if (part.StartsWith("r=", StringComparison.Ordinal)) nonce = part[2..];
            else if (part.StartsWith("s=", StringComparison.Ordinal)) salt = part[2..];
            else if (part.StartsWith("i=", StringComparison.Ordinal)) count = part[2..];
        }
        if (_serverSignature is not null || !nonce.StartsWith(_nonce, StringComparison.Ordinal) || nonce.Length == _nonce.Length
            || !int.TryParse(count, NumberStyles.None, CultureInfo.InvariantCulture, out int iterations)
            || iterations is < 1 or > MaxIterations)
            throw Malformed();

        byte[] salted = Rfc2898DeriveBytes.Pbkdf2(_password, FromBase64(salt), iterations, HashAlgorithmName.SHA256, 32);
        byte[] clientKey = HMACSHA256.HashData(salted, "Client Key"u8);
        byte[] serverKey = HMACSHA256.HashData(salted, "Server Key"u8);
        byte[] channel = [.. Encoding.UTF8.GetBytes(_gs2), .. _binding];
        string final = $"c={Convert.ToBase64String(channel)},r={nonce}";
        byte[] auth = Encoding.UTF8.GetBytes($"n=,r={_nonce},{message},{final}");
        byte[] proof = HMACSHA256.HashData(SHA256.HashData(clientKey), auth);
        for (int i = 0; i < proof.Length; i++) proof[i] ^= clientKey[i];
        _serverSignature = HMACSHA256.HashData(serverKey, auth);
        return $"{final},p={Convert.ToBase64String(proof)}";
    }

    private static byte[] FromBase64(string s)
    {
        try
        {
            return Convert.FromBase64String(s);
        }
        catch (FormatException)
        {
            throw Malformed();
        }
    }

    private static NucleusException Malformed() => new("a SCRAM message that is malformed", "08P01");
}
