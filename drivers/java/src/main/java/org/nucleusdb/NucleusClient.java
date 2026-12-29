// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.Closeable;
import java.io.DataInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.DoubleBuffer;
import java.nio.FloatBuffer;
import java.nio.IntBuffer;
import java.nio.LongBuffer;
import java.nio.ShortBuffer;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.LocalTime;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.time.temporal.ChronoUnit;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.NoSuchElementException;
import java.util.UUID;
import java.util.function.Function;
import java.util.stream.Collectors;

/**
 * The Java driver for nucleus: the nucleus protocol (ncp, DOCS.md section 10). No dependencies.
 *
 * <pre>{@code
 * try (NucleusClient db = NucleusClient.connect(new Config())) {
 *     db.query("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)");
 *     db.query("INSERT INTO t VALUES ($1, $2)", 1, "one");
 *     for (List<Object> row : db.query("SELECT id, name FROM t").rows()) System.out.println(row);
 *     try (NucleusClient.Cursor rows = db.cursor("SELECT id FROM t")) { // a large result,
 *         for (List<Object> row : rows) System.out.println(row);         // as it arrives
 *     }
 *     try (NucleusClient.Batches batches = db.batches("SELECT id FROM t")) { // a column at a time
 *         for (NucleusClient.Batch b : batches) System.out.println(b.column(0).ints().get(0));
 *     }
 *     db.load("t", Map.of("id", new int[] {2, 3}, "name", List.of("two", "three")));  // bulk load
 *     db.copy("COPY t FROM STDIN WITH (FORMAT csv)", Files.newInputStream(Path.of("t.csv")));
 * }
 * }</pre>
 *
 * <p>Values: boolean → Boolean, smallint → Short, integer → Integer, bigint → Long, real →
 * Float, double → Double, numeric → BigDecimal, text, char(n) and enums → String, bytea →
 * byte[], date → LocalDate, time → LocalTime (24:00:00, which it cannot hold, as
 * LocalTime.MAX), timestamp → LocalDateTime, timestamptz → OffsetDateTime (UTC), interval →
 * {@link Interval}, inet → {@link Inet}, cidr → {@link Cidr}, uuid → UUID, vector → float[],
 * sparsevec → {@link SparseVector}, json → {@link Json} (its text), arrays → List, NULL → null; another registered type → {@link Ext} (its name and binary form).
 * Parameters take the same types (and Byte, InetAddress, Instant, Duration, object arrays and
 * Collections). One thread at a time per connection.
 */
public final class NucleusClient implements AutoCloseable {
    /**
     * 2: registered types (uuid, modules' types) arrive in their binary form; 3: smallint,
     * integer, real, bytea, time, inet and cidr in theirs; 4: the password is proved by
     * SCRAM-SHA-256, never sent; 5: errors carry a hint; 6: results stream, fetched in batches;
     * 7: columnar results; 8: a subject's key presented ({@link #presentSubjectKey}); 9:
     * requests on a collection's documents ({@link #collection}); 10: waiting on a stream
     * ({@link #waitStream}, {@link #streamOf}); 17: a running statement cancelled
     * ({@link #cancelToken}; 11 and 13 to 16 are the servers' own).
     */
    public static final int PROTOCOL_VERSION = 17;
    /** Rows a cursor asks the server for at a time. */
    public static final int DEFAULT_FETCH = 1000;
    /** Rows a columnar batch holds when none is given. */
    public static final int DEFAULT_BATCH = 65536;
    private static final int EXT = 11;
    private static final int ENUM = 20;
    public static final int DEFAULT_PORT = 20035;
    /**
     * Bytes of statements a pipeline sends before it reads their replies: less than the
     * sockets' buffers hold (DOCS.md section 10, Pipelining).
     */
    public static final int PIPELINE_WINDOW = 32 << 10;

    private static final LocalDate EPOCH_DATE = LocalDate.of(2000, 1, 1);
    private static final LocalDateTime EPOCH = LocalDateTime.of(2000, 1, 1, 0, 0);
    private static final String[] TYPE_NAMES = {
        "unknown", "boolean", "bigint", "double precision", "text", "numeric",
        "date", "timestamp", "timestamptz", "interval", "array", "", "smallint",
        "integer", "real", "bytea", "time", "character", "inet", "cidr",
    };

    /** The transaction status after the last query. */
    public enum Status { IDLE, IN_TRANSACTION, FAILED }

    /** What carries the bytes, closed with the client. */
    private Closeable transport;
    /** The TLS session's socket, or null. */
    private javax.net.ssl.SSLSocket tls;
    private DataInputStream in;
    private OutputStream out;
    /** The server's role (ROLE_*; -1 before protocol version 12). */
    private int role = -1;
    /** The newest commit token a Ready brought. */
    private long lastCommit;
    /** The connection failed: the next statement connects anew. */
    private boolean broken;
    /** It failed inside a transaction block: the next statement is refused (08007). */
    private boolean lostTransaction;
    /** The configuration, with several servers (a cluster). */
    private Config again;
    /** The server settled on. */
    private String serverHost = "";
    private int serverPort;
    private Status status = Status.IDLE;
    private String serverVersion = "";
    private long sessionId;
    /** The session's secret, for a cancellation (version 17), or null. */
    private byte[] secret;
    /** Q, O, w and k messages sent, as the server counts them. */
    private long requests;
    /** What it connected with: a second connection to its server; null over a caller's transport. */
    private Config made;
    /** The address reached (not its name); null for a Unix socket. */
    private java.net.InetAddress reached;
    /** What makes another transport of the caller's; null: a server's connection, or none. */
    private Dialer dialer;
    /** The protocol version agreed with the server. */
    private int version = PROTOCOL_VERSION;
    /** A cursor the server is still sending. */
    private Cursor active;

    private NucleusClient(Closeable transport, InputStream in, OutputStream out, javax.net.ssl.SSLSocket tls) {
        this.transport = transport;
        this.tls = tls;
        this.in = new DataInputStream(new BufferedInputStream(in));
        this.out = new BufferedOutputStream(out);
    }

    /**
     * A channel connected to the Unix socket at {@code path} — by Java 16's
     * {@code UnixDomainSocketAddress}, looked up when it is used: Android's
     * library has none, and the driver builds there too (where a path as the
     * host fails as an I/O error).
     */
    private static java.nio.channels.SocketChannel unixSocket(String path) throws IOException {
        Object unix;
        java.net.SocketAddress address;
        java.lang.reflect.Method open;
        try {
            @SuppressWarnings({"unchecked", "rawtypes"})
            Object family = Enum.valueOf((Class) java.net.StandardProtocolFamily.class, "UNIX");
            unix = family;
            open = java.nio.channels.SocketChannel.class.getMethod("open", java.net.ProtocolFamily.class);
            address = (java.net.SocketAddress) Class.forName("java.net.UnixDomainSocketAddress")
                    .getMethod("of", String.class)
                    .invoke(null, path);
        } catch (ReflectiveOperationException | IllegalArgumentException e) {
            throw new IOException("Unix sockets need Java 16 or later", e);
        }
        java.nio.channels.SocketChannel ch;
        try {
            ch = (java.nio.channels.SocketChannel) open.invoke(null, unix);
        } catch (java.lang.reflect.InvocationTargetException e) {
            if (e.getCause() instanceof IOException io) {
                throw io;
            }
            throw new IOException(e.getCause());
        } catch (IllegalAccessException e) {
            throw new IOException(e);
        }
        try {
            ch.connect(address);
        } catch (IOException e) {
            ch.close();
            throw e;
        }
        return ch;
    }

    /**
     * Connects and logs in — to the server's Unix socket on this machine when
     * the host is a path ({@code nucleus server --socket}; no TLS there).
     */
    public static NucleusClient connect(Config config) {
        if ((config.hosts != null && !config.hosts.isEmpty()) || !"primary".equals(config.target)) {
            return connectCluster(config);
        }
        NucleusClient c = connectOne(config);
        c.serverHost = config.host;
        c.serverPort = config.port;
        return c;
    }

    /** A primary taking writes (the role in the Welcome, protocol version 12). */
    public static final int ROLE_PRIMARY = 0;
    /** A replica. */
    public static final int ROLE_REPLICA = 1;
    /** A primary taking no writes (no lease, stepped down; a witness). */
    public static final int ROLE_READ_ONLY = 2;

    /** "host", "host:port", "[v6]", "[v6]:port". */
    static Object[] parseServer(String s) {
        s = s.trim();
        int port = DEFAULT_PORT;
        if (s.startsWith("[")) {
            int end = s.indexOf(']');
            if (end < 0) throw new NucleusException("hosts: " + s + " is not host:port", "22023");
            if (end + 1 < s.length()) port = Integer.parseInt(s.substring(end + 2));
            return new Object[] {s.substring(1, end), port};
        }
        int colon = s.lastIndexOf(':');
        if (colon < 0) return new Object[] {s, port};
        return new Object[] {s.substring(0, colon), Integer.parseInt(s.substring(colon + 1))};
    }

