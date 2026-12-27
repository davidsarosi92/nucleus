// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package org.nucleusdb.jdbc;

import java.math.BigDecimal;
import java.sql.BatchUpdateException;
import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.SQLIntegrityConstraintViolationException;
import java.sql.SQLTransactionRollbackException;
import java.sql.Savepoint;
import java.sql.Statement;
import java.sql.Timestamp;
import java.sql.Types;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;
import java.util.UUID;

/**
 * The JDBC driver against a running nucleus server (NUCLEUS_HOST, NUCLEUS_PORT;
 * scripts/driver-tests.sh starts one). Plain Java: run its main, with the driver's
 * resources (its service file) on the class path.
 */
public final class JdbcTest {
    private static int passed;

    private static String url() {
        return "jdbc:nucleus://" + Objects.requireNonNullElse(System.getenv("NUCLEUS_HOST"), "127.0.0.1") + ":"
                + Objects.requireNonNullElse(System.getenv("NUCLEUS_PORT"), "20035") + "/nucleus";
    }

    private static Connection connect() throws SQLException {
        // Found by its URL: the service file registers the driver.
        return DriverManager.getConnection(url(), "nucleus", "nucleus");
    }

    private static String table() {
        return "jdbc_" + UUID.randomUUID().toString().substring(0, 8);
    }

    private static void check(boolean ok, String what) {
        if (!ok) throw new AssertionError(what);
    }

    private static void equal(Object got, Object want, String what) {
        if (!Objects.equals(got, want)) throw new AssertionError(what + ": got " + got + ", want " + want);
    }

    interface Body {
        void run() throws Exception;
    }

    private static SQLException error(Body b) throws Exception {
        try {
            b.run();
        } catch (SQLException e) {
            return e;
        }
        throw new AssertionError("no error");
    }

    private static void test(String name, Body b) throws Exception {
        b.run();
        passed++;
        System.out.println("ok " + name);
    }

