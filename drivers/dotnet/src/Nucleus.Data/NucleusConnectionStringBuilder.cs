// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

using System.ComponentModel;
using System.Data.Common;
using System.Diagnostics.CodeAnalysis;
using System.Globalization;

namespace Nucleus.Data;

/// <summary>
/// A connection string's settings, by name. The defaults reach a local server as it starts:
/// <c>127.0.0.1:20035</c>, user, password and database <c>nucleus</c>. The constructor and
/// <see cref="NucleusConnection.ConnectionString"/> take <c>Host=db;Username=app;…</c> and
/// <c>nucleus://app:secret@db:20035/nucleus?tls=true</c>.
/// </summary>
public sealed class NucleusConnectionStringBuilder : DbConnectionStringBuilder
{
    /// <summary>The server's port when none is given.</summary>
    public const int DefaultPort = 20035;

    private static readonly Dictionary<string, string> Known = new(StringComparer.OrdinalIgnoreCase);
    private static readonly Dictionary<string, object?> Defaults = new(StringComparer.OrdinalIgnoreCase);

    static NucleusConnectionStringBuilder()
    {
        void Key(string name, object? value, params string[] aliases)
        {
            Defaults[name] = value;
            foreach (string s in (string[])[name, .. aliases])
            {
                Known[s] = name;
                Known[s.Replace(" ", "", StringComparison.Ordinal)] = name;
                Known[s.Replace(' ', '_')] = name;
            }
        }
        Key("Host", "127.0.0.1", "Server", "Data Source");
        Key("Port", DefaultPort);
        Key("Username", "nucleus", "User ID", "User", "UID");
        Key("Password", "nucleus", "PWD");
        Key("Database", "nucleus", "DB", "Initial Catalog");
        Key("Token", null);
        Key("Application Name", "nucleus-dotnet");
        Key("TLS", false);
        Key("TLS CA", null);
        Key("TLS Verify", true);
        Key("TLS Certificate", null, "TLS Cert");
        Key("TLS Key", null);
        Key("TLS Key Password", null);
        Key("Target", NucleusTarget.Primary);
        Key("Load Balance", false);
        Key("Failover Timeout", 30);
        Key("Connect Timeout", 10, "Connection Timeout", "Timeout");
        Key("Command Timeout", 30);
        Key("Cancellation Timeout", 10);
        Key("Fetch Size", 1000);
        Key("Pooling", true);
        Key("Minimum Pool Size", 0, "Min Pool Size");
        Key("Maximum Pool Size", 100, "Max Pool Size");
        Key("Connection Lifetime", 3600, "Load Balance Timeout", "Max Lifetime");
        Key("Connection Idle Lifetime", 600, "Max Idle");
        Key("Enlist", true);
        Key("Persist Security Info", false);
    }

    /// <summary>The defaults.</summary>
    public NucleusConnectionStringBuilder() { }

    /// <summary>The settings of <paramref name="connectionString"/>, <c>key=value;…</c> or <c>nucleus://…</c>.</summary>
    public NucleusConnectionStringBuilder(string? connectionString)
    {
        if (connectionString?.StartsWith("nucleus://", StringComparison.OrdinalIgnoreCase) == true) ReadUrl(connectionString);
        else ConnectionString = connectionString;
    }