    /** The first of the servers that is what the target asks for. */
    private static NucleusClient connectCluster(Config config) {
        int target = switch (config.target == null ? "primary" : config.target) {
            case "primary" -> 0;
            case "any" -> 1;
            case "replica" -> 2;
            case "prefer-replica" -> 3;
            default -> throw new NucleusException("target " + config.target
                    + ": primary, any, replica or prefer-replica", "22023");
        };
        List<Object[]> servers = new ArrayList<>();
        servers.add(new Object[] {config.host, config.port});
        if (config.hosts != null) {
            for (String s : config.hosts.split(",")) {
                if (!s.isBlank()) servers.add(parseServer(s));
            }
        }
        if (config.loadBalance) java.util.Collections.shuffle(servers);
        NucleusClient fallback = null;
        NucleusException last = new NucleusException("no server to connect to", "08006");
        for (Object[] s : servers) {
            Config one = copy(config);
            one.host = (String) s[0];
            one.port = (Integer) s[1];
            NucleusClient c;
            try {
                c = connectOne(one);
            } catch (NucleusException e) {
                last = e;
                continue;
            }
            c.serverHost = one.host;
            c.serverPort = one.port;
            // Without a role (an older server): taken for a primary.
            int role = c.role < 0 ? ROLE_PRIMARY : c.role;
            if (target == 1 || (target == 0 && role == ROLE_PRIMARY) || (target >= 2 && role == ROLE_REPLICA)) {
                if (fallback != null) fallback.close();
                c.again = config;
                return c;
            }
            if (target == 3 && role == ROLE_PRIMARY && fallback == null) {
                fallback = c;
                continue;
            }
            last = new NucleusException(one.host + ":" + one.port + " is " + (role == ROLE_REPLICA ? "a replica"
                    : role == ROLE_PRIMARY ? "a primary" : "a primary taking no writes"), "08006");
            c.close();
        }
        if (fallback != null) {
            fallback.again = config;
            return fallback;
        }
        throw last;
    }

    private static Config copy(Config c) {
        Config k = new Config();
        k.host = c.host;
        k.port = c.port;
        k.user = c.user;
        k.password = c.password;
        k.database = c.database;
        k.clientName = c.clientName;
        k.timeoutMillis = c.timeoutMillis;
        k.tls = c.tls;
        k.tlsCa = c.tlsCa;
        k.tlsVerify = c.tlsVerify;
        k.tlsCert = c.tlsCert;
        k.tlsKey = c.tlsKey;
        k.token = c.token;
        k.hosts = c.hosts;
        k.target = c.target;
        k.loadBalance = c.loadBalance;
        k.failoverTimeoutMillis = c.failoverTimeoutMillis;
        return k;
    }

    /**
     * Connects anew to the server the target asks for, looking for up to the configuration's
     * failover timeout (a replica being elected). What the session set does not come along;
     * the commit token does.
     */
    public void reconnect() {
        if (again == null) throw new NucleusException("reconnect: the connection was made with one host", "");
        long until = System.nanoTime() + again.failoverTimeoutMillis * 1_000_000L;
        long wait = 50;
        NucleusClient n;
        for (;;) {
            try {
                n = connectCluster(again);
                break;
            } catch (NucleusException e) {
                if (System.nanoTime() + wait * 1_000_000L >= until) throw e;
                try {
                    Thread.sleep(wait);
                } catch (InterruptedException i) {
                    Thread.currentThread().interrupt();
                    throw e;
                }
                wait = Math.min(wait * 2, 1000);
            }
        }
        if (active != null) active.interrupt();
        closeTransport();
        transport = n.transport;
        tls = n.tls;
        in = n.in;
        out = n.out;
        status = n.status;
        serverVersion = n.serverVersion;
        sessionId = n.sessionId;
        secret = n.secret;
        requests = n.requests;
        made = n.made;
        reached = n.reached;
        version = n.version;
        role = n.role;
        serverHost = n.serverHost;
        serverPort = n.serverPort;
        lastCommit = Math.max(lastCommit, n.lastCommit);
        active = null;
        broken = false;
        lostTransaction = false;
    }

    /**
     * What cancels the <em>next</em> statement sent on this connection, from another thread
     * while it runs ({@code 57014}). Taken before the statement, it names that one alone:
     * used late it stops nothing, used early the statement ends as it starts. The connection
     * goes on after (a transaction block has failed, as after any error). Null where there
     * is no way to: a server older than protocol version 17, a connection over a transport
     * of the caller's not made by a {@link Dialer}.
     */
    public CancelToken cancelToken() {
        if ((made == null && dialer == null) || secret == null) return null;
        return new CancelToken(made, reached, dialer, new Writer().u16(PROTOCOL_VERSION).i32((int) sessionId)
                .raw(ByteBuffer.wrap(secret)).i64(requests + 1).bytes());
    }

    /** Cancels one statement ({@link NucleusClient#cancelToken}), from any thread. */
    public static final class CancelToken {
        private final Config config;
        private final java.net.InetAddress at;
        private final Dialer dialer;
        private final byte[] body;

        private CancelToken(Config config, java.net.InetAddress at, Dialer dialer, byte[] body) {
            this.config = config;
            this.at = at;
            this.dialer = dialer;
            this.body = body;
        }

        /**
         * Asks the server to stop the statement, over a connection of its own. True: it was
         * still to be answered, and ends with {@code 57014} unless it finishes first; false:
         * it had ended, and nothing is stopped — never the statement after it.
         */
        public boolean cancel() {
            try {
                if (dialer != null) {
                    Transport t = dialer.dial();
                    try (Closeable c = t.closer) {
                        return ask(new NucleusClient(c, t.in, t.out, null));
                    }
                }
                if (at == null) {
                    try (java.nio.channels.SocketChannel ch = unixSocket(config.host)) {
                        return ask(new NucleusClient(ch, java.nio.channels.Channels.newInputStream(ch),
                                java.nio.channels.Channels.newOutputStream(ch), null));
                    }
                }
                Socket s = new Socket();
                try {
                    int wait = config.timeoutMillis > 0 ? config.timeoutMillis : 10_000;
                    s.connect(new InetSocketAddress(at, config.port), wait);
                    s.setTcpNoDelay(true);
                    s.setSoTimeout(wait);
                    if (config.tls) s = Tls.wrap(s, config);
                    return ask(new NucleusClient(s, s.getInputStream(), s.getOutputStream(), null));
                } finally {
                    s.close();
                }
            } catch (IOException e) {
                throw new NucleusException("the statement could not be cancelled: " + e.getMessage(), e);
            }
        }

        private boolean ask(NucleusClient c) throws IOException {
            c.send('q', body);
            Message m = c.read();
            Reader r = new Reader(m.body);
            if (m.kind == 'E') throw r.serverError();
            r.str();
            return r.i64() != 0;
        }
    }

    /** The server's role: ROLE_PRIMARY, ROLE_REPLICA, ROLE_READ_ONLY (-1 from an older server). */
    public int role() { return role; }

    /** The server settled on. */
    public String serverHost() { return serverHost; }

    /** Its port. */
    public int serverPort() { return serverPort; }

    /** The newest commit token seen (kept across reconnects). */
    public long lastCommit() { return lastCommit; }

    /** Waits until this server's snapshot has commit {@code token}, at most {@code timeoutMillis}: whether it does. */
    public boolean waitCommit(long token, int timeoutMillis) {
        Object v = query("SELECT nc_wait_commit($1, $2)", token, (long) timeoutMillis).rows().get(0).get(0);
        return Boolean.TRUE.equals(v);
    }

    private static NucleusClient connectOne(Config config) {
        if (config.host.startsWith("/")) {
            if (config.tls) {
                throw new NucleusException("TLS is not offered on a Unix socket", "");
            }
            try {
                java.nio.channels.SocketChannel ch = unixSocket(config.host);
                NucleusClient c = new NucleusClient(ch, java.nio.channels.Channels.newInputStream(ch),
                        java.nio.channels.Channels.newOutputStream(ch), null);
                c.made = copy(config);
                return c.login(config);
            } catch (IOException e) {
                throw NucleusException.unreachable(config.host, e);
            }
        }
        try {
            Socket s = new Socket();
            s.connect(new InetSocketAddress(config.host, config.port), config.timeoutMillis);
            s.setTcpNoDelay(true);
            java.net.InetAddress reached = s.getInetAddress();
            if (config.tls) {
                // The handshake starts at once; the server sees it (DOCS §10).
                s = Tls.wrap(s, config);
            }
            NucleusClient c = new NucleusClient(s, s.getInputStream(), s.getOutputStream(),
                    s instanceof javax.net.ssl.SSLSocket ssl ? ssl : null);
            c.made = copy(config);
            c.reached = reached;
            return c.login(config);
        } catch (IOException e) {
            throw NucleusException.unreachable(config.host + ":" + config.port, e);
        }
    }

    /**
     * Logs in over a transport of the caller's — a database in the process
     * (the embedded edition's session: nucleus-android), a pipe — whose bytes
     * {@code in} and {@code out} carry; {@code transport} is closed with the
     * client (and if the login fails).  {@code config}'s user, database,
     * password and client name are used; host, port and TLS are not.
     */
    public static NucleusClient connect(InputStream in, OutputStream out, Closeable transport, Config config) {
        return over(new Transport(in, out, transport), null, config);
    }

    /** A transport of the caller's: its bytes, and what closes it. */
    public record Transport(InputStream in, OutputStream out, Closeable closer) {}

    /** Makes a transport to one database, each time a new one. */
    @FunctionalInterface
    public interface Dialer {
        Transport dial() throws IOException;
    }

