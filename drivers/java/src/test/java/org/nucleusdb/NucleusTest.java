// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb;

import java.math.BigDecimal;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.LocalTime;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.UUID;

/**
 * The Java driver against a running nucleus server (NUCLEUS_HOST, NUCLEUS_PORT;
 * scripts/driver-tests.sh starts one). Plain Java: run its main.
 */
public final class NucleusTest {
    private static int passed;

    /** How a test connects (the Android tests: to a database in the process). */
    public static java.util.function.Supplier<NucleusClient> connector = () -> NucleusClient.connect(config());

    private static NucleusClient db() {
        return connector.get();
    }

    private static Config config() {
        return new Config()
                .host(Objects.requireNonNullElse(System.getenv("NUCLEUS_HOST"), "127.0.0.1"))
                .port(Integer.parseInt(Objects.requireNonNullElse(System.getenv("NUCLEUS_PORT"), "20035")));
    }

    private static String table() {
        return "java_" + UUID.randomUUID().toString().substring(0, 8);
    }

    private static void check(boolean ok, String what) {
        if (!ok) throw new AssertionError(what);
    }

    private static void equal(Object got, Object want, String what) {
        if (!Objects.equals(got, want)) throw new AssertionError(what + ": got " + got + ", want " + want);
    }

    private static String errorCode(Runnable r) {
        return error(r).code();
    }

    private static NucleusException error(Runnable r) {
        try {
            r.run();
        } catch (NucleusException e) {
            return e;
        }
        throw new AssertionError("no error");
    }