    /// <summary><c>nucleus://user:password@host:port,host:port/database?setting=value&amp;…</c></summary>
    private void ReadUrl(string url)
    {
        string rest = url["nucleus://".Length..];
        string query = "";
        int q = rest.IndexOf('?');
        if (q >= 0) (rest, query) = (rest[..q], rest[(q + 1)..]);
        int slash = rest.IndexOf('/');
        if (slash >= 0)
        {
            if (slash + 1 < rest.Length) Database = Uri.UnescapeDataString(rest[(slash + 1)..]);
            rest = rest[..slash];
        }
        int at = rest.LastIndexOf('@');
        if (at >= 0)
        {
            string login = rest[..at];
            int colon = login.IndexOf(':');
            Username = Uri.UnescapeDataString(colon < 0 ? login : login[..colon]);
            if (colon >= 0) Password = Uri.UnescapeDataString(login[(colon + 1)..]);
            rest = rest[(at + 1)..];
        }
        if (rest.Length > 0) Host = rest;
        foreach (string pair in query.Split('&', StringSplitOptions.RemoveEmptyEntries))
        {
            int eq = pair.IndexOf('=');
            if (eq < 0) throw new ArgumentException($"\"{pair}\" in the URL is not a setting");
            string value = Uri.UnescapeDataString(pair[(eq + 1)..].Replace('+', ' '));
            string key = Uri.UnescapeDataString(pair[..eq]);
            // The other drivers' word for it.
            this[key] = Canonical(key) == "Load Balance" && value == "random" ? "true" : value;
        }
    }

    private static string Canonical(string key) =>
        Known.TryGetValue(key, out string? name) ? name : throw new ArgumentException($"\"{key}\" is no setting of a nucleus connection string");

    /// <summary>A setting by its name or another name of it; its default when it is not given.</summary>
    [AllowNull]
    public override object this[string keyword]
    {
        get
        {
            string name = Canonical(keyword);
            object? kind = Defaults[name];
            // (Kept as text by the base class.)
            return !base.TryGetValue(name, out object? v) ? kind! : Typed(kind, v);
        }
        set
        {
            string name = Canonical(keyword);
            if (value is null)
            {
                base.Remove(name);
                return;
            }
            try
            {
                // Checked now, not at the first use.
                value = Typed(Defaults[name], value);
                if (value is < 0) throw new ArgumentException($"{name} is not negative");
            }
            catch (Exception e) when (e is FormatException or OverflowException or InvalidCastException)
            {
                throw new ArgumentException($"{name}: \"{value}\" is not such a value", e);
            }
            base[name] = value;
        }
    }

    private static object Typed(object? kind, object value) => kind switch
    {
        bool => ToBool(value),
        int => Convert.ToInt32(value, CultureInfo.InvariantCulture),
        NucleusTarget => ToTarget(value),
        _ => value,
    };

    private static bool ToBool(object v) => v switch
    {
        bool b => b,
        string s when s.Trim().ToLowerInvariant() is "true" or "yes" or "on" or "1" => true,
        string s when s.Trim().ToLowerInvariant() is "false" or "no" or "off" or "0" => false,
        _ => throw new FormatException(),
    };

    private static NucleusTarget ToTarget(object v) => v switch
    {
        NucleusTarget t => t,
        string s => s.Trim().Replace("-", "", StringComparison.Ordinal).ToLowerInvariant() switch
        {
            "primary" => NucleusTarget.Primary,
            "any" => NucleusTarget.Any,
            "replica" => NucleusTarget.Replica,
            "preferreplica" => NucleusTarget.PreferReplica,
            _ => throw new FormatException(),
        },
        _ => throw new FormatException(),
    };

    /// <inheritdoc/>
    public override bool ContainsKey(string keyword) => Known.TryGetValue(keyword, out string? name) && base.ContainsKey(name);

    /// <inheritdoc/>
    public override bool Remove(string keyword) => Known.TryGetValue(keyword, out string? name) && base.Remove(name);

    /// <inheritdoc/>
    public override bool TryGetValue(string keyword, [NotNullWhen(true)] out object? value)
    {
        value = null;
        return Known.TryGetValue(keyword, out string? name) && base.TryGetValue(name, out value);
    }

    private string? Text(string key) => this[key] is { } v ? Convert.ToString(v, CultureInfo.InvariantCulture) : null;
    private int Int(string key) => (int)this[key];
    private bool Bool(string key) => (bool)this[key];