    /**
     * Logs in over a transport {@code dialer} makes, as {@link #connect(InputStream,
     * OutputStream, Closeable, Config)}; it is asked for another, from any thread, when a
     * statement is cancelled ({@link #cancelToken}).
     */
    public static NucleusClient connect(Dialer dialer, Config config) {
        try {
            return over(dialer.dial(), dialer, config);
        } catch (IOException e) {
            throw new NucleusException("cannot connect: " + e.getMessage(), e);
        }
    }

    private static NucleusClient over(Transport t, Dialer dialer, Config config) {
        NucleusClient c = new NucleusClient(t.closer, t.in, t.out, null);
        c.dialer = dialer;
        try {
            return c.login(config);
        } catch (IOException e) {
            c.closeTransport();
            throw new NucleusException("the login failed: " + e.getMessage(), e);
        } catch (RuntimeException e) {
            c.closeTransport();
            throw e;
        }
    }

    /** Says hello and logs in: this client, or the server's error thrown (the transport closed). */
    private NucleusClient login(Config config) throws IOException {
        NucleusClient c = this;
        {
            Writer hello = new Writer().u16(PROTOCOL_VERSION).str(config.user).str(config.database)
                    .str("").str(config.clientName);
            c.send('H', hello.bytes());
            Scram scram = null;
            boolean proven = false;
            for (;;) {
                Message m = c.read();
                Reader r = new Reader(m.body);
                switch (m.kind) {
                    case 'A' -> {
                        String msg = r.str();
                        String reply;
                        if (scram == null && config.token != null) {
                            // OAUTHBEARER's initial response (RFC 7628).
                            if (!Arrays.asList(msg.split(" ")).contains("OAUTHBEARER")) {
                                throw new NucleusException("the server does not take bearer tokens", (String) null);
                            }
                            c.send('a', new Writer().str("n,,\u0001auth=Bearer " + config.token + "\u0001\u0001").bytes());
                            continue;
                        }
                        List<String> mechanisms = Arrays.asList(msg.split(" "));
                        if (scram == null && mechanisms.contains("PLAIN") && !mechanisms.contains("SCRAM-SHA-256")) {
                            // A directory checks this role's password: the password itself (RFC 4616),
                            // never without TLS.
                            if (c.tls == null) {
                                throw new NucleusException("the server asks for the password itself, which needs TLS",
                                        (String) null);
                            }
                            String pw = config.password == null ? "" : config.password;
                            c.send('a', new Writer().str("\u0000" + config.user + "\u0000" + pw).bytes());
                            continue;
                        }
                        if (scram == null) {
                            List<String> offered = Arrays.asList(msg.split(" "));
                            if (!offered.contains("SCRAM-SHA-256")) {
                                throw new NucleusException("unsupported authentication " + msg, (String) null);
                            }
                            byte[] binding = null;
                            if (c.tls != null) {
                                binding = Scram.serverEndPoint(c.tls.getSession().getPeerCertificates()[0]);
                            }
                            scram = new Scram(config.password == null ? "" : config.password, binding,
                                    offered.contains("SCRAM-SHA-256-PLUS"));
                            reply = scram.first();
                        } else if (msg.startsWith("v=")) {
                            scram.verify(msg);
                            proven = true;
                            reply = null;
                        } else {
                            reply = scram.respond(msg);
                        }
                        if (reply != null) c.send('a', new Writer().str(reply).bytes());
                    }
                    case 'W' -> {
                        // A server that asked for the password proves it knows it,
                        // or it is another's (RFC 5802 §5).
                        if (scram != null && !proven) {
                            c.closeTransport();
                            throw new NucleusException("the server could not prove it knows the password", (String) null);
                        }
                        c.version = r.u16();
                        c.serverVersion = r.str();
                        c.sessionId = r.u32();
                        if (c.version >= 12) c.role = r.u8();
                        if (c.version >= 17) {
                            c.secret = new byte[16];
                            for (int i = 0; i < 16; i++) c.secret[i] = (byte) r.u8();
                        }
                    }
                    case 'R' -> {
                        c.setStatus(m.body);
                        return c;
                    }
                    case 'E' -> {
                        NucleusException e = r.serverError();
                        c.closeTransport();
                        throw e;
                    }
                    default -> throw new NucleusException("unexpected message " + m.kind, (String) null);
                }
            }
        }
    }

    /** All of {@code b} (ByteArrayOutputStream.writeBytes is Java 11's, in Android's from 33). */
    private static void putAll(ByteArrayOutputStream out, byte[] b) {
        out.write(b, 0, b.length);
    }

    private void closeTransport() {
        try {
            transport.close();
        } catch (IOException ignored) {
            // closed
        }
    }

    /** Connects with the defaults. */
    public static NucleusClient connect() {
        return connect(new Config());
    }

    /** Runs {@code sql}; the result of each statement. A failing statement throws its error. */
    /** The connection failed: the next statement connects anew — refused when a transaction block went with it. */
    private NucleusException failed(IOException e, boolean idle) {
        broken = true;
        lostTransaction = !idle;
        return NucleusException.lost(e);
    }

    /** Whether {@code sql} is a ROLLBACK (or ABORT): what a lost transaction block's next statement may be. */
    static boolean isRollback(String sql) {
        int i = 0;
        while (i < sql.length() && Character.isWhitespace(sql.charAt(i))) i++;
        int j = i;
        while (j < sql.length() && ((sql.charAt(j) | 0x20) >= 'a' && (sql.charAt(j) | 0x20) <= 'z')) j++;
        String word = sql.substring(i, j);
        return word.equalsIgnoreCase("rollback") || word.equalsIgnoreCase("abort");
    }

    public List<Result> queryAll(String sql, Object... params) {
        if (again == null) {
            try {
                sendQuery(sql, params, 0, 0);
                List<Result> results = new ArrayList<>();
                NucleusException error = replies(results);
                if (error != null) throw error;
                return results;
            } catch (IOException e) {
                throw NucleusException.lost(e);
            }
        }
        // A cluster: the failover's rules (Config.hosts).
        if (lostTransaction) {
            // Its transaction went with the connection: not run alone on the new server
            // (but a ROLLBACK, which has nothing left to undo).
            reconnect();
            if (!isRollback(sql)) {
                throw new NucleusException(
                        "the connection was lost inside a transaction block: its work is gone", "08007");
            }
        }
        if (broken) reconnect();
        boolean idle = status == Status.IDLE;
        try {
            sendQuery(sql, params, 0, 0);
        } catch (IOException e) {
            if (!idle) throw failed(e, idle);
            // Not sent: nothing ran.
            reconnect();
            try {
                sendQuery(sql, params, 0, 0);
            } catch (IOException again) {
                throw failed(again, idle);
            }
        }
        List<Result> results = new ArrayList<>();
        NucleusException error;
        try {
            error = replies(results);
        } catch (IOException e) {
            throw failed(e, idle);
        }
        if (error != null && idle && results.isEmpty() && "25006".equals(error.code())
                && "primary".equals(again.target)) {
            // The first statement refused by a former primary: nothing ran.
            reconnect();
            try {
                sendQuery(sql, params, 0, 0);
                error = replies(results);
            } catch (IOException e) {
                throw failed(e, idle);
            }
        }
        if (error != null) throw error;
        return results;
    }

    /** A statement of a pipeline: its SQL and parameters. */
    public record Statement(String sql, Object... params) {}

    /** What one statement of a pipeline gave: its result, or (result null) its error. */
    public record Reply(Result result, NucleusException error) {
        /** Whether it went through. */
        public boolean ok() { return error == null; }
    }

    /**
     * Runs {@code statements} sent without waiting for the replies before (pipelined): a round
     * trip for many. In each one's place its {@link Reply}: its result (a text of several
     * statements: the last one's), or its error, not thrown. Each runs as if sent alone: one
     * that fails does not stop the rest (inside a transaction block the rest fail as the block
     * has). No COPY FROM STDIN. They go out {@link #PIPELINE_WINDOW} bytes at a time, the
     * replies read before more is sent, so neither side waits on the other's writes.
     */
    public List<Reply> pipeline(List<Statement> statements) {
        try {
            if (active != null) active.interrupt();
            List<Reply> answers = new ArrayList<>(statements.size());
            int at = 0;
            while (at < statements.size()) {
                int end = at;
                int size = 0;
                List<byte[]> window = new ArrayList<>();
                while (end < statements.size()) {
                    Statement st = statements.get(end);
                    byte[] body = queryBody(st.sql(), st.params() == null ? new Object[0] : st.params(), 0, 0);
                    if (end > at && size + 5 + body.length > PIPELINE_WINDOW) break;
                    window.add(body);
                    size += 5 + body.length;
                    end++;
                }
                for (byte[] body : window) write('Q', body);
                out.flush();
                for (; at < end; at++) {
                    List<Result> results = new ArrayList<>();
                    NucleusException error = replies(results);
                    answers.add(error != null ? new Reply(null, error)
                            : new Reply(results.isEmpty() ? new Result(List.of(), List.of(), "", 0)
                                    : results.get(results.size() - 1), null));
                }
            }
            return answers;
        } catch (IOException e) {
            throw NucleusException.lost(e);
        }
    }