    public static void main(String[] args) throws Exception {
        test("connects by URL", () -> {
            try (Connection c = connect()) {
                DatabaseMetaData m = c.getMetaData();
                equal(m.getDatabaseProductName(), "nucleus", "product");
                check(m.getDatabaseMajorVersion() >= 0, "version");
                check(c.isValid(1), "valid");
                equal(c.getSchema(), "public", "schema");
                check(c.getAutoCommit(), "auto-commit by default");
            }
        });

        test("statements, parameters and types", () -> {
            String t = table();
            try (Connection c = connect(); Statement s = c.createStatement()) {
                s.execute("CREATE TABLE " + t + " (id bigserial PRIMARY KEY, name text NOT NULL, price numeric(10,2), "
                        + "at timestamptz, day date, ok boolean, data bytea, u uuid, n integer)");
                UUID u = UUID.randomUUID();
                OffsetDateTime at = OffsetDateTime.of(2024, 7, 1, 12, 30, 0, 123_456_000, ZoneOffset.ofHours(2));
                try (PreparedStatement p = c.prepareStatement("INSERT INTO " + t
                        + " (name, price, at, day, ok, data, u, n) VALUES (?, ?, ?, ?, ?, ?, ?, ?)", Statement.RETURN_GENERATED_KEYS)) {
                    p.setString(1, "a ? in it");
                    p.setBigDecimal(2, new BigDecimal("12.50"));
                    p.setObject(3, at);
                    p.setDate(4, java.sql.Date.valueOf("2024-01-02"));
                    p.setBoolean(5, true);
                    p.setBytes(6, new byte[] {1, 2, 3});
                    p.setObject(7, u);
                    p.setNull(8, Types.INTEGER);
                    equal(p.executeUpdate(), 1, "inserted");
                    try (ResultSet k = p.getGeneratedKeys()) {
                        check(k.next(), "a key");
                        equal(k.getLong("id"), 1L, "the generated id");
                    }
                }
                // An array's and an interval's text is the server's (gh #65).
                for (String x : new String[] {
                        "ARRAY['a,b', 'c', NULL, 'NULL', '', ' x', 'q\"q', 'b\\b', '{x}', 'nb\u00a0sp']",
                        "ARRAY[E'tab\\tx', E'line\\nx']", "ARRAY[INTERVAL '1 day 2 hours']",
                        "INTERVAL '14 mons 2 days 11.0455 seconds'", "INTERVAL '0'", "INTERVAL '-1 year 2 mons 3 days'",
                        "INTERVAL '-1 day 02:03:04'", "INTERVAL '1 mon -1 day -00:00:00.5'", "INTERVAL '-13 mons'"}) {
                    try (Statement q = c.createStatement(); ResultSet r = q.executeQuery("SELECT " + x + ", CAST(" + x + " AS text)")) {
                        check(r.next(), "a row");
                        equal(r.getString(1), r.getString(2), x);
                    }
                }
                try (PreparedStatement p = c.prepareStatement("SELECT name, price, at, day, ok, data, u, n, '?' AS q FROM " + t + " WHERE id = ?")) {
                    p.setLong(1, 1);
                    try (ResultSet r = p.executeQuery()) {
                        check(r.next(), "a row");
                        equal(r.getString(1), "a ? in it", "text");
                        equal(r.getBigDecimal("price"), new BigDecimal("12.50"), "numeric");
                        equal(r.getObject("at", OffsetDateTime.class).toInstant(), at.toInstant(), "timestamptz");
                        equal(r.getTimestamp("at").toInstant(), at.toInstant(), "as a Timestamp");
                        equal(r.getObject("day", LocalDate.class), LocalDate.of(2024, 1, 2), "date");
                        equal(r.getDate("day"), java.sql.Date.valueOf("2024-01-02"), "java.sql.Date");
                        check(r.getBoolean("ok"), "boolean");
                        equal(r.getBytes("data").length, 3, "bytea");
                        equal(r.getObject("u"), u, "uuid");
                        equal(r.getInt("n"), 0, "null as 0");
                        check(r.wasNull(), "was null");
                        equal(r.getObject("n"), null, "null");
                        equal(r.getString("q"), "?", "a ? in a string is not a parameter");
                        equal(r.getMetaData().getColumnType(2), Types.NUMERIC, "metadata type");
                        equal(r.getMetaData().getColumnName(1), "name", "metadata name");
                        check(!r.next(), "one row");
                    }
                }
                // JDBC's escapes and ?? (the JSON operator).
                try (PreparedStatement p = c.prepareStatement("SELECT {d '2024-03-04'}, '{\"a\": 1}'::jsonb ?? ?, {fn abs(-3)}")) {
                    p.setString(1, "a");
                    try (ResultSet r = p.executeQuery()) {
                        check(r.next(), "a row");
                        equal(r.getObject(1, LocalDate.class), LocalDate.of(2024, 3, 4), "{d}");
                        check(r.getBoolean(2), "??");
                        equal(r.getInt(3), 3, "{fn}");
                    }
                }
                s.execute("DROP TABLE " + t);
            }
        });

        test("timestamps in the JVM's zone", () -> {
            try (Connection c = connect(); PreparedStatement p = c.prepareStatement("SELECT ?::timestamptz, ?::timestamp")) {
                Timestamp ts = Timestamp.valueOf(LocalDateTime.of(2024, 7, 1, 12, 0));
                p.setTimestamp(1, ts);
                p.setTimestamp(2, ts);
                try (ResultSet r = p.executeQuery()) {
                    check(r.next(), "a row");
                    // A Timestamp is the JVM's local time: the same instant back.
                    equal(r.getTimestamp(1), ts, "timestamptz");
                    equal(r.getTimestamp(2), ts, "timestamp");
                    equal(r.getObject(1, Instant.class), ts.toInstant(), "an instant");
                }
            }
        });

        test("transactions and savepoints", () -> {
            String t = table();
            try (Connection c = connect(); Statement s = c.createStatement()) {
                s.execute("CREATE TABLE " + t + " (id integer PRIMARY KEY)");
                c.setAutoCommit(false);
                s.executeUpdate("INSERT INTO " + t + " VALUES (1)");
                c.rollback();
                s.executeUpdate("INSERT INTO " + t + " VALUES (2)");
                Savepoint sp = c.setSavepoint();
                s.executeUpdate("INSERT INTO " + t + " VALUES (3)");
                c.rollback(sp);
                c.commit();
                try (ResultSet r = s.executeQuery("SELECT id FROM " + t + " ORDER BY id")) {
                    List<Integer> ids = new ArrayList<>();
                    while (r.next()) ids.add(r.getInt(1));
                    equal(ids, List.of(2), "rolled back, committed");
                }
                c.commit();
                // A failed transaction does not commit.
                SQLException dup = error(() -> s.executeUpdate("INSERT INTO " + t + " VALUES (2)"));
                check(dup instanceof SQLIntegrityConstraintViolationException, "a constraint error: " + dup);
                equal(dup.getSQLState(), "23505", "unique violation");
                SQLException failed = error(c::commit);
                check(failed instanceof SQLTransactionRollbackException, "commit after a failure: " + failed);
                c.setAutoCommit(true);
                s.execute("DROP TABLE " + t);
            }
        });

        test("batches", () -> {
            String t = table();
            try (Connection c = connect(); Statement s = c.createStatement()) {
                s.execute("CREATE TABLE " + t + " (id integer PRIMARY KEY, v text)");
                c.setAutoCommit(false);
                try (PreparedStatement p = c.prepareStatement("INSERT INTO " + t + " VALUES (?, ?)")) {
                    for (int i = 1; i <= 500; i++) {
                        p.setInt(1, i);
                        p.setString(2, "v" + i);
                        p.addBatch();
                    }
                    int[] counts = p.executeBatch();
                    equal(counts.length, 500, "one count each");
                    equal(counts[499], 1, "each inserted one");
                }
                c.commit();
                try (PreparedStatement p = c.prepareStatement("INSERT INTO " + t + " VALUES (?, ?)")) {
                    p.setInt(1, 1000);
                    p.setString(2, "x");
                    p.addBatch();
                    p.setInt(1, 1);
                    p.setString(2, "dup");
                    p.addBatch();
                    BatchUpdateException e = (BatchUpdateException) error(p::executeBatch);
                    equal(e.getSQLState(), "23505", "the failure's code");
                    equal(e.getUpdateCounts().length, 1, "the counts before it");
                }
                c.rollback();
                s.addBatch("UPDATE " + t + " SET v = 'a' WHERE id <= 10");
                s.addBatch("DELETE FROM " + t + " WHERE id > 400");
                int[] counts = s.executeBatch();
                equal(counts[0], 10, "updated");
                equal(counts[1], 100, "deleted");
                c.commit();
                c.setAutoCommit(true);
                s.execute("DROP TABLE " + t);
            }
        });

        test("streamed rows", () -> {
            String t = table();
            try (Connection c = connect(); Statement s = c.createStatement()) {
                s.execute("CREATE TABLE " + t + " (id integer PRIMARY KEY)");
                s.execute("INSERT INTO " + t + " SELECT g FROM generate_series(1, 2500) g");
                c.setAutoCommit(false);
                try (Statement q = c.createStatement()) {
                    q.setFetchSize(100);
                    ResultSet r = q.executeQuery("SELECT id FROM " + t + " ORDER BY id");
                    long sum = 0;
                    int n = 0;
                    while (r.next()) {
                        sum += r.getInt(1);
                        n++;
                        // Another statement mid-stream: the rest is read whole first.
                        if (n == 150) {
                            try (ResultSet other = s.executeQuery("SELECT count(*) FROM " + t)) {
                                check(other.next(), "count");
                                equal(other.getLong(1), 2500L, "count");
                            }
                        }
                    }
                    equal(n, 2500, "rows");
                    equal(sum, 2500L * 2501 / 2, "sum");
                }
                c.commit();
                c.setAutoCommit(true);
                s.execute("DROP TABLE " + t);
            }
        });

        test("several results", () -> {
            try (Connection c = connect(); Statement s = c.createStatement()) {
                check(s.execute("SELECT 1; SELECT 2"), "rows first");
                try (ResultSet r = s.getResultSet()) {
                    check(r.next(), "row");
                    equal(r.getInt(1), 1, "first");
                }
                check(s.getMoreResults(), "a second");
                try (ResultSet r = s.getResultSet()) {
                    check(r.next(), "row");
                    equal(r.getInt(1), 2, "second");
                }
                check(!s.getMoreResults() && s.getUpdateCount() == -1, "no more");
                SQLException e = error(() -> s.executeQuery("SET application_name = 'x'"));
                check(e.getMessage().contains("no rows"), "executeQuery of a command: " + e.getMessage());
            }
        });

        test("metadata", () -> {
            String parent = table();
            String child = table();
            try (Connection c = connect(); Statement s = c.createStatement()) {
                s.execute("CREATE TABLE " + parent + " (id bigint PRIMARY KEY)");
                s.execute("CREATE TABLE " + child + " (id bigserial PRIMARY KEY, p bigint REFERENCES " + parent
                        + "(id) ON DELETE CASCADE, name varchar(20) NOT NULL UNIQUE, v numeric(10,2))");
                DatabaseMetaData m = c.getMetaData();
                try (ResultSet r = m.getTables(null, "public", child, new String[] {"TABLE"})) {
                    check(r.next(), "the table");
                    equal(r.getString("TABLE_NAME"), child, "name");
                    equal(r.getString("TABLE_TYPE"), "TABLE", "type");
                }
                String view = table();
                boolean views = true;
                try {
                    s.execute("CREATE VIEW " + view + " AS SELECT id, name FROM " + child);
                } catch (SQLException e) {
                    equal(e.getSQLState(), "42601", "a server from before 0.5.0 has no views");
                    views = false;
                }
                try (ResultSet r = m.getTables(null, null, view, new String[] {"VIEW"})) {
                    check(r.next() == views, "the view");
                    if (views) equal(r.getString("TABLE_TYPE"), "VIEW", "type");
                }
                try (ResultSet r = m.getColumns(null, null, view, "name")) {
                    check(r.next() == views, "its column");
                }
                if (views) {
                    s.execute("DROP VIEW " + view);
                    // Another database of the server: listed, entered by its name, its own tables.
                    String shop = table();
                    s.execute("CREATE DATABASE " + shop);
                    try {
                        List<String> databases = new ArrayList<>();
                        try (ResultSet r = m.getCatalogs()) {
                            while (r.next()) databases.add(r.getString("TABLE_CAT"));
                        }
                        check(databases.contains(shop) && databases.contains("nucleus"), "the databases: " + databases);
                        String there = url().replaceFirst("(//[^/?]+)(/[^?]*)?", "$1/" + shop);
                        try (Connection o = DriverManager.getConnection(there, "nucleus", "nucleus");
                                Statement t = o.createStatement()) {
                            equal(o.getCatalog(), shop, "where it is");
                            t.execute("CREATE TABLE sold (id int); INSERT INTO sold VALUES (1), (2)");
                            try (ResultSet r = o.getMetaData().getTables(null, null, "sold", null)) {
                                check(r.next(), "its table");
                                equal(r.getString("TABLE_CAT"), shop, "its database");
                            }
                        }
                        try (ResultSet r = s.executeQuery("SELECT count(*) FROM " + shop + ".public.sold")) {
                            r.next();
                            equal(r.getLong(1), 2L, "read from the other");
                        }
                    } finally {
                        s.execute("DROP DATABASE " + shop + " WITH (FORCE)");
                    }
                }
                try (ResultSet r = m.getColumns(null, null, child, "%")) {
                    List<String> names = new ArrayList<>();
                    while (r.next()) {
                        names.add(r.getString("COLUMN_NAME"));
                        if (r.getString("COLUMN_NAME").equals("name")) {
                            equal(r.getInt("DATA_TYPE"), Types.VARCHAR, "varchar");
                            equal(r.getInt("COLUMN_SIZE"), 20, "its length");
                            equal(r.getInt("NULLABLE"), DatabaseMetaData.columnNoNulls, "not null");
                        }
                        if (r.getString("COLUMN_NAME").equals("v")) {
                            equal(r.getInt("COLUMN_SIZE"), 10, "precision");
                            equal(r.getInt("DECIMAL_DIGITS"), 2, "scale");
                        }
                        if (r.getString("COLUMN_NAME").equals("id")) {
                            equal(r.getString("IS_AUTOINCREMENT"), "YES", "serial");
                        }
                    }
                    equal(names, List.of("id", "p", "name", "v"), "columns in order");
                }
                try (ResultSet r = m.getPrimaryKeys(null, null, child)) {
                    check(r.next(), "a key");
                    equal(r.getString("COLUMN_NAME"), "id", "its column");
                }
                try (ResultSet r = m.getImportedKeys(null, null, child)) {
                    check(r.next(), "a foreign key");
                    equal(r.getString("PKTABLE_NAME"), parent, "referenced");
                    equal(r.getString("FKCOLUMN_NAME"), "p", "referencing");
                    equal(r.getInt("DELETE_RULE"), DatabaseMetaData.importedKeyCascade, "cascade");
                }
                try (ResultSet r = m.getIndexInfo(null, null, child, true, false)) {
                    List<String> cols = new ArrayList<>();
                    while (r.next()) cols.add(r.getString("COLUMN_NAME"));
                    check(cols.contains("name") && cols.contains("id"), "unique indexes: " + cols);
                }
                s.execute("DROP TABLE " + child);
                s.execute("DROP TABLE " + parent);
            }
        });

        test("cancel", () -> {
            if (System.getenv("NUCLEUS_NO_CANCEL") != null) return; // a server from before protocol 17
            try (Connection c = connect(); Statement s = c.createStatement(); Statement other = c.createStatement()) {
                s.cancel(); // nothing ran yet
                Thread t = new Thread(() -> {
                    try {
                        Thread.sleep(200);
                        other.cancel(); // runs nothing: stops nothing
                        s.cancel();
                    } catch (Exception e) {
                        e.printStackTrace();
                    }
                });
                t.start();
                try {
                    s.executeQuery("SELECT count(*) FROM generate_series(1, 100000) a, "
                            + "generate_series(1, 100000) b WHERE a.a + b.b = -1");
                    check(false, "cancelled");
                } catch (SQLException e) {
                    equal(e.getSQLState(), "57014", "cancelled");
                }
                t.join();
                try (ResultSet r = s.executeQuery("SELECT 1")) {
                    check(r.next(), "the connection goes on");
                }
                s.cancel(); // ended: nothing
                try (ResultSet r = other.executeQuery("SELECT 1")) {
                    check(r.next(), "another statement is not stopped");
                }
            }
        });

        System.out.println("JDBC: " + passed + " tests passed");
    }
}
