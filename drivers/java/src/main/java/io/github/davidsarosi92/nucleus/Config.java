// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package io.github.davidsarosi92.nucleus;

/**
 * Where and as whom to connect. The defaults reach a local server as it starts: {@code
 * 127.0.0.1:20035}, user and password {@code nucleus}.
 */
public final class Config {
    String host = "127.0.0.1";
    int port = NucleusClient.DEFAULT_PORT;
    String user = "nucleus";
    String password = "nucleus";
    String database = "nucleus";
    String clientName = "nucleus-java";
    int timeoutMillis = 10_000;
    boolean tls = false;
    java.nio.file.Path tlsCa = null;
    boolean tlsVerify = true;
    java.nio.file.Path tlsCert = null;
    java.nio.file.Path tlsKey = null;
    String token = null;
    /** More servers, "host:port,host:port" (a cluster, protocol version 12). */
    String hosts = null;
    /** Which server to settle on: primary, any, replica, prefer-replica. */
    String target = "primary";
    boolean loadBalance = false;
    int failoverTimeoutMillis = 30_000;

    public Config host(String host) { this.host = host; return this; }
    public Config port(int port) { this.port = port; return this; }
    public Config user(String user) { this.user = user; return this; }
    public Config password(String password) { this.password = password; return this; }
    public Config database(String database) { this.database = database; return this; }
    public Config clientName(String name) { this.clientName = name; return this; }
    public Config timeoutMillis(int ms) { this.timeoutMillis = ms; return this; }
    /** TLS, the server's certificate checked against Java's CA certificates. */
    public Config tls(boolean tls) { this.tls = tls; return this; }
    /** TLS, the certificate checked against the CA certificates in this PEM file. */
    public Config tlsCa(java.nio.file.Path pem) { this.tlsCa = pem; this.tls = true; return this; }
    /** {@code false}: encrypt without checking the certificate (anyone can pose as the server). */
    public Config tlsVerify(boolean verify) { this.tlsVerify = verify; return this; }
    /**
     * A client certificate chain and its PKCS #8 private key (PEM files): one naming the user logs it
     * in without a password, if the server accepts its CA.
     */
    /** An OpenID Connect identity token to log in with instead of the password: it names the user. */
    public Config token(String token) { this.token = token; return this; }
    /**
     * A cluster: more servers ({@code "host:port,host:port"}, {@code [v6]:port}), tried after
     * host and port in turn. With them, outside a transaction block, a statement a former
     * primary refused (25006) or whose connection failed before it was sent runs again on the
     * server found anew; one whose connection died while it ran throws (its outcome unknown)
     * and the next statement connects anew. What the session set does not come along.
     */
    public Config hosts(String hosts) { this.hosts = hosts; return this; }
    /** Which server to settle on: {@code primary} (the default), {@code any}, {@code replica}, {@code prefer-replica}. */
    public Config target(String target) { this.target = target; return this; }
    /** Shuffles the servers first: reads spread over the replicas. */
    public Config loadBalance(boolean on) { this.loadBalance = on; return this; }
    /** How long to look for a server again after a failover. */
    public Config failoverTimeoutMillis(int ms) { this.failoverTimeoutMillis = ms; return this; }
    public Config tlsCertificate(java.nio.file.Path cert, java.nio.file.Path key) {
        this.tlsCert = cert;
        this.tlsKey = key;
        return this;
    }
}