    /**
     * Runs {@code sql} once for each of {@code rows} (its parameters), pipelined, all or none:
     * outside a transaction block in one of their own (one commit for all), inside one in it.
     * The rows affected or returned, all told; throws the first failure — nothing it ran
     * outside a block stays (a block it ran in has failed).
     */
    public long executeMany(String sql, List<Object[]> rows) {
        if (rows.isEmpty()) return 0;
        boolean own = status == Status.IDLE;
        List<Statement> statements = new ArrayList<>(rows.size() + 2);
        if (own) statements.add(new Statement("BEGIN"));
        for (Object[] r : rows) statements.add(new Statement(sql, r));
        if (own) statements.add(new Statement("COMMIT"));
        long count = 0;
        for (Reply r : pipeline(statements)) {
            if (!r.ok()) throw r.error();
            count += r.result().count();
        }
        return count;
    }

    /** The replies to one Q, up to its R, into {@code results}; the error that ended them, or null. */
    private NucleusException replies(List<Result> results) throws IOException {
        {
            NucleusException error = null;
            List<Column> columns = null;
            List<List<Object>> rows = new ArrayList<>();
            for (;;) {
                Message m = read();
                Reader r = new Reader(m.body);
                switch (m.kind) {
                    case 'C' -> {
                        columns = r.columns();
                        rows = new ArrayList<>();
                    }
                    case 'D' -> {
                        List<Object> row = new ArrayList<>(columns == null ? 0 : columns.size());
                        for (int i = 0; columns != null && i < columns.size(); i++) row.add(r.value());
                        rows.add(row);
                    }
                    case 'K' -> {
                        String command = r.str();
                        long count = r.i64();
                        results.add(new Result(columns == null ? List.of() : columns,
                                columns == null ? List.of() : rows, command, count));
                        columns = null;
                        rows = new ArrayList<>();
                    }
                    case 'E' -> error = r.serverError();
                    // A COPY wants data this call has none of.
                    case 'I' -> refuseCopy();
                    case 'R' -> {
                        setStatus(m.body);
                        return error;
                    }
                    default -> throw new NucleusException("unexpected message " + m.kind, (String) null);
                }
            }
        }
    }

    /** Sends Q: rows {@code fetch} at a time (0: all at once; from version 6). */
    private void sendQuery(String sql, Object[] params, int format, int fetch) throws IOException {
        // A cursor left unfinished is closed first: one result at a time.
        if (active != null) active.interrupt();
        send('Q', queryBody(sql, params, format, fetch));
    }

    /** The body of a Q. */
    private byte[] queryBody(String sql, Object[] params, int format, int fetch) {
        Writer w = new Writer().str(sql).u8(format);
        if (version >= 6) w.i32(fetch);
        w.u16(params.length);
        for (Object p : params) w.value(p);
        return w.bytes();
    }

    /** {@link #cursor(int, String, Object...)} with {@link #DEFAULT_FETCH}. */
    public Cursor cursor(String sql, Object... params) {
        return cursor(DEFAULT_FETCH, sql, params);
    }

    /**
     * Runs one statement and returns a {@link Cursor} over its rows, read as they arrive: the
     * server sends {@code fetch} rows, then waits until they are read, so a result of any size
     * takes a batch of memory. Closing it early (or running another statement) stops the
     * statement. An error before the first row throws here; after rows, from the iteration.
     */
    public Cursor cursor(int fetch, String sql, Object... params) {
        return open(new Cursor(version >= 6 ? (fetch > 0 ? fetch : DEFAULT_FETCH) : 0, 0), sql, params);
    }

    /** {@link #batches(int, String, Object...)} with {@link #DEFAULT_BATCH}. */
    public Batches batches(String sql, Object... params) {
        return batches(DEFAULT_BATCH, sql, params);
    }

    /**
     * Runs one statement and returns its result as {@link Batches}: {@link Batch} after {@link
     * Batch} of {@code rows} rows, each column a buffer read in place ({@link ColumnBatch#ints()},
     * {@link ColumnBatch#doubles()}, …) without an object per value (protocol version 7). As
     * {@link #cursor} otherwise.
     */
    public Batches batches(int rows, String sql, Object... params) {
        if (version < 7) throw new NucleusException("columnar results need protocol version 7", (String) null);
        return new Batches(open(new Cursor(rows > 0 ? rows : DEFAULT_BATCH, 2), sql, params));
    }

    private Cursor open(Cursor c, String sql, Object[] params) {
        try {
            sendQuery(sql, params, c.format, c.fetch);
            for (;;) {
                Message m = read();
                Reader r = new Reader(m.body);
                switch (m.kind) {
                    case 'C' -> {
                        c.columns = r.columns();
                        active = c;
                        return c;
                    }
                    case 'K' -> {
                        c.command = r.str();
                        c.count = r.i64();
                    }
                    case 'E' -> c.error = r.serverError();
                    case 'I' -> refuseCopy();
                    case 'R' -> {
                        setStatus(m.body);
                        c.ready = true;
                        if (c.error != null) throw c.error;
                        return c;
                    }
                    default -> throw new NucleusException("unexpected message " + m.kind, (String) null);
                }
            }
        } catch (IOException e) {
            throw NucleusException.lost(e);
        }
    }

    /**
     * One statement's rows as they arrive ({@link #cursor}): iterate it; {@link #columns()}, and
     * once every row is read {@link #command()} and {@link #count()}. Closing it early stops the
     * statement.
     */
    public final class Cursor implements Iterator<List<Object>>, Iterable<List<Object>>, AutoCloseable {
        private final int fetch;
        private final int format;
        private List<Column> columns = List.of();
        private String command;
        private long count = -1;
        private NucleusException error;
        /** The server has said Ready: nothing more comes. */
        private boolean ready;
        /** Stopped by another statement on the connection before its last row. */
        private boolean interrupted;
        private List<Object> ahead;

        private Cursor(int fetch, int format) {
            this.fetch = fetch;
            this.format = format;
        }

        /** The result's columns (empty for a statement without rows). */
        public List<Column> columns() { return columns; }

        /** {@code SELECT}, …, once the statement has ended (else null). */
        public String command() { return command; }

        /** The rows sent, once the statement has ended (else -1). */
        public long count() { return count; }

        @Override
        public Iterator<List<Object>> iterator() { return this; }

        @Override
        public boolean hasNext() {
            if (ahead == null) ahead = readRow();
            return ahead != null;
        }

        @Override
        public List<Object> next() {
            if (!hasNext()) throw new NoSuchElementException();
            List<Object> row = ahead;
            ahead = null;
            return row;
        }

        private List<Object> readRow() {
            byte[] body = readBody('D');
            if (body == null) return null;
            Reader r = new Reader(body);
            List<Object> row = new ArrayList<>(columns.size());
            for (int i = 0; i < columns.size(); i++) row.add(r.value());
            return row;
        }

        /** The body of the next {@code data} message (D a row, B a batch); null after the last. */
        private byte[] readBody(char data) {
            if (interrupted) {
                throw new NucleusException("this cursor was stopped: another statement ran on its connection "
                        + "(read a cursor to its end before running another)", (String) null);
            }
            try {
                while (!ready) {
                    Message m = read();
                    if (m.kind == data) return m.body;
                    Reader r = new Reader(m.body);
                    switch (m.kind) {
                        // The batch is read: the next.
                        case 'S' -> send('F', new Writer().i32(fetch).bytes());
                        case 'K' -> {
                            command = r.str();
                            count = r.i64();
                        }
                        case 'E' -> error = r.serverError();
                        case 'I' -> refuseCopy();
                        case 'R' -> {
                            end(m.body);
                            if (error != null) {
                                NucleusException e = error;
                                error = null;
                                throw e;
                            }
                        }
                        case 'C' -> {
                            ready = true;
                            throw new NucleusException("a cursor runs one statement; this query holds several", (String) null);
                        }
                        default -> {
                            ready = true;
                            throw new NucleusException("unexpected message " + m.kind, (String) null);
                        }
                    }
                }
                return null;
            } catch (IOException e) {
                ready = true;
                throw NucleusException.lost(e);
            }
        }

        private void end(byte[] body) {
            setStatus(body);
            ready = true;
            if (active == this) active = null;
        }

        /**
         * Another statement is to run on the connection: stopped, as by {@link #close}, and read
         * after that an error — not an end that looks like its last row.
         */
        private void interrupt() {
            if (!ready) interrupted = true;
            close();
        }

        /** Stops reading: the server is told to send no more, and what it already sent is skipped. */
        @Override
        public void close() {
            ahead = null;
            try {
                while (!ready) {
                    Message m = read();
                    Reader r = new Reader(m.body);
                    switch (m.kind) {
                        case 'S' -> send('c', new byte[0]);
                        case 'K' -> {
                            command = r.str();
                            count = r.i64();
                        }
                        case 'R' -> end(m.body);
                        default -> { }
                    }
                }
            } catch (IOException e) {
                ready = true;
                throw NucleusException.lost(e);
            }
        }
    }

    /**
     * One statement's result as it arrives, {@link Batch} by {@link Batch} ({@link #batches}):
     * iterate it; closing it early stops the statement.
     */
    public final class Batches implements Iterator<Batch>, Iterable<Batch>, AutoCloseable {
        private final Cursor cursor;
        private Batch ahead;

        private Batches(Cursor cursor) {
            this.cursor = cursor;
        }

        /** The result's columns. */
        public List<Column> columns() { return cursor.columns(); }

        /** {@code SELECT}, …, once the statement has ended (else null). */
        public String command() { return cursor.command(); }

        /** The rows sent, once the statement has ended (else -1). */
        public long count() { return cursor.count(); }

        @Override
        public Iterator<Batch> iterator() { return this; }