    /// <summary>
    /// The server: a name or an address, with a port or not (<c>[::1]:20035</c>); a path beginning
    /// with <c>/</c> is its Unix socket. Several, comma-separated, are a cluster.
    /// </summary>
    public string Host { get => Text("Host")!; set => this["Host"] = value; }

    /// <summary>The port of a host given without one.</summary>
    public int Port { get => Int("Port"); set => this["Port"] = value; }

    /// <summary>The user.</summary>
    public string Username { get => Text("Username")!; set => this["Username"] = value; }

    /// <summary>The password: proved by SCRAM-SHA-256, not sent (a directory's is, over TLS only).</summary>
    [PasswordPropertyText(true)]
    public string? Password { get => Text("Password"); set => this["Password"] = value; }

    /// <summary>The database, or a branch's name (<c>nucleus</c>: the main one).</summary>
    public string Database { get => Text("Database")!; set => this["Database"] = value; }

    /// <summary>An OpenID Connect identity token to log in with instead of the password: it names the user.</summary>
    [PasswordPropertyText(true)]
    public string? Token { get => Text("Token"); set => this["Token"] = value; }

    /// <summary>The client's name, as the server's logs have it.</summary>
    public string ApplicationName { get => Text("Application Name")!; set => this["Application Name"] = value; }

    /// <summary>
    /// TLS, the server's certificate and name checked against the system's CAs. On without being set
    /// when <see cref="TlsCa"/> or <see cref="TlsCertificate"/> is given.
    /// </summary>
    public bool Tls { get => ContainsKey("TLS") ? Bool("TLS") : TlsCa is not null || TlsCertificate is not null; set => this["TLS"] = value; }

    /// <summary>A PEM file of CA certificates to check the server's against instead of the system's.</summary>
    public string? TlsCa { get => Text("TLS CA"); set => this["TLS CA"] = value; }

    /// <summary>False: encrypted, but the server's certificate not checked — anyone can pose as the server.</summary>
    public bool TlsVerify { get => Bool("TLS Verify"); set => this["TLS Verify"] = value; }

    /// <summary>A client certificate, a PEM file (its chain after it): one naming the user logs it in without a password.</summary>
    public string? TlsCertificate { get => Text("TLS Certificate"); set => this["TLS Certificate"] = value; }

    /// <summary>The client certificate's private key, a PEM file (the certificate's own when not given).</summary>
    public string? TlsKey { get => Text("TLS Key"); set => this["TLS Key"] = value; }

    /// <summary>The password the private key's file is encrypted by.</summary>
    [PasswordPropertyText(true)]
    public string? TlsKeyPassword { get => Text("TLS Key Password"); set => this["TLS Key Password"] = value; }

    /// <summary>Which server of a cluster to settle on.</summary>
    public NucleusTarget Target { get => (NucleusTarget)this["Target"]; set => this["Target"] = value; }

    /// <summary>The hosts tried in a random order: reads spread over the replicas.</summary>
    public bool LoadBalance { get => Bool("Load Balance"); set => this["Load Balance"] = value; }

    /// <summary>Seconds to look for a cluster's server again after a failover.</summary>
    public int FailoverTimeout { get => Int("Failover Timeout"); set => this["Failover Timeout"] = value; }

    /// <summary>Seconds to connect to a server and log in, and to wait for the pool's connection (0: no limit).</summary>
    public int ConnectTimeout { get => Int("Connect Timeout"); set => this["Connect Timeout"] = value; }

    /// <summary>A command's <see cref="NucleusCommand.CommandTimeout"/> when it sets none, seconds (0: no limit).</summary>
    public int CommandTimeout { get => Int("Command Timeout"); set => this["Command Timeout"] = value; }

    /// <summary>
    /// Seconds a cancelled statement is given to end; the connection is closed when it has not (a
    /// server that does not answer).
    /// </summary>
    public int CancellationTimeout { get => Int("Cancellation Timeout"); set => this["Cancellation Timeout"] = value; }

