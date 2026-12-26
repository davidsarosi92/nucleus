// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.Net.Security;
using System.Net.Sockets;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;

namespace Nucleus.Data;

/// <summary>TLS over a connected socket, by <see cref="SslStream"/>.</summary>
internal static class Tls
{
    /// <summary>The handshake, begun at once: the server sees it (nucleus DOCS.md section 10, Transport).</summary>
    internal static async ValueTask<SslStream> Handshake(Socket socket, string host, NucleusConnectionStringBuilder config, bool async, CancellationToken ct)
    {
        var options = new SslClientAuthenticationOptions { TargetHost = host };
        if (!config.TlsVerify)
        {
            options.RemoteCertificateValidationCallback = (_, _, _, _) => true;
        }
        else if (config.TlsCa is { Length: > 0 } ca)
        {
            var policy = new X509ChainPolicy
            {
                TrustMode = X509ChainTrustMode.CustomRootTrust,
                RevocationMode = X509RevocationMode.NoCheck,
            };
            policy.CustomTrustStore.ImportFromPemFile(ca);
            if (policy.CustomTrustStore.Count == 0) throw new NucleusException($"no certificate in {ca}", "22023");
            options.CertificateChainPolicy = policy;
        }
        if (config.TlsCertificate is { Length: > 0 } cert)
        {
            options.ClientCertificateContext = ClientCertificate(cert, config.TlsKey, config.TlsKeyPassword);
        }
        var tls = new SslStream(new NetworkStream(socket, ownsSocket: true));
        try
        {
            if (async) await tls.AuthenticateAsClientAsync(options, ct).ConfigureAwait(false);
            else tls.AuthenticateAsClient(options);
            return tls;
        }
        catch
        {
            await tls.DisposeAsync().ConfigureAwait(false);
            throw;
        }
    }

    private static SslStreamCertificateContext ClientCertificate(string certFile, string? keyFile, string? keyPassword)
    {
        var leaf = string.IsNullOrEmpty(keyPassword)
            ? X509Certificate2.CreateFromPemFile(certFile, string.IsNullOrEmpty(keyFile) ? null : keyFile)
            : X509Certificate2.CreateFromEncryptedPemFile(certFile, keyPassword, string.IsNullOrEmpty(keyFile) ? null : keyFile);
        if (OperatingSystem.IsWindows())
        {
            // Windows's TLS takes no key held in memory alone.
            using var inMemory = leaf;
            byte[] pfx = inMemory.Export(X509ContentType.Pkcs12);
#if NET9_0_OR_GREATER
            leaf = X509CertificateLoader.LoadPkcs12(pfx, null);
#else
            leaf = new X509Certificate2(pfx);
#endif
        }
        var chain = new X509Certificate2Collection();
        chain.ImportFromPemFile(certFile);
        return SslStreamCertificateContext.Create(leaf, chain, offline: true);
    }

    /// <summary>
    /// RFC 5929's tls-server-end-point: the server's certificate hashed by its signature's hash
    /// (SHA-256 for MD5 and SHA-1); null where that names none.
    /// </summary>
    internal static byte[]? ServerEndPoint(X509Certificate? certificate)
    {
        if (certificate is null) return null;
        byte[] der = certificate.GetRawCertData();
        string? oid = (certificate as X509Certificate2)?.SignatureAlgorithm.Value;
        if (oid is null)
        {
#if NET9_0_OR_GREATER
            using var full = X509CertificateLoader.LoadCertificate(der);
#else
            using var full = new X509Certificate2(der);
#endif
            oid = full.SignatureAlgorithm.Value;
        }
        return oid switch
        {
            "1.2.840.113549.1.1.4" or "1.2.840.113549.1.1.5" or "1.2.840.113549.1.1.11" // RSA with MD5, SHA-1, SHA-256
                or "1.2.840.10045.4.1" or "1.2.840.10045.4.3.2" => SHA256.HashData(der), // ECDSA with SHA-1, SHA-256
            "1.2.840.113549.1.1.12" or "1.2.840.10045.4.3.3" => SHA384.HashData(der),
            "1.2.840.113549.1.1.13" or "1.2.840.10045.4.3.4" => SHA512.HashData(der),
            _ => null,
        };
    }
}