        @Override
        public boolean hasNext() {
            if (ahead == null) {
                byte[] body = cursor.readBody('B');
                if (body != null) ahead = new Batch(cursor.columns(), body);
            }
            return ahead != null;
        }

        @Override
        public Batch next() {
            if (!hasNext()) throw new NoSuchElementException();
            Batch b = ahead;
            ahead = null;
            return b;
        }

        @Override
        public void close() {
            ahead = null;
            cursor.close();
        }
    }

    /** Fixed widths by type tag (DOCS.md section 10, columnar results); 0: a variable width. */
    private static int width(Column c) {
        if (c.tag() == EXT) return "uuid".equals(c.type()) ? 16 : 0;
        return switch (c.tag()) {
            case 1 -> 1;
            case 12 -> 2;
            case 13, 14, 6 -> 4;
            case 2, 3, 7, 8, 16 -> 8;
            case 9 -> 16;
            case 5 -> 17;
            default -> 0;
        };
    }

    private static int align(int at) {
        return (at + 7) & ~7;
    }

    /**
     * Rows of a result, a buffer per column ({@link #batches}): {@link #rows()}, {@link
     * #column(int)}, {@link #toRows()}.
     */
    public static final class Batch {
        private final List<Column> columns;
        private final int rows;
        private final List<ColumnBatch> cols = new ArrayList<>();

        private Batch(List<Column> columns, byte[] body) {
            this.columns = columns;
            ByteBuffer b = ByteBuffer.wrap(body).order(ByteOrder.LITTLE_ENDIAN);
            int n = b.getInt(0);
            this.rows = n;
            int at = 4;
            for (Column c : columns) {
                boolean nulls = body[at++] != 0;
                int valid = -1;
                if (nulls) {
                    at = align(at);
                    valid = at;
                    at += (n + 7) / 8;
                }
                at = align(at);
                int w = width(c);
                int offsets = -1;
                int data;
                int length;
                if (w > 0) {
                    data = at;
                    length = n * w;
                } else {
                    offsets = at;
                    at = align(at + (n + 1) * 4);
                    data = at;
                    length = b.getInt(offsets + 4 * n);
                }
                at = align(data + length);
                if (at > body.length || length < 0) throw new NucleusException("malformed batch", (String) null);
                cols.add(new ColumnBatch(c, n, b, valid, offsets, data, length));
            }
        }

        /** The rows it holds. */
        public int rows() { return rows; }

        /** The result's columns. */
        public List<Column> columns() { return columns; }

        /** Column {@code i}. */
        public ColumnBatch column(int i) { return cols.get(i); }

        /** The column named {@code name}. */
        public ColumnBatch column(String name) {
            for (int i = 0; i < columns.size(); i++) if (columns.get(i).name().equals(name)) return cols.get(i);
            throw new NoSuchElementException("no column " + name);
        }

        /** The rows (an object per value). */
        public List<List<Object>> toRows() {
            List<List<Object>> out = new ArrayList<>(rows);
            for (int r = 0; r < rows; r++) {
                List<Object> row = new ArrayList<>(cols.size());
                for (ColumnBatch c : cols) row.add(c.get(r));
                out.add(row);
            }
            return out;
        }
    }

    /**
     * One column of a {@link Batch}: its values as a buffer read in place — {@link #shorts()},
     * {@link #ints()} (integer; date as days since 2000-01-01), {@link #longs()} (bigint;
     * timestamps as µs since 2000-01-01, time as µs since midnight), {@link #floats()}, {@link
     * #doubles()}, {@link #bytes()} (booleans a byte each, 16- and 17-byte types, a variable
     * width's bytes with {@link #offset(int)}) — or {@link #get(int)} one value as a cursor has it.
     */
    public static final class ColumnBatch {
        private final Column column;
        private final int rows;
        private final ByteBuffer body;
        private final int valid;
        private final int offsets;
        private final int data;
        private final int length;

        private ColumnBatch(Column column, int rows, ByteBuffer body, int valid, int offsets, int data, int length) {
            this.column = column;
            this.rows = rows;
            this.body = body;
            this.valid = valid;
            this.offsets = offsets;
            this.data = data;
            this.length = length;
        }

        public Column column() { return column; }
        public int rows() { return rows; }

        /** Whether the column has NULLs in this batch. */
        public boolean hasNulls() { return valid >= 0; }

        public boolean isNull(int i) {
            return valid >= 0 && (body.get(valid + i / 8) >> (i % 8) & 1) == 0;
        }

        /** The data, read in place (little-endian). */
        public ByteBuffer bytes() {
            // Buffer's setters, not ByteBuffer's (Java 9+, not in Android's).
            ByteBuffer b = body.duplicate();
            b.position(data);
            b.limit(data + length);
            return b.slice().order(ByteOrder.LITTLE_ENDIAN);
        }

        public ShortBuffer shorts() { return bytes().asShortBuffer(); }
        public IntBuffer ints() { return bytes().asIntBuffer(); }
        public LongBuffer longs() { return bytes().asLongBuffer(); }
        public FloatBuffer floats() { return bytes().asFloatBuffer(); }
        public DoubleBuffer doubles() { return bytes().asDoubleBuffer(); }

        /** A variable width's offset {@code i} into {@link #bytes()} (rows + 1 of them). */
        public int offset(int i) {
            return body.getInt(offsets + 4 * i);
        }

        /** The value at row {@code i}, as a cursor gives it. */
        public Object get(int i) {
            if (isNull(i)) return null;
            int w = width(column);
            int start = w > 0 ? data + i * w : data + offset(i);
            int n = w > 0 ? w : offset(i + 1) - offset(i);
            byte[] slot = new byte[n];
            ByteBuffer at = body.duplicate();
            at.position(start);
            at.get(slot);
            int tag = column.tag();
            Writer t = new Writer();
            if (w > 0 && tag != EXT) {
                t.u8(tag).raw(ByteBuffer.wrap(slot));
            } else if (tag == EXT) {
                t.u8(EXT).str(column.type()).i32(n).raw(ByteBuffer.wrap(slot));
            } else if (tag == 15) {
                return slot;
            } else if (tag == 18 || tag == 19) {
                t.u8(tag).raw(ByteBuffer.wrap(slot));
            } else if (tag == 10) {
                t.raw(ByteBuffer.wrap(slot));
            } else {
                return new String(slot, StandardCharsets.UTF_8);
            }
            return new Reader(t.bytes()).value();
        }

        /** Every value (an object each). */
        public List<Object> toList() {
            List<Object> out = new ArrayList<>(rows);
            for (int i = 0; i < rows; i++) out.add(get(i));
            return out;
        }
    }

    private void refuseCopy() throws IOException {
        send('f', new Writer().str("this call sends no data: use copy or load for COPY FROM STDIN").bytes());
    }

    /**
     * Runs {@code COPY … FROM STDIN} ({@code sql}) with what {@code data} reads, in the text or CSV
     * format the statement names; the rows stored. One statement: a bad row stores nothing (its
     * error names the line).
     */
    public long copy(String sql, InputStream data) {
        return copyWith(sql, columns -> {
            byte[] buf = new byte[1 << 16];
            for (int n; (n = data.read(buf)) > 0; ) send('d', Arrays.copyOf(buf, n));
        });
    }

    /** {@link #copy(String, InputStream)} with text. */
    public long copy(String sql, String data) {
        return copy(sql, new ByteArrayInputStream(data.getBytes(StandardCharsets.UTF_8)));
    }

    /** {@link #load(String, List, List)} filling every column, in order. */
    public long load(String table, List<? extends List<?>> rows) {
        return load(table, rows, null);
    }

    /**
     * Loads {@code rows} into {@code table} in one statement ({@code COPY … FROM STDIN} as columnar
     * batches), filling {@code columns} (null: every column, in order); the rows stored. A bad row
     * stores nothing.
     */
    public long load(String table, List<? extends List<?>> rows, List<String> columns) {
        int width = rows.isEmpty() ? 0 : rows.get(0).size();
        List<Object> cols = new ArrayList<>();
        for (int c = 0; c < width; c++) {
            List<Object> col = new ArrayList<>(rows.size());
            for (List<?> r : rows) {
                if (r.size() != width) throw new NucleusException("the rows are of different lengths", (String) null);
                col.add(r.get(c));
            }
            cols.add(col);
        }
        return loadColumns(table, columns, cols, rows.size());
    }

    /**
     * Loads columns by name into {@code table} in one statement: each a {@code List}, an object
     * array, or a primitive array ({@code int[]}, {@code long[]}, {@code double[]}, {@code float[]},
     * {@code short[]}, {@code boolean[]} — sent as they are when they match the column's width);
     * null for NULL. The rows stored; a bad row stores nothing.
     */
    public long load(String table, Map<String, ?> columns) {
        List<String> names = new ArrayList<>(columns.keySet());
        List<Object> cols = new ArrayList<>(columns.values());
        int rows = cols.isEmpty() ? 0 : length(cols.get(0));
        for (Object c : cols) {
            if (length(c) != rows) throw new NucleusException("the columns are of different lengths", (String) null);
        }
        return loadColumns(table, names, cols, rows);
    }

