// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.io.InputStream;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.sql.Connection;
import java.sql.Driver;
import java.sql.DriverManager;
import java.sql.DriverPropertyInfo;
import java.sql.SQLException;
import java.sql.SQLFeatureNotSupportedException;
import java.time.ZoneId;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.logging.Logger;
import org.nucleusdb.Config;
import org.nucleusdb.NucleusClient;
import org.nucleusdb.NucleusException;

/**
 * nucleus's JDBC driver: {@code jdbc:nucleus://host[:port][,host:port…][/database][?name=value&…]}
 * over the nucleus protocol (ncp). It registers itself (a service: {@code DriverManager},
 * Spring Boot and connection pools find it by its URL).
 *
 * <p>Properties (in the URL or given apart): {@code user}, {@code password}, {@code token} (an
 * OpenID Connect identity token instead of the password), {@code tls} ({@code true}),
 * {@code tlsCa} (a PEM file of CA certificates), {@code tlsVerify} ({@code false}: unchecked),
 * {@code tlsCert} and {@code tlsKey} (a client certificate), {@code target} ({@code primary},
 * {@code any}, {@code replica}, {@code prefer-replica}), {@code loadBalance}, {@code timeout}
 * (milliseconds to connect), {@code applicationName}, {@code timeZone} (the session's: the
 * JVM's by default; {@code server} keeps the server's).
 */
public final class NucleusDriver implements Driver {
    /** The URLs it takes start so. */
    public static final String PREFIX = "jdbc:nucleus:";
    static final String VERSION = version();
    static final int MAJOR = part(0);
    static final int MINOR = part(1);