    static void typesBothWays() {
        try (NucleusClient db = db()) {
            String t = table();
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY, b BOOLEAN, f FLOAT, s TEXT, n NUMERIC(10, 2),"
                    + " d DATE, ts TIMESTAMP, tz TIMESTAMPTZ, iv INTERVAL, tags TEXT[])");
            List<Object> row = Arrays.asList(1, true, 0.5, "héllo", new BigDecimal("-123.45"),
                    LocalDate.of(2024, 2, 29), LocalDateTime.of(2024, 3, 10, 14, 5, 6, 500_000_000),
                    OffsetDateTime.of(2024, 3, 10, 12, 0, 0, 0, ZoneOffset.UTC), new Interval(1, 2, 3_000_000),
                    Arrays.asList("a", null, "c"));
            Result r = db.query("INSERT INTO " + t + " VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)", row.toArray());
            equal(r.command() + " " + r.count(), "INSERT 1", "insert");
            Result got = db.query("SELECT * FROM " + t);
            equal(got.rows(), List.of(row), "round trip");
            equal(got.columns().get(9).type(), "text[]", "array type");
            equal(db.query("SELECT 1.50 + 1, $1 + 1", "41").rows().get(0), List.of(new BigDecimal("2.50"), 42), "numeric and text param");
            equal(db.query("SELECT NULL").rows().get(0).get(0), null, "null");
            equal(got.records().get(0).get("s"), "héllo", "records");
        }
    }

    static void pipelines() {
        try (NucleusClient db = db()) {
            String t = table();
            db.query("CREATE TABLE " + t + " (k BIGINT PRIMARY KEY, v TEXT)");
            String ins = "INSERT INTO " + t + " VALUES ($1, $2)";
            List<Object[]> rows = new java.util.ArrayList<>();
            for (long i = 0; i < 3000; i++) rows.add(new Object[] {i, "x"});
            equal(db.executeMany(ins, rows), 3000L, "executeMany");
            equal(db.status(), NucleusClient.Status.IDLE, "status");
            List<NucleusClient.Statement> reads = new java.util.ArrayList<>();
            for (long i = 2999; i >= 0; i--) reads.add(new NucleusClient.Statement("SELECT k FROM " + t + " WHERE k = $1", i));
            reads.add(10, new NucleusClient.Statement("SELECT * FROM nosuch"));
            List<NucleusClient.Reply> r = db.pipeline(reads);
            equal(r.size(), 3001, "replies");
            check(!r.get(10).ok() && r.get(10).error().code().equals("42P01"), "the failure in its place");
            long k = 2999;
            for (int i = 0; i < r.size(); i++) {
                if (i == 10) continue;
                equal(r.get(i).result().rows().get(0).get(0), k--, "in order");
            }
            List<Object[]> more = new java.util.ArrayList<>();
            for (long i = 3000; i < 4000; i++) more.add(new Object[] {i, "y"});
            more.get(500)[0] = 10L;
            equal(errorCode(() -> db.executeMany(ins, more)), "23505", "a duplicate");
            equal(db.query("SELECT count(*) FROM " + t).rows().get(0).get(0), 3000L, "none of them stayed");
        }
    }

    static void uuid() {
        try (NucleusClient db = db()) {
            String t = table();
            UUID u = UUID.fromString("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
            db.query("CREATE TABLE " + t + " (id UUID PRIMARY KEY, n INT)");
            db.query("INSERT INTO " + t + " VALUES ($1, 1)", u);
            Result r = db.query("SELECT id, id::text, gen_random_uuid() FROM " + t);
            equal(r.columns().get(0).type(), "uuid", "uuid column type");
            equal(r.rows().get(0).get(0), u, "uuid value");
            equal(r.rows().get(0).get(1), u.toString(), "uuid text");
            equal(((UUID) r.rows().get(0).get(2)).version(), 4, "a version-4 uuid");
            equal(db.query("SELECT n FROM " + t + " WHERE id = $1", u.toString().toUpperCase()).rows(), List.of(List.of(1)), "text parameter");
        }
    }

    static void json() {
        try (NucleusClient db = db()) {
            String t = table();
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY, doc JSON)");
            db.query("INSERT INTO " + t + " VALUES (1, $1)", new Json("{\"b\": [1, 2.50], \"a\": null}"));
            Result r = db.query("SELECT doc FROM " + t);
            equal(r.columns().get(0).type(), "json", "json column type");
            equal(r.rows().get(0).get(0), new Json("{\"a\": null, \"b\": [1, 2.5]}"), "json value");
            equal(errorCode(() -> db.query("SELECT '{bad'::json")), "22P02", "malformed json");
            // Arrays of json and uuid came with 0.5.0.
            try {
                db.query("SELECT ARRAY['1'::json]");
            } catch (NucleusException e) {
                equal(e.code(), "0A000", "no arrays of json");
                return;
            }
            UUID u = UUID.fromString("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");
            List<Object> docs = java.util.Arrays.asList(new Json("{\"a\": [1, \"x\"]}"), null, new Json("\"two\""));
            List<Object> ids = java.util.Arrays.asList(u, null);
            db.query("CREATE TABLE " + t + "_a (docs JSON[], ids UUID[])");
            db.query("INSERT INTO " + t + "_a VALUES ($1, $2)", docs, ids);
            equal(db.query("SELECT docs, ids FROM " + t + "_a").rows(), List.of(List.of(docs, ids)), "arrays of json and uuid");
        }
    }

    static void vector() {
        try (NucleusClient db = db()) {
            String t = table();
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY, v vector(3))");
            List<Object[]> rows = List.of(
                    new Object[] {1, new float[] {1, 2, 3}},
                    new Object[] {2, new float[] {4, 6, 3}},
                    new Object[] {3, new float[] {1, 2, 3.5f}},
                    new Object[] {4, null});
            equal(db.executeMany("INSERT INTO " + t + " VALUES ($1, $2)", rows), 4L, "vectors inserted");
            Result r = db.query("SELECT id, v FROM " + t + " WHERE v IS NOT NULL ORDER BY v <-> $1 LIMIT 2", new float[] {1, 2, 3.4f});
            equal(r.columns().get(1).type(), "vector", "vector column type");
            equal(r.rows().get(0).get(0), 3, "the nearest");
            equal(r.rows().get(1).get(0), 1, "the next nearest");
            check(Arrays.equals((float[]) r.rows().get(1).get(1), new float[] {1, 2, 3}), "a vector read");
            try (NucleusClient.Batches bs = db.batches("SELECT v FROM " + t + " ORDER BY id")) {
                NucleusClient.Batch b = bs.next();
                check(Arrays.equals((float[]) b.column("v").get(2), new float[] {1, 2, 3.5f}), "a vector in a batch");
                check(b.column("v").isNull(3), "a NULL vector");
            }
            db.load(t, Map.of("id", new int[] {5, 6}, "v", new float[][] {{0, 0, 1}, {0, 1, 0}}));
            equal(db.query("SELECT count(*) FROM " + t + " WHERE v <-> '[0,0,1]' < 1.5").rows().get(0).get(0), 2L, "vectors loaded");
            equal(errorCode(() -> db.query("INSERT INTO " + t + " VALUES (7, $1)", new float[] {1, 2})), "22000", "the wrong dimensions");
        }
    }

    static void sparseVector() {
        try (NucleusClient db = db()) {
            String t = table();
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY, v sparsevec(100000))");
            SparseVector a = SparseVector.of(Map.of(0, 1f, 99999, 2f), 100000);
            List<Object[]> rows = List.of(
                    new Object[] {1, a},
                    new Object[] {2, new SparseVector(100000, new int[] {5}, new float[] {-3.5f})},
                    new Object[] {3, null});
            equal(db.executeMany("INSERT INTO " + t + " VALUES ($1, $2)", rows), 3L, "sparse vectors inserted");
            Result r = db.query("SELECT id, v FROM " + t + " WHERE v IS NOT NULL ORDER BY v <-> $1 LIMIT 1",
                    new SparseVector(100000, new int[] {0, 99999}, new float[] {1, 2.5f}));
            equal(r.columns().get(1).type(), "sparsevec", "sparsevec column type");
            equal(r.rows().get(0).get(0), 1, "the nearest");
            equal(r.rows().get(0).get(1), a, "a sparse vector read");
            equal(r.rows().get(0).get(1).toString(), "{1:1,100000:2}/100000", "its text");
            try (NucleusClient.Batches bs = db.batches("SELECT v FROM " + t + " ORDER BY id")) {
                NucleusClient.Batch b = bs.next();
                equal(b.column("v").get(1), new SparseVector(100000, new int[] {5}, new float[] {-3.5f}), "a sparse vector in a batch");
                check(b.column("v").isNull(2), "a NULL sparse vector");
            }
            equal(errorCode(() -> db.query("INSERT INTO " + t + " VALUES (7, $1)",
                    new SparseVector(3, new int[] {3}, new float[] {1}))), "22000", "a position past the dimensions");
        }
    }

    static void coreTypes() {
        try (NucleusClient db = db()) {
            String t = table();
            String mood = t + "_mood";
            db.query("CREATE TYPE " + mood + " AS ENUM ('sad', 'happy')");
            db.query("CREATE TABLE " + t + " (s SMALLINT, i INTEGER, r REAL, b BYTEA, tm TIME, ch CHAR(3),"
                    + " ip INET, net CIDR, m " + mood + ")");
            byte[] bytes = {0, (byte) 0xff};
            List<Object> row = Arrays.asList((short) -2, 70000, 0.1f, bytes, LocalTime.of(12, 34, 56, 500_000_000),
                    "ab ", Inet.parse("10.1.2.3/8"), Cidr.parse("2001:db8::/32"), "happy");
            db.query("INSERT INTO " + t + " VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)", row.toArray());
            Result got = db.query("SELECT * FROM " + t);
            List<Object> back = got.rows().get(0);
            equal(Arrays.equals((byte[]) back.get(3), bytes), true, "bytea");
            List<Object> rest = new java.util.ArrayList<>(back);
            rest.set(3, null);
            List<Object> want = new java.util.ArrayList<>(row);
            want.set(3, null);
            equal(rest, want, "core types round trip");
            equal(got.columns().stream().map(Column::type).toList(),
                    List.of("smallint", "integer", "real", "bytea", "time", "character", "inet", "cidr", mood),
                    "column types");
            equal(back.get(6).toString() + " " + back.get(7), "10.1.2.3/8 2001:db8::/32", "address text");
            equal(Inet.parse("::ffff:1.2.3.4").toString(), "::ffff:1.2.3.4", "mapped address");
            equal(db.query("SELECT count(*) FROM " + t + " WHERE b = $1 AND ip <<= $2", bytes,
                    Cidr.parse("10.0.0.0/8")).rows(), List.of(List.of(1L)), "parameters");
            equal(db.query("SELECT time '24:00'").rows().get(0).get(0), LocalTime.MAX, "end of day");
        }
    }

    static void errors() {
        try (NucleusClient db = db()) {
            equal(errorCode(() -> db.query("SELECT * FROM nosuch")), "42P01", "undefined table");
            equal(errorCode(() -> db.query("SELECT 1 / 0")), "22012", "division by zero");
            String t = table();
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY)");
            db.query("INSERT INTO " + t + " VALUES (1)");
            equal(errorCode(() -> db.query("INSERT INTO " + t + " VALUES (1)")), "23505", "duplicate");
            // What to do about it: the hint (protocol version 5).
            equal(error(() -> db.query("SELECT ib FROM " + t)).hint(), "Perhaps you meant column \"id\".", "hint");
            equal(error(() -> db.query("SELECT 'x'::integer")).hint(), null, "no hint");
            equal(db.queryAll("SELECT 1; SELECT 2").size(), 2, "two results");
        }
    }

    static void transactions() {
        try (NucleusClient db = db()) {
            String t = table();
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY)");
            db.transaction(c -> c.query("INSERT INTO " + t + " VALUES (1)"));
            try {
                db.transaction(c -> {
                    c.query("INSERT INTO " + t + " VALUES (2)");
                    throw new IllegalStateException("roll back");
                });
                throw new AssertionError("no exception");
            } catch (IllegalStateException expected) {
                // rolled back
            }
            equal(db.status(), NucleusClient.Status.IDLE, "status");
            equal(db.query("SELECT id FROM " + t).rows(), List.of(List.of(1)), "committed rows");
        }
    }

    static void authentication() {
        equal(errorCode(() -> NucleusClient.connect(config().password("wrong"))), "28P01", "wrong password");
    }

    /** A server that asks for the password and never proves it knows it (scripts/fake-server.py). */
    static void impostor() {
        String port = System.getenv("NUCLEUS_IMPOSTOR");
        if (port == null) return;
        try {
            NucleusClient.connect(new Config().host("127.0.0.1").port(Integer.parseInt(port))
                    .password("nucleus")).close();
            throw new AssertionError("logged in to an impostor");
        } catch (NucleusException e) {
            equal(e.getMessage().contains("could not prove"), true, e.getMessage());
        }
    }

    static void directory() {
        String user = System.getenv("NUCLEUS_LDAP_USER");
        if (user == null) {
            System.out.println("(the server has no directory)");
            return;
        }
        String pw = System.getenv("NUCLEUS_LDAP_PASSWORD");
        java.nio.file.Path ca = java.nio.file.Path.of(System.getenv("NUCLEUS_TLS_CA"));
        try (NucleusClient db = NucleusClient.connect(config().user(user).password(pw).tlsCa(ca))) {
            equal(db.query("SELECT current_user").rows().get(0).get(0), user, "by the directory");
        }
        errorCode(() -> NucleusClient.connect(config().user(user).password("wrong").tlsCa(ca)));
        try {
            NucleusClient.connect(config().user(user).password(pw)).close();
            throw new AssertionError("a directory password without TLS");
        } catch (NucleusException expected) {
            // refused
        }
    }

    static void token() {
        String token = System.getenv("NUCLEUS_TOKEN");
        if (token == null) {
            System.out.println("(the server has no issuer)");
            return;
        }
        try (NucleusClient db = NucleusClient.connect(config().user("").token(token))) {
            equal(db.query("SELECT current_user, current_setting('nucleus.claims.tenant')").rows().get(0),
                    List.of("drivers_oidc", "acme"), "by token");
        }
        equal(errorCode(() -> NucleusClient.connect(config().token("not.a.token"))), "28000", "a bad token");
    }

    static void unixSocket() {
        String path = System.getenv("NUCLEUS_SOCKET");
        if (path == null) {
            System.out.println("(the server has no socket)");
            return;
        }
        try (NucleusClient db = NucleusClient.connect(config().host(path))) {
            equal(db.query("SELECT 'by the socket'").rows().get(0).get(0), "by the socket", "socket");
        }
        try {
            NucleusClient.connect(config().host(path).tls(true)).close();
            throw new AssertionError("TLS on a socket was not refused");
        } catch (NucleusException e) {
            check(e.getMessage().contains("TLS is not offered"), e.getMessage());
        }
    }

    static void tls() {
        String ca = System.getenv("NUCLEUS_TLS_CA");
        if (ca == null) {
            System.out.println("(the server has no TLS)");
            return;
        }
        try (NucleusClient db = NucleusClient.connect(config().tlsCa(java.nio.file.Path.of(ca)))) {
            equal(db.query("SELECT 'over tls'").rows().get(0).get(0), "over tls", "verified");
        }
        try (NucleusClient db = NucleusClient.connect(config().tls(true).tlsVerify(false))) {
            equal(db.query("SELECT 'ok'").rows().get(0).get(0), "ok", "unverified");
        }
        // The test CA is not among Java's.
        errorCode(() -> NucleusClient.connect(config().tls(true)));
        // A client certificate naming the user stands in for its password.
        String cert = System.getenv("NUCLEUS_TLS_CERT"), key = System.getenv("NUCLEUS_TLS_KEY");
        if (cert != null) {
            Config byCert = config().tlsCa(java.nio.file.Path.of(ca)).password("wrong")
                    .tlsCertificate(java.nio.file.Path.of(cert), java.nio.file.Path.of(key));
            try (NucleusClient db = NucleusClient.connect(byCert)) {
                equal(db.query("SELECT current_user").rows().get(0).get(0), "nucleus", "by certificate");
            }
        }
    }

    static void cursors() {
        try (NucleusClient db = db()) {
            String big = "SELECT a, b FROM generate_series(1, 100000) a, generate_series(1, 100000) b";
            // Ten billion rows: only what is read is produced.
            NucleusClient.Cursor c = db.cursor(500, big);
            equal(c.columns().get(1).name(), "b", "columns");
            int i = 0;
            for (List<Object> row : c) {
                if (++i == 1201) break;
            }
            c.close();
            equal(c.count(), 1500L, "rows sent before the close");
            equal(db.query("SELECT 1").rows().get(0).get(0), 1, "after a close");
            try (NucleusClient.Cursor all = db.cursor(100, "SELECT i FROM generate_series(1, 2500) i")) {
                int n = 0;
                for (List<Object> row : all) n++;
                equal(n, 2500, "every row");
                equal(all.command() + " " + all.count(), "SELECT 2500", "the tag");
            }
            // An error before the first row throws at once; after rows, from the iteration.
            equal(errorCode(() -> db.cursor("SELECT nope")), "42703", "before rows");
            int[] got = {0};
            equal(errorCode(() -> {
                for (List<Object> row : db.cursor(64, "SELECT 1 / (300 - i) FROM generate_series(1, 400) i")) got[0]++;
            }), "22012", "after rows");
            equal(got[0], 299, "rows before the error");
            // A cursor left unread is closed by the next statement, and read
            // after that it throws (not an end that looks like its last row).
            NucleusClient.Cursor unread = db.cursor(big);
            equal(db.query("SELECT 2").rows().get(0).get(0), 2, "after an unread cursor");
            boolean threw = false;
            try {
                unread.hasNext();
            } catch (NucleusException e) {
                threw = e.getMessage().contains("another statement");
            }
            equal(threw, true, "a stopped cursor read again");
            equal(errorCode(() -> db.cursor("SELECT 1; SELECT 2")), "42601", "one statement");
            equal(db.status(), NucleusClient.Status.IDLE, "idle");
        }
    }

    static void columnar() {
        try (NucleusClient db = db()) {
            String t = table();
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY, b BOOLEAN, s SMALLINT, big BIGINT, r REAL, f FLOAT, "
                    + "n NUMERIC(10, 2), tx TEXT, ch CHAR(3), bt BYTEA, d DATE, tm TIME, ts TIMESTAMP, tz TIMESTAMPTZ, "
                    + "iv INTERVAL, u UUID, ip INET, net CIDR, arr INT[])");
            db.query("INSERT INTO " + t + " SELECT i, i % 2 = 0, i::smallint, i * 1000000000000, i / 4.0, i / 8.0, "
                    + "i / 3.0, 'v' || i, 'c' || (i % 10), decode('ff00', 'hex'), DATE '2024-01-01' + i, "
                    + "TIME '12:00' + i * INTERVAL '1 second', TIMESTAMP '2024-01-01' + i * INTERVAL '1 hour', "
                    + "TIMESTAMPTZ '2024-01-01 00:00Z' + i * INTERVAL '1 minute', i * INTERVAL '1 day', "
                    + "gen_random_uuid(), '10.0.0.1'::inet, '10.0.0.0/8'::cidr, ARRAY[i, NULL] "
                    + "FROM generate_series(1, 300) i");
            db.query("UPDATE " + t + " SET b = NULL, s = NULL, big = NULL, r = NULL, f = NULL, n = NULL, tx = NULL, "
                    + "ch = NULL, bt = NULL, d = NULL, tm = NULL, ts = NULL, tz = NULL, iv = NULL, u = NULL, "
                    + "ip = NULL, net = NULL, arr = NULL WHERE id % 3 = 0");
            String sql = "SELECT * FROM " + t + " ORDER BY id";
            List<List<Object>> want = db.query(sql).rows();
            List<List<Object>> got = new java.util.ArrayList<>();
            List<Integer> sizes = new java.util.ArrayList<>();
            try (NucleusClient.Batches bs = db.batches(128, sql)) {
                for (NucleusClient.Batch b : bs) {
                    sizes.add(b.rows());
                    got.addAll(b.toRows());
                }
                equal(bs.count(), 300L, "rows sent");
            }
            equal(sizes, List.of(128, 128, 44), "batch sizes");
            for (int i = 0; i < want.size(); i++) {
                for (int c = 0; c < want.get(i).size(); c++) {
                    Object w = want.get(i).get(c), g = got.get(i).get(c);
                    check(w instanceof byte[] ? Arrays.equals((byte[]) w, (byte[]) g) : Objects.equals(w, g),
                            "row " + i + " column " + c + ": " + g + " vs " + w);
                }
            }
            // Buffers read in place.
            try (NucleusClient.Batches bs = db.batches("SELECT id, big, f, tx FROM " + t + " ORDER BY id")) {
                NucleusClient.Batch b = bs.next();
                equal(b.column("id").ints().get(2), 3, "ints");
                equal(b.column("big").longs().get(3), 4_000_000_000_000L, "longs");
                check(b.column("f").isNull(2), "a NULL");
                equal(b.column("f").doubles().get(3), 0.5, "doubles");
                equal(b.column("tx").get(0), "v1", "text");
                check(!bs.hasNext(), "one batch");
            }
            int[] n = {0};
            equal(errorCode(() -> {
                for (NucleusClient.Batch b : db.batches(100, "SELECT 1 / (250 - i) FROM generate_series(1, 400) i")) n[0] += b.rows();
            }), "22012", "an error after batches");
            equal(n[0], 249, "rows before the error");
        }
    }

    static void copyAndLoad() {
        try (NucleusClient db = db()) {
            String t = table();
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY, name TEXT DEFAULT 'none', x FLOAT, big BIGINT, "
                    + "at TIMESTAMPTZ, n NUMERIC(8, 2), ok BOOLEAN, u UUID, tags TEXT[])");
            equal(db.copy("COPY " + t + " (id, name) FROM STDIN", "1\tann\n2\t\\N\n"), 2L, "copy text");
            equal(db.copy("COPY " + t + " (id, x) FROM STDIN WITH (FORMAT csv, HEADER)", "id,x\n3,1.5\n"), 1L, "copy csv");
            NucleusException e = error(() -> db.copy("COPY " + t + " (id) FROM STDIN", "9\n1\n"));
            check(e.code().equals("23505") && e.getMessage().contains("line 2"), "a bad row: " + e.getMessage());
            OffsetDateTime at = OffsetDateTime.of(2024, 1, 2, 3, 4, 0, 0, ZoneOffset.UTC);
            UUID u = UUID.randomUUID();
            List<List<Object>> rows = List.of(
                    Arrays.asList(10, "x", 0.5, 7L, at, new BigDecimal("1.25"), true, u, Arrays.asList("a", null)),
                    Arrays.asList(11, null, null, null, null, null, null, null, null));
            equal(db.load(t, rows), 2L, "load rows");
            equal(db.query("SELECT name, x, big, at, n, ok, u, tags FROM " + t + " WHERE id = 10").rows().get(0),
                    Arrays.asList("x", 0.5, 7L, at, new BigDecimal("1.25"), true, u, Arrays.asList("a", null)), "a loaded row");
            int[] ids = new int[50_000];
            double[] xs = new double[50_000];
            for (int i = 0; i < ids.length; i++) {
                ids[i] = 100 + i;
                xs[i] = i / 2.0;
            }
            Map<String, Object> cols = new java.util.LinkedHashMap<>();
            cols.put("id", ids);
            cols.put("x", xs);
            equal(db.load(t, cols), 50_000L, "load primitive arrays");
            equal(db.query("SELECT count(*), sum(x), min(name) FROM " + t + " WHERE id >= 100").rows().get(0),
                    List.of(50_000L, 49_999.0 * 50_000 / 4, "none"), "the loaded columns");
            check(error(() -> db.load(t, Map.of("id", List.of(7), "big", List.of("no")))).getMessage().contains("\"big\""), "a bad value");
            equal(error(() -> db.load(t, Map.of("id", new long[] {1L << 40}))).code(), "22003", "out of range");
            equal(errorCode(() -> db.query("COPY " + t + " FROM STDIN")), "57014", "COPY without data");
            equal(db.query("SELECT 1").rows().get(0).get(0), 1, "after");
        }
    }

    /** A column the driver encrypts (nucleus PLAN.md §M14.30 K5) through the database. */
    static void encryptedColumns() {
        byte[] master = new byte[32];
        Arrays.fill(master, (byte) 0x5a);
        ColumnKey email = new ColumnKey(master, "users.email");
        ColumnKey balance = new ColumnKey(master, "users.balance");
        try {
            new ColumnKey(master, "users.phone").decrypt(email.encrypt("x"));
            throw new AssertionError("another column's key opened it");
        } catch (IllegalArgumentException expected) {
            // refused
        }
        try (NucleusClient db = db()) {
            String t = table();
            db.query("CREATE TABLE " + t + " (id BIGINT PRIMARY KEY, email BYTEA, email_index BYTEA, balance BYTEA)");
            Object[][] rows = {{1L, "ann@example.com", 100L}, {2L, "bob@example.com", -5L}, {3L, "ann@example.com", 7L}};
            for (Object[] r : rows) {
                db.query("INSERT INTO " + t + " VALUES ($1, $2, $3, $4)", r[0], email.encrypt(r[1]),
                        email.blindIndex(r[1]), balance.encrypt(r[2]));
            }
            List<List<Object>> got = db.query("SELECT id, email, balance FROM " + t
                    + " WHERE email_index = $1 ORDER BY id", email.blindIndex("ann@example.com")).rows();
            equal(got.stream().map(r -> List.of(r.get(0), email.decrypt((byte[]) r.get(1)),
                    balance.decrypt((byte[]) r.get(2)))).toList(),
                    List.of(List.of(1L, "ann@example.com", 100L), List.of(3L, "ann@example.com", 7L)), "decrypted");
        }
    }

    /** The format's vectors, shared by every driver (drivers/encrypted-columns.txt). */
    static void encryptedColumnVectors() {
        try {
            // (At the root of the driver's own repository, nucleus-java;
            // in nucleus's, drivers/ holds it.)
            String path = Objects.requireNonNullElse(System.getenv("NUCLEUS_VECTORS"),
                    java.nio.file.Files.exists(java.nio.file.Path.of("encrypted-columns.txt"))
                            ? "encrypted-columns.txt" : "drivers/encrypted-columns.txt");
            List<String[]> lines = java.nio.file.Files.readAllLines(java.nio.file.Path.of(path)).stream()
                    .filter(l -> !l.startsWith("#") && !l.isEmpty()).map(l -> l.split(" ", -1)).toList();
            java.util.HexFormat hex = java.util.HexFormat.of();
            byte[] master = hex.parseHex(lines.get(0)[1]);
            for (String[] f : lines.subList(1, lines.size())) {
                String raw = f[2].equals("-") ? "" : f[2];
                Object v = switch (f[1]) {
                    case "bytes" -> hex.parseHex(raw);
                    case "text" -> new String(hex.parseHex(raw), java.nio.charset.StandardCharsets.UTF_8);
                    default -> Long.parseLong(raw);
                };
                ColumnKey k = new ColumnKey(master, f[0]);
                equal(hex.formatHex(k.encrypt(v, hex.parseHex(f[3]))), f[4], f[0] + " ciphertext");
                equal(hex.formatHex(k.blindIndex(v)), f[5], f[0] + " blind index");
                Object back = k.decrypt(hex.parseHex(f[4]));
                check(v instanceof byte[] ? Arrays.equals((byte[]) v, (byte[]) back) : v.equals(back), f[0] + " decrypted");
            }
        } catch (java.io.IOException e) {
            throw new AssertionError(e);
        }
    }

    /** A sealed table's rows of a subject whose key its user holds open only for a session
     *  that presents it (the k message, protocol 8). */
    static void subjectKey() {
        String t = table();
        String who = "java-" + UUID.randomUUID().toString().substring(0, 8);
        byte[] secret = new byte[32];
        for (int i = 0; i < 32; i++) secret[i] = (byte) i;
        try (NucleusClient admin = db(); NucleusClient other = db()) {
            admin.query("CREATE TABLE " + t + " (id INT PRIMARY KEY, owner TEXT, body TEXT) WITH (storage = sealed)");
            admin.query("ALTER TABLE " + t + " SET SUBJECT (owner)");
            admin.query("INSERT INTO " + t + " VALUES (1, $1, 'held')", who);
            admin.holdSubjectKey(who, secret);
            equal(errorCode(() -> other.query("SELECT body FROM " + t)), "28000", "refused without the key");
            byte[] wrong = new byte[32];
            Arrays.fill(wrong, (byte) 1);
            equal(errorCode(() -> other.presentSubjectKey(who, wrong)), "28000", "a wrong key refused");
            other.presentSubjectKey(who, secret);
            equal(other.query("SELECT body FROM " + t).rows(), List.of(List.of("held")), "opened");
        }
    }

    /** A stream appended, a group's batches processed exactly once with their work, waits (protocol 10). */
    static void streams() {
        String t = table();
        try (NucleusClient db = db()) {
            db.query("CREATE STREAM " + t + " (name TEXT NOT NULL, n INT)");
            db.query("CREATE TABLE " + t + "_done (seq BIGINT PRIMARY KEY, name TEXT)");
            StreamOf s = db.streamOf(t);
            equal(s.await(0, 20), 0L, "nothing yet");
            for (int i = 0; i < 5; i++) {
                Map<String, Object> v = new java.util.LinkedHashMap<>();
                v.put("name", "job" + i);
                v.put("n", (long) i);
                s.append(v);
            }
            equal(s.await(0, 20), 5L, "five");
            List<Long> done = new java.util.ArrayList<>();
            StreamOf.Work work = entries -> {
                for (Map<String, Object> e : entries) {
                    db.query("INSERT INTO " + t + "_done VALUES ($1, $2)", e.get("seq"), e.get("name"));
                    done.add(((Number) e.get("seq")).longValue());
                }
            };
            equal(s.process("workers", 3, 0, work), 3, "first batch");
            equal(s.process("workers", 3, 0, work), 2, "second batch");
            equal(s.process("workers", 3, 20, work), 0, "none in time");
            equal(done, List.of(1L, 2L, 3L, 4L, 5L), "each once, in order");
            equal(s.position("workers"), 5L, "position");
            // The work failing: all rolled back, the error thrown.
            s.append(Map.of("name", "bad"));
            boolean threw = false;
            try {
                s.process("workers", 10, 0, entries -> {
                    db.query("INSERT INTO " + t + "_done VALUES (99, 'x')");
                    throw new IllegalStateException("the work failed");
                });
            } catch (IllegalStateException e) {
                threw = true;
            }
            check(threw, "the work's error thrown");
            equal(db.status(), NucleusClient.Status.IDLE, "rolled back");
            equal(s.position("workers"), 5L, "position kept");
            equal(db.query("SELECT count(*) FROM " + t + "_done").rows().get(0).get(0), 5L, "work rolled back");
            // consume in the caller's transaction; another group apart.
            db.query("BEGIN");
            List<Map<String, Object>> two = s.consume("audit", 2);
            equal(two.size(), 2, "consume");
            db.query("ROLLBACK");
            equal(s.position("audit"), 0L, "audit's position");
            equal(errorCode(() -> db.waitStream("java_nosuch", 0, 10)), "42P01", "no stream");
        }
    }

    /**
     * Tasks added, a priority first, taken under a lease, finished with their work, failed into a
     * retry and a dead letter; process doing each once.
     */
    static void queues() {
        String t = table();
        try (NucleusClient db = db()) {
            db.query("CREATE QUEUE " + t + " (kind TEXT NOT NULL) WITH (max_attempts = 2, backoff = '1 millisecond')");
            db.query("CREATE TABLE " + t + "_worked (id BIGINT PRIMARY KEY, kind TEXT)");
            QueueOf q = db.queueOf(t);
            long first = q.add(Map.of("kind", "one"));
            Map<String, Object> urgentTask = new java.util.LinkedHashMap<>();
            urgentTask.put("kind", "urgent");
            urgentTask.put("priority", -1L);
            long urgent = q.add(urgentTask);
            Map<String, Object> task = q.take(1, 60_000).get(0);
            equal(List.of(((Number) task.get("id")).longValue(), ((Number) task.get("attempt")).longValue(), task.get("kind")),
                    List.of(urgent, 1L, "urgent"), "a priority first");
            q.finish(task);
            Map<String, Object> next = q.take(5).get(0);
            equal(((Number) next.get("id")).longValue(), first, "then in order");
            equal(q.fail(next, "try later", 0), "retry", "failed: a retry");
            Map<String, Object> again = q.take(1).get(0);
            equal(((Number) again.get("attempt")).longValue(), 2L, "attempt 2");
            equal(errorCode(() -> q.finish(next)), "55000", "a stale attempt");
            equal(q.fail(again, null, null), "dead", "its last attempt");
            for (int i = 0; i < 6; i++) q.add(Map.of("kind", i == 2 ? "bad" : "t" + i));
            QueueOf.Work work = w -> {
                db.query("INSERT INTO " + t + "_worked VALUES ($1, $2)", w.get("id"), w.get("kind"));
                if ("bad".equals(w.get("kind"))) throw new IllegalStateException("bad work");
            };
            int finished = 0;
            for (int i = 0; i < 200; i++) {
                if (((Number) db.query("SELECT count(*) FROM " + t).rows().get(0).get(0)).longValue() == 0) break;
                finished += q.process(4, null, work);
                try {
                    Thread.sleep(2);
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            }
            equal(finished, 5, "five finished");
            equal(db.query("SELECT count(*) FROM " + t + "_worked").rows().get(0).get(0), 5L, "each once");
            equal(db.query("SELECT kind, attempts, error FROM " + t + "_dead ORDER BY seq").rows(),
                    List.of(List.of("one", 2, "failed on attempt 2"), List.of("bad", 2, "bad work")), "dead letters");
            equal(errorCode(() -> db.queueOf("java_nosuch").take(1)), "42P01", "no queue");
        }
    }

    /** A stream's wait woken by another connection's commit. */
    static void streamWaitWakes() {
        String t = table();
        try (NucleusClient db = db(); NucleusClient w = db()) {
            db.query("CREATE STREAM " + t + " (n INT)");
            long[] got = new long[2];
            Thread waiter = new Thread(() -> {
                long began = System.nanoTime();
                got[0] = w.waitStream(t, 0, 20000);
                got[1] = System.nanoTime() - began;
            });
            waiter.start();
            Thread.sleep(50);
            db.streamOf(t).append(Map.of("n", 1L));
            waiter.join();
            equal(got[0], 1L, "woken");
            check(got[1] < 10_000_000_000L, "in time");
        } catch (InterruptedException e) {
            throw new RuntimeException(e);
        }
    }

    /** A live query's result kept as commits change it (DOCS.md §8.47). */
    static void liveQueries() {
        String t = table();
        try (NucleusClient db = db()) {
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY, title TEXT, done BOOLEAN)");
            db.query("INSERT INTO " + t + " VALUES (1, 'a', false), (2, 'b', true)");
            String name;
            try (Subscription s = db.subscribe("SELECT id, title FROM " + t + " WHERE done = $1 ORDER BY id", false)) {
                equal(s.columns().stream().map(Column::name).toList(), List.of("id", "title"), "its columns");
                equal(s.rows(), List.of(List.of(1, "a")), "the first result");
                long first = s.at();
                check(s.changes(0).isEmpty(), "nothing since");
                db.query("INSERT INTO " + t + " VALUES (3, 'c', false)");
                db.query("UPDATE " + t + " SET title = 'A' WHERE id = 1");
                List<Subscription.Change> got = s.changes(1000);
                check(got.contains(new Subscription.Change(-1, List.of(1, "a"))), "the old row out");
                check(got.contains(new Subscription.Change(1, List.of(1, "A"))), "the new in");
                List<List<Object>> rows = new java.util.ArrayList<>(s.rows());
                rows.sort(java.util.Comparator.comparingInt(r -> ((Number) r.get(0)).intValue()));
                equal(rows, List.of(List.of(1, "A"), List.of(3, "c")), "kept");
                check(s.at() > first, "a later commit");
                name = s.name();
            }
            equal(errorCode(() -> db.query("CHANGES " + name)), "42704", "ended");
        }
    }

    static void liveQueryWakes() {
        String t = table();
        try (NucleusClient db = db(); NucleusClient w = db()) {
            db.query("CREATE TABLE " + t + " (id INT PRIMARY KEY)");
            Subscription s = db.subscribe("SELECT count(*) FROM " + t);
            Thread writer = new Thread(() -> {
                try {
                    Thread.sleep(50);
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
                w.query("INSERT INTO " + t + " VALUES (1)");
            });
            long began = System.nanoTime();
            writer.start();
            List<Subscription.Change> got = s.changes(10000);
            writer.join();
            check(System.nanoTime() - began < 10_000_000_000L, "in time");
            equal(got.size(), 2, "the count's old row out, the new in");
            equal(((Number) s.rows().get(0).get(0)).longValue(), 1L, "woken");
            s.close();
        } catch (InterruptedException e) {
            throw new RuntimeException(e);
        }
    }

    /** A collection's documents by MongoDB's requests (the O message, protocol 9). */
    static void documents() {
        String t = table();
        try (NucleusClient db = db()) {
            db.query("CREATE COLLECTION " + t);
            db.query("CREATE TABLE " + t + "_audit (n INT)");
            DocumentCollection p = db.collection(t);
            equal(p.insertOne("{\"_id\": 1, \"name\": \"ann\", \"age\": 34}"), new Json("1"), "insertOne");
            equal(p.insertMany(List.of("{\"_id\": 2, \"name\": \"bob\", \"age\": 25, \"tags\": [\"x\"]}",
                    "{\"_id\": 3, \"name\": \"cy\", \"age\": 40}")), List.of(new Json("2"), new Json("3")), "insertMany");
            equal(p.find("{\"age\": {\"$gte\": 25}}", "{\"name\": 1, \"_id\": 0}", "{\"age\": -1}", 1, 1),
                    List.of(new Json("{\"name\": \"ann\"}")), "find");
            equal(p.countDocuments("{\"age\": {\"$gt\": 30}}"), 2L, "countDocuments");
            equal(p.updateMany("{}", "{\"$max\": {\"age\": 30}}", false), new DocumentCollection.UpdateResult(3, 1, null), "updateMany");
            DocumentCollection.UpdateResult u = p.updateOne("{\"name\": \"dan\"}", "{\"$set\": {\"age\": 5}}", true);
            check(u.matched() == 0 && u.modified() == 0 && u.upsertedId() != null, "an upsert");
            equal(p.replaceOne("{\"_id\": 3}", "{\"name\": \"cyrus\"}", false), new DocumentCollection.UpdateResult(1, 1, null), "replaceOne");
            equal(p.findOne("{\"_id\": 3}"), new Json("{\"_id\": 3, \"name\": \"cyrus\"}"), "findOne");
            equal(errorCode(() -> p.updateOne("{}", "{\"name\": \"x\"}", false)), "22023", "an update needs operators");
            equal(errorCode(() -> p.replaceOne("{}", "{\"$set\": {\"a\": 1}}", false)), "22023", "a replacement has none");
            equal(p.deleteOne("{\"age\": {\"$gte\": 30}}"), 1L, "deleteOne");
            equal(p.deleteMany("{}"), 3L, "deleteMany");
            for (boolean commit : new boolean[] {false, true}) {
                db.query("BEGIN");
                db.query("INSERT INTO " + t + "_audit VALUES (1)");
                p.insertOne("{\"_id\": 9}");
                db.query(commit ? "COMMIT" : "ROLLBACK");
                long want = commit ? 1 : 0;
                equal(p.countDocuments("{}"), want, "the collection in the transaction");
                equal(db.query("SELECT count(*) FROM " + t + "_audit").rows().get(0).get(0), want, "the table in it");
            }
            equal(errorCode(() -> db.collection("java_nosuch").countDocuments("{}")), "42P01", "no such collection");
        }
    }

    private static void run(String name, Runnable test) {
        test.run();
        passed++;
        System.out.println("ok " + name);
    }

    /** A server from before protocol 17, which cancels nothing. */
    private static final boolean NO_CANCEL = System.getenv("NUCLEUS_NO_CANCEL") != null;

    /** A login over a transport of the test's own: a socket's streams. */
    static void ownTransport() {
        Config c = config();
        try {
            java.net.Socket s = new java.net.Socket(c.host, c.port);
            try (NucleusClient db = NucleusClient.connect(s.getInputStream(), s.getOutputStream(), s, c)) {
                equal(db.query("SELECT 40 + $1", 2).rows().get(0).get(0), 42, "over the streams");
            }
            check(s.isClosed(), "the transport closed with the client");
            if (NO_CANCEL) return;
            // Made by a dialer: asked for another to cancel over.
            try (NucleusClient db = NucleusClient.connect(() -> {
                java.net.Socket t = new java.net.Socket(c.host, c.port);
                return new NucleusClient.Transport(t.getInputStream(), t.getOutputStream(), t);
            }, c)) {
                check(db.cancelToken().cancel(), "the next statement is still to come");
                check("57014".equals(code(() -> db.query("SELECT 1"))), "cancelled over a second transport");
                equal(db.query("SELECT 1").rows().get(0).get(0), 1, "the one after it runs");
            }
        } catch (java.io.IOException e) {
            throw new AssertionError(e);
        }
    }

    /** The cases that need no login (any connection runs them): their count. */
    public static int runCases() {
        passed = 0;
        run("types both ways", NucleusTest::typesBothWays);
        run("uuid", NucleusTest::uuid);
        run("vector", NucleusTest::vector);
        run("json", NucleusTest::json);
        run("sparsevec", NucleusTest::sparseVector);
        run("core types", NucleusTest::coreTypes);
        run("errors", NucleusTest::errors);
        run("transactions", NucleusTest::transactions);
        run("cursors", NucleusTest::cursors);
        run("columnar", NucleusTest::columnar);
        run("copy and load", NucleusTest::copyAndLoad);
        run("pipelines", NucleusTest::pipelines);
        run("encrypted columns", NucleusTest::encryptedColumns);
        run("documents", NucleusTest::documents);
        run("streams", NucleusTest::streams);
        run("queues", NucleusTest::queues);
        run("live queries", NucleusTest::liveQueries);
        return passed;
    }

    /** Targets against the one server (a primary): a replica refused, preferred falls back, any takes it. */
    static void targets() {
        NucleusException e = error(() -> NucleusClient.connect(config().target("replica")));
        check(e.getMessage().contains("is a primary"), "a replica asked of a primary: " + e.getMessage());
        try (NucleusClient db = NucleusClient.connect(config().target("prefer-replica"))) {
            equal(db.role(), NucleusClient.ROLE_PRIMARY, "preferring a replica, the primary");
        }
        try (NucleusClient db = NucleusClient.connect(config().target("any"))) {
            equal(db.query("SELECT 1").rows().get(0).get(0), 1, "any");
        }
        equal(errorCode(() -> NucleusClient.connect(config().target("neither"))), "22023", "an unknown target");
    }

    /**
     * A cluster (scripts/cluster-tests.sh: NUCLEUS_CLUSTER, the primary first, its process
     * NUCLEUS_CLUSTER_PRIMARY_PID): the target settled on whatever the order, one's writes read
     * on a replica by the commit token, the new primary found after the primary is killed, and a
     * transaction block the kill cut off not continued there.
     */
    static void cluster(String list, long pid) {
        String[] servers = list.split(",");
        Object[] first = NucleusClient.parseServer(servers[0]);
        Object[] last = NucleusClient.parseServer(servers[servers.length - 1]);
        int primaryPort = (Integer) first[1];
        Config cfg = config().host((String) last[0]).port((Integer) last[1]).hosts(list);
        try (NucleusClient writer = NucleusClient.connect(cfg);
                NucleusClient txn = NucleusClient.connect(cfg);
                NucleusClient undo = NucleusClient.connect(cfg);
                // The reader from the primary: passed by.
                NucleusClient reader = NucleusClient.connect(config().host((String) first[0])
                        .port(primaryPort).hosts(list).target("replica"))) {
            equal(writer.serverPort(), primaryPort, "the primary, whatever the order");
            equal(writer.role(), NucleusClient.ROLE_PRIMARY, "its role");
            equal(reader.role(), NucleusClient.ROLE_REPLICA, "a replica");
            String t = table();
            writer.query("CREATE TABLE " + t + " (id bigint PRIMARY KEY)");
            writer.query("INSERT INTO " + t + " VALUES (1)");
            long token = writer.lastCommit();
            check(token > 0, "a token");
            check(reader.waitCommit(token, 5000), "the replica has it");
            equal(reader.query("SELECT count(*) FROM " + t).rows().get(0).get(0), 1L, "read on the replica");
            long had = reader.lastCommit();
            reader.reconnect();
            equal(reader.lastCommit(), had, "the token outlives the session");
            txn.query("BEGIN");
            undo.query("BEGIN");
            txn.query("INSERT INTO " + t + " VALUES (100)");
            token = writer.lastCommit();
            kill(pid);
            boolean ok = false;
            for (int i = 2; i < 5 && !ok; i++) {
                try {
                    writer.query("INSERT INTO " + t + " VALUES (" + i + ")");
                    ok = true;
                } catch (NucleusException e) {
                    System.out.println("after the kill: " + e.getMessage());
                }
            }
            check(ok, "a write on the new primary");
            check(writer.serverPort() != primaryPort, "another server");
            equal(writer.role(), NucleusClient.ROLE_PRIMARY, "the new primary");
            check(writer.lastCommit() > token, "a newer token");
            // The transaction block went with its connection: the statement that finds it gone
            // fails, the next is refused (not run alone on the new primary), the one after runs.
            equal(code(() -> txn.query("INSERT INTO " + t + " VALUES (101)")), "08006", "the block's end");
            equal(code(() -> txn.query("INSERT INTO " + t + " VALUES (102)")), "08007", "the block gone");
            txn.query("INSERT INTO " + t + " VALUES (103)");
            equal(txn.serverPort(), writer.serverPort(), "on the new primary");
            // A ROLLBACK passes.
            equal(code(() -> undo.query("INSERT INTO " + t + " VALUES (104)")), "08006", "the other's end");
            undo.query(" rollback");
            equal(writer.query("SELECT count(*) FROM " + t + " WHERE id >= 100").rows().get(0).get(0), 1L,
                    "only what ran after");
            // The new primary alone: the last replica killed, it loses its lease and refuses
            // writes (25006). A statement refused so runs again on the primary looked for anew
            // — there is none, so after the failover timeout the error says that.
            String[] pids = System.getenv("NUCLEUS_CLUSTER_PIDS").split(",");
            int other = 0;
            for (int n = 1; n < 3; n++) {
                if ((Integer) NucleusClient.parseServer(servers[n])[1] != writer.serverPort()) other = n;
            }
            try (NucleusClient lone = NucleusClient.connect(config().host((String) last[0])
                    .port((Integer) last[1]).hosts(list).failoverTimeoutMillis(1500))) {
                equal(lone.serverPort(), writer.serverPort(), "the new primary");
                kill(Long.parseLong(pids[other]));
                String code = null;
                for (int i = 0; i < 100 && code == null; i++) {
                    int id = 1000 + i;
                    code = code(() -> lone.query("INSERT INTO " + t + " VALUES (" + id + ")"));
                    if (code == null) {
                        try {
                            Thread.sleep(100);
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                    }
                }
                check(code != null && !code.equals("25006"), "no primary found, not the refusal: " + code);
            }
        }
        System.out.println("ok a cluster");
    }

    /** Process {@code pid} killed outright, as a crash would end it
     *  ({@code kill -9}: ProcessHandle is not on Android, which compiles
     *  these tests too). */
    static void kill(long pid) {
        try {
            new ProcessBuilder("kill", "-9", Long.toString(pid)).inheritIO().start().waitFor();
        } catch (java.io.IOException | InterruptedException e) {
            throw new RuntimeException("kill " + pid, e);
        }
    }

    /** The SQLSTATE {@code work} fails with (null: it did not). */
    static String code(Runnable work) {
        try {
            work.run();
            return null;
        } catch (NucleusException e) {
            return e.code();
        }
    }

    private static final String LONG_QUERY = "SELECT count(*) FROM generate_series(1, 100000) a, "
            + "generate_series(1, 100000) b WHERE a.a + b.b = -1";

    /** A running statement cancelled, and that one alone. */
    static void cancellation() {
        if (NO_CANCEL) return;
        List<Config> ways = new java.util.ArrayList<>(List.of(config()));
        if (System.getenv("NUCLEUS_SOCKET") != null) ways.add(config().host(System.getenv("NUCLEUS_SOCKET")));
        if (System.getenv("NUCLEUS_TLS_CA") != null) {
            ways.add(config().tlsCa(java.nio.file.Path.of(System.getenv("NUCLEUS_TLS_CA"))));
        }
        for (Config way : ways) {
            try (NucleusClient db = NucleusClient.connect(way)) {
                NucleusClient.CancelToken token = db.cancelToken();
                boolean[] stopped = new boolean[1];
                Thread t = new Thread(() -> {
                    try {
                        Thread.sleep(200);
                    } catch (InterruptedException e) {
                        return;
                    }
                    stopped[0] = token.cancel();
                });
                t.start();
                check("57014".equals(code(() -> db.query(LONG_QUERY))), "cancelled");
                try {
                    t.join();
                } catch (InterruptedException e) {
                    throw new IllegalStateException(e);
                }
                check(stopped[0], "the statement was running");
                db.query("SELECT 1");
                check(!token.cancel(), "late, it stops nothing");
                check(db.cancelToken().cancel(), "early, it waits for its statement");
                check("57014".equals(code(() -> db.query("SELECT 1"))), "the next statement");
                db.query("SELECT 1");
            }
        }
    }

    public static void main(String[] args) {
        String list = System.getenv("NUCLEUS_CLUSTER");
        if (list != null) {
            cluster(list, Long.parseLong(System.getenv("NUCLEUS_CLUSTER_PRIMARY_PID")));
            return;
        }
        int cases = runCases();
        run("authentication", NucleusTest::authentication);
        run("a Unix socket", NucleusTest::unixSocket);
        run("tls", NucleusTest::tls);
        run("token", NucleusTest::token);
        run("impostor", NucleusTest::impostor);
        run("directory", NucleusTest::directory);
        run("own transport", NucleusTest::ownTransport);
        run("encrypted columns' vectors", NucleusTest::encryptedColumnVectors);
        run("a subject's key", NucleusTest::subjectKey);
        run("a stream's wait wakes", NucleusTest::streamWaitWakes);
        run("a live query wakes", NucleusTest::liveQueryWakes);
        run("cancellation", NucleusTest::cancellation);
        run("targets", NucleusTest::targets);
        check(cases == 17 && passed == 30, "all tests ran");
        System.out.println(passed + " tests passed");
    }
}