    private long loadColumns(String table, List<String> names, List<Object> cols, int rows) {
        String target = names == null ? "" : " (" + String.join(", ", names.stream().map(n -> ident(n, false)).collect(Collectors.toList())) + ")";
        return copyWith("COPY " + ident(table, true) + target + " FROM STDIN", announced -> {
            if (announced.size() != cols.size()) {
                throw new NucleusException(cols.size() + " columns of data for " + announced.size() + " columns", (String) null);
            }
            for (int start = 0; start < rows; start += DEFAULT_BATCH) {
                send('B', encodeBatch(announced, cols, start, Math.min(rows, start + DEFAULT_BATCH)));
            }
        });
    }

    private interface Sender {
        void send(List<Column> columns) throws IOException;
    }

    /** Sends a COPY, then its data, then e (or f when sending failed); the rows stored. */
    private long copyWith(String sql, Sender sender) {
        if (version < 7) throw new NucleusException("COPY FROM STDIN needs protocol version 7", (String) null);
        try {
            sendQuery(sql, new Object[0], 0, 0);
            Message first = read();
            RuntimeException failure = null;
            if (first.kind == 'I') {
                List<Column> columns = new Reader(first.body).columns();
                first = null;
                try {
                    sender.send(columns);
                    send('e', new byte[0]);
                } catch (IOException | RuntimeException e) {
                    failure = e instanceof RuntimeException re ? re
                            : new NucleusException("could not read the data: " + e.getMessage(), e);
                    send('f', new Writer().str("the client could not send its data: " + e.getMessage()).bytes());
                }
            }
            long count = 0;
            NucleusException error = null;
            for (;;) {
                Message m = first != null ? first : read();
                first = null;
                Reader r = new Reader(m.body);
                switch (m.kind) {
                    case 'K' -> {
                        r.str();
                        count = r.i64();
                    }
                    case 'E' -> error = r.serverError();
                    case 'C', 'D' -> { }
                    case 'R' -> {
                        setStatus(m.body);
                        // The client's own failure, before the server's answer to it.
                        if (failure != null) throw failure;
                        if (error != null) throw error;
                        return count;
                    }
                    default -> throw new NucleusException("unexpected message " + m.kind, (String) null);
                }
            }
        } catch (IOException e) {
            throw NucleusException.lost(e);
        }
    }

    /** A name as SQL takes it: quoted unless a plain lower-case identifier. */
    private static String ident(String name, boolean dotted) {
        if (dotted && name.contains(".") && !name.contains("\"")) {
            return String.join(".", Arrays.stream(name.split("\\.")).map(p -> ident(p, false)).collect(Collectors.toList()));
        }
        return name.matches("[a-z_][a-z0-9_]*") ? name : "\"" + name.replace("\"", "\"\"") + "\"";
    }

    private static int length(Object col) {
        if (col instanceof List<?> l) return l.size();
        if (col != null && col.getClass().isArray()) return java.lang.reflect.Array.getLength(col);
        throw new NucleusException("a column must be a List or an array", (String) null);
    }

    private static Object at(Object col, int i) {
        return col instanceof List<?> l ? l.get(i) : java.lang.reflect.Array.get(col, i);
    }

    private static NucleusException cannotSend(Column c, Object v) {
        return new NucleusException(v + " cannot be sent as column \"" + c.name() + "\" (" + c.type() + ")", "22P02");
    }

    /** A value as the Java type column {@code c} is sent as. */
    private static Object fit(Column c, Object v) {
        int tag = c.tag();
        try {
            return switch (tag) {
                case 1 -> (Boolean) v;
                case 12 -> {
                    long n = whole(c, v);
                    if (n < Short.MIN_VALUE || n > Short.MAX_VALUE) throw outOfRange(c);
                    yield (short) n;
                }
                case 13 -> {
                    long n = whole(c, v);
                    if (n < Integer.MIN_VALUE || n > Integer.MAX_VALUE) throw outOfRange(c);
                    yield (int) n;
                }
                case 2 -> whole(c, v);
                case 14 -> ((Number) v).floatValue();
                case 3 -> ((Number) v).doubleValue();
                case 5 -> v instanceof BigDecimal d ? d
                        : v instanceof Double || v instanceof Float ? new BigDecimal(v.toString())
                        : v instanceof Number n ? BigDecimal.valueOf(n.longValue()) : new BigDecimal(v.toString());
                case 6 -> (LocalDate) v;
                case 7 -> v instanceof OffsetDateTime o ? o.withOffsetSameInstant(ZoneOffset.UTC).toLocalDateTime()
                        : v instanceof Instant i ? LocalDateTime.ofInstant(i, ZoneOffset.UTC) : (LocalDateTime) v;
                case 8 -> v instanceof LocalDateTime l ? l.atOffset(ZoneOffset.UTC)
                        : v instanceof Instant i ? i.atOffset(ZoneOffset.UTC) : (OffsetDateTime) v;
                case 16 -> (LocalTime) v;
                case 9 -> v instanceof Duration d ? d : (Interval) v;
                default -> v instanceof UUID ? v : UUID.fromString(v.toString());
            };
        } catch (ClassCastException | IllegalArgumentException e) {
            throw cannotSend(c, v);
        }
    }

    private static long whole(Column c, Object v) {
        if (v instanceof Long || v instanceof Integer || v instanceof Short || v instanceof Byte) return ((Number) v).longValue();
        if (v instanceof Number n && n.doubleValue() == Math.rint(n.doubleValue())) return n.longValue();
        throw cannotSend(c, v);
    }

    private static NucleusException outOfRange(Column c) {
        return new NucleusException("a value of column \"" + c.name() + "\" is out of range for " + c.type(), "22003");
    }

    /** A B batch of rows start..end of cols (DOCS.md section 10). */
    private static byte[] encodeBatch(List<Column> columns, List<Object> cols, int start, int end) {
        int n = end - start;
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        Runnable pad = () -> {
            while (out.size() % 8 != 0) out.write(0);
        };
        putAll(out, ByteBuffer.allocate(4).order(ByteOrder.LITTLE_ENDIAN).putInt(n).array());
        for (int ci = 0; ci < columns.size(); ci++) {
            Column c = columns.get(ci);
            Object col = cols.get(ci);
            boolean primitive = col.getClass().isArray() && col.getClass().getComponentType().isPrimitive();
            boolean nulls = false;
            if (!primitive) for (int i = start; i < end && !nulls; i++) nulls = at(col, i) == null;
            out.write(nulls ? 1 : 0);
            if (nulls) {
                pad.run();
                byte[] bits = new byte[(n + 7) / 8];
                for (int i = 0; i < n; i++) if (at(col, start + i) != null) bits[i / 8] |= (byte) (1 << (i % 8));
                putAll(out, bits);
            }
            pad.run();
            int w = width(c);
            if (w > 0) {
                ByteBuffer bb = ByteBuffer.allocate(n * w).order(ByteOrder.LITTLE_ENDIAN);
                int tag = c.tag();
                // A primitive array of the column's own width goes as it is.
                if (tag == 13 && col instanceof int[] a) bb.asIntBuffer().put(a, start, n);
                else if (tag == 2 && col instanceof long[] a) bb.asLongBuffer().put(a, start, n);
                else if (tag == 3 && col instanceof double[] a) bb.asDoubleBuffer().put(a, start, n);
                else if (tag == 14 && col instanceof float[] a) bb.asFloatBuffer().put(a, start, n);
                else if (tag == 12 && col instanceof short[] a) bb.asShortBuffer().put(a, start, n);
                else {
                    for (int i = 0; i < n; i++) {
                        Object v = at(col, start + i);
                        if (v == null) continue;
                        byte[] tagged = new Writer().value(fit(c, v)).bytes();
                        ByteBuffer at = bb.duplicate();
                        at.position(i * w);
                        at.put(tagged, tagged.length - w, w);
                    }
                }
                putAll(out, bb.array());
            } else {
                ByteBuffer offs = ByteBuffer.allocate((n + 1) * 4).order(ByteOrder.LITTLE_ENDIAN);
                ByteArrayOutputStream data = new ByteArrayOutputStream();
                offs.putInt(0);
                for (int i = 0; i < n; i++) {
                    Object v = at(col, start + i);
                    if (v != null) putAll(data, varSlot(c, v));
                    offs.putInt(data.size());
                }
                putAll(out, offs.array());
                pad.run();
                putAll(out, data.toByteArray());
            }
            pad.run();
        }
        return out.toByteArray();
    }

    /** A vector's binary form: its components as little-endian floats. */
    private static byte[] vectorBytes(float[] v) {
        ByteBuffer bb = ByteBuffer.allocate(4 * v.length).order(ByteOrder.LITTLE_ENDIAN);
        bb.asFloatBuffer().put(v);
        return bb.array();
    }

    /** One value's bytes in a variable-width column. */
    private static byte[] varSlot(Column c, Object v) {
        int tag = c.tag();
        if (tag == 15 || tag == EXT) {
            if (v instanceof byte[] b) return b;
            if (v instanceof Ext e) return e.data();
            if (v instanceof Json j) return j.text().getBytes(StandardCharsets.UTF_8);
            if (v instanceof float[] f) return vectorBytes(f);
            if (v instanceof SparseVector s) return s.bytes();
            throw cannotSend(c, v);
        }
        if (tag == 18 || tag == 19) {
            byte[] tagged = new Writer().value(v).bytes();
            return Arrays.copyOfRange(tagged, 1, tagged.length);
        }
        if (tag == 10) return new Writer().value(v).bytes();
        return String.valueOf(v).getBytes(StandardCharsets.UTF_8);
    }