    static {
        try {
            DriverManager.registerDriver(new NucleusDriver());
        } catch (SQLException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    private static String version() {
        try (InputStream in = NucleusDriver.class.getResourceAsStream(
                "/META-INF/maven/org.nucleusdb/nucleus-client/pom.properties")) {
            if (in != null) {
                Properties p = new Properties();
                p.load(in);
                return p.getProperty("version", "0.0.0");
            }
        } catch (java.io.IOException ignored) {
            // a build without Maven's properties
        }
        return "0.0.0";
    }

    private static int part(int i) {
        String[] p = VERSION.split("[.-]");
        try {
            return i < p.length ? Integer.parseInt(p[i]) : 0;
        } catch (NumberFormatException e) {
            return 0;
        }
    }

    @Override
    public boolean acceptsURL(String url) {
        return url != null && url.startsWith(PREFIX);
    }

    @Override
    public Connection connect(String url, Properties info) throws SQLException {
        if (!acceptsURL(url)) return null;
        Properties p = parse(url, info);
        Config c = new Config();
        List<String> hosts = splitHosts(p.getProperty("host", "127.0.0.1"));
        String first = hosts.get(0);
        c.host(hostOf(first));
        c.port(portOf(first));
        if (hosts.size() > 1) c.hosts(String.join(",", hosts.subList(1, hosts.size())));
        String user = p.getProperty("user", "nucleus");
        String database = p.getProperty("database", "nucleus");
        c.user(user).database(database);
        if (p.getProperty("password") != null) c.password(p.getProperty("password"));
        if (p.getProperty("token") != null) c.token(p.getProperty("token"));
        if (bool(p, "tls") || bool(p, "ssl")) c.tls(true);
        String ca = p.getProperty("tlsCa", p.getProperty("sslrootcert"));
        if (ca != null) c.tlsCa(Path.of(ca));
        if (p.getProperty("tlsVerify") != null) c.tlsVerify(bool(p, "tlsVerify"));
        if (p.getProperty("tlsCert") != null && p.getProperty("tlsKey") != null) {
            c.tlsCertificate(Path.of(p.getProperty("tlsCert")), Path.of(p.getProperty("tlsKey")));
        }
        if (p.getProperty("target") != null) c.target(p.getProperty("target"));
        if (bool(p, "loadBalance")) c.loadBalance(true);
        try {
            if (p.getProperty("timeout") != null) c.timeoutMillis(Integer.parseInt(p.getProperty("timeout")));
        } catch (NumberFormatException e) {
            throw new SQLException("timeout is in milliseconds: " + p.getProperty("timeout"), "08001");
        }
        c.clientName(p.getProperty("applicationName", "nucleus-jdbc"));
        NucleusClient client;
        try {
            client = NucleusClient.connect(c);
        } catch (NucleusException e) {
            throw NucleusConnection.sqlError(e);
        }
        String zone = p.getProperty("timeZone", ZoneId.systemDefault().getId());
        return new NucleusConnection(client, url, user, database, zone);
    }

    private static boolean bool(Properties p, String name) {
        String v = p.getProperty(name);
        return v != null && (v.equalsIgnoreCase("true") || v.equals("1") || v.equalsIgnoreCase("on")
                || v.equalsIgnoreCase("require") || v.equalsIgnoreCase("verify-full"));
    }

    /** The URL's parts as properties (the given ones win over the URL's query). */
    static Properties parse(String url, Properties info) {
        Properties p = new Properties();
        String rest = url.substring(PREFIX.length());
        if (rest.startsWith("//")) rest = rest.substring(2);
        int q = rest.indexOf('?');
        String query = q >= 0 ? rest.substring(q + 1) : "";
        String path = q >= 0 ? rest.substring(0, q) : rest;
        int slash = path.indexOf('/');
        String hosts = slash >= 0 ? path.substring(0, slash) : path;
        String database = slash >= 0 ? path.substring(slash + 1) : "";
        if (!hosts.isEmpty()) p.setProperty("host", hosts);
        if (!database.isEmpty()) p.setProperty("database", decode(database));
        for (String kv : query.split("&")) {
            if (kv.isEmpty()) continue;
            int eq = kv.indexOf('=');
            String k = decode(eq >= 0 ? kv.substring(0, eq) : kv);
            String v = eq >= 0 ? decode(kv.substring(eq + 1)) : "true";
            p.setProperty(k, v);
        }
        if (info != null) {
            for (String k : info.stringPropertyNames()) p.setProperty(k, info.getProperty(k));
        }
        return p;
    }

    private static String decode(String s) {
        return URLDecoder.decode(s, StandardCharsets.UTF_8);
    }

    private static List<String> splitHosts(String hosts) {
        List<String> out = new ArrayList<>();
        for (String h : hosts.split(",")) if (!h.isBlank()) out.add(h.trim());
        if (out.isEmpty()) out.add("127.0.0.1");
        return out;
    }

    private static String hostOf(String hostPort) {
        if (hostPort.startsWith("[")) return hostPort.substring(1, hostPort.indexOf(']'));
        int c = hostPort.lastIndexOf(':');
        return c >= 0 ? hostPort.substring(0, c) : hostPort;
    }

    private static int portOf(String hostPort) throws SQLException {
        int end = hostPort.startsWith("[") ? hostPort.indexOf(']') : -1;
        int c = hostPort.lastIndexOf(':');
        if (c <= end) return NucleusClient.DEFAULT_PORT;
        try {
            return Integer.parseInt(hostPort.substring(c + 1));
        } catch (NumberFormatException e) {
            throw new SQLException("not a port: " + hostPort, "08001");
        }
    }

    @Override
    public DriverPropertyInfo[] getPropertyInfo(String url, Properties info) {
        Properties p = acceptsURL(url) ? parse(url, info) : new Properties();
        String[][] known = {
            {"user", "the role to log in as"},
            {"password", "its password"},
            {"token", "an OpenID Connect identity token, instead of the password"},
            {"tls", "true: TLS, checked against Java's CA certificates"},
            {"tlsCa", "a PEM file of the CA certificates to check the server's against"},
            {"tlsVerify", "false: TLS without checking the certificate"},
            {"tlsCert", "a client certificate chain (PEM)"},
            {"tlsKey", "its PKCS #8 private key (PEM)"},
            {"target", "primary, any, replica or prefer-replica"},
            {"loadBalance", "true: the servers in a random order"},
            {"timeout", "milliseconds to connect"},
            {"applicationName", "the client's name, as the server shows it"},
            {"timeZone", "the session's zone (the JVM's by default; server: the server's)"},
        };
        DriverPropertyInfo[] out = new DriverPropertyInfo[known.length];
        for (int i = 0; i < known.length; i++) {
            out[i] = new DriverPropertyInfo(known[i][0], p.getProperty(known[i][0]));
            out[i].description = known[i][1];
            out[i].required = false;
        }
        return out;
    }

    @Override public int getMajorVersion() { return MAJOR; }
    @Override public int getMinorVersion() { return MINOR; }
    @Override public boolean jdbcCompliant() { return false; }

    @Override
    public Logger getParentLogger() throws SQLFeatureNotSupportedException {
        throw new SQLFeatureNotSupportedException("the driver does not log");
    }

    @Override
    public String toString() {
        return "nucleus JDBC " + VERSION;
    }
}