    /// <summary>The rows a reader asks for at a time (0: the whole result at once).</summary>
    public int FetchSize { get => Int("Fetch Size"); set => this["Fetch Size"] = value; }

    /// <summary>Whether connections are kept in a pool.</summary>
    public bool Pooling { get => Bool("Pooling"); set => this["Pooling"] = value; }

    /// <summary>The connections the pool keeps open.</summary>
    public int MinPoolSize { get => Int("Minimum Pool Size"); set => this["Minimum Pool Size"] = value; }

    /// <summary>The most connections the pool opens.</summary>
    public int MaxPoolSize { get => Int("Maximum Pool Size"); set => this["Maximum Pool Size"] = value; }

    /// <summary>Seconds after which a connection given back to the pool is closed (0: no limit).</summary>
    public int ConnectionLifetime { get => Int("Connection Lifetime"); set => this["Connection Lifetime"] = value; }

    /// <summary>Seconds an idle connection past <see cref="MinPoolSize"/> is kept (0: no limit).</summary>
    public int ConnectionIdleLifetime { get => Int("Connection Idle Lifetime"); set => this["Connection Idle Lifetime"] = value; }

    /// <summary>
    /// The driver takes no part in a <c>TransactionScope</c>: opening a connection inside one is an
    /// error unless this is false.
    /// </summary>
    public bool Enlist { get => Bool("Enlist"); set => this["Enlist"] = value; }

    /// <summary>Whether <see cref="NucleusConnection.ConnectionString"/> still has the password once opened.</summary>
    public bool PersistSecurityInfo { get => Bool("Persist Security Info"); set => this["Persist Security Info"] = value; }

    /// <summary>Several servers, or another than the primary asked for: statements follow a failover.</summary>
    internal bool IsCluster => Host.Contains(',', StringComparison.Ordinal) || Target != NucleusTarget.Primary;

    /// <summary>The string without what logs in.</summary>
    internal string WithoutSecrets()
    {
        var copy = new NucleusConnectionStringBuilder(ConnectionString);
        copy.Remove("Password");
        copy.Remove("Token");
        copy.Remove("TLS Key Password");
        return copy.ConnectionString;
    }

    /// <summary>The servers named: <c>host</c>, <c>host:port</c>, <c>[v6]</c>, <c>[v6]:port</c>, a socket's path.</summary>
    internal List<(string Host, int Port)> Servers()
    {
        var servers = new List<(string, int)>();
        foreach (string given in Host.Split(',', StringSplitOptions.TrimEntries | StringSplitOptions.RemoveEmptyEntries))
        {
            string host = given, port = "";
            if (given[0] == '[')
            {
                int end = given.IndexOf(']');
                if (end < 0 || (end + 1 < given.Length && given[end + 1] != ':')) throw NotAServer(given);
                host = given[1..end];
                if (end + 1 < given.Length) port = given[(end + 2)..];
            }
            else if (given[0] != '/' && given.IndexOf(':') is >= 0 and var colon && colon == given.LastIndexOf(':'))
            {
                (host, port) = (given[..colon], given[(colon + 1)..]);
            }
            int number = Port;
            if (port.Length > 0 && !int.TryParse(port, NumberStyles.None, CultureInfo.InvariantCulture, out number)) throw NotAServer(given);
            if (host.Length == 0 || number is < 1 or > 65535) throw NotAServer(given);
            servers.Add((host, number));
        }
        return servers.Count > 0 ? servers : throw NotAServer(Host);
    }

    private static ArgumentException NotAServer(string s) => new($"Host: \"{s}\" is not host:port");
}

/// <summary>Which server of a cluster a connection settles on.</summary>
public enum NucleusTarget
{
    /// <summary>The primary, which takes writes.</summary>
    Primary,
    /// <summary>The first that answers.</summary>
    Any,
    /// <summary>A replica.</summary>
    Replica,
    /// <summary>A replica, or the primary when none answers.</summary>
    PreferReplica,
}