    /** Runs one statement (or several: the last one's result). */
    public Result query(String sql, Object... params) {
        List<Result> all = queryAll(sql, params);
        return all.isEmpty() ? new Result(List.of(), List.of(), "", 0) : all.get(all.size() - 1);
    }

    /**
     * Presents {@code secret} — 32 bytes only the user has (a passkey's PRF output, a device's
     * key) — for {@code subject}: this session then reads and writes the subject's sealed rows
     * whose key its user holds (nucleus DOCS.md §8.40). A message of its own, never a
     * statement's text; the server keeps it in the session's memory only. A secret that does
     * not open the subject's key: a {@link NucleusException} with code 28000.
     */
    public void presentSubjectKey(String subject, byte[] secret) {
        subjectKey(0, subject, secret);
    }

    /**
     * Gives {@code subject}'s key into its user's keeping, wrapped under {@code secret} (32
     * bytes; an administrator's call): from then on only a session that presents it opens the
     * subject's sealed rows.
     */
    public void holdSubjectKey(String subject, byte[] secret) {
        subjectKey(1, subject, secret);
    }

    private void subjectKey(int action, String subject, byte[] secret) {
        if (secret.length != 32) throw new IllegalArgumentException("a subject's secret is 32 bytes");
        if (version < 8) {
            throw new NucleusException("the server speaks version " + version
                    + " of the protocol; subject keys need 8", "0A000");
        }
        try {
            if (active != null) active.interrupt();
            Writer w = new Writer().u8(action).str(subject).i32(32);
            byte[] head = w.bytes();
            byte[] body = Arrays.copyOf(head, head.length + 32);
            System.arraycopy(secret, 0, body, head.length, 32);
            send('k', body);
            NucleusException error = null;
            for (;;) {
                Message m = read();
                switch (m.kind) {
                    case 'E' -> error = new Reader(m.body).serverError();
                    case 'R' -> {
                        setStatus(m.body);
                        if (error != null) throw error;
                        return;
                    }
                    default -> throw new NucleusException("unexpected message " + m.kind, (String) null);
                }
            }
        } catch (IOException e) {
            throw NucleusException.lost(e);
        }
    }

    /**
     * A collection's documents (nucleus DOCS.md §10, <i>Documents</i>): MongoDB's requests —
     * find, count, insert, update, replace, delete — each one message, run by the server as one
     * statement in this connection's transaction.
     */
    public DocumentCollection collection(String name) {
        return new DocumentCollection(this, name);
    }

    /**
     * A stream's entries (nucleus DOCS.md §8.43): appended, consumed by a group in this
     * connection's transaction, waited for.
     */
    public StreamOf streamOf(String name) {
        return new StreamOf(this, name);
    }

    /**
     * A task queue's tasks (nucleus DOCS.md §8.45): added, taken under a lease, finished with
     * their work, failed.
     */
    public QueueOf queueOf(String name) {
        return new QueueOf(this, name);
    }

    /**
     * Subscribes to a query (nucleus DOCS.md §8.47): its result now, kept by {@link
     * Subscription#changes} as commits change it. Its parameters are bound now. Not inside a
     * transaction.
     */
    public Subscription subscribe(String sql, Object... params) {
        return new Subscription(this, sql, params);
    }

    /**
     * One round of sync (nucleus DOCS.md §8.48), this client the device — usually a database in
     * the app (the Android edition's {@code Database}) — and {@code server} the server: the
     * device's request ({@code SYNC REQUEST}), the server's answer ({@code SYNC $1}), the answer
     * applied here ({@code SYNC APPLY $1}). A failure on the way loses nothing: run the round
     * again.
     *
     * <p>A large shape's first copy comes in parts: then this is as many exchanges as it takes,
     * each part kept as it comes.
     */
    public void sync(NucleusClient server) {
        sync(server, -1);
    }

    /**
     * {@link #sync(NucleusClient)}, a server with nothing to send waiting up to {@code waitMs}
     * (none if negative) for a change to the device's shapes.
     */
    public void sync(NucleusClient server, int waitMs) {
        String ask = waitMs < 0 ? "SYNC REQUEST" : "SYNC REQUEST WAIT " + waitMs;
        String done;
        do {
            String request = jsonText(query(ask));
            String answer = jsonText(server.query("SYNC $1", request));
            done = query("SYNC APPLY $1", answer).command();
            ask = "SYNC REQUEST";
        } while ("SYNC APPLY MORE".equals(done));
    }

    /**
     * Rounds of {@link #sync(NucleusClient)} until this device has nothing left to send (at most
     * {@code rounds}); whether it got there.
     */
    public boolean syncSettle(NucleusClient server, int rounds) {
        for (int i = 0; i < rounds; i++) {
            sync(server);
            if (syncPending() == 0) return true;
        }
        return false;
    }

    /** This device's writes not yet answered by the server. */
    public long syncPending() {
        return ((Number) query("SELECT count(*) FROM nc_catalog.sync_outbox").rows().get(0).get(0)).longValue();
    }

    private static String jsonText(Result r) {
        Object v = r.rows().isEmpty() ? null : r.rows().get(0).get(0);
        if (v instanceof Json) return ((Json) v).text();
        if (v instanceof String) return (String) v;
        throw new NucleusException("sync: no json in the reply", "XX000");
    }

    /**
     * Waits until stream {@code stream} has an entry after {@code after}, or {@code timeoutMs} has
     * passed — one message, the server waiting without holding a transaction. The stream's newest
     * {@code seq}.
     */
    public long waitStream(String stream, long after, int timeoutMs) {
        if (version < 10) {
            throw new NucleusException("the server speaks version " + version
                    + " of the protocol; waiting on a stream needs 10", "0A000");
        }
        try {
            if (active != null) active.interrupt();
            Writer w = new Writer().str(stream).i64(after).u32(timeoutMs);
            send('w', w.bytes());
            List<Result> results = new ArrayList<>();
            NucleusException error = replies(results);
            if (error != null) throw error;
            return ((Number) results.get(results.size() - 1).rows().get(0).get(0)).longValue();
        } catch (IOException e) {
            throw NucleusException.lost(e);
        }
    }

    /** Sends a document request (O) and reads its result. */
    Result document(int op, String name, String filter, String body, String sort, long skip, long limit,
            boolean many, boolean upsert) {
        if (version < 9) {
            throw new NucleusException("the server speaks version " + version
                    + " of the protocol; document requests need 9", "0A000");
        }
        try {
            if (active != null) active.interrupt();
            Writer w = new Writer().u8(op).u8((many ? 1 : 0) | (upsert ? 2 : 0)).str(name)
                    .str(filter == null ? "" : filter).str(body == null ? "" : body)
                    .str(sort == null ? "" : sort).i64(skip).i64(limit);
            send('O', w.bytes());
            List<Result> results = new ArrayList<>();
            NucleusException error = replies(results);
            if (error != null) throw error;
            return results.get(results.size() - 1);
        } catch (IOException e) {
            throw NucleusException.lost(e);
        }
    }

    /** BEGIN, {@code body}, then COMMIT — or ROLLBACK if it throws. */
    public <T> T transaction(Function<NucleusClient, T> body) {
        query("BEGIN");
        try {
            T v = body.apply(this);
            query(status == Status.FAILED ? "ROLLBACK" : "COMMIT");
            return v;
        } catch (RuntimeException e) {
            query("ROLLBACK");
            throw e;
        }
    }

    public Status status() { return status; }
    public String serverVersion() { return serverVersion; }
    public long sessionId() { return sessionId; }

    /** Says Bye and closes. */
    @Override
    public void close() {
        try {
            send('X', new byte[0]);
        } catch (IOException ignored) {
            // closing anyway
        }
        closeTransport();
    }

    // ------------------------------------------------------------ framing

    private record Message(char kind, byte[] body) {}

    private void send(char kind, byte[] body) throws IOException {
        write(kind, body);
        out.flush();
    }

    /** A frame into the output buffer, not yet flushed. */
    private void write(char kind, byte[] body) throws IOException {
        if (kind == 'Q' || kind == 'O' || kind == 'w' || kind == 'k') requests++;
        ByteBuffer h = ByteBuffer.allocate(5).order(ByteOrder.LITTLE_ENDIAN);
        h.put((byte) kind).putInt(body.length);
        out.write(h.array());
        out.write(body);
    }

    private Message read() throws IOException {
        byte[] h = new byte[5];
        in.readFully(h);
        int n = ByteBuffer.wrap(h, 1, 4).order(ByteOrder.LITTLE_ENDIAN).getInt();
        if (n < 0 || n > (1 << 30)) throw new IOException("message too large");
        byte[] body = new byte[n];
        in.readFully(body);
        return new Message((char) h[0], body);
    }

    private void setStatus(byte[] body) {
        status = body.length > 0 && body[0] == 1 ? Status.IN_TRANSACTION
                : body.length > 0 && body[0] == 2 ? Status.FAILED : Status.IDLE;
        // Version 12: the session's commit token.
        if (body.length >= 9) {
            long t = ByteBuffer.wrap(body, 1, 8).order(ByteOrder.LITTLE_ENDIAN).getLong();
            if (Long.compareUnsigned(t, lastCommit) > 0) lastCommit = t;
        }
    }

    private static String typeName(int tag) {
        return tag >= 0 && tag < TYPE_NAMES.length ? TYPE_NAMES[tag] : "unknown";
    }

    // ------------------------------------------------------------- values

    private static final class Writer {
        private final ByteArrayOutputStream b = new ByteArrayOutputStream();

        Writer u8(int v) { b.write(v); return this; }
        Writer u16(int v) { return raw(ByteBuffer.allocate(2).order(ByteOrder.LITTLE_ENDIAN).putShort((short) v)); }
        Writer u32(int v) { return raw(ByteBuffer.allocate(4).order(ByteOrder.LITTLE_ENDIAN).putInt(v)); }
        Writer i32(int v) { return raw(ByteBuffer.allocate(4).order(ByteOrder.LITTLE_ENDIAN).putInt(v)); }
        Writer i64(long v) { return raw(ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(v)); }
        Writer f64(double v) { return raw(ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putDouble(v)); }

        Writer raw(ByteBuffer bb) {
            putAll(b, bb.array());
            return this;
        }

        Writer str(String s) {
            byte[] bytes = s.getBytes(StandardCharsets.UTF_8);
            i32(bytes.length);
            putAll(b, bytes);
            return this;
        }

        byte[] bytes() { return b.toByteArray(); }

        Writer net(int tag, InetAddress a, int bits) {
            byte[] addr = a.getAddress();
            u8(tag).u8(addr.length == 4 ? 4 : 6).u8(bits);
            putAll(b, addr);
            return this;
        }

        Writer ext(String name, byte[] data) {
            u8(EXT).str(name).i32(data.length);
            putAll(b, data);
            return this;
        }

        Writer value(Object v) {
            if (v == null) return u8(0);
            if (v instanceof Boolean x) return u8(1).u8(x ? 1 : 0);
            if (v instanceof Short x) return u8(12).raw(ByteBuffer.allocate(2).order(ByteOrder.LITTLE_ENDIAN).putShort(x));
            if (v instanceof Integer x) return u8(13).i32(x);
            if (v instanceof Long || v instanceof Byte) return u8(2).i64(((Number) v).longValue());
            if (v instanceof BigInteger x) return value(new BigDecimal(x));
            if (v instanceof Float x) return u8(14).i32(Float.floatToRawIntBits(x));
            if (v instanceof Double x) return u8(3).f64(x);
            if (v instanceof byte[] x) {
                u8(15).i32(x.length);
                putAll(b, x);
                return this;
            }
            if (v instanceof LocalTime x) return u8(16).i64(x.toNanoOfDay() / 1000);
            if (v instanceof Inet x) return net(18, x.address(), x.bits());
            if (v instanceof Cidr x) return net(19, x.address(), x.bits());
            if (v instanceof InetAddress x) return net(18, x, x.getAddress().length * 8);
            if (v instanceof String x) return u8(4).str(x);
            if (v instanceof BigDecimal x) {
                BigDecimal d = x.scale() < 0 ? x.setScale(0) : x;
                if (d.scale() > 38) throw new NucleusException("numeric scale above 38", "22003");
                byte[] be = d.unscaledValue().toByteArray(); // big-endian two's complement
                if (be.length > 16) throw new NucleusException("numeric out of range", "22003");
                byte[] le = new byte[16];
                byte fill = (byte) (be[0] < 0 ? 0xff : 0);
                Arrays.fill(le, fill);
                for (int i = 0; i < be.length; i++) le[i] = be[be.length - 1 - i];
                u8(5);
                putAll(b, le);
                return u8(d.scale());
            }
            if (v instanceof LocalDate x) return u8(6).i32((int) ChronoUnit.DAYS.between(EPOCH_DATE, x));
            if (v instanceof LocalDateTime x) return u8(7).i64(ChronoUnit.MICROS.between(EPOCH, x));
            if (v instanceof OffsetDateTime x) {
                return u8(8).i64(ChronoUnit.MICROS.between(EPOCH.atOffset(ZoneOffset.UTC), x));
            }
            if (v instanceof Instant x) return value(x.atOffset(ZoneOffset.UTC));
            if (v instanceof Interval x) return u8(9).i32(x.months()).i32(x.days()).i64(x.micros());
            if (v instanceof Duration x) {
                long micros = x.toNanos() / 1000;
                long days = micros / 86_400_000_000L;
                return u8(9).i32(0).i32((int) days).i64(micros - days * 86_400_000_000L);
            }
            if (v instanceof UUID x) {
                ByteBuffer bb = ByteBuffer.allocate(16).putLong(x.getMostSignificantBits()).putLong(x.getLeastSignificantBits());
                return ext("uuid", bb.array());
            }
            if (v instanceof Ext x) return ext(x.typeName(), x.data());
            if (v instanceof Json x) return ext("json", x.text().getBytes(StandardCharsets.UTF_8));
            if (v instanceof float[] x) return ext("vector", vectorBytes(x));
            if (v instanceof SparseVector x) return ext("sparsevec", x.bytes());
            if (v instanceof Collection<?> items) {
                u8(10).i32(items.size());
                for (Object item : items) value(item);
                return this;
            }
            if (v instanceof Object[] items) return value(Arrays.asList(items));
            throw new NucleusException("cannot send a " + v.getClass().getName() + " as a nucleus value", (String) null);
        }
    }

    private static final class Reader {
        private final ByteBuffer b;

        Reader(byte[] body) {
            b = ByteBuffer.wrap(body).order(ByteOrder.LITTLE_ENDIAN);
        }

        int u8() { return b.get() & 0xff; }
        int u16() { return b.getShort() & 0xffff; }
        long u32() { return b.getInt() & 0xffffffffL; }
        int i32() { return b.getInt(); }
        long i64() { return b.getLong(); }

        String str() {
            byte[] s = new byte[(int) u32()];
            b.get(s);
            return new String(s, StandardCharsets.UTF_8);
        }

        /** An E message: SQLSTATE, message and (from version 5) the hint. */
        List<Column> columns() {
            int n = u16();
            List<Column> columns = new ArrayList<>(n);
            for (int i = 0; i < n; i++) {
                String name = str();
                int tag = u8();
                String type = tag == 10 ? typeName(u8()) + "[]"
                        : tag == EXT || tag == ENUM ? str() : typeName(tag);
                columns.add(new Column(name, type, tag));
            }
            return columns;
        }

        NucleusException serverError() {
            String code = str();
            String message = str();
            String hint = b.hasRemaining() ? str() : "";
            return new NucleusException(message, code, hint.isEmpty() ? null : hint);
        }

        Object value() {
            int tag = u8();
            return switch (tag) {
                case 0 -> null;
                case 1 -> u8() != 0;
                case 2 -> i64();
                case 3 -> b.getDouble();
                case 4 -> str();
                case 5 -> {
                    byte[] le = new byte[16];
                    b.get(le);
                    byte[] be = new byte[16];
                    for (int i = 0; i < 16; i++) be[i] = le[15 - i];
                    yield new BigDecimal(new BigInteger(be), u8());
                }
                case 6 -> EPOCH_DATE.plusDays(i32());
                case 7 -> EPOCH.plus(i64(), ChronoUnit.MICROS);
                case 8 -> EPOCH.atOffset(ZoneOffset.UTC).plus(i64(), ChronoUnit.MICROS);
                case 9 -> new Interval(i32(), i32(), i64());
                case 12 -> b.getShort();
                case 13 -> i32();
                case 14 -> b.getFloat();
                case 15 -> {
                    byte[] data = new byte[(int) u32()];
                    b.get(data);
                    yield data;
                }
                case 16 -> {
                    long us = i64();
                    yield us >= 86_400_000_000L ? LocalTime.MAX : LocalTime.ofNanoOfDay(us * 1000);
                }
                case 18, 19 -> {
                    int family = u8();
                    int bits = u8();
                    byte[] addr = new byte[family == 4 ? 4 : 16];
                    b.get(addr);
                    InetAddress a;
                    try {
                        a = InetAddress.getByAddress(addr);
                    } catch (java.net.UnknownHostException e) {
                        throw new NucleusException("malformed address", e);
                    }
                    // getByAddress gives an IPv4-mapped IPv6 address as IPv4: keep its 16 bytes.
                    if (family == 6 && a.getAddress().length == 4) {
                        try {
                            a = java.net.Inet6Address.getByAddress(null, addr, -1);
                        } catch (java.net.UnknownHostException e) {
                            throw new NucleusException("malformed address", e);
                        }
                    }
                    yield tag == 18 ? new Inet(a, bits) : new Cidr(a, bits);
                }
                case 10 -> {
                    long n = u32();
                    List<Object> items = new ArrayList<>();
                    for (long i = 0; i < n; i++) items.add(value());
                    yield items;
                }
                case EXT -> {
                    String name = str();
                    byte[] data = new byte[(int) u32()];
                    b.get(data);
                    if (name.equals("uuid") && data.length == 16) {
                        ByteBuffer bb = ByteBuffer.wrap(data); // big-endian
                        yield new UUID(bb.getLong(), bb.getLong());
                    }
                    if (name.equals("vector") && data.length % 4 == 0) {
                        float[] f = new float[data.length / 4];
                        ByteBuffer.wrap(data).order(ByteOrder.LITTLE_ENDIAN).asFloatBuffer().get(f);
                        yield f;
                    }
                    if (name.equals("json")) yield new Json(new String(data, StandardCharsets.UTF_8));
                    if (name.equals("sparsevec")) {
                        SparseVector sv = SparseVector.of(data);
                        if (sv != null) yield sv;
                    }
                    yield new Ext(name, data);
                }
                default -> throw new NucleusException("unknown value tag " + tag, (String) null);
            };
        }
    }
}
